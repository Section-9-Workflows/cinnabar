"""Load WS1's verified irix skill-level teacher fragments as real learner steps.

Reads the WS1 adapter manifest (``ws1-historical-manifest.json``) and the run's
real ``observations/`` GCS stream. Every step comes from a real event with
server acknowledgement and a real observation at or before that event. No
frame, voxel, parameter, movement or outcome is invented. Contract v3 masks
mark everything the irix stream lacks.

The mapping from event kind to menu behaviour id lives in ``EVENT_TO_BEHAVIOUR``.
Unmapped kinds stay unmapped and never produce a label.
"""
from __future__ import annotations

import argparse
import collections
import gzip
import json
import os
import re
import sys
from concurrent.futures import ThreadPoolExecutor

sys.path.insert(0, "/home/agent/migration/baseline-work")
import gcs  # noqa: E402

from .conditioning import DOMAIN_IRIX, DOMAIN_TAGS, MISSING_MASK_FIELDS, PARAM_FIELDS
from .features import candidate_mask, encode_step, objective_idx
from .schema import CANDIDATES, candidate_idx

GOAL_NO_GOAL = len(CANDIDATES)

# Event kinds from WS1's SKILL_ACTION_EVENTS that name a real executed skill
# with a clear menu counterpart. Everything else stays unmapped.
EVENT_TO_BEHAVIOUR = {
    "craft_requested": "craft",
    "craft_response": "craft",
    "craft_output_observed": "craft",
    "hide_started": "hide",
    "hide_sealed": "hide",
    "hide_ended": "hide",
    "hide_seal_attempt": "hide",
    "hide_seal_gave_up": "hide",
    "ate_last_resort": "eat",
    "construction_confirmed": "build_shelter",
    "shelter_repair_started": "build_shelter",
    "structure_repaired": "build_shelter",
    "recovery_destination_selected": "follow_route",
    "recovery_destination_reached": "follow_route",
    "safe_exit_learned": "follow_route",
    "way_out_planned": "follow_route",
    "way_out_ended": "follow_route",
    "dig_out_started": "go_home",
    "dig_out_ended": "go_home",
    "starter_stage_changed": "gather_wood",
}

# Kinds WS1 classes as skill_action but that name no clear menu behaviour.
UNMAPPED_REASON = {
    "recovery_destination_rejected": "a rejected destination, not an executed skill",
    "ledge_exit": "an escape reflex with no menu counterpart",
    "pit_swim_out": "an escape reflex with no menu counterpart",
    "burrow_away_started": "an escape reflex with no menu counterpart",
    "burrow_away_ended": "an escape reflex with no menu counterpart",
    "bed_search_selected": "a bed search, not a sleep or placement",
    "bed_search_deferred": "a deferred search, not an executed skill",
}


def _candidate(name):
    assert name in CANDIDATES, name
    return CANDIDATES.index(name)


EVENT_TO_IDX = {k: _candidate(v) for k, v in EVENT_TO_BEHAVIOUR.items()}

# Craft kinds that must be an accepted chain to count as an executed craft.
ACCEPTED_CRAFT_KINDS = ("craft_requested", "craft_response", "craft_output_observed")


def _accepted_craft(fragment: dict) -> bool:
    kind = fragment.get("kind")
    if kind not in ACCEPTED_CRAFT_KINDS:
        return True
    if kind == "craft_requested":
        return isinstance(fragment.get("output"), str)
    if kind == "craft_response":
        return str(fragment.get("status") or "") == "Accepted"
    if kind == "craft_output_observed":
        return bool(fragment.get("accepted")) and (fragment.get("increase") or 0) > 0
    return False


def _missing_mask():
    """v3 mask for an irix observation: everything the stream lacks is 1."""
    return [1.0] * len(MISSING_MASK_FIELDS)


def _observation_features(obs: dict) -> list[float]:
    """Encode a real irix observation with the shared headless feature order."""
    row = {
        "health": obs.get("health"), "hunger": obs.get("hunger"),
        "pos_x": (obs.get("position") or [None, None, None])[0],
        "pos_y": (obs.get("position") or [None, None, None])[1],
        "pos_z": (obs.get("position") or [None, None, None])[2],
        "night": obs.get("night"), "storm": obs.get("storm"),
        "shelter_closed": obs.get("shelter_closed"),
        "progress_age_seconds": obs.get("progress_age_seconds"),
        "players_online_count": len(obs.get("players_online") or []),
        "other_players_count": len(obs.get("players_online") or []),
        "objective": obs.get("objective"),
        "campaign_json": json.dumps(obs.get("campaign") or {}, default=str),
        "inv_total": sum(v for v in (obs.get("inventory") or {}).values()
                         if isinstance(v, (int, float))),
        "inv_types": len(obs.get("inventory") or {}),
        "inv_useful_types": 0,
        "has_food": False, "has_tool": False, "armed": False,
        "inventory_json": json.dumps(obs.get("inventory") or {}, default=str),
        "last_damage_amount": None,
        "dist_spawn": None, "dist_home": None,
        "ts": obs.get("captured_at"),
        "candidates_json": json.dumps([c.get("id") for c in (obs.get("candidates") or [])
                                       if isinstance(c, dict)]),
    }
    return encode_step(row, None)


def _file_range(path: str):
    m = re.search(r"(\d+)-(\d+)\.ndjson", path)
    return (int(m.group(1)), int(m.group(2))) if m else None


def _download(tok: str, bucket: str, path: str):
    try:
        raw = gzip.decompress(gcs.download(tok, bucket, path))
        return path, [json.loads(l) for l in raw.splitlines() if l.strip()]
    except Exception:
        return path, []


def _needed_observation_files(ep: dict) -> list[str]:
    """Select real observation files whose seq range brackets each event time.

    The irix observation stream runs at about 1 record per second and its
    file names carry contiguous seq ranges. ``captured_at`` minus the run
    epoch minus 10 seconds approximates the observation seq. A +/-5 margin
    keeps the join at or before the event without reading the whole run.
    """
    base = float(ep["epoch"].split("-")[1])
    files = {p: r for p in ep["paths"]["observations"] if (r := _file_range(p))}
    need = set()
    for f in ep["skill_fragments"]:
        s = f["at_epoch"] - base - 10
        for p, (a, b) in files.items():
            if a - 5 <= s <= b + 5:
                need.add(p)
    return sorted(need)


def load_irix_runs(manifest_path: str, workers: int = 8) -> tuple[list[dict], dict]:
    """Return real teacher episodes and provenance for the approved run."""
    manifest = json.load(open(manifest_path))
    runs = [e for e in manifest["irix_episodes"] if e["verified_successful_skill_level"]]
    runs.sort(key=lambda e: e["start_utc"])
    tok = gcs.token()
    bucket = gcs.TRAIN_BUCKET

    all_files = []
    for ep in runs:
        all_files.extend((ep, p) for p in _needed_observation_files(ep))
    paths = sorted({p for _, p in all_files})
    with ThreadPoolExecutor(max_workers=workers) as pool:
        downloaded = dict(pool.map(lambda p: _download(tok, bucket, p), paths))

    episodes = []
    stats = collections.Counter()
    for ep in runs:
        records = []
        for p in _needed_observation_files(ep):
            records.extend(downloaded.get(p, []))
        obs = sorted((r for r in records if r.get("kind") == "observation"
                      and isinstance(r.get("captured_at"), (int, float))),
                     key=lambda r: r["captured_at"])
        if not obs:
            stats["runs_without_observation"] += 1
            continue
        frag = [f for f in ep["skill_fragments"]
                if f.get("class") == "skill_action" and isinstance(f.get("at_epoch"), (int, float))]
        frag.sort(key=lambda f: (f["at_epoch"], f.get("seq") or 0))
        steps = []
        cursor = 0
        previous_goal = GOAL_NO_GOAL
        for f in frag:
            kind = f.get("kind")
            if kind not in EVENT_TO_IDX or not _accepted_craft(f):
                stats["unmapped_or_unaccepted"] += 1
                continue
            t = f["at_epoch"]
            while cursor + 1 < len(obs) and obs[cursor + 1]["captured_at"] <= t:
                cursor += 1
            if obs[cursor]["captured_at"] > t:
                stats["fragments_before_first_observation"] += 1
                continue
            o = obs[cursor]
            goal_idx = previous_goal
            steps.append({
                "episode_id": ep["episode_id"],
                "at_epoch": t,
                "seq": f.get("seq"),
                "kind": kind,
                "domain": DOMAIN_IRIX,
                "action_source": "legacy_teacher",
                "numeric": _observation_features(o),
                "objective": objective_idx({"objective": o.get("objective")}),
                "mask": candidate_mask({"candidates_json": json.dumps(
                    [c.get("id") for c in (o.get("candidates") or []) if isinstance(c, dict)])}),
                "voxel": None,
                "voxel_valid": False,
                "goal": goal_idx,
                "task": [0.0] * 9,
                "missing_mask": _missing_mask(),
                "params": [0.0] * len(PARAM_FIELDS),
                "param_mask": [0.0] * len(PARAM_FIELDS),
                "executed": EVENT_TO_IDX[kind],
                "value": 0.0,
                "reward": 0.0,
                "died60": 0.0,
                "weight": 1.0,
                "outcomes": [0.0] * 4,
                "intervention": None,
                "episode_boundary": False,
                "row": {"confirmed_outcome": None, "action_source": "legacy_teacher"},
            })
            stats["real_steps"] += 1
            previous_goal = EVENT_TO_IDX[kind]
        if steps:
            steps[0]["episode_boundary"] = True
            episodes.append({
                "id": ep["episode_id"], "start": ep["start_utc"],
                "start_epoch": float(ep["epoch"].split("-")[1]),
                "domain_tag": ep["domain_tag"],
                "outcomes": ep["server_confirmed_outcomes"],
                "craft_chain": [f.get("output") for f in frag
                                if f["kind"] == "craft_output_observed"
                                and f.get("accepted") and (f.get("increase") or 0) > 0],
                "steps": steps,
            })
    provenance = {
        "manifest": os.path.abspath(manifest_path),
        "manifest_sha256": _sha256(manifest_path),
        "manifest_commit": MANIFEST_COMMIT,
        "runs_selected": len(runs),
        "observation_files_read": len(paths),
        "stats": dict(stats),
        "mapping": EVENT_TO_BEHAVIOUR,
        "unmapped_reasons": UNMAPPED_REASON,
        "domain_tags": list(DOMAIN_TAGS),
    }
    return episodes, provenance


def _sha256(path: str) -> str:
    import hashlib
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


MANIFEST_COMMIT = "b7f0061b9"


def irix_holdout(episodes: list[dict], fraction: float = 0.2):
    """Time-based, run-separated holdout: latest 20% by start, no run crosses."""
    ordered = sorted(episodes, key=lambda e: e["start"])
    cut = max(1, int(round(len(ordered) * (1.0 - fraction))))
    return ordered[:cut], ordered[cut:]


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--manifest", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--workers", type=int, default=8)
    args = ap.parse_args()
    episodes, provenance = load_irix_runs(args.manifest, args.workers)
    train, holdout = irix_holdout(episodes)
    payload = {"train": train, "holdout": holdout, "provenance": provenance,
               "holdout_cut": holdout[0]["start"] if holdout else None}
    with open(args.out, "w") as fh:
        json.dump(payload, fh)
    print(json.dumps({"train_runs": len(train), "holdout_runs": len(holdout),
                      "train_steps": sum(len(e["steps"]) for e in train),
                      "holdout_steps": sum(len(e["steps"]) for e in holdout),
                      "provenance": provenance}, indent=1)[:4000])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
