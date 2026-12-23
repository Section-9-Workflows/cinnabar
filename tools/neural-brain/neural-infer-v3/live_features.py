"""Observation-to-row mapping for live menu-v2 neural inference.

Turns a live brain observation into the learner's schema-2.0 row shape.
Values and normalisation come from the learner's extraction code
(``extract.py`` and ``features.py``); no new features are invented.
"""
from __future__ import annotations

import json
import math

try:
    from .schema import IGNORED_PLAYERS, USEFUL_ITEM_TOKENS
except ImportError:
    from neural_brain.schema import IGNORED_PLAYERS, USEFUL_ITEM_TOKENS


def _num(value):
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    if not math.isfinite(value):
        return None
    return float(value)


def _useful_types(inv: dict) -> int:
    types = {str(k).lower() for k in inv if any(t in str(k).lower() for t in USEFUL_ITEM_TOKENS)}
    return min(len(types), 10)


def observation_to_row(obs: dict, prev: dict | None) -> dict:
    """Map one live observation into the learner's schema-2.0 row fields."""
    position = obs.get("position") or [None, None, None]
    inv = obs.get("inventory") or {}
    campaign = obs.get("campaign") or {}
    sites = obs.get("sites") or {}
    spawn = sites.get("spawn") or []
    home = sites.get("home")
    dist_spawn = None
    if len(position) >= 3 and len(spawn) >= 3 and position[0] is not None:
        dist_spawn = math.hypot(position[0] - spawn[0], position[2] - spawn[2])
    dist_home = None
    if home and len(position) >= 3 and position[0] is not None:
        dist_home = math.hypot(position[0] - home[0], position[2] - home[2])
    players = [str(p) for p in (obs.get("players_online") or [])]
    others = [p for p in players if p not in IGNORED_PLAYERS]
    damage = obs.get("last_damage")
    damage_amount = _num(damage.get("amount")) if isinstance(damage, dict) else _num(damage)
    candidates = [c.get("id") for c in (obs.get("candidates") or []) if isinstance(c, dict)]
    ts = _num(obs.get("received_at"))
    if ts is None:
        ts = _num(obs.get("t")) or 0.0
    bed = obs.get("bed") if isinstance(obs.get("bed"), dict) else {}
    return {
        "health": _num(obs.get("health")),
        "hunger": _num(obs.get("hunger")),
        "pos_x": _num(position[0]) if len(position) > 0 else None,
        "pos_y": _num(position[1]) if len(position) > 1 else None,
        "pos_z": _num(position[2]) if len(position) > 2 else None,
        "night": bool(obs.get("night")),
        "storm": bool(obs.get("storm")),
        "shelter_closed": bool(obs.get("shelter_closed")),
        "progress_age_seconds": _num(obs.get("progress_age_seconds")) or 0.0,
        "players_online_count": len(players),
        "other_players_count": len(others),
        "campaign_json": json.dumps(campaign, default=str),
        "inv_total": sum(v for v in inv.values() if isinstance(v, (int, float)) and not isinstance(v, bool)),
        "inv_types": len(inv),
        "inv_useful_types": _useful_types(inv),
        "has_food": any(t in str(k).lower() for k in inv for t in ("apple", "bread", "food", "meat", "carrot")),
        "has_tool": any(t in str(k).lower() for k in inv for t in ("pickaxe", "axe", "shovel", "sword")),
        "armed": any("sword" in str(k) for k in inv),
        "last_damage_amount": damage_amount,
        "dist_spawn": dist_spawn,
        "dist_home": dist_home,
        "candidates_json": json.dumps(candidates),
        "ts": ts,
        "objective": str(obs.get("objective") or "unknown"),
        "menu_version": _num(obs.get("menu_version")),
        "time_of_day": _num(obs.get("time_of_day")),
        "dusk_near": bool(obs.get("dusk_near")),
        "after_dawn": bool(obs.get("after_dawn")),
        "seconds_until_dusk": _num(obs.get("seconds_until_dusk")),
        "dimension": _num(obs.get("dimension")),
        "threats_json": json.dumps(obs.get("threats") or [], default=str),
        "nearby_players_count": len(obs.get("nearby_players") or []),
        "in_combat": bool(obs.get("in_combat")),
        "nearby_resources_json": json.dumps(obs.get("nearby_resources") or {}, default=str),
        "bed_distance": _num(obs.get("bed_distance")),
        "bed_occupied": bool(bed.get("occupied")),
    }


def reset_reason(obs: dict, prev: dict | None, model_hash: str, prev_model_hash: str | None) -> str | None:
    """Return the discontinuity that must clear GRU state, or None.

    The reasons mirror ``extract.py``: session/death/respawn/epoch/model
    change/teleport/seq gap. The service adds a model-hash change so a
    served-model swap never carries hidden state across weights.
    """
    if prev is None:
        return "session_start"
    if obs.get("life_state") == "dead" or obs.get("alive") is False or (
        isinstance(obs.get("health"), (int, float)) and obs["health"] <= 0
    ):
        return "death"
    state = str(obs.get("respawn_state") or "none")
    if state != "none" and str(prev.get("respawn_state") or "none") == "none":
        return "respawn"
    if obs.get("life_state") in ("respawn_search", "respawn_hold", "respawn_completing"):
        return "respawn"
    if obs.get("session") != prev.get("session"):
        return "session"
    if obs.get("epoch") != prev.get("epoch") or obs.get("_epoch") != prev.get("_epoch"):
        return "epoch"
    if prev_model_hash is not None and model_hash != prev_model_hash:
        return "model_change"
    p0, p1 = prev.get("position") or [], obs.get("position") or []
    if len(p0) >= 3 and len(p1) >= 3 and p0[0] is not None and p1[0] is not None \
            and math.hypot(p1[0] - p0[0], p1[2] - p0[2]) > 50.0:
        return "teleport"
    seq, pseq = obs.get("seq"), prev.get("seq")
    if isinstance(seq, int) and isinstance(pseq, int) and seq - pseq > 10:
        return "seq_gap"
    return None
