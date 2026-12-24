#!/usr/bin/env python3
"""Live evaluation scoreboard: server-confirmed events only.

Reads the brain archive (live episode files in the manders-brain pod and,
when GCS credentials are present, immutable GCS segments) plus the brain's
version history, then reports per-window gameplay gains. A window is a span
where client build, brain commit and served model are all constant; windows
where several pieces change within 120 seconds are marked not attributable.

Only server-confirmed events count:
- an item gain counts when an outcome frame reports a positive
  delta.inventory for it, and it is retained when it is still present in
  the last observation inventory of the window;
- a craft counts when the confirming outcome carries the crafted item;
- food counts when an outcome reports delta.hunger > 0;
- home closure is an observation shelter_closed false->true transition,
  a return is a succeeded go_home outcome;
- deaths are alive->dead observation transitions, timed in Eastern.

Prose, proposals and unconfirmed picks never count. No record is invented:
missing fields stay missing and are reported as not observed.

Run (from the repo root, cluster access required):
  python3 tools/eval/eval_scoreboard.py --hours 24
  python3 tools/eval/eval_scoreboard.py --since 2026-12-23T09:25:00-05:00
  python3 tools/eval/eval_scoreboard.py --ladder --since 2026-12-23T00:00:00-05:00 --until 2026-12-24T00:00:00-05:00
Inside the brain pod (GCS segment mode):
  kubectl -n section9-brain exec deploy/manders-brain -c brain -- \
    python3 - --gcs --hours 24 < tools/eval/eval_scoreboard.py
"""
from __future__ import annotations

import argparse
import gzip
import hashlib
import hmac
import json
import os
import subprocess
import sys
import urllib.parse
import urllib.request
import xml.etree.ElementTree as ET
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone
from zoneinfo import ZoneInfo

EASTERN = ZoneInfo("America/New_York")
NS = "section9-brain"
DEPLOY = "manders-brain"
CRAFTED = {
    "minecraft:oak_planks", "minecraft:planks", "planks",
    "minecraft:crafting_table", "minecraft:stick", "minecraft:sticks",
    "minecraft:wooden_sword", "minecraft:wooden_pickaxe",
    "minecraft:wooden_axe", "minecraft:wooden_shovel",
    "minecraft:stone_sword", "minecraft:stone_pickaxe",
    "minecraft:stone_axe", "minecraft:stone_shovel",
    "minecraft:oak_door", "minecraft:wooden_door", "minecraft:bed",
    "minecraft:white_bed", "minecraft:red_bed",
}
LOG_ITEMS = {"minecraft:oak_log", "minecraft:log", "minecraft:spruce_log",
             "minecraft:birch_log", "oak_log", "log"}


def et(ts: float) -> str:
    return datetime.fromtimestamp(ts, EASTERN).strftime("%Y-%m-%d %I:%M:%S %p EST")


def kubectl_cat(path: str, timeout: int = 60) -> bytes:
    try:
        cmd = ["kubectl", "-n", NS, "exec", f"deploy/{DEPLOY}", "-c",
               "brain", "--", "cat", path]
        return subprocess.run(cmd, capture_output=True, timeout=timeout,
                              check=True).stdout
    except (FileNotFoundError, subprocess.CalledProcessError):
        # Inside the brain pod there is no kubectl: read /data directly.
        with open(path, "rb") as fh:
            return fh.read()


def iter_jsonl(raw: bytes):
    for line in raw.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            yield json.loads(line)
        except json.JSONDecodeError:
            continue


# --- GCS (stdlib GOOG4-HMAC-SHA256, same scheme as manders_brain.gcs) ---
def _sign(method, bucket, key, headers, payload_sha, ak, sk):
    now = datetime.now(timezone.utc)
    amz, stamp = now.strftime("%Y%m%dT%H%M%SZ"), now.strftime("%Y%m%d")
    uri = f"/{bucket}/" + urllib.parse.quote(key.lstrip("/"), safe="/-_.~")
    hdrs = {k.lower(): str(v).strip() for k, v in headers.items()}
    hdrs.update({"host": "storage.googleapis.com", "x-goog-date": amz,
                 "x-goog-content-sha256": payload_sha})
    names = sorted(hdrs)
    canon = "\n".join([method, uri, "",
                       "".join(f"{k}:{hdrs[k]}\n" for k in names),
                       ";".join(names), payload_sha])
    scope = f"{stamp}/auto/storage/goog4_request"
    to_sign = "\n".join(["GOOG4-HMAC-SHA256", amz, scope,
                         hashlib.sha256(canon.encode()).hexdigest()])
    def hm(k, m):
        return hmac.new(k, m.encode(), hashlib.sha256).digest()
    k1 = hm(("GOOG4" + sk).encode(), stamp)
    k2 = hm(k1, "auto")
    k3 = hm(k2, "storage")
    k4 = hm(k3, "goog4_request")
    sig = hmac.new(k4, to_sign.encode(), hashlib.sha256).hexdigest()
    hdrs["authorization"] = (f"GOOG4-HMAC-SHA256 Credential={ak}/{scope}, "
                             f"SignedHeaders={';'.join(names)}, Signature={sig}")
    return f"https://storage.googleapis.com{uri}", hdrs


def gcs_records(bucket, prefix, since, until):
    ak = os.environ.get("MANDERS_GCS_ACCESS_KEY_ID", "").strip()
    sk = os.environ.get("MANDERS_GCS_SECRET_ACCESS_KEY", "").strip()
    if not (ak and sk):
        return
    empty = hashlib.sha256(b"").hexdigest()
    url, hdrs = _sign("GET", bucket, "", {"x-goog-date": ""}, empty, ak, sk)
    # List via XML API: GET /bucket?prefix=...
    list_url = (f"https://storage.googleapis.com/{bucket}"
                f"?prefix={urllib.parse.quote(prefix)}")
    _, lhdrs = _sign("GET", bucket, "", {}, empty, ak, sk)
    req = urllib.request.Request(list_url, headers=lhdrs, method="GET")
    with urllib.request.urlopen(req, timeout=60) as resp:
        root = ET.fromstring(resp.read())
    ns = "{http://doc.s3.amazonaws.com/2006-03-01}"
    for contents in root.iter(f"{ns}Contents"):
        key = contents.findtext(f"{ns}Key") or ""
        if not key.endswith(".gz"):
            continue
        gurl, ghdrs = _sign("GET", bucket, key, {}, empty, ak, sk)
        greq = urllib.request.Request(gurl, headers=ghdrs, method="GET")
        with urllib.request.urlopen(greq, timeout=60) as resp:
            payload = gzip.decompress(resp.read())
        for rec in iter_jsonl(payload):
            t = rec_time(rec)
            if t is not None and since <= t <= until:
                yield rec


def rec_time(rec) -> float | None:
    for key in ("received_at", "observation_state_at", "ended_at", "at"):
        value = rec.get(key)
        if isinstance(value, (int, float)):
            return float(value)
    return None


def build_windows(changes, start, end):
    """Windows where (brain, game, model) are constant."""
    points = sorted(changes, key=lambda c: c.get("at", 0))
    state = {"brain": "unknown", "game": "unknown", "model": "unknown"}
    for c in points:
        if c.get("at", 0) <= start:
            apply_change(state, c)
    bounds = [start]
    marks = []
    for c in points:
        at = c.get("at", 0)
        if start < at < end:
            bounds.append(at)
            marks.append(c)
    bounds.append(end)
    windows = []
    cur = dict(state)
    for i in range(len(bounds) - 1):
        w = {"start": bounds[i], "end": bounds[i + 1], **cur,
             "attributable": True}
        if i < len(marks):
            change = marks[i]
            # A second change within 120s makes the short window ambiguous.
            if w["end"] - w["start"] < 120:
                w["attributable"] = False
            apply_change(cur, change)
        windows.append(w)
    return [w for w in windows if w["end"] > w["start"]]


def apply_change(state, change):
    piece = change.get("piece")
    to = change.get("to") or {}
    if piece == "brain":
        state["brain"] = str(to.get("commit", "unknown"))[:12]
    elif piece == "game":
        state["game"] = str(to.get("build", "unknown"))
    elif piece in ("neural_model", "model"):
        state["model"] = str(to.get("sha256") or to.get("version")
                             or "unknown")[:12]


FOOD_ITEMS = {"minecraft:apple", "minecraft:cooked_beef",
              "minecraft:cooked_porkchop", "minecraft:bread",
              "minecraft:carrot", "minecraft:potato",
              "minecraft:beef", "minecraft:porkchop",
              "minecraft:mutton", "minecraft:cooked_mutton"}
WOOD_TOOLS = {"minecraft:wooden_sword", "minecraft:wooden_pickaxe",
              "minecraft:wooden_axe", "minecraft:wooden_shovel"}
TABLE_ITEMS = {"minecraft:crafting_table"}


def stage_checks(records, retain_seconds: float = 120.0):
    """Stage success checks for demonstration capture, confirmed only.

    Each check reads named fields and records its failure reason; a
    stage with no confirming event is NOT OBSERVED, never passed.
    1 log: outcome(status=succeeded, delta.inventory log>0) then the
      item stays in observation.inventory for retain_seconds with no
      death (observation.alive false) in between.
    2 craft: table from delta.inventory or placed_block, then a wooden
      tool in delta.inventory at a later ended_at.
    3 food: food item in delta.inventory, then an outcome with
      delta.hunger > 0.05 at a later ended_at.
    4 shelter: observation.shelter_closed false->true while night, then
      observation.night false with alive true and no death in between.
    """
    obs = [r for r in records if r.get("kind") == "observation"]
    obs.sort(key=lambda r: rec_time(r) or 0)
    outs, seen = [], set()
    for r in records:
        if r.get("kind") in ("outcome", "menu_v2_outcome"):
            key = (r.get("decision_id"), r.get("ended_at"),
                   r.get("choice"))
            if key not in seen:
                seen.add(key)
                outs.append(r)
    outs.sort(key=lambda r: rec_time(r) or 0)
    result = {}

    def fail(stage, reason, at=None):
        result[stage] = {"status": "FAIL", "reason": reason, "at": at}

    # Stage 1: log acquired and retained.
    log_at, log_item = None, None
    for r in outs:
        if r.get("status") != "succeeded":
            continue
        for item, n in ((r.get("delta") or {}).get("inventory")
                        or {}).items():
            if item in LOG_ITEMS and isinstance(n, (int, float)) and n > 0:
                log_at, log_item = rec_time(r), item
                break
        if log_at is not None:
            break
    if log_at is None:
        result["stage1_log"] = {"status": "NOT OBSERVED",
                                "reason": "no succeeded outcome with "
                                          "delta.inventory log > 0"}
    else:
        died = next((rec_time(o) for o in obs
                     if log_at < (rec_time(o) or 0)
                     <= log_at + retain_seconds
                     and not o.get("alive")), None)
        held = any((rec_time(o) or 0) >= log_at + retain_seconds
                   and (o.get("inventory") or {}).get(log_item, 0) > 0
                   for o in obs)
        if died is not None:
            fail("stage1_log", f"died at {et(died)} before retention "
                               f"window ended", log_at)
        elif held:
            result["stage1_log"] = {"status": "PASS",
                                    "reason": f"{log_item} held "
                                              f"{retain_seconds:.0f}s",
                                    "at": log_at}
        else:
            fail("stage1_log", "log not in inventory after retention "
                               "window", log_at)

    # Stage 2: table, then wooden tool.
    table_at = None
    for r in outs:
        if r.get("status") != "succeeded":
            continue
        delta = (r.get("delta") or {}).get("inventory") or {}
        if any(delta.get(i, 0) > 0 for i in TABLE_ITEMS) or \
                (r.get("confirmed_outcome") or {}).get("placed_block"):
            table_at = rec_time(r)
            break
    tool_at = None
    for r in outs:
        if r.get("status") != "succeeded":
            continue
        delta = (r.get("delta") or {}).get("inventory") or {}
        if any(delta.get(i, 0) > 0 for i in WOOD_TOOLS):
            tool_at = rec_time(r)
            break
    if table_at is None:
        result["stage2_craft"] = {"status": "NOT OBSERVED",
                                  "reason": "no succeeded outcome with "
                                            "crafting table"}
    elif tool_at is None:
        fail("stage2_craft", "table confirmed, no wooden tool followed",
             table_at)
    elif tool_at < table_at:
        fail("stage2_craft", "wooden tool predates table", tool_at)
    else:
        result["stage2_craft"] = {"status": "PASS",
                                  "reason": "table then wooden tool",
                                  "at": tool_at}

    # Stage 3: food acquired, then eaten with hunger rise.
    food_at = next((rec_time(r) for r in outs
                    if r.get("status") == "succeeded" and any(
                        ((r.get("delta") or {}).get("inventory")
                         or {}).get(i, 0) > 0 for i in FOOD_ITEMS)),
                   None)
    eat = next((r for r in outs
                if food_at is not None
                and (rec_time(r) or 0) >= food_at
                and ((r.get("delta") or {}).get("hunger") or 0) > 0.05),
               None)
    if food_at is None:
        result["stage3_food"] = {"status": "NOT OBSERVED",
                                 "reason": "no succeeded outcome with "
                                           "food item gained"}
    elif eat is None:
        fail("stage3_food", "food gained, no later hunger rise > 0.05",
             food_at)
    else:
        result["stage3_food"] = {
            "status": "PASS",
            "reason": f"hunger rise "
                      f"{(eat.get('delta') or {}).get('hunger')}",
            "at": rec_time(eat)}

    # Stage 4: closed shelter at night, alive at morning.
    close_at = None
    for prev, cur in zip(obs, obs[1:]):
        if not prev.get("shelter_closed") and cur.get("shelter_closed") \
                and cur.get("night"):
            close_at = rec_time(cur)
            break
    if close_at is None:
        result["stage4_shelter"] = {"status": "NOT OBSERVED",
                                    "reason": "no shelter_closed "
                                              "transition at night"}
    else:
        died = next((rec_time(o) for o in obs
                     if (rec_time(o) or 0) > close_at
                     and not o.get("alive")), None)
        morning = next((rec_time(o) for o in obs
                        if (rec_time(o) or 0) > close_at
                        and not o.get("night") and o.get("alive")), None)
        if morning is not None and (died is None or morning < died):
            result["stage4_shelter"] = {"status": "PASS",
                                        "reason": "alive at morning "
                                                  "after closure",
                                        "at": morning}
        elif died is not None:
            fail("stage4_shelter", f"died at {et(died)} before morning",
                 close_at)
        else:
            fail("stage4_shelter", "no morning observation after "
                                   "closure in window", close_at)
    return result


def session_sources(records):
    """action_source per session: explicit field only, else unknown.

    Live records today carry no action_source, so sessions report
    unknown rather than guessing neural. Capture sessions must stamp
    action_source (neural, teacher or owner) on session_started.
    """
    sources = {}
    for rec in records:
        src = rec.get("action_source")
        sess = rec.get("session")
        if src and sess:
            sources[sess] = str(src)
    return sources


def score_window(records):
    out = {
        "observations": 0, "alive_seconds": 0.0, "deaths": [],
        "gained": Counter(), "crafted": Counter(), "food_eaten": 0,
        "home_closures": 0, "home_returns": 0, "bed_placed": 0,
        "bed_slept": 0, "campaign_max": {}, "inventory_lost": [],
        "guard_refusals": 0, "escape_digs": 0, "chat_sends": 0,
        "last_inventory": {}, "outcomes_succeeded": 0,
    }
    seen_outcomes = set()
    prev_obs = None
    last_alive_inv = {}
    pending_death_inv = None
    for rec in sorted(records, key=lambda r: rec_time(r) or 0):
        kind = rec.get("kind")
        t = rec_time(rec) or 0
        if kind == "observation":
            out["observations"] += 1
            inv = rec.get("inventory") or {}
            if rec.get("alive"):
                out["last_inventory"] = dict(inv)
                last_alive_inv = dict(inv)
                if pending_death_inv is not None:
                    lost = {k: v - inv.get(k, 0)
                            for k, v in pending_death_inv.items()
                            if v - inv.get(k, 0) > 0}
                    if lost:
                        out["inventory_lost"].append(lost)
                    pending_death_inv = None
            if prev_obs is not None:
                dt = max(0.0, t - (rec_time(prev_obs) or t))
                if prev_obs.get("alive"):
                    out["alive_seconds"] += min(dt, 30.0)
                if prev_obs.get("alive") and not rec.get("alive"):
                    out["deaths"].append(t)
                    pending_death_inv = dict(last_alive_inv)
                if (not prev_obs.get("shelter_closed")
                        and rec.get("shelter_closed")):
                    out["home_closures"] += 1
                if prev_obs.get("bed") is None and rec.get("bed"):
                    out["bed_placed"] += 1
            camp = rec.get("campaign") or {}
            for key in ("kit_done", "home_done", "outfit_worn",
                        "monument_placed"):
                if isinstance(camp.get(key), (int, float)):
                    out["campaign_max"][key] = max(
                        out["campaign_max"].get(key, 0), camp[key])
            for entry in rec.get("chat") or []:
                if isinstance(entry, dict) and "sent" in str(
                        entry.get("kind", "")) and "received" not in str(
                        entry.get("kind", "")):
                    out["chat_sends"] += 1
            prev_obs = rec
        elif kind in ("outcome", "menu_v2_outcome"):
            dedupe = (rec.get("decision_id"), rec.get("ended_at"),
                      rec.get("choice"))
            if dedupe in seen_outcomes:
                continue
            seen_outcomes.add(dedupe)
            delta = (rec.get("delta") or {}).get("inventory") or {}
            choice = rec.get("choice") or ""
            if rec.get("status") == "succeeded":
                out["outcomes_succeeded"] += 1
                for item, n in delta.items():
                    if isinstance(n, (int, float)) and n > 0:
                        out["gained"][item] += int(n)
                        if item in CRAFTED:
                            out["crafted"][item] += int(n)
                if (rec.get("delta") or {}).get("hunger", 0) > 0:
                    out["food_eaten"] += 1
                if choice == "go_home":
                    out["home_returns"] += 1
                if choice == "dig_out":
                    out["escape_digs"] += 1
                if choice == "rest" and prev_obs is not None \
                        and prev_obs.get("bed"):
                    out["bed_slept"] += 1
            if rec.get("status") == "failed" and rec.get("reason") in (
                    "local_rules", "structure_guard", "guard_refused"):
                out["guard_refusals"] += 1
        elif kind == "menu_v2_decision":
            intervention = rec.get("intervention") or {}
            if intervention or rec.get("continue_override"):
                if "guard" in str(rec.get("continue_override_reason") or ""):
                    out["guard_refusals"] += 1
    retained = {k: v for k, v in out["gained"].items()
                if out["last_inventory"].get(k, 0) > 0}
    out["retained"] = retained
    out["deaths_per_alive_hour"] = (
        round(len(out["deaths"]) / (out["alive_seconds"] / 3600.0), 2)
        if out["alive_seconds"] > 0 else None)
    return out


def fmt_window(w, s) -> str:
    flag = "" if w["attributable"] else " [not attributable: overlapping changes]"
    lines = [
        f"### Window {et(w['start'])} -> {et(w['end'])}{flag}",
        f"- Builds: client `{w['game']}`, brain `{w['brain']}`, "
        f"model `{w['model']}`",
        f"- Observations: {s['observations']}; alive "
        f"{s['alive_seconds'] / 3600.0:.2f} h; deaths "
        f"{len(s['deaths'])} ({s['deaths_per_alive_hour']}/alive h)",
    ]
    for t in s["deaths"]:
        lines.append(f"  - death at {et(t)}")
    lines.append(f"- Gained (server-confirmed): "
                 f"{dict(s['gained']) or 'none observed'}")
    lines.append(f"- Retained at window end: "
                 f"{s['retained'] or 'none observed'}")
    lines.append(f"- Crafted: {dict(s['crafted']) or 'none observed'}")
    lines.append(f"- Food eaten (hunger rise): {s['food_eaten']}; "
                 f"home closures {s['home_closures']}, returns "
                 f"{s['home_returns']}; bed placed {s['bed_placed']}, "
                 f"slept {s['bed_slept']}")
    lines.append(f"- Campaign max: {s['campaign_max'] or 'not observed'}")
    lines.append(f"- Inventory lost on death: "
                 f"{s['inventory_lost'] or 'none observed'}")
    lines.append(f"- Safety: guard refusals {s['guard_refusals']}, "
                 f"escape digs {s['escape_digs']}, chat sends "
                 f"{s['chat_sends']}")
    return "\n".join(lines)


def fmt_stages(records_by_source, retain_seconds: float) -> list:
    lines = ["", "## Stage checks by action_source", ""]
    for source in sorted(records_by_source):
        stages = stage_checks(records_by_source[source],
                              retain_seconds)
        lines.append(f"### Source: {source}")
        for name, check in stages.items():
            at = f" at {et(check['at'])}" if check.get("at") else ""
            lines.append(f"- {name}: {check['status']}"
                         f"{at} ({check['reason']})")
    return lines


# --- Milestone ladder (extends the WS5 scoreboard) ---
PAUSE_WINDOWS = (
    {
        "start": datetime(2026, 12, 23, 14, 24, 18, tzinfo=EASTERN).timestamp(),
        "end": datetime(2026, 12, 23, 15, 24, 59, tzinfo=EASTERN).timestamp(),
        "label": "Dec 23 2:24-3:25 PM EST Realm pause",
    },
)
LADDER_RUNGS = (
    ("first_log", "Log"),
    ("planks", "Planks"),
    ("crafting_table", "Table"),
    ("wooden_pickaxe", "Wood pick"),
    ("cobblestone", "Cobble"),
    ("stone_tools", "Stone tools"),
    ("food_eaten", "Food eaten"),
    ("bed_placed", "Bed placed"),
    ("night_in_bed", "Night in bed"),
)
LADDER_ATTEMPTS = {
    "first_log": {"gather_wood", "collect_drops"},
    "planks": {"craft"},
    "crafting_table": {"craft"},
    "wooden_pickaxe": {"craft"},
    "cobblestone": {"mine", "collect_drops"},
    "stone_tools": {"craft", "mine"},
    "food_eaten": {"forage_food", "hunt_animals", "eat", "collect_drops"},
    "bed_placed": {"place_bed", "craft"},
    "night_in_bed": {"sleep_in_bed", "rest"},
}
STONE_TOOLS = {
    "minecraft:stone_pickaxe", "minecraft:stone_axe", "minecraft:stone_sword",
    "minecraft:stone_shovel", "minecraft:stone_hoe",
}
WOODEN_PICKAXE = {"minecraft:wooden_pickaxe", "wooden_pickaxe"}
BED_ITEMS = {"minecraft:bed", "minecraft:white_bed", "minecraft:red_bed", "bed"}
LADDER_FOOD_ITEMS = {
    "minecraft:apple", "minecraft:baked_potato", "minecraft:beef",
    "minecraft:beetroot", "minecraft:beetroot_soup", "minecraft:bread",
    "minecraft:cake", "minecraft:carrot", "minecraft:chicken",
    "minecraft:cod", "minecraft:cooked_beef", "minecraft:cooked_chicken",
    "minecraft:cooked_cod", "minecraft:cooked_mutton",
    "minecraft:cooked_porkchop", "minecraft:cooked_rabbit",
    "minecraft:cooked_salmon", "minecraft:cookie", "minecraft:dried_kelp",
    "minecraft:enchanted_golden_apple", "minecraft:glow_berries",
    "minecraft:golden_apple", "minecraft:golden_carrot",
    "minecraft:honey_bottle", "minecraft:melon_slice",
    "minecraft:mushroom_stew", "minecraft:mutton", "minecraft:porkchop",
    "minecraft:potato", "minecraft:pumpkin_pie", "minecraft:rabbit",
    "minecraft:rabbit_stew", "minecraft:rotten_flesh", "minecraft:salmon",
    "minecraft:suspicious_stew", "minecraft:sweet_berries",
    "minecraft:tropical_fish",
}


def in_pause(ts: float):
    for pause in PAUSE_WINDOWS:
        if pause["start"] <= ts < pause["end"]:
            return pause
    return None


def item_kind_flags(item: str) -> dict:
    raw = str(item or "").strip().lower()
    return {
        "first_log": raw in LOG_ITEMS or raw.endswith("_log") or raw.endswith("_stem"),
        "planks": raw in ("minecraft:planks", "planks") or raw.endswith("_planks"),
        "crafting_table": raw in TABLE_ITEMS or raw.endswith("crafting_table"),
        "wooden_pickaxe": raw in WOODEN_PICKAXE or raw.endswith("wooden_pickaxe"),
        "cobblestone": "cobblestone" in raw or raw.endswith("cobbled_deepslate"),
        "stone_tools": raw in STONE_TOOLS or any(raw.endswith(x) for x in (
            "stone_pickaxe", "stone_axe", "stone_sword", "stone_shovel", "stone_hoe")),
        "food": raw in LADDER_FOOD_ITEMS or raw in FOOD_ITEMS,
        "bed": raw in BED_ITEMS or raw.endswith("_bed"),
    }


def gcs_oauth_records(bucket, prefix, since, until):
    """Read GCS with the operator ADC. Never prints credential material."""
    cred_path = os.path.expanduser(
        "~/.config/gcloud/application_default_credentials.json")
    if not os.path.isfile(cred_path):
        raise FileNotFoundError("application default credentials missing")
    creds = json.loads(open(cred_path, encoding="utf-8").read())
    data = urllib.parse.urlencode({
        "client_id": creds["client_id"],
        "client_secret": creds["client_secret"],
        "refresh_token": creds["refresh_token"],
        "grant_type": "refresh_token",
    }).encode()
    req = urllib.request.Request(
        "https://oauth2.googleapis.com/token", data=data, method="POST")
    with urllib.request.urlopen(req, timeout=30) as resp:
        token = json.loads(resp.read())["access_token"]
    def list_prefix(list_prefix, delimiter=None):
        found, prefs, page = [], [], None
        while True:
            params = {"prefix": list_prefix, "maxResults": "1000"}
            if delimiter:
                params["delimiter"] = delimiter
            if page:
                params["pageToken"] = page
            url = (f"https://storage.googleapis.com/storage/v1/b/{bucket}/o?"
                   + urllib.parse.urlencode(params))
            greq = urllib.request.Request(
                url, headers={"Authorization": "Bearer " + token})
            with urllib.request.urlopen(greq, timeout=60) as resp:
                payload = json.loads(resp.read())
            found.extend(payload.get("items") or [])
            prefs.extend(payload.get("prefixes") or [])
            page = payload.get("nextPageToken")
            if not page:
                break
        return found, prefs

    prefixes = []
    if prefix.rstrip("/").endswith("fly-brain"):
        _, epoch_prefs = list_prefix(prefix if prefix.endswith("/") else prefix + "/",
                                     delimiter="/")
        for pref in epoch_prefs:
            name = pref.rstrip("/").split("/")[-1]
            try:
                ts = int(name.split("-")[1])
            except (IndexError, ValueError):
                continue
            if ts >= since - 12 * 3600 and ts < until + 3600:
                prefixes.append(pref + "brain/")
    else:
        prefixes.append(prefix)

    items = []
    for pref in prefixes:
        found, _ = list_prefix(pref)
        items.extend(found)
    items.sort(key=lambda obj: obj.get("name") or "")
    for obj in items:
        name = obj.get("name") or ""
        if not name.endswith(".ndjson.gz") and not name.endswith(".gz"):
            continue
        enc = urllib.parse.quote(name, safe="")
        durl = (f"https://storage.googleapis.com/storage/v1/b/{bucket}/o/"
                f"{enc}?alt=media")
        dreq = urllib.request.Request(
            durl, headers={"Authorization": "Bearer " + token})
        with urllib.request.urlopen(dreq, timeout=60) as resp:
            raw = gzip.decompress(resp.read())
        for rec in iter_jsonl(raw):
            t = rec_time(rec)
            if t is not None and since <= t <= until:
                yield rec


def receipt_marks(path: str) -> list:
    """Parse rollout times from the operator receipt file."""
    marks = []
    try:
        text = open(path, encoding="utf-8").read()
    except OSError:
        return marks
    for line in text.splitlines():
        if not line.startswith("## "):
            continue
        marks.append(line[3:].strip())
    return marks


def build_ladder_windows(changes, start, end):
    windows = build_windows(changes, start, end)
    out = []
    for w in windows:
        cuts = [(w["start"], w["end"], False, None)]
        for pause in PAUSE_WINDOWS:
            nxt = []
            for a, b, excl, reason in cuts:
                if b <= pause["start"] or a >= pause["end"]:
                    nxt.append((a, b, excl, reason))
                    continue
                if a < pause["start"]:
                    nxt.append((a, pause["start"], excl, reason))
                nxt.append((max(a, pause["start"]), min(b, pause["end"]),
                            True, pause["label"]))
                if b > pause["end"]:
                    nxt.append((pause["end"], b, excl, reason))
            cuts = nxt
        for a, b, excl, reason in cuts:
            if b > a:
                row = dict(w)
                row["start"], row["end"] = a, b
                row["excluded"] = excl
                row["exclude_reason"] = reason
                out.append(row)
    return out


def score_ladder_window(records, window):
    rungs = {key: {"reached": False, "at": None, "seconds_from_window": None,
                   "seconds_from_respawn": None, "attempts": 0, "failures": []}
             for key, _ in LADDER_RUNGS}
    deaths = []
    alive_seconds = 0.0
    longest = 0.0
    life_start = None
    last_respawn = window["start"]
    food_gathered = False
    food_count = 0
    prev_food_count = None
    night_bed_started = None
    prev = None
    seen = set()
    if window.get("excluded"):
        return {
            "rungs": rungs, "deaths": deaths, "alive_seconds": 0.0,
            "deaths_per_alive_hour": None, "longest_life_seconds": 0.0,
            "observations": 0,
        }
    obs_n = 0
    for rec in sorted(records, key=lambda r: rec_time(r) or 0):
        t = rec_time(rec) or 0
        if in_pause(t):
            continue
        kind = rec.get("kind")
        if kind == "observation":
            obs_n += 1
            inv = rec.get("inventory") or {}
            flags_hit = set()
            food_count = 0
            if isinstance(inv, dict):
                for item, n in inv.items():
                    if not isinstance(n, (int, float)) or n <= 0:
                        continue
                    flags = item_kind_flags(item)
                    for key in ("first_log", "planks", "crafting_table",
                                "wooden_pickaxe", "cobblestone", "stone_tools"):
                        if flags[key]:
                            flags_hit.add(key)
                    if flags["food"]:
                        food_gathered = True
                        food_count += int(n)
            if rec.get("bed"):
                flags_hit.add("bed_placed")
            for key in flags_hit:
                if not rungs[key]["reached"]:
                    rungs[key]["reached"] = True
                    rungs[key]["at"] = t
                    rungs[key]["seconds_from_window"] = round(max(0.0, t - window["start"]), 1)
                    rungs[key]["seconds_from_respawn"] = round(max(0.0, t - last_respawn), 1)
            alive = rec.get("alive")
            if prev is not None:
                dt = max(0.0, t - (rec_time(prev) or t))
                if prev.get("alive"):
                    alive_seconds += min(dt, 30.0)
                if prev.get("alive") and not alive:
                    deaths.append(t)
                    if life_start is not None:
                        longest = max(longest, t - life_start)
                    life_start = None
                    night_bed_started = None
                    food_gathered = False
                    food_count = 0
                prev_h = prev.get("hunger")
                cur_h = rec.get("hunger")
                if (isinstance(prev_h, (int, float)) and isinstance(cur_h, (int, float))
                        and cur_h > prev_h + 0.05 and food_gathered
                        and prev.get("alive") and alive
                        and prev_food_count is not None
                        and food_count < prev_food_count
                        and not rungs["food_eaten"]["reached"]):
                    rungs["food_eaten"]["reached"] = True
                    rungs["food_eaten"]["at"] = t
                    rungs["food_eaten"]["seconds_from_window"] = round(max(0.0, t - window["start"]), 1)
                    rungs["food_eaten"]["seconds_from_respawn"] = round(max(0.0, t - last_respawn), 1)
            if alive and life_start is None:
                life_start = t
                last_respawn = t
            in_bed = bool(rec.get("bed") or rec.get("sleeping"))
            if rec.get("night") and in_bed and alive:
                if night_bed_started is None:
                    night_bed_started = t
            if (night_bed_started is not None and prev is not None
                    and prev.get("night") and not rec.get("night") and alive
                    and not rungs["night_in_bed"]["reached"]):
                rungs["night_in_bed"]["reached"] = True
                rungs["night_in_bed"]["at"] = t
                rungs["night_in_bed"]["seconds_from_window"] = round(max(0.0, t - window["start"]), 1)
                rungs["night_in_bed"]["seconds_from_respawn"] = round(max(0.0, t - last_respawn), 1)
                night_bed_started = None
            prev = rec
            prev_food_count = food_count
        elif kind in ("outcome", "menu_v2_outcome"):
            key = (rec.get("decision_id"), rec.get("ended_at"), rec.get("choice"))
            if key in seen:
                continue
            seen.add(key)
            choice = rec.get("choice") or ""
            status = rec.get("status") or ""
            for name, choices in LADDER_ATTEMPTS.items():
                if choice in choices and not rungs[name]["reached"]:
                    rungs[name]["attempts"] += 1
                    if status in ("failed", "expired"):
                        rungs[name]["failures"].append({
                            "choice": choice,
                            "reason": rec.get("reason") or status,
                            "at": t,
                        })
            if status == "succeeded":
                delta = ((rec.get("delta") or {}).get("inventory") or {})
                for item, n in delta.items():
                    if not isinstance(n, (int, float)) or n <= 0:
                        continue
                    flags = item_kind_flags(item)
                    for rung in ("first_log", "planks", "crafting_table",
                                 "wooden_pickaxe", "cobblestone", "stone_tools"):
                        if flags[rung] and not rungs[rung]["reached"]:
                            rungs[rung]["reached"] = True
                            rungs[rung]["at"] = t
                            rungs[rung]["seconds_from_window"] = round(max(0.0, t - window["start"]), 1)
                            rungs[rung]["seconds_from_respawn"] = round(max(0.0, t - last_respawn), 1)
                    if flags["food"]:
                        food_gathered = True
                    if flags["bed"] and not rungs["bed_placed"]["reached"]:
                        rungs["bed_placed"]["reached"] = True
                        rungs["bed_placed"]["at"] = t
                hunger = (rec.get("delta") or {}).get("hunger")
                food_lost = False
                for item, n in delta.items():
                    if item_kind_flags(item)["food"] and isinstance(n, (int, float)) and n < 0:
                        food_lost = True
                if (isinstance(hunger, (int, float)) and hunger > 0.05
                        and food_gathered
                        and (food_lost or choice in ("eat", "forage_food", "hunt_animals"))
                        and not rungs["food_eaten"]["reached"]):
                    rungs["food_eaten"]["reached"] = True
                    rungs["food_eaten"]["at"] = t
                    rungs["food_eaten"]["seconds_from_window"] = round(max(0.0, t - window["start"]), 1)
                    rungs["food_eaten"]["seconds_from_respawn"] = round(max(0.0, t - last_respawn), 1)
            placed = (rec.get("confirmed_outcome") or {}).get("placed_block")
            if placed:
                flags = item_kind_flags(str(placed))
                if flags["crafting_table"] and not rungs["crafting_table"]["reached"]:
                    rungs["crafting_table"]["reached"] = True
                    rungs["crafting_table"]["at"] = t
                if flags["bed"] and not rungs["bed_placed"]["reached"]:
                    rungs["bed_placed"]["reached"] = True
                    rungs["bed_placed"]["at"] = t
    if life_start is not None:
        longest = max(longest, (window["end"] - life_start))
    dph = (round(len(deaths) / (alive_seconds / 3600.0), 2)
           if alive_seconds > 0 else None)
    return {
        "rungs": rungs, "deaths": deaths, "alive_seconds": alive_seconds,
        "deaths_per_alive_hour": dph, "longest_life_seconds": longest,
        "observations": obs_n,
    }


def fmt_ladder(windows, scored, receipts) -> list:
    lines = ["", "## Milestone ladder", "",
             "One row per client and brain build window. Times are Eastern. "
             "The Dec 23 2:24-3:25 PM EST Realm pause is excluded. "
             "A rung counts from a positive observation inventory, a succeeded "
             "outcome with a positive inventory delta, a hunger rise after "
             "gathered food with a food-count drop, a placed bed, or a night "
             "in bed through to morning.",
             ""]
    header = ("| Window (ET) | Client | Brain | "
              + " | ".join(label for _, label in LADDER_RUNGS)
              + " | Deaths/alive h | Longest life |")
    sep = "| " + " | ".join(["---"] * (5 + len(LADDER_RUNGS))) + " |"
    lines.extend([header, sep])
    any_reached = False
    for w, s in zip(windows, scored):
        span = f"{et(w['start'])} -> {et(w['end'])}"
        if w.get("excluded"):
            cells = ["excluded"] * len(LADDER_RUNGS)
            lines.append("| " + " | ".join(
                [span + " [excluded]", w.get("game", "-"), w.get("brain", "-")]
                + cells + ["-", "-"]) + " |")
            continue
        cells = []
        for key, _ in LADDER_RUNGS:
            rung = s["rungs"][key]
            if rung["reached"]:
                any_reached = True
                cells.append(f"yes {rung['seconds_from_window']}s")
            elif rung["attempts"]:
                cells.append(f"no ({rung['attempts']} tries)")
            else:
                cells.append("no")
        longest = s["longest_life_seconds"]
        long_s = f"{longest:.0f}s" if longest else "-"
        dph = s["deaths_per_alive_hour"]
        dph_s = "-" if dph is None else str(dph)
        lines.append("| " + " | ".join(
            [span, str(w.get("game", "-")), str(w.get("brain", "-"))]
            + cells
            + [f"{len(s['deaths'])} / {dph_s}", long_s]) + " |")
    lines.append("")
    if any_reached:
        lines.append("At least one rung was reached in this window.")
    else:
        lines.append("No rung was reached in this window.")
    lines.extend(["", "### Attempts and failure reasons", ""])
    for w, s in zip(windows, scored):
        if w.get("excluded"):
            lines.append(f"- {et(w['start'])} -> {et(w['end'])}: "
                         f"{w.get('exclude_reason')}")
            continue
        bits = []
        for key, label in LADDER_RUNGS:
            rung = s["rungs"][key]
            if rung["reached"]:
                bits.append(f"{label} reached at {et(rung['at'])} "
                            f"({rung['seconds_from_window']}s from window start, "
                            f"{rung['seconds_from_respawn']}s from respawn)")
            elif rung["failures"]:
                reasons = Counter(f["reason"] for f in rung["failures"])
                top = ", ".join(f"{r} x{n}" for r, n in reasons.most_common(3))
                bits.append(f"{label} not reached after {rung['attempts']} "
                            f"attempts ({top})")
            elif rung["attempts"]:
                bits.append(f"{label} not reached after {rung['attempts']} attempts")
        if bits:
            lines.append(f"- {et(w['start'])} {w.get('game')} / {w.get('brain')}: "
                         + "; ".join(bits))
        else:
            lines.append(f"- {et(w['start'])} {w.get('game')} / {w.get('brain')}: "
                         "no rung reached and no matching attempts recorded")
    if receipts:
        lines.extend(["", "Receipt headings used as rollout context:", ""])
        for mark in receipts[-12:]:
            lines.append(f"- {mark}")
    return lines


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--hours", type=float, default=24.0)
    ap.add_argument("--since", help="ISO start (overrides --hours)")
    ap.add_argument("--until", help="ISO end (default now)")
    ap.add_argument("--retain-seconds", type=float, default=120.0,
                    help="stage 1 retention window (default 120)")
    ap.add_argument("--gcs", action="store_true",
                    help="also read GCS segments (needs MANDERS_GCS_*)")
    ap.add_argument("--gcs-oauth", action="store_true",
                    help="read GCS with operator application default credentials")
    ap.add_argument("--ladder", action="store_true",
                    help="also report the timed milestone ladder")
    ap.add_argument("--receipts", default="/home/agent/cluster-brain/OPERATOR-DEPLOYMENT.md",
                    help="operator receipt file for build-window context")
    ap.add_argument("--out", help="write markdown scoreboard here")
    args = ap.parse_args()

    now = datetime.now(timezone.utc)
    end = (datetime.fromisoformat(args.until) if args.until else now)
    start_dt = (datetime.fromisoformat(args.since) if args.since
                else end - timedelta(hours=args.hours))
    start, end_ts = start_dt.timestamp(), end.timestamp()

    records = []
    try:
        vh = json.loads(kubectl_cat("/data/version_history.json"))
        changes = vh.get("changes", [])
    except Exception as exc:  # noqa: BLE001 - report, do not fabricate
        print(f"version_history unavailable: {exc}", file=sys.stderr)
        changes = []
    for path in ("/data/live_episodes.prev.jsonl",
                 "/data/live_episodes.jsonl"):
        try:
            for rec in iter_jsonl(kubectl_cat(path)):
                t = rec_time(rec)
                if t is not None and start <= t <= end_ts:
                    records.append(rec)
        except Exception as exc:  # noqa: BLE001
            print(f"{path} unavailable: {exc}", file=sys.stderr)
    if args.gcs:
        bucket = os.environ.get("MANDERS_GCS_BUCKET", "").strip()
        if bucket:
            try:
                records.extend(gcs_records(bucket, "segments/",
                                           start, end_ts))
            except Exception as exc:  # noqa: BLE001 - listing may be denied
                print(f"GCS segment listing unavailable: {exc}",
                      file=sys.stderr)
    if args.gcs_oauth or args.ladder:
        bucket = os.environ.get("MANDERS_GCS_BUCKET",
                                "batou-box-manders-training").strip()
        try:
            before = len(records)
            records.extend(gcs_oauth_records(
                bucket, "segments/fly-brain/", start, end_ts))
            print(f"GCS oauth records added: {len(records) - before}",
                  file=sys.stderr)
        except Exception as exc:  # noqa: BLE001
            print(f"GCS oauth listing unavailable: {exc}", file=sys.stderr)
        deduped = []
        seen_keys = set()
        for rec in records:
            key = (rec.get("kind"), rec.get("_epoch"), rec.get("_seq"),
                   rec.get("received_at"), rec.get("ended_at"),
                   rec.get("decision_id"), rec.get("session"))
            if key in seen_keys:
                continue
            seen_keys.add(key)
            deduped.append(rec)
        records = deduped

    windows = build_windows(changes, start, end_ts)
    by_window = defaultdict(list)
    for rec in records:
        t = rec_time(rec)
        if t is None:
            continue
        for i, w in enumerate(windows):
            if w["start"] <= t < w["end"] or (i == len(windows) - 1
                                              and t == w["end"]):
                by_window[i].append(rec)
                break

    header = [
        "# EVAL-SCOREBOARD",
        "",
        f"Generated {et(end_ts)} from real archive records only. "
        f"Window: {et(start)} -> {et(end_ts)}. "
        f"Records in window: {len(records)}.",
        "",
        "Dec 14 reference (reported milestones, not counted here): "
        "KIT:OK, Chapter 2 reached, HOME 2/5. Prose is never a count.",
        "",
    ]
    body = [fmt_window(w, score_window(by_window.get(i, [])))
            for i, w in enumerate(windows)]
    sources = session_sources(records)
    by_source = defaultdict(list)
    for rec in records:
        by_source[sources.get(rec.get("session"), "unknown")].append(rec)
    body.extend(fmt_stages(by_source, args.retain_seconds))
    if args.ladder:
        ladder_windows = build_ladder_windows(changes, start, end_ts)
        ladder_scored = []
        for w in ladder_windows:
            recs = [r for r in records
                    if (rec_time(r) or 0) >= w["start"]
                    and (rec_time(r) or 0) < w["end"]]
            ladder_scored.append(score_ladder_window(recs, w))
        body.extend(fmt_ladder(ladder_windows, ladder_scored,
                               receipt_marks(args.receipts)))
    # Archive hourly buckets (brain scoreboard aggregated over GCS
    # segments) extend coverage beyond the two live episode files.
    try:
        board = json.loads(kubectl_cat("/data/outcome_scoreboard.json"))
        rows = ["", "## Archive hourly buckets (GCS-segment scoreboard)",
                "",
                "| Hour (EST) | Deaths | Alive h | Logs/planks/food "
                "gained | Client builds | Model |",
                "| --- | --- | --- | --- | --- | --- |"]
        for bucket in board.get("buckets", []):
            hs = bucket.get("hour_start", 0)
            if not (start <= hs <= end_ts):
                continue
            gained = bucket.get("items_gained", {})
            gained_s = "/".join(str(gained.get(k, 0)) for k in
                                ("logs", "planks", "food"))
            builds = ",".join((bucket.get("client_builds") or {}).keys())
            model = str(bucket.get("latest_model_hash", ""))[:12]
            alive_h = bucket.get("time_alive_seconds", 0) / 3600.0
            rows.append(f"| {et(hs)} | {bucket.get('deaths', 0)} | "
                        f"{alive_h:.2f} | {gained_s} | {builds} | "
                        f"{model} |")
        if len(rows) > 6:
            body.extend(rows)
    except Exception as exc:  # noqa: BLE001
        print(f"outcome_scoreboard unavailable: {exc}", file=sys.stderr)
    text = "\n".join(header + body) + "\n"
    if args.out:
        with open(args.out, "w", encoding="utf-8") as fh:
            fh.write(text)
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
