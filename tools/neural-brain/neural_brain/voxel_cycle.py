"""Run one voxel improvement cycle on real recorded data only.

Re-extracts the brain archive, counts real observations carrying ``voxel``,
then trains and exports the voxel model. With too little voxel data it still
trains on the real rows that exist, reports the counts, and leaves the same
entry point for the next cycle to pick up automatically.
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys


def voxel_row_count(data_dir: str) -> dict:
    import pyarrow.parquet as pq
    manifest = json.load(open(os.path.join(data_dir, "manifest.json")))
    with_voxel = total = 0
    for shard in manifest["shards"]:
        if not shard.get("parquet"):
            continue
        table = pq.read_table(os.path.join(data_dir, shard["parquet"]),
                              columns=["voxel_json"])
        for value in table.column("voxel_json").to_pylist():
            total += 1
            with_voxel += int(isinstance(value, str) and bool(value))
        del table
    return {"rows": total, "rows_with_voxel": with_voxel}


def _trainer_commit() -> str:
    root = os.path.abspath(__file__)
    for _ in range(5):
        root = os.path.dirname(root)
    if not os.path.exists(os.path.join(root, ".git")):
        root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
    for candidate in (root, os.environ.get("VOXEL_TRAINER_REPO", ""),
                      "/home/agent/orca/workspaces/Manders/cycle-voxel-0030"):
        if not candidate or not os.path.exists(os.path.join(candidate, ".git")):
            continue
        if candidate.startswith("/home/agent/orca/workspaces/Manders/cycle-voxel-0030"):
            continue
        try:
            return subprocess.check_output(["git", "-C", candidate, "rev-parse", "--short", "HEAD"],
                                           stderr=subprocess.DEVNULL, text=True).strip()
        except (OSError, subprocess.CalledProcessError):
            continue
    return ""


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", required=True, help="extracted parquet directory")
    ap.add_argument("--outcomes", default=None)
    ap.add_argument("--served-model", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--epochs", type=int, default=3)
    ap.add_argument("--min-voxel-rows", type=int, default=1000)
    ap.add_argument("--exclude-reasons", default="no_plan,slow_bare_handed,no_hand_plug_heading,day_limit")
    ap.add_argument("--balance-alpha", type=float, default=0.0)
    ap.add_argument("--balance-cap", type=float, default=8.0)
    ap.add_argument("--extract", action="store_true",
                    help="re-extract the GCS archive into --data first")
    args = ap.parse_args()
    os.makedirs(args.out, exist_ok=True)
    if args.extract:
        from . import extract
        sys.argv = ["neural_brain.extract", "--out", args.data]
        extract.main()
    counts = voxel_row_count(args.data)
    require = counts["rows_with_voxel"] >= args.min_voxel_rows
    print(json.dumps({"voxel_cycle_counts": counts,
                      "require_voxel": require,
                      "note": ("next cycle picks up the same entry point"
                               if require else "too little voxel data yet")}), flush=True)
    train_args = ["--data", args.data, "--served-model", args.served_model,
                  "--out", args.out, "--epochs", str(args.epochs),
                  "--balance-alpha", str(args.balance_alpha),
                  "--balance-cap", str(args.balance_cap)]
    if args.outcomes:
        train_args += ["--outcomes", args.outcomes, "--outcome-weight", "12.0"]
        if args.exclude_reasons:
            train_args += ["--exclude-reasons", args.exclude_reasons]
    if not require:
        train_args.append("--allow-no-voxel")
    env = os.environ.copy()
    env["VOXEL_TRAINER_COMMIT"] = env.get("VOXEL_TRAINER_COMMIT") or _trainer_commit()
    code = subprocess.call([sys.executable, "-m", "neural_brain.train", *train_args], env=env)
    if code:
        return code
    code = subprocess.call([sys.executable, "-m", "neural_brain.export_onnx",
                            "--data", args.data, "--model",
                            os.path.join(args.out, "neural_brain.pt"),
                            "--out", args.out, "--tail-episodes", "30"]
                           + ([] if require else ["--allow-no-voxel"]), env=env)
    if code:
        return code
    report = {"voxel_cycle_counts": counts, "require_voxel": require,
              "onnx_check": os.path.join(args.out, "onnx_check.json"),
              "metadata": os.path.join(args.out, "model_metadata.json")}
    with open(os.path.join(args.out, "voxel_cycle_counts.json"), "w") as fh:
        json.dump(report, fh, indent=1)
    print(json.dumps(report, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
