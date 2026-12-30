//! Skills that run on the live-world search and finish with a named result.

use super::deep::DeepSearch;
use super::explore::ExploreState;
use super::world::{replaceable_for_place, scaffold_item, LiveWorld};
use super::{plan_on_foot, plan_to, plan_to_budget, plan_to_drop_budget, Cell, Plan, Step, StepKind};
use crate::play::gear;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(in crate::play) enum Skill {
    GoTo { goal: [f32; 3], radius: f32 },
    FleeTo { goal: [f32; 3], radius: f32 },
    Collect { kind: CollectKind, count: u32 },
    FleeToSafety,
    GoHome { home: [f32; 3], doorstep: bool },
    Explore,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::play) enum CollectKind {
    Log,
}

#[derive(Clone, Debug)]
pub(in crate::play) enum SkillOutcome {
    Active,
    Succeeded { detail: String },
    Failed { reason: String },
}

/// A flight ends when the nearest mob is farther than this.
const FLEE_CLEAR: f32 = 16.;
/// A flight starts only this near a mob. With one distance for both, a mob at
/// the edge started a new flight every second.
const FLEE_START: f32 = 12.;
/// How far below its start a flight may run. One from a mob at the house dropped
/// into the cave below it, where more mobs were.
const FLEE_DESCENT: f32 = 4.;

/// How long a flight keeps its direction before it looks at the mobs again.
const FLEE_HOLD: Duration = Duration::from_secs(6);

/// How long a flight keeps its direction even with a mob in its way, so two
/// mobs cannot turn it around on every tick.
const FLEE_TURN_AFTER: Duration = Duration::from_millis(1500);

/// The mob a flight started from and the point it runs to.
#[derive(Clone, Copy)]
struct FleeRun {
    threat: [f32; 3],
    goal: [f32; 3],
    since: Duration,
}

/// A search that ran out after this few cells means the player is boxed in.
const STUCK_CELLS: usize = 48;
/// Most placed blocks one way out may break. Longer cuts are damage to a build.
const MAX_PLACED_BREAKS: usize = 4;

const PLANNING_LONGER: &str = "Pathfind: planning a longer route";

#[derive(Default)]
pub(in crate::play) struct Runner {
    skill: Option<Skill>,
    plan: Option<Plan>,
    plan_goal: Option<[f32; 3]>,
    step_index: usize,
    started_at: Option<Duration>,
    last_progress_at: Option<Duration>,
    last_feet: Option<[f32; 3]>,
    generation: u64,
    before_logs: u32,
    mined: Option<Cell>,
    pickup_until: Option<Duration>,
    drop_chase_until: Option<Duration>,
    skip_drops: bool,
    skip_scaffold: bool,
    climb_blocked: bool,
    blocked_steps: Vec<Cell>,
    tried_climbs: Vec<Cell>,
    goal_best_dist: Option<f32>,
    goal_progress_at: Option<Duration>,
    deep: DeepSearch,
    /// The frame search found no step, so the worker's answer comes first.
    awaiting_deep: bool,
    flee_run: Option<FleeRun>,
    tried_logs: Vec<Cell>,
    aim_log: Option<Cell>,
    aim_since: Option<Duration>,
    placed_breaks_logged: Vec<Cell>,
    scaffold_cell: Option<Cell>,
    column_log_at: Option<Duration>,
    step_log_at: Option<Duration>,
    last_step_dist: Option<f32>,
    mine_hold_cell: Option<Cell>,
    mine_hold_at: Option<Duration>,
    /// Cell currently being dug, when that began, and the last tick that dug it.
    dig_wait: Option<(Cell, Duration, Duration)>,
    /// Sorted cells of our own hillside refuge shell that route digging must leave intact.
    pub refuge_shell: Vec<Cell>,
    collect_decision: Option<String>,
    explore: ExploreState,
    pub natural_cut: bool,
    pub placed_cut: bool,
    pub pillar: bool,
    pub dropping: bool,
    /// The next steps run straight on level ground, so sprinting cannot carry
    /// the player past an edge or a turn.
    pub sprint: bool,
    /// The player is about to run off a drop that the route does not take.
    pub edge: bool,
    /// Feet and time of the last tick, and the speed since then.
    trail: Option<([f32; 3], Duration)>,
    velocity: [f32; 2],
    /// When a step last only moved the feet, and the time of the last tick.
    walked_at: Option<Duration>,
    ticked_at: Duration,
    pub night: bool,
    pub health_fraction: Option<f32>,
    /// Set while a retreat or fight owns movement and the plan cannot advance.
    pub yielded: bool,
    was_yielded: bool,
}

impl Runner {
    pub fn reset(&mut self) {
        let night = self.night;
        let health_fraction = self.health_fraction;
        let yielded = self.yielded;
        // Routes are kept by goal, so a change of skill does not spoil them.
        let deep = std::mem::take(&mut self.deep);
        let refuge_shell = std::mem::take(&mut self.refuge_shell);
        // A target that moves restarts the skill, but not a dig that is stuck.
        let dig_wait = self.dig_wait;
        *self = Self::default();
        self.dig_wait = dig_wait;
        self.night = night;
        self.health_fraction = health_fraction;
        self.yielded = yielded;
        self.deep = deep;
        self.refuge_shell = refuge_shell;
    }

    /// Stops the stall clocks while another owner moves the player. A step it
    /// never got to try is not blocked. If the player ends up away from the
    /// current step, the next tick plans again from there.
    fn pause_while_yielded(&mut self, feet: [f32; 3], now: Duration) {
        if self.yielded {
            self.was_yielded = true;
            for clock in [
                &mut self.last_progress_at,
                &mut self.goal_progress_at,
                &mut self.mine_hold_at,
            ] {
                if clock.is_some() {
                    *clock = Some(now);
                }
            }
        } else if std::mem::take(&mut self.was_yielded)
            && self
                .plan
                .as_ref()
                .and_then(|plan| plan.steps.get(self.step_index))
                .is_some_and(|step| horizontal(feet, step.to) > 2.5)
        {
            self.plan = None;
            self.step_index = 0;
            self.last_step_dist = None;
        }
    }

    /// Whether one cell has been dug for longer than any natural block takes.
    /// With the head under water the limit is short enough to keep some air.
    fn dig_is_stuck(
        &mut self,
        world: &LiveWorld<'_>,
        feet: [f32; 3],
        cell: Cell,
        now: Duration,
    ) -> bool {
        const DRY: Duration = Duration::from_secs(15);
        const UNDER_WATER: Duration = Duration::from_secs(8);
        /// A longer pause than this starts the count again.
        const PAUSE: Duration = Duration::from_secs(2);
        let since = match self.dig_wait {
            Some((held, since, last)) if held == cell && now.saturating_sub(last) < PAUSE => since,
            _ => now,
        };
        self.dig_wait = Some((cell, since, now));
        let head = [feet[0], feet[1] + 1.62, feet[2]].map(|v| v.floor() as i32);
        let wet = matches!(
            world.identifier(head),
            Some("minecraft:water" | "minecraft:flowing_water")
        );
        let stuck = now.saturating_sub(since) > if wet { UNDER_WATER } else { DRY };
        if stuck {
            self.dig_wait = None;
            tracing::info!(?cell, ?feet, wet, "Pathfind gives up a dig that does not break");
        }
        stuck
    }

    /// True while a flight follows a planned route.
    pub fn fleeing_on_route(&self) -> bool {
        matches!(self.skill, Some(Skill::FleeToSafety | Skill::FleeTo { .. }))
            && self.plan.is_some()
    }

    /// True when the active step is a Bridge that clicks `face` of `against`.
    pub(in crate::play) fn bridging(&self, against: Cell, face: Option<u8>) -> bool {
        self.plan
            .as_ref()
            .and_then(|plan| plan.steps.get(self.step_index))
            .is_some_and(|step| {
                step.kind == StepKind::Bridge
                    && step
                        .place_against
                        .is_some_and(|(cell, side)| cell == against && Some(side) == face)
            })
    }

    /// Whether the route was on foot within the last second. A new search
    /// between two walking steps does not count as a stop.
    pub fn walked_lately(&self) -> bool {
        self.walked_at.is_some_and(|at| {
            self.ticked_at.saturating_sub(at) < Duration::from_secs(1)
        })
    }

    fn note_velocity(&mut self, feet: [f32; 3], now: Duration) {
        let Some((from, at)) = self.trail else {
            self.trail = Some((feet, now));
            return;
        };
        let seconds = now.saturating_sub(at).as_secs_f32();
        // Physics moves the feet every 50 ms, and frames come faster than that.
        if seconds < 0.05 {
            return;
        }
        self.velocity = if seconds > 0.5 {
            [0.; 2]
        } else {
            [(feet[0] - from[0]) / seconds, (feet[2] - from[2]) / seconds]
        };
        self.trail = Some((feet, now));
    }

    fn stranded_dry_drop_cap(&self) -> f32 {
        if self.health_fraction.is_some_and(|h| h < 0.6)
            || (self.night && self.health_fraction.is_some_and(|h| h < 0.8))
        {
            4.2
        } else {
            6.2
        }
    }

    pub fn start_collect_logs(
        &mut self,
        count: u32,
        player: &PlayerState,
        now: Duration,
        decision: Option<String>,
    ) {
        if matches!(self.skill, Some(Skill::Collect { .. })) && self.collect_decision == decision {
            return;
        }
        self.reset();
        self.skill = Some(Skill::Collect {
            kind: CollectKind::Log,
            count,
        });
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
        self.before_logs = log_count(player);
        self.collect_decision = decision;
    }

    #[allow(dead_code)]
    pub fn start_go_to(&mut self, goal: [f32; 3], radius: f32, now: Duration) {
        if matches!(self.skill, Some(Skill::GoTo { goal: g, radius: r }) if g == goal && r == radius)
        {
            return;
        }
        // Hunt retargets the approach as the animal or trip leg moves.
        // A full reset threw away an in-progress Dig and logged the feet
        // column again within 150 ms.
        if matches!(self.skill, Some(Skill::GoTo { .. })) {
            self.skill = Some(Skill::GoTo { goal, radius });
            return;
        }
        self.reset();
        self.skill = Some(Skill::GoTo { goal, radius });
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
    }

    /// Walk to a committed flee goal on foot first, falling back to a dig route
    /// only when no on-foot route gains ground.
    pub fn start_flee_to(&mut self, goal: [f32; 3], radius: f32, now: Duration) {
        if matches!(self.skill, Some(Skill::FleeTo { goal: g, radius: r }) if g == goal && r == radius)
        {
            return;
        }
        if matches!(self.skill, Some(Skill::FleeTo { .. })) {
            self.skill = Some(Skill::FleeTo { goal, radius });
            return;
        }
        self.reset();
        self.skill = Some(Skill::FleeTo { goal, radius });
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
    }

    pub fn start_go_home(&mut self, home: [f32; 3], now: Duration) {
        self.route_home(home, false, now);
    }

    /// Hand off to the door controls only on the entrance floor.
    pub fn route_home(&mut self, home: [f32; 3], doorstep: bool, now: Duration) {
        if matches!(self.skill, Some(Skill::GoHome { home: h, doorstep: d }) if h == home && d == doorstep) {
            return;
        }
        self.reset();
        self.skill = Some(Skill::GoHome { home, doorstep });
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
    }

    pub fn start_flee(&mut self, now: Duration) {
        if matches!(self.skill, Some(Skill::FleeToSafety)) {
            return;
        }
        self.reset();
        self.skill = Some(Skill::FleeToSafety);
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
    }

    pub fn start_explore(&mut self, now: Duration) {
        if matches!(self.skill, Some(Skill::Explore)) {
            return;
        }
        self.reset();
        self.skill = Some(Skill::Explore);
        self.started_at = Some(now);
        self.last_progress_at = Some(now);
    }

    pub fn tick(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        gear: &mut SkillDrive<'_>,
    ) -> SkillOutcome {
        self.natural_cut = false;
        self.placed_cut = false;
        self.pillar = false;
        self.dropping = false;
        self.sprint = false;
        self.edge = false;
        self.note_velocity(feet, now);
        self.ticked_at = now;
        let Some(skill) = self.skill.clone() else {
            return SkillOutcome::Failed {
                reason: "no_skill".into(),
            };
        };
        let timeout = match &skill {
            Skill::GoHome { .. } | Skill::GoTo { .. } => Duration::from_secs(540),
            _ => Duration::from_secs(180),
        };
        if self
            .started_at
            .is_some_and(|at| now.saturating_sub(at) > timeout)
        {
            return SkillOutcome::Failed {
                reason: "pathfind_timeout".into(),
            };
        }
        let world = LiveWorld::open_with_shell(stream, collisions, self.refuge_shell.clone());
        if self
            .column_log_at
            .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(30))
        {
            self.column_log_at = Some(now);
            log_nearby_log_columns(&world, feet);
            log_feet_neighbors(&world, feet);
        }
        self.note_progress(feet, now);
        self.pause_while_yielded(feet, now);
        if world.generation() != self.generation {
            self.generation = world.generation();
            let mining_step = mining_in_reach(self, &world, feet, now);
            let placing_step = self
                .plan
                .as_ref()
                .and_then(|plan| plan.steps.get(self.step_index))
                .is_some_and(|step| {
                    matches!(step.kind, StepKind::Bridge | StepKind::Pillar)
                });
            if !mining_step && !placing_step {
                self.plan = None;
            }
        }
        match skill {
            Skill::Collect { kind, count } => {
                self.tick_collect(&world, stream, player, feet, now, gear, kind, count)
            }
            Skill::GoTo { goal, radius } | Skill::FleeTo { goal, radius } => {
                if horizontal(feet, goal) <= radius && (feet[1] - goal[1]).abs() <= 2. {
                    SkillOutcome::Succeeded {
                        detail: format!("arrived {:.1} {:.1} {:.1}", feet[0], feet[1], feet[2]),
                    }
                } else {
                    self.follow_or_plan(&world, feet, goal, move |p| {
                        horizontal(p, goal) <= radius && (p[1] - goal[1]).abs() <= 2.
                    }, gear, player)
                }
            }
            Skill::GoHome { home, doorstep } => {
                let reached = move |p| {
                    if doorstep {
                        doorstep_reached(p, home)
                    } else {
                        home_reached(p, home)
                    }
                };
                if reached(feet) {
                    SkillOutcome::Succeeded {
                        detail: format!("home {:.1} {:.1} {:.1}", feet[0], feet[1], feet[2]),
                    }
                } else {
                    self.follow_or_plan(
                        &world,
                        feet,
                        home,
                        reached,
                        gear,
                        player,
                    )
                }
            }
            Skill::FleeToSafety => {
                let Some(threat) = nearest_hostile(stream, world.collision(), feet) else {
                    return SkillOutcome::Succeeded {
                        detail: "no_hostile".into(),
                    };
                };
                if horizontal(feet, threat) > FLEE_CLEAR {
                    return SkillOutcome::Succeeded {
                        detail: format!("safe {:.1}", horizontal(feet, threat)),
                    };
                }
                // Two mobs at equal range swapped places as the nearest one, so
                // the goal turned around on every tick and the feet stood still.
                let held = self.flee_run.filter(|run| {
                    let held = now.saturating_sub(run.since);
                    held < FLEE_HOLD
                        && horizontal(feet, run.threat) <= 16.
                        && (held < FLEE_TURN_AFTER || !runs_at_hostile(feet, run.goal, threat))
                });
                let run = held.unwrap_or_else(|| FleeRun {
                    threat,
                    goal: flee_goal(stream, feet, threat),
                    since: now,
                });
                self.flee_run = Some(run);
                let outcome = self.follow_or_plan(
                    &world,
                    feet,
                    run.goal,
                    move |p| {
                        horizontal(p, run.threat) > FLEE_CLEAR
                            && p[1] >= run.goal[1] - FLEE_DESCENT
                    },
                    gear,
                    player,
                );
                if !matches!(outcome, SkillOutcome::Active) {
                    self.flee_run = None;
                }
                outcome
            }
            Skill::Explore => {
                if self.explore.origin.is_none() {
                    self.explore.origin = Some(feet);
                }
                let at_goal = self.explore.goal.is_some_and(|goal| {
                    horizontal(feet, goal) <= 1.2 && (feet[1] - goal[1]).abs() <= 1.2
                });
                if at_goal {
                    // Run the trunk scan immediately upon reaching the current
                    // waypoint instead of stalling on a reached goal or leaving
                    // before checking for trees.
                    self.explore.scan_age = 20;
                }
                let animal = passive_in_view(stream, feet);
                if let Some(view) = super::explore::arrival(&mut self.explore, &world, feet, animal) {
                    tracing::info!(
                        feet = ?feet,
                        view = %view,
                        "Pathfind explore reached flat ground"
                    );
                    return SkillOutcome::Succeeded {
                        detail: format!(
                            "reached {:.1} {:.1} {:.1} view={view}",
                            feet[0], feet[1], feet[2]
                        ),
                    };
                }
                if at_goal && let Some(goal) = self.explore.goal.take() {
                    tracing::info!(
                        goal = ?goal,
                        feet = ?feet,
                        "Pathfind explore waypoint reached; picking next goal"
                    );
                    self.explore.tried.push(goal.map(|v| v.floor() as i32));
                    self.plan = None;
                }
                if self.explore.goal.is_none() {
                    match super::explore::pick_goal_with_drop(
                        &self.explore,
                        &world,
                        feet,
                        self.stranded_dry_drop_cap(),
                    ) {
                        Some(goal) => {
                            tracing::info!(goal = ?goal, feet = ?feet, "Pathfind explore goal picked");
                            self.explore.goal = Some(goal);
                        }
                        None => {
                            return SkillOutcome::Failed {
                                reason: "no_verified_explore_goal".into(),
                            };
                        }
                    }
                }
                let goal = self.explore.goal.unwrap_or(feet);
                match self.follow_or_plan(
                    &world,
                    feet,
                    goal,
                    // Live 338d01a3 explore stopped planning at
                    // [-104.5, 63.0, -5.3] for goal [-104.5, 63.4, -3.5].
                    // Horizontal distance was 1.8 m, inside the old 2 m
                    // reach, with stone bricks at z=-5 between the feet
                    // and the pool. Search reported reached with no legs
                    // and drive walked into the wall.
                    move |p| horizontal(p, goal) <= 0.85 && (p[1] - goal[1]).abs() <= 1.1,
                    gear,
                    player,
                ) {
                    SkillOutcome::Failed { reason } => {
                        // Rule this goal out and pick another instead of
                        // ending the whole explore on the first bad route.
                        tracing::info!(goal = ?goal, %reason, "Pathfind explore goal ruled out");
                        self.explore.tried.push(goal.map(|v| v.floor() as i32));
                        self.explore.goal = None;
                        self.plan = None;
                        SkillOutcome::Active
                    }
                    other => other,
                }
            }
        }
    }

    fn tick_collect(
        &mut self,
        world: &LiveWorld<'_>,
        stream: &WorldStream,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        gear: &mut SkillDrive<'_>,
        kind: CollectKind,
        count: u32,
    ) -> SkillOutcome {
        let have = match kind {
            CollectKind::Log => log_count(player),
        };
        if have >= self.before_logs.saturating_add(count) {
            return SkillOutcome::Succeeded {
                detail: format!("logs {have}"),
            };
        }
        if !self.skip_drops {
            let drop = nearest_drop(stream, feet, kind).or_else(|| {
                // A logged unstuck break drops cobble and torches. Leave
                // those. Pick up natural dirt or grass for a pillar.
                if has_scaffold(player) {
                    None
                } else {
                    nearest_scaffold_drop(stream, feet)
                }
            });
            if let Some(drop) = drop {
                if self.drop_chase_until.is_none() {
                    self.drop_chase_until = Some(now + Duration::from_secs(8));
                } else if self.drop_chase_until.is_some_and(|until| now >= until) {
                    self.skip_drops = true;
                    self.drop_chase_until = None;
                    self.plan = None;
                }
                if !self.skip_drops {
                    gear.note = "Pathfind: picking up a drop";
                    match self.follow_or_plan(
                        world,
                        feet,
                        drop,
                        move |p| horizontal(p, drop) <= 1.4 && (p[1] - drop[1]).abs() <= 2.0,
                        gear,
                        player,
                    ) {
                        SkillOutcome::Failed { reason } if reason == "no_route" => {
                            self.skip_drops = true;
                            self.plan = None;
                        }
                        other => {
                            if gear.goal.is_none() {
                                gear.goal = Some(drop);
                            }
                            return other;
                        }
                    }
                }
            } else {
                self.drop_chase_until = None;
            }
        }
        if let Some(cell) = self.mined {
            if world.identifier(cell).is_some_and(|id| match kind {
                CollectKind::Log => gear::log(id),
            }) {
                self.mined = None;
            } else if self.pickup_until.is_none() {
                self.pickup_until = Some(now + Duration::from_secs(8));
                gear.goal = Some([
                    cell[0] as f32 + 0.5,
                    cell[1] as f32,
                    cell[2] as f32 + 0.5,
                ]);
                gear.note = "Pathfind: waiting for the drop";
                return SkillOutcome::Active;
            } else if self.pickup_until.is_some_and(|until| now < until) {
                gear.goal = Some([
                    cell[0] as f32 + 0.5,
                    feet[1],
                    cell[2] as f32 + 0.5,
                ]);
                return SkillOutcome::Active;
            } else {
                self.mined = None;
                self.pickup_until = None;
            }
        }
        if let Some((log, stand)) = reachable_log(world, feet, &self.tried_logs) {
            tracing::info!(?log, ?stand, "Pathfind collect target reachable log");
            if self.rotate_stale_trunk(log, feet, now) {
                gear.note = "Pathfind: walking";
                return SkillOutcome::Active;
            }
            if in_mine_reach(feet, log) {
                gear.mine = Some(log);
                gear.mine_exact = true;
                gear.goal = Some(stand);
                self.mined = Some(log);
                self.natural_cut = true;
                gear.note = "Pathfind: mining a log";
                tracing::info!(?log, "Pathfind mining a reachable log");
                return SkillOutcome::Active;
            }
            // A stand 2 blocks above the house roof used to send collect
            // after dirt 20 blocks away, through the house wall. Walk to
            // the tree first. Collect dirt only when already beside it,
            // or when the last search stopped below the stand.
            if !has_scaffold(player)
                && !self.skip_scaffold
                && (self.scaffold_cell.is_some()
                    || (stand[1] > feet[1] + 1.2
                        && (horizontal(feet, stand) <= 8. || self.climb_blocked)))
            {
                if let Some(outcome) =
                    self.collect_scaffold(world, stream, player, feet, now, gear)
                {
                    return outcome;
                }
            }
            match self.follow_or_plan(
                world,
                feet,
                stand,
                move |p| in_mine_reach(p, log),
                gear,
                player,
            ) {
                SkillOutcome::Failed { reason } if reason == "no_route" => {
                    self.tried_logs.push(log);
                    self.plan = None;
                    gear.goal = Some(stand);
                    gear.note = "Pathfind: walking";
                    SkillOutcome::Active
                }
                other => {
                    if gear.goal.is_none() && gear.mine.is_none() {
                        gear.goal = Some(stand);
                        gear.note = "Pathfind: walking";
                    }
                    other
                }
            }
        } else {
            // Nearby canopy logs sit over real air. Walk or drop to the
            // ground beside the nearest trunk, then mine from that stand.
            if let Some((log, stand)) = nearest_tree_ground(world, feet, &self.tried_logs) {
                tracing::info!(?log, ?stand, "Pathfind collect target tree ground");
                if self.rotate_stale_trunk(log, feet, now) {
                    gear.note = "Pathfind: walking";
                    return SkillOutcome::Active;
                }
                if !has_scaffold(player)
                    && !self.skip_scaffold
                    && (self.scaffold_cell.is_some()
                        || (stand[1] > feet[1] + 1.2
                            && (horizontal(feet, stand) <= 8. || self.climb_blocked)))
                {
                    if let Some(outcome) =
                        self.collect_scaffold(world, stream, player, feet, now, gear)
                    {
                        return outcome;
                    }
                }
                let at_stand =
                    horizontal(feet, stand) <= 2.5 && (feet[1] - stand[1]).abs() <= 2.0;
                if at_stand && !in_mine_reach(feet, log) {
                    // The lowest log is still above mine reach from this
                    // ground. Skip it and look for a trunk the player can
                    // actually cut.
                    self.tried_logs.push(log);
                    self.plan = None;
                    gear.note = "Pathfind: walking";
                    return SkillOutcome::Active;
                }
                match self.follow_or_plan(
                    world,
                    feet,
                    stand,
                    move |p| horizontal(p, stand) <= 2.5 && (p[1] - stand[1]).abs() <= 2.0,
                    gear,
                    player,
                ) {
                    SkillOutcome::Failed { .. } => {
                        self.tried_logs.push(log);
                        self.plan = None;
                        gear.goal = Some(stand);
                        gear.note = "Pathfind: walking";
                        SkillOutcome::Active
                    }
                    other => {
                        if gear.goal.is_none() {
                            gear.goal = Some(stand);
                            gear.note = "Pathfind: walking";
                        }
                        other
                    }
                }
            } else {
                // The hard-coded stands sent collect through the house
                // roof. Aim only at a scanned trunk, or walk until one
                // comes into the loaded chunks.
                tracing::info!("Pathfind collect found no scanned trunk");
                match self.tick_explore_step(world, feet, gear, player) {
                    SkillOutcome::Failed { .. } => SkillOutcome::Failed {
                        reason: "no_reachable_log".into(),
                    },
                    other => other,
                }
            }
        }
    }

    fn tick_explore_step(
        &mut self,
        world: &LiveWorld<'_>,
        feet: [f32; 3],
        gear: &mut SkillDrive<'_>,
        player: &PlayerState,
    ) -> SkillOutcome {
        if self.explore.origin.is_none() {
            self.explore.origin = Some(feet);
        }
        if let Some(goal) = self.explore.goal
            && horizontal(feet, goal) <= 1.2
            && (feet[1] - goal[1]).abs() <= 1.2
        {
            self.explore.tried.push(goal.map(|v| v.floor() as i32));
            self.explore.goal = None;
            self.plan = None;
        }
        if self.explore.goal.is_none() {
            self.explore.goal = super::explore::pick_goal_with_drop(
                &self.explore,
                world,
                feet,
                self.stranded_dry_drop_cap(),
            );
        }
        let Some(goal) = self.explore.goal else {
            return SkillOutcome::Failed {
                reason: "no_verified_explore_goal".into(),
            };
        };
        self.follow_or_plan(
            world,
            feet,
            goal,
            move |p| horizontal(p, goal) <= 0.85 && (p[1] - goal[1]).abs() <= 1.1,
            gear,
            player,
        )
    }

    /// Continues on the worker's route from the step nearest to the feet, after
    /// a short frame search to reach it. The route outlives a dropped plan, so a
    /// block change elsewhere does not cost another long search.
    fn join_deep_route(
        &mut self,
        world: &LiveWorld<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
        player: &PlayerState,
        now: Duration,
    ) -> bool {
        let Some(route) = self.deep.route(goal, &self.blocked_steps, now) else {
            return false;
        };
        let Some((index, distance)) = route.nearest(feet) else {
            return false;
        };
        // A route walked to its end has nothing left. The frame search covers
        // the last blocks to a goal that moved.
        if index + 1 >= route.steps.len() && distance <= 1. {
            self.deep.forget_route();
            return false;
        }
        let rest = route.steps[index..].to_vec();
        let route_reached = route.reached;
        let mut steps = Vec::new();
        if distance > 0.9 {
            let entry = rest[0].to;
            let link = plan_to_budget(
                world,
                feet,
                entry,
                move |p| horizontal(p, entry) <= 0.6 && (p[1] - entry[1]).abs() <= 0.6,
                scaffold_count(player).min(24),
                false,
                has_pickaxe(player),
                &self.blocked_steps,
                Duration::from_millis(60),
            );
            if !link.reached {
                tracing::info!(feet = ?feet, ?entry, "Pathfind could not join the deep route");
                self.deep.forget_route();
                return false;
            }
            steps = link.steps;
            // The link ends on this stand, so its own step is already done.
            steps.extend(rest.into_iter().skip(1));
        } else {
            steps.extend(rest);
        }
        tracing::info!(
            feet = ?feet,
            goal = ?goal,
            index,
            legs = steps.len(),
            reached = route_reached,
            "Pathfind joined the deep route"
        );
        self.plan = Some(Plan {
            expanded: 0,
            digs: steps.iter().map(|step| step.dig.len()).sum(),
            places: steps.iter().filter(|step| step.place_at.is_some()).count(),
            placed_breaks: Vec::new(),
            reached: route_reached,
            steps,
        });
        self.climb_blocked = false;
        self.plan_goal = Some(goal);
        self.step_index = 0;
        self.last_step_dist = None;
        self.mine_hold_cell = None;
        self.mine_hold_at = None;
        self.last_progress_at = Some(now);
        true
    }

    fn follow_or_plan(
        &mut self,
        world: &LiveWorld<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
        reached: impl Fn([f32; 3]) -> bool + Copy + Send + 'static,
        gear: &mut SkillDrive<'_>,
        player: &PlayerState,
    ) -> SkillOutcome {
        let mining_step = mining_in_reach(self, world, feet, gear.now);
        // Mining in place does not move the feet, so the 5 s stall timer
        // used to throw the plan away before a hand break could finish.
        // A BreakPlaced whose landing sat 13 blocks below kept the stall
        // timer off while the player stood on the house shelf.
        // Circling the house also moved more than 0.4 m, so a plan that
        // never closed on the current step stayed alive. Stall when the
        // feet are not getting closer to that step.
        if let Some(step) = self
            .plan
            .as_ref()
            .and_then(|plan| plan.steps.get(self.step_index))
        {
            let dist = horizontal(feet, step.to) + (feet[1] - step.to[1]).abs();
            if self.last_step_dist.is_none_or(|prev| dist + 0.25 < prev) {
                self.last_step_dist = Some(dist);
                self.last_progress_at = Some(gear.now);
            }
            if self
                .step_log_at
                .is_none_or(|at| gear.now.saturating_sub(at) >= Duration::from_secs(2))
            {
                self.step_log_at = Some(gear.now);
                tracing::info!(
                    index = self.step_index,
                    kind = ?step.kind,
                    to = ?step.to,
                    feet = ?feet,
                    dist,
                    "Pathfind following step"
                );
                if feet[1] - step.to[1] > 3.05 {
                    log_landing_column(world, step.to);
                }
            }
        }
        // Collect can find a new trunk while an older plan is still
        // breaking a placed block. Live b43ade75 kept that break after
        // the scan named spruce [-77, 68, -18].
        // Flee aims at a point mirrored through the player. A 1 m step
        // moves that point 2 m, so the old 1 m check threw the plan away
        // and ran another search on the next frame.
        let goal_slack = if matches!(self.skill, Some(Skill::FleeToSafety)) {
            6.0
        } else {
            1.0
        };
        let goal_moved = self.plan_goal.is_some_and(|held| {
            horizontal(held, goal) > goal_slack || (held[1] - goal[1]).abs() > 1.0
        });
        if goal_moved && !mining_step {
            self.plan = None;
            self.step_index = 0;
            self.last_step_dist = None;
            self.mine_hold_cell = None;
            self.mine_hold_at = None;
            self.tried_climbs.clear();
            self.goal_best_dist = None;
            self.goal_progress_at = None;
            // A dirt walk is a new goal at the same height. Clearing
            // climb_blocked here sent collect back to the trunk, then
            // the trunk search set it again, and the player never
            // finished either walk.
        }
        let net_dist = horizontal(feet, goal) + (feet[1] - goal[1]).abs() * 1.5;
        if self.goal_best_dist.is_none_or(|best| net_dist + 1.0 < best) {
            self.goal_best_dist = Some(net_dist);
            self.goal_progress_at = Some(gear.now);
        }
        // Live fe50e8f2 fell from y 63 to y 53 and kept following a Jump
        // whose stand was still at y 64. Clear that plan and search again,
        // without discarding a planned Fall whose landing sits more than 3
        // blocks below the starting ledge.
        let feet_diverged = self
            .plan
            .as_ref()
            .and_then(|plan| plan.steps.get(self.step_index))
            .is_some_and(|step| {
                if step.kind == StepKind::Fall
                    // A swim may start with a planned drop into the water.
                    || (matches!(
                        step.kind,
                        StepKind::Swim | StepKind::Dig | StepKind::BreakPlaced
                    )
                        && step.to[1] < feet[1] - 0.4)
                {
                    feet[1] < step.to[1] - 3.05 || feet[1] > step.to[1] + super::PATHFIND_DROP + 1.0
                } else {
                    (feet[1] - step.to[1]).abs() > 3.05
                }
            });
        if feet_diverged {
            tracing::info!(
                feet = ?feet,
                "Pathfind cleared a plan after the feet left the current step"
            );
            self.plan = None;
            self.step_index = 0;
            self.last_step_dist = None;
            self.mine_hold_cell = None;
            self.mine_hold_at = None;
        }
        let stalled = !mining_step
            && !goal_moved
            && !feet_diverged
            && self
                .last_progress_at
                .is_some_and(|at| gear.now.saturating_sub(at) > Duration::from_secs(5));
        if stalled {
            if let Some(step) = self
                .plan
                .as_ref()
                .and_then(|plan| plan.steps.get(self.step_index))
            {
                remember_blocked_step(&mut self.blocked_steps, step.to);
            }
        }
        let in_water = world.in_water_at(feet);
        let goal_in_water = world.in_water_at(goal);
        let arrived = self.deep.poll(gear.now) && !mining_step;
        let joined = (self.plan.is_none() || stalled || arrived)
            && self.join_deep_route(world, feet, goal, player, gear.now);
        if !joined && (self.plan.is_none() || stalled) {
            if self.awaiting_deep && self.deep.searching(goal) {
                gear.note = PLANNING_LONGER;
                return SkillOutcome::Active;
            }
            self.awaiting_deep = false;
            if !reached(feet)
                && self
                    .goal_progress_at
                    .is_some_and(|at| gear.now.saturating_sub(at) > Duration::from_secs(24))
            {
                tracing::info!(
                    feet = ?feet,
                    goal = ?goal,
                    best = ?self.goal_best_dist,
                    "Pathfind replanning without net progress; ending leg"
                );
                return SkillOutcome::Failed {
                    reason: "no_route".into(),
                };
            }
            let scaffold = scaffold_count(player).min(24);
            let pickaxe = has_pickaxe(player);
            let search_started = Instant::now();
            // A flight that dug and pillared let two mobs catch the player.
            // Run on foot whenever that gains ground, and dig only otherwise.
            let min_flee_y = if matches!(self.skill, Some(Skill::FleeTo { .. })) {
                feet[1].min(goal[1]) - FLEE_DESCENT
            } else {
                goal[1] - FLEE_DESCENT
            };
            let on_foot = matches!(self.skill, Some(Skill::FleeToSafety | Skill::FleeTo { .. }))
                .then(|| {
                    plan_on_foot(
                        world,
                        feet,
                        goal,
                        &reached,
                        &self.blocked_steps,
                        Duration::from_millis(40),
                    )
                })
                .filter(|plan| {
                    plan.steps.iter().all(|step| step.to[1] >= min_flee_y)
                        && plan.steps.last().is_some_and(|step| {
                            plan.reached
                                || horizontal(step.to, goal) + 3. <= horizontal(feet, goal)
                        })
                });
            let running = on_foot.is_some();
            let mut plan = on_foot.unwrap_or_else(|| {
                plan_to(
                    world,
                    feet,
                    goal,
                    &reached,
                    scaffold,
                    false,
                    pickaxe,
                    &self.blocked_steps,
                )
            });
            // A frame search that ran out of time leaves the rest to a worker.
            let deep_pending = !running
                && !plan.reached
                && plan.expanded < super::search::MAX_NODES
                && self.deep.request(
                    world,
                    feet,
                    goal,
                    reached,
                    scaffold,
                    pickaxe,
                    &self.blocked_steps,
                    gear.now,
                );
            if !running && !plan.reached && plan.expanded <= 128 {
                // Live 3888b810 respawned on the 7-block roof arch at y 69..71.5
                // whose only exits are 6-block dry drops to y 63. When the
                // damage-free search cannot leave a tiny isolated ledge, retry
                // with a survivable dry drop (heavily cost-weighted so A*
                // prefers the lowest edge or water) instead of bouncing forever.
                let max_dry_drop = self.stranded_dry_drop_cap();
                let ledge_drop = plan_to_drop_budget(
                    world,
                    feet,
                    goal,
                    &reached,
                    scaffold,
                    false,
                    pickaxe,
                    &self.blocked_steps,
                    max_dry_drop,
                    Duration::from_millis(60),
                );
                tracing::info!(
                    expanded = ledge_drop.expanded,
                    reached = ledge_drop.reached,
                    legs = ledge_drop.steps.len(),
                    "Pathfind stranded-ledge drop search finished"
                );
                if ledge_drop.reached
                    || ledge_drop.expanded > plan.expanded.saturating_mul(2)
                    || escape_better(&plan, &ledge_drop, feet, goal)
                {
                    plan = ledge_drop;
                }
            }
            if !running && (!plan.reached || stalled) {
                // The house is ringed by worked stone, and the ground
                // outside drops away. A 250 ms retry never reached that
                // wall. Search again with placed breaks and keep the
                // plan that gets closer, or that opens a logged break.
                // A stalled plan that claimed reached still needs this
                // retry: the first search used to walk through the wall.
                // The roof at y 69 is open on two sides. Breaking house
                // blocks from there is not an unstuck break. Neither is a
                // break from the house ladder at y 71: its sides are walls,
                // but the search still walked more than 300 cells from it.
                if enclosed(world, feet) && plan.expanded <= STUCK_CELLS {
                    let escape = plan_to_budget(
                        world,
                        feet,
                        goal,
                        &reached,
                        scaffold,
                        true,
                        pickaxe,
                        &self.blocked_steps,
                        Duration::from_millis(60),
                    );
                    tracing::info!(
                        expanded = escape.expanded,
                        reached = escape.reached,
                        legs = escape.steps.len(),
                        placed_breaks = escape.placed_breaks.len(),
                        "Pathfind placed-break search finished"
                    );
                    if escape.placed_breaks.len() <= MAX_PLACED_BREAKS
                        && escape_better(&plan, &escape, feet, goal)
                    {
                        plan = escape;
                    }
                } else {
                    tracing::info!(
                        feet = ?feet,
                        expanded = plan.expanded,
                        "Pathfind skipped placed-break search because the player is not stuck"
                    );
                }
            }
            let mut end = plan.steps.last().map(|step| step.to).unwrap_or(feet);
            // Live 2eb74c97 go_home from y 51 reported reached=true at
            // [-98.5, 52.0, 3.5] for home [-100.5, 63.0, 4.5]. Hunt also
            // needs the y 71 rabbit from this pit. If the first search
            // stays more than 1.2 below a higher goal, walk to a nearby
            // higher stand and search again from there.
            if !running && goal[1] > feet[1] + 1.2 && end[1] + 1.2 < goal[1] {
                if let Some(high) = nearest_higher_stand(world, feet, goal, &self.tried_climbs) {
                    let climb = plan_to_budget(
                        world,
                        feet,
                        high,
                        |p| {
                            horizontal(p, high) <= 1.2 && (p[1] - high[1]).abs() <= 1.1
                        },
                        scaffold,
                        false,
                        pickaxe,
                        &self.blocked_steps,
                        Duration::from_millis(40),
                    );
                    let climb_end = climb.steps.last().map(|step| step.to).unwrap_or(feet);
                    tracing::info!(
                        high = ?high,
                        expanded = climb.expanded,
                        reached = climb.reached,
                        legs = climb.steps.len(),
                        digs = climb.digs,
                        end = ?climb_end,
                        "Pathfind climb search finished"
                    );
                    // Live c1b5783d hunt on the house ladder got an empty
                    // first plan. The climb search then walked down to
                    // y 64, and this check discarded that path because
                    // the landing was lower than the ladder.
                    if climb_end[1] > end[1] + 0.8
                        || (plan.steps.is_empty() && !climb.steps.is_empty())
                    {
                        self.tried_climbs.push(high.map(|v| v.floor() as i32));
                        plan = climb;
                        end = climb_end;
                    }
                }
            }
            // Live 16d2ec2e walked toward spruce [-121, 71, -3] and the
            // search stopped at y 62. The trunk column is stone to y 65
            // and dirt to y 70, so collect needs dirt for a pillar.
            // Live a3b8c4b7 then searched the dirt stand at the same
            // height as the feet. That search must not clear the flag.
            if goal[1] > feet[1] + 1.2 {
                self.climb_blocked = !plan.reached && end[1] + 1.2 < goal[1];
            }
            tracing::info!(
                expanded = plan.expanded,
                reached = plan.reached,
                legs = plan.steps.len(),
                digs = plan.digs,
                places = plan.places,
                placed_breaks = plan.placed_breaks.len(),
                climb_blocked = self.climb_blocked,
                search_ms = search_started.elapsed().as_secs_f64() * 1000.,
                feet = ?feet,
                goal = ?goal,
                end = ?end,
                "Pathfind search finished"
            );
            for cell in &plan.placed_breaks {
                if !self.placed_breaks_logged.contains(cell) {
                    let block = world.identifier(*cell).unwrap_or("unknown");
                    tracing::info!(?cell, block, "Pathfind breaking a placed block to get unstuck");
                    self.placed_breaks_logged.push(*cell);
                }
            }
            if plan.steps.is_empty() && !plan.reached && deep_pending {
                self.awaiting_deep = true;
                gear.note = PLANNING_LONGER;
                return SkillOutcome::Active;
            }
            if plan.steps.is_empty() && !plan.reached {
                if in_water
                    && !goal_in_water
                    && !self
                        .last_progress_at
                        .is_some_and(|at| gear.now.saturating_sub(at) > Duration::from_secs(12))
                {
                    if let Some(shore) = nearest_shore(world, feet) {
                        // Search found no swim or break route. Climb the
                        // nearest bank rather than fail in the pool.
                        gear.goal = Some(shore);
                        gear.note = "Pathfind: leaving water";
                        return SkillOutcome::Active;
                    }
                }
                return SkillOutcome::Failed {
                    reason: "no_route".into(),
                };
            }
            if plan.reached {
                self.goal_progress_at = Some(gear.now);
            }
            self.plan = Some(plan);
            self.plan_goal = Some(goal);
            self.step_index = 0;
            self.last_step_dist = None;
            self.mine_hold_cell = None;
            self.mine_hold_at = None;
            self.last_progress_at = Some(gear.now);
        }
        let Some(plan) = self.plan.as_ref() else {
            return SkillOutcome::Active;
        };
        if reached(feet) {
            self.plan = None;
            gear.goal = Some(goal);
            return SkillOutcome::Active;
        }
        if plan.steps.is_empty() && plan.reached {
            // The snapped start can already be in reach while the live feet
            // are not. Walk onto that stand instead of reporting a finished
            // plan and standing still.
            gear.goal = Some(goal);
            gear.note = "Pathfind: walking";
            self.plan = None;
            return SkillOutcome::Active;
        }
        let started_index = self.step_index;
        while self.step_index < plan.steps.len() {
            let step = plan.steps[self.step_index].clone();
            if step_done(feet, &step, world) {
                self.step_index += 1;
                self.last_step_dist = None;
                continue;
            }
            // Keep the current step as the work goal. Jumping the goal to a
            // later step more than 2 m away clears the observer route, and
            // gather wood then stands on the same plank shelf.
            let level_run = level_run_ahead(feet, &plan.steps[self.step_index..]);
            apply_step(gear, player, world, feet, &step, self);
            if step.kind == StepKind::Dig
                && let Some(cell) = gear.mine
                && self.dig_is_stuck(world, feet, cell, gear.now)
            {
                remember_blocked_step(&mut self.blocked_steps, step.to);
                self.plan = None;
                self.natural_cut = false;
                gear.mine = None;
                gear.mine_exact = false;
                gear.goal = Some(nearest_shore(world, feet).unwrap_or(feet));
                gear.note = "Pathfind: leaving a dig that does not break";
                return SkillOutcome::Active;
            }
            if matches!(
                step.kind,
                StepKind::Walk | StepKind::Jump | StepKind::Fall | StepKind::Swim | StepKind::Climb
            ) {
                self.walked_at = Some(gear.now);
            }
            self.edge = step.kind == StepKind::Walk
                && (step.to[1] - feet[1]).abs() <= 0.3
                && drop_ahead(world, feet, self.velocity);
            // Brake against the step first: the drive jumps only for a goal
            // above the feet.
            if step.kind == StepKind::Jump
                && self.plan.is_some()
                && !world.in_water_at(feet)
                && jump_drifts_over_drop(world, feet, step.to, self.velocity)
                && let Some(goal) = gear.goal.as_mut()
            {
                goal[1] = feet[1];
                self.edge = true;
            }
            self.sprint =
                level_run && !self.edge && self.plan.is_some() && !world.in_water_at(feet);
            return SkillOutcome::Active;
        }
        // Live fd6553c9 hunt stood at [-119.7, 58.0, -9.78] and search
        // kept returning one Walk to [-119.5, 58.0, -10.5]. That stand
        // was already inside the 0.85 m finish radius, so the plan
        // completed on the same frame and the next search returned it
        // again. Live 6aa41841 flee then froze at [-122.06, 62.0, 5.23]
        // with the same one-step plan to [-121.5, 62.0, 5.5]. Set those
        // dest cells aside so the next search has to pick a farther step.
        let finished_dests = if started_index == 0 {
            plan.steps.iter().map(|step| step.to).collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        self.plan = None;
        if !finished_dests.is_empty() {
            for to in finished_dests {
                remember_blocked_step(&mut self.blocked_steps, to);
            }
            tracing::info!(
                feet = ?feet,
                goal = ?goal,
                "Pathfind set aside a plan whose steps were already finished"
            );
        }
        // Every step looked finished, but the live feet are not at the goal.
        // Keep walking or the observer has no work goal and drive stops.
        gear.goal = Some(goal);
        gear.note = "Pathfind: walking";
        SkillOutcome::Active
    }

    fn collect_scaffold(
        &mut self,
        world: &LiveWorld<'_>,
        stream: &WorldStream,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        gear: &mut SkillDrive<'_>,
    ) -> Option<SkillOutcome> {
        if let Some(cell) = self.scaffold_cell {
            if world.identifier(cell).is_some_and(natural_scaffold_block) {
                if in_mine_reach(feet, cell) {
                    gear.mine = Some(cell);
                    gear.mine_exact = true;
                    gear.goal = Some([
                        cell[0] as f32 + 0.5,
                        feet[1],
                        cell[2] as f32 + 0.5,
                    ]);
                    self.natural_cut = true;
                    gear.note = "Pathfind: mining natural dirt for a climb";
                    return Some(SkillOutcome::Active);
                }
                return self.walk_to_scaffold(world, player, feet, cell, gear);
            } else if let Some(drop) = nearest_scaffold_drop(stream, feet) {
                gear.note = "Pathfind: picking up a drop";
                gear.goal = Some(drop);
                return Some(self.follow_or_plan(
                    world,
                    feet,
                    drop,
                    move |p| horizontal(p, drop) <= 1.4 && (p[1] - drop[1]).abs() <= 2.0,
                    gear,
                    player,
                ));
            } else if self.pickup_until.is_none() {
                self.pickup_until = Some(now + Duration::from_secs(6));
                return Some(SkillOutcome::Active);
            } else if self.pickup_until.is_some_and(|until| now < until) {
                return Some(SkillOutcome::Active);
            } else {
                self.scaffold_cell = None;
                self.pickup_until = None;
            }
        }
        let cell = nearest_natural_scaffold(world, feet)?;
        self.scaffold_cell = Some(cell);
        self.plan = None;
        tracing::info!(?cell, "Pathfind collecting natural scaffold");
        if in_mine_reach(feet, cell) {
            gear.mine = Some(cell);
            gear.mine_exact = true;
            self.natural_cut = true;
            gear.note = "Pathfind: mining natural dirt for a climb";
            gear.goal = Some([
                cell[0] as f32 + 0.5,
                feet[1],
                cell[2] as f32 + 0.5,
            ]);
            return Some(SkillOutcome::Active);
        }
        self.walk_to_scaffold(world, player, feet, cell, gear)
    }

    fn walk_to_scaffold(
        &mut self,
        world: &LiveWorld<'_>,
        player: &PlayerState,
        feet: [f32; 3],
        cell: Cell,
        gear: &mut SkillDrive<'_>,
    ) -> Option<SkillOutcome> {
        // The dirt stand used to copy the live feet height. In the house
        // pool that height jumped more than 1 m, so follow_or_plan threw
        // the walk away before the player reached the dirt.
        let stand = [
            cell[0] as f32 + 0.5,
            cell[1] as f32 + 1.0,
            cell[2] as f32 + 0.5,
        ];
        match self.follow_or_plan(
            world,
            feet,
            stand,
            move |p| in_mine_reach(p, cell),
            gear,
            player,
        ) {
            SkillOutcome::Failed { .. } => {
                self.scaffold_cell = None;
                self.skip_scaffold = true;
                self.plan = None;
                None
            }
            other => Some(other),
        }
    }

    fn rotate_stale_trunk(&mut self, log: Cell, feet: [f32; 3], now: Duration) -> bool {
        // Overnight rule: a trunk that gives no mine in a few minutes is
        // set aside. Live collect kept aiming at spruce [-121, 71, -3]
        // from about 5:40 AM EST with no log.
        if in_mine_reach(feet, log) {
            self.aim_log = Some(log);
            self.aim_since = Some(now);
            return false;
        }
        let same_trunk = self
            .aim_log
            .is_some_and(|held| held[0] == log[0] && held[2] == log[2]);
        if !same_trunk {
            self.aim_log = Some(log);
            self.aim_since = Some(now);
            return false;
        }
        let Some(since) = self.aim_since else {
            self.aim_since = Some(now);
            return false;
        };
        if now.saturating_sub(since) < Duration::from_secs(120) {
            return false;
        }
        tracing::info!(?log, "Pathfind collect set aside a trunk with no mine");
        self.tried_logs.push(log);
        self.aim_log = None;
        self.aim_since = None;
        self.plan = None;
        self.scaffold_cell = None;
        self.climb_blocked = false;
        true
    }

    fn note_progress(&mut self, feet: [f32; 3], _now: Duration) {
        if self.last_feet.is_none_or(|prev| {
            horizontal(prev, feet) > 0.4 || (prev[1] - feet[1]).abs() > 1.2
        }) {
            self.last_feet = Some(feet);
        }
    }
}

pub(in crate::play) struct SkillDrive<'a> {
    pub now: Duration,
    pub goal: Option<[f32; 3]>,
    pub mine: Option<Cell>,
    pub mine_exact: bool,
    pub use_block: Option<(Cell, bool)>,
    pub use_face: Option<u8>,
    pub need_scaffold: bool,
    pub note: &'a str,
}

impl SkillDrive<'_> {
    /// Leaves out this tick's cut or block. With a mob in reach the hand holds
    /// the weapon; taking a block in between let every second swing go.
    pub fn keep_weapon(&mut self) {
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
        self.need_scaffold = false;
    }
}

/// Whether the player's speed carries it over a drop of more than three blocks
/// within the next moment.
fn drop_ahead(world: &LiveWorld<'_>, feet: [f32; 3], velocity: [f32; 2]) -> bool {
    const LOOK_AHEAD: f32 = 0.3;
    if velocity[0].hypot(velocity[1]) < 0.5 {
        return false;
    }
    let x = (feet[0] + velocity[0] * LOOK_AHEAD).floor() as i32;
    let z = (feet[2] + velocity[1] * LOOK_AHEAD).floor() as i32;
    let y = (feet[1] + 0.01).floor() as i32;
    (0..=3).all(|down| {
        matches!(
            world.identifier([x, y - down, z]),
            Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water")
        )
    })
}

/// Whether a jump taken now would carry the player past the side of its
/// landing and over a drop. Only a player on the ground can still brake.
fn jump_drifts_over_drop(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    landing: [f32; 3],
    velocity: [f32; 2],
) -> bool {
    const AIR_TIME: f32 = 0.5;
    const MIN_DRIFT: f32 = 1.2;
    let under = [feet[0], feet[1] - 0.1, feet[2]].map(|v| v.floor() as i32);
    if world.identifier(under).is_none_or(|id| id == "minecraft:air") {
        return false;
    }
    let (dx, dz) = (landing[0] - feet[0], landing[2] - feet[2]);
    let length = dx.hypot(dz);
    if length < 0.05 {
        return false;
    }
    // Speed across the line from the feet to the landing.
    let across = (velocity[0] * dz - velocity[1] * dx) / length;
    if across.abs() < MIN_DRIFT {
        return false;
    }
    let side = [dz / length * across * AIR_TIME, -dx / length * across * AIR_TIME];
    let x = (landing[0] + side[0]).floor() as i32;
    let z = (landing[2] + side[1]).floor() as i32;
    let y = (landing[1] + 0.01).floor() as i32;
    (0..=4).all(|down| world.identifier([x, y - down, z]) == Some("minecraft:air"))
}

/// Whether this step and the two after it are level walks in one direction.
/// The third step leaves room to slow down.
fn level_run_ahead(feet: [f32; 3], steps: &[Step]) -> bool {
    let [now, next, after, ..] = steps else {
        return false;
    };
    let leg = |a: [f32; 3], b: [f32; 3]| [b[0] - a[0], b[2] - a[2]];
    let heading = leg(now.to, next.to);
    let on_heading = |v: [f32; 2]| {
        v[0] * heading[0] + v[1] * heading[1]
            > 0.8 * v[0].hypot(v[1]) * heading[0].hypot(heading[1])
    };
    [now, next, after].iter().all(|step| {
        step.kind == StepKind::Walk && (step.to[1] - feet[1]).abs() <= 0.3
    }) && on_heading(leg(feet, now.to))
        && on_heading(leg(next.to, after.to))
}

fn apply_step(
    gear: &mut SkillDrive<'_>,
    player: &PlayerState,
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    step: &Step,
    runner: &mut Runner,
) {
    match step.kind {
        StepKind::Dig | StepKind::BreakPlaced => {
            if let Some(cell) = next_dig_cell(world, feet, step, runner.mine_hold_cell) {
                // A planned break 13 blocks below the shelf is not in
                // mine reach. Walk toward the opening instead of standing
                // on a mine that drive cannot start.
                if !in_mine_reach(feet, cell) {
                    gear.goal = Some([
                        cell[0] as f32 + 0.5,
                        feet[1],
                        cell[2] as f32 + 0.5,
                    ]);
                    gear.note = "Pathfind: walking";
                    return;
                }
                gear.mine = Some(cell);
                gear.mine_exact = true;
                // Keep a walk goal on the block. Drive walk-up and mining
                // need a nearby aim, and the observer otherwise reports no
                // walkable route and stands still.
                gear.goal = Some([
                    cell[0] as f32 + 0.5,
                    feet[1],
                    cell[2] as f32 + 0.5,
                ]);
                if step.kind == StepKind::BreakPlaced {
                    runner.placed_cut = true;
                    gear.note = "Pathfind: breaking a placed block to get unstuck";
                } else {
                    runner.natural_cut = true;
                    gear.note = "Pathfind: mining a natural block on the route";
                }
                return;
            }
            gear.goal = Some(step.to);
            gear.note = "Pathfind: walking";
        }
        StepKind::Pillar | StepKind::Bridge => {
            if let Some(at) = step.place_at {
                if world.is_refuge_shell(at) {
                    tracing::info!(
                        cell = ?at,
                        kind = ?step.kind,
                        "Pathfind refused placement on protected refuge or approach cell"
                    );
                    gear.goal = Some(step.to);
                    gear.note = "Pathfind: walking";
                    return;
                }
                if !world.identifier(at).is_none_or(replaceable_for_place) {
                    gear.goal = Some(step.to);
                    gear.note = "Pathfind: walking";
                    return;
                }
            }
            if !has_scaffold(player) {
                gear.note = "Pathfind: no scaffold block in inventory";
                gear.goal = Some(step.to);
                return;
            }
            // Off centre the body overlaps the next column, and in a shaft the
            // head then hits its wall on every jump. Stand in the middle first.
            let grounded = (feet[1] - feet[1].round()).abs() < 0.02;
            if step.kind == StepKind::Pillar
                && grounded
                && ((feet[0] - step.to[0]).abs() > 0.2 || (feet[2] - step.to[2]).abs() > 0.2)
            {
                gear.goal = Some([step.to[0], feet[1], step.to[2]]);
                gear.note = "Pathfind: walking";
                return;
            }
            gear.need_scaffold = true;
            if let Some((against, face)) = step.place_against {
                gear.use_block = Some((against, true));
                gear.use_face = Some(face);
                runner.pillar = step.kind == StepKind::Pillar;
                gear.note = if runner.pillar {
                    "Pathfind: pillaring up"
                } else {
                    "Pathfind: bridging a gap"
                };
            }
        }
        StepKind::Climb => {
            gear.goal = Some(step.to);
            runner.dropping = step.to[1] < feet[1] - 0.3;
            gear.note = if step.to[1] > feet[1] + 0.3 {
                "Pathfind: climbing"
            } else if step.to[1] < feet[1] - 0.3 {
                "Pathfind: climbing down"
            } else {
                "Pathfind: stepping off a ladder"
            };
        }
        StepKind::Walk | StepKind::Jump | StepKind::Swim | StepKind::Fall => {
            let feet_cell = [
                feet[0].floor() as i32,
                feet[1].floor() as i32,
                feet[2].floor() as i32,
            ];
            let in_water = world.in_water_at(feet);
            let below_open = matches!(
                world.identifier([feet_cell[0], feet_cell[1] - 1, feet_cell[2]]),
                Some(
                    "minecraft:air"
                        | "minecraft:water"
                        | "minecraft:flowing_water"
                        | "minecraft:ladder"
                        | "minecraft:vine"
                ) | None
            );
            // Walk steps were not checked. Live 7dd54c78 then followed
            // Walk to [-97.5, 63.0, -6.5] from [-98.87, 63.0, -6.40]
            // while the feet cell stood over air and the player never
            // closed the 1.37 m gap. Skip dry-ground verify_move while
            // swimming up a waterfall or climbing onto a bank from water,
            // where swim_open / swim_exit_open already verified clearance.
            let swim_climb = in_water
                && (step.kind == StepKind::Swim
                    || (step.kind == StepKind::Walk && step.to[1] > feet[1] + 0.2));
            if !swim_climb
                && (matches!(step.kind, StepKind::Jump | StepKind::Fall)
                    || step.to[1] > feet[1] + 0.4
                    || (step.kind == StepKind::Walk && below_open))
            {
                if !super::moves::verify_planned_move(
                    world,
                    feet,
                    step.to,
                    step.kind == StepKind::Jump,
                ) {
                    tracing::info!(
                        kind = ?step.kind,
                        to = ?step.to,
                        feet = ?feet,
                        "Pathfind verify_move rejected the current step"
                    );
                    remember_blocked_step(&mut runner.blocked_steps, step.to);
                    runner.plan = None;
                    runner.step_index = 0;
                    // Live f75337ef stood in water at [-103.3, 59.45, 15.91]
                    // and walked at bank [-102.5, 60.0, 16.5]. Drive jumps
                    // only when the goal is more than 0.55 above the feet,
                    // so a 0.55 m bank never got a jump.
                    if in_water && step.to[1] > feet[1] + 0.2 {
                        let mut goal = step.to;
                        goal[1] = step.to[1].max(feet[1] + 1.0);
                        gear.goal = Some(goal);
                    } else {
                        // Live 26fa433d kept walking at a rejected Jump
                        // into the pit wall at [-118.5, 56.0, 8.3]. Hold
                        // the feet so the next search can pick another step.
                        gear.goal = Some(feet);
                    }
                    gear.note = "Pathfind: walking";
                    return;
                }
            }
            let mut goal = step.to;
            let below = [feet_cell[0], feet_cell[1] - 1, feet_cell[2]];
            let solid_floor = world.identifier(below).is_some_and(|id| {
                !matches!(
                    id,
                    "minecraft:air"
                        | "minecraft:water"
                        | "minecraft:flowing_water"
                        | "minecraft:ladder"
                        | "minecraft:vine"
                ) && !id.ends_with("_leaves")
            });
            if feet[1] > step.to[1] + 0.6 {
                if (in_water && !solid_floor) || (!solid_floor && horizontal(feet, step.to) <= 0.6) {
                    // Deep water or already falling inside the landing column:
                    // steer straight onto the landing without overshooting it.
                    goal = step.to;
                } else {
                    // The observer stops when the work goal is within 0.7 m
                    // and the goal Y is within 3 of the eye. Live 98bac3fc
                    // parked at [-68.5, 69.0, -24.3] on Fall to
                    // [-68.5, 68.0, -23.5] because the lip sat 0.8 m away.
                    // Aim past the lip at the current height so the player
                    // walks off instead of stopping on the shelf.
                    // A landing farther off has level ground before its lip. The
                    // nearest lower cell can then lie another way, behind a
                    // wall, so walk straight at the landing instead.
                    let lip = if horizontal(feet, step.to) <= 1.5 {
                        drop_lip(world, feet, step.to, &runner.blocked_steps).unwrap_or(step.to)
                    } else {
                        step.to
                    };
                    goal[0] = lip[0];
                    goal[1] = feet[1];
                    goal[2] = lip[2];
                    let dx = lip[0] - feet[0];
                    let dz = lip[2] - feet[2];
                    let len = dx.hypot(dz);
                    if len > 0.05 {
                        goal[0] = lip[0] + dx / len * 0.9;
                        goal[2] = lip[2] + dz / len * 0.9;
                    }
                }
            }
            if step.kind == StepKind::Swim && step.to[1] >= feet[1] - 0.6 {
                // Keep jump held while swimming across a pond surface so the
                // player stays buoyant instead of sinking into the pond wall.
                goal[1] = goal[1].max(feet[1] + 0.65);
            } else if in_water && step.to[1] >= feet[1] - 0.2 {
                goal[1] = step.to[1].max(feet[1] + 1.0);
            }
            gear.goal = Some(goal);
            let is_drop = feet[1] > step.to[1] + 0.6 || step.kind == StepKind::Fall;
            runner.dropping = is_drop;
            gear.note = if feet[1] > step.to[1] + 0.6 {
                "Pathfind: dropping"
            } else {
                match step.kind {
                    StepKind::Swim => "Pathfind: swimming",
                    StepKind::Jump => "Pathfind: jumping",
                    StepKind::Fall => "Pathfind: dropping",
                    _ => "Pathfind: walking",
                }
            };
        }
    }
}

fn drop_lip(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    landing: [f32; 3],
    blocked: &[Cell],
) -> Option<[f32; 3]> {
    let bx = feet[0].floor() as i32;
    let bz = feet[2].floor() as i32;
    let mut best: Option<([f32; 3], f32)> = None;
    for (dx, dz) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ] {
        let Some((stand, _)) = super::standing_or_swim(
            world,
            (bx + dx) as f32 + 0.5,
            (bz + dz) as f32 + 0.5,
            feet[1] + 0.35,
        ) else {
            continue;
        };
        if stand[1] >= feet[1] - 0.6 {
            continue;
        }
        let stand_cell = [
            stand[0].floor() as i32,
            stand[1].floor() as i32,
            stand[2].floor() as i32,
        ];
        if blocked.contains(&stand_cell) {
            continue;
        }
        let dist = horizontal(stand, landing);
        if best.is_none_or(|(_, old)| dist < old) {
            best = Some((stand, dist));
        }
    }
    best.map(|(stand, _)| stand)
}

fn step_done(feet: [f32; 3], step: &Step, world: &LiveWorld<'_>) -> bool {
    if matches!(step.kind, StepKind::Dig | StepKind::BreakPlaced)
        && step.dig.iter().any(|c| {
            world
                .identifier(*c)
                .is_some_and(|id| id != "minecraft:air")
        })
    {
        return false;
    }
    if let Some(at) = step.place_at {
        if world.identifier(at).is_none_or(replaceable_for_place) {
            return false;
        }
    }
    // The observer treats a work goal within 0.7 m as reached and stops.
    // A tighter finish radius leaves the player standing on that goal
    // while this step never completes.
    if horizontal(feet, step.to) > 0.85 {
        return false;
    }
    // A downward step is finished only after the player actually drops.
    // The old 1.1 m Y slack marked a drop done while the player was
    // still standing on the shelf, including a Walk step whose stand
    // sat less than 0.6 m below the feet.
    let dropping = step.kind == StepKind::Fall || step.to[1] < feet[1] - 0.4;
    let climbing = step.to[1] > feet[1] + 0.4;
    // Live 9f680334 stood at [-97.3, 66.0, -40.3], 0.82 m from Jump
    // [-97.5, 67.0, -39.5]. A hop in that pit reached the 0.45 m Y
    // window, the Jump counted as done, and the next Dig held the
    // player on grass [-97, 68, -40] that the pit wall hid.
    if step.kind == StepKind::Jump || climbing {
        let dest_x = step.to[0].floor() as i32;
        let dest_z = step.to[2].floor() as i32;
        if feet[0].floor() as i32 != dest_x || feet[2].floor() as i32 != dest_z {
            return false;
        }
    }
    let y_slack = if dropping || climbing { 0.45 } else { 1.1 };
    if (feet[1] - step.to[1]).abs() <= y_slack {
        return true;
    }
    // Water used to finish every step. A Fall into the house pool then
    // counted as done while the player was still 10 blocks above the
    // landing, and the next Walk kept them on the surface.
    if dropping {
        return false;
    }
    if step.kind != StepKind::Swim {
        return false;
    }
    world.in_water_at(feet)
}

/// Collision-store ids down a planned landing column. A drop longer than
/// 3 blocks is judged from these ids, not from the voxel class alone.
fn log_landing_column(world: &LiveWorld<'_>, landing: [f32; 3]) {
    let x = landing[0].floor() as i32;
    let z = landing[2].floor() as i32;
    let top = landing[1].floor() as i32 + 2;
    let bottom = landing[1].floor() as i32 - 4;
    for y in (bottom..=top).rev() {
        let cell = [x, y, z];
        tracing::info!(
            x,
            y,
            z,
            loaded = world.loaded(cell),
            runtime_id = ?world.runtime_id(cell),
            id = world.identifier(cell).unwrap_or("unresolved"),
            water = world.water_at(cell),
            "Pathfind landing column"
        );
    }
}

fn remember_blocked_step(blocked: &mut Vec<Cell>, to: [f32; 3]) {
    let cell = [
        to[0].floor() as i32,
        to[1].floor() as i32,
        to[2].floor() as i32,
    ];
    if blocked.contains(&cell) {
        return;
    }
    tracing::info!(?cell, to = ?to, "Pathfind set aside a step the feet could not take");
    blocked.push(cell);
    if blocked.len() > 12 {
        blocked.remove(0);
    }
}

/// Collision-store ids beside the feet. A drop or corner stall is judged
/// from these ids, not from the voxel class alone.
fn log_feet_neighbors(world: &LiveWorld<'_>, feet: [f32; 3]) {
    let base = [
        feet[0].floor() as i32,
        feet[1].floor() as i32,
        feet[2].floor() as i32,
    ];
    tracing::info!(
        x = base[0],
        y = base[1],
        z = base[2],
        loaded = world.loaded(base),
        runtime_id = ?world.runtime_id(base),
        id = world.identifier(base).unwrap_or("unresolved"),
        below_id = world
            .identifier([base[0], base[1] - 1, base[2]])
            .unwrap_or("unresolved"),
        below_runtime = ?world.runtime_id([base[0], base[1] - 1, base[2]]),
        head_id = world
            .identifier([base[0], base[1] + 1, base[2]])
            .unwrap_or("unresolved"),
        head_runtime = ?world.runtime_id([base[0], base[1] + 1, base[2]]),
        "Pathfind feet cell"
    );
    for (dx, dz) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ] {
        let x = base[0] + dx;
        let z = base[2] + dz;
        for y in [base[1] - 1, base[1], base[1] + 1] {
            let cell = [x, y, z];
            tracing::info!(
                x,
                y,
                z,
                loaded = world.loaded(cell),
                runtime_id = ?world.runtime_id(cell),
                id = world.identifier(cell).unwrap_or("unresolved"),
                "Pathfind feet neighbor"
            );
        }
    }
}

/// Collision-store ids under nearby trunks. Voxel class 0 is a decoded air
/// or plant. This log records the runtime id the store actually holds.
fn log_nearby_log_columns(world: &LiveWorld<'_>, feet: [f32; 3]) {
    let base = feet.map(|v| v.floor() as i32);
    let mut logged = 0_u32;
    for radius in 1_i32..=24 {
        for x in -radius..=radius {
            for z in -radius..=radius {
                if x.abs() != radius && z.abs() != radius {
                    continue;
                }
                let wx = base[0] + x;
                let wz = base[2] + z;
                let mut lowest: Option<i32> = None;
                for y in (base[1] - 12)..=(base[1] + 20) {
                    let cell = [wx, y, wz];
                    if world.identifier(cell).is_some_and(gear::log) {
                        lowest = Some(y);
                        break;
                    }
                }
                let Some(log_y) = lowest else {
                    continue;
                };
                let below = [wx, log_y - 1, wz];
                if world.identifier(below).is_some_and(gear::log) {
                    continue;
                }
                let below = world.identifier(below).unwrap_or("unresolved");
                let grounded = trunk_base(world, [wx, log_y, wz]);
                // Nearby canopy logs used to fill the 8-column log before
                // a grounded wild trunk farther out.
                if !grounded && logged >= 4 {
                    continue;
                }
                tracing::info!(
                    x = wx,
                    z = wz,
                    log_y,
                    below,
                    trunk_base = grounded,
                    "Pathfind log column"
                );
                logged += 1;
                if logged >= 8 {
                    return;
                }
            }
        }
    }
}

fn reachable_log(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    skip: &[Cell],
) -> Option<(Cell, [f32; 3])> {
    let base = feet.map(|v| v.floor() as i32);
    let mut best: Option<(Cell, [f32; 3], f32)> = None;
    let started = std::time::Instant::now();
    for radius in 1_i32..=64 {
        if best.is_some_and(|(_, _, d)| (radius as f32) >= d)
            || started.elapsed() >= Duration::from_millis(350)
        {
            break;
        }
        for x in -radius..=radius {
            for z in -radius..=radius {
                if x.abs() != radius && z.abs() != radius {
                    continue;
                }
                let wx = base[0] + x;
                let wz = base[2] + z;
                // A canopy log with air under it is only a mine target when
                // a ground stand is already inside reach. Otherwise collect
                // wants the trunk base, or a farther tree that has one.
                for y in (base[1] - 12)..=(base[1] + 20) {
                    let cell = [wx, y, wz];
                    if skipped_trunk(skip, cell) {
                        continue;
                    }
                    // guarded() searches nearby constructed blocks. Calling
                    // it on every cell kept the 350 ms scan from reaching
                    // the grounded spruce at [-121, 71, -3].
                    if !world.identifier(cell).is_some_and(gear::log) {
                        continue;
                    }
                    if in_guarded_house(cell) || world.guarded(cell) {
                        continue;
                    }
                    // Canopy logs over real air are not mine targets from
                    // the ground. Keep a trunk whose base sits on dirt,
                    // grass, or stone.
                    if !trunk_base(world, cell) && !in_mine_reach(feet, cell) {
                        continue;
                    }
                    let Some(stand) = mine_stand(world, cell) else {
                        continue;
                    };
                    let dist = horizontal(feet, stand)
                        + if trunk_base(world, cell) { 0. } else { 4. };
                    if best.is_none_or(|(_, _, d)| dist < d) {
                        best = Some((cell, stand, dist));
                    }
                }
            }
        }
    }
    if let Some((cell, stand, _)) = best {
        tracing::info!(
            ?cell,
            ?stand,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Pathfind reachable log scan"
        );
        Some((cell, stand))
    } else {
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Pathfind reachable log scan missed"
        );
        None
    }
}

/// A ground stand beside `log` from which the log is inside mine reach.
/// The highest collision surface is often the canopy log itself. That stand
/// floats over the air under the trunk, so collect looks down to solid ground.
fn mine_stand(world: &LiveWorld<'_>, log: Cell) -> Option<[f32; 3]> {
    let mut best: Option<([f32; 3], f32)> = None;
    for radius in 0_i32..=3 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if radius > 0 && dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let x = (log[0] + dx) as f32 + 0.5;
                let z = (log[2] + dz) as f32 + 0.5;
                let Some(stand) = ground_stand_from(world, x, z, log[1] as f32 + 2.0) else {
                    continue;
                };
                if !in_mine_reach(stand, log) {
                    continue;
                }
                let dist = horizontal(stand, [log[0] as f32 + 0.5, stand[1], log[2] as f32 + 0.5]);
                if best.is_none_or(|(_, d)| dist < d) {
                    best = Some((stand, dist));
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|(stand, _)| stand)
}

fn nearest_tree_ground(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    skip: &[Cell],
) -> Option<(Cell, [f32; 3])> {
    let base = feet.map(|v| v.floor() as i32);
    let mut best: Option<(Cell, f32)> = None;
    let started = std::time::Instant::now();
    for radius in 1_i32..=64 {
        if best.is_some_and(|(_, d)| (radius as f32) >= d)
            || started.elapsed() >= Duration::from_millis(350)
        {
            break;
        }
        for x in -radius..=radius {
            for z in -radius..=radius {
                if x.abs() != radius && z.abs() != radius {
                    continue;
                }
                let wx = base[0] + x;
                let wz = base[2] + z;
                for y in (base[1] - 12)..=(base[1] + 20) {
                    let cell = [wx, y, wz];
                    if skipped_trunk(skip, cell) {
                        continue;
                    }
                    if !world.identifier(cell).is_some_and(gear::log) {
                        continue;
                    }
                    if in_guarded_house(cell) || world.guarded(cell) {
                        continue;
                    }
                    if !trunk_base(world, cell) {
                        break;
                    }
                    let dist = horizontal(
                        feet,
                        [wx as f32 + 0.5, feet[1], wz as f32 + 0.5],
                    );
                    if best.is_none_or(|(_, d)| dist < d) {
                        best = Some((cell, dist));
                    }
                    break;
                }
            }
        }
    }
    let Some((log, _)) = best else {
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            "Pathfind tree ground scan missed"
        );
        return None;
    };
    tracing::info!(
        ?log,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "Pathfind tree ground scan"
    );
    let mut stand_best: Option<([f32; 3], f32)> = None;
    for radius in 1_i32..=3 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let x = (log[0] + dx) as f32 + 0.5;
                let z = (log[2] + dz) as f32 + 0.5;
                let Some(stand) = ground_stand_from(world, x, z, log[1] as f32 + 2.0) else {
                    continue;
                };
                let dist = horizontal(feet, stand);
                if stand_best.is_none_or(|(_, d)| dist < d) {
                    stand_best = Some((stand, dist));
                }
            }
        }
        if stand_best.is_some() {
            break;
        }
    }
    stand_best.map(|(stand, _)| (log, stand))
}

fn ground_stand_from(world: &LiveWorld<'_>, x: f32, z: f32, from_y: f32) -> Option<[f32; 3]> {
    let mut from_y = from_y;
    for _ in 0..8 {
        let stand = super::navigation_standing_from(world, x, z, from_y, 24.0)?;
        if ground_supported(world, stand) {
            return Some(stand);
        }
        let next = stand[1] - 0.25;
        if next >= from_y - 0.01 {
            return None;
        }
        from_y = next;
    }
    None
}

fn stand_support_cell(stand: [f32; 3]) -> Cell {
    [
        stand[0].floor() as i32,
        (stand[1] - 0.05).floor() as i32,
        stand[2].floor() as i32,
    ]
}

fn leaf(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_leaves")
}

fn solid_support(world: &LiveWorld<'_>, cell: Cell) -> bool {
    world.identifier(cell).is_some_and(|id| {
        id != "minecraft:air"
            && id != "minecraft:water"
            && id != "minecraft:flowing_water"
            && id != "minecraft:lava"
            && !leaf(id)
    })
}

fn nearest_higher_stand(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    tried: &[Cell],
) -> Option<[f32; 3]> {
    let base_x = feet[0].floor() as i32;
    let base_z = feet[2].floor() as i32;
    let mut best = None;
    let mut best_score = f32::MAX;
    for radius in 1i32..=12 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let x = (base_x + dx) as f32 + 0.5;
                let z = (base_z + dz) as f32 + 0.5;
                let Some(stand) =
                    super::navigation_standing_from(world, x, z, goal[1] + 1.5, 24.0)
                else {
                    continue;
                };
                if stand[1] < feet[1] + 1.0 || stand[1] > goal[1] + 2.0 {
                    continue;
                }
                if !ground_supported(world, stand) {
                    continue;
                }
                let stand_cell = stand.map(|v| v.floor() as i32);
                if tried.contains(&stand_cell) {
                    continue;
                }
                let score = horizontal(stand, goal) + (stand[1] - goal[1]).abs() * 2.0;
                if score < best_score {
                    best_score = score;
                    best = Some(stand);
                }
            }
        }
        if best.is_some() {
            return best;
        }
    }
    best
}

fn ground_supported(world: &LiveWorld<'_>, stand: [f32; 3]) -> bool {
    let cell = stand_support_cell(stand);
    let Some(id) = world.identifier(cell) else {
        return false;
    };
    if gear::log(id) {
        return column_grounded(world, cell);
    }
    solid_support(world, cell)
}

fn column_grounded(world: &LiveWorld<'_>, mut cell: Cell) -> bool {
    for _ in 0..16 {
        let below = [cell[0], cell[1] - 1, cell[2]];
        match world.identifier(below) {
            Some(id) if gear::log(id) => cell = below,
            Some(_) if solid_support(world, below) => return true,
            _ => return false,
        }
    }
    false
}

fn trunk_base(world: &LiveWorld<'_>, log: Cell) -> bool {
    let below = [log[0], log[1] - 1, log[2]];
    if world.identifier(below).is_some_and(gear::log) {
        return false;
    }
    solid_support(world, below)
}

fn escape_better(plan: &Plan, escape: &Plan, feet: [f32; 3], goal: [f32; 3]) -> bool {
    if escape.reached {
        return true;
    }
    if plan.steps.is_empty() && !escape.steps.is_empty() {
        return true;
    }
    if !escape.placed_breaks.is_empty() && plan.placed_breaks.is_empty() {
        return true;
    }
    plan_gap(escape, feet, goal) + 0.5 < plan_gap(plan, feet, goal)
}

fn plan_gap(plan: &Plan, feet: [f32; 3], goal: [f32; 3]) -> f32 {
    let end = plan.steps.last().map(|step| step.to).unwrap_or(feet);
    horizontal(end, goal) + (end[1] - goal[1]).abs()
}

fn nearest_scaffold_drop(stream: &WorldStream, feet: [f32; 3]) -> Option<[f32; 3]> {
    let mut drops = Vec::new();
    stream.authority().dropped_items_into(0., &mut drops);
    drops
        .into_iter()
        .filter(|d| {
            d.item
                .identifier
                .as_deref()
                .is_some_and(natural_scaffold_item)
        })
        .filter(|d| horizontal(d.position, feet) < 16. && (d.position[1] - feet[1]).abs() < 12.)
        .min_by(|a, b| horizontal(a.position, feet).total_cmp(&horizontal(b.position, feet)))
        .map(|d| d.position)
}

fn nearest_drop(stream: &WorldStream, feet: [f32; 3], kind: CollectKind) -> Option<[f32; 3]> {
    let mut drops = Vec::new();
    stream.authority().dropped_items_into(0., &mut drops);
    drops
        .into_iter()
        .filter(|d| {
            d.item.identifier.as_deref().is_some_and(|id| match kind {
                CollectKind::Log => gear::log(id),
            })
        })
        .filter(|d| horizontal(d.position, feet) < 16. && (d.position[1] - feet[1]).abs() < 8.)
        .min_by(|a, b| horizontal(a.position, feet).total_cmp(&horizontal(b.position, feet)))
        .map(|d| d.position)
}

/// A passive animal within sight of the feet, named for the explore result.
fn passive_in_view(stream: &WorldStream, feet: [f32; 3]) -> Option<String> {
    stream
        .authority()
        .remote_actors()
        .filter(|a| !a.life().dead)
        .filter_map(|a| match &a.kind {
            protocol::ActorKind::Entity { identifier } => Some((identifier, a.position)),
            _ => None,
        })
        .filter(|(id, _)| {
            matches!(
                id.as_ref(),
                "minecraft:cow"
                    | "minecraft:pig"
                    | "minecraft:sheep"
                    | "minecraft:chicken"
                    | "minecraft:rabbit"
                    | "minecraft:horse"
                    | "minecraft:llama"
                    | "minecraft:goat"
                    | "minecraft:mooshroom"
            )
        })
        .filter(|(_, p)| p.iter().all(|v| v.is_finite()) && horizontal(*p, feet) <= 20.)
        .min_by(|a, b| horizontal(a.1, feet).total_cmp(&horizontal(b.1, feet)))
        .map(|(id, p)| format!("{id}@[{:.0}, {:.0}, {:.0}]", p[0], p[1], p[2]))
}

/// Whether the way from `feet` to `goal` leads at a hostile within eight blocks.
fn runs_at_hostile(feet: [f32; 3], goal: [f32; 3], hostile: [f32; 3]) -> bool {
    let distance = horizontal(feet, hostile);
    let ahead = (goal[0] - feet[0]) * (hostile[0] - feet[0])
        + (goal[2] - feet[2]) * (hostile[2] - feet[2]);
    distance <= 8. && ahead > 0.7 * distance * horizontal(feet, goal)
}

/// Sixteen blocks from `feet`, away from every hostile in range. The closest
/// ones count most. Falls back to directly away from `threat`.
fn flee_goal(stream: &WorldStream, feet: [f32; 3], threat: [f32; 3]) -> [f32; 3] {
    let mut push = [0_f32; 2];
    for actor in stream.authority().remote_actors() {
        if actor.life().dead || !crate::play::observer::survival::hostile(actor) {
            continue;
        }
        let (dx, dz) = (feet[0] - actor.position[0], feet[2] - actor.position[2]);
        let distance = dx.hypot(dz);
        if (0.1..=16.).contains(&distance) {
            push[0] += dx / distance.powi(2);
            push[1] += dz / distance.powi(2);
        }
    }
    let mut length = push[0].hypot(push[1]);
    if length < 0.02 {
        push = [feet[0] - threat[0], feet[2] - threat[2]];
        length = push[0].hypot(push[1]).max(0.1);
    }
    [
        feet[0] + push[0] / length * 16.,
        feet[1],
        feet[2] + push[1] / length * 16.,
    ]
}

/// Whether a flight has a mob to run from. After a recent hit it may come from
/// any mob the flight would still run from.
pub(in crate::play) fn flight_needed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    hurt_recently: bool,
) -> bool {
    let range = if hurt_recently { FLEE_CLEAR } else { FLEE_START };
    let world = LiveWorld::open(stream, collisions);
    nearest_hostile(stream, world.collision(), feet)
        .is_some_and(|mob| horizontal(feet, mob) <= range)
}

fn nearest_hostile(
    stream: &WorldStream,
    world: &sim::PaletteWorld<'_>,
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    stream
        .authority()
        .remote_actors()
        .filter(|a| {
            crate::play::observer::survival::hostile(a)
                && a.position.iter().all(|v| v.is_finite())
                && crate::play::observer::can_threaten(world, feet, a)
        })
        .map(|a| a.position)
        .min_by(|a, b| horizontal(*a, feet).total_cmp(&horizontal(*b, feet)))
}

/// House logs sit in this box and the structure guard will not treat them
/// as wild trees.
fn in_guarded_house(cell: Cell) -> bool {
    (-113..=-90).contains(&cell[0]) && (-13..=7).contains(&cell[2])
}

/// Whether the player can reach no more than [`STUCK_CELLS`] cells from
/// `feet` without breaking a placed block. A search that runs out of time
/// proves nothing, so it counts as not boxed in.
pub(in crate::play) fn boxed_in(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    player: &PlayerState,
) -> bool {
    const BUDGET: Duration = Duration::from_millis(60);
    if !enclosed(world, feet) {
        return false;
    }
    let visited = std::cell::Cell::new(0usize);
    let started = Instant::now();
    let plan = plan_to_budget(
        world,
        feet,
        feet,
        |_| {
            visited.set(visited.get() + 1);
            // The start is tested once before the search and once inside it.
            visited.get() > STUCK_CELLS + 1
        },
        scaffold_count(player).min(24),
        false,
        has_pickaxe(player),
        &[],
        BUDGET,
    );
    !plan.reached && started.elapsed() < BUDGET
}

/// True when every loaded side of the feet cell is blocked or drops past a
/// survivable landing. An open air neighbor with a safe floor or water below
/// means the player can walk or drop without breaking a wall.
fn enclosed(world: &LiveWorld<'_>, feet: [f32; 3]) -> bool {
    let fx = feet[0].floor() as i32;
    let fy = feet[1].floor() as i32;
    let fz = feet[2].floor() as i32;
    for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let feet_n = [fx + dx, fy, fz + dz];
        let head_n = [fx + dx, fy + 1, fz + dz];
        if world.identifier(feet_n) == Some("minecraft:air")
            && world.identifier(head_n) == Some("minecraft:air")
        {
            let nx = (fx + dx) as f32 + 0.5;
            let nz = (fz + dz) as f32 + 0.5;
            if let Some((landing, swim)) = super::standing_or_swim(world, nx, nz, feet[1] + 0.35)
                && (swim || feet[1] - landing[1] <= 6.2)
            {
                return false;
            }
        }
    }
    true
}

fn shore_blocked(world: &LiveWorld<'_>, feet: [f32; 3], stand: [f32; 3]) -> bool {
    let steps = horizontal(feet, stand).ceil() as i32 + 1;
    let fy = feet[1].floor() as i32;
    let sy = stand[1].floor() as i32;
    let fx = feet[0].floor() as i32;
    let fz = feet[2].floor() as i32;
    let sx = stand[0].floor() as i32;
    let sz = stand[2].floor() as i32;
    if sx != fx && sz != fz {
        let dx = (sx - fx).signum();
        let dz = (sz - fz).signum();
        for (cx, cz) in [(fx + dx, fz), (fx, fz + dz)] {
            for cy in [sy, sy + 1] {
                if world.constructed([cx, cy, cz]) {
                    return true;
                }
            }
        }
    }
    for i in 1..=steps {
        let t = i as f32 / steps as f32;
        let x = (feet[0] + (stand[0] - feet[0]) * t).floor() as i32;
        let z = (feet[2] + (stand[2] - feet[2]) * t).floor() as i32;
        for cy in [fy, sy, sy + 1] {
            let cell = [x, cy, z];
            if world.constructed(cell) {
                return true;
            }
        }
    }
    false
}

fn nearest_shore(world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<[f32; 3]> {
    let bx = feet[0].floor() as i32;
    let bz = feet[2].floor() as i32;
    let mut best: Option<([f32; 3], f32)> = None;
    for radius in 1_i32..=10 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let Some((stand, swim)) = super::standing_or_swim(
                    world,
                    (bx + dx) as f32 + 0.5,
                    (bz + dz) as f32 + 0.5,
                    feet[1] + 2.0,
                ) else {
                    continue;
                };
                if swim || stand[1] + 0.2 < feet[1] {
                    continue;
                }
                if shore_blocked(world, feet, stand) {
                    continue;
                }
                let dist = horizontal(feet, stand);
                if best.is_none_or(|(_, old)| dist < old) {
                    best = Some((stand, dist));
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|(stand, _)| stand)
}

fn mining_in_reach(
    runner: &mut Runner,
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    now: Duration,
) -> bool {
    let Some(cell) = runner.plan.as_ref().and_then(|plan| {
        plan.steps
            .get(runner.step_index)
            .and_then(|step| next_dig_cell(world, feet, step, runner.mine_hold_cell))
    }) else {
        runner.mine_hold_cell = None;
        runner.mine_hold_at = None;
        return false;
    };
    // A jump can take the block out of reach for a moment. Clearing the hold
    // here restarted its clock on every jump, and the step never timed out.
    if !in_mine_reach(feet, cell) {
        return false;
    }
    if runner.mine_hold_cell != Some(cell) {
        runner.mine_hold_cell = Some(cell);
        runner.mine_hold_at = Some(now);
        return true;
    }
    // Grass and dirt break in about a second. Stone by hand takes about
    // 8 s. A hold past 12 s means the pit wall is hiding the block, as
    // at [-97.3, 66.0, -40.3] on 9f680334.
    if runner
        .mine_hold_at
        .is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(12))
    {
        return false;
    }
    true
}

/// The block of a dig step to cut next: the one nearest the eye. The planner
/// lists a column from the bottom up, and on a step down the lowest block is
/// hidden behind the one above it, so mining it first never started.
///
/// A block already being cut stays the choice until it breaks. A player bobbing
/// in water came nearest to one block and then the other, and each change
/// started the cut and its time limit over.
fn next_dig_cell(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    step: &Step,
    cutting: Option<Cell>,
) -> Option<Cell> {
    if !matches!(step.kind, StepKind::Dig | StepKind::BreakPlaced) {
        return None;
    }
    if let Some(cell) = cutting
        && step.dig.contains(&cell)
        && in_mine_reach(feet, cell)
        && world
            .identifier(cell)
            .is_some_and(|id| id != "minecraft:air")
    {
        return Some(cell);
    }
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let distance = |cell: &Cell| -> f32 {
        (0..3)
            .map(|i| (cell[i] as f32 + 0.5 - eye[i]).powi(2))
            .sum()
    };
    step.dig
        .iter()
        .copied()
        .filter(|cell| {
            world
                .identifier(*cell)
                .is_some_and(|id| id != "minecraft:air")
        })
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
}

fn in_mine_reach(feet: [f32; 3], cell: Cell) -> bool {
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let aim = [
        cell[0] as f32 + 0.5,
        cell[1] as f32 + 0.5,
        cell[2] as f32 + 0.5,
    ];
    let dx = aim[0] - eye[0];
    let dy = aim[1] - eye[1];
    let dz = aim[2] - eye[2];
    (dx * dx + dy * dy + dz * dz).sqrt() <= gear::INTERACTION_DISTANCE
}

fn log_count(player: &PlayerState) -> u32 {
    gear::items(player)
        .filter(|(_, id, _)| gear::log(id))
        .map(|(_, _, n)| n)
        .sum()
}

fn scaffold_count(player: &PlayerState) -> u32 {
    gear::items(player)
        .filter(|(_, id, _)| scaffold_item(id))
        .map(|(_, _, n)| n)
        .sum()
}

fn has_scaffold(player: &PlayerState) -> bool {
    scaffold_count(player) > 0
}

fn has_pickaxe(player: &PlayerState) -> bool {
    gear::items(player).any(|(_, id, n)| n > 0 && id.ends_with("_pickaxe"))
}

fn natural_scaffold_block(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:podzol"
            | "minecraft:rooted_dirt"
            | "minecraft:sand"
            | "minecraft:gravel"
    )
}

fn natural_scaffold_item(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:sand"
            | "minecraft:gravel"
    )
}

fn nearest_natural_scaffold(world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<Cell> {
    let base = feet.map(|v| v.floor() as i32);
    let mut best: Option<(Cell, f32)> = None;
    // Live 38adaaa2 stood at y 56 and took dirt at y 48. The scan stopped
    // at the first ring, so grass beside the spruce at y 64 to 70 never
    // entered the choice. A cell more than 3 blocks down also needs a
    // drop the landing cap refuses.
    for radius in 1_i32..=24 {
        for x in -radius..=radius {
            for z in -radius..=radius {
                if x.abs() != radius && z.abs() != radius {
                    continue;
                }
                let wx = base[0] + x;
                let wz = base[2] + z;
                for y in (base[1] - 3)..=(base[1] + 16) {
                    let cell = [wx, y, wz];
                    if world.guarded(cell) || world.constructed(cell) || world.is_refuge_shell(cell) {
                        continue;
                    }
                    if !world.identifier(cell).is_some_and(natural_scaffold_block) {
                        continue;
                    }
                    if feet[1] - (y as f32) > 3.05 {
                        continue;
                    }
                    let stand = [
                        wx as f32 + 0.5,
                        y as f32 + 1.0,
                        wz as f32 + 0.5,
                    ];
                    let dist = horizontal(feet, stand) + (feet[1] - stand[1]).abs() * 2.0;
                    if best.is_none_or(|(_, d)| dist < d) {
                        best = Some((cell, dist));
                    }
                }
            }
        }
    }
    best.map(|(cell, _)| cell)
}

fn skipped_trunk(skip: &[Cell], cell: Cell) -> bool {
    skip.iter()
        .any(|held| held[0] == cell[0] && held[2] == cell[2])
}

/// A horizontal match from the pit below the door still needs a climb.
pub(in crate::play) fn doorstep_reached(feet: [f32; 3], goal: [f32; 3]) -> bool {
    horizontal(feet, goal) <= 0.65 && (feet[1] - goal[1]).abs() < 0.4
}

/// Where a trip home ends: close to `home` on the same floor.
pub(in crate::play) fn home_reached(feet: [f32; 3], home: [f32; 3]) -> bool {
    horizontal(feet, home) <= 2.5 && (feet[1] - home[1]).abs() <= 2.5
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}
