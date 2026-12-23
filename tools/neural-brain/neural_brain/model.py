"""Compact recurrent neural brain: voxel CNN + encoder + GRU + heads.

The 3D CNN is deliberately small: two strided convolutions over the
one-hot class planes plus guard/solid/threat/player planes produce a short
voxel embedding, fused with the numeric features, goal/task conditioning,
missing-data mask, objective embedding and offered-candidate mask before
the recurrent core.

Hidden state is an explicit model input and output. Callers carry it across
consecutive windows of one episode and reset it only at an episode boundary.
"""
from __future__ import annotations

import torch
from torch import nn

from .conditioning import (DOMAIN_TAGS, MISSING_MASK_FIELDS, PARAM_FIELDS,
                           TASK_FIELDS, GOAL_NO_GOAL)
from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES, VOXEL_CHANNELS


class NeuralBrain(nn.Module):
    """One step: state features + voxel grid + mask -> heads.

    ``forward`` takes ``hidden`` with shape (1, batch, hidden) and returns
    ``hidden`` for the next step, so inference carries recurrent state
    across contiguous sequences. ``forward_sequence`` runs a padded window
    from a caller-supplied initial hidden state; it never resets internally.
    The policy head emits one logit per candidate in ``CANDIDATES``; masked
    (unoffered) candidates must be excluded by the caller/server before argmax.
    """

    def __init__(self, numeric_dim: int = len(NUMERIC_FEATURES), hidden: int = 128,
                 voxel_channels: int = VOXEL_CHANNELS, voxel_embed: int = 24,
                 goal_embed: int = 8):
        super().__init__()
        self.hidden = hidden
        self.voxel_embed = voxel_embed
        self.objective_emb = nn.Embedding(len(OBJECTIVES), 8)
        self.goal_emb = nn.Embedding(len(CANDIDATES) + 1, goal_embed)
        self.domain_emb = nn.Embedding(len(DOMAIN_TAGS), 4)
        self.voxel_cnn = nn.Sequential(
            nn.Conv3d(voxel_channels, 8, kernel_size=3, stride=2, padding=1),
            nn.ReLU(),
            nn.Conv3d(8, 12, kernel_size=3, stride=2, padding=1),
            nn.ReLU(),
        )
        self.voxel_head = nn.Linear(12 * 3 * 5 * 5, voxel_embed)
        self.encoder = nn.Sequential(
            nn.Linear(numeric_dim + 8 + len(CANDIDATES) + voxel_embed + goal_embed + 4
                      + len(TASK_FIELDS) + len(MISSING_MASK_FIELDS), hidden),
            nn.ReLU(),
            nn.Linear(hidden, hidden),
            nn.ReLU(),
        )
        self.gru = nn.GRU(hidden, hidden, batch_first=True)
        self.policy_head = nn.Linear(hidden, len(CANDIDATES))
        self.value_head = nn.Linear(hidden, 1)
        # Outcome heads: died_60s logit, health_loss, food_loss,
        # campaign_steps, useful_items (regression, >=0 via softplus at loss).
        self.outcome_head = nn.Linear(hidden, 5)
        # Bounded parameter head: presence logits plus a few scaled numeric
        # slots for real recorded targets. The client validates every value.
        self.param_head = nn.Linear(hidden, len(PARAM_FIELDS))

    def encode_step(self, numeric, objective, candidate_mask, voxel,
                    goal=None, task=None, missing_mask=None, domain=None):
        """Fuse all inputs for one step (or a whole flattened window).

        ``goal`` is the index of the active goal behaviour (or
        ``len(CANDIDATES)`` for no goal), ``task`` holds observed task state
        and progress, and ``missing_mask`` carries 1 for each unobserved
        field. Every conditioning input defaults to zero when a caller has no
        real values; no field is ever inferred from another episode.
        """
        bsz = numeric.shape[0]
        if goal is None:
            goal = torch.full((bsz,), GOAL_NO_GOAL, dtype=torch.long, device=numeric.device)
        if task is None:
            task = torch.zeros((bsz, len(TASK_FIELDS)), device=numeric.device)
        if missing_mask is None:
            missing_mask = torch.zeros((bsz, len(MISSING_MASK_FIELDS)), device=numeric.device)
        if domain is None:
            domain = torch.zeros(bsz, dtype=torch.long, device=numeric.device)
        emb = self.objective_emb(objective)
        v = self.voxel_cnn(voxel)
        v = self.voxel_head(v.flatten(1))
        return self.encoder(torch.cat([numeric, emb, candidate_mask, v,
                                       self.goal_emb(goal), self.domain_emb(domain),
                                       task, missing_mask], dim=-1))

    def forward_sequence(self, numeric, objective, candidate_mask, voxel,
                         hidden=None, goal=None, task=None, missing_mask=None,
                         domain=None):
        """Run one padded window; the caller owns hidden-state continuity."""
        bsz, steps = numeric.shape[0], numeric.shape[1]
        flat = lambda t: t.reshape(bsz * steps, *t.shape[2:]) if t is not None else None
        x = self.encode_step(
            flat(numeric), flat(objective).reshape(bsz * steps),
            flat(candidate_mask), flat(voxel),
            flat(goal).reshape(bsz * steps) if goal is not None else None,
            flat(task), flat(missing_mask),
            flat(domain).reshape(bsz * steps) if domain is not None else None,
        ).reshape(bsz, steps, -1)
        out, new_hidden = self.gru(x, hidden)
        return {
            "policy_logits": self.policy_head(out),
            "value": self.value_head(out).squeeze(-1),
            "outcomes": self.outcome_head(out),
            "params": self.param_head(out),
            "hidden": new_hidden,
        }

    def forward(self, numeric, objective, candidate_mask, voxel, hidden=None,
                goal=None, task=None, missing_mask=None, domain=None):
        out = self.forward_sequence(numeric.unsqueeze(1), objective.unsqueeze(1),
                                    candidate_mask.unsqueeze(1), voxel.unsqueeze(1),
                                    hidden, goal.unsqueeze(1) if goal is not None else None,
                                    task.unsqueeze(1) if task is not None else None,
                                    missing_mask.unsqueeze(1) if missing_mask is not None else None,
                                    domain.unsqueeze(1) if domain is not None else None)
        return {
            "policy_logits": out["policy_logits"][:, 0],
            "value": out["value"][:, 0],
            "outcomes": out["outcomes"][:, 0],
            "params": out["params"][:, 0],
            "hidden": out["hidden"],
        }
