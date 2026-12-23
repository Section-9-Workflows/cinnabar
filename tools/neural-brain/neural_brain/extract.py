"""Extract the GCS brain archive into episode-separated parquet shards.

Read-only against ``batou-box-manders-training`` via the baseline-work
``gcs.py`` helper (``gcs.token()``, ``gcs.gcs_list``, ``gcs.lines``).
Credentials are never printed. One shard is written per brain epoch, which
keeps the layout Ray-friendly (Ray Datasets can read the shard directory
in parallel). A ``manifest.json`` records per-source-file provenance.
"""
from __future__ import annotations

import argparse
import bisect
import collections
import hashlib
import json
import math
import os
import sys
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, "/home/agent/migration/baseline-work")
import gcs  # noqa: E402

from .schema import (  # noqa: E402
    CANDIDATES, DATASET_NAME, DEATH_HORIZON_SECONDS, EXECUTION_SEQ_TOLERANCE,
    FUTURE_COLUMNS, IGNORED_PLAYERS, OUTCOME_HORIZON_SECONDS, SCHEMA_VERSION,
    VOXEL_DIMS,
    TELEPORT_JUMP_BLOCKS, USEFUL_ITEM_TOKENS, combined_value,
)

BUCKET = gcs.TRAIN_BUCKET
PREFIX = "segments/fly-brain/"


def _num(v):
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v) else None


def _useful_types(inv: dict) -> int:
    types = {str(k).lower() for k in inv if any(t in str(k).lower() for t in USEFUL_ITEM_TOKENS)}
    return min(len(types), 10)


def _campaign_counts(campaign) -> tuple[int, int]:
    if not isinstance(campaign, dict):
        return 0, 0
    steps = 0
    for key in ("kit_done", "home_done", "hearth_done", "outfit_worn"):
        v = _num(campaign.get(key))
        if v is not None:
            steps += int(v)
    mono = _num(campaign.get("monument_placed"))
    return steps, int(mono) if mono is not None else 0


def _ts(rec) -> float | None:
    for key in ("received_at", "captured_at", "t"):
        v = _num(rec.get(key))
        if v is not None:
            return v
    return None


def _window_outcomes(obs, future):
    """Outcomes over (ts, ts+180s] from later observations of the same life."""
    health0, food0 = _num(obs.get("health")), _num(obs.get("hunger"))
    camp0, mono0 = _campaign_counts(obs.get("campaign"))
    useful0 = _useful_types(obs.get("inventory") or {})
    min_h, min_f, max_useful, camp1, mono1 = health0, food0, useful0, camp0, mono0
    start = _ts(obs) or 0.0
    dark_ts = start if (obs.get("night") or obs.get("storm")) else None
    seal_ts = start if obs.get("shelter_closed") else None
    no_prog_since, max_moved = None, 0.0
    pos0 = obs.get("position") or []
    died_60, died_180 = 0, 0
    for nxt in future:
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
        if len(pos) >= 3 and len(pos0) >= 3:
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
        dead = nxt.get("life_state") == "dead" or nxt.get("alive") is False or (h is not None and h <= 0)
        if dead:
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
        "health_loss": health_loss, "food_loss": food_loss,
        "useful_items": max(0, max_useful - useful0),
        "campaign_steps": max(0, camp1 - camp0), "monument_blocks": max(0, mono1 - mono0),
        "stuck_minutes": stuck_minutes,
        "not_sealed_at_dusk": int(dark_ts is not None and not sealed_by_dark),
    }
    return out, died_60, died_180


def _fast_window_outcomes(arrays, j, hi):
    """Outcomes over (ts_j, ts_j+180s] from precomputed per-row arrays.

    Semantics match `_window_outcomes`; aggregates are computed once per
    observation instead of once per (step, future row) pair.
    """
    import numpy as np
    ts, health, hunger, useful, camp, mono, dark, seal, prog, pos_x, pos_z, dead = arrays
    start = float(ts[j])
    health0, food0 = health[j], hunger[j]
    camp0, mono0, useful0 = camp[j], mono[j], useful[j]
    if hi > j + 1:
        h_slice, f_slice = health[j + 1:hi], hunger[j + 1:hi]
        min_h = float(np.nanmin(h_slice)) if np.isfinite(h_slice).any() else health0
        min_f = float(np.nanmin(f_slice)) if np.isfinite(f_slice).any() else food0
        max_useful = float(np.max(useful[j + 1:hi])); camp1 = float(np.max(camp[j + 1:hi])); mono1 = float(np.max(mono[j + 1:hi]))
        dists = np.hypot(pos_x[j + 1:hi] - pos_x[j], pos_z[j + 1:hi] - pos_z[j])
        max_moved = float(np.max(dists)) if dists.size else 0.0
        dead_idx = np.flatnonzero(dead[j + 1:hi])
        died_180 = int(dead_idx.size > 0)
        died_60 = int(dead_idx.size > 0 and ts[j + 1 + int(dead_idx[0])] - start <= DEATH_HORIZON_SECONDS)
        prog_idx = np.flatnonzero(prog[j + 1:hi] >= 120.0)
        no_prog_since = float(ts[j + 1 + int(prog_idx[0])]) if prog_idx.size else None
        dark_idx = np.flatnonzero(dark[j + 1:hi]); seal_idx = np.flatnonzero(seal[j + 1:hi])
        dark_ts = start if dark[j] else (float(ts[j + 1 + int(dark_idx[0])]) if dark_idx.size else None)
        seal_ts = start if seal[j] else (float(ts[j + 1 + int(seal_idx[0])]) if seal_idx.size else None)
    else:
        min_h, min_f, max_useful, camp1, mono1, max_moved = health0, food0, useful0, camp0, mono0, 0.0
        died_60 = died_180 = 0; no_prog_since = None
        dark_ts = start if dark[j] else None; seal_ts = start if seal[j] else None
    health_loss = 20.0 * max(0.0, float(health0) - min_h) if np.isfinite(health0) and np.isfinite(min_h) else 0.0
    food_loss = 20.0 * max(0.0, float(food0) - min_f) if np.isfinite(food0) and np.isfinite(min_f) else 0.0
    stuck_minutes = 0.0
    if no_prog_since is not None and max_moved < 3.0:
        stuck_minutes = max(0.0, (start + OUTCOME_HORIZON_SECONDS - no_prog_since) / 60.0)
    sealed_by_dark = seal_ts is not None and (dark_ts is None or seal_ts <= dark_ts)
    out = {
        "health_loss": health_loss, "food_loss": food_loss,
        "useful_items": max(0, int(max_useful - useful0)),
        "campaign_steps": max(0, int(camp1 - camp0)), "monument_blocks": max(0, int(mono1 - mono0)),
        "stuck_minutes": stuck_minutes,
        "not_sealed_at_dusk": int(dark_ts is not None and not sealed_by_dark),
    }
    return out, died_60, died_180


def _is_dead(obs) -> bool:
    h = _num(obs.get("health"))
    return obs.get("life_state") == "dead" or obs.get("alive") is False or (h is not None and h <= 0)


def extract_epoch(tok, epoch_prefix: str, items: list[dict]) -> dict:
    records, provenance = [], []
    for item in items:
        recs = gcs.lines(tok, BUCKET, item["name"])
        for r in recs:
            r["_file"] = item["name"]
            records.append(r)
        provenance.append({
            "gcs_object": item["name"], "size_bytes": int(item.get("size", 0)),
            "md5_hash_b64": item.get("md5Hash"), "generation": item.get("generation"),
            "records": len(recs),
        })
    builds, model_sha, model_version_by_epoch = {}, {}, {}
    decisions = {}  # (session, obs_seq) -> decision_sent
    decisions_ordered = []  # legacy obs_seq=None fallback, in archive order
    for r in records:
        kind = r.get("kind")
        if kind == "session_started":
            hello = r.get("hello") or {}
            if r.get("session") and hello.get("client_build"):
                builds[r["session"]] = str(hello["client_build"])
        elif kind == "model_identity":
            if r.get("model_sha256"):
                model_sha[r.get("_epoch")] = str(r["model_sha256"])
        elif kind == "decision_sent":
            if r.get("obs_seq") is not None:
                decisions[(r.get("session"), r.get("obs_seq"))] = r
            decisions_ordered.append(r)

    # Group observations by (session, client epoch/run), ordered by seq/time.
    # One session can span several runs whose seq counters restart, so
    # grouping by session alone would interleave different runs.
    stats: collections.Counter = collections.Counter()
    by_session: dict[str, list[dict]] = collections.defaultdict(list)
    seen_obs: set = set()
    death_outcome_seqs = set()
    for r in records:
        if r.get("kind") == "observation":
            key = (r.get("session"), r.get("install_id"), r.get("epoch"), r.get("seq"))
            if key in seen_obs:
                stats["duplicate_observations_dropped"] += 1
                continue
            seen_obs.add(key)
            by_session[f"{r.get('session')}|{r.get('epoch')}"].append(r)
        elif r.get("kind") == "outcome" and (r.get("detail") or {}).get("label") == "death":
            death_outcome_seqs.add((r.get("session"), r.get("seq")))

    rows = []
    episode_seq = 0
    for group_key, obs_list in by_session.items():
        session = obs_list[0].get("session") if obs_list else group_key
        obs_list.sort(key=lambda r: (r.get("seq") if isinstance(r.get("seq"), int) else 1 << 60, _ts(r) or 0.0))
        # Join brain picks: exact obs_seq, else the next decision in archive
        # order after this observation (legacy records without obs_seq).
        legacy_ptr = 0
        pick_by_id = {}
        for i, obs in enumerate(obs_list):
            dec = decisions.get((session, obs.get("seq")))
            if dec is None and obs.get("decision_id"):
                dec = next((d for d in decisions_ordered if d.get("decision_id") == obs.get("decision_id")), None)
            pick_by_id[id(obs)] = dec
        episode_id, split_reason = None, "session_start"
        prev = None
        prev_model = None
        ep_rows: list[dict] = []
        ep_start_idx = 0

        def flush(end_idx):
            # Outcomes need the full life, so rows are finalised at episode end.
            # Windows never cross the episode boundary (end_idx).
            import numpy as np
            recent_executed: list = []
            ep_ts = [_ts(o) or 0.0 for o in obs_list]
            seg = obs_list[ep_start_idx:end_idx]
            def _arr(vals):
                return np.array(vals, dtype=float)
            seg_ts = _arr([_ts(o) or 0.0 for o in seg])
            arrays = (
                seg_ts,
                _arr([_num(o.get("health")) if _num(o.get("health")) is not None else np.nan for o in seg]),
                _arr([_num(o.get("hunger")) if _num(o.get("hunger")) is not None else np.nan for o in seg]),
                _arr([_useful_types(o.get("inventory") or {}) for o in seg]),
                _arr([_campaign_counts(o.get("campaign"))[0] for o in seg]),
                _arr([_campaign_counts(o.get("campaign"))[1] for o in seg]),
                np.array([bool(o.get("night") or o.get("storm")) for o in seg]),
                np.array([bool(o.get("shelter_closed")) for o in seg]),
                _arr([_num(o.get("progress_age_seconds")) or 0.0 for o in seg]),
                _arr([(o.get("position") or [0.0])[0] if (o.get("position") or [None])[0] is not None else 0.0 for o in seg]),
                _arr([((o.get("position") or [0, 0, 0])[2] if len(o.get("position") or []) >= 3 else 0.0) or 0.0 for o in seg]),
                np.array([_is_dead(o) for o in seg]),
            )
            for local_j, j in enumerate(range(ep_start_idx, end_idx)):
                obs = obs_list[j]
                start_ts = ep_ts[j]
                hi_global = bisect.bisect_right(ep_ts, start_ts + OUTCOME_HORIZON_SECONDS, lo=j + 1)
                hi = min(hi_global, end_idx) - ep_start_idx
                outcome, died_60, died_180 = _fast_window_outcomes(arrays, local_j, hi)
                if (session, obs.get("seq")) in death_outcome_seqs:
                    died_60 = died_180 = 1
                dec = pick_by_id.get(id(obs))
                pick = dec.get("candidate") if dec else None
                model_version = dec.get("model_version") if dec else prev_model
                # Executed action is the raw executed_action on the next
                # observation. A brain decision counts as acted on only
                # when that observation's answered_observation_seq is
                # within 5 of this step's seq (assignment rule); otherwise
                # a proven execution is the game's own local logic.
                executed, action_source, brain_acted = None, "unknown", False
                if j + 1 < end_idx:
                    nxt = obs_list[j + 1]
                    raw_executed = nxt.get("executed_action")
                    if isinstance(raw_executed, str) and raw_executed != "none":
                        executed = raw_executed
                        answered = nxt.get("answered_observation_seq")
                        brain_acted = bool(
                            isinstance(answered, (int, float)) and isinstance(obs.get("seq"), int)
                            and abs(answered - obs["seq"]) <= EXECUTION_SEQ_TOLERANCE
                            and pick is not None and executed == pick)
                        action_source = "brain" if brain_acted else "game_local"
                pos = obs.get("position") or [None, None, None]
                inv = obs.get("inventory") or {}
                campaign = obs.get("campaign") or {}
                sites = obs.get("sites") or {}
                spawn = sites.get("spawn") or []
                home = sites.get("home")
                dist_spawn = math.hypot(pos[0] - spawn[0], pos[2] - spawn[2]) if len(pos) >= 3 and len(spawn) >= 3 and pos[0] is not None else None
                dist_home = math.hypot(pos[0] - home[0], pos[2] - home[2]) if home and len(pos) >= 3 and len(home) >= 3 and pos[0] is not None else None
                players = [str(p) for p in (obs.get("players_online") or [])]
                others = [p for p in players if p not in IGNORED_PLAYERS]
                pa = _num(obs.get("progress_age_seconds")) or 0.0
                hunger = _num(obs.get("hunger"))
                quality = []
                if pa >= 120.0:
                    quality.append("no_progress_120s")
                if hunger is not None and hunger <= 0.25:
                    quality.append("starving")
                recent_executed.append(executed)
                if len(recent_executed) >= 10 and len(set(recent_executed[-10:])) == 1 and recent_executed[-1] is not None:
                    quality.append("repeated_action_10")
                row = {
                    "episode_id": episode_id, "split_reason": ep_rows_split[0] if ep_rows_split else split_reason,
                    "session": session, "brain_epoch": obs.get("_epoch"), "client_epoch": obs.get("epoch"),
                    "seq": obs.get("seq"), "ts": _ts(obs), "step_in_episode": j - ep_start_idx,
                    "health": _num(obs.get("health")), "hunger": hunger,
                    "pos_x": _num(pos[0]) if len(pos) > 0 else None, "pos_y": _num(pos[1]) if len(pos) > 1 else None,
                    "pos_z": _num(pos[2]) if len(pos) > 2 else None,
                    "night": bool(obs.get("night")), "storm": bool(obs.get("storm")),
                    "shelter_closed": bool(obs.get("shelter_closed")),
                    "progress_age_seconds": pa,
                    "players_online_count": len(players), "other_players_count": len(others),
                    "players_online_json": json.dumps(players),
                    "objective": str(obs.get("objective") or "unknown"),
                    "campaign_chapter": str(campaign.get("chapter") or "unknown"),
                    "campaign_json": json.dumps(campaign, default=str),
                    "inv_total": sum(v for v in inv.values() if isinstance(v, (int, float))),
                    "inv_types": len(inv), "inv_useful_types": _useful_types(inv),
                    "has_food": any(t in str(k).lower() for k in inv for t in ("apple", "bread", "food", "meat", "carrot")),
                    "has_tool": any(t in str(k).lower() for k in inv for t in ("pickaxe", "axe", "shovel", "sword")),
                    "armed": any("sword" in str(k) for k in inv),
                    "inventory_json": json.dumps(inv, default=str),
                    "last_damage_amount": _num(obs.get("last_damage")) if "last_damage" in obs else None,
                    "menu_version": obs.get("menu_version"),
                    "time_of_day": _num(obs.get("time_of_day")),
                    "dusk_near": bool(obs.get("dusk_near")),
                    "after_dawn": bool(obs.get("after_dawn")),
                    "seconds_until_dusk": _num(obs.get("seconds_until_dusk")),
                    "dimension": _num(obs.get("dimension")),
                    "threats_json": json.dumps(obs.get("threats") or [], default=str),
                    "nearby_players_json": json.dumps(obs.get("nearby_players") or [], default=str),
                    "voxel_json": (json.dumps(obs["voxel"], separators=(",", ":"))
                                   if isinstance(obs.get("voxel"), dict) else None),
                    "in_combat": bool(obs.get("in_combat")),
                    "nearby_resources_json": json.dumps(obs.get("nearby_resources") or {}, default=str),
                    "bed_distance": _num(obs.get("bed_distance")),
                    "bed_occupied": bool((obs.get("bed") or {}).get("occupied")) if isinstance(obs.get("bed"), dict) else False,
                    "last_damage_json": json.dumps(obs["last_damage"], default=str) if isinstance(obs.get("last_damage"), (dict, list)) else None,
                    "sites_json": json.dumps({"spawn": sites.get("spawn"), "home": sites.get("home"), "exit": sites.get("exit")}, default=str),
                    "dist_spawn": dist_spawn, "dist_home": dist_home,
                    "candidates_json": json.dumps([c.get("id") for c in (obs.get("candidates") or []) if isinstance(c, dict)]),
                    "brain_pick": pick, "executed_action": executed, "action_source": action_source,
                    "brain_acted": brain_acted,
                    "model_version": model_version, "model_sha256": model_sha.get(obs.get("_epoch")),
                    "client_build": builds.get(session, "unrecorded"),
                    "explored": bool(dec.get("explored")) if dec else False,
                    "exploration_id": dec.get("exploration_id") if dec else None,
                    "died_60s": died_60, "died_180s": died_180,
                    **{f"out_{k}": v for k, v in outcome.items()},
                    "value": combined_value(outcome, died_180),
                    "quality_flags_json": json.dumps(quality),
                    "is_stuck": "no_progress_120s" in quality, "is_starving": "starving" in quality,
                    "is_repeated": "repeated_action_10" in quality,
                    "is_poor_segment": bool(quality),
                    **{c: None for c in FUTURE_COLUMNS},
                    "schema_version": SCHEMA_VERSION,
                }
                stats["voxel_rows" if row["voxel_json"] else "rows_without_voxel"] += 1
                rows.append(row)

        ep_rows_split = [split_reason]
        for i, obs in enumerate(obs_list):
            dec = pick_by_id.get(id(obs))
            model_now = dec.get("model_version") if dec else prev_model
            reason = None
            if i == 0:
                reason = "session_start"
            elif prev is not None and _is_dead(prev):
                reason = "death"
            elif obs.get("life_state") in ("respawn_search", "respawn_hold", "respawn_completing") or obs.get("respawn_state") not in (None, "none"):
                if prev is not None and prev.get("respawn_state") in (None, "none"):
                    reason = "respawn"
            if reason is None and prev is not None:
                if obs.get("_epoch") != prev.get("_epoch") or obs.get("epoch") != prev.get("epoch"):
                    reason = "epoch_change"
                elif model_now is not None and prev_model is not None and model_now != prev_model:
                    reason = "model_change"
                else:
                    p0, p1 = prev.get("position") or [], obs.get("position") or []
                    if len(p0) >= 3 and len(p1) >= 3 and p0[0] is not None and p1[0] is not None \
                            and math.hypot(p1[0] - p0[0], p1[2] - p0[2]) > TELEPORT_JUMP_BLOCKS:
                        reason = "teleport"
                    elif isinstance(obs.get("seq"), int) and isinstance(prev.get("seq"), int) and obs["seq"] - prev["seq"] > 10:
                        reason = "seq_gap"
            if reason is not None and i > 0:
                flush(i)
                episode_seq += 1
                ep_start_idx = i
                ep_rows_split = [reason]
                stats[f"split_{reason}"] += 1
            if reason is not None:
                episode_id = f"{session}:ep{episode_seq}"
                if i == 0:
                    ep_rows_split = [reason]
            prev, prev_model = obs, model_now
        if obs_list:
            flush(len(obs_list))
            episode_seq += 1
    return {"rows": rows, "provenance": provenance, "stats": dict(stats)}


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "data", "v1"))
    ap.add_argument("--epochs", default=None, help="comma-separated brain-epoch ids; default all")
    args = ap.parse_args()
    import pyarrow as pa
    import pyarrow.parquet as pq

    tok = gcs.token()
    _, epoch_prefixes = gcs.gcs_list(tok, BUCKET, PREFIX, delimiter="/")
    if args.epochs:
        wanted = set(args.epochs.split(","))
        epoch_prefixes = [e for e in epoch_prefixes if e.rstrip("/").split("/")[-1] in wanted]
    os.makedirs(args.out, exist_ok=True)
    manifest = {"dataset": DATASET_NAME, "schema_version": SCHEMA_VERSION, "bucket": BUCKET,
                "prefix": PREFIX, "shards": [], "totals": {}}
    totals = collections.Counter()
    with ThreadPoolExecutor(max_workers=8) as pool:
        # List files per epoch first (cheap), then extract epochs in parallel.
        listed = {}
        for ep in epoch_prefixes:
            items, _ = gcs.gcs_list(tok, BUCKET, ep + "brain/")
            listed[ep] = sorted(items, key=lambda x: x["name"])
        futures = {ep: pool.submit(extract_epoch, tok, ep, items) for ep, items in listed.items()}
        for ep in epoch_prefixes:
            result = futures[ep].result()
            rows = result["rows"]
            epoch_id = ep.rstrip("/").split("/")[-1]
            shard = os.path.join(args.out, f"{epoch_id}.parquet")
            if rows:
                table = pa.table({k: [r.get(k) for r in rows] for k in rows[0]})
                pq.write_table(table, shard, compression="zstd")
                digest = hashlib.sha256(open(shard, "rb").read()).hexdigest()
            else:
                digest = None
            manifest["shards"].append({
                "brain_epoch": epoch_id, "parquet": os.path.basename(shard) if rows else None,
                "parquet_sha256": digest, "rows": len(rows),
                "episodes": len({r["episode_id"] for r in rows}),
                "source_files": result["provenance"], "stats": result["stats"],
            })
            totals["rows"] += len(rows)
            totals["episodes"] += len({r["episode_id"] for r in rows})
            totals["source_files"] += len(result["provenance"])
            totals["source_bytes"] += sum(p["size_bytes"] for p in result["provenance"])
            print(f"{epoch_id}: {len(rows)} rows, {totals['episodes']} episodes so far", flush=True)
    manifest["totals"] = dict(totals)
    with open(os.path.join(args.out, "manifest.json"), "w") as fh:
        json.dump(manifest, fh, indent=1)
    print(json.dumps(dict(totals), indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
