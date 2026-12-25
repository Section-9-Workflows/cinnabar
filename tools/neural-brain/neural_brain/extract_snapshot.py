"""Extract a frozen GCS archive snapshot into episode+outcome training shards.

Reads only real captured telemetry from a local snapshot directory created
from ``batou-box-manders-training`` (never synthesizes frames, voxels,
outcomes or labels). Uses only the Python standard library so extraction can
run directly on the archive host without credentials ever leaving it.

Feature extraction mirrors ``neural-infer``'s ``live_features.py`` verbatim
(including episode reset boundaries and zeroed ``active_choice_elapsed`` /
``active_choice_progress``) so training inputs match live inference
bit-for-bit. Every real terminal ``outcome`` record is joined onto its
answering observation step inside its real episode along with its
``menu_v2_decision`` intervention provenance (``craft_boost``, ``bed_boost``,
``intervention``, ``explored``) and logged baseline scores.
"""
from __future__ import annotations

import argparse
import bisect
import collections
import datetime
import gzip
import hashlib
import json
import math
import os

from .schema import (
    CANDIDATES, DEATH_HORIZON_SECONDS, IGNORED_PLAYERS,
    OUTCOME_HORIZON_SECONDS, SCHEMA_VERSION, TELEPORT_JUMP_BLOCKS,
    USEFUL_ITEM_TOKENS, combined_value, outcome_value,
)


def _num(v):
    if isinstance(v, bool) or not isinstance(v, (int, float)):
        return None
    return float(v) if math.isfinite(v) else None


def _ts(rec: dict) -> float | None:
    for key in ("received_at", "captured_at", "t"):
        v = _num(rec.get(key))
        if v is not None:
            return v
    return None


def _useful_types(inv: dict) -> int:
    types = {
        str(k).lower() for k in inv
        if any(t in str(k).lower() for t in USEFUL_ITEM_TOKENS)
    }
    return min(len(types), 10)


def _campaign_counts(campaign) -> tuple[int, int]:
    if not isinstance(campaign, dict):
        return 0, 0
    steps = sum(
        int(_num(campaign.get(k)) or 0)
        for k in ("kit_done", "home_done", "hearth_done", "outfit_worn")
    )
    mono = _num(campaign.get("monument_placed"))
    return steps, int(mono) if mono is not None else 0


def _is_dead(obs: dict) -> bool:
    h = _num(obs.get("health"))
    return (
        obs.get("life_state") == "dead"
        or obs.get("alive") is False
        or (h is not None and h <= 0)
    )


def _reset_reason(obs: dict, prev: dict | None) -> str | None:
    """Mirror ``live_features.reset_reason`` for exact GRU episode splits."""
    if prev is None:
        return "session_start"
    if _is_dead(obs):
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
    p0, p1 = prev.get("position") or [], obs.get("position") or []
    if (
        len(p0) >= 3 and len(p1) >= 3
        and _num(p0[0]) is not None and _num(p1[0]) is not None
        and math.hypot(p1[0] - p0[0], p1[2] - p0[2]) > TELEPORT_JUMP_BLOCKS
    ):
        return "teleport"
    seq, pseq = obs.get("seq"), prev.get("seq")
    if isinstance(seq, int) and isinstance(pseq, int) and (seq < pseq or seq - pseq > 10):
        return "seq_gap"
    return None


def _obs_to_row(obs: dict) -> dict:
    """Mirror ``neural-infer/live_features.py::observation_to_row`` exactly."""
    pos = obs.get("position") or [None, None, None]
    inv = obs.get("inventory") or {}
    campaign = obs.get("campaign") or {}
    sites = obs.get("sites") or {}
    spawn = sites.get("spawn") or []
    home = sites.get("home")
    dist_spawn = None
    if len(pos) >= 3 and len(spawn) >= 3 and _num(pos[0]) is not None and _num(spawn[0]) is not None:
        dist_spawn = math.hypot(pos[0] - spawn[0], pos[2] - spawn[2])
    dist_home = None
    if home and len(pos) >= 3 and len(home) >= 3 and _num(pos[0]) is not None and _num(home[0]) is not None:
        dist_home = math.hypot(pos[0] - home[0], pos[2] - home[2])
    players = [str(p) for p in (obs.get("players_online") or [])]
    others = [p for p in players if p not in IGNORED_PLAYERS]
    damage = obs.get("last_damage")
    damage_amount = _num(damage.get("amount")) if isinstance(damage, dict) else _num(damage)
    candidates = [str(c.get("id")) for c in (obs.get("candidates") or []) if isinstance(c, dict)]
    ts = _num(obs.get("received_at"))
    if ts is None:
        ts = _num(obs.get("t")) or 0.0
    bed = obs.get("bed") if isinstance(obs.get("bed"), dict) else {}
    return {
        "ts": ts,
        "seq": obs.get("seq"),
        "session": obs.get("session"),
        "health": _num(obs.get("health")),
        "hunger": _num(obs.get("hunger")),
        "pos_x": _num(pos[0]) if len(pos) > 0 else None,
        "pos_y": _num(pos[1]) if len(pos) > 1 else None,
        "pos_z": _num(pos[2]) if len(pos) > 2 else None,
        "night": bool(obs.get("night")),
        "storm": bool(obs.get("storm")),
        "shelter_closed": bool(obs.get("shelter_closed")),
        "progress_age_seconds": _num(obs.get("progress_age_seconds")) or 0.0,
        "players_online_count": len(players),
        "other_players_count": len(others),
        "campaign_json": json.dumps(campaign, separators=(",", ":"), default=str),
        "inv_total": sum(
            v for v in inv.values()
            if isinstance(v, (int, float)) and not isinstance(v, bool)
        ),
        "inv_types": len(inv),
        "inv_useful_types": _useful_types(inv),
        "has_food": any(
            t in str(k).lower() for k in inv
            for t in ("apple", "bread", "food", "meat", "carrot")
        ),
        "has_tool": any(
            t in str(k).lower() for k in inv
            for t in ("pickaxe", "axe", "shovel", "sword")
        ),
        "armed": any("sword" in str(k) for k in inv),
        "last_damage_amount": damage_amount,
        "dist_spawn": dist_spawn,
        "dist_home": dist_home,
        "candidates_json": json.dumps(candidates, separators=(",", ":")),
        "objective": str(obs.get("objective") or "unknown"),
        "menu_version": _num(obs.get("menu_version")),
        "time_of_day": _num(obs.get("time_of_day")),
        "dusk_near": bool(obs.get("dusk_near")),
        "after_dawn": bool(obs.get("after_dawn")),
        "seconds_until_dusk": _num(obs.get("seconds_until_dusk")),
        "threats_json": json.dumps(obs.get("threats") or [], separators=(",", ":"), default=str),
        "nearby_players_count": len(obs.get("nearby_players") or []),
        "nearby_players_json": json.dumps(obs.get("nearby_players") or [], separators=(",", ":"), default=str),
        "in_combat": bool(obs.get("in_combat")),
        "nearby_resources_json": json.dumps(obs.get("nearby_resources") or {}, separators=(",", ":"), default=str),
        "bed_distance": _num(obs.get("bed_distance")),
        "bed_occupied": bool(bed.get("occupied")),
        # Keep active_choice_elapsed / active_choice_progress absent (0.0) to
        # match live_features.observation_to_row identically, while recording
        # active_choice_id separately for offline evaluation diagnostics.
        "active_choice_id": (
            str(obs["active_choice"].get("id"))
            if isinstance(obs.get("active_choice"), dict) and obs["active_choice"].get("id")
            else None
        ),
        "voxel_json": (
            json.dumps(obs["voxel"], separators=(",", ":"))
            if isinstance(obs.get("voxel"), dict) else None
        ),
    }


def _window_outcomes_pure(seg: list[dict], j: int, hi: int) -> tuple[dict, int, int]:
    """Compute real 180 s future window outcomes within one episode (no numpy)."""
    obs = seg[j]
    start = _ts(obs) or 0.0
    health0 = _num(obs.get("health"))
    food0 = _num(obs.get("hunger"))
    camp0, mono0 = _campaign_counts(obs.get("campaign"))
    useful0 = _useful_types(obs.get("inventory") or {})
    min_h, min_f, max_useful, camp1, mono1 = health0, food0, useful0, camp0, mono0
    dark_ts = start if (obs.get("night") or obs.get("storm")) else None
    seal_ts = start if obs.get("shelter_closed") else None
    no_prog_since, max_moved = None, 0.0
    pos0 = obs.get("position") or []
    died_60, died_180 = 0, 0
    for nxt in seg[j + 1:hi]:
        nts = _ts(nxt)
        if nts is None:
            continue
        h, f = _num(nxt.get("health")), _num(nxt.get("hunger"))
        if h is not None:
            min_h = h if min_h is None else min(min_h, h)
        if f is not None:
            min_f = f if min_f is None else min(min_f, f)
        max_useful = max(max_useful, _useful_types(nxt.get("inventory") or {}))
        c, m = _campaign_counts(nxt.get("campaign"))
        camp1, mono1 = max(camp1, c), max(mono1, m)
        pos = nxt.get("position") or []
        if len(pos) >= 3 and len(pos0) >= 3 and _num(pos[0]) is not None and _num(pos0[0]) is not None:
            max_moved = max(max_moved, math.hypot(pos[0] - pos0[0], pos[2] - pos0[2]))
        pa = _num(nxt.get("progress_age_seconds"))
        if pa is not None and pa >= 120.0:
            if no_prog_since is None:
                no_prog_since = nts
        elif no_prog_since is not None:
            no_prog_since = None
        if dark_ts is None and (nxt.get("night") or nxt.get("storm")):
            dark_ts = nts
        if seal_ts is None and nxt.get("shelter_closed"):
            seal_ts = nts
        if _is_dead(nxt):
            died_180 = 1
            if nts - start <= DEATH_HORIZON_SECONDS:
                died_60 = 1
    health_loss = 20.0 * max(0.0, health0 - min_h) if health0 is not None and min_h is not None else 0.0
    food_loss = 20.0 * max(0.0, food0 - min_f) if food0 is not None and min_f is not None else 0.0
    stuck_minutes = 0.0
    if no_prog_since is not None and max_moved < 3.0:
        stuck_minutes = max(0.0, (start + OUTCOME_HORIZON_SECONDS - no_prog_since) / 60.0)
    sealed_by_dark = seal_ts is not None and (dark_ts is None or seal_ts <= dark_ts)
    out = {
        "health_loss": health_loss,
        "food_loss": food_loss,
        "useful_items": max(0, max_useful - useful0),
        "campaign_steps": max(0, camp1 - camp0),
        "monument_blocks": max(0, mono1 - mono0),
        "stuck_minutes": stuck_minutes,
        "not_sealed_at_dusk": int(dark_ts is not None and not sealed_by_dark),
    }
    return out, died_60, died_180


def _intervention_tag(dec: dict | None) -> tuple[str, bool, dict | None]:
    """Extract intervention provenance and raw baseline scores from a decision."""
    if not isinstance(dec, dict):
        return "unknown", False, None
    cb = dec.get("craft_boost") if isinstance(dec.get("craft_boost"), dict) else {}
    bb = dec.get("bed_boost") if isinstance(dec.get("bed_boost"), dict) else {}
    iv = dec.get("intervention") if isinstance(dec.get("intervention"), dict) else {}
    raw_scores = cb.get("raw_scores") or bb.get("raw_scores") or dec.get("scores")
    if isinstance(raw_scores, dict):
        raw_scores = {
            str(k): round(float(v), 5)
            for k, v in raw_scores.items()
            if isinstance(v, (int, float))
        }
    else:
        raw_scores = None
    if cb.get("applied"):
        return "craft_boost", True, raw_scores
    if bb.get("applied"):
        return "bed_boost", True, raw_scores
    if iv.get("kind"):
        return str(iv["kind"]), False, raw_scores
    if dec.get("explored"):
        return "explored", False, raw_scores
    return "model", False, raw_scores


def extract_epoch_from_snapshot(root: str, ep_entry: dict) -> tuple[list[dict], dict]:
    """Read one frozen epoch and return episode dicts plus summary counters."""
    ep_name = ep_entry["epoch"]
    obs_by_group: dict[str, list[dict]] = collections.defaultdict(list)
    seen_obs: set = set()
    dec_by_key: dict[tuple, dict] = {}
    dec_by_id: dict[str, dict] = {}
    raw_outcomes: list[dict] = []
    death_seqs: set = set()
    min_ts = max_ts = None

    for f in ep_entry["files"]:
        path = os.path.join(root, f["local"])
        with gzip.open(path, "rt", encoding="utf-8", errors="replace") as fh:
            for ln in fh:
                ln = ln.strip()
                if not ln:
                    continue
                try:
                    r = json.loads(ln)
                except ValueError:
                    continue
                t = _ts(r)
                if t is not None:
                    min_ts = t if min_ts is None else min(min_ts, t)
                    max_ts = t if max_ts is None else max(max_ts, t)
                kind = r.get("kind")
                if kind == "observation":
                    key = (r.get("session"), r.get("install_id"), r.get("epoch"), r.get("seq"))
                    if key in seen_obs:
                        continue
                    seen_obs.add(key)
                    obs_by_group[f"{r.get('session')}|{r.get('epoch')}"].append(r)
                elif kind == "menu_v2_decision":
                    if r.get("obs_seq") is not None:
                        dec_by_key[(r.get("session"), r.get("obs_seq"))] = r
                    if r.get("decision_id"):
                        dec_by_id[str(r["decision_id"])] = r
                elif kind == "outcome":
                    if (
                        r.get("status") in ("succeeded", "failed", "fallback", "expired")
                        or (isinstance(r.get("detail"), dict) and r["detail"].get("label") == "death")
                    ):
                        raw_outcomes.append(r)
                        if isinstance(r.get("detail"), dict) and r["detail"].get("label") == "death":
                            death_seqs.add((r.get("session"), r.get("seq")))

    # Index observations by (session, seq) and sorted session timestamps for fallback join.
    obs_by_sess_seq: dict[tuple, dict] = {}
    obs_by_sess_ts: dict[str, tuple[list[float], list[dict]]] = {}
    for group_obs in obs_by_group.values():
        for o in group_obs:
            obs_by_sess_seq[(o.get("session"), o.get("seq"))] = o
    by_sess_list: dict[str, list[dict]] = collections.defaultdict(list)
    for group_obs in obs_by_group.values():
        for o in group_obs:
            by_sess_list[str(o.get("session") or "")].append(o)
    for sess, lst in by_sess_list.items():
        lst.sort(key=lambda o: (_ts(o) or 0.0, o.get("seq") if isinstance(o.get("seq"), int) else 0))
        obs_by_sess_ts[sess] = ([_ts(o) or 0.0 for o in lst], lst)

    # Attach real terminal outcomes onto their answering observation object id.
    outcomes_by_obs_id: dict[int, list[dict]] = collections.defaultdict(list)
    stats = collections.Counter()
    for out in raw_outcomes:
        status = out.get("status")
        reason = out.get("reason")
        choice = out.get("choice")
        if status is None and isinstance(out.get("detail"), dict) and out["detail"].get("label") == "death":
            stats["death_outcome_records"] += 1
            continue
        choice_s = str(choice or "")
        if choice_s not in CANDIDATES:
            stats[f"skipped_non_candidate:{choice_s}"] += 1
            continue
        sess = out.get("session")
        ans_seq = out.get("answered_observation_seq")
        obs = obs_by_sess_seq.get((sess, ans_seq)) if ans_seq is not None else None
        if obs is None and ans_seq is None and choice_s == "continue" and status == "fallback":
            ts_list, o_list = obs_by_sess_ts.get(str(sess or ""), ([], []))
            target_t = _ts(out) or 0.0
            hi = bisect.bisect_right(ts_list, target_t)
            if hi > 0 and target_t - ts_list[hi - 1] <= 5.0:
                obs = o_list[hi - 1]
        if obs is None:
            stats["unmatched_outcomes"] += 1
            continue
        offered = [str(c.get("id")) for c in (obs.get("candidates") or []) if isinstance(c, dict)]
        if offered and choice_s not in offered:
            stats["choice_not_in_offered"] += 1
            continue
        dec = (
            dec_by_id.get(str(out.get("decision_id")))
            if out.get("decision_id") else None
        ) or dec_by_key.get((sess, obs.get("seq")))
        iv_tag, boosted, raw_scores = _intervention_tag(dec)
        val, oclass = outcome_value(out.get("delta"), status, reason, choice_s, out.get("params"))
        outcomes_by_obs_id[id(obs)].append({
            "choice": choice_s,
            "status": str(status),
            "reason": str(reason) if reason is not None else None,
            "outcome_class": oclass,
            "reward": round(val, 5),
            "intervention": iv_tag,
            "boosted": boosted,
            "params": out.get("params"),
            "delta": out.get("delta"),
            "duration_seconds": _num(out.get("duration_seconds")),
            "raw_b26_scores": raw_scores,
        })
        stats[f"joined:{choice_s}:{oclass}"] += 1
        if boosted:
            stats[f"boosted:{choice_s}:{oclass}:{iv_tag}"] += 1

    # Split each group into contiguous episodes matching live_features.reset_reason.
    episodes = []
    ep_counter = 0
    for group_obs in obs_by_group.values():
        group_obs.sort(key=lambda r: (r.get("seq") if isinstance(r.get("seq"), int) else 1 << 60, _ts(r) or 0.0))
        segments: list[list[dict]] = []
        cur: list[dict] = []
        prev = None
        for obs in group_obs:
            if cur and _reset_reason(obs, prev) is not None:
                segments.append(cur)
                cur = []
            cur.append(obs)
            prev = obs
        if cur:
            segments.append(cur)

        for seg in segments:
            if not seg:
                continue
            ep_counter += 1
            ep_id = f"{ep_name}:e{ep_counter}"
            seg_ts = [_ts(o) or 0.0 for o in seg]
            steps = []
            for j, obs in enumerate(seg):
                hi = bisect.bisect_right(seg_ts, seg_ts[j] + OUTCOME_HORIZON_SECONDS, lo=j + 1)
                w_out, died_60, died_180 = _window_outcomes_pure(seg, j, hi)
                if (obs.get("session"), obs.get("seq")) in death_seqs:
                    died_60 = died_180 = 1
                row = _obs_to_row(obs)
                row["died_60s"] = died_60
                row["died_180s"] = died_180
                row["value"] = round(combined_value(w_out, died_180), 5)
                row["out_health_loss"] = round(w_out["health_loss"], 5)
                row["out_food_loss"] = round(w_out["food_loss"], 5)
                row["out_campaign_steps"] = w_out["campaign_steps"]
                row["out_useful_items"] = w_out["useful_items"]
                row["step_outcomes"] = outcomes_by_obs_id.get(id(obs), [])
                steps.append(row)
            episodes.append({
                "episode_id": ep_id,
                "brain_epoch": ep_name,
                "start_ts": seg_ts[0],
                "end_ts": seg_ts[-1],
                "steps": steps,
            })

    episodes.sort(key=lambda e: e["start_ts"])
    summary = {
        "brain_epoch": ep_name,
        "min_ts": min_ts,
        "max_ts": max_ts,
        "episodes": len(episodes),
        "steps": sum(len(e["steps"]) for e in episodes),
        "stats": dict(stats),
    }
    return episodes, summary


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--snapshot", required=True, help="local snapshot directory with snapshot_manifest.json")
    ap.add_argument("--out", required=True, help="output directory for extracted episode jsonl.gz shards")
    args = ap.parse_args()

    snap = json.load(open(os.path.join(args.snapshot, "snapshot_manifest.json")))
    os.makedirs(args.out, exist_ok=True)
    manifest = {
        "schema_version": SCHEMA_VERSION,
        "source_bucket": snap.get("bucket"),
        "snapshot_captured_utc": snap.get("captured_utc"),
        "shards": [],
    }
    totals = collections.Counter()
    min_ts = max_ts = None
    for ep_entry in snap["epochs"]:
        episodes, summary = extract_epoch_from_snapshot(args.snapshot, ep_entry)
        if not episodes:
            continue
        if summary["min_ts"] is not None:
            min_ts = summary["min_ts"] if min_ts is None else min(min_ts, summary["min_ts"])
        if summary["max_ts"] is not None:
            max_ts = summary["max_ts"] if max_ts is None else max(max_ts, summary["max_ts"])
        shard_name = f"{ep_entry['epoch']}.jsonl.gz"
        shard_path = os.path.join(args.out, shard_name)
        with gzip.open(shard_path, "wt", encoding="utf-8", compresslevel=3) as fh:
            for ep in episodes:
                fh.write(json.dumps(ep, separators=(",", ":")) + "\n")
        digest = hashlib.sha256(open(shard_path, "rb").read()).hexdigest()
        manifest["shards"].append({
            "brain_epoch": ep_entry["epoch"],
            "file": shard_name,
            "sha256": digest,
            "episodes": summary["episodes"],
            "steps": summary["steps"],
            "min_ts": summary["min_ts"],
            "max_ts": summary["max_ts"],
        })
        totals["episodes"] += summary["episodes"]
        totals["steps"] += summary["steps"]
        for k, v in summary["stats"].items():
            totals[k] += v
        print(
            f"{ep_entry['epoch']}: eps={summary['episodes']} steps={summary['steps']}",
            flush=True,
        )

    manifest["utc_range"] = {
        "min_ts": min_ts,
        "max_ts": max_ts,
        "min_utc": datetime.datetime.fromtimestamp(min_ts, datetime.timezone.utc).isoformat() if min_ts else None,
        "max_utc": datetime.datetime.fromtimestamp(max_ts, datetime.timezone.utc).isoformat() if max_ts else None,
    }
    manifest["totals"] = dict(totals)
    with open(os.path.join(args.out, "manifest.json"), "w") as fh:
        json.dump(manifest, fh, indent=1)
    print(json.dumps({"utc_range": manifest["utc_range"], "episodes": totals["episodes"], "steps": totals["steps"]}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
