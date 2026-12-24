//! Optional console observer, using ordinary inputs and the live collision palette.
pub(in crate::play) mod navigation;
pub(in crate::play) mod pathfind;
mod respawn_exit;
mod routes;
mod survival;
mod swim;
use super::input::Input;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use semantic_input::{ActionPhase, MovementButtons};
use std::time::Duration;
pub(super) use survival::hostile;
pub(crate) use survival::exposed;
pub(super) const ARRIVAL_DISTANCE: f32 = 0.15;

pub struct Observer {
    pub enabled: bool,
    pub work_goal: Option<[f32; 3]>,
    /// A brain gather_wood trip is active; its work goal outranks the
    /// survival retreat goal so the trip can leave the house for wood.
    pub wood_trip: bool,
    /// A brain hunt_animals or forage_food trip is active; keeps pursuit
    /// goals from being dropped on every small prey step or distant threat.
    pub hunt_trip: bool,
    /// Direct step for a committed built-ledge exit; bypasses the route
    /// search whose drop limit cannot reach a landing far below the ledge.
    pub(super) ledge_step: Option<[f32; 3]>,
    pub pit_swim_exclude: Option<([i32; 3], Duration)>,
    pub wading_shallow: bool,
    pub(super) ledge_exit_marked: bool,
    pub(super) ledge_walk_marked: bool,
    pub(super) ledge_walk_step: Option<[f32; 3]>,
    working: bool,
    swim: swim::Swim,
    swimming: bool,
    pub(super) crossing: Option<swim::WaterCrossing>,
    pub status: String,
    pub target: Option<i64>,
    work_target: Option<[i32; 3]>,
    recovering: bool,
    survival: survival::Survival,
    response: Option<survival::Response>,
    pub excavation_safe: bool,
    /// The gear is sitting still in a sealed shaft; do not explore or dig.
    pub holding_cover: bool,
    /// An emergency dig-in is active. While it lasts the observer must not
    /// route or mine on its own: an unfinished shaft would be opened by the
    /// route out, and a stuck hide would be walked away from.
    pub hide_active: bool,
    /// Next planned route step must mine this natural block before walking.
    pub dig_request: Option<[i32; 3]>,
    dig_target: Option<[i32; 3]>,
    dig_since: Duration,
    recovery_action: bool,
    pub(super) escaping: bool,
    /// The brain's flee choice is moving the player on a planned route. The
    /// retreat then only reports the threat, so one owner sets the direction.
    pub(super) flee_drives: bool,
    /// The brain's trip is walking a planned route, with no digging or placing.
    pub(super) walking_trip: bool,
    /// The current flee is driven by a ranged threat; serpentine the path.
    pub(super) ranged_pressure: bool,
    pub(super) engaging: bool,
    pub(super) in_melee: bool,
    combat_target: Option<u64>,
    pub(super) retreat_goal: Option<[f32; 3]>,
    next_target: Duration,
    dimension: Option<i32>,
    /// Last veto cell handed to route selection, with the dimension it
    /// was recorded in. A later tick in another dimension must not copy
    /// that refusal across to the same coordinates.
    noted_veto: Option<(i32, [i32; 3])>,
    jumping: bool,
    jump_until: Duration,
    jump_again: Duration,
    pub(super) navigation: navigation::Navigator,
    waypoint: Option<[f32; 3]>,
    best_distance: f32,
    stalled: Duration,
    last_update: Duration,
    last_feet: Option<[f32; 3]>,
    respawn_exit: respawn_exit::RespawnExit,
    wave: Option<(i64, Duration)>,
    wave_held: bool,
    waved_at: Vec<(i64, Duration)>,
    next_wave: Duration,
}

impl Observer {
    pub fn set_danger(&mut self, danger: Vec<([f32; 3], u32)>) {
        self.navigation.danger = danger;
    }

    pub fn replan(&mut self) {
        self.navigation.clear_route();
        self.waypoint = None;
        self.next_target = Duration::ZERO;
    }
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            work_goal: None,
            wood_trip: false,
            hunt_trip: false,
            ledge_step: None,
            pit_swim_exclude: None,
            wading_shallow: false,
            ledge_exit_marked: false,
            ledge_walk_marked: false,
            ledge_walk_step: None,
            working: false,
            swim: Default::default(),
            swimming: false,
            crossing: None,
            status: String::new(),
            target: None,
            work_target: None,
            recovering: false,
            survival: Default::default(),
            response: None,
            excavation_safe: false,
            holding_cover: false,
            hide_active: false,
            dig_request: None,
            dig_target: None,
            dig_since: Duration::ZERO,
            recovery_action: false,
            escaping: false,
            flee_drives: false,
            walking_trip: false,
            ranged_pressure: false,
            engaging: false,
            in_melee: false,
            combat_target: None,
            retreat_goal: None,
            next_target: Duration::ZERO,
            dimension: None,
            noted_veto: None,
            jumping: false,
            jump_until: Duration::ZERO,
            jump_again: Duration::ZERO,
            navigation: Default::default(),
            waypoint: None,
            best_distance: f32::INFINITY,
            stalled: Duration::ZERO,
            last_update: Duration::ZERO,
            last_feet: None,
            respawn_exit: respawn_exit::RespawnExit::default(),
            wave: None,
            wave_held: false,
            waved_at: Vec::new(),
            next_wave: Duration::ZERO,
        }
    }

    pub fn waving(&self) -> bool {
        self.wave.is_some()
    }

    pub fn route_blocked(&self) -> bool {
        self.navigation.route.is_empty() && !self.navigation.planning() && self.navigation.no_route
    }

    /// How the route toward `tree` stands after a block.
    /// `None` means that tree is not the route that just failed.
    /// A retreat toward some other point does not count.
    /// `tree` is a block coordinate; the route goal is the cell centre.
    /// The count is consecutive blocks of that same goal within twelve
    /// seconds. `unreachable` means the planner finished with no route.
    pub fn tree_route_block(&self, now: Duration, tree: Option<[i32; 3]>) -> Option<(u8, bool)> {
        let tree = tree?;
        let center = [
            tree[0] as f32 + 0.5,
            tree[1] as f32 + 0.5,
            tree[2] as f32 + 0.5,
        ];
        let same = |goal: [f32; 3]| {
            (goal[0] - center[0]).hypot(goal[2] - center[2]) <= 2.
                && (goal[1] - center[1]).abs() <= 2.
        };
        let count = self.navigation.blocks_toward(now, center);
        let blocked_this_tree = count.is_some();
        // A finished plan with no route. Destination None still counts
        // when this tree was the route just dropped: the standing
        // check fails before it records a destination. A retreat goal
        // does not, and neither does a plan that is already in place,
        // such as clearing foliage within reach.
        let failed_plan = self.navigation.plan_failed()
            && match self.navigation.destination {
                Some(goal) => same(goal),
                None => blocked_this_tree,
            };
        if !blocked_this_tree && !failed_plan {
            return None;
        }
        Some((count.unwrap_or(1), failed_plan))
    }

    fn block_route(&mut self, now: Duration) {
        self.navigation.blocked(now);
        self.waypoint = None;
        self.stalled = Duration::ZERO;
    }

    /// Set the sorted cells of the bot's own refuge that no route may cut.
    pub fn protect_refuge(&mut self, cells: Vec<[i32; 3]>) {
        if self.navigation.own_refuge != cells {
            self.navigation.own_refuge = cells;
            self.navigation.clear_route();
            self.waypoint = None;
        }
    }

    /// The structure guard refused `cell` in `dimension` on an earlier
    /// tick. Remember it and drop any route that would mine it, so the
    /// next plan walks around the refusal instead of retrying it. The
    /// guard itself is unchanged, and the same coordinates in another
    /// dimension stay open. Callers report the same cell on later
    /// ticks; record it once, in the dimension where it was refused.
    pub fn note_refused_dig(&mut self, dimension: i32, cell: Option<[i32; 3]>) {
        let Some(cell) = cell else {
            return;
        };
        if self.noted_veto.is_some_and(|(_, noted)| noted == cell) {
            return;
        }
        self.noted_veto = Some((dimension, cell));
        self.navigation.refuse_dig(dimension, cell);
        if self.dig_target == Some(cell) {
            self.dig_target = None;
        }
    }

    pub fn set_work_goal(
        &mut self,
        working: bool,
        goal: Option<[f32; 3]>,
        target: Option<[i32; 3]>,
        recovering: bool,
        descending: bool,
        recovery_action: bool,
        bold_drop: bool,
    ) {
        self.working = working;
        self.navigation.bold_drop = bold_drop;
        let prev_recovery_action = self.recovery_action;
        self.recovery_action = recovery_action;
        let recovering = recovering && goal.is_some();
        if self.recovering != recovering {
            tracing::info!(
                recovering,
                ?goal,
                "Observer terrain recovery priority changed"
            );
        }
        let change_limit = if self.wood_trip || self.hunt_trip { 2.2 } else { 1.0 };
        let changed = match (self.work_goal, goal) {
            (Some(a), Some(b)) => {
                (a[0] - b[0]).hypot(a[2] - b[2]) > change_limit
                    || (a[1] - b[1]).abs() > 1.5
            }
            (a, b) => a != b,
        };
        let work_controls_route =
            !self.escaping || recovery_action || self.wood_trip || self.hunt_trip;
        if self.crossing.is_none()
            && ((work_controls_route && (changed || self.work_target != target))
                || (self.escaping && prev_recovery_action != recovery_action)
                || self.recovering != recovering
                || self.navigation.descend_only != descending)
        {
            self.navigation.clear_route();
            self.waypoint = None;
        }
        self.work_goal = goal;
        self.work_target = target;
        self.recovering = recovering;
        // Route-level dig moves mine single natural blocks under the
        // same construction and fluid vetoes as the excavation
        // machinery. They are allowed whenever the bot is not actively
        // fleeing: after any hit, the old gate forbade digging for
        // seconds at a time, so a hurt bot stood before a one-block
        // wall on its tree route with "no walkable route found".
        self.navigation.allow_dig = self.excavation_safe || recovery_action || !self.escaping;
        self.navigation.descend_only = descending;
        // Only require a checked return step during pit-escape recovery, not normal exploration or gathering.
        let require_return = self.recovering && !self.escaping;
        if self.navigation.require_return != require_return {
            self.navigation.clear_route();
            self.waypoint = None;
        }
        self.navigation.require_return = require_return;
        if descending {
            self.jump_until = Duration::ZERO;
        }
    }

    /// Refresh survival decisions before work chooses its actions for this frame.
    pub fn assess_survival(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        eye: [f32; 3],
        feet: Option<[f32; 3]>,
        elapsed: Duration,
        health: Option<f32>,
        armed: bool,
        dark: bool,
        attack_reach: f32,
        retaliation_target: Option<u64>,
        desperate: bool,
        death_nest: Option<[f32; 3]>,
        covered: bool,
    ) {
        if self.dimension != Some(stream.current_dimension()) {
            self.dimension = Some(stream.current_dimension());
            self.target = None;
            self.crossing = None;
            self.navigation.reset_keeping_memory();
            self.survival = Default::default();
        }
        self.in_melee = false;
        self.combat_target = None;
        self.retreat_goal = None;
        self.response = None;
        self.excavation_safe = false;
        let Some(feet) = feet.filter(|p| p.iter().all(|v| v.is_finite())) else {
            return;
        };
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        self.survival.avoid = death_nest;
        let mut response = self.survival.update(
            stream,
            &world,
            feet,
            health,
            elapsed,
            armed,
            dark,
            retaliation_target,
            desperate,
            covered,
            self.walking_trip,
        );
        self.retreat_goal = response
            .as_ref()
            .filter(|r| r.engage.is_none())
            .map(|r| r.goal);
        self.combat_target = response.as_ref().and_then(|r| r.engage);
        let close_combat = self
            .combat_target
            .and_then(|id| stream.authority().actor(id))
            .and_then(|actor| actor.bounding_box())
            .is_some_and(|(min, max)| {
                let squared: f32 = (0..3)
                    .map(|i| ((min[i] + max[i]) * 0.5 - eye[i]).powi(2))
                    .sum();
                squared < (attack_reach - 0.2).max(0.0).powi(2)
            });
        self.in_melee = close_combat;
        // A flight walking its own route keeps it. Live, each change of the
        // retreat's answer cleared that route and a drowned gained three blocks.
        let flight_keeps_route =
            self.flee_drives && response.as_ref().is_none_or(|r| r.engage.is_none());
        if !flight_keeps_route
            && (self.escaping != response.is_some()
                || response.as_ref().is_some_and(|r| r.changed))
        {
            self.navigation.clear_route();
            self.waypoint = None;
        }
        if let Some(retreat) = response.as_mut().filter(|r| !r.path.is_empty()) {
            let steps = std::mem::take(&mut retreat.path);
            if !self.flee_drives {
                self.navigation.follow(steps, retreat.goal);
            }
        }
        self.escaping = response.is_some();
        self.ranged_pressure = response.as_ref().is_some_and(|r| r.ranged);
        self.excavation_safe =
            self.survival
                .can_excavate(stream, &world, feet, elapsed, retaliation_target);
        self.response = response;
    }

    /// Whether a movement that outranks a cut-off platform hold is active.
    pub fn night_hold_blocked(&self) -> bool {
        self.swimming
            || self.crossing.is_some()
            || self.navigation.pending_crossing.is_some()
            || self.retreat_goal.is_some()
    }

    pub fn navigation_route_empty(&self) -> bool {
        self.navigation.route.is_empty()
    }

    pub fn update(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        input: &mut Input,
        eye: [f32; 3],
        feet: Option<[f32; 3]>,
        rotation: [f32; 2],
        elapsed: Duration,
        delta: Duration,
        in_water: bool,
    ) {
        self.dig_request = None;
        input.movement = [0.; 2];
        input.look = [0.; 2];
        input.buttons = MovementButtons::default();
        input.sprint = ActionPhase::default();
        input.sneak = ActionPhase::default();
        let was_jumping = self.jumping;
        self.jumping = false;
        input.jump = ActionPhase {
            released: was_jumping,
            ..Default::default()
        };
        if elapsed.saturating_sub(self.last_update) > Duration::from_secs(1) {
            self.navigation.clear_route();
            self.waypoint = None;
            self.stalled = Duration::ZERO;
        }
        self.last_update = elapsed;
        let Some(feet) = feet.filter(|p| p.iter().all(|v| v.is_finite())) else {
            self.status = "Explorer: waiting for player position | O manual".into();
            return;
        };
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        self.respawn_exit.observe(feet, elapsed, elapsed);
        if self.respawn_exit.active() {
            self.escaping = true;
            if let Some(dig) = self.respawn_exit.pending_dig() {
                self.dig_request = Some(dig);
            }
            if let Some(status) = self.respawn_exit.drive(
                stream,
                collisions,
                &world,
                feet,
                elapsed,
                input,
                rotation,
                eye,
                delta,
                &mut self.jumping,
                &mut self.jump_until,
                &mut self.jump_again,
            ) {
                self.status = status;
                return;
            }
            // The exit stood down: let survival and the brain's choice own
            // this tick instead of leaving escaping latched on a dead route.
            self.escaping = false;
        }
        let close_combat = self.in_melee;
        let response = self.response.take();
        // Only a checked emergency cut or immediate refuge closure can interrupt retreat.
        let response_allowed = !self.recovery_action || close_combat;
        let escape = response.filter(|r| {
            // A fight still interrupts a flight that already has its route.
            response_allowed && (r.engage.is_some() || !self.flee_drives)
        });
        self.engaging = escape.as_ref().is_some_and(|r| r.engage.is_some());
        if close_combat && !in_water {
            self.navigation.clear_route();
            // Keep ideal melee spacing (~2.0-2.6 blocks) and gently strafe over verified ground.
            if let Some(actor) = self
                .combat_target
                .and_then(|id| stream.authority().actor(id))
            {
                let dx = actor.position[0] - feet[0];
                let dz = actor.position[2] - feet[2];
                let dist = dx.hypot(dz);
                if dist > 0.05 {
                    let yaw = rotation[1].to_radians();
                    let forward = [-yaw.sin(), yaw.cos()];
                    let right = [yaw.cos(), yaw.sin()];
                    let mut desired = [0.0_f32, 0.0_f32];
                    if dist < 2.0 {
                        let back = [feet[0] - forward[0] * 0.9, feet[2] - forward[1] * 0.9];
                        if navigation::standing(&world, back[0], back[1], feet[1])
                            .is_some_and(|p| (p[1] - feet[1]).abs() <= 0.6)
                        {
                            desired[1] = -0.8;
                        }
                    }
                    let side = if (elapsed.as_millis() / 1200) % 2 == 0 {
                        1.0_f32
                    } else {
                        -1.0_f32
                    };
                    let strafe = [
                        feet[0] + right[0] * side * 0.8,
                        feet[2] + right[1] * side * 0.8,
                    ];
                    if navigation::standing(&world, strafe[0], strafe[1], feet[1])
                        .is_some_and(|p| (p[1] - feet[1]).abs() <= 0.6)
                    {
                        desired[0] = side * 0.45;
                    }
                    input.movement = desired;
                    input.buttons = MovementButtons {
                        forward: desired[1] > 0.2,
                        backward: desired[1] < -0.2,
                        left: desired[0] < -0.2,
                        right: desired[0] > 0.2,
                    };
                }
                self.status = match actor.kind {
                    protocol::ActorKind::Player { .. } => {
                        "Survival: defending against attacker | O manual".into()
                    }
                    _ => "Survival: fighting hostile mob | O manual".into(),
                };
            } else {
                self.status = "Survival: fighting hostile mob | O manual".into();
            }
            return;
        }
        // Exploring from a sealed shaft would dig out through its plug.
        if self.holding_cover && !in_water {
            self.navigation.clear_route();
            self.waypoint = None;
            self.wave = None;
            self.wave_held = false;
            input.attack = ActionPhase::default();
            self.status = "Survival: holding still in sealed cover | O manual".into();
            return;
        }
        // An active hide owns the tick. Without a fight or flee response and
        // without gear work there is nothing for the explorer to do: routes
        // and their digs only reopen the shaft or walk out of it. Hold here
        // until the dig-in places its plug, the hide ends, water takes over
        // or the time limit releases it. The melee branch above still wins.
        if self.hide_active
            && !in_water
            && escape.is_none()
            && self.work_goal.is_none()
            && self.work_target.is_none()
            && !self.recovering
        {
            self.navigation.clear_route();
            self.waypoint = None;
            self.wave = None;
            self.wave_held = false;
            input.attack = ActionPhase::default();
            self.status = "Survival: holding still in dug shaft | O manual".into();
            return;
        }
        // Personality: wave at another player. When a player is 4-14 blocks
        // away and we are not fighting, fleeing, swimming or mid-mine, stop,
        // face them and swing the arm three times. The 4-block floor plus a
        // facing check keeps the swing a greeting: melee only connects
        // inside attack reach with a targeted actor, far inside 4 blocks.
        if !in_water {
            if self.wave.is_none()
                && escape.is_none()
                && self.work_target.is_none()
                && elapsed >= self.next_wave
            {
                self.waved_at
                    .retain(|(_, at)| elapsed.saturating_sub(*at) < Duration::from_secs(300));
                let candidate = stream
                    .authority()
                    .present_remote_players()
                    .filter(|a| !self.waved_at.iter().any(|(id, _)| *id == a.unique_id))
                    .map(|a| (a, (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])))
                    .filter(|(a, d)| {
                        (4.0..=14.0).contains(d) && (a.position[1] - feet[1]).abs() < 6.
                    })
                    .min_by(|a, b| a.1.total_cmp(&b.1));
                if let Some((actor, _)) = candidate {
                    self.wave = Some((actor.unique_id, elapsed));
                    self.wave_held = false;
                    self.waved_at.push((actor.unique_id, elapsed));
                    tracing::info!(player = actor.unique_id, "Observer waving at nearby player");
                }
            }
            if let Some((id, started)) = self.wave {
                let actor = stream
                    .authority()
                    .present_remote_players()
                    .find(|a| a.unique_id == id);
                let phase = elapsed.saturating_sub(started);
                let distance =
                    actor.map(|a| (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]));
                if actor.is_none()
                    || phase > Duration::from_millis(1600)
                    || distance.is_some_and(|d| d > 18.)
                {
                    self.wave = None;
                    self.wave_held = false;
                    self.next_wave = elapsed + Duration::from_secs(30);
                    input.attack = ActionPhase::default();
                } else if let Some(actor) = actor {
                    steer(
                        input,
                        rotation,
                        eye,
                        [
                            actor.position[0],
                            actor.position[1] + 1.4,
                            actor.position[2],
                        ],
                        delta,
                    );
                    let millis = phase.as_millis();
                    let held = [0_u128, 450, 900]
                        .into_iter()
                        .any(|offset| (offset..offset + 180).contains(&millis));
                    input.attack = ActionPhase {
                        pressed: held && !self.wave_held,
                        held,
                        released: !held && self.wave_held,
                    };
                    self.wave_held = held;
                    let name = stream
                        .authority()
                        .actor_display_name(id)
                        .map(|n| crate::app::terminal(&n))
                        .unwrap_or_else(|| "player".into());
                    self.status = format!("Observer: waving at {name} | O manual");
                    return;
                }
            }
        }
        if in_water && !self.wading_shallow {
            if self.wood_trip
                && self.work_target.is_none()
                && let Some(goal) = self.work_goal
            {
                pathfind::swim_toward(
                    input,
                    rotation,
                    eye,
                    feet,
                    goal,
                    delta,
                    &mut self.jumping,
                );
                self.swimming = true;
                self.status = "Pathfind: swimming toward work goal | O manual".into();
                return;
            }
            if !self.swimming {
                self.navigation.clear_route();
                self.swim = Default::default();
            }
            self.swimming = true;
            if let Some(c) = &mut self.crossing {
                c.entered_water = true;
                if elapsed.saturating_sub(c.started_at) > Duration::from_secs(50) {
                    let shore = c.shore;
                    self.crossing = None;
                    self.navigation
                        .avoid_shore(shore, elapsed + Duration::from_secs(90));
                }
            }
            self.status = self
                .swim
                .update(
                    &world,
                    feet,
                    eye,
                    rotation,
                    input,
                    elapsed,
                    delta,
                    self.crossing.as_ref(),
                    self.pit_swim_exclude.map(|(cell, _)| cell),
                )
                .into();
            // A cut just over the waterline: the gear is mining a way out.
            if let Some(cell) = self.work_target {
                let air = |p| {
                    super::gear::terrain::identifier(stream, collisions, p)
                        == Some("minecraft:air")
                };
                let column = feet.map(|v| v.floor() as i32);
                let beside = (cell[0] - column[0]).abs() + (cell[2] - column[2]).abs() == 1;
                if beside && air([column[0], cell[1], column[2]]) {
                    let lower_open = air([cell[0], cell[1] - 1, cell[2]]);
                    self.swim.face_cut(input, feet, cell, lower_open);
                }
            }
            if let Some(cell) = self.swim.dig {
                let diggable = super::gear::terrain::identifier(stream, collisions, cell)
                    .is_some_and(navigation::diggable)
                    && !super::gear::terrain::constructed_near(stream, collisions, cell, 2)
                    && !super::gear::terrain::threatens_structure(
                        stream,
                        collisions,
                        cell,
                        &[],
                    )
                    && !self
                        .navigation
                        .dig_refused(stream.current_dimension(), cell);
                if diggable {
                    self.dig_request = Some(cell);
                    self.status =
                        "Swimming: mining a natural bank block to climb out | O manual".into();
                }
            }
            return;
        }
        if self.swimming {
            if !self.wading_shallow {
                self.navigation.clear_route();
            }
            self.swimming = false;
            if let Some(c) = self.crossing {
                let shore_dist = (feet[0] - c.shore[0]).hypot(feet[2] - c.shore[2]);
                let launch_dist = (feet[0] - c.launch[0]).hypot(feet[2] - c.launch[2]);
                let far_bank = shore_dist < launch_dist && launch_dist >= 6.5;
                if shore_dist <= 2.5 || far_bank {
                    tracing::info!(?feet, shore = ?c.shore, launch_dist, "Observer completed water crossing onto new shore");
                    self.crossing = None;
                } else if c.entered_water {
                    tracing::info!(?feet, shore = ?c.shore, launch_dist, "Observer climbed back onto departure shore; retrying another crossing");
                    self.crossing = None;
                    self.navigation
                        .avoid_shore(c.shore, elapsed + Duration::from_secs(90));
                }
            }
        }
        if self.engaging || self.navigation.descend_only || self.wood_trip {
            self.crossing = None;
            self.navigation.pending_crossing = None;
        } else if self.crossing.is_none() {
            if let Some(c) = self.navigation.pending_crossing.take() {
                self.crossing = Some(c);
                self.navigation.clear_route();
                self.waypoint = None;
            }
        }
        if let Some(c) = self.crossing {
            if elapsed.saturating_sub(c.started_at) > Duration::from_secs(20) {
                tracing::info!(launch = ?c.launch, shore = ?c.shore, "Water crossing launch timed out; choosing another shore");
                self.crossing = None;
                self.navigation
                    .avoid_shore(c.shore, elapsed + Duration::from_secs(90));
                self.navigation.clear_route();
                self.waypoint = None;
            } else if (feet[0] - c.launch[0]).hypot(feet[2] - c.launch[2]) < 0.55
                && (feet[1] - c.launch[1]).abs() < 1.0
            {
                // At the checked shoreline launch: step directly into open water toward the opposite shore.
                steer(
                    input,
                    rotation,
                    eye,
                    [c.water_step[0], eye[1], c.water_step[2]],
                    delta,
                );
                let yaw = (-(c.water_step[0] - feet[0]))
                    .atan2(c.water_step[2] - feet[2])
                    .to_degrees();
                let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
                input.movement = [sin, cos];
                input.buttons = MovementButtons {
                    right: sin > 0.1,
                    left: sin < -0.1,
                    forward: cos > 0.1,
                    backward: cos < -0.1,
                };
                if (c.water_step[1] > feet[1] + 0.05 || (elapsed.as_millis() / 900) % 2 == 0)
                    && elapsed >= self.jump_again
                {
                    self.jump_until = elapsed + Duration::from_millis(450);
                    self.jump_again = elapsed + Duration::from_millis(900);
                }
                self.jumping = elapsed < self.jump_until;
                input.jump = ActionPhase {
                    pressed: self.jumping && !was_jumping,
                    held: self.jumping,
                    released: !self.jumping && was_jumping,
                };
                self.status =
                    "Explorer: stepping into water to cross to opposite shore | O manual".into();
                return;
            }
        }
        // A committed ledge exit: the landing is far below the route search's
        // drop limit, so drive the checked step off the edge directly. The
        // gear owns the commitment and clears this when the player lands.
        if let Some(step) = self.ledge_step
            && (escape.is_none() || self.ledge_exit_marked)
        {
            let aim = [step[0], eye[1], step[2]];
            steer(input, rotation, eye, aim, delta);
            let yaw = (-(step[0] - feet[0])).atan2(step[2] - feet[2]).to_degrees();
            let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
            input.movement = [sin, cos];
            input.buttons = MovementButtons {
                right: sin > 0.1,
                left: sin < -0.1,
                forward: cos > 0.1,
                backward: cos < -0.1,
            };
            self.status = "Explorer: stepping off a built ledge to known ground | O manual".into();
            return;
        }
        // Walking to another platform cell: the checked step owns movement.
        if let Some(step) = self.ledge_walk_step
            && (escape.is_none() || self.ledge_walk_marked)
        {
            let aim = [step[0], eye[1], step[2]];
            steer(input, rotation, eye, aim, delta);
            let yaw = (-(step[0] - feet[0])).atan2(step[2] - feet[2]).to_degrees();
            let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
            input.movement = [sin, cos];
            input.buttons = MovementButtons {
                right: sin > 0.1,
                left: sin < -0.1,
                forward: cos > 0.1,
                backward: cos < -0.1,
            };
            self.status = "Explorer: walking to a platform cell with a safe drop | O manual".into();
            return;
        }
        let vertical_motion = self
            .last_feet
            .is_some_and(|previous| (feet[1] - previous[1]).abs() > 0.02);
        self.last_feet = Some(feet);
        self.navigation.routes_memory.observe(
            &world,
            stream.current_dimension(),
            feet,
            self.work_goal,
        );
        self.navigation.visit(feet, elapsed);
        let mut players: Vec<_> = stream
            .authority()
            .present_remote_players()
            .filter(|_| !self.working)
            .filter(|a| a.position.iter().all(|v| v.is_finite()))
            .collect();
        players.sort_unstable_by_key(|a| a.unique_id);
        let previous_target = self.target;
        if players.is_empty() {
            self.target = None;
        } else if elapsed >= self.next_target
            || !players.iter().any(|a| Some(a.unique_id) == self.target)
        {
            let index = players
                .iter()
                .position(|a| Some(a.unique_id) == self.target)
                .map_or(0, |i| (i + 1) % players.len());
            self.target = Some(players[index].unique_id);
            self.next_target = elapsed + Duration::from_secs(40);
        }
        let target = players.iter().find(|a| Some(a.unique_id) == self.target);
        let crossing_launch = self.crossing.filter(|_| !self.wood_trip).map(|c| c.launch);
        // Run-home precedence: while fleeing (not engaging), a committed
        // work goal within sprint range — the refuge the gear is securing —
        // outranks the away-from-mob retreat goal. Running to a door ends
        // chases that open-ground retreats only prolong.
        let run_home = escape.as_ref().is_some_and(|e| e.engage.is_none())
            && self.work_goal.is_some_and(|g| {
                (g[0] - feet[0]).hypot(g[2] - feet[2]) <= 32. && (g[1] - feet[1]).abs() <= 14.
            });
        let goal = crossing_launch
            .or_else(|| {
                if (self.wood_trip || self.hunt_trip) && self.work_goal.is_some() {
                    self.work_goal
                } else if run_home {
                    self.work_goal
                } else {
                    escape.as_ref().map(|e| e.goal)
                }
            })
            .or(self.work_goal)
            .or_else(|| target.map(|a| a.position));
        // Close-range direct pursuit during a hunt avoids stalling on A*
        // replanning every time a panicked sheep hops two blocks after a hit.
        if self.hunt_trip
            && self.work_target.is_none()
            && crossing_launch.is_none()
            && escape.as_ref().is_none_or(|e| e.engage.is_none())
            && let Some(target_pos) = self.work_goal
        {
            let dx = target_pos[0] - feet[0];
            let dz = target_pos[2] - feet[2];
            let hdist = dx.hypot(dz);
            if (1.1..=4.5).contains(&hdist) && (target_pos[1] - feet[1]).abs() <= 1.5 {
                let step = 0.85_f32.min(hdist) / hdist.max(0.01);
                let sx = feet[0] + dx * step;
                let sz = feet[2] + dz * step;
                if let Some(next_stand) = navigation::standing(&world, sx, sz, feet[1])
                    && (next_stand[1] - feet[1]).abs() <= 1.05
                    && let Some(need_jump) = navigation::passage_with_drop(
                        &world,
                        feet,
                        next_stand,
                        self.navigation.drop_limit(),
                    )
                {
                    steer(input, rotation, eye, [target_pos[0], eye[1], target_pos[2]], delta);
                    let yaw = (-dx).atan2(dz).to_degrees();
                    let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
                    input.movement = [sin, cos];
                    input.buttons = MovementButtons {
                        right: sin > 0.1,
                        left: sin < -0.1,
                        forward: cos > 0.1,
                        backward: cos < -0.1,
                    };
                    input.sprint.held = hdist > 2.6;
                    if need_jump && elapsed >= self.jump_again {
                        self.jump_until = elapsed + Duration::from_millis(650);
                        self.jump_again = elapsed + Duration::from_millis(950);
                    }
                    self.jumping = elapsed < self.jump_until;
                    input.jump = ActionPhase {
                        pressed: self.jumping && !was_jumping,
                        held: self.jumping,
                        released: !self.jumping && was_jumping,
                    };
                    self.status = "Hunting: closing on prey | O manual".into();
                    return;
                }
            }
        }
        let name = target
            .and_then(|a| stream.authority().actor_display_name(a.unique_id))
            .map(|n| crate::app::terminal(&n))
            .unwrap_or_else(|| "player".into());
        if previous_target != self.target && escape.is_none() {
            self.navigation.clear_route();
            tracing::info!(target = ?self.target, nearby = players.len(), "Observer selected player");
        }
        if let (Some(goal), Some(previous)) = (goal, self.navigation.destination) {
            if (goal[0] - previous[0]).hypot(goal[2] - previous[2]) > 4.
                || (goal[1] - previous[1]).abs() > 3.
            {
                self.navigation.clear_route();
            }
        }
        if let Some(goal) = goal
            .filter(|_| escape.is_none() && self.work_target.is_none() && crossing_launch.is_none())
        {
            let distance = (goal[0] - eye[0]).hypot(goal[2] - eye[2]);
            let arrival = if self.recovering {
                ARRIVAL_DISTANCE
            } else if self.work_goal.is_some() {
                0.7
            } else {
                4.5
            };
            let landed = if self.recovering {
                (goal[1] - feet[1]).abs() < 0.15
            } else if self.wood_trip && goal[1] < feet[1] - 1.0 {
                // A tree stand under the house platform is within 3 m of
                // the eye while the player is still on the planks. That
                // used to count as arrival, and gather wood stopped on
                // the lip instead of dropping to the trunk.
                false
            } else {
                (goal[1] - eye[1]).abs() < 3.
            };
            if distance < arrival && landed {
                self.navigation.clear_route();
                steer(input, rotation, eye, goal, delta);
                self.status = if self.work_goal.is_some() {
                    "Gathering: reached work site | O manual".into()
                } else {
                    format!("Observer: watching {name} ({distance:.0} m) | O manual")
                };
                return;
            }
        }
        while self.navigation.route.front().is_some_and(|p| {
            (p[0] - feet[0]).hypot(p[2] - feet[2]) < ARRIVAL_DISTANCE
                && (p[1] - feet[1]).abs() < 0.3
        }) {
            self.navigation.route.pop_front();
            self.navigation.route_breaks.pop_front();
        }
        self.navigation.plan(
            stream,
            collisions,
            &world,
            feet,
            goal,
            self.work_target
                .filter(|_| escape.is_none() && crossing_launch.is_none()),
            rotation[1],
            elapsed,
        );
        let Some(next) = self.navigation.route.front().copied() else {
            let action = if self.navigation.planning() {
                "planning route"
            } else {
                "no walkable route found"
            };
            self.status = if self.recovering {
                format!("Recovery: {action} toward a safe exit | O manual")
            } else if self.engaging {
                format!("Survival: {action} to reach hostile mob | O manual")
            } else if escape.is_some() {
                format!("Survival: {action} to escape | O manual")
            } else {
                format!("Explorer: {action} | O manual")
            };
            let threats: Vec<_> = stream
                .authority()
                .remote_actors()
                .filter(|a| hostile(a) && a.position.iter().all(|v| v.is_finite()))
                .filter(|a| (a.position[1] - feet[1]).abs() <= 6.)
                .collect();
            let clearance = |p: [f32; 3]| {
                threats
                    .iter()
                    .map(|a| (p[0] - a.position[0]).hypot(p[2] - a.position[2]))
                    .min_by(f32::total_cmp)
                    .unwrap_or(24.)
            };
            let nearest = clearance(feet);
            if (escape.is_some() || nearest < 6.)
                && !self.engaging
                && !self.hide_active
                && self.dig_request.is_none()
            {
                if nearest < 12. {
                    let base = feet.map(|v| v.floor() as i32);
                    let mut best: Option<([f32; 3], f32)> = None;
                    for dx in -1..=1_i32 {
                        for dz in -1..=1_i32 {
                            if dx == 0 && dz == 0 {
                                continue;
                            }
                            let x = base[0] as f32 + dx as f32 + 0.5;
                            let z = base[2] as f32 + dz as f32 + 0.5;
                            let Some(step) = navigation::standing(&world, x, z, feet[1]) else {
                                continue;
                            };
                            if step[1] < feet[1] - 1.1 || step[1] > feet[1] + 1.05 {
                                continue;
                            }
                            if navigation::passage_with_drop(
                                &world,
                                feet,
                                step,
                                self.navigation.drop_limit(),
                            )
                            .is_none()
                            {
                                continue;
                            }
                            let gap = clearance(step);
                            if gap > nearest + 0.5 && best.is_none_or(|(_, b)| gap > b) {
                                best = Some((step, gap));
                            }
                        }
                    }
                    if let Some((step, _)) = best {
                        steer(input, rotation, eye, [step[0], eye[1], step[2]], delta);
                        let yaw = (-(step[0] - feet[0]))
                            .atan2(step[2] - feet[2])
                            .to_degrees();
                        let (sin, cos) =
                            (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
                        input.movement = [sin, cos];
                        input.buttons = MovementButtons {
                            right: sin > 0.1,
                            left: sin < -0.1,
                            forward: cos > 0.1,
                            backward: cos < -0.1,
                        };
                        input.sprint.held = true;
                        self.status = "Survival: stepping clear of the mob swarm | O manual".into();
                        return;
                    }
                }
            }
            return;
        };
        // A planned dig step: hold position and let the gear drive mine
        // the blocking natural block; walking resumes once it is gone.
        if self
            .navigation
            .route_breaks
            .front()
            .is_some_and(|b| !b.is_empty())
        {
            let remaining: Vec<[i32; 3]> =
                self.navigation
                    .route_breaks
                    .front()
                    .map_or_else(Vec::new, |breaks| {
                        breaks
                            .iter()
                            .copied()
                            .filter(|p| {
                                super::gear::terrain::identifier(stream, collisions, *p)
                                    .is_some_and(navigation::diggable)
                            })
                            .collect()
                    });
            // A cell the structure guard refused, or one it would refuse,
            // is not a dig step. Remember it, drop the route and let the
            // next plan walk around it rather than holding the player
            // still while every swing is refused.
            let dimension = stream.current_dimension();
            if let Some(cell) = remaining.iter().copied().find(|cell| {
                self.navigation.dig_refused(dimension, *cell)
                    || super::gear::terrain::threatens_structure(
                        stream,
                        collisions,
                        *cell,
                        &[],
                    )
            }) {
                self.navigation.refuse_dig(dimension, cell);
                self.noted_veto = Some((dimension, cell));
                self.dig_target = None;
                self.waypoint = None;
                self.status = if self.recovering {
                    "Recovery: protected cell refused; choosing another route | O manual".into()
                } else if escape.is_some() {
                    "Survival: protected cell refused; choosing another route | O manual".into()
                } else {
                    "Explorer: protected cell refused; choosing another route | O manual".into()
                };
                return;
            }
            if let Some(target) = remaining.first() {
                // A block the miner cannot actually hit (occluded,
                // out of reach, wrong angle) must not hold the route
                // forever: the stall reset below made this state
                // permanent. Twenty seconds is several times the
                // slowest by-hand block on these routes.
                if self.dig_target != Some(*target) {
                    self.dig_target = Some(*target);
                    self.dig_since = elapsed;
                }
                if elapsed.saturating_sub(self.dig_since) > Duration::from_secs(20) {
                    self.dig_target = None;
                    // A cut the guard would refuse is a refusal, not a
                    // slow block: remember the cell so replanning picks
                    // another path instead of returning to the same cut.
                    if super::gear::terrain::threatens_structure(
                        stream,
                        collisions,
                        *target,
                        &[],
                    ) {
                        self.navigation.refuse_dig(dimension, *target);
                        self.noted_veto = Some((dimension, *target));
                        self.status =
                            "Explorer: protected dig step refused; choosing another route | O manual"
                                .into();
                    } else {
                        self.navigation.blocked(elapsed);
                        self.status =
                            "Explorer: dig step timed out; replanning around it | O manual".into();
                    }
                    self.waypoint = None;
                    return;
                }
                self.dig_request = Some(*target);
                self.waypoint = Some(next);
                self.stalled = Duration::ZERO;
                self.status = if self.recovering {
                    "Recovery: mining a natural block blocking the exit | O manual".into()
                } else if escape.is_some() {
                    "Survival: mining a natural block blocking the escape | O manual".into()
                } else {
                    "Explorer: mining a natural block blocking the route | O manual".into()
                };
                return;
            }
            if let Some(breaks) = self.navigation.route_breaks.front_mut() {
                breaks.clear();
            }
            self.dig_target = None;
        }
        let distance = (next[0] - feet[0]).hypot(next[2] - feet[2]);
        if self.waypoint != Some(next) {
            self.waypoint = Some(next);
            self.best_distance = distance;
            self.stalled = Duration::ZERO;
        }
        if distance < self.best_distance - 0.1 {
            self.best_distance = distance;
            self.stalled = Duration::ZERO;
        }
        if distance > 2.5 {
            // Relocation invalidates the route, not the terrain at its old waypoint.
            self.navigation.clear_route();
            self.waypoint = None;
            self.stalled = Duration::ZERO;
            self.status = "Explorer: recovering route after position change | O manual".into();
            return;
        }
        // Looking below a nearby waypoint makes pitch oscillate at every step.
        let facing = steer(input, rotation, eye, [next[0], eye[1], next[2]], delta);
        let fleeing = self.escaping && !self.engaging;
        let mut action = "turning";
        self.stalled += delta.min(Duration::from_millis(500));
        if facing || fleeing || self.work_target.is_none() {
            let airborne_jump = elapsed < self.jump_until;
            let passage =
                navigation::passage_with_drop(&world, feet, next, self.navigation.drop_limit());
            let corner_recovery = passage.is_none()
                && navigation::standing(&world, feet[0], feet[2], feet[1]).is_none()
                && navigation::standing(&world, next[0], next[2], next[1]).is_some()
                && distance <= 1.6
                && (next[1] - feet[1]).abs() <= 1.05;
            let descending = next[1] < feet[1] - 0.1;
            let descending_step = vertical_motion
                && feet[1] >= next[1] - 0.1
                && feet[1] <= next[1] + navigation::MAX_DROP + 0.5;
            if (self.navigation.descend_only && next[1] > feet[1] + 0.1)
                || (passage.is_none() && !airborne_jump && !descending_step && !corner_recovery)
            {
                self.block_route(elapsed);
                self.status = "Explorer: replanning blocked passage | O manual".into();
                return;
            }
            let gap_jump = self.wood_trip
                && distance > 1.35
                && (next[1] - feet[1]).abs() <= 1.1;
            if (passage == Some(true)
                || gap_jump
                || (corner_recovery && next[1] > feet[1] + 0.25))
                && !self.navigation.descend_only
                && elapsed >= self.jump_again
            {
                self.jump_until = elapsed + Duration::from_millis(650);
                self.jump_again = elapsed + Duration::from_millis(950);
            }
            self.jumping = elapsed < self.jump_until;
            input.jump = ActionPhase {
                pressed: self.jumping && !was_jumping,
                held: self.jumping,
                released: !self.jumping && was_jumping,
            };
            let through = self.navigation.route.get(1).is_some_and(|after| {
                (after[1] - feet[1]).abs() < 0.1
                    && passage == Some(false)
                    && navigation::passage(&world, feet, *after) == Some(false)
            });
            let speed = if through {
                1.
            } else if descending {
                0.3
            } else {
                (distance * 2.).clamp(0.3, 1.)
            };
            input.movement = if fleeing || self.work_target.is_none() {
                // Keep travelling toward the checked waypoint while the camera turns.
                let yaw = (-(next[0] - feet[0])).atan2(next[2] - feet[2]).to_degrees();
                let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
                let mut movement = [sin * speed, cos * speed];
                if fleeing && self.ranged_pressure {
                    // Serpentine under arrow fire: alternate a lateral step
                    // (checked ground, like the melee strafe) so the flee
                    // path is never a straight line a skeleton can lead.
                    let side = if (elapsed.as_millis() / 700) % 2 == 0 {
                        1.0_f32
                    } else {
                        -1.0_f32
                    };
                    let strafe = [feet[0] - cos * side * 0.8, feet[2] + sin * side * 0.8];
                    if navigation::standing(&world, strafe[0], strafe[1], feet[1])
                        .is_some_and(|p| (p[1] - feet[1]).abs() <= 0.6)
                    {
                        movement[0] += -cos * side * 0.9;
                        movement[1] += sin * side * 0.9;
                        let len = movement[0].hypot(movement[1]).max(0.01);
                        movement = [movement[0] / len * speed, movement[1] / len * speed];
                    }
                }
                movement
            } else {
                [0., speed]
            };
            input.buttons = MovementButtons {
                right: input.movement[0] > 0.1,
                left: input.movement[0] < -0.1,
                forward: input.movement[1] > 0.1,
                backward: input.movement[1] < -0.1,
            };
            // Sprint long work trips too: at 30% faster than walking, a
            // cross-crater run fits inside the safe daylight window instead
            // of straddling dusk. Hunger is plentiful on this realm and the
            // health recovery logic still owns eating.
            let far_work_goal = self.work_goal.is_some_and(|g| {
                (g[0] - feet[0]).hypot(g[2] - feet[2]) > 12. && (g[1] - feet[1]).abs() <= 8.
            });
            input.sprint.held = (fleeing || far_work_goal) && !descending;
            action = if self.jumping { "jumping" } else { "walking" };
        }
        if self.stalled >= Duration::from_secs(3) {
            self.block_route(elapsed);
            input.movement = [0.; 2];
            input.buttons = Default::default();
            action = "recovering";
        }
        self.status = if self.recovering {
            format!("Recovery: {action} toward a safe exit | O manual")
        } else if self.engaging {
            format!("Survival: {action} toward hostile mob | O manual")
        } else if escape.is_some() {
            format!("Survival: {action} away from hostile mob | O manual")
        } else if self.work_goal.is_some() {
            format!("Gathering: {action} toward work site | O manual")
        } else if self.target.is_some() {
            format!("Observer: {action} toward {name} | O manual")
        } else {
            format!(
                "Explorer: {action}, {} steps, {} m travelled | O manual",
                self.navigation.route.len(),
                self.navigation.distance as u64
            )
        };
    }
}

pub(super) fn steer(
    input: &mut Input,
    rotation: [f32; 2],
    eye: [f32; 3],
    aim: [f32; 3],
    delta: Duration,
) -> bool {
    let dx = aim[0] - eye[0];
    let dz = aim[2] - eye[2];
    let yaw = (-dx).atan2(dz).to_degrees();
    let pitch = (-(aim[1] - eye[1]))
        .atan2(dx.hypot(dz))
        .to_degrees()
        .clamp(-90., 90.);
    let difference = (yaw - rotation[1] + 180.).rem_euclid(360.) - 180.;
    let turn = 100. * delta.as_secs_f32().min(0.15);
    input.look = [
        difference.clamp(-turn, turn),
        (pitch - rotation[0]).clamp(-turn, turn),
    ];
    difference.abs() < 10.
}
