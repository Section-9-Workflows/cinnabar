//! Crafted outfit & wearable gear management (armor, golden crown, and offhand shield).
//!
//! All equipped armor and offhand items are 100% vanilla server-side equipment visible
//! to every player on a Bedrock Realm regardless of client "Only Allow Trusted Skins"
//! settings. The bot crafts leather armor from hunted cows, a wooden/iron shield as soon
//! as iron is available, a golden crown or iron armor from smelted ore, and auto-equips
//! any stronger piece it crafts or loots.

use super::super::overlay::OutfitSlot;
use super::{Gear, Objective, close, count, equip, items, planks};
use chunk_pipeline::WorldStream;
use inventory::inventory_ledger::{InventoryTarget, PlayerInventorySlot};
use player_state::PlayerState;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

/// Fraction of remaining durability at or below which a worn piece needs replacement.
const NEAR_BREAK_FRACTION: f32 = 0.2;

/// How long background outfit equipping waits before backing off.
const OUTFIT_MOVE_WAIT: Duration = Duration::from_secs(6);
/// Cooldown before retrying an outfit equip that timed out or errored.
const OUTFIT_MOVE_RETRY: Duration = Duration::from_secs(30);
/// Minimum spacing between outfit equip submissions while waiting on confirmation.
const OUTFIT_SUBMIT_INTERVAL: Duration = Duration::from_millis(600);

/// Progress of equipping carried armor or offhand gear beneath the active choice.
#[derive(Default)]
pub(super) struct OutfitMove {
    since: Option<Duration>,
    retry_at: Option<Duration>,
    pending: Option<(InventoryTarget, String)>,
    next_submit: Duration,
}

/// Maps an item identifier to `(armor_slot 0..=3, outfit_tier)` where
/// `0 = helmet, 1 = chestplate, 2 = leggings, 3 = boots`.
pub(super) fn armor_piece(id: &str) -> Option<(u8, u8)> {
    let piece = match id {
        "minecraft:netherite_helmet" => (0, 7),
        "minecraft:diamond_helmet" => (0, 6),
        "minecraft:iron_helmet" => (0, 5),
        "minecraft:golden_helmet" => (0, 4),
        "minecraft:chainmail_helmet" | "minecraft:turtle_helmet" => (0, 3),
        "minecraft:leather_helmet" => (0, 2),
        "minecraft:carved_pumpkin" => (0, 1),

        "minecraft:netherite_chestplate" => (1, 7),
        "minecraft:diamond_chestplate" => (1, 6),
        "minecraft:iron_chestplate" => (1, 5),
        "minecraft:chainmail_chestplate" => (1, 4),
        "minecraft:golden_chestplate" => (1, 3),
        "minecraft:leather_chestplate" => (1, 2),

        "minecraft:netherite_leggings" => (2, 7),
        "minecraft:diamond_leggings" => (2, 6),
        "minecraft:iron_leggings" => (2, 5),
        "minecraft:chainmail_leggings" => (2, 4),
        "minecraft:golden_leggings" => (2, 3),
        "minecraft:leather_leggings" => (2, 2),

        "minecraft:netherite_boots" => (3, 7),
        "minecraft:diamond_boots" => (3, 6),
        "minecraft:iron_boots" => (3, 5),
        "minecraft:chainmail_boots" => (3, 4),
        "minecraft:golden_boots" => (3, 3),
        "minecraft:leather_boots" => (3, 2),

        _ => return None,
    };
    Some(piece)
}

/// Priority tier for offhand combat/outfit equipment (`totem > shield`).
pub(super) fn offhand_tier(id: &str) -> u8 {
    match id {
        "minecraft:totem_of_undying" => 3,
        "minecraft:shield" => 2,
        _ => 0,
    }
}

pub(super) fn is_wearable(id: &str) -> bool {
    armor_piece(id).is_some() || offhand_tier(id) > 0
}

/// Returns `(slot_known, empty, tier)` for an armor or offhand target.
fn worn_state(player: &PlayerState, target: InventoryTarget) -> (bool, bool, u8) {
    let ledger = player.inventory.ledger();
    match ledger.gear_slot_state(target) {
        Some(PlayerInventorySlot::Empty) => (true, true, 0),
        Some(PlayerInventorySlot::Present(stack)) => {
            let tier =
                ledger
                    .negotiated_item_entry(stack.network_id)
                    .map_or(0, |entry| match target {
                        InventoryTarget::Armor(_) => {
                            armor_piece(&entry.identifier).map_or(0, |(_, tier)| tier)
                        }
                        InventoryTarget::Offhand => offhand_tier(&entry.identifier),
                        _ => 0,
                    });
            (true, false, tier)
        }
        _ => (false, false, 0),
    }
}

/// Best tier either worn in `target` or already carried in player inventory for that slot.
fn best_owned_armor_tier(player: &PlayerState, slot: u8) -> u8 {
    let (_, _, worn) = worn_state(player, InventoryTarget::Armor(slot));
    let carried = items(player)
        .filter_map(|(_, id, _)| armor_piece(id))
        .filter(|(s, _)| *s == slot)
        .map(|(_, tier)| tier)
        .max()
        .unwrap_or(0);
    worn.max(carried)
}

fn best_owned_offhand_tier(player: &PlayerState) -> u8 {
    let (_, _, worn) = worn_state(player, InventoryTarget::Offhand);
    let carried = items(player)
        .map(|(_, id, _)| offhand_tier(id))
        .max()
        .unwrap_or(0);
    worn.max(carried)
}

/// True when any armor slot still has no piece (encourages hunting cows for leather + beef).
pub(super) fn needs_leather(player: &PlayerState) -> bool {
    (0..4u8).any(|slot| best_owned_armor_tier(player, slot) < 2)
}

/// Number of armor slots (`0..=4`) currently wearing any recognized armor piece.
pub(super) fn worn_armor_count(player: &PlayerState) -> usize {
    (0..4u8)
        .filter(|&slot| worn_state(player, InventoryTarget::Armor(slot)).2 > 0)
        .count()
}

/// True when a shield or totem is currently worn in the offhand slot.
pub(super) fn worn_offhand(player: &PlayerState) -> bool {
    worn_state(player, InventoryTarget::Offhand).2 > 0
}

/// Leather required for the cheapest missing armor slot (`boots=4, helm=5, legs=7, chest=8`).
pub(super) fn next_leather_needed(player: &PlayerState) -> u32 {
    for (slot, cost) in [(3u8, 4u32), (0, 5), (2, 7), (1, 8)] {
        if best_owned_armor_tier(player, slot) < 2 {
            return cost;
        }
    }
    4
}

/// True when carrying iron for an offhand shield while no shield or totem is owned.
pub(super) fn needs_shield_planks(player: &PlayerState) -> bool {
    best_owned_offhand_tier(player) < 2 && count(player, |id| id == "minecraft:iron_ingot") >= 1
}

/// Returns the highest-priority defensive outfit piece (shield, diamond, then iron)
/// craftable from carried ingots, diamonds and planks for slots not yet wearing or
/// carrying equal-or-better gear.
pub(super) fn next_iron_outfit_craft(player: &PlayerState) -> Option<&'static str> {
    let iron = count(player, |id| id == "minecraft:iron_ingot");
    let diamonds = count(player, |id| id == "minecraft:diamond");
    let boards = count(player, planks);
    let offhand = best_owned_offhand_tier(player);
    let helm = best_owned_armor_tier(player, 0);
    let chest = best_owned_armor_tier(player, 1);
    let legs = best_owned_armor_tier(player, 2);
    let boots = best_owned_armor_tier(player, 3);
    if offhand < 2 && iron >= 1 && boards >= 6 {
        Some("minecraft:shield")
    } else if diamonds >= 8 && chest < 6 {
        Some("minecraft:diamond_chestplate")
    } else if diamonds >= 7 && legs < 6 {
        Some("minecraft:diamond_leggings")
    } else if diamonds >= 5 && helm < 6 {
        Some("minecraft:diamond_helmet")
    } else if diamonds >= 4 && boots < 6 {
        Some("minecraft:diamond_boots")
    } else if iron >= 8 && chest < 5 {
        Some("minecraft:iron_chestplate")
    } else if iron >= 7 && legs < 5 {
        Some("minecraft:iron_leggings")
    } else if iron >= 5 && helm < 5 {
        Some("minecraft:iron_helmet")
    } else if iron >= 4 && boots < 5 {
        Some("minecraft:iron_boots")
    } else {
        None
    }
}

/// Returns the highest-priority leather armor piece craftable from carried leather
/// for an armor slot not yet wearing or carrying leather-or-better gear.
pub(super) fn next_leather_craft(player: &PlayerState) -> Option<&'static str> {
    let leather = count(player, |id| id == "minecraft:leather");
    let helm = best_owned_armor_tier(player, 0);
    let chest = best_owned_armor_tier(player, 1);
    let legs = best_owned_armor_tier(player, 2);
    let boots = best_owned_armor_tier(player, 3);
    if leather >= 8 && chest < 2 {
        Some("minecraft:leather_chestplate")
    } else if leather >= 7 && legs < 2 {
        Some("minecraft:leather_leggings")
    } else if leather >= 5 && helm < 2 {
        Some("minecraft:leather_helmet")
    } else if leather >= 4 && boots < 2 {
        Some("minecraft:leather_boots")
    } else {
        None
    }
}

/// True when `id` would improve the defensive piece worn or carried for its slot.
pub(super) fn needs_defense_piece(player: &PlayerState, id: &str) -> bool {
    if let Some((slot, tier)) = armor_piece(id) {
        return best_owned_armor_tier(player, slot) < tier;
    }
    if offhand_tier(id) > 0 {
        return best_owned_offhand_tier(player) < offhand_tier(id);
    }
    true
}

/// Returns server-confirmed worn armor and offhand items keyed by slot name.
pub(super) fn worn_outfit_map(player: &PlayerState) -> BTreeMap<&'static str, String> {
    let ledger = player.inventory.ledger();
    let specs = [
        ("helmet", InventoryTarget::Armor(0)),
        ("chestplate", InventoryTarget::Armor(1)),
        ("leggings", InventoryTarget::Armor(2)),
        ("boots", InventoryTarget::Armor(3)),
        ("offhand", InventoryTarget::Offhand),
    ];
    let mut out = BTreeMap::new();
    for (name, target) in specs {
        if let Some(PlayerInventorySlot::Present(stack)) =
            ledger.authoritative_gear_slot_state(target)
        {
            let id = ledger
                .negotiated_item_entry(stack.network_id)
                .map(|entry| entry.identifier.to_string())
                .unwrap_or_else(|| format!("network_id:{}", stack.network_id));
            out.insert(name, id);
        }
    }
    out
}

/// Remaining and maximum durability of one server-confirmed worn equipment slot.
fn slot_durability(
    stream: &WorldStream,
    player: &PlayerState,
    target: InventoryTarget,
) -> Option<(u32, u32)> {
    let ledger = player.inventory.ledger();
    let PlayerInventorySlot::Present(stack) = ledger.authoritative_gear_slot_state(target)? else {
        return None;
    };
    let id = ledger
        .negotiated_item_entry(stack.network_id)
        .map(|entry| entry.identifier.as_ref())
        .unwrap_or("");
    let maximum = stream
        .authority()
        .inventory_ui()
        .item_durability(stack.network_id)
        .maximum()
        .or_else(|| assets::item::durability::builtin_item_durability(id).maximum())?;
    let correction = ledger
        .presented_target_overlay(target)
        .and_then(|overlay| overlay.durability_correction)
        .filter(|damage| *damage >= 0)
        .and_then(|damage| u32::try_from(damage).ok());
    let damage = correction.or_else(|| protocol::item_extra_damage(&stack.extra_data))?;
    Some((maximum.saturating_sub(damage), maximum))
}

/// Server-confirmed worn item and durability keyed by defensive slot name.
pub(super) fn worn_armor_durability_map(
    stream: &WorldStream,
    player: &PlayerState,
) -> BTreeMap<&'static str, Value> {
    let specs = [
        ("helmet", InventoryTarget::Armor(0)),
        ("chestplate", InventoryTarget::Armor(1)),
        ("leggings", InventoryTarget::Armor(2)),
        ("boots", InventoryTarget::Armor(3)),
        ("offhand", InventoryTarget::Offhand),
    ];
    let mut out = BTreeMap::new();
    for (name, target) in specs {
        let Some((remaining, maximum)) = slot_durability(stream, player, target) else {
            continue;
        };
        let fraction = remaining as f32 / maximum as f32;
        out.insert(
            name,
            json!({
                "durability": remaining,
                "max_durability": maximum,
                "fraction": fraction,
            }),
        );
    }
    out
}

/// True when the worn piece in `target` is close to breaking.
fn worn_near_break(stream: &WorldStream, player: &PlayerState, target: InventoryTarget) -> bool {
    slot_durability(stream, player, target).is_some_and(|(remaining, maximum)| {
        maximum > 0 && remaining as f32 / maximum as f32 <= NEAR_BREAK_FRACTION
    })
}

fn carried_durability(
    stream: &WorldStream,
    player: &PlayerState,
    inv_slot: u8,
) -> Option<u32> {
    let stack = player.inventory.ledger().backing_stack(inv_slot)?;
    let maximum = stream
        .authority()
        .inventory_ui()
        .item_durability(stack.network_id)
        .maximum()?;
    let damage = protocol::item_extra_damage(&stack.extra_data).unwrap_or(0);
    Some(maximum.saturating_sub(damage))
}

/// Best carried wearable upgrade, or a fresher same-tier replacement for a worn near-break piece.
pub(super) fn best_unequipped_upgrade(
    stream: &WorldStream,
    player: &PlayerState,
) -> Option<(InventoryTarget, bool, u8, String)> {
    for armor_slot in 0..4u8 {
        let target = InventoryTarget::Armor(armor_slot);
        let (known, empty, worn) = worn_state(player, target);
        if !known {
            continue;
        }
        let replacement = worn_near_break(stream, player, target)
            .then(|| slot_durability(stream, player, target).map(|(remaining, _)| remaining))
            .flatten();
        let best = items(player)
            .filter_map(|(inv_slot, id, _)| {
                let (s, tier) = armor_piece(id)?;
                if s != armor_slot || tier < worn {
                    return None;
                }
                if tier > worn {
                    return Some((inv_slot, tier, id));
                }
                (replacement.is_some()
                    && carried_durability(stream, player, inv_slot)
                        .is_some_and(|carried| Some(carried) > replacement))
                    .then_some((inv_slot, tier, id))
            })
            .max_by_key(|&(_, tier, _)| tier);
        if let Some((inv_slot, _, id)) = best {
            return Some((target, empty, inv_slot, id.to_owned()));
        }
    }
    let target = InventoryTarget::Offhand;
    let (known, empty, worn) = worn_state(player, target);
    if known {
        let replacement = worn_near_break(stream, player, target)
            .then(|| slot_durability(stream, player, target).map(|(remaining, _)| remaining))
            .flatten();
        let best = items(player)
            .filter_map(|(inv_slot, id, _)| {
                let tier = offhand_tier(id);
                if tier < worn {
                    return None;
                }
                if tier > worn {
                    return Some((inv_slot, tier, id));
                }
                (replacement.is_some()
                    && carried_durability(stream, player, inv_slot)
                        .is_some_and(|carried| Some(carried) > replacement))
                    .then_some((inv_slot, tier, id))
            })
            .max_by_key(|&(_, tier, _)| tier);
        if let Some((inv_slot, _, id)) = best {
            return Some((target, empty, inv_slot, id.to_owned()));
        }
    }
    None
}

/// True when inventory already carries a wearable upgrade stronger than what is currently worn.
pub(super) fn has_unequipped_upgrade(player: &PlayerState) -> bool {
    for armor_slot in 0..4u8 {
        let (known, _, worn) = worn_state(player, InventoryTarget::Armor(armor_slot));
        if known
            && items(player)
                .filter_map(|(_, id, _)| armor_piece(id))
                .any(|(s, tier)| s == armor_slot && tier > worn)
        {
            return true;
        }
    }
    let (known, _, worn) = worn_state(player, InventoryTarget::Offhand);
    known && items(player).any(|(_, id, _)| offhand_tier(id) > worn)
}

fn outfit_color(id: &str) -> [u8; 4] {
    if id.contains("netherite") {
        [134, 108, 152, 255]
    } else if id.contains("diamond") {
        [84, 232, 224, 255]
    } else if id.contains("iron") {
        [214, 220, 228, 255]
    } else if id.contains("golden") || id == "minecraft:totem_of_undying" {
        [255, 211, 76, 255]
    } else if id.contains("chainmail") {
        [156, 166, 178, 255]
    } else if id.contains("turtle") {
        [94, 198, 120, 255]
    } else if id.contains("leather") {
        [184, 118, 68, 255]
    } else if id == "minecraft:carved_pumpkin" {
        [234, 134, 44, 255]
    } else if id == "minecraft:shield" {
        [198, 154, 92, 255]
    } else {
        [69, 77, 89, 255]
    }
}

/// Builds the 5 compact HUD badges (`H C L B S`) from authoritative worn gear slots.
pub(super) fn hud_badges(player: &PlayerState) -> [OutfitSlot; 5] {
    let ledger = player.inventory.ledger();
    let specs = [
        ('H', InventoryTarget::Armor(0)),
        ('C', InventoryTarget::Armor(1)),
        ('L', InventoryTarget::Armor(2)),
        ('B', InventoryTarget::Armor(3)),
        ('S', InventoryTarget::Offhand),
    ];
    let mut badges = [OutfitSlot::default(); 5];
    for (i, (label, target)) in specs.into_iter().enumerate() {
        let mut badge = OutfitSlot {
            label,
            color: [69, 77, 89, 255],
            worn: false,
        };
        if let Some(PlayerInventorySlot::Present(stack)) = ledger.gear_slot_state(target)
            && let Some(entry) = ledger.negotiated_item_entry(stack.network_id)
        {
            let id = entry.identifier.as_ref();
            let recognized = match target {
                InventoryTarget::Armor(_) => armor_piece(id).is_some(),
                InventoryTarget::Offhand => offhand_tier(id) > 0,
                _ => false,
            };
            if recognized {
                badge.worn = true;
                badge.color = outfit_color(id);
            }
        }
        badges[i] = badge;
    }
    badges
}

impl Gear {
    /// Equips any carried armor or offhand upgrade as inventory mechanics
    /// beneath the active choice, closing personal inventory once confirmed.
    /// Returns whether the tick waits for the equip transfer to finish.
    pub(super) fn ready_outfit(
        &mut self,
        stream: &WorldStream,
        player: &mut PlayerState,
        runtime_id: u64,
        now: Duration,
        escaping: bool,
    ) -> bool {
        let busy_choice = self.active_decision.as_ref().is_some_and(|active| {
            matches!(active.choice.as_str(), "craft" | "smelt" | "fight" | "flee")
        });
        if busy_choice
            || escaping
            || self.eating
            || self.waiting_craft.is_some()
            || player.inventory.ledger().window_kind().is_some()
        {
            if self.outfit_move.since.is_some()
                && !busy_choice
                && !self.eating
                && self.waiting_craft.is_none()
                && player.inventory.ledger().window_kind().is_none()
            {
                close(player);
            }
            self.outfit_move.since = None;
            self.outfit_move.pending = None;
            return false;
        }
        if self.outfit_move.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        let confirmed = player.inventory.ledger().pending_request_count() == 0
            && self
                .outfit_move
                .pending
                .as_ref()
                .is_some_and(|(pending_target, pending_id)| {
                    matches!(
                        player
                            .inventory
                            .ledger()
                            .authoritative_gear_slot_state(*pending_target),
                        Some(PlayerInventorySlot::Present(stack))
                            if player
                                .inventory
                                .ledger()
                                .negotiated_item_entry(stack.network_id)
                                .is_some_and(|entry| entry.identifier.as_ref() == pending_id.as_str())
                    )
                });
        if confirmed
            && let Some((pending_target, pending_id)) = self.outfit_move.pending.take()
        {
            tracing::info!(
                item = %pending_id,
                target = ?pending_target,
                "Confirmed equipped outfit piece"
            );
            self.events.push(serde_json::json!({
                "kind": "outfit_equipped",
                "item": pending_id,
                "target": format!("{pending_target:?}"),
            }));
        }
        let Some((target, empty, inv_slot, id)) = best_unequipped_upgrade(stream, player) else {
            if self.outfit_move.since.is_none() {
                return false;
            }
            if player.inventory.ledger().pending_request_count() == 0 {
                close(player);
                self.outfit_move = OutfitMove::default();
            }
            return true;
        };
        let since = *self.outfit_move.since.get_or_insert(now);
        if now.saturating_sub(since) >= OUTFIT_MOVE_WAIT {
            tracing::warn!(item = %id, ?target, "Outfit piece did not equip in time");
            close(player);
            self.outfit_move = OutfitMove {
                since: None,
                retry_at: Some(now + OUTFIT_MOVE_RETRY),
                pending: None,
                next_submit: Duration::ZERO,
            };
            return false;
        }
        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().resync_required()
        {
            self.note(&format!(
                "Waiting to equip {}",
                id.trim_start_matches("minecraft:")
            ));
            return true;
        }
        if !empty && inv_slot >= protocol::HOTBAR_SLOT_COUNT {
            equip(player, inv_slot, runtime_id);
            self.note(&format!(
                "Preparing {} for outfit upgrade",
                id.trim_start_matches("minecraft:")
            ));
            return true;
        }
        player
            .inventory
            .ledger_mut()
            .request_personal_open(runtime_id);
        if !player.inventory.ledger().screen_accepts_gestures() {
            self.note("Opening inventory to equip outfit");
            return true;
        }
        if now < self.outfit_move.next_submit {
            self.note(&format!(
                "Equipping {}",
                id.trim_start_matches("minecraft:")
            ));
            return true;
        }
        let result = if empty {
            player.inventory_commands().begin_transfer_count(
                InventoryTarget::Player(inv_slot),
                target,
                1,
            )
        } else {
            player
                .inventory_commands()
                .begin_hotbar_swap(target, inv_slot)
        };
        match result {
            Ok(request) => {
                tracing::info!(request, item = %id, ?target, "Equipping outfit piece");
                self.events.push(serde_json::json!({
                    "kind": "outfit_equip_requested",
                    "request": request,
                    "item": id,
                    "target": format!("{target:?}"),
                }));
                self.outfit_move.pending = Some((target, id.clone()));
                self.outfit_move.next_submit = now + OUTFIT_SUBMIT_INTERVAL;
                self.note(&format!(
                    "Equipping {}",
                    id.trim_start_matches("minecraft:")
                ));
                true
            }
            Err(error) => {
                tracing::warn!(?error, item = %id, ?target, "Outfit equip unavailable");
                close(player);
                self.outfit_move = OutfitMove {
                    since: None,
                    retry_at: Some(now + OUTFIT_MOVE_RETRY),
                    pending: None,
                    next_submit: Duration::ZERO,
                };
                false
            }
        }
    }

    /// Automatically equips any carried armor piece or offhand shield/totem stronger
    /// than what is currently worn, opening personal inventory so Bedrock Realms accepts
    /// the transfer or swap.
    pub(super) fn equip_outfit(
        &mut self,
        stream: &WorldStream,
        player: &mut PlayerState,
        now: Duration,
    ) -> bool {
        if now < self.next_action
            || player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().window_kind().is_some()
        {
            return false;
        }
        let Some((target, empty, inv_slot, id)) = best_unequipped_upgrade(stream, player) else {
            return false;
        };
        let runtime_id = stream.local_player_runtime_id();
        // Swapping onto an occupied equipment slot uses a hotbar swap, so bring backpack
        // items into the hotbar first.
        if !empty && inv_slot >= protocol::HOTBAR_SLOT_COUNT {
            equip(player, inv_slot, runtime_id);
            self.note(&format!(
                "Preparing {} for outfit upgrade",
                id.trim_start_matches("minecraft:")
            ));
            return true;
        }
        player
            .inventory
            .ledger_mut()
            .request_personal_open(runtime_id);
        if !player.inventory.ledger().screen_accepts_gestures() {
            self.note("Opening wardrobe to equip outfit");
            return true;
        }
        let result = if empty {
            player.inventory_commands().begin_transfer_count(
                InventoryTarget::Player(inv_slot),
                target,
                1,
            )
        } else {
            player
                .inventory_commands()
                .begin_hotbar_swap(target, inv_slot)
        };
        match result {
            Ok(_) => {
                tracing::info!(item = %id, ?target, "Equipping crafted outfit piece");
                self.note(&format!(
                    "Equipping {}",
                    id.trim_start_matches("minecraft:")
                ));
            }
            Err(error) => {
                tracing::warn!(?error, item = %id, ?target, "Outfit equip unavailable");
                self.next_action = now + Duration::from_secs(3);
            }
        }
        true
    }

    /// Returns the highest-impact wearable outfit piece that can be crafted immediately
    /// from carried materials (shield, diamond/iron armor, golden crown, or leather gear).
    pub(super) fn next_outfit_craft(&self, player: &PlayerState) -> Option<&'static str> {
        let helm = best_owned_armor_tier(player, 0);
        let chest = best_owned_armor_tier(player, 1);
        let legs = best_owned_armor_tier(player, 2);
        let boots = best_owned_armor_tier(player, 3);
        let offhand = best_owned_offhand_tier(player);

        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let gold = count(player, |id| id == "minecraft:gold_ingot");
        let diamonds = count(player, |id| id == "minecraft:diamond");
        let leather = count(player, |id| id == "minecraft:leather");
        let boards = count(player, planks);

        // Offhand shield is iconic, super cheap (1 iron + 6 planks), and blocks skeleton arrows.
        if offhand < 2 && iron >= 1 && boards >= 6 {
            return Some("minecraft:shield");
        }
        // Diamond pieces if mined.
        if diamonds >= 8 && chest < 6 {
            return Some("minecraft:diamond_chestplate");
        }
        if diamonds >= 7 && legs < 6 {
            return Some("minecraft:diamond_leggings");
        }
        if diamonds >= 5 && helm < 6 {
            return Some("minecraft:diamond_helmet");
        }
        if diamonds >= 4 && boots < 6 {
            return Some("minecraft:diamond_boots");
        }
        // Shining golden crown (helmet) from smelted gold ore.
        if gold >= 5 && helm < 4 {
            return Some("minecraft:golden_helmet");
        }
        // Iron armor set from smelted iron ore.
        if iron >= 8 && chest < 5 {
            return Some("minecraft:iron_chestplate");
        }
        if iron >= 7 && legs < 5 {
            return Some("minecraft:iron_leggings");
        }
        if iron >= 5 && helm < 5 {
            return Some("minecraft:iron_helmet");
        }
        if iron >= 4 && boots < 5 {
            return Some("minecraft:iron_boots");
        }
        // Extra golden pieces if gold is abundant.
        if gold >= 8 && chest < 3 {
            return Some("minecraft:golden_chestplate");
        }
        if gold >= 7 && legs < 3 {
            return Some("minecraft:golden_leggings");
        }
        if gold >= 4 && boots < 3 {
            return Some("minecraft:golden_boots");
        }
        // Forest Warden leather outfit crafted from hunted cows!
        if leather >= 8 && chest < 2 {
            return Some("minecraft:leather_chestplate");
        }
        if leather >= 7 && legs < 2 {
            return Some("minecraft:leather_leggings");
        }
        if leather >= 5 && helm < 2 {
            return Some("minecraft:leather_helmet");
        }
        if leather >= 4 && boots < 2 {
            return Some("minecraft:leather_boots");
        }
        None
    }

    pub(super) fn outfit_objective(&mut self) {
        self.pursue(
            Objective::ImproveTools,
            "Craft and wear a visible survival outfit (armor and shield)",
        );
    }

    pub fn outfit_badges(&self, player: &PlayerState) -> [OutfitSlot; 5] {
        hud_badges(player)
    }

    pub fn worn_outfit(&self, player: &PlayerState) -> BTreeMap<&'static str, String> {
        worn_outfit_map(player)
    }

    pub fn worn_armor_durability(
        &self,
        stream: &WorldStream,
        player: &PlayerState,
    ) -> BTreeMap<&'static str, Value> {
        worn_armor_durability_map(stream, player)
    }
}
