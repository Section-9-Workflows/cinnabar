"""Train and evaluate the neural brain on real archived episodes.

Split is time-separated and episode-separated: episodes are ordered by
start time, the latest episodes form the test set, and no episode appears
in more than one split. Baselines are the served table model r6 and a
constant (train-majority action / train-mean value / train death rate).
No synthetic data is used anywhere.

Two phases share the same data, split, model and windowing:

* ``--phase bc`` (default) is behaviour-cloning pretraining. Policy loss is
  cross-entropy on proven executed actions from verified demonstration
  episodes only, with balanced window sampling that keeps rare skills.
* ``--phase awr`` is cautious offline improvement. It re-weights the same
  real executed actions by their advantage against a batch-mean value
  baseline computed from real logged outcomes, with a conservative clip. It
  never clones unlabelled self-play and never invents outcomes.

Windows are contiguous within an episode. Callers carry GRU hidden state
from the previous window and reset only at an episode boundary. Entry
points: ``python -m neural_brain.train`` (single process) and
``python -m neural_brain.train --ray --workers N`` (Ray Train, CPU, Gloo).
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import math
import os
import random

import numpy as np
import torch
from torch import nn
from torch.utils.data import DataLoader, Dataset, WeightedRandomSampler

from .conditioning import (DOMAIN_HEADLESS, MISSING_MASK_FIELDS, PARAM_FIELDS,
                           TASK_FIELDS)
from .features import candidate_mask, encode_step, objective_idx
from .model import NeuralBrain
from .schema import CANDIDATES, VOXEL_CHANNELS, VOXEL_DIMS, candidate_idx
from .sequence import (WINDOW_LEN, attach_conditioning, episode_windows,
                       window_weights)
from .table_baseline import TableModel
from .voxel import compact_from_row, planes_from_compact

MAX_LEN = WINDOW_LEN


def _num(v):
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) else None


def filter_voxel_episodes(episodes: list[dict], require: bool = True) -> list[dict]:
    """Keep every real recorded observation, with an explicit voxel mask.

    ``require`` is kept for compatibility with existing cycle entry points.
    Contract v3 section 2.5: missing voxels zero the voxel branch inputs and
    set ``missing_mask.voxel = 1``. Historical rows are no longer dropped;
    no voxel grid is ever generated for a row that lacks one.
    """
    return attach_conditioning(episodes)


def load_outcomes(data_dir: str, weight: float = 3.0,
                  exclude_reasons: frozenset[str] = frozenset(),
                  require_voxel: bool = True) -> list[dict]:
    """Load real outcome-record parquet shards as encoded episode steps."""
    import pyarrow.parquet as pq
    manifest_path = os.path.join(data_dir, "manifest.json")
    if not os.path.exists(manifest_path):
        return []
    manifest = json.load(open(manifest_path))
    rows = []
    for shard in manifest["shards"]:
        if shard.get("parquet"):
            rows.extend(pq.read_table(os.path.join(data_dir, shard["parquet"])).to_pylist())
    if exclude_reasons:
        before = len(rows)
        rows = [r for r in rows if str(r.get("reason") or "") not in exclude_reasons]
        print(f"excluded {before - len(rows)} artificial client-failure outcome rows "
              f"({sorted(exclude_reasons)})", flush=True)
    rows.sort(key=lambda r: (r.get("ts") or 0.0, r.get("seq") or 0))
    episodes: dict[str, list[dict]] = collections.defaultdict(list)
    ep_idx = 0
    prev_session = None
    prev_ts = None
    prev_seq = None
    for r in rows:
        session = str(r.get("session") or "unknown")
        ts = _num(r.get("ts"))
        seq = r.get("seq")
        new_ep = (session != prev_session
                  or (prev_ts is not None and ts is not None and ts - prev_ts > 10.0)
                  or (isinstance(seq, int) and isinstance(prev_seq, int) and seq - prev_seq > 10))
        if new_ep:
            ep_idx += 1
        episodes[f"{session}:o{ep_idx}"].append(r)
        prev_session, prev_ts, prev_seq = session, ts, seq
    out = []
    for ep_id, ep_rows in episodes.items():
        ep_rows.sort(key=lambda r: (r.get("ts") or 0.0, r.get("seq") or 0))
        encoded = []
        for r in ep_rows:
            encoded.append(_encode_raw_row(r, None))
            encoded[-1]["weight"] = weight
            if encoded[-1]["reward"] is not None:
                encoded[-1]["value"] = encoded[-1]["reward"]
        if encoded:
            out.append({"id": ep_id, "start": min((r.get("ts") or 0) for r in ep_rows), "steps": encoded})
    out.sort(key=lambda e: e["start"])
    return filter_voxel_episodes(out, require_voxel)


TABLE_ROW_KEYS = (
    "action_source", "candidates_json", "executed_action", "campaign_json",
    "inventory_json", "players_online_json", "night", "storm", "health",
    "armed", "dist_spawn", "hunger", "has_food", "has_tool", "shelter_closed",
    "goal", "task", "active_choice", "item_counts", "recipe_prerequisites",
    "episode_id", "episode_boundary", "confirmed_outcome", "intervention",
    "threats", "last_damage_amount", "executed_params", "params",
)


PARQUET_COLUMNS = (
    "episode_id", "step_in_episode", "ts", "health", "hunger",
    "pos_x", "pos_y", "pos_z", "night", "storm", "shelter_closed",
    "progress_age_seconds", "players_online_count", "other_players_count",
    "players_online_json", "objective", "campaign_json", "inv_total",
    "inv_types", "inv_useful_types", "has_food", "has_tool", "armed",
    "inventory_json", "last_damage_amount", "dist_spawn", "dist_home",
    "candidates_json", "executed_action", "action_source", "died_60s",
    "out_health_loss", "out_food_loss", "out_campaign_steps", "out_useful_items",
    "value", "outcome_reward",
    "time_of_day", "dusk_near", "after_dawn", "seconds_until_dusk",
    "threats_json", "nearby_players_count", "in_combat",
    "nearby_resources_json", "bed_distance", "bed_occupied", "menu_version",
    "active_choice_elapsed", "active_choice_progress",
    "voxel_json", "nearby_players_json", "goal_json", "task_json",
    "missing_mask_json", "episode_boundary", "confirmed_outcome_json",
    "intervention_json", "item_counts_json", "recipe_prerequisites_json",
    "executed_params_json", "params_json", "active_choice_json",
)


def _columns_for(pq, path: str) -> list[str]:
    available = set(pq.read_schema(path).names)
    return [c for c in PARQUET_COLUMNS if c in available]


VOXEL_COUNTS: collections.Counter = collections.Counter()


def _json_field(row: dict, key: str, default):
    raw = row.get(key)
    if raw is None:
        return default
    if isinstance(raw, (dict, list)):
        return raw
    try:
        return json.loads(raw)
    except (TypeError, ValueError):
        return default


def _encode_raw_row(r: dict, prev: dict | None) -> dict:
    compact = compact_from_row(r)
    VOXEL_COUNTS["rows_total"] += 1
    VOXEL_COUNTS["rows_with_voxel" if compact is not None else "rows_without_voxel"] += 1
    row = {k: r.get(k) for k in TABLE_ROW_KEYS}
    for target, column in (("goal", "goal_json"), ("task", "task_json"),
                           ("active_choice", "active_choice_json"),
                           ("confirmed_outcome", "confirmed_outcome_json"),
                           ("intervention", "intervention_json"),
                           ("item_counts", "item_counts_json"),
                           ("recipe_prerequisites", "recipe_prerequisites_json"),
                           ("executed_params", "executed_params_json"),
                           ("params", "params_json")):
        parsed = _json_field(r, column, None)
        if parsed is not None:
            row[target] = parsed
    mask = _json_field(r, "missing_mask_json", None)
    if isinstance(mask, dict):
        row["missing_mask"] = mask
    return {
        "numeric": encode_step(r, prev), "objective": objective_idx(r),
        "mask": candidate_mask(r), "voxel": compact, "voxel_valid": compact is not None,
        "row": row,
        "executed": candidate_idx(r["executed_action"]) if r.get("executed_action") else -1,
        "reward": _num(r.get("outcome_reward")),
        "value": float(r.get("value") or 0.0),
        "died60": float(r.get("died_60s") or 0),
        "weight": 1.0,
        "episode_boundary": bool(r.get("episode_boundary")),
        "outcomes": [float(r.get("out_health_loss") or 0) / 20.0,
                     float(r.get("out_food_loss") or 0) / 20.0,
                     float(r.get("out_campaign_steps") or 0),
                     float(r.get("out_useful_items") or 0)],
        "intervention": row.get("intervention"),
    }


def _encode_episode_rows(ep_id: str, ep_rows: list[dict]) -> dict:
    ep_rows.sort(key=lambda r: (r.get("step_in_episode") or 0, r.get("ts") or 0))
    encoded = []
    prev = None
    for r in ep_rows:
        encoded.append(_encode_raw_row(r, prev))
        prev = r
    return {"id": ep_id, "start": min((r.get("ts") or 0) for r in ep_rows),
            "episode_id": ep_id, "steps": encoded}


def load_episodes(data_dir: str, require_voxel: bool = True) -> list[dict]:
    import pyarrow.parquet as pq
    manifest = json.load(open(os.path.join(data_dir, "manifest.json")))
    episodes: dict[str, list[dict]] = collections.defaultdict(list)
    for shard in manifest["shards"]:
        if not shard.get("parquet"):
            continue
        path = os.path.join(data_dir, shard["parquet"])
        table = pq.read_table(path, columns=_columns_for(pq, path))
        for r in table.to_pylist():
            episodes[r["episode_id"]].append(r)
        del table
    out = [_encode_episode_rows(ep_id, ep_rows) for ep_id, ep_rows in episodes.items()]
    episodes.clear()
    out.sort(key=lambda e: e["start"])
    return filter_voxel_episodes(out, require_voxel)


def load_latest_episodes(data_dir: str, n: int = 30, require_voxel: bool = True) -> list[dict]:
    """Load only the latest `n` real episodes for export agreement checks."""
    import pyarrow.parquet as pq
    manifest = json.load(open(os.path.join(data_dir, "manifest.json")))
    episodes: dict[str, list[dict]] = collections.defaultdict(list)
    shards = [s for s in manifest["shards"] if s.get("parquet")]
    for shard in reversed(shards):
        path = os.path.join(data_dir, shard["parquet"])
        table = pq.read_table(path, columns=_columns_for(pq, path))
        for r in table.to_pylist():
            episodes[r["episode_id"]].append(r)
        del table
        if len(episodes) >= n * 4:
            break
    out = [_encode_episode_rows(ep_id, ep_rows) for ep_id, ep_rows in episodes.items()]
    episodes.clear()
    out.sort(key=lambda e: e["start"])
    return filter_voxel_episodes(out[-n:], require_voxel)


def chunk_episode(ep: dict) -> list[list[dict]]:
    """Compatibility helper: contiguous windows as plain step lists."""
    return [w["steps"] for w in episode_windows(ep)]


class ChunkDataset(Dataset):
    """Real contiguous windows; sampling weights keep rare successful skills.

    ``prev_index[i]`` names the window whose final hidden state is carried
    into window ``i``; it is ``None`` at an episode boundary. Windows stay in
    episode order so a balanced sampler can still reconstruct the chain.
    """

    def __init__(self, episodes, rare_alpha: float = 0.5, success_bonus: float = 2.0,
                 skill_balance: bool = False):
        self.windows = []
        self.prev_index = []
        for ep in episodes:
            first = len(self.windows)
            for w in episode_windows(ep):
                self.prev_index.append(len(self.windows) - 1 if len(self.windows) > first else None)
                self.windows.append(w)
        self.weights = window_weights(self.windows, rare_alpha, success_bonus,
                                     skill_balance=skill_balance)

    def __len__(self):
        return len(self.windows)

    def __getitem__(self, i):
        return i, self.windows[i]

    def sampler(self, n: int | None = None):
        return WeightedRandomSampler(self.weights, num_samples=n or len(self.windows),
                                    replacement=True)


def collate(batch):
    """Collate windows with their indices, carry/boundary and conditioning tensors."""
    maxlen = max(len(w["steps"]) for _, w in batch)
    (numeric, objective, mask, goal, task, missing, params, param_sup,
     executed, value, reward, died, outcomes, weights, lengths, carry,
     boundary, indices, domains) = (
        [], [], [], [], [], [], [], [], [], [], [], [], [], [], [], [], [], [], [])
    voxel = np.zeros((len(batch), maxlen, VOXEL_CHANNELS,
                      VOXEL_DIMS[1], VOXEL_DIMS[0], VOXEL_DIMS[2]), dtype=np.float32)
    n_num = len(batch[0][1]["steps"][0]["numeric"])
    for b, (index, window) in enumerate(batch):
        chunk = window["steps"]
        pad = maxlen - len(chunk)
        numeric.append([s["numeric"] for s in chunk] + [[0.0] * n_num] * pad)
        objective.append([s["objective"] for s in chunk] + [0] * pad)
        mask.append([s["mask"] for s in chunk] + [[0.0] * len(CANDIDATES)] * pad)
        goal.append([s["goal"] for s in chunk] + [len(CANDIDATES)] * pad)
        task.append([s["task"] for s in chunk] + [[0.0] * len(TASK_FIELDS)] * pad)
        missing.append([s["missing_mask"] for s in chunk] + [[0.0] * len(MISSING_MASK_FIELDS)] * pad)
        params.append([s["params"] for s in chunk] + [[0.0] * len(PARAM_FIELDS)] * pad)
        param_sup.append([s["param_mask"] for s in chunk] + [[0.0] * len(PARAM_FIELDS)] * pad)
        for t, step in enumerate(chunk):
            if step["voxel"] is not None:
                voxel[b, t] = planes_from_compact(step["voxel"])
        executed.append([s["executed"] for s in chunk] + [-1] * pad)
        value.append([s["value"] for s in chunk] + [0.0] * pad)
        reward.append([s.get("reward") if s.get("reward") is not None else s["value"]
                       for s in chunk] + [0.0] * pad)
        died.append([s["died60"] for s in chunk] + [0.0] * pad)
        outcomes.append([s["outcomes"] for s in chunk] + [[0.0] * 4] * pad)
        weights.append([s.get("weight", 1.0) for s in chunk] + [0.0] * pad)
        lengths.append(len(chunk))
        carry.append([float(window["carry_hidden"])] * maxlen)
        boundary.append(window["boundary"][:maxlen] + [False] * max(0, maxlen - len(window["boundary"])))
        indices.append(index)
        domains.append([int(s.get("domain", DOMAIN_HEADLESS)) for s in chunk] + [0] * pad)
    return (torch.tensor(numeric), torch.tensor(objective), torch.tensor(mask),
            torch.tensor(executed), torch.tensor(value), torch.tensor(reward),
            torch.tensor(died), torch.tensor(outcomes), torch.tensor(weights), lengths,
            torch.from_numpy(voxel), torch.tensor(goal), torch.tensor(task),
            torch.tensor(missing), torch.tensor(carry), torch.tensor(boundary), indices,
            torch.tensor(params), torch.tensor(param_sup), torch.tensor(domains))


def run_model(model, batch, device, hidden=None):
    """Run a padded window batch through encoder+GRU in one GRU call.

    ``hidden`` is the caller-supplied initial state (shape (1, B, H)). The
    caller decides whether to reset it; this function never resets.
    """
    raw = getattr(model, "module", model)
    numeric, objective, mask, voxel = batch[0], batch[1], batch[2], batch[10]
    goal, task, missing = batch[11], batch[12], batch[13]
    numeric, objective, mask = numeric.to(device), objective.to(device), mask.to(device)
    voxel, goal, task, missing = (voxel.to(device), goal.to(device),
                                  task.to(device), missing.to(device))
    domain = batch[19].to(device) if len(batch) > 19 else None
    out = raw.forward_sequence(numeric, objective, mask, voxel, hidden, goal, task,
                               missing, domain)
    return out["policy_logits"], out["value"], out["outcomes"], out["params"], out["hidden"]


def evaluate(model, episodes, table: TableModel, constants, device) -> dict:
    """Held-out metrics: action match, per-skill recall, success recall, value calibration."""
    from .sequence import _verified_success
    model.eval()
    rows = [s for ep in episodes for s in ep["steps"] if s["executed"] >= 0]
    n = len(rows)
    neural_correct = table_correct = const_correct = 0
    neural_value_se = table_value_se = const_value_se = 0.0
    neural_brier = table_brier = const_brier = 0.0
    per_source = collections.defaultdict(lambda: [0, 0, 0])
    skill_totals = collections.Counter()
    skill_hits = collections.Counter()
    success_totals = collections.Counter()
    success_hits = collections.Counter()
    value_bins = collections.defaultdict(lambda: [0, 0.0, 0.0])  # n, predicted, realised
    with torch.no_grad():
        for ep in episodes:
            hidden = None
            for w_i, w in enumerate(episode_windows(ep)):
                batch = collate([(w_i, w)])
                hidden = None if not w["carry_hidden"] else hidden
                logits, values, outcomes, _params, hidden = run_model(model, batch, device, hidden)
                hidden = hidden.detach()
                masked = logits.clone()
                mask_t = batch[2]
                masked[mask_t == 0] = -1e9
                picks = masked.argmax(-1)[0].tolist()
                for i, step in enumerate(w["steps"]):
                    if step["executed"] < 0:
                        continue
                    row = step["row"]
                    src = row.get("action_source") or "unknown"
                    per_source[src][0] += 1
                    pick = picks[i]
                    skill = CANDIDATES[step["executed"]]
                    skill_totals[skill] += 1
                    success = _verified_success(step)
                    if success:
                        success_totals[skill] += 1
                    if pick == step["executed"]:
                        neural_correct += 1; per_source[src][1] += 1
                        skill_hits[skill] += 1
                        if success:
                            success_hits[skill] += 1
                    offered = json.loads(row.get("candidates_json") or "[]")
                    table_pick = table.pick(row, offered) if offered else None
                    if table_pick is not None and candidate_idx(table_pick) == step["executed"]:
                        table_correct += 1; per_source[src][2] += 1
                    if constants["action"] == step["executed"]:
                        const_correct += 1
                    predicted = float(values[0, i])
                    realised = step["value"]
                    neural_value_se += (predicted - realised) ** 2
                    table_value_se += (table.value(row, row.get("executed_action")) - realised) ** 2
                    const_value_se += (constants["value"] - realised) ** 2
                    bin_i = int(max(-3.0, min(3.0, predicted)) // 0.5)
                    value_bins[bin_i][0] += 1
                    value_bins[bin_i][1] += predicted
                    value_bins[bin_i][2] += realised
                    p_neural = torch.sigmoid(outcomes[0, i, 0]).item()
                    neural_brier += (p_neural - step["died60"]) ** 2
                    table_brier += (table.death_rate(row, row.get("executed_action")) - step["died60"]) ** 2
                    const_brier += (constants["death_rate"] - step["died60"]) ** 2
    def mse(se): return se / n if n else float("nan")
    return {
        "steps_with_known_execution": n, "episodes": len(episodes),
        "policy_accuracy": {"neural": neural_correct / n if n else 0, "table_r6": table_correct / n if n else 0,
                            "constant": const_correct / n if n else 0},
        "per_skill_recall": {s: {"n": skill_totals[s], "recall": skill_hits[s] / skill_totals[s]}
                             for s in sorted(skill_totals)},
        "per_skill_recall_on_verified_success": {
            s: {"n": success_totals[s],
                "recall": success_hits[s] / success_totals[s] if success_totals[s] else None}
            for s in sorted(success_totals)},
        "value_calibration": [
            {"predicted_bin": f"{b * 0.5:.1f}..{b * 0.5 + 0.5:.1f}", "n": v[0],
             "mean_predicted": v[1] / v[0], "mean_realised": v[2] / v[0]}
            for b, v in sorted(value_bins.items())],
        "value_mse": {"neural": mse(neural_value_se), "table_r6": mse(table_value_se), "constant": mse(const_value_se)},
        "death60_brier": {"neural": mse(neural_brier), "table_r6": mse(table_brier), "constant": mse(const_brier)},
        "policy_accuracy_by_action_source": {
            src: {"n": v[0], "neural": v[1] / v[0] if v[0] else 0, "table_r6": v[2] / v[0] if v[0] else 0}
            for src, v in sorted(per_source.items())},
    }


def split_episodes(episodes: list[dict]):
    """Time-separated, episode-separated split with the baseline cut points.

    Cut points are chosen so the test set holds the latest ~20% of steps
    with known execution (early legacy fragments have no executed_action
    telemetry), matching the original single-process trainer exactly.
    """
    known_per_ep = [sum(1 for s in ep["steps"] if s["executed"] >= 0) for ep in episodes]
    total_known = sum(known_per_ep)

    def _cut(target_from_end):
        acc, idx = 0, len(episodes)
        for i in range(len(episodes) - 1, -1, -1):
            acc += known_per_ep[i]
            if acc >= target_from_end:
                idx = i
                break
        return idx

    test_start = _cut(int(total_known * 0.2))
    val_start = _cut(int(total_known * 0.3))
    if not val_start and episodes:
        val_start = 1
        test_start = max(test_start, 1)
    return episodes[:val_start], episodes[val_start:test_start], episodes[test_start:]


def train_constants(train_eps: list[dict]) -> dict:
    train_steps = [s for ep in train_eps for s in ep["steps"] if s["executed"] >= 0]
    actions = collections.Counter(s["executed"] for s in train_steps)
    return {
        "action": actions.most_common(1)[0][0] if actions else candidate_idx("continue"),
        "value": sum(s["value"] for s in train_steps) / max(1, len(train_steps)),
        "death_rate": sum(s["died60"] for s in train_steps) / max(1, len(train_steps)),
    }


def balanced_class_weights(train_eps: list[dict], alpha: float = 0.5,
                           cap: float = 8.0, anchor: str = "continue") -> torch.Tensor:
    """Inverse-frequency policy weights tempered toward the majority anchor.

    ``alpha=0`` is plain frequency, ``alpha=1`` is full inverse-frequency
    balance. The ``cap`` keeps rare labels from dominating the loss, and the
    anchor weight stays at least 1.0 so the majority choice is never pushed
    below uniform. Weights come from real executed choices in the train split.
    """
    counts = collections.Counter(s["executed"] for ep in train_eps
                                 for s in ep["steps"] if s["executed"] >= 0)
    total = sum(counts.values())
    n_cls = len(CANDIDATES)
    weights = torch.ones(n_cls, dtype=torch.float32)
    anchor_i = candidate_idx(anchor)
    if not total:
        return weights
    for i in range(n_cls):
        if i == anchor_i:
            continue
        freq = counts.get(i, 0) / total
        if freq <= 0:
            continue
        weights[i] = min(cap, max(1.0, (1.0 / (n_cls * freq)) ** alpha))
    return weights


def advantage_weights(batch, temperature: float = 1.0, clip: float = 5.0) -> torch.Tensor:
    """Conservative advantage weights from real logged outcomes.

    The advantage is the realised outcome value minus the mean value of the
    same executed skill in the batch (a Monte Carlo return estimate over a
    real 180 s outcome horizon). Weights are exponentiated and clipped, so a
    low-return action is down-weighted rather than imitated. No reward,
    outcome or action is created here; steps without proven execution get
    weight 0 in the policy loss.
    """
    executed, reward, value = batch[3], batch[5], batch[4]
    target = torch.where(torch.isfinite(reward), reward, value)
    valid = executed >= 0
    if not valid.any():
        return torch.zeros_like(target)
    means = {}
    for skill in executed[valid].unique().tolist():
        sel = valid & (executed == skill)
        means[int(skill)] = float(target[sel].mean())
    baseline = torch.tensor([means.get(int(e), 0.0) if e >= 0 and valid_ else 0.0
                             for e, valid_ in zip(executed.reshape(-1).tolist(),
                                                  valid.reshape(-1).tolist())],
                            dtype=torch.float32).reshape(executed.shape)
    advantage = (target - baseline) / max(temperature, 1e-6)
    w = torch.exp(torch.clamp(advantage, -clip, clip))
    return torch.where(valid, w, torch.zeros_like(w))


def loss_for_batch(model, batch, ce, class_weights=None, phase: str = "bc",
                   awr_clip: float = 5.0, hidden=None):
    """One window's loss; returns (loss, detached next hidden state)."""
    logits, values, outcomes, params, new_hidden = run_model(model, batch, "cpu", hidden)
    executed, value, reward, died, out_t, weights = (
        batch[3], batch[4], batch[5], batch[6], batch[7], batch[8])
    valid = torch.arange(logits.shape[1]).unsqueeze(0) < torch.tensor(batch[9]).unsqueeze(1)
    policy_valid = valid & (executed >= 0)
    if policy_valid.any():
        per_step_ce = torch.nn.functional.cross_entropy(
            logits.reshape(-1, len(CANDIDATES)), executed.reshape(-1),
            ignore_index=-1, reduction="none", weight=class_weights
        ).reshape(logits.shape[0], logits.shape[1])
        w = weights[policy_valid]
        if phase == "awr":
            w = w * advantage_weights(batch, clip=awr_clip)[policy_valid]
            w = w.clamp_max(awr_clip)
        loss_policy = (per_step_ce[policy_valid] * w).sum() / w.sum().clamp_min(1e-6)
    else:
        loss_policy = torch.tensor(0.0)
    target_value = torch.where(torch.isfinite(reward), reward, value)
    vw = weights[valid]
    loss_value = ((((values - target_value) ** 2)[valid] * vw).sum() / vw.sum().clamp_min(1e-6)
                  if valid.any() else torch.tensor(0.0))
    death_loss = nn.functional.binary_cross_entropy_with_logits(
        outcomes[..., 0][valid], died[valid]) if valid.any() else torch.tensor(0.0)
    out_loss = ((outcomes[..., 1:][valid] - out_t[valid]) ** 2).mean() if valid.any() else torch.tensor(0.0)
    param_t, param_sup = batch[17], batch[18]
    p_sup = valid.unsqueeze(-1) & (param_sup > 0)
    param_loss = (((params[p_sup] - param_t[p_sup]) ** 2).mean()
                  if p_sup.any() else torch.tensor(0.0))
    return (loss_policy + 0.5 * loss_value + 0.5 * death_loss
            + 0.25 * out_loss + 0.25 * param_loss), new_hidden.detach()


def load_warm_start(model, path: str) -> dict:
    """Initialize the model from a real checkpoint with matching shapes.

    Used when Stage 1 teacher recordings arrive: the skill-level teacher
    checkpoint keeps its learned encoder, GRU and heads. A shape mismatch
    stops the run instead of loading partial weights.
    """
    ckpt = torch.load(path, map_location="cpu", weights_only=False)
    state = ckpt.get("state_dict", ckpt)
    own = model.state_dict()
    mismatched = [k for k, v in state.items()
                  if k in own and tuple(v.shape) != tuple(own[k].shape)]
    if mismatched:
        raise ValueError(f"warm-start shape mismatch: {mismatched}")
    result = model.load_state_dict(state, strict=False)
    return {"checkpoint": path, "keys_loaded": len(state),
            "missing_keys": list(result.missing_keys),
            "unexpected_keys": list(result.unexpected_keys)}


def _write_outputs(out_dir, model, constants, args, split_info, val_eps, test_eps, table):
    os.makedirs(out_dir, exist_ok=True)
    model_path = os.path.join(out_dir, "neural_brain.pt")
    torch.save({"state_dict": model.state_dict(), "hidden": args.hidden,
                "constants": constants, "seed": args.seed, "phase": args.phase},
               model_path)
    metrics = {
        "split": split_info,
        "phase": args.phase,
        "constants_train": {"action": CANDIDATES[constants["action"]], "value": constants["value"],
                            "death_rate": constants["death_rate"]},
        "table_model": {"version": table.version},
        "val": evaluate(model, val_eps, table, constants, "cpu"),
        "test": evaluate(model, test_eps, table, constants, "cpu"),
        "model_sha256": hashlib.sha256(open(model_path, "rb").read()).hexdigest(),
        "voxel": {
            "require_voxel": not getattr(args, "allow_no_voxel", False),
            "counts": dict(VOXEL_COUNTS),
            "note": "missing voxels are masked, never generated or dropped",
        },
    }
    with open(os.path.join(out_dir, "metrics.json"), "w") as fh:
        json.dump(metrics, fh, indent=1)
    return metrics


def _split_info(episodes, train_eps, val_eps, test_eps):
    return {"episodes_total": len(episodes), "train_episodes": len(train_eps),
            "val_episodes": len(val_eps), "test_episodes": len(test_eps),
            "train_steps": sum(len(ep["steps"]) for ep in train_eps),
            "val_steps": sum(len(ep["steps"]) for ep in val_eps),
            "test_steps": sum(len(ep["steps"]) for ep in test_eps),
            "test_start_ts": test_eps[0]["start"] if test_eps else None,
            "train_end_ts": train_eps[-1]["start"] if train_eps else None,
            "note": "time-ordered by episode start; no episode crosses splits; "
                    "GRU state carries across windows within an episode"}


def _train_one_epoch(model, loader, opt, ce, class_weights, phase, awr_clip,
                     dataset=None, carry_states=None):
    """One epoch with detached hidden-state carry between contiguous windows.

    ``carry_states`` maps a window index to the detached final hidden state
    of that window. A sampled window starts from its predecessor's state and
    stores its own result; gradients stop at the carry boundary (truncated
    BPTT) but the state itself is never reset inside an episode.
    """
    model.train(); total = 0.0; nb = 0
    for batch in loader:
        hidden = None
        if dataset is not None and carry_states is not None:
            prev = [dataset.prev_index[i] for i in batch[16]]
            states = [carry_states.get(p) for p in prev]
            if all(s is not None for s in states):
                hidden = torch.cat(states, dim=1)
        loss, next_hidden = loss_for_batch(model, batch, ce, class_weights, phase, awr_clip, hidden)
        if dataset is not None and carry_states is not None:
            for j, i in enumerate(batch[16]):
                carry_states[int(i)] = next_hidden[:, j:j + 1].detach()
        opt.zero_grad(); loss.backward(); opt.step()
        total += float(loss); nb += 1
    return total / max(1, nb)


def ray_train_loop(config):
    """Ray Train worker: train on whole episodes assigned to this rank.

    Rank 0 unwraps the DDP model, runs the single global evaluation and is
    the only writer of the checkpoint and metrics, at ``config['out']``.
    """
    import ray.train as train
    import ray.train.torch as ray_torch

    rank = train.get_context().get_world_rank()
    threads = config["threads_per_worker"]
    torch.set_num_threads(threads)
    try:
        torch.set_num_interop_threads(1)
    except RuntimeError:
        pass
    torch.manual_seed(config["seed"] + rank)
    random.seed(config["seed"] + rank)

    import pyarrow.parquet as pq
    manifest_path = os.path.join(config["data_dir"], "manifest.json")
    manifest = json.load(open(manifest_path))
    rows = []
    for shard in manifest["shards"]:
        if shard.get("parquet"):
            path = os.path.join(config["data_dir"], shard["parquet"])
            rows.extend(pq.read_table(path, columns=_columns_for(pq, path)).to_pylist())
    by_ep = collections.defaultdict(list)
    for r in rows:
        by_ep[r["episode_id"]].append(r)
    episodes = []
    for ep_id, ep_rows in by_ep.items():
        episodes.append(_encode_episode_rows(ep_id, ep_rows))
    by_ep.clear()
    episodes.sort(key=lambda e: e["start"])
    episodes = filter_voxel_episodes(episodes, not config.get("allow_no_voxel", False))
    train_eps, val_eps, test_eps = split_episodes(episodes)
    if config.get("outcomes"):
        outcome_eps = load_outcomes(config["outcomes"], config.get("outcome_weight", 3.0),
                                    frozenset(config.get("exclude_reasons") or []),
                                    not config.get("allow_no_voxel", False))
        cut = int(len(outcome_eps) * 0.8)
        train_eps = train_eps + outcome_eps[:cut]
        test_eps = test_eps + outcome_eps[cut:]
        print(f"rank {rank}: loaded {len(outcome_eps)} outcome-record episodes "
              f"({cut} train, {len(outcome_eps) - cut} test)", flush=True)
    constants = train_constants(train_eps)
    world_size = train.get_context().get_world_size()
    my_eps = train_eps[rank::world_size]
    dataset = ChunkDataset(my_eps, config.get("rare_alpha", 0.5),
                           config.get("success_bonus", 2.0))
    local_batch = max(1, 8 // world_size)
    loader = DataLoader(dataset, batch_size=local_batch, sampler=dataset.sampler(),
                        collate_fn=collate)
    class_weights = (balanced_class_weights(train_eps, config.get("balance_alpha", 0.0),
                                            config.get("balance_cap", 8.0))
                     if config.get("balance_alpha", 0.0) > 0 else None)
    model = NeuralBrain(hidden=config["hidden"])
    if config.get("warm_start"):
        warm = load_warm_start(model, config["warm_start"])
        if rank == 0:
            print("warm_start " + json.dumps(warm), flush=True)
    opt = torch.optim.AdamW(model.parameters(), lr=1e-3, weight_decay=1e-4)
    ce = nn.CrossEntropyLoss(ignore_index=-1)
    model = ray_torch.prepare_model(model)
    phase = config.get("phase", "bc")
    awr_clip = config.get("awr_clip", 5.0)
    carry_states = {}
    for epoch in range(config["epochs"]):
        loss = _train_one_epoch(model, loader, opt, ce, class_weights, phase, awr_clip,
                                dataset, carry_states)
        train.report({"epoch": epoch, "loss": loss, "windows": len(dataset)})

    unwrapped = getattr(model, "module", model)
    if rank == 0:
        table = TableModel(json.load(open(config["served_model"])))
        info = _split_info(episodes, train_eps, val_eps, test_eps)
        metrics = _write_outputs(config["out"], unwrapped, constants,
                                 argparse.Namespace(hidden=config["hidden"], seed=config["seed"],
                                                    allow_no_voxel=config.get("allow_no_voxel", False),
                                                    phase=phase),
                                 info, val_eps, test_eps, table)
        metrics["class_weights"] = ({CANDIDATES[i]: float(w)
                                     for i, w in enumerate(class_weights) if w != 1.0}
                                    if class_weights is not None else None)
        with open(os.path.join(config["out"], "metrics.json"), "w") as fh:
            json.dump(metrics, fh, indent=1)
        print(json.dumps({"run": config["run_name"], "rank": 0, "workers": world_size,
                          "phase": phase, "out": config["out"],
                          "test_policy_neural": metrics["test"]["policy_accuracy"]["neural"],
                          "test_episodes": metrics["split"]["test_episodes"]}), flush=True)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", default=os.path.join(os.path.dirname(__file__), "..", "data", "v1"))
    ap.add_argument("--outcomes", default=None,
                    help="directory of real outcome-record parquet shards with before/after/delta")
    ap.add_argument("--outcome-weight", type=float, default=3.0,
                    help="loss weight multiplier on real outcome-record steps")
    ap.add_argument("--exclude-reasons", default="",
                    help="comma-separated artificial client failure reasons to exclude")
    ap.add_argument("--served-model", required=True, help="local copy of candidates/_served/de36a92d….json")
    ap.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "artifacts"))
    ap.add_argument("--epochs", type=int, default=8)
    ap.add_argument("--hidden", type=int, default=128)
    ap.add_argument("--seed", type=int, default=7)
    ap.add_argument("--ray", action="store_true", help="use Ray Train (TorchTrainer, CPU, Gloo)")
    ap.add_argument("--workers", type=int, default=2, help="Ray Train workers (with --ray)")
    ap.add_argument("--cpus-per-worker", type=int, default=6, help="CPU allocation per Ray worker")
    ap.add_argument("--threads-per-worker", type=int, default=0,
                    help="torch threads per worker (0 = min(cpus-per-worker, 4))")
    ap.add_argument("--run-name", default="ray-train", help="unique name for a Ray run")
    ap.add_argument("--allow-no-voxel", action="store_true",
                    help="accepted for compatibility; missing voxels are masked, not dropped")
    ap.add_argument("--balance-alpha", type=float, default=0.0,
                    help="tempered inverse-frequency policy weight exponent (0 = unweighted)")
    ap.add_argument("--balance-cap", type=float, default=8.0,
                    help="upper bound on non-anchor class weights")
    ap.add_argument("--rare-alpha", type=float, default=0.5,
                    help="window-sampling exponent for rare executed skills")
    ap.add_argument("--success-bonus", type=float, default=2.0,
                    help="sampling multiplier for windows with a verified success")
    ap.add_argument("--phase", choices=("bc", "awr"), default="bc",
                    help="bc = behaviour cloning; awr = cautious advantage-weighted improvement")
    ap.add_argument("--awr-clip", type=float, default=5.0,
                    help="upper bound on advantage weights in the awr phase")
    ap.add_argument("--warm-start", default=None,
                    help="checkpoint whose state_dict initializes the model before training")
    args = ap.parse_args()

    if args.ray:
        return _ray_main(args)

    torch.manual_seed(args.seed); random.seed(args.seed)
    episodes = load_episodes(args.data, not args.allow_no_voxel)
    if not episodes:
        print("no real recorded episodes", flush=True)
        return 2
    train_eps, val_eps, test_eps = split_episodes(episodes)
    if args.outcomes:
        outcome_eps = load_outcomes(args.outcomes, args.outcome_weight,
                                    frozenset(s for s in args.exclude_reasons.split(",") if s),
                                    not args.allow_no_voxel)
        cut = int(len(outcome_eps) * 0.8)
        train_eps = train_eps + outcome_eps[:cut]
        test_eps = test_eps + outcome_eps[cut:]
        print(f"loaded {len(outcome_eps)} outcome-record episodes from {args.outcomes} "
              f"({cut} train, {len(outcome_eps) - cut} test)", flush=True)
    constants = train_constants(train_eps)
    table = TableModel(json.load(open(args.served_model)))
    model = NeuralBrain(hidden=args.hidden)
    if args.warm_start:
        print("warm_start " + json.dumps(load_warm_start(model, args.warm_start)), flush=True)
    opt = torch.optim.AdamW(model.parameters(), lr=1e-3, weight_decay=1e-4)
    ce = nn.CrossEntropyLoss(ignore_index=-1)
    class_weights = (balanced_class_weights(train_eps, args.balance_alpha, args.balance_cap)
                     if args.balance_alpha > 0 else None)
    dataset = ChunkDataset(train_eps, args.rare_alpha, args.success_bonus)
    loader = DataLoader(dataset, batch_size=8, sampler=dataset.sampler(), collate_fn=collate)
    carry_states = {}
    for epoch in range(args.epochs):
        loss = _train_one_epoch(model, loader, opt, ce, class_weights, args.phase,
                                args.awr_clip, dataset, carry_states)
        print(f"epoch {epoch}: loss {loss:.4f}", flush=True)
    metrics = _write_outputs(args.out, model, constants, args,
                             _split_info(episodes, train_eps, val_eps, test_eps),
                             val_eps, test_eps, table)
    metrics["class_weights"] = ({CANDIDATES[i]: float(w)
                                 for i, w in enumerate(class_weights) if w != 1.0}
                                if class_weights is not None else None)
    with open(os.path.join(args.out, "metrics.json"), "w") as fh:
        json.dump(metrics, fh, indent=1)
    print(json.dumps({"voxel_counts": dict(VOXEL_COUNTS),
                      "phase": args.phase, "windows": len(dataset)}), flush=True)
    print(json.dumps(metrics, indent=1))
    return 0


def _ray_main(args: argparse.Namespace) -> int:
    import ray
    from ray.train import RunConfig, ScalingConfig
    from ray.train.torch import TorchConfig, TorchTrainer

    if not ray.is_initialized():
        ray.init(address="auto")
    threads = args.threads_per_worker or max(1, min(args.cpus_per_worker, 4))
    config = {
        "data_dir": args.data, "outcomes": args.outcomes,
        "outcome_weight": args.outcome_weight,
        "exclude_reasons": [s for s in args.exclude_reasons.split(",") if s],
        "served_model": args.served_model, "out": args.out,
        "epochs": args.epochs, "hidden": args.hidden, "seed": args.seed,
        "threads_per_worker": threads, "run_name": args.run_name,
        "allow_no_voxel": args.allow_no_voxel,
        "balance_alpha": args.balance_alpha, "balance_cap": args.balance_cap,
        "rare_alpha": args.rare_alpha, "success_bonus": args.success_bonus,
        "phase": args.phase, "awr_clip": args.awr_clip,
        "warm_start": args.warm_start,
    }
    trainer = TorchTrainer(
        train_loop_per_worker=ray_train_loop,
        train_loop_config=config,
        scaling_config=ScalingConfig(
            num_workers=args.workers, use_gpu=False,
            resources_per_worker={"CPU": args.cpus_per_worker},
            trainer_resources={"CPU": 0},
        ),
        torch_config=TorchConfig(backend="gloo"),
        run_config=RunConfig(name=args.run_name, storage_path=args.out,
                             verbose=1),
    )
    result = trainer.fit()
    print(json.dumps({"run": args.run_name, "phase": args.phase,
                      "workers": args.workers, "threads_per_worker": threads,
                      "metrics": result.metrics}), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
