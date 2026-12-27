//! General navigation and action search over the live loaded world.
//!
//! Walking, climbing, swimming, digging natural blocks, and placing a
//! scaffold all go through this search. Skills on top of it (`go_to`,
//! `collect`, `flee_to_safety`, `go_home`, `explore`) report a
//! server-confirmed result or a named failure.

mod deep;
mod explore;
mod moves;
mod search;
mod skills;
mod terrain_cache;
mod world;

pub(in crate::play) use skills::{boxed_in, doorstep_reached, flight_needed, home_reached, Runner, SkillDrive, SkillOutcome};
pub(in crate::play) use world::swim_toward;

use super::navigation::passage_with_drop;

/// Largest planned fall for this search. The house platform sits above
/// the trees, and an 8-block scan found no landing under those trunks.
pub(in crate::play) const PATHFIND_DROP: f32 = 16.;

pub(in crate::play) type Cell = [i32; 3];

/// One planned step the skill runner can execute.
#[derive(Clone, Debug)]
pub(in crate::play) struct Step {
    pub kind: StepKind,
    pub to: [f32; 3],
    pub dig: Vec<Cell>,
    pub place_against: Option<(Cell, u8)>,
    pub place_at: Option<Cell>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::play) enum StepKind {
    Walk,
    Jump,
    Swim,
    Fall,
    Dig,
    Pillar,
    Bridge,
    BreakPlaced,
    Climb,
}

/// Result of a bounded search.
#[derive(Clone, Debug)]
pub(in crate::play) struct Plan {
    pub steps: Vec<Step>,
    pub reached: bool,
    pub expanded: usize,
    pub digs: usize,
    pub places: usize,
    pub placed_breaks: Vec<Cell>,
}

pub(in crate::play) fn standing_or_swim(
    world: &world::LiveWorld<'_>,
    x: f32,
    z: f32,
    from_y: f32,
) -> Option<([f32; 3], bool)> {
    let stand = world.stand(x, z, from_y, PATHFIND_DROP);
    let swim = world.swim_at(x, z, from_y);
    match (stand, swim) {
        (Some(s), Some(w)) => {
            if w[1] >= s[1] {
                Some((w, true))
            } else {
                Some((s, false))
            }
        }
        (Some(s), None) => Some((s, false)),
        (None, Some(w)) => Some((w, true)),
        (None, None) => None,
    }
}

pub(in crate::play) fn walk_ok(
    world: &world::LiveWorld<'_>,
    from: [f32; 3],
    to: [f32; 3],
) -> Option<bool> {
    // The landing must match `to`, so nothing below it can change the answer.
    let max_drop = (from[1] - to[1]).max(0.) + 0.2;
    passage_with_drop(world.terrain(), from, to, max_drop)
}

pub(in crate::play) fn navigation_standing_from(
    world: &world::LiveWorld<'_>,
    x: f32,
    z: f32,
    from_y: f32,
    max_drop: f32,
) -> Option<[f32; 3]> {
    world.stand(x, z, from_y, max_drop)
}

pub(in crate::play) use search::{plan_on_foot, plan_to, plan_to_budget, plan_to_drop_budget};
pub(in crate::play) use explore::{ExploreState, pick_goal as explore_pick_goal};
pub(in crate::play) use world::{LiveWorld, natural_breakable, scaffold_item, tool_suffix_for};
