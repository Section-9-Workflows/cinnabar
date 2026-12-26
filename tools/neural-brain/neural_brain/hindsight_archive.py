"""Join real GCS execution receipts to their answering observations."""
from collections import defaultdict
from concurrent.futures import ProcessPoolExecutor
import gzip
import json
from pathlib import Path
import sys

from .extract_snapshot import _is_dead, _reset_reason


def key(row, field):
    """Sequence numbers only identify observations within one session and archive epoch."""
    return row['_epoch'], row.get('session'), row.get(field)


def receipts(files):
    """Read terminal outcomes before joining, including those in later files."""
    result = []
    for name, size in files:
        if Path(name).stat().st_size != size:
            raise ValueError(name)
        with gzip.open(name) as archive:
            for raw in archive:
                if b'"kind":"outcome"' in raw:
                    row = json.loads(raw)
                    if row['kind'] == 'outcome' and row.get('status') != 'started':
                        result.append(row)
    return result


def observations(job):
    """Preserve every real input and enough surrounding state for resets and evidence."""
    files, wanted, replay_start = job
    rows = []
    for name, _ in files:
        with gzip.open(name) as archive:
            for raw in archive:
                if b'"kind":"observation"' in raw:
                    obs = json.loads(raw)
                    if obs['kind'] != 'observation':
                        continue
                    identity = key(obs, 'seq')
                    if identity in wanted or obs['received_at'] >= replay_start:
                        rows.append(obs)
                    else:
                        fields = ('_epoch', 'session', 'seq', 'episode_id', 'epoch', 'received_at',
                                  'health', 'life_state', 'respawn_state', 'position', 'alive',
                                  'home_distance', 'bed', 'shelter_closed', 'sleeping')
                        state = {k: obs.get(k) for k in fields}
                        state['campaign'] = {'monument_placed': (obs.get('campaign') or {}).get('monument_placed')}
                        rows.append(state)
                elif b'"kind":"menu_v2_decision"' in raw and b'"goal_id"' in raw:
                    rows.append(json.loads(raw))
    return rows


def extract(files, folder, replay_start):
    """Record full life boundaries separately from transitions eligible for training."""
    chunks = [files[i:i+64] for i in range(0, len(files), 64)]
    outcomes = defaultdict(list)
    decisions = {}
    deaths = defaultdict(list)
    masked = 0
    periods = {}
    events = defaultdict(list)
    folder.mkdir(parents=True, exist_ok=True)
    with ProcessPoolExecutor(4) as pool:
        for group in pool.map(receipts, chunks):
            for row in group:
                if (row.get('detail') or {}).get('label') == 'death':
                    deaths[key(row, 'seq')[:2]].append(row['received_at'])
                if row.get('choice') == 'continue':
                    masked += 1
                elif row.get('status') in ('succeeded', 'failed', 'expired', 'fallback'):
                    outcomes[key(row, 'answered_observation_seq')].append(row)
        print('terminal observations', len(outcomes), flush=True)
        wanted = set()
        for epoch, session, seq in outcomes:
            if isinstance(seq, int):
                wanted.update((epoch, session, seq + offset) for offset in (-1, 0))
        prior = None
        segment = 0
        seen = set()
        with gzip.open(folder/'actions.gz', 'wt', compresslevel=1) as actions, gzip.open(
                folder/'replay.gz', 'wt', compresslevel=1) as replay:
            for i in range(0, len(chunks), 8):
                jobs = [(c, wanted, replay_start) for c in chunks[i:i+8]]
                for rows in pool.map(observations, jobs):
                    for obs in rows:
                        if obs.get('kind') == 'menu_v2_decision':
                            decisions[str(obs.get('decision_id'))] = [obs.get(k) for k in
                                ('goal_id', 'next_step_id', 'goal_chain_len')]
                            continue
                        identity = key(obs, 'seq')
                        if identity in seen:
                            continue
                        seen.add(identity)
                        ts = obs['received_at']
                        life = obs.get('episode_id') or str(identity[:2])
                        span = periods.setdefault(life, [ts, ts])
                        span[0], span[1] = min(span[0], ts), max(span[1], ts)
                        if _is_dead(obs):
                            deaths[identity[:2]].append(ts)
                        if (_reset_reason(obs, prior) or _is_dead(prior)
                                or obs.get('episode_id') != prior.get('episode_id')):
                            segment += 1
                            prior = None
                        if prior:
                            old = (prior.get('campaign') or {}).get('monument_placed')
                            new = (obs.get('campaign') or {}).get('monument_placed')
                            if old is not None and new is not None and new > old:
                                events[segment].append([ts, 'monument_block'])
                            for field in ('sleeping', 'shelter_closed', 'bed'):
                                if obs.get(field) and not prior.get(field):
                                    events[segment].append([ts, field])
                            d0, d1 = prior.get('home_distance'), obs.get('home_distance')
                            if d0 is not None and d1 is not None and d0 > 4 >= d1:
                                events[segment].append([ts, 'home_reached'])
                        if ts >= replay_start:
                            print(json.dumps([life, obs]), file=replay)
                        if identity in outcomes and not _is_dead(obs):
                            for out in outcomes[identity]:
                                print(json.dumps([life, segment, prior, obs, out]), file=actions)
                        prior = obs
    (folder/'index.json').write_text(json.dumps(dict(
        observations=len(seen), continue_receipts_masked=masked, periods=periods, events=events, decisions=decisions,
        deaths=[[list(k), v] for k, v in deaths.items()])))
    print('observations', len(seen), 'lives', len(periods), flush=True)


if __name__ == '__main__':
    manifest, folder, replay = sys.argv[1:]
    extract(sorted(json.loads(Path(manifest).read_text())), Path(folder), float(replay))
