//! Hotbar selection and authenticated backpack-to-hotbar swaps.
//!
//! Bedrock servers require an open personal inventory window before accepting
//! `ItemStackRequest` swaps targeting main-inventory slots (`9..36`). Opening
//! personal inventory here and picking the lowest-priority hotbar slot keeps
//! weapons, primary tools, and food accessible even when all nine hotbar slots
//! are occupied.

use super::{Gear, door, health, items, sword};
use player_state::PlayerState;
use std::time::Duration;

/// How long a brain choice waits for one tool to reach the hotbar.
const MOVE_WAIT: Duration = Duration::from_secs(4);
/// After a move that did not finish in time, wait this long before the next.
const MOVE_RETRY: Duration = Duration::from_secs(30);

pub(super) fn tool_tier(id: &str) -> u8 {
    if id.contains("netherite_") {
        6
    } else if id.contains("diamond_") {
        5
    } else if id.contains("iron_") {
        4
    } else if id.contains("stone_") {
        3
    } else if id.contains("golden_") {
        2
    } else {
        1
    }
}

/// Retention priority for hotbar slots so backpack swaps never evict primary
/// weapons, tools, or food when a disposable/block slot is available.
fn hotbar_keep_priority(id: &str) -> u8 {
    if sword(id) {
        6
    } else if id.ends_with("_pickaxe") {
        5
    } else if id.ends_with("_axe") || id.ends_with("_shovel") {
        4
    } else if health::safe_food(id) {
        3
    } else if id == "minecraft:torch" || door(id) || id == "minecraft:crafting_table" {
        2
    } else {
        0
    }
}

/// Chooses an empty hotbar slot first, otherwise the lowest-priority slot
/// (breaking ties toward the rightmost slot so slot 0 keeps the main weapon).
fn swap_target_slot(player: &PlayerState) -> u8 {
    if let Some(empty) = (0..protocol::HOTBAR_SLOT_COUNT)
        .find(|&s| player.inventory.ledger().backing_stack(s).is_none())
    {
        return empty;
    }
    (0..protocol::HOTBAR_SLOT_COUNT)
        .min_by_key(|&s| {
            let prio = player
                .inventory
                .ledger()
                .backing_stack(s)
                .and_then(|stack| {
                    player
                        .inventory
                        .ledger()
                        .negotiated_item_entry(stack.network_id)
                })
                .map_or(0, |entry| hotbar_keep_priority(&entry.identifier));
            (prio, std::cmp::Reverse(s))
        })
        .unwrap_or(protocol::HOTBAR_SLOT_COUNT - 1)
}

pub(super) fn close(player: &mut PlayerState) {
    player.inventory.ledger_mut().request_personal_close();
    if player.inventory.ledger().window_kind().is_some() {
        player.inventory.ledger_mut().request_storage_close();
    }
}

/// Selects `slot` when already in `0..9` (closing any open container window),
/// or opens personal inventory and submits an authenticated `begin_hotbar_swap`
/// when `slot >= 9`. Returns `true` only once the item is in the hotbar, no
/// inventory request or storage window blocks item use, and `slot` is selected.
pub(super) fn equip(player: &mut PlayerState, slot: u8, runtime_id: u64) -> bool {
    let mode = player.facts.player_game_mode();
    if slot < protocol::HOTBAR_SLOT_COUNT {
        close(player);
        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().window_kind().is_some()
        {
            return false;
        }
        let selected = player.inventory.selected_hotbar_slot(mode) == Some(slot);
        player.inventory.queue_local_hotbar_selection(slot, mode);
        selected
    } else {
        if player.inventory.ledger().window_kind().is_some() {
            player.inventory.ledger_mut().request_storage_close();
            return false;
        }
        if player.inventory.ledger().pending_request_count() != 0 {
            return false;
        }
        player
            .inventory
            .ledger_mut()
            .request_personal_open(runtime_id);
        if !player.inventory.ledger().screen_accepts_gestures() {
            return false;
        }
        let target = swap_target_slot(player);
        if let Err(error) = player.inventory_commands().begin_hotbar_swap(
            inventory::inventory_ledger::InventoryTarget::Player(slot),
            target,
        ) {
            tracing::warn!(?error, slot, target, "Equipment hotbar swap unavailable");
        }
        false
    }
}

/// Selects the highest-tier carried tool matching `suffix` if it is already in
/// the hotbar (`0..9`), avoiding unexpected inventory opens mid-action. With no
/// digging tool there, takes an empty slot or a plain item instead, so digging
/// never wears out a sword.
pub(super) fn select_tool(player: &mut PlayerState, suffix: &str) {
    let slot = items(player)
        .filter(|(_, id, _)| id.ends_with(suffix))
        .max_by_key(|(_, id, _)| tool_tier(id))
        .map(|(slot, _, _)| slot)
        .filter(|&s| s < protocol::HOTBAR_SLOT_COUNT)
        .or_else(|| {
            if !matches!(suffix, "_shovel" | "_pickaxe" | "_axe") {
                return None;
            }
            (0..protocol::HOTBAR_SLOT_COUNT).find(|&s| {
                !items(player).any(|(slot, id, _)| {
                    slot == s
                        && ["_sword", "_pickaxe", "_axe", "_shovel", "_hoe"]
                            .iter()
                            .any(|tool| id.ends_with(tool))
                })
            })
        });
    if let Some(slot) = slot {
        let mode = player.facts.player_game_mode();
        player.inventory.queue_local_hotbar_selection(slot, mode);
    }
}

/// The best sword or pickaxe, when it lies outside the hotbar.
pub(super) fn backpack_tool(player: &PlayerState) -> Option<u8> {
    let best = |wanted: fn(&str) -> bool| {
        items(player)
            .filter(|(_, id, _)| wanted(id))
            .max_by_key(|(slot, id, _)| (tool_tier(id), *slot < protocol::HOTBAR_SLOT_COUNT))
            .map(|(slot, _, _)| slot)
    };
    [best(sword), best(|id| id.ends_with("_pickaxe"))]
        .into_iter()
        .flatten()
        .find(|slot| *slot >= protocol::HOTBAR_SLOT_COUNT)
}

/// Progress of a tool move that runs beside a brain choice.
#[derive(Default)]
pub(super) struct HotbarMove {
    since: Option<Duration>,
    retry_at: Option<Duration>,
}

impl Gear {
    /// Brings the best sword and pickaxe into the hotbar while a brain choice
    /// is active, then closes the inventory again. Returns whether the choice
    /// waits for it this tick. In a retreat the player keeps moving meanwhile.
    pub(super) fn ready_hotbar(
        &mut self,
        player: &mut PlayerState,
        runtime_id: u64,
        now: Duration,
        escaping: bool,
    ) -> bool {
        // These use the inventory or a container window themselves.
        let own_window = self.active_decision.as_ref().is_some_and(|active| {
            matches!(
                active.choice.as_str(),
                "craft" | "smelt" | "place_bed" | "sleep_in_bed"
            )
        });
        if own_window
            || self.eating
            || self.waiting_craft.is_some()
            || player.inventory.ledger().window_kind().is_some()
        {
            self.hotbar_move.since = None;
            return false;
        }
        if self.hotbar_move.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        let Some(slot) = backpack_tool(player) else {
            if self.hotbar_move.since.is_none() {
                return false;
            }
            if player.inventory.ledger().pending_request_count() == 0 {
                close(player);
                self.hotbar_move = HotbarMove::default();
            }
            return !escaping;
        };
        let since = *self.hotbar_move.since.get_or_insert(now);
        if now.saturating_sub(since) >= MOVE_WAIT {
            tracing::info!(slot, "Equipment tool did not reach the hotbar in time");
            close(player);
            self.hotbar_move = HotbarMove {
                since: None,
                retry_at: Some(now + MOVE_RETRY),
            };
            return false;
        }
        equip(player, slot, runtime_id);
        !escaping
    }
}
