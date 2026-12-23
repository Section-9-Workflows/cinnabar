"""Contiguous sequence windows, conditioning and balanced sampling.

Contract v3 section 2.4: training keeps GRU state across consecutive steps
of one episode and resets only at an episode boundary. Windows are cut for
truncated backpropagation, but each window records the hidden state carried
in from the episode's earlier windows. No window ever invents a step, a
voxel grid, a goal, an executed action or a successful outcome.

The sampler weights windows by rare executed skills and by verified
server-confirmed success, so the 92.6% ``continue`` majority does not drown
the skills that produced real outcomes. Weights are computed from recorded
labels only.
"""
from __future__ import annotations

import collections
import json
import math

from .conditioning import (GOAL_NO_GOAL, MISSING_MASK_FIELDS, PARAM_CONT_SCALE,
                           PARAM_FIELDS, TASK_FIELDS)
from .schema import CANDIDATES, candidate_idx

WINDOW_LEN = 64


def _num(v):
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) else None


def goal_and_task(step: dict) -> tuple[int, list[float], list[float]]:
    """Read real ``goal``/``task``/``active_choice`` fields, never infer them.

    Takes the encoded step so the recorded voxel/mask fields are visible.
    Returns the goal behaviour index, the observed task vector and the
    missing-mask bits. Old rows without these fields get ``GOAL_NO_GOAL``,
    zeros and the corresponding mask bits set to 1.
    """
    row = step.get("row") or {}
    missing = [0.0] * len(MISSING_MASK_FIELDS)
    idx = {name: i for i, name in enumerate(MISSING_MASK_FIELDS)}
    recorded_mask = row.get("missing_mask")
    if isinstance(recorded_mask, dict):
        for name, flag in recorded_mask.items():
            if name in idx and flag:
                missing[idx[name]] = 1.0
    goal = row.get("goal")
    if not isinstance(goal, dict):
        goal = {}
    active = row.get("active_choice")
    if isinstance(active, dict) and active.get("id") and "behaviour" not in goal:
        goal = {"behaviour": active.get("id")}
    behaviour = goal.get("behaviour")
    goal_i = candidate_idx(behaviour) if isinstance(behaviour, str) and behaviour in CANDIDATES else GOAL_NO_GOAL
    if goal_i == GOAL_NO_GOAL:
        missing[idx["goal"]] = 1.0

    task = row.get("task")
    if not isinstance(task, dict):
        task = {}
    state = str(task.get("state") or "")
    progress = task.get("progress") if isinstance(task.get("progress"), dict) else {}
    elapsed = _num(task.get("elapsed_seconds"))
    def pnum(key):
        return _num(progress.get(key)) or 0.0
    task_values = [
        1.0 if state == "running" else 0.0,
        1.0 if state == "completed" else 0.0,
        1.0 if state == "blocked" else 0.0,
        math.log1p(elapsed) if elapsed is not None else 0.0,
        min(pnum("horizontal_distance"), 100.0) / 100.0,
        min(pnum("items_gained"), 20.0) / 20.0,
        min(pnum("placed_blocks"), 20.0) / 20.0,
        1.0 if progress.get("server_acknowledged") else 0.0,
        1.0 if progress else 0.0,
    ]
    if not task:
        missing[idx["task"]] = 1.0
    assert len(task_values) == len(TASK_FIELDS)

    if not step.get("voxel_valid") or step.get("voxel") is None:
        missing[idx["voxel"]] = 1.0
    if not row.get("item_counts") and not row.get("inventory_json"):
        missing[idx["item_counts"]] = 1.0
    if not row.get("recipe_prerequisites"):
        missing[idx["recipe_prerequisites"]] = 1.0
    if not row.get("episode_id"):
        missing[idx["episode_id"]] = 1.0
    if row.get("last_damage_amount") is None:
        missing[idx["last_damage"]] = 1.0
    if row.get("threats_json") is None and row.get("threats") is None:
        missing[idx["threats"]] = 1.0
    if row.get("hunger") is None:
        missing[idx["hunger"]] = 1.0
    if row.get("health") is None:
        missing[idx["health"]] = 1.0
    if step.get("executed", -1) < 0:
        missing[idx["executed_action"]] = 1.0
    if not row.get("confirmed_outcome"):
        missing[idx["confirmed_outcome"]] = 1.0
    demo_keys = ("action_source", "demo_session_id", "controller_mode",
                 "interruptions", "stage")
    if not any(row.get(k) for k in demo_keys):
        missing[idx["demo_fields"]] = 1.0
    return goal_i, task_values, missing


def param_targets(step: dict) -> tuple[list[float], list[float]]:
    """Read real executed-skill params (contract v3 section 3) into bounded slots.

    Returns (target, supervision_mask). The mask is 1 only where a real
    recorded parameter supplies the label; all other slots are ignored by
    the loss. No parameter is inferred from the candidate offer or prose.
    """
    row = step.get("row") or {}
    params = row.get("executed_params")
    if not isinstance(params, dict):
        params = row.get("params") if isinstance(row.get("params"), dict) else {}
    target = [0.0] * len(PARAM_FIELDS)
    sup = [0.0] * len(PARAM_FIELDS)
    present = {
        "item": ("item_present", "item_count_log"),
        "recipe": "recipe_present", "block": "block_present",
        "position": "position_present", "entity": "entity_present",
        "site": "site_present", "direction": "direction_present",
    }
    idx = {name: i for i, name in enumerate(PARAM_FIELDS)}
    for key, slot in present.items():
        if key not in params:
            continue
        if isinstance(slot, tuple):
            target[idx[slot[0]]] = 1.0; sup[idx[slot[0]]] = 1.0
            item = params.get(key)
            if isinstance(item, dict):
                count = item.get("count")
                if isinstance(count, (int, float)) and math.isfinite(count):
                    target[idx[slot[1]]] = math.log1p(max(0.0, float(count))) / PARAM_CONT_SCALE
                    sup[idx[slot[1]]] = 1.0
        else:
            target[idx[slot]] = 1.0; sup[idx[slot]] = 1.0
    for key, slots in (("block", ("block_dx", "block_dy", "block_dz")),
                       ("position", ("pos_dx", "pos_dy", "pos_dz")),
                       ("entity", ("pos_dx", "pos_dy", "pos_dz"))):
        value = params.get(key)
        if isinstance(value, dict) and key == "entity":
            value = value.get("position")
        cell = value.get("cell") if isinstance(value, dict) else value
        if not isinstance(cell, (list, tuple)) or len(cell) < 3:
            continue
        for axis, slot in enumerate(slots):
            v = _num(cell[axis])
            if v is not None:
                target[idx[slot]] = max(-1.0, min(1.0, v / 100.0))
                sup[idx[slot]] = 1.0
    return target, sup


def episode_windows(ep: dict, window_len: int = WINDOW_LEN) -> list[dict]:
    """Cut one episode into contiguous windows with carry and boundary flags.

    Every window after the first carries the hidden state produced by the
    previous window of the same episode (``carry_hidden=True``). The first
    window of an episode resets. ``boundary`` marks the recorded episode
    boundary on the first step of the first window.
    """
    steps = ep["steps"]
    out = []
    for start in range(0, len(steps), window_len):
        chunk = steps[start:start + window_len]
        if not chunk:
            continue
        out.append({
            "episode_id": ep["id"],
            "start": start,
            "carry_hidden": start > 0,
            "boundary": [bool(s.get("episode_boundary")) if start == 0 else False
                         for s in chunk] + [False],
            "steps": chunk,
        })
    return out


def _verified_success(step: dict) -> bool:
    """True only for a server-confirmed positive outcome on the executed skill.

    Contract v3 section 4.4: only ``skill_completed`` and ``outcome`` with a
    positive confirmed delta count. ``skill_blocked``, ``superseded``,
    ``timeout`` and ``no_means`` are never successes. An intervention means
    the action was not the model's own executed choice.
    """
    row = step.get("row") or {}
    confirmed = step.get("confirmed_outcome") or row.get("confirmed_outcome")
    if not isinstance(confirmed, dict):
        return False
    status = str(confirmed.get("status") or "")
    if status not in ("succeeded", "skill_completed"):
        return False
    if str(confirmed.get("reason") or "") in ("superseded", "timeout", "no_means", "no_route"):
        return False
    delta = confirmed.get("delta") if isinstance(confirmed.get("delta"), dict) else {}
    inv = delta.get("inventory") if isinstance(delta.get("inventory"), dict) else {}
    gained = sum(int(n) for n in inv.values() if isinstance(n, (int, float)) and n > 0)
    return bool(gained or confirmed.get("placed_block") or confirmed.get("count"))


def window_weights(windows: list[dict], rare_alpha: float = 0.5,
                   success_bonus: float = 2.0, cap: float = 8.0,
                   skill_balance: bool = False) -> list[float]:
    """Sample weights that keep rare skills and verified successful windows.

    Class frequencies come from real executed choices; a window's weight is
    the maximum tempered inverse-frequency weight among its executed skills,
    multiplied by a bonus when it contains a verified server-confirmed
    success. With ``skill_balance`` the inverse-frequency anchor is removed,
    so a ``continue``-only window falls below 1.0 and rare skills rise. No
    label, voxel or outcome is created here.
    """
    counts = collections.Counter(s["executed"] for w in windows for s in w["steps"]
                                 if s["executed"] >= 0)
    total = sum(counts.values())
    n_cls = len(CANDIDATES)
    inv = {}
    if total:
        for i in range(n_cls):
            freq = counts.get(i, 0) / total
            raw = (1.0 / (n_cls * freq)) ** rare_alpha if freq > 0 else float(cap)
            inv[i] = min(cap, raw if skill_balance else max(1.0, raw))
    weights = []
    for w in windows:
        skills = {s["executed"] for s in w["steps"] if s["executed"] >= 0}
        wgt = max((inv.get(i, 1.0) for i in skills), default=1.0)
        if any(_verified_success(s) for s in w["steps"]):
            wgt *= success_bonus
        weights.append(min(cap * success_bonus, wgt))
    return weights


def attach_conditioning(episodes: list[dict]) -> list[dict]:
    """Add goal, task and missing-mask values to real encoded steps in place."""
    for ep in episodes:
        for i, step in enumerate(ep["steps"]):
            goal_i, task, missing = goal_and_task(step)
            step["goal"] = goal_i
            step["task"] = task
            step["missing_mask"] = missing
            step["params"], step["param_mask"] = param_targets(step)
            if i == 0 and not step.get("episode_boundary"):
                step["episode_boundary"] = True
    return episodes
