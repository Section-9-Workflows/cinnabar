"""Encode extracted rows into model tensors. Shared by train and export checks."""
from __future__ import annotations

import json
import math

from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES, candidate_idx


def _num(v):
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) else None


def encode_step(row: dict, prev: dict | None) -> list[float]:
    health = _num(row.get("health")) or 0.0
    hunger = _num(row.get("hunger")) or 0.0
    pos = [_num(row.get("pos_x")) or 0.0, _num(row.get("pos_y")) or 0.0, _num(row.get("pos_z")) or 0.0]
    try:
        campaign = json.loads(row.get("campaign_json") or "{}")
    except Exception:
        campaign = {}
    if not isinstance(campaign, dict):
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
        health_delta = health - (_num(prev.get("health")) or 0.0)
        moved = math.hypot(pos[0] - (_num(prev.get("pos_x")) or 0.0),
                           pos[2] - (_num(prev.get("pos_z")) or 0.0))
    ts = row.get("ts") or 0.0
    hour = (ts % 86400) / 3600.0
    tod = _num(row.get("time_of_day"))
    tod_sin = math.sin(2 * math.pi * tod) if tod is not None else 0.0
    tod_cos = math.cos(2 * math.pi * tod) if tod is not None else 0.0
    until_dusk = _num(row.get("seconds_until_dusk"))
    damage = _num(row.get("last_damage_amount"))
    last_damage = damage if damage is not None else max(0.0, -health_delta)
    threats = 0.0
    in_combat = 0.0
    nearest_threat = 0.0
    try:
        tlist = row.get("threats_json")
        tlist = json.loads(tlist or "[]") if isinstance(tlist, str) else (tlist or [])
        threats = float(len(tlist))
        distances = [_num(t.get("distance")) for t in tlist if isinstance(t, dict)]
        distances = [d for d in distances if d is not None]
        if distances:
            nearest_threat = min(distances) / 24.0
    except Exception:
        pass
    if row.get("in_combat"):
        in_combat = 1.0
    nearby_players = _num(row.get("nearby_players_count")) or 0.0
    try:
        r = row.get("nearby_resources_json")
        r = json.loads(r or "{}") if isinstance(r, str) else (r or {})
    except Exception:
        r = {}
    dist_home = _num(row.get("dist_home"))
    bed_dist = _num(row.get("bed_distance"))
    values = {
        "health": health, "hunger": hunger,
        "pos_x": pos[0] / 100.0, "pos_y": pos[1] / 100.0, "pos_z": pos[2] / 100.0,
        "night": 1.0 if row.get("night") else 0.0, "storm": 1.0 if row.get("storm") else 0.0,
        "shelter_closed": 1.0 if row.get("shelter_closed") else 0.0,
        "progress_age_seconds": math.log1p(_num(row.get("progress_age_seconds")) or 0.0),
        "players_online_count": float(_num(row.get("players_online_count")) or 0),
        "other_players_count": float(_num(row.get("other_players_count")) or 0),
        "inv_total": math.log1p(_num(row.get("inv_total")) or 0),
        "inv_types": float(_num(row.get("inv_types")) or 0),
        "inv_useful_types": float(_num(row.get("inv_useful_types")) or 0),
        "has_food": 1.0 if row.get("has_food") else 0.0, "has_tool": 1.0 if row.get("has_tool") else 0.0,
        "armed": 1.0 if row.get("armed") else 0.0,
        "campaign_done_frac": float(camp_frac), "campaign_steps_done": float(steps_done),
        "monument_frac": float(mono_frac),
        "dist_spawn": (_num(row.get("dist_spawn")) or 0.0) / 100.0,
        "dist_home": (dist_home or 0.0) / 100.0,
        "health_delta_prev": health_delta, "moved_prev": moved / 10.0,
        "last_damage_amount": last_damage,
        "hour_sin": math.sin(2 * math.pi * hour / 24.0), "hour_cos": math.cos(2 * math.pi * hour / 24.0),
        "time_of_day_sin": tod_sin, "time_of_day_cos": tod_cos,
        "dusk_near": 1.0 if row.get("dusk_near") else 0.0,
        "after_dawn": 1.0 if row.get("after_dawn") else 0.0,
        "seconds_until_dusk": math.log1p(until_dusk) if until_dusk is not None else 0.0,
        "threat_count": threats, "in_combat": in_combat,
        "nearest_threat_dist": nearest_threat,
        "nearby_players_count": nearby_players,
        "home_distance": (dist_home or 0.0) / 100.0,
        "bed_distance": (bed_dist or 0.0) / 100.0,
        "bed_occupied": 1.0 if row.get("bed_occupied") else 0.0,
        "menu_v2": 1.0 if row.get("menu_version") == 2 else 0.0,
        "active_choice_elapsed": math.log1p(_num(row.get("active_choice_elapsed")) or 0.0),
        "active_choice_progress": _num(row.get("active_choice_progress")) or 0.0,
    }
    for key in ("trees", "ore", "natural_ground", "food_animals", "berries",
                "dropped_items", "crafted_table", "bed", "water"):
        v = _num(r.get(key)) if isinstance(r, dict) else None
        values[f"res_{key}"] = min(v or 0.0, 20.0) / 10.0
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
