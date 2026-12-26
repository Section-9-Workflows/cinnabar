"""Sample the opening minute of each held-out life for service replay."""
from concurrent.futures import ProcessPoolExecutor
import gzip
import json
from pathlib import Path
import sys

from .hindsight import partition


def opening(job):
    """Return observations in source order without crossing the replay tail."""
    files, starts, tail = job
    selected = []
    for name, size in files:
        if Path(name).stat().st_size != size:
            raise ValueError(name)
        with gzip.open(name) as archive:
            for raw in archive:
                if b'"kind":"observation"' not in raw:
                    continue
                obs = json.loads(raw)
                life = obs.get('episode_id')
                if (obs['kind'] == 'observation' and life in starts
                        and obs['received_at'] < min(starts[life] + 60, tail)):
                    selected.append((life, obs))
    return selected


def sample(files, folder, cut):
    """Keep the recent continuous window in addition to the opening minutes."""
    index = json.loads((folder / 'index.json').read_bytes())
    _, test = partition(index, cut)
    with gzip.open(folder / 'replay.gz') as recent:
        tail = json.loads(next(recent))[1]['received_at']
    starts = {life: index['periods'][life][0] for life in test}
    jobs = ((files[i:i+64], starts, tail) for i in range(0, len(files), 64))
    seen = set()
    with ProcessPoolExecutor(3) as pool, gzip.open(folder / 'openings.gz', 'xt', compresslevel=1) as stream:
        for group in pool.map(opening, jobs):
            for life, obs in group:
                key = (obs['_epoch'], obs['session'], obs['seq'])
                if key not in seen:
                    print(json.dumps([life, obs]), file=stream)
                    seen.add(key)
    print('opening observations', len(seen))


if __name__ == '__main__':
    manifest, folder, cut = sys.argv[1:]
    sample(sorted(json.loads(Path(manifest).read_text())), Path(folder), int(cut))
