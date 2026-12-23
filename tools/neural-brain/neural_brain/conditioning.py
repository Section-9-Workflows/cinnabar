"""Learner-owned constants for goal, task and missing-data conditioning.

Contract v3 (section 2.3, 2.5) names these fields. The contract owner owns
``schema.py``; the learner keeps its field order here so the two sides can
change independently. Field order is fixed: changing it changes the model
input layout and requires a new trained model.
"""
from __future__ import annotations

from .schema import CANDIDATES, VOXEL_CHANNELS

GOAL_NO_GOAL = len(CANDIDATES)

# Observed task state and progress (contract v3 section 2.3). Values come
# only from real ``task`` fields; absent fields stay 0 with mask bits set.
TASK_FIELDS = (
    "task_running", "task_completed", "task_blocked",
    "elapsed_log", "horizontal_distance", "items_gained",
    "placed_blocks", "server_acknowledged", "progress_reported",
)

# Missing-data mask bits (contract v3 section 2.5), in a fixed order.
MISSING_MASK_FIELDS = (
    "voxel", "item_counts", "recipe_prerequisites", "goal", "task",
    "episode_id", "last_damage", "threats", "hunger", "health",
    "executed_action", "confirmed_outcome", "demo_fields",
)

GOAL_FIELDS = ("goal_behaviour",)

# Domain tags separate the irix teacher world from the headless world.
DOMAIN_TAGS = ("irix-world-distinct-from-headless", "headless")
DOMAIN_IRIX = 0
DOMAIN_HEADLESS = 1

# Bounded parameter head slots (contract v3 section 3). The client owns
# parameter validation; the model emits a candidate parameter vector only
# where real recorded params exist to supervise it.
PARAM_FIELDS = (
    "item_present", "recipe_present", "block_present", "position_present",
    "entity_present", "site_present", "direction_present",
    "item_count_log", "block_dx", "block_dy", "block_dz",
    "pos_dx", "pos_dy", "pos_dz",
)
PARAM_CONT_START = 7
PARAM_CONT_SCALE = 10.0
