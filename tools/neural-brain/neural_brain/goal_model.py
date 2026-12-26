"""Train a goal-conditioned policy head on the frozen voxel policy."""
from collections import Counter

import torch
from torch import nn
from torch.nn import functional as F

from .model import NeuralBrain
from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES


class GoalPolicy(nn.Module):
    """Keep the original recurrent state and learn how goals change action scores."""

    def __init__(self, checkpoint, planner):
        super().__init__()
        self.base = NeuralBrain()
        self.base.load_state_dict(torch.load(checkpoint, map_location="cpu", weights_only=True)["state_dict"])
        self.base.requires_grad_(False)
        self.max_chain = planner.max_chain
        self.goal = nn.Embedding(len(planner.goals), 16)
        self.step = nn.Embedding(len(planner.steps), 16)
        self.objective = nn.Embedding(len(OBJECTIVES), 4)
        embeddings = (self.goal, self.step, self.objective)
        width = len(NUMERIC_FEATURES) + len(CANDIDATES) + 1 + sum(e.embedding_dim for e in embeddings)
        self.head = nn.Sequential(
            nn.Linear(width, 64),
            nn.SiLU(), nn.Linear(64, 32), nn.SiLU(), nn.Linear(32, len(CANDIDATES)),
        )
        # An unseen goal or step starts without a learned preference.
        for embedding in embeddings:
            nn.init.zeros_(embedding.weight)
        nn.init.zeros_(self.head[-1].weight)
        nn.init.zeros_(self.head[-1].bias)

    def adjustment(self, numeric, objective, mask, goal, step, depth):
        """Predict the signed outcome of each action in this state."""
        features = torch.cat((numeric.tanh(), self.objective(objective), mask,
                              self.goal(goal), self.step(step), depth / self.max_chain), dim=-1)
        return self.head(features)

    def forward(self, numeric, objective, candidate_mask, hidden, voxel,
                goal_id, next_step_id, goal_chain_len):
        result = self.base(numeric, objective, candidate_mask, voxel, hidden)
        adjustment = self.adjustment(numeric, objective, candidate_mask, goal_id,
                                     next_step_id, goal_chain_len)
        return (result["policy_logits"] + adjustment, result["value"],
                result["outcomes"], result["hidden"])


def tensors(rows):
    """Batch the recorded choices and their separate outcome targets."""
    numeric, obj, mask, goals, actions, targets, weights = zip(*rows)
    goal, step, depth = zip(*goals)
    return (torch.tensor(numeric), torch.tensor(obj), torch.tensor(mask),
            torch.tensor(goal), torch.tensor(step), torch.tensor(depth, dtype=torch.float32)[:, None],
            torch.tensor(actions), torch.tensor(targets, dtype=torch.float32), torch.tensor(weights))


def fit(model, rows, epochs):
    """Balance frequent actions without giving continuation rows a policy loss."""
    *features, actions, targets, weights = tensors(rows)
    counts = Counter(zip(actions.tolist(), targets.tolist()))
    weights *= torch.tensor([counts[a, t] ** -0.5 for a, t in zip(actions.tolist(), targets.tolist())])
    weights /= weights.mean()
    optimizer = torch.optim.AdamW([p for p in model.parameters() if p.requires_grad], lr=0.003)
    losses = []
    for _ in range(epochs):
        total = 0.0
        for ids in torch.randperm(len(rows)).split(256):
            scores = model.adjustment(*(x[ids] for x in features))
            observed = scores.gather(1, actions[ids, None]).squeeze(1)
            errors = F.smooth_l1_loss(observed, targets[ids], reduction="none")
            loss = (errors * weights[ids]).mean() + 0.05 * scores.square().mean()
            optimizer.zero_grad()
            loss.backward()
            optimizer.step()
            total += loss.item() * len(ids)
        losses.append(total / len(rows))
    return losses


@torch.no_grad()
def evaluate(model, rows):
    """Compare signed predictions with recorded execution results on unseen lives."""
    *features, actions, targets, _ = tensors(rows)
    scores = model.adjustment(*features).gather(1, actions[:, None]).squeeze(1)
    result = {}
    for i, action in enumerate(CANDIDATES):
        subset = actions == i
        if not subset.any():
            continue
        y, score = targets[subset], scores[subset]
        result[action] = dict(positives=int((y > 0).sum()), negatives=int((y < 0).sum()),
                              mse=float((score - y).square().mean()),
                              mean_positive=float(score[y > 0].mean()) if (y > 0).any() else None,
                              mean_negative=float(score[y < 0].mean()) if (y < 0).any() else None)
    return dict(by_action=result, positive_mse=float((scores[targets > 0] - 1).square().mean()),
                negative_mse=float((scores[targets < 0] + 1).square().mean()), mse=float((scores - targets).square().mean()),
                zero_adjustment_mse=float(targets.square().mean()))
