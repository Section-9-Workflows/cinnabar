//! Authoritative crafting chain, recipe requests, and crafting-table placement.
//!
//! A finished inventory request is not necessarily a successful craft: every
//! submitted recipe waits for server confirmation or rejection before reporting
//! success or failure.
mod table;
use super::menu::{ActiveDecision, MenuState};
use super::{Gear, Objective, close, count, door, log, planks, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::json;
use std::{collections::BTreeMap, time::Duration};
use table::{can_interact_block, cell_center, horizontal_dist, stand_near_table};

const CRAFT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(8);
const WINDOW_OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const RECIPE_MISSING_TIMEOUT: Duration = Duration::from_secs(2);
const TABLE_PLACE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const ROUTE_BLOCKED_TIMEOUT: Duration = Duration::from_secs(20);
const STALE_WAITING_CRAFT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_TABLE_OPEN_ATTEMPTS: u8 = 8;
const MAX_TABLE_PLACE_ATTEMPTS: u8 = 3;
const HOME_TABLE_APPROACH_DIST: f32 = 10.;
const HOME_TABLE_APPROACH_DY: f32 = 4.;

pub(super) const PLACE_TABLE_ITEM: &str = "place_crafting_table";

pub(super) struct Craft {
    request: i32,
    output: String,
    before: u32,
    accepted: Option<bool>,
    submitted_at: Duration,
}

impl Craft {
    pub fn new(request: i32, output: String, before: u32, submitted_at: Duration) -> Self {
        Self {
            request,
            output,
            before,
            accepted: None,
            submitted_at,
        }
    }
}

/// Per-decision state for the menu-driven crafting chain, reset whenever a new
/// brain decision starts or finishes.
#[derive(Default)]
pub(super) struct CraftState {
    decision_id: Option<String>,
    phase_started: Option<Duration>,
    window_open_since: Option<Duration>,
    recipe_missing_since: Option<Duration>,
    route_blocked_since: Option<Duration>,
    /// Planned `(destination, ground, stand)` for crafting-table placement.
    place_target: Option<([i32; 3], [i32; 3], [f32; 3])>,
    place_sent_at: Option<Duration>,
    place_attempts: u8,
}

/// One honest, currently executable crafting menu offer.
pub(super) struct CraftOffer {
    pub item: String,
    pub reason: &'static str,
    pub goal: Option<[f32; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CraftStep<'a> {
    Planks,
    Sticks,
    CraftingTable,
    PlaceCraftingTable,
    Bed,
    WoodenPickaxe,
    StonePickaxe,
    Custom(&'a str),
}

impl<'a> CraftStep<'a> {
    fn from_item(item: &'a str) -> Self {
        match item {
            "planks" | "minecraft:planks" => Self::Planks,
            "minecraft:stick" => Self::Sticks,
            "minecraft:crafting_table" => Self::CraftingTable,
            PLACE_TABLE_ITEM => Self::PlaceCraftingTable,
            "bed" | "minecraft:bed" => Self::Bed,
            "minecraft:wooden_pickaxe" => Self::WoodenPickaxe,
            "minecraft:stone_pickaxe" => Self::StonePickaxe,
            other => Self::Custom(other),
        }
    }

    fn item_id(self) -> &'a str {
        match self {
            Self::Planks => "minecraft:planks",
            Self::Sticks => "minecraft:stick",
            Self::CraftingTable => "minecraft:crafting_table",
            Self::PlaceCraftingTable => PLACE_TABLE_ITEM,
            Self::Bed => "minecraft:bed",
            Self::WoodenPickaxe => "minecraft:wooden_pickaxe",
            Self::StonePickaxe => "minecraft:stone_pickaxe",
            Self::Custom(other) => other,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Planks => "Craft planks from carried logs",
            Self::Sticks => "Craft sticks from carried planks",
            Self::CraftingTable => "Craft a crafting table from carried planks",
            Self::PlaceCraftingTable => "Place crafting table at the adopted house",
            Self::Bed => "Craft a bed from matching wool and planks at the crafting table",
            Self::WoodenPickaxe => "Craft a wooden pickaxe at the crafting table",
            Self::StonePickaxe => "Craft a stone pickaxe from cobblestone at the crafting table",
            Self::Custom(_) => "Craft requested item from carried materials",
        }
    }

    fn needs_workbench(self) -> bool {
        matches!(self, Self::Bed | Self::WoodenPickaxe | Self::StonePickaxe)
    }
}

pub(super) fn acutely_starving(player: &PlayerState) -> bool {
    super::health::critically_hungry(player)
}

fn is_log(id: &str) -> bool {
    log(id) || matches!(id, "minecraft:log" | "minecraft:log2")
}

fn is_bed(id: &str) -> bool {
    id == "minecraft:bed" || (id.starts_with("minecraft:") && id.ends_with("_bed"))
}

fn is_stone_or_better_pickaxe(id: &str) -> bool {
    matches!(
        id,
        "minecraft:stone_pickaxe"
            | "minecraft:iron_pickaxe"
            | "minecraft:diamond_pickaxe"
            | "minecraft:netherite_pickaxe"
    )
}

/// Largest count of one wool colour currently carried, distinguishing both
/// flattened (`*_wool`) and metadata-keyed (`minecraft:wool`) stacks.
fn matching_wool_count(player: &PlayerState) -> u32 {
    let ledger = player.inventory.ledger();
    let mut by_colour: BTreeMap<(&str, u32), u32> = BTreeMap::new();
    for slot in 0..protocol::PLAYER_INVENTORY_SLOTS {
        let Some(stack) = ledger.backing_stack(slot) else {
            continue;
        };
        let Some(entry) = ledger.negotiated_item_entry(stack.network_id) else {
            continue;
        };
        let id = entry.identifier.as_ref();
        if id.ends_with("_wool") || id == "minecraft:wool" {
            *by_colour.entry((id, stack.metadata)).or_default() += u32::from(stack.count);
        }
    }
    by_colour.into_values().max().unwrap_or(0)
}

fn matches_wanted(identifier: &str, wanted: &str) -> bool {
    match wanted {
        "planks" | "minecraft:planks" => planks(identifier),
        "door" | "minecraft:door" => door(identifier),
        "bed" | "minecraft:bed" => is_bed(identifier),
        _ => identifier == wanted,
    }
}

fn find_craftable_recipe(player: &PlayerState, wanted: &str) -> Option<inventory::BookRecipe> {
    let ledger = player.inventory.ledger();
    player
        .inventory
        .book_recipes(false, true, 0, usize::MAX)
        .into_iter()
        .filter(|entry| {
            entry.craftable
                && ledger
                    .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                    .is_some_and(|item| matches_wanted(&item.identifier, wanted))
        })
        .max_by_key(|entry| {
            if !matches!(wanted, "planks" | "minecraft:planks") {
                return 0;
            }
            ledger
                .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                .map_or(0, |item| count(player, |id| id == item.identifier.as_ref()))
        })
}

fn has_materials(player: &PlayerState, step: CraftStep<'_>) -> bool {
    match step {
        CraftStep::Planks => count(player, is_log) >= 1,
        CraftStep::Sticks => count(player, planks) >= 2,
        CraftStep::CraftingTable => count(player, planks) >= 4,
        CraftStep::PlaceCraftingTable => count(player, |id| id == "minecraft:crafting_table") >= 1,
        CraftStep::Bed => matching_wool_count(player) >= 3 && count(player, planks) >= 3,
        CraftStep::WoodenPickaxe => {
            count(player, planks) >= 3 && count(player, |id| id == "minecraft:stick") >= 2
        }
        CraftStep::StonePickaxe => {
            count(player, |id| id == "minecraft:cobblestone") >= 3
                && count(player, |id| id == "minecraft:stick") >= 2
        }
        CraftStep::Custom(_) => true,
    }
}

impl Gear {
    /// True when unarmed and already carrying enough materials to craft a sword immediately.
    pub(super) fn ready_to_craft_weapon(&self, player: &PlayerState) -> bool {
        if count(player, super::sword) > 0 {
            return false;
        }
        let planks_eq = count(player, super::planks) + count(player, super::log) * 4;
        let sticks = count(player, |id| id == "minecraft:stick");
        let has_table =
            self.table.is_some() || count(player, |id| id == "minecraft:crafting_table") > 0;
        let stick_boards = if sticks >= 1 { 0 } else { 2 };
        let table_boards = if has_table { 0 } else { 4 };
        let head_boards = if count(player, |id| id == "minecraft:iron_ingot") >= 2
            || count(player, |id| id == "minecraft:cobblestone") >= 2
        {
            0
        } else {
            2
        };
        planks_eq >= head_boards + stick_boards + table_boards
    }

    /// Selects the next step in the crafting progression whose preconditions are
    /// honestly satisfied right now.
    fn next_craft_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        menu_home: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<(CraftStep<'static>, Option<[f32; 3]>)> {
        let logs = count(player, is_log);
        let boards = count(player, planks);
        let sticks = count(player, |id| id == "minecraft:stick");
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let tables_carried = count(player, |id| id == "minecraft:crafting_table");
        let wool = matching_wool_count(player);
        let has_bed = count(player, is_bed) > 0 || self.camp.bed_registered;
        let has_any_pick = count(player, |id| id.ends_with("_pickaxe")) > 0;
        let has_stone_or_better_pick = count(player, is_stone_or_better_pickaxe) > 0;
        let placed_table = self.known_crafting_table(stream, collisions, feet, menu_home, now);

        let need_table = placed_table.is_none() && tables_carried == 0;
        let need_place_table = placed_table.is_none() && tables_carried > 0;
        let need_bed = !has_bed && wool >= 3;
        let need_wooden_pick = !has_any_pick;
        let need_stone_pick = !has_stone_or_better_pick && cobble >= 3;
        let need_sticks = (need_wooden_pick || need_stone_pick) && sticks < 2;

        let planks_needed = u32::from(need_table) * 4
            + u32::from(need_sticks) * 2
            + u32::from(need_bed) * 3
            + u32::from(need_wooden_pick) * 3;

        let home_goal = self.craft_home_anchor(menu_home);
        let table_goal = placed_table.map(cell_center);

        // 1. Logs -> planks as soon as logs arrive and any chain step needs planks.
        if logs > 0
            && boards < planks_needed
            && find_craftable_recipe(player, "minecraft:planks").is_some()
        {
            return Some((CraftStep::Planks, None));
        }
        // 2. Planks -> sticks for wooden / stone pickaxes.
        if need_sticks
            && boards >= 2
            && find_craftable_recipe(player, "minecraft:stick").is_some()
        {
            return Some((CraftStep::Sticks, None));
        }
        // 3. Planks -> crafting table.
        if need_table
            && boards >= 4
            && find_craftable_recipe(player, "minecraft:crafting_table").is_some()
        {
            return Some((CraftStep::CraftingTable, None));
        }
        // 4. Place carried crafting table inside or right next to the adopted house.
        if need_place_table {
            return Some((CraftStep::PlaceCraftingTable, home_goal));
        }
        // 5. Bed as soon as 3 matching wool and 3 planks exist (at placed table).
        if need_bed && boards >= 3 && placed_table.is_some() {
            if player.inventory.ledger().window_kind() != Some(protocol::WindowKind::Workbench)
                || find_craftable_recipe(player, "minecraft:bed").is_some()
            {
                return Some((CraftStep::Bed, table_goal));
            }
        }
        // 6. Wooden pickaxe (at placed table).
        if need_wooden_pick && boards >= 3 && sticks >= 2 && placed_table.is_some() {
            if player.inventory.ledger().window_kind() != Some(protocol::WindowKind::Workbench)
                || find_craftable_recipe(player, "minecraft:wooden_pickaxe").is_some()
            {
                return Some((CraftStep::WoodenPickaxe, table_goal));
            }
        }
        // 7. Stone pickaxe from cobblestone (at placed table).
        if need_stone_pick && cobble >= 3 && sticks >= 2 && placed_table.is_some() {
            if player.inventory.ledger().window_kind() != Some(protocol::WindowKind::Workbench)
                || find_craftable_recipe(player, "minecraft:stone_pickaxe").is_some()
            {
                return Some((CraftStep::StonePickaxe, table_goal));
            }
        }
        None
    }

    /// Honest precondition check for offering `"craft"` in the behavior menu.
    pub(super) fn craft_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<CraftOffer> {
        if let Some(active) = self.active_decision.as_ref()
            && active.choice == "craft"
        {
            let item = active
                .params
                .get("item")
                .and_then(|v| v.as_str())
                .unwrap_or("minecraft:planks")
                .to_owned();
            let goal = active
                .params
                .get("goal")
                .and_then(|v| v.as_array())
                .and_then(|a| {
                    Some([
                        a.first()?.as_f64()? as f32,
                        a.get(1)?.as_f64()? as f32,
                        a.get(2)?.as_f64()? as f32,
                    ])
                });
            let step = CraftStep::from_item(&item);
            return Some(CraftOffer {
                reason: step.reason(),
                item,
                goal,
            });
        }
        if let Some(craft) = &self.waiting_craft
            && now.saturating_sub(craft.submitted_at) < STALE_WAITING_CRAFT_TIMEOUT
        {
            return None;
        }
        let (step, goal) =
            self.next_craft_step(stream, collisions, player, feet, state.home, now)?;
        Some(CraftOffer {
            item: step.item_id().to_owned(),
            reason: step.reason(),
            goal,
        })
    }

    /// Executes one tick of a brain `"craft"` decision.
    ///
    /// Returns `Ok(true)` once server confirmation proves the crafted item or
    /// placed table exists, `Ok(false)` while still working, or `Err(reason)`
    /// on an honest failure so the trainer receives the failure reason.
    pub(super) fn execute_craft_choice(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &ActiveDecision,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if self.craft_state.decision_id != active.decision_id
            || self.craft_state.phase_started.is_none()
        {
            self.craft_state = CraftState {
                decision_id: active.decision_id.clone(),
                phase_started: Some(now),
                ..Default::default()
            };
            if let Some(craft) = &self.waiting_craft
                && now.saturating_sub(craft.submitted_at) >= STALE_WAITING_CRAFT_TIMEOUT
            {
                self.waiting_craft = None;
            }
        }
        let step = match active.params.get("item").and_then(|v| v.as_str()) {
            Some(item) => CraftStep::from_item(item),
            None => match self.next_craft_step(
                stream,
                collisions,
                player,
                feet,
                self.menu_state.home,
                now,
            ) {
                Some((step, _)) => step,
                None => {
                    close(player);
                    self.craft_state = CraftState::default();
                    return Err("no_craftable_step");
                }
            },
        };
        self.pursue(Objective::ImproveTools, step.reason());
        match step {
            CraftStep::PlaceCraftingTable => {
                self.execute_place_table(stream, collisions, player, feet, route_blocked, now)
            }
            _ => self.execute_recipe_craft(
                stream,
                collisions,
                player,
                feet,
                step,
                route_blocked,
                now,
            ),
        }
    }

    fn execute_recipe_craft(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        step: CraftStep<'_>,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if let Some(craft) = &self.waiting_craft {
            let after = count(player, |name| name == craft.output);
            if craft.accepted == Some(false) {
                self.events.push(json!({
                    "kind": "craft_rejected",
                    "request": craft.request,
                    "output": craft.output,
                }));
                self.waiting_craft = None;
                close(player);
                self.next_action = now + Duration::from_secs(2);
                self.craft_state = CraftState::default();
                self.note("Server rejected craft");
                return Err("craft_rejected");
            }
            if after > craft.before && !player.inventory.ledger().resync_required() {
                self.events.push(json!({
                    "kind": "craft_output_observed",
                    "request": craft.request,
                    "output": craft.output,
                    "increase": after - craft.before,
                    "accepted": craft.accepted,
                }));
                self.waiting_craft = None;
                close(player);
                self.craft_state = CraftState::default();
                self.note("Craft confirmed by server inventory");
                return Ok(true);
            }
            if now.saturating_sub(craft.submitted_at) >= CRAFT_CONFIRM_TIMEOUT {
                self.events.push(json!({
                    "kind": "craft_unconfirmed",
                    "request": craft.request,
                    "output": craft.output,
                }));
                self.waiting_craft = None;
                close(player);
                self.craft_state = CraftState::default();
                self.note("Craft timed out waiting for server confirmation");
                return Err("craft_unconfirmed");
            }
            self.goal = None;
            self.note("Waiting for authoritative craft output");
            return Ok(false);
        }

        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().resync_required()
        {
            if self
                .craft_state
                .phase_started
                .is_some_and(|at| now.saturating_sub(at) >= WINDOW_OPEN_TIMEOUT)
            {
                close(player);
                self.craft_state = CraftState::default();
                return Err("inventory_busy");
            }
            self.goal = None;
            self.note("Waiting for server inventory confirmation");
            return Ok(false);
        }

        if !has_materials(player, step) {
            close(player);
            self.craft_state = CraftState::default();
            return Err("missing_materials");
        }

        let wanted = step.item_id();
        let needs_workbench = step.needs_workbench()
            || (matches!(step, CraftStep::Custom(_))
                && find_craftable_recipe(player, wanted).is_none());

        if needs_workbench {
            let Some(table) =
                self.known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            else {
                close(player);
                self.craft_state = CraftState::default();
                return Err("no_crafting_table");
            };
            self.table = Some(table);
            self.table_dimension = Some(stream.current_dimension());
            if player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench) {
                self.table_use_attempts = 0;
                self.craft_state.route_blocked_since = None;
                if !player.inventory.ledger().screen_accepts_gestures() {
                    let opened = *self.craft_state.window_open_since.get_or_insert(now);
                    if now.saturating_sub(opened) >= WINDOW_OPEN_TIMEOUT {
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("workbench_not_ready");
                    }
                    self.goal = None;
                    self.note("Waiting for crafting-table contents");
                    return Ok(false);
                }
            } else {
                close(player);
                if let Some(id) = terrain::identifier(stream, collisions, table)
                    && id != "minecraft:crafting_table"
                    && now >= self.table_unverified_until
                {
                    self.table = None;
                    self.table_dimension = None;
                    self.camp.owned.retain(|(cell, kind)| {
                        !(*cell == table && kind == "minecraft:crafting_table")
                    });
                    self.craft_state = CraftState::default();
                    return Err("crafting_table_missing");
                }
                if self.table_use_attempts >= MAX_TABLE_OPEN_ATTEMPTS {
                    self.table_use_attempts = 0;
                    self.craft_state = CraftState::default();
                    return Err("workbench_open_failed");
                }
                if can_interact_block(stream, collisions, feet, table) {
                    self.craft_state.route_blocked_since = None;
                    self.goal = None;
                    if now >= self.next_action {
                        self.use_block = Some((table, false));
                        self.note("Opening crafting table");
                    }
                    return Ok(false);
                }
                if route_blocked {
                    let blocked_at = *self.craft_state.route_blocked_since.get_or_insert(now);
                    if now.saturating_sub(blocked_at) >= ROUTE_BLOCKED_TIMEOUT {
                        self.craft_state = CraftState::default();
                        return Err("table_unreachable");
                    }
                } else {
                    self.craft_state.route_blocked_since = None;
                }
                let stand = stand_near_table(stream, collisions, table, feet)
                    .unwrap_or_else(|| cell_center(table));
                self.goal = Some(stand);
                if now >= self.next_action && horizontal_dist(feet, cell_center(table)) <= 3.5 {
                    self.use_block = Some((table, false));
                }
                self.note("Walking to crafting table");
                return Ok(false);
            }
        } else {
            if let Some(kind) = player.inventory.ledger().window_kind()
                && kind != protocol::WindowKind::Workbench
            {
                player.inventory.ledger_mut().request_storage_close();
                self.goal = None;
                return Ok(false);
            }
            if player.inventory.ledger().window_kind().is_none() {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
            }
            if !player.inventory.ledger().screen_accepts_gestures() {
                let opened = *self.craft_state.window_open_since.get_or_insert(now);
                if now.saturating_sub(opened) >= WINDOW_OPEN_TIMEOUT {
                    close(player);
                    self.craft_state = CraftState::default();
                    return Err("inventory_open_timeout");
                }
                self.goal = None;
                self.note("Opening personal crafting grid");
                return Ok(false);
            }
        }

        let Some(recipe) = find_craftable_recipe(player, wanted) else {
            let missing_at = *self.craft_state.recipe_missing_since.get_or_insert(now);
            if now.saturating_sub(missing_at) >= RECIPE_MISSING_TIMEOUT {
                close(player);
                self.craft_state = CraftState::default();
                return Err("recipe_unavailable");
            }
            self.goal = None;
            self.note(&format!("Waiting for an available {wanted} recipe"));
            return Ok(false);
        };
        let Some(output_id) = player
            .inventory
            .ledger()
            .negotiated_item_entry(recipe.recipe.recipe().output().network_id)
            .map(|entry| entry.identifier.to_string())
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("recipe_output_unknown");
        };
        let before = count(player, |name| name == output_id);
        match player.inventory.begin_book_craft(&recipe.recipe, false) {
            Ok(request) => {
                tracing::info!(request, output = %output_id, "Craft requested from server recipe");
                self.events.push(json!({
                    "kind": "craft_requested",
                    "request": request,
                    "output": output_id,
                }));
                self.waiting_craft = Some(Craft::new(request, output_id, before, now));
                self.next_action = now + Duration::from_millis(500);
                self.goal = None;
                self.note(&format!("Crafting {wanted}"));
                Ok(false)
            }
            Err(error) => {
                self.events.push(json!({
                    "kind": "craft_not_submitted",
                    "output": output_id,
                    "error": format!("{error:?}"),
                }));
                close(player);
                self.next_action = now + Duration::from_secs(2);
                self.craft_state = CraftState::default();
                self.note(&format!("Craft unavailable: {error:?}"));
                Err("craft_not_submitted")
            }
        }
    }

    pub fn inventory_reply(&mut self, event: &protocol::InventoryEvent) {
        match event {
            protocol::InventoryEvent::Open(open) => {
                tracing::info!(
                    window_type = open.window_type,
                    position = ?open.position,
                    "Inventory container opened"
                );
                return;
            }
            protocol::InventoryEvent::Close(closed) => {
                tracing::info!(
                    window_type = closed.window_type,
                    server_initiated = closed.server_initiated,
                    "Inventory container closed"
                );
                return;
            }
            protocol::InventoryEvent::Response(event) => {
                let Some(craft) = &mut self.waiting_craft else {
                    return;
                };
                for reply in event
                    .responses
                    .iter()
                    .filter(|r| r.request_id == craft.request)
                {
                    craft.accepted = Some(reply.status == protocol::StackResponseStatus::Accepted);
                    self.events.push(json!({
                        "kind": "craft_response",
                        "request": craft.request,
                        "output": craft.output,
                        "status": format!("{:?}", reply.status),
                    }));
                }
            }
            _ => {}
        }
    }

    /// A rejected request can be replanned; an unanswered request must not be replayed.
    pub(super) fn settle_craft(
        &mut self,
        player: &mut PlayerState,
        runtime: u64,
        now: Duration,
    ) -> bool {
        let Some(craft) = &self.waiting_craft else {
            return false;
        };
        let after = count(player, |name| name == craft.output);
        if craft.accepted == Some(false) {
            self.events.push(json!({
                "kind": "craft_rejected",
                "request": craft.request,
                "output": craft.output,
            }));
            self.waiting_craft = None;
            close(player);
            self.next_action = now + Duration::from_secs(5);
            self.note("Server rejected craft; reopening inventory before replanning");
            return true;
        }
        if after > craft.before && !player.inventory.ledger().resync_required() {
            self.events.push(json!({
                "kind": "craft_output_observed",
                "request": craft.request,
                "output": craft.output,
                "increase": after - craft.before,
                "accepted": craft.accepted,
            }));
            self.waiting_craft = None;
            return false;
        }
        if now >= self.next_action {
            player.inventory.ledger_mut().request_personal_open(runtime);
            self.next_action = now + Duration::from_secs(5);
        }
        self.note("Waiting for authoritative craft output; request will not be duplicated");
        true
    }

    pub(super) fn craft(&mut self, player: &mut PlayerState, wanted: &str, now: Duration) {
        let Some(recipe) = find_craftable_recipe(player, wanted) else {
            self.note(&format!("Waiting for an available {wanted} recipe"));
            return;
        };
        let id = player
            .inventory
            .ledger()
            .negotiated_item_entry(recipe.recipe.recipe().output().network_id)
            .unwrap()
            .identifier
            .to_string();
        let before = count(player, |name| name == id);
        match player.inventory.begin_book_craft(&recipe.recipe, false) {
            Ok(request) => {
                tracing::info!(request, output = %id, "Craft requested from server recipe");
                self.events.push(json!({
                    "kind": "craft_requested",
                    "request": request,
                    "output": id,
                }));
                self.waiting_craft = Some(Craft::new(request, id, before, now));
                self.next_action = now + Duration::from_millis(500);
                self.note(&format!("Crafting {wanted}"));
            }
            Err(error) => {
                self.next_action = now + Duration::from_secs(5);
                self.events.push(json!({
                    "kind": "craft_not_submitted",
                    "error": format!("{error:?}"),
                }));
                self.stop(
                    player,
                    &format!("Craft unavailable: {error:?}; recovering inventory"),
                );
            }
        }
    }

    pub fn used(&mut self, target: [i32; 3], placement: bool, dimension: i32, now: Duration) {
        self.next_action = now + Duration::from_secs(1);
        if placement && self.placing_table {
            self.table = Some([target[0], target[1] + 1, target[2]]);
            self.table_dimension = Some(dimension);
            self.table_use_attempts = 0;
            self.table_unverified_until = now + Duration::from_secs(10);
            self.craft_state.place_sent_at = Some(now);
            self.craft_state.place_attempts = self.craft_state.place_attempts.saturating_add(1);
        } else if !placement && self.table == Some(target) {
            self.table_use_attempts = self.table_use_attempts.saturating_add(1);
        }
    }
}
