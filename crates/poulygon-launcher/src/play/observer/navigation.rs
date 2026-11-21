//! Incremental routes through the live collision world, shared by following and exploration.
use sim::{Aabb, BlockPhysicsFlags, CollisionWorld, Vec3};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    time::{Duration, Instant},
};

type Cell = [i32; 3];
const RADIUS: i32 = 16;
const MAX_NODES: usize = 2048;
const MEMORY_CELLS: usize = 8192;

fn cell(p: [f32; 3]) -> Cell {
    [
        p[0].floor() as i32,
        (p[1] * 16.).round() as i32,
        p[2].floor() as i32,
    ]
}
fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}
fn body(p: [f32; 3], height: f64) -> Aabb {
    let mut bounds =
        Aabb::player_with_height_at(Vec3::new(p[0].into(), p[1].into(), p[2].into()), height);
    bounds.min.y += 0.02;
    bounds
}

// Rounded feet lose the resolved contact faces retained by physics. Ignore sub-millimetre contact.
fn obstructs(bounds: Aabb, shape: Aabb) -> bool {
    bounds
        .overlap_minimal_translation(shape)
        .is_some_and(|translation| translation.length_squared() > 0.0001_f64.powi(2))
}

/// Finds a supported standing position without treating missing terrain as empty space.
fn standing(world: &impl CollisionWorld, x: f32, z: f32, from_y: f32) -> Option<[f32; 3]> {
    let column = Aabb::new(
        Vec3::new(
            f64::from(x) - 0.29,
            f64::from(from_y) - 1.05,
            f64::from(z) - 0.29,
        ),
        Vec3::new(
            f64::from(x) + 0.29,
            f64::from(from_y) + 1.05,
            f64::from(z) + 0.29,
        ),
    );
    let mut surfaces = world.collision_boxes(column).ok()?.value;
    surfaces.sort_unstable_by(|a, b| b.max.y.total_cmp(&a.max.y));
    for shape in surfaces {
        if shape.max.y > f64::from(from_y) + 1.01
            || shape.max.y < f64::from(from_y) - 1.01
            || f64::from(x) < shape.min.x
            || f64::from(x) > shape.max.x
            || f64::from(z) < shape.min.z
            || f64::from(z) > shape.max.z
        {
            continue;
        }
        let p = [x, shape.max.y as f32, z];
        world
            .ensure_movement_origin(Vec3::new(x.into(), shape.max.y + 0.05, z.into()))
            .ok()?;
        let bounds = body(p, 1.8);
        if world
            .collision_boxes(bounds)
            .ok()?
            .value
            .iter()
            .any(|s| obstructs(bounds, *s))
        {
            continue;
        }
        let mut unsafe_material = false;
        for bx in ((x - 0.29).floor() as i32)..=((x + 0.29).floor() as i32) {
            for bz in ((z - 0.29).floor() as i32)..=((z + 0.29).floor() as i32) {
                for by in ((p[1] - 0.05).floor() as i32)..=((p[1] + 1.79).floor() as i32) {
                    let sample = world.block_physics([bx, by, bz]).ok()?;
                    unsafe_material |= sample.layers.iter().any(|f| {
                        f.fluid_height_blocks > 0.
                            || f.flags.contains(BlockPhysicsFlags::LAVA)
                            || f.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
                            || f.flags.contains(BlockPhysicsFlags::COBWEB)
                    });
                }
            }
        }
        if !unsafe_material {
            return Some(p);
        }
    }
    None
}

/// Checks the swept body and jump headroom as well as the landing surface.
pub fn passage(world: &impl CollisionWorld, from: [f32; 3], to: [f32; 3]) -> Option<bool> {
    let landing = standing(world, to[0], to[2], from[1])?;
    if (landing[1] - to[1]).abs() > 0.12 {
        return None;
    }
    let rise = to[1] - from[1];
    let jump = rise > 0.55;
    let bottom = from[1].max(to[1]);
    let sweep = Aabb::new(
        Vec3::new(
            f64::from(from[0].min(to[0])) - 0.3,
            f64::from(bottom) + 0.02,
            f64::from(from[2].min(to[2])) - 0.3,
        ),
        Vec3::new(
            f64::from(from[0].max(to[0])) + 0.3,
            f64::from(bottom) + 1.8,
            f64::from(from[2].max(to[2])) + 0.3,
        ),
    );
    if world
        .collision_boxes(sweep)
        .ok()?
        .value
        .iter()
        .any(|s| obstructs(sweep, *s))
    {
        return None;
    }
    if jump {
        let head = Aabb::new(
            Vec3::new(
                f64::from(from[0]) - 0.3,
                f64::from(from[1]) + 1.8,
                f64::from(from[2]) - 0.3,
            ),
            Vec3::new(
                f64::from(from[0]) + 0.3,
                f64::from(from[1]) + 3.05,
                f64::from(from[2]) + 0.3,
            ),
        );
        if world
            .collision_boxes(head)
            .ok()?
            .value
            .iter()
            .any(|s| obstructs(head, *s))
        {
            return None;
        }
    }
    Some(jump)
}

struct Node {
    point: [f32; 3],
    parent: usize,
    cost: u32,
}
struct Search {
    nodes: Vec<Node>,
    seen: HashMap<Cell, usize>,
    open: BinaryHeap<Reverse<(u32, usize)>>,
    goal: Option<[f32; 3]>,
    heading: f32,
    best: usize,
    best_score: f32,
    expanded: usize,
}
impl Search {
    fn new(start: [f32; 3], goal: Option<[f32; 3]>, heading: f32) -> Self {
        Self {
            nodes: vec![Node {
                point: start,
                parent: 0,
                cost: 0,
            }],
            seen: HashMap::from([(cell(start), 0)]),
            open: BinaryHeap::from([Reverse((0, 0))]),
            goal,
            heading,
            best: 0,
            best_score: f32::NEG_INFINITY,
            expanded: 0,
        }
    }
    fn route(&self) -> VecDeque<[f32; 3]> {
        let mut route = VecDeque::new();
        let mut index = self.best;
        while index != 0 {
            route.push_front(self.nodes[index].point);
            index = self.nodes[index].parent;
        }
        route
    }
}

#[derive(Default)]
pub struct Navigator {
    pub route: VecDeque<[f32; 3]>,
    search: Option<Search>,
    visits: HashMap<Cell, (u32, Duration)>,
    blocked: HashMap<Cell, Duration>,
    last_cell: Option<Cell>,
    retry_at: Duration,
    pub routes: u64,
    pub recoveries: u64,
    pub distance: f64,
    previous: Option<[f32; 3]>,
    next_report: Duration,
    last_wait: Option<String>,
}
impl Navigator {
    pub fn clear_route(&mut self) {
        self.route.clear();
        self.search = None;
        self.retry_at = Duration::ZERO;
    }
    pub fn visit(&mut self, feet: [f32; 3], now: Duration) {
        if let Some(previous) = self.previous {
            let moved = horizontal(previous, feet);
            if moved < 8. {
                self.distance += f64::from(moved);
            } else {
                self.clear_route();
            }
        }
        self.previous = Some(feet);
        let key = cell(feet);
        if self.last_cell != Some(key) {
            self.last_cell = Some(key);
            if !self.visits.contains_key(&key) && self.visits.len() >= MEMORY_CELLS {
                if let Some(old) = self
                    .visits
                    .iter()
                    .min_by_key(|(_, (_, time))| *time)
                    .map(|(k, _)| *k)
                {
                    self.visits.remove(&old);
                }
            }
            let entry = self.visits.entry(key).or_default();
            entry.0 = entry.0.saturating_add(1);
            entry.1 = now;
        }
        if now >= self.next_report {
            tracing::info!(distance_m = self.distance as u64, visited = self.visits.len(), routes = self.routes,
                recoveries = self.recoveries, remaining = self.route.len(), position = ?feet, "Observer navigation progress");
            self.next_report = now + Duration::from_secs(60);
        }
    }
    pub fn blocked(&mut self, now: Duration) {
        if let Some(point) = self.route.front() {
            self.blocked
                .insert(cell(*point), now + Duration::from_secs(60));
        }
        self.recoveries += 1;
        tracing::info!(waypoint = ?self.route.front(), recoveries = self.recoveries, "Observer replanning blocked route");
        self.clear_route();
    }
    pub fn planning(&self) -> bool {
        self.search.is_some()
    }
    pub fn plan(
        &mut self,
        world: &impl CollisionWorld,
        feet: [f32; 3],
        goal: Option<[f32; 3]>,
        yaw: f32,
        now: Duration,
    ) {
        if !self.route.is_empty() || now < self.retry_at {
            return;
        }
        self.blocked.retain(|_, expiry| *expiry > now);
        if self.search.is_none() {
            let Some(start) = standing(world, feet[0], feet[2], feet[1]) else {
                let floor = [
                    feet[0].floor() as i32,
                    (feet[1] - 0.05).floor() as i32,
                    feet[2].floor() as i32,
                ];
                let support = world.block_physics(floor).map(|_| "known");
                let clearance = world.collision_boxes(body(feet, 1.8)).map(|q| q.value);
                let reason = format!("support={support:?} clearance={clearance:?}");
                if self.last_wait.as_ref() != Some(&reason) {
                    tracing::warn!(position = ?feet, %reason, "Observer cannot establish standing surface");
                    self.last_wait = Some(reason);
                }
                self.retry_at = now + Duration::from_secs(3);
                return;
            };
            self.last_wait = None;
            if (start[1] - feet[1]).abs() > 0.15 {
                return;
            }
            self.search = Some(Search::new(start, goal, yaw));
        }
        let search = self.search.as_mut().unwrap();
        let clock = Instant::now();
        let mut finished = false;
        // A slice bounds CPU work, not travel distance; later frames continue the same search.
        for _ in 0..24 {
            let Some(Reverse((_, index))) = search.open.pop() else {
                finished = true;
                break;
            };
            let point = search.nodes[index].point;
            if search.seen.get(&cell(point)) != Some(&index) {
                continue;
            }
            let cost = search.nodes[index].cost;
            let start = search.nodes[0].point;
            search.expanded += 1;
            let range = horizontal(point, start);
            if index != 0 {
                let visits = self.visits.get(&cell(point)).map_or(0., |(n, _)| *n as f32);
                let score = if let Some(goal) = search.goal {
                    -horizontal(point, goal)
                        - (point[1] - goal[1]).abs() * 0.5
                        - cost as f32 * 0.005
                } else {
                    let (sin, cos) = search.heading.to_radians().sin_cos();
                    let forward = -(point[0] - start[0]) * sin + (point[2] - start[2]) * cos;
                    range + forward * 0.25 - visits.min(20.) * 3. - cost as f32 * 0.008
                };
                if score > search.best_score {
                    search.best = index;
                    search.best_score = score;
                }
                if search
                    .goal
                    .is_some_and(|g| horizontal(point, g) < 3.5 && (point[1] - g[1]).abs() < 3.)
                    || (search.goal.is_none() && range >= RADIUS as f32 - 1. && visits == 0.)
                {
                    finished = true;
                    break;
                }
            }
            if search.nodes.len() >= MAX_NODES {
                finished = true;
                break;
            }
            let base = cell(point);
            for (dx, dz) in [(0, 1), (1, 0), (0, -1), (-1, 0)] {
                let x = base[0] + dx;
                let z = base[2] + dz;
                if (x - start[0].floor() as i32).abs() > RADIUS
                    || (z - start[2].floor() as i32).abs() > RADIUS
                {
                    continue;
                }
                let Some(next) = standing(world, x as f32 + 0.5, z as f32 + 0.5, point[1]) else {
                    continue;
                };
                let key = cell(next);
                if self.blocked.contains_key(&key) {
                    continue;
                }
                let Some(jump) = passage(world, point, next) else {
                    continue;
                };
                let visits = self.visits.get(&key).map_or(0, |(n, _)| (*n).min(10));
                let cost = cost + 10 + u32::from(jump) * 8 + visits * 4;
                if search
                    .seen
                    .get(&key)
                    .is_some_and(|&previous| search.nodes[previous].cost <= cost)
                {
                    continue;
                }
                let (sin, cos) = search.heading.to_radians().sin_cos();
                let destination = search.goal.unwrap_or([
                    start[0] - sin * RADIUS as f32,
                    start[1],
                    start[2] + cos * RADIUS as f32,
                ]);
                let priority = cost + (horizontal(next, destination) * 10.) as u32;
                let next_index = search.nodes.len();
                search.nodes.push(Node {
                    point: next,
                    parent: index,
                    cost,
                });
                search.seen.insert(key, next_index);
                search.open.push(Reverse((priority, next_index)));
            }
            if clock.elapsed() >= Duration::from_millis(2) {
                break;
            }
        }
        if finished {
            self.route = search.route();
            tracing::info!(expanded = search.expanded, waypoints = self.route.len(), goal = ?self.route.back(), "Observer route planned");
            self.search = None;
            if self.route.is_empty() {
                self.retry_at = now + Duration::from_secs(3);
            } else {
                self.routes += 1;
            }
        }
    }
}
