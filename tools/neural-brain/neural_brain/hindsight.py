"""Relabel executed decisions within a single life using confirmed future outcomes."""
from collections import Counter, deque
import gzip
import json

from .extract_snapshot import _obs_to_row
from .features import encode_step, candidate_mask, objective_idx
from .schema import CANDIDATE_TO_IDX


def confirmed(obs, out, events):
    """Require a matching server delta or state transition, even for successful skills."""
    action = out['choice']
    if out.get('status') != 'succeeded' or out.get('reason') in {
            'no_means', 'superseded', 'timeout', 'skill_blocked', 'death'}:
        return set()
    params = out.get('params') or {}
    delta = out.get('delta') or {}
    gains = {k.removeprefix('minecraft:') for k, v in (delta.get('inventory') or {}).items() if v > 0}
    losses = {k.removeprefix('minecraft:') for k, v in (delta.get('inventory') or {}).items() if v < 0}
    evidence = {name for ts, name in events if obs['received_at'] <= ts <= out['received_at'] + 1}
    targets = set()
    if action == 'gather_wood' and any(item.endswith('_log') or item == 'log' for item in gains):
        targets.add('log')
    if action in ('mine', 'collect_drops') and 'cobblestone' in gains:
        targets.add('cobblestone')
    recovery = obs.get('recovery_params') or {}
    lost = recovery.get('items')
    if (isinstance(lost, dict) and params.get('kind') == 'recover_drops'
            and any(k.removeprefix('minecraft:') in gains for k in lost)):
        targets.add('items_recovered')
    if action in ('eat', 'heal') and (delta.get('hunger') or 0) > 0 and losses:
        targets.add('food_eaten')
    if action == 'sleep_in_bed' and 'sleeping' in evidence:
        targets.add('slept')
    if action == 'place_bed' and ('bed' in evidence or out.get('placed_block')):
        targets.add('bed_placed')
    if action == 'work_on_monument' and 'monument_block' in evidence:
        targets.add('monument_block')
    if action == 'build_shelter' and 'shelter_closed' in evidence:
        targets.add('shelter_closed')
    if (action == 'go_home' or (action == 'follow_route' and params.get('site') == 'home')):
        if 'home_reached' in evidence:
            targets.add('home_reached')
    if action in ('craft', 'smelt'):
        item = str(params.get('item') or '').removeprefix('minecraft:')
        ack = out.get('craft_ack') or {}
        if ack.get('accepted') is False:
            return set()
        if item == 'planks' and any(k.endswith('_planks') for k in gains):
            targets.add('planks')
        elif item in gains:
            targets.add(item)
        elif item.startswith('place_') and item[6:] in losses and out.get('placed_block'):
            targets.add(item[6:] + '_placed')
    return targets


def partition(index, cut):
    """Exclude whole lives that overlap the time boundary, including across epochs."""
    train, test = set(), set()
    for life, (start, end) in index['periods'].items():
        if end < cut:
            train.add(life)
        elif start >= cut:
            test.add(life)
    return train, test


def examples(folder, index, cut, planner):
    """Return independent time splits with losses only on real terminal actions."""
    train, test = partition(index, cut)
    deaths = {tuple(k): v for k, v in index['deaths']}
    history = deque(maxlen=6)
    last_segment = None
    stats = [Counter(), Counter()]
    rows = [[], []]
    lives = [set(), set()]
    seen = set()
    with gzip.open(folder / 'actions.gz') as stream:
        for line in stream:
            life, segment, previous, obs, out = json.loads(line)
            split = int(life in test)
            if not split and (life not in train or out['received_at'] + 60 >= cut):
                continue
            action = out['choice']
            identity = (obs['_epoch'], obs['session'], out.get('decision_id') or obs['seq'])
            if identity in seen:
                stats[split]['duplicates'] += 1
                continue
            if action == 'continue' or action not in CANDIDATE_TO_IDX:
                continue
            if action not in {c.get('id') for c in obs['candidates']}:
                stats[split]['not_offered'] += 1
                continue
            seen.add(identity)
            ts = obs['received_at']
            if last_segment != (life, segment) or (history and ts < history[-1][0]):
                history.clear()
                last_segment = life, segment
            if out['received_at'] < ts:
                continue
            died = any(ts <= t <= max(ts + 60, out['received_at']) for t in deaths.get(identity[:2], []))
            negative = died or out['status'] != 'succeeded' or out.get('reason') in {
                'superseded', 'timeout', 'no_means', 'death', 'skill_blocked'}
            if died:
                stats[split]['death_window'] += 1
            labels = set() if negative else confirmed(obs, out, index['events'].get(str(segment), []))
            for label in labels:
                stats[split]['confirmed/' + label] += 1
            row = _obs_to_row(obs)
            features = (encode_step(row, _obs_to_row(previous) if previous else None),
                        objective_idx(row), candidate_mask(row))
            # The planner sees only the state available before the executed action.
            obs.pop('voxel', None)
            act = CANDIDATE_TO_IDX[action]
            history.append((ts, obs, features, act, negative, out['received_at']))
            stats[split]['eligible'] += 1
            if negative:
                context = index['decisions'].get(str(out.get('decision_id')))
                if not context or None in context:
                    context = planner(obs)
                rows[split].append((*features, context, act, -1, 1.0))
                stats[split]['failed/' + out['choice']] += 1
                lives[split].add(life)
            for label in sorted(labels):
                for lag, (t, state, inputs, action, failed, ended) in enumerate(reversed(history)):
                    if ts - t > 60:
                        break
                    goal = planner(state, label)
                    if goal is None:
                        stats[split]['unmapped/' + label] += 1
                        break
                    if ended > out['received_at']:
                        continue
                    rows[split].append((*inputs, goal, action, -1 if failed else 1, 0.7 ** lag))
                    kind = 'preceding_negative' if failed else 'preceding_positive'
                    stats[split][kind if lag else 'direct'] += 1
                    lives[split].add(life)
    for i in range(2):
        stats[i]['lives'] = len(lives[i])
        stats[i]['rows'] = len(rows[i])
        assert all(row[4] != CANDIDATE_TO_IDX['continue'] for row in rows[i])
        assert sum(row[5] > 0 for row in rows[i]) == stats[i]['direct'] + stats[i]['preceding_positive']
    return rows, stats
