//! Staged home construction uses verified terrain and server-owned inventory.
mod access;
mod exit;
mod garden;
mod portal;
mod sight;
mod stores;
mod supplies;
pub use portal::MonumentPlacement;
use super::{Gear, Objective, close, equip, items, select_tool, terrain};
use serde_json::json;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Camp {
    pub stage: usize,
    pub garden: garden::Garden,
    pub rooms: usize,
    pub owned: Vec<([i32; 3], String)>,
    pub pending_place: Option<([i32; 3], String)>,
    pub(super) table_move: Option<super::shelter::TableMove>,
    /// The blueprint fitted to this home, and the cavity cells it filled.
    pub(super) blueprint: serde_json::Value,
    pub(super) lining: Vec<[i32; 3]>,
    #[serde(skip)]
    pub(super) bank: stores::Bank,
    #[serde(skip)]
    pub pending_since: Option<Duration>,
    pub stored: BTreeMap<String, u32>,
    pub storage_verified: Option<u64>,
    pub blocked: Option<String>,
    #[serde(skip)]
    pub blocked_at: Option<Duration>,
    pub bed_registered: bool,
    /// The bed cell we registered as our spawn, kept for nightly sleep entry.
    pub bed_cell: Option<[i32; 3]>,
    #[serde(skip)]
    pub bed_search_defer_until: Option<Duration>,
    #[serde(skip)]
    pub bed_search_started_at: Option<Duration>,
    #[serde(skip)]
    pub bed_search_goal: Option<[f32; 3]>,
    #[serde(skip)]
    pub bed_search_leg: Option<[f32; 3]>,
    pub second_exit_ready: bool,
    /// Dedicated natural-ground anchor for the hillside monument, persisted so
    /// restarts keep building on the same verified site.
    pub(super) monument_anchor: Option<portal::MonumentAnchor>,
    /// Server-confirmed monument blocks placed at plan cells that were air before.
    pub(super) monument_placements: Vec<portal::MonumentPlacement>,
    #[serde(skip)]
    pub(super) monument: portal::MonumentState,
    #[serde(skip)]
    pub next_action: Duration,
    #[serde(skip)]
    pub deposit_done: bool,
    #[serde(skip)]
    pub store_due: Duration,
    /// Heading, farthest point, and counted sites. Death and a process
    /// restart both reset Survival, so the next walk reads this copy.
    pub(super) expedition: super::shelter::ExpeditionProgress,
}

/// Farthest a camp placement lies from its refuge, in blocks.
const CAMP_REACH: f32 = 64.;

impl Camp {
    /// The registered bed cell to click for sleep. Older saves that only
    /// recorded the registration derive it from the owned placement.
    pub(in crate::play) fn bed_cell(&self) -> Option<[i32; 3]> {
        self.bed_cell.or_else(|| {
            self.owned
                .iter()
                .find(|(_, id)| id == "minecraft:bed")
                .map(|(cell, _)| *cell)
        })
    }
}

impl Gear {
    pub(super) fn excavate_interior_while_sheltered(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        now: Duration,
    ) -> bool {
        if (self.camp.rooms > 0 && self.shelter.as_ref().is_some_and(|s| !s.cavity.is_empty()))
            || !self.refuge_ready(stream, collisions)
            || super::count(player, |id| id.ends_with("_pickaxe")) == 0
            || self.camp.blocked.is_some()
        {
            return false;
        }
        self.pursue(
            Objective::BuildHome,
            "Expand the verified home without opening its enclosure",
        );
        if !self.plan_room(stream, collisions, 0, now) {
            return false;
        }
        if self.excavate_room(stream, collisions, player) {
            return true;
        }
        self.camp.rooms = 1;
        false
    }

    /// Room counts can outlive a change of home. Check the actual plan
    /// before relying on a finished room as a place to put furniture.
    pub(super) fn room_needs_digging(&self, stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries) -> bool {
        self.shelter.as_ref().is_some_and(|site| {
            site.dimension == stream.current_dimension() && !self.home_adopted_now()
                && (site.cavity.is_empty() || site.cavity.iter().any(|p| {
                    !self.camp.owned.iter().any(|(q, _)| q == p) && !self.camp.lining.contains(p)
                        && terrain::identifier(stream, collisions, *p).is_some_and(terrain::natural_solid)
                }))
        })
    }

    /// Executes one tick of Room 0 sanctuary excavation inside our self-built
    /// hillside refuge for a brain `build_shelter` choice.
    ///
    /// Returns `Ok(true)` once all planned Room 0 cavity cells are clear and
    /// `self.camp.rooms` advances to 1, `Ok(false)` while entering or digging,
    /// or `Err(reason)` if the refuge, pickaxe, or planned cavity is blocked.
    pub(super) fn execute_excavate_room0(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Result<bool, &'static str> {
        if self.home_adopted_now() || !self.refuge_ready(stream, collisions) {
            return Err("no_refuge");
        }
        if super::count(player, |id| id.ends_with("_pickaxe")) == 0 {
            return Err("no_pickaxe");
        }
        if self.camp.rooms >= 1 && !self.room_needs_digging(stream, collisions) {
            return Ok(true);
        }
        if self.shelter.as_ref().is_some_and(|s| s.cavity.is_empty())
            && !self.plan_room(stream, collisions, 0, now)
        {
            return Err("room_blocked");
        }
        let inside = self.shelter.as_ref().is_some_and(|site| {
            site.contains(feet) || {
                let cell = feet.map(|v| v.floor() as i32);
                let (d, h, a) = site.local_coords(cell);
                d >= 1 && (0..=2).contains(&h) && a.abs() <= 2
            }
        });
        if !inside {
            self.build_shelter(stream, collisions, player, feet, now);
            self.pursue(
                Objective::BuildHome,
                "Brain choice: enter refuge for Room 0",
            );
            return Ok(false);
        }
        let unfamiliar_in_cavity = self.shelter.as_ref().is_some_and(|site| {
            site.cavity.iter().any(|p| {
                !self.camp.owned.iter().any(|(q, _)| q == p) && !self.camp.lining.contains(p)
                    && !terrain::identifier(stream, collisions, *p).is_some_and(|id| {
                        id == "minecraft:air" || terrain::natural_solid(id) || super::door(id)
                    })
            })
        });
        if unfamiliar_in_cavity {
            let reason = "Planned room contains unknown terrain or an unfamiliar block";
            self.jobs.block(reason);
            self.camp.blocked = Some(reason.into());
            self.note("Room excavation paused; preserving unfamiliar blocks");
            return Err("room_blocked");
        }
        if self.excavate_room(stream, collisions, player) {
            self.pursue(
                Objective::BuildHome,
                "Brain choice: excavate sanctuary Room 0",
            );
            return Ok(false);
        }
        let cells = self.shelter.as_ref().map_or(0, |s| s.cavity.len());
        self.camp.rooms = self.camp.rooms.max(1);
        self.events.push(serde_json::json!({
            "kind": "room_excavated",
            "room": 0,
            "cells": cells,
        }));
        self.refresh_campaign_now(stream, collisions, player, feet, now);
        self.pursue(
            Objective::BuildHome,
            "Brain choice: sanctuary Room 0 complete",
        );
        self.note("Sanctuary Room 0 excavated");
        Ok(true)
    }

    pub(super) fn camp_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.refuge_ready(stream, collisions) {
            return false;
        }
        self.goal = Some(feet);
        if player.inventory.ledger().pending_request_count() != 0 || self.waiting_craft.is_some() {
            return true;
        }
        // A placement far from this refuge was left pending at an earlier
        // camp. Its terrain never loads here, so waiting to verify it walked
        // the bot out of every new refuge toward the old one.
        let former_camp = self.camp.pending_place.as_ref().is_some_and(|(p, _)| {
            self.shelter.as_ref().is_some_and(|site| {
                let center = site.center();
                (p[0] as f32 - center[0]).hypot(p[2] as f32 - center[2]) > CAMP_REACH
            })
        });
        if former_camp {
            self.camp.pending_place = None;
            self.camp.pending_since = None;
        }
        if let Some((p, id)) = self.camp.pending_place.clone() {
            match terrain::identifier(stream, collisions, p) {
                Some(actual)
                    if actual == id
                        || (id == "minecraft:furnace" && actual == "minecraft:lit_furnace") =>
                {
                    if !self.camp.owned.iter().any(|(q, _)| *q == p) {
                        self.camp.owned.push((p, id.clone()));
                    }
                    self.camp.pending_place = None;
                    self.camp.pending_since = None;
                    self.jobs.confirmed();
                    self.events.push(serde_json::json!({"kind":"construction_confirmed","position":p,"block":id}));
                }
                None => {
                    self.goal = Some(p.map(|v| v as f32 + 0.5));
                    self.note("Loading the last placement to verify it");
                    return true;
                }
                _ => {
                    if self
                        .camp
                        .pending_since
                        .is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(6))
                    {
                        self.camp.pending_place = None;
                        self.camp.pending_since = None;
                    }
                }
            }
        }
        if now < self.camp.next_action {
            return true;
        }
        let home_blocked = self.camp.blocked.clone().or_else(|| {
            self.jobs
                .active
                .as_ref()
                .filter(|job| job.objective == "build_home" && job.state == "blocked")
                .map(|job| job.reason.clone())
        });
        if let Some(reason) = home_blocked {
            let newly_blocked = self.camp.blocked.is_none() || self.camp.blocked_at.is_none();
            self.camp.blocked = Some(reason.clone());
            self.camp.blocked_at.get_or_insert(now);
            if newly_blocked {
                self.events
                    .push(serde_json::json!({"kind":"home_blocked","reason":reason}));
            }
            if now.saturating_sub(self.camp.blocked_at.unwrap_or(now)) < Duration::from_secs(180) {
                // Defer to food, tools or rest instead of parking the player.
                return false;
            }
            self.camp.blocked = None;
            self.camp.blocked_at = None;
            if let Some(job) = &mut self.jobs.active {
                if job.objective == "build_home" && job.state == "blocked" {
                    job.state = "active".into();
                }
            }
            self.events
                .push(serde_json::json!({"kind":"home_replan","reason":reason}));
        }
        self.pursue(
            Objective::BuildHome,
            "Expand the verified home without opening its enclosure",
        );
        let needs_room =
            self.camp.rooms == 0 || self.shelter.as_ref().is_some_and(|s| s.cavity.is_empty());
        if needs_room {
            self.camp.rooms = 0;
            if !self.plan_room(stream, collisions, 0, now) {
                return self.shelter.is_some();
            }
            if !self.in_closed_refuge
                && self
                    .shelter
                    .as_ref()
                    .is_some_and(|s| s.closed_door(stream, collisions) && !s.contains(feet))
            {
                self.build_shelter(stream, collisions, player, feet, now);
                return true;
            }
            if self.excavate_room(stream, collisions, player) {
                return true;
            }
            self.camp.rooms = 1;
        }
        let (d_min, d_max, a_min, a_max, _h) = self
            .shelter
            .as_ref()
            .and_then(|s| s.room_bounds())
            .unwrap_or((4, 8, -2, 2, 3));
        if d_min >= 3 {
            let inner = self.shelter.as_ref().unwrap().cell(2, 0, 0);
            if !terrain::identifier(stream, collisions, inner).is_some_and(super::door) {
                let spare_door = items(player)
                    .find(|(_, id, _)| super::door(id))
                    .map(|(_, id, _)| id.to_owned());
                if let Some(id) = spare_door {
                    self.place_owned(stream, collisions, player, inner, feet, &id, now);
                    return true;
                }
            }
        }
        let (table_pos, chest_pos, hearth_fixtures) = {
            let site = self.shelter.as_ref().unwrap();
            // Adapt fixture coordinates to whichever sanctuary footprint fit the hillside,
            // leaving a clear central aisle from the entrance into the chamber.
            let d_mid = (d_min + 1).min(d_max);
            let d_far = (d_min + 2).min(d_max);
            let (row, lights) = super::shelter::Shelter::fixture_sides(a_min, a_max);
            let spot = |cell, kind, taken: &[[i32; 3]]| {
                self.camp_fixture_cell(stream, collisions, cell, kind, taken)
            };
            let chest = spot(site.cell(d_mid, 0, row), "minecraft:chest", &[]);
            let furnace = spot(site.cell(d_far, 0, row), "minecraft:furnace", &[chest]);
            let table = self.camp_table_cell(
                stream,
                collisions,
                site.cell(d_min, 0, row),
                &[chest, furnace],
            );
            let mut taken = vec![chest, furnace];
            taken.extend(table);
            let near = spot(site.cell(d_min, 0, lights), "minecraft:torch", &taken);
            taken.push(near);
            let far = spot(site.cell(d_max, 0, lights), "minecraft:torch", &taken);
            (
                table,
                chest,
                [
                    (furnace, "minecraft:furnace"),
                    (near, "minecraft:torch"),
                    (far, "minecraft:torch"),
                ],
            )
        };
        // Chapter 2: Sanctuary Anchor — workbench, chest, and early Bed Respawn Anchor.
        if let Some(table_pos) = table_pos {
            let table_ready = self
                .camp
                .owned
                .iter()
                .any(|(q, kind)| *q == table_pos && kind == "minecraft:crafting_table")
                && terrain::identifier(stream, collisions, table_pos)
                    == Some("minecraft:crafting_table");
            if table_ready {
                self.table = Some(table_pos);
                self.table_dimension = Some(stream.current_dimension());
            } else {
                self.camp.stage = self.camp.owned.len();
                if !self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "minecraft:crafting_table",
                    1,
                    &mut Vec::new(),
                ) {
                    return true;
                }
                if self.clear_fixture_cell(stream, collisions, player, table_pos) {
                    return true;
                }
                if self.clear_fixture_stand(stream, collisions, player, table_pos) {
                    return true;
                }
                self.place_owned(
                    stream,
                    collisions,
                    player,
                    table_pos,
                    feet,
                    "minecraft:crafting_table",
                    now,
                );
                return true;
            }
        }
        if !self.camp.bed_registered && self.prepare_bed(stream, collisions, player, feet, now) {
            return true;
        }
        if self.ensure_fixture(
            stream,
            collisions,
            player,
            chest_pos,
            "minecraft:chest",
            feet,
            now,
        ) {
            return true;
        }
        // Chapter 3: Tools & Hearth — iron/stone tools, furnace, torches, cooking, and stores.
        let iron = super::count(player, |id| id == "minecraft:iron_ingot")
            + self
                .camp
                .stored
                .get("minecraft:iron_ingot")
                .copied()
                .unwrap_or(0);
        if iron >= 2 {
            for (tool, req) in [("minecraft:iron_sword", 2), ("minecraft:iron_pickaxe", 3)] {
                if iron >= req && super::count(player, |id| id == tool) == 0 {
                    self.pursue(
                        Objective::ImproveTools,
                        "Forge iron weapon and pickaxe for stronger combat and mining",
                    );
                    if !self.ensure_supply(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        tool,
                        1,
                        &mut Vec::new(),
                    ) {
                        return true;
                    }
                }
            }
        }
        let cobble = super::count(player, |id| id == "minecraft:cobblestone")
            + self
                .camp
                .stored
                .get("minecraft:cobblestone")
                .copied()
                .unwrap_or(0);
        if cobble >= 3 {
            for tool in [
                "minecraft:stone_sword",
                "minecraft:stone_pickaxe",
                "minecraft:stone_axe",
            ] {
                let already_better = (tool == "minecraft:stone_sword"
                    && super::count(player, |id| id == "minecraft:iron_sword") > 0)
                    || (tool == "minecraft:stone_pickaxe"
                        && super::count(player, |id| id == "minecraft:iron_pickaxe") > 0);
                if !already_better && super::count(player, |id| id == tool) == 0 {
                    self.pursue(
                        Objective::ImproveTools,
                        "Upgrade to stone weapon and tools for stronger defense and gathering",
                    );
                    if !self.ensure_supply(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        tool,
                        1,
                        &mut Vec::new(),
                    ) {
                        return true;
                    }
                }
            }
        }
        for (p, id) in hearth_fixtures {
            if self.ensure_fixture(stream, collisions, player, p, id, feet, now) {
                return true;
            }
        }
        if self.cook_food(stream, collisions, player, now) {
            return true;
        }
        if self.manage_stores(stream, collisions, player, feet, now) {
            return true;
        }
        // Chapter 4: Signature Outfit — craft armor/shield and hunt nearby cows for leather.
        if let Some(piece) = self.next_outfit_craft(player) {
            self.outfit_objective();
            if !self.ensure_supply(
                stream,
                collisions,
                player,
                feet,
                now,
                piece,
                1,
                &mut Vec::new(),
            ) {
                return true;
            }
        }
        if super::outfit::needs_leather(player)
            && super::count(player, super::sword) > 0
            && self.hunt_cow_for_leather(stream, collisions, player, feet)
        {
            return true;
        }
        // Chapter 5: Hillside Landmark Monument.
        if self.build_portal(stream, collisions, player, feet, now) {
            return true;
        }
        if let Some(summary) = self.portal_summary(stream, collisions)
            && summary.can_place_more
            && super::count(player, |id| {
                id == "minecraft:cobblestone" || super::planks(id) || id == "minecraft:torch"
            }) == 0
        {
            if super::count(player, super::log) > 0 {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
                self.craft(player, "planks", now);
            } else {
                close(player);
                select_tool(player, "_axe");
                self.gather(stream, collisions, player, feet, now);
            }
            return true;
        }
        for item in [
            "minecraft:stone_sword",
            "minecraft:stone_pickaxe",
            "minecraft:wooden_axe",
        ] {
            if self.camp.stored.get(item).copied().unwrap_or(0) == 0 {
                self.pursue(
                    Objective::ImproveTools,
                    "Store a replacement weapon and tools before expansion",
                );
                if self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    item,
                    2,
                    &mut Vec::new(),
                ) {
                    self.camp.deposit_done = false;
                }
                return true;
            }
        }
        if self
            .camp
            .stored
            .iter()
            .filter(|(id, _)| super::health::reserve_food(id))
            .map(|(_, n)| *n)
            .sum::<u32>()
            < 16
            || super::count(player, super::health::reserve_food) < 8
        {
            self.pursue(
                Objective::StockFood,
                "Keep eight carried food portions and sixteen stored",
            );
            if super::count(player, |id| id == "minecraft:wheat") >= 3 {
                let bread = super::count(player, |id| id == "minecraft:bread");
                self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "minecraft:bread",
                    bread + 1,
                    &mut Vec::new(),
                );
                return true;
            }
            if self.cook_food(stream, collisions, player, now) {
                return true;
            }
            if self.tend_garden(stream, collisions, player, feet, now) {
                return true;
            }
            self.forage(stream, collisions, player, feet, now, true, false, false, false);
            return true;
        }
        if self.tend_garden(stream, collisions, player, feet, now) {
            return true;
        }
        if self.camp.rooms < 3 {
            let room = self.camp.rooms;
            if !self.plan_room(stream, collisions, room, now) {
                return true;
            }
            if self.excavate_room(stream, collisions, player) {
                return true;
            }
            self.camp.rooms += 1;
            return true;
        }
        if self.secure_second_exit(stream, collisions, player, feet, now) {
            return true;
        }
        if self.build_portal(stream, collisions, player, feet, now) {
            return true;
        }
        self.pursue(Objective::Rest, "Home rooms and food reserves are ready");
        self.build_shelter(stream, collisions, player, feet, now);
        true
    }

    fn ensure_fixture(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        p: [i32; 3],
        id: &str,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self
            .camp
            .owned
            .iter()
            .any(|(q, kind)| *q == p && kind == id)
            && terrain::identifier(stream, collisions, p).is_some_and(|a| {
                a == id || (id == "minecraft:furnace" && a == "minecraft:lit_furnace")
            })
        {
            return false;
        }
        self.camp.stage = self.camp.owned.len();
        if !self.ensure_supply(
            stream,
            collisions,
            player,
            feet,
            now,
            id,
            1,
            &mut Vec::new(),
        ) {
            return true;
        }
        if self.clear_fixture_cell(stream, collisions, player, p) {
            return true;
        }
        self.place_owned(stream, collisions, player, p, feet, id, now);
        true
    }

    /// A fixture cell the room excavation never cleared (a block at
    /// the planned table or chest spot) left placement reporting
    /// "not confirmed empty" forever. Mine natural solid out of the
    /// cell, but only when the cell is a planned cavity cell: shell
    /// blocks beside the cavity are the enclosure, and clearing one
    /// of those would invalidate the whole site.
    fn clear_fixture_cell(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        p: [i32; 3],
    ) -> bool {
        if self.camp.lining.contains(&p)
            || !self
            .shelter
            .as_ref()
            .is_some_and(|site| site.cavity.contains(&p))
        {
            return false;
        }
        let Some(id) = terrain::identifier(stream, collisions, p) else {
            return false;
        };
        if id == "minecraft:air" || !terrain::natural_solid(id) {
            return false;
        }
        select_tool(
            player,
            if matches!(
                id,
                "minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt"
            ) {
                "_shovel"
            } else {
                "_pickaxe"
            },
        );
        self.mine = Some(p);
        self.mine_exact = true;
        self.goal = Some(p.map(|v| v as f32 + 0.5));
        self.note("Clearing the fixture cell before placement");
        true
    }

    /// Excavate a clear spot beside a fixture cell when the room has none yet.
    /// Only our own planned cavity cells made of wild terrain are ever mined,
    /// so another player's construction is never broken to make a stand.
    fn clear_fixture_stand(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        target: [i32; 3],
    ) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if !site.cavity.contains(&target)
            || terrain::identifier(stream, collisions, target) != Some("minecraft:air")
        {
            return false;
        }
        let next = site
            .cavity
            .iter()
            .filter(|q| {
                q[1] == target[1]
                    && (q[0] - target[0]).abs() + (q[2] - target[2]).abs() == 1
                    && !self.camp.owned.iter().any(|(p, _)| p == *q)
                    && !self.camp.lining.contains(q)
            })
            .filter_map(|q| terrain::identifier(stream, collisions, *q).map(|id| (*q, id)))
            .filter(|(_, id)| terrain::natural_solid(id))
            .min_by_key(|(q, _)| (q[0] - site.mouth[0]).abs() + (q[2] - site.mouth[2]).abs());
        let Some((p, id)) = next else {
            return false;
        };
        select_tool(
            player,
            if matches!(
                id,
                "minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt"
            ) {
                "_shovel"
            } else {
                "_pickaxe"
            },
        );
        self.mine = Some(p);
        self.mine_exact = true;
        self.goal = Some(p.map(|v| v as f32 + 0.5));
        self.note("Clearing a spot inside the refuge to place the fixture");
        true
    }

    fn plan_room(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        index: usize,
        now: Duration,
    ) -> bool {
        let site = self.shelter.as_mut().unwrap();
        if site.rooms_planned > index {
            return true;
        }
        let candidates: Vec<(i32, i32, i32, i32, i32)> = if index == 0 {
            // Start Room 0 with a compact 3x3x3 starter sanctuary (~29 blocks: fits well within a
            // single wooden pickaxe's durability and yields cobblestone for stone tools + furnace),
            // then expand into 5x5x3 vaulted wings on Rooms 1 & 2.
            vec![
                (3, 5, -1, 1, 3),
                (3, 5, -2, 0, 3),
                (3, 5, 0, 2, 3),
                (3, 6, -1, 1, 3),
                (3, 6, -2, 0, 3),
                (3, 6, 0, 2, 3),
                (2, 4, -1, 1, 2),
                (2, 4, -2, 0, 2),
                (2, 4, 0, 2, 2),
                (4, 8, -2, 2, 3),
                (4, 8, -3, 1, 3),
                (4, 8, -1, 3, 3),
            ]
        } else {
            let offset = if index == 1 { -5 } else { 5 };
            vec![
                (3, 7, -2 + offset, 2 + offset, 3),
                (3, 6, -1 + offset, 1 + offset, 3),
            ]
        };
        let mut chosen = None;
        for (d_start, d_end, a_min, a_max, height) in candidates {
            let mut cells = site.cavity.clone();
            // Entry corridor connecting mouth/vestibule to chamber depth.
            for d in 2..d_start {
                for h in 0..2 {
                    cells.push(site.cell(d, h, 0));
                }
            }
            // Side wing corridor for additional rooms.
            if index > 0 {
                let target_a = (a_min + a_max) / 2;
                let link_d = (d_start + d_end) / 2;
                for a in target_a.min(0)..=target_a.max(0) {
                    for h in 0..2 {
                        cells.push(site.cell(link_d, h, a));
                    }
                }
            }
            for d in d_start..=d_end {
                for a in a_min..=a_max {
                    for h in 0..height {
                        cells.push(site.cell(d, h, a));
                    }
                }
            }
            // If shifted laterally so across=0 isn't inside [a_min..=a_max], connect d_start across to 0.
            if index == 0 && !(a_min..=a_max).contains(&0) {
                let near_a = if a_min > 0 { a_min } else { a_max };
                for a in near_a.min(0)..=near_a.max(0) {
                    for h in 0..2 {
                        cells.push(site.cell(d_start, h, a));
                    }
                }
            }
            cells.sort();
            cells.dedup();
            if site.safe_cavity(stream, collisions, &cells) {
                chosen = Some(cells);
                break;
            }
        }
        let Some(cells) = chosen else {
            // If a bare 1x2 starter refuge has no room at all and no placed furnishings yet,
            // relocate to a better expandable surface hillside instead of staying stuck forever.
            if index == 0 && !site.established && self.camp.owned.is_empty() && !self.home_adopted {
                let mouth = site.mouth;
                let dimension = site.dimension;
                self.events.push(serde_json::json!({
                    "kind": "shelter_relocating",
                    "dimension": dimension,
                    "mouth": mouth,
                    "reason": "Legacy refuge cannot fit an interior chamber; seeking an expandable hillside"
                }));
                self.rejected.push((mouth, now + Duration::from_secs(1800)));
                self.shelter = None;
                self.shelter_search = now;
                self.camp.blocked = None;
                self.camp.blocked_at = None;
                self.note("Relocating from cramped hole to an expandable sanctuary hillside");
                return false;
            }
            let reason = "Home expansion blocked: surrounding terrain is unknown, exposed or contains a structure";
            self.jobs.block(reason);
            self.camp.blocked = Some(reason.into());
            self.note(reason);
            return false;
        };
        site.cavity = cells;
        site.rooms_planned = index + 1;
        self.events.push(
            serde_json::json!({"kind":"room_planned","room":index,"cells":site.cavity.len()}),
        );
        true
    }

    fn excavate_room(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
    ) -> bool {
        let site = self.shelter.as_ref().unwrap();
        if site.cavity.iter().any(|p| {
            if self.camp.owned.iter().any(|(q, _)| q == p) || self.camp.lining.contains(p) {
                return false;
            }
            !terrain::identifier(stream, collisions, *p).is_some_and(|id| {
                id == "minecraft:air" || terrain::natural_solid(id) || super::door(id)
            })
        }) {
            self.jobs
                .block("Planned room contains unknown terrain or an unfamiliar block");
            self.note("Room excavation paused; preserving unfamiliar blocks");
            return true;
        }
        let next = site
            .cavity
            .iter()
            .filter(|p| !self.camp.owned.iter().any(|(q, _)| q == *p) && !self.camp.lining.contains(p))
            .filter_map(|p| {
                terrain::identifier(stream, collisions, *p)
                    .filter(|id| terrain::natural_solid(id))
                    .map(|id| (*p, id))
            })
            .min_by_key(|(p, _)| {
                (
                    (p[0] - site.mouth[0]).abs() + (p[2] - site.mouth[2]).abs(),
                    (p[1] - site.mouth[1] - 1).abs(),
                )
            });
        if let Some((p, id)) = next {
            select_tool(
                player,
                if matches!(
                    id,
                    "minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt"
                ) {
                    "_shovel"
                } else {
                    "_pickaxe"
                },
            );
            self.mine = Some(p);
            self.mine_exact = true;
            self.goal = Some(p.map(|v| v as f32 + 0.5));
            self.note("Excavating planned home room; preserving its outer shell");
            return true;
        }
        false
    }

    pub(super) fn place_owned(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        p: [i32; 3],
        feet: [f32; 3],
        id: &str,
        now: Duration,
    ) {
        // "Inside" must cover the whole planned room, not just the narrow vestibule:
        // `contains` only checks the center and cavity cells, so a player working
        // deeper in an unexcavated chamber read as outside and placement routed
        // back into the closed door. Depth at or past the mouth is the real test.
        let inside = self.shelter.as_ref().is_some_and(|site| {
            let cell = feet.map(|v| v.floor() as i32);
            let (d, h, a) = site.local_coords(cell);
            d >= 0 && (0..=2).contains(&h) && (a.abs() <= 3 || site.cavity.contains(&cell))
        });
        let interior = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.cavity.contains(&p) || p == site.cell(2, 0, 0));
        if interior && !inside {
            // From outside a closed refuge the cell is reachable only through
            // the door: the walker would circle the hill looking for another way in.
            if self
                .shelter
                .as_ref()
                .is_some_and(|site| site.has_door(stream, collisions))
            {
                self.build_shelter(stream, collisions, player, feet, now);
                return;
            }
            self.goal = Some([p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5]);
            self.note("Waiting to be inside the refuge before placing");
            return;
        }
        let actual = terrain::identifier(stream, collisions, p);
        if actual != Some("minecraft:air") {
            self.jobs.block("Placement target is not confirmed empty");
            self.note("Waiting for a clear construction cell");
            return;
        }
        let slot = items(player)
            .find(|(_, name, _)| *name == id)
            .map(|(s, _, _)| s);
        let Some(slot) = slot else {
            return;
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.note("Preparing construction item");
            return;
        }
        let ground = [p[0], p[1] - 1, p[2]];
        // Stand beside `p` rather than on top of it so the player's hitbox never blocks solid placement.
        // `stand_beside` can fail for an interior cell while the surrounding room is still being
        // excavated, so accept a confirmed-clear cavity cell next to `p` as the stand when the
        // player is already inside. Both the cell and the stand stay inside our own refuge.
        let interior_stand = self.shelter.as_ref().and_then(|site| {
            if !inside {
                return None;
            }
            site.cavity
                .iter()
                .filter(|q| **q != p)
                .filter(|q| {
                    q[1] == p[1]
                        && (q[0] - p[0]).abs() + (q[2] - p[2]).abs() >= 1
                        && (q[0] - p[0]).abs() + (q[2] - p[2]).abs() <= 2
                        && terrain::identifier(stream, collisions, **q) == Some("minecraft:air")
                })
                .map(|q| [q[0] as f32 + 0.5, q[1] as f32, q[2] as f32 + 0.5])
                .min_by(|a, b| {
                    let da = (a[0] - feet[0]).hypot(a[2] - feet[2]);
                    let db = (b[0] - feet[0]).hypot(b[2] - feet[2]);
                    da.total_cmp(&db)
                })
        });
        let stand = interior_stand
            .or_else(|| terrain::stand_beside(stream, collisions, p, feet))
            .unwrap_or_else(|| [p[0] as f32 + 1.5, p[1] as f32, p[2] as f32 + 0.5]);
        let horizontal = (feet[0] - (p[0] as f32 + 0.5)).hypot(feet[2] - (p[2] as f32 + 0.5));
        let stand_gap = (feet[0] - stand[0]).hypot(feet[2] - stand[2]);
        let stand_dy = (feet[1] - stand[1]).abs();
        self.goal = Some(stand);
        if horizontal < 0.95 || horizontal > 3.5 || (stand_dy > 0.6 && stand_gap > 0.5) {
            self.note(&format!(
                "Stepping into position to place {}",
                id.trim_start_matches("minecraft:")
            ));
            return;
        }
        // The click only goes out when the aim meets the support's top face.
        if interior && self.restore_view(stream, collisions, player, p, feet, id) {
            return;
        }
        self.use_block = Some((ground, true));
        self.camp.pending_place = Some((p, id.into()));
        self.camp.pending_since = Some(now);
        self.camp.next_action = now + Duration::from_millis(300);
        self.note(&format!(
            "Placing {} in the home",
            id.trim_start_matches("minecraft:")
        ));
    }
}

impl Gear {
    /// Returns `true` when actively working on crafting/placing/registering the bed,
    /// or `false` when already registered or no wool/sheep are currently available (skipping without blocking).
    fn prepare_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let site = self.shelter.as_ref().unwrap();
        let (_, d_max, a_min, a_max, _) = site.room_bounds().unwrap_or((3, 5, -1, 1, 3));
        // Keep the bed a cell back from the far wall: its second cell lies
        // in the same cavity row, so a room at least three deep holds both.
        let d = (d_max - 1).max(2);
        let a = (a_min + a_max) / 2;
        let p = self.camp_bed_cell(stream, collisions, site.cell(d, 0, a));
        let (d, _, a) = site.local_coords(p);
        let neighbours = [
            site.cell(d.saturating_sub(1), 0, a),
            site.cell(d + 1, 0, a),
            site.cell(d, 0, a - 1),
            site.cell(d, 0, a + 1),
        ];
        let bed_at =
            |q: [i32; 3]| terrain::identifier(stream, collisions, q) == Some("minecraft:bed");
        // Both halves of a Bedrock bed share the identifier; confirm the
        // companion cell too before treating the placement as complete.
        let placed = bed_at(p) && neighbours.iter().copied().any(bed_at);
        if !placed {
            if self.camp.bed_search_defer_until.is_some_and(|until| now >= until) {
                self.camp.bed_search_defer_until = None;
                self.camp.bed_search_started_at = None;
                self.camp.bed_search_goal = None;
                self.camp.bed_search_leg = None;
            }
            let has_bed =
                super::count(player, |id| id.ends_with("_bed") || id == "minecraft:bed") > 0;
            // The recipe needs three of one colour, not three mixed colours.
            let has_wool = super::health::wool_of_one_colour(player) >= 3;
            if has_bed || has_wool {
                self.camp.bed_search_defer_until = None;
                self.camp.bed_search_started_at = None;
                self.camp.bed_search_goal = None;
                self.camp.bed_search_leg = None;
            } else {
                if self.camp.bed_search_defer_until.is_some() {
                    return false;
                }
                if self.health_fraction.is_some_and(|h| h < 0.5) {
                    return false;
                }
                let sheep_near = stream.authority().remote_actors().any(|actor| {
                    super::health::prey(actor)
                        && matches!(&actor.kind, protocol::ActorKind::Entity { identifier } if identifier.as_ref() == "minecraft:sheep")
                        && (actor.position[0] - feet[0]).hypot(actor.position[2] - feet[2]) < 32.
                        && super::health::open_ground(stream, collisions, actor.position)
                });
                if !sheep_near {
                    return self.bed_search_leg(stream, collisions, player, feet, now);
                }
            }
            // A bed takes two horizontal cells; place only where a clear
            // cavity neighbour can hold its second half.
            let companion = neighbours.iter().copied().find(|q| {
                site.cavity.contains(q)
                    && terrain::identifier(stream, collisions, *q) == Some("minecraft:air")
            });
            if companion.is_none() {
                return false;
            }
            if !self.ensure_supply(
                stream,
                collisions,
                player,
                feet,
                now,
                "minecraft:bed",
                1,
                &mut Vec::new(),
            ) {
                return true;
            }
            self.place_owned(stream, collisions, player, p, feet, "minecraft:bed", now);
            return true;
        }
        if stream.authority().personal_spawn().is_some_and(|(d, q)| {
            d == stream.current_dimension()
                && (q[0] - p[0]).abs() <= 1
                && (q[1] - p[1]).abs() <= 1
                && (q[2] - p[2]).abs() <= 1
        }) {
            let old = json!({"bed": self.camp.bed_cell, "registered": self.camp.bed_registered});
            self.camp.bed_cell = Some(p);
            self.camp.bed_registered = true;
            self.home_bed_diagnostic(
                "bed_registered",
                old,
                json!({"bed": p, "registered": true}),
                "camp_spawn_confirmed",
                Some(feet),
                now,
            );
            return false;
        }
        self.goal = Some(p.map(|v| v as f32 + 0.5));
        self.use_block = Some((p, false));
        self.note("Registering the home bed; waiting for server spawn confirmation");
        true
    }
}
