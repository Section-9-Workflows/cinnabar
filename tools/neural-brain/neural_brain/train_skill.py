"""Skill-level, goal-conditioned pretraining from WS1's real teacher sequences.

Data source: ``ws1-historical-manifest.json`` (commit b7f0061b9) and the
irix ``observations/`` GCS stream, joined by ``historical_loader``. No
synthetic data, no relabelled outcomes. The policy objective is the teacher's
real event-labelled next skill, not headless self-play.

One training run at a time. Run this on the cluster with bounded CPU threads.
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import random
import time

import numpy as np
import torch
from torch import nn
from torch.utils.data import DataLoader

from .conditioning import DOMAIN_TAGS
from .model import NeuralBrain
from .schema import CANDIDATES
from .sequence import episode_windows
from .train import (ChunkDataset, _train_one_epoch, balanced_class_weights,
                    collate, run_model)


def _sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def _code_commit() -> str:
    import subprocess
    try:
        return subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    except Exception:
        return os.environ.get("WS3_CODE_COMMIT", "")


def load_warm_start(model, path: str, hidden: int) -> dict:
    """Initialize a fresh model from a real checkpoint with matching shapes.

    Stage 1 teacher recordings carry per-frame executed actions and params on
    the headless world. Warm-starting from the skill-level teacher checkpoint
    keeps the learned encoder, GRU and heads instead of discarding them. A
    shape mismatch is reported and the run stops: silently partial loads would
    mix incompatible weights.
    """
    ckpt = torch.load(path, map_location="cpu", weights_only=False)
    state = ckpt.get("state_dict", ckpt)
    if isinstance(ckpt, dict) and ckpt.get("hidden") not in (None, hidden):
        raise ValueError(f"warm-start hidden {ckpt['hidden']} != {hidden}")
    own = model.state_dict()
    mismatched = [k for k, v in state.items()
                  if k in own and tuple(v.shape) != tuple(own[k].shape)]
    if mismatched:
        raise ValueError(f"warm-start shape mismatch: {mismatched}")
    result = model.load_state_dict(state, strict=False)
    return {"checkpoint": path, "checkpoint_sha256": _sha256(path),
            "keys_loaded": len(state), "missing_keys": list(result.missing_keys),
            "unexpected_keys": list(result.unexpected_keys),
            "hidden": hidden}


def evaluate(model, episodes, device="cpu") -> dict:
    """Per-skill next-skill accuracy and craft-chain order on real held-out runs."""
    model.eval()
    skill_total = collections.Counter()
    skill_hit = collections.Counter()
    raw_hit = collections.Counter()
    goal_total = collections.Counter()
    goal_hit = collections.Counter()
    offered_total = collections.Counter()
    with torch.no_grad():
        for ep in episodes:
            hidden = None
            for w_i, w in enumerate(episode_windows(ep)):
                batch = collate([(w_i, w)])
                if not w["carry_hidden"]:
                    hidden = None
                logits, _v, _o, _p, hidden = run_model(model, batch, device, hidden)
                hidden = hidden.detach()
                masked = logits.clone()
                masked[batch[2] == 0] = -1e9
                for i, step in enumerate(w["steps"]):
                    label = step["executed"]
                    scores = masked[0, i]
                    pick = int(scores.argmax())
                    raw_pick = int(logits[0, i].argmax())
                    skill_total[CANDIDATES[label]] += 1
                    skill_hit[CANDIDATES[label]] += int(pick == label)
                    raw_hit[CANDIDATES[label]] += int(raw_pick == label)
                    offered_total[CANDIDATES[label]] += int(batch[2][0, i, label] > 0)
                    goal = step["goal"]
                    goal_total[goal] += 1
                    goal_hit[goal] += int(pick == label)
    n = sum(skill_total.values())
    chain_order = craft_chain_order(episodes, model, device)
    return {
        "held_out_runs": len(episodes),
        "held_out_steps": n,
        "next_skill_accuracy": sum(skill_hit.values()) / n if n else None,
        "unmasked_next_skill_accuracy": sum(raw_hit.values()) / n if n else None,
        "per_skill_next_skill_accuracy": {
            s: {"n": skill_total[s], "offered": offered_total[s],
                "accuracy": skill_hit[s] / skill_total[s],
                "unmasked_accuracy": raw_hit[s] / skill_total[s]}
            for s in sorted(skill_total)},
        "accuracy_by_goal_index": {
            str(g): {"n": goal_total[g], "accuracy": goal_hit[g] / goal_total[g]}
            for g in sorted(goal_total)},
        "craft_chain_order": chain_order,
        "mask_note": ("offered counts come from the real irix candidates field. "
                      "The legacy irix menu offers only continue, hide, explore and "
                      "go_home, so menu-v2 skills such as craft are masked out at "
                      "evaluation. unmasked_accuracy is a diagnostic on raw logits, "
                      "not a servable action selection."),
    }


def craft_chain_order(episodes, model, device) -> dict:
    """Does the model rank the teacher's craft-chain steps in teacher order?

    For each held-out run the craft chain is the real ordered list of
    ``craft_output_observed`` outputs with accepted increase > 0. The model's
    craft-logit rank for the state preceding each craft step is collected;
    the check reports how often the rank of the teacher's craft step rises or
    holds across the chain. It does not invent steps between events.
    """
    from .schema import CANDIDATES as C
    craft_i = C.index("craft")
    model.eval()
    compared = 0
    monotone = 0
    steps_scored = 0
    ranks = []
    top3 = 0
    with torch.no_grad():
        for ep in episodes:
            chain = ep.get("craft_chain") or []
            if len(chain) < 2:
                continue
            craft_positions = [i for i, s in enumerate(ep["steps"])
                               if s["kind"] == "craft_output_observed"]
            if len(craft_positions) < 2:
                continue
            hidden = None
            craft_rank = []
            for w_i, w in enumerate(episode_windows(ep)):
                batch = collate([(w_i, w)])
                if not w["carry_hidden"]:
                    hidden = None
                logits, _v, _o, _p, hidden = run_model(model, batch, device, hidden)
                hidden = hidden.detach()
                for i, step in enumerate(w["steps"]):
                    if step["kind"] != "craft_output_observed":
                        continue
                    order = torch.argsort(logits[0, i], descending=True).tolist()
                    craft_rank.append((step["at_epoch"], order.index(craft_i),
                                       float(logits[0, i, craft_i])))
            craft_rank.sort()
            steps_scored += len(craft_rank)
            for a, b in zip(craft_rank, craft_rank[1:]):
                compared += 1
                monotone += int(b[1] <= a[1])
            ranks.extend(r[1] for r in craft_rank)
            top3 += sum(1 for r in craft_rank if r[1] < 3)
    return {
        "runs_with_craft_chain": sum(1 for e in episodes if len(e.get("craft_chain") or []) >= 2),
        "teacher_chain_steps_scored": steps_scored,
        "adjacent_rank_pairs": compared,
        "craft_rank_not_worse_fraction": monotone / compared if compared else None,
        "mean_craft_behaviour_rank": sum(ranks) / len(ranks) if ranks else None,
        "craft_in_top3_fraction": top3 / len(ranks) if ranks else None,
        "craft_behaviour_index": craft_i,
        "note": ("the model emits 20 behaviour ids, not recipe outputs. This measures "
                 "whether it ranks the craft id highly on the teacher's real craft "
                 "steps, not whether it orders the recipe chain. The "
                 "craft_rank_not_worse_fraction is a weak monotonicity check and "
                 "can be 1.0 when craft is ranked low throughout."),
    }


def latency_report(onnx_path: str, episodes, threads: int = 1) -> dict:
    """Real ONNX batch-1 latency on the CPU running this job, on real steps."""
    import onnxruntime as ort
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = threads
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(onnx_path, sess_options=opts,
                                providers=["CPUExecutionProvider"])
    lat = []
    hidden_dim = 0
    for name, shape in [(i.name, i.shape) for i in sess.get_inputs()]:
        if name == "hidden":
            hidden_dim = int(shape[2]) if len(shape) > 2 and isinstance(shape[2], int) else 128
    hidden_dim = hidden_dim or 128
    for ep in episodes[:5]:
        h = np.zeros((1, 1, hidden_dim), dtype=np.float32)
        for w_i, w in enumerate(episode_windows(ep)):
            b = collate([(w_i, w)])
            if not w["carry_hidden"]:
                h = np.zeros((1, 1, hidden_dim), dtype=np.float32)
            for t in range(len(w["steps"])):
                feed = {"numeric": b[0][:, t].numpy(), "objective": b[1][:, t].numpy(),
                        "candidate_mask": b[2][:, t].numpy(), "hidden": h,
                        "voxel": b[10][:, t].numpy(), "goal": b[11][:, t].numpy(),
                        "task": b[12][:, t].numpy().astype(np.float32),
                        "missing_mask": b[13][:, t].numpy().astype(np.float32),
                        "domain": b[19][:, t].numpy()}
                start = time.perf_counter()
                outs = sess.run(None, feed)
                lat.append(time.perf_counter() - start)
                h = outs[-1]
    lat.sort()
    cpuinfo = open("/proc/cpuinfo").read()
    cpu = cpuinfo.split("model name")[1].split("\n")[0].strip().lstrip(": ")
    flags = cpuinfo.split("flags")[1].split("\n")[0] if "flags" in cpuinfo else ""
    return {"steps": len(lat), "threads": threads, "cpu": cpu,
            "avx": "avx" in flags,
            "mean_ms": sum(lat) / len(lat) * 1000 if lat else None,
            "p50_ms": lat[len(lat) // 2] * 1000 if lat else None,
            "p95_ms": lat[int(len(lat) * 0.95)] * 1000 if lat else None}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--dataset", required=True, help="JSON from historical_loader")
    ap.add_argument("--out", required=True)
    ap.add_argument("--epochs", type=int, default=6)
    ap.add_argument("--hidden", type=int, default=128)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--batch", type=int, default=8)
    ap.add_argument("--rare-alpha", type=float, default=0.5)
    ap.add_argument("--success-bonus", type=float, default=2.0)
    ap.add_argument("--skill-balance", action="store_true",
                    help="remove the 1.0 anchor so rare skills outweigh majority windows")
    ap.add_argument("--balance-alpha", type=float, default=0.4)
    ap.add_argument("--balance-cap", type=float, default=4.0)
    ap.add_argument("--phase", choices=("bc", "awr"), default="bc")
    ap.add_argument("--awr-clip", type=float, default=5.0)
    ap.add_argument("--threads", type=int, default=1)
    ap.add_argument("--eval-only", action="store_true",
                    help="evaluate and export an existing checkpoint without training")
    ap.add_argument("--warm-start", default=None,
                    help="checkpoint whose state_dict initializes the model before training")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    torch.set_num_threads(args.threads)
    torch.manual_seed(args.seed); random.seed(args.seed)
    data = json.load(open(args.dataset))
    train_eps, holdout = data["train"], data["holdout"]
    provenance = data["provenance"]
    print(json.dumps({"train_runs": len(train_eps), "holdout_runs": len(holdout),
                      "train_steps": sum(len(e["steps"]) for e in train_eps),
                      "holdout_steps": sum(len(e["steps"]) for e in holdout),
                      "holdout_cut": data.get("holdout_cut")}), flush=True)

    weights = balanced_class_weights(train_eps, args.balance_alpha, args.balance_cap)
    ckpt = os.path.join(args.out, "neural_brain.pt")
    model = NeuralBrain(hidden=args.hidden)
    warm = None
    if args.warm_start:
        warm = load_warm_start(model, args.warm_start, args.hidden)
    if args.eval_only:
        model.load_state_dict(torch.load(ckpt, map_location="cpu", weights_only=False)["state_dict"])
    else:
        dataset = ChunkDataset(train_eps, args.rare_alpha, args.success_bonus,
                               skill_balance=args.skill_balance)
        loader = DataLoader(dataset, batch_size=args.batch, sampler=dataset.sampler(),
                            collate_fn=collate)
        opt = torch.optim.AdamW(model.parameters(), lr=1e-3, weight_decay=1e-4)
        ce = nn.CrossEntropyLoss(ignore_index=-1)
        carry = {}
        for epoch in range(args.epochs):
            loss = _train_one_epoch(model, loader, opt, ce, weights, args.phase,
                                    args.awr_clip, dataset, carry)
            print(json.dumps({"epoch": epoch, "loss": loss}), flush=True)
        torch.save({"state_dict": model.state_dict(), "hidden": args.hidden,
                    "seed": args.seed, "phase": args.phase}, ckpt)

    metrics = evaluate(model, holdout)

    from .export_onnx import OnnxWrapper
    from .conditioning import MISSING_MASK_FIELDS, PARAM_FIELDS, TASK_FIELDS
    from .schema import NUMERIC_FEATURES, VOXEL_CHANNELS, VOXEL_DIMS
    dummy = (torch.zeros(1, len(NUMERIC_FEATURES)), torch.zeros(1, dtype=torch.long),
             torch.ones(1, len(CANDIDATES)), torch.zeros(1, 1, args.hidden),
             torch.zeros(1, VOXEL_CHANNELS, VOXEL_DIMS[1], VOXEL_DIMS[0], VOXEL_DIMS[2]),
             torch.full((1,), len(CANDIDATES), dtype=torch.long),
             torch.zeros(1, len(TASK_FIELDS)), torch.zeros(1, len(MISSING_MASK_FIELDS)),
             torch.zeros(1, dtype=torch.long))
    names = ["numeric", "objective", "candidate_mask", "hidden", "voxel",
             "goal", "task", "missing_mask", "domain"]
    onnx_path = os.path.join(args.out, "neural_brain.onnx")
    torch.onnx.export(OnnxWrapper(model), dummy, onnx_path,
                      input_names=names,
                      output_names=["policy_logits", "value", "outcomes", "params", "new_hidden"],
                      dynamic_axes={n: {0: "batch"} for n in names} |
                                   {n: {0: "batch"} for n in
                                    ("policy_logits", "value", "outcomes", "params", "new_hidden")},
                      opset_version=17, dynamo=False)
    metrics["latency"] = latency_report(onnx_path, holdout, args.threads)
    metrics["provenance"] = {
        "data_source": "WS1 irix skill-level event fragments",
        "data_manifest": provenance["manifest"],
        "data_manifest_commit": provenance["manifest_commit"],
        "data_manifest_sha256": provenance["manifest_sha256"],
        "dataset_json_sha256": _sha256(args.dataset),
        "code_commit": _code_commit(),
        "onnx_sha256": _sha256(onnx_path),
        "pytorch_sha256": _sha256(ckpt),
        "class_weights": {CANDIDATES[i]: float(w) for i, w in enumerate(weights) if w != 1.0},
        "domain_tags": list(DOMAIN_TAGS),
        "phase": args.phase,
        "hidden": args.hidden,
        "epochs": args.epochs,
        "seed": args.seed,
        "loader_stats": provenance["stats"],
        "observation_files_read": provenance["observation_files_read"],
        "warm_start": warm,
    }
    with open(os.path.join(args.out, "skill_metrics.json"), "w") as fh:
        json.dump(metrics, fh, indent=1)
    print(json.dumps(metrics, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
