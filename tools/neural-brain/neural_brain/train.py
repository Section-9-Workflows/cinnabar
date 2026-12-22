"""Train and evaluate the neural brain on real archived episodes.

Split is time-separated and episode-separated: episodes are ordered by
start time, the latest episodes form the test set, and no episode appears
in more than one split. Baselines are the served table model r6 and a
constant (train-majority action / train-mean value / train death rate).
No synthetic data is used anywhere.
"""
from __future__ import annotations

import argparse
import collections
import hashlib
import json
import os
import random

import torch
from torch import nn
from torch.utils.data import DataLoader, Dataset

from .features import candidate_mask, encode_step, objective_idx
from .model import NeuralBrain
from .schema import CANDIDATES, candidate_idx
from .table_baseline import TableModel

MAX_LEN = 64


def load_episodes(data_dir: str) -> list[dict]:
    import pyarrow.parquet as pq
    manifest = json.load(open(os.path.join(data_dir, "manifest.json")))
    rows = []
    for shard in manifest["shards"]:
        if shard.get("parquet"):
            rows.extend(pq.read_table(os.path.join(data_dir, shard["parquet"])).to_pylist())
    episodes: dict[str, list[dict]] = collections.defaultdict(list)
    for r in rows:
        episodes[r["episode_id"]].append(r)
    out = []
    for ep_id, ep_rows in episodes.items():
        ep_rows.sort(key=lambda r: (r.get("step_in_episode") or 0, r.get("ts") or 0))
        encoded = []
        prev = None
        for r in ep_rows:
            encoded.append({
                "numeric": encode_step(r, prev), "objective": objective_idx(r),
                "mask": candidate_mask(r), "row": r,
                "executed": candidate_idx(r["executed_action"]) if r.get("executed_action") else -1,
                "value": float(r.get("value") or 0.0),
                "died60": float(r.get("died_60s") or 0),
                "outcomes": [float(r.get("out_health_loss") or 0) / 20.0,
                             float(r.get("out_food_loss") or 0) / 20.0,
                             float(r.get("out_campaign_steps") or 0),
                             float(r.get("out_useful_items") or 0)],
            })
            prev = r
        out.append({"id": ep_id, "start": min((r.get("ts") or 0) for r in ep_rows), "steps": encoded})
    out.sort(key=lambda e: e["start"])
    return out


def chunk_episode(ep: dict) -> list[list[dict]]:
    steps = ep["steps"]
    return [steps[i:i + MAX_LEN] for i in range(0, len(steps), MAX_LEN) if steps[i:i + MAX_LEN]]


class ChunkDataset(Dataset):
    def __init__(self, episodes):
        self.chunks = [c for ep in episodes for c in chunk_episode(ep)]

    def __len__(self):
        return len(self.chunks)

    def __getitem__(self, i):
        return self.chunks[i]


def collate(batch):
    maxlen = max(len(c) for c in batch)
    numeric, objective, mask, executed, value, died, outcomes, lengths = [], [], [], [], [], [], [], []
    for chunk in batch:
        pad = maxlen - len(chunk)
        numeric.append([s["numeric"] for s in chunk] + [[0.0] * len(chunk[0]["numeric"])] * pad)
        objective.append([s["objective"] for s in chunk] + [0] * pad)
        mask.append([s["mask"] for s in chunk] + [[0.0] * len(CANDIDATES)] * pad)
        executed.append([s["executed"] for s in chunk] + [-1] * pad)
        value.append([s["value"] for s in chunk] + [0.0] * pad)
        died.append([s["died60"] for s in chunk] + [0.0] * pad)
        outcomes.append([s["outcomes"] for s in chunk] + [[0.0] * 4] * pad)
        lengths.append(len(chunk))
    return (torch.tensor(numeric), torch.tensor(objective), torch.tensor(mask),
            torch.tensor(executed), torch.tensor(value), torch.tensor(died),
            torch.tensor(outcomes), lengths)


def run_model(model, batch, device):
    """Run a padded chunk batch through encoder+GRU in one GRU call."""
    numeric, objective, mask, *_ = batch
    numeric, objective, mask = numeric.to(device), objective.to(device), mask.to(device)
    bsz, steps = numeric.shape[0], numeric.shape[1]
    emb = model.objective_emb(objective)
    x = torch.cat([numeric, emb, mask], dim=-1)
    x = model.encoder(x.reshape(bsz * steps, -1)).reshape(bsz, steps, -1)
    out, _ = model.gru(x)
    return model.policy_head(out), model.value_head(out).squeeze(-1), model.outcome_head(out)


def evaluate(model, episodes, table: TableModel, constants, device) -> dict:
    model.eval()
    rows = [s for ep in episodes for s in ep["steps"] if s["executed"] >= 0]
    n = len(rows)
    neural_correct = table_correct = const_correct = 0
    neural_value_se = table_value_se = const_value_se = 0.0
    neural_brier = table_brier = const_brier = 0.0
    per_source = collections.defaultdict(lambda: [0, 0, 0])  # total, neural correct, table correct
    with torch.no_grad():
        for ep in episodes:
            for chunk in chunk_episode(ep):
                batch = collate([chunk])
                logits, values, outcomes = run_model(model, batch, device)
                masked = logits.clone()
                mask_t = batch[2]
                masked[mask_t == 0] = -1e9
                picks = masked.argmax(-1)[0].tolist()
                for i, step in enumerate(chunk):
                    if step["executed"] < 0:
                        continue
                    row = step["row"]
                    src = row.get("action_source") or "unknown"
                    per_source[src][0] += 1
                    if picks[i] == step["executed"]:
                        neural_correct += 1; per_source[src][1] += 1
                    offered = json.loads(row.get("candidates_json") or "[]")
                    table_pick = table.pick(row, offered) if offered else None
                    if table_pick is not None and candidate_idx(table_pick) == step["executed"]:
                        table_correct += 1; per_source[src][2] += 1
                    if constants["action"] == step["executed"]:
                        const_correct += 1
                    neural_value_se += (float(values[0, i]) - step["value"]) ** 2
                    table_value_se += (table.value(row, row.get("executed_action")) - step["value"]) ** 2
                    const_value_se += (constants["value"] - step["value"]) ** 2
                    p_neural = torch.sigmoid(outcomes[0, i, 0]).item()
                    neural_brier += (p_neural - step["died60"]) ** 2
                    table_brier += (table.death_rate(row, row.get("executed_action")) - step["died60"]) ** 2
                    const_brier += (constants["death_rate"] - step["died60"]) ** 2
    def mse(se): return se / n if n else float("nan")
    return {
        "steps_with_known_execution": n, "episodes": len(episodes),
        "policy_accuracy": {"neural": neural_correct / n if n else 0, "table_r6": table_correct / n if n else 0,
                            "constant": const_correct / n if n else 0},
        "value_mse": {"neural": mse(neural_value_se), "table_r6": mse(table_value_se), "constant": mse(const_value_se)},
        "death60_brier": {"neural": mse(neural_brier), "table_r6": mse(table_brier), "constant": mse(const_brier)},
        "policy_accuracy_by_action_source": {
            src: {"n": v[0], "neural": v[1] / v[0] if v[0] else 0, "table_r6": v[2] / v[0] if v[0] else 0}
            for src, v in sorted(per_source.items())},
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--data", default=os.path.join(os.path.dirname(__file__), "..", "data", "v1"))
    ap.add_argument("--served-model", required=True, help="local copy of candidates/_served/de36a92d….json")
    ap.add_argument("--out", default=os.path.join(os.path.dirname(__file__), "..", "artifacts"))
    ap.add_argument("--epochs", type=int, default=8)
    ap.add_argument("--hidden", type=int, default=128)
    ap.add_argument("--seed", type=int, default=7)
    args = ap.parse_args()
    torch.manual_seed(args.seed); random.seed(args.seed)
    device = "cpu"
    episodes = load_episodes(args.data)
    # Time-separated, episode-separated split: episodes are ordered by start
    # time and assigned whole to one split. Cut points are chosen so the
    # test set holds the latest ~20% of steps with known execution (early
    # legacy fragments carry no executed_action telemetry at all, so an
    # episode-count split would put every learnable step in the test set).
    known_per_ep = [sum(1 for s in ep["steps"] if s["executed"] >= 0) for ep in episodes]
    total_known = sum(known_per_ep)
    def _cut(target_from_end):
        acc, idx = 0, len(episodes)
        for i in range(len(episodes) - 1, -1, -1):
            acc += known_per_ep[i]
            if acc >= target_from_end:
                idx = i
                break
        return idx
    test_start = _cut(int(total_known * 0.2))
    val_start = _cut(int(total_known * 0.3))
    train_eps, val_eps, test_eps = episodes[:val_start], episodes[val_start:test_start], episodes[test_start:]
    train_steps = [s for ep in train_eps for s in ep["steps"] if s["executed"] >= 0]
    constants = {
        "action": collections.Counter(s["executed"] for s in train_steps).most_common(1)[0][0],
        "value": sum(s["value"] for s in train_steps) / max(1, len(train_steps)),
        "death_rate": sum(s["died60"] for s in train_steps) / max(1, len(train_steps)),
    }
    table = TableModel(json.load(open(args.served_model)))
    model = NeuralBrain(hidden=args.hidden)
    opt = torch.optim.AdamW(model.parameters(), lr=1e-3, weight_decay=1e-4)
    ce = nn.CrossEntropyLoss(ignore_index=-1)
    loader = DataLoader(ChunkDataset(train_eps), batch_size=32, shuffle=True, collate_fn=collate)
    for epoch in range(args.epochs):
        model.train(); total = 0.0
        for batch in loader:
            logits, values, outcomes = run_model(model, batch, device)
            executed, value, died, out_t = batch[3], batch[4], batch[5], batch[6]
            # Policy learns only where execution is proven; value/outcome
            # heads learn on every real (non-padded) step.
            valid = torch.arange(logits.shape[1]).unsqueeze(0) < torch.tensor(batch[7]).unsqueeze(1)
            loss_policy = ce(logits.reshape(-1, len(CANDIDATES)), executed.reshape(-1))
            loss_value = ((values - value) ** 2)[valid].mean() if valid.any() else torch.tensor(0.0)
            death_loss = nn.functional.binary_cross_entropy_with_logits(
                outcomes[..., 0][valid], died[valid]) if valid.any() else torch.tensor(0.0)
            out_loss = ((outcomes[..., 1:][valid] - out_t[valid]) ** 2).mean() if valid.any() else torch.tensor(0.0)
            loss = loss_policy + 0.5 * loss_value + 0.5 * death_loss + 0.25 * out_loss
            opt.zero_grad(); loss.backward(); opt.step()
            total += float(loss)
        print(f"epoch {epoch}: loss {total / max(1, len(loader)):.4f}", flush=True)
    os.makedirs(args.out, exist_ok=True)
    model_path = os.path.join(args.out, "neural_brain.pt")
    torch.save({"state_dict": model.state_dict(), "hidden": args.hidden,
                "constants": constants, "seed": args.seed}, model_path)
    metrics = {
        "split": {"episodes_total": len(episodes), "train_episodes": len(train_eps),
                  "val_episodes": len(val_eps), "test_episodes": len(test_eps),
                  "test_start_ts": test_eps[0]["start"] if test_eps else None,
                  "train_end_ts": train_eps[-1]["start"] if train_eps else None,
                  "note": "time-ordered by episode start; no episode crosses splits"},
        "constants_train": {"action": CANDIDATES[constants["action"]], "value": constants["value"],
                            "death_rate": constants["death_rate"]},
        "table_model": {"version": table.version},
        "val": evaluate(model, val_eps, table, constants, device),
        "test": evaluate(model, test_eps, table, constants, device),
    }
    with open(os.path.join(args.out, "metrics.json"), "w") as fh:
        json.dump(metrics, fh, indent=1)
    metrics["model_sha256"] = hashlib.sha256(open(model_path, "rb").read()).hexdigest()
    with open(os.path.join(args.out, "metrics.json"), "w") as fh:
        json.dump(metrics, fh, indent=1)
    print(json.dumps(metrics, indent=1))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
