//! Bounded A* over live standing, swimming, dig, and place moves.

use super::moves::{neighbors, Expand};
use super::world::LiveWorld;
use super::{standing_or_swim, Cell, Plan, Step};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::time::{Duration, Instant};

pub(super) const MAX_NODES: usize = 8192;
const HORIZON: i32 = 72;
const SEARCH_BUDGET: Duration = Duration::from_millis(80);

struct Node {
    point: [f32; 3],
    parent: usize,
    step: Option<Step>,
    g: u32,
    swimming: bool,
    scaffold_left: u16,
    placed_support: Option<Cell>,
}

pub(in crate::play) fn plan_to(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    scaffold_count: u32,
    allow_placed_break: bool,
    has_pickaxe: bool,
    blocked: &[Cell],
) -> Plan {
    plan_to_budget(
        world,
        feet,
        goal,
        reached,
        scaffold_count,
        allow_placed_break,
        has_pickaxe,
        blocked,
        SEARCH_BUDGET,
    )
}

#[allow(clippy::too_many_arguments)]
pub(in crate::play) fn plan_to_budget(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    scaffold_count: u32,
    allow_placed_break: bool,
    has_pickaxe: bool,
    blocked: &[Cell],
    budget: Duration,
) -> Plan {
    plan_to_drop_budget(
        world,
        feet,
        goal,
        reached,
        scaffold_count,
        allow_placed_break,
        has_pickaxe,
        blocked,
        3.05,
        budget,
    )
}

/// A route that only walks, jumps, climbs, drops and swims. Digging and placing
/// keep the player within reach of the mob it is running from.
pub(in crate::play) fn plan_on_foot(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    blocked: &[Cell],
    budget: Duration,
) -> Plan {
    plan_with(world, feet, goal, reached, 0, false, false, false, blocked, 3.05, budget)
}

#[allow(clippy::too_many_arguments)]
pub(in crate::play) fn plan_to_drop_budget(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    scaffold_count: u32,
    allow_placed_break: bool,
    has_pickaxe: bool,
    blocked: &[Cell],
    max_dry_drop: f32,
    budget: Duration,
) -> Plan {
    plan_with(
        world,
        feet,
        goal,
        reached,
        scaffold_count,
        true,
        allow_placed_break,
        has_pickaxe,
        blocked,
        max_dry_drop,
        budget,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_with(
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    goal: [f32; 3],
    reached: impl Fn([f32; 3]) -> bool,
    scaffold_count: u32,
    allow_dig: bool,
    allow_placed_break: bool,
    has_pickaxe: bool,
    blocked: &[Cell],
    max_dry_drop: f32,
    budget: Duration,
) -> Plan {
    let feet_cell = [
        feet[0].floor() as i32,
        feet[1].floor() as i32,
        feet[2].floor() as i32,
    ];
    let in_water = world.in_water_at(feet);
    let on_ladder = matches!(
        world.identifier(feet_cell),
        Some("minecraft:ladder" | "minecraft:vine")
    ) || matches!(
        world.identifier([feet_cell[0], feet_cell[1] - 1, feet_cell[2]]),
        Some("minecraft:ladder" | "minecraft:vine")
    );
    let start = if in_water {
        world.swim_at(feet[0], feet[2], feet[1]).unwrap_or(feet)
    } else if on_ladder {
        // A ladder is not a standing surface. Snapping to the floor below
        // would plan from a cell the player has not reached yet.
        feet
    } else if let Some(edge) = edge_support(world, feet) {
        edge
    } else {
        standing_or_swim(world, feet[0], feet[2], feet[1] + 0.35)
            .map(|(p, _)| p)
            .unwrap_or(feet)
    };
    if reached(start) {
        return Plan {
            steps: Vec::new(),
            reached: true,
            expanded: 0,
            digs: 0,
            places: 0,
            placed_breaks: Vec::new(),
        };
    }
    let start_swim = in_water;
    let mut nodes = vec![Node {
        point: start,
        parent: 0,
        step: None,
        g: 0,
        swimming: start_swim,
        scaffold_left: scaffold_count.min(u16::MAX as u32) as u16,
        placed_support: None,
    }];
    let mut best: HashMap<Cell, u32> = HashMap::new();
    best.insert(cell_of(start), 0);
    let mut open = BinaryHeap::new();
    open.push(Reverse((heuristic(start, goal).saturating_mul(2), 0usize)));
    let started = Instant::now();
    let mut expanded = 0usize;
    let origin = cell_of(start);
    let mut goal_index = None;
    let mut best_index = 0usize;
    let mut best_h = heuristic(start, goal);
    // Live c1b5783d hunt stood on the house ladder at [-109.7, 67.5, -9.5]
    // while the outdoor goal sat west of the stone wall. The search
    // expanded 89 house nodes, every one farther from that goal than the
    // ladder, so best_index stayed at the start and hunt failed no_route.
    let mut partial_index = 0usize;
    let mut partial_h = u32::MAX;
    let mut break_moves = 0usize;

    while let Some(Reverse((_, index))) = open.pop() {
        if expanded >= MAX_NODES || started.elapsed() >= budget {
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
        // A route that cannot reach the goal should not stop in a cave because
        // that is a little closer.
        let end_h = h.saturating_add(world.cave_penalty(point) * 3);
        if end_h < best_h {
            best_h = end_h;
            best_index = index;
        }
        if index != 0 && h < partial_h {
            partial_h = h;
            partial_index = index;
        }
        let scaffold_left = nodes[index].scaffold_left;
        let ctx = Expand {
            world,
            from: point,
            swimming: nodes[index].swimming,
            scaffold_left,
            placed_support: nodes[index].placed_support,
            allow_dig,
            allow_placed_break,
            has_pickaxe,
            max_dry_drop,
        };
        let mut nexts = Vec::new();
        neighbors(&ctx, &mut nexts);
        break_moves += nexts
            .iter()
            .filter(|(step, _)| step.kind == super::StepKind::BreakPlaced)
            .count();
        for (step, cost) in nexts {
            let key = cell_of(step.to);
            // Live 7dd54c78 explore stalled at [-98.87, 63.0, -6.40].
            // Live 57129dc7 explore stalled 72 s at [-107.75, 71.0, -0.63]
            // because !reached(step.to) exempted a stalled final drop cell
            // from blocked_steps and kept returning the same blocked 1-step
            // plan forever. Skip every blocked dest cell unconditionally.
            if blocked.contains(&key) {
                continue;
            }
            if (key[0] - origin[0]).abs() > HORIZON || (key[2] - origin[2]).abs() > HORIZON {
                continue;
            }
            let ng = g.saturating_add(cost);
            if best.get(&key).is_some_and(|old| *old <= ng) {
                continue;
            }
            best.insert(key, ng);
            let swimming = step.kind == super::StepKind::Swim;
            let placed = matches!(step.kind, super::StepKind::Bridge | super::StepKind::Pillar);
            let next_scaffold = if placed {
                scaffold_left.saturating_sub(1)
            } else {
                scaffold_left
            };
            let placed_support = if placed { step.place_at } else { None };
            let next_index = nodes.len();
            nodes.push(Node {
                point: step.to,
                parent: index,
                step: Some(step),
                g: ng,
                swimming,
                scaffold_left: next_scaffold,
                placed_support,
            });
            open.push(Reverse((
                ng.saturating_add(heuristic(nodes[next_index].point, goal).saturating_mul(2)),
                next_index,
            )));
        }
    }

    let end = goal_index.unwrap_or(if best_index != 0 {
        best_index
    } else if on_ladder {
        partial_index
    } else {
        0
    });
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
    let digs = steps.iter().map(|s| s.dig.len()).sum();
    let places = steps
        .iter()
        .filter(|s| s.place_at.is_some())
        .count();
    let placed_breaks = steps
        .iter()
        .filter(|s| s.kind == super::StepKind::BreakPlaced)
        .flat_map(|s| s.dig.iter().copied())
        .collect::<Vec<_>>();
    let plan = Plan {
        reached: goal_index.is_some(),
        steps,
        expanded,
        digs,
        places,
        placed_breaks,
    };
    if allow_placed_break {
        tracing::info!(
            expanded,
            break_moves,
            reached = goal_index.is_some(),
            "Pathfind placed-break neighbors"
        );
    }
    plan
}

/// The stand that holds a player whose centre is already past the edge of it.
/// Without this the search began at the floor below, and its first step led
/// straight off the edge.
fn edge_support(world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<[f32; 3]> {
    const HALF_WIDTH: f32 = 0.3;
    let level = |x: f32, z: f32| {
        world
            .stand(x, z, feet[1] + 0.35, 1.)
            .filter(|stand| (stand[1] - feet[1]).abs() <= 0.6)
    };
    let own = [feet[0].floor() + 0.5, feet[2].floor() + 0.5];
    if level(feet[0], feet[2]).is_some() || level(own[0], own[1]).is_some() {
        return None;
    }
    [(1., 0.), (-1., 0.), (0., 1.), (0., -1.), (1., 1.), (1., -1.), (-1., 1.), (-1., -1.)]
        .into_iter()
        .map(|(dx, dz): (f32, f32)| {
            [
                (feet[0] + dx * HALF_WIDTH).floor() + 0.5,
                (feet[2] + dz * HALF_WIDTH).floor() + 0.5,
            ]
        })
        .filter(|cell| *cell != own)
        .find_map(|cell| level(cell[0], cell[1]))
}

fn cell_of(p: [f32; 3]) -> Cell {
    [
        p[0].floor() as i32,
        p[1].floor() as i32,
        p[2].floor() as i32,
    ]
}

fn heuristic(from: [f32; 3], goal: [f32; 3]) -> u32 {
    let dx = (from[0] - goal[0]).abs();
    let dy = (from[1] - goal[1]).abs();
    let dz = (from[2] - goal[2]).abs();
    (dx + dz + dy * 1.5) as u32
}
