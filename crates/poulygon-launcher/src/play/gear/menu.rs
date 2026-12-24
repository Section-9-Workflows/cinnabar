//! Wide behavior menu offered to the authoritative brain.
//!
//! The game never substitutes its own choice for a brain decision. Each
//! executable choice maps onto an existing survival skill, guarded by the
//! owner's hard rules (no damage or loot of other players' builds; escape-dig
//! only natural ground with no touching or under placed block).
use super::{Gear, Objective, items, picker_capture, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeMap, BinaryHeap, HashMap},
    time::{Duration, Instant},
};

pub(in crate::play) const MENU_VERSION: u32 = 2;
const SCAN_RADIUS: i32 = 12;
const THREAT_RADIUS: f32 = 24.;
const WOOD_LEDGE_CLEARANCE: f32 = 12.;
const THREAT_HOLD_RADIUS: f32 = 16.;
const PLAYER_RADIUS: f32 = 32.;
/// Live hunt and forage `no_reachable_target` failures on 2026-12-24 arrived
/// about 60 s apart. The brain also ends a stalled choice as `no_progress`
/// after 90 s. Keep explore offered across that gap.
const UNREACHABLE_EXPLORE_WINDOW: Duration = Duration::from_secs(90);

#[derive(Clone, Debug, Default)]
pub(in crate::play) struct MenuState {
    pub threats: Vec<Value>,
    pub animals: Vec<Value>,
    pub nearby_players: Vec<Value>,
    pub resources: BTreeMap<String, u32>,
    pub nearest: BTreeMap<String, [f32; 3]>,
    pub tree_cells: Vec<[i32; 3]>,
    pub ore_cells: Vec<[i32; 3]>,
    pub stone_cells: Vec<[i32; 3]>,
    pub berry_cells: Vec<[i32; 3]>,
    pub drop_cells: Vec<[i32; 3]>,
    pub time_of_day: Option<f32>,
    pub night: bool,
    pub storm: bool,
    pub dusk_near: bool,
    pub after_dawn: bool,
    pub seconds_until_dusk: Option<f32>,
    pub dimension: i32,
    pub in_combat: bool,
    pub home: Option<[f32; 3]>,
    pub home_distance: Option<f32>,
    pub bed: Option<[i32; 3]>,
    pub bed_distance: Option<f32>,
    pub shelter_closed: bool,
    pub health: Option<f32>,
    pub hunger: Option<f32>,
}

#[derive(Clone, Debug)]
pub(in crate::play) struct ActiveDecision {
    pub choice: String,
    pub params: BTreeMap<String, Value>,
    pub decision_id: Option<String>,
    pub answered_observation_seq: Option<u64>,
    pub started_epoch: f64,
    pub started_at: Duration,
    pub timeout: Duration,
    pub started_feet: [f32; 3],
    pub before_health: Option<f32>,
    pub before_hunger: Option<f32>,
    pub before_inventory: BTreeMap<String, u32>,
    pub before_monument_placed: usize,
    pub pinned_target: Option<[i32; 3]>,
    pub started_emitted: bool,
    pub succeeded: bool,
    pub failure_reason: Option<String>,
}

impl ActiveDecision {
    /// Progress reported to the brain and used to tell a stalled choice from
    /// one that is actually working toward its end condition.
    pub(in crate::play) fn progress(&self, feet: [f32; 3], player: &PlayerState) -> Value {
        let mut out = BTreeMap::new();
        let horizontal = horizontal(self.started_feet, feet);
        out.insert("horizontal_distance".to_owned(), json!(horizontal));
        out.insert("elapsed_seconds".to_owned(), json!(0.));
        let inv = inventory_snapshot(player);
        let mut gained = BTreeMap::new();
        for (id, n) in &inv {
            let delta = i64::from(*n) - i64::from(self.before_inventory.get(id).copied().unwrap_or(0));
            if delta > 0 {
                gained.insert(id.clone(), delta);
            }
        }
        out.insert("items_gained".to_owned(), json!(gained));
        Value::Object(out.into_iter().collect())
    }

    /// Observation record for the v2.1 active_choice contract.
    pub(in crate::play) fn observation(
        &self,
        elapsed: Duration,
        feet: [f32; 3],
        player: &PlayerState,
    ) -> Value {
        let mut progress = self.progress(feet, player);
        progress["elapsed_seconds"] = json!(elapsed.as_secs_f64());
        json!({
            "id": self.choice,
            "params": self.params,
            "started_at": self.started_epoch,
            "elapsed_seconds": elapsed.as_secs_f64(),
            "progress": progress,
        })
    }
}

const ROUTE_RADIUS: i32 = 24;
const ROUTE_EXPANSIONS: usize = 1200;
/// Eye-to-block reach for breaking a log, in blocks.
const GATHER_REACH: f32 = 4.5;
/// Horizontal search for a standing cell beside a trunk.
const GATHER_STAND_RADIUS: i32 = 4;

#[derive(Clone, Copy)]
struct RouteFront {
    cost: f32,
    point: [f32; 3],
}

impl PartialEq for RouteFront {
    fn eq(&self, other: &Self) -> bool {
        self.cost == other.cost && self.point == other.point
    }
}
impl Eq for RouteFront {}
impl PartialOrd for RouteFront {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for RouteFront {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.point[0].total_cmp(&self.point[0]))
            .then_with(|| other.point[1].total_cmp(&self.point[1]))
            .then_with(|| other.point[2].total_cmp(&self.point[2]))
    }
}

struct StandCache {
    standing: HashMap<(i32, i32, i32, i32), Option<[f32; 3]>>,
}

impl StandCache {
    fn new() -> Self {
        Self {
            standing: HashMap::new(),
        }
    }

    fn standing_with_drop(
        &mut self,
        world: &sim::PaletteWorld<'_>,
        x: f32,
        z: f32,
        from_y: f32,
        drop: f32,
    ) -> Option<[f32; 3]> {
        let key = (
            x.floor() as i32,
            z.floor() as i32,
            (from_y * 20.).round() as i32,
            (drop * 10.).round() as i32,
        );
        if let Some(hit) = self.standing.get(&key) {
            return *hit;
        }
        let found = super::super::observer::navigation::standing_with_drop(
            world, x, z, from_y, drop,
        );
        self.standing.insert(key, found);
        found
    }
}

/// Live 80c5c5b8 still spent about 490 ms in route_costs at y 54. Keep each
/// frame's share of that search small, and reuse a finished graph while the
/// feet cell stays the same.
const ROUTE_SLICE: Duration = Duration::from_millis(30);

struct RouteSearch {
    dimension: i32,
    feet_cell: [i32; 3],
    start_cell: [i32; 3],
    costs: BTreeMap<[i32; 3], f32>,
    frontier: BinaryHeap<RouteFront>,
    stands: StandCache,
    expansions: usize,
    done: bool,
}

struct RouteReady {
    dimension: i32,
    feet_cell: [i32; 3],
    costs: BTreeMap<[i32; 3], f32>,
}

thread_local! {
    static ROUTE_SEARCH: RefCell<Option<RouteSearch>> = RefCell::new(None);
    static ROUTE_READY: RefCell<Option<RouteReady>> = RefCell::new(None);
}

fn expand_route_search(
    search: &mut RouteSearch,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    budget: Option<Duration>,
) {
    if search.done {
        return;
    }
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    use super::super::observer::navigation as nav;
    let dirs = [
        (1, 0, 1.), (-1, 0, 1.), (0, 1, 1.), (0, -1, 1.),
        (1, 1, std::f32::consts::SQRT_2), (1, -1, std::f32::consts::SQRT_2),
        (-1, 1, std::f32::consts::SQRT_2), (-1, -1, std::f32::consts::SQRT_2),
    ];
    let started = Instant::now();
    while let Some(front) = search.frontier.pop() {
        if budget.is_some_and(|limit| started.elapsed() >= limit) {
            search.frontier.push(front);
            return;
        }
        let RouteFront { cost, point: from } = front;
        let from_cell = from.map(|v| v.floor() as i32);
        if search
            .costs
            .get(&from_cell)
            .is_some_and(|&best| cost > best + 0.001)
        {
            continue;
        }
        if search.expansions >= ROUTE_EXPANSIONS {
            search.done = true;
            return;
        }
        search.expansions += 1;
        let base = from_cell;
        for (dx, dz, step) in dirs {
            let nx = base[0] + dx;
            let nz = base[2] + dz;
            if (nx - search.start_cell[0]).abs() > ROUTE_RADIUS
                || (nz - search.start_cell[2]).abs() > ROUTE_RADIUS
            {
                continue;
            }
            let drop = super::super::observer::navigation::PLANNED_DROP;
            let walked = search
                .stands
                .standing_with_drop(
                    &world, nx as f32 + 0.5, nz as f32 + 0.5, from[1] + 0.35, drop,
                )
                .filter(|to| {
                    nav::passage_with_drop(&world, from, *to, drop).is_some()
                });
            let (to, dig_cost) = match walked {
                Some(to) => (to, 0.),
                None if dx == 0 || dz == 0 => {
                    let Some((to, price)) = natural_dig_step(&world, stream, collisions, from, nx, nz)
                    else {
                        continue;
                    };
                    (to, price)
                }
                None => continue,
            };
            if dx != 0
                && dz != 0
                && nav::diagonal_pit(
                    &world,
                    stream,
                    collisions,
                    from.map(|v| v.floor() as i32),
                    dx,
                    dz,
                    from[1].min(to[1]),
                )
            {
                continue;
            }
            let dy = to[1] - from[1];
            let next_cost = cost + step + dig_cost + dy.abs() * 0.8
                + if dy < 0. { -dy * 0.4 } else { 0. };
            let cell = to.map(|v| v.floor() as i32);
            if search.costs.get(&cell).is_some_and(|&best| best <= next_cost) {
                continue;
            }
            search.costs.insert(cell, next_cost);
            search.frontier.push(RouteFront {
                cost: next_cost,
                point: to,
            });
        }
    }
    search.done = true;
}

/// Bounded Dijkstra over standing cells reachable from `feet`. Cells with no
/// verified standing surface (water, sheer drops, enclosed pits) are absent,
/// so target ranking uses actual route reachability and cost rather than
/// straight-line distance.
fn route_costs(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
) -> BTreeMap<[i32; 3], f32> {
    let dimension = stream.current_dimension();
    let feet_cell = feet.map(|v| v.floor() as i32);
    if let Some(costs) = ROUTE_READY.with(|ready| {
        ready.borrow().as_ref().and_then(|ready| {
            (ready.dimension == dimension && ready.feet_cell == feet_cell)
                .then(|| ready.costs.clone())
        })
    }) {
        return costs;
    }
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        dimension,
    );
    use super::super::observer::navigation as nav;
    let Some(start) = nav::standing(&world, feet[0], feet[2], feet[1] + 0.35) else {
        return BTreeMap::new();
    };
    let start_cell = start.map(|v| v.floor() as i32);
    ROUTE_SEARCH.with(|slot| {
        let mut slot = slot.borrow_mut();
        let restart = slot.as_ref().is_none_or(|search| {
            search.dimension != dimension
                || search.feet_cell != feet_cell
                || search.start_cell != start_cell
        });
        if restart {
            let mut costs = BTreeMap::new();
            costs.insert(start_cell, 0.);
            *slot = Some(RouteSearch {
                dimension,
                feet_cell,
                start_cell,
                costs,
                frontier: BinaryHeap::from([RouteFront { cost: 0., point: start }]),
                stands: StandCache::new(),
                expansions: 0,
                done: false,
            });
        }
        let search = slot.as_mut().expect("route search");
        expand_route_search(search, stream, collisions, Some(ROUTE_SLICE));
        if search.done {
            let costs = search.costs.clone();
            ROUTE_READY.with(|ready| {
                *ready.borrow_mut() = Some(RouteReady {
                    dimension,
                    feet_cell,
                    costs: costs.clone(),
                });
            });
            return costs;
        }
        ROUTE_READY.with(|ready| {
            ready
                .borrow()
                .as_ref()
                .filter(|ready| ready.dimension == dimension)
                .map(|ready| ready.costs.clone())
                .unwrap_or_else(|| search.costs.clone())
        })
    })
}

/// A cardinal step whose one-block rise is blocked only by natural ground or
/// leaves. The navigator's own dig candidate may cut these under the escape
/// rule; the picker just needs to count the resulting standing surface as
/// reachable. Placed blocks, anything touching or under one, and wet cuts
/// are refused here.
fn natural_dig_step(
    world: &sim::PaletteWorld<'_>,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    from: [f32; 3],
    nx: i32,
    nz: i32,
) -> Option<([f32; 3], f32)> {
    use sim::CollisionWorld;
    for feet_y in [from[1], from[1] + 1., from[1] - 1.] {
        let support_y = (feet_y - 0.05).floor() as i32;
        let support = [nx, support_y, nz];
        if !terrain::identifier(stream, collisions, support).is_some_and(terrain::natural_solid)
            || terrain::constructed_near(stream, collisions, support, 2)
            || terrain::threatens_structure(stream, collisions, support, &[])
        {
            continue;
        }
        let mut cuts = 0_f32;
        let mut feasible = true;
        for cy in support_y + 1..=support_y + 2 {
            let cell = [nx, cy, nz];
            let id = terrain::identifier(stream, collisions, cell);
            if id.is_none_or(|id| id == "minecraft:air") {
                continue;
            }
            let diggable = id.is_some_and(|id| {
                terrain::natural_solid(id) || id.ends_with("_leaves")
            });
            let near_water = [
                [1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, 0, 1], [0, 0, -1],
            ]
            .iter()
            .any(|d| {
                world
                    .block_physics([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]])
                    .is_ok_and(|s| {
                        s.layers.iter().any(|l| {
                            l.fluid_height_blocks > 0.
                                || l.flags.contains(sim::BlockPhysicsFlags::LAVA)
                        })
                    })
            });
            if !diggable
                || near_water
                || terrain::constructed_near(stream, collisions, cell, 2)
                || terrain::threatens_structure(stream, collisions, cell, &[])
            {
                feasible = false;
                break;
            }
            cuts += if id.is_some_and(|id| id.ends_with("_leaves")) {
                1.5
            } else {
                8.
            };
        }
        if !feasible || cuts == 0. {
            continue;
        }
        let landing = [nx as f32 + 0.5, support_y as f32 + 1., nz as f32 + 0.5];
        if (landing[1] - from[1]).abs() <= 1.01
            && super::super::observer::navigation::standing_with_drop(
                world,
                landing[0],
                landing[2],
                landing[1],
                super::super::observer::navigation::PLANNED_DROP,
            )
            .is_some()
        {
            return Some((landing, cuts));
        }
    }
    None
}

/// Radius the observer's route search can plan in one pass.
const PLANNER_RADIUS: i32 = 16;
/// Length of one committed leg of a long wood trip.
const WOOD_TRIP_LEG: f32 = 14.;
/// Longest a wood trip may run before its goal is replaced.
const WOOD_TRIP_TIMEOUT: Duration = Duration::from_secs(240);
/// Two guard-0 trees that are walkable from the crater floor after the
/// south-ledge drop, with the unguarded natural stand that gives exact LOS.
/// Rank 1 is T14, 25 m north; rank 2 is T09, 18 m southeast.
const KNOWN_LEGAL_TREES: [([i32; 3], [f32; 3]); 2] = [
    ([-101, 65, -21], [-100.5, 62.0, -22.5]),
    ([-85, 66, 14], [-84.5, 62.0, 11.5]),
];
/// House south ledge, its edge step and the 6-block natural drop landing on
/// the crater floor, where the verified leg routes begin.
const SOUTH_LEDGE: [f32; 3] = [-104.5, 62.0, 6.5];
const SOUTH_EDGE_STEP: [f32; 3] = [-104.5, 62.0, 7.5];
const SOUTH_LANDING: [f32; 3] = [-104.5, 56.0, 7.5];

/// Verified leg waypoints from the south landing to each walkable stand.
fn wood_route_legs(stand: [f32; 3]) -> Vec<[f32; 3]> {
    if horizontal(stand, [-100.5, 62.0, -22.5]) <= 0.1 {
        vec![[-103.5, 54.0, -6.5], [-98.5, 59.0, -19.5], stand]
    } else {
        vec![[-90.5, 60.0, 6.5], stand]
    }
}

/// Bounded descent waypoints down the carved natural staircase toward the
/// crater floor, verified against the live collision store before use.
fn wood_descent_waypoints(feet: [f32; 3]) -> Vec<[f32; 3]> {
    let crater_start = [-102.5, 51.0, -13.5];
    let mut out = Vec::new();
    let mut y = feet[1] - 3.;
    while y >= 51. {
        let t = (feet[1] - y) / (feet[1] - 51.).max(1.);
        out.push([
            feet[0] + (crater_start[0] - feet[0]) * t,
            y,
            feet[2] + (crater_start[2] - feet[2]) * t,
        ]);
        y -= 3.;
    }
    out
}

/// Legal trunks beyond the planner radius, nearest first. Structure-guarded
/// and recently unreachable trunks are excluded.
fn far_legal_trunks(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    state: &MenuState,
    rejected: &[([i32; 3], Duration)],
    unreachable: &[([i32; 3], Duration)],
    now: Duration,
) -> Vec<[i32; 3]> {
    let mut cells = terrain::tree_cells(stream, collisions, feet, rejected, 76);
    cells.extend(state.tree_cells.iter().copied());
    if let Some(cell) = terrain::tree(stream, collisions, feet, rejected, &[]) {
        cells.push(cell);
    }
    cells.sort_by_key(|c| c[0] * c[0] + c[2] * c[2]);
    cells.dedup();
    cells.retain(|cell| {
        let legal = (cell[0] as f32 + 0.5 - feet[0]).hypot(cell[2] as f32 + 0.5 - feet[2])
            > PLANNER_RADIUS as f32
            && !terrain::constructed_near(stream, collisions, *cell, 3)
            && !terrain::threatens_structure(stream, collisions, *cell, &[])
            && !unreachable.iter().any(|(c, until)| *until > now && *c == *cell);
        legal
    });
    cells.sort_by(|a, b| {
        let da = horizontal(feet, [a[0] as f32 + 0.5, a[1] as f32, a[2] as f32 + 0.5]);
        let db = horizontal(feet, [b[0] as f32 + 0.5, b[1] as f32, b[2] as f32 + 0.5]);
        da.total_cmp(&db)
    });
    cells
}

/// A verified standing cell on natural ground away from built structures,
/// used when no legal trunk is known. Shallow water is left to the swimmer.
fn natural_ground_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    rejected: &[([i32; 3], Duration)],
    now: Duration,
) -> Option<[f32; 3]> {
    use super::super::observer::navigation as nav;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let base = feet.map(|v| v.floor() as i32);
    for distance in [24, 32, 40, 48] {
        for (dx, dz) in [
            (1, 0), (-1, 0), (0, 1), (0, -1),
            (1, 1), (1, -1), (-1, 1), (-1, -1),
        ] {
            let x = base[0] + dx * distance;
            let z = base[2] + dz * distance;
            for y in (base[1] - 4..=base[1] + 4).rev() {
                let cell = [x, y, z];
                if rejected.iter().any(|(p, until)| *p == cell && *until > now) {
                    continue;
                }
                let Some(pos) = nav::standing(&world, x as f32 + 0.5, z as f32 + 0.5, y as f32)
                else {
                    continue;
                };
                if (pos[1] - y as f32).abs() > 0.2 {
                    continue;
                }
                let support = terrain::identifier(stream, collisions, [x, y - 1, z]);
                if !support.is_some_and(terrain::natural_solid)
                    || terrain::constructed_near(stream, collisions, cell, 3)
                    || terrain::threatens_structure(stream, collisions, cell, &[])
                {
                    continue;
                }
                return Some([x as f32 + 0.5, pos[1], z as f32 + 0.5]);
            }
        }
    }
    None
}

/// A surface-level leg toward a decoded legal-tree stand. The stand cells
/// come from real unguarded voxel grids, so keep the leg at the stand's
/// elevation instead of snapping into the cave below the crater rim.
fn known_surface_leg(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    stand: [f32; 3],
) -> Option<[f32; 3]> {
    let dx = stand[0] - feet[0];
    let dz = stand[2] - feet[2];
    let distance = dx.hypot(dz).max(0.1);
    if distance <= 2. {
        return Some(stand);
    }
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    for fraction in [1., 0.75, 0.5, 0.25] {
        let length = WOOD_TRIP_LEG.min(distance) * fraction;
        let x = (feet[0] + dx / distance * length).floor() as i32;
        let z = (feet[2] + dz / distance * length).floor() as i32;
        for y in (stand[1].floor() as i32 + 2..=stand[1].floor() as i32 + 3).rev() {
            if let Some(pos) = super::super::observer::navigation::standing_with_drop(
                &world,
                x as f32 + 0.5,
                z as f32 + 0.5,
                y as f32 + 0.35,
                super::super::observer::navigation::PLANNED_DROP,
            )
            && pos[1] >= 62.
            {
                return Some([pos[0], pos[1], pos[2]]);
            }
        }
    }
    None
}

/// Snaps a leg toward `goal` onto a verified standing cell.
fn wood_trip_leg(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    goal: [f32; 3],
    rejected: &[([i32; 3], Duration)],
    now: Duration,
) -> Option<[f32; 3]> {
    use super::super::observer::navigation as nav;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let dx = goal[0] - feet[0];
    let dz = goal[2] - feet[2];
    let distance = dx.hypot(dz).max(0.1);
    for fraction in [1., 0.75, 0.5, 0.25] {
        let length = WOOD_TRIP_LEG.min(distance) * fraction;
        let raw = [feet[0] + dx / distance * length, feet[2] + dz / distance * length];
        let x = raw[0].floor() as i32;
        let z = raw[1].floor() as i32;
        for y in (feet[1].floor() as i32 - 3..=feet[1].floor() as i32 + 3).rev() {
            if rejected.iter().any(|(p, until)| *p == [x, y, z] && *until > now) {
                continue;
            }
            if let Some(pos) = nav::standing(&world, x as f32 + 0.5, z as f32 + 0.5, y as f32 + 0.35)
                && (pos[1] - y as f32).abs() < 1.1
            {
                return Some([x as f32 + 0.5, pos[1], z as f32 + 0.5]);
            }
        }
    }
    None
}

fn index_route_costs(
    costs: &BTreeMap<[i32; 3], f32>,
) -> HashMap<(i32, i32), Vec<([i32; 3], f32)>> {
    let mut index = HashMap::new();
    for (cell, &cost) in costs {
        index
            .entry((cell[0], cell[2]))
            .or_insert_with(Vec::new)
            .push((*cell, cost));
    }
    index
}

/// Cheapest reachable standing cell adjacent to `target`, with its route cost.
fn approach_cost(
    index: &HashMap<(i32, i32), Vec<([i32; 3], f32)>>,
    target: [i32; 3],
) -> Option<([f32; 3], f32)> {
    let mut best: Option<(f32, [f32; 3])> = None;
    for dx in -2..=2 {
        for dz in -2..=2 {
            let Some(entries) = index.get(&(target[0] + dx, target[2] + dz)) else {
                continue;
            };
            for &(cell, cost) in entries {
                let dh = (cell[0] - target[0]).abs().max(cell[2] - target[2]);
                let dv = (cell[1] - target[1]).abs();
                if dh <= 2 && dv <= 2 {
                    let pos = [
                        cell[0] as f32 + 0.5,
                        cell[1] as f32,
                        cell[2] as f32 + 0.5,
                    ];
                    let total = cost + dh as f32 * 0.6 + dv as f32 * 1.2;
                    if best.as_ref().is_none_or(|(b, _)| total < *b) {
                        best = Some((total, pos));
                    }
                }
            }
        }
    }
    best.map(|(cost, pos)| (pos, cost))
}

/// Rank candidate target cells by reachable route cost and keep only those
/// whose standing approach is reachable and passes the structure guard.
fn choose_reachable(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    costs: &BTreeMap<[i32; 3], f32>,
    feet: [f32; 3],
    cells: &[[i32; 3]],
    own: &[[i32; 3]],
    rejected: &[([i32; 3], Duration)],
    now: Duration,
    local_fallback: bool,
    already_guarded: bool,
) -> Option<([f32; 3], [i32; 3], f32)> {
    let mut best: Option<(f32, [f32; 3], [i32; 3])> = None;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    use super::super::observer::navigation as nav;
    let index = index_route_costs(costs);
    for &cell in cells {
        if rejected.iter().any(|(c, until)| *until > now && *c == cell) {
            continue;
        }
        if !already_guarded
            && (terrain::constructed_near(stream, collisions, cell, 3)
                || terrain::threatens_structure(stream, collisions, cell, own))
        {
            continue;
        }
        let via_route = approach_cost(&index, cell);
        let via_local = if local_fallback && via_route.is_none() {
            [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().find_map(|(dx, dz)| {
                for dy in -1..=1 {
                    let x = cell[0] as f32 + 0.5 + dx as f32;
                    let z = cell[2] as f32 + 0.5 + dz as f32;
                    let Some(pos) = nav::standing(&world, x, z, cell[1] as f32 + 2.) else {
                        continue;
                    };
                    if (pos[1] - cell[1] as f32).abs() <= 2.
                        && horizontal(feet, pos) <= 32.
                    {
                        return Some((pos, horizontal(feet, pos)));
                    }
                }
                None
            })
        } else {
            None
        };
        if let Some((pos, cost)) = via_route.or(via_local) {
            let total = cost + horizontal(feet, pos) * 0.02;
            if best.as_ref().is_none_or(|(b, _, _)| total < *b) {
                best = Some((total, pos, cell));
            }
        }
    }
    best.map(|(cost, pos, cell)| (pos, cell, cost))
}

/// Snapshot of the state the trainer needs to choose well, built from live
/// client facts rather than from the local objective.
pub(in crate::play) fn observe_state(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    player: &PlayerState,
    feet: [f32; 3],
    health: Option<f32>,
    hunger: Option<f32>,
    night: bool,
    storm: bool,
    dusk_near: bool,
    after_dawn: bool,
    seconds_until_dusk: Option<f32>,
    time_of_day: Option<f32>,
    in_combat: bool,
    shelter_closed: bool,
) -> MenuState {
    let observe_started = Instant::now();
    let actors_started = Instant::now();
    let dimension = stream.current_dimension();
    let authority = stream.authority();
    let mut threats = Vec::new();
    let mut nearby_players = Vec::new();
    for actor in authority.remote_actors() {
        if actor.life().dead {
            continue;
        }
        let dist = distance(feet, actor.position);
        let is_player = matches!(actor.kind, protocol::ActorKind::Player { .. })
            || actor.player_game_mode.is_some();
        if is_player {
            if dist <= PLAYER_RADIUS {
                nearby_players.push(json!({
                    "name": actor_name(actor),
                    "distance": dist,
                    "position": actor.position,
                }));
            }
            continue;
        }
        let hostile = matches!(
            &actor.kind,
            protocol::ActorKind::Entity { identifier }
                if matches!(
                    identifier.as_ref(),
                    "minecraft:zombie" | "minecraft:husk" | "minecraft:drowned"
                        | "minecraft:skeleton" | "minecraft:stray" | "minecraft:bogged"
                        | "minecraft:creeper" | "minecraft:spider" | "minecraft:cave_spider"
                        | "minecraft:enderman" | "minecraft:witch" | "minecraft:slime"
                        | "minecraft:magma_cube" | "minecraft:blaze" | "minecraft:pillager"
                        | "minecraft:vindicator" | "minecraft:ravager" | "minecraft:evoker"
                )
        );
        if hostile && dist <= THREAT_RADIUS {
            threats.push(json!({
                "kind": actor_kind(actor),
                "distance": dist,
                "position": actor.position,
                "health_fraction": actor_health(actor),
                "runtime_id": actor.runtime_id,
            }));
        }
    }
    threats.sort_by(|a, b| {
        a["distance"]
            .as_f64()
            .unwrap_or(f64::MAX).total_cmp(&b["distance"].as_f64().unwrap_or(f64::MAX))
    });
    let actors_ms = actors_started.elapsed().as_secs_f64() * 1000.;
    let mut resources = BTreeMap::<String, u32>::new();
    let mut nearest = BTreeMap::<String, [f32; 3]>::new();
    let mut tree_cells = Vec::new();
    let mut ore_cells = Vec::new();
    let mut stone_cells = Vec::new();
    let mut berry_cells = Vec::new();
    let mut drop_cells = Vec::new();
    let center = feet.map(|v| v.floor() as i32);
    let scan_started = Instant::now();
    let mut guard_ms = 0.0;
    let mut guard_checks = 0u32;
    for dy in -3..=6 {
        for dx in -SCAN_RADIUS..=SCAN_RADIUS {
            for dz in -SCAN_RADIUS..=SCAN_RADIUS {
                let cell = [center[0] + dx, center[1] + dy, center[2] + dz];
                let Some(id) = terrain::identifier(stream, collisions, cell) else {
                    continue;
                };
                let cat = resource_category(id);
                if let Some(cat) = cat {
                    if cat == "berries"
                        && (super::health::wild_food_block(stream, collisions, cell).is_none()
                            || terrain::constructed_near(stream, collisions, cell, 3))
                    {
                        continue;
                    }
                    *resources.entry(cat.to_owned()).or_default() += 1;
                    match cat {
                        "trees" => {
                            let guard_started = Instant::now();
                            let blocked = terrain::constructed_near(stream, collisions, cell, 3)
                                || terrain::threatens_structure(stream, collisions, cell, &[]);
                            guard_ms += guard_started.elapsed().as_secs_f64() * 1000.;
                            guard_checks += 1;
                            if !blocked {
                                tree_cells.push(cell);
                            }
                        }
                        "ore" => ore_cells.push(cell),
                        "natural_ground" => {
                            if matches!(
                                id,
                                "minecraft:stone"
                                    | "minecraft:cobblestone"
                                    | "minecraft:deepslate"
                                    | "minecraft:andesite"
                                    | "minecraft:granite"
                                    | "minecraft:diorite"
                                    | "minecraft:tuff"
                            ) {
                                let guard_started = Instant::now();
                                let blocked = terrain::constructed_near(stream, collisions, cell, 3)
                                    || terrain::threatens_structure(stream, collisions, cell, &[]);
                                guard_ms += guard_started.elapsed().as_secs_f64() * 1000.;
                                guard_checks += 1;
                                if !blocked {
                                    stone_cells.push(cell);
                                }
                            }
                        }
                        "berries" => berry_cells.push(cell),
                        _ => {}
                    }
                }
            }
        }
    }
    let scan_ms = scan_started.elapsed().as_secs_f64() * 1000.;
    let drops_started = Instant::now();
    for actor in authority.remote_actors() {
        if actor.life().dead {
            continue;
        }
        if let protocol::ActorKind::Entity { identifier } = &actor.kind
            && identifier.as_ref() == "minecraft:item"
            && distance(feet, actor.position) <= THREAT_RADIUS
        {
            *resources.entry("dropped_items".to_owned()).or_default() += 1;
            drop_cells.push(actor.position.map(|v| v.floor() as i32));
        }
    }
    let drops_ms = drops_started.elapsed().as_secs_f64() * 1000.;
    let animals_started = Instant::now();
    let animals = super::hunt::observe_animals(
        stream,
        collisions,
        player,
        feet,
        &mut resources,
        &mut nearest,
    );
    let animals_ms = animals_started.elapsed().as_secs_f64() * 1000.;
    let route_started = Instant::now();
    let costs = route_costs(stream, collisions, feet);
    let route_ms = route_started.elapsed().as_secs_f64() * 1000.;
    let own: &[[i32; 3]] = &[];
    let rank_started = Instant::now();
    let mut rank = |cells: &[[i32; 3]], cat: &str, already_guarded: bool| {
        // Ranking thousands of pit stone cells must not repeat a local
        // standing search for every unreachable underground block.
        if let Some((pos, _, _)) = choose_reachable(
            stream,
            collisions,
            &costs,
            feet,
            cells,
            own,
            &[],
            Duration::ZERO,
            false,
            already_guarded,
        ) {
            nearest.insert(cat.to_owned(), pos);
        }
    };
    rank(&tree_cells, "trees", true);
    rank(&ore_cells, "ore", false);
    rank(&stone_cells, "stone", true);
    rank(&berry_cells, "berries", false);
    rank(&drop_cells, "dropped_items", false);
    let rank_ms = rank_started.elapsed().as_secs_f64() * 1000.;
    let observe_ms = observe_started.elapsed().as_secs_f64() * 1000.;
    if observe_ms >= 40. {
        tracing::info!(
            observe_ms,
            actors_ms,
            scan_ms,
            guard_ms,
            guard_checks,
            drops_ms,
            animals_ms,
            route_ms,
            rank_ms,
            threats = threats.len(),
            trees = tree_cells.len(),
            stone = stone_cells.len(),
            feet_y = feet[1],
            "Observe state stages"
        );
    }
    MenuState {
        threats,
        animals,
        nearby_players,
        resources,
        nearest,
        tree_cells,
        ore_cells,
        stone_cells,
        berry_cells,
        drop_cells,
        time_of_day,
        night,
        storm,
        dusk_near,
        after_dawn,
        seconds_until_dusk,
        dimension,
        in_combat,
        home: None,
        home_distance: None,
        bed: None,
        bed_distance: None,
        shelter_closed,
        health,
        hunger,
    }
}

fn actor_kind(actor: &client_world::ActorSnapshot) -> String {
    match &actor.kind {
        protocol::ActorKind::Entity { identifier } => identifier.to_string(),
        protocol::ActorKind::Player { .. } => "minecraft:player".to_owned(),
    }
}

fn actor_name(actor: &client_world::ActorSnapshot) -> Option<String> {
    match &actor.kind {
        protocol::ActorKind::Player { username, .. } => Some(username.to_string()),
        protocol::ActorKind::Entity { .. } => None,
    }
}

fn actor_health(actor: &client_world::ActorSnapshot) -> Option<f32> {
    actor
        .attributes
        .iter()
        .find(|(k, _)| k.as_ref().contains("health"))
        .map(|(_, v)| f32::from(v.current))
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn resource_category(id: &str) -> Option<&'static str> {
    if id.contains("_log") || id.contains("_wood") {
        Some("trees")
    } else if id.ends_with("_ore") {
        Some("ore")
    } else if id == "minecraft:water" || id == "minecraft:flowing_water" {
        Some("water")
    } else if id.contains("berries") || id.contains("melon") {
        Some("berries")
    } else if id == "minecraft:crafting_table" {
        Some("crafted_table")
    } else if id.ends_with("_bed") {
        Some("bed")
    } else if id.contains("furnace") {
        Some("furnace")
    } else if super::terrain::natural_solid(id) {
        Some("natural_ground")
    } else {
        None
    }
}

pub(in crate::play) fn inventory_snapshot(player: &PlayerState) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    for (_, id, n) in items(player) {
        *out.entry(id.to_owned()).or_default() += n;
    }
    out
}

/// Realistic execution budget for one choice, sized from the travel distance
/// to its goal and the tool actually held. Walking is ~4 blocks/s; bare-handed
/// stone takes ~7.5 s per block and wood ~15 s, versus ~2.5 s with a tool.
pub(in crate::play) fn timeout_for(
    choice: &str,
    params: &BTreeMap<String, Value>,
    state: &MenuState,
    feet: [f32; 3],
    player: &PlayerState,
) -> Duration {
    let inv = inventory_snapshot(player);
    let has_pickaxe = inv.keys().any(|id| id.ends_with("_pickaxe"));
    let distance_to = |pos: Option<[f32; 3]>| -> f32 {
        pos.map_or(12., |p| horizontal(feet, p))
    };
    let goal = params.get("goal").and_then(|v| v.as_array()).and_then(|a| {
        Some([
            a.first()?.as_f64()? as f32,
            a.get(1)?.as_f64()? as f32,
            a.get(2)?.as_f64()? as f32,
        ])
    });
    let walk = |d: f32| (d / 4.0).ceil() as u64;
    let seconds = match choice {
        "gather_wood" => 300,
        "go_home" => walk(state.home_distance.unwrap_or(24.)) + 150,
        "follow_route" => walk(distance_to(goal)) + 150,
        "explore" => walk(18.) + 120,
        "hide" => if has_pickaxe { 90 } else { 150 },
        "build_shelter" => 180,
        "place_bed" | "sleep_in_bed" => 120,
        "work_on_monument" => 120,
        "mine" => walk(distance_to(
            state
                .nearest
                .get("ore")
                .or_else(|| state.nearest.get("stone"))
                .copied(),
        ))
            + if has_pickaxe { 60 } else { 90 },
        "hunt_animals" => 300,
        "forage_food" => {
            let target = goal.or_else(|| {
                state
                    .nearest
                    .get("food_animals")
                    .or_else(|| state.nearest.get("berries"))
                    .copied()
            });
            (walk(distance_to(target)) + 180).clamp(120, 300)
        }
        "collect_drops" => walk(distance_to(state.nearest.get("dropped_items").copied())) + 60,
        "flee" | "fight" => 90,
        "dig_out" => 300,
        "craft" => walk(distance_to(goal)) + 60,
        "eat" | "heal" | "rest" => 60,
        _ => 90,
    };
    Duration::from_secs(seconds.clamp(30, 300))
}

/// Every choice currently executable, derived from real state. The local
/// objective never restricts the menu.
pub(in crate::play) fn offer(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    player: &PlayerState,
    gear: &Gear,
    feet: [f32; 3],
    state: &MenuState,
    now: Duration,
) -> Vec<Value> {
    let inv = inventory_snapshot(player);
    let has_food = inv.keys().any(|id| super::health::edible_food(id));
    let has_potion = inv.keys().any(|id| id.contains("potion") || id.contains("splash_potion"));
    let hunger_low = state.hunger.is_some_and(|h| h < 0.999);
    let health_low = state.health.is_some_and(|h| h < 0.99);
    let has_sword = inv.keys().any(|id| id.ends_with("_sword"));
    let has_pickaxe = inv.keys().any(|id| id.ends_with("_pickaxe"));
    let has_axe = inv.keys().any(|id| id.ends_with("_axe"));
    let threat_close = state
        .threats
        .iter()
        .any(|t| t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.);
    let threat_reach = state
        .threats
        .iter()
        .any(|t| t["distance"].as_f64().unwrap_or(f64::MAX) <= 4.5);
    let has_target = state.threats.first().is_some();
    let dark = state.night || state.storm;
    let dimension = stream.current_dimension();
    let own_cells = gear.own_structure_cells(dimension);
    let natural_near = has_safe_ground(stream, collisions, feet, &own_cells);
    let home_dist = state.home_distance;
    let mut out = Vec::new();
    let active_id = gear.active_decision.as_ref().map(|a| a.choice.as_str());
    let mut add = |id: &str, reason: &str, params: Value, goal: Option<[f32; 3]>| {
        out.push(json!({
            "id": id,
            "reason": reason,
            "params": params,
            "goal": goal,
            "active_choice": active_id == Some(id),
        }));
    };
    add("continue", "Keep the current local work step", json!({}), gear.goal);
    super::hunt::offer_food_choices(stream, collisions, player, gear, feet, state, now, &mut add);
    let heal_means = has_food || has_potion;
    if health_low && heal_means {
        add("heal", "Health below full with recovery means", json!({}), None);
    }
    if (health_low || hunger_low)
        && (state.shelter_closed || gear.in_closed_refuge || (health_low && !heal_means))
    {
        add("rest", "Protected in own refuge or resting to recover", json!({}), None);
    }
    if let Some(offer) = gear.sleep_in_bed_offer(stream, collisions, feet, state, now) {
        add("sleep_in_bed", offer.reason, json!({}), offer.goal);
    }
    let nearest_threat = state.threats.first().and_then(|t| {
        let p = t["position"].as_array()?;
        Some([
            p.first()?.as_f64()? as f32,
            p.get(1)?.as_f64()? as f32,
            p.get(2)?.as_f64()? as f32,
        ])
    });
    if has_target || gear.hurt_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(15)) {
        let away = nearest_threat.map(|threat| {
            let dx = feet[0] - threat[0];
            let dz = feet[2] - threat[2];
            let len = dx.hypot(dz).max(0.01);
            [
                feet[0] + dx / len * 12.,
                feet[1],
                feet[2] + dz / len * 12.,
            ]
        });
        let refuge = gear.flee_refuge(stream, feet);
        let reason = if refuge.is_some() {
            "Threat or recent damage; take cover in our house"
        } else {
            "Threat or recent damage"
        };
        // Already under cover in the house: fleeing has nowhere better to go.
        if refuge.is_none_or(|home| horizontal(feet, home) > 2.) {
            add("flee", reason, json!({}), refuge.or(away));
        }
    }
    if threat_reach && (has_sword || has_axe) {
        add("fight", "Hostile within attack reach and armed", json!({}), nearest_threat);
    }
    let at_home_doorstep = gear.shelter.as_ref().is_some_and(|site| {
        let center = site.center();
        (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 9.
            && (feet[1] - center[1]).abs() <= 6.
    });
    if natural_near
        && gear.hide.is_none()
        && !at_home_doorstep
        && gear.may_dig_in_at(feet, now)
        && gear.may_dig_in_by_day(feet, now, false)
    {
        add(
            "hide",
            "Natural ground available for a safe dig-in",
            json!({}),
            None,
        );
    }
    if home_dist.is_some_and(|d| d > 3.) {
        add(
            "go_home",
            "Remembered refuge away from current position",
            json!({}),
            state.home,
        );
    }
    let nearest_legal = KNOWN_LEGAL_TREES
        .iter()
        .map(|(_, stand)| *stand)
        .min_by(|a, b| horizontal(feet, *a).total_cmp(&horizontal(feet, *b)));
    // Guarded build cells surround the house; a nearest-tree stand inside
    // that box points at logs the structure guard will never let us cut.
    let in_guarded_house = |p: [f32; 3]| {
        (-113.0..=-90.0).contains(&p[0]) && (-13.0..=7.0).contains(&p[2])
    };
    let tree_goal = state
        .nearest
        .get("trees")
        .copied()
        .filter(|p| !in_guarded_house(*p))
        .or(nearest_legal);
    // Wool for a bed without the wood to finish it. Three planks make the bed;
    // four more make a table when none is close enough to use.
    let bed_wool = !gear.camp.bed_registered
        && gear.camp.bed_cell().is_none()
        && super::count(player, super::crafting::is_bed) == 0
        && super::health::wool_of_one_colour(player) >= 3;
    let has_table = super::count(player, |id| id == "minecraft:crafting_table") > 0
        || gear
            .known_crafting_table(stream, collisions, feet, state.home, now)
            .is_some();
    let boards = super::count(player, super::planks) + super::count(player, super::log) * 4;
    let bed_needs_wood = bed_wool && boards < if has_table { 3 } else { 7 };
    if (state.resources.get("trees").copied().unwrap_or(0) > 0 && (has_axe || !has_sword))
        || gear.surface_reached(now)
        || bed_needs_wood
    {
        add(
            "gather_wood",
            if bed_needs_wood {
                "Wood trip for the bed: the wool is carried and planks are short"
            } else {
                "Tree within scan range or wood trip after reaching the surface"
            },
            json!({}),
            tree_goal,
        );
    }
    if state.resources.get("ore").copied().unwrap_or(0) > 0 {
        add(
            "mine",
            "Ore within scan range",
            json!({}),
            state.nearest.get("ore").copied(),
        );
    } else if !state.stone_cells.is_empty() {
        add(
            "mine",
            "Stone within scan range for cobblestone",
            json!({}),
            state.nearest.get("stone").copied(),
        );
    }
    if gear.route_blocked_hint
        && state.home.is_some_and(|home| feet[1] < home[1] - 4.)
        && state.resources.get("natural_ground").copied().unwrap_or(0) > 0
    {
        add(
            "dig_out",
            "No walkable route; dig a natural staircase to the surface",
            json!({}),
            None,
        );
    }
    if let Some(offer) = gear.craft_offer(stream, collisions, player, feet, state, now) {
        add("craft", offer.reason, json!({"item": offer.item}), offer.goal);
    }
    if natural_near && gear.shelter.is_none() {
        add("build_shelter", "Natural ground and no finished refuge", json!({}), None);
    }
    if let Some(offer) = gear.place_bed_offer(stream, collisions, player, feet, state, now) {
        add("place_bed", offer.reason, json!({}), offer.goal);
    }
    if state.nearest.contains_key("dropped_items")
        && state.resources.get("dropped_items").copied().unwrap_or(0) > 0
    {
        add(
            "collect_drops",
            "Dropped items within range",
            json!({}),
            state.nearest.get("dropped_items").copied(),
        );
    }
    let safe_to_travel = !threat_close && (!dark || state.shelter_closed);
    let after_unreachable = gear.explore_after_unreachable(now);
    // Explore stays admissible whenever a verified goal exists, not only
    // in the 90 s after a route failure. The brain still decides; this
    // adds no priority and forces nothing.
    // Computing a verified goal scans candidates and can run the
    // simulator, so it is cached: recompute at most every ten seconds
    // and only after the player has moved a few blocks.
    let feet_cell = feet.map(|v| v.floor() as i32);
    let verified_goal = match gear.explore_offer_cache.get() {
        Some((at, cell, found))
            if now.saturating_sub(at) < Duration::from_secs(10)
                && (cell[0] - feet_cell[0]).abs() <= 4
                && (cell[1] - feet_cell[1]).abs() <= 4
                && (cell[2] - feet_cell[2]).abs() <= 4 =>
        {
            found
        }
        _ => {
            let found = crate::play::observer::pathfind::explore_pick_goal(
                &crate::play::observer::pathfind::ExploreState::default(),
                &crate::play::observer::pathfind::LiveWorld::open(stream, collisions),
                feet,
            )
            .is_some();
            gear.explore_offer_cache.set(Some((now, feet_cell, found)));
            found
        }
    };
    if safe_to_travel || after_unreachable || verified_goal {
        add(
            "explore",
            if after_unreachable && !safe_to_travel {
                "Recent choice could not reach a target"
            } else if verified_goal && !safe_to_travel {
                "Verified explore goal available"
            } else {
                "Safe to travel to new ground"
            },
            json!({}),
            None,
        );
    }
    if let Some(site) = state
        .home
        .filter(|_| home_dist.is_some_and(|d| d > 4.) && !dark)
    {
        add("follow_route", "Known home site not reached", json!({"site": "home"}), Some(site));
    }
    if gear.refuge_ready(stream, collisions)
        && gear.campaign.monument_total > 0
        && gear.campaign.monument_placed < gear.campaign.monument_total
    {
        add(
            "work_on_monument",
            "Monument plan has remaining blocks",
            json!({}),
            None,
        );
    }
    out
}

fn has_safe_ground(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    exempt: &[[i32; 3]],
) -> bool {
    let cell = feet.map(|v| v.floor() as i32);
    (-2..=2).any(|dx| {
        (-2..=2).any(|dz| {
            let p = [cell[0] + dx, cell[1] - 1, cell[2] + dz];
            terrain::identifier(stream, collisions, p).is_some_and(super::terrain::natural_solid)
                && !exempt.contains(&p)
                && terrain::first_constructed(stream, collisions, p, exempt).is_none()
        })
    })
}

pub(in crate::play) enum GatherStep {
    Ready,
    Travelling,
    DiggingOut,
    Blocked,
    /// End the choice with an honest reason for the brain's progress record.
    BlockedReason(&'static str),
}

/// Result of one tick of authoritative choice execution.
pub(in crate::play) enum MenuOutcome {
    /// The brain choice owned this tick and a terminal decision record is ready.
    Finished(Value),
    /// The brain choice owned this tick and is still in progress.
    Active,
    /// No brain choice is active; local rules may run as mechanics or fallback.
    None,
}

impl Gear {
    pub(in crate::play) fn set_menu_state(&mut self, state: MenuState) {
        self.pathfind.night = state.night || state.storm;
        self.pathfind.health_fraction = state.health.or(self.health_fraction);
        self.menu_state = state;
    }

    /// True when a recent choice ended unreachable, or the active choice has
    /// already run the brain's 90 s no-progress window. Hostiles within 16
    /// blocks otherwise keep explore off the menu, so the brain cannot leave.
    fn explore_after_unreachable(&self, now: Duration) -> bool {
        if self.last_unreachable_failure_at.is_some_and(|at| {
            now.saturating_sub(at) <= UNREACHABLE_EXPLORE_WINDOW
        }) {
            return true;
        }
        self.active_decision.as_ref().is_some_and(|active| {
            now.saturating_sub(active.started_at) >= UNREACHABLE_EXPLORE_WINDOW
        })
    }

    fn note_unreachable_failure(&mut self, reason: &str, now: Duration) {
        if matches!(
            reason,
            "no_reachable_target" | "no_route" | "no_progress" | "pathfind_timeout"
        ) {
            self.last_unreachable_failure_at = Some(now);
        }
    }

    pub(in crate::play) fn home_center(&self) -> Option<[f32; 3]> {
        self.shelter.as_ref().map(|s| s.center())
    }

    pub(in crate::play) fn at_home(&self, feet: [f32; 3]) -> bool {
        self.shelter.as_ref().is_some_and(|s| s.contains(feet))
            || self.home_center().is_some_and(|center| {
                (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 12.
                    && (feet[1] - center[1]).abs() <= 6.
            })
    }

    /// Carry out the brain's choice exactly. No branch here may fall through
    /// to a local rule or swap in another behaviour.
    pub(in crate::play) fn execute_brain_choice(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
        retreat_goal: Option<[f32; 3]>,
        route_blocked: bool,
        sites: &Value,
    ) -> MenuOutcome {
        let Some(active) = self.active_decision.clone() else {
            return MenuOutcome::None;
        };
        let state = self.menu_state.clone();
        let dark = state.night || state.storm;
        let dimension = stream.current_dimension();
        let own_cells = self.own_structure_cells(dimension);
        let choice = active.choice.as_str();
        if matches!(
            choice,
            "go_home" | "explore" | "follow_route" | "gather_wood" | "build_shelter" | "collect_drops"
        ) && choice != "gather_wood"
        {
            self.ensure_escape_route(
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                active.params.get("goal").and_then(|v| v.as_array()).and_then(|a| {
                    Some([
                        a.first()?.as_f64()? as f32,
                        a.get(1)?.as_f64()? as f32,
                        a.get(2)?.as_f64()? as f32,
                    ])
                }),
            );
        }
        if matches!(choice, "eat" | "forage_food" | "hunt_animals") {
            let step = self.execute_food_choice(
                &active,
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
            );
            self.record_brain_execution(choice, now, self.last_tick);
            return match step {
                super::hunt::FoodChoiceStep::Succeeded => {
                    let mut done = active.clone();
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.active_decision = None;
                    MenuOutcome::Finished(record)
                }
                super::hunt::FoodChoiceStep::Active => MenuOutcome::Active,
                super::hunt::FoodChoiceStep::Failed(reason) => {
                    self.finish_decision(reason, now, stream, player, feet)
                }
            };
        }
        let result = match choice {
            "heal" => {
                if self.nourish(stream, collisions, player, feet, now, escaping) {
                    Ok("eating for recovery")
                } else {
                    Err("no_means")
                }
            }
            "rest" => {
                if self.in_closed_refuge || state.shelter_closed {
                    self.goal = Some(feet);
                    self.pursue(Objective::Rest, "Brain choice: rest in own refuge");
                    self.note("Resting in own refuge");
                    Ok("resting in cover")
                } else if self.health_fraction.is_some_and(|h| h < 1.0) {
                    self.goal = Some(feet);
                    self.pursue(Objective::Rest, "Brain choice: rest to recover");
                    self.note("Resting to recover health");
                    Ok("resting to recover")
                } else {
                    Err("no_cover")
                }
            }
            "sleep_in_bed" => match self.execute_sleep_in_bed(
                stream,
                collisions,
                player,
                feet,
                &active,
                route_blocked,
                now,
            ) {
                Ok(true) => Ok("sleep_succeeded"),
                Ok(false) => Ok("sleep_in_progress"),
                Err(reason) => Err(reason),
            },
            "flee" => {
                if feet[1] < 60.
                    && self.try_floor_climb(
                        stream,
                        collisions,
                        feet,
                        now,
                        super::contract_v3::param_position(&active.params)
                            .or(retreat_goal)
                            .unwrap_or([feet[0] - 8., feet[1], feet[2]]),
                    )
                {
                    self.pursue(Objective::Escape, "Brain choice: climb out of the crater");
                    Ok("climbing out of the crater")
                } else if !state.threats.is_empty() || escaping {
                    super::close(player);
                    let away = super::contract_v3::param_position(&active.params)
                        .or_else(|| super::contract_v3::param_direction_goal(&active.params, feet, 12.))
                        .or(retreat_goal);
                    if let Some(away) = away {
                        self.goal = Some(away);
                    }
                    self.pursue(Objective::Escape, "Brain choice: flee");
                    self.note("Brain choice: fleeing");
                    Ok("fleeing")
                } else {
                    Err("no_threat")
                }
            }
            "fight" => {
                let target = super::contract_v3::param_entity_target(&active.params, stream)
                    .or_else(|| {
                        state.threats.first().and_then(|t| t["position"].as_array()).and_then(|a| {
                            Some([
                                a.first()?.as_f64()? as f32,
                                a.get(1)?.as_f64()? as f32,
                                a.get(2)?.as_f64()? as f32,
                            ])
                        })
                    });
                if let Some(threat) = target {
                    super::close(player);
                    let has_hotbar_sword = items(player).any(|(s, id, _)| {
                        s < protocol::HOTBAR_SLOT_COUNT && super::sword(id)
                    });
                    super::select_tool(player, if has_hotbar_sword { "_sword" } else { "_axe" });
                    self.goal = Some(threat);
                    self.pursue(Objective::Defend, "Brain choice: fight");
                    self.note("Brain choice: fighting");
                    Ok("engaging hostile")
                } else {
                    Err("no_target")
                }
            }
            "hide" => {
                if self.dig_in(stream, collisions, player, feet, now, true, true, true) {
                    Ok("dig-in started")
                } else if let Some(reason) = self.dig_refusal {
                    Err(reason)
                } else {
                    Err("no_ground")
                }
            }
            "go_home" => {
                if feet[1] < 60.
                    && self.try_floor_climb(
                        stream,
                        collisions,
                        feet,
                        now,
                        state.home.or_else(|| self.home_center()).unwrap_or(feet),
                    )
                {
                    self.pursue(Objective::SecureShelter, "Brain choice: climb out toward home");
                    Ok("climbing out toward home")
                } else if self.needs_surface_digout(feet, now) {
                    self.dig_out_to_surface(feet, now);
                    self.cut_tunnel_out(stream, collisions, player, feet, now, false);
                    self.pursue(Objective::SecureShelter, "Brain choice: go home via a surface dig-out");
                    Ok("digging out to reach home")
                } else if self.home_adopted_now()
                    && let Some(home) = state.home.or_else(|| self.home_center())
                {
                    // The house center sits behind constructed walls; the
                    // recorded doorway is the opening actually used to leave
                    // and return, so walk to that verified cell instead.
                    let goal = self.home_entrance().unwrap_or(home);
                    // A route that cannot be planned is a real blocker: hand
                    // the failed choice back to the model within seconds
                    // instead of holding the tick until the 150 s timeout
                    // eats the time the model gives to other choices.
                    if self.route_blocked_hint
                        && horizontal(feet, goal) > 2.
                        && now.saturating_sub(active.started_at) >= Duration::from_secs(8)
                    {
                        Err("no_route")
                    } else {
                        super::close(player);
                        self.goal = Some(goal);
                        self.securing_refuge = true;
                        self.pursue(Objective::SecureShelter, "Brain choice: go home to adopted house");
                        self.note("Returning to the adopted house");
                        Ok("heading home")
                    }
                } else if self.build_shelter(stream, collisions, player, feet, now) {
                    self.securing_refuge = true;
                    self.pursue(Objective::SecureShelter, "Brain choice: go home");
                    Ok("heading home")
                } else if self.route_blocked_hint && self.dig_out_to_surface(feet, now) {
                    self.cut_tunnel_out(stream, collisions, player, feet, now, false);
                    self.pursue(Objective::SecureShelter, "Brain choice: go home via a surface dig-out");
                    Ok("digging out to reach home")
                } else {
                    Err("no_route")
                }
            }
            "dig_out" => {
                if self.dig_out_to_surface(feet, now) {
                    self.cut_tunnel_out(stream, collisions, player, feet, now, false);
                    self.pursue(Objective::Escape, "Brain choice: dig out to the surface");
                    Ok("digging out to surface")
                } else {
                    Err("no_dig_out")
                }
            }
            "gather_wood" => {
                if self.needs_surface_digout(feet, now) {
                    self.dig_out_to_surface(feet, now);
                    self.cut_tunnel_out(stream, collisions, player, feet, now, false);
                    self.pursue(Objective::EquipWeapon, "Brain choice: exit shaft before wood");
                    Ok("digging out before wood trip")
                } else {
                super::close(player);
                super::select_tool(player, "_axe");
                match self.gather_wood_step(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked,
                    &state,
                    &own_cells,
                ) {
                    GatherStep::Ready => {
                        self.pursue(Objective::EquipWeapon, "Brain choice: gather wood");
                        Ok("gathering wood")
                    }
                    GatherStep::Travelling => {
                        self.pursue(Objective::EquipWeapon, "Brain choice: travel for wood");
                        Ok("travelling to a legal tree")
                    }
                    GatherStep::DiggingOut => {
                        self.pursue(Objective::Escape, "Brain choice: exit to surface for wood");
                        Ok("digging out to surface")
                    }
                    GatherStep::Blocked => {
                        if self.start_outward_trip(stream, collisions, feet, now) {
                            self.pursue(Objective::EquipWeapon, "Brain choice: walk outward for wood");
                            Ok("walking outward for wood")
                        } else {
                            Err("no_reachable_tree")
                        }
                    }
                    GatherStep::BlockedReason(reason) => Err(reason),
                }
                }
            }
            "mine" => {
                let target = super::contract_v3::param_block_cell(&active.params).or_else(|| {
                    active.pinned_target.filter(|&cell| {
                        terrain::identifier(stream, collisions, cell)
                            .is_some_and(super::terrain::natural_solid)
                    })
                });
                let (pos, cell) = if let Some(cell) = target {
                    let pos = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
                    (pos, cell)
                } else if let Some((pos, cell, _)) = self
                    .reachable_target(stream, collisions, feet, now, &state.ore_cells)
                    .or_else(|| {
                        self.reachable_target(stream, collisions, feet, now, &state.stone_cells)
                    })
                {
                    if let Some(curr) = self.active_decision.as_mut() {
                        curr.pinned_target = Some(cell);
                    }
                    (pos, cell)
                } else {
                    return self.finish_decision("no_reachable_target", now, stream, player, feet);
                };
                {
                    let block_id = terrain::identifier(stream, collisions, cell);
                    if block_id.is_some_and(super::terrain::natural_solid)
                        && terrain::first_constructed(stream, collisions, cell, &own_cells).is_none()
                    {
                        super::close(player);
                        let is_soil = block_id.is_some_and(|id| {
                            matches!(
                                id,
                                "minecraft:dirt"
                                    | "minecraft:grass_block"
                                    | "minecraft:coarse_dirt"
                                    | "minecraft:podzol"
                                    | "minecraft:sand"
                                    | "minecraft:red_sand"
                                    | "minecraft:gravel"
                                    | "minecraft:clay"
                                    | "minecraft:soul_sand"
                                    | "minecraft:soul_soil"
                            )
                        });
                        super::select_tool(player, if is_soil { "_shovel" } else { "_pickaxe" });
                        self.mine = Some(cell);
                        self.mine_exact = true;
                        self.goal = Some(pos);
                        self.pursue(Objective::ImproveTools, "Brain choice: mine ore");
                        self.note("Mining natural ore");
                        Ok("mining")
                    } else {
                        if let Some(curr) = self.active_decision.as_mut() {
                            curr.pinned_target = None;
                        }
                        Err("structure_guard")
                    }
                }
            }
            "craft" => match self.execute_craft_choice(
                stream,
                collisions,
                player,
                feet,
                &active,
                route_blocked,
                now,
            ) {
                Ok(true) => Ok("craft_succeeded"),
                Ok(false) => Ok("craft_in_progress"),
                Err(reason) => Err(reason),
            },
            "build_shelter" => {
                if self.build_shelter(stream, collisions, player, feet, now) {
                    self.pursue(Objective::BuildHome, "Brain choice: build shelter");
                    Ok("building shelter")
                } else {
                    Err("no_ground")
                }
            }
            "place_bed" => match self.execute_place_bed(
                stream,
                collisions,
                player,
                feet,
                &active,
                route_blocked,
                now,
            ) {
                Ok(true) => Ok("place_bed_succeeded"),
                Ok(false) => Ok("place_bed_in_progress"),
                Err(reason) => Err(reason),
            },
            "collect_drops" => {
                if let Some(pos) = super::contract_v3::param_position(&active.params)
                    .or_else(|| state.nearest.get("dropped_items").copied())
                {
                    super::close(player);
                    self.goal = Some(pos);
                    self.pursue(Objective::RecoverItems, "Brain choice: collect dropped items");
                    self.note("Collecting dropped items");
                    Ok("walking to drops")
                } else {
                    Err("no_drops")
                }
            }
            "explore" => {
                if let Some(goal) = super::contract_v3::param_position(&active.params)
                    .or_else(|| super::contract_v3::param_direction_goal(&active.params, feet, 14.))
                    .or_else(|| self.exploration_goal(feet, stream, collisions, &own_cells))
                {
                    super::close(player);
                    self.goal = Some(goal);
                    self.pursue(Objective::Escape, "Brain choice: explore");
                    self.note("Exploring");
                    Ok("exploring")
                } else if self.surface_exit(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    None,
                ) {
                    self.pursue(Objective::Escape, "Brain choice: exit to surface for exploration");
                    Ok("digging out to explore")
                } else {
                    Err("no_route")
                }
            }
            "follow_route" => {
                let site = active.params.get("site").and_then(|v| v.as_str());
                let site_vec = |key: &str| {
                    sites.get(key).and_then(|v| {
                        let a = v.as_array()?;
                        Some([
                            a.first()?.as_f64()? as f32,
                            a.get(1)?.as_f64()? as f32,
                            a.get(2)?.as_f64()? as f32,
                        ])
                    })
                };
                let goal = super::contract_v3::param_position(&active.params).or_else(|| {
                    match site {
                        Some("home") => state.home,
                        Some("spawn") => site_vec("spawn"),
                        Some("exit") => site_vec("exit"),
                        _ => None,
                    }
                });
                if let Some(goal) = goal {
                    super::close(player);
                    self.goal = Some(goal);
                    self.pursue(Objective::Escape, "Brain choice: follow route");
                    self.note("Following route");
                    Ok("route started")
                } else {
                    Err("unknown_site")
                }
            }
            "work_on_monument" => {
                if self.camp_work(stream, collisions, player, feet, now) {
                    self.pursue(Objective::BuildHome, "Brain choice: work on monument");
                    Ok("working on monument")
                } else {
                    Err("no_plan")
                }
            }
            "continue" => {
                self.record_brain_execution(&active.choice, now, self.last_tick);
                return MenuOutcome::None;
            }
            _ => Err("unsupported_choice"),
        };
        let _ = dark;
        let inv = inventory_snapshot(player);
        let item_gained = inv
            .iter()
            .any(|(id, n)| *n > active.before_inventory.get(id).copied().unwrap_or(0));
        let log_total = |map: &BTreeMap<String, u32>| -> u32 {
            map.iter()
                .filter(|(id, _)| {
                    id.ends_with("_log") || id.as_str() == "minecraft:log" || id.as_str() == "minecraft:log2"
                })
                .map(|(_, n)| *n)
                .sum()
        };
        let mined_total = |map: &BTreeMap<String, u32>| -> u32 {
            map.iter()
                .filter(|(id, _)| {
                    let s = id.as_str();
                    s.ends_with("_ore")
                        || s.starts_with("minecraft:raw_")
                        || matches!(
                            s,
                            "minecraft:coal"
                                | "minecraft:diamond"
                                | "minecraft:emerald"
                                | "minecraft:redstone"
                                | "minecraft:lapis_lazuli"
                                | "minecraft:quartz"
                                | "minecraft:cobblestone"
                                | "minecraft:cobbled_deepslate"
                                | "minecraft:stone"
                                | "minecraft:flint"
                                | "minecraft:gravel"
                        )
                })
                .map(|(_, n)| *n)
                .sum()
        };
        let logs_gained = log_total(&inv) > log_total(&active.before_inventory);
        let mined_gained = mined_total(&inv) > mined_total(&active.before_inventory);
        let monument_gained = self.campaign.monument_placed > active.before_monument_placed;
        let hunger_up = active
            .before_hunger
            .zip(state.hunger)
            .is_some_and(|(before, now)| now > before + 0.001);
        let health_up = active
            .before_health
            .zip(self.health_fraction)
            .is_some_and(|(before, now)| now > before + 0.001);
        let moved = horizontal(active.started_feet, feet);
        let completing: Result<bool, String> = match result {
            Ok(reason) => Ok(match choice {
                "heal" => health_up || hunger_up,
                "collect_drops" => item_gained,
                "gather_wood" => logs_gained,
                "dig_out" => self.surface_reached(now),
                "mine" => mined_gained,
                "craft" => reason == "craft_succeeded",
                "sleep_in_bed" => reason == "sleep_succeeded",
                    "hide" => self.hide.is_some() && (self.hide_at_floor || self.hide_cuts.len() >= 3),
                "go_home" => {
                    let entrance = self.home_entrance();
                    state.home.is_some_and(|home| horizontal(feet, home) <= 2.)
                        || entrance.is_some_and(|door| horizontal(feet, door) <= 2.)
                },
                "follow_route" => {
                    let target = match active.params.get("site").and_then(|v| v.as_str()) {
                        Some("home") => state.home,
                        Some("spawn") => sites.get("spawn").and_then(|v| {
                            let a = v.as_array()?;
                            Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32, a.get(2)?.as_f64()? as f32])
                        }),
                        Some("exit") => sites.get("exit").and_then(|v| {
                            let a = v.as_array()?;
                            Some([a.first()?.as_f64()? as f32, a.get(1)?.as_f64()? as f32, a.get(2)?.as_f64()? as f32])
                        }),
                        _ => None,
                    };
                    target.is_some_and(|goal| horizontal(feet, goal) <= 2.)
                }
                "explore" => moved >= 18.,
                "flee" => {
                    let sheltered = self
                        .flee_refuge(stream, feet)
                        .is_some_and(|home| horizontal(feet, home) <= 2.);
                    let outran = moved >= 8.
                        && state
                            .threats
                            .first()
                            .and_then(|t| t["distance"].as_f64())
                            .is_some_and(|d| d > 16.);
                    sheltered || outran
                }
                "rest" => self.in_closed_refuge || state.shelter_closed || health_up,
                "fight" => state.threats.is_empty(),
                "build_shelter" => self.in_closed_refuge,
                "place_bed" => reason == "place_bed_succeeded",
                "work_on_monument" => monument_gained,
                _ => false,
            }),
            Err(reason) => Err(reason.to_owned()),
        };
        self.record_brain_execution(choice, now, self.last_tick);
        match completing {
            Ok(true) => {
                let mut done = active.clone();
                done.succeeded = true;
                let record = self.decision_record(&done, "succeeded", None, player);
                self.active_decision = None;
                MenuOutcome::Finished(record)
            }
            Ok(false) => MenuOutcome::Active,
            Err(reason) => self.finish_decision(&reason, now, stream, player, feet),
        }
    }

    /// Carry out a brain `gather_wood` choice by picking the nearest trunk
    /// whose log blocks can be reached with line of sight from the current
    /// position or a nearby standing cell, then aiming and swinging at that
    /// log through the existing mining drive. Never cuts a log that is part
    /// of or touches another player's build.
    pub(super) fn gather_wood_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
        state: &MenuState,
        own_cells: &[[i32; 3]],
    ) -> GatherStep {
        use sim::CollisionWorld;
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let costs = route_costs(stream, collisions, feet);
        if let Some(step) =
            self.wood_route_step(stream, collisions, feet, now, state, route_blocked)
        {
            return step;
        }
        let mut standing: Vec<([f32; 3], f32)> = vec![(feet, 0.)];
        for (cell, &cost) in &costs {
            if (cell[1] as f32 - feet[1]).abs() <= 4. {
                standing.push(([
                    cell[0] as f32 + 0.5,
                    cell[1] as f32,
                    cell[2] as f32 + 0.5,
                ], cost));
            }
        }
        // Decoded unguarded rim stands are outside the crater walking graph,
        // so route_costs never reaches them. Add the final leg explicitly
        // once the trip is close: LOS from that stand is what starts the cut.
        for (trunk, stand) in KNOWN_LEGAL_TREES {
            let trunk_pos = [
                trunk[0] as f32 + 0.5,
                trunk[1] as f32,
                trunk[2] as f32 + 0.5,
            ];
            if horizontal(feet, trunk_pos) <= 16. {
                standing.push((stand, horizontal(feet, stand)));
            }
        }
        let los = |pos: [f32; 3], log: [i32; 3]| -> Option<(bool, picker_capture::LosReason, Option<[i32; 3]>)> {
            let eye = [pos[0], pos[1] + 1.62, pos[2]];
            let aim = super::terrain::block_center(&world, log);
            let dx = aim[0] - eye[0];
            let dy = aim[1] - eye[1];
            let dz = aim[2] - eye[2];
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
            if dist > GATHER_REACH {
                return Some((false, picker_capture::LosReason::TooFar, None));
            }
            let dir = [dx / dist.max(0.01), dy / dist.max(0.01), dz / dist.max(0.01)];
            let hit = match world
                .block_interaction_ray_current(
                    sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                    sim::Vec3::new(dir[0].into(), dir[1].into(), dir[2].into()),
                    f64::from(GATHER_REACH) + 0.5,
                )
                .ok()
                .flatten()
            {
                Some(hit) => hit,
                None => return Some((false, picker_capture::LosReason::RayFailed, None)),
            };
            if hit.block_pos == log {
                Some((true, picker_capture::LosReason::Exact, None))
            } else if terrain::identifier(stream, collisions, hit.block_pos)
                .is_some_and(|id| id.ends_with("_leaves"))
                && (hit.block_pos[0] - log[0]).abs() <= 2
                && (hit.block_pos[2] - log[2]).abs() <= 2
            {
                Some((false, picker_capture::LosReason::Leaf, Some(hit.block_pos)))
            } else {
                Some((false, picker_capture::LosReason::HitOther, Some(hit.block_pos)))
            }
        };
        // While the crater landing is occupied the south drop is held, so a
        // wood trip must either take a rim-height route to a legal tree or
        // end quickly with a real blocked reason. Flipping between the
        // ledge and picker phases for five minutes is neither.
        let threat_positions = |point: [f32; 3], radius: f32, vertical: f32| -> usize {
            state
                .threats
                .iter()
                .filter_map(|t| {
                    let pos = t["position"].as_array()?;
                    Some([
                        pos.first()?.as_f64()? as f32,
                        pos.get(1)?.as_f64()? as f32,
                        pos.get(2)?.as_f64()? as f32,
                    ])
                })
                .filter(|p| {
                    (p[1] - point[1]).abs() <= vertical
                        && (p[0] - point[0]).hypot(p[2] - point[2]) <= radius
                })
                .count()
        };
        let rim_held = feet[1] >= 61.
            && (threat_positions(SOUTH_LANDING, WOOD_LEDGE_CLEARANCE, 6.) > 0
                || threat_positions(feet, THREAT_HOLD_RADIUS, 6.) >= 3
                || state
                    .threats
                    .first()
                    .and_then(|t| t["distance"].as_f64())
                    .is_some_and(|d| d <= 8.));
        if rim_held && self.wood_trip_active() {
            self.wood_landing_hold.get_or_insert(now);
        } else {
            self.wood_landing_hold = None;
        }
        // Starting below the rim: plan a climb-out to rim height and then
        // on to a rim-height trunk over the live loaded chunks, with the
        // same natural-only cut budget and structure guard as the rim
        // planner. Pit cells are avoided after the first leg.
        if feet[1] < 60. && !self.wood_rim_route {
            let mut trunks = state
                .tree_cells
                .iter()
                .copied()
                .chain(KNOWN_LEGAL_TREES.iter().map(|(base, _)| *base))
                .filter(|cell| {
                    cell[1] >= 66
                        && !terrain::constructed_near(stream, collisions, *cell, 3)
                        && !terrain::threatens_structure(stream, collisions, *cell, own_cells)
                })
                .collect::<Vec<_>>();
            trunks.sort_by(|a, b| {
                let effort = |cell: &[i32; 3]| {
                    horizontal(feet, [
                        cell[0] as f32 + 0.5,
                        cell[1] as f32,
                        cell[2] as f32 + 0.5,
                    ])
                };
                effort(a).total_cmp(&effort(b))
            });
            trunks.dedup();
            for trunk in trunks.into_iter().take(6) {
                let aim = [trunk[0] as f32 + 0.5, trunk[1] as f32, trunk[2] as f32 + 0.5];
                let reached = |pos: [f32; 3]| {
                    pos[1] >= 62.
                        && horizontal(pos, aim) <= 4.
                        && (pos[1] - aim[1]).abs() <= 4.
                };
                let Some((chain, _)) =
                    super::super::observer::navigation::plan_rim_route(
                        stream, collisions, feet, reached,
                    )
                else {
                    continue;
                };
                if chain.len() >= 2 {
                    self.wood_route = chain;
                    self.wood_rim_route = true;
                    self.wood_leg_anchor = None;
                    self.wood_trip = Some((
                        aim,
                        self.wood_route.last().copied().unwrap_or(aim),
                        now,
                    ));
                    self.tree = None;
                    self.mine = None;
                    self.goal = self.wood_route.first().copied();
                    self.note("Gathering: climbing out to a rim tree");
                    return GatherStep::Travelling;
                }
            }
            if self.minimum_escape_mine.is_none()
                && self.arm_minimum_escape(stream, collisions, feet)
            {
                return GatherStep::Travelling;
            }
        }
        // An already armed rim tree must keep its work goal on every tick:
        // set_work_goal receives None whenever the hold block is skipped,
        // and the observer then follows a stale Explorer route at 0 m.
        if self.wood_landing_hold.is_some()
            && self.tree.is_some()
            && let Some((_, leg, at)) = self.wood_trip
            && now.saturating_sub(at) < WOOD_TRIP_TIMEOUT
        {
            self.goal = Some(leg);
            self.note("Gathering: taking a rim route to a legal tree");
            return GatherStep::Travelling;
        }
        if let Some(since) = self.wood_landing_hold.filter(|_| self.tree.is_none()) {
            // A committed rim chain must not be re-armed every tick: that
            // reset the waypoints to the doorway and the player paced there.
            if self.wood_rim_route
                && let Some(&wp) = self.wood_route.first()
            {
                self.goal = Some(wp);
                self.note("Gathering: taking a rim route to a legal tree");
                return GatherStep::Travelling;
            }
            // The leg planner's own reachable standing cells are the honest
            // rim-height route: a single passage check across a 14 m leg
            // always failed on swept terrain between the ends. Find a
            // reachable cell with real line of sight to one of the reported
            // trees, so the trip can walk and cut without the crater drop.
            let reachable: Vec<([f32; 3], f32)> = costs
                .iter()
                .map(|(cell, &cost)| {
                    (
                        [
                            cell[0] as f32 + 0.5,
                            cell[1] as f32,
                            cell[2] as f32 + 0.5,
                        ],
                        cost,
                    )
                })
                .collect();
            let trees = state
                .tree_cells
                .iter()
                .copied()
                .chain(KNOWN_LEGAL_TREES.iter().map(|(base, _)| *base))
                .collect::<Vec<_>>();
            let mut best: Option<(f32, [f32; 3], [i32; 3], bool, [i32; 3])> = None;
            let mut rejections = Vec::new();
            for trunk in trees {
                if super::terrain::constructed_near(stream, collisions, trunk, 3)
                    || super::terrain::threatens_structure(stream, collisions, trunk, own_cells)
                {
                    rejections.push((trunk, "structure_guard"));
                    continue;
                }
                let logs = (-1..=5)
                    .map(|dy| [trunk[0], trunk[1] + dy, trunk[2]])
                    .filter(|cell| {
                        super::terrain::identifier(stream, collisions, *cell)
                            .is_some_and(super::log)
                            && !super::terrain::constructed_near(stream, collisions, *cell, 3)
                    })
                    .collect::<Vec<_>>();
                if logs.is_empty() {
                    rejections.push((trunk, "no_logs"));
                    continue;
                }
                let mut closest: Option<(f32, [f32; 3], [i32; 3], bool)> = None;
                for &(pos, cost) in &reachable {
                    for &log in &logs {
                        if let Some((exact, reason, _)) = los(pos, log)
                            && (reason == picker_capture::LosReason::Exact
                                || reason == picker_capture::LosReason::Leaf)
                        {
                            let total = cost
                                + horizontal(pos, [
                                    log[0] as f32 + 0.5,
                                    log[1] as f32,
                                    log[2] as f32 + 0.5,
                                ]) * 0.1;
                            if closest.is_none_or(|(c, _, _, _)| total < c) {
                                closest = Some((total, pos, log, exact));
                            }
                        }
                    }
                }
                match closest {
                    Some((total, pos, log, exact))
                        if best.is_none_or(|(b, _, _, _, _)| total < b) =>
                    {
                        best = Some((total, pos, log, exact, trunk));
                    }
                    _ => rejections.push((trunk, "no_los_from_reachable")),
                }
            }
            if now.saturating_sub(since) < Duration::from_secs(10)
                && let Some((_, pos, log, exact, trunk)) = best
            {
                self.wood_route.clear();
                self.wood_rim_route = false;
                self.wood_leg_anchor = None;
                self.wood_trip = Some((
                    [trunk[0] as f32, trunk[1] as f32, trunk[2] as f32],
                    pos,
                    now,
                ));
                self.tree = Some(trunk);
                self.tree_since = now;
                self.tree_anchor = feet;
                self.tree_travel = 0.;
                self.tree_start_distance = horizontal(feet, pos);
                self.tree_near_since = None;
                self.mine = Some(log);
                self.mine_exact = exact;
                self.goal = Some(pos);
                self.note("Gathering: taking a rim route to a legal tree");
                tracing::info!(?trunk, ?log, ?pos, "Gathering rim tree route");
                return GatherStep::Travelling;
            }
            // The landing hold persists in daylight, so "travel for wood"
            // needs a way out of the reachable pocket that does not descend
            // into the crater. Plan over the live loaded world with a bounded
            // 48-block search: natural walking first, natural-only cut steps
            // to climb out, structure guard on every cell.
            if now.saturating_sub(since) < Duration::from_secs(10) && !self.wood_rim_route {
                let mut rim_trunks = state
                    .tree_cells
                    .iter()
                    .copied()
                    .chain(KNOWN_LEGAL_TREES.iter().map(|(base, _)| *base))
                    .filter(|cell| {
                        cell[1] >= 66
                            && !terrain::constructed_near(stream, collisions, *cell, 3)
                            && !terrain::threatens_structure(stream, collisions, *cell, own_cells)
                    })
                    .collect::<Vec<_>>();
                rim_trunks.sort_by(|a, b| {
                    let effort = |cell: &[i32; 3]| {
                        horizontal(feet, [
                            cell[0] as f32 + 0.5,
                            cell[1] as f32,
                            cell[2] as f32 + 0.5,
                        ])
                    };
                    effort(a).total_cmp(&effort(b))
                });
                rim_trunks.dedup();
                for trunk in rim_trunks.into_iter().take(6) {
                    let aim = [trunk[0] as f32 + 0.5, trunk[1] as f32, trunk[2] as f32 + 0.5];
                    let reached = |pos: [f32; 3]| {
                        horizontal(pos, aim) <= 4.
                            && (pos[1] - aim[1]).abs() <= 4.
                    };
                    let Some((chain, digs)) =
                        super::super::observer::navigation::plan_rim_route(
                            stream, collisions, feet, reached,
                        )
                    else {
                        continue;
                    };
                    if chain.len() >= 2 {
                        self.wood_route = chain;
                        self.wood_rim_route = true;
                        self.wood_leg_anchor = None;
                        self.wood_trip = Some((
                            aim,
                            self.wood_route.last().copied().unwrap_or(aim),
                            now,
                        ));
                        self.tree = None;
                        self.mine = None;
                        self.goal = self.wood_route.first().copied();
                        self.note("Gathering: taking a rim route to a legal tree");
                        tracing::info!(
                            ?trunk,
                            legs = self.wood_route.len(),
                            digs,
                            "Gathering rim route planned"
                        );
                        return GatherStep::Travelling;
                    }
                }
            }
            tracing::info!(
                ?rejections,
                reachable = reachable.len(),
                trees = state.tree_cells.len(),
                "Gathering rim trees rejected"
            );
            self.wood_landing_hold = None;
            self.wood_route.clear();
            self.wood_rim_route = false;
            self.wood_leg_anchor = None;
            self.wood_trip = None;
            return GatherStep::BlockedReason("landing_occupied");
        }
        let mut trunks = state.tree_cells.clone();
        if trunks.is_empty() {
            trunks = super::terrain::tree_cells(stream, collisions, feet, &self.rejected, 32);
        }
        if trunks.is_empty()
            && let Some(cell) = super::terrain::tree(stream, collisions, feet, &self.rejected, own_cells)
        {
            trunks.push(cell);
        }
        trunks.sort_by(|a, b| {
            let da = horizontal(feet, [a[0] as f32 + 0.5, a[1] as f32, a[2] as f32 + 0.5])
                + (a[1] as f32 - feet[1]).abs() * 2.;
            let db = horizontal(feet, [b[0] as f32 + 0.5, b[1] as f32, b[2] as f32 + 0.5])
                + (b[1] as f32 - feet[1]).abs() * 2.;
            da.total_cmp(&db)
        });
        if route_blocked
            && now.saturating_sub(self.tree_since) >= Duration::from_secs(6)
            && let Some(cell) = self.tree
        {
            self.mark_unreachable(cell, now);
            self.rejected.push((cell, now + Duration::from_secs(90)));
            self.tree = None;
            tracing::info!(?cell, "Gathering marked unreachable trunk; switching tree");
        }
        let mut capture = picker_capture::Capture::default();
        capture.trunks = trunks.clone();
        for trunk in trunks {
            let known_trunk = KNOWN_LEGAL_TREES
                .iter()
                .any(|(base, _)| (base[0] - trunk[0]).abs() <= 4 && (base[2] - trunk[2]).abs() <= 4);
            if !known_trunk
                && self.unreachable_targets.iter().any(|(c, until)| *until > now && *c == trunk)
            {
                capture.guard_skips.push((trunk, "unreachable"));
                continue;
            }
            if terrain::constructed_near(stream, collisions, trunk, 3)
                || terrain::threatens_structure(stream, collisions, trunk, own_cells)
            {
                capture.guard_skips.push((trunk, "structure_guard"));
                continue;
            }
            let mut logs = Vec::new();
            for dy in -1..=5 {
                let cell = [trunk[0], trunk[1] + dy, trunk[2]];
                if terrain::identifier(stream, collisions, cell).is_some_and(super::log)
                    && !terrain::constructed_near(stream, collisions, cell, 3)
                {
                    logs.push(cell);
                }
            }
            if logs.is_empty() {
                capture.no_logs.push(trunk);
                continue;
            }
            let mut best: Option<(f32, [f32; 3], [i32; 3], bool)> = None;
            for &(pos, cost) in &standing {
                for &log in &logs {
                    if let Some((exact, reason, hit)) = los(pos, log) {
                        if reason != picker_capture::LosReason::Exact
                            && reason != picker_capture::LosReason::Leaf
                        {
                            capture.reject(picker_capture::StandRejection {
                                trunk, stand: pos, log, reason, hit,
                            });
                            continue;
                        }
                        let total = cost + horizontal(pos, [
                            log[0] as f32 + 0.5, log[1] as f32, log[2] as f32 + 0.5,
                        ]) * 0.1;
                        if best.as_ref().is_none_or(|(b, _, _, _)| total < *b) {
                            best = Some((total, pos, log, exact));
                        }
                    }
                }
            }
            if best.is_none() {
                for (&cell, &cost) in &costs {
                    if (cell[0] - trunk[0]).abs() > GATHER_STAND_RADIUS
                        || (cell[2] - trunk[2]).abs() > GATHER_STAND_RADIUS
                        || (cell[1] - trunk[1]).abs() > 4
                    {
                        continue;
                    }
                    let pos = [
                        cell[0] as f32 + 0.5,
                        cell[1] as f32,
                        cell[2] as f32 + 0.5,
                    ];
                    if horizontal(feet, pos) > 28. {
                        continue;
                    }
                    for &log in &logs {
                        if let Some((exact, reason, hit)) = los(pos, log) {
                            if reason != picker_capture::LosReason::Exact
                                && reason != picker_capture::LosReason::Leaf
                            {
                                capture.reject(picker_capture::StandRejection {
                                    trunk, stand: pos, log, reason, hit,
                                });
                                continue;
                            }
                            let total = cost;
                            if best.as_ref().is_none_or(|(b, _, _, _)| total < *b) {
                                best = Some((total, pos, log, exact));
                            }
                        }
                    }
                }
            }
            if let Some((_, pos, log, exact)) = best {
                self.wood_trip = None;
                self.wood_route.clear();
                self.wood_rim_route = false;
                self.wood_leg_anchor = None;
                self.tree = Some(trunk);
                self.tree_since = now;
                self.tree_anchor = feet;
                self.tree_travel = 0.;
                self.tree_start_distance = horizontal(feet, pos);
                self.tree_near_since = None;
                self.mine = Some(log);
                self.mine_exact = exact;
                self.goal = if horizontal(feet, pos) > 0.7 {
                    Some(pos)
                } else {
                    None
                };
                return GatherStep::Ready;
            }
            self.mark_unreachable(trunk, now);
        }
        let far = far_legal_trunks(
            stream,
            collisions,
            feet,
            state,
            &self.rejected,
            &self.unreachable_targets,
            now,
        );
        let exit_goal = far
            .first()
            .map(|c| [c[0] as f32 + 0.5, c[1] as f32, c[2] as f32 + 0.5])
            .or(state.nearest.get("trees").copied());
        // A trip leg is only useful from a surface the movement planner can
        // start on. In a hide or a dug shaft the leg stays "planning route"
        // for the whole choice, so dig out first using the escape rules.
        let standing_here = super::super::observer::navigation::standing_with_drop(
            &world,
            feet[0],
            feet[2],
            feet[1],
            super::super::observer::navigation::PLANNED_DROP,
        );
        if !standing_here.is_some_and(|p| (p[1] - feet[1]).abs() <= 0.3) {
            self.wood_trip = None;
            return self.trip_failure(
                stream, collisions, player, feet, now, exit_goal,
                costs.len(), standing.len(), &capture,
            );
        }
        // No tree in reach: walk out past the guarded build toward the
        // recorded open-ground exit and look again from there. Legs and
        // re-planning are handled by the wood_trip state below.
        let outward_exit = self
            .recorded_exit
            .or_else(|| {
                self.safe_exit
                    .filter(|(dim, _)| *dim == stream.current_dimension())
                    .map(|(_, p)| p)
            })
            .filter(|p| horizontal(feet, *p) > 16.);
        // A stand behind a guarded wall or an ungrounded gap stalls at a
        // fixed distance no matter how long the trip runs. Give up on that
        // stand so the next leg heads for the other legal tree instead of
        // walking back into the same wall every few seconds.
        if let Some((target, _, started)) = self.wood_trip {
            let distance = horizontal(feet, target);
            if distance < self.wood_trip_best - 0.5 {
                self.wood_trip_best = distance;
            }
            let known_stand = KNOWN_LEGAL_TREES
                .iter()
                .any(|(_, stand)| horizontal(*stand, target) <= 0.1);
            if known_stand
                && now.saturating_sub(started) >= Duration::from_secs(18)
                && distance >= self.wood_trip_best - 1.5
                && distance > 4.
            {
                self.mark_wood_stand_blocked(target, now);
                self.note("Gathering: trying another legal tree");
            }
        }
        // Hold a committed trip target even once the player is within 16
        // blocks of it: re-picking a different destination each tick changes
        // work_goal by more than a block and clears the observer's route.
        let committed_outward = self
            .wood_trip
            .as_ref()
            .map(|(target, _, _)| *target)
            .filter(|target| horizontal(feet, *target) > 2.);
        let known_target = KNOWN_LEGAL_TREES
            .iter()
            .map(|(_, stand)| *stand)
            .filter(|stand| {
                !self.wood_stand_blocked(*stand, now)
                    && {
                        let cell = stand.map(|v| v.floor() as i32);
                        let support = [cell[0], cell[1] - 1, cell[2]];
                        terrain::identifier(stream, collisions, support)
                            .is_some_and(terrain::natural_solid)
                            && !terrain::constructed_near(stream, collisions, cell, 3)
                            && !terrain::threatens_structure(stream, collisions, cell, &[])
                    }
            })
            .min_by(|a, b| {
                let effort = |stand: &[f32; 3]| {
                    horizontal(feet, *stand) + 2. * (stand[1] - feet[1]).abs()
                };
                effort(a).total_cmp(&effort(b))
            });
        let destination = committed_outward
            .or(known_target)
            .or_else(|| far.first().map(|t| [t[0] as f32 + 0.5, t[1] as f32, t[2] as f32 + 0.5]))
            .or(outward_exit)
            .or_else(|| natural_ground_goal(stream, collisions, feet, &self.rejected, now));
        if let Some(goal) = destination {
            if self.home_adopted
                && !self.home_revoked
                && self.shelter.as_ref().is_some_and(|site| site.contains(feet))
                && let Some(exit) = self.home_exit(stream, collisions, feet)
                && horizontal(feet, exit) > 4.
                && !(exit[0] >= -113.0 && exit[0] <= -90.0
                    && exit[2] >= -13.0 && exit[2] <= 7.0)
            {
                self.wood_trip = Some((exit, exit, now));
                self.goal = Some(exit);
                self.note("Gathering: leaving home through the opening");
                return GatherStep::Travelling;
            }
            // No walking route to a decoded rim stand: cut a natural-ground
            // staircase up to it through guard-0 cells only. The stand sits
            // about three blocks above the crater floor and the planner's
            // 1-block step / jump rules cannot climb it in one route.
            if route_blocked
                && KNOWN_LEGAL_TREES
                    .iter()
                    .any(|(_, stand)| horizontal(*stand, goal) <= 0.1)
                && horizontal(feet, goal) <= 16.
            {
                self.arm_stair_toward(goal, feet, now);
                if self.cut_tunnel_out(stream, collisions, player, feet, now, false) {
                    self.note("Gathering: cutting a natural stair to the legal tree");
                    return GatherStep::DiggingOut;
                }
            }
            let held = self.wood_trip.filter(|(target, leg, at)| {
                horizontal(*target, goal) <= 2.
                    && now.saturating_sub(*at) < WOOD_TRIP_TIMEOUT
                    && horizontal(feet, *leg) > 2.
                    && horizontal(*leg, *target) + 8. <= horizontal(feet, *target)
            });
            let leg = match held {
                Some((_, leg, _)) => leg,
                None => {
                    let known_stand = KNOWN_LEGAL_TREES
                        .iter()
                        .any(|(_, stand)| horizontal(*stand, goal) <= 0.1);
                    let leg = if known_stand {
                        known_surface_leg(stream, collisions, feet, goal)
                            .or_else(|| wood_trip_leg(stream, collisions, feet, goal, &self.rejected, now))
                    } else {
                        wood_trip_leg(stream, collisions, feet, goal, &self.rejected, now)
                    };
                    match leg {
                        Some(leg) => leg,
                        None => {
                            self.rejected.push((
                                goal.map(|v| v.floor() as i32),
                                now + Duration::from_secs(90),
                            ));
                            self.wood_trip = None;
                            return self.trip_failure(
                                stream, collisions, player, feet, now, exit_goal,
                                costs.len(), standing.len(), &capture,
                            );
                        }
                    }
                }
            };
            let trip_start = self
                .wood_trip
                .as_ref()
                .filter(|(target, _, _)| horizontal(*target, goal) <= 2.)
                .map(|(_, _, at)| *at)
                .unwrap_or(now);
            self.wood_trip = Some((goal, leg, trip_start));
            if trip_start == now {
                self.wood_trip_best = horizontal(feet, goal);
            }
            self.tree = None;
            self.mine = None;
            self.goal = Some(leg);
            self.note("Gathering: travelling toward a legal tree");
            return GatherStep::Travelling;
        }
        self.wood_trip = None;
        self.trip_failure(
            stream, collisions, player, feet, now, exit_goal,
            costs.len(), standing.len(), &capture,
        )
    }

    /// Walk the verified crater route to a guard-0 tree: first the open south
    /// ledge's 6-block natural drop (only at health >= 0.6 with no threat
    /// closing), then the decoded leg waypoints up the crater rim. The way
    /// back is the same ledge via go_home with dig_out; the staircase cuts
    /// natural ground only. Never breaks a placed block.
    fn wood_route_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        state: &MenuState,
        route_blocked: bool,
    ) -> Option<GatherStep> {
        // A rim waypoint with no real descent can hold the trip forever:
        // route searches still return one pacing step, so route_blocked
        // never fires. Release the chain after 30 s on the same waypoint
        // and let the picker choose another move.
        if let Some(&wp) = self.wood_route.first() {
            match self.wood_leg_anchor {
                Some((anchored, since)) if horizontal(anchored, wp) <= 0.1 => {
                    if now.saturating_sub(since) > Duration::from_secs(30) {
                        self.wood_route.clear();
                        self.wood_rim_route = false;
                        self.wood_trip = None;
                        self.wood_leg_anchor = None;
                        return None;
                    }
                }
                _ => self.wood_leg_anchor = Some((wp, now)),
            }
        }
        // A waypoint with no route is a dead end, not a reason to pin the
        // trip to the same rim cell. Drop the committed chain and let the
        // picker or its natural-stair fallback choose the next move.
        if route_blocked && !self.wood_route.is_empty() && !self.wood_rim_route {
            // On the house platform the blocked leg is the crater route
            // below the 6-block south drop. Take that drop first: the
            // checked edge step is driven directly, not route-planned.
            if (62.0..=66.0).contains(&feet[1])
                && self.wood_landing_hold.is_none()
                && self.commit_wood_ledge_exit(feet, now, SOUTH_EDGE_STEP, SOUTH_LANDING)
            {
                return Some(GatherStep::Travelling);
            }
            self.wood_route.clear();
            self.wood_rim_route = false;
            self.wood_trip = None;
            self.wood_leg_anchor = None;
            return None;
        }
        // A carved natural staircase can leave the player above the house
        // platform. The south-ledge leg only makes sense down on that
        // platform: from the rim the 6-block drop is far below and the
        // planner cannot descend to it in one route. Walk the staircase
        // back down in bounded 3-block steps before arming the drop.
        if feet[1] > 66. && self.wood_trip_active() {
            if self.wood_route.is_empty() {
                self.wood_route = wood_descent_waypoints(feet);
                let (_, stand) = KNOWN_LEGAL_TREES[0];
                self.wood_route.extend(wood_route_legs(stand));
                self.wood_trip = Some((stand, stand, now));
                self.wood_trip_best = horizontal(feet, stand);
            }
            while self
                .wood_route
                .first()
                .is_some_and(|wp| horizontal(feet, *wp) <= 2.5 && (feet[1] - wp[1]).abs() <= 1.5)
            {
                self.wood_route.remove(0);
            }
            if let Some(&wp) = self.wood_route.first() {
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let goal = super::super::observer::navigation::standing_with_drop(
                    &world,
                    wp[0],
                    wp[2],
                    wp[1],
                    super::super::observer::navigation::PLANNED_DROP,
                )
                .unwrap_or(wp);
                self.goal = Some(goal);
                self.note("Gathering: descending the carved stair to the crater");
                return Some(GatherStep::Travelling);
            }
        }
        let inside_house = (62.0..=66.0).contains(&feet[1])
            && (-113.0..=-90.0).contains(&feet[0])
            && (-13.0..=7.0).contains(&feet[2]);
        let threat_positions = |point: [f32; 3], radius: f32, vertical: f32| -> usize {
            state
                .threats
                .iter()
                .filter_map(|t| {
                    let pos = t["position"].as_array()?;
                    Some([
                        pos.first()?.as_f64()? as f32,
                        pos.get(1)?.as_f64()? as f32,
                        pos.get(2)?.as_f64()? as f32,
                    ])
                })
                .filter(|p| {
                    (p[1] - point[1]).abs() <= vertical
                        && (p[0] - point[0]).hypot(p[2] - point[2]) <= radius
                })
                .count()
        };
        let close_landing = threat_positions(SOUTH_LANDING, WOOD_LEDGE_CLEARANCE, 6.);
        let close_rim = threat_positions(feet, THREAT_HOLD_RADIUS, 6.);
        let danger = close_landing > 0
            || state
                .threats
                .first()
                .and_then(|t| t["distance"].as_f64())
                .is_some_and(|d| d <= 8.);
        let healthy = self.health_fraction.is_none_or(|h| h >= 0.6);
        // A mob horde gathering on the rim above the crater can shoot or climb
        // onto the wood drop even while the landing itself looks clear. Hold
        // the committed trip on the house side instead of walking into it.
        let rim_unsafe = feet[1] >= 61. && (danger || close_rim >= 3);
        if inside_house && healthy && !state.in_combat && !rim_unsafe {
            if self.wood_route.is_empty() {
                let (_, stand) = KNOWN_LEGAL_TREES[0];
                self.wood_route = wood_route_legs(stand);
                self.wood_trip = Some((stand, SOUTH_LANDING, now));
                self.wood_trip_best = horizontal(feet, stand);
            }
            // The 6-block drop is a fall, not a planned route. Commit the
            // checked edge step so the observer walks off the ledge; after
            // landing, the waypoint chain below leads to the guard-0 tree.
            if self.commit_wood_ledge_exit(feet, now, SOUTH_EDGE_STEP, SOUTH_LANDING) {
                return Some(GatherStep::Travelling);
            }
            self.goal = Some(SOUTH_LEDGE);
            self.note("Gathering: leaving the house by the south ledge");
            return Some(GatherStep::Travelling);
        }
        if self.wood_route.is_empty() {
            return None;
        }
        while self
            .wood_route
            .first()
            .is_some_and(|wp| horizontal(feet, *wp) <= 2.5 && (feet[1] - wp[1]).abs() <= 1.5)
        {
            self.wood_route.remove(0);
        }
        if let Some(&wp) = self.wood_route.first() {
            if rim_unsafe && !self.wood_rim_route {
                return None;
            }
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let goal = super::super::observer::navigation::standing_with_drop(
                &world,
                wp[0],
                wp[2],
                wp[1],
                super::super::observer::navigation::PLANNED_DROP,
            )
            .unwrap_or(wp);
            self.goal = Some(goal);
            self.note("Gathering: following the crater route to a legal tree");
            return Some(GatherStep::Travelling);
        }
        None
    }

    /// Last resort while trapped inside a player-made basin with no walking,
    /// swimming or natural-dig exit: break the fewest placed blocks needed.
    /// Logs one minimum_escape reason and one event per broken block.
    fn arm_minimum_escape(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let mut best: Option<(usize, [i32; 3], String)> = None;
        for dx in -2..=2_i32 {
            for dz in -2..=2_i32 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                for dy in -1..=3_i32 {
                    let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                    let Some(id) = terrain::identifier(stream, collisions, cell) else {
                        continue;
                    };
                    if !terrain::is_constructed(id) || id.contains("chest") || id.contains("barrel") {
                        continue;
                    }
                    let neighbours = [
                        [cell[0] + 1, cell[1], cell[2]],
                        [cell[0] - 1, cell[1], cell[2]],
                        [cell[0], cell[1] + 1, cell[2]],
                        [cell[0], cell[1], cell[2] + 1],
                        [cell[0], cell[1], cell[2] - 1],
                    ]
                    .iter()
                    .filter(|p| {
                        terrain::identifier(stream, collisions, **p)
                            .is_some_and(terrain::is_constructed)
                    })
                    .count();
                    if best.as_ref().is_none_or(|(n, _, _)| neighbours < *n) {
                        best = Some((neighbours, cell, id.to_owned()));
                    }
                }
            }
        }
        let Some((_, cell, id)) = best else {
            tracing::info!(position = ?feet, "minimum_escape: no constructed cell to break");
            return false;
        };
        if !self.minimum_escape_logged {
            self.minimum_escape_logged = true;
            tracing::info!(
                position = ?feet,
                "minimum_escape: walking, swimming and natural-dig searches found no route out of the constructed basin"
            );
            self.events.push(serde_json::json!({
                "kind": "minimum_escape", "reason": "trapped_in_constructed_basin",
                "position": feet,
            }));
        }
        tracing::info!(?cell, %id, "minimum_escape broken block");
        self.events.push(serde_json::json!({
            "kind": "escape_block_broken", "position": cell, "block": id,
        }));
        self.minimum_escape_mine = Some(cell);
        self.mine = Some(cell);
        self.mine_exact = true;
        self.goal = Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
        self.note("Escaping a trapped basin by the owner's minimum-escape rule");
        true
    }

    /// From the crater floor, plan a natural-ground climb to rim height
    /// toward a hint goal when the current retreat target is unreachable.
    /// Owns no strategy: the brain's choice stays active while the chain
    /// is walked, and the same structure guard and dig cap apply.
    fn try_floor_climb(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        hint: [f32; 3],
    ) -> bool {
        if feet[1] >= 60. || self.wood_rim_route {
            return false;
        }
        let reached = |pos: [f32; 3]| pos[1] >= 62. && horizontal(pos, hint) <= 12.;
        let Some((chain, _)) =
            super::super::observer::navigation::plan_rim_route(stream, collisions, feet, reached)
        else {
            tracing::info!(start_y = feet[1], "try_floor_climb: planner exhausted, trying minimum escape");
            return self.arm_minimum_escape(stream, collisions, feet);
        };
        if chain.len() < 2 {
            return self.arm_minimum_escape(stream, collisions, feet);
        }
        self.wood_route = chain;
        self.wood_rim_route = true;
        self.wood_leg_anchor = None;
        self.wood_trip = Some((hint, self.wood_route.last().copied().unwrap_or(hint), now));
        self.tree = None;
        self.mine = None;
        self.goal = self.wood_route.first().copied();
        self.note("Gathering: climbing out to a rim tree");
        true
    }

    /// Starts a committed walk toward the recorded open-ground exit after
    /// selection found no legal tree nearby. Keeps the gather_wood choice
    /// active so the per-choice timeout bounds the whole trip.
    fn start_outward_trip(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let known = KNOWN_LEGAL_TREES
            .iter()
            .map(|(_, stand)| *stand)
            .filter(|stand| {
                horizontal(feet, *stand) > 6. && !self.wood_stand_blocked(*stand, now)
            })
            .min_by(|a, b| {
                let effort = |stand: &[f32; 3]| {
                    horizontal(feet, *stand) + 2. * (stand[1] - feet[1]).abs()
                };
                effort(a).total_cmp(&effort(b))
            });
        if stream.current_dimension() != 0 {
            return false;
        }
        let Some(exit) = self.recorded_exit.filter(|p| horizontal(feet, *p) > 16.) else {
            return false;
        };
        let target = known.unwrap_or(exit);
        let Some(leg) = wood_trip_leg(stream, collisions, feet, target, &self.rejected, now)
        else {
            // No verified standing cell toward the tree or exit: use the
            // decoded south-ledge drop and crater leg route rather than a
            // raw cell the navigator cannot reach, unless the rim hold is
            // active (then end the choice instead of flipping phases).
            if self.wood_landing_hold.is_some() {
                return false;
            }
            let (_, stand) = KNOWN_LEGAL_TREES[0];
            self.wood_route = wood_route_legs(stand);
            self.wood_leg_anchor = None;
            self.wood_trip = Some((stand, SOUTH_LANDING, now));
            self.wood_trip_best = horizontal(feet, stand);
            if self.commit_wood_ledge_exit(feet, now, SOUTH_EDGE_STEP, SOUTH_LANDING) {
                return true;
            }
            self.goal = Some(SOUTH_LEDGE);
            self.note("Gathering: leaving the house by the south ledge");
            return true;
        };
        self.wood_trip = Some((target, leg, now));
        self.wood_trip_best = horizontal(feet, target);
        self.tree = None;
        self.mine = None;
        self.goal = Some(leg);
        self.note("Gathering: walking to a known legal tree");
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn trip_failure(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        exit_goal: Option<[f32; 3]>,
        cost_count: usize,
        standing_count: usize,
        capture: &picker_capture::Capture,
    ) -> GatherStep {
        self.wood_trip = None;
        self.wood_route.clear();
        self.wood_rim_route = false;
        self.wood_leg_anchor = None;
        self.wood_landing_hold = None;
        let key = self
            .active_decision
            .as_ref()
            .and_then(|d| d.decision_id.clone())
            .unwrap_or_default();
        if self.picker_capture_key.as_deref() != Some(key.as_str()) {
            self.picker_capture_key = Some(key.clone());
            picker_capture::emit(
                &key, stream, collisions, feet, feet, now,
                cost_count, standing_count, capture,
            );
        }
        // Recovery must not own this tick: its destination overwrote the wood
        // trip leg on every attempt. Cave dig-out is handled earlier by
        // needs_surface_digout; here the choice fails back to the outward trip.
        let _ = (player, feet, now, exit_goal);
        GatherStep::Blocked
    }

    /// Dig a natural-ground staircase out of an enclosure when a surface
    /// choice has no reachable standing cell with line of sight. Escape cuts
    /// keep the owner's structure guard: no placed block and nothing touching
    /// or under one is ever mined.
    fn surface_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        goal: Option<[f32; 3]>,
    ) -> bool {
        let handled = self.recover_ground(
            stream,
            collisions,
            player,
            feet,
            now,
            true,
            true,
            None,
            None,
            goal,
        );
        if self.recovery.has_active() {
            if !self.dig_out_active {
                self.dig_out_active = true;
                self.dig_out_started_at = Some(now);
                self.dig_out_no_dest_since = None;
                self.dig_out_refusals.borrow_mut().clear();
                self.trapped_cut_event_cell = None;
                self.dig_out_relocated_to = None;
                self.dig_out_relocated_at = None;
                self.dig_out_no_safe_step = false;
                self.dig_out_timed_out_cells.clear();
                self.dig_out_found_logged = false;
                self.dig_out_relocation_given_up = false;
                self.dig_out_relocation_cell = None;
                self.dig_out_blocked_mobs.clear();
                self.dig_out_relocated_none_sent = false;
                self.dig_out_refused_sent.set(false);
            }
            true
        } else {
            if self.dig_out_active {
                self.end_dig_out("no_route", feet, now);
            }
            handled
        }
    }

    /// Blacklist a legal-tree stand whose trip cannot advance so the next
    /// wood trip tries the other decoded stand or the outward exit.
    fn mark_wood_stand_blocked(&mut self, stand: [f32; 3], now: Duration) {
        self.wood_stand_cooldowns.retain(|(_, until)| *until > now);
        if !self.wood_stand_cooldowns.iter().any(|(s, _)| horizontal(*s, stand) <= 2.) {
            self.wood_stand_cooldowns.push((stand, now + Duration::from_secs(180)));
        }
        self.wood_trip = None;
        self.wood_route.clear();
        self.wood_rim_route = false;
        self.wood_leg_anchor = None;
        self.wood_landing_hold = None;
    }

    /// Whether a legal-tree stand is currently on route-failure cooldown.
    fn wood_stand_blocked(&self, stand: [f32; 3], now: Duration) -> bool {
        self.wood_stand_cooldowns
            .iter()
            .any(|(s, until)| *until > now && horizontal(*s, stand) <= 2.)
    }

    /// Remember a target whose route failed for a bounded window so the
    /// same choice can move on to the next reachable target.
    fn mark_unreachable(&mut self, cell: [i32; 3], now: Duration) {
        // A legal tree with a decoded unguarded stand is a trip destination,
        // not a failed target: blacklisting it for 20 s at a time stopped the
        // picker from ever selecting its logs once the player arrived.
        if KNOWN_LEGAL_TREES
            .iter()
            .any(|(trunk, _)| (trunk[0] - cell[0]).abs() <= 4 && (trunk[2] - cell[2]).abs() <= 4)
        {
            return;
        }
        self.unreachable_targets.retain(|(_, until)| *until > now);
        if self.unreachable_targets.len() >= 32 {
            self.unreachable_targets.remove(0);
        }
        self.unreachable_targets.push((cell, now + Duration::from_secs(20)));
    }

    fn reachable_target(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        cells: &[[i32; 3]],
    ) -> Option<([f32; 3], [i32; 3], f32)> {
        let costs = route_costs(stream, collisions, feet);
        let own = self.own_structure_cells(stream.current_dimension());
        choose_reachable(
            stream,
            collisions,
            &costs,
            feet,
            cells,
            &own,
            &self.unreachable_targets,
            now,
            true,
            false,
        )
    }

    /// When the walking navigator has no route off an enclosure, let the
    /// existing terrain-recovery skill dig out through natural ground only.
    /// Escape cuts carry the owner's structure guard: no placed block and
    /// nothing touching or under one is ever mined.
    fn ensure_escape_route(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
        goal: Option<[f32; 3]>,
    ) {
        if !self.recovering() && !route_blocked {
            return;
        }
        let handled = self.recover_ground(
            stream,
            collisions,
            player,
            feet,
            now,
            true,
            true,
            None,
            None,
            goal,
        );
        if self.recovery.has_active() {
            if !self.dig_out_active {
                self.dig_out_active = true;
                self.dig_out_started_at = Some(now);
                self.dig_out_no_dest_since = None;
                self.dig_out_refusals.borrow_mut().clear();
                self.trapped_cut_event_cell = None;
                self.dig_out_relocated_to = None;
                self.dig_out_relocated_at = None;
                self.dig_out_no_safe_step = false;
                self.dig_out_timed_out_cells.clear();
                self.dig_out_found_logged = false;
                self.dig_out_relocation_given_up = false;
                self.dig_out_relocation_cell = None;
                self.dig_out_blocked_mobs.clear();
                self.dig_out_relocated_none_sent = false;
                self.dig_out_refused_sent.set(false);
            }
        } else if self.dig_out_active {
            self.end_dig_out("no_route", feet, now);
        }
        let _ = handled;
    }

    fn exploration_goal(
        &self,
        feet: [f32; 3],
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        exempt: &[[i32; 3]],
    ) -> Option<[f32; 3]> {
        let cell = feet.map(|v| v.floor() as i32);
        let candidates = [
            (1, 0), (-1, 0), (0, 1), (0, -1), (1, 1), (-1, -1), (1, -1), (-1, 1),
        ];
        candidates.into_iter().find_map(|(dx, dz)| {
            let p = [cell[0] + dx * 8, cell[1], cell[2] + dz * 8];
            terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                .filter(|id| super::terrain::natural_solid(id))
                .filter(|_| terrain::first_constructed(stream, collisions, p, exempt).is_none())
                .map(|_| [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5])
        })
    }

    pub(in crate::play) fn finish_decision(
        &mut self,
        reason: &str,
        now: Duration,
        _stream: &WorldStream,
        player: &PlayerState,
        _feet: [f32; 3],
    ) -> MenuOutcome {
        let Some(mut active) = self.active_decision.take() else {
            return MenuOutcome::None;
        };
        active.succeeded = false;
        active.failure_reason = Some(reason.to_owned());
        self.note_unreachable_failure(reason, now);
        MenuOutcome::Finished(self.decision_record(&active, "failed", Some(reason.to_owned()), player))
    }

    pub(in crate::play) fn decision_record(
        &self,
        active: &ActiveDecision,
        status: &str,
        reason: Option<String>,
        player: &PlayerState,
    ) -> Value {
        let after_inventory = inventory_snapshot(player);
        let mut delta = BTreeMap::<String, i64>::new();
        for (id, n) in &after_inventory {
            let before = active.before_inventory.get(id).copied().unwrap_or(0);
            let d = i64::from(*n) - i64::from(before);
            if d != 0 {
                delta.insert(id.clone(), d);
            }
        }
        for (id, n) in &active.before_inventory {
            if !after_inventory.contains_key(id) {
                delta.insert(id.clone(), -i64::from(*n));
            }
        }
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.);
        let health_after = self.health_fraction;
        let hunger_after = player.facts.hunger().map(|h| {
            f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
        });
        let server_confirmed_items: Vec<Value> = delta
            .iter()
            .map(|(item, d)| {
                json!({
                    "item": item,
                    "delta": d,
                    "count": after_inventory.get(item).copied().unwrap_or(0),
                })
            })
            .collect();
        let executed_skill = if active.choice == "craft"
            && let Some(item) = active.params.get("item").and_then(|v| v.as_str())
        {
            format!("craft:{item}")
        } else {
            active.choice.clone()
        };
        let (held_item, selected_hotbar_slot, window_kind) =
            super::contract_v3::hand_and_window(player);
        let craft_ack = super::contract_v3::craft_ack_json(self.last_craft_ack.as_ref());
        json!({
            "kind": "outcome",
            "decision_id": active.decision_id,
            "answered_observation_seq": active.answered_observation_seq,
            "choice": active.choice,
            "params": active.params,
            "status": status,
            "reason": reason,
            "model_proposal": {
                "choice": active.choice,
                "params": active.params,
                "decision_id": active.decision_id,
                "answered_observation_seq": active.answered_observation_seq,
            },
            "executed_skill": executed_skill,
            "server_confirmed_items": server_confirmed_items,
            "held_item": held_item,
            "selected_hotbar_slot": selected_hotbar_slot,
            "window_kind": window_kind,
            "craft_ack": craft_ack,
            "started_at": active.started_epoch,
            "ended_at": now_epoch,
            "duration_seconds": (now_epoch - active.started_epoch).max(0.),
            "before": {
                "health": active.before_health,
                "hunger": active.before_hunger,
                "inventory": active.before_inventory,
            },
            "after": {
                "health": health_after,
                "hunger": hunger_after,
                "inventory": after_inventory,
            },
            "delta": {
                "health": health_after.zip(active.before_health).map(|(a, b)| a - b),
                "hunger": hunger_after.zip(active.before_hunger).map(|(a, b)| a - b),
                "inventory": delta,
            },
        })
    }
}
