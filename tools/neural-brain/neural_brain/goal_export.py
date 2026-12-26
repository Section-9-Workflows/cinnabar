"""Export on a recorded state and replay the two service contracts on held-out play."""
from collections import Counter
from hashlib import sha256
import json
from pathlib import Path
from time import perf_counter

import numpy as np
import onnx
import torch

from .extract_snapshot import _obs_to_row
from .features import encode_step, candidate_mask, objective_idx
from .schema import CANDIDATES
from .voxel import decode_voxel

INPUTS = ['numeric', 'objective', 'candidate_mask', 'hidden', 'voxel',
          'goal_id', 'next_step_id', 'goal_chain_len']
OUTPUTS = ['policy_logits', 'value', 'outcomes', 'new_hidden']


def digest(path):
    """Return the hash of the bytes shipped to inference."""
    return sha256(Path(path).read_bytes()).hexdigest()


def encode(obs, previous, goal, hidden):
    """Use the serving feature order and a recorded voxel field."""
    row = _obs_to_row(obs)
    voxel, valid = decode_voxel(obs.get('voxel'), obs.get('threats'), obs.get('nearby_players'))
    if not valid:
        raise ValueError('missing real voxel field')
    args = (torch.tensor([encode_step(row, previous)]), torch.tensor([objective_idx(row)]),
            torch.tensor([candidate_mask(row)]), hidden, torch.from_numpy(voxel[None]),
            torch.tensor([goal[0]]), torch.tensor([goal[1]]),
            torch.tensor([[goal[2]]], dtype=torch.float32))
    return args, row


def export(model, example, folder, vocab):
    """Bind the ONNX graph to the exact goal vocabulary used during training."""
    model.eval()
    path = folder / 'neural_brain.onnx'
    torch.save(model.state_dict(), folder / 'neural_brain.pt')
    torch.onnx.export(model, example, str(path), input_names=INPUTS, output_names=OUTPUTS,
                      opset_version=17, dynamo=False, dynamic_axes={
                          k: {int(k in ('hidden', 'new_hidden')): 'batch'} for k in INPUTS + OUTPUTS})
    graph = onnx.load(path)
    metadata = dict(contract='v3-goal1', goal_vocab_sha256=digest(vocab))
    onnx.helper.set_model_props(graph, metadata)
    onnx.checker.check_model(graph)
    onnx.save(graph, path)
    (folder / vocab.name).write_bytes(vocab.read_bytes())
    (folder / 'model.sha256').write_text(f'{digest(path)}  {path.name}\n')
    return dict(metadata, sha256=digest(path), inputs=INPUTS, outputs=OUTPUTS)


@torch.no_grad()
def replay(model, folder, baseline, examples):
    """Check service logits with independent GRU carry on consecutive real observations."""
    from inference_service import InferenceEngine
    from manders_brain import neural_shadow

    engines = [InferenceEngine(str(p / 'neural_brain.onnx'), 2) for p in (baseline, folder)]
    latency, wall = [[], []], [[], []]
    picks = [Counter(), Counter()]
    offers, heal_without_eat = Counter(), [0, 0]
    previous = None
    agreement = changed = 0
    transitions = Counter()
    max_error = 0.
    for obs, goal in examples:
        observation = dict(obs, **dict(zip(INPUTS[-3:], goal)))
        request = neural_shadow._request(observation, obs.get('answered_decision_id'), obs['session'])
        results = []
        for i, engine in enumerate(engines):
            start = perf_counter()
            result = engine.predict(request)
            wall[i].append((perf_counter() - start) * 1000)
            latency[i].append(result['service_ms'])
            picks[i][result['pick']] += 1
            if result['pick'] == 'heal' and 'eat' not in result['offered']:
                heal_without_eat[i] += 1
            results.append(result)
        offers.update(result['offered'])
        if results[0]['pick'] != results[1]['pick']:
            changed += 1
            transitions[results[0]['pick'] + ' -> ' + results[1]['pick']] += 1
        if results[0]['reset_reason'] != result['reset_reason']:
            raise ValueError('service reset paths diverged')
        if result['reset_reason'] or previous is None:
            hidden = torch.zeros(1, 1, model.base.hidden)
            previous = None
        args, previous = encode(obs, previous, goal, hidden)
        logits, value, _, hidden = model(*args)
        offered = result['offered']
        diffs = [abs(float(logits[0, CANDIDATES.index(k)]) - result['scores'][k]) for k in offered]
        diffs.append(abs(float(value[0]) - result['value']))
        if not np.isfinite(diffs).all():
            raise ValueError('non-finite prediction')
        max_error = max(max_error, *diffs)
        agreement += max(offered, key=lambda k: float(logits[0, CANDIDATES.index(k)])) == result['pick']
    if not latency[1] or not np.isfinite(max_error) or max_error > 1e-4:
        raise ValueError(f'PyTorch and ONNX replay failed, max error {max_error}')
    return dict(steps=len(latency[1]), offers=offers, torch_agreement=agreement, max_abs_error=max_error,
                changed_picks=changed, transitions=transitions, threads=2, batch=1, models=[
                    dict(sha256=e.model_sha256, picks=picks[i], resets=e.resets,
                         heal_without_eat_offered=heal_without_eat[i],
                         ort_ms_p50_p95=np.percentile(latency[i], [50, 95]).tolist(),
                         predict_ms_p50_p95=np.percentile(wall[i], [50, 95]).tolist())
                    for i, e in enumerate(engines)])
