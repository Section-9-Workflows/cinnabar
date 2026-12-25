"""Versioned sequence-dataset schema for the Manders menu-v2 neural brain.

Schema ``2.0.0`` carries the wide behavior menu ids from
``BEHAVIOR-MENU.md`` (menu_version 2). Old capture has only the legacy
candidate ids; its known executions map onto the matching menu ids and the
new menu ids begin from exploration. No older model is compatible.
"""
from __future__ import annotations

SCHEMA_VERSION = "3.0.0"
DATASET_NAME = "manders-menu-v2-voxel-sequences"

# Every id offered by menu_version 2 (19 behaviour choices plus `continue`).
CANDIDATES = [
    "continue", "eat", "forage_food", "hunt_animals", "heal", "rest",
    "sleep_in_bed", "flee", "fight", "hide", "go_home", "gather_wood",
    "mine", "craft", "build_shelter", "place_bed", "collect_drops",
    "explore", "follow_route", "work_on_monument",
]
CANDIDATE_TO_IDX = {c: i for i, c in enumerate(CANDIDATES)}

# Legacy ids map onto their menu-v2 counterpart; anything unknown maps to
# `continue` so no legacy execution is silently dropped.
LEGACY_CANDIDATE_MAP = {
    "continue": "continue", "hide": "hide",
    "return_home": "go_home", "relocate": "explore", "other": "continue",
}

OBJECTIVES = [
    "escape", "rest_at_refuge", "secure_shelter", "equip_weapon", "respawn",
    "build_home", "recover_health", "improve_tools", "defend", "unknown", "other",
]
OBJECTIVE_TO_IDX = {c: i for i, c in enumerate(OBJECTIVES)}

CHAPTERS = ["starter_kit", "sanctuary_anchor", "unknown", "other"]

# Fixed encoder order. Old shards lack the menu-v2 columns; the encoder
# treats absent/null as 0 rather than inventing values.
NUMERIC_FEATURES = [
    "health", "hunger", "pos_x", "pos_y", "pos_z",
    "night", "storm", "shelter_closed",
    "progress_age_seconds", "players_online_count", "other_players_count",
    "inv_total", "inv_types", "inv_useful_types", "has_food", "has_tool", "armed",
    "campaign_done_frac", "campaign_steps_done", "monument_frac",
    "dist_spawn", "dist_home", "health_delta_prev", "moved_prev",
    "last_damage_amount", "hour_sin", "hour_cos",
    "time_of_day_sin", "time_of_day_cos", "dusk_near", "after_dawn",
    "seconds_until_dusk", "threat_count", "in_combat", "nearest_threat_dist",
    "nearby_players_count", "home_distance", "bed_distance", "bed_occupied",
    "res_trees", "res_ore", "res_natural_ground", "res_food_animals",
    "res_berries", "res_dropped_items", "res_crafted_table", "res_bed", "res_water",
    "menu_v2", "active_choice_elapsed", "active_choice_progress",
]

FUTURE_COLUMNS = [
    "look_yaw", "look_pitch", "vel_x", "vel_y", "vel_z",
    "nearby_blocks_json", "nearby_entities_json", "low_level_action",
]

# Voxel grid from VOXEL-CONTRACT.md. X (east), Y (up), Z (south), index
# (y * Z + z) * X + x, centred on the player's feet cell.
VOXEL_DIMS = (17, 9, 17)
VOXEL_CLASS_COUNT = 32
VOXEL_CHANNELS = VOXEL_CLASS_COUNT + 4  # one-hot classes, guard, solid, threats, players
VOXEL_CLASSES_BYTES = VOXEL_DIMS[0] * VOXEL_DIMS[1] * VOXEL_DIMS[2]
VOXEL_BITS_BYTES = (VOXEL_CLASSES_BYTES + 7) // 8
VOXEL_INPUT_BYTES = 64 * 1024
VOXEL_BIT_ORDER = "little"

OUTCOME_HORIZON_SECONDS = 180.0
DEATH_HORIZON_SECONDS = 60.0
EXECUTION_SEQ_TOLERANCE = 5
TELEPORT_JUMP_BLOCKS = 50.0

VALUE_WEIGHTS = {
    "death": -10.0, "campaign_step": 3.0, "monument_block": 5.0,
    "health_lost_per_point": -0.3, "food_lost_per_point": -0.1,
    "useful_item": 0.2, "stuck_per_minute": -1.0, "not_sealed_at_dusk": -2.0,
    "health_gained_per_point": 0.8, "hunger_gained_per_point": 0.35,
    "useful_item_gained": 0.6, "failed_penalty": -0.5,
    "no_progress_penalty": -1.2, "success_bonus": 0.3,
    "local_rules_penalty": -1.5,
}
IGNORED_PLAYERS = frozenset({"Buttetsu9466", "MobileCreepers"})
USEFUL_ITEM_TOKENS = (
    "log", "wood", "plank", "stone", "cobble", "ore", "coal", "iron",
    "gold", "diamond", "apple", "bread", "food", "meat", "carrot",
    "pickaxe", "axe", "shovel", "sword", "hoe", "wool", "bed", "stick",
)

# Campaign, craft, fixture and food tokens used by outcome_value so real
# server-confirmed crafts (furnace, chest, torch, charcoal, shield, armor,
# food) receive positive inventory credit rather than zero.
CAMPAIGN_ITEM_TOKENS = USEFUL_ITEM_TOKENS + (
    "furnace", "chest", "torch", "charcoal", "shield", "helmet",
    "chestplate", "leggings", "boots", "leather", "mutton", "beef",
    "pork", "chicken", "berries", "cooked", "table", "bucket", "shears",
    "flint", "string", "arrow", "bow", "fish", "salmon", "cod",
    "potato", "melon", "stew", "soup",
)

PLACED_FIXTURE_PREFIXES = ("place_",)

RESOURCE_KEYS = (
    "trees", "ore", "natural_ground", "food_animals", "berries",
    "dropped_items", "crafted_table", "bed", "water",
)


def outcome_value(delta: dict | None, status: str | None,
                  reason: str | None = None, choice: str | None = None,
                  params: dict | None = None) -> tuple[float, str]:
    """Return ``(reward, outcome_class)`` for a real terminal outcome record.

    Server-confirmed ``succeeded`` outcomes always return a strictly positive
    value (including placed fixtures and state transitions such as
    ``sleep_in_bed``, ``place_bed``, ``place_furnace``, ``place_chest`` and
    ``flee``). Real failures always stay negative: hard failures receive a
    strong negative target and ``superseded`` interruptions receive a mild
    negative target so failures are never credited as successes.
    """
    delta = delta if isinstance(delta, dict) else {}
    params = params if isinstance(params, dict) else {}
    status_s = str(status or "unknown")
    reason_s = str(reason or "")
    choice_s = str(choice or "")
    health = delta.get("health")
    hunger = delta.get("hunger")
    inv = delta.get("inventory") if isinstance(delta.get("inventory"), dict) else {}
    health_val = float(health) if isinstance(health, (int, float)) else 0.0
    hunger_val = float(hunger) if isinstance(hunger, (int, float)) else 0.0
    gained = sum(
        int(n) for k, n in inv.items()
        if isinstance(n, (int, float)) and n > 0
        and any(t in str(k).lower() for t in CAMPAIGN_ITEM_TOKENS)
    )
    item_param = str(params.get("item") or "")
    placed_fixture = (
        choice_s == "place_bed"
        or any(item_param.startswith(p) for p in PLACED_FIXTURE_PREFIXES)
    )

    if status_s == "succeeded" and choice_s != "continue":
        # Base completion value for routine travel/search skills (go_home,
        # follow_route, explore, rest, hide, collect_drops).
        reward = 1.2
        # Real useful-item gain, capped so bulk logs/cobble cannot outrank
        # survival, eating, healing, sleeping or campaign crafting.
        reward += 0.35 * min(gained, 2)
        # Real server-confirmed campaign/fixture crafting & placement.
        if choice_s == "craft" or placed_fixture:
            reward += 1.05
        # Real server-confirmed night sleep skips a full hostile night.
        elif choice_s == "sleep_in_bed":
            reward += 1.35
        # Real server-confirmed survival escape from hostiles.
        elif choice_s == "flee":
            reward += 1.45
        # Real server-confirmed eating/healing, with health/hunger delta in
        # Minecraft 0..20 points (matching the loss unit scale).
        elif choice_s == "heal":
            reward += 1.15
        elif choice_s == "eat":
            reward += 1.10
        if health_val > 0:
            reward += 0.15 * min(4.0, health_val * 20.0)
        elif health_val < 0:
            reward += 1.5 * health_val
        if hunger_val > 0:
            reward += 0.12 * min(4.0, hunger_val * 20.0)
        elif hunger_val < 0:
            reward += 0.5 * hunger_val
        return max(0.8, min(3.2, reward)), "succeeded"

    if status_s == "failed":
        if "died" in reason_s:
            return -10.0, "hard_failed"
        if reason_s == "superseded":
            return -0.35, "superseded"
        return -1.5, "hard_failed"

    if status_s in ("fallback", "expired"):
        return -1.5, "fallback"

    return -0.5, "hard_failed"


def candidate_idx(name) -> int:
    mapped = LEGACY_CANDIDATE_MAP.get(str(name), str(name))
    return CANDIDATE_TO_IDX.get(mapped, CANDIDATE_TO_IDX["continue"])


def is_menu_candidate(name) -> bool:
    return str(name) in CANDIDATE_TO_IDX


def outcome_reward(delta: dict | None, status: str | None, reason: str | None = None,
                   choice: str | None = None) -> float:
    """Reward from a real outcome record's before/after deltas and status.

    Health and hunger are 0..1 fractions; inventory delta maps item counts
    to useful-item gains. Deaths are attributed by `status`/`reason`.
    `continue` with no measurable delta is penalized so legacy `continue`
    bias does not carry over to menu outcomes.
    """
    w = VALUE_WEIGHTS
    delta = delta if isinstance(delta, dict) else {}
    health = delta.get("health")
    hunger = delta.get("hunger")
    inv = delta.get("inventory") if isinstance(delta.get("inventory"), dict) else {}
    health_val = float(health) if isinstance(health, (int, float)) else 0.0
    hunger_val = float(hunger) if isinstance(hunger, (int, float)) else 0.0
    gained = sum(
        int(n) for k, n in inv.items()
        if isinstance(n, (int, float)) and n > 0
        and any(t in str(k).lower() for t in USEFUL_ITEM_TOKENS)
    )
    reward = (
        (w["health_gained_per_point"] * health_val if health_val > 0
         else w["health_lost_per_point"] * health_val * 20.0)
        + (w["hunger_gained_per_point"] * hunger_val if hunger_val > 0
           else w["food_lost_per_point"] * hunger_val * 20.0)
        + w["useful_item_gained"] * gained
    )
    progressed = gained > 0 or health_val > 0 or hunger_val > 0
    if choice == "continue" and not progressed:
        reward += w["no_progress_penalty"]
    if status == "fallback" and str(reason or "") == "local_rules":
        reward += w["local_rules_penalty"]
    if status == "succeeded":
        reward += w["success_bonus"]
        if not progressed and choice != "continue":
            reward += w["no_progress_penalty"] * 0.5
    elif status == "failed":
        reward += w["failed_penalty"]
        if reason and "died" in str(reason):
            reward += w["death"]
    elif status == "fallback":
        reward += w["failed_penalty"]
    return reward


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
