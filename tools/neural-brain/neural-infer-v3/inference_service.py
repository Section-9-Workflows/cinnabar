"""Warm neural inference service for the Manders brain (shadow mode).

One persistent newline-delimited JSON connection serves live observations.
Each request carries a player id, session id and a live observation; the
service encodes it with the learner's ``features.py``, decodes the observation's
voxel field into 3D planes, runs the verified ONNX model in ONNX Runtime CPU,
and returns the pick, all candidate probabilities, the model hash and
service-side timing. GRU hidden state is
kept per (player, session) and reset at the dataset discontinuities.

The brain never blocks on this service: it applies its own timeout. This
process only computes and answers; it has no network clients, credentials or
write access to the brain's decision path.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import os
import time

import numpy as np
import onnxruntime as ort

try:
    from . import live_features
    from .neural_brain.features import candidate_mask, encode_step, objective_idx
    from .neural_brain.schema import CANDIDATES, VOXEL_CHANNELS, VOXEL_DIMS
    from .neural_brain.voxel import decode_voxel
    from . import v3_features
except ImportError:
    import live_features
    from neural_brain.features import candidate_mask, encode_step, objective_idx
    from neural_brain.schema import CANDIDATES, VOXEL_CHANNELS, VOXEL_DIMS
    from neural_brain.voxel import decode_voxel
    import v3_features

V3_INPUTS = ("numeric", "objective", "candidate_mask", "hidden", "voxel",
             "goal", "task", "missing_mask", "domain")

MODEL_PATH = os.environ.get("NEURAL_MODEL_PATH", "/app/neural_brain.onnx")
METADATA_PATH = os.environ.get("NEURAL_METADATA_PATH", "/app/model_metadata.json")
ORT_THREADS = int(os.environ.get("NEURAL_ORT_THREADS", "2"))
HOST = os.environ.get("NEURAL_HOST", "0.0.0.0")
PORT = int(os.environ.get("NEURAL_PORT", "9000"))
MAX_LINE = 256 * 1024
HIDDEN = 128


def load_metadata() -> dict:
    """Read the trainer's sidecar metadata plus ONNX custom metadata, if any."""
    meta: dict = {}
    try:
        with open(METADATA_PATH, "r", encoding="utf-8") as fh:
            value = json.load(fh)
        if isinstance(value, dict):
            meta.update(value)
    except (OSError, ValueError):
        pass
    return meta


class InferenceEngine:
    """Owns the warm ORT session and per-(player, session) GRU state."""

    def __init__(self, model_path: str = MODEL_PATH, threads: int = ORT_THREADS):
        opts = ort.SessionOptions()
        opts.intra_op_num_threads = threads
        opts.inter_op_num_threads = 1
        opts.log_severity_level = 2
        self.session = ort.InferenceSession(
            model_path, sess_options=opts, providers=["CPUExecutionProvider"])
        with open(model_path, "rb") as fh:
            self.model_sha256 = hashlib.sha256(fh.read()).hexdigest()
        self.metadata = load_metadata()
        try:
            onnx_meta = self.session.get_modelmeta().custom_metadata_map
            if onnx_meta:
                self.metadata.update(onnx_meta)
        except Exception:
            pass
        self.input_names = [i.name for i in self.session.get_inputs()]
        self.output_names = [o.name for o in self.session.get_outputs()]
        self.v3 = all(name in self.input_names for name in V3_INPUTS)
        self.states: dict[tuple[str, str], dict] = {}
        self.steps = 0
        self.resets = 0

    def model_info(self) -> dict:
        """Served model identity and trainer metadata for the dashboard."""
        return {
            "v": 1,
            "kind": "model_metadata",
            "model_sha256": self.model_sha256,
            "name": self.metadata.get("name") or "",
            "trained_at": self.metadata.get("trained_at"),
            "outcome_count": self.metadata.get("outcome_count"),
            "outcome_date_range": self.metadata.get("outcome_date_range") or "",
            "trainer_commit": self.metadata.get("trainer_commit") or "",
            "schema_version": self.metadata.get("schema_version") or "",
            "voxel": self.metadata.get("voxel"),
            "inputs": self.input_names,
            "outputs": self.output_names,
            "signature": "v3" if self.v3 else "v2",
        }

    def predict(self, request: dict) -> dict:
        player = str(request.get("player_id") or "unknown")
        session = str(request.get("session") or "unknown")
        obs = request.get("observation")
        if not isinstance(obs, dict):
            raise ValueError("observation must be an object")
        key = (player, session)
        state = self.states.get(key)
        prev_obs = state["obs"] if state else None
        prev_row = state["row"] if state else None
        reason = live_features.reset_reason(
            obs, prev_obs, self.model_sha256, state["model"] if state else None)
        if reason is not None:
            state = {"hidden": np.zeros((1, 1, HIDDEN), dtype=np.float32),
                     "obs": None, "row": None, "model": self.model_sha256}
            self.states[key] = state
            self.resets += 1
            prev_row = None
        row = live_features.observation_to_row(obs, prev_row)
        numeric = np.asarray([encode_step(row, prev_row)], dtype=np.float32)
        objective = np.asarray([objective_idx(row)], dtype=np.int64)
        mask = np.asarray([candidate_mask(row)], dtype=np.float32)
        field = request.get("voxel")
        if not isinstance(field, dict):
            field = obs.get("voxel")
        voxel, voxel_valid = decode_voxel(field, obs.get("threats"), obs.get("nearby_players"))
        voxel = voxel[None, ...]
        feed = {"numeric": numeric, "objective": objective,
                "candidate_mask": mask, "hidden": state["hidden"]}
        if "voxel" in self.input_names:
            feed["voxel"] = voxel
        if self.v3:
            feed.update(v3_features.v3_feed(obs))
        started = time.perf_counter()
        outputs = self.session.run(None, feed)
        logits, value, hidden = outputs[0], outputs[1], outputs[-1]
        service_ms = (time.perf_counter() - started) * 1000.0
        state["hidden"] = hidden
        state["obs"] = obs
        state["row"] = row
        state["model"] = self.model_sha256
        offered = mask[0] > 0
        if not np.any(offered):
            offered = np.ones(len(CANDIDATES), dtype=bool)
        masked = logits[0].copy()
        masked[~offered] = -np.inf
        pick_idx = int(np.argmax(masked))
        # Scores and probabilities over offered candidates only; unoffered are zero.
        scores = {name: (float(logits[0, i]) if offered[i] else None)
                  for i, name in enumerate(CANDIDATES)}
        exp = np.exp(logits[0, offered] - float(np.max(logits[0, offered])))
        prob_offered = exp / float(np.sum(exp))
        probs = np.zeros(len(CANDIDATES), dtype=np.float64)
        probs[offered] = prob_offered
        self.steps += 1
        return {
            "v": 1,
            "kind": "neural_prediction",
            "pick": CANDIDATES[pick_idx],
            "scores": scores,
            "probabilities": {name: float(probs[i]) for i, name in enumerate(CANDIDATES)},
            "offered": [name for i, name in enumerate(CANDIDATES) if offered[i]],
            "menu_version": obs.get("menu_version"),
            "model_sha256": self.model_sha256,
            "service_ms": round(service_ms, 3),
            "reset_reason": reason,
            "steps": self.steps,
            "threads": ORT_THREADS,
            "value": float(value[0]),
            "voxel_valid": voxel_valid,
            "voxel_channels": VOXEL_CHANNELS,
            "voxel_dims": list(VOXEL_DIMS),
        }


async def handle_client(reader: asyncio.StreamReader, writer: asyncio.StreamWriter,
                        engine: InferenceEngine) -> None:
    """One brain connection: read JSON lines, answer each in order."""
    peer = writer.get_extra_info("peername")
    print(f"neural-shadow: connection from {peer}", flush=True)
    try:
        first = True
        while True:
            try:
                line = await reader.readuntil(b"\n")
            except asyncio.IncompleteReadError:
                break
            except asyncio.LimitOverrunError:
                writer.close()
                break
            if len(line) > MAX_LINE:
                continue
            started = time.perf_counter()
            if first and line.startswith(b"GET "):
                first = False
                path = line.split(b" ", 2)[1].split(b"?", 1)[0]
                while True:
                    try:
                        hdr = await reader.readuntil(b"\n")
                    except (asyncio.IncompleteReadError, asyncio.LimitOverrunError):
                        break
                    if hdr in (b"\r\n", b"\n"):
                        break
                body = json.dumps(engine.model_info()).encode("utf-8") if path == b"/model" else b'{"error":"not_found"}\n'
                status = b"200 OK" if path == b"/model" else b"404 Not Found"
                writer.write(
                    b"HTTP/1.1 " + status + b"\r\nContent-Type: application/json\r\n"
                    + b"Content-Length: " + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n"
                    + body
                )
                await writer.drain()
                break
            first = False
            try:
                request = json.loads(line)
                if not isinstance(request, dict):
                    answer = {"v": 1, "kind": "error", "error": "bad_request"}
                elif request.get("kind") == "model_metadata":
                    answer = engine.model_info()
                elif request.get("kind") == "predict":
                    answer = engine.predict(request)
                else:
                    answer = {"v": 1, "kind": "error", "error": "bad_request"}
            except Exception as exc:
                answer = {"v": 1, "kind": "error", "error": f"{type(exc).__name__}: {exc}"}
            answer["total_ms"] = round((time.perf_counter() - started) * 1000.0, 3)
            writer.write(json.dumps(answer).encode("utf-8") + b"\n")
            await writer.drain()
    finally:
        writer.close()
        print(f"neural-shadow: connection closed {peer}", flush=True)


async def main_async() -> None:
    engine = InferenceEngine()
    print(f"neural-shadow: model {engine.model_sha256} threads {ORT_THREADS} "
          f"listening {HOST}:{PORT}", flush=True)
    server = await asyncio.start_server(
        lambda r, w: handle_client(r, w, engine), HOST, PORT)
    async with server:
        await server.serve_forever()


def main() -> None:
    asyncio.run(main_async())


if __name__ == "__main__":
    main()
