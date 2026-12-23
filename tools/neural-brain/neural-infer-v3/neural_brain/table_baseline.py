"""Served table model (r6) scoring, replicated from the exec15 trainer.

Cell keys are rich -> mid -> coarse with shrinkage already baked into the
published cells; lookup falls back rich, then mid, then coarse, then the
model's ``base_value``. This is an evaluation baseline only — it never
publishes or serves anything.
"""
from __future__ import annotations

import json
import math

from .schema import IGNORED_PLAYERS


def feature_keys(row: dict, candidate: str, _parsed: tuple | None = None) -> tuple[str, str, str]:
    if _parsed is not None:
        campaign, inv, players = _parsed
    else:
        try:
            campaign = json.loads(row.get("campaign_json") or "{}")
        except Exception:
            campaign = {}
        try:
            inv = json.loads(row.get("inventory_json") or "{}")
        except Exception:
            inv = {}
        try:
            players = json.loads(row.get("players_online_json") or "[]")
        except Exception:
            players = []
    context = "night" if (row.get("night") or row.get("storm")) else "day"
    health = row.get("health")
    band = "hurt" if isinstance(health, (int, float)) and health < 0.65 else "well"
    band3 = "critical" if isinstance(health, (int, float)) and health < 0.35 else band
    armed = bool(row.get("armed"))
    dist_spawn = row.get("dist_spawn")
    zone = "unknown" if dist_spawn is None else ("near_spawn" if dist_spawn < 30 else "away")
    hunger = row.get("hunger")
    hunger_band = ("empty" if isinstance(hunger, (int, float)) and hunger <= 0.25
                   else "low" if isinstance(hunger, (int, float)) and hunger <= 0.6
                   else "fed" if isinstance(hunger, (int, float)) else "unknown")
    has_food = bool(row.get("has_food"))
    has_tool = bool(row.get("has_tool"))
    chapter = str(campaign.get("chapter") or campaign.get("chapter_index") or "unknown")
    shelter = "sealed" if row.get("shelter_closed") else "open"
    others = "others" if any(str(p) not in IGNORED_PLAYERS for p in players) else "alone"
    mid = f"{candidate}|{context}|{band3}|{'armed' if armed else 'unarmed'}|{zone}"
    rich = (f"{mid}|{hunger_band}|{'food' if has_food else 'nofood'}|"
            f"{'tool' if has_tool else 'notool'}|{chapter}|{shelter}|{others}")
    coarse = f"{candidate}|{context}|{band}"
    return rich, mid, coarse


def _parse_row(row: dict) -> tuple:
    try:
        campaign = json.loads(row.get("campaign_json") or "{}")
    except Exception:
        campaign = {}
    try:
        inv = json.loads(row.get("inventory_json") or "{}")
    except Exception:
        inv = {}
    try:
        players = json.loads(row.get("players_online_json") or "[]")
    except Exception:
        players = []
    return campaign, inv, players


class TableModel:
    def __init__(self, payload: dict):
        self.payload = payload
        self.cells = payload.get("cells") or {}
        self.base_value = float(payload.get("base_value", 0.0))
        self.version = payload.get("version")

    def value(self, row: dict, candidate: str) -> float:
        for key in feature_keys(row, candidate, _parse_row(row)):
            cell = self.cells.get(key)
            if cell is not None:
                return float(cell.get("value", self.base_value))
        return self.base_value

    def death_rate(self, row: dict, candidate: str) -> float:
        for key in feature_keys(row, candidate, _parse_row(row)):
            cell = self.cells.get(key)
            if cell is not None and cell.get("death_rate_60s") is not None:
                return float(cell["death_rate_60s"])
        return 0.05

    def pick(self, row: dict, offered: list[str]) -> str | None:
        parsed = _parse_row(row)
        best, best_value = None, None
        for cand in offered:
            v = self.base_value
            for key in feature_keys(row, cand, parsed):
                cell = self.cells.get(key)
                if cell is not None:
                    v = float(cell.get("value", self.base_value))
                    break
            if best_value is None or v > best_value:
                best, best_value = cand, v
        return best
