//! Two-block bed placement inside our home and respawn registration.
use super::super::crafting::is_bed;
use super::super::crafting::table::{
    can_interact_block, cell_center, horizontal_dist, is_interactive_ground, overlaps_player,
    replaceable_for_table, stand_near_block,
};
use super::super::drive::{STEP_RADIUS, one_step_away};
use super::super::menu::{ActiveDecision, MenuState, inventory_snapshot};
use super::super::{Gear, Objective, close, count, door, equip, health, items, planks, terrain};
use super::{
    BED_AIM_TIMEOUT, BED_APPROACH_STALL_TIMEOUT, BED_POSITION_STALL_TIMEOUT, BedOffer,
    CARDINAL_DIRS, HOME_BED_DIST, HOME_BED_DY, classify_bed_refusal, is_bed_block,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::time::Duration;

const BED_PLACE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const BED_REGISTER_CONFIRM_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BED_PLACE_ATTEMPTS: u8 = 3;
const MAX_BED_REGISTER_ATTEMPTS: u8 = 4;

/// True when standing at `feet` and aiming at `foot` aligns horizontally with the
/// cardinal direction `foot -> head`, so Bedrock's facing quantization puts the
/// bed's head half into `head`.
fn facing_aligns_for_bed(feet: [f32; 3], foot: [i32; 3], head: [i32; 3]) -> bool {
    let dx = (head[0] - foot[0]) as f32;
    let dz = (head[2] - foot[2]) as f32;
    let vx = foot[0] as f32 + 0.5 - feet[0];
    let vz = foot[2] as f32 + 0.5 - feet[2];
    let parallel = vx * dx + vz * dz;
    let perp = (vx * dz - vz * dx).abs();
    parallel > 0.35 && parallel > perp * 1.4
}

/// True when `cell` sits in a narrow wall opening (solid/constructed blocks on two
/// opposite horizontal sides) that placing a bed would block.
fn is_opening_cell(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> bool {
    let solid_wall = |p: [i32; 3]| {
        terrain::identifier(stream, collisions, p)
            .is_some_and(|id| terrain::is_constructed(id) || terrain::natural_solid(id))
    };
    let ew = solid_wall([cell[0] + 1, cell[1], cell[2]])
        && solid_wall([cell[0] - 1, cell[1], cell[2]]);
    let ns = solid_wall([cell[0], cell[1], cell[2] + 1])
        && solid_wall([cell[0], cell[1], cell[2] - 1]);
    ew || ns
}

/// True when an air neighbor beside `cell` drops off a ledge (no solid floor
/// at `y - 1` or `y - 2`). A solid wall beside `cell` is not a cliff.
fn touches_cliff_drop(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    world: &sim::PaletteWorld<'_>,
    cell: [i32; 3],
) -> bool {
    for [dx, dz] in CARDINAL_DIRS {
        let side = [cell[0] + dx, cell[1], cell[2] + dz];
        if world.is_air(side) != Ok(true) {
            continue;
        }
        let below1 = [side[0], side[1] - 1, side[2]];
        let below2 = [side[0], side[1] - 2, side[2]];
        if terrain::top_face(world, below1).is_none()
            && terrain::top_face(world, below2).is_none()
            && terrain::identifier(stream, collisions, below1).is_some()
        {
            return true;
        }
    }
    false
}

/// True when server `personal_spawn` confirms our bed in the current dimension.
pub(super) fn spawn_matches_bed(stream: &WorldStream, halves: &[[i32; 3]]) -> Option<[i32; 3]> {
    let (dim, spawn) = stream.authority().personal_spawn()?;
    if dim != stream.current_dimension()
        || spawn[0] == i32::MIN
        || spawn[1] == i32::MIN
        || spawn[2] == i32::MIN
    {
        return None;
    }
    halves
        .iter()
        .any(|cell| {
            (spawn[0] - cell[0]).abs() <= 2
                && (spawn[1] - cell[1]).abs() <= 2
                && (spawn[2] - cell[2]).abs() <= 2
        })
        .then_some(spawn)
}

impl Gear {
    fn record_placed_bed(
        &mut self,
        foot: [i32; 3],
        companion: Option<[i32; 3]>,
        dimension: i32,
        feet: [f32; 3],
        now: Duration,
    ) {
        let old = self.camp.bed_cell.map(|cell| json!(cell)).unwrap_or(Value::Null);
        self.camp.bed_cell = Some(foot);
        self.last_placed_block = Some((foot, "minecraft:bed"));
        for cell in std::iter::once(foot).chain(companion) {
            if !self
                .camp
                .owned
                .iter()
                .any(|(c, kind)| *c == cell && is_bed(kind))
            {
                self.camp.owned.push((cell, "minecraft:bed".to_owned()));
            }
        }
        self.events.push(json!({
            "kind": "bed_placed",
            "foot": foot,
            "head": companion,
            "dimension": dimension,
        }));
        self.home_bed_diagnostic(
            "bed_placed",
            old,
            json!({"bed": foot, "head": companion, "dimension": dimension}),
            "server_confirmed_placement",
            Some(feet),
            now,
        );
    }

    pub(super) fn place_bed_refusal_reason(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<&'static str> {
        if self.camp.bed_registered {
            return Some("already_registered");
        }
        if stream.current_dimension() != 0 {
            return Some("wrong_dimension");
        }
        let Some(home) = self.craft_home_anchor(state.home) else {
            return Some("no_home");
        };
        if let Some(bed) = self.camp.bed_cell()
            && is_bed_block(stream, collisions, bed) != Some(false)
        {
            return None;
        }
        if count(player, is_bed) == 0 {
            return Some("missing_bed");
        }
        let room_ready = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.room_clear(stream, collisions) && !site.cavity.is_empty());
        if !self.home_adopted_now() {
            if !self.home_ready_for_return() && !room_ready {
                return Some("no_refuge");
            }
            if self.room_needs_digging(stream, collisions)
                && count(player, |id| id.ends_with("_pickaxe")) > 0
                && self.camp.blocked.is_none()
            {
                return None;
            }
        }
        if self.at_home(feet)
            && horizontal_dist(feet, home) <= HOME_BED_DIST
            && (feet[1] - home[1]).abs() <= HOME_BED_DY
            && self
                .find_bed_placement(stream, collisions, feet, home, now)
                .is_none()
        {
            return Some("no_bed_placement_spot");
        }
        None
    }

    /// Honest precondition check for offering `"place_bed"` in the behavior menu.
    pub(in crate::play::gear) fn place_bed_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<BedOffer> {
        let refusal = self.place_bed_refusal_reason(stream, collisions, player, feet, state, now);
        if self
            .active_decision
            .as_ref()
            .is_some_and(|a| a.choice == "place_bed")
            && refusal.is_none()
        {
            let goal = self
                .camp
                .bed_cell()
                .map(cell_center)
                .or_else(|| self.craft_home_anchor(state.home));
            return Some(BedOffer {
                reason: "Place and register our bed inside our home",
                goal,
            });
        }
        if refusal.is_some() {
            return None;
        }
        if let Some(bed) = self.camp.bed_cell()
            && is_bed_block(stream, collisions, bed) != Some(false)
        {
            return Some(BedOffer {
                reason: "Use our placed bed to set the respawn point",
                goal: Some(cell_center(bed)),
            });
        }
        let home = self.craft_home_anchor(state.home)?;
        let goal = if self.at_home(feet)
            && horizontal_dist(feet, home) <= HOME_BED_DIST
            && (feet[1] - home[1]).abs() <= HOME_BED_DY
        {
            self.find_bed_placement(stream, collisions, feet, home, now)
                .map(|(_, _, _, stand)| stand)
                .or(Some(home))
        } else {
            Some(home)
        };
        Some(BedOffer {
            reason: "Place carried bed inside our home and set respawn",
            goal,
        })
    }

    pub(in crate::play::gear) fn auto_bed_mission(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.camp.bed_registered
            || self.camp.bed_cell().is_some()
            || self
                .last_bed_mission_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(30))
        {
            return;
        }
        if let Some(active) = self.active_decision.as_ref()
            && matches!(
                active.choice.as_str(),
                "sleep_in_bed" | "rest" | "flee" | "fight" | "place_bed" | "craft"
            )
        {
            return;
        }
        let has_bed = count(player, is_bed) > 0;
        let wool = super::super::health::wool_of_one_colour(player);
        let planks = count(player, super::super::planks);
        let boards = planks + count(player, super::super::log) * 4;
        let has_table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        let needed_planks = if has_table { 3 } else { 7 };
        let (choice, params, reason) = if has_bed {
            let Some(home) = self.craft_home_anchor(self.menu_state.home) else {
                return;
            };
            if !self.at_home(feet)
                || horizontal_dist(feet, home) > HOME_BED_DIST
                || (feet[1] - home[1]).abs() > HOME_BED_DY
            {
                return;
            }
            ("place_bed", std::collections::BTreeMap::new(), "carried bed at home")
        } else if wool >= 3 && planks >= needed_planks {
            let mut params = std::collections::BTreeMap::new();
            params.insert("item".to_owned(), json!("minecraft:bed"));
            ("craft", params, "wool and planks ready")
        } else if wool >= 3 && boards >= needed_planks {
            let mut params = std::collections::BTreeMap::new();
            params.insert("item".to_owned(), json!("minecraft:planks"));
            ("craft", params, "wool and a log ready for bed planks")
        } else {
            return;
        };
        let preempted = self
            .active_decision
            .as_ref()
            .map(|active| active.choice.clone());
        let timeout =
            super::super::menu::timeout_for(choice, &params, &self.menu_state, feet, player);
        self.last_bed_mission_at = Some(now);
        self.active_decision = Some(ActiveDecision {
            choice: choice.to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: super::super::super::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player.facts.hunger().map(|h| {
                f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
            }),
            before_inventory: super::super::menu::inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
        if let Some(from) = preempted {
            self.home_bed_diagnostic(
                "bed_craft_preempt",
                serde_json::Value::Null,
                json!({"from": from, "choice": choice, "wool": wool, "planks": planks, "source": "inventory"}),
                "bed_materials_ready",
                Some(feet),
                now,
            );
        }
        self.home_bed_diagnostic(
            "bed_mission_started",
            serde_json::Value::Null,
            json!({"choice": choice, "wool": wool, "planks": planks}),
            reason,
            Some(feet),
            now,
        );
    }

    pub(in crate::play::gear) fn log_bed_trip_priority(&mut self, feet: [f32; 3], now: Duration) {
        if self
            .last_bed_trip_log
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(60))
        {
            return;
        }
        self.last_bed_trip_log = Some(now);
        self.home_bed_diagnostic(
            "bed_trip_priority",
            serde_json::Value::Null,
            json!({"choice": "place_bed", "bed_held": true}),
            "carried_bed_first",
            Some(feet),
            now,
        );
    }

    fn mark_bed_for_stash(&mut self, now: Duration, feet: [f32; 3], reason: &str) {
        if self.bed_stash_until.is_none_or(|until| now >= until) {
            self.bed_stash_until = Some(now + Duration::from_secs(600));
            self.camp.deposit_done = false;
            self.camp.store_due = Duration::ZERO;
            self.home_bed_diagnostic(
                "bed_stashed_for_night",
                Value::Null,
                json!({"reason": reason, "attempts": self.bed_state.place_attempts}),
                "bed_place_failed_twice",
                Some(feet),
                now,
            );
        }
    }

    /// Places our carried bed on a clear two-block floor spot inside our
    /// home and clicks it until the server confirms the respawn point change.
    pub(in crate::play::gear) fn execute_place_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &ActiveDecision,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.sync_bed_decision(active);
        self.bed_state.stepping_to_stand = false;
        self.pursue(Objective::BuildHome, "Brain choice: place and register bed");

        if stream.current_dimension() != 0 {
            self.events.push(json!({
                "kind": "bed_place_failed",
                "reason": "wrong_dimension",
                "dimension": stream.current_dimension(),
                "position": feet,
            }));
            return Err("wrong_dimension");
        }

        let room_ready = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.room_clear(stream, collisions) && !site.cavity.is_empty());
        if !self.home_adopted_now()
            && !self.in_closed_refuge
            && !room_ready
            && !self.pocket_holding_sealed()
        {
            if !self.build_shelter(stream, collisions, player, feet, now) {
                return Err("no_refuge");
            }
            self.securing_refuge = true;
            return Ok(false);
        }
        self.door_hands_off = true;
        if self.camp.bed_registered {
            if let Some(bed) = self.camp.bed_cell()
                && is_bed_block(stream, collisions, bed) != Some(false)
            {
                return Ok(true);
            }
            if let Some(bed) = self.camp.bed_cell() {
                self.clear_missing_bed(stream, collisions, bed, feet, now);
            } else {
                self.camp.bed_registered = false;
            }
        }

        if let Some(bed) = self.camp.bed_cell() {
            if is_bed_block(stream, collisions, bed) == Some(false) {
                self.clear_missing_bed(stream, collisions, bed, feet, now);
            } else {
                return self.register_placed_bed(
                    stream,
                    collisions,
                    player,
                    feet,
                    bed,
                    route_blocked,
                    now,
                );
            }
        }

        if let Some((foot, head, _, _)) = self.bed_state.place_target
            && is_bed_block(stream, collisions, foot) == Some(true)
        {
            let companion = std::iter::once(head)
                .chain(
                    CARDINAL_DIRS
                        .iter()
                        .map(|[dx, dz]| [foot[0] + dx, foot[1], foot[2] + dz]),
                )
                .find(|&c| is_bed_block(stream, collisions, c) == Some(true));
            self.record_placed_bed(foot, companion, stream.current_dimension(), feet, now);
            self.bed_state.place_target = None;
            self.bed_state.place_sent_at = None;
            self.bed_state.aim_wait_since = None;
            self.bed_state.position_wait_since = None;
            self.bed_state.route_blocked_since = None;
            close(player);
            self.note("Bed placed inside our home; registering respawn point");
            return Ok(false);
        }

        if let Some(sent_at) = self.bed_state.place_sent_at {
            if now.saturating_sub(sent_at) < BED_PLACE_CONFIRM_TIMEOUT {
                self.goal = None;
                self.note("Waiting for server confirmation of bed placement");
                return Ok(false);
            }
            if let Some((foot, head, _, _)) = self.bed_state.place_target {
                self.rejected.push((foot, now + Duration::from_secs(60)));
                self.rejected.push((head, now + Duration::from_secs(60)));
            }
            self.bed_state.place_target = None;
            self.bed_state.place_sent_at = None;
            self.bed_state.aim_wait_since = None;
            if self.bed_state.place_attempts >= MAX_BED_PLACE_ATTEMPTS {
                close(player);
                self.events.push(json!({
                    "kind": "bed_place_failed",
                    "reason": "bed_placement_failed",
                    "attempts": self.bed_state.place_attempts,
                    "position": feet,
                }));
                self.mark_bed_for_stash(now, feet, "bed_placement_failed");
                return Err("bed_placement_failed");
            }
        }

        let Some(slot) = items(player)
            .find(|(_, id, _)| is_bed(id))
            .map(|(s, _, _)| s)
        else {
            close(player);
            self.events.push(json!({
                "kind": "bed_place_failed",
                "reason": "missing_bed",
                "position": feet,
            }));
            return Err("missing_bed");
        };

        // A sealed night pocket is its own refuge: the checkpoint bed
        // goes in beside the player, not back at room 0.
        let checkpoint = self.pocket_holding_sealed();
        let Some(home) = self
            .craft_home_anchor(self.menu_state.home)
            .or_else(|| checkpoint.then_some(feet))
        else {
            close(player);
            self.events.push(json!({
                "kind": "bed_place_failed",
                "reason": "no_home",
                "position": feet,
            }));
            return Err("no_home");
        };
        let inside_home_band = self.at_home(feet)
            && horizontal_dist(feet, home) <= HOME_BED_DIST
            && (feet[1] - home[1]).abs() <= HOME_BED_DY;
        if !inside_home_band && !checkpoint {
            let target_home = self.home_entrance().unwrap_or(home);
            let dist = horizontal_dist(feet, target_home) + (feet[1] - target_home[1]).abs();
            if self
                .bed_state
                .best_approach_dist
                .is_none_or(|best| dist + 0.5 < best)
            {
                self.bed_state.best_approach_dist = Some(dist);
                self.bed_state.position_wait_since = Some(now);
                self.bed_state.route_blocked_since = None;
            }
            close(player);
            let walked = self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                target_home,
                3.0,
                now,
                "Pathfind: returning home to place bed",
            );
            let stall_since = *self.bed_state.position_wait_since.get_or_insert(now);
            if !walked && now.saturating_sub(stall_since) >= BED_APPROACH_STALL_TIMEOUT {
                self.clear_pathfind_flags();
                self.events.push(json!({
                    "kind": "bed_place_failed",
                    "reason": "home_unreachable",
                    "home": home,
                    "position": feet,
                }));
                return Err("home_unreachable");
            }
            if !walked {
                self.goal = Some(target_home);
            }
            self.note("Returning to our home to place our bed");
            return Ok(false);
        }

        if !checkpoint
            && self.stage_room0_entry(
                stream,
                collisions,
                player,
                feet,
                now,
                "Entering room 0 through the doorway to place our bed",
            )
        {
            return Ok(false);
        }

        let target = if checkpoint {
            self.bed_state
                .place_target
                .filter(|(foot, _, _, _)| {
                    is_bed_block(stream, collisions, *foot) != Some(false)
                })
                .or_else(|| self.find_checkpoint_bed_placement(stream, collisions, feet, now))
        } else {
            self.bed_state
                .place_target
                .filter(|(foot, head, ground, _)| {
                    self.bed_spot_still_valid(stream, collisions, *foot, *head, *ground, now)
                })
                .or_else(|| self.find_bed_placement(stream, collisions, feet, home, now))
        };
        let Some((foot, head, ground, stand)) = target else {
            close(player);
            if self.room_needs_digging(stream, collisions) && self.camp.blocked.is_none() {
                self.execute_excavate_room0(stream, collisions, player, feet, now)?;
                return Ok(false);
            }
            self.events.push(json!({
                "kind": "bed_place_failed",
                "reason": "no_bed_placement_spot",
                "home": home,
                "position": feet,
            }));
            return Err("no_bed_placement_spot");
        };
        self.bed_state.place_target = Some((foot, head, ground, stand));

        let in_position = !overlaps_player(feet, foot)
            && !overlaps_player(feet, head)
            && Self::sees_top(stream, collisions, ground, feet).0
            && facing_aligns_for_bed(feet, foot, head);
        if !in_position {
            self.bed_state.aim_wait_since = None;
            let close_to_stand = one_step_away(feet, stand);
            let dist = horizontal_dist(feet, stand) + (feet[1] - stand[1]).abs();
            if self
                .bed_state
                .best_approach_dist
                .is_none_or(|best| dist + 0.5 < best)
            {
                self.bed_state.best_approach_dist = Some(dist);
                self.bed_state.position_wait_since = Some(now);
                self.bed_state.route_blocked_since = None;
            }
            let stall_since = *self.bed_state.position_wait_since.get_or_insert(now);
            let timed_out = if route_blocked && close_to_stand {
                let blocked_at = *self.bed_state.route_blocked_since.get_or_insert(now);
                now.saturating_sub(blocked_at) >= BED_POSITION_STALL_TIMEOUT
            } else {
                self.bed_state.route_blocked_since = None;
                now.saturating_sub(stall_since) >= Duration::from_secs(12)
            };
            if timed_out {
                self.clear_pathfind_flags();
                self.rejected.push((foot, now + Duration::from_secs(60)));
                self.rejected.push((head, now + Duration::from_secs(60)));
                self.bed_state.place_target = None;
                self.bed_state.route_blocked_since = None;
                self.bed_state.position_wait_since = None;
                self.bed_state.best_approach_dist = None;
                self.bed_state.place_attempts = self.bed_state.place_attempts.saturating_add(1);
                if self.bed_state.place_attempts >= MAX_BED_PLACE_ATTEMPTS {
                    close(player);
                    self.events.push(json!({
                        "kind": "bed_place_failed",
                        "reason": "bed_placement_unreachable",
                        "position": feet,
                    }));
                    self.mark_bed_for_stash(now, feet, "bed_placement_unreachable");
                    return Err("bed_placement_unreachable");
                }
                if self.bed_state.place_attempts >= 2 {
                    self.mark_bed_for_stash(now, feet, "bed_placement_unreachable");
                }
                return Ok(false);
            }
            close(player);
            if close_to_stand {
                self.clear_pathfind_flags();
                self.goal = Some(stand);
                self.bed_state.stepping_to_stand = true;
            } else if !self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                stand,
                STEP_RADIUS,
                now,
                "Pathfind: stepping to bed placement spot",
            ) {
                self.goal = Some(stand);
            }
            self.note("Stepping behind the chosen floor spot to place our bed");
            return Ok(false);
        }

        self.clear_pathfind_flags();
        self.bed_state.route_blocked_since = None;
        self.bed_state.position_wait_since = None;
        self.bed_state.best_approach_dist = None;
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.bed_state.aim_wait_since = None;
            self.goal = None;
            self.note("Moving bed into the hotbar");
            return Ok(false);
        }
        self.goal = None;
        if now >= self.next_action {
            let aim_since = *self.bed_state.aim_wait_since.get_or_insert(now);
            if now.saturating_sub(aim_since) >= BED_AIM_TIMEOUT {
                self.rejected.push((foot, now + Duration::from_secs(60)));
                self.rejected.push((head, now + Duration::from_secs(60)));
                self.bed_state.place_target = None;
                self.bed_state.aim_wait_since = None;
                self.bed_state.place_attempts = self.bed_state.place_attempts.saturating_add(1);
                if self.bed_state.place_attempts >= MAX_BED_PLACE_ATTEMPTS {
                    close(player);
                    self.events.push(json!({
                        "kind": "bed_place_failed",
                        "reason": "bed_aim_timeout",
                        "position": feet,
                    }));
                    self.mark_bed_for_stash(now, feet, "bed_aim_timeout");
                    return Err("bed_aim_timeout");
                }
                if self.bed_state.place_attempts >= 2 {
                    self.mark_bed_for_stash(now, feet, "bed_aim_timeout");
                }
                return Ok(false);
            }
            self.use_block = Some((ground, true));
            self.use_face = Some(1);
            self.placing_bed = true;
            self.note("Placing our bed inside our home");
        }
        Ok(false)
    }

    fn register_placed_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        bed: [i32; 3],
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        let halves = self.owned_bed_halves(stream, collisions, bed);
        if let Some(spawn) = spawn_matches_bed(stream, &halves) {
            let old = json!({"bed": self.camp.bed_cell, "registered": self.camp.bed_registered});
            self.camp.bed_cell = Some(bed);
            self.camp.bed_registered = true;
            self.bed_state.register_sent_at = None;
            self.bed_state.aim_wait_since = None;
            self.events.push(json!({
                "kind": "bed_registered",
                "bed": bed,
                "spawn": spawn,
                "dimension": stream.current_dimension(),
                "position": feet,
            }));
            self.note("Respawn point confirmed at our house bed");
            self.home_bed_diagnostic(
                "bed_registered",
                old,
                json!({"bed": bed, "registered": true, "spawn": spawn}),
                "server_spawn_confirmed",
                Some(feet),
                now,
            );
            return Ok(true);
        }

        if let Some(sent_at) = self.bed_state.register_sent_at {
            let fresh_notice = self
                .last_bed_notice
                .as_ref()
                .filter(|(seq, _)| *seq > self.bed_state.notice_seq_at_click);
            if let Some((_, msg)) = fresh_notice
                && let Some(reason) = classify_bed_refusal(msg)
                && matches!(reason, "bed_obstructed" | "bed_occupied" | "bed_too_far")
            {
                self.bed_state.register_sent_at = None;
                self.events.push(json!({
                    "kind": "bed_register_failed",
                    "reason": reason,
                    "server_message": msg,
                    "bed": bed,
                    "attempts": self.bed_state.register_attempts,
                    "position": feet,
                }));
                if self.bed_state.register_attempts >= MAX_BED_REGISTER_ATTEMPTS {
                    return Err(reason);
                }
            } else if now.saturating_sub(sent_at) < BED_REGISTER_CONFIRM_TIMEOUT {
                self.goal = None;
                self.note("Waiting for server spawn confirmation from our bed");
                return Ok(false);
            } else {
                self.bed_state.register_sent_at = None;
                if self.bed_state.register_attempts >= MAX_BED_REGISTER_ATTEMPTS {
                    self.events.push(json!({
                        "kind": "bed_register_failed",
                        "reason": "spawn_unconfirmed",
                        "bed": bed,
                        "attempts": self.bed_state.register_attempts,
                        "position": feet,
                    }));
                    return Err("spawn_unconfirmed");
                }
            }
        }

        if let Some(target) = halves
            .iter()
            .copied()
            .find(|&cell| can_interact_block(stream, collisions, feet, cell))
        {
            close(player);
            self.clear_pathfind_flags();
            self.bed_state.route_blocked_since = None;
            self.bed_state.position_wait_since = None;
            self.bed_state.best_approach_dist = None;
            self.goal = None;
            if now >= self.next_action {
                let aim_since = *self.bed_state.aim_wait_since.get_or_insert(now);
                if now.saturating_sub(aim_since) >= BED_AIM_TIMEOUT {
                    self.bed_state.aim_wait_since = None;
                    self.events.push(json!({
                        "kind": "bed_register_failed",
                        "reason": "bed_aim_timeout",
                        "bed": bed,
                        "position": feet,
                    }));
                    return Err("bed_aim_timeout");
                }
                self.use_block = Some((target, false));
                self.use_face = None;
                self.using_bed = true;
                self.note("Using our bed to set the respawn point");
            }
            return Ok(false);
        }

        self.bed_state.aim_wait_since = None;
        let stand = halves
            .iter()
            .filter_map(|&cell| stand_near_block(stream, collisions, cell, feet, |stand| {
                self.home_bed_cell(stand.map(|v| v.floor() as i32))
            }))
            .min_by(|a, b| horizontal_dist(feet, *a).total_cmp(&horizontal_dist(feet, *b)))
            .unwrap_or_else(|| cell_center(bed));
        let close_to_stand = one_step_away(feet, stand);
        let dist = horizontal_dist(feet, stand) + (feet[1] - stand[1]).abs();
        if self
            .bed_state
            .best_approach_dist
            .is_none_or(|best| dist + 0.5 < best)
        {
            self.bed_state.best_approach_dist = Some(dist);
            self.bed_state.position_wait_since = Some(now);
            self.bed_state.route_blocked_since = None;
        }
        let stall_since = *self.bed_state.position_wait_since.get_or_insert(now);
        let timed_out = if route_blocked && close_to_stand {
            let blocked_at = *self.bed_state.route_blocked_since.get_or_insert(now);
            now.saturating_sub(blocked_at) >= BED_POSITION_STALL_TIMEOUT
        } else {
            now.saturating_sub(stall_since) >= BED_APPROACH_STALL_TIMEOUT
        };
        if timed_out {
            self.clear_pathfind_flags();
            self.events.push(json!({
                "kind": "bed_register_failed",
                "reason": "bed_unreachable",
                "bed": bed,
                "position": feet,
            }));
            return Err("bed_unreachable");
        }
        close(player);
        if close_to_stand {
            self.clear_pathfind_flags();
            self.goal = Some(stand);
            self.bed_state.stepping_to_stand = true;
        } else if !self.bed_walk_with_pathfind(
            stream,
            collisions,
            player,
            feet,
            stand,
            STEP_RADIUS,
            now,
            "Pathfind: walking to bed to set respawn point",
        ) {
            self.goal = Some(stand);
        }
        self.note("Walking up to our bed to set the respawn point");
        Ok(false)
    }

    fn bed_spot_still_valid(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        foot: [i32; 3],
        head: [i32; 3],
        foot_ground: [i32; 3],
        now: Duration,
    ) -> bool {
        use sim::CollisionWorld;
        let head_ground = [head[0], head[1] - 1, head[2]];
        if foot_ground != [foot[0], foot[1] - 1, foot[2]] {
            return false;
        }
        if self
            .rejected
            .iter()
            .any(|(c, until)| (*c == foot || *c == head) && *until > now)
        {
            return false;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let shelter_mouth = self.shelter.as_ref().map(|s| s.mouth);
        let entrance = self.home_entrance.map(|p| p.map(|v| v.floor() as i32));
        for (cell, ground) in [(foot, foot_ground), (head, head_ground)] {
            if !self.home_bed_cell(cell) || shelter_mouth == Some(cell) || entrance == Some(cell) {
                return false;
            }
            if !replaceable_for_table(stream, collisions, &world, cell)
                || !replaceable_for_table(
                    stream,
                    collisions,
                    &world,
                    [cell[0], cell[1] + 1, cell[2]],
                )
            {
                return false;
            }
            let Some(ground_id) = terrain::identifier(stream, collisions, ground) else {
                return false;
            };
            if is_interactive_ground(ground_id) {
                return false;
            }
            let Ok(sample) = world.block_physics(ground) else {
                return false;
            };
            if sample.layers.iter().any(|l| l.fluid_height_blocks > 0.)
                || terrain::top_face(&world, ground).is_none()
            {
                return false;
            }
            if is_opening_cell(stream, collisions, cell) {
                return false;
            }
            let near_door = (-1..=1).any(|ox| {
                (-1..=1).any(|oz| {
                    terrain::identifier(
                        stream,
                        collisions,
                        [cell[0] + ox, cell[1], cell[2] + oz],
                    )
                    .is_some_and(door)
                })
            });
            if near_door || touches_cliff_drop(stream, collisions, &world, cell) {
                return false;
            }
        }
        !self.blocks_home_entry(stream, collisions, &[foot, head])
    }

    /// Finds a two-block bed placement beside the player inside a
    /// sealed night pocket: solid ground with a top face, both cells
    /// and the space above them replaceable, and a stance that sees
    /// the ground top. No home anchor is involved.
    fn find_checkpoint_bed_placement(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<([i32; 3], [i32; 3], [i32; 3], [f32; 3])> {
        use sim::CollisionWorld;
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let base = feet.map(|v| v.floor() as i32);
        for dy in -1_i32..=1 {
            for dx in -2_i32..=2 {
                for dz in -2_i32..=2 {
                    let foot = [base[0] + dx, base[1] + dy, base[2] + dz];
                    let ground = [foot[0], foot[1] - 1, foot[2]];
                    if self
                        .rejected
                        .iter()
                        .any(|(c, until)| *c == foot && *until > now)
                    {
                        continue;
                    }
                    let Some(ground_id) = terrain::identifier(stream, collisions, ground) else {
                        continue;
                    };
                    if is_interactive_ground(ground_id)
                        || terrain::top_face(&world, ground).is_none()
                    {
                        continue;
                    }
                    if world
                        .block_physics(ground)
                        .is_ok_and(|s| s.layers.iter().any(|l| l.fluid_height_blocks > 0.))
                    {
                        continue;
                    }
                    for [dir_x, dir_z] in CARDINAL_DIRS {
                        let head = [foot[0] + dir_x, foot[1], foot[2] + dir_z];
                        let head_ground = [head[0], head[1] - 1, head[2]];
                        if terrain::identifier(stream, collisions, head_ground)
                            .is_none_or(|id| is_interactive_ground(id))
                            || terrain::top_face(&world, head_ground).is_none()
                        {
                            continue;
                        }
                        if ![(foot, ground), (head, head_ground)].iter().all(|(cell, _)| {
                            replaceable_for_table(stream, collisions, &world, *cell)
                                && replaceable_for_table(
                                    stream,
                                    collisions,
                                    &world,
                                    [cell[0], cell[1] + 1, cell[2]],
                                )
                        }) {
                            continue;
                        }
                        let stand = [1_i32, 2].into_iter().find_map(|back| {
                            let stand_cell =
                                [foot[0] - dir_x * back, foot[1], foot[2] - dir_z * back];
                            let stand = super::super::super::observer::navigation::standing(
                                &world,
                                stand_cell[0] as f32 + 0.5,
                                stand_cell[2] as f32 + 0.5,
                                foot[1] as f32 + 0.35,
                            )?;
                            ((stand[1] - foot[1] as f32).abs() <= 0.5
                                && !overlaps_player(stand, foot)
                                && !overlaps_player(stand, head)
                                && Self::sees_top(stream, collisions, ground, stand).0
                                && facing_aligns_for_bed(stand, foot, head))
                            .then_some(stand)
                        });
                        if let Some(stand) = stand {
                            return Some((foot, head, ground, stand));
                        }
                    }
                }
            }
        }
        None
    }

    /// Finds a valid two-block interior bed placement `(foot, head, foot_ground, stand)`
    /// inside our home, blocking no opening and clicking no container.
    fn find_bed_placement(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        home: [f32; 3],
        now: Duration,
    ) -> Option<([i32; 3], [i32; 3], [i32; 3], [f32; 3])> {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let center = home.map(|v| v.floor() as i32);
        let mut best: Option<((u8, i32), [i32; 3], [i32; 3], [i32; 3], [f32; 3])> = None;

        for dy in -2_i32..=2 {
            for dx in -12_i32..=12 {
                for dz in -12_i32..=12 {
                    let foot = [center[0] + dx, center[1] + dy, center[2] + dz];
                    if !self.home_bed_cell(foot) || horizontal_dist(cell_center(foot), home) > HOME_BED_DIST {
                        continue;
                    }
                    let foot_ground = [foot[0], foot[1] - 1, foot[2]];
                    for [dir_x, dir_z] in CARDINAL_DIRS {
                        let head = [foot[0] + dir_x, foot[1], foot[2] + dir_z];
                        if horizontal_dist(cell_center(head), home) > HOME_BED_DIST {
                            continue;
                        }
                        if !self.bed_spot_still_valid(
                            stream,
                            collisions,
                            foot,
                            head,
                            foot_ground,
                            now,
                        ) {
                            continue;
                        }
                        let Some(stand) = [1_i32, 2].into_iter().find_map(|back| {
                            let stand_cell =
                                [foot[0] - dir_x * back, foot[1], foot[2] - dir_z * back];
                            if !self.home_bed_cell(stand_cell) {
                                return None;
                            }
                            let stand = super::super::super::observer::navigation::standing(
                                &world,
                                stand_cell[0] as f32 + 0.5,
                                stand_cell[2] as f32 + 0.5,
                                foot[1] as f32 + 0.35,
                            )?;
                            ((stand[1] - foot[1] as f32).abs() <= 0.5
                                && !overlaps_player(stand, foot)
                                && !overlaps_player(stand, head)
                                && Self::sees_top(stream, collisions, foot_ground, stand).0
                                && facing_aligns_for_bed(stand, foot, head))
                            .then_some(stand)
                        }) else {
                            continue;
                        };
                        let built_floor = terrain::identifier(stream, collisions, foot_ground)
                            .is_some_and(terrain::is_constructed)
                            && terrain::identifier(
                                stream,
                                collisions,
                                [head[0], head[1] - 1, head[2]],
                            )
                            .is_some_and(terrain::is_constructed);
                        let wall_adj = [foot, head]
                            .into_iter()
                            .flat_map(|cell| {
                                CARDINAL_DIRS
                                    .into_iter()
                                    .map(move |[wx, wz]| [cell[0] + wx, cell[1], cell[2] + wz])
                            })
                            .filter(|&p| {
                                p != foot
                                    && p != head
                                    && terrain::identifier(stream, collisions, p)
                                        .is_some_and(terrain::is_constructed)
                            })
                            .count();
                        let tier = if built_floor && wall_adj >= 1 && dy == 0 {
                            0
                        } else if built_floor && dy == 0 {
                            1
                        } else if wall_adj >= 1 {
                            2
                        } else {
                            3
                        };
                        let feet_d = horizontal_dist(feet, stand);
                        let score = (
                            tier,
                            (feet_d * 10.) as i32 - (wall_adj as i32) * 8 + dy.abs() * 40,
                        );
                        if best.is_none_or(|(b, _, _, _, _)| score < b) {
                            best = Some((score, foot, head, foot_ground, stand));
                        }
                    }
                }
            }
        }
        best.map(|(_, foot, head, ground, stand)| (foot, head, ground, stand))
    }
}
