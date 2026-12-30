//! Placement of the player's own fixtures in the adopted house.
//!
//! The spot comes from `home_fixture_spots`. The player walks there, places the
//! block, and counts it as its own only once the server's terrain shows it.
use super::super::drive::{STEP_RADIUS, one_step_away};
use super::super::home::FixtureSpot;
use super::super::{Gear, close, equip, items, terrain};
use super::table::{cell_center, horizontal_dist, is_interactive_ground, overlaps_player};
use super::{
    CraftState, FixturePending, MAX_TABLE_PLACE_ATTEMPTS, TABLE_AIM_TIMEOUT,
    TABLE_PLACE_CONFIRM_TIMEOUT,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

const CHEST: &str = "minecraft:chest";
const FURNACE: &str = "minecraft:furnace";
const TORCH: &str = "minecraft:torch";
/// Campaign sanctuary torch milestone requires two owned indoor torches.
const SANCTUARY_TORCH_TARGET: usize = 2;
const TORCH_ROOM_REACH: i32 = 10;
const TORCH_FIXTURE_REACH: f32 = 12.5;
/// The block still stands this long after the click, so it is not only expected.
const SETTLED: Duration = Duration::from_secs(1);
/// Longest walk to one spot before another one is tried.
const WALK_LIMIT: Duration = Duration::from_secs(20);

#[derive(Clone, Copy)]
enum FixtureTarget {
    AgainstWall,
    BesideTable,
    Torch,
}

impl Gear {
    /// Whether the player still needs a storage chest of its own inside home.
    pub(in crate::play::gear) fn needs_home_chest(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        let has_home = self.home_adopted_now()
            || self.shelter.as_ref().is_some_and(|s| {
                s.dimension == stream.current_dimension() && !s.cavity.is_empty()
            });
        has_home && !self.owned_block_inside_home(stream, collisions, CHEST)
    }

    /// Whether the player still needs a furnace of its own at home.
    pub(super) fn needs_home_furnace(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.home_adopted_now()
            && self.camp.bed_registered
            && !self.camp.owned.iter().any(|(cell, kind)| {
                kind == FURNACE
                    && terrain::identifier(stream, collisions, *cell)
                        .is_none_or(super::smelt::is_furnace_block)
            })
    }

    /// Number of our own sanctuary torches currently standing at home.
    pub(super) fn own_torch_count(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> usize {
        self.camp
            .owned
            .iter()
            .filter(|(cell, kind)| {
                kind == TORCH
                    && terrain::identifier(stream, collisions, *cell).is_none_or(|id| id == TORCH)
            })
            .count()
    }

    /// How many more sanctuary torches need to be placed at home (`0..=2`).
    pub(super) fn home_torches_missing(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> u32 {
        if !self.home_adopted_now() || !self.camp.bed_registered {
            return 0;
        }
        SANCTUARY_TORCH_TARGET.saturating_sub(self.own_torch_count(stream, collisions)) as u32
    }

    /// Free indoor floor spot in the adopted house for one of our own torches,
    /// using `fixture_fits` (clear of bed, doorway, doors, containers and
    /// passages, never breaking blocks) and spacing apart from existing torches.
    pub(super) fn home_torch_spot(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<FixtureSpot> {
        let home = self
            .home_center()
            .filter(|_| self.home_adopted_now() && self.at_home(feet))?;
        let middle = home.map(|v| v.floor() as i32);
        let reach = TORCH_FIXTURE_REACH as i32;
        let existing_torches: Vec<[i32; 3]> = self
            .camp
            .owned
            .iter()
            .filter(|(_, kind)| kind == TORCH)
            .map(|(cell, _)| *cell)
            .collect();
        let is_house_wall = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p).is_some_and(|id| {
                terrain::is_constructed(id)
                    && !is_interactive_ground(id)
                    && !self.own_home_wall(stream, collisions, p)
            })
        };
        let inside_room = |[x, y, z]: [i32; 3]| {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .filter(|&(dx, dz)| {
                    (1..=TORCH_ROOM_REACH)
                        .any(|n| (0..=1).any(|up| is_house_wall([x + dx * n, y + up, z + dz * n])))
                })
                .count()
                >= 3
        };
        let mut best: Option<((u8, u8, u8, i32), FixtureSpot)> = None;
        for dy in -2..=2 {
            for dx in -reach..=reach {
                for dz in -reach..=reach {
                    let cell = [middle[0] + dx, middle[1] + dy, middle[2] + dz];
                    if horizontal_dist(cell_center(cell), home) > TORCH_FIXTURE_REACH
                        || existing_torches.contains(&cell)
                        || !self.fixture_fits(stream, collisions, cell, now)
                        || (self
                            .active_decision
                            .as_ref()
                            .is_some_and(|a| a.choice == "torch_placing")
                            && !matches!(stream.solved_light_at(cell_center(cell)), Some((0, _))))
                        || !inside_room(cell)
                    {
                        continue;
                    }
                    let walls = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                        .into_iter()
                        .filter(|&(wx, wz)| {
                            is_house_wall([cell[0] + wx, cell[1], cell[2] + wz])
                                && is_house_wall([cell[0] + wx, cell[1] + 1, cell[2] + wz])
                        })
                        .count();
                    let touches_utility = (-1..=1).any(|ox| {
                        (-1..=1).any(|oz| {
                            (ox != 0 || oz != 0)
                                && terrain::identifier(
                                    stream,
                                    collisions,
                                    [cell[0] + ox, cell[1], cell[2] + oz],
                                )
                                .is_some_and(is_interactive_ground)
                        })
                    });
                    let too_close_to_torch = existing_torches
                        .iter()
                        .any(|t| horizontal_dist(cell_center(*t), cell_center(cell)) < 3.0);
                    let Some(stand) = terrain::stand_beside(stream, collisions, cell, feet) else {
                        continue;
                    };
                    let key = (
                        u8::from(too_close_to_torch),
                        u8::from(walls == 0),
                        u8::from(touches_utility),
                        (horizontal_dist(feet, stand) * 10.) as i32
                            + (horizontal_dist(cell_center(cell), home) * 4.) as i32,
                    );
                    if best.is_none_or(|(b, _)| key < b) {
                        best = Some((
                            key,
                            FixtureSpot {
                                cell,
                                ground: [cell[0], cell[1] - 1, cell[2]],
                                stand,
                            },
                        ));
                    }
                }
            }
        }
        best.map(|(_, spot)| spot)
    }

    /// Places a carried `block` at home, against a wall or beside the crafting
    /// table. `Ok(true)` once the server's terrain shows it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_place_fixture(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        block: &'static str,
        beside_table: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        let mode = if beside_table {
            FixtureTarget::BesideTable
        } else {
            FixtureTarget::AgainstWall
        };
        self.execute_place_fixture_mode(stream, collisions, player, feet, block, mode, now)
    }

    /// Places one carried `minecraft:torch` indoors at the adopted house.
    /// `Ok(true)` once the server's terrain confirms `"minecraft:torch"`.
    pub(super) fn execute_place_torch(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.execute_place_fixture_mode(
            stream,
            collisions,
            player,
            feet,
            TORCH,
            FixtureTarget::Torch,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_place_fixture_mode(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        block: &'static str,
        mode: FixtureTarget,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if self.craft_state.fixture_pending.is_some() {
            match self.settle_fixture_inner(stream, collisions, player, now, false) {
                Some(true) => {
                    close(player);
                    self.craft_state = CraftState::default();
                    self.note("Fixture placed at home");
                    return Ok(true);
                }
                Some(false) => return Ok(false),
                None => {
                    self.goal = None;
                    self.note("Waiting for server confirmation of the fixture");
                    return Ok(false);
                }
            }
        }
        if let Some(sent_at) = self.craft_state.place_sent_at
            && let Some((cell, _, _)) = self.craft_state.place_target
        {
            let waited = now.saturating_sub(sent_at);
            let standing = terrain::identifier(stream, collisions, cell) == Some(block);
            if standing && waited >= SETTLED {
                self.record_placed_fixture(cell, block, stream.current_dimension());
                close(player);
                self.craft_state = CraftState::default();
                self.note("Fixture placed at home");
                return Ok(true);
            }
            if standing || waited < TABLE_PLACE_CONFIRM_TIMEOUT {
                self.goal = None;
                self.note("Waiting for server confirmation of the fixture");
                return Ok(false);
            }
            return self.next_fixture_spot(player, cell, now);
        }
        // Our own night walls come out before a walk through the house.
        if self.clearing_own_walls(stream, collisions, player, feet) {
            return Ok(false);
        }
        let Some(slot) = items(player)
            .find(|(_, id, _)| *id == block)
            .map(|(slot, _, _)| slot)
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("missing_fixture");
        };
        let lighting = matches!(mode, FixtureTarget::Torch)
            && self
                .active_decision
                .as_ref()
                .is_some_and(|a| a.choice == "torch_placing");
        let target = self
            .craft_state
            .place_target
            .filter(|(cell, _, _)| !lighting && self.fixture_fits(stream, collisions, *cell, now))
            .map(|(cell, ground, stand)| FixtureSpot {
                cell,
                ground,
                stand,
            })
            .or_else(|| {
                let spot = match mode {
                    FixtureTarget::AgainstWall => {
                        self.home_fixture_spots(stream, collisions, feet, now)
                            .against_wall
                    }
                    FixtureTarget::BesideTable => {
                        self.home_fixture_spots(stream, collisions, feet, now)
                            .beside_table
                    }
                    FixtureTarget::Torch if lighting => {
                        self.dark_torch_spot(stream, collisions, feet, now)
                    }
                    FixtureTarget::Torch => self.home_torch_spot(stream, collisions, feet, now),
                };
                tracing::info!(block, ?spot, ?feet, "Home fixture spot chosen");
                spot
            });
        let Some(FixtureSpot {
            cell,
            ground,
            stand,
        }) = target
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("no_fixture_spot");
        };
        self.craft_state.place_target = Some((cell, ground, stand));

        let in_position =
            !overlaps_player(feet, cell) && Self::sees_top(stream, collisions, ground, feet).0;
        if !in_position {
            self.craft_state.aim_wait_since = None;
            let since = *self.craft_state.position_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= WALK_LIMIT {
                return self.next_fixture_spot(player, cell, now);
            }
            if matches!(mode, FixtureTarget::AgainstWall | FixtureTarget::BesideTable)
                && self.stage_room0_entry(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Entering room 0 through the doorway to place our fixture",
                )
            {
                return Ok(false);
            }
            close(player);
            if one_step_away(feet, stand) {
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
                "Pathfind: walking to the fixture spot",
            ) {
                self.goal = Some(stand);
            }
            self.note("Walking to a free spot at home for our fixture");
            return Ok(false);
        }

        self.clear_pathfind_flags();
        self.craft_state.position_wait_since = None;
        self.goal = None;
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.craft_state.aim_wait_since = None;
            self.note("Moving the fixture into the hotbar");
            return Ok(false);
        }
        if now >= self.next_action {
            let since = *self.craft_state.aim_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= TABLE_AIM_TIMEOUT {
                return self.next_fixture_spot(player, cell, now);
            }
            self.use_block = Some((ground, true));
            self.use_face = Some(1);
            self.placing_fixture = Some(block);
            self.note("Placing our own fixture at home");
        }
        Ok(false)
    }

    /// Sets `cell` aside and tries another spot, or fails after a few of them.
    fn next_fixture_spot(
        &mut self,
        player: &mut PlayerState,
        cell: [i32; 3],
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.rejected.push((cell, now + Duration::from_secs(60)));
        self.clear_pathfind_flags();
        self.craft_state.place_target = None;
        self.craft_state.place_sent_at = None;
        self.craft_state.aim_wait_since = None;
        self.craft_state.position_wait_since = None;
        self.craft_state.place_attempts = self.craft_state.place_attempts.saturating_add(1);
        if self.craft_state.place_attempts < MAX_TABLE_PLACE_ATTEMPTS {
            return Ok(false);
        }
        close(player);
        self.craft_state = CraftState::default();
        self.last_chest_mission_at = Some(now);
        Err("fixture_placement_failed")
    }

    /// The movement layer sent the click that places the fixture.
    pub(super) fn fixture_used(&mut self, block: &str, now: Duration) {
        self.craft_state.place_sent_at = Some(now);
        if let Some((cell, ground, _)) = self.craft_state.place_target {
            self.craft_state.fixture_pending = Some(FixturePending {
                block: block.to_owned(),
                cell,
                ground,
                face: self.use_face.unwrap_or(1),
                sent_at: now,
                decision_id: self
                    .active_decision
                    .as_ref()
                    .and_then(|active| active.decision_id.clone()),
            });
        }
        self.events.push(json!({
            "kind": "fixture_place_requested",
            "block": block,
            "position": self.craft_state.place_target.map(|(cell, _, _)| cell),
        }));
    }

    /// Whether a sent fixture placement still waits for terrain to settle it.
    pub(in crate::play) fn fixture_placement_pending(&self) -> bool {
        self.craft_state.fixture_pending.is_some()
    }

    /// Hold a terminal craft record until the placement it sent settles.
    pub(in crate::play) fn hold_fixture_outcome(&mut self, record: serde_json::Value) {
        self.craft_state.held_fixture_outcome = Some(record);
    }

    /// Settle a sent fixture placement from server terrain. This runs after
    /// the craft decision ends, so the record at `fixture_used` is the only
    /// thing the confirmation needs. `Some(true)` means the block stands and
    /// is recorded as ours. `Some(false)` means the confirm window closed
    /// without it. `None` means it is still inside the window.
    pub(in crate::play) fn settle_fixture_placement(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        now: Duration,
    ) -> Option<bool> {
        self.settle_fixture_inner(stream, collisions, player, now, true)
    }

    fn settle_fixture_inner(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        now: Duration,
        finish_active: bool,
    ) -> Option<bool> {
        self.reconcile_lost_chest(stream, collisions);
        let pending = self.craft_state.fixture_pending.clone()?;
        let waited = now.saturating_sub(pending.sent_at);
        let observed = terrain::identifier(stream, collisions, pending.cell);
        if observed == Some(pending.block.as_str()) && waited >= SETTLED {
            self.craft_state.fixture_pending = None;
            self.record_placed_fixture(pending.cell, &pending.block, stream.current_dimension());
            tracing::info!(block = %pending.block, cell = ?pending.cell,
                "Fixture placement confirmed from server terrain");
            self.finish_held_fixture_outcome(player, pending.decision_id.as_deref(), true, finish_active);
            if self.craft_state.place_target.map(|(cell, _, _)| cell) == Some(pending.cell) {
                self.craft_state.place_target = None;
                self.craft_state.place_sent_at = None;
            }
            return Some(true);
        }
        if waited < TABLE_PLACE_CONFIRM_TIMEOUT {
            return None;
        }
        self.craft_state.fixture_pending = None;
        let carried = super::super::count(player, |id| id == pending.block);
        let (reason, detail) = match observed {
            Some(actual) if actual != pending.block => {
                ("wrong_block", serde_json::json!(actual))
            }
            _ if carried > 0 => ("refunded", serde_json::json!(carried)),
            _ => ("not_seen", serde_json::Value::Null),
        };
        self.events.push(json!({
            "kind": "fixture_place_failed",
            "block": pending.block,
            "position": pending.cell,
            "ground": pending.ground,
            "face": pending.face,
            "reason": reason,
            "observed": detail,
        }));
        tracing::info!(block = %pending.block, cell = ?pending.cell, reason,
            "Fixture placement failed to settle from server terrain");
        self.finish_held_fixture_outcome(player, pending.decision_id.as_deref(), false, finish_active);
        if self.craft_state.place_target.map(|(cell, _, _)| cell) == Some(pending.cell) {
            self.craft_state.place_target = None;
            self.craft_state.place_sent_at = None;
        }
        Some(false)
    }

    /// Release a held craft record once its placement settles. A placement
    /// that stands also finishes its still-active craft decision as
    /// succeeded, because that decision only timed out while it waited.
    fn finish_held_fixture_outcome(
        &mut self,
        player: &PlayerState,
        pending_decision: Option<&str>,
        placed: bool,
        finish_active: bool,
    ) {
        if let Some(record) = self.craft_state.held_fixture_outcome.take() {
            self.menu_outcomes.push(record);
            return;
        }
        if !placed || !finish_active {
            return;
        }
        let Some(active) = self.active_decision.clone() else {
            return;
        };
        if active.decision_id.as_deref() != pending_decision {
            return;
        }
        self.active_decision = None;
        let mut done = active;
        done.succeeded = true;
        self.menu_outcomes
            .push(self.decision_record(&done, "succeeded", None, player));
    }

    /// Read the chest target from the Dec 30 click once. The server took the
    /// item with no refund, so a chest block standing there is ours. A loaded
    /// cell with another block, or no block, changes nothing.
    fn reconcile_lost_chest(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) {
        const LOST_CHEST_CELL: [i32; 3] = [-107, 73, -83];
        if self.craft_state.lost_chest_checked || stream.current_dimension() != 0 {
            return;
        }
        if self
            .camp
            .owned
            .iter()
            .any(|(cell, kind)| *cell == LOST_CHEST_CELL && kind == CHEST)
        {
            self.craft_state.lost_chest_checked = true;
            return;
        }
        let Some(observed) = terrain::identifier(stream, collisions, LOST_CHEST_CELL) else {
            return;
        };
        self.craft_state.lost_chest_checked = true;
        if observed == CHEST {
            self.record_placed_fixture(LOST_CHEST_CELL, CHEST, stream.current_dimension());
            self.events.push(json!({
                "kind": "fixture_place_reconciled",
                "block": CHEST,
                "position": LOST_CHEST_CELL,
                "reason": "recorded_target_standing",
            }));
            tracing::info!(cell = ?LOST_CHEST_CELL,
                "Lost chest reconciled from server terrain at the recorded target");
        } else {
            self.events.push(json!({
                "kind": "fixture_place_reconcile_missed",
                "block": CHEST,
                "position": LOST_CHEST_CELL,
                "reason": "recorded_target_not_chest",
                "observed": observed,
            }));
            tracing::info!(cell = ?LOST_CHEST_CELL, observed,
                "Lost chest reconcile found no chest at the recorded target");
        }
    }

    fn record_placed_fixture(&mut self, cell: [i32; 3], block: &str, dimension: i32) {
        self.camp.owned.retain(|(at, kind)| {
            *at != cell
                && !(kind == CHEST && block == CHEST)
                && !(kind == FURNACE && block == FURNACE)
        });
        self.camp.owned.push((cell, block.to_owned()));
        self.last_placed_block = Some((cell, match block {
            CHEST => CHEST,
            FURNACE => FURNACE,
            TORCH => TORCH,
            _ => CHEST,
        }));
        self.events.push(json!({
            "kind": "fixture_placed",
            "block": block,
            "position": cell,
            "dimension": dimension,
        }));
    }
}

impl Gear {
    /// Find an unlit indoor fixture or a natural yard cell clear of other structures.
    pub(in crate::play::gear) fn dark_torch_spot(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<FixtureSpot> {
        let home = self
            .home_center()
            .filter(|_| self.home_adopted_now() && self.at_home(feet))?;
        let dark = |cell| matches!(stream.solved_light_at(cell_center(cell)), Some((0, _)));
        if let Some(spot) = self.home_torch_spot(stream, collisions, feet, now)
            && dark(spot.cell)
        {
            return Some(spot);
        }
        let [x, y, z] = home.map(|v| v.floor() as i32);
        for r in 1_i32..=TORCH_FIXTURE_REACH as i32 {
            for dx in -r..=r {
                for dz in -r..=r {
                    if dx.abs().max(dz.abs()) != r {
                        continue;
                    }
                    for dy in [0, -1, 1, -2, 2] {
                        let cell = [x + dx, y + dy, z + dz];
                        let ground = [x + dx, y + dy - 1, z + dz];
                        if horizontal_dist(cell_center(cell), home) > TORCH_FIXTURE_REACH
                            || !dark(cell)
                            || self.rejected.iter().any(|(p, t)| *p == cell && *t > now)
                            || terrain::identifier(stream, collisions, cell)
                                != Some("minecraft:air")
                            || terrain::identifier(stream, collisions, [x + dx, y + dy + 1, z + dz])
                                != Some("minecraft:air")
                            || !terrain::identifier(stream, collisions, ground)
                                .is_some_and(terrain::natural_solid)
                            || terrain::constructed_near(stream, collisions, cell, 2)
                        {
                            continue;
                        }
                        if let Some(stand) = terrain::stand_beside(stream, collisions, cell, feet) {
                            return Some(FixtureSpot {
                                cell,
                                ground,
                                stand,
                            });
                        }
                    }
                }
            }
        }
        None
    }

    /// Craft missing sticks and torches before waiting for the placed block.
    pub(in crate::play::gear) fn light_home(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &super::ActiveDecision,
        blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        use super::{CraftStep, count};
        if self.craft_state.decision_id != active.decision_id
            || self.craft_state.phase_started.is_none()
        {
            self.craft_state = CraftState {
                decision_id: active.decision_id.clone(),
                phase_started: Some(now),
                ..Default::default()
            };
        }
        if self.craft_state.place_sent_at.is_some()
            || (count(player, |id| id == TORCH) > 0 && self.waiting_craft.is_none())
        {
            return self.execute_place_torch(stream, collisions, player, feet, now);
        }
        let step = if let Some(w) = &self.waiting_craft {
            match w.output.as_str() {
                "minecraft:stick" => CraftStep::Sticks,
                TORCH => CraftStep::Torch,
                _ => return Err("other_craft_pending"),
            }
        } else if count(player, |id| {
            matches!(id, "minecraft:coal" | "minecraft:charcoal")
        }) == 0
        {
            return Err("no_coal_or_charcoal");
        } else if count(player, |id| id == "minecraft:stick") == 0 {
            CraftStep::Sticks
        } else {
            CraftStep::Torch
        };
        self.execute_recipe_craft(stream, collisions, player, feet, step, blocked, now)
            .map(|_| false)
    }
}
