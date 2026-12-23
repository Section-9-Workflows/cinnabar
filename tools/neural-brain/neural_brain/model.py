"""Compact recurrent neural brain: voxel CNN + encoder + GRU + heads.

The 3D CNN is deliberately small: two strided convolutions over the
one-hot class planes plus guard/solid/threat/player planes produce a short
voxel embedding, fused with the numeric features, objective embedding and
offered-candidate mask before the recurrent core.
"""
from __future__ import annotations

import torch
from torch import nn

from .schema import CANDIDATES, NUMERIC_FEATURES, OBJECTIVES, VOXEL_CHANNELS


class NeuralBrain(nn.Module):
    """One step: state features + voxel grid + candidate mask -> heads.

    The GRU carries memory across an episode; callers reset the hidden
    state at every episode boundary. The policy head emits one logit per
    candidate in ``CANDIDATES``; masked (unoffered) candidates must be
    excluded by the caller/server before argmax.
    """

    def __init__(self, numeric_dim: int = len(NUMERIC_FEATURES), hidden: int = 128,
                 voxel_channels: int = VOXEL_CHANNELS, voxel_embed: int = 24):
        super().__init__()
        self.hidden = hidden
        self.voxel_embed = voxel_embed
        self.objective_emb = nn.Embedding(len(OBJECTIVES), 8)
        self.voxel_cnn = nn.Sequential(
            nn.Conv3d(voxel_channels, 8, kernel_size=3, stride=2, padding=1),
            nn.ReLU(),
            nn.Conv3d(8, 12, kernel_size=3, stride=2, padding=1),
            nn.ReLU(),
        )
        self.voxel_head = nn.Linear(12 * 3 * 5 * 5, voxel_embed)
        self.encoder = nn.Sequential(
            nn.Linear(numeric_dim + 8 + len(CANDIDATES) + voxel_embed, hidden),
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

    def encode_step(self, numeric, objective, candidate_mask, voxel):
        """Fuse all inputs for one step (or a whole flattened chunk)."""
        emb = self.objective_emb(objective)
        v = self.voxel_cnn(voxel)
        v = self.voxel_head(v.flatten(1))
        return self.encoder(torch.cat([numeric, emb, candidate_mask, v], dim=-1))

    def forward(self, numeric, objective, candidate_mask, voxel, hidden=None):
        x = self.encode_step(numeric, objective, candidate_mask, voxel)
        out, new_hidden = self.gru(x.unsqueeze(1), hidden)
        step = out[:, 0]
        return {
            "policy_logits": self.policy_head(step),
            "value": self.value_head(step).squeeze(-1),
            "outcomes": self.outcome_head(step),
            "hidden": new_hidden,
        }
