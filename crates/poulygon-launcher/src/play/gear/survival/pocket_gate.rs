//! Keeps the dig-down pocket away from hostile mobs.
//!
//! The pocket used to judge a site by terrain alone. On R104 a dig began with
//! a zombie 6 m away and closing. The zombie dropped into the shaft and the
//! roof was sealed over both of them. This module holds back a dig that a mob
//! could reach in time, refuses to call an occupied pocket sealed, and keeps
//! the observer's hands off the controls while the pocket digs and seals.
//! Getting out of an occupied shaft is left to the flee owner's 10 s
//! handoff after a mob_in_shaft preemption. The retreat here only covers
//! the time before a dig, which that handoff doesn't reach.

use super::{
    Blocks, Gear, Objective, Value, WorldStream, backstep, distance, is_ranged_hostile_kind,
    json, pocket_solid_id, probe_safe_flee_goal, terrain,
};
use crate::play::input::Input;
use crate::play::observer::pathfind::SkillOutcome;
use player_state::PlayerState;
use std::collections::VecDeque;
use std::time::Duration;

/// Seconds from dig start to a sealed roof. The clean R104 dig took 4.2 s.
const DIG_SECONDS: f32 = 4.2;
/// Added when the column needs a third block.
const THIRD_BLOCK_SECONDS: f32 = 1.0;
/// A mob this close to the opening can already hit the player.
const MOB_REACH: f32 = 1.5;
/// Closing speed that counts as an approach.
const APPROACH: f32 = 0.5;
/// Assumed speed of an approaching mob. Zombies on R104 closed at 1.5 to 2 m/s.
const CHASE_SPEED: f32 = 2.0;
const FAST_SPEED: f32 = 2.4;
/// Average speed allowed for a mob that isn't approaching yet. The zombie at
/// the clean R104 dig turned around and covered 7 m in 4 s.
const IDLE_SPEED: f32 = 1.5;
/// No mob needs more room than this. The clean R104 dig had a zombie at 12.9 m.
const MAX_CLEARANCE: f32 = 12.;
/// Mobs farther up or down count only when they're in sight.
const SAME_LEVEL: f32 = 7.;
const TRACK_RANGE: f32 = 40.;
const SAMPLE_EVERY: Duration = Duration::from_millis(200);
const TRACK_SPAN: Duration = Duration::from_millis(1800);
const MIN_SPAN: Duration = Duration::from_millis(600);
/// Extra room wanted before a retreat ends.
const RETREAT_MARGIN: f32 = 1.5;
const RETREAT_PATIENCE: Duration = Duration::from_secs(8);
const RETREAT_LEG: Duration = Duration::from_secs(4);
const CORNERED_AFTER: Duration = Duration::from_secs(3);
const LOG_EVERY: Duration = Duration::from_secs(5);
/// Pocket input older than this belongs to a tick some other owner took.
const FRESH: Duration = Duration::from_millis(400);
const RETREATING: &str = "Get safe: moving away from a mob before digging a night pocket";

fn gap(a: [f32; 3], b: [f32; 3]) -> f32 {
    distance(a, b).hypot(a[1] - b[1])
}

fn center(c: [i32; 3]) -> [f32; 3] {
    [c[0] as f32 + 0.5, c[1] as f32, c[2] as f32 + 0.5]
}

fn kind_of(actor: &client_world::ActorSnapshot) -> &str {
    match &actor.kind {
        protocol::ActorKind::Entity { identifier } => identifier.as_ref(),
        _ => "player",
    }
}

fn hostiles(stream: &WorldStream) -> impl Iterator<Item = &client_world::ActorSnapshot> {
    stream
        .authority()
        .remote_actors()
        .filter(|a| crate::play::observer::hostile(a) && a.position.iter().all(|v| v.is_finite()))
}

fn world<'a>(stream: &'a WorldStream, blocks: &'a Blocks) -> sim::PaletteWorld<'a> {
    sim::PaletteWorld::for_movement(
        stream.collision_store(),
        blocks.registry(stream.network_id_mode()),
        stream.current_dimension(),
    )
}

struct Track {
    id: u64,
    samples: VecDeque<(Duration, [f32; 3])>,
}

/// One hostile mob as the site check sees it.
pub(super) struct Mob {
    id: u64,
    kind: String,
    at: [f32; 3],
    /// Earlier positions with their age in seconds.
    before: Vec<(f32, [f32; 3])>,
    seen: bool,
}

/// Why one mob rules out a site.
pub(super) struct Verdict {
    id: u64,
    kind: String,
    at: [f32; 3],
    distance: f32,
    closing: Option<f32>,
    needed: f32,
}

impl Verdict {
    fn reason(&self) -> &'static str {
        match self.closing {
            None => "mob_approach_unknown",
            Some(s) if s >= APPROACH => "mob_closing",
            Some(_) => "mob_too_close",
        }
    }

    fn fields(&self) -> Value {
        json!({
            "actor": self.kind, "runtime_id": self.id, "mob_position": self.at,
            "distance": self.distance, "closing_speed": self.closing,
            "needed_distance": self.needed, "reason": self.reason(),
        })
    }
}

impl Mob {
    fn judge(&self, site: [f32; 3], dig: f32) -> Option<Verdict> {
        if (self.at[1] - site[1]).abs() >= SAME_LEVEL && !self.seen {
            return None;
        }
        let closing = self
            .before
            .iter()
            .map(|(age, p)| (gap(*p, site) - gap(self.at, site)) / age)
            .reduce(f32::max);
        let speed = match closing {
            None => CHASE_SPEED,
            Some(s) if s >= APPROACH => s.clamp(CHASE_SPEED, FAST_SPEED),
            Some(_) => IDLE_SPEED,
        };
        Some(Verdict {
            id: self.id,
            kind: self.kind.clone(),
            at: self.at,
            distance: gap(self.at, site),
            closing,
            needed: (MOB_REACH + dig * speed).min(MAX_CLEARANCE),
        })
    }
}

/// The mobs around the player when a site is chosen.
pub(super) struct Watch {
    mobs: Vec<Mob>,
}

impl Watch {
    /// The mob with the least spare room at `site`.
    fn tightest(&self, site: [f32; 3], dig: f32, range: f32) -> Option<Verdict> {
        self.mobs
            .iter()
            .filter(|m| gap(m.at, site) < range)
            .filter_map(|m| m.judge(site, dig))
            .min_by(|a, b| (a.distance - a.needed).total_cmp(&(b.distance - b.needed)))
    }

    fn blocker(&self, site: [f32; 3], dig: f32, margin: f32) -> Option<Verdict> {
        self.tightest(site, dig, MAX_CLEARANCE + margin)
            .filter(|v| v.distance < v.needed + margin)
    }

    /// Whether a dig at `cell` has time to finish. `deep` says if the column
    /// needs a third block and is only asked when a mob is near.
    pub(super) fn check(&self, cell: [i32; 3], deep: impl FnOnce() -> bool) -> Option<Verdict> {
        let site = center(cell);
        if !self.mobs.iter().any(|m| gap(m.at, site) < MAX_CLEARANCE) {
            return None;
        }
        let dig = DIG_SECONDS + if deep() { THIRD_BLOCK_SECONDS } else { 0. };
        self.blocker(site, dig, 0.)
    }

    fn threats(&self) -> Vec<([f32; 3], bool)> {
        self.mobs
            .iter()
            .map(|m| (m.at, is_ranged_hostile_kind(&m.kind)))
            .collect()
    }
}

struct Retreat {
    since: Duration,
    leg: Option<([f32; 3], Duration)>,
    search_since: Option<Duration>,
    moved: ([f32; 3], Duration),
    stuck_since: Option<Duration>,
    threat: [f32; 3],
    /// The only sites found were near mobs, so move on for a while anyway.
    forced: bool,
    ticked: Duration,
}

#[derive(Clone, Copy)]
enum Steer {
    /// Walk to this point without turning the camera.
    Shift([f32; 3]),
    Still,
}

#[derive(Default)]
pub(super) struct PocketGate {
    tracks: Vec<Track>,
    sampled: Option<Duration>,
    retreat: Option<Retreat>,
    /// When the pocket last owned the tick in steps 1 to 5, and its input.
    owned: Option<(Duration, Steer)>,
    refused_log: Option<Duration>,
}

impl PocketGate {
    /// Drop the episode and keep the mob history.
    pub(super) fn reset(&mut self) {
        self.retreat = None;
        self.owned = None;
    }

    fn sample(&mut self, stream: &WorldStream, feet: [f32; 3], now: Duration) {
        if self.sampled.is_some_and(|at| now.saturating_sub(at) < SAMPLE_EVERY) {
            return;
        }
        self.sampled = Some(now);
        for a in hostiles(stream).filter(|a| distance(a.position, feet) < TRACK_RANGE) {
            let i = match self.tracks.iter().position(|t| t.id == a.runtime_id) {
                Some(i) => i,
                None => {
                    self.tracks.push(Track { id: a.runtime_id, samples: VecDeque::new() });
                    self.tracks.len() - 1
                }
            };
            self.tracks[i].samples.push_back((now, a.position));
        }
        for t in &mut self.tracks {
            while t.samples.front().is_some_and(|(at, _)| now.saturating_sub(*at) > TRACK_SPAN) {
                t.samples.pop_front();
            }
        }
        self.tracks.retain(|t| !t.samples.is_empty());
    }
}

fn walk(input: &mut Input, feet: [f32; 3], rotation: [f32; 2], goal: [f32; 3], speed: f32) {
    let yaw = (feet[0] - goal[0]).atan2(goal[2] - feet[2]).to_degrees();
    let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
    input.movement = [sin * speed, cos * speed];
    input.buttons = semantic_input::MovementButtons {
        right: input.movement[0] > 0.1,
        left: input.movement[0] < -0.1,
        forward: input.movement[1] > 0.1,
        backward: input.movement[1] < -0.1,
    };
}

fn halt(input: &mut Input) {
    input.movement = [0.; 2];
    input.buttons = Default::default();
    input.jump = Default::default();
    input.sprint = Default::default();
    input.sneak = Default::default();
}

impl Gear {
    fn pocket_gate_log(&mut self, kind: &'static str, mut event: Value) {
        event["kind"] = json!(kind);
        tracing::info!(%event, "Pocket mob gate");
        eprintln!("Pocket mob gate {event}");
        self.events.push(event);
    }

    /// True while the pocket digs or seals on the current tick.
    pub(in crate::play::gear) fn pocket_owns_controls(&self, now: Duration) -> bool {
        self.enabled
            && matches!(self.dig_pocket_step, 1..=5)
            && self
                .survival
                .pocket_gate
                .owned
                .is_some_and(|(at, _)| now.saturating_sub(at) <= FRESH)
    }

    pub(super) fn pocket_watch(&mut self, stream: &WorldStream, blocks: &Blocks, feet: [f32; 3], now: Duration) -> Watch {
        self.survival.pocket_gate.sample(stream, feet, now);
        let w = world(stream, blocks);
        let tracks = &self.survival.pocket_gate.tracks;
        let mobs = hostiles(stream)
            .filter(|a| distance(a.position, feet) < TRACK_RANGE)
            .map(|a| {
                let mut before = Vec::new();
                if let Some(t) = tracks.iter().find(|t| t.id == a.runtime_id) {
                    // A long and a short window, so a mob that just turned counts.
                    for span in [1500u64, 800] {
                        let want = Duration::from_millis(span);
                        let pick = t.samples.iter().min_by_key(|(at, _)| now.saturating_sub(*at).abs_diff(want));
                        if let Some((at, p)) = pick {
                            let age = now.saturating_sub(*at);
                            if age >= MIN_SPAN {
                                before.push((age.as_secs_f32(), *p));
                            }
                        }
                    }
                }
                Mob {
                    id: a.runtime_id,
                    kind: kind_of(a).to_owned(),
                    at: a.position,
                    before,
                    seen: (a.position[1] - feet[1]).abs() >= SAME_LEVEL - 4.
                        && crate::play::observer::exposed(&w, feet, a),
                }
            })
            .collect();
        Watch { mobs }
    }

    /// Record the nearest mob when a dig starts.
    pub(super) fn pocket_gate_passed(&mut self, watch: &Watch, cell: [i32; 3], deep: bool, feet: [f32; 3]) {
        let dig = DIG_SECONDS + if deep { THIRD_BLOCK_SECONDS } else { 0. };
        let mut event = json!({ "cell": cell, "position": feet, "dig_seconds": dig });
        if let Some(v) = watch.tightest(center(cell), dig, 24.) {
            let mut mob = v.fields();
            mob["reason"] = json!("enough_time");
            event["mob"] = mob;
        }
        self.pocket_gate_log("dig_pocket_mob_gate_passed", event);
    }

    fn pocket_retreat_start(&mut self, v: &Verdict, stage: &'static str, cell: [i32; 3], feet: [f32; 3], now: Duration) {
        if self.survival.pocket_gate.refused_log.is_none_or(|at| now.saturating_sub(at) >= LOG_EVERY) {
            self.survival.pocket_gate.refused_log = Some(now);
            let mut event = v.fields();
            event["stage"] = json!(stage);
            event["cell"] = json!(cell);
            event["position"] = json!(feet);
            self.pocket_gate_log("dig_pocket_mob_refused", event);
        }
        self.clear_pathfind_flags();
        self.dig_pocket_goal = None;
        self.pocket_origin.get_or_insert(feet);
        if self.pocket_started_at == Duration::ZERO {
            self.pocket_started_at = now;
        }
        self.survival.pocket_gate.retreat = Some(Retreat {
            since: now,
            leg: None,
            search_since: None,
            moved: (feet, now),
            stuck_since: None,
            threat: v.at,
            forced: stage == "site_search",
            ticked: now,
        });
    }

    /// Refuse the dig here and move off. Returns true while that owns the tick.
    pub(super) fn pocket_retreat(
        &mut self,
        watch: &Watch,
        refused: Option<(Verdict, &'static str, [i32; 3])>,
        stream: &WorldStream,
        blocks: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let mut refused_now = None;
        if let Some((v, stage, cell)) = refused {
            if self.survival.pocket_gate.retreat.is_none() {
                self.pocket_retreat_start(&v, stage, cell, feet, now);
            }
            refused_now = Some(v);
        }
        let Some(mut r) = self.survival.pocket_gate.retreat.take() else {
            return false;
        };
        if now.saturating_sub(r.ticked) > Duration::from_secs(2) {
            // Another owner had the player in between.
            r.leg = None;
            r.search_since = None;
            r.moved = (feet, now);
            r.stuck_since = None;
        }
        r.ticked = now;
        let lasted = now.saturating_sub(r.since);
        let margin = if lasted < RETREAT_PATIENCE { RETREAT_MARGIN } else { 0. };
        let forced = r.forced && lasted < RETREAT_LEG;
        let found = watch
            .blocker(feet, DIG_SECONDS, margin)
            .or(refused_now)
            .or_else(|| forced.then(|| watch.tightest(feet, DIG_SECONDS, TRACK_RANGE)).flatten());
        let Some(v) = found else {
            self.pocket_gate_log("dig_pocket_mob_retreat_done", json!({
                "position": feet, "seconds": lasted.as_secs_f32(),
            }));
            self.dig_pocket_goal = None;
            self.clear_pathfind_flags();
            return false;
        };
        r.threat = v.at;
        if distance(r.moved.0, feet) > 1. {
            r.moved = (feet, now);
        }
        let stalled = now.saturating_sub(r.moved.1) >= RETREAT_LEG;
        if stalled {
            r.leg = None;
            r.search_since = None;
            r.moved = (feet, now);
            self.clear_pathfind_flags();
        }
        // Holding a goal keeps the drive on while the observer sees the mob.
        self.dig_pocket_goal = Some(r.leg.map_or(feet, |(g, _)| g));
        let mut moving = false;
        let drove = |gear: &mut Gear, player: &mut PlayerState| {
            matches!(gear.tick_pathfind_drive(stream, blocks, player, feet, now, RETREATING), SkillOutcome::Active)
                && (gear.goal.is_some() || gear.mine.is_some())
        };
        if r.search_since.is_some_and(|at| now.saturating_sub(at) < RETREAT_LEG) {
            self.pathfind.start_flee(now);
            moving = drove(self, player);
        }
        if !moving {
            r.search_since = None;
            let kept = r.leg.filter(|(g, at)| {
                now.saturating_sub(*at) < RETREAT_LEG && distance(*g, feet) > 2. && distance(*g, v.at) >= 4.
            });
            r.leg = kept.or_else(|| {
                let w = world(stream, blocks);
                probe_safe_flee_goal(feet, v.at, &watch.threats(), None, |x, z, y| {
                    crate::play::observer::navigation::standing(&w, x, z, y).map(|p| p[1])
                })
                .map(|(g, _)| (g, now))
            });
            if let Some((g, _)) = r.leg {
                self.dig_pocket_goal = Some(g);
                self.pathfind.start_flee_to(g, 1.5, now);
                moving = drove(self, player);
            }
            if !moving {
                r.leg = None;
                self.pathfind.start_flee(now);
                moving = drove(self, player);
                if moving {
                    r.search_since = Some(now);
                }
            }
        }
        if !moving && let Some(step) = backstep(stream, blocks, feet, v.at) {
            self.pathfind_close = true;
            self.goal = Some(step);
            moving = true;
        }
        if moving {
            r.stuck_since = None;
        } else {
            let since = *r.stuck_since.get_or_insert(now);
            if now.saturating_sub(since) >= CORNERED_AFTER {
                // No way off. The dig stays refused and the observer is free
                // to defend the player.
                self.dig_pocket_goal = None;
                if self.survival.pocket_gate.refused_log.is_none_or(|at| now.saturating_sub(at) >= LOG_EVERY) {
                    self.survival.pocket_gate.refused_log = Some(now);
                    let mut event = v.fields();
                    event["position"] = json!(feet);
                    self.pocket_gate_log("dig_pocket_mob_cornered", event);
                }
            }
        }
        self.set_get_safe_step("walk_to_ground", feet);
        self.pursue(Objective::Escape, RETREATING);
        self.survival.pocket_gate.retreat = Some(r);
        true
    }

    /// The retreat target for a search that found only sites near mobs.
    pub(super) fn pocket_search_refused(watch: &Watch, cell: [i32; 3], feet: [f32; 3]) -> Option<Verdict> {
        watch
            .blocker(center(cell), DIG_SECONDS + THIRD_BLOCK_SECONDS, 0.)
            .or_else(|| watch.tightest(feet, DIG_SECONDS, TRACK_RANGE))
    }

    /// Refuses to treat the cavity over `floor` as sealed while a hostile mob
    /// is inside it, and hands the player to the same 10 s flee that a
    /// mob_in_shaft preemption gets. Returns true when it did.
    pub(super) fn pocket_seal_refused(
        &mut self,
        stage: &'static str,
        floor: [i32; 3],
        stream: &WorldStream,
        blocks: &Blocks,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let roof = [floor[0], floor[1] + 2, floor[2]];
        let closed = terrain::identifier(stream, blocks, roof).is_some_and(pocket_solid_id);
        // A mob walking on a closed roof stands at roof + 1. With the roof
        // still open, a mob dropping through that cell counts too.
        let top = roof[1] as f32 + if closed { 0. } else { 0.8 };
        let holds = |p: [f32; 3]| {
            let inside = |i: usize| {
                let lo = floor[i] as f32;
                p[i] > lo - 0.05 && p[i] < lo + 1.05
            };
            inside(0) && inside(2) && p[1] >= floor[1] as f32 - 0.5 && p[1] < top
        };
        let mut found: Vec<_> = hostiles(stream).filter(|a| holds(a.position)).collect();
        found.sort_by(|a, b| gap(a.position, feet).total_cmp(&gap(b.position, feet)));
        let Some(mob) = found.first() else {
            return false;
        };
        let place = if mob.position[1] >= roof[1] as f32 - 0.1 { "roof_cell" } else { "shaft" };
        let event = json!({
            "reason": place, "stage": stage, "actor": kind_of(mob),
            "runtime_id": mob.runtime_id, "mob_position": mob.position,
            "mobs_inside": found.len(), "step": self.dig_pocket_step,
            "cell": floor, "roof": roof, "roof_closed": closed, "position": feet,
        });
        self.pocket_gate_log("dig_pocket_mob_inside", event);
        self.hide_seal_since = None;
        self.holding_now = false;
        self.preempt_night_pocket("mob_inside_at_seal", feet, now);
        self.pocket_preempt_flee_until = Some(now + Duration::from_secs(10));
        true
    }

    /// Mark this tick as the pocket's after the dig or seal code ran.
    pub(super) fn pocket_controls_taken(&mut self, now: Duration) {
        if !matches!(self.dig_pocket_step, 1..=5) {
            self.survival.pocket_gate.owned = None;
            return;
        }
        let steer = match self.goal {
            Some(g) if self.pathfind_close && self.mine.is_none() && self.use_block.is_none() => Steer::Shift(g),
            _ => Steer::Still,
        };
        self.survival.pocket_gate.owned = Some((now, steer));
    }

    /// Applies the pocket's own movement after the drive ran.
    pub(super) fn pocket_gate_input(
        &mut self,
        stream: &WorldStream,
        feet: [f32; 3],
        rotation: [f32; 2],
        grounded: bool,
        now: Duration,
        yield_input: bool,
        input: &mut Input,
    ) {
        let gate = &mut self.survival.pocket_gate;
        if self.dark {
            gate.sample(stream, feet, now);
        }
        if yield_input || !self.pocket_owns_controls(now) {
            return;
        }
        let Some((_, steer)) = self.survival.pocket_gate.owned else {
            return;
        };
        let working = self.mine.is_some() || self.use_block.is_some();
        match steer {
            Steer::Shift(goal) => {
                if working {
                    return;
                }
                halt(input);
                input.look = [0.; 2];
                let d = distance(goal, feet);
                let rise = goal[1] - feet[1];
                if d > 0.06 {
                    // Full speed would carry the player past a point this near.
                    let speed = if d > 0.8 || rise < -0.5 { 1. } else { (d * 2.5).clamp(0.4, 1.) };
                    walk(input, feet, rotation, goal, speed);
                }
                if rise > 0.55 {
                    input.jump.held = true;
                    input.jump.pressed = grounded;
                }
            }
            Steer::Still => {
                // The drive leaves the controls alone when it has nothing to do.
                if !working {
                    halt(input);
                    input.look = [0.; 2];
                    input.attack = Default::default();
                } else {
                    input.jump = Default::default();
                    input.sprint = Default::default();
                }
            }
        }
    }
}
