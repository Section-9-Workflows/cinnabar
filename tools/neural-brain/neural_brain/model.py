"""Compact recurrent neural brain: encoder + GRU + policy/value/outcome heads."""
from __future__ import annotations

import torch
from torch import nn

from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES


class NeuralBrain(nn.Module):
    """One step: state features + offered-candidate mask -> heads.

    The GRU carries memory across an episode; callers reset the hidden
    state at every episode boundary. The policy head emits one logit per
    candidate in ``CANDIDATES``; masked (unoffered) candidates must be
    excluded by the caller/server before argmax.
    """

    def __init__(self, numeric_dim: int = len(NUMERIC_FEATURES), hidden: int = 128):
        super().__init__()
        self.hidden = hidden
        self.objective_emb = nn.Embedding(len(OBJECTIVES), 8)
        self.encoder = nn.Sequential(
            nn.Linear(numeric_dim + 8 + len(CANDIDATES), hidden),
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

    def forward(self, numeric, objective, candidate_mask, hidden=None):
        emb = self.objective_emb(objective)
        x = torch.cat([numeric, emb, candidate_mask], dim=-1)
        x = self.encoder(x.unsqueeze(1))
        out, new_hidden = self.gru(x, hidden)
        step = out[:, 0]
        return {
            "policy_logits": self.policy_head(step),
            "value": self.value_head(step).squeeze(-1),
            "outcomes": self.outcome_head(step),
            "hidden": new_hidden,
        }
