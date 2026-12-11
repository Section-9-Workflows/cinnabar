//! Optional starter equipment through normal gathering, recipe and inventory actions.
mod camp;
pub(super) mod campaign;
mod crafting;
mod escape;
pub(super) mod health;
mod hotbar;
mod memory;
mod outfit;
use hotbar::{close, equip, select_tool, tool_tier};
mod salvage;
mod starter;
pub(super) mod strategy;
use strategy::Objective;
mod shelter;
pub(super) mod terrain;
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use std::time::Duration;

pub(super) const INTERACTION_DISTANCE: f32 = 3.4;

#[derive(Default)]
pub struct Gear {
    pub objective: Objective,
    pub campaign: campaign::CampaignPlan,
    pub jobs: strategy::Jobs,
    pub camp: camp::Camp,
    pub objective_reason: &'static str,
    salvage: salvage::Salvage,
    pub enabled: bool,
    pub health_recovery: bool,
    pub(super) health_fraction: Option<f32>,
    pub eating: bool,
    pub hunt_target: Option<u64>,
    food_animal: Option<u64>,
    food_target: Option<[i32; 3]>,
    food_search: Duration,
    pub status: String,
    shelter: Option<shelter::Shelter>,
    shelter_search: Duration,
    securing_refuge: bool,
    pub(super) in_closed_refuge: bool,
    recovery: escape::Recovery,
    digging: bool,
    excavation_safe: bool,
    placing_table: bool,
    pub mine: Option<[i32; 3]>,
    pub mine_exact: bool,
    pub use_block: Option<([i32; 3], bool)>,
    pub goal: Option<[f32; 3]>,
    tree: Option<[i32; 3]>,
    wood_site: Option<(i32, [f32; 3])>,
    rejected: Vec<([i32; 3], Duration)>,
    best_distance: f32,
    last_progress: Duration,
    table: Option<[i32; 3]>,
    table_dimension: Option<i32>,
    table_use_attempts: u8,
    pickup: Option<([f32; 3], Duration)>,
    next_search: Duration,
    next_action: Duration,
    waiting_craft: Option<crafting::Craft>,
    craft_failure: Option<String>,
    pub events: Vec<serde_json::Value>,
    stock: [u32; 9],
}

pub(super) fn items(player: &PlayerState) -> impl Iterator<Item = (u8, &str, u32)> {
    let ledger = player.inventory.ledger();
    (0..protocol::PLAYER_INVENTORY_SLOTS).filter_map(move |slot| {
        let stack = ledger.backing_stack(slot)?;
        let entry = ledger.negotiated_item_entry(stack.network_id)?;
        Some((slot, entry.identifier.as_ref(), u32::from(stack.count)))
    })
}
fn count(player: &PlayerState, matches: impl Fn(&str) -> bool) -> u32 {
    items(player)
        .filter(|(_, id, _)| matches(id))
        .map(|(_, _, n)| n)
        .sum()
}
fn planks(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_planks")
}
fn log(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_log") && !id.contains("stripped")
}
pub(super) fn door(id: &str) -> bool {
    id.starts_with("minecraft:")
        && id.ends_with("_door")
        && !id.contains("iron")
        && !id.contains("copper")
}
fn sword(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_sword")
}

impl Gear {
    pub fn relocated(&mut self, player: &mut PlayerState) {
        let mut events = std::mem::take(&mut self.events);
        if self.waiting_craft.is_some() {
            events.push(serde_json::json!({"kind":"craft_interrupted","reason":"relocated or died; outcome unknown"}));
        }
        let mut shelter = self.shelter.take();
        if let Some(site) = &mut shelter {
            site.resume();
        }
        let table = self.table;
        let table_dimension = self.table_dimension;
        let mut salvage = std::mem::take(&mut self.salvage);
        salvage.reset_movement();
        let jobs = std::mem::take(&mut self.jobs);
        let camp = std::mem::take(&mut self.camp);
        *self = Self {
            jobs,
            camp,
            enabled: self.enabled,
            shelter,
            table,
            table_dimension,
            wood_site: self.wood_site,
            salvage,
            events,
            ..Default::default()
        };
        close(player);
    }

    pub fn toggle(&mut self, player: &mut PlayerState) {
        let events = std::mem::take(&mut self.events);
        let enabled = !self.enabled;
        let mut shelter = self.shelter.take();
        if let Some(site) = &mut shelter {
            site.resume();
        }
        let table = self.table;
        let table_dimension = self.table_dimension;
        let mut salvage = std::mem::take(&mut self.salvage);
        salvage.reset_movement();
        let jobs = std::mem::take(&mut self.jobs);
        let camp = std::mem::take(&mut self.camp);
        *self = Self {
            jobs,
            camp,
            enabled,
            shelter,
            table,
            table_dimension,
            wood_site: self.wood_site,
            salvage,
            events,
            ..Default::default()
        };
        if !enabled {
            close(player);
        }
        self.note(if enabled {
            "Gathering starter equipment"
        } else {
            "Equipment routine stopped"
        });
    }
    fn note(&mut self, message: &str) {
        if let Some(job) = &mut self.jobs.active {
            job.next_action = message.into();
            job.destination = self.goal;
        }
        if self.status != message {
            self.status = message.into();
            tracing::info!(status = message, "Equipment routine");
        }
    }
    fn stop(&mut self, player: &mut PlayerState, message: &str) {
        self.craft_failure = Some(message.into());
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        close(player);
        self.note(message);
    }
    pub fn update(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        in_water: bool,
        alive: bool,
        escaping: bool,
        excavation_safe: bool,
        retreat_goal: Option<[f32; 3]>,
        fighting: bool,
        route_blocked: bool,
        prefer_refuge: bool,
    ) {
        self.excavation_safe = excavation_safe;
        let travelling_to_work = self.goal.is_some() && !self.digging;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.placing_table = false;
        self.eating = false;
        self.hunt_target = None;
        self.goal = None;
        self.securing_refuge = false;
        self.in_closed_refuge = self
            .shelter
            .as_ref()
            .is_some_and(|s| s.closed_door(stream, collisions) && s.contains(feet));
        if !self.enabled {
            self.pursue(Objective::Manual, "Automatic equipment work is disabled");
            return;
        }
        if !alive {
            self.pursue(Objective::Respawn, "Waiting for server-confirmed recovery");
            self.tree = None;
            self.waiting_craft = None;
            self.note("Waiting for respawn before gathering");
            return;
        }
        if in_water {
            self.pursue(Objective::Escape, "Reach dry ground before work");
            self.last_progress = now;
            self.recovery.note_water(feet);
            close(player);
            self.note("Swimming to shore before gathering");
            return;
        }
        self.recovery.check_swim_escape(feet, now);
        if fighting {
            self.pursue(Objective::Defend, "An immediate attacker interrupts work");
            close(player);
            self.last_progress = now;
            self.note("Fighting before gathering");
            return;
        }
        // Reconcile completed crafts before a higher-priority job can keep bypassing them.
        let settling_craft = self.settle_craft(player, stream.local_player_runtime_id(), now);
        self.release_cramped_legacy_refuge(feet, now);
        let armed = count(player, sword) > 0;
        let can_heal = count(player, health::safe_food) > 0
            || player.facts.hunger().is_some_and(|h| {
                u32::from(h.current()) * 10 >= u32::from(h.maximum()).max(1) * 9
            });
        let rest_to_heal = self.health_recovery && can_heal;
        let night_shelter_sprint = !armed && prefer_refuge && self.refuge_near(feet);
        if (escaping || rest_to_heal || night_shelter_sprint)
            && (self.sheltered() || (!route_blocked && !self.recovery.leaving_site()))
            && (if night_shelter_sprint {
                true
            } else if escaping || !armed {
                self.refuge_immediate(feet)
            } else {
                self.refuge_near(feet)
            })
            && self.can_secure_refuge(stream, collisions, player)
        {
            if self.sheltered() && self.nourish(stream, player, now, false) {
                return;
            }
            self.pursue(
                Objective::SecureShelter,
                "Close the available refuge before further exposure",
            );
            self.securing_refuge = true;
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        // Allow eating carried food even while escaping threats so health regeneration & sprint stay online.
        if self.nourish(stream, player, now, escaping) {
            return;
        }
        // A nearby refuge is useful progress even when open ground is unreachable.
        if !escaping
            && !self.recovering()
            && count(player, sword) > 0
            && count(player, |id| id.ends_with("_pickaxe")) > 0
            && count(player, door) > 0
            && !self.refuge_ready(stream, collisions)
            && self.waiting_craft.is_none()
            && player.inventory.ledger().pending_request_count() == 0
        {
            self.pursue(
                Objective::SecureShelter,
                "Build a local refuge with the available supplies",
            );
            self.build_shelter(stream, collisions, player, feet, now);
            if self.shelter.is_some() {
                return;
            }
        }
        // Finish a committed exit before reconsidering the previous refuge;
        // only return to a closed refuge during darkness, storms or health recovery,
        // and never interrupt work already running safely inside the closed refuge.
        if !escaping
            && !self.recovery.leaving_site()
            && self.refuge_ready(stream, collisions)
            && (prefer_refuge || rest_to_heal)
            && (self.refuge_near(feet)
                || (armed && count(player, |id| id.ends_with("_pickaxe")) > 0))
            && !self.in_closed_refuge
        {
            let has_pickaxe = count(player, |id| id.ends_with("_pickaxe")) > 0;
            self.pursue(
                Objective::SecureShelter,
                "Return to the prepared refuge before further work",
            );
            self.securing_refuge = true;
            let fixed_dest = has_pickaxe.then(|| self.shelter.as_ref().unwrap().center());
            if (route_blocked || self.recovering())
                && self.recover_ground(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked,
                    true,
                    None,
                    fixed_dest,
                )
            {
                return;
            }
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        let travelling = travelling_to_work
            || self.tree.is_some()
            || escaping
            || self.status.starts_with("Looking for clear ground")
            || self.status.starts_with("Exploring");
        if self.waiting_craft.is_none()
            && player.inventory.ledger().pending_request_count() == 0
            && player.inventory.ledger().window_kind().is_none()
            && self.recover_ground(
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                travelling,
                retreat_goal,
                None,
            )
        {
            self.pursue(Objective::Escape, "The work route needs a terrain exit");
            close(player);
            return;
        }
        if escaping {
            self.pursue(
                Objective::Escape,
                "Threat avoidance takes priority over supplies",
            );
            if let Some(site) = &mut self.shelter {
                site.resume();
            }
            self.last_progress = now;
            close(player);
            self.note("Evading hostiles before gathering");
            return;
        }
        if player.inventory.ledger().pending_request_count() != 0 {
            self.note("Waiting for server inventory confirmation");
            return;
        }
        if settling_craft {
            return;
        }
        if !self.jobs.recovering_losses() && self.recover_supplies(stream, player, feet, now) {
            return;
        }
        let hold_for_craft =
            player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench)
                || self.ready_to_craft_weapon(player);
        if (!hold_for_craft || crafting::acutely_starving(player))
            && self.forage(stream, collisions, player, feet, now, false)
        {
            return;
        }
        if let Some(message) = self.craft_failure.clone() {
            if now >= self.next_action {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
                if player.inventory.ledger().screen_accepts_gestures()
                    && !player.inventory.ledger().resync_required()
                {
                    self.craft_failure = None;
                    self.note("Inventory recovered; selecting a craftable recipe again");
                    return;
                }
            }
            self.note(&format!("Exploring; equipment paused: {message}"));
            return;
        }
        if self
            .shelter
            .as_ref()
            .is_some_and(|s| s.dimension != stream.current_dimension())
        {
            self.shelter = None;
            self.table = None;
        }
        if self
            .table_dimension
            .is_some_and(|d| d != stream.current_dimension())
        {
            self.table = None;
            self.table_dimension = None;
        }
        if let Some(table) = self.table {
            if let Some(id) = terrain::identifier(stream, collisions, table) {
                if id != "minecraft:crafting_table" && now >= self.next_action {
                    self.table = None;
                }
            }
        }
        self.local_table(stream, collisions, feet, now);
        let stock = [
            count(player, log),
            count(player, planks),
            count(player, |id| id == "minecraft:stick"),
            count(player, sword),
            count(player, |id| id.ends_with("_axe")),
            count(player, |id| id.ends_with("_shovel")),
            count(player, |id| id.ends_with("_pickaxe")),
            count(player, door),
            count(player, health::safe_food),
        ];
        if self.stock != stock {
            self.stock = stock;
            tracing::info!(
                logs = stock[0],
                planks = stock[1],
                sticks = stock[2],
                swords = stock[3],
                axes = stock[4],
                shovels = stock[5],
                picks = stock[6],
                doors = stock[7],
                food = stock[8],
                "Confirmed survival supplies"
            );
        }
        let backpack_tool = [
            items(player)
                .filter(|(_, id, _)| sword(id))
                .max_by_key(|(_, id, _)| tool_tier(id))
                .map(|(slot, _, _)| slot),
            items(player)
                .filter(|(_, id, _)| id.ends_with("_pickaxe"))
                .max_by_key(|(_, id, _)| tool_tier(id))
                .map(|(slot, _, _)| slot),
        ]
        .into_iter()
        .flatten()
        .find(|&slot| slot >= protocol::HOTBAR_SLOT_COUNT);
        if let Some(slot) = backpack_tool {
            equip(player, slot, stream.local_player_runtime_id());
            self.note("Keeping primary weapon and tools ready in the hotbar");
            return;
        }
        if self.equip_outfit(stream, player, now) {
            return;
        }
        let refuge = self.refuge_near(feet) && self.refuge_ready(stream, collisions);
        if refuge && (prefer_refuge || rest_to_heal) {
            if self.in_closed_refuge
                && !rest_to_heal
                && self.excavate_interior_while_sheltered(stream, collisions, player, now)
            {
                return;
            }
            self.pursue(
                Objective::Rest,
                "Use the existing refuge during darkness, storms or recovery",
            );
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        let has_pickaxe = count(player, |id| id.ends_with("_pickaxe")) > 0;
        if refuge && has_pickaxe && self.camp_work(stream, collisions, player, feet, now) {
            return;
        }
        if refuge
            && ((armed && has_pickaxe)
                || (count(player, health::safe_food) == 0 && self.health_recovery))
            && self.forage(stream, collisions, player, feet, now, true)
        {
            return;
        }
        if !refuge && self.refuge_near(feet) && self.can_secure_refuge(stream, collisions, player) {
            self.pursue(
                Objective::SecureShelter,
                "Close the prepared refuge with the available door",
            );
            close(player);
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        if !refuge && self.gather_starter(stream, collisions, player, feet, now) {
            return;
        }
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let wanted = if count(player, sword) == 0 {
            self.pursue(Objective::EquipWeapon, "Keep a weapon before extending the camp");
            if iron >= 2 { "minecraft:iron_sword" } else if cobble >= 2 { "minecraft:stone_sword" } else { "minecraft:wooden_sword" }
        } else if count(player, |id| id.ends_with("_pickaxe")) == 0 {
            self.pursue(Objective::ImproveTools, "Prepare a pickaxe before stone excavation");
            if iron >= 3 { "minecraft:iron_pickaxe" } else if cobble >= 3 { "minecraft:stone_pickaxe" } else { "minecraft:wooden_pickaxe" }
        } else if count(player, door) == 0
            && !self.shelter.as_ref().is_some_and(|s| s.has_door(stream, collisions))
        {
            self.pursue(Objective::SecureShelter, "A reusable refuge needs a door");
            "door"
        } else if (refuge
            || self.table.is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0)
            && self.next_outfit_craft(player).is_some()
        {
            self.outfit_objective();
            self.next_outfit_craft(player).unwrap()
        } else if refuge && count(player, |id| id.ends_with("_axe")) == 0 {
            self.pursue(Objective::ImproveTools, "Food and shelter are available; reduce gathering time");
            if cobble >= 3 { "minecraft:stone_axe" } else { "minecraft:wooden_axe" }
        } else if refuge && count(player, |id| id.ends_with("_shovel")) == 0 {
            self.pursue(Objective::ImproveTools, "Keep a tool for soil excavation");
            if cobble >= 1 { "minecraft:stone_shovel" } else { "minecraft:wooden_shovel" }
        } else {
            if refuge {
                self.pursue(
                    Objective::Rest,
                    "Starter supplies are ready; return to the refuge",
                );
            } else {
                self.pursue(
                    Objective::SecureShelter,
                    "Finish a refuge before making extra tools",
                );
            }
            if now >= self.next_action {
                close(player);
                self.build_shelter(stream, collisions, player, feet, now);
            }
            return;
        };
        let workbench_ready = self.table.is_some()
            && player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench)
            && player.inventory.ledger().screen_accepts_gestures();
        if now < self.next_action && !workbench_ready {
            if let Some(table) = self.table {
                self.goal = Some(table.map(|v| v as f32 + 0.5));
            }
            return;
        }
        let logs = count(player, log);
        // A door recipe needs six matching planks; mixed stacks cannot satisfy it.
        let boards = if wanted == "door" {
            items(player)
                .filter(|(_, id, _)| planks(id))
                .map(|(_, id, _)| count(player, |other| other == id))
                .max()
                .unwrap_or(0)
        } else {
            count(player, planks)
        };
        let sticks = count(player, |id| id == "minecraft:stick");
        let tables = count(player, |id| id == "minecraft:crafting_table");
        // Recipe settlement consumes the supplies reserved by the starter stage.
        let need_sticks = if wanted == "door" || outfit::is_wearable(wanted) {
            0
        } else if wanted.ends_with("_sword") {
            1
        } else {
            2
        };
        let table_boards = if tables == 0 && self.table.is_none() { 4 } else { 0 };
        let stick_boards = if sticks < need_sticks { 2 } else { 0 };
        let head_boards = if wanted == "door" || wanted == "minecraft:shield" {
            6
        } else if wanted == "minecraft:wooden_sword" {
            2
        } else if wanted.starts_with("minecraft:wooden_") {
            3
        } else {
            0
        };
        let need_boards = head_boards + stick_boards + table_boards;
        if logs == 0 && boards < need_boards {
            close(player);
            select_tool(player, "_axe");
            self.gather(stream, collisions, feet, now);
            return;
        }
        if boards < need_boards || sticks < need_sticks || (tables == 0 && self.table.is_none()) {
            player
                .inventory
                .ledger_mut()
                .request_personal_open(stream.local_player_runtime_id());
            if !player.inventory.ledger().screen_accepts_gestures() {
                self.note("Opening personal crafting grid");
                return;
            }
            let wanted = if boards < need_boards {
                "planks"
            } else if sticks < need_sticks {
                "minecraft:stick"
            } else {
                "minecraft:crafting_table"
            };
            self.craft(player, wanted, now);
            return;
        }
        if let Some(table) = self.table {
            player.inventory.ledger_mut().request_personal_close();
            if terrain::identifier(stream, collisions, table).is_none() {
                self.goal = Some(table.map(|v| v as f32 + 0.5));
                self.note("Returning to the remembered crafting table to check its state");
                return;
            }
            if terrain::identifier(stream, collisions, table) != Some("minecraft:crafting_table") {
                self.table = None;
                return;
            }
            if player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench) {
                self.table_use_attempts = 0;
                if player.inventory.ledger().screen_accepts_gestures() {
                    self.craft(player, wanted, now);
                } else {
                    self.note("Waiting for crafting-table contents");
                }
                return;
            }
            if self.table_use_attempts >= 10 {
                tracing::warn!(
                    ?table,
                    attempts = self.table_use_attempts,
                    "Crafting table failed to open; abandoning and relocating"
                );
                self.rejected.push((table, now + Duration::from_secs(300)));
                self.table = None;
                self.table_dimension = None;
                self.table_use_attempts = 0;
                return;
            }
            self.goal = Some(table.map(|v| v as f32 + 0.5));
            self.use_block = Some((table, false));
            self.note(&format!("Returning to crafting table for {wanted}"));
            return;
        }
        let slot = items(player)
            .find(|(_, id, _)| *id == "minecraft:crafting_table")
            .map(|(slot, _, _)| slot);
        let Some(slot) = slot else {
            return;
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.next_action = now + Duration::from_millis(200);
            self.note("Moving crafting table into the hotbar");
            return;
        }
        if let Some((ground, destination)) = terrain::placement(stream, collisions, feet) {
            if terrain::identifier(stream, collisions, destination)
                == Some("minecraft:crafting_table")
            {
                self.table = Some(destination);
                self.table_dimension = Some(stream.current_dimension());
                return;
            }
            self.use_block = Some((ground, true));
            self.placing_table = true;
            self.note("Placing crafting table on nearby clear ground");
        } else {
            self.note("Looking for clear ground for the crafting table");
        }
    }

    fn craft(&mut self, player: &mut PlayerState, wanted: &str, now: Duration) {
        let recipe = player
            .inventory
            .book_recipes(false, true, 0, usize::MAX)
            .into_iter()
            .filter(|entry| {
                entry.craftable
                    && player
                        .inventory
                        .ledger()
                        .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                        .is_some_and(|item| {
                            if wanted == "planks" {
                                planks(&item.identifier)
                            } else if wanted == "door" {
                                door(&item.identifier)
                            } else {
                                item.identifier.as_ref() == wanted
                            }
                        })
            })
            .max_by_key(|entry| {
                if wanted != "planks" {
                    return 0;
                }
                player
                    .inventory
                    .ledger()
                    .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                    .map_or(0, |item| count(player, |id| id == item.identifier.as_ref()))
            });
        let Some(recipe) = recipe else {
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
                self.events.push(
                    serde_json::json!({"kind":"craft_requested", "request":request, "output":id}),
                );
                self.waiting_craft = Some(crafting::Craft::new(request, id, before));
                self.next_action = now + Duration::from_millis(500);
                self.note(&format!("Crafting {wanted}"));
            }
            Err(error) => {
                self.next_action = now + Duration::from_secs(5);
                self.events.push(
                    serde_json::json!({"kind":"craft_not_submitted","error":format!("{error:?}")}),
                );
                self.stop(
                    player,
                    &format!("Craft unavailable: {error:?}; recovering inventory"),
                );
            }
        }
    }

    fn gather(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.rejected.retain(|(_, until)| *until > now);
        if let Some(tree) = self.tree {
            if !terrain::identifier(stream, collisions, tree).is_some_and(log) {
                self.tree = None;
                self.pickup = Some((
                    [tree[0] as f32 + 0.5, feet[1], tree[2] as f32 + 0.5],
                    now + Duration::from_secs(20),
                ));
            } else {
                let distance = ((tree[0] as f32 + 0.5 - feet[0]).powi(2)
                    + (tree[1] as f32 + 0.5 - (feet[1] + 1.62)).powi(2)
                    + (tree[2] as f32 + 0.5 - feet[2]).powi(2))
                .sqrt();
                if distance < self.best_distance - 0.4 {
                    self.best_distance = distance;
                    self.last_progress = now;
                } else if now.saturating_sub(self.last_progress) > Duration::from_secs(15) {
                    tracing::info!(
                        ?tree,
                        distance,
                        "Gathering abandoned tree after no approach or harvest progress"
                    );
                    self.rejected.push((tree, now + Duration::from_secs(600)));
                    self.tree = None;
                    let p = feet.map(|v| v.floor() as i32);
                    if terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                        .is_some_and(|id| id.ends_with("_leaves") || log(id))
                    {
                        self.recovery.requested = true;
                    }
                    // Move beyond this bank or cliff before choosing another nearby trunk.
                    self.next_search = now + Duration::from_secs(8);
                }
            }
        }
        if let Some((point, until)) = self.pickup {
            if now < until {
                let mut drops = Vec::new();
                stream.authority().dropped_items_into(0., &mut drops);
                if let Some(drop) = drops
                    .iter()
                    .filter(|d| {
                        d.item.identifier.as_deref().is_some_and(log)
                            && (d.position[0] - point[0]).hypot(d.position[2] - point[2]) < 6.
                            && (d.position[1] - point[1]).abs() < 16.
                    })
                    .min_by(|a, b| {
                        let gap = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                        gap(a.position).total_cmp(&gap(b.position))
                    })
                {
                    self.goal = Some(drop.position);
                    self.note("Collecting observed wood drops before harvesting again");
                    return;
                }
                // Give the server time to announce the drop after removing its block.
                if until.saturating_sub(now) > Duration::from_secs(15) {
                    self.goal = Some(point);
                    self.note("Waiting for the harvested wood drop");
                    return;
                }
            }
            self.pickup = None;
        }
        if self.tree.is_none() && now >= self.next_search {
            self.next_search = now + Duration::from_secs(2);
            self.tree = terrain::tree(stream, collisions, feet, &self.rejected);
            self.best_distance = f32::INFINITY;
            self.last_progress = now;
            if let Some(tree) = self.tree {
                tracing::info!(?tree, ?feet, "Gathering selected tree");
            }
        }
        if let Some(tree) = self.tree {
            let obstruction = terrain::tree_obstruction(stream, collisions, feet, tree);
            let target = obstruction.unwrap_or(tree);
            self.goal = Some(target.map(|v| v as f32 + 0.5));
            self.mine = Some(target);
            self.mine_exact = obstruction.is_some();
            self.note(if obstruction.is_some() {
                "Clearing reachable foliage on the wood-gathering route"
            } else {
                "Approaching a nearby tree"
            });
        } else {
            if let Some((dimension, site)) = self.wood_site {
                if dimension == stream.current_dimension()
                    && (site[0] - feet[0]).hypot(site[2] - feet[2]) > 6.
                {
                    self.goal = Some(site);
                    self.note("Travelling toward a confirmed wood collection area");
                    return;
                }
                self.wood_site = None;
            }
            self.note("Exploring for a reachable tree");
        }
    }

    pub fn used(&mut self, target: [i32; 3], placement: bool, dimension: i32, now: Duration) {
        self.next_action = now + Duration::from_secs(1);
        if placement && self.placing_table {
            self.table = Some([target[0], target[1] + 1, target[2]]);
            self.table_dimension = Some(dimension);
            self.table_use_attempts = 0;
        } else if !placement && self.table == Some(target) {
            self.table_use_attempts = self.table_use_attempts.saturating_add(1);
        }
    }
}

impl Gear {
    pub fn feedback(&self, navigation: &str, progress: Option<u8>) -> String {
        if let Some(percent) = progress {
            return format!(
                "Breaking block: {}% (awaiting server removal)",
                (percent / 10) * 10
            );
        }
        if self.mine.is_some() {
            return if self.digging {
                "Attempting to break block; no mining progress yet".into()
            } else {
                format!(
                    "{} | {}",
                    self.status,
                    navigation.split(" | ").next().unwrap_or(navigation)
                )
            };
        }
        self.status.clone()
    }

    pub fn drive(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        input: &mut super::input::Input,
        eye: [f32; 3],
        rotation: [f32; 2],
        delta: Duration,
        in_water: bool,
    ) {
        if !self.enabled || in_water {
            return;
        }
        let was_digging = self.digging;
        self.digging = false;
        input.attack = Default::default();
        if self.goal.is_none()
            && !matches!(self.objective, Objective::Escape | Objective::Defend)
            && !self.status.starts_with("Exploring")
            && !self.status.starts_with("Looking for clear ground")
        {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.look = [0.; 2];
            input.jump = Default::default();
        }
        let Some(target) = self.mine.or(self.use_block.map(|(p, _)| p)) else {
            return;
        };
        let placing = self.use_block.is_some_and(|(_, p)| p);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let aim = if placing {
            let Some(aim) = terrain::top_face(&world, target) else {
                return;
            };
            aim
        } else {
            terrain::block_center(&world, target)
        };
        let distance = std::array::from_fn::<_, 3, _>(|i| aim[i] - eye[i])
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt();
        if distance > INTERACTION_DISTANCE {
            return;
        }
        let toward = std::array::from_fn::<_, 3, _>(|i| (aim[i] - eye[i]) / distance.max(0.01));
        let visible = world
            .block_interaction_ray_current(
                sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                sim::Vec3::new(toward[0].into(), toward[1].into(), toward[2].into()),
                f64::from(INTERACTION_DISTANCE),
            )
            .ok()
            .flatten()
            .is_some_and(|hit| {
                hit.block_pos == target
                    || (self.use_block.is_some_and(|(_, p)| !p)
                        && hit.block_pos == [target[0], target[1] + 1, target[2]]
                        && terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(door))
                    || (self.mine.is_some()
                        && !self.mine_exact
                        && terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(|id| id.ends_with("_leaves")))
            });
        if !visible {
            return;
        }
        input.movement = [0.; 2];
        input.buttons = Default::default();
        input.jump = Default::default();
        super::observer::steer(input, rotation, eye, aim, delta);
        let (sy, cy) = rotation[1].to_radians().sin_cos();
        let (sp, cp) = rotation[0].to_radians().sin_cos();
        let ray = world
            .block_interaction_ray_current(
                sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                sim::Vec3::new((-sy * cp).into(), (-sp).into(), (cy * cp).into()),
                4.5,
            )
            .ok()
            .flatten();
        let held = self.mine.is_some()
            && ray.is_some_and(|hit| {
                hit.block_pos == target
                    || (!self.mine_exact
                        && terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(|id| id.ends_with("_leaves")))
            });
        input.attack = semantic_input::ActionPhase {
            pressed: held && !was_digging,
            held,
            released: !held && was_digging,
        };
        self.digging = held;
    }
}
