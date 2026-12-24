//! Incremental routes through the live collision world, shared by following and exploration.
use sim::{Aabb, BlockPhysicsFlags, CollisionWorld, Vec3};
use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, VecDeque},
    time::{Duration, Instant},
};

type Cell = [i32; 3];
pub(super) const RADIUS: i32 = 16;
pub(super) const MAX_DROP: f32 = 2.;
/// Largest planned fall: three blocks costs no health in vanilla.
pub(crate) const PLANNED_DROP: f32 = 3.;
const MAX_NODES: usize = 2048;
const WIDE_RADIUS: i32 = 48;
const WIDE_NODES: usize = 16384;
const STALL_GOAL_DISTANCE: f32 = 32.;
const STALL_IMPROVEMENT: f32 = 4.;
const STALL_TIME: Duration = Duration::from_secs(45);
const MEMORY_CELLS: usize = 8192;
/// Dig cells remembered after a structure-guard refusal. Enough to
/// cover a long wood trip without forgetting the cell that stalled it.
const REFUSED_DIGS: usize = 64;
/// Search time per frame. The player stands still until the search
/// ends, and a slow machine spends over a millisecond on one step, so
/// this favors finishing the search over the frame rate while it runs.
const SEARCH_SLICE: Duration = Duration::from_millis(20);

fn interaction_reachable(world: &sim::PaletteWorld<'_>, feet: [f32; 3], target: Cell) -> bool {
    let eye = Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
    let aim = Vec3::new(
        target[0] as f64 + 0.5,
        target[1] as f64 + 0.5,
        target[2] as f64 + 0.5,
    );
    let delta = aim - eye;
    let distance = delta.length_squared().sqrt();
    if distance < 0.01 || distance > f64::from(super::super::gear::INTERACTION_DISTANCE) {
        return false;
    }
    world
        .block_interaction_ray_current(eye, delta * (1. / distance), distance + 0.1)
        .ok()
        .flatten()
        .is_some_and(|hit| hit.block_pos == target)
}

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
pub(crate) fn standing(
    world: &impl CollisionWorld,
    x: f32,
    z: f32,
    from_y: f32,
) -> Option<[f32; 3]> {
    standing_with_drop(world, x, z, from_y, MAX_DROP)
}

/// Standing search with a caller-chosen drop limit. The route search
/// uses a three-block limit: a three-block fall is the largest that
/// costs no health, and ravine crossings need it as a planned move
/// rather than an accidental fall.
/// Whether a diagonal step is unsafe because one of the two cells sharing an
/// edge with both ends drops into a pit. A solid cell, water and unknown
/// terrain are all acceptable; only a known air column deeper than MAX_DROP
/// below the lower end is refused. Straight steps never call this.
pub(crate) fn diagonal_pit(
    world: &impl CollisionWorld,
    stream: &chunk_pipeline::WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    from: [i32; 3],
    dx: i32,
    dz: i32,
    lower_y: f32,
) -> bool {
    let blocks = super::super::gear::terrain::Blocks::of(stream);
    diagonal_pit_in(
        world,
        |cell| blocks.identifier(collisions, cell),
        from,
        dx,
        dz,
        lower_y,
    )
}

/// [`diagonal_pit`] over any block data.
pub(crate) fn diagonal_pit_in<'s>(
    world: &impl CollisionWorld,
    identifier: impl Fn([i32; 3]) -> Option<&'s str>,
    from: [i32; 3],
    dx: i32,
    dz: i32,
    lower_y: f32,
) -> bool {
    let sides = [[from[0] + dx, from[2]], [from[0], from[2] + dz]];
    sides.into_iter().any(|[x, z]| {
        if standing_with_drop(world, x as f32 + 0.5, z as f32 + 0.5, lower_y, MAX_DROP).is_some() {
            return false;
        }
        let mut known_air = false;
        for down in 0..=MAX_DROP as i32 + 1 {
            let cell = [x, lower_y.floor() as i32 - down, z];
            match identifier(cell) {
                None => return false,
                Some("minecraft:water" | "minecraft:flowing_water") => return false,
                Some("minecraft:air") => known_air = true,
                Some(_) => return false,
            }
        }
        known_air
    })
}

pub(crate) fn standing_with_drop(
    world: &impl CollisionWorld,
    x: f32,
    z: f32,
    from_y: f32,
    max_drop: f32,
) -> Option<[f32; 3]> {
    let footprint = body([x, from_y, z], 1.8);
    let column = Aabb::new(
        Vec3::new(
            footprint.min.x,
            f64::from(from_y - max_drop) - 0.05,
            footprint.min.z,
        ),
        Vec3::new(footprint.max.x, f64::from(from_y) + 1.05, footprint.max.z),
    );
    let mut surfaces = world.collision_boxes(column).ok()?.value;
    surfaces.sort_unstable_by(|a, b| b.max.y.total_cmp(&a.max.y));
    for shape in surfaces {
        if shape.max.y > f64::from(from_y) + 1.01
            || shape.max.y < f64::from(from_y - max_drop) - 0.01
            // A rounded contact with a wall is not support on top of that wall.
            || column.max.x.min(shape.max.x) - column.min.x.max(shape.min.x) <= 0.0001
            || column.max.z.min(shape.max.z) - column.min.z.max(shape.min.z) <= 0.0001
        {
            continue;
        }
        let p = [x, shape.max.y as f32, z];
        // A bad candidate (the top of a door panel is a collision
        // surface, for one) must not abort the whole search: the
        // floor below it is the standing surface the route needs.
        // Skipping the candidate keeps unknown terrain rejected,
        // because no candidate then succeeds.
        if world
            .ensure_movement_origin(Vec3::new(x.into(), shape.max.y + 0.05, z.into()))
            .is_err()
        {
            continue;
        }
        let bounds = body(p, 1.8);
        let Ok(collisions) = world.collision_boxes(bounds) else {
            continue;
        };
        if collisions.value.iter().any(|s| obstructs(bounds, *s)) {
            continue;
        }
        let mut unsafe_material = false;
        for bx in (footprint.min.x.floor() as i32)..=(footprint.max.x.floor() as i32) {
            for bz in (footprint.min.z.floor() as i32)..=(footprint.max.z.floor() as i32) {
                for by in ((p[1] - 0.05).floor() as i32)..=((p[1] + 1.79).floor() as i32) {
                    let Ok(sample) = world.block_physics([bx, by, bz]) else {
                        unsafe_material = true;
                        break;
                    };
                    unsafe_material |= sample.layers.iter().any(|f| {
                        (f.fluid_height_blocks > 0.
                            && f64::from(by) + f.fluid_height_blocks > f64::from(p[1]) + 0.02)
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

/// Cost of berry bushes touching an actor's body at `point`: every cell the
/// body overlaps at feet and head height, excluding the cell it starts in.
/// One shared query for the route search and the retreat search.
pub(super) fn berry_body_cost(
    world: &impl CollisionWorld,
    point: [f32; 3],
    start: [f32; 3],
) -> u32 {
    let start_cell = start.map(|v| v.floor() as i32);
    let min_x = (point[0] - 0.3).floor() as i32;
    let max_x = (point[0] + 0.3).floor() as i32;
    let min_z = (point[2] - 0.3).floor() as i32;
    let max_z = (point[2] + 0.3).floor() as i32;
    let foot = point[1].floor() as i32;
    let mut cost = 0;
    for x in min_x..=max_x {
        for z in min_z..=max_z {
            for y in foot..=foot + 1 {
                let cell = [x, y, z];
                if cell == start_cell {
                    continue;
                }
                if world
                    .hazard_at(cell)
                    .ok()
                    .flatten()
                    .is_some_and(|q| q.value)
                {
                    cost += 60;
                }
            }
        }
    }
    cost
}

/// Checks the swept body and jump headroom as well as the landing surface.
pub fn passage(world: &impl CollisionWorld, from: [f32; 3], to: [f32; 3]) -> Option<bool> {
    checked_passage(world, from, to).ok()
}

/// Passage check that also verifies landings up to `max_drop` below.
pub fn passage_with_drop(
    world: &impl CollisionWorld,
    from: [f32; 3],
    to: [f32; 3],
    max_drop: f32,
) -> Option<bool> {
    checked_passage_inner(world, from, to, max_drop).ok()
}

fn checked_passage(
    world: &impl CollisionWorld,
    from: [f32; 3],
    to: [f32; 3],
) -> Result<bool, &'static str> {
    checked_passage_inner(world, from, to, MAX_DROP)
}

fn checked_passage_inner(
    world: &impl CollisionWorld,
    from: [f32; 3],
    to: [f32; 3],
    max_drop: f32,
) -> Result<bool, &'static str> {
    let landing =
        standing_with_drop(world, to[0], to[2], from[1], max_drop).ok_or("no supported landing")?;
    if (landing[1] - to[1]).abs() > 0.12 {
        return Err("landing height changed");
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
        .map_err(|_| "unknown swept terrain")?
        .value
        .iter()
        .any(|s| obstructs(sweep, *s))
    {
        return Err("body sweep obstructed");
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
                f64::from(from[1]) + 2.95,
                f64::from(from[2]) + 0.3,
            ),
        );
        if world
            .collision_boxes(head)
            .map_err(|_| "unknown jump headroom")?
            .value
            .iter()
            .any(|s| obstructs(head, *s))
        {
            return Err("jump headroom obstructed");
        }
    }
    Ok(jump)
}

struct Node {
    point: [f32; 3],
    parent: usize,
    cost: u32,
    /// Natural blocks that must be mined before this step can be walked.
    breaks: Vec<Cell>,
}

/// Blocks the native route may mine through: natural terrain and foliage
/// only. Constructed blocks are never route material; `dig_candidate`
/// also vetoes any candidate near them, so another player's build cannot
/// be tunnelled through or undermined by a planned step.
pub(super) fn diggable(id: &str) -> bool {
    super::super::gear::terrain::natural_solid(id)
        || (id.starts_with("minecraft:") && id.ends_with("_leaves"))
}

/// Relative price of mining one block by hand: foliage is quick, soil
/// is moderate, and stone is slow enough that walking around a hill
/// should usually win over tunnelling through it.
fn dig_cost(id: Option<&str>) -> u32 {
    match id {
        Some(id) if id.ends_with("_leaves") => 15,
        Some(
            "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:podzol"
            | "minecraft:rooted_dirt",
        ) => 30,
        _ => 90,
    }
}

fn solid_ground(id: Option<&str>) -> bool {
    id.is_some_and(|id| {
        !matches!(
            id,
            "minecraft:air"
                | "minecraft:water"
                | "minecraft:flowing_water"
                | "minecraft:lava"
                | "minecraft:flowing_lava"
        ) && !super::super::gear::terrain::is_constructed(id)
    })
}

/// Structure-guard verdict for `cell`, cached for the life of one search.
/// The exemption is always empty for route cuts: an ordinary route never
/// mines through a placed block, even one belonging to our own shelter.
fn cached_threat(
    stream: &chunk_pipeline::WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    cell: Cell,
    cache: &mut Search,
) -> bool {
    if let Some(hit) = cache.threat_cache.get(&cell) {
        cache.cache_hits += 1;
        *hit
    } else {
        cache.cache_misses += 1;
        let hit = super::super::gear::terrain::threatens_structure(stream, collisions, cell, &[]);
        cache.threat_cache.insert(cell, hit);
        hit
    }
}

/// Port of the dig-move idea from mature Minecraft pathfinders (a priced
/// move that removes blocking blocks), written against our own collision
/// world: step into the neighbouring column at the same height, one up,
/// or one down once its body cells are cleared of natural blocks.
/// Dig-candidate failure buckets, reported with the search
/// counters: [support, constructed veto, body wet/infeasible,
/// nothing diggable blocking, cut not dry].
fn dig_candidate(
    world: &sim::PaletteWorld<'_>,
    stream: &chunk_pipeline::WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    point: [f32; 3],
    dx: i32,
    dz: i32,
    cache: &mut Search,
    refused: &VecDeque<Cell>,
) -> Option<([f32; 3], Vec<Cell>)> {
    use sim::CollisionWorld;
    let nx = point[0].floor() as i32 + dx;
    let nz = point[2].floor() as i32 + dz;
    for feet_y in [point[1], point[1] + 1., point[1] - 1.] {
        let support = [nx, (feet_y - 0.05).floor() as i32, nz];
        let support_id = super::super::gear::terrain::identifier(stream, collisions, support);
        if !solid_ground(support_id) {
            cache.dig_fail[0] += 1;
            let sample = format!("{support:?}={support_id:?}");
            if cache.support_samples.len() < 5 && !cache.support_samples.contains(&sample) {
                cache.support_samples.push(sample);
            }
            continue;
        }
        let mut breaks = Vec::new();
        let mut feasible = true;
        for cy in support[1] + 1..=support[1] + 3 {
            if cy > support[1] + 2 && feet_y <= point[1] {
                break;
            }
            let cell_box = Aabb::new(
                Vec3::new(nx as f64, cy as f64, nz as f64),
                Vec3::new(nx as f64 + 1., cy as f64 + 1., nz as f64 + 1.),
            );
            let blocking = world
                .collision_boxes(cell_box)
                .is_ok_and(|q| q.value.iter().any(|s| obstructs(cell_box, *s)));
            // Standing body only occupies the two lower cells; the third
            // is jump-arc headroom for the ascending variant.
            if cy == support[1] + 3 && !blocking {
                continue;
            }
            if cy <= support[1] + 2 {
                let wet = world
                    .block_physics([nx, cy, nz])
                    .is_ok_and(|s| s.layers.iter().any(|l| l.fluid_height_blocks > 0.));
                if wet {
                    feasible = false;
                    break;
                }
            }
            if !blocking {
                continue;
            }
            match super::super::gear::terrain::identifier(stream, collisions, [nx, cy, nz]) {
                Some(id) if diggable(id) => breaks.push([nx, cy, nz]),
                _ => {
                    feasible = false;
                    break;
                }
            }
        }
        if !feasible || breaks.is_empty() {
            cache.dig_fail[if feasible { 3 } else { 2 }] += 1;
            continue;
        }
        // Never mine where fluid or lava would pour into the opening.
        let dry = breaks.iter().all(|b| {
            [[1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, 0, 1], [0, 0, -1]]
                .iter()
                .all(|d| {
                    world
                        .block_physics([b[0] + d[0], b[1] + d[1], b[2] + d[2]])
                        .is_ok_and(|s| {
                            s.layers.iter().all(|l| {
                                l.fluid_height_blocks <= 0.
                                    && !l.flags.contains(BlockPhysicsFlags::LAVA)
                            })
                        })
                })
        });
        if !dry {
            cache.dig_fail[4] += 1;
            continue;
        }
        // The structure checks read hundreds of blocks, so they run last,
        // only for a cut that is otherwise possible. The player stands
        // still until the search ends.
        let guard_cell = [nx, support[1] + 1, nz];
        let constructed = if let Some(hit) = cache.constructed_cache.get(&guard_cell) {
            cache.cache_hits += 1;
            *hit
        } else {
            cache.cache_misses += 1;
            let hit = super::super::gear::terrain::constructed_near(
                stream,
                collisions,
                guard_cell,
                2,
            );
            cache.constructed_cache.insert(guard_cell, hit);
            hit
        };
        if constructed {
            cache.dig_fail[1] += 1;
            continue;
        }
        // Nor may the planned cut undermine a build standing
        // above the column it opens.
        if cached_threat(stream, collisions, guard_cell, cache) {
            cache.dig_fail[1] += 1;
            continue;
        }
        // The feet-cell check above is only one cell of the column: the
        // guard refuses the block actually mined, which can sit higher.
        // Skip a cut whose mined cell is guarded, or that a guard already
        // refused on an earlier plan. Another direction stays open.
        if breaks.iter().any(|b| {
            refused.contains(b)
                || (*b != guard_cell && cached_threat(stream, collisions, *b, cache))
        }) {
            cache.dig_fail[1] += 1;
            continue;
        }
        // Mine from eye level outward: at close range the eye-level
        // block hides the one below it from the mining ray.
        let eye_y = (point[1] + 1.62).floor() as i32;
        breaks.sort_by_key(|b| (b[1] - eye_y).abs());
        return Some(([nx as f32 + 0.5, feet_y, nz as f32 + 0.5], breaks));
    }
    None
}
/// Outcome of the most recently finished search, kept for cut-off
/// detection. An unfinished search never replaces it.
#[derive(Clone, Copy)]
pub struct FinishedSearch {
    pub goal: Option<[f32; 3]>,
    pub start: Cell,
    pub expanded: usize,
    pub exhausted: bool,
}

struct Search {
    nodes: Vec<Node>,
    seen: HashMap<Cell, usize>,
    open: BinaryHeap<Reverse<(u32, usize)>>,
    goal: Option<[f32; 3]>,
    interaction: Option<Cell>,
    heading: f32,
    best: usize,
    best_score: f32,
    detour: usize,
    detour_score: f32,
    expanded: usize,
    /// Why neighbour candidates died in this search, so a closed
    /// pocket reports which check sealed it instead of a bare
    /// expanded-node count.
    fail_standing: usize,
    fail_passage: usize,
    dig_fail: [usize; 5],
    support_samples: Vec<String>,
    /// Cell-local structure veto results, valid only for this search. The
    /// two guards are cached separately to keep their fail-count order.
    constructed_cache: HashMap<[i32; 3], bool>,
    threat_cache: HashMap<[i32; 3], bool>,
    /// Berry body cost by landing cell. The excluded start cell is the
    /// expanded node, not a fixed point, but a landing in another column is
    /// never the current node's cell, so the same landing always gets the
    /// same cost within this search.
    berry_cache: HashMap<[i32; 3], u32>,
    cache_hits: usize,
    cache_misses: usize,
    started_at: Instant,
    radius: i32,
    max_nodes: usize,
    wide: bool,
}
impl Search {
    fn new(
        start: [f32; 3],
        goal: Option<[f32; 3]>,
        interaction: Option<Cell>,
        heading: f32,
    ) -> Self {
        Self {
            nodes: vec![Node {
                point: start,
                parent: 0,
                cost: 0,
                breaks: Vec::new(),
            }],
            seen: HashMap::from([(cell(start), 0)]),
            open: BinaryHeap::from([Reverse((0, 0))]),
            goal,
            interaction,
            heading,
            best: 0,
            best_score: goal.map_or(f32::NEG_INFINITY, |g| {
                -horizontal(start, g) - (start[1] - g[1]).abs() * 0.5
            }),
            expanded: 0,
            fail_standing: 0,
            fail_passage: 0,
            dig_fail: [0; 5],
            support_samples: Vec::new(),
            constructed_cache: HashMap::new(),
            threat_cache: HashMap::new(),
            berry_cache: HashMap::new(),
            cache_hits: 0,
            cache_misses: 0,
            started_at: Instant::now(),
            detour: 0,
            detour_score: f32::NEG_INFINITY,
            radius: RADIUS,
            max_nodes: MAX_NODES,
            wide: false,
        }
    }
    fn route(&self) -> (VecDeque<[f32; 3]>, VecDeque<Vec<Cell>>) {
        let mut route = VecDeque::new();
        let mut breaks = VecDeque::new();
        let mut index = self.best;
        while index != 0 {
            route.push_front(self.nodes[index].point);
            breaks.push_front(self.nodes[index].breaks.clone());
            index = self.nodes[index].parent;
        }
        (route, breaks)
    }
}

#[derive(Default)]
pub struct Navigator {
    pub routes_memory: super::routes::Routes,
    pub danger: Vec<([f32; 3], u32)>,
    pub descend_only: bool,
    /// At high health a five-block drop costs two hearts and is
    /// a normal human exit from a wall top; at low health the
    /// usual three-block no-damage limit applies. Set by the
    /// observer from the player's health each work-goal update.
    pub bold_drop: bool,
    pub require_return: bool,
    pub route: VecDeque<[f32; 3]>,
    /// Mine-before-walking blocks, aligned step-for-step with `route`.
    pub route_breaks: VecDeque<Vec<Cell>>,
    /// Structure-guard refusals keyed by dimension and cell. A later
    /// route in that dimension must not mine the cell; the same
    /// coordinates in another dimension are a different place. Neither
    /// `clear_route` nor a dimension change forgets this set.
    refused_digs: VecDeque<(i32, Cell)>,
    /// Terrain may be mined through when the caller has judged digging
    /// safe (no nearby threat, no refuge emergency in progress).
    pub allow_dig: bool,
    /// Sorted cells of the bot's own refuge and its walls. No route cuts
    /// them; the door is the way in and out.
    pub own_refuge: Vec<Cell>,
    pub destination: Option<[f32; 3]>,
    pub pending_crossing: Option<super::swim::WaterCrossing>,
    pub no_route: bool,
    /// Routes `blocked` dropped, newest first: when, the goal, and
    /// how many times that same goal was blocked within twelve
    /// seconds. The previous distinct goal stays so a retreat step
    /// does not erase a tree block. One stall is a normal replan.
    /// `clear_route` does not forget these.
    last_block: Option<(Duration, Option<[f32; 3]>, u8)>,
    previous_block: Option<(Duration, Option<[f32; 3]>, u8)>,
    avoid_shores: Vec<([f32; 3], Duration)>,
    next_crossing_search: Duration,
    search: Option<Search>,
    visits: HashMap<Cell, (u32, Duration)>,
    blocked: HashMap<Cell, Duration>,
    last_cell: Option<Cell>,
    retry_at: Duration,
    pub routes: u64,
    pub recoveries: u64,
    /// Counters from the most recently finished search, carried
    /// into the minute progress report: a pocket whose search
    /// expands a handful of nodes is closed terrain, while a
    /// wide search that still routes one step is a scoring stall.
    last_expanded: usize,
    finished: Option<FinishedSearch>,
    progress_goal: Option<[f32; 3]>,
    progress_best: f32,
    progress_at: Duration,
    progress_last_seen: Duration,
    progress_candidate: Option<([f32; 3], Duration, Duration)>,
    wide_retry_at: Duration,
    stalled: bool,
    last_route_len: usize,
    last_reached: bool,
    last_fail_standing: usize,
    last_fail_passage: usize,
    last_dig_fail: [usize; 5],
    last_support_samples: Vec<String>,
    pub distance: f64,
    previous: Option<[f32; 3]>,
    next_report: Duration,
    last_wait: Option<String>,
    /// Consecutive corner-recovery steps without a real route search.
    corner_steps: u8,
    /// The live search started from the server's own feet on a thin cover.
    thin_cover_origin: bool,
}
impl Navigator {
    /// Deepest fall a route may plan right now.
    pub fn drop_limit(&self) -> f32 {
        if self.bold_drop {
            5.
        } else {
            PLANNED_DROP
        }
    }
    pub fn clear_route(&mut self) {
        self.route.clear();
        self.route_breaks.clear();
        self.search = None;
        self.destination = None;
        self.retry_at = Duration::ZERO;
        self.no_route = false;
    }
    /// Drop the live search after a dimension change. Remembered routes
    /// and refused digs stay, each refusal tied to its own dimension.
    pub fn reset_keeping_memory(&mut self) {
        let routes = std::mem::take(&mut self.routes_memory);
        let refused_digs = std::mem::take(&mut self.refused_digs);
        *self = Self::default();
        self.routes_memory = routes;
        self.refused_digs = refused_digs;
    }
    /// Whether the structure guard refused `cell` in `dimension`.
    pub fn dig_refused(&self, dimension: i32, cell: Cell) -> bool {
        self.refused_digs
            .iter()
            .any(|(recorded, recorded_cell)| *recorded == dimension && *recorded_cell == cell)
    }
    /// Remember a dig the structure guard refused in `dimension`. If the
    /// current route would mine that cell, drop it so the next plan walks
    /// around the refusal instead of retrying it. A refusal in one
    /// dimension does not apply to the same coordinates in another.
    pub fn refuse_dig(&mut self, dimension: i32, cell: Cell) {
        if !self.dig_refused(dimension, cell) {
            if self.refused_digs.len() >= REFUSED_DIGS {
                self.refused_digs.pop_front();
            }
            self.refused_digs.push_back((dimension, cell));
        }
        if self
            .route_breaks
            .iter()
            .any(|breaks| breaks.contains(&cell))
        {
            tracing::info!(
                ?cell,
                "Route skipped a structure-guard refusal and will choose another path"
            );
            self.clear_route();
        }
    }
    /// Walk steps that were already checked one by one, without planning.
    pub fn follow(&mut self, steps: Vec<[f32; 3]>, goal: [f32; 3]) {
        self.clear_route();
        self.route_breaks = steps.iter().map(|_| Vec::new()).collect();
        self.route = steps.into();
        self.destination = Some(goal);
    }
    pub fn avoid_shore(&mut self, shore: [f32; 3], until: Duration) {
        self.avoid_shores.push((shore, until));
    }
    pub fn visit(&mut self, feet: [f32; 3], now: Duration) {
        if let Some(previous) = self.previous {
            let moved = horizontal(previous, feet);
            if moved < 8. {
                self.distance += f64::from(moved);
            } else {
                self.clear_route();
                self.reset_progress();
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
                recoveries = self.recoveries, remaining = self.route.len(), expanded = self.last_expanded,
                routed = self.last_route_len, reached = self.last_reached, fail_standing = self.last_fail_standing,
                fail_passage = self.last_fail_passage, dig_fail = ?self.last_dig_fail,
                support_samples = ?self.last_support_samples, position = ?feet, "Observer navigation progress");
            self.next_report = now + Duration::from_secs(60);
        }
    }
    pub fn blocked(&mut self, now: Duration) {
        let goal = self.destination;
        if let Some(point) = self.route.front() {
            self.blocked
                .insert(cell(*point), now + Duration::from_secs(60));
        }
        self.recoveries += 1;
        tracing::info!(waypoint = ?self.route.front(), recoveries = self.recoveries, "Observer replanning blocked route");
        self.clear_route();
        let fresh = |when: Duration| now.saturating_sub(when) <= Duration::from_secs(12);
        let matching = |entry: Option<(Duration, Option<[f32; 3]>, u8)>| {
            entry.filter(|(when, previous, _)| fresh(*when) && *previous == goal)
        };
        if let Some((_, previous, count)) = matching(self.last_block) {
            self.last_block = Some((now, previous, count.saturating_add(1)));
            return;
        }
        if let Some((_, previous, count)) = matching(self.previous_block) {
            if let Some(current) = self.last_block.filter(|(when, _, _)| fresh(*when)) {
                self.previous_block = Some(current);
            } else {
                self.previous_block = None;
            }
            self.last_block = Some((now, previous, count.saturating_add(1)));
            return;
        }
        if let Some(current) = self.last_block.filter(|(when, _, _)| fresh(*when)) {
            self.previous_block = Some(current);
        } else {
            self.previous_block = None;
        }
        self.last_block = Some((now, goal, 1));
    }

    /// How many times a route toward `center` was blocked in the last
    /// twelve seconds. `center` is a route goal, not a block coordinate.
    pub fn blocks_toward(&self, now: Duration, center: [f32; 3]) -> Option<u8> {
        let same = |goal: [f32; 3]| {
            (goal[0] - center[0]).hypot(goal[2] - center[2]) <= 2.
                && (goal[1] - center[1]).abs() <= 2.
        };
        let fresh = |when: Duration| now.saturating_sub(when) <= Duration::from_secs(12);
        [self.last_block, self.previous_block]
            .into_iter()
            .flatten()
            .find_map(|(when, goal, count)| {
                goal.filter(|recorded| fresh(when) && same(*recorded))
                    .map(|_| count)
            })
    }
    /// The last plan ended without a route and without reaching its
    /// goal. An empty route also means "already there", which is not
    /// a failure.
    pub fn plan_failed(&self) -> bool {
        self.route.is_empty() && self.search.is_none() && self.no_route && !self.last_reached
    }
    pub fn planning(&self) -> bool {
        self.search.is_some()
    }

    /// Track the closest approach to a far goal and whether it has stalled.
    /// Short trips for another goal keep the record for five minutes.
    fn note_progress(&mut self, goal: Option<[f32; 3]>, feet: [f32; 3], now: Duration) {
        let Some(goal) = goal else {
            return;
        };
        let horizontal_goal = horizontal(feet, goal);
        if horizontal_goal <= STALL_GOAL_DISTANCE {
            return;
        }
        let since_seen = now.saturating_sub(self.progress_last_seen);
        let same = self.progress_goal.is_some_and(|g| horizontal(g, goal) <= 8.);
        if !same {
            let since = match self.progress_candidate {
                Some((c, since, seen))
                    if horizontal(c, goal) <= 8.
                        && now.saturating_sub(seen) <= Duration::from_secs(1) =>
                {
                    since
                }
                _ => now,
            };
            let replace = self.progress_goal.is_none()
                || since_seen > Duration::from_secs(300)
                || now.saturating_sub(since) >= Duration::from_secs(10);
            if !replace {
                self.progress_candidate = Some((goal, since, now));
                return;
            }
        }
        if !same || since_seen > Duration::from_secs(300) {
            self.progress_goal = Some(goal);
            self.progress_best = horizontal_goal;
            self.progress_at = now;
            self.progress_last_seen = now;
            self.progress_candidate = None;
            self.stalled = false;
            return;
        }
        // Time spent on something else does not count as time without progress.
        if since_seen > Duration::from_secs(2) {
            self.progress_at += since_seen;
        }
        self.progress_last_seen = now;
        self.progress_candidate = None;
        if horizontal_goal + STALL_IMPROVEMENT < self.progress_best {
            self.progress_best = horizontal_goal;
            self.progress_at = now;
            self.stalled = false;
        } else if self.stalled {
            self.stalled = horizontal_goal > self.progress_best - STALL_IMPROVEMENT;
        } else if now.saturating_sub(self.progress_at) >= STALL_TIME {
            self.stalled = true;
        }
    }

    /// Forget a far-goal progress record after a respawn or teleport.
    fn reset_progress(&mut self) {
        self.progress_goal = None;
        self.progress_candidate = None;
        self.stalled = false;
    }

    /// Whether the current goal has stalled and the terrain safe to search wide.
    fn wide_search(&self, now: Duration) -> bool {
        self.stalled
            && now >= self.wide_retry_at
            && !self.descend_only
            && !self.require_return
            && self.allow_dig
    }

    /// The last finished search. Read-only; never an in-progress one.
    pub fn finished(&self) -> Option<&FinishedSearch> {
        self.finished.as_ref()
    }
    pub fn plan(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        goal: Option<[f32; 3]>,
        interaction: Option<Cell>,
        yaw: f32,
        now: Duration,
    ) {
        self.note_progress(goal, feet, now);
        self.blocked.retain(|_, expiry| *expiry > now);
        if !self.route.is_empty() || now < self.retry_at {
            return;
        }
        if self.search.is_none() {
            // The server rests the bot on thin passable cover
            // (snow and similar) that the collision registry does
            // not collide with, so the feet can sit ~0.17 above
            // the highest collision top. Accepting only surfaces
            // within 0.15 rejected every start on such ground and
            // the corner fallback looped without ever searching.
            let start = match standing(world, feet[0], feet[2], feet[1])
                .filter(|s| {
                    (s[1] - feet[1]).abs() <= 0.15
                        || (feet[1] - s[1] > 0. && feet[1] - s[1] <= 0.3)
                })
            {
                Some(start) => {
                    self.corner_steps = 0;
                    self.thin_cover_origin = false;
                    start
                }
                None if self.corner_steps >= 3 => {
                    // The corner step has been chosen repeatedly with no
                    // progress. A verified floor a bounded drop below is a
                    // usable search start; let `plan` route from it instead
                    // of looping on the same corner escape step forever.
                    match standing_with_drop(world, feet[0], feet[2], feet[1], self.drop_limit())
                        .filter(|s| feet[1] - s[1] <= self.drop_limit() + 0.15)
                    {
                        Some(start) => start,
                        None => {
                            self.corner_steps = 0;
                            self.retry_at = now + Duration::from_secs(3);
                            self.no_route = true;
                            self.last_reached = false;
                            return;
                        }
                    }
                }
                None => {
                    // When perched on a corner or overhang edge where `feet` itself fails clearance,
                    // step directly onto the nearest adjacent verified floor so the player never freezes.
                    let bx = feet[0].floor() as i32;
                    let bz = feet[2].floor() as i32;
                    let escape_step = [
                        (0, 0),
                        (1, 0),
                        (-1, 0),
                        (0, 1),
                        (0, -1),
                        (1, 1),
                        (1, -1),
                        (-1, 1),
                        (-1, -1),
                    ]
                    .into_iter()
                    .filter_map(|(dx, dz)| {
                        standing(
                            world,
                            (bx + dx) as f32 + 0.5,
                            (bz + dz) as f32 + 0.5,
                            feet[1],
                        )
                        .filter(|p| {
                            (p[1] - feet[1]).abs() <= 1.05
                                && horizontal(*p, feet) > super::ARRIVAL_DISTANCE * 2.
                                && !self.blocked.contains_key(&cell(*p))
                                && !(dx != 0
                                    && dz != 0
                                    && diagonal_pit(
                                        world,
                                        stream,
                                        collisions,
                                        [bx, feet[1].floor() as i32, bz],
                                        dx,
                                        dz,
                                        feet[1].min(p[1]),
                                    ))
                        })
                    })
                    .min_by(|a, b| {
                        let a_step = (a[1] - feet[1]).abs() > 0.2;
                        let b_step = (b[1] - feet[1]).abs() > 0.2;
                        a_step
                            .cmp(&b_step)
                            .then_with(|| horizontal(*a, feet).total_cmp(&horizontal(*b, feet)))
                    });
                    if let Some(step) = escape_step {
                        self.last_wait = None;
                        self.no_route = false;
                        self.corner_steps += 1;
                        self.route.push_back(step);
                        self.route_breaks.push_back(Vec::new());
                        tracing::info!(
                            position = ?feet,
                            step = ?step,
                            "Observer stepping off corner/overhang onto nearest verified floor"
                        );
                        return;
                    }
                    // The server can hold a live player on a thin or odd
                    // cover block with no collision shape in the registry.
                    // Its own feet are then the only truthful origin: use
                    // them as the search start and walk one block into open
                    // air so physics can drop the player to real ground.
                    // No placed block is broken.
                    let origin_ok = world
                        .ensure_movement_origin(Vec3::new(
                            feet[0].into(),
                            f64::from(feet[1]) + 0.05,
                            feet[2].into(),
                        ))
                        .is_ok()
                        && world.collision_boxes(body(feet, 1.8)).is_ok();
                    let open_sky = stream
                        .solved_light_at([feet[0], feet[1] + 1., feet[2]])
                        .is_some_and(|(_, sky)| sky >= 12);
                    if origin_ok && open_sky {
                        let under = super::super::gear::terrain::identifier(
                            stream,
                            collisions,
                            [bx, feet[1].floor() as i32 - 1, bz],
                        );
                        tracing::info!(
                            position = ?feet,
                            ?under,
                            "Observer accepting a thin-cover standing origin"
                        );
                        let mut search = Search::new(feet, goal, interaction, yaw);
                        if self.search.replace(search).is_none() {
                            self.retry_at = Duration::ZERO;
                        }
                        self.corner_steps = 0;
                        self.thin_cover_origin = true;
                        self.no_route = false;
                        return;
                    }
                    let floor = [
                        feet[0].floor() as i32,
                        (feet[1] - 0.05).floor() as i32,
                        feet[2].floor() as i32,
                    ];
                    let support = world.block_physics(floor).map(|sample| sample.layers);
                    let mut contact = body(feet, 1.8);
                    contact.min.y = f64::from(feet[1]) - 0.1;
                    contact.max.y = f64::from(feet[1]) + 0.05;
                    let contact = world.collision_boxes(contact).map(|q| q.value);
                    let clearance = world.collision_boxes(body(feet, 1.8)).map(|q| q.value);
                    let reason =
                        format!("support={support:?} contact={contact:?} clearance={clearance:?}");
                    if self.last_wait.as_ref() != Some(&reason) {
                        tracing::warn!(position = ?feet, %reason, "Observer cannot establish standing surface");
                        self.last_wait = Some(reason);
                    }
                    self.retry_at = now + Duration::from_secs(3);
                    self.no_route = true;
                    self.last_reached = false;
                    return;
                }
            };
            self.last_wait = None;
            self.destination = goal;
            // Keep the requested destination stable while following a remembered intermediate step.
            let wide = self.wide_search(now);
            let local_goal = if wide {
                goal
            } else {
                goal.map(|g| self.routes_memory.waypoint(world, feet, g).unwrap_or(g))
            };
            if local_goal != goal {
                tracing::info!(requested = ?goal, waypoint = ?local_goal, "Following remembered route step");
            }
            let mut search = Search::new(start, local_goal, interaction, yaw);
            if wide {
                search.radius = WIDE_RADIUS;
                search.max_nodes = WIDE_NODES;
                search.wide = true;
                tracing::info!(
                    start = ?start,
                    goal = ?local_goal,
                    "Observer starting wide stalled route search"
                );
            }
            // Grid jumps need a centred launch point inside the cleared headroom.
            if let Some(center) = standing(
                world,
                start[0].floor() + 0.5,
                start[2].floor() + 0.5,
                start[1],
            )
            .filter(|p| {
                (p[1] - start[1]).abs() < 0.12
                    && horizontal(*p, start) > 0.05
                    && !self.blocked.contains_key(&cell(*p))
            }) {
                search.nodes.push(Node {
                    point: center,
                    parent: 0,
                    cost: (horizontal(center, start) * 10.).ceil() as u32,
                    breaks: Vec::new(),
                });
                search.seen.insert(cell(center), 1);
                search.open = BinaryHeap::from([Reverse((0, 1))]);
            }
            self.search = Some(search);
        }
        let drop_limit = self.drop_limit();
        let dimension = stream.current_dimension();
        let refused_digs: VecDeque<Cell> = self
            .refused_digs
            .iter()
            .filter(|(recorded, _)| *recorded == dimension)
            .map(|(_, cell)| *cell)
            .collect();
        let search = self.search.as_mut().unwrap();
        let goal_in_daylight = search.goal.is_none_or(|g| {
            stream
                .solved_light_at([g[0], g[1] + 1.0, g[2]])
                .is_none_or(|(_, s)| s >= 10)
        });
        let clock = Instant::now();
        let mut finished = false;
        let mut reached_goal = false;
        let mut limit_hit = false;
        let mut edge_found = false;
        // A slice bounds CPU work, not travel distance; later frames continue the same search.
        let slice = if search.wide { 96 } else { 24 };
        for _ in 0..slice {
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
            if search.wide
                && search.interaction.is_none()
                && ((point[0] - start[0]).abs() >= 47.
                    || (point[2] - start[2]).abs() >= 47.)
            {
                search.best = index;
                edge_found = true;
                finished = true;
                break;
            }
            let reached = if let Some(target) = search.interaction {
                interaction_reachable(world, point, target)
            } else {
                search.goal.is_some_and(|g| {
                    horizontal(point, g) < super::ARRIVAL_DISTANCE && (point[1] - g[1]).abs() < 0.15
                })
            };
            if reached {
                search.best = index;
                reached_goal = true;
                finished = true;
                break;
            }
            if index != 0 {
                let visits = self.visits.get(&cell(point)).map_or(0., |(n, _)| *n as f32);
                let (sin, cos) = search.heading.to_radians().sin_cos();
                let forward = -(point[0] - start[0]) * sin + (point[2] - start[2]) * cos;
                let altitude_penalty =
                    (point[1] - 74.0).max(0.) * 1.5 + (62.0 - point[1]).max(0.) * 2.0;
                let exploration = range + forward * 0.25
                    - visits.min(20.) * 3.
                    - altitude_penalty
                    - cost as f32 * 0.008
                    - self
                        .danger
                        .iter()
                        .filter(|(p, _)| (p[1] - point[1]).abs() < 8.)
                        .map(|(p, n)| (16. - horizontal(*p, point)).max(0.) * (*n as f32))
                        .sum::<f32>();
                if range >= 0.8 && exploration > search.detour_score {
                    search.detour = index;
                    search.detour_score = exploration;
                }
                let score = if let Some(goal) = search.goal {
                    -horizontal(point, goal) - (point[1] - goal[1]).abs() * 0.5 - cost as f32 * 0.05
                } else {
                    exploration
                };
                if score > search.best_score {
                    search.best = index;
                    search.best_score = score;
                }
                if search.goal.is_none()
                    && range >= RADIUS as f32 - 1.
                    && visits == 0.
                    && (62.0..=76.0).contains(&point[1])
                {
                    finished = true;
                    break;
                }
            }
            if search.nodes.len() >= search.max_nodes {
                limit_hit = true;
                finished = true;
                break;
            }
            let base = cell(point);
            // Eight walking directions plus, for cardinal moves that are
            // walled off, a priced dig move through natural blocks. The
            // swept-body check in `passage` spans the full bounding box
            // of a diagonal step, so diagonals cannot cut corners.
            for (dx, dz) in [
                (0, 1),
                (1, 0),
                (0, -1),
                (-1, 0),
                (1, 1),
                (1, -1),
                (-1, 1),
                (-1, -1),
            ] {
                let x = base[0] + dx;
                let z = base[2] + dz;
                if (x - start[0].floor() as i32).abs() > search.radius
                    || (z - start[2].floor() as i32).abs() > search.radius
                {
                    continue;
                }
                let diagonal = dx != 0 && dz != 0;
                let standing_next = standing_with_drop(
                    world,
                    x as f32 + 0.5,
                    z as f32 + 0.5,
                    point[1],
                    drop_limit,
                )
                .filter(|next| !(self.descend_only && next[1] > point[1] + 0.01));
                let mut candidate = match standing_next {
                    Some(next) => match passage_with_drop(world, point, next, drop_limit) {
                        Some(jump) => Some((next, Vec::new(), jump)),
                        None => {
                            search.fail_passage += 1;
                            None
                        }
                    },
                    None => {
                        search.fail_standing += 1;
                        None
                    }
                };
                if candidate.is_none()
                    && !diagonal
                    && self.allow_dig
                    && !self.descend_only
                    && !search.wide
                {
                    candidate = dig_candidate(
                        world,
                        stream,
                        collisions,
                        point,
                        dx,
                        dz,
                        search,
                        &refused_digs,
                    )
                    .filter(|(_, breaks)| {
                        !breaks
                            .iter()
                            .any(|b| self.own_refuge.binary_search(b).is_ok())
                    })
                    .map(|(next, breaks)| (next, breaks, next[1] > point[1] + 0.55));
                }
                let Some((next, breaks, jump)) = candidate else {
                    continue;
                };
                if diagonal
                    && diagonal_pit(
                        world,
                        stream,
                        collisions,
                        cell(point),
                        dx,
                        dz,
                        point[1].min(next[1]),
                    )
                {
                    search.fail_passage += 1;
                    continue;
                }
                let key = cell(next);
                let surface_to_surface =
                    point[1] >= 62.0 && search.goal.is_none_or(|g| g[1] >= 62.0);
                // A planned three-block drop into a gully at y58+ may
                // cross toward high ground beyond it; the one-way-drop
                // veto still guards pit recovery and deeper descents.
                let gully_crossing = next[1] < point[1] - MAX_DROP
                    && next[1] >= 58.
                    && search.goal.is_some_and(|g| g[1] >= 62.);
                if breaks.is_empty()
                    && next[1] < 62.0
                    && passage(world, next, point).is_none()
                    && (self.require_return || (surface_to_surface && !gully_crossing))
                {
                    continue;
                }
                let drop = (point[1] - next[1]).max(0.);
                let visits = self.visits.get(&key).map_or(0, |(n, _)| (*n).min(10));
                let mut hazard = self
                    .danger
                    .iter()
                    .filter(|(p, _)| (p[1] - next[1]).abs() < 8.)
                    .map(|(p, n)| ((12. - horizontal(*p, next)).max(0.) * 2.) as u32 * n)
                    .sum::<u32>();
                // A bush costs health each tick: prefer any other landing,
                // but keep it as a last resort when it is the only way.
                let berry_cell = cell(next);
                let berry = if let Some(hit) = search.berry_cache.get(&berry_cell) {
                    search.cache_hits += 1;
                    *hit
                } else {
                    search.cache_misses += 1;
                    let cost = berry_body_cost(world, next, point);
                    search.berry_cache.insert(berry_cell, cost);
                    cost
                };
                hazard += berry;
                let cur_sky = stream
                    .solved_light_at([point[0], point[1] + 1.0, point[2]])
                    .map_or(15, |(_, s)| s);
                let next_sky = stream
                    .solved_light_at([next[0], next[1] + 1.0, next[2]])
                    .map_or(15, |(_, s)| s);
                let cave_cost = if goal_in_daylight && next_sky < 8 && next_sky <= cur_sky {
                    120
                } else if cur_sky < 12 && next_sky <= cur_sky {
                    25
                } else {
                    0
                };
                let terrain_band_cost = if goal.is_none() {
                    if next[1] < 62.0 {
                        200
                    } else if next[1] > 76.0 && next[1] > point[1] {
                        35
                    } else {
                        0
                    }
                } else if surface_to_surface && next[1] < 62.0 && next[1] < point[1] - 0.1 {
                    450
                } else {
                    0
                };
                let cost = cost
                    + if diagonal { 14 } else { 10 }
                    + breaks
                        .iter()
                        .map(|b| {
                            dig_cost(super::super::gear::terrain::identifier(
                                stream, collisions, *b,
                            ))
                        })
                        .sum::<u32>()
                    + u32::from(jump) * 8
                    + cave_cost
                    + terrain_band_cost
                    // Prefer level or one-block drops, and strongly discourage descending
                    // deeper into sub-surface caves/ravines (Y < 62).
                    + if drop > 1.0 {
                        (drop * 6.).ceil() as u32
                    } else {
                        0
                    }
                    + if next[1] < 62.0 && next[1] < point[1] - 0.1 {
                        60
                    } else if point[1] < 60.0 && next[1] <= point[1] + 0.1 {
                        15
                    } else {
                        0
                    }
                    // Revisited cells cost more on goal trips too: without
                    // this, two ledges facing each other are each the
                    // other's "closest to goal" node and the bot paces
                    // between them until the tree trip times out.
                    + visits * if goal.is_none() { 4 } else { 6 }
                    + hazard
                    // Failed attempts prefer a detour, but do not erase a physically valid exit.
                    + if self.blocked.contains_key(&key) { 80 } else { 0 }
                    + if self.routes_memory.forbidden(point, next) { 120 } else { 0 };
                if search
                    .seen
                    .get(&key)
                    .is_some_and(|&previous| search.nodes[previous].cost <= cost)
                {
                    continue;
                }
                let (sin, cos) = search.heading.to_radians().sin_cos();
                let destination = search.goal.unwrap_or([
                    start[0] - sin * search.radius as f32,
                    start[1],
                    start[2] + cos * search.radius as f32,
                ]);
                let priority = cost + (horizontal(next, destination) * 10.) as u32;
                let next_index = search.nodes.len();
                search.nodes.push(Node {
                    point: next,
                    parent: index,
                    cost,
                    breaks,
                });
                search.seen.insert(key, next_index);
                search.open.push(Reverse((priority, next_index)));
            }
            if clock.elapsed() >= SEARCH_SLICE {
                break;
            }
        }
        if finished {
            // A wall can require moving away from the goal before approaching it.
            // A "best" node within two blocks of the start is the same
            // trap viewed from the other side: the search reached only
            // the edge of an obstacle, so take the exploration detour
            // around it instead of pacing at the edge.
            let detour = (search.best == 0
                || horizontal(search.nodes[search.best].point, search.nodes[0].point) < 2.)
                && search.detour != 0;
            if detour {
                search.best = search.detour;
            }
            if search.wide && !reached_goal && limit_hit {
                let start = search.nodes[0].point;
                let edges: Vec<usize> = (0..search.nodes.len())
                    .filter(|&i| {
                        let p = search.nodes[i].point;
                        (p[0] - start[0]).abs() >= 47. || (p[2] - start[2]).abs() >= 47.
                    })
                    .collect();
                let chosen = search.goal.and_then(|goal| {
                    edges
                        .iter()
                        .copied()
                        .min_by(|&a, &b| {
                            let sa = horizontal(search.nodes[a].point, goal)
                                + search.nodes[a].cost as f32 * 0.02;
                            let sb = horizontal(search.nodes[b].point, goal)
                                + search.nodes[b].cost as f32 * 0.02;
                            sa.total_cmp(&sb)
                        })
                });
                if let Some(index) = chosen {
                    search.best = index;
                    edge_found = true;
                }
            }
            if search.wide && !reached_goal {
                if !edge_found {
                    self.wide_retry_at = now + Duration::from_secs(30);
                }
                tracing::info!(
                    start = ?search.nodes[0].point,
                    goal = ?search.goal,
                    expanded = search.expanded,
                    edge_found,
                    chosen = ?search.nodes[search.best].point,
                    elapsed_ms = search.started_at.elapsed().as_millis(),
                    "Observer wide stalled search finished"
                );
            }
            let exhausted = search.open.is_empty();
            let best_point = search.nodes[search.best].point;
            let river_blocked = !reached_goal
                && !self.descend_only
                && horizontal(feet, best_point) < 4.0
                && search.goal.is_some_and(|g| {
                    (g[1] - feet[1]).abs() < 8.0 && horizontal(best_point, g) > 8.0
                });
            let trapped_island = (exhausted
                && !reached_goal
                && !self.descend_only
                && (search.expanded < 180
                    || search.goal.is_some_and(|g| {
                        (g[1] - feet[1]).abs() < 8.0 && horizontal(best_point, g) > 8.0
                    })))
                || river_blocked;
            if trapped_island && self.pending_crossing.is_none() && now >= self.next_crossing_search
            {
                self.next_crossing_search = now + Duration::from_secs(3);
                self.avoid_shores.retain(|(_, until)| *until > now);
                let points: Vec<[f32; 3]> = search.nodes.iter().map(|n| n.point).collect();
                if let Some(crossing) = super::swim::find_water_crossing(
                    world,
                    &points,
                    &search.seen,
                    feet,
                    search.goal,
                    &self.avoid_shores,
                    now,
                ) {
                    tracing::info!(
                        expanded = search.expanded,
                        launch = ?crossing.launch,
                        water = ?crossing.water_step,
                        shore = ?crossing.shore,
                        "Observer planned water crossing off trapped shore"
                    );
                    self.pending_crossing = Some(crossing);
                }
            }
            (self.route, self.route_breaks) = search.route();
            self.finished = Some(FinishedSearch {
                goal: search.goal,
                start: cell(feet),
                expanded: search.expanded,
                exhausted: exhausted && !reached_goal,
            });
            self.last_expanded = search.expanded;
            self.last_route_len = self.route.len();
            self.last_reached = reached_goal;
            self.last_fail_standing = search.fail_standing;
            self.last_fail_passage = search.fail_passage;
            self.last_dig_fail = search.dig_fail;
            self.last_support_samples = search.support_samples.clone();
            tracing::info!(
                elapsed_ms = search.started_at.elapsed().as_millis(),
                expanded = search.expanded,
                cache_hits = search.cache_hits,
                cache_misses = search.cache_misses,
                "Observer route search finished"
            );
            tracing::debug!(expanded = search.expanded, waypoints = self.route.len(), detour, goal = ?self.route.back(), requested = ?search.goal, interaction = ?search.interaction, "Observer route planned");
            self.search = None;
            if self.route.is_empty() {
                let base = cell(feet);
                let exits: Vec<_> = [(0, 0), (0, 1), (1, 0), (0, -1), (-1, 0)]
                    .into_iter()
                    .map(|(x, z)| {
                        let landing = standing(
                            world,
                            (base[0] + x) as f32 + 0.5,
                            (base[2] + z) as f32 + 0.5,
                            feet[1],
                        );
                        let reason = landing.map(|p| {
                            (
                                checked_passage(world, feet, p),
                                self.blocked.contains_key(&cell(p)),
                            )
                        });
                        ((x, z), landing, reason)
                    })
                    .collect();
                let feet_cell = [base[0], feet[1].floor() as i32, base[2]];
                let section = world::SubChunkKey::new(
                    stream.current_dimension(),
                    feet_cell[0].div_euclid(16),
                    feet_cell[1].div_euclid(16),
                    feet_cell[2].div_euclid(16),
                );
                let section_loaded = stream.collision_store().is_sub_chunk_loaded(section);
                let origin_ok = world
                    .ensure_movement_origin(Vec3::new(
                        feet[0].into(),
                        f64::from(feet[1]) + 0.05,
                        feet[2].into(),
                    ))
                    .is_ok();
                let body_ok = world.collision_boxes(body(feet, 1.8)).is_ok();
                let under = super::super::gear::terrain::identifier(
                    stream,
                    collisions,
                    [feet_cell[0], feet_cell[1] - 1, feet_cell[2]],
                );
                tracing::info!(
                    ?feet,
                    ?exits,
                    ?under,
                    start = ?feet_cell,
                    ?section,
                    section_loaded,
                    origin_ok,
                    body_ok,
                    requested = ?goal,
                    radius = RADIUS,
                    fail_standing = self.last_fail_standing,
                    fail_passage = self.last_fail_passage,
                    dig_fail = ?self.last_dig_fail,
                    "Navigation route request rejected; live exit checks"
                );
                tracing::debug!(
                    ?feet,
                    ?exits,
                    "Navigation exit checks for current live position"
                );
                self.retry_at = now + Duration::from_secs(3);
                self.no_route = true;
                // A thin cover origin has no walkable neighbour: the only
                // non-destructive escape is one checked step into open air
                // so the server drops the player to real ground. Constructed
                // blocks around the knob are never cut.
                if self.thin_cover_origin {
                    let step = [base[0] as f32 + 1.5, feet[1], base[2] as f32 + 0.5];
                    self.route.push_back(step);
                    self.route_breaks.push_back(Vec::new());
                    self.no_route = false;
                    tracing::info!(position = ?feet, ?step, "Observer walking off a thin-cover knob");
                }
            } else {
                self.routes += 1;
                self.no_route = false;
            }
        }
    }
}

/// Bounded route over the live loaded world for a committed wood trip that
/// must stay on the rim. Walking uses the same standing and passage checks as
/// the navigator; natural-only cut steps climb out of a pocket when no walk
/// exists. Never enters the crater floor or the landing pit, and every cell
/// passes the structure guard. Returns the leg chain and dug-block count.
pub(in crate::play) fn plan_rim_route(
    stream: &chunk_pipeline::WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    feet: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
) -> Option<(Vec<[f32; 3]>, usize)> {
    use sim::CollisionWorld;
    use std::collections::{BinaryHeap, HashMap};
    const HORIZON: i32 = 48;
    const MAX_NODES: usize = 4096;
    const MAX_DIGS: u32 = 8;
    // Player-made stone-bricks and water basin where mobs collect. Routes
    // must not enter it again after leaving; the landing hold already
    // avoids the crater landing above it.
    const BASIN_CENTER: [f32; 3] = [-105.0, 51.0, 6.5];
    const BASIN_RADIUS: f32 = 6.0;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let start = standing(&world, feet[0], feet[2], feet[1] + 0.35)?;
    let start_cell = start.map(|v| v.floor() as i32);
    if reached(start) {
        return Some((vec![start], 0));
    }
    let guarded = |cell: [i32; 3]| {
        super::super::gear::terrain::constructed_near(stream, collisions, cell, 2)
            || super::super::gear::terrain::threatens_structure(stream, collisions, cell, &[])
    };
    let basin = |p: [f32; 3]| {
        (p[0] - BASIN_CENTER[0]).hypot(p[2] - BASIN_CENTER[2]) <= BASIN_RADIUS
            && (48.0..=54.0).contains(&p[1])
    };
    let in_pit = |p: [f32; 3]| {
        p[1] < 60.
            || (p[0] + 104.5).hypot(p[2] - 7.5) < 6.
            || basin(p)
    };
    let mut best: HashMap<[i32; 3], (u32, u32)> = HashMap::new();
    let mut parents: HashMap<[i32; 3], ([i32; 3], [f32; 3])> = HashMap::new();
    let mut heap = BinaryHeap::new();
    best.insert(start_cell, (0, 0));
    heap.push(std::cmp::Reverse((0_u32, 0_u32, start_cell)));
    let mut expanded = 0;
    let mut depth: std::collections::HashMap<[i32; 3], u32> = std::collections::HashMap::new();
    depth.insert(start_cell, 0);
    let dirs = [
        (1, 0), (-1, 0), (0, 1), (0, -1),
        (1, 1), (1, -1), (-1, 1), (-1, -1),
    ];
    while let Some(std::cmp::Reverse((cost, digs, cell))) = heap.pop() {
        if expanded >= MAX_NODES {
            break;
        }
        expanded += 1;
        let from = [
            cell[0] as f32 + 0.5,
            cell[1] as f32,
            cell[2] as f32 + 0.5,
        ];
        if (cost, digs) != *best.get(&cell)? {
            continue;
        }
        let steps = depth.get(&cell).copied().unwrap_or(u32::MAX);
        for (dx, dz) in dirs {
            let nx = cell[0] + dx;
            let nz = cell[2] + dz;
            if (nx - start_cell[0]).abs() > HORIZON || (nz - start_cell[2]).abs() > HORIZON {
                continue;
            }
            // Walking and swimming legs may stand on, walk past and swim
            // through placed blocks: constructed_near is too strict here,
            // it vetoes every neighbour of the basin. The guard still
            // forbids digging, breaking or placing near or into them.
            let stand = standing_with_drop(
                &world,
                nx as f32 + 0.5,
                nz as f32 + 0.5,
                from[1] + 0.35,
                PLANNED_DROP,
            );
            let swim = stand.is_none().then(|| {
                let cell = [nx, from[1].floor() as i32, nz];
                let above = [cell[0], cell[1] + 1, cell[2]];
                let id = |p: [i32; 3]| {
                    super::super::gear::terrain::identifier(stream, collisions, p)
                };
                let clear = |p: [i32; 3]| {
                    id(p).is_some_and(|v| {
                        v == "minecraft:air"
                            || v == "minecraft:water"
                            || v == "minecraft:flowing_water"
                    })
                };
                (clear(cell) && clear(above))
                    .then_some([nx as f32 + 0.5, from[1], nz as f32 + 0.5])
            }).flatten();
            let is_swim = stand.is_none() && swim.is_some();
            let Some(next) = stand.or(swim) else {
                continue;
            };
            let rise = next[1] - from[1];
            let drop = from[1] - next[1];
            // Pit cells are allowed only for the first leg, so a start
            // below y 60 can climb out but the route never descends back
            // into the crater or the landing pit afterwards.
            if drop > PLANNED_DROP + 0.01 || (steps >= 1 && in_pit(next)) {
                continue;
            }
            let next_cell = [nx, next[1].floor() as i32, nz];
            let walk = is_swim
                || passage_with_drop(&world, from, next, PLANNED_DROP).is_some();
            let cut = if walk {
                None
            } else {
                // Natural-only cut steps through a blocking column; they
                // also permit a climb of up to two blocks out of the pit.
                let mut breaks = Vec::new();
                let mut ok = true;
                for cy in [next_cell[1], next_cell[1] + 1, next_cell[1] + 2] {
                    let p = [nx, cy, nz];
                    let id = super::super::gear::terrain::identifier(stream, collisions, p);
                    if id.is_some_and(super::super::gear::terrain::natural_solid) {
                        if guarded(p) {
                            ok = false;
                            break;
                        }
                        breaks.push(p);
                    } else if id.is_some_and(|id| id != "minecraft:air") {
                        ok = false;
                        break;
                    }
                }
                ok.then_some(breaks).filter(|b| !b.is_empty() && b.len() <= 2)
            };
            let add_digs = cut.as_ref().map_or(0, |b| b.len() as u32);
            let new_digs = digs + add_digs;
            if new_digs > MAX_DIGS
                || (!walk && cut.is_none())
                || rise > if cut.is_some() { 2.05 } else { 1.05 }
            {
                continue;
            }
            // Prefer the west side of the basin: the mobs collect to the
            // east of the frozen player.
            let step_cost = (1 + add_digs * 12 + u32::from(dx > 0) * 4) as u32;
            let new_cost = cost + step_cost;
            let key = next_cell;
            if best.get(&key).is_some_and(|(c, d)| *c <= new_cost && *d <= new_digs) {
                continue;
            }
            best.insert(key, (new_cost, new_digs));
            parents.insert(key, (cell, next));
            depth.insert(key, steps + 1);
            heap.push(std::cmp::Reverse((new_cost, new_digs, key)));
            if reached(next) {
                let mut chain = vec![next];
                let mut cur = key;
                while let Some((parent, point)) = parents.get(&cur).copied() {
                    chain.push(point);
                    cur = parent;
                }
                chain.reverse();
                tracing::info!(
                    start_y = start[1],
                    legs = chain.len(),
                    digs = new_digs,
                    "Gathering rim route planned"
                );
                return Some((chain, new_digs as usize));
            }
        }
    }
    tracing::info!(start_y = start[1], expanded, "Gathering rim route search exhausted");
    None
}
