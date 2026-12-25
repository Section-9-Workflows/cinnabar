"""Outcome-weighted voxel trainer preserving the live 5-input/4-output contract.

Trains ``NeuralBrain`` (exact 51 numeric features, 11 objectives, 20 menu-v2
candidates, 36-plane 17x9x17 3D CNN voxel encoder, 128-unit GRU) on real
captured episode+outcome shards from ``extract_snapshot.py``.

Key properties:
- Real telemetry only: no synthetic tensors, mocks or relabeled failures.
- No majority-``continue`` imitation: ``policy_logits`` are supervised solely
  from real terminal outcome records via action-value regression (Q-loss) on
  both successes and failures plus advantage-weighted masked cross-entropy
  (AWR) exclusively on server-confirmed ``succeeded`` outcomes. Failures stay
  negative via Q-loss and negative-margin pressure.
- Exact truncated BPTT with GRU hidden-state carry across 64-step chunks
  within each episode, resetting only at recorded episode boundaries.
- Strict time-and-episode holdout split, plus apples-to-apples ONNX holdout
  comparison against the currently served live model (``b26c89a3``).
"""
from __future__ import annotations

import argparse
import collections
import datetime
import gzip
import hashlib
import json
import math
import os
import random
import statistics
import time

import numpy as np
import torch
from torch import nn
import torch.nn.functional as F

from .export_onnx import OnnxWrapper
from .features import candidate_mask, encode_step, objective_idx
from .model import NeuralBrain
from .schema import (
    CANDIDATES, CANDIDATE_TO_IDX, NUMERIC_FEATURES, SCHEMA_VERSION,
    VOXEL_CHANNELS, VOXEL_DIMS, outcome_value,
)
from .voxel import compact_from_row, planes_from_compact

WINDOW_LEN = 64


def _iso(ts: float | None) -> str | None:
    if ts is None:
        return None
    return datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).isoformat()


def load_snapshot_episodes(data_dir: str) -> tuple[list[dict], dict]:
    """Load extracted real episode+outcome shards and encode features/voxels."""
    manifest = json.load(open(os.path.join(data_dir, "manifest.json")))
    episodes = []
    voxel_counts = collections.Counter()
    for shard in manifest["shards"]:
        path = os.path.join(data_dir, shard["file"])
        with gzip.open(path, "rt", encoding="utf-8") as fh:
            for ln in fh:
                ln = ln.strip()
                if not ln:
                    continue
                ep = json.loads(ln)
                raw_steps = ep.get("steps") or []
                if not raw_steps:
                    continue
                encoded_steps = []
                prev = None
                for r in raw_steps:
                    compact = compact_from_row(r)
                    voxel_counts["rows_total"] += 1
                    voxel_counts["rows_with_voxel" if compact is not None else "rows_without_voxel"] += 1
                    if compact is None:
                        prev = r
                        continue
                    outs = []
                    for o in (r.get("step_outcomes") or []):
                        ch = str(o.get("choice") or "")
                        if ch not in CANDIDATE_TO_IDX:
                            continue
                        st_s = str(o.get("status") or "")
                        rs_s = o.get("reason")
                        rew, oclass = outcome_value(
                            o.get("delta"), st_s, rs_s, ch, o.get("params"),
                        )
                        outs.append({
                            "choice": ch,
                            "choice_idx": CANDIDATE_TO_IDX[ch],
                            "status": st_s,
                            "reason": rs_s,
                            "outcome_class": oclass,
                            "reward": float(rew),
                            "intervention": str(o.get("intervention") or "unknown"),
                            "boosted": bool(o.get("boosted")),
                            "params": o.get("params"),
                        })
                    encoded_steps.append({
                        "ts": float(r.get("ts") or 0.0),
                        "seq": r.get("seq"),
                        "numeric": encode_step(r, prev),
                        "objective": objective_idx(r),
                        "mask": candidate_mask(r),
                        "voxel": compact,
                        "value": float(r.get("value") or 0.0),
                        "died60": float(r.get("died_60s") or 0.0),
                        "outcomes": [
                            float(r.get("out_health_loss") or 0.0) / 20.0,
                            float(r.get("out_food_loss") or 0.0) / 20.0,
                            float(r.get("out_campaign_steps") or 0.0),
                            float(r.get("out_useful_items") or 0.0),
                        ],
                        "active_choice_id": r.get("active_choice_id"),
                        "night": bool(r.get("night")),
                        "in_combat": bool(r.get("in_combat")),
                        "health": r.get("health"),
                        "hunger": r.get("hunger"),
                        "step_outcomes": outs,
                    })
                    prev = r
                if encoded_steps:
                    episodes.append({
                        "episode_id": ep["episode_id"],
                        "brain_epoch": ep["brain_epoch"],
                        "start_ts": float(encoded_steps[0]["ts"]),
                        "end_ts": float(encoded_steps[-1]["ts"]),
                        "steps": encoded_steps,
                    })
    episodes.sort(key=lambda e: (e["start_ts"], e["episode_id"]))
    return episodes, {"manifest": manifest, "voxel_counts": dict(voxel_counts)}


def split_by_time(episodes: list[dict], holdout_start_ts: float) -> tuple[list[dict], list[dict]]:
    """Strict time-and-episode holdout: no episode crosses the boundary."""
    train_eps = [ep for ep in episodes if ep["end_ts"] < holdout_start_ts]
    holdout_eps = [ep for ep in episodes if ep["start_ts"] >= holdout_start_ts]
    # Any episode straddling the boundary goes to holdout only if it starts >= cut;
    # otherwise drop straddling episode to guarantee strict time separation.
    straddling = [ep for ep in episodes if ep["start_ts"] < holdout_start_ts <= ep["end_ts"]]
    if straddling:
        print(f"note: {len(straddling)} boundary-straddling episode(s) placed strictly in train "
              f"only if before cut, excluded here for zero time overlap", flush=True)
    return train_eps, holdout_eps


def outcome_summary(episodes: list[dict]) -> dict:
    """Count outcomes per option, status class, and boosted intervention flag."""
    by_opt: dict[str, dict] = {}
    boosted_by_opt = collections.Counter()
    interventions = collections.Counter()
    total_outcomes = 0
    for ep in episodes:
        for st in ep["steps"]:
            for o in st["step_outcomes"]:
                total_outcomes += 1
                ch = o["choice"]
                rec = by_opt.setdefault(ch, {
                    "succeeded": 0, "superseded": 0, "hard_failed": 0, "fallback": 0,
                    "boosted_succeeded": 0, "boosted_failed": 0,
                })
                oc = o["outcome_class"]
                rec[oc] = rec.get(oc, 0) + 1
                interventions[(ch, oc, o["intervention"])] += 1
                if o["boosted"]:
                    if oc == "succeeded":
                        rec["boosted_succeeded"] += 1
                    else:
                        rec["boosted_failed"] += 1
                    boosted_by_opt[(ch, o["intervention"], oc)] += 1
    return {
        "episodes": len(episodes),
        "steps": sum(len(ep["steps"]) for ep in episodes),
        "start_utc": _iso(episodes[0]["start_ts"]) if episodes else None,
        "end_utc": _iso(episodes[-1]["end_ts"]) if episodes else None,
        "total_outcomes": total_outcomes,
        "by_option": dict(sorted(by_opt.items())),
        "boosted_breakdown": {f"{k[0]}|{k[1]}|{k[2]}": v for k, v in sorted(boosted_by_opt.items())},
    }


def compute_class_weights(train_eps: list[dict], alpha: float = 0.85,
                          w_floor: float = 0.05, w_cap: float = 6.0) -> tuple[dict[int, float], dict[int, float]]:
    """Tempered inverse-frequency weights from training-split outcomes only."""
    succ_counts = collections.Counter()
    fail_counts = collections.Counter()
    for ep in train_eps:
        for st in ep["steps"]:
            for o in st["step_outcomes"]:
                if o["outcome_class"] == "succeeded" and o["choice"] != "continue":
                    succ_counts[o["choice_idx"]] += 1
                elif o["outcome_class"] in ("hard_failed", "fallback"):
                    fail_counts[o["choice_idx"]] += 1
    succ_ref = statistics.median(succ_counts.values()) if succ_counts else 1.0
    w_succ = {}
    for ci, n in succ_counts.items():
        w_succ[ci] = max(w_floor, min(w_cap, (succ_ref / n) ** alpha))
    # Normalize mean weight across succeeded outcomes to 1.0 for LR stability.
    total_s = sum(succ_counts.values())
    if total_s > 0:
        mean_w = sum(w_succ[ci] * n for ci, n in succ_counts.items()) / total_s
        w_succ = {ci: w / mean_w for ci, w in w_succ.items()}

    fail_ref = statistics.median(fail_counts.values()) if fail_counts else 1.0
    w_fail = {}
    for ci, n in fail_counts.items():
        w_fail[ci] = max(0.15, min(3.0, (fail_ref / n) ** 0.5))
    total_f = sum(fail_counts.values())
    if total_f > 0:
        mean_f = sum(w_fail[ci] * n for ci, n in fail_counts.items()) / total_f
        w_fail = {ci: w / mean_f for ci, w in w_fail.items()}
    return w_succ, w_fail


def _collate_slice(batch_slices: list[list[dict]]):
    bsz = len(batch_slices)
    maxlen = max(len(s) for s in batch_slices)
    n_num = len(NUMERIC_FEATURES)
    numeric = np.zeros((bsz, maxlen, n_num), dtype=np.float32)
    objective = np.zeros((bsz, maxlen), dtype=np.int64)
    mask = np.zeros((bsz, maxlen, len(CANDIDATES)), dtype=np.float32)
    voxel = np.zeros((bsz, maxlen, VOXEL_CHANNELS, VOXEL_DIMS[1], VOXEL_DIMS[0], VOXEL_DIMS[2]),
                     dtype=np.float32)
    value = np.zeros((bsz, maxlen), dtype=np.float32)
    died = np.zeros((bsz, maxlen), dtype=np.float32)
    aux = np.zeros((bsz, maxlen, 4), dtype=np.float32)
    valid = np.zeros((bsz, maxlen), dtype=bool)
    outcome_items = []  # (b, t, choice_idx, reward, outcome_class)

    for b, sl in enumerate(batch_slices):
        for t, st in enumerate(sl):
            numeric[b, t] = st["numeric"]
            objective[b, t] = st["objective"]
            mask[b, t] = st["mask"]
            voxel[b, t] = planes_from_compact(st["voxel"])
            value[b, t] = max(-12.0, min(12.0, st["value"]))
            died[b, t] = st["died60"]
            aux[b, t] = st["outcomes"]
            valid[b, t] = True
            for o in st["step_outcomes"]:
                outcome_items.append((
                    b, t, o["choice_idx"], o["reward"], o["outcome_class"],
                    str(o.get("reason") or ""),
                ))
    return (
        torch.from_numpy(numeric),
        torch.from_numpy(objective),
        torch.from_numpy(mask),
        torch.from_numpy(voxel),
        torch.from_numpy(value),
        torch.from_numpy(died),
        torch.from_numpy(aux),
        torch.from_numpy(valid),
        outcome_items,
    )


def forward_chunk(model: NeuralBrain, numeric, objective, mask, voxel, hidden,
                  dropout_p: float = 0.0):
    bsz, steps = numeric.shape[0], numeric.shape[1]
    x = model.encode_step(
        numeric.reshape(bsz * steps, -1),
        objective.reshape(bsz * steps),
        mask.reshape(bsz * steps, -1),
        voxel.reshape(bsz * steps, *voxel.shape[2:]),
    ).reshape(bsz, steps, -1)
    if dropout_p > 0.0 and model.training:
        x = F.dropout(x, p=dropout_p, training=True)
    out, new_hidden = model.gru(x, hidden)
    if dropout_p > 0.0 and model.training:
        out = F.dropout(out, p=dropout_p, training=True)
    return (
        model.policy_head(out),
        model.value_head(out).squeeze(-1),
        model.outcome_head(out),
        new_hidden,
    )


def train_model(train_eps: list[dict], args: argparse.Namespace) -> tuple[NeuralBrain, dict]:
    torch.manual_seed(args.seed)
    random.seed(args.seed)
    np.random.seed(args.seed)

    model = NeuralBrain(hidden=args.hidden)
    warm_info = None
    if args.warm_start:
        ckpt = torch.load(args.warm_start, map_location="cpu", weights_only=False)
        if int(ckpt.get("hidden", args.hidden)) != args.hidden:
            raise ValueError(f"warm-start hidden mismatch: {ckpt.get('hidden')} vs {args.hidden}")
        model.load_state_dict(ckpt["state_dict"], strict=True)
        warm_info = {
            "path": args.warm_start,
            "sha256": hashlib.sha256(open(args.warm_start, "rb").read()).hexdigest(),
        }
        print(f"warm-started from {args.warm_start} ({warm_info['sha256'][:12]})", flush=True)

    w_succ, w_fail = compute_class_weights(
        train_eps, alpha=args.balance_alpha, w_floor=args.balance_floor, w_cap=args.balance_cap,
    )
    print("w_succ:", {CANDIDATES[k]: round(v, 3) for k, v in sorted(w_succ.items())}, flush=True)
    print("w_fail:", {CANDIDATES[k]: round(v, 3) for k, v in sorted(w_fail.items())}, flush=True)

    opt = torch.optim.AdamW(model.parameters(), lr=args.lr, weight_decay=args.weight_decay)
    scheduler = torch.optim.lr_scheduler.CosineAnnealingLR(opt, T_max=max(1, args.epochs), eta_min=args.lr * 0.1)

    # Identify episodes that carry rare/target successes so we can also do a
    # mild outcome-focused replay pass with full episode GRU carry.
    rare_eps = [
        ep for ep in train_eps
        if any(
            o["outcome_class"] == "succeeded" and o["choice"] in (
                "craft", "sleep_in_bed", "place_bed", "eat", "heal",
                "gather_wood", "forage_food", "explore", "follow_route",
                "rest", "hide", "collect_drops",
            )
            for st in ep["steps"] for o in st["step_outcomes"]
        )
    ]
    print(f"train episodes={len(train_eps)}, rare-success episodes={len(rare_eps)}", flush=True)

    history = []
    for epoch in range(args.epochs):
        t0 = time.perf_counter()
        model.train()
        ep_pool = list(train_eps) + rare_eps * args.rare_ep_repeats
        random.shuffle(ep_pool)
        tot_loss = tot_q = tot_awr = tot_neg = tot_aux = 0.0
        n_chunks = 0
        n_succ_seen = n_fail_seen = 0

        for start_i in range(0, len(ep_pool), args.batch_size):
            batch_eps = ep_pool[start_i:start_i + args.batch_size]
            max_ep_len = max(len(ep["steps"]) for ep in batch_eps)
            bsz = len(batch_eps)
            hidden = torch.zeros(1, bsz, args.hidden, dtype=torch.float32)

            for offset in range(0, max_ep_len, WINDOW_LEN):
                active_idx = [i for i, ep in enumerate(batch_eps) if offset < len(ep["steps"])]
                if not active_idx:
                    break
                slices = [batch_eps[i]["steps"][offset:offset + WINDOW_LEN] for i in active_idx]
                h_in = hidden[:, active_idx, :].contiguous()
                (numeric, objective, mask, voxel, val_t, died_t, aux_t, valid, outcome_items) = (
                    _collate_slice(slices)
                )
                logits, values, outcomes, h_out = forward_chunk(
                    model, numeric, objective, mask, voxel, h_in, dropout_p=args.dropout,
                )
                hidden[:, active_idx, :] = h_out.detach()

                loss_v = F.smooth_l1_loss(values[valid], val_t[valid])
                loss_d = F.binary_cross_entropy_with_logits(outcomes[..., 0][valid], died_t[valid])
                loss_o = F.smooth_l1_loss(outcomes[..., 1:][valid], aux_t[valid])
                loss_reg = (logits[valid] ** 2).mean()

                loss_q = torch.tensor(0.0)
                loss_awr = torch.tensor(0.0)
                loss_neg = torch.tensor(0.0)

                if outcome_items:
                    q_terms = []
                    q_weights = []
                    awr_terms = []
                    awr_weights = []
                    neg_terms = []
                    neg_weights = []

                    for b, t, ci, rew, oclass, reason_s in outcome_items:
                        pred_logit = logits[b, t, ci]
                        target_t = torch.tensor(rew, dtype=torch.float32)
                        if oclass == "succeeded" and ci != CANDIDATE_TO_IDX["continue"]:
                            n_succ_seen += 1
                            w = w_succ.get(ci, 1.0)
                            q_terms.append(F.smooth_l1_loss(pred_logit, target_t))
                            q_weights.append(w)

                            # Masked offered-candidate cross-entropy (AWR) on real successes only.
                            step_logits = logits[b, t].masked_fill(mask[b, t] <= 0, -1e9)
                            ce = F.cross_entropy(step_logits.unsqueeze(0), torch.tensor([ci], dtype=torch.long))
                            adv_mult = math.exp(max(-1.0, min(2.0, (rew - 1.0) / args.awr_beta)))
                            awr_terms.append(ce)
                            awr_weights.append(w * adv_mult)
                        elif oclass in ("hard_failed", "fallback"):
                            n_fail_seen += 1
                            # no_means is an unobservable missing-food client offer
                            # (live_features.has_food omits mutton/pork/berries);
                            # keep it negative with gentle weight so it does not
                            # suppress valid heal picks when hurt.
                            if reason_s == "no_means":
                                wf = args.no_means_weight
                            else:
                                wf = args.fail_weight * w_fail.get(ci, 1.0)
                            q_terms.append(F.smooth_l1_loss(pred_logit, target_t))
                            q_weights.append(wf)
                            neg_terms.append(F.softplus(pred_logit + 0.5))
                            neg_weights.append(wf)
                        elif oclass == "superseded":
                            n_fail_seen += 1
                            ws = args.superseded_weight
                            q_terms.append(F.smooth_l1_loss(pred_logit, target_t))
                            q_weights.append(ws)

                    # Use a fixed denominator floor (not pure qw.sum()) so chunks
                    # containing only superseded or no_means failures do not get
                    # inflated to full 1.0 gradient weight.
                    denom = float(max(args.batch_size, len(outcome_items)))
                    if q_terms:
                        qt = torch.stack(q_terms)
                        qw = torch.tensor(q_weights, dtype=torch.float32)
                        loss_q = (qt * qw).sum() / max(denom, float(qw.sum().item()))
                    if awr_terms:
                        at = torch.stack(awr_terms)
                        aw = torch.tensor(awr_weights, dtype=torch.float32)
                        loss_awr = (at * aw).sum() / max(denom, float(aw.sum().item()))
                    if neg_terms:
                        nt = torch.stack(neg_terms)
                        nw = torch.tensor(neg_weights, dtype=torch.float32)
                        loss_neg = (nt * nw).sum() / max(denom, float(nw.sum().item()))

                loss = (
                    args.q_weight * loss_q
                    + args.awr_weight * loss_awr
                    + args.neg_weight * loss_neg
                    + 0.3 * loss_v
                    + 0.4 * loss_d
                    + 0.2 * loss_o
                    + args.logit_reg * loss_reg
                )
                opt.zero_grad()
                loss.backward()
                torch.nn.utils.clip_grad_norm_(model.parameters(), 2.0)
                opt.step()

                tot_loss += float(loss)
                tot_q += float(loss_q)
                tot_awr += float(loss_awr)
                tot_neg += float(loss_neg)
                tot_aux += float(0.3 * loss_v + 0.4 * loss_d + 0.2 * loss_o)
                n_chunks += 1

        scheduler.step()
        dt = time.perf_counter() - t0
        row = {
            "epoch": epoch,
            "seconds": round(dt, 1),
            "chunks": n_chunks,
            "succ_seen": n_succ_seen,
            "fail_seen": n_fail_seen,
            "loss": round(tot_loss / max(1, n_chunks), 4),
            "loss_q": round(tot_q / max(1, n_chunks), 4),
            "loss_awr": round(tot_awr / max(1, n_chunks), 4),
            "loss_neg": round(tot_neg / max(1, n_chunks), 4),
            "loss_aux": round(tot_aux / max(1, n_chunks), 4),
        }
        history.append(row)
        print(json.dumps(row), flush=True)

    return model, {
        "warm_start": warm_info,
        "w_succ": {CANDIDATES[k]: round(v, 4) for k, v in sorted(w_succ.items())},
        "w_fail": {CANDIDATES[k]: round(v, 4) for k, v in sorted(w_fail.items())},
        "history": history,
    }


def export_and_verify_onnx(model: NeuralBrain, holdout_eps: list[dict], out_dir: str,
                           threads: int, trainer_commit: str,
                           outcome_count: int, outcome_date_range: str,
                           voxel_counts: dict, train_steps: int) -> tuple[str, dict, dict]:
    import onnxruntime as ort

    os.makedirs(out_dir, exist_ok=True)
    pt_path = os.path.join(out_dir, "neural_brain.pt")
    torch.save({"state_dict": model.state_dict(), "hidden": model.hidden}, pt_path)

    model.eval()
    hidden = model.hidden
    voxel_shape = (1, VOXEL_CHANNELS, VOXEL_DIMS[1], VOXEL_DIMS[0], VOXEL_DIMS[2])
    dummy = (
        torch.zeros(1, len(NUMERIC_FEATURES)),
        torch.zeros(1, dtype=torch.long),
        torch.ones(1, len(CANDIDATES)),
        torch.zeros(1, 1, hidden),
        torch.zeros(voxel_shape),
    )
    onnx_path = os.path.join(out_dir, "neural_brain.onnx")
    torch.onnx.export(
        OnnxWrapper(model), dummy, onnx_path,
        input_names=["numeric", "objective", "candidate_mask", "hidden", "voxel"],
        output_names=["policy_logits", "value", "outcomes", "new_hidden"],
        dynamic_axes={
            "numeric": {0: "batch"}, "objective": {0: "batch"},
            "candidate_mask": {0: "batch"}, "hidden": {0: "batch"},
            "voxel": {0: "batch"},
            "policy_logits": {0: "batch"}, "value": {0: "batch"},
            "outcomes": {0: "batch"}, "new_hidden": {0: "batch"},
        },
        opset_version=17, dynamo=False,
    )

    opts = ort.SessionOptions()
    opts.intra_op_num_threads = threads
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(onnx_path, sess_options=opts, providers=["CPUExecutionProvider"])

    max_logit_diff = max_value_diff = 0.0
    agree = total = 0
    latencies = []
    with torch.no_grad():
        for ep in holdout_eps[:20]:
            h_t = torch.zeros(1, 1, hidden, dtype=torch.float32)
            h_o = np.zeros((1, 1, hidden), dtype=np.float32)
            for st in ep["steps"]:
                num = np.asarray([st["numeric"]], dtype=np.float32)
                obj = np.asarray([st["objective"]], dtype=np.int64)
                msk = np.asarray([st["mask"]], dtype=np.float32)
                vox = planes_from_compact(st["voxel"])[None, ...]
                out = model(
                    torch.from_numpy(num), torch.from_numpy(obj),
                    torch.from_numpy(msk), torch.from_numpy(vox), h_t,
                )
                h_t = out["hidden"]
                t0 = time.perf_counter()
                logits_o, value_o, _out_o, h_o = sess.run(
                    None,
                    {"numeric": num, "objective": obj, "candidate_mask": msk,
                     "hidden": h_o, "voxel": vox},
                )
                latencies.append(time.perf_counter() - t0)
                logits_t = out["policy_logits"].numpy()
                max_logit_diff = max(max_logit_diff, float(np.max(np.abs(logits_o - logits_t))))
                max_value_diff = max(max_value_diff, float(abs(float(value_o[0]) - float(out["value"][0]))))
                mt = logits_t[0].copy(); mt[msk[0] <= 0] = -1e9
                mo = logits_o[0].copy(); mo[msk[0] <= 0] = -1e9
                agree += int(int(np.argmax(mo)) == int(np.argmax(mt)))
                total += 1
    latencies.sort()
    onnx_sha = hashlib.sha256(open(onnx_path, "rb").read()).hexdigest()
    pt_sha = hashlib.sha256(open(pt_path, "rb").read()).hexdigest()
    onnx_check = {
        "onnx_sha256": onnx_sha,
        "pytorch_sha256": pt_sha,
        "steps_checked": total,
        "action_agreement": agree / total if total else 0.0,
        "actions_agreeing": agree,
        "max_abs_policy_logit_diff": max_logit_diff,
        "max_abs_value_diff": max_value_diff,
        "latency_batch1_threads": threads,
        "latency_ms_per_step_mean": sum(latencies) / len(latencies) * 1000 if latencies else None,
        "latency_ms_per_step_p50": latencies[len(latencies) // 2] * 1000 if latencies else None,
        "latency_ms_per_step_p95": latencies[int(len(latencies) * 0.95)] * 1000 if latencies else None,
        "trajectories": "real held-out episodes, exact episode GRU carry, no synthetic inputs",
    }
    with open(os.path.join(out_dir, "onnx_check.json"), "w") as fh:
        json.dump(onnx_check, fh, indent=1)

    metadata = {
        "name": "menu-v2-voxel · outcome-weighted 3D CNN",
        "sha256": onnx_sha,
        "trained_at": time.time(),
        "outcome_count": outcome_count,
        "outcome_date_range": outcome_date_range,
        "trainer_commit": trainer_commit,
        "schema_version": SCHEMA_VERSION,
        "voxel": {
            "dims": list(VOXEL_DIMS),
            "channels": VOXEL_CHANNELS,
            "class_count": VOXEL_CHANNELS - 4,
            "planes": "one-hot classes, guard, solid, threats, nearby_players",
        },
        "inputs": ["numeric", "objective", "candidate_mask", "hidden", "voxel"],
        "outputs": ["policy_logits", "value", "outcomes", "new_hidden"],
        "voxel_counts": voxel_counts,
        "train_steps": train_steps,
    }
    with open(os.path.join(out_dir, "model_metadata.json"), "w") as fh:
        json.dump(metadata, fh, indent=1)
    with open(os.path.join(out_dir, "model.sha256"), "w") as fh:
        fh.write(f"{onnx_sha}  neural_brain.onnx\n")
    return onnx_path, onnx_check, metadata


def eval_onnx_on_episodes(onnx_path: str, episodes: list[dict], hidden: int = 128,
                          threads: int = 2) -> dict:
    """Evaluate an ONNX model on real episodes with exact live GRU carry."""
    import onnxruntime as ort

    opts = ort.SessionOptions()
    opts.intra_op_num_threads = threads
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(onnx_path, sess_options=opts, providers=["CPUExecutionProvider"])
    cont_i = CANDIDATE_TO_IDX["continue"]

    succ_stats = collections.defaultdict(lambda: {
        "n": 0, "rank1_non_continue": 0, "rank1_all_offered": 0,
        "rank_sum_nc": 0.0, "rank_sum_all": 0.0, "logit_sum": 0.0,
    })
    fail_stats = collections.defaultdict(lambda: {
        "n": 0, "rank1_non_continue": 0, "logit_sum": 0.0, "neg_frac": 0,
    })
    pick_all = collections.Counter()
    pick_nc_idle = collections.Counter()
    pick_nc_all = collections.Counter()
    offered_counts = collections.Counter()
    pick_when_offered_nc = collections.Counter()
    val_se = 0.0
    brier = 0.0
    total_steps = 0

    for ep in episodes:
        h = np.zeros((1, 1, hidden), dtype=np.float32)
        for st in ep["steps"]:
            num = np.asarray([st["numeric"]], dtype=np.float32)
            obj = np.asarray([st["objective"]], dtype=np.int64)
            msk = np.asarray([st["mask"]], dtype=np.float32)
            vox = planes_from_compact(st["voxel"])[None, ...]
            logits_o, value_o, out_o, h = sess.run(
                None,
                {"numeric": num, "objective": obj, "candidate_mask": msk,
                 "hidden": h, "voxel": vox},
            )
            logits = logits_o[0]
            offered = msk[0] > 0
            if not np.any(offered):
                offered = np.ones(len(CANDIDATES), dtype=bool)
            # Rank all offered
            masked_all = np.where(offered, logits, -1e9)
            best_all = int(np.argmax(masked_all))
            pick_all[CANDIDATES[best_all]] += 1
            # Rank non-continue offered (exact server.py::_neural_choice rule when idle)
            offered_nc = offered.copy()
            offered_nc[cont_i] = False
            if np.any(offered_nc):
                masked_nc = np.where(offered_nc, logits, -1e9)
                best_nc = int(np.argmax(masked_nc))
            else:
                masked_nc = masked_all
                best_nc = best_all
            pick_nc_all[CANDIDATES[best_nc]] += 1
            if st["active_choice_id"] is None:
                pick_nc_idle[CANDIDATES[best_nc]] += 1
            for ci in range(len(CANDIDATES)):
                if offered[ci]:
                    offered_counts[CANDIDATES[ci]] += 1
            pick_when_offered_nc[CANDIDATES[best_nc]] += 1

            total_steps += 1
            val_se += (float(value_o[0]) - st["value"]) ** 2
            p_die = 1.0 / (1.0 + math.exp(-max(-30.0, min(30.0, float(out_o[0, 0])))))
            brier += (p_die - st["died60"]) ** 2

            for o in st["step_outcomes"]:
                ci = o["choice_idx"]
                ch = o["choice"]
                sc = float(logits[ci])
                if o["outcome_class"] == "succeeded":
                    rec = succ_stats[ch]
                    rec["n"] += 1
                    rec["logit_sum"] += sc
                    # 1-indexed rank (1 = highest)
                    r_all = 1 + int(np.sum((masked_all > sc) & offered))
                    r_nc = 1 + int(np.sum((masked_nc > sc) & offered_nc)) if ci != cont_i else r_all
                    rec["rank_sum_all"] += r_all
                    rec["rank_sum_nc"] += r_nc
                    if best_all == ci:
                        rec["rank1_all_offered"] += 1
                    if best_nc == ci:
                        rec["rank1_non_continue"] += 1
                elif o["outcome_class"] in ("hard_failed", "fallback"):
                    rec = fail_stats[ch]
                    rec["n"] += 1
                    rec["logit_sum"] += sc
                    if sc < 0.0:
                        rec["neg_frac"] += 1
                    if best_nc == ci:
                        rec["rank1_non_continue"] += 1

    succ_out = {}
    for ch, r in sorted(succ_stats.items()):
        n = r["n"]
        succ_out[ch] = {
            "n": n,
            "rank1_non_continue": r["rank1_non_continue"],
            "rank1_non_continue_rate": round(r["rank1_non_continue"] / n, 4) if n else None,
            "rank1_all_offered": r["rank1_all_offered"],
            "rank1_all_offered_rate": round(r["rank1_all_offered"] / n, 4) if n else None,
            "mean_rank_nc": round(r["rank_sum_nc"] / n, 2) if n else None,
            "mean_rank_all": round(r["rank_sum_all"] / n, 2) if n else None,
            "mean_logit": round(r["logit_sum"] / n, 3) if n else None,
        }
    fail_out = {}
    for ch, r in sorted(fail_stats.items()):
        n = r["n"]
        fail_out[ch] = {
            "n": n,
            "mean_logit": round(r["logit_sum"] / n, 3) if n else None,
            "negative_logit_rate": round(r["neg_frac"] / n, 4) if n else None,
            "rank1_non_continue": r["rank1_non_continue"],
        }
    return {
        "onnx_sha256": hashlib.sha256(open(onnx_path, "rb").read()).hexdigest(),
        "steps": total_steps,
        "value_mse": round(val_se / max(1, total_steps), 4),
        "death60_brier": round(brier / max(1, total_steps), 5),
        "succeeded_states": succ_out,
        "hard_failed_states": fail_out,
        "pick_distribution_all_offered": dict(pick_all.most_common()),
        "pick_distribution_non_continue_all_steps": dict(pick_nc_all.most_common()),
        "pick_distribution_non_continue_idle_steps": dict(pick_nc_idle.most_common()),
        "offered_counts": dict(offered_counts),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", required=True, help="extracted snapshot directory from extract_snapshot.py")
    ap.add_argument("--out", required=True, help="output directory for model, onnx and evaluation")
    ap.add_argument("--baseline-onnx", default=None, help="currently served live ONNX (b26c89a3) for holdout comparison")
    ap.add_argument("--warm-start", default=None, help="optional PyTorch checkpoint to warm-start from")
    ap.add_argument("--holdout-start-ts", type=float, default=1798180951.0,
                    help="UTC epoch cut for strict time-and-episode holdout (default: 2026-12-25T06:42:31Z)")
    ap.add_argument("--epochs", type=int, default=5)
    ap.add_argument("--batch-size", type=int, default=8)
    ap.add_argument("--hidden", type=int, default=128)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--lr", type=float, default=1e-3)
    ap.add_argument("--weight-decay", type=float, default=1e-2)
    ap.add_argument("--dropout", type=float, default=0.2)
    ap.add_argument("--balance-alpha", type=float, default=0.65)
    ap.add_argument("--balance-floor", type=float, default=0.12)
    ap.add_argument("--balance-cap", type=float, default=5.0)
    ap.add_argument("--awr-beta", type=float, default=1.0)
    ap.add_argument("--q-weight", type=float, default=1.5)
    ap.add_argument("--awr-weight", type=float, default=1.5)
    ap.add_argument("--neg-weight", type=float, default=0.5)
    ap.add_argument("--fail-weight", type=float, default=1.0)
    ap.add_argument("--no-means-weight", type=float, default=0.05)
    ap.add_argument("--superseded-weight", type=float, default=0.05)
    ap.add_argument("--logit-reg", type=float, default=2e-3)
    ap.add_argument("--rare-ep-repeats", type=int, default=1)
    ap.add_argument("--threads", type=int, default=4)
    ap.add_argument("--ort-threads", type=int, default=2)
    ap.add_argument("--trainer-commit", default="")
    args = ap.parse_args()

    torch.set_num_threads(args.threads)
    try:
        torch.set_num_interop_threads(1)
    except RuntimeError:
        pass

    print(f"Loading extracted real episodes from {args.data}...", flush=True)
    episodes, meta = load_snapshot_episodes(args.data)
    train_eps, holdout_eps = split_by_time(episodes, args.holdout_start_ts)
    train_sum = outcome_summary(train_eps)
    holdout_sum = outcome_summary(holdout_eps)
    print(f"Split at {_iso(args.holdout_start_ts)}:", flush=True)
    print("  TRAIN:", json.dumps({k: train_sum[k] for k in ("episodes", "steps", "start_utc", "end_utc", "total_outcomes")}), flush=True)
    print("  HOLDOUT:", json.dumps({k: holdout_sum[k] for k in ("episodes", "steps", "start_utc", "end_utc", "total_outcomes")}), flush=True)

    model, train_info = train_model(train_eps, args)

    utc_range = meta["manifest"].get("utc_range") or {}
    date_range = f"{utc_range.get('min_utc', '')}..{utc_range.get('max_utc', '')}"
    onnx_path, onnx_check, model_meta = export_and_verify_onnx(
        model, holdout_eps, args.out, threads=args.ort_threads,
        trainer_commit=args.trainer_commit or os.environ.get("VOXEL_TRAINER_COMMIT", ""),
        outcome_count=train_sum["total_outcomes"],
        outcome_date_range=date_range,
        voxel_counts=meta["voxel_counts"],
        train_steps=train_sum["steps"],
    )
    print("ONNX check:", json.dumps(onnx_check, indent=1), flush=True)

    print("Evaluating candidate ONNX on strict holdout...", flush=True)
    cand_holdout = eval_onnx_on_episodes(onnx_path, holdout_eps, hidden=args.hidden, threads=args.ort_threads)
    cand_train = eval_onnx_on_episodes(onnx_path, train_eps, hidden=args.hidden, threads=args.ort_threads)
    base_holdout = None
    if args.baseline_onnx and os.path.exists(args.baseline_onnx):
        print(f"Evaluating baseline ONNX {args.baseline_onnx} on strict holdout...", flush=True)
        base_holdout = eval_onnx_on_episodes(args.baseline_onnx, holdout_eps, hidden=args.hidden, threads=args.ort_threads)

    report = {
        "generated_utc": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "data_utc_range": utc_range,
        "holdout_start_ts": args.holdout_start_ts,
        "holdout_start_utc": _iso(args.holdout_start_ts),
        "hyperparams": vars(args),
        "train_summary": train_sum,
        "holdout_summary": holdout_sum,
        "training": train_info,
        "onnx_check": onnx_check,
        "model_metadata": model_meta,
        "holdout_candidate": cand_holdout,
        "holdout_baseline_b26c89a3": base_holdout,
        "train_candidate_info_only": {
            "succeeded_states": cand_train["succeeded_states"],
            "hard_failed_states": cand_train["hard_failed_states"],
        },
    }
    with open(os.path.join(args.out, "eval_report.json"), "w") as fh:
        json.dump(report, fh, indent=1)

    print("\n=== HOLDOUT COMPARISON (candidate vs b26c89a3) ===")
    focus = ("craft", "mine", "place_bed", "sleep_in_bed", "flee", "eat", "heal",
             "gather_wood", "hunt_animals", "go_home", "explore", "follow_route", "rest", "forage_food", "hide")
    for ch in focus:
        c = cand_holdout["succeeded_states"].get(ch)
        b = base_holdout["succeeded_states"].get(ch) if base_holdout else None
        if c or b or ch in ("craft", "mine", "place_bed", "sleep_in_bed", "flee", "eat", "heal"):
            n = (c or {}).get("n", 0)
            c_nc = f"{c['rank1_non_continue']}/{n} ({c['rank1_non_continue_rate']:.2f})" if c else "0/0"
            c_all = f"{c['rank1_all_offered']}/{n} ({c['rank1_all_offered_rate']:.2f})" if c else "0/0"
            b_nc = f"{b['rank1_non_continue']}/{n} ({b['rank1_non_continue_rate']:.2f})" if b else "0/0"
            b_all = f"{b['rank1_all_offered']}/{n} ({b['rank1_all_offered_rate']:.2f})" if b else "0/0"
            c_l = c["mean_logit"] if c else None
            b_l = b["mean_logit"] if b else None
            print(f"  {ch:14s} n={n:3d} | cand NC={c_nc:14s} ALL={c_all:14s} logit={str(c_l):>6s} | b26 NC={b_nc:14s} ALL={b_all:14s} logit={str(b_l):>6s}")

    print("\nHoldout non-continue pick spread (idle steps) — candidate:",
          cand_holdout["pick_distribution_non_continue_idle_steps"])
    if base_holdout:
        print("Holdout non-continue pick spread (idle steps) — b26c89a3:",
              base_holdout["pick_distribution_non_continue_idle_steps"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
