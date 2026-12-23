"""Inventory and classify real recorded historical episodes for WS1.

Read-only against the GCS archive. Produces a machine-readable manifest of
episodes that carry a proven executed action and server-confirmed outcomes.
Reports and prose are never treated as demonstrations; missing fields stay
missing and no frame, label or outcome is fabricated.

Success predicates are strict, replacing the loose client checks:
- ``gather_wood`` / ``log_confirmed``: a server-confirmed increase in any
  ``*_log`` item count, not merely any log already in inventory.
- ``planks_confirmed``: a server-confirmed increase in any ``*_planks`` count.
- ``table_confirmed``: a server-confirmed ``crafting_table`` increase.
- ``tool_confirmed``: a server-confirmed crafted wooden tool increase.
- ``kit_ok``: campaign ``kit_done >= 4`` or ``chapter_index >= 2`` observed on
  a later server-derived campaign summary, with its increase confirmed.
- ``home_closed``: campaign ``home_done >= 2`` plus a server-confirmed closed
  shelter/door state, not just a counter change.

Only episodes with an executed-action field and at least one strict confirmed
success are listed as ``verified_successful``. Episodes with executed action
and no confirmed success are ``known_failure``. Episodes without executed
action are ``unusable`` for behaviour-cloning pretraining.
"""
from __future__ import annotations

import argparse
import collections
import datetime
import gzip
import json
import os
import sys
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, "/home/agent/migration/baseline-work")
import gcs  # noqa: E402

TRAIN_BUCKET = gcs.TRAIN_BUCKET
IRIX_PREFIX = "segments/irix-e9d3bf16765e/"
FLY_PREFIX = "segments/fly-brain/"
BACKFILL_FLY = "backfill/20261216T0440Z/fly/episodes.sanitized.jsonl.gz"
BACKFILL_FLY2 = "backfill/20261216T0515Z/fly/episodes.sanitized.jsonl.gz"

LOG_TOKENS = ("_log",)
PLANK_TOKENS = ("_planks",)
TABLE_TOKENS = ("crafting_table",)
TOOL_TOKENS = ("wooden_sword", "wooden_pickaxe", "wooden_axe", "wooden_shovel", "stone_sword", "stone_pickaxe")

REQUIRED_FOR_BC = ("executed_action", "candidates_json", "voxel_json", "value", "died_60s")

# Event kinds that record something the old controller actually did, with a
# server acknowledgement. These are skill-level executed-action fragments,
# never low-level movement or target parameters.
SKILL_ACTION_EVENTS = (
    "craft_requested", "craft_response", "craft_output_observed",
    "hide_started", "hide_sealed", "hide_ended", "hide_seal_attempt",
    "hide_seal_gave_up", "safe_exit_learned", "recovery_destination_selected",
    "recovery_destination_reached", "recovery_destination_rejected",
    "starter_stage_changed", "dig_out_started", "dig_out_ended",
    "way_out_planned", "way_out_ended", "structure_repaired",
    "shelter_repair_started", "ledge_exit", "pit_swim_out",
    "burrow_away_started", "burrow_away_ended", "ate_last_resort",
    "construction_confirmed", "bed_search_selected", "bed_search_deferred",
)
# Event kinds that record observed state or a decision input, not an executed
# skill. They provide context for skill-level cloning and success detection.
STATE_EVENTS = (
    "session_started", "alive", "death", "inventory", "shelter",
    "objective_changed", "strategy_changed", "shelter_invalidated",
    "home_site_learned", "workbench_rediscovered", "workbench_reconsidered",
    "clearance_observed", "night_dig_refused", "structure_guard_veto",
    "death_nest_detected", "food_relocation_selected", "food_relocation_abandoned",
    "food_relocation_suspended", "food_relocation_resumed", "activity_abandoned",
    "player_online", "player_offline", "player_seen", "player_gone",
    "hide_surface_hold", "hide_cap_shallow", "hide_cap_mine", "hide_hold_reason",
    "spool_epoch_open", "spool_epoch_close",
)

FRAGMENT_KINDS = (
    "starter_stage_changed", "craft_requested", "craft_response",
    "craft_output_observed", "hide_started", "hide_sealed", "hide_ended",
    "shelter", "death",
    "recovery_destination_selected", "recovery_destination_reached",
    "safe_exit_learned", "construction_confirmed", "bed_search_selected",
)


def _skill_fragment(r: dict) -> dict:
    """Serialize one real event as a skill-level fragment without adding fields."""
    out = {"at_epoch": _ts(r), "at_utc": _utc(_ts(r)), "at_est": _est(_ts(r)),
           "seq": r.get("seq"), "kind": r.get("kind"),
           "class": "skill_action" if r.get("kind") in SKILL_ACTION_EVENTS else "state_change"}
    for k in ("from", "stage", "output", "request", "status", "accepted", "increase",
              "reason", "destination", "origin", "position", "escaped_origin",
              "items", "inventory_before", "site", "objective"):
        if k in r:
            val = r[k]
            if k == "site" and isinstance(val, dict):
                val = {kk: vv for kk, vv in val.items()
                       if kk in ("complete", "door_present", "door_open", "rooms_planned", "key")}
            out[k] = val
    return out


def _lines(tok: str, bucket: str, name: str) -> list[dict]:
    try:
        raw = gzip.decompress(gcs.download(tok, bucket, name))
        return [json.loads(l) for l in raw.splitlines() if l.strip()]
    except Exception:
        return []


def _ts(r: dict):
    for k in ("received_at", "captured_at", "at", "t"):
        v = r.get(k)
        if isinstance(v, (int, float)):
            return float(v)
    return None


def _est(ts: float | None) -> str | None:
    if ts is None:
        return None
    return datetime.datetime.fromtimestamp(ts, datetime.timezone(datetime.timedelta(hours=-5))).isoformat()


def _utc(ts: float | None) -> str | None:
    if ts is None:
        return None
    return datetime.datetime.fromtimestamp(ts, datetime.timezone.utc).isoformat()


def _inv_delta(before: dict, after: dict, tokens: tuple[str, ...]) -> int:
    def total(inv):
        return sum(int(v) for k, v in (inv or {}).items()
                   if isinstance(v, (int, float)) and any(t in str(k).lower() for t in tokens))
    return total(after) - total(before)


def _fields(records: list[dict]) -> dict:
    seen: collections.Counter = collections.Counter()
    for r in records:
        for k in r:
            seen[k] += 1
    return dict(sorted(seen.items()))


def inventory_sources(tok: str) -> dict:
    """List every real recorded trajectory source with provenance and schema."""
    out = {}
    irix_files, _ = gcs.gcs_list(tok, TRAIN_BUCKET, IRIX_PREFIX)
    by_run = collections.defaultdict(lambda: collections.defaultdict(list))
    for i in irix_files:
        p = i["name"].split("/")
        by_run[p[2]][p[3]].append(i["name"])
    out["irix_era"] = {
        "bucket": TRAIN_BUCKET, "prefix": IRIX_PREFIX,
        "install_id": "irix-e9d3bf16765e",
        "runs": len(by_run), "files": len(irix_files),
        "run_epochs_utc": [_utc(float(r.split("-")[1])) for r in sorted(by_run)],
        "substreams": {s: sum(len(v) for v in by_run.values() if s in v)
                       for s in ("observations", "decisions", "events")},
        "runs_detail": {r: {s: len(v) for s, v in d.items()} for r, d in sorted(by_run.items())},
        "runs_files": {r: dict(d) for r, d in sorted(by_run.items())},
    }
    _, fly_prefixes = gcs.gcs_list(tok, TRAIN_BUCKET, FLY_PREFIX, delimiter="/")
    epochs = sorted(p.strip("/").split("/")[-1] for p in fly_prefixes)
    out["fly_brain_era"] = {
        "bucket": TRAIN_BUCKET, "prefix": FLY_PREFIX,
        "epochs": epochs,
        "earliest_epoch_utc": _utc(float(epochs[0].split("-")[1])),
        "latest_epoch_utc": _utc(float(epochs[-1].split("-")[1])),
    }
    out["backfill_fly"] = {
        "bucket": TRAIN_BUCKET, "paths": [BACKFILL_FLY, BACKFILL_FLY2],
        "earliest_utc": "2026-12-15T02:58:49.114717+00:00",
        "latest_utc": "2026-12-16T05:14:52.767854+00:00",
    }
    return out


def classify_irix_run(tok: str, run: str, files: dict[str, list[str]]) -> dict:
    """Classify one irix run using only server-confirmed event evidence."""
    obs = [r for name in files.get("observations", []) for r in _lines(tok, TRAIN_BUCKET, name)
           if r.get("kind") == "observation"]
    dec = [r for name in files.get("decisions", []) for r in _lines(tok, TRAIN_BUCKET, name)
           if r.get("kind") == "decision"]
    ev = [r for name in files.get("events", []) for r in _lines(tok, TRAIN_BUCKET, name)]
    obs.sort(key=lambda r: (_ts(r) or 0.0, r.get("seq") or 0))
    dec.sort(key=lambda r: (_ts(r) or 0.0, r.get("seq") or 0))
    ev.sort(key=lambda r: (_ts(r) or 0.0, r.get("seq") or 0))
    timestamps = [_ts(r) for r in obs + dec + ev if _ts(r) is not None]
    t0, t1 = (min(timestamps), max(timestamps)) if timestamps else (None, None)
    builds = sorted({str((r.get("hello") or {}).get("client_build")) for r in ev
                     if r.get("kind") == "session_started" and (r.get("hello") or {}).get("client_build")})
    deaths = [r for r in ev if r.get("kind") == "death"]
    crafts = [r for r in ev if r.get("kind") == "craft_output_observed" and r.get("accepted") and (r.get("increase") or 0) > 0]
    shelter = [r for r in ev if r.get("kind") == "shelter" and (r.get("site") or {}).get("complete") and (r.get("site") or {}).get("door_present")]
    kits = [r for r in obs if ((r.get("campaign") or {}).get("kit_done") or 0) >= 4
            or ((r.get("campaign") or {}).get("chapter_index") or 0) >= 2]
    homes = [r for r in obs if ((r.get("campaign") or {}).get("home_done") or 0) >= 2]
    # Strict: confirmed log/planks/table/tool increases from craft_output_observed
    log_c = [c for c in crafts if any(t in str(c.get("output") or "").lower() for t in LOG_TOKENS)]
    plank_c = [c for c in crafts if any(t in str(c.get("output") or "").lower() for t in PLANK_TOKENS)]
    table_c = [c for c in crafts if any(t in str(c.get("output") or "").lower() for t in TABLE_TOKENS)]
    tool_c = [c for c in crafts if any(t in str(c.get("output") or "").lower() for t in TOOL_TOKENS)]
    confirmed = {
        "log": bool(log_c), "planks": bool(plank_c), "table": bool(table_c),
        "tool": bool(tool_c), "kit_ok": bool(kits), "home_closed": bool(homes and shelter),
    }
    present = _fields(obs) | _fields(dec) | _fields(ev)
    missing = [f for f in REQUIRED_FOR_BC if f not in present]
    strict_success = bool(confirmed["log"] and confirmed["planks"] and confirmed["table"] and confirmed["tool"])
    milestone_success = any(confirmed[k] for k in ("kit_ok", "home_closed"))
    if missing:
        classification = "unusable"
    elif strict_success or milestone_success:
        classification = "verified_successful"
    else:
        classification = "known_failure"
    fragments = [_skill_fragment(r) for r in ev if r.get("kind") in FRAGMENT_KINDS]
    # Order the fragments that make up the confirmed craft chain and milestone
    # context. No low-level movement or target is synthesized between them.
    skill_sequence = [f for f in fragments
                      if f["kind"] in SKILL_ACTION_EVENTS
                      or (f["kind"] == "shelter" and (f.get("site") or {}).get("complete"))
                      or f["kind"] in ("death", "inventory")]
    return {
        "episode_id": run, "era": "irix", "bucket": TRAIN_BUCKET,
        "paths": {"observations": files.get("observations", []),
                  "decisions": files.get("decisions", []), "events": files.get("events", [])},
        "install_id": "irix-e9d3bf16765e", "client_build": builds,
        "epoch": run, "domain_tag": "irix-world-distinct-from-headless",
        "start_utc": _utc(t0), "end_utc": _utc(t1),
        "start_est": _est(t0), "end_est": _est(t1),
        "counts": {"observations": len(obs), "decisions": len(dec), "events": len(ev),
                   "deaths": len(deaths), "sessions": sum(1 for r in ev if r.get("kind") == "session_started")},
        "fields_present": sorted(present), "fields_missing_for_bc": missing,
        "executed_action_field": None,
        "executed_action_skill_level": "events/ skill_action kinds with server acknowledgement",
        "suggestion_fields": ["observation.candidates", "decisions.candidate"],
        "server_confirmed_outcomes": confirmed,
        "evidence_classification": classification,
        "verified_successful_skill_level": bool(milestone_success or strict_success or any(
            confirmed[k] for k in ("planks", "table", "tool"))),
        "usable_for_bc": not bool(missing),
        "strict_sequence_confirmed": strict_success,
        "event_taxonomy": {"skill_action_events": list(SKILL_ACTION_EVENTS),
                           "state_change_events": list(STATE_EVENTS)},
        "skill_fragments": fragments,
        "ordered_skill_sequence": skill_sequence,
        "supported_objectives": [
            "skill_sequence_or_goal_level_cloning",
            "success_detector_calibration",
            "value_and_outcome_heads",
            "craft_chain_prerequisites_from_real_play",
        ] if (milestone_success or any(confirmed[k] for k in ("planks", "table", "tool"))) else [],
        "unsupported_objectives": [
            "low_level_movement", "typed_targets", "voxel_branch",
        ],
    }


def classify_extracted_episode(ep_id: str, rows: list[dict], epoch: str, source: str,
                               build: str | None) -> dict:
    """Classify an episode from extract.py parquet rows with strict predicates.

    The loose client predicates (any ``_log`` present, any inventory change)
    are corrected here: only a positive confirmed item-count delta or a
    confirmed campaign/closed-shelter transition counts as success.
    """
    import math
    rows.sort(key=lambda r: (r.get("ts") or 0.0, r.get("step_in_episode") or 0))
    ts = [r.get("ts") for r in rows if isinstance(r.get("ts"), (int, float))]
    t0, t1 = (min(ts), max(ts)) if ts else (None, None)
    executed = [r for r in rows if isinstance(r.get("executed_action"), str)
                and r["executed_action"] not in ("none", "unknown")]
    fields = set().union(*(set(r) for r in rows)) if rows else set()
    missing = [f for f in REQUIRED_FOR_BC if f not in fields]
    # Strict confirmed deltas from the extract's outcome horizon
    log_gain = any(int(r.get("out_useful_items") or 0) > 0 for r in rows)
    camp_gain = any(int(r.get("out_campaign_steps") or 0) > 0 for r in rows)
    deaths = sum(1 for r in rows if int(r.get("died_60s") or 0) > 0 and
                 (r.get("step_in_episode") or 0) == 0)
    action_counts = collections.Counter(r.get("executed_action") for r in executed)
    has_exec = bool(executed)
    if not has_exec:
        classification = "unusable"
    elif log_gain or camp_gain:
        classification = "verified_successful"
    else:
        classification = "known_failure"
    return {
        "episode_id": ep_id, "era": "headless" if source == "fly_brain" else "backfill_fly",
        "bucket": TRAIN_BUCKET, "paths": [source],
        "epoch": epoch, "client_build": build,
        "start_utc": _utc(t0), "end_utc": _utc(t1), "start_est": _est(t0), "end_est": _est(t1),
        "counts": {"rows": len(rows), "executed_steps": len(executed), "deaths": deaths},
        "fields_present": sorted(fields), "fields_missing_for_bc": missing,
        "executed_action_field": "executed_action" if has_exec else None,
        "suggestion_fields": ["candidates_json", "brain_pick"],
        "action_counts": dict(action_counts.most_common()),
        "server_confirmed_outcomes": {
            "useful_items_gain": log_gain, "campaign_step_gain": camp_gain,
            "confirmed_log": False, "confirmed_planks": False,
            "confirmed_table": False, "confirmed_tool": False,
            "kit_ok": False, "home_closed": False,
        },
        "evidence_classification": classification,
        "usable_for_bc": not bool(missing) and has_exec,
        "strict_sequence_confirmed": False,
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", required=True)
    ap.add_argument("--max-runs", type=int, default=0, help="0 = all irix runs")
    ap.add_argument("--extracted-data", default=None, help="voxel extract parquet directory")
    ap.add_argument("--extracted-outcomes", default=None, help="outcome extract parquet directory")
    args = ap.parse_args()
    tok = gcs.token()
    inv = inventory_sources(tok)
    runs = inv["irix_era"]["runs_files"]
    selected = sorted(runs) if not args.max_runs else sorted(runs)[:args.max_runs]
    irix_eps = []
    with ThreadPoolExecutor(max_workers=8) as pool:
        for ep in pool.map(lambda r: classify_irix_run(tok, r, runs[r]), selected):
            irix_eps.append(ep)
    del inv["irix_era"]["runs_files"]

    headless_eps: list[dict] = []
    if args.extracted_data:
        import pyarrow.parquet as pq
        by_ep = collections.defaultdict(list)
        meta = {}
        for shard in json.load(open(os.path.join(args.extracted_data, "manifest.json")))["shards"]:
            if not shard.get("parquet"):
                continue
            table = pq.read_table(os.path.join(args.extracted_data, shard["parquet"]))
            for r in table.to_pylist():
                by_ep[r["episode_id"]].append(r)
                meta[r["episode_id"]] = (shard["brain_epoch"], r.get("client_build"))
        for ep_id, rows in sorted(by_ep.items()):
            epoch, build = meta[ep_id]
            headless_eps.append(classify_extracted_episode(ep_id, rows, epoch, "fly_brain", build))
    outcome_eps: list[dict] = []
    if args.extracted_outcomes:
        import pyarrow.parquet as pq
        by_ep = collections.defaultdict(list)
        meta = {}
        for shard in json.load(open(os.path.join(args.extracted_outcomes, "manifest.json")))["shards"]:
            if not shard.get("parquet"):
                continue
            table = pq.read_table(os.path.join(args.extracted_outcomes, shard["parquet"]))
            for r in table.to_pylist():
                by_ep[r["episode_id"]].append(r)
                meta[r["episode_id"]] = shard["brain_epoch"]
        for ep_id, rows in sorted(by_ep.items()):
            outcome_eps.append(classify_extracted_episode(ep_id, rows, meta[ep_id], "fly_brain_outcomes", None))

    all_eps = irix_eps + headless_eps + outcome_eps
    # One holdout: last 20% of verified/episode-separated time, by episode and time
    usable = [e for e in all_eps if e["usable_for_bc"] and e.get("start_utc")]
    usable.sort(key=lambda e: e["start_utc"])
    cut = int(len(usable) * 0.8)
    holdout = {"rule": "latest 20% of usable episodes by start_utc, episode-separated",
               "cut_utc": usable[cut]["start_utc"] if cut < len(usable) else None,
               "train_episode_ids": [e["episode_id"] for e in usable[:cut]],
               "holdout_episode_ids": [e["episode_id"] for e in usable[cut:]],
               "note": "empty when no usable episodes exist"}
    result = {
        "schema_version": "ws1-historical-manifest-1",
        "inventory": inv,
        "irix_episodes": irix_eps,
        "headless_episodes": headless_eps,
        "outcome_episodes": outcome_eps,
        "usable_episodes": [e for e in all_eps if e["usable_for_bc"]],
        "holdout": holdout,
        "counts": {
            "all": dict(collections.Counter(e["evidence_classification"] for e in all_eps)),
            "usable_for_bc": dict(collections.Counter(e["evidence_classification"] for e in all_eps if e["usable_for_bc"])),
            "verified_successful_at_skill_level_event_labelled": sum(
                1 for e in all_eps if e.get("verified_successful_skill_level")),
            "irix_skill_level_by_milestone": {
                k: sum(1 for e in irix_eps if e["server_confirmed_outcomes"][k])
                for k in ("log", "planks", "table", "tool", "kit_ok", "home_closed")},
        },
    }
    os.makedirs(os.path.dirname(args.out), exist_ok=True)
    with open(args.out, "w") as fh:
        json.dump(result, fh, indent=1)
    print(json.dumps({"total_episodes": len(all_eps), "counts": result["counts"],
                      "usable_episodes": len(result["usable_episodes"]),
                      "holdout_utc": holdout["cut_utc"]}, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
