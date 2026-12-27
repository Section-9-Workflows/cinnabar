//! Owned-furnace discovery and smelting for raw iron, charcoal, and raw meat.
//!
//! Uses only furnaces recorded in `self.camp.owned`, never touching the
//! adopted house's existing furnaces or other players' containers.
use super::super::drive::{STEP_RADIUS, one_step_away};
use super::super::{Gear, close, count, items, planks, terrain};
use super::table::{can_interact_block, cell_center, horizontal_dist, stand_near_table};
use super::{
    CraftState, LOCAL_TABLE_MAX_DIST, LOCAL_TABLE_MAX_DY, MAX_TABLE_OPEN_ATTEMPTS,
    POSITION_STALL_TIMEOUT, ROUTE_BLOCKED_TIMEOUT, TABLE_AIM_TIMEOUT, WINDOW_OPEN_TIMEOUT,
    is_log,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use inventory::inventory_ledger::InventoryTarget;
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

pub(super) const FURNACE_ITEM: &str = "minecraft:furnace";
pub(super) const PLACE_FURNACE_ITEM: &str = "place_furnace";
pub(in super::super) const FURNACE_COBBLE: u32 = 8;
pub(super) const CHARCOAL_ITEM: &str = "minecraft:charcoal";

const SMELT_WAIT_TIMEOUT: Duration = Duration::from_secs(25);
const FUEL_WARMUP_WAIT: Duration = Duration::from_secs(3);
const SMELT_ACTION_COOLDOWN: Duration = Duration::from_millis(600);

/// `(input_item, output_item)` pairs smeltable in our owned furnace,
/// ordered with raw iron first and raw meats next.
pub(super) const SMELT_PAIRS: &[(&str, &str)] = &[
    ("minecraft:raw_iron", "minecraft:iron_ingot"),
    ("minecraft:beef", "minecraft:cooked_beef"),
    ("minecraft:porkchop", "minecraft:cooked_porkchop"),
    ("minecraft:mutton", "minecraft:cooked_mutton"),
    ("minecraft:chicken", "minecraft:cooked_chicken"),
    ("minecraft:rabbit", "minecraft:cooked_rabbit"),
    ("minecraft:cod", "minecraft:cooked_cod"),
    ("minecraft:salmon", "minecraft:cooked_salmon"),
];

pub(super) fn is_furnace_block(id: &str) -> bool {
    matches!(id, "minecraft:furnace" | "minecraft:lit_furnace")
}

/// Overworld logs burn and smelt into charcoal; Nether stems do not.
pub(super) fn is_burnable_log(id: &str) -> bool {
    is_log(id) && !id.contains("crimson") && !id.contains("warped")
}

fn is_burnable_planks(id: &str) -> bool {
    planks(id) && !id.contains("crimson") && !id.contains("warped")
}

pub(super) fn smelt_input_for_output(output: &str) -> Option<&'static str> {
    SMELT_PAIRS
        .iter()
        .find_map(|&(input, out)| (out == output).then_some(input))
}

pub(in super::super) fn matches_smelt_input(output: &str, item_id: &str) -> bool {
    if output == CHARCOAL_ITEM {
        is_burnable_log(item_id)
    } else {
        smelt_input_for_output(output) == Some(item_id)
    }
}

pub(super) fn smelt_output_for_input(input: &str) -> Option<&'static str> {
    SMELT_PAIRS
        .iter()
        .find_map(|&(inp, out)| (inp == input).then_some(out))
        .or_else(|| is_burnable_log(input).then_some(CHARCOAL_ITEM))
}

pub(super) fn smelt_output_static(output: &str) -> Option<&'static str> {
    if output == CHARCOAL_ITEM {
        return Some(CHARCOAL_ITEM);
    }
    SMELT_PAIRS
        .iter()
        .find_map(|&(_, out)| (out == output).then_some(out))
}

/// Picks one carried fuel stack for smelting `output_id`:
/// coal/charcoal first (never when smelting charcoal), then burnable planks,
/// then burnable logs.
pub(in super::super) fn find_fuel_slot_for(player: &PlayerState, output_id: &str) -> Option<(u8, String)> {
    let allow_coal = output_id != CHARCOAL_ITEM;
    items(player)
        .filter(|(_, id, n)| {
            *n > 0
                && ((allow_coal && matches!(*id, "minecraft:coal" | "minecraft:charcoal"))
                    || is_burnable_planks(id)
                    || (output_id != "minecraft:iron_ingot" && is_burnable_log(id)))
        })
        .min_by_key(|(_, id, _)| {
            if matches!(*id, "minecraft:coal" | "minecraft:charcoal") {
                0u8
            } else if is_burnable_planks(id) {
                1u8
            } else {
                2u8
            }
        })
        .map(|(slot, id, _)| (slot, id.to_owned()))
}

pub(super) fn has_smelt_materials(player: &PlayerState, output_id: &str, lit: bool) -> bool {
    if output_id == CHARCOAL_ITEM {
        let logs = count(player, is_burnable_log);
        let burnable_boards = count(player, is_burnable_planks);
        logs >= 1 && (lit || burnable_boards >= 1 || logs >= 2)
    } else {
        let has_input = count(player, |id| matches_smelt_input(output_id, id)) >= 1;
        has_input && (lit || find_fuel_slot_for(player, output_id).is_some())
    }
}

impl Gear {
    /// A furnace left at home still belongs to us while its chunk is unloaded.
    pub(in super::super) fn missing_furnace(
        &self, stream: &WorldStream, collisions: &PhysicsCollisionRegistries, player: &PlayerState,
    ) -> bool {
        count(player, |id| id == FURNACE_ITEM) == 0
            && !self.camp.owned.iter().any(|(cell, kind)| {
                kind == FURNACE_ITEM
                    && terrain::identifier(stream, collisions, *cell).is_none_or(is_furnace_block)
            })
    }


    /// Returns the nearest furnace we own within local walking reach.
    /// Never scans or adopts existing house or other players' furnaces.
    pub(in super::super) fn known_own_furnace(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<[i32; 3]> {
        self.camp
            .owned
            .iter()
            .filter(|(cell, kind)| {
                kind == FURNACE_ITEM
                    && !self
                        .rejected
                        .iter()
                        .any(|(c, until)| *c == *cell && *until > now)
                    && horizontal_dist(feet, cell_center(*cell)) <= LOCAL_TABLE_MAX_DIST
                    && (cell[1] as f32 - feet[1]).abs() <= LOCAL_TABLE_MAX_DY
                    && terrain::identifier(stream, collisions, *cell)
                        .is_none_or(is_furnace_block)
            })
            .map(|(cell, _)| *cell)
            .min_by(|a, b| {
                horizontal_dist(feet, cell_center(*a))
                    .total_cmp(&horizontal_dist(feet, cell_center(*b)))
            })
    }

    pub(super) fn known_own_furnace_at(&self, cell: [i32; 3]) -> bool {
        self.camp
            .owned
            .iter()
            .any(|(at, kind)| *at == cell && kind == FURNACE_ITEM)
    }

    /// True when `output_id` can be smelted or collected from our own furnace now.
    pub(in super::super) fn can_smelt_now(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        output_id: &str,
        now: Duration,
    ) -> bool {
        if smelt_output_static(output_id).is_none() {
            return false;
        }
        let Some(furnace) = self.known_own_furnace(stream, collisions, feet, now) else {
            return false;
        };
        let lit = terrain::identifier(stream, collisions, furnace)
            == Some("minecraft:lit_furnace");
        let pending = self
            .furnace_pending_output
            .is_some_and(|out| out == output_id);
        pending || has_smelt_materials(player, output_id, lit)
    }

    /// Selects the highest-priority item ready to smelt or collect at our own furnace:
    /// pending output first, then raw iron, then charcoal when torches need it, then raw meat.
    pub(in super::super) fn next_smelt_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        need_charcoal: bool,
        now: Duration,
    ) -> Option<(&'static str, [f32; 3])> {
        let furnace = self.known_own_furnace(stream, collisions, feet, now)?;
        let lit = terrain::identifier(stream, collisions, furnace)
            == Some("minecraft:lit_furnace");
        let goal = cell_center(furnace);
        if let Some(pending) = self.furnace_pending_output {
            return Some((pending, goal));
        }
        if has_smelt_materials(player, "minecraft:iron_ingot", lit) {
            return Some(("minecraft:iron_ingot", goal));
        }
        if need_charcoal && has_smelt_materials(player, CHARCOAL_ITEM, lit) {
            return Some((CHARCOAL_ITEM, goal));
        }
        for &(_, output_id) in SMELT_PAIRS.iter().skip(1) {
            if has_smelt_materials(player, output_id, lit) {
                return Some((output_id, goal));
            }
        }
        None
    }

    /// Executes smelting `output_id` at our own placed furnace, returning
    /// `Ok(true)` once at least one server-confirmed `output_id` lands in player
    /// inventory.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_smelt(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        output_id: &'static str,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if smelt_output_static(output_id).is_none() {
            close(player);
            self.craft_state = CraftState::default();
            return Err("unsupported_smelt");
        }
        let Some(furnace) = self.known_own_furnace(stream, collisions, feet, now) else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("no_furnace");
        };
        if let Some(id) = terrain::identifier(stream, collisions, furnace)
            && !is_furnace_block(id)
        {
            self.camp
                .owned
                .retain(|(cell, kind)| !(*cell == furnace && kind == FURNACE_ITEM));
            self.furnace_pending_output = None;
            close(player);
            self.craft_state = CraftState::default();
            return Err("furnace_missing");
        }

        let before = *self
            .craft_state
            .smelt_before
            .get_or_insert_with(|| count(player, |id| id == output_id));

        if player.inventory.ledger().window_kind() != Some(protocol::WindowKind::Furnace)
            || player.inventory.ledger().window_position() != Some(furnace)
        {
            if self.clearing_own_walls(stream, collisions, player, feet) {
                return Ok(false);
            }
            let closing_other = player.inventory.ledger().personal_inventory_desired_open()
                || player.inventory.ledger().window_kind().is_some();
            close(player);
            if closing_other {
                self.goal = None;
                self.note("Closing inventory before opening our furnace");
                return Ok(false);
            }
            if self.craft_state.furnace_use_attempts >= MAX_TABLE_OPEN_ATTEMPTS {
                self.rejected.push((furnace, now + Duration::from_secs(120)));
                self.craft_state = CraftState::default();
                return Err("furnace_open_failed");
            }
            if can_interact_block(stream, collisions, feet, furnace) {
                self.clear_pathfind_flags();
                self.craft_state.route_blocked_since = None;
                self.craft_state.position_wait_since = None;
                self.goal = None;
                if now >= self.next_action {
                    let aim_since = *self.craft_state.aim_wait_since.get_or_insert(now);
                    if now.saturating_sub(aim_since) >= TABLE_AIM_TIMEOUT {
                        self.craft_state.aim_wait_since = None;
                        self.craft_state.furnace_use_attempts =
                            self.craft_state.furnace_use_attempts.saturating_add(1);
                        return Ok(false);
                    }
                    self.use_block = Some((furnace, false));
                    self.note("Opening our furnace");
                }
                return Ok(false);
            }
            self.craft_state.aim_wait_since = None;
            let stand = stand_near_table(stream, collisions, furnace, feet)
                .unwrap_or_else(|| cell_center(furnace));
            let close_to_stand = one_step_away(feet, stand);
            if route_blocked || close_to_stand {
                let blocked_at = *self.craft_state.route_blocked_since.get_or_insert(now);
                let limit = if close_to_stand && !route_blocked {
                    POSITION_STALL_TIMEOUT
                } else {
                    ROUTE_BLOCKED_TIMEOUT
                };
                if now.saturating_sub(blocked_at) >= limit {
                    self.rejected.push((furnace, now + Duration::from_secs(120)));
                    self.clear_pathfind_flags();
                    self.craft_state = CraftState::default();
                    return Err("furnace_unreachable");
                }
            } else {
                self.craft_state.route_blocked_since = None;
            }
            if close_to_stand {
                self.clear_pathfind_flags();
                self.goal = Some(stand);
                self.craft_state.stepping_to_stand = true;
            } else if !self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                stand,
                STEP_RADIUS,
                now,
                "Pathfind: walking to our furnace",
            ) {
                self.goal = Some(stand);
            }
            self.note("Walking to our furnace");
            return Ok(false);
        }

        self.clear_pathfind_flags();
        self.craft_state.furnace_use_attempts = 0;
        self.craft_state.route_blocked_since = None;
        self.craft_state.position_wait_since = None;
        self.craft_state.aim_wait_since = None;
        self.goal = None;

        if !player.inventory.ledger().screen_accepts_gestures() {
            let opened = *self.craft_state.window_open_since.get_or_insert(now);
            if now.saturating_sub(opened) >= WINDOW_OPEN_TIMEOUT {
                close(player);
                self.craft_state = CraftState::default();
                return Err("furnace_not_ready");
            }
            self.note("Waiting for furnace contents");
            return Ok(false);
        }

        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().resync_required()
        {
            self.note("Waiting for furnace inventory confirmation");
            return Ok(false);
        }

        // 1. Always collect any ready output in slot 2 first.
        if player.inventory.ledger().storage_stack(2).is_some() {
            if now >= self.next_action {
                match player
                    .inventory_commands()
                    .begin_quick_move(InventoryTarget::Storage(2))
                {
                    Ok(request) => {
                        tracing::info!(request, output = output_id, "Collecting furnace output");
                        self.craft_state.smelt_wait_since = Some(now);
                        self.next_action = now + SMELT_ACTION_COOLDOWN;
                        self.note("Collecting smelted output from our furnace");
                    }
                    Err(error) => {
                        tracing::warn!(?error, "Cannot collect furnace output");
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("furnace_collect_failed");
                    }
                }
            }
            return Ok(false);
        }

        // 2. Confirm whether the requested output landed in server inventory.
        let after = count(player, |id| id == output_id);
        if after > before {
            let still_loading = player
                .inventory
                .ledger()
                .storage_stack(0)
                .and_then(|stack| {
                    player
                        .inventory
                        .ledger()
                        .negotiated_item_entry(stack.network_id)
                })
                .and_then(|entry| smelt_output_for_input(&entry.identifier));
            self.furnace_pending_output = still_loading;
            self.events.push(json!({
                "kind": "smelt_output_observed",
                "output": output_id,
                "increase": after - before,
                "furnace": furnace,
            }));
            close(player);
            self.craft_state = CraftState::default();
            self.note("Smelted output confirmed in inventory");
            return Ok(true);
        }

        // 3. Load ingredient into slot 0 if empty.
        if player.inventory.ledger().storage_stack(0).is_none() {
            let input_slot = items(player)
                .find(|(_, id, n)| *n > 0 && matches_smelt_input(output_id, id))
                .map(|(slot, id, n)| (slot, id.to_owned(), n));
            let Some((slot, input_id, avail)) = input_slot else {
                self.furnace_pending_output = None;
                close(player);
                self.craft_state = CraftState::default();
                return Err("missing_smelt_input");
            };
            if now >= self.next_action {
                // Smelt only 1 log for charcoal (1 charcoal -> 4 torches) so remaining
                // logs stay available for fuel, planks, and sticks.
                let amount = if output_id == CHARCOAL_ITEM {
                    1u16
                } else {
                    avail.min(8) as u16
                };
                match player.inventory_commands().begin_transfer_count(
                    InventoryTarget::Player(slot),
                    InventoryTarget::Storage(0),
                    amount,
                ) {
                    Ok(request) => {
                        tracing::info!(
                            request,
                            input = %input_id,
                            output = output_id,
                            amount,
                            "Loaded furnace input"
                        );
                        self.furnace_pending_output = Some(output_id);
                        self.craft_state.smelt_wait_since = Some(now);
                        self.next_action = now + SMELT_ACTION_COOLDOWN;
                        self.note(&format!(
                            "Loading {} into our furnace",
                            input_id.trim_start_matches("minecraft:")
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(?error, input = %input_id, "Cannot load furnace input");
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("furnace_load_failed");
                    }
                }
            }
            return Ok(false);
        } else {
            let loaded_output = player
                .inventory
                .ledger()
                .storage_stack(0)
                .and_then(|stack| {
                    player
                        .inventory
                        .ledger()
                        .negotiated_item_entry(stack.network_id)
                })
                .and_then(|entry| smelt_output_for_input(&entry.identifier));
            self.furnace_pending_output = loaded_output.or(Some(output_id));
        }

        // 4. Load one fuel item into slot 1 only when the furnace is not already lit.
        let lit = terrain::identifier(stream, collisions, furnace)
            == Some("minecraft:lit_furnace");
        let fuel_warming = self
            .craft_state
            .fuel_loaded_at
            .is_some_and(|at| now.saturating_sub(at) < FUEL_WARMUP_WAIT);
        if player.inventory.ledger().storage_stack(1).is_none() && !lit && !fuel_warming {
            let Some((fuel_slot, fuel_id)) = find_fuel_slot_for(player, output_id) else {
                close(player);
                self.craft_state = CraftState::default();
                return Err("missing_fuel");
            };
            if now >= self.next_action {
                match player.inventory_commands().begin_transfer_count(
                    InventoryTarget::Player(fuel_slot),
                    InventoryTarget::Storage(1),
                    1,
                ) {
                    Ok(request) => {
                        tracing::info!(request, fuel = %fuel_id, "Loaded furnace fuel");
                        self.craft_state.fuel_loaded_at = Some(now);
                        self.craft_state.smelt_wait_since = Some(now);
                        self.next_action = now + SMELT_ACTION_COOLDOWN;
                        self.note(&format!(
                            "Loading {} fuel into our furnace",
                            fuel_id.trim_start_matches("minecraft:")
                        ));
                    }
                    Err(error) => {
                        tracing::warn!(?error, fuel = %fuel_id, "Cannot load furnace fuel");
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("furnace_fuel_failed");
                    }
                }
            }
            return Ok(false);
        }

        // 5. Wait for the server to finish smelting (~10 s per item).
        let waiting = *self.craft_state.smelt_wait_since.get_or_insert(now);
        if now.saturating_sub(waiting) >= SMELT_WAIT_TIMEOUT {
            close(player);
            self.craft_state = CraftState::default();
            return Err("smelt_timeout");
        }
        self.note(&format!(
            "Smelting {} in our furnace",
            output_id.trim_start_matches("minecraft:")
        ));
        Ok(false)
    }
}
