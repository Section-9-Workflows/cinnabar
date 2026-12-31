//! Movement and log collection ported from two MIT designs:
//! mineflayer-pathfinder (movement cost model, safe drops, pillaring,
//! parkour) and mineflayer-collectblock (nearest block, stand beside it,
//! best tool, break, walk onto the drop). Copyright (c) PrismarineJS
//! contributors, MIT License. This is a Rust/Bedrock rewrite of the
//! design, not a copy of their code. It executes brain `gather_wood`
//! decisions only; the brain still chooses every action.

use super::menu::MenuOutcome;
use super::{equip, items, log, select_tool, terrain, Gear};
use crate::play::observer::pathfind::{
    scaffold_item as engine_scaffold_item, tool_suffix_for, SkillDrive, SkillOutcome,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::cell::RefCell;
use std::time::{Duration, Instant};

mod search;
use search::{
    cell_of, dig_seconds, ground_stand, passable, plan_to, solid_support, Plan, Step, StepKind,
    View,
};

type Cell = [i32; 3];

/// Widest grounded scan, bounded by the daylight supply radius and
/// by chunk loading (the scan also stops at the first ring with no
/// loaded column). 384 is a compute bound for one scan sweep, not a
/// trip limit: a wider sweep at the slice budget would take minutes
/// of ticks to finish.
const MAX_SCAN_RADIUS: i32 = 384;

/// Grounded-scan radius from the daylight supply radius.
fn supply_scan_radius(gear: &Gear) -> i32 {
    (gear.supply_trip_radius() as i32).clamp(48, MAX_SCAN_RADIUS)
}
/// Prefer wild trunks within this horizontal distance of home before wandering
/// farther out within the material radius.
const PREFERRED_HOME_WOOD_RADIUS: f32 = 30.0;
const SKILL_TIMEOUT: Duration = Duration::from_secs(160);
const EXPLORE_LEG_TIMEOUT: Duration = Duration::from_secs(60);
const TARGET_LEG_TIMEOUT: Duration = Duration::from_secs(16);
/// Reuse the live grounded-log offer result while the player stays nearby so
/// `menu::offer` does not rescan 48-block rings on every world-loop tick.
const LIVE_LOG_CACHE_TTL: Duration = Duration::from_secs(3);
/// Per-tick slice budget when refreshing `nearest_grounded_log` across rings.
const LIVE_LOG_OFFER_BUDGET: Duration = Duration::from_millis(4);
/// Frame budget for one slice of a `collect2` trunk scan. The scan resumes on
/// the next tick so a full 48-block ring sweep finishes without a long frame.
const GROUNDED_SCAN_BUDGET: Duration = Duration::from_millis(4);

#[derive(Default)]
struct GroundedScan {
    origin: Cell,
    origin_feet: [f32; 3],
    dimension: i32,
    own: Vec<Cell>,
    next_radius: i32,
    next_column: i32,
    /// Whether the current ring has touched any loaded column.
    ring_loaded: bool,
    found: Vec<(Cell, bool, f32)>,
    no_log: u32,
    unsupported: u32,
    outside_radius: u32,
    tried: u32,
    near_build: u32,
    checked_cols: u32,
    rejections: Vec<(Cell, &'static str)>,
}

struct LiveLogCache {
    at: Duration,
    dimension: i32,
    origin_feet: [f32; 3],
    origin_cell: Cell,
    exhausted_count: usize,
    next_radius: i32,
    scan_best: Option<(Cell, [f32; 3], bool, f32)>,
    result: Option<(Cell, [f32; 3])>,
}


#[derive(Default)]
pub(super) struct Collector {
    decision: Option<String>,
    started_at: Option<Duration>,
    before_logs: u32,
    target: Option<Cell>,
    plan: Option<Plan>,
    plan_goal: Option<[f32; 3]>,
    step_index: usize,
    last_progress_at: Option<Duration>,
    last_step_dist: Option<f32>,
    mined: Option<Cell>,
    pickup_until: Option<Duration>,
    scaffold_cell: Option<Cell>,
    scaffold_before: u32,
    scaffold_until: Option<Duration>,
    scaffold_failed: Vec<(Cell, Duration)>,
    tried: Vec<(Cell, Duration)>,
    scan_cache: Vec<Cell>,
    scan_at: Option<Duration>,
    grounded_scan: GroundedScan,
    stand_cache: Option<(Cell, [f32; 3])>,
    stand_failed: Vec<(Cell, Duration)>,
    leg_failed: Vec<(Cell, Duration)>,
    blocked_edges: Vec<(Cell, Cell)>,
    step_log_at: Option<Duration>,
    mining_since: Option<Duration>,
    mining_target: Option<Cell>,
    mining_stand_retries: u8,
    last_occluder: Option<Cell>,
    search_at: Option<Duration>,
    replans: u8,
    target_leg_at: Option<Duration>,
    target_best_dist: Option<f32>,
    placed_breaks_logged: Vec<Cell>,
    explore_goal: Option<[f32; 3]>,
    explore_is_wood_site: bool,
    far_scan_at: Option<Duration>,
    explore_leg_at: Option<Duration>,
    explore_failed: Vec<(Cell, Duration)>,
    /// Ground already scanned for trunks without a result, with the time
    /// it may be searched again. Kept when a run ends.
    explored: Vec<([f32; 3], Duration)>,
    live_log_cache: RefCell<Option<LiveLogCache>>,
    // Same-run starter chain after the first confirmed log: craft a
    // wooden pickaxe at a placed table, then mine cobblestone.
    chain: bool,
    chain_needs_log: bool,
    chain_since: Option<Duration>,
    chain_cobble_before: Option<u32>,
    chain_stone: Option<Cell>,
    chain_stone_broken_at: Option<Duration>,
    held_pos: Option<[f32; 3]>,
    held_until: Option<Duration>,
    recover_pos: Option<[f32; 3]>,
    recover_arrived_at: Option<Duration>,
}

impl Collector {
    fn reset(&mut self) {
        *self = Self {
            explored: std::mem::take(&mut self.explored),
            ..Self::default()
        };
    }

    fn set_explore_goal(&mut self, goal: [f32; 3], now: Duration) {
        self.explore_goal = Some(goal);
        self.explore_leg_at = Some(now);
        self.far_scan_at = Some(now);
    }
}

/// Scan one slice of the rings around `scan.origin_feet` for wild trunk bases:
/// lowest log of its column, on solid ground, away from any player build.
/// Canopy logs over air never qualify. The caller keeps `scan` across ticks so
/// the 48-block sweep completes without a long autonomy frame.
fn grounded_logs_slice(
    view: &View<'_>,
    gear: &Gear,
    tried: &[(Cell, Duration)],
    now: Duration,
    scan: &mut GroundedScan,
) -> bool {
    let base = scan.origin;
    let started = Instant::now();
    if scan.next_radius == 0 {
        scan.dimension = view.stream.current_dimension();
        scan.own = gear.own_structure_cells(scan.dimension);
        scan_column(view, gear, tried, now, scan, base[0], base[2]);
        scan.next_radius = 1;
        scan.next_column = 0;
    }
    let max_radius = supply_scan_radius(gear);
    while scan.next_radius <= max_radius {
        if started.elapsed() >= GROUNDED_SCAN_BUDGET {
            break;
        }
        let radius = scan.next_radius;
        let perimeter = 8 * radius;
        while scan.next_column < perimeter {
            let (dx, dz) = ring_offset(radius, scan.next_column);
            scan_column(view, gear, tried, now, scan, base[0] + dx, base[2] + dz);
            scan.next_column += 1;
            if started.elapsed() >= GROUNDED_SCAN_BUDGET {
                break;
            }
        }
        if scan.next_column < perimeter {
            break;
        }
        // Past the loaded chunks there is nothing to find: a full
        // ring with no loaded column ends the sweep.
        if radius >= 16 && !scan.ring_loaded {
            scan.next_radius = max_radius + 1;
            break;
        }
        scan.ring_loaded = false;
        scan.next_radius = radius + 1;
        scan.next_column = 0;
    }
    scan.next_radius > max_radius
}

/// One cell on the perimeter of the square ring at `radius`, near sides first.
fn ring_offset(radius: i32, column: i32) -> (i32, i32) {
    let wide = 2 * radius + 1;
    let narrow = 2 * radius - 1;
    if column < wide {
        (column - radius, -radius)
    } else if column < 2 * wide {
        (column - wide - radius, radius)
    } else if column < 2 * wide + narrow {
        (-radius, column - 2 * wide - radius + 1)
    } else {
        (radius, column - 2 * wide - narrow - radius + 1)
    }
}

/// Lowest log in a column whose block below is solid ground. A lower canopy
/// or buried log must not hide a real trunk base higher up in the same column.
/// The y window matches `log_nearby_log_columns` so offers and the executor
/// name the same trunk.
fn grounded_log_in_column(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    wx: i32,
    wz: i32,
    y_min: i32,
    y_max: i32,
) -> Option<Cell> {
    for y in y_min..=y_max {
        let cell = [wx, y, wz];
        let below = terrain::identifier_uncached(stream, collisions, [wx, y - 1, wz]);
        if terrain::identifier_uncached(stream, collisions, cell).is_some_and(log)
            && !below.is_some_and(log)
            && solid_support(below)
        {
            return Some(cell);
        }
    }
    None
}

/// Whether harvesting this trunk base could touch another player's build.
/// A proven natural tree (natural soil support and leaves in its canopy) is
/// safe to harvest beside a build: the owner allows breaking natural blocks
/// next to other players' builds and forbids only their placed blocks. Keep
/// the wide `threatens_structure` volume for cuts that hollow ground under a
/// build; breaking one log cannot. Only a constructed block stacked in the
/// trunk's own column, or a nearby constructed block around an unproven log,
/// is enough to refuse. Own refuge cells are exempt.
fn log_harvest_guarded(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    cell: Cell,
    own: &[Cell],
    proven_natural: bool,
) -> bool {
    if !proven_natural && terrain::constructed_near_exempt(stream, collisions, cell, 3, own) {
        return true;
    }
    (cell[1] + 1..=cell[1] + 12).any(|y| {
        let above = [cell[0], y, cell[2]];
        !own.contains(&above)
            && terrain::identifier_uncached(stream, collisions, above)
                .is_some_and(|id| terrain::is_constructed(id))
    })
}

/// Natural-tree evidence for a grounded log column: a natural support below
/// and leaves in the canopy around the column. A placed log wall, beam or
/// cabin log has no foliage and never passes, so relaxing the wide structure
/// guard cannot admit another player's build as a wood source.
fn natural_tree_evidence(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    cell: Cell,
) -> Option<Cell> {
    let below =
        terrain::identifier_uncached(stream, collisions, [cell[0], cell[1] - 1, cell[2]])?;
    if !terrain::natural_solid(below) {
        return None;
    }
    (-2..=2).find_map(|dx| {
        (-2..=2).find_map(|dz| {
            (cell[1] + 2..=cell[1] + 8).find_map(|y| {
                let leaf = [cell[0] + dx, y, cell[2] + dz];
                terrain::identifier_uncached(stream, collisions, leaf)
                    .is_some_and(|id| id.ends_with("_leaves"))
                    .then_some(leaf)
            })
        })
    })
}

fn scan_column(
    view: &View<'_>,
    gear: &Gear,
    tried: &[(Cell, Duration)],
    now: Duration,
    scan: &mut GroundedScan,
    wx: i32,
    wz: i32,
) {
    scan.checked_cols += 1;
    let base = scan.origin;
    let y_min = base[1] - 12;
    let y_max = base[1] + 20;
    let Some(cell) =
        grounded_log_in_column(view.stream, view.collisions, wx, wz, y_min, y_max)
    else {
        scan.no_log += 1;
        return;
    };
    let pos = [wx as f32 + 0.5, cell[1] as f32, wz as f32 + 0.5];
    if !gear.within_material_radius(pos) {
        scan.outside_radius += 1;
        if scan.rejections.len() < 8 {
            scan.rejections.push((cell, "outside_radius"));
        }
        return;
    }
    if tried.iter().any(|(c, until)| *c == cell && *until > now) {
        scan.tried += 1;
        if scan.rejections.len() < 8 {
            scan.rejections.push((cell, "tried"));
        }
        return;
    }
    let Some(leaves) = natural_tree_evidence(view.stream, view.collisions, cell) else {
        scan.near_build += 1;
        if scan.rejections.len() < 8 {
            scan.rejections.push((cell, "not_natural_tree"));
        }
        return;
    };
    if log_harvest_guarded(view.stream, view.collisions, cell, &scan.own, true) {
        scan.near_build += 1;
        if scan.rejections.len() < 8 {
            scan.rejections.push((cell, "near_build"));
        }
        return;
    }
    tracing::info!(?cell, ?leaves, "Collect2 accepted a natural tree trunk");
    let feet = scan.origin_feet;
    let d = ((wx as f32 + 0.5 - feet[0]).powi(2) + (wz as f32 + 0.5 - feet[2]).powi(2)).sqrt();
    let home_dist = gear.distance_from_home(pos);
    let outside_preferred = home_dist.is_some_and(|hd| hd > PREFERRED_HOME_WOOD_RADIUS);
    let score = match home_dist {
        Some(hd) if outside_preferred => d + hd * 0.5,
        _ => d,
    };
    scan.found.push((cell, outside_preferred, score));
}

fn finish_logs(mut logs: Vec<(Cell, bool, f32)>) -> Vec<Cell> {
    logs.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.2.total_cmp(&b.2)));
    logs.into_iter().map(|(c, _, _)| c).collect()
}

/// Best ground stand near `target_log` from which it is in mine reach.
/// Stands outside `minecraft:vine` come first so the player stays grounded
/// (`on_ground = true`, avoiding the 5x airborne climb mining penalty); then
/// level, cardinal stands come first.
fn best_stand(view: &View<'_>, target_log: Cell, feet: [f32; 3], failed: &[Cell]) -> Option<[f32; 3]> {
    let mut best: Option<([f32; 3], (bool, bool, f32, f32))> = None;
    for dx in -2..=2 {
        for dz in -2..=2 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let Some(stand) = ground_stand(view, target_log[0] + dx, target_log[2] + dz, target_log[1] + 2) else {
                continue;
            };
            if failed.contains(&cell_of(stand)) {
                continue;
            }
            if !in_mine_reach(stand, target_log) {
                continue;
            }
            let cell = cell_of(stand);
            let in_vine = view.id(cell) == Some("minecraft:vine")
                || view.id([cell[0], cell[1] + 1, cell[2]]) == Some("minecraft:vine");
            let cardinal = (cell[0] - target_log[0]).abs() + (cell[2] - target_log[2]).abs() == 1;
            let level = (stand[1] - target_log[1] as f32).abs();
            let key = (in_vine, !cardinal, level, horizontal(feet, stand));
            if best.is_none_or(|(_, old)| {
                key.0
                    .cmp(&old.0)
                    .then_with(|| key.1.cmp(&old.1))
                    .then_with(|| key.2.total_cmp(&old.2))
                    .then_with(|| key.3.total_cmp(&old.3))
                    .is_lt()
            }) {
                best = Some((stand, key));
            }
        }
    }
    best.map(|(s, _)| s)
}

/// Natural foliage or soft surface cover that may sit between the player's eye
/// and a wild trunk. Never matches any constructed block.
fn clearable_trunk_occluder(id: &str) -> bool {
    id.ends_with("_leaves")
        || search::non_solid_foliage(id)
        || matches!(
            id,
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:coarse_dirt"
                | "minecraft:podzol"
                | "minecraft:rooted_dirt"
                | "minecraft:sand"
                | "minecraft:red_sand"
                | "minecraft:gravel"
                | "minecraft:snow"
        )
}

/// Pick the exact cell to swing at while standing in reach of `target`.
/// When the centre ray hits wild vines, leaves or ground cover (or another
/// wild log on the same trunk), return that cell first so `drive.rs` and
/// `defense.rs` (`mine_exact`) break the occluder instead of stalling on
/// `aim_hits_other_cell`.
fn resolve_trunk_mine_cell(
    view: &View<'_>,
    target: Cell,
    feet: [f32; 3],
    own: &[Cell],
) -> (Cell, bool) {
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let reach = super::INTERACTION_DISTANCE;
    let center_hit = view.ray_hit(eye, view.block_center(target), reach);
    if center_hit == Some(target) {
        return (target, true);
    }
    let wild_ok = |cell: Cell| {
        view.id(cell).is_some_and(|id| !terrain::is_constructed(id))
            && !terrain::constructed_near(view.stream, view.collisions, cell, 3)
            && !terrain::threatens_structure(view.stream, view.collisions, cell, own)
    };
    let drive_can_aim = |cell: Cell| {
        view.ray_hit(eye, view.block_center(cell), reach) == Some(cell)
            || (0..6)
                .any(|face| view.ray_hit(eye, terrain::face_center(cell, face), reach) == Some(cell))
    };
    if let Some(hit) = center_hit
        && hit != target
        && in_mine_reach(feet, hit)
        && wild_ok(hit)
        && drive_can_aim(hit)
        && let Some(id) = view.id(hit)
    {
        if id.ends_with("_leaves") || search::non_solid_foliage(id) {
            return (hit, false);
        }
        if log(id) {
            return (hit, true);
        }
    }
    if (0..6)
        .any(|face| view.ray_hit(eye, terrain::face_center(target, face), reach) == Some(target))
    {
        return (target, true);
    }
    if let Some(hit) = center_hit
        && hit != target
        && in_mine_reach(feet, hit)
        && wild_ok(hit)
        && drive_can_aim(hit)
        && view.id(hit).is_some_and(clearable_trunk_occluder)
    {
        return (hit, false);
    }
    (target, true)
}

fn enclosed(view: &View<'_>, feet: [f32; 3]) -> bool {
    let fc = cell_of(feet);
    // Leaves read as passable but block the body physically, so a cell
    // full of leaves closes a side just like a solid block does.
    let blocked = |cell: Cell| {
        !passable(view.id(cell)) || view.id(cell).is_some_and(|id| id.ends_with("_leaves"))
    };
    [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().all(|&(dx, dz)| {
        blocked([fc[0] + dx, fc[1], fc[2] + dz]) || blocked([fc[0] + dx, fc[1] + 1, fc[2] + dz])
    })
}

fn nearest_log_drop(stream: &WorldStream, feet: [f32; 3]) -> Option<[f32; 3]> {
    let mut drops = Vec::new();
    stream.authority().dropped_items_into(0., &mut drops);
    drops
        .into_iter()
        .filter(|d| d.item.identifier.as_deref().is_some_and(log))
        .filter(|d| horizontal(d.position, feet) < 16. && (d.position[1] - feet[1]).abs() < 8.)
        .min_by(|a, b| horizontal(a.position, feet).total_cmp(&horizontal(b.position, feet)))
        .map(|d| d.position)
}

fn step_done(feet: [f32; 3], step: &Step, view: &View<'_>) -> bool {
    if matches!(step.kind, StepKind::Dig | StepKind::BreakPlaced)
        && step.dig.iter().any(|c| view.id(*c).is_some_and(|id| id != "minecraft:air"))
    {
        return false;
    }
    if let Some(at) = step.place_at {
        if view.id(at).is_none_or(|id| id == "minecraft:air" || id == "minecraft:water") {
            return false;
        }
    }
    if horizontal(feet, step.to) > 0.85 {
        return false;
    }
    let dropping = step.kind == StepKind::Fall || step.to[1] < feet[1] - 0.4;
    let slack = if dropping || step.to[1] > feet[1] + 0.4 { 0.45 } else { 1.1 };
    (feet[1] - step.to[1]).abs() <= slack
}

fn scaffold_item(id: &str) -> bool {
    // Mirrors the engine list: gravel, sand and planks no longer
    // count, so a run carrying only those still fetches dirt first.
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:cobblestone"
            | "minecraft:stone"
            | "minecraft:andesite"
            | "minecraft:diorite"
            | "minecraft:granite"
            | "minecraft:netherrack"
            | "minecraft:deepslate"
            | "minecraft:cobbled_deepslate"
    )
}

fn log_count(player: &PlayerState) -> u32 {
    items(player).filter(|(_, id, _)| log(id)).map(|(_, _, n)| n).sum()
}

fn dirt_count(player: &PlayerState) -> u32 {
    items(player)
        .filter(|(_, id, _)| scaffold_item(id))
        .map(|(_, _, n)| n)
        .sum()
}

fn has_scaffold(player: &PlayerState) -> bool {
    items(player).any(|(_, id, n)| n > 0 && scaffold_item(id))
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn cell_center(c: Cell) -> [f32; 3] {
    [c[0] as f32 + 0.5, c[1] as f32, c[2] as f32 + 0.5]
}

fn in_mine_reach(feet: [f32; 3], cell: Cell) -> bool {
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let aim = [cell[0] as f32 + 0.5, cell[1] as f32 + 0.5, cell[2] as f32 + 0.5];
    let d = (aim[0] - eye[0]).powi(2) + (aim[1] - eye[1]).powi(2) + (aim[2] - eye[2]).powi(2);
    d.sqrt() <= super::INTERACTION_DISTANCE
}


impl Gear {
    fn valid_live_log(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        dimension: i32,
        cell: Cell,
        pos: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.within_material_radius(pos) || self.is_wood_site_exhausted(dimension, pos, now) {
            return false;
        }
        if !terrain::identifier_uncached(stream, collisions, cell).is_some_and(log) {
            return false;
        }
        let below = terrain::identifier_uncached(stream, collisions, [cell[0], cell[1] - 1, cell[2]]);
        !below.is_some_and(log) && solid_support(below)
    }

    /// Nearest grounded wild log actually present in the loaded chunks and
    /// inside the daytime material radius, for an honest `gather_wood` goal.
    /// Cached across ticks and bounded to a short per-tick ring slice so
    /// `menu::offer` never stalls the world loop or evicts `TerrainCache`.
    pub(super) fn nearest_grounded_log(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<[f32; 3]> {
        let dimension = stream.current_dimension();
        let exhausted_count = self.exhausted_wood_sites.len();
        let mut slot = self.collect2.live_log_cache.borrow_mut();

        let reusable = slot.as_ref().is_some_and(|cache| {
            cache.dimension == dimension
                && cache.exhausted_count == exhausted_count
                && horizontal(feet, cache.origin_feet) <= 4.0
                && (feet[1] - cache.origin_feet[1]).abs() <= 3.0
                && (cache.next_radius <= supply_scan_radius(self)
                    || now.saturating_sub(cache.at) < LIVE_LOG_CACHE_TTL)
        });

        let mut cached_invalid = false;
        if reusable {
            let cache = slot.as_ref().unwrap();
            if cache.next_radius > supply_scan_radius(self) {
                match cache.result {
                    Some((cell, pos))
                        if self.valid_live_log(stream, collisions, dimension, cell, pos, now) =>
                    {
                        return Some(pos);
                    }
                    Some(_) => cached_invalid = true,
                    None => return None,
                }
            }
        }

        if !reusable || cached_invalid {
            let prev_valid = slot.as_ref().and_then(|cache| {
                (cache.dimension == dimension)
                    .then_some(cache.result)
                    .flatten()
                    .filter(|&(cell, pos)| {
                        self.valid_live_log(stream, collisions, dimension, cell, pos, now)
                    })
            });
            *slot = Some(LiveLogCache {
                at: now,
                dimension,
                origin_feet: feet,
                origin_cell: cell_of(feet),
                exhausted_count,
                next_radius: 0,
                scan_best: None,
                result: prev_valid,
            });
        }

        let cache = slot.as_mut().unwrap();
        let base = cache.origin_cell;
        let origin_feet = cache.origin_feet;
        let mut own: Option<Vec<Cell>> = None;
        let started = Instant::now();
        let mut checked_cols: u32 = 0;

        let mut check_column =
            |wx: i32, wz: i32, best: &mut Option<(Cell, [f32; 3], bool, f32)>| {
                let cx = wx as f32 + 0.5;
                let cz = wz as f32 + 0.5;
                let d = (cx - origin_feet[0]).hypot(cz - origin_feet[2]);
                let probe_pos = [cx, origin_feet[1], cz];
                if !self.within_material_radius(probe_pos) {
                    return;
                }
                let home_dist = self.distance_from_home(probe_pos);
                let outside_preferred = home_dist.is_some_and(|hd| hd > PREFERRED_HOME_WOOD_RADIUS);
                let score = match home_dist {
                    Some(hd) if outside_preferred => d + hd * 0.5,
                    _ => d,
                };
                if best.is_some_and(|(_, _, best_out, best_score)| {
                    outside_preferred
                        .cmp(&best_out)
                        .then_with(|| score.total_cmp(&best_score))
                        .is_ge()
                }) {
                    return;
                }
                let Some(cell) = grounded_log_in_column(
                    stream,
                    collisions,
                    wx,
                    wz,
                    base[1] - 12,
                    base[1] + 20,
                ) else {
                    return;
                };
                let pos = [cx, cell[1] as f32, cz];
                if self.is_wood_site_exhausted(dimension, pos, now) {
                    return;
                }
                let own_cells = own.get_or_insert_with(|| self.own_structure_cells(dimension));
                if natural_tree_evidence(stream, collisions, cell).is_none()
                    || log_harvest_guarded(stream, collisions, cell, own_cells, true)
                {
                    return;
                }
                *best = Some((cell, pos, outside_preferred, score));
            };

        let mut timed_out = false;
        while cache.next_radius <= supply_scan_radius(self) {
            let radius = cache.next_radius;
            if cache
                .scan_best
                .is_some_and(|(_, _, outside, best_score)| !outside && radius as f32 > best_score + 1.0)
            {
                cache.next_radius = supply_scan_radius(self) + 1;
                break;
            }
            if radius == 0 {
                check_column(base[0], base[2], &mut cache.scan_best);
            } else {
                'ring: {
                    for dx in -radius..=radius {
                        check_column(base[0] + dx, base[2] - radius, &mut cache.scan_best);
                        check_column(base[0] + dx, base[2] + radius, &mut cache.scan_best);
                        checked_cols += 2;
                        if checked_cols & 15 == 0 && started.elapsed() >= LIVE_LOG_OFFER_BUDGET {
                            timed_out = true;
                            break 'ring;
                        }
                    }
                    for dz in (-radius + 1)..radius {
                        check_column(base[0] - radius, base[2] + dz, &mut cache.scan_best);
                        check_column(base[0] + radius, base[2] + dz, &mut cache.scan_best);
                        checked_cols += 2;
                        if checked_cols & 15 == 0 && started.elapsed() >= LIVE_LOG_OFFER_BUDGET {
                            timed_out = true;
                            break 'ring;
                        }
                    }
                }
            }
            cache.next_radius = radius + 1;
            if timed_out || started.elapsed() >= LIVE_LOG_OFFER_BUDGET {
                break;
            }
        }

        if cache.next_radius > supply_scan_radius(self) {
            cache.at = now;
            cache.result = cache.scan_best.map(|(cell, pos, _, _)| (cell, pos));
        } else if let Some((cell, pos, _, _)) = cache.scan_best {
            cache.result = Some((cell, pos));
        }

        cache.result.map(|(_, pos)| pos)
    }

    /// Retire a wood site that had no log or no route on arrival so it is not
    /// offered again.
    fn mark_failed_wood_goal(
        &mut self,
        stream: &WorldStream,
        feet: [f32; 3],
        now: Duration,
    ) {
        let dimension = stream.current_dimension();
        if let Some(goal) = self.collect2.explore_goal {
            self.collect2
                .explore_failed
                .push((cell_of(goal), now + Duration::from_secs(600)));
            if self.collect2.explore_is_wood_site {
                self.mark_wood_site_exhausted(dimension, goal, now);
            }
        }
        self.mark_wood_site_exhausted(dimension, feet, now);
        self.collect2.live_log_cache.borrow_mut().take();
    }

    /// Execute one brain `gather_wood` decision with the ported
    /// movement-and-collect design. Mirrors the pathfind call site's
    /// outcome handling so decision records stay identical.
    pub(super) fn collect2_choice(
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
        if self.collect2.decision != active.decision_id {
            // A started chain survives routine re-decisions (eat, flee,
            // hunt, go home superseding the gather choice): the run
            // state resets, the chain state does not, and the next
            // gather choice resumes it without needing another log.
            let chain = self.collect2.chain.then(|| {
                (
                    self.collect2.chain_needs_log,
                    self.collect2.chain_cobble_before,
                    self.collect2.chain_stone,
                    self.collect2.held_pos,
                    self.collect2.held_until,
                )
            });
            self.collect2.reset();
            self.pathfind.reset();
            if let Some((needs_log, cobble_before, stone, held_pos, held_until)) = chain {
                self.collect2.chain = true;
                self.collect2.chain_needs_log = needs_log;
                self.collect2.chain_cobble_before = cobble_before;
                self.collect2.chain_stone = stone;
                self.collect2.chain_since = Some(now);
                self.collect2.held_pos = held_pos;
                self.collect2.held_until = held_until;
                tracing::info!("Collect2 chain resumed after an interruption");
            }
            self.collect2.decision = active.decision_id.clone();
            if active.params.get("known").and_then(|v| v.as_bool()) == Some(true)
                && let Some(goal) = active
                    .params
                    .get("goal")
                    .and_then(super::super::map_memory::parse_position)
            {
                self.collect2.set_explore_goal(goal, now);
                self.collect2.explore_is_wood_site = true;
            }
            self.collect2.started_at = Some(now);
            self.collect2.before_logs = log_count(player);
            self.collect2.last_progress_at = Some(now);
        }
        self.pathfind_natural_cut = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.pathfind_close = false;
        let view = View::open(stream, collisions);
        let own = self.own_structure_cells(stream.current_dimension());

        // Server-confirmed log: the inventory ledger gained one. The
        // skill run does not end here; it continues into the starter
        // chain (pickaxe, then cobblestone) before handing back.
        if log_count(player) >= self.collect2.before_logs + 1
            && !self.collect2.chain
        {
            tracing::info!(position = ?feet, "Collect2 confirmed a log in inventory");
            let held_pos = self.collect2.held_pos;
            let held_until = self.collect2.held_until;
            let outcome = self.finish_chain(&active, player);
            self.collect2.chain = true;
            self.collect2.chain_since = Some(now);
            self.collect2.held_pos = held_pos;
            self.collect2.held_until = held_until;
            return outcome;
        }
        // Death-drop recovery: while the chain holds materials, note
        // where they were last carried. If they all vanish, go back
        // for the drops inside the five-minute despawn window the
        // owner approved, when that spot is reachable, before
        // gathering anything new. Materials count as lost only on a
        // real death: the salvage loss record is written at respawn,
        // while a placed crafting table merely leaves the inventory
        // and must never read as a loss.
        if self.collect2.chain {
            let mut materials = items(player)
                .filter(|(_, id, _)| {
                    log(id)
                        || id.ends_with("_planks")
                        || id.ends_with("_pickaxe")
                        || matches!(*id, "minecraft:crafting_table" | "minecraft:stick")
                })
                .map(|(_, _, n)| n)
                .sum::<u32>();
            if self
                .known_crafting_table(view.stream, view.collisions, feet, self.menu_state.home, now)
                .is_some()
            {
                materials += 1;
            }
            if materials > 0 {
                self.collect2.held_pos = Some(feet);
                self.collect2.held_until = Some(now);
                self.collect2.recover_pos = None;
                self.collect2.recover_arrived_at = None;
            } else if self.collect2.recover_pos.is_none() {
                // The salvage loss record is the only loss trigger:
                // it is written when a death is seen, and it holds the
                // exact death spot. An empty inventory by itself is
                // not a death (a placed table reads empty), so there
                // is no held-position fallback any more.
                let loss = self.loss_snapshot();
                let salvage_pos = {
                    let fresh = super::super::progress::stamp()
                        .saturating_sub(loss["time"].as_u64().unwrap_or(0))
                        < 300;
                    let worth = loss["items"].as_object().is_some_and(|m| {
                        m.iter().any(|(id, n)| {
                            n.as_u64().unwrap_or(0) > 0
                                && (log(id)
                                    || id.ends_with("_planks")
                                    || id.ends_with("_pickaxe")
                                    || id.ends_with("crafting_table")
                                    || id == "minecraft:stick")
                        })
                    });
                    if fresh && worth {
                        serde_json::from_value::<[f32; 3]>(loss["position"].clone())
                            .ok()
                            .filter(|p| p.iter().all(|v| v.is_finite()))
                    } else {
                        None
                    }
                };
                if let Some(pos) = salvage_pos {
                    tracing::info!(?pos, "Collect2 chain materials lost; returning for the drops");
                    self.collect2.recover_pos = Some(pos);
                    self.collect2.held_pos = Some(pos);
                    self.collect2.held_until = Some(now);
                }
            }
            if let Some(pos) = self.collect2.recover_pos {
                let expired = self
                    .collect2
                    .held_until
                    .is_none_or(|until| now.saturating_sub(until) >= Duration::from_secs(300));
                let gave_up = self
                    .collect2
                    .recover_arrived_at
                    .is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(10));
                if expired || gave_up {
                    tracing::info!("Collect2 drop recovery ended without a pickup");
                    self.collect2.recover_pos = None;
                    self.collect2.recover_arrived_at = None;
                    self.collect2.held_pos = None;
                } else {
                    match self.engine_travel(stream, collisions, player, feet, now, pos, 1.6) {
                        PlanRun::Running => return MenuOutcome::Active,
                        PlanRun::Arrived => {
                            if self.collect2.recover_arrived_at.is_none() {
                                self.collect2.recover_arrived_at = Some(now);
                            }
                            self.goal = Some(pos);
                            self.note("Collect2: recovering dropped items");
                            return MenuOutcome::Active;
                        }
                        PlanRun::Failed => {
                            tracing::info!("Collect2 drop recovery found no route; carrying on");
                            self.collect2.recover_pos = None;
                            self.collect2.held_pos = None;
                        }
                    }
                }
            }
        }
        if self.collect2.chain && !self.collect2.chain_needs_log {
            return self.chain_tick(&view, &active, stream, collisions, player, feet, now, &own);
        }
        if self.collect2.started_at.is_some_and(|at| now.saturating_sub(at) > SKILL_TIMEOUT) {
            tracing::info!(?feet, "Collect2 trip ended with no reachable log");
            self.mark_failed_wood_goal(stream, feet, now);
            self.collect2.reset();
            return self.finish_decision("collect2_timeout", now, stream, player, feet);
        }
        self.pursue(super::Objective::EquipWeapon, "Brain choice: gather wood");

        // After a break, walk onto the drop and wait for the pickup.
        if let Some(cell) = self.collect2.mined {
            if view.id(cell).is_some_and(log) {
                self.collect2.mined = None;
            } else if self.collect2.pickup_until.is_none() {
                self.collect2.pickup_until = Some(now + Duration::from_secs(8));
                self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                self.note("Collect2: waiting for the drop");
                return MenuOutcome::Active;
            } else if self.collect2.pickup_until.is_some_and(|until| now < until) {
                if let Some(drop) = nearest_log_drop(stream, feet) {
                    self.goal = Some(drop);
                } else {
                    self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                }
                self.note("Collect2: collecting the drop");
                return MenuOutcome::Active;
            } else {
                // Block is gone, no drop, no log: do not credit it.
                self.collect2.tried.push((cell, now + Duration::from_secs(180)));
                self.collect2.mined = None;
                self.collect2.pickup_until = None;
                self.collect2.plan = None;
                self.collect2.target = None;
            }
        }
        if let Some(drop) = nearest_log_drop(stream, feet) {
            if horizontal(feet, drop) > 1.2 || (feet[1] - drop[1]).abs() > 2. {
                match self.engine_travel(stream, collisions, player, feet, now, drop, 1.4) {
                    PlanRun::Running => return MenuOutcome::Active,
                    PlanRun::Arrived | PlanRun::Failed => {}
                }
            }
            self.goal = Some(drop);
            self.note("Collect2: picking up a log drop");
            return MenuOutcome::Active;
        }

        // Scaffold first when a climb is already chosen: mine the dirt,
        // pick it up, then return to the trunk with blocks in hand.
        if let Some(cell) = self.collect2.scaffold_cell {
            if dirt_count(player) >= self.collect2.scaffold_before + 1 {
                self.collect2.scaffold_cell = None;
                self.collect2.plan = None;
            } else if view.id(cell).is_some_and(|id| dig_seconds(id).is_some()) {
                if in_mine_reach(feet, cell) {
                    self.mine = Some(cell);
                    self.mine_exact = true;
                    self.pathfind_natural_cut = true;
                    select_tool(player, "_shovel");
                    self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                    self.note("Collect2: mining dirt for a pillar");
                    return MenuOutcome::Active;
                }
                let stand = [cell[0] as f32 + 0.5, cell[1] as f32 + 1., cell[2] as f32 + 0.5];
                match self.engine_travel(stream, collisions, player, feet, now, stand, 1.4) {
                    PlanRun::Running => return MenuOutcome::Active,
                    // Arrived and still out of reach: from the edge of a hole
                    // the walk goes no closer.
                    PlanRun::Arrived | PlanRun::Failed => {
                        self.collect2.scaffold_failed.push((cell, now + Duration::from_secs(60)));
                        self.collect2.scaffold_cell = None;
                        self.collect2.plan = None;
                    }
                }
            } else if self.collect2.scaffold_until.is_none() {
                self.collect2.scaffold_until = Some(now + Duration::from_secs(6));
                return MenuOutcome::Active;
            } else if self.collect2.scaffold_until.is_some_and(|until| now < until) {
                return MenuOutcome::Active;
            } else {
                self.collect2.scaffold_cell = None;
                self.collect2.scaffold_until = None;
                self.collect2.plan = None;
            }
        }

        // Choose a grounded trunk and a stand beside it. The scan and
        // each stand are cached, and one tick prices at most two trunks:
        // pricing six in one tick held autonomy frames at seconds.
        if self.collect2.target.is_none() {
            self.collect2.tried.retain(|(_, until)| *until > now);
            if self.collect2.scan_cache.is_empty() {
                let mut state = std::mem::take(&mut self.collect2.grounded_scan);
                if state.next_radius == 0
                    || state.origin != cell_of(feet)
                    || state.dimension != view.stream.current_dimension()
                {
                    state = GroundedScan {
                        origin: cell_of(feet),
                        origin_feet: feet,
                        dimension: view.stream.current_dimension(),
                        ..Default::default()
                    };
                }
                let done = grounded_logs_slice(
                    &view,
                    self,
                    &self.collect2.tried,
                    now,
                    &mut state,
                );
                if done {
                    tracing::info!(
                        count = state.found.len(),
                        columns = state.checked_cols,
                        no_log = state.no_log,
                        unsupported = state.unsupported,
                        outside_radius = state.outside_radius,
                        tried = state.tried,
                        near_build = state.near_build,
                        "Collect2 grounded trunk scan finished"
                    );
                    for (cell, reason) in state.rejections.drain(..) {
                        tracing::info!(?cell, reason, "Collect2 rejected log column");
                    }
                    self.collect2.scan_cache = finish_logs(std::mem::take(&mut state.found));
                    self.collect2.scan_at = Some(now);
                    state.next_radius = 0;
                }
                self.collect2.grounded_scan = state;
            }
            // Travel runs on the pathfind engine now, so target choice
            // no longer waits for collect2's own search to reach the
            // stand: pick the nearest grounded trunk with a stand, and
            // let the engine prove the route. An elevated stand beside
            // the player with no blocks in hand still sends the run for
            // dirt first; engine failure on that leg bans the cell.
            // Rank by route history: a trunk whose engine leg already
            // failed (the west spruce across the pond, most runs) drops
            // behind every trunk the engine has not failed on, so the
            // south and east trees get their turn. The memory lasts
            // ten minutes, past the three-minute tried ban.
            self.collect2.leg_failed.retain(|(_, until)| *until > now);
            if let Some(idx) = self
                .collect2
                .scan_cache
                .iter()
                .position(|cell| !self.collect2.leg_failed.iter().any(|(c, _)| c == cell))
            {
                if idx > 0 {
                    let cell = self.collect2.scan_cache.remove(idx);
                    self.collect2.scan_cache.insert(0, cell);
                }
            }
            let mut chosen: Option<(Cell, [f32; 3])> = None;
            let mut attempts = 0;
            while attempts < 2 {
                let Some(&log_cell) = self.collect2.scan_cache.first() else {
                    break;
                };
                attempts += 1;
                let failed_stands: Vec<Cell> = self
                    .collect2
                    .stand_failed
                    .iter()
                    .filter(|(_, until)| *until > now)
                    .map(|(c, _)| *c)
                    .collect();
                let Some(stand) = best_stand(&view, log_cell, feet, &failed_stands) else {
                    self.collect2.scan_cache.remove(0);
                    self.collect2.tried.push((log_cell, now + Duration::from_secs(180)));
                    continue;
                };
                self.collect2.stand_cache = Some((log_cell, stand));
                // Any elevated stand, near or far: the engine only
                // generates pillar steps while a scaffold block is in
                // hand, and a stone bank cannot be dug without a
                // pickaxe, so a climb like the twelve-block rise from
                // the south gully to the [-120.5, 70, 18.5] stand is
                // no_route empty-handed. Get natural dirt first.
                if !has_scaffold(player)
                    && self.collect2.scaffold_cell.is_none()
                    && stand[1] > feet[1] + 1.2
                {
                    if let Some(dirt) = nearest_dirt(&view, feet, &self.collect2.scaffold_failed, now) {
                        self.collect2.scaffold_cell = Some(dirt);
                        self.collect2.scaffold_before = dirt_count(player);
                        self.collect2.scaffold_until = None;
                        self.collect2.plan = None;
                        tracing::info!(?dirt, "Collect2 collecting natural scaffold");
                        return MenuOutcome::Active;
                    }
                }
                self.collect2.scan_cache.remove(0);
                chosen = Some((log_cell, stand));
                break;
            }
            match chosen {
                Some((target, stand)) => {
                    self.note_tree_sighting(stream.current_dimension(), stand, now);
                    tracing::info!(?target, ?stand, "Collect2 route to trunk stand");
                    self.collect2.target = Some(target);
                    self.collect2.explore_goal = None;
                    self.collect2.explore_is_wood_site = false;
                    self.collect2.plan = None;
                    self.collect2.plan_goal = Some(stand);
                    self.collect2.step_index = 0;
                    self.collect2.last_step_dist = None;
                    self.collect2.last_progress_at = Some(now);
                    self.collect2.replans = 0;
                    self.collect2.mining_stand_retries = 0;
                    self.collect2.last_occluder = None;
                    self.collect2.target_leg_at = Some(now);
                    self.collect2.target_best_dist = None;
                }
                None => {
                    if !self.collect2.scan_cache.is_empty() {
                        return MenuOutcome::Active;
                    }
                    let dimension = stream.current_dimension();
                    // No reachable trunk in the loaded chunks: travel to a
                    // remembered/scouted wood site or a fresh explore stand,
                    // re-scanning periodically en route so newly loaded trunks
                    // are picked up immediately.
                    if let Some(goal) = self.collect2.explore_goal {
                        if self
                            .collect2
                            .explore_leg_at
                            .is_some_and(|at| now.saturating_sub(at) > EXPLORE_LEG_TIMEOUT)
                        {
                            tracing::info!(
                                ?goal,
                                wood_site = self.collect2.explore_is_wood_site,
                                "Collect2 explore leg timed out without a grounded trunk"
                            );
                            self.collect2
                                .explore_failed
                                .push((cell_of(goal), now + Duration::from_secs(600)));
                            if self.collect2.explore_is_wood_site {
                                self.mark_wood_site_exhausted(dimension, goal, now);
                            }
                            self.collect2.explore_goal = None;
                            self.collect2.explore_leg_at = None;
                            self.collect2.explore_is_wood_site = false;
                            return MenuOutcome::Active;
                        }
                        if self
                            .collect2
                            .far_scan_at
                            .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(5))
                        {
                            self.collect2.far_scan_at = Some(now);
                            let mut state = GroundedScan {
                                origin: cell_of(feet),
                                origin_feet: feet,
                                dimension: view.stream.current_dimension(),
                                ..Default::default()
                            };
                            grounded_logs_slice(&view, self, &self.collect2.tried, now, &mut state);
                            let found = finish_logs(std::mem::take(&mut state.found));
                            if !found.is_empty() {
                                tracing::info!(
                                    count = found.len(),
                                    "Collect2 spotted grounded trunks en route"
                                );
                                self.collect2.scan_cache = found;
                                self.collect2.scan_at = Some(now);
                                self.collect2.explore_goal = None;
                                self.collect2.explore_leg_at = None;
                                self.collect2.explore_is_wood_site = false;
                                return MenuOutcome::Active;
                            }
                        }
                        let arrive_radius = if self.collect2.explore_is_wood_site {
                            6.
                        } else {
                            2.
                        };
                        let arrived = if horizontal(feet, goal) <= arrive_radius
                            && (feet[1] - goal[1]).abs() <= 2.5
                        {
                            true
                        } else {
                            match self.engine_travel(
                                stream,
                                collisions,
                                player,
                                feet,
                                now,
                                goal,
                                arrive_radius,
                            ) {
                                PlanRun::Running => return MenuOutcome::Active,
                                PlanRun::Arrived => true,
                                PlanRun::Failed => {
                                    // Do not pick the same unreachable
                                    // stand again next tick; rotate.
                                    self.collect2
                                        .explore_failed
                                        .push((cell_of(goal), now + Duration::from_secs(600)));
                                    if self.collect2.explore_is_wood_site {
                                        self.mark_wood_site_exhausted(dimension, goal, now);
                                    }
                                    self.collect2.explore_goal = None;
                                    self.collect2.explore_leg_at = None;
                                    self.collect2.explore_is_wood_site = false;
                                    false
                                }
                            }
                        };
                        if arrived {
                            let mut state = GroundedScan {
                                origin: cell_of(feet),
                                origin_feet: feet,
                                dimension,
                                ..Default::default()
                            };
                            grounded_logs_slice(&view, self, &self.collect2.tried, now, &mut state);
                            let found = finish_logs(std::mem::take(&mut state.found));
                            self.collect2.explore_goal = None;
                            self.collect2.explore_leg_at = None;
                            let was_wood_site = self.collect2.explore_is_wood_site;
                            self.collect2.explore_is_wood_site = false;
                            if !found.is_empty() {
                                tracing::info!(
                                    count = found.len(),
                                    "Collect2 found grounded trunks at wood site"
                                );
                                self.collect2.scan_cache = found;
                                self.collect2.scan_at = Some(now);
                                return MenuOutcome::Active;
                            }
                            self.collect2
                                .explore_failed
                                .push((cell_of(goal), now + Duration::from_secs(600)));
                            if was_wood_site {
                                tracing::info!(?goal, "Collect2 wood site had no grounded trunk");
                                self.mark_wood_site_exhausted(dimension, goal, now);
                            }
                            self.collect2.scan_at = Some(now);
                        }
                    }
                    if self.collect2.explore_goal.is_none() {
                        self.collect2.explore_failed.retain(|(_, until)| *until > now);
                        self.mark_wood_site_exhausted(dimension, feet, now);
                        // The scan from here found no trunk, so the next
                        // stands must lead away from this ground.
                        self.collect2.explored.retain(|(place, until)| {
                            *until > now && horizontal(*place, feet) > 2.
                        });
                        self.collect2.explored.push((feet, now + EXPLORED_FOR));
                        // Deliberate outward search first: a short leg that
                        // leads away from the empty ground, bounded by the
                        // return-before-dusk budget. Remembered sites are only
                        // a decaying hint, so they come after the search leg.
                        let search_leg = explore_stand(
                            &view,
                            self,
                            feet,
                            &self.collect2.explore_failed,
                            &self.collect2.explored,
                            now,
                        )
                        .filter(|goal| self.home_by_dark_with_margin(feet, *goal, 24.));
                        if let Some(goal) = search_leg {
                            tracing::info!(?goal, "Collect2 deliberate outward tree search leg");
                            self.collect2.set_explore_goal(goal, now);
                            self.collect2.explore_is_wood_site = false;
                            self.goal = Some(goal);
                            self.note("Collect2: deliberate outward search leg for trees");
                            return MenuOutcome::Active;
                        }
                        let own = self.own_structure_cells(dimension);
                        let guarded = |pos: [f32; 3]| {
                            let cell = cell_of(pos);
                            terrain::constructed_near_exempt(
                                view.stream,
                                view.collisions,
                                cell,
                                3,
                                &own,
                            ) || terrain::threatens_structure(
                                view.stream,
                                view.collisions,
                                cell,
                                &own,
                            )
                        };
                        if let Some(site) = self
                            .best_far_wood_site(dimension, feet, 16., now, guarded)
                            .filter(|site| {
                                !self
                                    .collect2
                                    .explore_failed
                                    .iter()
                                    .any(|(c, until)| {
                                        *until > now && horizontal(cell_center(*c), *site) <= 14.
                                    })
                            })
                        {
                            tracing::info!(?site, "Collect2 travelling to remembered wood site");
                            self.collect2.set_explore_goal(site, now);
                            self.collect2.explore_is_wood_site = true;
                            self.goal = Some(site);
                            self.note("Collect2: walking to a remembered wood site");
                            return MenuOutcome::Active;
                        }
                        self.mark_failed_wood_goal(stream, feet, now);
                        self.collect2.reset();
                        return self.finish_decision("collect2_no_log", now, stream, player, feet);
                    }
                }
            }
        }

        // Mine when the trunk is in reach; otherwise walk the route.
        if let Some(target) = self.collect2.target {
            if !view.id(target).is_some_and(log) {
                self.collect2.target = None;
                self.collect2.stand_cache = None;
                self.collect2.plan = None;
                self.collect2.mining_stand_retries = 0;
                self.collect2.last_occluder = None;
                return MenuOutcome::Active;
            }
            // Refresh the chosen stand if it was cleared after a failed
            // mining attempt, so ruling out a stand actually moves to another
            // side of the trunk instead of re-mining from the failed spot.
            if !matches!(self.collect2.stand_cache, Some((cached, _)) if cached == target) {
                let failed_stands: Vec<Cell> = self
                    .collect2
                    .stand_failed
                    .iter()
                    .filter(|(_, until)| *until > now)
                    .map(|(c, _)| *c)
                    .collect();
                if let Some(stand) = best_stand(&view, target, feet, &failed_stands) {
                    self.collect2.stand_cache = Some((target, stand));
                } else {
                    tracing::info!(?target, "Collect2 has no remaining valid stand; ruling the trunk out");
                    self.collect2.tried.push((target, now + Duration::from_secs(180)));
                    self.collect2.target = None;
                    self.collect2.stand_cache = None;
                    self.collect2.mining_stand_retries = 0;
                    self.collect2.last_occluder = None;
                    self.collect2.plan = None;
                    self.mine = None;
                    self.mine_exact = false;
                    return MenuOutcome::Active;
                }
            }
            // Mine only from the chosen stand. In-reach alone also
            // fires from a ledge below the trunk (at [-121, 69, 22]
            // the player swung from y 65, the drive walk-up walked
            // it off the ledge to y 61, and no break landed in 20 s).
            let at_stand = match self.collect2.stand_cache {
                Some((cached, stand)) if cached == target => {
                    cell_of(feet) == cell_of(stand)
                        || (horizontal(feet, stand) <= 1.2 && (feet[1] - stand[1]).abs() <= 1.)
                        || (horizontal(
                            feet,
                            [target[0] as f32 + 0.5, target[1] as f32, target[2] as f32 + 0.5],
                        ) <= 3.0
                            && (feet[1] - target[1] as f32).abs() <= 1.5)
                }
                _ => false,
            };
            let feet_failed = self
                .collect2
                .stand_failed
                .iter()
                .any(|(c, until)| *c == cell_of(feet) && *until > now);
            if in_mine_reach(feet, target) && at_stand && !feet_failed {
                // A swing that never lands mines forever: from the
                // water-edge stand at [-53.5, 64, -5.5] the player
                // mined one log for two minutes with no break. The
                // timer keys on mining_target, not on mined: the
                // pickup check above clears mined every tick while
                // the block is still a log, which used to re-arm
                // this clock each tick and let an 80 s mine at
                // [-110, 73, -41] run past the 20 s watchdog.
                if self.collect2.mining_target != Some(target) {
                    self.collect2.mining_target = Some(target);
                    self.collect2.mining_since = Some(now);
                }
                if self.collect2.mining_since.is_some_and(|s| now.saturating_sub(s) > Duration::from_secs(20)) {
                    // First failure rules out both the cached stand and the
                    // current feet cell, not the trunk: another side of the
                    // same trunk may aim clean. Only a second stand failing
                    // rules the trunk out.
                    let stand_cell = self
                        .collect2
                        .stand_cache
                        .filter(|(cached, _)| *cached == target)
                        .map(|(_, stand)| cell_of(stand));
                    let feet_cell = cell_of(feet);
                    if self.collect2.mining_stand_retries == 0 {
                        tracing::info!(
                            ?target,
                            stand = ?stand_cell,
                            ?feet_cell,
                            "Collect2 mining made no break in 20s; ruling the stand out"
                        );
                        if let Some(cell) = stand_cell
                            && !self.collect2.stand_failed.iter().any(|(c, until)| *c == cell && *until > now)
                        {
                            self.collect2.stand_failed.push((cell, now + Duration::from_secs(180)));
                        }
                        if !self.collect2.stand_failed.iter().any(|(c, until)| *c == feet_cell && *until > now) {
                            self.collect2.stand_failed.push((feet_cell, now + Duration::from_secs(180)));
                        }
                        self.collect2.mining_stand_retries += 1;
                        self.collect2.stand_cache = None;
                        self.collect2.mined = None;
                        self.collect2.mining_since = None;
                        self.collect2.mining_target = None;
                        self.collect2.last_occluder = None;
                        self.collect2.plan = None;
                        self.pathfind.reset();
                        self.mine = None;
                        self.mine_exact = false;
                        return MenuOutcome::Active;
                    }
                    tracing::info!(?target, "Collect2 mining made no break in 20s; ruling the trunk out");
                    self.collect2.tried.push((target, now + Duration::from_secs(180)));
                    self.collect2.target = None;
                    self.collect2.stand_cache = None;
                    self.collect2.mined = None;
                    self.collect2.mining_since = None;
                    self.collect2.mining_target = None;
                    self.collect2.mining_stand_retries = 0;
                    self.collect2.last_occluder = None;
                    self.collect2.plan = None;
                    self.mine = None;
                    self.mine_exact = false;
                    return MenuOutcome::Active;
                }
                let (mine_cell, is_log) = resolve_trunk_mine_cell(&view, target, feet, &own);
                self.mine = Some(mine_cell);
                self.mine_exact = true;
                self.pathfind_natural_cut = true;
                if let Some((cached, stand)) = self.collect2.stand_cache {
                    if cached == target && (feet[1] - stand[1]).abs() <= 1. {
                        self.goal = Some(stand);
                    }
                }
                if is_log {
                    select_tool(player, "_axe");
                    self.collect2.mined = Some(mine_cell);
                    self.collect2.last_occluder = None;
                    self.note("Collect2: mining a log");
                    tracing::info!(?target, mine = ?mine_cell, "Collect2 mining a grounded log");
                } else {
                    self.collect2.mined = None;
                    if self.collect2.last_occluder != Some(mine_cell) {
                        self.collect2.last_occluder = Some(mine_cell);
                        tracing::info!(
                            ?target,
                            occluder = ?mine_cell,
                            block = view.id(mine_cell).unwrap_or("unknown"),
                            "Collect2 clearing wild occluder on trunk"
                        );
                    }
                    self.note("Collect2: clearing wild foliage on trunk");
                }
                return MenuOutcome::Active;
            }
            let goal = match self.collect2.stand_cache {
                Some((cached, stand)) if cached == target => Some(stand),
                _ => {
                    let failed_stands: Vec<Cell> = self
                        .collect2
                        .stand_failed
                        .iter()
                        .filter(|(_, until)| *until > now)
                        .map(|(c, _)| *c)
                        .collect();
                    best_stand(&view, target, feet, &failed_stands)
                }
            }
            .unwrap_or([target[0] as f32 + 0.5, target[1] as f32, target[2] as f32 + 0.5]);
            let leg_dist = horizontal(feet, goal) + (feet[1] - goal[1]).abs();
            if self.collect2.target_best_dist.is_none_or(|best| leg_dist + 0.6 < best) {
                self.collect2.target_best_dist = Some(leg_dist);
                self.collect2.target_leg_at = Some(now);
            }
            if self
                .collect2
                .target_leg_at
                .is_some_and(|at| now.saturating_sub(at) > TARGET_LEG_TIMEOUT)
            {
                let stand_cell = self
                    .collect2
                    .stand_cache
                    .filter(|(cached, _)| *cached == target)
                    .map(|(_, stand)| cell_of(stand));
                tracing::info!(
                    ?target,
                    ?goal,
                    ?feet,
                    "Collect2 target leg made no approach progress"
                );
                let stand_rejected = stand_cell.is_some_and(|cell| {
                    self.collect2
                        .stand_failed
                        .iter()
                        .any(|(c, _)| *c == cell)
                });
                if let Some(cell) = stand_cell.filter(|_| !stand_rejected) {
                    self.collect2.stand_failed.push((cell, now + Duration::from_secs(180)));
                    self.collect2.stand_cache = None;
                } else {
                    self.collect2.tried.push((target, now + Duration::from_secs(180)));
                    self.collect2.leg_failed.push((target, now + Duration::from_secs(600)));
                    self.collect2.target = None;
                    self.collect2.stand_cache = None;
                }
                self.collect2.target_leg_at = None;
                self.collect2.target_best_dist = None;
                self.collect2.plan = None;
                self.collect2.replans = 0;
                self.pathfind.reset();
                self.mine = None;
                self.mine_exact = false;
                return MenuOutcome::Active;
            }
            match self.engine_travel(stream, collisions, player, feet, now, goal, 0.9) {
                PlanRun::Running => MenuOutcome::Active,
                // Arrived at the stand: the mining check above runs
                // first next tick. Only rule the trunk out when arrival
                // repeats with the log still out of reach.
                PlanRun::Arrived => {
                    self.collect2.replans += 1;
                    if self.collect2.replans >= 2 {
                        self.collect2.tried.push((target, now + Duration::from_secs(180)));
                        self.collect2.target = None;
                        self.collect2.plan = None;
                        self.collect2.replans = 0;
                    }
                    MenuOutcome::Active
                }
                PlanRun::Failed => {
                    self.collect2.tried.push((target, now + Duration::from_secs(180)));
                    self.collect2.leg_failed.push((target, now + Duration::from_secs(600)));
                    self.collect2.target = None;
                    self.collect2.plan = None;
                    self.collect2.replans = 0;
                    MenuOutcome::Active
                }
            }
        } else {
            MenuOutcome::Active
        }
    }

    fn finish_chain(&mut self, active: &super::menu::ActiveDecision, player: &PlayerState) -> MenuOutcome {
        self.collect2.reset();
        let mut done = active.clone();
        done.succeeded = true;
        let record = self.decision_record(&done, "succeeded", None, player);
        self.active_decision = None;
        MenuOutcome::Finished(record)
    }

    fn finish_chain_failed(
        &mut self,
        _active: &super::menu::ActiveDecision,
        reason: &str,
        now: Duration,
        stream: &WorldStream,
        player: &PlayerState,
        feet: [f32; 3],
    ) -> MenuOutcome {
        self.collect2.reset();
        self.finish_decision(reason, now, stream, player, feet)
    }

    /// Drive one existing craft-executor step under a synthetic craft
    /// decision pinned to this gather run, so its server confirmation
    /// gates the chain exactly as a brain craft decision would.
    fn drive_chain_craft(
        &mut self,
        active: &super::menu::ActiveDecision,
        item: &str,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Result<bool, &'static str> {
        let mut synth = active.clone();
        synth.choice = "craft".to_string();
        synth.params
            .insert("item".to_string(), serde_json::Value::String(item.to_string()));
        synth.decision_id = Some(format!(
            "{}:collect2:{}",
            active.decision_id.as_deref().unwrap_or("gather_wood"),
            item
        ));
        self.execute_craft_choice(stream, collisions, player, feet, &synth, false, now)
    }

    /// After the first confirmed log: craft a wooden pickaxe at a
    /// placed table, then mine the nearest exposed stone, each step
    /// server-confirmed. Running out of logs sends the run back to
    /// gathering instead of handing control back.
    fn chain_tick(
        &mut self,
        view: &View<'_>,
        active: &super::menu::ActiveDecision,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        own: &[Cell],
    ) -> MenuOutcome {
        if self.collect2.chain_since.is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(240)) {
            tracing::info!("Collect2 chain timed out after the confirmed log");
            return self.finish_chain_failed(active, "collect2_chain_timeout", now, stream, player, feet);
        }
        let count_of = |pred: &dyn Fn(&str) -> bool| items(player).filter(|(_, id, _)| pred(id)).map(|(_, _, n)| n).sum::<u32>();
        let planks_n = count_of(&|id: &str| id.ends_with("_planks"));
        let sticks = count_of(&|id: &str| id == "minecraft:stick");
        let tables = count_of(&|id: &str| id == "minecraft:crafting_table");
        let logs = log_count(player);
        if count_of(&|id: &str| id.ends_with("_pickaxe")) == 0 {
            let placed = self
                .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
                .is_some();
            // Reuse an owned table before crafting a new one: a table
            // placed earlier in the chain (or a previous run) stays
            // ours even after a log run walks out of its local range.
            // Crafting a fresh table from the first log at every new
            // tree burns logs that should go to planks and sticks.
            let distant_table = if tables == 0 && !placed {
                self.table
                    .filter(|_| self.table_dimension == Some(stream.current_dimension()))
                    .into_iter()
                    .chain(
                        self.camp
                            .owned
                            .iter()
                            .filter(|(_, kind)| kind == "minecraft:crafting_table")
                            .map(|(cell, _)| *cell),
                    )
                    .filter(|cell| matches!(view.id(*cell), Some("minecraft:crafting_table") | None))
                    .min_by(|a, b| {
                        let da = (feet[0] - (a[0] as f32 + 0.5))
                            .hypot(feet[2] - (a[2] as f32 + 0.5));
                        let db = (feet[0] - (b[0] as f32 + 0.5))
                            .hypot(feet[2] - (b[2] as f32 + 0.5));
                        da.total_cmp(&db)
                    })
            } else {
                None
            };
            // Walk back to that table only once the carried wood can
            // finish the pickaxe (3 planks plus 2 sticks, i.e. 5
            // plank-equivalents, or 3 when the sticks are already
            // made). Going back with a single log cost two round
            // trips inside the chain time limit.
            let plank_equiv = logs * 4 + planks_n;
            let table_trip_ready = if sticks >= 2 {
                plank_equiv >= 3
            } else {
                plank_equiv >= 5
            };
            if let Some(cell) = distant_table.filter(|_| table_trip_ready) {
                let goal = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
                self.note("Collect2: returning to the placed crafting table");
                return match self.engine_travel(stream, collisions, player, feet, now, goal, 2.2) {
                    PlanRun::Running | PlanRun::Arrived => MenuOutcome::Active,
                    PlanRun::Failed => {
                        self.collect2.plan = None;
                        self.note("Collect2: placed crafting table unreachable; not crafting a new one");
                        MenuOutcome::Active
                    }
                };
            }
            let item = if tables == 0 && !placed && distant_table.is_none() && planks_n >= 4 {
                "minecraft:crafting_table"
            } else if tables == 0 && !placed && logs > 0 {
                "minecraft:planks"
            } else if sticks < 2 && planks_n >= 5 {
                "minecraft:stick"
            } else if sticks < 2 && logs > 0 {
                "minecraft:planks"
            } else if tables > 0 && !placed && sticks >= 2 && planks_n >= 3 {
                // Keep a held table in the inventory while gathering
                // and crafting sticks and planks; place it only once
                // the pickaxe materials are ready, so a log run to a
                // new tree never leaves it behind out of reach.
                super::crafting::PLACE_TABLE_ITEM
            } else if placed && sticks >= 2 && planks_n >= 3 {
                "minecraft:wooden_pickaxe"
            } else if logs > 0 {
                "minecraft:planks"
            } else {
                // Out of wood: gather another log, then resume here.
                // Crafting consumed logs, so the next gain is measured
                // from the count as it stands now.
                self.collect2.chain_needs_log = true;
                self.collect2.before_logs = logs;
                self.collect2.target = None;
                self.collect2.plan = None;
                self.note("Collect2: gathering another log for the pickaxe chain");
                return MenuOutcome::Active;
            };
            return match self.drive_chain_craft(active, item, stream, collisions, player, feet, now) {
                Ok(true) => {
                    tracing::info!(item, "Collect2 chain step confirmed");
                    MenuOutcome::Active
                }
                Ok(false) => MenuOutcome::Active,
                Err(reason) => {
                    tracing::info!(item, reason, "Collect2 chain step failed; log already confirmed");
                    self.finish_chain_failed(active, "collect2_chain_craft_failed", now, stream, player, feet)
                }
            };
        }
        // Wooden pickaxe carried: mine the nearest exposed stone.
        let cobble = count_of(&|id: &str| id == "minecraft:cobblestone");
        if self.collect2.chain_cobble_before.is_none() {
            self.collect2.chain_cobble_before = Some(cobble);
        }
        if cobble > self.collect2.chain_cobble_before.unwrap_or(0) {
            tracing::info!(position = ?feet, "Collect2 confirmed cobblestone in inventory");
            return self.finish_chain(active, player);
        }
        if self.collect2.chain_stone.is_none() {
            self.collect2.chain_stone = dig_down_stone(view, feet)
                .or_else(|| nearest_stone(view, feet));
            if self.collect2.chain_stone.is_none() {
                self.note("Collect2: no stone in reach yet");
                return MenuOutcome::Active;
            }
            tracing::info!(target = ?self.collect2.chain_stone, "Collect2 chain stone target");
        }
        let cell = self.collect2.chain_stone.unwrap();
        if view.id(cell).is_some_and(|id| id == "minecraft:stone") {
            // Buried target: break the natural ground above it from
            // the top down, stepping into the hole as it deepens,
            // instead of walking to a distant face.
            if !passable(view.id([cell[0], cell[1] + 1, cell[2]])) {
                let top = (cell[1] + 1..=cell_of(feet)[1] + 1)
                    .rev()
                    .map(|y| [cell[0], y, cell[2]])
                    .find(|c| diggable_natural(view.id(*c)) && in_mine_reach(feet, *c));
                if let Some(blocker) = top {
                    self.mine = Some(blocker);
                    self.mine_exact = true;
                    self.pathfind_natural_cut = true;
                    self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                    self.note("Collect2: digging down to stone");
                    return MenuOutcome::Active;
                }
            }
            if in_mine_reach(feet, cell) {
                self.mine = Some(cell);
                self.mine_exact = true;
                self.pathfind_natural_cut = true;
                select_tool(player, "_pickaxe");
                self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                self.note("Collect2: mining stone for cobblestone");
                return MenuOutcome::Active;
            }
            let goal = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
            return match self.engine_travel(stream, collisions, player, feet, now, goal, 1.6) {
                PlanRun::Running | PlanRun::Arrived => MenuOutcome::Active,
                PlanRun::Failed => {
                    self.collect2.chain_stone = None;
                    self.collect2.plan = None;
                    MenuOutcome::Active
                }
            };
        }
        // Stone broken: walk onto the drop until the cobble lands.
        if self.collect2.chain_stone_broken_at.is_none() {
            self.collect2.chain_stone_broken_at = Some(now);
        }
        if self.collect2.chain_stone_broken_at.is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(10)) {
            tracing::info!(?cell, "Collect2 stone broke without a cobblestone pickup");
            return self.finish_chain_failed(active, "collect2_stone_no_pickup", now, stream, player, feet);
        }
        self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
        self.note("Collect2: collecting the cobblestone drop");
        MenuOutcome::Active
    }

    /// Follow the held plan one step, replanning on stall. Shared by the
    /// trunk route, drop chase, scaffold walk and explore leg.
    fn follow_plan(
        &mut self,
        view: &View<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
        player: &mut PlayerState,
        now: Duration,
        own: &[Cell],
    ) -> PlanRun {
        // Progress means closing on the current step, not just moving.
        // Mining in place is also progress: a hand dig leaves the feet
        // still for seconds, and calling it a stall banned good digs.
        if let Some(step) = self.collect2.plan.as_ref().and_then(|p| p.steps.get(self.collect2.step_index)) {
            let dist = horizontal(feet, step.to) + (feet[1] - step.to[1]).abs();
            if self.collect2.last_step_dist.is_none_or(|prev| dist + 0.25 < prev) {
                self.collect2.last_step_dist = Some(dist);
                self.collect2.last_progress_at = Some(now);
            }
            let mining = matches!(step.kind, StepKind::Dig | StepKind::BreakPlaced)
                && step.dig.iter().any(|c| {
                    view.id(*c).is_some_and(|id| id != "minecraft:air") && in_mine_reach(feet, *c)
                });
            if mining {
                if self.collect2.mining_since.is_none() {
                    self.collect2.mining_since = Some(now);
                }
                // Thirty seconds covers the slowest hand dig; past it
                // the mine is not happening and the stall may fire.
                if self.collect2.mining_since.is_some_and(|s| now.saturating_sub(s) < Duration::from_secs(30)) {
                    self.collect2.last_progress_at = Some(now);
                }
            } else {
                self.collect2.mining_since = None;
            }
        }
        let stalled = self.collect2.last_progress_at.is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(10));
        let goal_moved = self.collect2.plan_goal.is_some_and(|held| horizontal(held, goal) > 1. || (held[1] - goal[1]).abs() > 1.);
        if goal_moved {
            self.collect2.plan = None;
            self.collect2.plan_goal = None;
            self.collect2.step_index = 0;
        }
        if self.collect2.plan.is_none() || stalled {
            if stalled && self.collect2.replans >= 3 {
                return PlanRun::Failed;
            }
            // One-step partial plans finish instantly and used to make
            // this search run every tick on the canopy. Space searches
            // out; the walk keeps heading at the goal meanwhile.
            if !stalled
                && self.collect2.search_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_millis(500))
            {
                self.goal = Some(goal);
                self.note("Collect2: walking");
                return PlanRun::Running;
            }
            self.collect2.search_at = Some(now);
            if stalled {
                self.collect2.replans += 1;
                // Ban the step the walk could not execute, so the new
                // search routes around it instead of repeating it. The
                // search keys edges by node cell, so ban the plan edge
                // itself (previous step's landing to this step's
                // landing) as well as the feet-keyed edge: with only
                // the feet key, a stalled second step kept reappearing
                // in every replan.
                if let Some(plan) = self.collect2.plan.as_ref()
                    && let Some(step) = plan.steps.get(self.collect2.step_index)
                {
                    let mut edges = vec![(cell_of(feet), cell_of(step.to))];
                    if self.collect2.step_index > 0 {
                        edges.push((
                            cell_of(plan.steps[self.collect2.step_index - 1].to),
                            cell_of(step.to),
                        ));
                    }
                    for edge in edges {
                        if !self.collect2.blocked_edges.contains(&edge) && self.collect2.blocked_edges.len() < 32 {
                            self.collect2.blocked_edges.push(edge);
                            tracing::info!(?edge, kind = ?step.kind, "Collect2 blocked step edge");
                        }
                    }
                }
            }
            let target = self.collect2.target;
            let mut plan = plan_to(view, feet, goal, |p| {
                target.is_some_and(|t| in_mine_reach(p, t)) || horizontal(p, goal) <= 1.4 && (p[1] - goal[1]).abs() <= 2.
            }, has_scaffold(player), false, own, &self.collect2.blocked_edges);
            if !plan.reached && enclosed(view, feet) {
                let escape = plan_to(view, feet, goal, |p| {
                    target.is_some_and(|t| in_mine_reach(p, t)) || horizontal(p, goal) <= 1.4 && (p[1] - goal[1]).abs() <= 2.
                }, has_scaffold(player), true, own, &self.collect2.blocked_edges);
                if escape.reached || !escape.steps.is_empty() {
                    plan = escape;
                }
            }
            tracing::info!(reached = plan.reached, legs = plan.steps.len(), feet = ?feet, goal = ?goal, "Collect2 search finished");
            if plan.steps.is_empty() && !plan.reached {
                return PlanRun::Failed;
            }
            for step in &plan.steps {
                if step.kind == StepKind::BreakPlaced {
                    for cell in &step.dig {
                        if !self.collect2.placed_breaks_logged.contains(cell) {
                            tracing::info!(?cell, id = view.id(*cell).unwrap_or("unresolved"), "Collect2 breaking a placed block to get unstuck");
                            self.collect2.placed_breaks_logged.push(*cell);
                        }
                    }
                }
            }
            self.collect2.plan = Some(plan);
            self.collect2.plan_goal = Some(goal);
            self.collect2.step_index = 0;
            self.collect2.last_step_dist = None;
            self.collect2.last_progress_at = Some(now);
        }
        let Some(plan) = self.collect2.plan.clone() else {
            return PlanRun::Running;
        };
        while self.collect2.step_index < plan.steps.len() {
            let step = &plan.steps[self.collect2.step_index];
            if step_done(feet, step, view) {
                self.collect2.step_index += 1;
                self.collect2.last_step_dist = None;
                continue;
            }
            if self.collect2.step_log_at.is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(2)) {
                self.collect2.step_log_at = Some(now);
                tracing::info!(index = self.collect2.step_index, kind = ?step.kind, to = ?step.to, feet = ?feet, "Collect2 following step");
            }
            self.apply_step(view, feet, step, player);
            return PlanRun::Running;
        }
        self.collect2.plan = None;
        self.goal = Some(goal);
        self.note("Collect2: walking");
        PlanRun::Running
    }

    fn apply_step(&mut self, view: &View<'_>, feet: [f32; 3], step: &Step, player: &mut PlayerState) {
        match step.kind {
            StepKind::Dig | StepKind::BreakPlaced => {
                if let Some(cell) = step.dig.iter().copied().find(|c| view.id(*c).is_some_and(|id| id != "minecraft:air")) {
                    if !in_mine_reach(feet, cell) {
                        self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                        self.note("Collect2: walking");
                        return;
                    }
                    self.mine = Some(cell);
                    self.mine_exact = true;
                    self.goal = Some([cell[0] as f32 + 0.5, feet[1], cell[2] as f32 + 0.5]);
                    if step.kind == StepKind::BreakPlaced {
                        self.pathfind_placed_cut = true;
                        self.note("Collect2: breaking a placed block to get unstuck");
                    } else {
                        self.pathfind_natural_cut = true;
                        if let Some(id) = view.id(cell) {
                            if log(id) || id.ends_with("_leaves") {
                                select_tool(player, "_axe");
                            } else if dig_seconds(id).is_some_and(|s| s < 1.) {
                                select_tool(player, "_shovel");
                            } else {
                                select_tool(player, "_pickaxe");
                            }
                        }
                        self.note("Collect2: mining a natural block on the route");
                    }
                    return;
                }
                self.goal = Some(step.to);
                self.note("Collect2: walking");
            }
            StepKind::Pillar | StepKind::Bridge => {
                if let Some(at) = step.place_at {
                    if self.is_home_approach_cell(at, view.stream.current_dimension()) {
                        tracing::info!(
                            cell = ?at,
                            kind = ?step.kind,
                            "Collect2 refused placement on protected home approach cell"
                        );
                        self.goal = Some(step.to);
                        return;
                    }
                    if view.id(at).is_some_and(|id| id != "minecraft:air") {
                        self.goal = Some(step.to);
                        return;
                    }
                }
                if !has_scaffold(player) {
                    self.note("Collect2: no scaffold block in inventory");
                    self.goal = Some(step.to);
                    return;
                }
                let slot = items(player)
                    .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                    .map(|(slot, _, _)| slot);
                if let Some(slot) = slot {
                    equip(player, slot, view.stream.local_player_runtime_id());
                }
                self.pathfind_pillar = step.kind == StepKind::Pillar;
                if let Some((against, face)) = step.place_against {
                    if let Some(at) = step.place_at {
                        self.remember_plug(view.stream.current_dimension(), at);
                    }
                    self.use_block = Some((against, true));
                    self.use_face = Some(face);
                    self.note(if self.pathfind_pillar { "Collect2: pillaring up" } else { "Collect2: bridging a gap" });
                }
            }
            StepKind::Walk | StepKind::Jump | StepKind::Swim | StepKind::Fall => {
                let mut goal = step.to;
                if step.kind == StepKind::Swim && step.to[1] >= feet[1] - 0.6 {
                    // Hold jump so the drive swims up instead of walking
                    // the pool floor: it jumps when the goal sits above
                    // the feet, and a surface step alone is too low. A
                    // swim far below is a dive and keeps its own goal.
                    goal[1] = goal[1].max(feet[1] + 0.65);
                }
                if feet[1] > step.to[1] + 0.6 {
                    // Small drops keep the goal at feet height so the
                    // walk crosses the lip before it falls. A big drop
                    // (a cliff into water) froze at the lip with that
                    // goal, so aim at the landing itself, overshot past
                    // the edge, and let the fall happen.
                    let big_drop = step.kind == StepKind::Fall && feet[1] - step.to[1] > 4.0;
                    if !big_drop {
                        goal[1] = feet[1];
                    }
                    let dx = step.to[0] - feet[0];
                    let dz = step.to[2] - feet[2];
                    let len = dx.hypot(dz);
                    if len > 0.05 {
                        goal[0] = step.to[0] + dx / len * 0.35;
                        goal[2] = step.to[2] + dz / len * 0.35;
                    }
                }
                self.goal = Some(goal);
                self.pathfind_close = true;
                self.note(match step.kind {
                    StepKind::Swim => "Collect2: swimming",
                    StepKind::Jump => "Collect2: jumping",
                    StepKind::Fall => "Collect2: dropping",
                    _ => "Collect2: walking",
                });
            }
        }
    }
}

enum PlanRun {
    Running,
    Arrived,
    Failed,
}

impl Gear {
    /// Travel one leg on the pathfind engine (the same runner hunt,
    /// flee and go-home use) instead of collect2's own search. Collect2
    /// keeps target choice, breaking, pickup and crafting; the engine
    /// owns walking, digging through, pillaring and drops on the way.
    fn engine_travel(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        goal: [f32; 3],
        radius: f32,
    ) -> PlanRun {
        self.pathfind.start_go_to(goal, radius, now);
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note: "Collect2: walking",
        };
        let outcome = self.pathfind.tick(stream, collisions, player, feet, now, &mut drive);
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
            if let Some(id) = terrain::identifier(stream, collisions, mine) {
                if let Some(suffix) = tool_suffix_for(id) {
                    select_tool(player, suffix);
                }
            }
        }
        if drive.need_scaffold {
            let slot = items(player)
                .find(|(_, id, n)| *n > 0 && engine_scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some(use_block) = drive.use_block {
            self.use_block = Some(use_block);
            self.use_face = drive.use_face;
        }
        self.note(drive.note);
        match outcome {
            SkillOutcome::Active => PlanRun::Running,
            SkillOutcome::Succeeded { .. } => PlanRun::Arrived,
            SkillOutcome::Failed { reason } => {
                tracing::info!(%reason, ?goal, "Collect2 engine travel failed");
                self.pathfind.reset();
                PlanRun::Failed
            }
        }
    }
}

fn nearest_dirt(view: &View<'_>, feet: [f32; 3], failed: &[(Cell, Duration)], now: Duration) -> Option<Cell> {
    let base = cell_of(feet);
    let mut best: Option<(Cell, f32)> = None;
    for radius in 1_i32..=24 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let wx = base[0] + dx;
                let wz = base[2] + dz;
                for y in (base[1] - 8)..=(base[1] + 8) {
                    let cell = [wx, y, wz];
                    // A failed dirt stand bans its bank, not just the
                    // cell: the picker otherwise cycles through the
                    // neighbouring cells of one unreachable bank (the
                    // pond's far side at 2:01 PM) every few seconds.
                    if failed.iter().any(|(c, until)| {
                        *until > now
                            && (c[0] - cell[0]).abs() <= 3
                            && (c[2] - cell[2]).abs() <= 3
                            && (c[1] - cell[1]).abs() <= 2
                    }) {
                        continue;
                    }
                    if !matches!(view.id(cell), Some("minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt")) {
                        continue;
                    }
                    if !passable(view.id([wx, y + 1, wz])) {
                        continue;
                    }
                    if terrain::threatens_structure(view.stream, view.collisions, cell, &[]) {
                        continue;
                    }
                    let d = horizontal(feet, [wx as f32 + 0.5, y as f32, wz as f32 + 0.5]);
                    if best.is_none_or(|(_, old)| d < old) {
                        best = Some((cell, d));
                    }
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|(c, _)| c)
}

/// Natural ground a short dig down may break. Anything placed
/// (planks, bricks, wool, doors) is absent on purpose: the whitelist
/// is the guard, so a dig never takes a built block.
fn diggable_natural(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:coarse_dirt"
                | "minecraft:sand"
                | "minecraft:gravel"
                | "minecraft:clay"
                | "minecraft:stone"
                | "minecraft:andesite"
                | "minecraft:diorite"
                | "minecraft:granite"
        )
    )
}

/// Stone within a few blocks under natural ground: reachable by
/// digging straight down or a short staircase from the feet, with
/// only whitelisted natural blocks above it and no build nearby.
/// Walking to a distant exposed face is the fallback, not the plan;
/// that walk took about two minutes and lost the brain choice.
fn dig_down_stone(view: &View<'_>, feet: [f32; 3]) -> Option<Cell> {
    let base = cell_of(feet);
    let mut best: Option<(Cell, f32)> = None;
    for radius in 0_i32..=4 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if radius > 0 && dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let wx = base[0] + dx;
                let wz = base[2] + dz;
                for y in (base[1] - 6)..=(base[1] - 1) {
                    let cell = [wx, y, wz];
                    if view.id(cell) != Some("minecraft:stone") {
                        continue;
                    }
                    if terrain::threatens_structure(view.stream, view.collisions, cell, &[])
                        || terrain::constructed_near(view.stream, view.collisions, cell, 2)
                    {
                        continue;
                    }
                    let clear = (y + 1..=base[1] + 1).all(|above| {
                        let c = [wx, above, wz];
                        passable(view.id(c)) || diggable_natural(view.id(c))
                    });
                    if !clear {
                        continue;
                    }
                    let d = horizontal(feet, [wx as f32 + 0.5, y as f32, wz as f32 + 0.5])
                        + (base[1] - y) as f32 * 0.5;
                    if best.is_none_or(|(_, old)| d < old) {
                        best = Some((cell, d));
                    }
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|(c, _)| c)
}

fn nearest_stone(view: &View<'_>, feet: [f32; 3]) -> Option<Cell> {
    let base = cell_of(feet);
    let mut best: Option<(Cell, f32)> = None;
    for radius in 1_i32..=24 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let wx = base[0] + dx;
                let wz = base[2] + dz;
                for y in (base[1] - 8)..=(base[1] + 8) {
                    let cell = [wx, y, wz];
                    if view.id(cell) != Some("minecraft:stone") {
                        continue;
                    }
                    if !passable(view.id([wx, y + 1, wz])) {
                        continue; // not exposed
                    }
                    if terrain::threatens_structure(view.stream, view.collisions, cell, &[]) {
                        continue;
                    }
                    let d = horizontal(feet, [wx as f32 + 0.5, y as f32, wz as f32 + 0.5]);
                    if best.is_none_or(|(_, old)| d < old) {
                        best = Some((cell, d));
                    }
                }
            }
        }
        if best.is_some() {
            break;
        }
    }
    best.map(|(c, _)| c)
}

/// How long scanned ground is passed over before a search may return.
const EXPLORED_FOR: Duration = Duration::from_secs(600);
/// A stand this close to scanned ground would see the same trees.
const EXPLORED_RADIUS: f32 = 8.;

/// The next place to scan for trunks: a short leg to ground not yet
/// scanned, or a longer one when every short leg is spent.
fn explore_stand(
    view: &View<'_>,
    gear: &Gear,
    feet: [f32; 3],
    failed: &[(Cell, Duration)],
    explored: &[([f32; 3], Duration)],
    now: Duration,
) -> Option<[f32; 3]> {
    let base = cell_of(feet);
    // Short legs: the engine routes these reliably and the trunk scan
    // refreshes at each stop. Sixteen-block legs kept failing from
    // trap cells mid-route or crawling over canopy until the brain
    // superseded the run.
    for scale in [1, 2, 3] {
        let mut best: Option<([f32; 3], f32)> = None;
        for (dx, dz) in [(10, 0), (-10, 0), (0, 10), (0, -10), (7, 7), (-7, 7), (7, -7), (-7, -7)] {
            let Some(stand) = ground_stand(view, base[0] + dx * scale, base[2] + dz * scale, base[1] + 8) else {
                continue;
            };
            if !gear.within_material_radius(stand) {
                continue;
            }
            if failed.iter().any(|(c, until)| *c == cell_of(stand) && *until > now) {
                continue;
            }
            if explored
                .iter()
                .any(|(place, until)| *until > now && horizontal(*place, stand) < EXPLORED_RADIUS)
            {
                continue;
            }
            // Never explore into a build: a stand inside the adopted
            // house put the player on its ladder instead of finding a
            // tree. The same constructed-near guard that keeps trunk
            // targets wild applies to explore stands.
            if terrain::constructed_near(view.stream, view.collisions, cell_of(stand), 3) {
                continue;
            }
            let home_penalty = gear.distance_from_home(stand).unwrap_or(0.) * 0.25;
            let score = stand[1] + horizontal(feet, stand) * 0.05 - home_penalty;
            if best.is_none_or(|(_, s)| score > s) {
                best = Some((stand, score));
            }
        }
        if let Some((stand, _)) = best {
            return Some(stand);
        }
    }
    None
}

