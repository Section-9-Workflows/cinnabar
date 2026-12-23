//! Shortest verified exit from a cave respawn to daylight and the adopted house.
//!
//! A respawn straight back into the crater pocket puts the unarmed player
//! inside a mob swarm. This module owns the first minute of that life: it
//! plans once with the same standing and passage rules as the navigator,
//! walks or digs only natural cells toward daylight, and sprints each checked
//! step before any work or local relocation can take the tick.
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
const PLAN_RADIUS: i32 = 22;
const MAX_NODES: usize = 3500;
const MAX_DROP: f32 = 3.0;
const REPLAN_EVERY: Duration = Duration::from_secs(2);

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
struct Node {
    cell: Cell,
    cost: u32,
    jump: bool,
    dig: u32,
}

#[derive(Default)]
pub struct RespawnExit {
    armed: bool,
    last_feet: Option<[f32; 3]>,
    started_at: Option<Duration>,
    steps: VecDeque<[f32; 3]>,
    jumps: VecDeque<bool>,
    digs: VecDeque<Vec<[i32; 3]>>,
    next_plan: Duration,
    reached: bool,
    was_jumping: bool,
}

impl RespawnExit {
    /// True while the respawn exit owns movement before any other step.
    pub fn active(&self) -> bool {
        self.armed && !self.reached
    }

    /// True on the frame the player first reaches daylight.
    pub fn just_reached(&mut self) -> bool {
        let reached = self.reached;
        self.reached = false;
        reached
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
            // A fresh observer after a death has no previous feet; its first
            // living position is the respawn landing.
            None => true,
            Some(previous) => {
                (previous[0] - feet[0]).hypot(previous[2] - feet[2]) > 12.
                    || (previous[1] - feet[1]).abs() > 12.
            }
        }
    }

    /// Arm on a cave respawn and clear any stale route.
    pub fn observe(
        &mut self,
        feet: [f32; 3],
        now: Duration,
        elapsed: Duration,
    ) {
        if self.cave_respawn(feet) {
            self.armed = true;
            self.started_at = Some(now);
            self.steps.clear();
            self.jumps.clear();
            self.digs.clear();
            self.next_plan = elapsed;
            self.reached = false;
        }
        self.last_feet = Some(feet);
        if self.armed
            && self
                .started_at
                .is_some_and(|at| now.saturating_sub(at) >= TIMEOUT)
        {
            self.armed = false;
            self.steps.clear();
            self.jumps.clear();
            self.digs.clear();
        }
        if self.armed && feet[1] >= SURFACE_Y {
            self.armed = false;
            self.reached = true;
            self.steps.clear();
            self.jumps.clear();
            self.digs.clear();
        }
    }

    fn dig_cells(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &PaletteWorld<'_>,
        from: Cell,
        to: Cell,
    ) -> Option<Vec<[i32; 3]>> {
        let a = from.point();
        let b = to.point();
        let rise = to.y - from.y;
        if !(0..=1).contains(&rise) {
            return None;
        }
        let bottom = from.y.max(to.y);
        let mut blocked = Vec::new();
        for x in from.x.min(to.x)..=from.x.max(to.x) {
            for z in from.z.min(to.z)..=from.z.max(to.z) {
                for y in [to.y - 1, bottom, bottom + 1, to.y + 2] {
                    let p = [x, y, z];
                    let id = terrain::identifier(stream, collisions, p);
                    if id.is_none() {
                        return None;
                    }
                    if terrain::is_constructed(id.unwrap())
                        || terrain::constructed_near(stream, collisions, p, 2)
                        || terrain::threatens_structure(stream, collisions, p, &[])
                    {
                        return None;
                    }
                    if terrain::natural_solid(id.unwrap()) {
                        blocked.push(p);
                    }
                }
            }
        }
        // The body at the start and goal must be clear of constructed blocks.
        for point in [a, b] {
            let base = point.map(|v| v.floor() as i32);
            if terrain::constructed_near(stream, collisions, base, 1) {
                return None;
            }
        }
        if blocked.is_empty() || blocked.len() > 3 {
            return None;
        }
        blocked.sort_unstable();
        blocked.dedup();
        Some(blocked)
    }

    /// Plan the shortest route to daylight at the house, using exact standing
    /// and passage checks and natural-only digs when walking alone cannot climb.
    fn plan(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &PaletteWorld<'_>,
        feet: [f32; 3],
        elapsed: Duration,
    ) {
        self.steps.clear();
        self.jumps.clear();
        self.digs.clear();
        self.next_plan = elapsed + REPLAN_EVERY;
        let origin = standing_with_drop(world, feet[0], feet[2], feet[1], MAX_DROP)
            .unwrap_or(feet);
        let base = Cell {
            x: origin[0].floor() as i32,
            y: origin[1].floor() as i32,
            z: origin[2].floor() as i32,
        };
        let home = Cell {
            x: HOME[0].floor() as i32,
            y: HOME[1].floor() as i32,
            z: HOME[2].floor() as i32,
        };
        let mut heap = BinaryHeap::from([Reverse((0_u32, base))]);
        let mut best: HashMap<Cell, u32> = HashMap::from([(base, 0)]);
        let mut previous: HashMap<Cell, (Cell, bool, Vec<[i32; 3]>)> = HashMap::new();
        let mut best_goal: Option<(Cell, u32)> = None;
        let mut best_score = (i32::MIN, i32::MAX);
        let mut expanded = 0;
        let dirs = [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ];
        while let Some(Reverse((cost, cur))) = heap.pop() {
            if best.get(&cur).is_some_and(|&c| c < cost) {
                continue;
            }
            expanded += 1;
            if expanded >= MAX_NODES {
                break;
            }
            let hd = (cur.x - home.x).abs() + (cur.z - home.z).abs();
            let score = (cur.y.min(home.y + 2), -hd);
            if score > best_score {
                best_score = score;
                best_goal = Some((cur, cost));
            }
            if cur.y >= home.y as i32 && hd <= 6 {
                best_goal = Some((cur, cost));
                break;
            }
            for (dx, dz) in dirs {
                for dy in 1..=-3_i32 {
                    let next = Cell {
                        x: cur.x + dx,
                        y: cur.y + dy,
                        z: cur.z + dz,
                    };
                    if (next.x - base.x).abs() > PLAN_RADIUS
                        || (next.z - base.z).abs() > PLAN_RADIUS
                        || next.y < base.y - 6
                        || next.y > base.y + 20
                    {
                        continue;
                    }
                    let from = cur.point();
                    let to = next.point();
                    let walk = standing_with_drop(world, to[0], to[2], from[1], MAX_DROP)
                        .is_some_and(|landing| {
                            (landing[1] - to[1]).abs() <= 0.12
                                && navigation::passage_with_drop(world, from, to, MAX_DROP)
                                    .is_some()
                        });
                    let (jump, dig) = if walk {
                        (navigation::passage_with_drop(world, from, to, MAX_DROP) == Some(true), Vec::new())
                    } else {
                        let Some(cells) = Self::dig_cells(stream, collisions, world, cur, next)
                        else {
                            continue;
                        };
                        (true, cells)
                    };
                    let step_cost = 10 + if jump { 8 } else { 0 } + dig.len() as u32 * 45;
                    let next_cost = cost + step_cost;
                    if next_cost < *best.get(&next).unwrap_or(&u32::MAX) {
                        best.insert(next, next_cost);
                        previous.insert(next, (cur, jump, dig));
                        heap.push(Reverse((next_cost, next)));
                    }
                }
            }
        }
        let Some((mut cur, _)) = best_goal else {
            return;
        };
        let mut rev_steps = Vec::new();
        let mut rev_jumps = Vec::new();
        let mut rev_digs: Vec<Vec<[i32; 3]>> = Vec::new();
        while cur != base {
            let Some((parent, jump, dig)) = previous.get(&cur) else {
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
    }

    /// Natural block that must be mined before the next checked step.
    pub fn pending_dig(&self) -> Option<[i32; 3]> {
        if !self.active() {
            return None;
        }
        self.digs.front().and_then(|cells| cells.first().copied())
    }

    /// Own the tick with the next checked step toward daylight, if any.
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
        if self.steps.is_empty() || elapsed >= self.next_plan {
            self.plan(stream, collisions, world, feet, elapsed);
        }
        let Some(next) = self.steps.front().copied() else {
            return Some("Respawn exit: planning route to daylight | O manual".into());
        };
        if let Some(breaks) = self.digs.front_mut() {
            breaks.retain(|p| {
                terrain::identifier(stream, collisions, *p)
                    .is_some_and(terrain::natural_solid)
            });
        }
        if self.digs.front().is_some_and(|breaks| !breaks.is_empty()) {
            return Some("Respawn exit: clearing natural terrain | O manual".into());
        }
        self.digs.pop_front();
        let jump = self.jumps.front().copied().unwrap_or(false);
        let aim = [next[0], eye[1], next[2]];
        super::steer(input, rotation, eye, aim, delta);
        let yaw = (-(next[0] - feet[0])).atan2(next[2] - feet[2]).to_degrees();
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
        if jump && elapsed >= *jump_again {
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
        let horizontal = (next[0] - feet[0]).hypot(next[2] - feet[2]);
        if horizontal <= super::ARRIVAL_DISTANCE + 0.35 && (next[1] - feet[1]).abs() <= 0.6 {
            self.steps.pop_front();
            self.jumps.pop_front();
            self.digs.pop_front();
        }
        Some("Respawn exit: sprinting out of the cave to daylight | O manual".into())
    }
}
