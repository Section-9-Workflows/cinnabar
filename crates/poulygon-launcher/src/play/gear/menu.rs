//! Wide behavior menu offered to the authoritative brain.
//!
//! The game never substitutes its own choice for a brain decision. Each
//! executable choice maps onto an existing survival skill, guarded by the
//! owner's hard rules (no damage or loot of other players' builds; escape-dig
//! only natural ground with no touching or under placed block).
use super::{Gear, Objective, items, terrain};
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
    pub iron_ore_cells: Vec<[i32; 3]>,
    pub ore_cells: Vec<[i32; 3]>,
    pub stone_cells: Vec<[i32; 3]>,
    pub berry_cells: Vec<[i32; 3]>,
    pub drop_cells: Vec<[i32; 3]>,
    pub block_sightings: Vec<(String, String, String, [i32; 3])>,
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

/// Keep each frame's share of the route search small so walking ticks stay
/// near 30+ Hz, and reuse a finished graph while the feet cell stays the same.
const ROUTE_SLICE: Duration = Duration::from_millis(8);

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
    recent_attacker: Option<&str>,
) -> MenuState {
    let observe_started = Instant::now();
    let actors_started = Instant::now();
    let dimension = stream.current_dimension();
    let authority = stream.authority();
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        dimension,
    );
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
            // A player who damaged us in the last seconds is a close
            // hostile for the survival masks, exactly like a mob: they go
            // on the threat list so flee, hide and the emergency owner
            // react. Ordinary players are only ever listed as nearby.
            let attacker = recent_attacker
                .is_some_and(|name| actor_name(actor).as_deref() == Some(name));
            if dist <= PLAYER_RADIUS {
                nearby_players.push(json!({
                    "name": actor_name(actor),
                    "distance": dist,
                    "position": actor.position,
                    "hostile": attacker,
                }));
            }
            if attacker && dist <= THREAT_RADIUS {
                tracing::debug!(
                    name = actor_name(actor),
                    distance = dist,
                    "Player attacker treated as close hostile"
                );
                threats.push(json!({
                    "kind": "player",
                    "name": actor_name(actor),
                    "distance": dist,
                    "position": actor.position,
                    "health_fraction": actor_health(actor),
                    "runtime_id": actor.runtime_id,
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
                        | "minecraft:zombie_villager" | "minecraft:zombie_villager_v2"
                        | "minecraft:skeleton" | "minecraft:stray" | "minecraft:bogged"
                        | "minecraft:creeper" | "minecraft:spider" | "minecraft:cave_spider"
                        | "minecraft:enderman" | "minecraft:witch" | "minecraft:slime"
                        | "minecraft:magma_cube" | "minecraft:blaze" | "minecraft:pillager"
                        | "minecraft:vindicator" | "minecraft:ravager" | "minecraft:evoker"
                )
        );
        if hostile
            && dist <= THREAT_RADIUS
            && crate::play::observer::can_threaten(&world, feet, actor)
        {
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
    let mut iron_ore_cells = Vec::new();
    let mut ore_cells = Vec::new();
    let mut stone_cells = Vec::new();
    let mut berry_cells = Vec::new();
    let mut drop_cells = Vec::new();
    let mut block_sightings = Vec::new();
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
                if cat == Some("water")
                    && dx.rem_euclid(4) == 0
                    && dz.rem_euclid(4) == 0
                    && dy.rem_euclid(3) == 0
                    && !terrain::constructed_near(stream, collisions, cell, 3)
                    && let Some((kind, group, detail)) =
                        super::super::map_memory::block_sighting(id)
                {
                    block_sightings.push((kind, group.to_owned(), detail, cell));
                }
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
                                if let Some((kind, group, detail)) =
                                    super::super::map_memory::block_sighting(id)
                                {
                                    block_sightings
                                        .push((kind, group.to_owned(), detail, cell));
                                }
                            }
                        }
                        "ore" => {
                            let guard_started = Instant::now();
                            let blocked = terrain::constructed_near(stream, collisions, cell, 3)
                                || terrain::threatens_structure(stream, collisions, cell, &[]);
                            guard_ms += guard_started.elapsed().as_secs_f64() * 1000.;
                            guard_checks += 1;
                            if !blocked {
                                ore_cells.push(cell);
                                if let Some((kind, group, detail)) =
                                    super::super::map_memory::block_sighting(id)
                                {
                                    block_sightings
                                        .push((kind, group.to_owned(), detail, cell));
                                }
                                if matches!(
                                    id,
                                    "minecraft:iron_ore" | "minecraft:deepslate_iron_ore"
                                ) {
                                    iron_ore_cells.push(cell);
                                }
                            }
                        }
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
    rank(&iron_ore_cells, "iron_ore", true);
    rank(&ore_cells, "ore", true);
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
        iron_ore_cells,
        ore_cells,
        stone_cells,
        berry_cells,
            drop_cells,
            block_sightings,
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
        "gather_wood" => (walk(distance_to(goal)) + 240).clamp(300, 540),
        // After dark the trip goes on as a wait indoors; far trips still need
        // enough travel budget to reach the living area before waiting.
        "go_home" if state.night => (walk(state.home_distance.unwrap_or(24.)) + 150).max(300),
        "go_home" => walk(state.home_distance.unwrap_or(24.)) + 150,
        "follow_route" => walk(distance_to(goal)) + 150,
        "explore" => walk(18.) + 120,
        "hide" => if has_pickaxe { 90 } else { 150 },
        "build_shelter" => walk(distance_to(goal)) + 180,
        "place_bed" => walk(state.home_distance.unwrap_or(24.)) + 180,
        "sleep_in_bed" => 120,
        "work_on_monument" => {
            let target = goal.or_else(|| {
                params.get("anchor").and_then(|v| v.as_array()).and_then(|a| {
                    Some([
                        a.first()?.as_f64()? as f32 + 0.5,
                        a.get(1)?.as_f64()? as f32,
                        a.get(2)?.as_f64()? as f32 + 0.5,
                    ])
                })
            });
            walk(distance_to(target)) + 120
        }
        "mine" => walk(distance_to(
            goal.or(
                state
                    .nearest
                    .get("iron_ore")
                    .or_else(|| state.nearest.get("ore"))
                    .or_else(|| state.nearest.get("stone"))
                    .copied(),
            ),
        ))
            + if has_pickaxe { 90 } else { 120 },
        // The sheep can be 150 blocks away, and a bed takes three of them. At
        // 300 seconds a trip ended among the sheep with two wool.
        "hunt_animals"
            if state.bed.is_none()
                && super::health::wool_of_one_colour(player) < 3
                && !inv.keys().any(|id| super::crafting::is_bed(id)) =>
        {
            540
        }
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
        "collect_drops" => {
            (walk(distance_to(goal.or_else(|| state.nearest.get("dropped_items").copied()))) + 60)
                .clamp(90, 300)
        }
        "flee" | "fight" => 90,
        "dig_out" => 300,
        // A bed or replacement stone pickaxe may need planks, sticks, a table and a place for it first.
        "craft"
            if matches!(
                params.get("item").and_then(|v| v.as_str()),
                Some("minecraft:bed" | "minecraft:stone_pickaxe")
            ) =>
        {
            walk(distance_to(goal)) + 120
        }
        "craft" => walk(distance_to(goal)) + 60,
        // The indoor hold includes dusk and the first few minutes after dawn.
        "rest" if state.shelter_closed => return crate::play::environment::WORLD_DAY,
        "eat" | "heal" | "rest" => 60,
        _ => 90,
    };
    Duration::from_secs(seconds.clamp(30, 540))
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
    let health_low = state.health.is_some_and(|h| h < 0.99);
    let has_sword = inv.keys().any(|id| id.ends_with("_sword"));
    let has_pickaxe = inv.keys().any(|id| id.ends_with("_pickaxe"));
    let has_axe = inv.keys().any(|id| id.ends_with("_axe"));
    let threat_close = state
        .threats
        .iter()
        .any(|t| t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.);
    let player_threat_close = state.threats.iter().any(|t| {
        t["kind"].as_str() == Some("player")
            && t["distance"].as_f64().unwrap_or(f64::MAX) <= f64::from(THREAT_RADIUS)
    });
    let mob_threat_reach = state.threats.iter().any(|t| {
        t["kind"].as_str() != Some("player")
            && t["distance"].as_f64().unwrap_or(f64::MAX) <= 4.5
    });
    let player_threat_reach = state.threats.iter().find(|t| {
        t["kind"].as_str() == Some("player")
            && t["distance"].as_f64().unwrap_or(f64::MAX) <= 4.5
    });
    let hurt_recently =
        gear.hurt_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(15));
    let flee_from =
        crate::play::observer::pathfind::flight_needed(stream, collisions, feet, hurt_recently);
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
    let recover_collect_offered =
        super::hunt::offer_food_choices(stream, collisions, player, gear, feet, state, now, &mut add);
    let heal_means = gear.can_nourish(
        stream,
        collisions,
        player,
        feet,
        now,
        gear.was_escaping || flee_from,
    );
    if health_low && heal_means {
        add("heal", "Health below full with recovery means", json!({}), None);
    }
    let needs_rest = state.health.is_some_and(|h| h < 0.7)
        || state.hunger.is_some_and(|h| h < 0.35);
    if gear.dark && gear.in_closed_refuge && !gear.home_adopted_now() {
        add("rest", "Stay behind the closed door until daylight", json!({}), None);
    } else if needs_rest
        && now >= gear.rest_cooldown_until
        && !threat_close
        && (state.shelter_closed
            || gear.in_closed_refuge
            // In the open, rest helps only a player who is fed enough to heal.
            || (state.health.is_some_and(|h| h < 0.7) && !heal_means && state.hunger.is_none_or(|h| h >= 0.9)))
    {
        add("rest", "Protected in own refuge with recovery need", json!({}), None);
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
    let nearest_mob_threat = state
        .threats
        .iter()
        .find(|t| t["kind"].as_str() != Some("player"))
        .and_then(|t| {
            let p = t["position"].as_array()?;
            Some([
                p.first()?.as_f64()? as f32,
                p.get(1)?.as_f64()? as f32,
                p.get(2)?.as_f64()? as f32,
            ])
        });
    if flee_from || player_threat_close {
        let away = nearest_threat.map(|threat| {
            let dx = feet[0] - threat[0];
            let dz = feet[2] - threat[2];
            let len = dx.hypot(dz).max(0.01);
            let mut goal = [
                feet[0] + dx / len * 12.,
                feet[1],
                feet[2] + dz / len * 12.,
            ];
            if gear.home_center().is_some_and(|home| {
                (goal[0] - home[0]).hypot(goal[2] - home[2]) > super::home::DAY_HOME_RADIUS
            }) {
                if let Some(home) = gear.home_center() {
                    let len = (goal[0] - home[0]).hypot(goal[2] - home[2]).max(0.01);
                    let scale = super::home::DAY_HOME_RADIUS / len;
                    goal[0] = home[0] + (goal[0] - home[0]) * scale;
                    goal[2] = home[2] + (goal[2] - home[2]) * scale;
                }
            }
            goal
        });
        let refuge = gear.flee_refuge(stream, collisions, feet);
        let reason = if refuge.is_some() {
            "Hostile near; take cover in our house"
        } else {
            "Hostile near"
        };
        // Already under cover in the house: fleeing has nowhere better to go.
        // The trip there ends within this reach, so it would end at once.
        let under_cover = refuge
            .is_some_and(|home| crate::play::observer::pathfind::home_reached(feet, home));
        if !gear.walled_in && !under_cover {
            add("flee", reason, json!({}), refuge.or(away));
        }
    }
    // Behind its own walls the player can neither hit nor be hit. Never offer
    // a straight fight when the only threat in reach is another player.
    if mob_threat_reach && !gear.walled_in && !gear.in_closed_refuge && (has_sword || has_axe) {
        add("fight", "Hostile within attack reach and armed", json!({}), nearest_mob_threat);
    } else if !gear.walled_in
        && !gear.in_closed_refuge
        && (has_sword || has_axe)
        && let Some(pt) = player_threat_reach
    {
        gear.note_player_fight_suppressed(
            pt["name"].as_str().unwrap_or("player"),
            pt["runtime_id"].as_u64(),
            pt["distance"].as_f64().unwrap_or(0.0),
            now,
        );
    }
    let at_home_doorstep = gear.shelter.as_ref().is_some_and(|site| {
        let center = site.center();
        (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 9.
            && (feet[1] - center[1]).abs() <= 6.
    });
    let far_night_unsealed = gear.dark
        && !gear.in_closed_refuge
        && !gear.covered()
        && gear.far_from_home(feet);
    if (natural_near || far_night_unsealed)
        && gear.hide.is_none()
        && !at_home_doorstep
        && !gear.home_reachable_at_night(feet)
        && (far_night_unsealed
            || (gear.may_dig_in_at(feet, now) && gear.may_dig_in_by_day(feet, now, false)))
    {
        add(
            "hide",
            "Natural ground available for a safe dig-in",
            json!({}),
            None,
        );
    }
    let curfew_now = gear.home_ready_for_return() && !gear.home_by_dark(feet, feet);
    // The "stay inside until daylight" wait belongs to night or storm only.
    // In daylight at dusk the curfew still trims trips, but offering a home
    // wait from inside our own house produced thousands of instant `go_home`
    // successes while hunger and health could not recover.
    let waits_inside =
        gear.dark && gear.flee_refuge(stream, collisions, feet).is_some();
    // By day a trip home from the house's own grounds changes nothing, and it
    // took over hunts that had only just stepped outside.
    let already_home = if gear.dark || curfew_now {
        if gear.home_adopted_now() {
            gear.home_trip_done(feet)
        } else {
            gear.in_closed_refuge || gear.walled_in
        }
    } else {
        gear.at_home(feet)
    };
    if gear.home_ready_for_return() {
        if !already_home && (curfew_now || gear.dark || home_dist.is_some_and(|d| d > 3.)) {
            add(
                "go_home",
                "Remembered refuge away from current position",
                json!({}),
                state.home,
            );
        } else if waits_inside && (gear.home_adopted_now() || gear.walled_in) {
            add(
                "go_home",
                "Stay inside our house until daylight",
                json!({}),
                state.home,
            );
        }
    } else if let Some(home) = state.home.filter(|_| {
        if gear.shelter.is_some() {
            home_dist.is_some_and(|d| d > 3.)
                || gear.shelter.as_ref().is_some_and(|s| {
                    s.dimension == dimension
                        && s.loaded(stream, collisions)
                        && !s.intact_shell(stream, collisions)
                })
        } else {
            home_dist.is_some_and(|d| d > 16.)
        }
    }) {
        add(
            "go_home",
            if gear.shelter.is_some() {
                "Return to our hillside refuge"
            } else {
                "Return to our respawn home area"
            },
            json!({}),
            Some(home),
        );
    }
    let local_tree_goal = state.nearest.get("trees").copied();
    let live_log_goal = if dark {
        None
    } else {
        gear.nearest_grounded_log(stream, collisions, feet, now)
    };
    let remembered_tree_goal = if local_tree_goal.is_none() && live_log_goal.is_none() {
        gear.remembered_tree(dimension, feet, super::super::progress::stamp())
            .filter(|(_, dist)| *dist > SCAN_RADIUS as f32)
            .map(|(sighting, _)| sighting.position)
            .filter(|goal| {
                gear.within_material_radius(*goal)
                    && !gear.is_wood_site_exhausted(dimension, *goal, now)
            })
    } else {
        None
    };
    let far_tree_goal = if local_tree_goal.is_none() && live_log_goal.is_none() {
        let own = gear.own_structure_cells(dimension);
        let guarded = |pos: [f32; 3]| {
            let cell = [pos[0].floor() as i32, pos[1].floor() as i32, pos[2].floor() as i32];
            terrain::constructed_near_exempt(stream, collisions, cell, 3, &own)
                || terrain::threatens_structure(stream, collisions, cell, &own)
        };
        gear.best_far_wood_site(dimension, feet, 0., now, guarded)
            .filter(|goal| gear.within_material_radius(*goal))
    } else {
        None
    };
    // A canopy log seen in the local scan is not a harvestable trunk base.
    // Offer the executor the grounded log it can actually mine when one is
    // known, so the served goal and the collect2 target agree.
    let tree_goal = live_log_goal
        .or(local_tree_goal)
        .or(remembered_tree_goal)
        .or(far_tree_goal);
    let known_tree = live_log_goal.is_some()
        || (local_tree_goal.is_none()
            && (remembered_tree_goal.is_some() || far_tree_goal.is_some()));
    let has_local_wild_tree = !state.tree_cells.is_empty() || local_tree_goal.is_some();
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
    if has_local_wild_tree
        || far_tree_goal.is_some()
        || gear.surface_reached(now)
        || bed_needs_wood
    {
        add(
            "gather_wood",
            if bed_needs_wood {
                "Wood trip for the bed: the wool is carried and planks are short"
            } else if has_local_wild_tree {
                "Wild tree within scan range"
            } else if far_tree_goal.is_some() {
                "Remembered or scouted tree site reachable before dusk"
            } else {
                "Wood trip after reaching the surface"
            },
            json!({"known": known_tree}),
            tree_goal,
        );
    }
    let has_stone_plus_pick = inv
        .keys()
        .any(|id| super::crafting::is_stone_or_better_pickaxe(id));
    let has_iron_plus_pick = inv.keys().any(|id| {
        matches!(
            id.as_str(),
            "minecraft:iron_pickaxe"
                | "minecraft:diamond_pickaxe"
                | "minecraft:netherite_pickaxe"
        )
    });
    if let Some((_, _, _, item)) = super::outfit::best_unequipped_upgrade(stream, player) {
        add("equip", "Wear the carried upgrade", json!({"item": item}), None);
    }
    if has_pickaxe {
        let has_mineable_ore = state.ore_cells.iter().any(|&cell| {
            terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                pickaxe_can_mine_ore(id, has_pickaxe, has_stone_plus_pick, has_iron_plus_pick)
            })
        });
        let remembered_iron = has_stone_plus_pick
            .then(|| gear.remembered_ore(dimension, feet, super::super::progress::stamp(), Some("iron")))
            .flatten()
            .filter(|(site, dist)| *dist > SCAN_RADIUS as f32 && gear.within_day_home_radius(site.position));
        let cobble = inv.get("minecraft:cobblestone").copied().unwrap_or_default();
        let need_stone = if !has_stone_plus_pick {
            3
        } else if inv.contains_key("minecraft:raw_iron") && gear.missing_furnace(stream, collisions, player) {
            super::crafting::smelt::FURNACE_COBBLE
        } else {
            0
        };
        if cobble < need_stone && let Some(cell) = state.stone_cells.iter()
            .filter(|&&p| terrain::identifier(stream, collisions, p) == Some(mining::STONE))
            .min_by(|a,b| distance(feet,a.map(|v| v as f32)).total_cmp(&distance(feet,b.map(|v| v as f32))))
        {
            add("mine", "Mine stone for cobblestone to craft a pickaxe or furnace",
                json!({"ore": mining::STONE, "required": need_stone, "available": cobble,
                    "block":{"cell":cell,"item":mining::STONE}}),
                Some(cell.map(|v| v as f32 + 0.5)));
        } else if has_stone_plus_pick && !state.iron_ore_cells.is_empty()
            && let Some((stand, cell, _)) =
                gear.reachable_target(stream, collisions, feet, now, &state.iron_ore_cells)
        {
            add(
                "mine",
                "Iron ore within scan range",
                json!({"ore": mining::IRON,
                    "block":{"cell":cell,"item":terrain::identifier(stream, collisions, cell)}}),
                Some(stand),
            );
        } else if let Some((sighting, _)) = remembered_iron {
            add(
                "mine",
                "Remembered iron ore beyond scan range",
                json!({"ore": mining::IRON, "known": true, "position":sighting.position}),
                Some(sighting.position),
            );
        } else if has_stone_plus_pick && !inv.contains_key("minecraft:raw_iron")
            && let Some(cell) = mining::stair(stream, collisions, feet, state)
        {
            add("mine", "Expose the next step toward iron in natural ground",
                json!({"ore": mining::STAIR, "target": cell,
                    "block":{"cell":cell,"item":terrain::identifier(stream, collisions, cell)}}), Some(cell.map(|v| v as f32 + 0.5)));
        } else if has_mineable_ore && state.nearest.contains_key("ore") {
            add(
                "mine",
                "Ore within scan range",
                json!({}),
                state.nearest.get("ore").copied(),
            );
        } else if !state.stone_cells.is_empty() && state.nearest.contains_key("stone") {
            add(
                "mine",
                "Stone within scan range for cobblestone",
                json!({}),
                state.nearest.get("stone").copied(),
            );
        }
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
    let has_finished_refuge = gear.home_ready_for_return()
        || gear.refuge_ready(stream, collisions)
        || gear.adopted_home_verified(stream, collisions);
    let needs_room0 = !gear.home_adopted_now()
        && gear.refuge_ready(stream, collisions)
        && (gear.camp.rooms == 0 || (!gear.dark && gear.room_needs_digging(stream, collisions)))
        && gear.camp.blocked.is_none()
        && super::count(player, |id| id.ends_with("_pickaxe")) > 0
        && home_dist.is_none_or(|d| d <= 64.);
    let shelter_needs_door_only = gear.shelter.as_ref().is_some_and(|site| {
        !gear.home_adopted_now()
            && site.dimension == dimension
            && site.loaded(stream, collisions)
            && site.intact_shell(stream, collisions)
            && site.room_clear(stream, collisions)
            && !site.has_door(stream, collisions)
            && super::count(player, super::door) == 0
    });
    if needs_room0 && !gear.walled_in {
        add(
            "build_shelter",
            "Excavate sanctuary Room 0 inside our hillside refuge",
            json!({"room": 0}),
            gear.shelter.as_ref().map(|site| site.center()),
        );
    } else if !has_finished_refuge
        && !shelter_needs_door_only
        && !gear.walled_in
        && (natural_near || gear.shelter.is_some() || gear.living_area_pos(dimension).is_some())
    {
        let living_goal = gear.living_area_pos(dimension);
        let shelter_goal = gear
            .shelter
            .as_ref()
            .map(|site| {
                if site.room_clear(stream, collisions) && super::count(player, super::door) > 0 {
                    site.center()
                } else {
                    site.landing()
                }
            })
            .or(living_goal);
        add(
            "build_shelter",
            if gear.shelter.is_some() {
                "Finish digging or closing our hillside refuge"
            } else if living_goal.is_some() {
                "Build a hillside refuge near our respawn bed and monument"
            } else {
                "Natural ground and no finished refuge"
            },
            json!({}),
            shelter_goal,
        );
    }
    if let Some(offer) = gear.place_bed_offer(stream, collisions, player, feet, state, now) {
        add("place_bed", offer.reason, json!({}), offer.goal);
    }
    if !recover_collect_offered
        && state.nearest.contains_key("dropped_items")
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
        Some((at, cell, goal))
            if now.saturating_sub(at) < Duration::from_secs(10)
                && (cell[0] - feet_cell[0]).abs() <= 4
                && (cell[1] - feet_cell[1]).abs() <= 4
                && (cell[2] - feet_cell[2]).abs() <= 4 =>
        {
            goal
        }
        _ => {
            let goal = crate::play::observer::pathfind::explore_pick_goal(
                &crate::play::observer::pathfind::ExploreState::default(),
                &crate::play::observer::pathfind::LiveWorld::open(stream, collisions),
                feet,
            );
            let goal = goal.filter(|goal| gear.within_day_home_radius(*goal));
            gear.explore_offer_cache.set(Some((now, feet_cell, goal)));
            goal
        }
    };
    if safe_to_travel || after_unreachable || verified_goal.is_some() {
        add(
            "explore",
            if after_unreachable && !safe_to_travel {
                "Recent choice could not reach a target"
            } else if verified_goal.is_some() && !safe_to_travel {
                "Verified explore goal available"
            } else {
                "Safe to travel to new ground"
            },
            json!({}),
            verified_goal,
        );
    }
    if let Some(site) = state.home.filter(|_| {
        !dark
            && !gear.at_home(feet)
            && if gear.home_ready_for_return() {
                home_dist.is_some_and(|d| d > 4.)
            } else {
                home_dist.is_some_and(|d| d > 16.)
            }
    }) {
        add("follow_route", "Known home site not reached", json!({"site": "home"}), Some(site));
    } else if safe_to_travel {
        let epoch = super::super::progress::stamp();
        for (site, group, label) in [
            ("refuge", "refuge", "Remembered refuge"),
            ("water", "water", "Remembered water"),
            ("crafting_station", "station", "Remembered crafting station"),
            ("death", "death", "Remembered death spot"),
        ] {
            if let Some((sighting, dist)) = gear
                .map_memory
                .nearest(dimension, feet, epoch, group, None)
                .filter(|(_, dist)| *dist > 16.)
                .filter(|(sighting, _)| gear.within_day_home_radius(sighting.position))
            {
                add(
                    "follow_route",
                    label,
                    json!({"site": site, "known": true}),
                    Some(sighting.position),
                );
                break;
            }
        }
    }
    if let Some((goal, reason, params)) = gear.monument_offer(stream, collisions, player, feet, now)
    {
        add("work_on_monument", reason, params, Some(goal));
    }
    // A route to the same home competes with entering the door at dusk.
    if gear.dark || curfew_now {
        out.retain(|offer| offer["id"] != "follow_route");
    }
    gear.drop_late_trips(
        &mut out,
        feet,
        state,
        super::count(player, super::health::edible_food) == 0,
    );
    let home_unready = !gear.camp.bed_registered || !has_pickaxe;
    let mut kept = Vec::with_capacity(out.len());
    for offer in out {
        let id = offer["id"].as_str().unwrap_or_default();
        let goal = offer["goal"].as_array().and_then(|a| {
            Some([
                a.first()?.as_f64()? as f32,
                a.get(1)?.as_f64()? as f32,
                a.get(2)?.as_f64()? as f32,
            ])
        });
        if offer["params"]["kind"] == "recover_drops" {
            let mut reasons = Vec::new();
            if dark {
                reasons.push("night");
            }
            if goal.is_some_and(|goal| !gear.within_day_home_radius(goal)) {
                reasons.push("far_from_home");
            }
            reasons.push("recent_death_drop_site");
            gear.log_drop_skip(&reasons.join(","), goal, now);
            continue;
        }
        if home_unready
            && matches!(
                id,
                "gather_wood"
                    | "hunt_animals"
                    | "forage_food"
                    | "collect_drops"
                    | "explore"
                    | "follow_route"
                    | "mine"
                    | "work_on_monument"
            )
            && goal.is_some_and(|goal| {
                let food_need = state.hunger.is_some_and(|h| h < 0.35)
                    && super::count(player, super::health::edible_food) == 0;
                let material = !dark
                    && (id == "gather_wood"
                        || (id == "hunt_animals"
                            && offer["params"]["kind"] == "bed_wool")
                        || (food_need
                            && (id == "forage_food"
                                || (id == "hunt_animals"
                                    && offer["params"]["kind"] != "bed_wool"))));
                if material {
                    !gear.within_material_radius(goal)
                } else {
                    !gear.within_day_home_radius(goal)
                }
            })
        {
            continue;
        }
        if gear.respawn_cave_until.is_some()
            && !gear.daylight_wool_target(state, id, offer["params"]["source"].as_str(), goal)
            && !gear.camp.bed_registered
            && matches!(
                id,
                "hunt_animals"
                    | "forage_food"
                    | "collect_drops"
                    | "fight"
                    | "mine"
                    | "gather_wood"
                    | "explore"
                    | "follow_route"
                    | "build_shelter"
                    | "work_on_monument"
                    | "craft"
            )
        {
            continue;
        }
        // Storm starvation exception, mirroring the critical-food-by-day
        // shape: at hunger 0.3 or below with nothing edible carried, a food
        // hunt stays on the menu through a storm instead of waiting it out.
        let storm_food_hunt = state.storm
            && id == "hunt_animals"
            && super::count(player, super::health::edible_food) == 0
            && state.hunger.is_some_and(|h| h <= 0.3);
        if dark
            && !storm_food_hunt
            && matches!(
                id,
                "build_shelter"
                    | "gather_wood"
                    | "hunt_animals"
                    | "forage_food"
                    | "collect_drops"
                    | "explore"
                    | "follow_route"
                    | "mine"
                    | "work_on_monument"
            )
            && (gear.outside_day_home_radius(feet, None)
                || goal.is_none_or(|goal| !gear.within_day_home_radius(goal)))
        {
            continue;
        }
        if gear.dusk_return_active
            && matches!(
                id,
                "hunt_animals"
                    | "forage_food"
                    | "collect_drops"
                    | "gather_wood"
                    | "explore"
                    | "follow_route"
                    | "mine"
                    | "build_shelter"
                    | "work_on_monument"
                    | "craft"
            )
        {
            continue;
        }
        kept.push(offer);
    }
    out = kept;
    if gear.home_reachable_at_night(feet) && !gear.at_home(feet) {
        out.retain(|offer| {
            matches!(
                offer["id"].as_str(),
                Some("continue" | "go_home" | "eat" | "heal" | "fight")
            )
        });
        if !out.iter().any(|o| o["id"] == "go_home")
            && let Some(home) = gear.home_entrance().or_else(|| gear.home_center())
        {
            out.push(json!({
                "id": "go_home",
                "reason": "Sheltering inside our home at night",
                "params": json!({}),
                "goal": home,
                "active_choice": false,
            }));
        }
    }
    if !state.night
        && !state.storm
        && !gear.camp.bed_registered
        && super::count(player, super::crafting::is_bed) > 0
    {
        out.retain(|offer| {
            matches!(
                offer["id"].as_str(),
                Some("continue" | "place_bed" | "go_home" | "eat" | "heal")
            )
        });
        if !out.iter().any(|o| o["id"] == "place_bed")
            && let Some(offer) = gear.place_bed_offer(stream, collisions, player, feet, state, now)
        {
            out.push(json!({
                "id": "place_bed",
                "reason": offer.reason,
                "params": json!({}),
                "goal": offer.goal,
                "active_choice": false,
            }));
        }
    } else if let Some(offer) = gear.wool_step_offer(stream, collisions, player, feet, state, now) {
        // One hunt_animals offer reaches the brain. The wool step may carry a
        // live food target instead of bed wool when the player is starving.
        if let Some(existing) = out.iter_mut().find(|o| o["id"] == "hunt_animals") {
            *existing = offer;
        } else {
            out.push(offer);
        }
    }
    let blocked = gear.home_blocked.is_some_and(|(at, until, missing_fill)| {
        now < until && horizontal(at, feet) < 2. && (at[1] - feet[1]).abs() < 1.
            && (!missing_fill || super::repair::fill_material(player).is_none())
    });
    if active_id == Some("go_home") || (blocked && !gear.in_closed_refuge) {
        // The running trip already has a continue offer.
        out.retain(|offer| offer["id"] != "go_home"
            && !(offer["id"] == "follow_route" && offer["params"]["site"] == "home"));
    }
    out
}

mod mining;

fn mined_item_total(map: &BTreeMap<String, u32>) -> u32 {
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
}

fn pickaxe_can_mine_ore(
    id: &str,
    has_any_pick: bool,
    has_stone_plus: bool,
    has_iron_plus: bool,
) -> bool {
    match id {
        "minecraft:coal_ore" | "minecraft:deepslate_coal_ore" => has_any_pick,
        "minecraft:iron_ore"
        | "minecraft:deepslate_iron_ore"
        | "minecraft:copper_ore"
        | "minecraft:deepslate_copper_ore"
        | "minecraft:lapis_ore"
        | "minecraft:deepslate_lapis_ore" => has_stone_plus,
        "minecraft:gold_ore"
        | "minecraft:deepslate_gold_ore"
        | "minecraft:diamond_ore"
        | "minecraft:deepslate_diamond_ore"
        | "minecraft:emerald_ore"
        | "minecraft:deepslate_emerald_ore"
        | "minecraft:redstone_ore"
        | "minecraft:deepslate_redstone_ore" => has_iron_plus,
        _ => has_stone_plus,
    }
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

    fn log_drop_skip(&self, reason: &str, position: Option<[f32; 3]>, now: Duration) {
        let throttled = self
            .drop_skip_log
            .borrow()
            .as_ref()
            .is_some_and(|(last, at)| last == reason && now.saturating_sub(*at) < Duration::from_secs(30));
        if !throttled {
            tracing::info!(
                reason = reason,
                position = ?position,
                "Skipping death-drop return trip"
            );
            *self.drop_skip_log.borrow_mut() = Some((reason.to_owned(), now));
        }
    }

    pub(super) fn note_unreachable_failure(&mut self, reason: &str, now: Duration) {
        if matches!(
            reason,
            "no_reachable_target" | "no_route" | "no_progress" | "pathfind_timeout"
                | "known_ore_out_of_reach"
        ) {
            self.last_unreachable_failure_at = Some(now);
        }
    }

    pub(in crate::play) fn home_center(&self) -> Option<[f32; 3]> {
        self.shelter.as_ref().map(|s| s.center())
    }

    pub(in crate::play) fn refuge_center_in(&self, dimension: i32) -> Option<[f32; 3]> {
        self.shelter
            .as_ref()
            .filter(|s| s.dimension == dimension)
            .map(|s| s.center())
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
        if self.home_reachable_at_night(feet)
            && !self.at_home(feet)
            && !matches!(
                active.choice.as_str(),
                "go_home" | "place_bed" | "sleep_in_bed" | "continue" | "eat" | "heal" | "fight"
            )
            && let Some(home) = self.home_entrance().or_else(|| self.home_center())
        {
            self.pathfind.start_go_home(home, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Sheltering inside our home at night",
            );
            self.pursue(Objective::SecureShelter, "Sheltering inside our home at night");
            return MenuOutcome::Active;
        }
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
                if self.dark && self.in_closed_refuge && !self.home_adopted_now() {
                    self.goal = None;
                    self.staying_home = true;
                    self.holding_now = true;
                    if self.indoors_since.is_none_or(|(trip, _)| trip != active.started_at) {
                        self.indoors_since = Some((active.started_at, now));
                    }
                    self.pursue(Objective::Rest, "Brain choice: rest in own refuge");
                    self.note("Sheltered behind a closed door until daylight");
                    return MenuOutcome::Active;
                } else if self.in_closed_refuge || state.shelter_closed {
                    self.indoors_since = None;
                    self.goal = Some(feet);
                    self.rest_cooldown_until = now + Duration::from_secs(120);
                    self.pursue(Objective::Rest, "Brain choice: rest in own refuge");
                    self.note("Resting in own refuge");
                    Ok("resting in cover")
                } else if self.health_fraction.is_some_and(|h| h < 0.7) {
                    self.goal = Some(feet);
                    self.rest_cooldown_until = now + Duration::from_secs(120);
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
                if !state.threats.is_empty() || escaping {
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
                // A served hide at night far from home with no closed refuge
                // is the night pocket's job (dig, seal, verify, hold to
                // dawn), not a dig-in here: dig-in refuses the built basin
                // at spawn, so hide failed and was re-served all night on
                // R44 while the player died in the open.
                let far_from_home = self
                    .home_center()
                    .or_else(|| self.home_entrance())
                    .is_some_and(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]) > 30.);
                if self.dark
                    && far_from_home
                    && !self.in_closed_refuge
                    && self.tick_night_pocket(stream, collisions, player, feet, now, true)
                {
                    self.pursue(Objective::Escape, "Brain choice: hide far from home, night pocket");
                    return MenuOutcome::Active;
                }
                if self.home_reachable_at_night(feet)
                    && let Some(home) = self.home_entrance().or_else(|| self.home_center())
                {
                    self.pathfind.start_go_home(home, now);
                    let _ = self.tick_pathfind_drive(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Sheltering inside our home at night",
                    );
                    self.pursue(Objective::SecureShelter, "Sheltering inside our home at night");
                    return MenuOutcome::Active;
                }
                if self.dig_in(stream, collisions, player, feet, now, true, true, true) {
                    Ok("dig-in started")
                } else if let Some(reason) = self.dig_refusal {
                    Err(reason)
                } else {
                    Err("no_ground")
                }
            }
            "go_home" => {
                if self.shell_repair_due(stream, collisions, player, feet, now) {
                    self.door_hands_off = true;
                    self.pursue(Objective::SecureShelter, "Brain choice: go home");
                    return MenuOutcome::Active;
                }
                let arrived = state.home.is_some_and(|home| horizontal(feet, home) <= 6.)
                    || self.home_entrance().is_some_and(|door| horizontal(feet, door) <= 2.)
                    || self.shelter.as_ref().is_some_and(|site| site.contains(feet));
                if arrived {
                    self.clear_pathfind_flags();
                    let mut done = active;
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.active_decision = None;
                    return MenuOutcome::Finished(record);
                }
                if self.needs_surface_digout(feet, now) {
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
            "gather_wood" => Err("gather_unavailable"),
            "equip" => {
                let item = super::contract_v3::param_recipe_or_item(&active.params).unwrap_or_default();
                let worn = super::outfit::worn_outfit_map(player);
                if let Some((slot, _)) = worn.iter().find(|(_, id)| id.as_str() == item) {
                    super::close(player);
                    self.record_brain_execution(choice, now, self.last_tick);
                    let mut done = active.clone();
                    done.succeeded = true;
                    let mut record = self.decision_record(&done, "succeeded", None, player);
                    record["delta"]["equipment"] = json!({"slot":slot,"item":item});
                    tracing::info!(item, slot = *slot, "Server confirmed worn outfit piece");
                    self.active_decision = None;
                    return MenuOutcome::Finished(record);
                } else if now.saturating_sub(active.started_at) >= Duration::from_secs(12) {
                    Err("equip_unconfirmed")
                } else if player.inventory.ledger().pending_request_count() != 0 {
                    Ok("equip_pending")
                } else if super::outfit::best_unequipped_upgrade(stream, player)
                    .is_none_or(|(_, _, _, id)| id != item)
                {
                    Err("upgrade_unavailable")
                } else {
                    if player.inventory.ledger().window_kind().is_some() {
                        super::close(player);
                    } else {
                        self.equip_outfit(stream, player, now);
                    }
                    Ok("equip_pending")
                }
            }
            "mine" => {
                let has_any_pick = super::count(player, |id| id.ends_with("_pickaxe")) > 0;
                if !has_any_pick {
                    self.mine_drop_cell = None;
                    return self.finish_decision("no_pickaxe", now, stream, player, feet);
                }
                let has_stone_plus_pick =
                    super::count(player, super::crafting::is_stone_or_better_pickaxe) > 0;
                let has_iron_plus_pick = super::count(player, |id| {
                    matches!(
                        id,
                        "minecraft:iron_pickaxe"
                            | "minecraft:diamond_pickaxe"
                            | "minecraft:netherite_pickaxe"
                    )
                }) > 0;
                let requested = active.params.get("ore").and_then(Value::as_str);
                let iron = matches!(requested, Some(mining::IRON | "iron" | "minecraft:deepslate_iron_ore"));
                let stone = requested == Some(mining::STONE);
                let stair = requested == Some(mining::STAIR);
                if (iron || stair) && !has_stone_plus_pick {
                    return self.finish_decision("stone_pickaxe_required", now, stream, player, feet);
                }
                if stair && let Some(pinned) = active.pinned_target
                    && matches!(terrain::identifier(stream, collisions, pinned), Some("minecraft:air" | "minecraft:cave_air"))
                {
                    let goal = [pinned[0] as f32 + 0.5, pinned[1] as f32, pinned[2] as f32 + 0.5];
                    if !dark && feet[1] > goal[1] + 0.8 && horizontal(feet, goal) > 0.5
                        && now.saturating_sub(active.started_at) < Duration::from_secs(10)
                    {
                        self.goal = Some(goal);
                        self.record_brain_execution(choice, now, self.last_tick);
                        return MenuOutcome::Active;
                    }
                    self.record_brain_execution(choice, now, self.last_tick);
                    let mut done = active.clone();
                    done.succeeded = true;
                    let mut record = self.decision_record(&done, "succeeded", None, player);
                    record["delta"]["world"] = json!({"cell":pinned,"before":active.params.get("block")
                        .and_then(|b| b.get("item")), "after":terrain::identifier(stream,collisions,pinned)});
                    self.active_decision = None;
                    return MenuOutcome::Finished(record);
                }
                // If our pinned ore/stone block just broke, collect its dropped item
                // before picking another block or failing out.
                if let Some(pinned) = active.pinned_target
                    && !terrain::identifier(stream, collisions, pinned)
                        .is_some_and(super::terrain::natural_solid)
                {
                    if let Some(curr) = self.active_decision.as_mut() {
                        curr.pinned_target = None;
                    }
                    self.mine_drop_cell = Some((active.decision_id.clone(), pinned, now));
                }
                let inv_now = inventory_snapshot(player);
                let already_mined = mining::gained(&active, &inv_now);
                if already_mined {
                    self.mine_drop_cell = None;
                    self.record_brain_execution(choice, now, self.last_tick);
                    let mut done = active.clone();
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.active_decision = None;
                    return MenuOutcome::Finished(record);
                }
                if let Some((ref drop_dec, drop_cell, broke_at)) = self.mine_drop_cell {
                    let same_decision = *drop_dec == active.decision_id;
                    let drop_origin = [
                        drop_cell[0] as f32 + 0.5,
                        drop_cell[1] as f32,
                        drop_cell[2] as f32 + 0.5,
                    ];
                    if same_decision && now.saturating_sub(broke_at) < Duration::from_secs(8) {
                        let nearby_drop = stream
                            .authority()
                            .remote_actors()
                            .filter(|actor| {
                                !actor.life().dead
                                    && matches!(
                                        &actor.kind,
                                        protocol::ActorKind::Entity { identifier }
                                            if identifier.as_ref() == "minecraft:item"
                                    )
                                    && distance(drop_origin, actor.position) <= 6.
                                    && !terrain::constructed_near(
                                        stream,
                                        collisions,
                                        actor.position.map(|v| v.floor() as i32),
                                        2,
                                    )
                            })
                            .min_by(|a, b| {
                                distance(feet, a.position)
                                    .total_cmp(&distance(feet, b.position))
                            })
                            .map(|actor| actor.position);
                        if let Some(drop_pos) = nearby_drop {
                            super::close(player);
                            match self.go_to_with_pathfind(
                                stream,
                                collisions,
                                player,
                                feet,
                                now,
                                drop_pos,
                                1.0,
                                "Pathfind: collecting mined ore",
                            ) {
                                super::hunt::HuntPath::Failed(_) => {
                                    self.mine_drop_cell = None;
                                }
                                super::hunt::HuntPath::Active | super::hunt::HuntPath::Arrived => {
                                    self.pursue(
                                        Objective::ImproveTools,
                                        "Brain choice: collect mined ore",
                                    );
                                    self.note("Collecting mined ore drop");
                                    self.record_brain_execution(choice, now, self.last_tick);
                                    return MenuOutcome::Active;
                                }
                            }
                        } else if now.saturating_sub(broke_at) < Duration::from_secs(2) {
                            self.goal = Some(drop_origin);
                            self.pursue(
                                Objective::ImproveTools,
                                "Brain choice: collect mined ore",
                            );
                            self.note("Waiting for mined ore drop");
                            self.record_brain_execution(choice, now, self.last_tick);
                            return MenuOutcome::Active;
                        } else {
                            self.mine_drop_cell = None;
                        }
                    } else {
                        self.mine_drop_cell = None;
                    }
                }
                if !stone && !stair && super::contract_v3::param_block_cell(&active.params).is_none()
                    && let Some(outcome) = self.known_ore_travel(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    &active,
                    &state.iron_ore_cells,
                ) {
                    return outcome;
                }
                let mineable_ores: Vec<[i32; 3]> = state
                    .ore_cells
                    .iter()
                    .copied()
                    .filter(|&cell| {
                        terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                            pickaxe_can_mine_ore(
                                id,
                                has_any_pick,
                                has_stone_plus_pick,
                                has_iron_plus_pick,
                            )
                        })
                    })
                    .collect();
                let target = if stair {
                    let cut = mining::stair(stream, collisions, feet, &state);
                    if cut.is_none() || cut != super::contract_v3::param_block_cell(&active.params) {
                        return self.finish_decision("stair_no_longer_safe", now, stream, player, feet);
                    }
                    cut
                } else if iron || stone {
                    let cells = if iron { &state.iron_ore_cells } else { &state.stone_cells };
                    let valid = |cell| terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                        if iron { matches!(id, mining::IRON | "minecraft:deepslate_iron_ore") }
                        else { id == mining::STONE }
                    });
                    let found = if let Some(cell) = super::contract_v3::param_block_cell(&active.params) {
                        (cells.contains(&cell) && valid(cell)).then_some(cell)
                    } else { active.pinned_target.filter(|&cell| valid(cell)).or_else(|| {
                        let cells = cells.iter().copied().filter(|&cell| valid(cell)).collect::<Vec<_>>();
                        self.reachable_target(stream, collisions, feet, now, &cells).map(|(_,cell,_)| cell)
                    }) };
                    if found.is_none() {
                        return self.finish_decision("requested_resource_unreachable", now, stream, player, feet);
                    }
                    found
                } else { super::contract_v3::param_block_cell(&active.params).or_else(|| {
                    active.pinned_target.filter(|&cell| {
                        terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                            super::terrain::natural_solid(id)
                                && (!id.ends_with("_ore")
                                    || pickaxe_can_mine_ore(
                                        id,
                                        has_any_pick,
                                        has_stone_plus_pick,
                                        has_iron_plus_pick,
                                    ))
                        })
                    })
                }) };
                let (pos, cell) = if let Some(cell) = target {
                    let pos = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
                    (pos, cell)
                } else if let Some((pos, cell, _)) = has_stone_plus_pick
                    .then(|| self.reachable_target(stream, collisions, feet, now, &state.iron_ore_cells))
                    .flatten()
                    .or_else(|| self.reachable_target(stream, collisions, feet, now, &mineable_ores))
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
                        if !iron && !stone && !stair {
                            super::close(player);
                        }
                        // Out of reach, walk there on a planned route. The
                        // older navigator circled one spot by the house for a
                        // minute and a half and never reported the blocked way.
                        let eye = [feet[0], feet[1] + 1.62, feet[2]];
                        let reach: f32 = (0..3)
                            .map(|i| (cell[i] as f32 + 0.5 - eye[i]).powi(2))
                            .sum::<f32>()
                            .sqrt();
                        if reach > super::INTERACTION_DISTANCE - 0.3 {
                            super::close(player);
                            match self.go_to_with_pathfind(
                                stream,
                                collisions,
                                player,
                                feet,
                                now,
                                pos,
                                2.,
                                "Pathfind: walking to ore",
                            ) {
                                super::hunt::HuntPath::Failed(reason) => {
                                    self.rejected.push((cell, now + Duration::from_secs(120)));
                                    return self.finish_decision(reason, now, stream, player, feet);
                                }
                                super::hunt::HuntPath::Active => {
                                    self.pursue(
                                        Objective::ImproveTools,
                                        "Brain choice: walk to ore",
                                    );
                                    self.record_brain_execution(choice, now, self.last_tick);
                                    return MenuOutcome::Active;
                                }
                                super::hunt::HuntPath::Arrived => {}
                            }
                        }
                        if iron || stone || stair {
                            if let Some(curr) = self.active_decision.as_mut() {
                                curr.pinned_target = Some(cell);
                            }
                            let pick = items(player)
                                .filter(|(_, id, _)| id.ends_with("_pickaxe"))
                                .max_by_key(|(_, id, _)| super::tool_tier(id))
                                .map(|(slot, _, _)| slot);
                            if let Some(slot) = pick && !super::equip(player, slot, stream.local_player_runtime_id()) {
                                self.record_brain_execution(choice, now, self.last_tick);
                                return MenuOutcome::Active;
                            }
                        }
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
                        if !iron && !stone && !stair {
                            super::select_tool(player, if is_soil { "_shovel" } else { "_pickaxe" });
                        }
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
                if !self.home_adopted_now()
                    && self.refuge_ready(stream, collisions)
                    && (self.camp.rooms == 0 || self.room_needs_digging(stream, collisions))
                {
                    match self.execute_excavate_room0(stream, collisions, player, feet, now) {
                        Ok(true) => Ok("room0_excavated"),
                        Ok(false) => Ok("excavating_room0"),
                        Err(reason) => Err(reason),
                    }
                } else if self.build_shelter(stream, collisions, player, feet, now) {
                    self.pursue(Objective::BuildHome, "Brain choice: build shelter");
                    let excavated_without_door = !self.home_adopted_now()
                        && self.shelter.as_ref().is_some_and(|site| {
                            site.dimension == dimension
                                && site.loaded(stream, collisions)
                                && site.intact_shell(stream, collisions)
                                && site.room_clear(stream, collisions)
                                && !site.has_door(stream, collisions)
                                && super::count(player, super::door) == 0
                        });
                    if excavated_without_door {
                        Ok("shelter_excavated")
                    } else {
                        Ok("building shelter")
                    }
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
                if active.params.get("kind").and_then(|v| v.as_str()) == Some("recover_drops") {
                    match self.recover_drops(stream, collisions, player, feet, now) {
                        Some(super::hunt::FoodChoiceStep::Succeeded) => {
                            Ok("recover_drops_succeeded")
                        }
                        Some(super::hunt::FoodChoiceStep::Failed(reason)) => Err(reason),
                        _ => Ok("recover_drops_in_progress"),
                    }
                } else if let Some(pos) = super::contract_v3::param_position(&active.params)
                    .or_else(|| state.nearest.get("dropped_items").copied())
                    .filter(|pos| self.within_day_home_radius(*pos))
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
                    .filter(|goal| self.within_day_home_radius(*goal))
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
                let epoch = super::super::progress::stamp();
                let goal = super::contract_v3::param_position(&active.params).or_else(|| {
                    match site {
                        Some("home") => state.home,
                        Some("spawn") => site_vec("spawn"),
                        Some("exit") => site_vec("exit"),
                        Some(name) => super::super::map_memory::landmark_group(name)
                            .and_then(|group| {
                                self.map_memory
                                    .nearest(dimension, feet, epoch, group, None)
                            })
                            .map(|(sighting, _)| sighting.position),
                        _ => None,
                    }
                });
                if let Some(goal) = goal {
                    if !self.within_day_home_radius(goal) {
                        return self.finish_decision("outside_day_radius", now, stream, player, feet);
                    }
                    if now.saturating_sub(active.started_at) >= Duration::from_secs(45) {
                        return self.finish_decision("route_timeout", now, stream, player, feet);
                    }
                    if active.params.get("known").and_then(Value::as_bool) == Some(true) {
                        super::close(player);
                        match self.go_to_with_pathfind(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            goal,
                            4.,
                            "Pathfind: walking to remembered landmark",
                        ) {
                            super::hunt::HuntPath::Failed(reason) => {
                                self.mark_known_target_stale(dimension, goal, epoch);
                                return self.finish_decision(reason, now, stream, player, feet);
                            }
                            super::hunt::HuntPath::Active => {
                                self.pursue(Objective::Escape, "Brain choice: walk to known landmark");
                                self.note("Walking to remembered landmark");
                                self.record_brain_execution("follow_route", now, self.last_tick);
                                return MenuOutcome::Active;
                            }
                            super::hunt::HuntPath::Arrived => {}
                        }
                    }
                    self.goal = Some(goal);
                    self.pursue(Objective::Escape, "Brain choice: follow route");
                    self.note("Following route");
                    Ok("route started")
                } else {
                    Err("unknown_site")
                }
            }
            "work_on_monument" => {
                match self.execute_work_on_monument(stream, collisions, player, feet, &active, now) {
                    Ok(true) => Ok("monument_succeeded"),
                    Ok(false) => Ok("monument_in_progress"),
                    Err(reason) => Err(reason),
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
        let logs_gained = log_total(&inv) > log_total(&active.before_inventory);
        let mined_gained = mining::gained(&active, &inv);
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
                "collect_drops" => {
                    if active.params.get("kind").and_then(|v| v.as_str()) == Some("recover_drops") {
                        reason == "recover_drops_succeeded"
                    } else {
                        item_gained
                    }
                }
                "gather_wood" => logs_gained,
                "dig_out" => self.surface_reached(now),
                "mine" => mined_gained,
                "craft" => reason == "craft_succeeded",
                "sleep_in_bed" => reason == "sleep_succeeded",
                    "hide" => self.hide.is_some() && (self.hide_at_floor || self.hide_cuts.len() >= 3),
                "go_home" => {
                    if self.home_adopted_now() {
                        let entrance = self.home_entrance();
                        state.home.is_some_and(|home| horizontal(feet, home) <= 2.)
                            || entrance.is_some_and(|door| horizontal(feet, door) <= 2.)
                    } else if self.dark {
                        self.in_closed_refuge || (self.walled_in
                            && now.saturating_sub(active.started_at) >= Duration::from_secs(60))
                    } else {
                        self.in_closed_refuge
                            || self.shelter.as_ref().is_some_and(|site| {
                                site.contains(feet) && !site.has_door(stream, collisions)
                            })
                    }
                },
                "follow_route" => {
                    let site = active.params.get("site").and_then(|v| v.as_str());
                    let target = match site {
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
                    let reach = if active.params.get("known").and_then(Value::as_bool) == Some(true) {
                        4.
                    } else if site == Some("home") && self.shelter.is_none() {
                        16.
                    } else {
                        2.
                    };
                    target.is_some_and(|goal| horizontal(feet, goal) <= reach)
                }
                "explore" => moved >= 18.,
                "flee" => {
                    let sheltered = self
                        .flee_refuge(stream, collisions, feet)
                        .is_some_and(|home| horizontal(feet, home) <= 2.);
                    let outran = moved >= 8.
                        && state
                            .threats
                            .first()
                            .and_then(|t| t["distance"].as_f64())
                            .is_none_or(|d| d > 16.);
                    sheltered || outran
                }
                "rest" => self.in_closed_refuge || state.shelter_closed || health_up,
                "fight" => state.threats.is_empty(),
                "build_shelter" => match reason {
                    "excavating_room0" => false,
                    "room0_excavated" | "shelter_excavated" => true,
                    _ => self.in_closed_refuge,
                },
                "place_bed" => reason == "place_bed_succeeded",
                "work_on_monument" => reason == "monument_succeeded" || monument_gained,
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

    /// Walk to a remembered ore before mining it. Returns `None` once the ore
    /// is inside the local terrain scan, so the normal mining executor takes
    /// over; otherwise returns an active walk or a named failure.
    fn known_ore_travel(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        active: &ActiveDecision,
        local_iron: &[[i32; 3]],
    ) -> Option<MenuOutcome> {
        let dimension = stream.current_dimension();
        let want = active.params.get("ore").and_then(|v| v.as_str());
        let ore = match want {
            Some("iron") | Some("minecraft:iron_ore") | Some("minecraft:deepslate_iron_ore") => {
                Some("iron")
            }
            Some("coal") | Some("minecraft:coal_ore") => Some("coal"),
            Some("copper") | Some("minecraft:copper_ore") => Some("copper"),
            _ => None,
        };
        let goal = active.params.get("goal").and_then(super::super::map_memory::parse_position);
        let travelling = active.params.get("known").and_then(Value::as_bool) == Some(true) || goal.is_some();
        if !travelling || !local_iron.is_empty() {
            return None;
        }
        let epoch = super::super::progress::stamp();
        let want_kind = ore.map(|o| format!("{o}_ore"));
        let mut candidates: Vec<super::super::map_memory::Sighting> = self
            .map_memory
            .sightings
            .iter()
            .filter(|s| {
                s.dimension == dimension
                    && s.group == "ore"
                    && s.stale_at.is_none()
                    && s.expires_at.is_none_or(|until| until > epoch)
                    && want_kind
                        .as_ref()
                        .is_none_or(|kind| s.detail == *kind || s.kind == *kind)
            })
            .cloned()
            .collect();
        candidates.sort_by(|a, b| {
            let da = horizontal(feet, a.position) + (a.position[1] - feet[1]).abs() * 0.5;
            let db = horizontal(feet, b.position) + (b.position[1] - feet[1]).abs() * 0.5;
            da.total_cmp(&db)
        });
        if let Some(goal) = goal {
            if let Some(idx) = candidates
                .iter()
                .position(|s| horizontal(s.position, goal) <= 3.)
            {
                candidates.swap(0, idx);
            } else {
                candidates.insert(0, super::super::map_memory::Sighting {
                    kind: want_kind.clone().unwrap_or_else(|| "iron_ore".to_owned()),
                    group: "ore".to_owned(),
                    detail: ore.unwrap_or("iron").to_owned(),
                    dimension,
                    position: goal,
                    at: epoch,
                    expires_at: None,
                    stale_at: None,
                });
            }
        }
        let mut last_reason = "known_ore_out_of_reach";
        for sighting in candidates.iter().take(8).cloned() {
            let cell = sighting.position.map(|v| v.floor() as i32);
            let confirmed_gone = super::terrain::identifier(stream, collisions, cell)
                .is_some_and(|id| {
                    super::super::map_memory::block_sighting(id)
                        .is_none_or(|(kind, group, _)| {
                            kind != sighting.kind || group != sighting.group
                        })
                });
            if confirmed_gone {
                self.mark_known_target_stale(dimension, sighting.position, epoch);
                continue;
            }
            if horizontal(feet, sighting.position) > SCAN_RADIUS as f32 - 2. {
                super::close(player);
                self.goal = Some(sighting.position);
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    sighting.position,
                    3.5,
                    "Pathfind: walking to remembered ore",
                ) {
                    super::hunt::HuntPath::Failed(reason) => {
                        self.mark_known_target_stale(dimension, sighting.position, epoch);
                        last_reason = reason;
                        continue;
                    }
                    super::hunt::HuntPath::Active => {
                        self.pursue(Objective::ImproveTools, "Brain choice: walk to remembered ore");
                        self.note("Walking to remembered ore");
                        self.record_brain_execution("mine", now, self.last_tick);
                        return Some(MenuOutcome::Active);
                    }
                    super::hunt::HuntPath::Arrived => {}
                }
            }
            return None;
        }
        Some(self.finish_decision(last_reason, now, stream, player, feet))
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
        feet: [f32; 3],
    ) -> MenuOutcome {
        let Some(mut active) = self.active_decision.take() else {
            return MenuOutcome::None;
        };
        active.succeeded = false;
        active.failure_reason = Some(reason.to_owned());
        if active.choice == "flee" && reason == "route_timeout" {
            self.flee_timeouts = self.flee_timeouts.saturating_add(1);
        }
        if active.choice == "go_home"
            && matches!(reason, "no_route" | "no_progress" | "no_material" | "pathfind_timeout")
        {
            self.home_blocked = Some((feet, now + Duration::from_secs(30), reason == "no_material"));
        }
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
