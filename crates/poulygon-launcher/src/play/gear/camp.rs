//! Staged home construction uses verified terrain and server-owned inventory.
mod access;
mod exit;
mod garden;
mod stores;
mod supplies;
use super::{Gear, Objective, close, equip, items, select_tool, terrain};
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
    pub stored: BTreeMap<String, u32>,
    pub storage_verified: Option<u64>,
    pub blocked: Option<String>,
    #[serde(skip)]
    pub blocked_at: Option<Duration>,
    pub bed_registered: bool,
    pub second_exit_ready: bool,
    #[serde(skip)]
    pub next_action: Duration,
    #[serde(skip)]
    pub deposit_done: bool,
    #[serde(skip)]
    pub store_due: Duration,
}

impl Gear {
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
                    self.jobs.confirmed();
                    self.events.push(serde_json::json!({"kind":"construction_confirmed","position":p,"block":id}));
                }
                None => {
                    self.goal = Some(p.map(|v| v as f32 + 0.5));
                    self.note("Loading the last placement to verify it");
                    return true;
                }
                _ => {}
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
            if now.saturating_sub(self.camp.blocked_at.unwrap_or(now))
                < Duration::from_secs(180)
            {
                self.note(&reason);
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
        if self.camp.rooms == 0 {
            if !self.plan_room(stream, collisions, 0) {
                return true;
            }
            if self.excavate_room(stream, collisions, player) {
                return true;
            }
            self.camp.rooms = 1;
        }
        let inner = self.shelter.as_ref().unwrap().cell(2, 0, 0);
        if !terrain::identifier(stream, collisions, inner).is_some_and(super::door) {
            let id = items(player)
                .find(|(_, id, _)| super::door(id))
                .map(|(_, id, _)| id.to_owned());
            let Some(id) = id else {
                self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "minecraft:oak_door",
                    1,
                    &mut Vec::new(),
                );
                return true;
            };
            self.place_owned(stream, collisions, player, inner, &id, now);
            return true;
        }
        let site = self.shelter.as_ref().unwrap();
        // Leave a central aisle clear between the vestibule and the room.
        let fixtures = [
            (site.cell(4, 0, -2), "minecraft:crafting_table"),
            (site.cell(5, 0, -2), "minecraft:chest"),
            (site.cell(6, 0, -2), "minecraft:furnace"),
            (site.cell(5, 0, 2), "minecraft:torch"),
            (site.cell(7, 0, 2), "minecraft:torch"),
        ];
        for (p, id) in fixtures {
            if self
                .camp
                .owned
                .iter()
                .any(|(q, kind)| *q == p && kind == id)
                && terrain::identifier(stream, collisions, p).is_some_and(|a| {
                    a == id || (id == "minecraft:furnace" && a == "minecraft:lit_furnace")
                })
            {
                if id == "minecraft:crafting_table" {
                    self.table = Some(p);
                    self.table_dimension = Some(stream.current_dimension());
                }
                continue;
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
            self.place_owned(stream, collisions, player, p, id, now);
            return true;
        }
        if self.manage_stores(stream, collisions, player, feet, now) {
            return true;
        }
        for item in [
            "minecraft:wooden_sword",
            "minecraft:wooden_pickaxe",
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
            self.forage(stream, collisions, player, feet, now, true);
            return true;
        }
        if !self.prepare_bed(stream, collisions, player, feet, now)
            && !self
                .jobs
                .active
                .as_ref()
                .is_some_and(|j| j.state == "blocked")
        {
            return true;
        }
        if self.tend_garden(stream, collisions, player, feet, now) {
            return true;
        }
        if self.camp.rooms < 3 {
            let room = self.camp.rooms;
            if !self.plan_room(stream, collisions, room) {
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
        self.pursue(Objective::Rest, "Home rooms and food reserves are ready");
        self.build_shelter(stream, collisions, player, feet, now);
        true
    }

    fn plan_room(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        index: usize,
    ) -> bool {
        let site = self.shelter.as_mut().unwrap();
        if site.rooms_planned > index {
            return true;
        }
        let mut cells = site.cavity.clone();
        let offset = match index {
            0 => 0,
            1 => -7,
            _ => 7,
        };
        for d in 2..=3 {
            for h in 0..2 {
                cells.push(site.cell(d, h, 0));
            }
        }
        if index > 0 {
            for a in offset.min(0)..=offset.max(0) {
                for h in 0..2 {
                    cells.push(site.cell(6, h, a));
                }
            }
        }
        for d in 4..=8 {
            for a in -2..=2 {
                for h in 0..3 {
                    cells.push(site.cell(d, h, a + offset));
                }
            }
        }
        cells.sort();
        cells.dedup();
        if !site.safe_cavity(stream, collisions, &cells) {
            let reason = "Home expansion blocked: surrounding terrain is unknown, exposed or contains a structure";
            self.jobs.block(reason);
            self.camp.blocked = Some(reason.into());
            self.note(reason);
            return false;
        }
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
            if self.camp.owned.iter().any(|(q, _)| q == p) {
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
            .filter(|p| !self.camp.owned.iter().any(|(q, _)| q == *p))
            .filter_map(|p| {
                terrain::identifier(stream, collisions, *p)
                    .filter(|id| terrain::natural_solid(id))
                    .map(|id| (*p, id))
            })
            .min_by_key(|(p, _)| (p[0] - site.mouth[0]).abs() + (p[2] - site.mouth[2]).abs());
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

    fn place_owned(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        p: [i32; 3],
        id: &str,
        now: Duration,
    ) {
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
        close(player);
        if !equip(player, slot) {
            self.note("Preparing construction item");
            return;
        }
        let ground = [p[0], p[1] - 1, p[2]];
        self.goal = Some(ground.map(|v| v as f32 + 0.5));
        self.use_block = Some((ground, true));
        self.camp.pending_place = Some((p, id.into()));
        self.camp.next_action = now + Duration::from_millis(300);
        self.note(&format!(
            "Placing {} in the home",
            id.trim_start_matches("minecraft:")
        ));
    }
}

impl Gear {
    fn prepare_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let p = self.shelter.as_ref().unwrap().cell(7, 0, 0);
        if terrain::identifier(stream, collisions, p) != Some("minecraft:bed") {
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
                return false;
            }
            self.place_owned(stream, collisions, player, p, "minecraft:bed", now);
            return false;
        }
        if stream.authority().personal_spawn().is_some_and(|(d, q)| {
            d == stream.current_dimension()
                && (q[0] - p[0]).abs() <= 1
                && (q[1] - p[1]).abs() <= 1
                && (q[2] - p[2]).abs() <= 1
        }) {
            self.camp.bed_registered = true;
            return true;
        }
        self.goal = Some(p.map(|v| v as f32 + 0.5));
        self.use_block = Some((p, false));
        self.note("Registering the home bed; waiting for server spawn confirmation");
        false
    }
}
