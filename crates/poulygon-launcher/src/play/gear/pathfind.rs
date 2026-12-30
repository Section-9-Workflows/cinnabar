//! Brain choices that run on the live-world pathfind engine.

use super::menu::MenuOutcome;
use super::Gear;
use crate::play::observer::pathfind::{
    home_reached, scaffold_item, tool_suffix_for, Runner, SkillDrive, SkillOutcome,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

/// One turn of waiting indoors, inside the longest budget a choice may have.
/// Each turn ends well and is offered again until dawn.
const NIGHT_STAY: Duration = Duration::from_secs(280);

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn log_go_home_route(
    log: &std::cell::RefCell<Option<(String, Duration)>>,
    events: &mut Vec<serde_json::Value>,
    source: &str,
    now: Duration,
) {
    let should_log = log.borrow().as_ref().is_none_or(|(prev, at)| {
        prev != source || now.saturating_sub(*at) >= Duration::from_secs(30)
    });
    if should_log {
        events.push(serde_json::json!({
            "kind": "go_home_route",
            "route_source": source,
        }));
        tracing::info!(route_source = source, "Go home route");
        *log.borrow_mut() = Some((source.to_owned(), now));
    }
}

fn note_route_leg(
    log: &std::cell::RefCell<Option<(String, Duration)>>,
    events: &mut Vec<serde_json::Value>,
    stream: &chunk_pipeline::WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    goal: [f32; 3],
    skeleton_risk: f32,
    now: Duration,
) {
    let Some(leg) = crate::play::observer::navigation::leg_cost(
        |_, to| {
            super::terrain::identifier(stream, collisions, to.map(|v| v.floor() as i32))
                .map(|id| id == "minecraft:air")
        },
        feet,
        goal,
        skeleton_risk,
    ) else {
        return;
    };
    let source = format!("leg_{}", leg.kind);
    let should_log = log.borrow().as_ref().is_none_or(|(prev, at)| {
        prev != &source || now.saturating_sub(*at) >= Duration::from_secs(30)
    });
    if should_log {
        events.push(serde_json::json!({
            "kind": "route_leg",
            "kind_of_leg": leg.kind,
            "cell": leg.cell,
            "cost": leg.cost,
            "skeleton_risk": leg.skeleton_risk,
        }));
        tracing::info!(
            kind = leg.kind, cell = ?leg.cell, cost = leg.cost, skeleton_risk = leg.skeleton_risk,
            "Costed route leg"
        );
        *log.borrow_mut() = Some((source, now));
    }
}

fn placed_cell_for(support: [i32; 3], face: Option<u8>) -> [i32; 3] {
    match face.unwrap_or(1) {
        0 => [support[0], support[1] - 1, support[2]],
        1 => [support[0], support[1] + 1, support[2]],
        2 => [support[0], support[1], support[2] - 1],
        3 => [support[0], support[1], support[2] + 1],
        4 => [support[0] - 1, support[1], support[2]],
        5 => [support[0] + 1, support[1], support[2]],
        _ => [support[0], support[1] + 1, support[2]],
    }
}

impl Gear {
    pub(in crate::play) fn sync_pathfind_refuge_shell(&mut self, shell: Vec<[i32; 3]>) {
        self.pathfind.refuge_shell = shell.clone();
        self.reflex.refuge_shell = shell;
    }

    pub(super) fn apply_pathfind_drive(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        mut drive: SkillDrive<'_>,
    ) {
        if self.fighting_armed {
            drive.keep_weapon();
        }
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
            self.pathfind_close = true;
        }
        if let Some(mine) = drive.mine {
            self.mine = Some(mine);
            self.mine_exact = drive.mine_exact;
            if let Some(id) = super::terrain::identifier(stream, collisions, mine) {
                if let Some(suffix) = tool_suffix_for(id) {
                    super::select_tool(player, suffix);
                }
            }
        }
        if drive.need_scaffold {
            let slot = super::items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                super::equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some((support, place)) = drive.use_block {
            if place {
                let dim = stream.current_dimension();
                let placed = placed_cell_for(support, drive.use_face);
                if self.is_home_approach_cell(placed, dim) {
                    tracing::info!(
                        cell = ?placed,
                        support = ?support,
                        face = ?drive.use_face,
                        "Pathfind drive skipped placement on protected home approach cell"
                    );
                } else {
                    self.remember_plug(dim, placed);
                    self.use_block = Some((support, true));
                    self.use_face = drive.use_face;
                }
            } else {
                self.use_block = Some((support, false));
                self.use_face = drive.use_face;
            }
        }
        self.note(drive.note);
    }

    /// Whether a planned flight moves the player, from the brain's flee choice
    /// or from a retreat during a trip. Without one the survival retreat steers.
    pub(in crate::play) fn flee_drives(&self) -> bool {
        self.reflex_drives || self.brain_flee_drives()
    }

    /// The runner whose step the player follows this tick.
    pub(super) fn steering(&self) -> &Runner {
        if self.reflex_drives {
            &self.reflex
        } else {
            &self.pathfind
        }
    }

    /// Runs a survival retreat on the engine while the brain's choice is a
    /// trip. The retreat checks its path once and then walks it, so a push or
    /// a missed jump at a rim became a fall. Fights, dig-ins and water keep
    /// their own handling, and so does a retreat with no planned route.
    pub(in crate::play) fn reflex_flight(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        retreating: bool,
    ) {
        let was_driving = std::mem::take(&mut self.reflex_drives);
        let trip = self.active_decision.as_ref().is_some_and(|active| {
            matches!(
                active.choice.as_str(),
                "gather_wood"
                    | "hunt_animals"
                    | "forage_food"
                    | "go_home"
                    | "explore"
                    | "follow_route"
            )
        });
        if !retreating || !trip || self.hidden() || self.emergency_work() || self.bed_use_active() {
            self.reflex.reset();
            return;
        }
        self.reflex.night = self.pathfind.night;
        self.reflex.health_fraction = self.pathfind.health_fraction;
        self.reflex.start_flee(now);
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note: "Pathfind: retreating",
        };
        let outcome = self
            .reflex
            .tick(stream, collisions, player, feet, now, &mut drive);
        if self.fighting_armed {
            drive.keep_weapon();
        }
        if !matches!(outcome, SkillOutcome::Active) {
            if was_driving {
                tracing::info!(?outcome, position = ?feet, "Pathfind retreat finished");
            }
            self.reflex.reset();
            return;
        }
        if !self.reflex.fleeing_on_route()
            || (drive.goal.is_none() && drive.mine.is_none() && drive.use_block.is_none())
        {
            return;
        }
        self.reflex_drives = true;
        self.goal = drive.goal;
        self.pathfind_close = drive.goal.is_some();
        self.mine = drive.mine;
        self.mine_exact = drive.mine_exact;
        if let Some((support, place)) = drive.use_block {
            if place {
                let dim = stream.current_dimension();
                let placed = placed_cell_for(support, drive.use_face);
                if self.is_home_approach_cell(placed, dim) {
                    tracing::info!(
                        cell = ?placed,
                        support = ?support,
                        face = ?drive.use_face,
                        "Pathfind reflex skipped placement on protected home approach cell"
                    );
                    self.use_block = None;
                    self.use_face = None;
                } else {
                    self.remember_plug(dim, placed);
                    self.use_block = Some((support, true));
                    self.use_face = drive.use_face;
                }
            } else {
                self.use_block = Some((support, false));
                self.use_face = drive.use_face;
            }
        } else {
            self.use_block = None;
            self.use_face = None;
        }
        self.pathfind_natural_cut = self.reflex.natural_cut;
        self.pathfind_placed_cut = self.reflex.placed_cut;
        self.pathfind_pillar = self.reflex.pillar;
        if let Some(suffix) = drive
            .mine
            .and_then(|cell| super::terrain::identifier(stream, collisions, cell))
            .and_then(tool_suffix_for)
        {
            super::select_tool(player, suffix);
        }
        if drive.need_scaffold {
            let slot = super::items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                super::equip(player, slot, stream.local_player_runtime_id());
            }
        }
    }

    /// Whether the player walked a planned step for the brain's trip just now.
    pub(in crate::play) fn trip_walking(&self) -> bool {
        self.pathfind_close && self.pathfind.walked_lately()
    }

    /// Whether the brain's current choice is to flee.
    pub(in crate::play) fn brain_flee(&self) -> bool {
        self.flee_owner_active
            || self
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "flee")
    }

    /// Whether the brain's own flee choice has a route under the feet.
    pub(in crate::play) fn brain_flee_drives(&self) -> bool {
        self.pathfind_close && self.brain_flee() && self.pathfind.fleeing_on_route()
    }

    /// Where a flight that starts at our house or self-built shelter should
    /// end: inside it. Fleeing outward took the player from cover into the mobs
    /// outside. Nothing when no habitable refuge is ours or a hostile is
    /// already in it.
    pub(super) fn flee_refuge(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        let usable = self.home_adopted_now()
            || self.shelter.as_ref().is_some_and(|site| {
                !self.home_adopted
                    && site.dimension == stream.current_dimension()
                    && (if site.loaded(stream, collisions) {
                        site.intact_shell(stream, collisions)
                            && (site.room_clear(stream, collisions) || self.walled_in)
                    } else {
                        self.shelter_habitable
                    })
            });
        if !usable || !self.at_home(feet) {
            return None;
        }
        let home = self.home_center().or_else(|| self.home_entrance())?;
        let intruder = stream.authority().remote_actors().any(|actor| {
            let near = |spot: [f32; 3]| {
                let [x, y, z] = std::array::from_fn(|i| actor.position[i] - spot[i]);
                x.hypot(z) <= 5. && y.abs() <= 3.
            };
            crate::play::observer::hostile(actor) && (near(home) || near(feet))
        });
        (!intruder || self.walled_in || self.in_closed_refuge).then_some(home)
    }

    /// Whether a trip to the doorway would end where the player already stands.
    /// The trip ends at the doorway, which can be more than three blocks from
    /// the middle of the house.
    pub(super) fn home_trip_done(&self, feet: [f32; 3]) -> bool {
        self.home_entrance()
            .or_else(|| self.home_center())
            .is_some_and(|home| home_reached(feet, home))
    }

    /// Seconds the player has waited indoors for daylight. The
    /// wait gains no items and no ground, so this is its only progress.
    pub(in crate::play) fn seconds_indoors(&self, now: Duration) -> Option<u64> {
        let (_, since) = self.indoors_since.filter(|_| self.staying_home)?;
        Some(now.saturating_sub(since).as_secs())
    }

    pub(super) fn clear_pathfind_flags(&mut self) {
        self.pathfind.reset();
        self.pathfind_natural_cut = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.pathfind_close = false;
    }

    pub(super) fn pathfind_brain_choice(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> MenuOutcome {
        let Some(active) = self.active_decision.clone() else {
            return MenuOutcome::None;
        };
        // A night shelter hold must not outlast the dark. Once daylight is
        // back, release the held `go_home` decision so the brain can pick food
        // or healing instead of continuing to wait inside the house.
        if !self.dark
            && active.choice == "go_home"
            && self.indoors_since.is_some()
        {
            self.indoors_since = None;
            self.staying_home = false;
            self.holding_now = false;
            self.goal = None;
            self.note("Daylight; releasing the night shelter hold");
            return MenuOutcome::None;
        }
        // Arrival is a completed trip. Waiting for dawn is a separate rest
        // offer so the next choice cannot supersede a trip that already ended.
        if active.choice == "go_home" && self.in_closed_refuge && !self.home_adopted_now() {
            self.clear_pathfind_flags();
            self.goal = None;
            self.indoors_since = None;
            self.staying_home = self.dark;
            self.holding_now = self.dark;
            self.note("Sheltered behind a closed door");
            let mut done = active;
            done.succeeded = true;
            let record = self.decision_record(&done, "succeeded", None, player);
            self.active_decision = None;
            return MenuOutcome::Finished(record);
        }
        let walling = self.walling(active.started_at);
        let indoors = (self.dark && active.choice == "go_home")
            .then(|| {
                // Walls half built are better finished than left to a mob.
                self.flee_refuge(stream, collisions, feet)
                    .or_else(|| self.home_center().filter(|_| walling))
            })
            .flatten();
        if let Some(home) = indoors
            && (self.walled_in || walling || home_reached(feet, home))
            && now.saturating_sub(active.started_at) < NIGHT_STAY
        {
            // A self-built shelter with a door uses its door instead of
            // plugging the doorway with dirt.
            if !self.home_adopted_now()
                && self
                    .shelter
                    .as_ref()
                    .is_some_and(|site| site.has_door(stream, collisions))
            {
                return MenuOutcome::None;
            }
            self.goal = None;
            self.staying_home = true;
            if self.indoors_since.is_none_or(|(trip, _)| trip != active.started_at) {
                self.indoors_since = Some((active.started_at, now));
            }
            self.holding_now = true;
            self.pursue(
                super::Objective::SecureShelter,
                "Brain choice: stay in the house until daylight",
            );
            if !self.wall_in_for_night(stream, collisions, player, feet, active.started_at, now) {
                self.clear_pathfind_flags();
                self.goal = None;
                self.note("Staying in the house until daylight");
            }
            return MenuOutcome::Active;
        }
        if matches!(active.choice.as_str(), "explore" | "follow_route")
            && self.outside_day_home_radius(feet, self.goal)
        {
            self.clear_pathfind_flags();
            return self.finish_decision("outside_day_radius", now, stream, player, feet);
        }
        if matches!(active.choice.as_str(), "explore" | "follow_route" | "flee")
            && now.saturating_sub(active.started_at) >= Duration::from_secs(60)
        {
            self.clear_pathfind_flags();
            return self.finish_decision("route_timeout", now, stream, player, feet);
        }
        if active.choice == "go_home"
            && self.route_blocked_hint
            && (self.hide.is_some() || self.hide_sealed)
            && !self.in_closed_refuge
        {
            self.hide_sealed = false;
            self.hide = None;
            self.goal = None;
            self.mine = None;
            self.use_block = None;
            self.dig_out_to_surface(feet, now);
            log_go_home_route(&self.go_home_route_log, &mut self.events, "hide_cuts", now);
            self.events.push(serde_json::json!({
                "kind": "go_home_hide_exit",
                "route_source": "hide_cuts",
                "position": feet,
                "decision_id": active.decision_id,
            }));
            tracing::info!(position = ?feet, "Exiting our own dug hide to walk home");
            self.pursue(super::Objective::SecureShelter, "Exiting our own hide to walk home");
            return MenuOutcome::Active;
        }
        if active.choice == "go_home"
            && self.route_blocked_hint
            && now.saturating_sub(active.started_at) >= Duration::from_secs(12)
            && !self.in_closed_refuge
            && self
                .home_center()
                .is_none_or(|home| horizontal(feet, home) > 4.)
        {
            self.clear_pathfind_flags();
            let blocking_cell = feet.map(|v| v.floor() as i32);
            self.events.push(serde_json::json!({
                "kind": "route_search_failed",
                "choice": "go_home",
                "blocking_cell": blocking_cell,
                "goal": self.goal,
            }));
            tracing::info!(cell = ?blocking_cell, "Route search failed");
            self.go_home_no_route_since = Some(now);
            return self.finish_decision("no_route", now, stream, player, feet);
        }
        if active.choice == "flee" {
            let sky = stream
                .solved_light_at([feet[0], feet[1] + 1., feet[2]])
                .map(|(_, sky)| sky)
                .unwrap_or(0);
            let (since, start_feet, last_repath) = match self.flee_progress {
                Some((started, feet_at, repath)) if started == active.started_at => {
                    (started, feet_at, repath)
                }
                _ => {
                    self.flee_progress = Some((active.started_at, active.started_feet, now));
                    (active.started_at, active.started_feet, now)
                }
            };
            let displacement = horizontal(feet, start_feet);
            let stalled = now.saturating_sub(since) >= Duration::from_secs(20)
                && displacement < 1.;
            if stalled || self.flee_timeouts >= 2 {
                let elapsed = now.saturating_sub(since).as_secs_f64();
                self.events.push(serde_json::json!({
                    "kind": "flee_no_displacement",
                    "decision_id": active.decision_id,
                    "seconds": elapsed,
                    "displacement": displacement,
                    "route_timeouts": self.flee_timeouts,
                    "position": feet,
                }));
                tracing::info!(
                    %elapsed,
                    displacement,
                    timeouts = self.flee_timeouts,
                    position = ?feet,
                    "Flee made no progress; exiting to dry land and heading home"
                );
                self.flee_timeouts = 0;
                self.flee_shaft = false;
                self.flee_escape_until = Some(now + Duration::from_secs(60));
                self.pathfind.reset();
            } else if now.saturating_sub(since) >= Duration::from_secs(10)
                && displacement < 1.
                && now.saturating_sub(last_repath) >= Duration::from_secs(5)
            {
                let elapsed = now.saturating_sub(since).as_secs_f64();
                self.events.push(serde_json::json!({
                    "kind": "flee_no_displacement",
                    "decision_id": active.decision_id,
                    "seconds": elapsed,
                    "displacement": displacement,
                    "position": feet,
                }));
                self.pathfind.reset();
                if sky < 12 {
                    self.flee_shaft = true;
                    self.pathfind
                        .start_go_to([feet[0], feet[1] + 18., feet[2]], 1.5, now);
                } else {
                    self.flee_shaft = false;
                    self.pathfind.start_flee(now);
                }
                self.flee_progress = Some((since, start_feet, now));
            }
            if self.flee_shaft && sky >= 12 {
                self.flee_shaft = false;
                self.pathfind.reset();
            }
        } else {
            self.flee_progress = None;
            self.flee_shaft = false;
        }
        if self.flee_escape_until.is_some_and(|until| now >= until) {
            self.flee_escape_until = None;
        }
        if self.flee_escape_until.is_some()
            && matches!(active.choice.as_str(), "flee" | "go_home")
        {
            let feet_cell = feet.map(|v| v.floor() as i32);
            let in_water = super::terrain::identifier(stream, collisions, feet_cell)
                .is_some_and(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"));
            if in_water {
                if !self.break_out_of_water(stream, collisions, player, feet, now)
                    && let Some(dry) = nearest_dry_stand(stream, collisions, feet)
                {
                    self.pathfind.start_go_to(dry, 1.5, now);
                    self.goal = Some(dry);
                }
                self.pursue(super::Objective::Escape, "Exiting water to dry ground");
                return MenuOutcome::Active;
            }
            if let Some(home) = self.home_entrance().or_else(|| self.home_center()) {
                self.pathfind.start_go_home(home, now);
                self.pursue(super::Objective::SecureShelter, "Returning home after a stalled flee");
                return MenuOutcome::Active;
            }
        }
        let (note, objective, reason) = match active.choice.as_str() {
            "gather_wood" => {
                if let Some(step) = self.doorstep_exit(feet) {
                    self.clear_pathfind_flags();
                    self.goal = Some(step);
                    self.pursue(super::Objective::EquipWeapon, "Brain choice: gather wood");
                    self.note("Exiting sanctuary doorway");
                    return MenuOutcome::Active;
                }
                self.pathfind
                    .start_collect_logs(1, player, now, active.decision_id.clone());
                (
                    "Pathfind: collecting a log",
                    super::Objective::EquipWeapon,
                    "Brain choice: gather wood",
                )
            }
            "place_bed" => return MenuOutcome::None,
            "go_home" => {
                if !self.home_adopted_now() {
                    if let Some(site) = self.shelter.as_ref() {
                        let landing = site.landing();
                        let loaded = site.loaded(stream, collisions);
                        let floor = site.cell(-1, -1, 0);
                        let gap = loaded && site.established
                            && super::terrain::identifier(stream, collisions, floor) == Some("minecraft:air");
                        let approach = site.cell(-1, 0, 0);
                        let approach_pos = [
                            approach[0] as f32 + 0.5,
                            approach[1] as f32,
                            approach[2] as f32 + 0.5,
                        ];
                        let closed_door = site.closed_door(stream, collisions);
                        let mouth = site.mouth;
                        if closed_door
                            && !site.contains(feet)
                            && horizontal(feet, approach_pos) <= 2.6
                            && (feet[1] - approach_pos[1]).abs() <= 1.6
                        {
                            super::close(player);
                            self.clear_pathfind_flags();
                            self.door_hands_off = false;
                            self.goal = Some(approach_pos);
                            if now >= self.next_action {
                                self.use_block = Some((mouth, false));
                                self.note("Opening our home door to go home");
                            }
                            log_go_home_route(&self.go_home_route_log, &mut self.events, "home_door", now);
                            self.pursue(
                                super::Objective::SecureShelter,
                                "Opening our home door to go home",
                            );
                            return MenuOutcome::Active;
                        }
                        let goal = if gap {
                            let [x, y, z] = site.cell(-2, 0, 0);
                            [x as f32 + 0.5, y as f32, z as f32 + 0.5]
                        } else if loaded {
                            site.center()
                        } else {
                            landing
                        };
                        let inside = site.contains(feet);
                        let at_step = loaded
                            && crate::play::observer::pathfind::home_reached(feet, goal);
                        let in_entry = horizontal(feet, landing) <= 1.4
                            && horizontal(feet, site.center()) < horizontal(landing, site.center())
                            && (feet[1] - landing[1]).abs() < 0.4;
                        let reached = inside
                            || (loaded && !gap && at_step)
                            || (!loaded && at_step);
                        if reached || in_entry
                            || self.repair.as_ref().is_some_and(|job| job.shell)
                        {
                            if gap && at_step && self.repair.is_none() {
                                let mouth = site.mouth;
                                if super::repair::fill_material(player).is_none() {
                                    self.clear_pathfind_flags();
                                    return self.finish_decision("no_material", now, stream, player, feet);
                                }
                                self.begin_shell_repair(vec![floor], mouth, now);
                            }
                            self.clear_pathfind_flags();
                            if reached
                                && !self.shell_repair_due(stream, collisions, player, feet, now)
                            {
                                self.goal = None;
                                let mut done = active;
                                done.succeeded = true;
                                let record = self.decision_record(&done, "succeeded", None, player);
                                self.active_decision = None;
                                return MenuOutcome::Finished(record);
                            }
                            return MenuOutcome::None;
                        }
                        let near_home = horizontal(feet, site.center()) <= 20.;
                        let stalling = self.route_blocked_hint
                            || now.saturating_sub(active.started_at) >= Duration::from_secs(8);
                        if !near_home {
                            self.go_home_doorstep_committed = false;
                        }
                        if near_home && horizontal(feet, approach_pos) <= 2.5 {
                            self.go_home_doorstep_committed = false;
                        }
                        if near_home
                            && stalling
                            && self.home_path_toward(
                                stream,
                                collisions,
                                player,
                                feet,
                                approach_pos,
                                now,
                            )
                        {
                            return MenuOutcome::Active;
                        }
                        if near_home
                            && (stalling || self.go_home_doorstep_committed)
                            && horizontal(feet, approach_pos) > 2.5
                        {
                            self.go_home_doorstep_committed = true;
                            log_go_home_route(
                                &self.go_home_route_log,
                                &mut self.events,
                                "doorstep_approach",
                                now,
                            );
                            self.pathfind.start_go_to(approach_pos, 1.5, now);
                            self.pursue(
                                super::Objective::SecureShelter,
                                "Walking to our home doorstep",
                            );
                            return MenuOutcome::Active;
                        }
                        log_go_home_route(
                            &self.go_home_route_log,
                            &mut self.events,
                            if self.tunnel_out.is_some() {
                                "surface_digout"
                            } else if loaded && !closed_door {
                                "open_wall_entry"
                            } else {
                                "surface_home"
                            },
                            now,
                        );
                        self.pathfind.route_home(goal, false, now);
                        (
                            "Pathfind: going home",
                            super::Objective::SecureShelter,
                            "Brain choice: go home",
                        )
                    } else if let Some(anchor) = self.living_area_pos(stream.current_dimension()) {
                        if horizontal(feet, anchor) <= 16. {
                            self.clear_pathfind_flags();
                            let mut done = active;
                            done.succeeded = true;
                            let record = self.decision_record(&done, "succeeded", None, player);
                            self.active_decision = None;
                            return MenuOutcome::Finished(record);
                        }
                        self.pathfind.start_go_home(anchor, now);
                        (
                            "Pathfind: returning to home area",
                            super::Objective::SecureShelter,
                            "Brain choice: go home",
                        )
                    } else {
                        return MenuOutcome::None;
                    }
                } else {
                    let Some(home) = indoors
                        .or_else(|| self.home_entrance())
                        .or_else(|| self.home_center())
                    else {
                        return MenuOutcome::None;
                    };
                    if home_reached(feet, home) {
                        self.clear_pathfind_flags();
                        let mut done = active;
                        done.succeeded = true;
                        let record = self.decision_record(&done, "succeeded", None, player);
                        self.active_decision = None;
                        return MenuOutcome::Finished(record);
                    }
                    let skeleton_risk = f32::from(
                        self.menu_state.threats.iter().any(|t| {
                            t["distance"].as_f64().unwrap_or(f64::MAX) <= 20.
                        }),
                    );
                    note_route_leg(
                        &self.go_home_route_log,
                        &mut self.events,
                        stream,
                        collisions,
                        feet,
                        home,
                        skeleton_risk,
                        now,
                    );
                    self.pathfind.start_go_home(home, now);
                    (
                        "Pathfind: going home",
                        super::Objective::SecureShelter,
                        "Brain choice: go home to adopted house",
                    )
                }
            }
            // The route home is the same trip as go_home, on the same search.
            "follow_route"
                if active.params.get("site").and_then(|v| v.as_str()) == Some("home") =>
            {
                let Some(home) = self
                    .home_entrance()
                    .or_else(|| self.home_center())
                    .or_else(|| self.living_area_pos(stream.current_dimension()))
                else {
                    return MenuOutcome::None;
                };
                if self.shelter.is_none() && horizontal(feet, home) <= 16. {
                    self.clear_pathfind_flags();
                    let mut done = active;
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.active_decision = None;
                    return MenuOutcome::Finished(record);
                }
                self.pathfind.start_go_home(home, now);
                (
                    "Pathfind: following the route home",
                    super::Objective::Escape,
                    "Brain choice: follow route",
                )
            }
            "flee" => {
                let outside_home = self.outside_day_home_radius(feet, None);
                let respawn_escape = self.respawn_cave_until.is_some()
                    && !self.camp.bed_registered
                    && !self.at_home(feet);
                let homeward = (outside_home || respawn_escape)
                    .then(|| self.home_entrance().or_else(|| self.home_center()))
                    .flatten();
                let close_hostile = self.menu_state.threats.iter().any(|t| {
                    t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                });
                let sky = stream
                    .solved_light_at([feet[0], feet[1] + 1., feet[2]])
                    .map(|(_, sky)| sky)
                    .unwrap_or(0);
                if self.home_reachable_at_night(feet) && !self.at_home(feet) {
                    self.flee_shaft = false;
                    if let Some(home) = self.home_entrance().or_else(|| self.home_center()) {
                        self.pathfind.start_go_home(home, now);
                        self.pursue(
                            super::Objective::SecureShelter,
                            "Sheltering inside our home at night",
                        );
                        return MenuOutcome::Active;
                    }
                }
                if self.flee_shaft || (respawn_escape && close_hostile && sky < 12) {
                    self.flee_shaft = true;
                    self.pathfind
                        .start_go_to([feet[0], feet[1] + 18., feet[2]], 1.5, now);
                    (
                        "Pathfind: pillaring out of the mob pocket",
                        super::Objective::Escape,
                        "Brain choice: fleeing upward",
                    )
                } else {
                    match self.flee_refuge(stream, collisions, feet).or(homeward) {
                        Some(home) => self.pathfind.start_go_home(home, now),
                        None => {
                            if let Some(step) = self.doorstep_exit(feet) {
                                self.clear_pathfind_flags();
                                self.goal = Some(step);
                                self.pursue(super::Objective::Escape, "Brain choice: fleeing");
                                self.note("Exiting sanctuary doorway");
                                return MenuOutcome::Active;
                            }
                            self.pathfind.start_flee(now);
                        }
                    }
                    (
                        "Pathfind: fleeing",
                        super::Objective::Escape,
                        "Brain choice: fleeing",
                    )
                }
            }
            "explore" => {
                if let Some(step) = self.doorstep_exit(feet) {
                    self.clear_pathfind_flags();
                    self.goal = Some(step);
                    self.pursue(super::Objective::EquipWeapon, "Brain choice: explore");
                    self.note("Exiting sanctuary doorway");
                    return MenuOutcome::Active;
                }
                self.pathfind.start_explore(now);
                (
                    "Pathfind: exploring",
                    super::Objective::EquipWeapon,
                    "Brain choice: explore",
                )
            }
            _ => return MenuOutcome::None,
        };
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note,
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        if self.fighting_armed {
            drive.keep_weapon();
        }
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
            self.pathfind_close = true;
        }
        if let Some(mine) = drive.mine {
            self.mine = Some(mine);
            self.mine_exact = drive.mine_exact;
            if let Some(id) = super::terrain::identifier(stream, collisions, mine) {
                if let Some(suffix) = tool_suffix_for(id) {
                    super::select_tool(player, suffix);
                }
            }
        }
        if drive.need_scaffold {
            let slot = super::items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                super::equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some((support, place)) = drive.use_block {
            if place {
                let dim = stream.current_dimension();
                let placed = placed_cell_for(support, drive.use_face);
                if self.is_home_approach_cell(placed, dim) {
                    tracing::info!(
                        cell = ?placed,
                        support = ?support,
                        face = ?drive.use_face,
                        "Pathfind decision skipped placement on protected home approach cell"
                    );
                } else {
                    self.remember_plug(dim, placed);
                    self.use_block = Some((support, true));
                    self.use_face = drive.use_face;
                }
            } else {
                self.use_block = Some((support, false));
                self.use_face = drive.use_face;
            }
        }
        // A meal started after a kill ended as soon as the trip home began, and
        // the player then walked home hungry with beef in its pack.
        if matches!(active.choice.as_str(), "go_home" | "follow_route" | "explore")
            && matches!(outcome, SkillOutcome::Active)
            && drive.mine.is_none()
            && drive.use_block.is_none()
            && !drive.need_scaffold
            && !self.fighting_armed
        {
            self.maybe_eat_mid_trip(&active, stream, player, false);
        }
        self.pursue(objective, reason);
        self.note(drive.note);
        match outcome {
            SkillOutcome::Active => MenuOutcome::Active,
            SkillOutcome::Succeeded { detail } => {
                tracing::info!(%detail, choice = %active.choice, position = ?feet, "Pathfind skill finished");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                self.pathfind_close = false;
                if matches!(active.choice.as_str(), "go_home" | "place_bed")
                    && !self.home_adopted_now()
                    && self.shelter.is_some()
                {
                    if active.choice == "go_home"
                        && self.shell_repair_due(stream, collisions, player, feet, now)
                    {
                        return MenuOutcome::Active;
                    }
                    if active.choice == "place_bed" {
                        return MenuOutcome::Active;
                    }
                }
                let mut done = active;
                done.succeeded = true;
                let record = self.decision_record(&done, "succeeded", None, player);
                self.active_decision = None;
                MenuOutcome::Finished(record)
            }
            SkillOutcome::Failed { reason } => {
                tracing::info!(%reason, choice = %active.choice, position = ?feet, "Pathfind skill failed");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                self.pathfind_close = false;
                self.finish_decision(&reason, now, stream, player, feet)
            }
        }
    }

    /// Advance `self.pathfind` for one tick and copy its steering, mining,
    /// and block-placement outputs onto `self` so `drive.rs` executes them.
    pub(super) fn tick_pathfind_drive(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        note: &'static str,
    ) -> SkillOutcome {
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note,
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        if self.fighting_armed {
            drive.keep_weapon();
        }
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        self.goal = drive.goal;
        self.pathfind_close = drive.goal.is_some();
        if let Some(mine) = drive.mine {
            self.mine = Some(mine);
            self.mine_exact = drive.mine_exact;
            if let Some(id) = super::terrain::identifier(stream, collisions, mine) {
                if let Some(suffix) = tool_suffix_for(id) {
                    super::select_tool(player, suffix);
                }
            }
        } else {
            self.mine = None;
            self.mine_exact = false;
        }
        if drive.need_scaffold {
            let slot = super::items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                super::equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some((support, place)) = drive.use_block {
            if place {
                let dim = stream.current_dimension();
                let placed = placed_cell_for(support, drive.use_face);
                if self.is_home_approach_cell(placed, dim) {
                    tracing::info!(
                        cell = ?placed,
                        support = ?support,
                        face = ?drive.use_face,
                        "Pathfind tick skipped placement on protected home approach cell"
                    );
                    self.use_block = None;
                    self.use_face = None;
                } else {
                    self.remember_plug(dim, placed);
                    self.use_block = Some((support, true));
                    self.use_face = drive.use_face;
                }
            } else {
                self.use_block = Some((support, false));
                self.use_face = drive.use_face;
            }
        } else {
            self.use_block = None;
            self.use_face = None;
        }
        self.note(drive.note);
        if matches!(outcome, SkillOutcome::Failed { .. }) {
            self.pathfind.reset();
        }
        outcome
    }

    pub(in crate::play::gear) fn home_reachable_at_night(&self, feet: [f32; 3]) -> bool {
        self.dark
            && self.shelter.is_some()
            && self
                .menu_state
                .home
                .is_some_and(|home| horizontal(feet, home) <= super::home::DAY_HOME_RADIUS)
    }

    /// Cut a 1x2 passage or bridge a gap toward our own door when no walkable
    /// route exists. Only natural ground is broken; constructed blocks stay.
    pub(in crate::play::gear) fn home_path_toward(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        target: [f32; 3],
        now: Duration,
    ) -> bool {
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let air = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tall_grass"
                        | "minecraft:fern"
                )
            )
        };
        let dx = target[0] - feet[0];
        let dz = target[2] - feet[2];
        let sx = if dx.abs() >= dz.abs() {
            dx.signum() as i32
        } else {
            0
        };
        let sz = if sx == 0 { dz.signum() as i32 } else { 0 };
        if sx == 0 && sz == 0 {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let own = self.own_structure_cells(stream.current_dimension());
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let face_visible = |support: [i32; 3], face: u8, at: [f32; 3]| -> (bool, f32) {
            let aim = super::terrain::face_center(support, face);
            let eye = sim::Vec3::new(at[0].into(), f64::from(at[1]) + 1.62, at[2].into());
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            let hit = world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten();
            (
                dist > 0.01
                    && dist <= f64::from(super::INTERACTION_DISTANCE)
                    && hit.is_some_and(|h| h.block_pos == support && h.face == face),
                dist as f32,
            )
        };
        if let Some((gap, face, sent, material)) = self.home_path_attempt.clone() {
            if !air(gap)
                && !matches!(id(gap), Some("minecraft:water" | "minecraft:flowing_water"))
            {
                self.events.push(serde_json::json!({
                    "kind": "home_path_placed",
                    "position": gap,
                    "block": material,
                }));
                tracing::info!(position = ?gap, %material, "Home path bridge landed");
                self.home_path_attempt = None;
                self.home_path_misses = 0;
                self.home_path_skip = None;
                return false;
            }
            if now.saturating_sub(sent) >= Duration::from_millis(600) {
                let (visible, dist) = face_visible([gap[0], gap[1] - 1, gap[2]], face, feet);
                let reason = if super::repair::fill_material(player).is_none() {
                    "wrong_held_item"
                } else if !visible && dist > super::INTERACTION_DISTANCE {
                    "out_of_reach"
                } else if !visible {
                    "no_reference_face"
                } else {
                    "server_refused"
                };
                self.home_path_misses = self.home_path_misses.saturating_add(1);
                self.events.push(serde_json::json!({
                    "kind": "home_path_miss",
                    "position": gap,
                    "reason": reason,
                    "misses": self.home_path_misses,
                }));
                tracing::info!(position = ?gap, reason, misses = self.home_path_misses, "Home path bridge did not land");
                self.home_path_attempt = None;
                self.home_path_skip = Some((gap, now + Duration::from_secs(10)));
                if self.home_path_misses >= 3 {
                    self.home_path_misses = 0;
                    let back = [base[0] - sx, base[1], base[2] - sz];
                    if air(back) {
                        self.clear_pathfind_flags();
                        self.pathfind.start_go_to(
                            [back[0] as f32 + 0.5, back[1] as f32, back[2] as f32 + 0.5],
                            1.5,
                            now,
                        );
                        self.pursue(super::Objective::SecureShelter, "Stepping back to bridge toward home");
                        return true;
                    }
                }
            } else {
                return true;
            }
        }
        let scan_throttled = self
            .home_path_scan_log
            .borrow()
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(5));
        if !scan_throttled {
            let at_feet = id([base[0] + sx, base[1], base[2] + sz]);
            let at_head = id([base[0] + sx, base[1] + 1, base[2] + sz]);
            self.events.push(serde_json::json!({
                "kind": "home_path_scan",
                "position": [base[0] + sx, base[1], base[2] + sz],
                "at_feet": at_feet,
                "at_head": at_head,
            }));
            *self.home_path_scan_log.borrow_mut() = Some(now);
        }
        for dy in -1..=2 {
            let ahead = [base[0] + sx, base[1] + dy, base[2] + sz];
            if let Some(block) = id(ahead)
                && super::terrain::natural_solid(block)
                && !super::terrain::is_constructed(block)
                && super::terrain::first_constructed(stream, collisions, ahead, &own).is_none()
                && air([ahead[0], ahead[1] + 1, ahead[2]])
            {
                self.clear_pathfind_flags();
                super::close(player);
                super::select_tool(player, "_pickaxe");
                self.mine = Some(ahead);
                self.mine_exact = true;
                self.events.push(serde_json::json!({
                    "kind": "home_path_block",
                    "action": "break",
                    "position": ahead,
                    "block": block,
                }));
                tracing::info!(position = ?ahead, %block, "Cutting a natural step toward our home door");
                self.pursue(super::Objective::SecureShelter, "Cutting a passage toward our home door");
                return true;
            }
        }
        let gap = [base[0] + sx, base[1] - 1, base[2] + sz];
        if !self.is_home_approach_cell(gap, stream.current_dimension())
            && (air(gap)
                || matches!(id(gap), Some("minecraft:water" | "minecraft:flowing_water")))
            && air([gap[0], gap[1] + 1, gap[2]])
            && self
                .home_path_skip
                .is_none_or(|(cell, until)| cell != gap || now >= until)
        {
            let support = [gap[0], gap[1] - 1, gap[2]];
            let face = 1;
            if let Some((slot, material)) = super::repair::fill_material(player)
                && id(support).is_some_and(super::terrain::natural_solid)
            {
                let (visible, dist) = face_visible(support, face, feet);
                if !visible {
                    let reason = if dist > super::INTERACTION_DISTANCE {
                        "out_of_reach"
                    } else {
                        "no_reference_face"
                    };
                    self.events.push(serde_json::json!({
                        "kind": "home_path_miss",
                        "position": gap,
                        "reason": reason,
                    }));
                    tracing::info!(position = ?gap, reason, "Cannot see a placement face toward our home door");
                    return false;
                }
                self.clear_pathfind_flags();
                super::close(player);
                super::equip(player, slot, stream.local_player_runtime_id());
                self.use_block = Some((support, true));
                self.use_face = Some(face);
                self.home_path_attempt = Some((gap, face, now, material.to_owned()));
                self.events.push(serde_json::json!({
                    "kind": "home_path_block",
                    "action": "place",
                    "position": gap,
                    "block": material,
                }));
                tracing::info!(position = ?gap, %material, "Bridging a gap toward our home door");
                self.pursue(super::Objective::SecureShelter, "Bridging toward our home door");
                return true;
            }
            for ddx in -2..=2 {
                for ddz in -2..=2 {
                    let c = [base[0] + ddx, base[1] - 1, base[2] + ddz];
                    if matches!(
                        id(c),
                        Some("minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt")
                    ) && super::terrain::first_constructed(stream, collisions, c, &own).is_none()
                    {
                        self.clear_pathfind_flags();
                        super::close(player);
                        super::select_tool(player, "_shovel");
                        self.mine = Some(c);
                        self.mine_exact = true;
                        self.events.push(serde_json::json!({
                            "kind": "home_path_block",
                            "action": "gather",
                            "position": c,
                        }));
                        self.pursue(
                            super::Objective::SecureShelter,
                            "Gathering dirt to bridge toward our home door",
                        );
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Nearest dry standing cell around a player stuck in water.
fn nearest_dry_stand(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    for radius in 1..=12_i32 {
        let mut best: Option<([i32; 3], f32)> = None;
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                for dy in -4..=4 {
                    let p = [base[0] + dx, base[1] + dy, base[2] + dz];
                    if super::terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                        .is_some_and(super::terrain::natural_solid)
                        && super::terrain::identifier(stream, collisions, p) == Some("minecraft:air")
                        && super::terrain::identifier(stream, collisions, [p[0], p[1] + 1, p[2]])
                            == Some("minecraft:air")
                    {
                        let d = ((p[0] as f32 + 0.5 - feet[0]).powi(2)
                            + (p[2] as f32 + 0.5 - feet[2]).powi(2))
                            .sqrt();
                        if best.is_none_or(|(_, bd)| d < bd) {
                            best = Some((p, d));
                        }
                    }
                }
            }
        }
        if let Some((p, _)) = best {
            return Some([p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5]);
        }
    }
    None
}

impl Gear {
    /// Free a wedged player at its current feet before a route leg is replanned.
    /// Digs natural blocks freely; places only a small bounded number of fill
    /// blocks underfoot when nothing else works. Nothing is taken.
    pub(in crate::play::gear) fn route_unstuck(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        place_limit: u32,
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let air = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tall_grass"
                        | "minecraft:fern"
                )
            )
        };
        if let Some(cell) = self.home_route_unstuck_target {
            if air(cell) {
                self.events.push(serde_json::json!({
                    "kind": "route_unstuck_broke", "cell": cell, "position": feet,
                }));
                tracing::info!(cell = ?cell, position = ?feet, "Unstuck block break confirmed");
                self.mine = None;
                self.mine_exact = false;
                self.home_route_unstuck_target = None;
                self.home_route_unstuck_failures = 0;
                return false;
            }
            if now.saturating_sub(self.home_route_unstuck_sent_at) < Duration::from_secs(4) {
                return true;
            }
            self.home_route_unstuck_failures = self.home_route_unstuck_failures.saturating_add(1);
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_break_failed", "reason": "no_ack",
                "cell": cell, "position": feet,
                "failures": self.home_route_unstuck_failures,
            }));
            tracing::info!(
                cell = ?cell, failures = self.home_route_unstuck_failures,
                "Unstuck dig got no server break acknowledgement"
            );
            self.mine = None;
            self.mine_exact = false;
            self.home_route_unstuck_target = None;
            if self.home_route_unstuck_failures >= 2 {
                if !self.home_route_unstuck_failed_cells.contains(&cell) {
                    self.home_route_unstuck_failed_cells.push(cell);
                }
                self.home_route_unstuck_failures = 0;
                self.home_route_unstuck_cooldown = now + Duration::from_secs(4);
                return false;
            }
            self.home_route_unstuck_cooldown = now + Duration::from_secs(2);
            return true;
        }
        if now < self.home_route_unstuck_cooldown {
            return true;
        }
        let own = self.own_structure_cells(stream.current_dimension());
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let face_visible = |cell: [i32; 3]| -> (bool, f32) {
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            let aim = sim::Vec3::new(
                (cell[0] as f64) + 0.5,
                (cell[1] as f64) + 0.5,
                (cell[2] as f64) + 0.5,
            );
            let delta = aim - eye;
            let dist = delta.length_squared().sqrt();
            let ray = world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten();
            (
                dist > 0.01
                    && dist <= f64::from(super::INTERACTION_DISTANCE)
                    && ray.is_some_and(|h| h.block_pos == cell),
                dist as f32,
            )
        };
        let candidates = [
            [base[0], base[1] + 2, base[2]],
            [base[0] + 1, base[1], base[2]],
            [base[0] - 1, base[1], base[2]],
            [base[0], base[1], base[2] + 1],
            [base[0], base[1], base[2] - 1],
        ];
        for cell in candidates {
            if self.home_route_unstuck_failed_cells.contains(&cell) || cell[1] < base[1] {
                continue;
            }
            let Some(block) = id(cell) else { continue };
            if !super::terrain::natural_solid(block)
                || super::terrain::is_constructed(block)
                || super::terrain::first_constructed(stream, collisions, cell, &own).is_some()
                || !air([cell[0], cell[1] + 1, cell[2]])
                || self.dig_refusal.is_some()
            {
                continue;
            }
            let (visible, dist) = face_visible(cell);
            if !visible {
                self.events.push(serde_json::json!({
                    "kind": "route_unstuck_blocked", "reason": "no_reach_or_face",
                    "cell": cell, "block": block, "position": feet, "distance": dist,
                }));
                continue;
            }
            self.clear_pathfind_flags();
            super::close(player);
            super::select_tool(player, "_pickaxe");
            self.mine = Some(cell);
            self.mine_exact = true;
            self.home_route_unstuck_target = Some(cell);
            self.home_route_unstuck_sent_at = now;
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_dig", "cell": cell,
                "block": block, "position": feet,
            }));
            tracing::info!(cell = ?cell, %block, position = ?feet, "Issued one unstuck dig");
            self.pursue(super::Objective::SecureShelter, "Home route: unstuck dig");
            return true;
        }
        if self.home_route_unstuck_places >= place_limit {
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_blocked", "reason": "place_limit",
                "cell": base, "position": feet,
            }));
            return false;
        }
        let target = [base[0], base[1] - 1, base[2]];
        let support = [base[0], base[1] - 2, base[2]];
        let Some((slot, material)) = super::repair::fill_material(player) else {
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_blocked", "reason": "no_fill",
                "cell": base, "position": feet,
            }));
            return false;
        };
        if self.is_home_approach_cell(target, stream.current_dimension()) {
            return false;
        }
        if !id(support).is_some_and(super::terrain::natural_solid) || !air(target) {
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_blocked", "reason": "no_support",
                "cell": base, "position": feet,
            }));
            return false;
        }
        let aim = super::terrain::face_center(support, 1);
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
        let delta = aim_vec - eye;
        let dist = delta.length_squared().sqrt();
        let visible = dist > 0.01
            && dist <= f64::from(super::INTERACTION_DISTANCE)
            && world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten()
                .is_some_and(|h| h.block_pos == support && h.face == 1);
        if !visible {
            self.events.push(serde_json::json!({
                "kind": "route_unstuck_blocked", "reason": "no_reference_face",
                "cell": base, "position": feet,
            }));
            return false;
        }
        self.clear_pathfind_flags();
        super::close(player);
        super::equip(player, slot, stream.local_player_runtime_id());
        self.use_block = Some((support, true));
        self.use_face = Some(1);
        self.home_route_unstuck_places = self.home_route_unstuck_places.saturating_add(1);
        self.events.push(serde_json::json!({
            "kind": "route_unstuck_place", "cell": target,
            "block": material, "position": feet,
            "placed": self.home_route_unstuck_places,
        }));
        tracing::info!(
            cell = ?target, %material, position = ?feet,
            placed = self.home_route_unstuck_places, "Unstuck placing fill underfoot"
        );
        self.pursue(super::Objective::SecureShelter, "Home route: unstuck step up");
        true
    }
}

impl Gear {
    /// Dig a natural-block tunnel or staircase toward home when the walkable
    /// route search cannot find a path. Uses the mine-once, server-confirmed
    /// break helper and never takes items.
    pub(in crate::play::gear) fn route_tunnel_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        home: [f32; 3],
        now: Duration,
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let air = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tall_grass"
                        | "minecraft:fern"
                )
            )
        };
        if let Some(cell) = self.home_route_unstuck_target {
            if air(cell) {
                self.events.push(serde_json::json!({
                    "kind": "route_tunnel_broke", "cell": cell, "position": feet,
                }));
                tracing::info!(cell = ?cell, position = ?feet, "Tunnel block break confirmed");
                self.mine = None;
                self.mine_exact = false;
                self.home_route_unstuck_target = None;
                self.home_route_unstuck_failures = 0;
                return false;
            }
            if now.saturating_sub(self.home_route_unstuck_sent_at) < Duration::from_secs(4) {
                return true;
            }
            self.home_route_unstuck_failures = self.home_route_unstuck_failures.saturating_add(1);
            self.events.push(serde_json::json!({
                "kind": "route_tunnel_break_failed", "reason": "no_ack",
                "cell": cell, "position": feet,
                "failures": self.home_route_unstuck_failures,
            }));
            self.mine = None;
            self.mine_exact = false;
            self.home_route_unstuck_target = None;
            if self.home_route_unstuck_failures >= 2 {
                if !self.home_route_unstuck_failed_cells.contains(&cell) {
                    self.home_route_unstuck_failed_cells.push(cell);
                }
                self.home_route_unstuck_failures = 0;
                self.home_route_unstuck_cooldown = now + Duration::from_secs(4);
                return false;
            }
            self.home_route_unstuck_cooldown = now + Duration::from_secs(2);
            return true;
        }
        if now < self.home_route_unstuck_cooldown || now < self.home_route_tunnel_cooldown {
            return true;
        }
        let feet_cell = base;
        if self.home_route_tunnel_cell == Some(feet_cell)
            && self.home_route_tunnel_tries >= 2
        {
            if !self.home_route_tunnel_failed_cells.contains(&feet_cell) {
                self.home_route_tunnel_failed_cells.push(feet_cell);
            }
            self.events.push(serde_json::json!({
                "kind": "route_tunnel_cell_failed", "reason": "two_tries",
                "cell": feet_cell, "position": feet,
            }));
            tracing::info!(cell = ?feet_cell, "Tunnel fuse exhausted for this feet cell");
            self.home_route_tunnel_cell = None;
            self.home_route_tunnel_tries = 0;
            self.home_route_tunnel_cooldown = now + Duration::from_secs(10);
            return false;
        }
        let dx = home[0] - feet[0];
        let dz = home[2] - feet[2];
        let sx = if dx.abs() >= dz.abs() {
            dx.signum() as i32
        } else {
            0
        };
        let sz = if sx == 0 { dz.signum() as i32 } else { 0 };
        let own = self.own_structure_cells(stream.current_dimension());
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let face_visible = |cell: [i32; 3]| -> bool {
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            let aim = sim::Vec3::new(
                (cell[0] as f64) + 0.5,
                (cell[1] as f64) + 0.5,
                (cell[2] as f64) + 0.5,
            );
            let delta = aim - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.block_pos == cell)
        };
        let candidates = [
            [base[0] + sx, base[1], base[2] + sz],
            [base[0] + sx, base[1] + 1, base[2] + sz],
            [base[0] + sx, base[1] + 2, base[2] + sz],
            [base[0], base[1] + 2, base[2]],
        ];
        for cell in candidates {
            if cell[1] < base[1]
                || cell[0] == base[0]
                    && cell[2] == base[2]
                    && cell[1] <= base[1]
                || self.home_route_unstuck_failed_cells.contains(&cell)
                || self.home_route_tunnel_failed_cells.contains(&cell)
                || !air([cell[0], cell[1] + 1, cell[2]])
            {
                continue;
            }
            let Some(block) = id(cell) else { continue };
            if !super::terrain::natural_solid(block)
                || super::terrain::is_constructed(block)
                || super::terrain::first_constructed(stream, collisions, cell, &own).is_some()
                || self.dig_refusal.is_some()
                || !face_visible(cell)
            {
                continue;
            }
            self.clear_pathfind_flags();
            super::close(player);
            super::select_tool(player, "_pickaxe");
            self.mine = Some(cell);
            self.mine_exact = true;
            self.home_route_unstuck_target = Some(cell);
            self.home_route_unstuck_sent_at = now;
            if self.home_route_tunnel_cell != Some(feet_cell) {
                self.home_route_tunnel_cell = Some(feet_cell);
                self.home_route_tunnel_tries = 0;
            }
            self.home_route_tunnel_tries = self.home_route_tunnel_tries.saturating_add(1);
            self.home_route_tunnel_cooldown = now + Duration::from_secs(5);
            self.events.push(serde_json::json!({
                "kind": "route_tunnel_dig", "cell": cell,
                "block": block, "position": feet,
                "tries": self.home_route_tunnel_tries,
            }));
            tracing::info!(cell = ?cell, %block, position = ?feet, "Issued one tunnel dig toward home");
            self.pursue(super::Objective::SecureShelter, "Home route: digging a tunnel toward home");
            return true;
        }
        self.events.push(serde_json::json!({
            "kind": "route_tunnel_blocked", "reason": "no_natural_step",
            "cell": base, "position": feet,
        }));
        false
    }
}
