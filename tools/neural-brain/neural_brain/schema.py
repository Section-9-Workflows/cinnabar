"""Versioned sequence-dataset schema for the Manders neural brain.

Schema ``1.0.0`` covers the capture available today. Richer capture
(look direction, velocity, nearby blocks/entities, low-level actions at a
higher rate) slots in as nullable columns without breaking ``1.x`` readers:
readers must ignore unknown columns and treat missing rich columns as null.
A breaking change (renamed/re-typed column) bumps the major version.
"""
from __future__ import annotations

SCHEMA_VERSION = "1.0.0"
DATASET_NAME = "manders-fly-brain-sequences"

# Candidate vocabulary observed in the archive. ``other`` absorbs any future
# candidate id so old encoders never crash on new server content.
CANDIDATES = ["continue", "hide", "return_home", "relocate", "other"]
CANDIDATE_TO_IDX = {c: i for i, c in enumerate(CANDIDATES)}

OBJECTIVES = [
    "escape", "rest_at_refuge", "secure_shelter", "equip_weapon", "respawn",
    "build_home", "recover_health", "improve_tools", "defend", "unknown", "other",
]
OBJECTIVE_TO_IDX = {c: i for i, c in enumerate(OBJECTIVES)}

CHAPTERS = [
    "starter_kit", "sanctuary_anchor", "unknown", "other",
]
# Chapters are open-ended in the archive; unknown chapters map to "other"
# at encode time and the raw string is kept in ``campaign_chapter``.

# Numeric state features available today, in fixed encoder order.
NUMERIC_FEATURES = [
    "health", "hunger", "pos_x", "pos_y", "pos_z",
    "night", "storm", "shelter_closed",
    "progress_age_seconds", "players_online_count", "other_players_count",
    "inv_total", "inv_types", "inv_useful_types", "has_food", "has_tool", "armed",
    "campaign_done_frac", "campaign_steps_done", "monument_frac",
    "dist_spawn", "dist_home", "health_delta_prev", "moved_prev",
    "last_damage_amount",  # null in schema 1.0 capture; filled by richer capture
    "hour_sin", "hour_cos",
]

# Nullable columns reserved for the richer capture. Present (null) in 1.0.0
# shards so 1.1+ writers only have to fill them.
FUTURE_COLUMNS = [
    "look_yaw", "look_pitch", "vel_x", "vel_y", "vel_z",
    "nearby_blocks_json", "nearby_entities_json", "low_level_action",
]

OUTCOME_HORIZON_SECONDS = 180.0
DEATH_HORIZON_SECONDS = 60.0
# A decision was acted on by the game when the answering observation's
# ``answered_observation_seq`` is within this many steps of the decision seq.
EXECUTION_SEQ_TOLERANCE = 5
TELEPORT_JUMP_BLOCKS = 50.0

# Frozen outcome weights, identical to the served table model (exec15) so
# neural and table values are directly comparable.
VALUE_WEIGHTS = {
    "death": -10.0, "campaign_step": 3.0, "monument_block": 5.0,
    "health_lost_per_point": -0.3, "food_lost_per_point": -0.1,
    "useful_item": 0.2, "stuck_per_minute": -1.0, "not_sealed_at_dusk": -2.0,
}
IGNORED_PLAYERS = frozenset({"Buttetsu9466", "MobileCreepers"})
USEFUL_ITEM_TOKENS = (
    "log", "wood", "plank", "stone", "cobble", "ore", "coal", "iron",
    "gold", "diamond", "apple", "bread", "food", "meat", "carrot",
    "pickaxe", "axe", "shovel", "sword", "hoe",
)


def candidate_idx(name) -> int:
    return CANDIDATE_TO_IDX.get(str(name), CANDIDATE_TO_IDX["other"])


def combined_value(outcomes: dict, died_180: int) -> float:
    w = VALUE_WEIGHTS
    return (
        w["death"] * died_180
        + w["campaign_step"] * outcomes.get("campaign_steps", 0)
        + w["monument_block"] * outcomes.get("monument_blocks", 0)
        + w["health_lost_per_point"] * outcomes.get("health_loss", 0.0)
        + w["food_lost_per_point"] * outcomes.get("food_loss", 0.0)
        + w["useful_item"] * outcomes.get("useful_items", 0)
        + w["stuck_per_minute"] * outcomes.get("stuck_minutes", 0.0)
        + w["not_sealed_at_dusk"] * outcomes.get("not_sealed_at_dusk", 0)
    )
