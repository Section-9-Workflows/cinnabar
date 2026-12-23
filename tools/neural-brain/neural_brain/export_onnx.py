"""ONNX export with numerical/action agreement and CPU latency checks.

Agreement is measured on real recorded test trajectories (never synthetic
inputs): PyTorch and ONNX Runtime must agree on the argmax action for
(practically) every step and on logits/value to numerical tolerance.
Hidden state is explicit in the ONNX signature, so the runtime carries GRU
state across contiguous observations and resets only at episode boundaries.
Latency is per step at batch 1 with a limited ONNX Runtime thread count.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import time

import numpy as np
import torch

from .conditioning import MISSING_MASK_FIELDS, TASK_FIELDS
from .model import NeuralBrain
from .schema import (CANDIDATES, NUMERIC_FEATURES, SCHEMA_VERSION, VOXEL_CHANNELS,
                     VOXEL_DIMS)
from .train import collate, load_latest_episodes, run_model
from .sequence import episode_windows


class OnnxWrapper(torch.nn.Module):
    def __init__(self, model: NeuralBrain):
        super().__init__()
        self.model = model

    def forward(self, numeric, objective, candidate_mask, hidden, voxel,
                goal, task, missing_mask, domain):
        out = self.model.forward(numeric, objective, candidate_mask, voxel, hidden,
                                 goal, task, missing_mask, domain)
        return (out["policy_logits"], out["value"], out["outcomes"],
                out["params"], out["hidden"])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", default=os.path.join(os.path.dirname(__file__), "..", "data", "v1"))
    ap.add_argument("--model", default=os.path.join(os.path.dirname(__file__), "..", "artifacts", "neural_brain.pt"))
    ap.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "artifacts"))
    ap.add_argument("--threads", type=int, default=2)
    ap.add_argument("--tail-episodes", type=int, default=30,
                    help="number of latest real episodes for agreement/latency checks")
    ap.add_argument("--allow-no-voxel", action="store_true",
                    help="accepted for compatibility; missing voxels are masked")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    import onnxruntime as ort

    ckpt = torch.load(args.model, map_location="cpu", weights_only=False)
    model = NeuralBrain(hidden=ckpt["hidden"])
    model.load_state_dict(ckpt["state_dict"]); model.eval()
    hidden = model.hidden
    voxel_shape = (1, VOXEL_CHANNELS, VOXEL_DIMS[1], VOXEL_DIMS[0], VOXEL_DIMS[2])
    dummy = (torch.zeros(1, len(NUMERIC_FEATURES)),
             torch.zeros(1, dtype=torch.long), torch.ones(1, len(CANDIDATES)),
             torch.zeros(1, 1, hidden), torch.zeros(voxel_shape),
             torch.full((1,), len(CANDIDATES), dtype=torch.long),
             torch.zeros(1, len(TASK_FIELDS)),
             torch.zeros(1, len(MISSING_MASK_FIELDS)),
             torch.zeros(1, dtype=torch.long))
    input_names = ["numeric", "objective", "candidate_mask", "hidden", "voxel",
                   "goal", "task", "missing_mask", "domain"]
    onnx_path = os.path.join(args.out, "neural_brain.onnx")
    torch.onnx.export(OnnxWrapper(model), dummy, onnx_path,
                      input_names=input_names,
                      output_names=["policy_logits", "value", "outcomes", "params", "new_hidden"],
                      dynamic_axes={name: {0: "batch"} for name in input_names} |
                                   {name: {0: "batch"} for name in
                                    ("policy_logits", "value", "outcomes", "params", "new_hidden")},
                      opset_version=17, dynamo=False)

    test_eps = load_latest_episodes(args.data, args.tail_episodes,
                                    require_voxel=not args.allow_no_voxel)
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = args.threads
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(onnx_path, sess_options=opts, providers=["CPUExecutionProvider"])

    max_logit_diff = max_value_diff = 0.0
    agree = total = 0
    latencies = []
    with torch.no_grad():
        for ep in test_eps[:20]:
            hidden_t = None
            ort_hidden = np.zeros((1, 1, hidden), dtype=np.float32)
            for w_i, w in enumerate(episode_windows(ep)):
                batch = collate([(w_i, w)])
                if not w["carry_hidden"]:
                    hidden_t = None
                    ort_hidden = np.zeros((1, 1, hidden), dtype=np.float32)
                for t in range(len(w["steps"])):
                    out = model(batch[0][:, t], batch[1][:, t], batch[2][:, t],
                                batch[10][:, t], hidden_t,
                                batch[11][:, t], batch[12][:, t], batch[13][:, t])
                    hidden_t = out["hidden"]
                    feed = {"numeric": batch[0][:, t].numpy(), "objective": batch[1][:, t].numpy(),
                            "candidate_mask": batch[2][:, t].numpy(), "hidden": ort_hidden,
                            "voxel": batch[10][:, t].numpy(), "goal": batch[11][:, t].numpy(),
                            "task": batch[12][:, t].numpy().astype(np.float32),
                            "missing_mask": batch[13][:, t].numpy().astype(np.float32),
                            "domain": batch[19][:, t].numpy()}
                    start = time.perf_counter()
                    logits_o, value_o, _outcomes_o, _params_o, ort_hidden = sess.run(None, feed)
                    latencies.append(time.perf_counter() - start)
                    max_logit_diff = max(max_logit_diff, float(np.max(np.abs(
                        logits_o - out["policy_logits"].numpy()))))
                    max_value_diff = max(max_value_diff, float(abs(value_o[0] - float(out["value"]))))
                    masked_t = out["policy_logits"].clone(); masked_t[batch[2][:, t] == 0] = -1e9
                    masked_o = logits_o.copy(); masked_o[batch[2][:, t].numpy() == 0] = -1e9
                    agree += int(int(np.argmax(masked_o)) == int(torch.argmax(masked_t)))
                    total += 1
    latencies.sort()
    report = {
        "onnx_sha256": hashlib.sha256(open(onnx_path, "rb").read()).hexdigest(),
        "pytorch_sha256": hashlib.sha256(open(args.model, "rb").read()).hexdigest(),
        "steps_checked": total, "action_agreement": agree / total if total else 0,
        "actions_agreeing": agree,
        "max_abs_policy_logit_diff": max_logit_diff, "max_abs_value_diff": max_value_diff,
        "latency_batch1_threads": args.threads,
        "latency_ms_per_step_mean": sum(latencies) / len(latencies) * 1000 if latencies else None,
        "latency_ms_per_step_p50": latencies[len(latencies) // 2] * 1000 if latencies else None,
        "latency_ms_per_step_p95": latencies[int(len(latencies) * 0.95)] * 1000 if latencies else None,
        "trajectories": "real recorded latest episodes (20 of the last 30), no synthetic inputs",
        "hidden_state": "explicit input/output; carried across contiguous windows, reset at episode boundary",
    }
    with open(os.path.join(args.out, "onnx_check.json"), "w") as fh:
        json.dump(report, fh, indent=1)
    metadata = {
        "name": "menu-v2-voxel · 3D CNN encoder · v3 conditioning",
        "sha256": report["onnx_sha256"],
        "trained_at": time.time(),
        "trainer_commit": os.environ.get("VOXEL_TRAINER_COMMIT", ""),
        "schema_version": SCHEMA_VERSION,
        "voxel": {
            "dims": list(VOXEL_DIMS),
            "channels": VOXEL_CHANNELS,
            "class_count": VOXEL_CHANNELS - 4,
            "planes": "one-hot classes, guard, solid, threats, nearby_players",
        },
        "inputs": input_names,
        "outputs": ["policy_logits", "value", "outcomes", "params", "new_hidden"],
    }
    metrics_path = os.path.join(args.out, "metrics.json")
    if os.path.exists(metrics_path):
        try:
            metrics = json.load(open(metrics_path))
            metadata["voxel_counts"] = metrics.get("voxel", {}).get("counts")
            metadata["train_steps"] = metrics.get("split", {}).get("train_steps")
            metadata["phase"] = metrics.get("phase")
        except (OSError, ValueError):
            pass
    with open(os.path.join(args.out, "model_metadata.json"), "w") as fh:
        json.dump(metadata, fh, indent=1)
    print(json.dumps(report, indent=1))
    return 0 if report["action_agreement"] >= 0.999 and max_logit_diff < 1e-3 else 1


if __name__ == "__main__":
    raise SystemExit(main())
