//! Shortest verified exit from a cave respawn to daylight and the adopted house.
//!
//! A respawn straight back into the crater pocket puts the unarmed player
//! inside a mob swarm. This module owns the first minute of that life: it
//! takes a verified step on the very first tick, and keeps climbing toward
//! daylight while planning longer natural-only routes within a small frame
//! budget. Constructed blocks are never excavated.
use super::navigation::{self, standing_with_drop};
use crate::play::gear::terrain;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::PaletteWorld;
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    time::Duration,
};

const HOME: [f32; 3] = [-99.5, 63.0, 4.5];
const CAVE_Y: f32 = 58.0;
const SURFACE_Y: f32 = 62.0;
const CRATER_CENTER: [f32; 2] = [-105.0, -8.0];
const CRATER_RADIUS: f32 = 30.0;
const TIMEOUT: Duration = Duration::from_secs(60);
const PLAN_RADIUS: i32 = 18;
const MAX_NODES: usize = 600;
const NODES_PER_FRAME: usize = 48;
const MAX_DROP: f32 = 3.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Cell {
    x: i32,
    y: i32,
    z: i32,
}

impl Cell {
    const fn point(self) -> [f32; 3] {
        [self.x as f32 + 0.5, self.y as f32, self.z as f32 + 0.5]
    }
}

#[derive(Clone, Copy, Debug)]
struct Search {
    origin: Cell,
    heap: usize,
}

#[derive(Default)]
pub struct RespawnExit {
    armed: bool,
    last_feet: Option<[f32; 3]>,
    started_at: Option<Duration>,
    steps: VecDeque<[f32; 3]>,
    jumps: VecDeque<bool>,
    digs: VecDeque<Vec<[i32; 3]>>,
    search: Option<Search>,
    heap: BinaryHeap<Reverse<(u32, Cell)>>,
    best: HashMap<Cell, u32>,
    previous: HashMap<Cell, (Cell, bool, Vec<[i32; 3]>)>,
    stalled_since: Option<Duration>,
    /// When a checked step was last actually driven; a planning-only exit
    /// that cannot move must not hold the tick while hostiles close in.
    last_step_at: Option<Duration>,
    last_step: Option<[f32; 3]>,
    pending_natural_dig: Option<[i32; 3]>,
    reached: bool,
    was_jumping: bool,
}

impl RespawnExit {
    /// True while the respawn exit owns movement before any other step.
    pub fn active(&self) -> bool {
        self.armed && !self.reached
    }

    /// Hand the tick back to the chosen trip, survival and the brain's flee
    /// or hide choice. The crater pit kills faster than a natural dig or an
    /// incremental route plan can finish.
    fn stand_down(&mut self) {
        self.armed = false;
        self.clear_plan();
    }

    /// Whether a hop between the previous and current feet is a respawn into the cave.
    fn cave_respawn(&self, feet: [f32; 3]) -> bool {
        if feet[1] >= CAVE_Y {
            return false;
        }
        let near_crater = (feet[0] - CRATER_CENTER[0]).hypot(feet[2] - CRATER_CENTER[1])
            <= CRATER_RADIUS
            || (feet[0] - HOME[0]).hypot(feet[2] - HOME[2]) <= CRATER_RADIUS;
        if !near_crater {
            return false;
        }
        match self.last_feet {
            None => true,
            Some(previous) => {
                (previous[0] - feet[0]).hypot(previous[2] - feet[2]) > 12.
                    || (previous[1] - feet[1]).abs() > 12.
            }
        }
    }

    /// Arm on a cave respawn and clear any stale route.
    pub fn observe(&mut self, feet: [f32; 3], now: Duration, elapsed: Duration) {
        if self.cave_respawn(feet) {
            self.armed = true;
            self.started_at = Some(now);
            self.clear_plan();
            self.reached = false;
            self.stalled_since = Some(elapsed);
            self.last_step_at = None;
            self.last_step = None;
            self.pending_natural_dig = None;
        }
        self.last_feet = Some(feet);
        if self.armed
            && self.started_at.is_some_and(|at| now.saturating_sub(at) >= TIMEOUT)
        {
            self.armed = false;
            self.clear_plan();
        }
        if self.armed && feet[1] >= SURFACE_Y {
            self.armed = false;
            self.reached = true;
            self.clear_plan();
        }
    }

    fn clear_plan(&mut self) {
        self.steps.clear();
        self.jumps.clear();
        self.digs.clear();
        self.search = None;
        self.heap.clear();
        self.best.clear();
        self.previous.clear();
        self.pending_natural_dig = None;
    }

    /// Cheap verified step toward daylight, away from hostiles and toward home.
    /// Uses only the navigator's standing and passage checks; never digs.
    fn greedy_step(
        &self,
        world: &PaletteWorld<'_>,
        feet: [f32; 3],
        threats: &[[f32; 3]],
    ) -> Option<([f32; 3], bool)> {
        let base = feet.map(|v| v.floor() as i32);
        let mut best: Option<([f32; 3], bool, f32)> = None;
        for dx in -1..=1_i32 {
            for dz in -1..=1_i32 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                for dy in 1..=-3_i32 {
                    let x = base[0] as f32 + dx as f32 + 0.5;
                    let z = base[2] as f32 + dz as f32 + 0.5;
                    let y = feet[1] + dy as f32;
                    if (y - feet[1]) < -MAX_DROP {
                        continue;
                    }
                    let landing =
                        standing_with_drop(world, x, z, feet[1], MAX_DROP).unwrap_or([x, y, z]);
                    if (landing[1] - y).abs() > 0.12 {
                        continue;
                    }
                    let Some(jump) =
                        navigation::passage_with_drop(world, feet, landing, MAX_DROP)
                    else {
                        continue;
                    };
                    let threat_gap = threats
                        .iter()
                        .map(|p| (landing[0] - p[0]).hypot(landing[2] - p[2]))
                        .min_by(f32::total_cmp)
                        .unwrap_or(24.);
                    let current_gap = threats
                        .iter()
                        .map(|p| (feet[0] - p[0]).hypot(feet[2] - p[2]))
                        .min_by(f32::total_cmp)
                        .unwrap_or(24.);
                    let home_gap = (landing[0] - HOME[0]).hypot(landing[2] - HOME[2]);
                    let score = (landing[1] - feet[1]).max(0.) * 14.
                        + (threat_gap - current_gap).min(3.) * 5.
                        - (landing[1] - feet[1]).min(0.) * 8.
                        - home_gap * 0.15
                        - if jump { 0.5 } else { 0. }
                        - if self.last_step == Some(landing) { 20. } else { 0. };
                    if best.is_none_or(|(_, _, previous)| score > previous) {
                        best = Some((landing, jump, score));
                    }
                }
            }
        }
        best.map(|(point, jump, _)| (point, jump))
    }

    /// Excavate only natural cells blocking the one-step exit when no walkable
    /// step exists and no hostile is close enough to punish a slow cut.
    fn natural_dig(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[i32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for dy in 0..=1_i32 {
                let to = [
                    base[0] + dx,
                    base[1] + dy,
                    base[2] + dz,
                ];
                let bottom = (feet[1].floor() as i32).max(to[1]);
                let mut blockers = Vec::new();
                let mut safe = true;
                for x in base[0].min(to[0])..=base[0].max(to[0]) {
                    for z in base[2].min(to[2])..=base[2].max(to[2]) {
                        for y in [to[1] - 1, bottom, bottom + 1, to[1] + 2] {
                            let p = [x, y, z];
                            let Some(id) = terrain::identifier(stream, collisions, p) else {
                                safe = false;
                                break;
                            };
                            if terrain::is_constructed(id)
                                || terrain::constructed_near(stream, collisions, p, 2)
                                || terrain::threatens_structure(stream, collisions, p, &[])
                            {
                                safe = false;
                                break;
                            }
                            if terrain::natural_solid(id) {
                                blockers.push(p);
                            }
                        }
                        if !safe {
                            break;
                        }
                    }
                    if !safe {
                        break;
                    }
                }
                if safe && !blockers.is_empty() && blockers.len() <= 2 {
                    blockers.sort_unstable();
                    blockers.dedup();
                    if terrain::identifier(stream, collisions, blockers[0])
                        .is_some_and(terrain::natural_solid)
                    {
                        return Some(blockers[0]);
                    }
                }
            }
        }
        None
    }

    fn start_incremental(&mut self, feet: [f32; 3]) {
        let base = Cell {
            x: feet[0].floor() as i32,
            y: feet[1].floor() as i32,
            z: feet[2].floor() as i32,
        };
        self.clear_plan();
        self.heap = BinaryHeap::from([Reverse((0_u32, base))]);
        self.best.insert(base, 0);
        self.search = Some(Search { origin: base, heap: 0 });
    }

    fn advance_incremental(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &PaletteWorld<'_>,
    ) {
        let Some(mut search) = self.search else {
            return;
        };
        let home = Cell {
            x: HOME[0].floor() as i32,
            y: HOME[1].floor() as i32,
            z: HOME[2].floor() as i32,
        };
        let dirs = [(1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (1, -1), (-1, 1), (-1, -1)];
        let mut expanded = 0;
        let mut goal = None;
        let mut best_score = (i32::MIN, i32::MAX);
        while expanded < NODES_PER_FRAME {
            let Some(Reverse((cost, cur))) = self.heap.pop() else {
                self.search = None;
                break;
            };
            if self.best.get(&cur).is_some_and(|&c| c < cost) {
                continue;
            }
            expanded += 1;
            search.heap += 1;
            if search.heap >= MAX_NODES {
                self.search = None;
                break;
            }
            let hd = (cur.x - home.x).abs() + (cur.z - home.z).abs();
            let score = (cur.y.min(home.y + 2), -hd);
            if score > best_score {
                best_score = score;
                goal = Some(cur);
            }
            if cur.y >= home.y && hd <= 6 {
                goal = Some(cur);
                self.search = None;
                break;
            }
            let from = cur.point();
            for (dx, dz) in dirs {
                for dy in 1..=-3_i32 {
                    let next = Cell {
                        x: cur.x + dx,
                        y: cur.y + dy,
                        z: cur.z + dz,
                    };
                    if (next.x - search.origin.x).abs() > PLAN_RADIUS
                        || (next.z - search.origin.z).abs() > PLAN_RADIUS
                        || next.y < search.origin.y - 6
                        || next.y > search.origin.y + 20
                    {
                        continue;
                    }
                    let to = next.point();
                    let landing = standing_with_drop(world, to[0], to[2], from[1], MAX_DROP);
                    let Some(jump) = landing
                        .filter(|l| (l[1] - to[1]).abs() <= 0.12)
                        .and_then(|_| navigation::passage_with_drop(world, from, to, MAX_DROP))
                    else {
                        continue;
                    };
                    let next_cost = cost + 10 + u32::from(jump) * 8;
                    if next_cost < *self.best.get(&next).unwrap_or(&u32::MAX) {
                        self.best.insert(next, next_cost);
                        self.previous.insert(next, (cur, jump, Vec::new()));
                        self.heap.push(Reverse((next_cost, next)));
                    }
                }
            }
        }
        let Some(mut cur) = goal else {
            return;
        };
        if cur == search.origin {
            return;
        }
        let mut rev_steps = Vec::new();
        let mut rev_jumps = Vec::new();
        let mut rev_digs = Vec::new();
        while cur != search.origin {
            let Some((parent, jump, dig)) = self.previous.get(&cur) else {
                return;
            };
            rev_steps.push(cur.point());
            rev_jumps.push(*jump);
            rev_digs.push(dig.clone());
            cur = *parent;
        }
        rev_steps.reverse();
        rev_jumps.reverse();
        rev_digs.reverse();
        self.steps = rev_steps.into();
        self.jumps = rev_jumps.into();
        self.digs = rev_digs.into();
        self.search = None;
    }

    /// Natural block that must be mined before the next checked step.
    pub fn pending_dig(&self) -> Option<[i32; 3]> {
        if !self.active() {
            return None;
        }
        self.pending_natural_dig
    }

    /// Own the tick with a verified step toward daylight before any other step.
    /// Returns the status line when the exit drove movement.
    pub fn drive(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &PaletteWorld<'_>,
        feet: [f32; 3],
        elapsed: Duration,
        input: &mut super::super::input::Input,
        rotation: [f32; 2],
        eye: [f32; 3],
        delta: Duration,
        jumping: &mut bool,
        jump_until: &mut Duration,
        jump_again: &mut Duration,
    ) -> Option<String> {
        if !self.active() {
            return None;
        }
        let threats: Vec<[f32; 3]> = stream
            .authority()
            .remote_actors()
            .filter(|a| super::hostile(a) && a.position.iter().all(|v| v.is_finite()))
            .filter(|a| (a.position[1] - feet[1]).abs() <= 6.)
            .map(|a| a.position)
            .collect();
        let nearest = threats
            .iter()
            .map(|p| (feet[0] - p[0]).hypot(feet[2] - p[2]))
            .min_by(f32::total_cmp)
            .unwrap_or(24.);
        let no_progress = self
            .last_step_at
            .is_some_and(|at| elapsed.saturating_sub(at) > Duration::from_secs(3))
            || self
                .started_at
                .is_some_and(|at| elapsed.saturating_sub(at) > Duration::from_secs(4)
                    && self.last_step_at.is_none());
        if nearest < 12. || no_progress {
            self.stand_down();
            return None;
        }
        if nearest < 6. {
            self.search = None;
            self.digs.clear();
        }
        if let Some(cell) = self.pending_natural_dig {
            if terrain::identifier(stream, collisions, cell).is_some_and(terrain::natural_solid) {
                self.digs.clear();
                return Some("Respawn exit: clearing natural terrain | O manual".into());
            }
            self.pending_natural_dig = None;
        }
        if self.stalled_since.is_some_and(|at| elapsed.saturating_sub(at) > Duration::from_millis(1200)) {
            self.stalled_since = Some(elapsed);
            self.start_incremental(feet);
        }
        self.advance_incremental(stream, collisions, world);
        let mut step = None;
        let mut jump = false;
        if let Some(next) = self.steps.front().copied() {
            if self.digs.front().is_some_and(|cells| !cells.is_empty()) {
                return Some("Respawn exit: clearing natural terrain | O manual".into());
            }
            step = Some(next);
            jump = self.jumps.front().copied().unwrap_or(false);
            self.digs.pop_front();
            self.steps.pop_front();
            self.jumps.pop_front();
            self.stalled_since = Some(elapsed);
        }
        let (mut point, mut need_jump) = match step {
            Some(point) => (point, jump),
            None => match self.greedy_step(world, feet, &threats) {
                Some(found) => found,
                None => {
                    if nearest >= 6.
                        && let Some(cell) = self.natural_dig(stream, collisions, feet)
                    {
                        self.pending_natural_dig = Some(cell);
                        return Some("Respawn exit: clearing natural terrain | O manual".into());
                    }
                    self.stalled_since = Some(elapsed);
                    return Some("Respawn exit: planning route to daylight | O manual".into());
                }
            },
        };
        if (point[0] - feet[0]).hypot(point[2] - feet[2]) <= super::ARRIVAL_DISTANCE + 0.35
            && (point[1] - feet[1]).abs() <= 0.6
        {
            if let Some((next, next_jump)) = self.greedy_step(world, point, &threats) {
                point = next;
                need_jump = next_jump;
            }
        }
        self.last_step = Some(point);
        self.last_step_at = Some(elapsed);
        self.stalled_since = Some(elapsed);
        let aim = [point[0], eye[1], point[2]];
        super::steer(input, rotation, eye, aim, delta);
        let yaw = (-(point[0] - feet[0])).atan2(point[2] - feet[2]).to_degrees();
        let (sin, cos) = (yaw - rotation[1] - input.look[0])
            .to_radians()
            .sin_cos();
        input.movement = [sin, cos];
        input.buttons = semantic_input::MovementButtons {
            right: sin > 0.1,
            left: sin < -0.1,
            forward: cos > 0.1,
            backward: cos < -0.1,
        };
        input.sprint.held = true;
        if need_jump && elapsed >= *jump_again {
            *jump_until = elapsed + Duration::from_millis(650);
            *jump_again = elapsed + Duration::from_millis(900);
        }
        *jumping = elapsed < *jump_until;
        input.jump = semantic_input::ActionPhase {
            pressed: *jumping && !self.was_jumping,
            held: *jumping,
            released: !*jumping && self.was_jumping,
        };
        self.was_jumping = *jumping;
        Some("Respawn exit: sprinting out of the cave to daylight | O manual".into())
    }
}
