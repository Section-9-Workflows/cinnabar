"""Generate DATASET_CARD.md from extracted parquet shards + manifest."""
from __future__ import annotations

import argparse
import collections
import datetime
import json
import os


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", default=os.path.join(os.path.dirname(__file__), "..", "data", "v1"))
    ap.add_argument("--out", default=None)
    args = ap.parse_args()
    import pyarrow.parquet as pq

    manifest = json.load(open(os.path.join(args.data, "manifest.json")))
    rows = []
    for shard in manifest["shards"]:
        if shard.get("parquet"):
            rows.extend(pq.read_table(os.path.join(args.data, shard["parquet"])).to_pylist())
    rows.sort(key=lambda r: (r.get("ts") or 0))
    episodes = collections.defaultdict(list)
    for r in rows:
        episodes[r["episode_id"]].append(r)
    ts_values = [r["ts"] for r in rows if r.get("ts")]
    hours = (max(ts_values) - min(ts_values)) / 3600.0 if ts_values else 0.0
    # Play hours: sum of episode spans (gaps between episodes excluded).
    play_seconds = 0.0
    for ep_rows in episodes.values():
        ets = [r["ts"] for r in ep_rows if r.get("ts")]
        if len(ets) >= 2:
            play_seconds += max(ets) - min(ets)
    sources = collections.Counter(r.get("action_source") for r in rows)
    splits = collections.Counter(r.get("split_reason") for r in rows if r.get("step_in_episode") == 0)
    gaps = sum(1 for a, b in zip(rows, rows[1:]) if a.get("session") == b.get("session")
               and isinstance(a.get("seq"), int) and isinstance(b.get("seq"), int) and b["seq"] - a["seq"] > 1)
    models = collections.Counter(r.get("model_version") for r in rows)
    builds = collections.Counter(r.get("client_build") for r in rows)
    first = datetime.datetime.fromtimestamp(min(ts_values), datetime.timezone.utc).isoformat() if ts_values else "?"
    last = datetime.datetime.fromtimestamp(max(ts_values), datetime.timezone.utc).isoformat() if ts_values else "?"
    lines = [
        "# Dataset card — manders-fly-brain-sequences",
        "",
        f"- Schema version: `{manifest['schema_version']}` (see `neural_brain/schema.py`)",
        f"- Source: GCS bucket `{manifest['bucket']}`, prefix `{manifest['prefix']}`, read-only",
        f"- Rows (steps): {len(rows)}",
        f"- Episodes (lives/segments): {len(episodes)}",
        f"- Source files: {manifest['totals'].get('source_files')}, source bytes: {manifest['totals'].get('source_bytes')}",
        f"- Wall span (UTC): {first} to {last} ({hours:.1f} h)",
        f"- Play time (sum of episode spans): {play_seconds / 3600.0:.1f} h",
        f"- Sequence gaps (>1 seq step within a session): {gaps}",
        f"- Action sources: {dict(sources)}",
        f"- Episode split reasons (first row of each episode): {dict(splits)}",
        f"- Brain model versions seen: {dict(models)}",
        f"- Client builds seen: {dict(builds)}",
        f"- Steps labelled stuck: {sum(1 for r in rows if r.get('is_stuck'))}, "
        f"starving: {sum(1 for r in rows if r.get('is_starving'))}, "
        f"repeated-action: {sum(1 for r in rows if r.get('is_repeated'))}, "
        f"any poor-segment flag: {sum(1 for r in rows if r.get('is_poor_segment'))}",
        f"- Deaths within 60s of a step: {sum(r.get('died_60s') or 0 for r in rows)}, "
        f"within 180s: {sum(r.get('died_180s') or 0 for r in rows)}",
        "",
        "## Splits and labels",
        "",
        "Episodes split at death, respawn, session change, brain/client epoch "
        "change, teleport (>50 blocks between consecutive observations), "
        "model-version change and large sequence gaps. `action_source` is "
        "`brain` when the executed action equals the brain pick and the "
        "answering observation is within 5 seq of the decision, "
        "`game_local` when an executed action is proven but differs or no "
        "brain pick was answered, and `unknown` otherwise. Stuck/poor "
        "segments are labelled (`quality_flags_json`, `is_stuck`, "
        "`is_starving`, `is_repeated`, `is_poor_segment`), never silently "
        "copied or dropped.",
        "",
        "## Known capture gaps (schema 1.0.0)",
        "",
        "`last_damage` is not present in the archived observations; "
        "`last_damage_amount` is therefore null in the raw shard and the "
        "encoder derives it from the observed health drop (documented in "
        "`features.py`). Look direction, velocity, nearby blocks/entities "
        "and low-level actions are reserved as null columns "
        "(`FUTURE_COLUMNS`) for the richer capture.",
        "",
        "## Provenance",
        "",
        "Per-shard source GCS objects, sizes and MD5 hashes are in "
        "`manifest.json` next to the shards. Owner-facing times in reports "
        "use America/New_York; raw `ts` values here and in shards are UTC epoch seconds.",
        "",
        "## Shards",
        "",
    ]
    for shard in manifest["shards"]:
        lines.append(f"- `{shard['brain_epoch']}`: {shard['rows']} rows, "
                     f"{shard['episodes']} episodes, parquet sha256 `{shard.get('parquet_sha256')}`")
    out = args.out or os.path.join(args.data, "DATASET_CARD.md")
    open(out, "w").write("\n".join(lines) + "\n")
    print(out)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
