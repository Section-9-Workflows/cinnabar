"""Extract real outcome records with before/after/delta into training steps.

Outcome records carry the choice, status, reason and real health, hunger and
inventory deltas for each decision. They are joined to the answering
observation's state and candidate list from the same GCS brain epoch, so
every training row has real state features and a real reward derived from its
outcome. No synthetic data is generated.
"""
from __future__ import annotations

import argparse
import bisect
import collections
import gzip
import json
import math
import os
import sys

sys.path.insert(0, "/home/agent/migration/baseline-work")
import gcs  # noqa: E402

from .schema import (  # noqa: E402
    CANDIDATES, DATASET_NAME, DEATH_HORIZON_SECONDS, IGNORED_PLAYERS,
    OUTCOME_HORIZON_SECONDS, SCHEMA_VERSION, USEFUL_ITEM_TOKENS,
    candidate_idx, outcome_reward,
)
from .features import encode_step, objective_idx, candidate_mask  # noqa: E402


def _num(v):
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) else None


def _useful_types(inv: dict) -> int:
    types = {str(k).lower() for k in inv if any(t in str(k).lower() for t in USEFUL_ITEM_TOKENS)}
    return min(len(types), 10)


def _campaign_counts(campaign) -> tuple[int, int]:
    if not isinstance(campaign, dict):
        return 0, 0
    steps = sum(int(_num(campaign.get(k)) or 0) for k in
                ("kit_done", "home_done", "hearth_done", "outfit_worn"))
    mono = _num(campaign.get("monument_placed"))
    return steps, int(mono) if mono is not None else 0


def _ts(rec) -> float | None:
    for key in ("received_at", "captured_at", "t"):
        v = _num(rec.get(key))
        if v is not None:
            return v
    return None


def read_lines(tok, bucket: str, name: str) -> list[dict]:
    raw = gcs.lines(tok, bucket, name)
    if name.endswith(".gz"):
        return raw
    return raw


def _follow_delta(obs_list: list[dict], idx: int, outcome: dict) -> dict:
    """Real deltas that followed a choice when its terminal delta is empty."""
    ended = _num(outcome.get("ended_at"))
    started = _num(outcome.get("started_at"))
    before = outcome.get("before") if isinstance(outcome.get("before"), dict) else {}
    h0, f0 = _num(before.get("health")), _num(before.get("hunger"))
    inv0 = before.get("inventory") if isinstance(before.get("inventory"), dict) else {}
    pos0 = (obs_list[idx].get("position") or [None, None, None])
    gained = {}
    moved = 0.0
    for nxt in obs_list[idx + 1:idx + 31]:
        ts = _ts(nxt)
        if ended is not None and ts is not None and ts > ended + 5.0:
            break
        if started is not None and ts is not None and ts < started:
            continue
        h1, f1 = _num(nxt.get("health")), _num(nxt.get("hunger"))
        if h1 is not None and h0 is not None and h1 > h0:
            h0 = h1
        if f1 is not None and f0 is not None and f1 > f0:
            f0 = f1
        inv1 = nxt.get("inventory") or {}
        for k, v in inv1.items():
            if isinstance(v, (int, float)) and v > int(inv0.get(k) or 0):
                gained[k] = int(v) - int(inv0.get(k) or 0)
        p = nxt.get("position") or []
        if len(p) >= 3 and len(pos0) >= 3 and _num(p[0]) is not None and _num(pos0[0]) is not None:
            moved = max(moved, math.hypot(p[0] - pos0[0], p[2] - pos0[2]))
    return {"health": (h0 - _num(before.get("health"))) if h0 is not None and _num(before.get("health")) is not None else 0.0,
            "hunger": (f0 - _num(before.get("hunger"))) if f0 is not None and _num(before.get("hunger")) is not None else 0.0,
            "inventory": gained, "moved": moved}


def _outcome_row(obs: dict, prev: dict | None, outcome: dict,
                 episode_id: str, step: int, follow: dict | None = None) -> dict:
    delta = outcome.get("delta") if isinstance(outcome.get("delta"), dict) else {}
    follow = follow if isinstance(follow, dict) else {}
    if not any(delta.values()) and (follow.get("inventory") or follow.get("moved", 0) >= 4.0
                                    or follow.get("health", 0) > 0 or follow.get("hunger", 0) > 0):
        delta = {
            "health": delta.get("health") or follow.get("health", 0.0),
            "hunger": delta.get("hunger") or follow.get("hunger", 0.0),
            "inventory": follow.get("inventory", {}),
        }
    active = obs.get("active_choice") if isinstance(obs.get("active_choice"), dict) else {}
    before = outcome.get("before") if isinstance(outcome.get("before"), dict) else {}
    after = outcome.get("after") if isinstance(outcome.get("after"), dict) else {}
    health0 = _num(before.get("health"))
    health1 = _num(after.get("health"))
    hunger0 = _num(before.get("hunger"))
    hunger1 = _num(after.get("hunger"))
    inv_before = before.get("inventory") if isinstance(before.get("inventory"), dict) else {}
    inv_after = after.get("inventory") if isinstance(after.get("inventory"), dict) else {}
    useful0 = _useful_types(inv_before)
    useful1 = _useful_types(inv_after)
    pos = obs.get("position") or [None, None, None]
    inv = obs.get("inventory") or {}
    campaign = obs.get("campaign") or {}
    sites = obs.get("sites") or {}
    spawn = sites.get("spawn") or []
    home = sites.get("home")
    dist_spawn = math.hypot(pos[0] - spawn[0], pos[2] - spawn[2]) if (
        len(pos) >= 3 and len(spawn) >= 3 and _num(pos[0]) is not None) else None
    dist_home = math.hypot(pos[0] - home[0], pos[2] - home[2]) if (
        home and len(pos) >= 3 and _num(pos[0]) is not None) else None
    players = [str(p) for p in (obs.get("players_online") or [])]
    others = [p for p in players if p not in IGNORED_PLAYERS]
    choices = [str(c.get("id")) for c in (obs.get("candidates") or []) if isinstance(c, dict)]
    status = str(outcome.get("status") or "unknown")
    reward = outcome_reward(delta, status, outcome.get("reason"),
                            outcome.get("choice"))
    died = int(status == "failed" and "died" in str(outcome.get("reason") or ""))
    return {
        "episode_id": episode_id, "step_in_episode": step,
        "ts": _ts(obs), "seq": obs.get("seq"), "session": obs.get("session"),
        "health": _num(obs.get("health")), "hunger": _num(obs.get("hunger")),
        "pos_x": _num(pos[0]) if len(pos) > 0 else None,
        "pos_y": _num(pos[1]) if len(pos) > 1 else None,
        "pos_z": _num(pos[2]) if len(pos) > 2 else None,
        "night": bool(obs.get("night")), "storm": bool(obs.get("storm")),
        "shelter_closed": bool(obs.get("shelter_closed")),
        "progress_age_seconds": _num(obs.get("progress_age_seconds")) or 0.0,
        "players_online_count": len(players), "other_players_count": len(others),
        "campaign_json": json.dumps(campaign, default=str),
        "inv_total": sum(v for v in inv.values() if isinstance(v, (int, float)) and not isinstance(v, bool)),
        "inv_types": len(inv), "inv_useful_types": _useful_types(inv),
        "has_food": any(t in str(k).lower() for k in inv for t in ("apple", "bread", "food", "meat", "carrot")),
        "has_tool": any(t in str(k).lower() for k in inv for t in ("pickaxe", "axe", "shovel", "sword")),
        "armed": any("sword" in str(k) for k in inv),
        "last_damage_amount": _num((obs.get("last_damage") or {}).get("amount"))
        if isinstance(obs.get("last_damage"), dict) else _num(obs.get("last_damage")),
        "dist_spawn": dist_spawn, "dist_home": dist_home,
        "candidates_json": json.dumps(choices),
        "menu_version": obs.get("menu_version"),
        "active_choice_elapsed": _num(active.get("elapsed_seconds")),
        "active_choice_progress": _num(active.get("progress"))
        if isinstance(active.get("progress"), (int, float)) else (
            1.0 if active.get("progress") else 0.0),
        "time_of_day": _num(obs.get("time_of_day")),
        "dusk_near": bool(obs.get("dusk_near")), "after_dawn": bool(obs.get("after_dawn")),
        "seconds_until_dusk": _num(obs.get("seconds_until_dusk")),
        "threats_json": json.dumps(obs.get("threats") or [], default=str),
        "nearby_players_json": json.dumps(obs.get("nearby_players") or [], default=str),
        "voxel_json": (json.dumps(obs["voxel"], separators=(",", ":"))
                       if isinstance(obs.get("voxel"), dict) else None),
        "in_combat": bool(obs.get("in_combat")),
        "nearby_resources_json": json.dumps(obs.get("nearby_resources") or {}, default=str),
        "bed_distance": _num(obs.get("bed_distance")),
        "bed_occupied": bool((obs.get("bed") or {}).get("occupied")) if isinstance(obs.get("bed"), dict) else False,
        "objective": str(obs.get("objective") or "unknown"),
        "choice": str(outcome.get("choice") or "continue"),
        "executed_action": str(outcome.get("choice")) if outcome.get("choice") else "",
        "status": status, "reason": outcome.get("reason"),
        "outcome_reward": reward,
        "died_60s": died, "died_180s": died,
        "duration_seconds": _num(outcome.get("duration_seconds")),
        "value": reward,
        "out_health_loss": 20.0 * max(0.0, health0 - health1) if health0 is not None and health1 is not None else 0.0,
        "out_food_loss": 20.0 * max(0.0, hunger0 - hunger1) if hunger0 is not None and hunger1 is not None else 0.0,
        "out_useful_items": max(0, useful1 - useful0),
        "out_campaign_steps": 0, "out_monument_blocks": 0,
        "out_stuck_minutes": 0.0, "out_not_sealed_at_dusk": 0,
        "_prev": prev,
    }


def extract_outcome_epoch(tok, epoch_prefix: str, items: list[dict]) -> list[dict]:
    """Join terminal outcome records to their answering observations."""
    records = []
    for item in items:
        records.extend(gcs.lines(tok, gcs.TRAIN_BUCKET, item["name"]))
    by_session = collections.defaultdict(list)
    outcomes = collections.defaultdict(list)
    for r in records:
        kind = r.get("kind")
        if kind == "observation":
            by_session[str(r.get("session") or "")].append(r)
        elif kind == "outcome" and (
                r.get("status") in ("succeeded", "failed", "fallback", "expired")
                or (isinstance(r.get("detail"), dict)
                    and r["detail"].get("label") == "death")):
            outcomes[str(r.get("session") or "")].append(r)
    rows = []
    for session, obs_list in by_session.items():
        obs_list.sort(key=lambda r: (r.get("seq") if isinstance(r.get("seq"), int) else 1 << 60,
                                     _ts(r) or 0.0))
        ts = [_ts(o) or 0.0 for o in obs_list]
        seqs = [o.get("seq") for o in obs_list]
        for out in outcomes.get(session, []):
            answer = out.get("answered_observation_seq")
            idx = None
            if isinstance(answer, int) and answer in seqs:
                idx = seqs.index(answer)
            else:
                target = _ts(out) or 0.0
                hi = bisect.bisect_right(ts, target)
                lo = max(0, hi - 5)
                near = [(abs(ts[i] - target), i) for i in range(lo, hi)]
                if near:
                    idx = min(near)[1]
            if idx is None:
                continue
            obs = obs_list[idx]
            prev = obs_list[idx - 1] if idx > 0 else None
            if out.get("status") is None:
                out = dict(out)
                out["status"] = "failed"
                out["reason"] = "died"
                out["choice"] = None
            cid = str(out.get("choice") or "")
            if cid and cid not in CANDIDATES and cid not in ("continue", "hide", "return_home", "relocate", "other"):
                continue
            choices = [str(c.get("id")) for c in (obs.get("candidates") or []) if isinstance(c, dict)]
            if choices and cid not in choices and cid != "fallback":
                continue
            follow = _follow_delta(obs_list, idx, out)
            row = _outcome_row(obs, prev, out, f"{session}:{epoch_prefix}", idx, follow)
            row["brain_epoch"] = epoch_prefix
            rows.append(row)
    return rows


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "data", "v2-outcomes"))
    ap.add_argument("--epochs", default=None, help="comma-separated brain-epoch ids; default all")
    args = ap.parse_args()
    import pyarrow as pa
    import pyarrow.parquet as pq
    from concurrent.futures import ThreadPoolExecutor

    tok = gcs.token()
    _, epoch_prefixes = gcs.gcs_list(tok, gcs.TRAIN_BUCKET, "segments/fly-brain/", delimiter="/")
    if args.epochs:
        wanted = set(args.epochs.split(","))
        epoch_prefixes = [e for e in epoch_prefixes if e.rstrip("/").split("/")[-1] in wanted]
    listed = {}
    for ep in epoch_prefixes:
        items, _ = gcs.gcs_list(tok, gcs.TRAIN_BUCKET, ep + "brain/")
        listed[ep.rstrip("/").split("/")[-1]] = sorted(items, key=lambda x: x["name"])
    os.makedirs(args.out, exist_ok=True)
    manifest = {"dataset": DATASET_NAME + "-outcomes", "schema_version": SCHEMA_VERSION, "shards": []}
    total = 0
    with ThreadPoolExecutor(max_workers=8) as pool:
        futures = {ep: pool.submit(extract_outcome_epoch, tok, ep, items)
                   for ep, items in listed.items()}
        for ep in listed:
            rows = futures[ep].result()
            for r in rows:
                r.pop("_prev", None)
            shard = os.path.join(args.out, f"{ep}.parquet")
            if rows:
                table = pa.table({k: [r.get(k) for r in rows] for k in rows[0]})
                pq.write_table(table, shard, compression="zstd")
                digest = __import__("hashlib").sha256(open(shard, "rb").read()).hexdigest()
            else:
                digest = None
            manifest["shards"].append({"brain_epoch": ep, "parquet": os.path.basename(shard) if rows else None,
                                       "parquet_sha256": digest, "rows": len(rows)})
            total += len(rows)
            print(f"{ep}: {len(rows)} outcome rows", flush=True)
    manifest["totals"] = {"rows": total}
    with open(os.path.join(args.out, "manifest.json"), "w") as fh:
        json.dump(manifest, fh, indent=1)
    print(json.dumps(manifest["totals"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
