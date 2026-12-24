//! Explore goal choice and arrival checks, verified with the movement simulator.
//!
//! The old goal picker scored eight fixed offsets by height, so it aimed
//! at roofs and cliff tops, changed its mind as the feet moved, and never
//! reported success. This picker keeps one goal until it is reached or
//! ruled out, prefers flat dry ground outside the guarded house area, and
//! asks `sim::verify_move` to walk any goal that needs a drop, jump or
//! climb before the runner commits to it. A verified fall that would deal
//! damage rejects the goal; a fall into water verifies with zero damage.

use super::world::LiveWorld;
use super::{standing_or_swim, Cell};
use crate::play::gear;

/// Kept explore target and the goals already ruled out this run.
#[derive(Default)]
pub struct ExploreState {
    pub goal: Option<[f32; 3]>,
    pub origin: Option<[f32; 3]>,
    pub tried: Vec<Cell>,
    /// Ticks since the last arrival trunk scan; scans are throttled.
    pub scan_age: u32,
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

/// House logs sit in this box; keep in step with the collect guard.
fn in_guarded_house(cell: Cell) -> bool {
    (-113..=-90).contains(&cell[0]) && (-13..=7).contains(&cell[2])
}

fn clear(world: &LiveWorld<'_>, cell: Cell) -> bool {
    match world.identifier(cell) {
        None => false,
        Some(id) => {
            id == "minecraft:air"
                || id.ends_with("grass")
                || id.ends_with("fern")
                || id.ends_with("flower")
                || id == "minecraft:snow_layer"
                || id == "minecraft:leaf_litter"
                || id == "minecraft:deadbush"
        }
    }
}

fn solid_support(world: &LiveWorld<'_>, cell: Cell) -> bool {
    let below = [cell[0], cell[1] - 1, cell[2]];
    match world.identifier(below) {
        None => false,
        Some(id) => {
            id != "minecraft:air"
                && id != "minecraft:water"
                && id != "minecraft:flowing_water"
                && id != "minecraft:lava"
                && id != "minecraft:flowing_lava"
        }
    }
}

/// Flat dry stand: solid support, clear body cells, and at least three
/// neighbours standing within one block of the same height.
fn flat_stand(world: &LiveWorld<'_>, stand: [f32; 3]) -> bool {
    let cell = [
        stand[0].floor() as i32,
        stand[1].floor() as i32,
        stand[2].floor() as i32,
    ];
    if in_guarded_house(cell) || !solid_support(world, cell) {
        return false;
    }
    if !clear(world, cell) || !clear(world, [cell[0], cell[1] + 1, cell[2]]) {
        return false;
    }
    if world.constructed([cell[0], cell[1] - 1, cell[2]]) {
        return false;
    }
    let mut flat = 0;
    for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let n = [cell[0] + dx, cell[1], cell[2] + dz];
        if solid_support(world, n) && clear(world, n) {
            flat += 1;
        }
    }
    flat >= 3
}

fn trunk_base(world: &LiveWorld<'_>, log: Cell) -> bool {
    let below = [log[0], log[1] - 1, log[2]];
    if world.identifier(below).is_some_and(gear::log) {
        return false;
    }
    solid_support(world, log)
}

/// First grounded wild trunk within `radius` of `center`, if any.
fn grounded_trunk_near(world: &LiveWorld<'_>, center: [f32; 3], radius: i32) -> Option<Cell> {
    let base = center.map(|v| v.floor() as i32);
    for dx in -radius..=radius {
        for dz in -radius..=radius {
            for dy in -5..=7 {
                let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                if in_guarded_house(cell) {
                    continue;
                }
                if world.identifier(cell).is_some_and(gear::log) && trunk_base(world, cell) {
                    return Some(cell);
                }
            }
        }
    }
    None
}

/// Runs the movement simulator toward an elevated or dropped goal.
///
/// Level goals skip the check; the plan search already caps its own falls
/// at three blocks and prefers walking, digging and pillaring.
fn verified(world: &LiveWorld<'_>, feet: [f32; 3], goal: [f32; 3]) -> bool {
    if (goal[1] - feet[1]).abs() <= 1.0 {
        return true;
    }
    let start = sim::PlayerState::new(sim::Vec3::new(
        feet[0].into(),
        feet[1].into(),
        feet[2].into(),
    ));
    let verdict = sim::verify_move(
        world.collision(),
        &start,
        sim::Vec3::new(goal[0].into(), goal[1].into(), goal[2].into()),
        sim::VerifyOptions {
            max_ticks: 160,
            jump: goal[1] > feet[1] + 0.5,
            reach_xz: 1.2,
        },
    );
    verdict.outcome != sim::MoveOutcome::WorldError && verdict.fall_damage == 0
}

/// Picks one verified flat goal away from the house, nearest first.
///
/// Candidates that need a fall dealing damage, or that the simulator
/// cannot read, are ruled out. Goals in `tried` are skipped.
pub fn pick_goal(state: &ExploreState, world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<[f32; 3]> {
    pick_goal_with_drop(state, world, feet, 6.2)
}

pub fn pick_goal_with_drop(
    state: &ExploreState,
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    max_dry_drop: f32,
) -> Option<[f32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    let dirs: [(i32, i32); 8] = [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (1, -1),
        (-1, 1),
        (-1, -1),
    ];
    // Score every flat candidate first, then verify only the chosen one:
    // running the simulator on each candidate froze collect2's search.
    let mut ruled_out: Vec<Cell> = Vec::new();
    loop {
        let mut best: Option<([f32; 3], f32)> = None;
        for dist in [18, 26, 34] {
            for (dx, dz) in dirs {
                let x = base[0] + dx * dist;
                let z = base[2] + dz * dist;
                let Some((stand, swim)) =
                    standing_or_swim(world, x as f32 + 0.5, z as f32 + 0.5, feet[1] + 3.)
                else {
                    continue;
                };
                if swim || stand[1] > feet[1] + 2.5 || stand[1] < feet[1] - 8. {
                    continue;
                }
                let cell = stand.map(|v| v.floor() as i32);
                if state.tried.contains(&cell) || ruled_out.contains(&cell) {
                    continue;
                }
                if !flat_stand(world, stand) {
                    continue;
                }
                // No trunk scan per candidate: it made goal picking take
                // seconds. The arrival check scans once, throttled.
                let score = horizontal(feet, stand);
                if best.is_none_or(|(_, s)| score < s) {
                    best = Some((stand, score));
                }
            }
            if best.is_some() {
                break;
            }
        }
        let Some((stand, _)) = best else {
            // No flat goal in the height band. From a roof or cliff the
            // ground can sit far below, and no single verified fall may
            // cover it. Walk a chain of short verified drops instead, then
            // a pit climb, and finally a survivable ledge drop off a roof
            // arch whose only exits drop 4..8 blocks.
            return descent_goal(state, world, feet)
                .or_else(|| ascent_goal(state, world, feet))
                .or_else(|| stranded_ledge_drop_goal(state, world, feet, max_dry_drop));
        };
        if (stand[1] - feet[1]).abs() <= 1.0 || verified(world, feet, stand) {
            return Some(stand);
        }
        ruled_out.push(stand.map(|v| v.floor() as i32));
    }
}

/// End of a chain of short verified drops down from `feet`, if one exists.
///
/// Each hop lands at most three blocks below the last, so every fall is
/// damage-free; a hop into water also passes, because the simulator
/// clears the fall in water. The chain stops on flat ground, in water,
/// or after eight hops. This is the way off a roof whose edges all drop
/// further than one safe fall, without breaking placed blocks.
fn descent_goal(state: &ExploreState, world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<[f32; 3]> {
    let mut current = feet;
    let mut end: Option<[f32; 3]> = None;
    for _ in 0..8 {
        let base = current.map(|v| v.floor() as i32);
        let mut hop: Option<[f32; 3]> = None;
        for radius in 1..=3_i32 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx.abs() != radius && dz.abs() != radius {
                        continue;
                    }
                    let x = base[0] + dx;
                    let z = base[2] + dz;
                    let Some((stand, swim)) =
                        standing_or_swim(world, x as f32 + 0.5, z as f32 + 0.5, current[1] + 1.)
                    else {
                        continue;
                    };
                    if !swim && (stand[1] >= current[1] - 0.5 || stand[1] < current[1] - 3.05) {
                        continue;
                    }
                    // Live 338d01a3 explore from the house floor picked the
                    // guarded pool at [-104.5, 63.4, -3.5]. Ascent already
                    // skips the house and constructed floors; descent did not.
                    let cell = stand.map(|v| v.floor() as i32);
                    if in_guarded_house(cell)
                        || world.constructed([cell[0], cell[1] - 1, cell[2]])
                        || state.tried.contains(&cell)
                    {
                        continue;
                    }
                    if swim || verified(world, current, stand) {
                        hop = Some(stand);
                        if swim {
                            // A verified fall into water ends the descent.
                            current = stand;
                            end = Some(stand);
                            tracing::info!(
                                feet = ?feet,
                                goal = ?stand,
                                "Pathfind explore descent into water picked"
                            );
                            return end;
                        }
                        break;
                    }
                }
                if hop.is_some() {
                    break;
                }
            }
            if hop.is_some() {
                break;
            }
        }
        let stand = hop?;
        let dropped = current[1] - stand[1];
        current = stand;
        end = Some(stand);
        let cell = stand.map(|v| v.floor() as i32);
        if state.tried.contains(&cell) {
            return None;
        }
        if dropped < 0.5 || flat_stand(world, stand) {
            break;
        }
    }
    if let Some(stand) = end {
        tracing::info!(
            feet = ?feet,
            goal = ?stand,
            "Pathfind explore descent chain picked"
        );
    }
    end
}

/// Survivable single drop bounded by `max_dry_drop` for an isolated roof or
/// ledge where no 3-block damage-free descent exists.
fn stranded_ledge_drop_goal(
    state: &ExploreState,
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    max_dry_drop: f32,
) -> Option<[f32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    let max_fall_damage = if max_dry_drop <= 4.5 { 1 } else { 3 };
    let mut best: Option<(f32, [f32; 3])> = None;
    for radius in 1..=4_i32 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if dx.abs() != radius && dz.abs() != radius {
                    continue;
                }
                let x = base[0] + dx;
                let z = base[2] + dz;
                let Some((stand, swim)) =
                    standing_or_swim(world, x as f32 + 0.5, z as f32 + 0.5, feet[1] + 1.)
                else {
                    continue;
                };
                let drop = feet[1] - stand[1];
                if !swim && !(3.05..=max_dry_drop).contains(&drop) {
                    continue;
                }
                if world.hostile_near(stand, 8.0) {
                    continue;
                }
                let cell = stand.map(|v| v.floor() as i32);
                if state.tried.contains(&cell) {
                    continue;
                }
                let start = sim::PlayerState::new(sim::Vec3::new(
                    feet[0].into(),
                    feet[1].into(),
                    feet[2].into(),
                ));
                let verdict = sim::verify_move(
                    world.collision(),
                    &start,
                    sim::Vec3::new(stand[0].into(), stand[1].into(), stand[2].into()),
                    sim::VerifyOptions {
                        max_ticks: 80,
                        jump: false,
                        reach_xz: 1.2,
                    },
                );
                if verdict.outcome == sim::MoveOutcome::WorldError
                    || verdict.fall_damage > max_fall_damage
                {
                    continue;
                }
                let cost = if swim { 0.0 } else { drop };
                if best.is_none_or(|(b, _)| cost < b) {
                    best = Some((cost, stand));
                }
            }
        }
    }
    best.map(|(_, stand)| stand)
}

/// End of a chain of short verified climbs out of a pit, if one exists.
///
/// Live 8777080d hunt from y 50 failed `no_verified_explore_goal` because
/// `standing_or_swim` started only three blocks above the feet and the
/// height band rejected the surface. Each hop rises at most three blocks
/// so the runner can jump, dig, or pillar to the next stand.
fn ascent_goal(state: &ExploreState, world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<[f32; 3]> {
    let mut current = feet;
    let mut end: Option<[f32; 3]> = None;
    for _ in 0..8 {
        let base = current.map(|v| v.floor() as i32);
        let mut hop: Option<[f32; 3]> = None;
        for radius in 1..=4_i32 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx.abs() != radius && dz.abs() != radius {
                        continue;
                    }
                    let x = base[0] + dx;
                    let z = base[2] + dz;
                    let Some((stand, swim)) =
                        standing_or_swim(world, x as f32 + 0.5, z as f32 + 0.5, current[1] + 4.)
                    else {
                        continue;
                    };
                    if swim || stand[1] <= current[1] + 0.5 || stand[1] > current[1] + 3.05 {
                        continue;
                    }
                    let cell = stand.map(|v| v.floor() as i32);
                    if in_guarded_house(cell) || world.constructed([cell[0], cell[1] - 1, cell[2]]) {
                        continue;
                    }
                    if verified(world, current, stand) {
                        hop = Some(stand);
                        break;
                    }
                }
                if hop.is_some() {
                    break;
                }
            }
            if hop.is_some() {
                break;
            }
        }
        let Some(stand) = hop else {
            break;
        };
        current = stand;
        end = Some(stand);
        let cell = stand.map(|v| v.floor() as i32);
        if state.tried.contains(&cell) {
            return None;
        }
        if flat_stand(world, stand) {
            break;
        }
    }
    if let Some(stand) = end {
        tracing::info!(
            feet = ?feet,
            goal = ?stand,
            "Pathfind explore ascent chain picked"
        );
    }
    end
}

/// What is in view at a candidate stopping point, for the result log.
pub fn view_of(world: &LiveWorld<'_>, feet: [f32; 3]) -> Option<String> {
    grounded_trunk_near(world, feet, 14)
        .map(|cell| format!("grounded_trunk@[{}, {}, {}]", cell[0], cell[1], cell[2]))
}

/// Success check: far enough from the start, on flat ground, with a
/// grounded trunk or a caller-supplied animal sighting in view.
pub fn arrival(
    state: &mut ExploreState,
    world: &LiveWorld<'_>,
    feet: [f32; 3],
    animal: Option<String>,
) -> Option<String> {
    let origin = state.origin?;
    if horizontal(feet, origin) < 16. {
        return None;
    }
    if !flat_stand(world, feet) {
        return None;
    }
    if animal.is_some() {
        return animal;
    }
    // The trunk scan reads thousands of cells; run it at most every
    // twentieth tick instead of on every flat tick.
    state.scan_age = state.scan_age.saturating_add(1);
    if state.scan_age < 20 {
        return None;
    }
    state.scan_age = 0;
    view_of(world, feet)
}
