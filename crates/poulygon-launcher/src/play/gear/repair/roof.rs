//! Closes an open refuge roof from inside the room.
//!
//! `shell_holes` lists only the cells that touch the cavity by a face. When
//! the walls end one layer below the roof, no roof cell has a neighbor to
//! place against. The top of a wall can't be seen from the floor either, so
//! the player climbs a temporary pillar under the opening, puts one support
//! block on the wall, digs back down and fills the roof outward from there.

use super::super::crafting::table::{can_interact_block, cell_center, horizontal_dist};
use super::super::strategy::Objective;
use super::super::{Gear, close, equip, select_tool, terrain};
use super::fill::{
    fill_counts, pillar_material, pillar_material_count, roof_material, roof_material_count,
};
use super::{Repair, player_intersects_cell};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;

const AIR: &str = "minecraft:air";
const ENTER_LIMIT: Duration = Duration::from_secs(25);
const WALK_LIMIT: Duration = Duration::from_secs(12);
const CLIMB_LIMIT: Duration = Duration::from_secs(12);
const PLACE_LIMIT: Duration = Duration::from_secs(8);
const BREAK_LIMIT: Duration = Duration::from_secs(15);
const MAX_PILLARS: u8 = 3;
const MAX_FAILURES: usize = 8;
const MAX_PILLAR_HEIGHT: i32 = 3;
/// Blocks on top of the holes: two for the pillar and one for the support.
const EXTRA_FILL: usize = 3;
/// Planned stances keep a margin, because the player rarely stops dead center.
const PLAN_REACH: f32 = 3.2;
const WORKING: &str = "Closing our home roof from inside";
const WALKING: &str = "Walking inside our home to close the roof";
/// Status under which the drive eases the player onto the pillar's center.
pub(in crate::play::gear) const CENTERING: &str = "Centering on our roof pillar";

/// Offset from a hole to its support, and the face of that support.
const SUPPORTS: [([i32; 3], u8); 6] = [
    ([1, 0, 0], 4),
    ([-1, 0, 0], 5),
    ([0, 0, 1], 2),
    ([0, 0, -1], 3),
    ([0, 1, 0], 0),
    ([0, -1, 0], 1),
];

#[derive(Default)]
pub(super) enum RoofWork {
    #[default]
    Idle,
    Active(Box<Work>),
    /// Handed back to the general fill loop for the rest of this job.
    Off,
}

#[derive(Clone, Copy, PartialEq)]
struct Fill {
    cell: [i32; 3],
    support: [i32; 3],
    face: u8,
    stance: [i32; 3],
}

struct Pillar {
    base: [i32; 3],
    /// Feet height on top of the finished pillar.
    top: i32,
    seed: Fill,
    descending: bool,
}

pub(super) struct Work {
    stage: (&'static str, [i32; 3]),
    since: Duration,
    ticked: Duration,
    pillar: Option<Pillar>,
    pillars: u8,
    fill: Option<Fill>,
    failed: Vec<([i32; 3], [i32; 3])>,
    gather: Option<usize>,
    gathered: bool,
}

impl Gear {
    /// Whether the indoor roof repair owns this tick. It clears its own
    /// leftovers, so the night wall cleanup stays out of the way.
    pub(in crate::play::gear) fn roof_work_active(&self) -> bool {
        self.objective_reason == WORKING
            && self
                .repair
                .as_ref()
                .is_some_and(|job| matches!(job.roof, RoofWork::Active(_)))
    }
}

impl Work {
    /// Time spent on this stage. A new stage or cell restarts the clock.
    fn spent(&mut self, stage: &'static str, cell: [i32; 3], now: Duration) -> Duration {
        if self.stage != (stage, cell) {
            self.stage = (stage, cell);
            self.since = now;
        }
        now.saturating_sub(self.since)
    }
}

enum Step {
    Busy,
    Off(&'static str),
}

fn up(c: [i32; 3], by: i32) -> [i32; 3] {
    [c[0], c[1] + by, c[2]]
}

fn add(c: [i32; 3], d: [i32; 3]) -> [i32; 3] {
    [c[0] + d[0], c[1] + d[1], c[2] + d[2]]
}

fn beside(c: [i32; 3]) -> [[i32; 3]; 4] {
    [0, 1, 2, 3].map(|i| add(c, SUPPORTS[i].0))
}

fn floor_cell(p: [f32; 3]) -> [i32; 3] {
    [p[0], p[1] + 0.05, p[2]].map(|v| v.floor() as i32)
}

fn grounded(feet: [f32; 3], y: i32) -> bool {
    (feet[1] - y as f32).abs() < 0.1
}

struct View<'a> {
    stream: &'a WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    world: sim::PaletteWorld<'a>,
}

impl<'a> View<'a> {
    fn new(stream: &'a WorldStream, collisions: &'a PhysicsCollisionRegistries) -> Self {
        Self {
            stream,
            collisions,
            world: sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            ),
        }
    }

    fn id(&self, c: [i32; 3]) -> Option<&'a str> {
        terrain::identifier(self.stream, self.collisions, c)
    }

    fn air(&self, c: [i32; 3]) -> bool {
        self.id(c) == Some(AIR)
    }

    fn solid(&self, c: [i32; 3]) -> bool {
        self.id(c).is_some_and(terrain::shelter_shell_solid)
    }

    fn supports(&self, c: [i32; 3]) -> impl Iterator<Item = ([i32; 3], u8)> + '_ {
        SUPPORTS
            .into_iter()
            .map(move |(d, face)| (add(c, d), face))
            .filter(|(s, _)| self.solid(*s))
    }

    fn sees(&self, feet: [f32; 3], support: [i32; 3], face: u8, reach: f32) -> bool {
        let aim = terrain::face_center(support, face);
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let delta = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into()) - eye;
        let dist = delta.length_squared().sqrt();
        dist > 0.01
            && dist <= f64::from(reach)
            && self
                .world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten()
                .is_some_and(|hit| hit.block_pos == support && hit.face == face)
    }

    fn can_place(&self, feet: [f32; 3], fill: Fill) -> bool {
        !player_intersects_cell(feet, fill.cell)
            && self.sees(feet, fill.support, fill.face, super::super::INTERACTION_DISTANCE)
    }

    fn reaches(&self, feet: [f32; 3], c: [i32; 3]) -> bool {
        can_interact_block(self.stream, self.collisions, feet, c)
    }
}

/// Whether a player at `stance` would see `face` of a block that isn't there
/// yet. Only the direction and distance are checked.
fn would_see(stance: [i32; 3], support: [i32; 3], face: u8) -> bool {
    let aim = terrain::face_center(support, face);
    let at = cell_center(stance);
    let d = [at[0] - aim[0], at[1] + 1.62 - aim[1], at[2] - aim[2]];
    let front = match face {
        2 => -d[2],
        3 => d[2],
        4 => -d[0],
        5 => d[0],
        _ => -d[1],
    };
    front > 0.3 && (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() <= PLAN_REACH
}

impl Gear {
    /// Whether `c` is a roof cell over the cavity of our own self-built room.
    fn own_roof_cell(&self, dimension: i32, mouth: [i32; 3], c: [i32; 3]) -> bool {
        !self.home_adopted
            && c[1] - mouth[1] >= 2
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == dimension
                    && site.mouth == mouth
                    && site.cavity.contains(&up(c, -1))
                    && !site.cavity.contains(&c)
            })
    }

    /// Extra fill to gather when some roof cell has nothing to rest on.
    pub(super) fn roof_extra_fill(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        job: &Repair,
    ) -> usize {
        let dim = stream.current_dimension();
        let bare = |c: [i32; 3]| {
            !SUPPORTS.into_iter().any(|(d, _)| {
                terrain::identifier(stream, collisions, add(c, d))
                    .is_some_and(terrain::shelter_shell_solid)
            })
        };
        let needed = !matches!(job.roof, RoofWork::Off)
            && job
                .cells
                .iter()
                .any(|&c| c[1] - job.anchor[1] >= 2 && bare(c) && self.own_roof_cell(dim, job.anchor, c));
        if needed { EXTRA_FILL } else { 0 }
    }

    fn roof_event(&mut self, reason: &str, detail: Value, feet: [f32; 3], now: Duration) {
        self.home_bed_diagnostic(
            "shell_roof_repair",
            Value::Null,
            detail,
            reason,
            Some(feet),
            now,
        );
    }

    pub(super) fn roof_closed(&mut self, job: &Repair, feet: [f32; 3], now: Duration) {
        if let RoofWork::Active(work) = &job.roof {
            let detail = json!({"mouth": job.anchor, "pillars": work.pillars});
            self.roof_event("roof_closed", detail, feet, now);
        }
    }

    fn roof_hold(&mut self) {
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
    }

    fn roof_place(&mut self, player: &mut PlayerState, runtime: u64, slot: u8, fill: Fill) {
        self.roof_hold();
        if equip(player, slot, runtime) {
            // An old record here would let the night wall cleanup dig it out.
            self.own_plugs.retain(|(_, c)| *c != fill.cell);
            self.use_block = Some((fill.support, true));
            self.use_face = Some(fill.face);
        }
        self.note(WORKING);
    }

    fn roof_break(&mut self, view: &View<'_>, player: &mut PlayerState, c: [i32; 3]) {
        self.roof_hold();
        close(player);
        if let Some(tool) = view
            .id(c)
            .and_then(crate::play::observer::pathfind::tool_suffix_for)
        {
            select_tool(player, tool);
        }
        self.mine = Some(c);
        self.mine_exact = true;
    }

    fn roof_walk(
        &mut self,
        view: &View<'_>,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        inside: bool,
        goal: impl Fn([i32; 3]) -> bool,
    ) -> bool {
        let walking = self.walk_for_table(view.stream, view.collisions, player, feet, now, inside, goal);
        if walking {
            self.note(WALKING);
        }
        walking
    }

    /// Runs the indoor roof repair for one tick once only roof holes remain.
    /// Returns false when the general fill loop should handle the job.
    pub(super) fn roof_repair_step(
        &mut self,
        job: &mut Repair,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let dim = stream.current_dimension();
        let mut work = match std::mem::take(&mut job.roof) {
            RoofWork::Off => {
                job.roof = RoofWork::Off;
                return false;
            }
            RoofWork::Active(work) => work,
            RoofWork::Idle => {
                if !job
                    .cells
                    .iter()
                    .all(|&c| self.own_roof_cell(dim, job.anchor, c))
                {
                    return false;
                }
                let inside = self
                    .shelter
                    .as_ref()
                    .is_some_and(|site| site.contains(feet));
                // A lone supported hole keeps the old path from outside.
                if !inside
                    && self.roof_extra_fill(stream, collisions, job) == 0
                    && self.roof_leftover(&View::new(stream, collisions), &[]).is_none()
                {
                    job.roof = RoofWork::Off;
                    return false;
                }
                // Time spent on the walls shouldn't cut the roof short.
                job.started = now;
                job.target = None;
                job.target_deadline = None;
                job.plan = None;
                let detail = json!({"mouth": job.anchor, "cells": job.cells.len()});
                self.roof_event("roof_started", detail, feet, now);
                Box::new(Work {
                    stage: ("start", job.anchor),
                    since: now,
                    ticked: now,
                    pillar: None,
                    pillars: 0,
                    fill: None,
                    failed: Vec::new(),
                    gather: None,
                    gathered: false,
                })
            }
        };
        if now.saturating_sub(work.ticked) > Duration::from_secs(2) {
            work.since = now;
        }
        work.ticked = now;
        let view = View::new(stream, collisions);
        let (_, reserve) = self.shell_fill_demand(stream, collisions, Some(job.cells.len()));
        match self.roof_tick(&mut work, &job.cells, &view, player, reserve, feet, now) {
            Step::Busy => {
                self.pursue(Objective::SecureShelter, WORKING);
                job.roof = RoofWork::Active(work);
                true
            }
            Step::Off(reason) => {
                self.roof_hold();
                self.fill_gather_until = None;
                self.last_fill_dig = None;
                let detail = json!({"mouth": job.anchor, "remaining": job.cells.len()});
                self.roof_event(reason, detail, feet, now);
                job.roof = RoofWork::Off;
                false
            }
        }
    }

    /// Highest block of ours left standing in the room, such as a pillar from
    /// an interrupted job.
    fn roof_leftover(&self, view: &View<'_>, failed: &[([i32; 3], [i32; 3])]) -> Option<[i32; 3]> {
        let site = self.shelter.as_ref()?;
        let dim = view.stream.current_dimension();
        self.own_plugs
            .iter()
            .filter(|(d, c)| {
                *d == dim
                    && (0..MAX_PILLAR_HEIGHT).contains(&(c[1] - site.mouth[1]))
                    && !failed.contains(&(*c, *c))
                    && site.cavity.contains(c)
                    && self.own_home_wall(view.stream, view.collisions, *c)
            })
            .map(|(_, c)| *c)
            .max_by_key(|c| (c[1], c[0], c[2]))
    }

    /// Indoor floor cells reachable on foot from `start`, nearest first.
    fn roof_floor(&self, view: &View<'_>, start: [i32; 3]) -> Vec<[i32; 3]> {
        let Some(site) = self.shelter.as_ref() else {
            return Vec::new();
        };
        let vestibule = site.cell(1, 0, 0);
        let mut seen = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        let mut out = Vec::new();
        while let Some(cur) = queue.pop_front() {
            if site.walkable(view.stream, view.collisions, cur) {
                out.push(cur);
            }
            for next in beside(cur) {
                if (next == vestibule || site.cavity.contains(&next))
                    && !seen.contains(&next)
                    && site.walkable(view.stream, view.collisions, next)
                {
                    seen.insert(next);
                    queue.push_back(next);
                }
            }
        }
        out
    }

    fn roof_fill_plan(
        view: &View<'_>,
        cells: &[[i32; 3]],
        floor: &[[i32; 3]],
        failed: &[([i32; 3], [i32; 3])],
        feet: [f32; 3],
    ) -> Option<Fill> {
        let here = floor_cell(feet);
        for &cell in cells {
            for (support, face) in view.supports(cell) {
                let fill = Fill { cell, support, face, stance: here };
                if !failed.contains(&(cell, here)) && view.can_place(feet, fill) {
                    return Some(fill);
                }
            }
        }
        for &stance in floor {
            let at = cell_center(stance);
            for &cell in cells {
                if (cell[0] - stance[0]).abs() > 3
                    || (cell[2] - stance[2]).abs() > 3
                    || failed.contains(&(cell, stance))
                    || player_intersects_cell(at, cell)
                {
                    continue;
                }
                for (support, face) in view.supports(cell) {
                    if view.sees(at, support, face, PLAN_REACH) {
                        return Some(Fill { cell, support, face, stance });
                    }
                }
            }
        }
        None
    }

    fn roof_pillar_plan(
        &self,
        view: &View<'_>,
        cells: &[[i32; 3]],
        floor: &[[i32; 3]],
        failed: &[([i32; 3], [i32; 3])],
    ) -> Option<Pillar> {
        let site = self.shelter.as_ref()?;
        let cavity: HashSet<[i32; 3]> = site.cavity.iter().copied().collect();
        let mut best: Option<((bool, i32, usize), Pillar)> = None;
        for (order, &base) in floor.iter().enumerate() {
            let Some(&roof) = cells.iter().find(|c| c[0] == base[0] && c[2] == base[2]) else {
                continue;
            };
            let top = roof[1] - 1;
            let height = top - base[1];
            if !(1..=MAX_PILLAR_HEIGHT).contains(&height)
                || failed.contains(&(base, base))
                || !view.solid(up(base, -1))
                || !(base[1]..roof[1]).all(|y| cavity.contains(&[base[0], y, base[2]]))
                // The last jump lifts the head one cell above the roof.
                || !(base[1]..=roof[1] + 1).all(|y| view.air([base[0], y, base[2]]))
            {
                continue;
            }
            let stance = [base[0], top, base[2]];
            let at = cell_center(stance);
            // Open roof cells joined to this one, nearest first.
            let mut patch = vec![roof];
            let mut i = 0;
            let mut seed = None;
            while i < patch.len() && seed.is_none() {
                let hole = patch[i];
                i += 1;
                for (d, face) in SUPPORTS.into_iter().take(4) {
                    let next = add(hole, d);
                    if cells.contains(&next) {
                        if !patch.contains(&next) {
                            patch.push(next);
                        }
                        continue;
                    }
                    let wall = up(next, -1);
                    if view.air(next)
                        && !cavity.contains(&next)
                        && !cavity.contains(&wall)
                        && view.solid(wall)
                        && !self.is_home_approach_cell(next, site.dimension)
                        && view.sees(at, wall, 1, PLAN_REACH)
                        && floor.iter().any(|&s| would_see(s, next, face))
                    {
                        seed = Some(Fill { cell: next, support: wall, face: 1, stance });
                        break;
                    }
                }
            }
            let Some(seed) = seed else {
                continue;
            };
            // Stay off the way in, in case the job is cut short up here.
            let in_way = self.closes_home_passage(view.stream, view.collisions, &[base]);
            let gap = (seed.cell[0] - base[0]).abs() + (seed.cell[2] - base[2]).abs();
            let key = (in_way, gap, order);
            if best.as_ref().is_none_or(|(k, _)| key < *k) {
                best = Some((key, Pillar { base, top, seed, descending: false }));
            }
        }
        best.map(|(_, pillar)| pillar)
    }

    #[allow(clippy::too_many_arguments)]
    fn roof_tick(
        &mut self,
        work: &mut Work,
        cells: &[[i32; 3]],
        view: &View<'_>,
        player: &mut PlayerState,
        reserve: usize,
        feet: [f32; 3],
        now: Duration,
    ) -> Step {
        let (stream, collisions) = (view.stream, view.collisions);
        let Some(site) = self.shelter.as_ref() else {
            return Step::Off("no_refuge");
        };
        let mouth = site.mouth;
        let vestibule = site.cell(1, 0, 0);
        let here = floor_cell(feet);
        let inside = here != mouth
            && here[1] == mouth[1]
            && (here == vestibule || site.cavity.contains(&here));
        let plug = [up(mouth, 1), mouth]
            .into_iter()
            .find(|&c| self.own_home_mouth_plug(stream, collisions, c));
        let threatened = self
            .menu_state
            .threats
            .iter()
            .any(|t| t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.);

        if let Some(mut pillar) = work.pillar.take() {
            if self.roof_pillar_tick(work, &mut pillar, view, player, reserve, feet, now) {
                work.pillar = Some(pillar);
            }
            return Step::Busy;
        }

        if let Some(wanted) = work.gather {
            if let Some(cell) = plug {
                self.fill_gather_until = Some(now + Duration::from_secs(45));
                return self.roof_unplug(work, view, player, cell, inside, threatened, feet, now);
            }
            let (carried, _) = fill_counts(player);
            if roof_material_count(player, reserve) >= wanted
                && pillar_material_count(player, reserve) >= 2
            {
                work.gather = None;
                self.fill_gather_until = None;
                self.last_fill_dig = None;
                self.roof_hold();
                return Step::Busy;
            }
            let target = carried + wanted + reserve;
            if self.gather_fill_target(stream, collisions, player, feet, now, target, reserve) {
                return Step::Busy;
            }
            work.gather = None;
            self.roof_hold();
            return Step::Busy;
        }

        if let Some(left) = self.roof_leftover(view, &work.failed) {
            let near = horizontal_dist(feet, cell_center(left)) <= 2.2;
            let reachable = near && view.reaches(feet, left);
            if (reachable || inside) && work.spent("clear", left, now) > BREAK_LIMIT + WALK_LIMIT {
                work.failed.push((left, left));
                self.roof_hold();
                return Step::Busy;
            }
            if reachable {
                self.roof_break(view, player, left);
                self.note("Taking down our roof pillar");
                return Step::Busy;
            }
            if inside {
                let by = |c: [i32; 3]| {
                    (c[0] - left[0]).abs() + (c[2] - left[2]).abs() <= 2
                        && view.reaches(cell_center(c), left)
                };
                if !self.roof_walk(view, player, feet, now, true, by) {
                    work.failed.push((left, left));
                    self.roof_hold();
                }
                return Step::Busy;
            }
        }

        if !inside {
            // Let a drop from the pillar finish before walking anywhere.
            if feet[1] > mouth[1] as f32 + 0.05
                && !view.solid(up(here, -1))
                && self.cell_inside_home([here[0], mouth[1], here[2]], stream.current_dimension())
                && work.spent("land", mouth, now) < Duration::from_secs(2)
            {
                self.roof_hold();
                return Step::Busy;
            }
            if let Some(cell) = plug {
                return self.roof_unplug(work, view, player, cell, false, threatened, feet, now);
            }
            if work.spent("enter", mouth, now) > ENTER_LIMIT {
                return Step::Off("entry_timeout");
            }
            if !self.roof_walk(view, player, feet, now, false, |_| true) {
                return Step::Off("entry_blocked");
            }
            return Step::Busy;
        }

        let Some(slot) = roof_material(player, reserve) else {
            return self.roof_gather(work, cells.len(), feet, now);
        };

        if let Some(fill) = work.fill
            && !cells.contains(&fill.cell)
        {
            let detail = json!({"cell": fill.cell, "remaining": cells.len()});
            self.roof_event("roof_cell_filled", detail, feet, now);
            work.fill = None;
        }
        if work.fill.is_some_and(|fill| !view.solid(fill.support)) {
            work.fill = None;
        }
        if work.fill.is_none() {
            if work.failed.len() > MAX_FAILURES {
                return Step::Off("too_many_failures");
            }
            let floor = self.roof_floor(view, here);
            work.fill = Self::roof_fill_plan(view, cells, &floor, &work.failed, feet);
            if work.fill.is_none() {
                if work.pillars >= MAX_PILLARS {
                    return Step::Off("pillar_limit");
                }
                let Some(pillar) = self.roof_pillar_plan(view, cells, &floor, &work.failed)
                else {
                    return Step::Off("no_pillar_site");
                };
                let height = (pillar.top - pillar.base[1]) as usize;
                if roof_material_count(player, reserve) < height + 2
                    || pillar_material_count(player, reserve) < height
                {
                    return self.roof_gather(work, cells.len() + height + 1, feet, now);
                }
                work.pillars += 1;
                let detail = json!({
                    "base": pillar.base,
                    "height": height,
                    "support_cell": pillar.seed.cell,
                });
                self.roof_event("pillar_planned", detail, feet, now);
                work.pillar = Some(pillar);
                self.roof_hold();
                return Step::Busy;
            }
        }
        let Some(fill) = work.fill else {
            return Step::Busy;
        };
        // One clock covers the walk and the placement, so stepping in and out
        // of view can't restart it.
        let failed = if work.spent("fill", fill.cell, now) > WALK_LIMIT {
            true
        } else if view.can_place(feet, fill) {
            self.roof_place(player, stream.local_player_runtime_id(), slot, fill);
            false
        } else {
            !self.roof_walk(view, player, feet, now, true, |c| c == fill.stance)
        };
        if failed {
            work.failed.push((fill.cell, fill.stance));
            work.failed.push((fill.cell, here));
            work.fill = None;
            work.since = now;
            self.roof_hold();
        }
        Step::Busy
    }

    fn roof_gather(&mut self, work: &mut Work, wanted: usize, feet: [f32; 3], now: Duration) -> Step {
        if work.gathered {
            return Step::Off("no_roof_material");
        }
        work.gathered = true;
        work.gather = Some(wanted.max(4));
        self.fill_gather_until = Some(now + Duration::from_secs(45));
        self.roof_event("gathering_fill", json!({"wanted": wanted}), feet, now);
        self.roof_hold();
        Step::Busy
    }

    /// The repair runs ahead of the daylight unplug, so it opens the doorway
    /// itself when it has to pass through.
    #[allow(clippy::too_many_arguments)]
    fn roof_unplug(
        &mut self,
        work: &mut Work,
        view: &View<'_>,
        player: &mut PlayerState,
        cell: [i32; 3],
        inside: bool,
        threatened: bool,
        feet: [f32; 3],
        now: Duration,
    ) -> Step {
        if threatened {
            return Step::Off("threat_at_doorway");
        }
        let first = work.stage != ("unplug", cell);
        if work.spent("unplug", cell, now) > ENTER_LIMIT + BREAK_LIMIT {
            return Step::Off("unplug_timeout");
        }
        if first {
            self.roof_event("unplugging_doorway", json!({"cell": cell}), feet, now);
        }
        if view.reaches(feet, cell) {
            self.roof_break(view, player, cell);
            self.note("Opening our doorway plug to close the roof");
            return Step::Busy;
        }
        let vestibule = self.shelter.as_ref().map(|site| site.cell(1, 0, 0));
        if !self.roof_walk(view, player, feet, now, inside, |c| Some(c) == vestibule) {
            return Step::Off("entry_blocked");
        }
        Step::Busy
    }

    /// Returns false once the pillar is gone and the player is back down.
    #[allow(clippy::too_many_arguments)]
    fn roof_pillar_tick(
        &mut self,
        work: &mut Work,
        pillar: &mut Pillar,
        view: &View<'_>,
        player: &mut PlayerState,
        reserve: usize,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let base = pillar.base;
        let center = cell_center(base);
        let mut level = base[1];
        while level < pillar.top && view.solid([base[0], level, base[2]]) {
            level += 1;
        }
        let block = [base[0], level, base[2]];
        let over = (feet[0] - center[0]).abs() < 0.5 && (feet[2] - center[2]).abs() < 0.5;

        if !pillar.descending {
            let runtime = view.stream.local_player_runtime_id();
            let stop = if !view.air(pillar.seed.cell) {
                let detail = json!({"cell": pillar.seed.cell});
                self.roof_event("support_placed", detail, feet, now);
                Some(None)
            } else if !over {
                if level > base[1] {
                    Some(Some("left_pillar"))
                } else if work.spent("to_pillar", base, now) > WALK_LIMIT
                    || !self.roof_walk(view, player, feet, now, true, |c| c == base)
                {
                    Some(Some("pillar_unreachable"))
                } else {
                    None
                }
            } else if level < pillar.top {
                let spent = work.spent("climb", block, now);
                let stock = pillar_material(player, reserve);
                if spent > CLIMB_LIMIT {
                    Some(Some("climb_timeout"))
                } else if let Some(slot) = stock {
                    self.roof_hold();
                    // Off center the body catches on the next column.
                    if grounded(feet, level)
                        && ((feet[0] - center[0]).abs() > 0.2
                            || (feet[2] - center[2]).abs() > 0.2)
                    {
                        self.goal = Some(cell_center(block));
                        self.note(CENTERING);
                        return true;
                    } else if equip(player, slot, runtime) {
                        let dim = view.stream.current_dimension();
                        if !self.own_plugs.contains(&(dim, block)) {
                            self.remember_plug(dim, block);
                        }
                        self.pathfind_pillar = true;
                        self.use_block = Some((up(block, -1), true));
                        self.use_face = Some(1);
                    }
                    self.note("Raising a pillar to reach our roof");
                    None
                } else if !grounded(feet, level) || spent < Duration::from_secs(2) {
                    // The item can leave the inventory before the block shows.
                    self.roof_hold();
                    None
                } else {
                    Some(Some("no_pillar_material"))
                }
            } else if work.spent("seed", pillar.seed.cell, now) > PLACE_LIMIT {
                Some(Some("support_not_placed"))
            } else if let Some(slot) = roof_material(player, reserve) {
                if grounded(feet, level) && view.can_place(feet, pillar.seed) {
                    self.roof_place(player, runtime, slot, pillar.seed);
                } else {
                    self.roof_hold();
                }
                None
            } else {
                Some(Some("no_pillar_material"))
            };
            let Some(failure) = stop else {
                return true;
            };
            if let Some(reason) = failure {
                work.failed.push((base, base));
                let detail = json!({"base": base, "support_cell": pillar.seed.cell});
                self.roof_event(reason, detail, feet, now);
            }
            pillar.descending = true;
            self.roof_hold();
            return true;
        }

        if level == base[1] {
            if over && !grounded(feet, level) && work.spent("drop", base, now) < Duration::from_secs(2) {
                self.roof_hold();
                return true;
            }
            self.own_plugs
                .retain(|(_, c)| !(c[0] == base[0] && c[2] == base[2] && (base[1]..pillar.top).contains(&c[1])));
            self.roof_event("pillar_removed", json!({"base": base}), feet, now);
            self.roof_hold();
            return false;
        }
        let block = up(block, -1);
        if work.spent("descend", block, now) > BREAK_LIMIT {
            self.roof_event("descend_timeout", json!({"cell": block}), feet, now);
            return false;
        }
        if grounded(feet, level) || !over {
            if view.reaches(feet, block) {
                self.roof_break(view, player, block);
                self.note("Taking down our roof pillar");
            } else {
                // The leftover pass walks back to it.
                return false;
            }
        } else {
            self.roof_hold();
        }
        true
    }
}
