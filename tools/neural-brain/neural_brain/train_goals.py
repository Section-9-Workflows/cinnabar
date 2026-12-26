"""Train and verify a v3-goal1 policy from archived execution outcomes."""
import argparse
from collections import Counter
from datetime import datetime, timezone
import gzip
import json
from pathlib import Path
import time

import torch
from manders_brain import recipe_map

from .goal_export import digest, encode, export, replay
from .goal_model import GoalPolicy, evaluate, fit
from .hindsight import examples, partition


class Planner:
    """Use the same encoder for campaign decisions and achieved goals."""

    def __init__(self):
        self.vocab = recipe_map.VOCAB_PATH
        data = recipe_map.load_vocab(self.vocab)
        self.sha256 = digest(self.vocab)
        self.goals, self.steps = data['goals'], data['next_steps']
        self.max_chain = data['chain_len_max']
        for names in (self.goals, self.steps):
            if names[:2] != ['none', 'unknown'] or len(set(names)) != len(names):
                raise ValueError('invalid goal vocabulary')

    def __call__(self, obs, goal=None):
        """Never substitute the campaign target for a missing hindsight goal."""
        if goal is not None and goal not in self.goals:
            return None
        if goal is None:
            result = recipe_map.goal_plan(obs)
        else:
            state = recipe_map.GOAL_STATE_TO_TARGET.get(goal, goal)
            if state in recipe_map.GOAL_STATE_NAMES:
                target = dict(kind='state', target=state, name=goal)
            else:
                target = dict(kind='item', target=recipe_map.item_id(goal), name=goal)
            plan = recipe_map.next_missing_step(obs, target)
            result = recipe_map.encode_goal(
                target, recipe_map.counts_from(obs), plan['known_stations'], observation=obs,
                plan_step=plan['step'], chain_length=plan['chain_length'])
        if result['vocab_sha256'] != self.sha256:
            raise ValueError('planner vocabulary differs from export vocabulary')
        index, step, depth = (result[k] for k in ('goal_id', 'next_step_id', 'goal_chain_len'))
        if not (0 <= index < len(self.goals) and 0 <= step < len(self.steps) and 0 <= depth <= self.max_chain):
            raise ValueError('invalid goal input')
        if goal is not None and self.goals[index] != goal:
            raise ValueError(f'goal encoder changed {goal} to {self.goals[index]}')
        return index, step, depth


def coverage(rows, planner):
    """Count goal and next-step coverage separately for both target signs."""
    return {
        outcome: dict(goals=Counter(planner.goals[row[3][0]] for row in rows if row[5] == sign),
                      steps=Counter(planner.steps[row[3][1]] for row in rows if row[5] == sign))
        for outcome, sign in [('positive', 1), ('negative', -1)]
    }


def utc(ts):
    """Keep raw data boundaries in UTC."""
    return datetime.fromtimestamp(ts, timezone.utc).isoformat()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--manifest', type=Path, required=True)
    parser.add_argument('--joined', type=Path, required=True)
    parser.add_argument('--baseline', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--cut', type=int, required=True)
    parser.add_argument('--trainer', required=True)
    parser.add_argument('--planner', required=True)
    parser.add_argument('--service', required=True)
    parser.add_argument('--epochs', type=int, default=12)
    args = parser.parse_args()
    torch.manual_seed(27)
    torch.set_num_threads(2)
    index = json.loads((args.joined / 'index.json').read_bytes())
    base = json.loads((args.baseline / 'model_metadata.json').read_bytes())
    if digest(args.baseline / 'neural_brain.onnx') != base['sha256']:
        raise ValueError('baseline hash mismatch')
    if datetime.fromisoformat(base['outcome_date_range'].split('..')[-1]).timestamp() >= args.cut:
        raise ValueError('holdout overlaps baseline training data')
    train, test = partition(index, args.cut)
    periods = index['periods']
    ranges = [[utc(min(periods[k][0] for k in split)), utc(max(periods[k][1] for k in split))]
              for split in (train, test)]
    files = json.loads(args.manifest.read_bytes())
    report = dict(snapshot=dict(sha256=digest(args.manifest), segments=len(files),
                                first=min(files)[0], last=max(files)[0]),
                  baseline=base['sha256'], trainer=args.trainer, planner=args.planner, service=args.service,
                  seed=27, epochs=args.epochs, baseline_checkpoint=digest(args.baseline / 'neural_brain.pt'),
                  train_lives=len(train), test_lives=len(test), cut_utc=utc(args.cut), train_utc=ranges[0], test_utc=ranges[1],
                  raw_observations=index['observations'], masked_continue=index['continue_receipts_masked'],
                  joined_sha256={p.name: digest(p) for p in args.joined.iterdir() if p.is_file()},
                  excluded_lives=len(periods) - len(train) - len(test))
    planner = Planner()
    report['recipe_map_sha256'] = digest(recipe_map.DEFAULT_MAP_PATH)
    (training, holdout), stats = examples(args.joined, index, args.cut, planner)
    print('train, holdout', json.dumps(stats), flush=True)
    if not stats[0]['direct'] or not stats[1]['direct']:
        raise ValueError('missing positive examples')
    model = GoalPolicy(args.baseline / 'neural_brain.pt', planner)
    report['coverage'] = dict(train=coverage(training, planner), holdout=coverage(holdout, planner))
    losses = fit(model, training, args.epochs)
    report.update(train=stats[0], holdout=stats[1], losses=losses, evaluation=evaluate(model, holdout))
    recorded = []
    replay_lives = set()
    for name in ('openings.gz', 'replay.gz'):
        with gzip.open(args.joined / name) as stream:
            for life, obs in map(json.loads, stream):
                if life in test:
                    replay_lives.add(life)
                    recorded.append((obs, planner(obs)))
    report['replay_lives'] = len(replay_lives)
    print('replay steps', len(recorded), flush=True)
    report['replay_epochs'] = Counter(obs['_epoch'] for obs, _ in recorded)
    report['replay_goals'] = Counter(planner.goals[g[0]] for _, g in recorded)
    report['replay_steps'] = Counter(planner.steps[g[1]] for _, g in recorded)
    obs, goal = recorded[0]
    example, _ = encode(obs, None, goal, torch.zeros(1, 1, model.base.hidden))
    args.out.mkdir(parents=True, exist_ok=False)
    metadata = export(model, example, args.out, planner.vocab)
    metadata.update(name='Voxel policy with hindsight goals', trained_at=time.time(),
                    trainer_commit=args.trainer, planner_commit=args.planner,
                    schema_version=base['schema_version'], voxel=base['voxel'],
                    outcome_count=stats[0]['eligible'], outcome_date_range='..'.join(ranges[0]))
    report.update(model=metadata, replay=replay(model, args.out, args.baseline, recorded))
    for name, value in [('model_metadata', metadata), ('eval_report', report), ('onnx_check', report['replay'])]:
        (args.out / f'{name}.json').write_text(json.dumps(value, indent=2, allow_nan=False) + '\n')
    print('verified', metadata['sha256'], report['replay'], flush=True)


if __name__ == '__main__':
    main()
