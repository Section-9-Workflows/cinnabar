//! Crafted outfit & wearable gear management (armor, golden crown, and offhand shield).
//!
//! All equipped armor and offhand items are 100% vanilla server-side equipment visible
//! to every player on a Bedrock Realm regardless of client "Only Allow Trusted Skins"
//! settings. The bot crafts leather armor from hunted cows, a wooden/iron shield as soon
//! as iron is available, a golden crown or iron armor from smelted ore, and auto-equips
//! any stronger piece it crafts or loots.

use super::super::overlay::OutfitSlot;
use super::{Gear, Objective, count, equip, items, planks};
use chunk_pipeline::WorldStream;
use inventory::inventory_ledger::{InventoryTarget, PlayerInventorySlot};
use player_state::PlayerState;
use std::time::Duration;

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
        // Check armor slots 0..=3 first, then offhand shield/totem.
        let mut upgrade: Option<(InventoryTarget, bool, u8, String)> = None;
        for armor_slot in 0..4u8 {
            let target = InventoryTarget::Armor(armor_slot);
            let (known, empty, worn) = worn_state(player, target);
            if !known {
                continue;
            }
            let best = items(player)
                .filter_map(|(inv_slot, id, _)| {
                    let (s, tier) = armor_piece(id)?;
                    (s == armor_slot && tier > worn).then_some((inv_slot, tier, id))
                })
                .max_by_key(|&(_, tier, _)| tier);
            if let Some((inv_slot, _, id)) = best {
                upgrade = Some((target, empty, inv_slot, id.to_owned()));
                break;
            }
        }
        if upgrade.is_none() {
            let target = InventoryTarget::Offhand;
            let (known, empty, worn) = worn_state(player, target);
            if known {
                let best = items(player)
                    .filter_map(|(inv_slot, id, _)| {
                        let tier = offhand_tier(id);
                        (tier > worn).then_some((inv_slot, tier, id))
                    })
                    .max_by_key(|&(_, tier, _)| tier);
                if let Some((inv_slot, _, id)) = best {
                    upgrade = Some((target, empty, inv_slot, id.to_owned()));
                }
            }
        }
        let Some((target, empty, inv_slot, id)) = upgrade else {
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
}
