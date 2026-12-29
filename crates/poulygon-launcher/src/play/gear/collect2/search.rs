//! Movement cost model and bounded A* over the live world: the
//! mineflayer-pathfinder half of the port. Costs, safe drops, dig
//! labor, pillaring, bridging and parkour live here; the collector
//! state machine in the parent module drives the steps.

use super::super::terrain;
use super::Cell;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::time::{Duration, Instant};

/// Deepest planned fall onto solid ground. Bedrock fall damage starts
/// past three blocks, and mineflayer's default allows four; three keeps
/// every landing safe. Drops into water stay unlimited, as there.
const MAX_DROP: i32 = 3;
const MAX_NODES: usize = 4096;
// Gear gets well under 50 ms a frame on average: a search that hits
// this budget returns its best partial plan and follow_plan
// re-searches at most twice a second, so long routes spread across
// frames instead of stalling one. At 200 ms a single search ate a
// whole frame; at 15 ms searches starved to one or two legs and the
// walk orbited in place, so 40 ms is the middle point.
const PLAN_BUDGET: Duration = Duration::from_millis(40);

const COST_WALK: u32 = 10;
const COST_DIAG: u32 = 14;
const COST_JUMP: u32 = 22;
const COST_SWIM: u32 = 35;
const COST_PARKOUR: u32 = 30;
const COST_PLACE: u32 = 25;
const COST_PLACED_BREAK: u32 = 500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StepKind {
    Walk,
    Jump,
    Swim,
    Fall,
    Dig,
    Pillar,
    Bridge,
    BreakPlaced,
}

#[derive(Clone, Debug)]
pub(super) struct Step {
    pub(super) kind: StepKind,
    pub(super) to: [f32; 3],
    pub(super) dig: Vec<Cell>,
    pub(super) place_against: Option<(Cell, u8)>,
    pub(super) place_at: Option<Cell>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Plan {
    pub(super) steps: Vec<Step>,
    pub(super) reached: bool,
}

pub(super) fn cell_of(p: [f32; 3]) -> Cell {
    [p[0].floor() as i32, p[1].floor() as i32, p[2].floor() as i32]
}

pub(super) struct View<'a> {
    pub(super) stream: &'a WorldStream,
    pub(super) collisions: &'a PhysicsCollisionRegistries,
    palette: sim::PaletteWorld<'a>,
}

impl<'a> View<'a> {
    pub(super) fn open(
        stream: &'a WorldStream,
        collisions: &'a PhysicsCollisionRegistries,
    ) -> Self {
        let palette = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        Self { stream, collisions, palette }
    }
}

impl View<'_> {
    pub(super) fn id(&self, cell: Cell) -> Option<&str> {
        terrain::identifier(self.stream, self.collisions, cell)
    }
    pub(super) fn loaded(&self, cell: Cell) -> bool {
        terrain::runtime_id(self.stream, cell).is_some()
    }
    pub(super) fn water(&self, cell: Cell) -> bool {
        matches!(self.id(cell), Some("minecraft:water" | "minecraft:flowing_water"))
    }
    pub(super) fn hazard(&self, cell: Cell) -> bool {
        matches!(
            self.id(cell),
            Some("minecraft:lava" | "minecraft:flowing_lava" | "minecraft:fire" | "minecraft:cobweb")
        )
    }
    pub(super) fn ray_hit(
        &self,
        origin: [f32; 3],
        target_point: [f32; 3],
        max_distance: f32,
    ) -> Option<Cell> {
        let to = [
            f64::from(target_point[0] - origin[0]),
            f64::from(target_point[1] - origin[1]),
            f64::from(target_point[2] - origin[2]),
        ];
        let length = (to[0] * to[0] + to[1] * to[1] + to[2] * to[2]).sqrt();
        if !length.is_finite() || length < 0.01 {
            return None;
        }
        self.palette
            .block_interaction_ray_current(
                sim::Vec3::new(
                    f64::from(origin[0]),
                    f64::from(origin[1]),
                    f64::from(origin[2]),
                ),
                sim::Vec3::new(to[0] / length, to[1] / length, to[2] / length),
                f64::from(max_distance),
            )
            .ok()
            .flatten()
            .map(|hit| hit.block_pos)
    }
    pub(super) fn block_center(&self, cell: Cell) -> [f32; 3] {
        terrain::block_center(&self.palette, cell)
    }
}

/// Natural non-solid plants and surface foliage that neither support standing
/// nor physically block walking through a cell, even when they intercept the
/// interaction raycast (notably `minecraft:vine` draped on wild trunks).
pub(super) fn non_solid_foliage(id: &str) -> bool {
    matches!(
        id,
        "minecraft:vine"
            | "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:short_dry_grass"
            | "minecraft:tall_dry_grass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:snow_layer"
            | "minecraft:deadbush"
            | "minecraft:bush"
            | "minecraft:firefly_bush"
            | "minecraft:wildflowers"
            | "minecraft:leaf_litter"
            | "minecraft:pink_petals"
            | "minecraft:pale_hanging_moss"
            | "minecraft:glow_lichen"
            | "minecraft:moss_carpet"
            | "minecraft:brown_mushroom"
            | "minecraft:red_mushroom"
            | "minecraft:dandelion"
            | "minecraft:poppy"
            | "minecraft:blue_orchid"
            | "minecraft:allium"
            | "minecraft:azure_bluet"
            | "minecraft:oxeye_daisy"
            | "minecraft:cornflower"
            | "minecraft:lily_of_the_valley"
            | "minecraft:sunflower"
            | "minecraft:lilac"
            | "minecraft:rose_bush"
            | "minecraft:peony"
            | "minecraft:double_plant"
            | "minecraft:yellow_flower"
            | "minecraft:red_flower"
            | "minecraft:sweet_berry_bush"
    ) || id.ends_with("_tulip")
        || id.ends_with("_sapling")
        || id.ends_with("_vines")
        || id.ends_with("_flowers")
}

/// Body cells the player can walk through without breaking anything.
pub(super) fn passable(id: Option<&str>) -> bool {
    match id {
        None => false,
        Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water") => true,
        Some(s) => s.ends_with("_leaves") || non_solid_foliage(s),
    }
}

/// Solid ground the player can stand on. Leaves and the target trunk
/// itself never count: a stand must rest on real ground.
pub(super) fn solid_support(id: Option<&str>) -> bool {
    match id {
        None | Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water") => false,
        Some(s) => !s.ends_with("_leaves") && !passable(Some(s)),
    }
}

/// Natural blocks this module may dig, with rough dig seconds that feed
/// the mineflayer labor cost `(1 + 3 * dig_time) * dig_cost`. Anything
/// placed by a player is absent on purpose and can never be dug here.
pub(super) fn dig_seconds(id: &str) -> Option<f32> {
    if super::super::log(id) {
        return Some(3.0);
    }
    if id.ends_with("_leaves") {
        return Some(0.2);
    }
    Some(match id {
        "minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt" | "minecraft:podzol"
        | "minecraft:rooted_dirt" | "minecraft:sand" | "minecraft:red_sand" | "minecraft:gravel"
        | "minecraft:clay" => 0.75,
        "minecraft:stone" | "minecraft:granite" | "minecraft:diorite" | "minecraft:andesite"
        | "minecraft:sandstone" | "minecraft:red_sandstone" | "minecraft:tuff" => 7.5,
        "minecraft:deepslate" | "minecraft:cobbled_deepslate" => 10.0,
        _ => return None,
    })
}

fn is_container(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:chest"
                | "minecraft:trapped_chest"
                | "minecraft:ender_chest"
                | "minecraft:barrel"
                | "minecraft:furnace"
                | "minecraft:lit_furnace"
                | "minecraft:blast_furnace"
                | "minecraft:smoker"
        )
    ) || id.is_some_and(|s| s.ends_with("_shulker_box"))
}

/// Ground stand in one column at or below `from_y`, plus a swim flag when
/// the only footing is the water surface.
pub(super) fn column_stand(view: &View<'_>, x: i32, z: i32, from_y: i32) -> Option<([f32; 3], bool)> {
    for y in (from_y - MAX_DROP - 20..=from_y).rev() {
        let feet_cell = [x, y, z];
        if !view.loaded(feet_cell) || view.hazard(feet_cell) {
            return None;
        }
        if view.water(feet_cell) {
            if passable(view.id([x, y + 1, z])) {
                return Some(([x as f32 + 0.5, y as f32 + 0.4, z as f32 + 0.5], true));
            }
            continue;
        }
        if !passable(view.id(feet_cell)) || !passable(view.id([x, y + 1, z])) {
            continue;
        }
        if solid_support(view.id([x, y - 1, z])) {
            return Some(([x as f32 + 0.5, y as f32, z as f32 + 0.5], false));
        }
    }
    None
}

/// Stand found by scanning down from above a column, for target stands
/// and explore goals where the drop may exceed the safe walking drop.
pub(super) fn ground_stand(view: &View<'_>, x: i32, z: i32, from_y: i32) -> Option<[f32; 3]> {
    for y in (from_y - 24..=from_y).rev() {
        let feet_cell = [x, y, z];
        if !view.loaded(feet_cell) || view.hazard(feet_cell) || view.water(feet_cell) {
            continue;
        }
        if passable(view.id(feet_cell))
            && passable(view.id([x, y + 1, z]))
            && solid_support(view.id([x, y - 1, z]))
        {
            return Some([x as f32 + 0.5, y as f32, z as f32 + 0.5]);
        }
    }
    None
}

struct Ctx<'a> {
    view: &'a View<'a>,
    scaffold: bool,
    allow_placed_break: bool,
    own: Vec<Cell>,
}

/// Cost of breaking one body cell, or a prune when the owner rules or
/// the block itself forbid it. Mirrors mineflayer `safeOrBreak`.
fn break_cost(ctx: &Ctx<'_>, cell: Cell, placed_ok: bool) -> Option<u32> {
    let id = ctx.view.id(cell)?;
    // Leaves read as passable for standing, but they are solid blocks:
    // a route whose body cells hold leaves must dig them, not walk
    // through them. Wedging against a leaf wall froze the walk.
    if passable(Some(id)) && !id.ends_with("_leaves") {
        return Some(0);
    }
    if ctx.view.hazard(cell) || ctx.view.water(cell) {
        return None;
    }
    // Leaves beside a build are part of that build (the house oaks stand
    // on stone bricks), not wild foliage. They may be dug only on the
    // enclosed escape route, at placed-break cost so the search uses
    // the fewest, and the step kind then logs each break.
    if id.ends_with("_leaves")
        && (terrain::constructed_near(ctx.view.stream, ctx.view.collisions, cell, 3)
            || terrain::threatens_structure(ctx.view.stream, ctx.view.collisions, cell, &ctx.own))
    {
        if placed_ok && !ctx.own.contains(&cell) {
            return Some(COST_PLACED_BREAK);
        }
        return None;
    }
    if let Some(secs) = dig_seconds(id) {
        if terrain::threatens_structure(ctx.view.stream, ctx.view.collisions, cell, &ctx.own) {
            return None;
        }
        // Flooding a tunnel is a flow the bot created; mineflayer calls
        // this dontCreateFlow. Lava beside the cell is worse.
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let side = [cell[0] + dx, cell[1], cell[2] + dz];
            if ctx.view.hazard(side) || ctx.view.water(side) || ctx.view.water([side[0], side[1] + 1, side[2]]) {
                return None;
            }
        }
        // Sand or gravel above falls into the opening; price the extra
        // block instead of forbidding the move.
        let above = [cell[0], cell[1] + 1, cell[2]];
        let extra = match ctx.view.id(above) {
            Some("minecraft:sand" | "minecraft:gravel" | "minecraft:red_sand") => 8,
            _ => 0,
        };
        return Some(10 + (secs * 10.) as u32 + extra);
    }
    if placed_ok && terrain::is_constructed(id) && !is_container(Some(id)) {
        if ctx.own.contains(&cell) {
            return None;
        }
        return Some(COST_PLACED_BREAK);
    }
    None
}

fn body_breaks(ctx: &Ctx<'_>, x: i32, y: i32, z: i32) -> Option<(Vec<Cell>, u32, bool)> {
    let mut cells = Vec::new();
    let mut cost = 0;
    let mut placed = false;
    for cy in [y, y + 1] {
        let cell = [x, cy, z];
        if !ctx.view.loaded(cell) {
            return None;
        }
        let c = break_cost(ctx, cell, ctx.allow_placed_break)?;
        if c > 0 {
            cells.push(cell);
            cost += c;
            placed |= c >= COST_PLACED_BREAK;
        }
    }
    Some((cells, cost, placed))
}

fn neighbors(ctx: &Ctx<'_>, from: [f32; 3], out: &mut Vec<(Step, u32)>) {
    let fc = cell_of(from);
    let swimming = ctx.view.water(fc) || ctx.view.water([fc[0], fc[1] - 1, fc[2]]);
    for (dx, dz) in [
        (1, 0), (-1, 0), (0, 1), (0, -1),
        (1, 1), (1, -1), (-1, 1), (-1, -1),
    ] {
        let nx = fc[0] + dx;
        let nz = fc[2] + dz;
        let diag = dx != 0 && dz != 0;
        if diag {
            // Diagonal moves need both corner columns open at body height.
            let corner = [(fc[0] + dx, fc[2]), (fc[0], fc[2] + dz)]
                .iter()
                .all(|&(cx, cz)| {
                    [fc[1], fc[1] + 1].iter().all(|&cy| {
                        let id = ctx.view.id([cx, cy, cz]);
                        passable(id) && !id.is_some_and(|s| s.ends_with("_leaves"))
                    })
                });
            if !corner {
                continue;
            }
        }
        // Highest footing first, so a step up beats a drop. A footing is
        // a solid support with a passable or diggable body; drops past
        // MAX_DROP are refused unless the landing is water. Leaves are a
        // footing too: the player physically stands on a canopy, so the
        // planner must be able to walk it and step down leaf top by leaf
        // top. Goal stands still rest on real ground (ground_stand), so
        // a canopy can be crossed but never counts as arrival.
        let mut placed_step = false;
        // Swimming at the surface, the feet cell sits below the water
        // line, so a shore two cells up is a jump out, not a step too far.
        let top = fc[1] + if swimming { 2 } else { 1 };
        for stand_y in (fc[1] - MAX_DROP - 20..=top).rev() {
            let support = [nx, stand_y - 1, nz];
            if !ctx.view.loaded(support) || ctx.view.hazard(support) {
                break;
            }
            if ctx.view.water([nx, stand_y, nz]) && passable(ctx.view.id([nx, stand_y + 1, nz])) {
                // Water near the feet is a swim. A fall into water past
                // a safe drop is not generated at all: the drive will
                // not walk off a high lip, so those steps froze on the
                // shore and every replan re-derived them from a new
                // approach cell. The route must dig down the bank, find
                // a shallow entry, or walk around instead.
                if fc[1] - stand_y > MAX_DROP {
                    continue;
                }
                let kind = if stand_y >= fc[1] - 1 {
                    StepKind::Swim
                } else {
                    StepKind::Fall
                };
                let cost = if kind == StepKind::Swim {
                    COST_SWIM
                } else {
                    COST_WALK + 4 + (fc[1] - stand_y).max(0) as u32 * 20
                };
                out.push((
                    Step {
                        kind,
                        to: [nx as f32 + 0.5, stand_y as f32 + 0.4, nz as f32 + 0.5],
                        dig: Vec::new(),
                        place_against: None,
                        place_at: None,
                    },
                    cost,
                ));
                placed_step = true;
                break;
            }
            let leaf_support = ctx
                .view
                .id(support)
                .is_some_and(|id| id.ends_with("_leaves"));
            if !solid_support(ctx.view.id(support)) && !leaf_support {
                continue;
            }
            let rise = stand_y - fc[1];
            let drop = fc[1] - stand_y;
            if rise > 1 && !(swimming && rise == 2) || drop > MAX_DROP {
                continue;
            }
            let Some((mut breaks, mut bcost, mut placed)) = body_breaks(ctx, nx, stand_y, nz) else {
                continue;
            };
            if drop >= 1 {
                // A drop enters the landing column at the higher feet
                // first, so the body sweeps one cell above the landing
                // head too. A leaf there wedges the straight walk and
                // froze falls one step short of the edge; dig it as
                // part of the step or do not generate the step.
                let above_head = [nx, stand_y + 2, nz];
                let id = ctx.view.id(above_head);
                if !passable(id) || id.is_some_and(|s| s.ends_with("_leaves")) {
                    let Some(extra) = break_cost(ctx, above_head, ctx.allow_placed_break) else {
                        continue;
                    };
                    if extra > 0 {
                        breaks.push(above_head);
                        bcost += extra;
                        placed = placed || extra >= COST_PLACED_BREAK;
                    }
                }
            }
            if leaf_support {
                bcost += 6; // prefer real ground; canopy is a crossing, not a home
            }
            if rise >= 1 && !passable(ctx.view.id([fc[0], fc[1] + 2, fc[2]])) {
                continue; // no headroom to jump into the step
            }
            let kind = if !breaks.is_empty() {
                if placed { StepKind::BreakPlaced } else { StepKind::Dig }
            } else if rise == 2 {
                StepKind::Jump // climbing out of the water onto the shore
            } else if swimming {
                StepKind::Swim
            } else if drop >= 1 {
                StepKind::Fall
            } else if rise == 1 {
                StepKind::Jump
            } else {
                StepKind::Walk
            };
            let mut cost = match kind {
                StepKind::Swim => COST_SWIM,
                StepKind::Jump => COST_JUMP,
                StepKind::Fall => COST_WALK + drop as u32 * 2,
                _ if diag => COST_DIAG,
                _ => COST_WALK,
            };
            cost += bcost;
            if ctx.view.water(fc) {
                cost += 10; // mineflayer liquidCost: leaving water is dear
            }
            out.push((
                Step {
                    kind,
                    to: [nx as f32 + 0.5, stand_y as f32, nz as f32 + 0.5],
                    dig: breaks,
                    place_against: None,
                    place_at: None,
                },
                cost,
            ));
            placed_step = true;
            break;
        }
        if placed_step {
            continue;
        }
        // Parkour: a one-block gap at the same height, landed by a jump.
        if !diag && !swimming {
            let lx = fc[0] + dx * 2;
            let lz = fc[2] + dz * 2;
            if let Some((land, land_swim)) = column_stand(ctx.view, lx, lz, fc[1])
                && !land_swim
                && (cell_of(land)[1] - fc[1]).abs() <= 1
                && body_breaks(ctx, lx, cell_of(land)[1], lz).is_some_and(|(b, _, _)| b.is_empty())
            {
                out.push((
                    Step {
                        kind: StepKind::Jump,
                        to: land,
                        dig: Vec::new(),
                        place_against: None,
                        place_at: None,
                    },
                    COST_PARKOUR,
                ));
                continue;
            }
        }
        // No footing: bridge onto a placed block when carrying one.
        if ctx.scaffold && !diag && !swimming {
            let support_y = fc[1] - 1;
            let dest = [nx, support_y, nz];
            let against = [fc[0], support_y, fc[2]];
            if ctx.view.loaded(dest)
                && matches!(ctx.view.id(dest), Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water"))
                && solid_support(ctx.view.id(against))
            {
                let face = match (dx, dz) {
                    (1, 0) => 5,
                    (-1, 0) => 4,
                    (0, 1) => 3,
                    _ => 2,
                };
                out.push((
                    Step {
                        kind: StepKind::Bridge,
                        to: [nx as f32 + 0.5, fc[1] as f32, nz as f32 + 0.5],
                        dig: Vec::new(),
                        place_against: Some((against, face)),
                        place_at: Some(dest),
                    },
                    COST_PLACE + COST_WALK,
                ));
            }
        }
    }
    // Pillar: place underfoot and jump, mineflayer's 1x1 tower.
    if ctx.scaffold && !swimming {
        let above = [fc[0], fc[1] + 2, fc[2]];
        let support = [fc[0], fc[1] - 1, fc[2]];
        if passable(ctx.view.id(above)) && solid_support(ctx.view.id(support)) {
            out.push((
                Step {
                    kind: StepKind::Pillar,
                    to: [from[0], from[1] + 1., from[2]],
                    dig: Vec::new(),
                    place_against: Some((support, 1)),
                    place_at: Some(fc),
                },
                COST_PLACE + COST_JUMP,
            ));
        }
    }
    // Straight down through a leaf column to the ground within a safe
    // drop: the way off a canopy when no edge is in reach.
    if !swimming
        && ctx
            .view
            .id([fc[0], fc[1] - 1, fc[2]])
            .is_some_and(|id| id.ends_with("_leaves"))
    {
        let mut dig: Vec<Cell> = Vec::new();
        let mut landing: Option<i32> = None;
        for y in (fc[1] - MAX_DROP..fc[1]).rev() {
            let cell = [fc[0], y, fc[2]];
            if ctx.view.id(cell).is_some_and(|id| id.ends_with("_leaves")) {
                dig.push(cell);
            } else if solid_support(ctx.view.id(cell)) {
                landing = Some(y + 1);
                break;
            } else {
                break;
            }
        }
        if let Some(stand_y) = landing {
            if fc[1] - stand_y <= MAX_DROP && !dig.is_empty() {
                let costs: Vec<u32> = dig
                    .iter()
                    .filter_map(|c| break_cost(ctx, *c, ctx.allow_placed_break))
                    .collect();
                if costs.len() == dig.len() {
                    let placed = costs.iter().any(|c| *c >= COST_PLACED_BREAK);
                    out.push((
                        Step {
                            kind: if placed { StepKind::BreakPlaced } else { StepKind::Dig },
                            to: [from[0], stand_y as f32, from[2]],
                            dig,
                            place_against: None,
                            place_at: None,
                        },
                        costs.iter().sum::<u32>() + COST_WALK,
                    ));
                }
            }
        }
    }
    // One leaf at a time when the column runs deeper than a safe drop:
    // dig the leaf underfoot and land on the next leaf or ground one
    // block down, then repeat from there.
    if !swimming {
        let below = [fc[0], fc[1] - 1, fc[2]];
        let under = ctx.view.id([fc[0], fc[1] - 2, fc[2]]);
        if ctx.view.id(below).is_some_and(|id| id.ends_with("_leaves"))
            && (under.is_some_and(|id| id.ends_with("_leaves")) || solid_support(under))
            && let Some(cost) = break_cost(ctx, below, ctx.allow_placed_break)
        {
            out.push((
                Step {
                    kind: if cost >= COST_PLACED_BREAK { StepKind::BreakPlaced } else { StepKind::Dig },
                    to: [from[0], from[1] - 1., from[2]],
                    dig: vec![below],
                    place_against: None,
                    place_at: None,
                },
                cost + COST_WALK,
            ));
        }
    }
    // Straight down through a natural floor, one block at a time.
    let below = [fc[0], fc[1] - 1, fc[2]];
    if !swimming
        && solid_support(ctx.view.id(below))
        && break_cost(ctx, below, false).is_some_and(|c| c > 0)
        && passable(ctx.view.id([fc[0], fc[1] - 2, fc[2]]))
    {
        if let Some(cost) = break_cost(ctx, below, false) {
            out.push((
                Step {
                    kind: StepKind::Dig,
                    to: [from[0], from[1] - 1., from[2]],
                    dig: vec![below],
                    place_against: None,
                    place_at: None,
                },
                cost + COST_WALK,
            ));
        }
    }
}

fn heuristic(from: [f32; 3], goal: [f32; 3]) -> u32 {
    let dx = (from[0] - goal[0]).abs();
    let dz = (from[2] - goal[2]).abs();
    let dy = (from[1] - goal[1]).abs();
    (((dx.max(dz) + 0.41 * dx.min(dz)) * 10.) as u32) + (dy * 15.) as u32
}

struct Node {
    point: [f32; 3],
    parent: usize,
    step: Option<Step>,
    g: u32,
}

/// Simulator check for a drop or jump, run before the planner commits
/// to it. Identifier heights miss slab and shape detail, so a step only
/// survives when the real tick lands on the target with no fall damage.
/// Place steps cannot be checked this way: their block does not exist yet.
fn verified(view: &View<'_>, from: [f32; 3], step: &Step, cache: &mut HashMap<(Cell, Cell, bool), bool>) -> bool {
    let jump = step.kind == StepKind::Jump;
    let key = (cell_of(from), cell_of(step.to), jump);
    if let Some(ok) = cache.get(&key) {
        return *ok;
    }
    let mut state = sim::PlayerState::new(sim::Vec3::new(
        f64::from(from[0]),
        f64::from(from[1]),
        f64::from(from[2]),
    ));
    state.on_ground = true;
    let verdict = sim::verify_move(
        &view.palette,
        &state,
        sim::Vec3::new(f64::from(step.to[0]), f64::from(step.to[1]), f64::from(step.to[2])),
        sim::VerifyOptions { max_ticks: 40, jump, reach_xz: 0.45 },
    );
    // A fall into water never grounds in the simulator, so it counts
    // when it deals no damage and the world simulated cleanly.
    let water_target = view.water(cell_of(step.to));
    let ok = verdict.fall_damage == 0
        && (verdict.outcome == sim::MoveOutcome::Reached
            || (water_target && verdict.outcome != sim::MoveOutcome::WorldError));
    cache.insert(key, ok);
    ok
}

/// Bounded A* to any footing that satisfies `reached`, the GoalNear /
/// GoalLookAtBlock shape: arrive beside the work, not on a point.
/// Drops and jumps on the chosen path are checked with the simulator
/// afterwards; a failing edge is banned and the search runs again, at
/// most three times. Checking every candidate edge instead froze the
/// game tick for seconds and the walk crawled.
pub(super) fn plan_to(
    view: &View<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    scaffold: bool,
    allow_placed_break: bool,
    own: &[Cell],
    extra_banned: &[(Cell, Cell)],
) -> Plan {
    // The snapped stand must be the stand the player is actually on.
    // A leaf or log top is not a solid support for column_stand, so the
    // scan used to fall through to water far below and plan routes
    // whose first steps started underwater.
    let start = column_stand(view, feet[0].floor() as i32, feet[2].floor() as i32, feet[1].floor() as i32 + 1)
        .map(|(p, _)| p)
        .filter(|p| (p[1] - feet[1]).abs() <= (MAX_DROP + 1) as f32)
        .unwrap_or(feet);
    if reached(start) {
        return Plan { steps: Vec::new(), reached: true };
    }
    let mut banned: std::collections::HashSet<(Cell, Cell)> =
        extra_banned.iter().copied().collect();
    let mut verdicts: HashMap<(Cell, Cell, bool), bool> = HashMap::new();
    let mut plan = search_once(view, start, goal, &reached, scaffold, allow_placed_break, own, &banned);
    for _ in 0..2 {
        let mut from = start;
        let mut bad: Option<(Cell, Cell)> = None;
        for step in &plan.steps {
            if matches!(step.kind, StepKind::Fall | StepKind::Jump)
                && !verified(view, from, step, &mut verdicts)
            {
                bad = Some((cell_of(from), cell_of(step.to)));
                break;
            }
            from = step.to;
        }
        let Some(edge) = bad else { break };
        banned.insert(edge);
        plan = search_once(view, start, goal, &reached, scaffold, allow_placed_break, own, &banned);
    }
    plan
}

fn search_once(
    view: &View<'_>,
    start: [f32; 3],
    goal: [f32; 3],
    reached: &impl Fn([f32; 3]) -> bool,
    scaffold: bool,
    allow_placed_break: bool,
    own: &[Cell],
    banned: &std::collections::HashSet<(Cell, Cell)>,
) -> Plan {
    let ctx = Ctx { view, scaffold, allow_placed_break, own: own.to_vec() };
    let mut nodes: Vec<Node> = vec![Node { point: start, parent: 0, step: None, g: 0 }];
    let mut best: HashMap<Cell, u32> = HashMap::new();
    best.insert(cell_of(start), 0);
    let mut open: BinaryHeap<Reverse<(u32, usize)>> = BinaryHeap::new();
    open.push(Reverse((heuristic(start, goal), 0)));
    let started = Instant::now();
    let mut expanded = 0usize;
    let mut goal_index: Option<usize> = None;
    let mut best_index = 0usize;
    let mut best_h = heuristic(start, goal);
    let origin = cell_of(start);
    while let Some(Reverse((_, index))) = open.pop() {
        if expanded >= MAX_NODES || started.elapsed() >= PLAN_BUDGET {
            break;
        }
        expanded += 1;
        let point = nodes[index].point;
        let g = nodes[index].g;
        if g > *best.get(&cell_of(point)).unwrap_or(&u32::MAX) {
            continue;
        }
        if reached(point) {
            goal_index = Some(index);
            break;
        }
        let h = heuristic(point, goal);
        if h < best_h {
            best_h = h;
            best_index = index;
        }
        let mut nexts = Vec::new();
        neighbors(&ctx, point, &mut nexts);
        for (step, cost) in nexts {
            let key = cell_of(step.to);
            if banned.contains(&(cell_of(point), key)) {
                continue;
            }
            if (key[0] - origin[0]).abs() > 72 || (key[2] - origin[2]).abs() > 72 {
                continue;
            }
            let ng = g.saturating_add(cost);
            if best.get(&key).is_some_and(|old| *old <= ng) {
                continue;
            }
            best.insert(key, ng);
            let next_index = nodes.len();
            nodes.push(Node { point: step.to, parent: index, step: Some(step), g: ng });
            open.push(Reverse((ng + heuristic(nodes[next_index].point, goal), next_index)));
        }
    }
    let end = goal_index.unwrap_or(best_index);
    let mut steps = Vec::new();
    let mut cursor = end;
    while cursor != 0 {
        if let Some(step) = nodes[cursor].step.clone() {
            steps.push(step);
        }
        cursor = nodes[cursor].parent;
        if steps.len() > MAX_NODES {
            break;
        }
    }
    steps.reverse();
    Plan { steps, reached: goal_index.is_some() }
}

