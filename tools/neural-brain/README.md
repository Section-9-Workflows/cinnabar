# Neural brain — dataset and first learner

Dataset and first PyTorch learner for the Manders brain (Section 9 item 3).
This replaces nothing live: no brain restart, deploy or served-model change
is in scope here. The Modal trainer under `/home/agent/training-work` is a
read-only reference and is never run or changed by this code.

## Layout

- `neural_brain/schema.py` — versioned schema (`1.0.0`), candidate/objective
  vocabularies, frozen outcome weights shared with the served table model.
- `neural_brain/extract.py` — read-only GCS extraction into one parquet
  shard per brain epoch (Ray-friendly), plus `manifest.json` provenance.
- `neural_brain/dataset_card.py` — generates `DATASET_CARD.md` from shards.
- `neural_brain/model.py` — state encoder + GRU + policy, value and
  outcome heads.
- `neural_brain/train.py` — training and time-/episode-separated evaluation
  against the served table model r6 and a constant baseline.
- `neural_brain/export_onnx.py` — ONNX export, numerical/action agreement
  on real recorded trajectories, and batch-1 CPU latency.
- `neural_brain/table_baseline.py` — r6 cell lookup for evaluation only.

## Run

```sh
tools/neural-brain/.venv/bin/python -m neural_brain.extract
tools/neural-brain/.venv/bin/python -m neural_brain.dataset_card
tools/neural-brain/.venv/bin/python -m neural_brain.train --served-model <local r6 json>
tools/neural-brain/.venv/bin/python -m neural_brain.export_onnx
```

Extraction reads `batou-box-manders-training` read-only through
`/home/agent/migration/baseline-work/gcs.py`. Credentials are never printed.
Ray can read the shard directory directly
(`ray.data.read_parquet("tools/neural-brain/data/v1/*.parquet")`) when the
cluster image and dataset PVC from the runtime worker are ready; no
competing base image is built here.

Owner-facing report times use America/New_York; raw records keep UTC.
