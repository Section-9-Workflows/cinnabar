"""Encode extracted rows into model tensors. Shared by train and export checks."""
from __future__ import annotations

import json
import math

from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES, candidate_idx

# Normalisation constants derived from game semantics, not fitted to data:
# health/hunger are 0..1, progress_age is logged, distances are /100 blocks.
def encode_step(row: dict, prev: dict | None) -> list[float]:
    health = row.get("health") or 0.0
    hunger = row.get("hunger") or 0.0
    pos = [row.get("pos_x") or 0.0, row.get("pos_y") or 0.0, row.get("pos_z") or 0.0]
    campaign = {}
    try:
        campaign = json.loads(row.get("campaign_json") or "{}")
    except Exception:
        campaign = {}
    total = campaign.get("total") or 0
    done = campaign.get("done") or 0
    camp_frac = (done / total) if total else 0.0
    steps_done = sum(campaign.get(k) or 0 for k in ("kit_done", "home_done", "hearth_done", "outfit_worn"))
    mono_total = campaign.get("monument_total") or 0
    mono_frac = ((campaign.get("monument_placed") or 0) / mono_total) if mono_total else 0.0
    health_delta = 0.0
    moved = 0.0
    if prev is not None:
        health_delta = health - (prev.get("health") or 0.0)
        moved = math.hypot(pos[0] - (prev.get("pos_x") or 0.0), pos[2] - (prev.get("pos_z") or 0.0))
    ts = row.get("ts") or 0.0
    hour = (ts % 86400) / 3600.0
    last_damage = row.get("last_damage_amount")
    # Today last_damage is not in the archive; fall back to the observed
    # health drop so the column is honest (derived, documented in the card).
    last_damage_val = float(last_damage) if last_damage is not None else max(0.0, -health_delta)
    values = {
        "health": health, "hunger": hunger,
        "pos_x": pos[0] / 100.0, "pos_y": pos[1] / 100.0, "pos_z": pos[2] / 100.0,
        "night": 1.0 if row.get("night") else 0.0, "storm": 1.0 if row.get("storm") else 0.0,
        "shelter_closed": 1.0 if row.get("shelter_closed") else 0.0,
        "progress_age_seconds": math.log1p(row.get("progress_age_seconds") or 0.0),
        "players_online_count": float(row.get("players_online_count") or 0),
        "other_players_count": float(row.get("other_players_count") or 0),
        "inv_total": math.log1p(row.get("inv_total") or 0), "inv_types": float(row.get("inv_types") or 0),
        "inv_useful_types": float(row.get("inv_useful_types") or 0),
        "has_food": 1.0 if row.get("has_food") else 0.0, "has_tool": 1.0 if row.get("has_tool") else 0.0,
        "armed": 1.0 if row.get("armed") else 0.0,
        "campaign_done_frac": float(camp_frac), "campaign_steps_done": float(steps_done),
        "monument_frac": float(mono_frac),
        "dist_spawn": (row.get("dist_spawn") or 0.0) / 100.0, "dist_home": (row.get("dist_home") or 0.0) / 100.0,
        "health_delta_prev": health_delta, "moved_prev": moved / 10.0,
        "last_damage_amount": last_damage_val,
        "hour_sin": math.sin(2 * math.pi * hour / 24.0), "hour_cos": math.cos(2 * math.pi * hour / 24.0),
    }
    return [float(values[k]) for k in NUMERIC_FEATURES]


def objective_idx(row: dict) -> int:
    obj = str(row.get("objective") or "unknown")
    return OBJECTIVES.index(obj) if obj in OBJECTIVES else OBJECTIVES.index("other")


def candidate_mask(row: dict) -> list[float]:
    try:
        offered = json.loads(row.get("candidates_json") or "[]")
    except Exception:
        offered = []
    mask = [0.0] * len(CANDIDATES)
    for name in offered:
        mask[candidate_idx(name)] = 1.0
    if not any(mask):
        mask = [1.0] * len(CANDIDATES)
    return mask
