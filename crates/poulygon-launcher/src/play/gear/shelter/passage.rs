//! The walk from the refuge mouth into the planned room. Fixtures stay off
//! it, and a table of ours already standing in it is moved aside by day.
use super::super::crafting::table::{
    can_interact_block, cell_center, horizontal_dist, is_interactive_ground, overlaps_player,
};
use super::super::{close, crafting::is_bed};
use super::{Gear, ROOM_DEPTH, Shelter, count, door, equip, items, select_tool, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

const TABLE: &str = "minecraft:crafting_table";
const WALK_LIMIT: Duration = Duration::from_secs(25);
/// Breaking a crafting table by hand takes under 4 s.
const BREAK_LIMIT: Duration = Duration::from_secs(15);
const PICKUP_LIMIT: Duration = Duration::from_secs(8);
const PLACE_LIMIT: Duration = Duration::from_secs(8);
const RETRY_SPACING: Duration = Duration::from_secs(20);
const BLOCKED_SPACING: Duration = Duration::from_secs(60);
const FAILED_CELL_MEMORY: Duration = Duration::from_secs(120);
const STALE_AFTER: Duration = Duration::from_secs(5);
const WALKING: &str = "Walking inside our home to move the crafting table";

fn up(c: [i32; 3], by: i32) -> [i32; 3] {
    [c[0], c[1] + by, c[2]]
}

fn beside(c: [i32; 3]) -> [[i32; 3]; 4] {
    [
        [c[0] + 1, c[1], c[2]],
        [c[0] - 1, c[1], c[2]],
        [c[0], c[1], c[2] + 1],
        [c[0], c[1], c[2] - 1],
    ]
}

fn steps(a: [i32; 3], b: [i32; 3]) -> i32 {
    (a[0] - b[0]).abs() + (a[2] - b[2]).abs()
}

fn floor_cell(p: [f32; 3]) -> [i32; 3] {
    [p[0], p[1] + 0.05, p[2]].map(|v| v.floor() as i32)
}

/// A placed block that stops a player walking through its cell. The camp
/// hangs a second door in the neck, and torches and carpets let players by.
fn obstructs(id: &str) -> bool {
    if id == "minecraft:air"
        || door(id)
        || terrain::natural_solid(id)
        || id.contains("torch")
        || id.ends_with("_carpet")
        || id.ends_with("_sign")
        || id.ends_with("trapdoor")
        || id.ends_with("_button")
        || id == "minecraft:lever"
    {
        return false;
    }
    terrain::shelter_shell_solid(id)
        || terrain::is_constructed(id)
        || is_interactive_ground(id)
        || is_bed(id)
}

/// Planned floor of a self-built room and the way into it.
struct Plan {
    floor: HashSet<[i32; 3]>,
    /// Neck cells past the vestibule, ending with the first cell of the room.
    passage: Vec<[i32; 3]>,
}

impl Plan {
    fn entry(&self) -> [i32; 3] {
        self.passage[self.passage.len() - 1]
    }

    /// Room cells one step on from the entry.
    fn onward(&self) -> Vec<[i32; 3]> {
        beside(self.entry())
            .into_iter()
            .filter(|c| self.floor.contains(c) && !self.passage.contains(c))
            .collect()
    }

    fn reach(&self, open: impl Fn([i32; 3]) -> bool) -> HashSet<[i32; 3]> {
        let start = self.entry();
        let mut seen = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            for next in beside(cur) {
                if self.floor.contains(&next) && open(next) && seen.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        seen
    }

    /// Whether filling `taken` leaves the passage open and cuts off no floor
    /// that could be reached before.
    fn keeps_open(&self, taken: &[[i32; 3]], open: impl Fn([i32; 3]) -> bool) -> bool {
        if taken.iter().any(|c| self.passage.contains(c)) {
            return false;
        }
        let before = self.reach(&open);
        let after = self.reach(|c| !taken.contains(&c) && open(c));
        before.iter().all(|c| taken.contains(c) || after.contains(c))
    }
}

impl Shelter {
    /// `None` for a bare refuge, a one-wide dig and the one-high floor of an
    /// adopted house.
    fn passage_plan(&self) -> Option<Plan> {
        if self.cavity.is_empty() {
            return None;
        }
        let all: HashSet<[i32; 3]> = self.cavity.iter().copied().collect();
        let floor: HashSet<[i32; 3]> = self
            .cavity
            .iter()
            .copied()
            .filter(|&c| {
                c[1] == self.mouth[1]
                    && all.contains(&up(c, 1))
                    && self.local_coords(c).0 >= ROOM_DEPTH
            })
            .collect();
        let mut passage = Vec::new();
        let mut depth = ROOM_DEPTH;
        loop {
            let c = self.cell(depth, 0, 0);
            if !floor.contains(&c) {
                return None;
            }
            passage.push(c);
            if floor.contains(&self.cell(depth, 0, 1)) || floor.contains(&self.cell(depth, 0, -1))
            {
                return Some(Plan { floor, passage });
            }
            depth += 1;
        }
    }

    /// The first cell past the vestibule that closes the way into the room.
    /// Wild terrain still to be dug counts as open, because excavation only
    /// runs while the refuge reads as ready.
    fn passage_blocker(
        &self,
        plan: &Plan,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Option<[i32; 3]> {
        let blocker = |c: [i32; 3]| {
            [c, up(c, 1)]
                .into_iter()
                .find(|&q| terrain::identifier(stream, collisions, q).is_some_and(obstructs))
        };
        if let Some(found) = plan.passage.iter().find_map(|&c| blocker(c)) {
            return Some(found);
        }
        let onward = plan.onward();
        if onward.iter().any(|&c| blocker(c).is_none()) {
            return None;
        }
        onward
            .iter()
            .copied()
            .find(|&c| terrain::identifier(stream, collisions, c) == Some(TABLE))
            .or_else(|| onward.first().and_then(|&c| blocker(c)))
    }

    pub(super) fn passage_clear(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        // Most calls find the axis empty and skip building the plan.
        let mut depth = ROOM_DEPTH;
        let mut obstructed = false;
        loop {
            let c = self.cell(depth, 0, 0);
            if !self.cavity.contains(&c) {
                break;
            }
            let sides = [self.cell(depth, 0, 1), self.cell(depth, 0, -1)];
            let wide = sides.iter().any(|q| self.cavity.contains(q));
            let hit = |q: [i32; 3]| {
                [q, up(q, 1)].into_iter().any(|p| {
                    terrain::identifier(stream, collisions, p).is_some_and(obstructs)
                })
            };
            obstructed = hit(c)
                || (wide
                    && [sides[0], sides[1], self.cell(depth + 1, 0, 0)]
                        .into_iter()
                        .filter(|q| self.cavity.contains(q))
                        .all(hit));
            if obstructed || wide {
                break;
            }
            depth += 1;
        }
        !obstructed
            || self.passage_plan()
            .is_none_or(|plan| self.passage_blocker(&plan, stream, collisions).is_none())
    }

    /// The `(fixture, torch)` sides of the room. Fixtures line the low side
    /// unless the neck comes in along it.
    pub(in crate::play::gear) fn fixture_sides(a_min: i32, a_max: i32) -> (i32, i32) {
        if a_min == 0 && a_max > 0 {
            (a_max, a_min)
        } else {
            (a_min, a_max)
        }
    }

    /// Whether a player can stand in floor cell `c` of this refuge.
    pub(in crate::play::gear) fn walkable(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        c: [i32; 3],
    ) -> bool {
        [c, up(c, 1)].into_iter().all(|q| {
            terrain::identifier(stream, collisions, q)
                .is_some_and(|id| !obstructs(id) && !terrain::natural_solid(id))
        })
    }
}

/// A table taken out of the passage, kept until it stands in the room again.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(in crate::play::gear) struct TableMove {
    from: [i32; 3],
    to: [i32; 3],
}

#[derive(Default)]
pub(in crate::play::gear) struct TableMover {
    attempt: Option<Attempt>,
    retry_after: Duration,
    failed: Vec<([i32; 3], Duration)>,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Approach,
    Break,
    Pickup,
    Carry,
    Place,
}

struct Attempt {
    job: TableMove,
    phase: Phase,
    since: Duration,
    ticked: Duration,
    carried_before: u32,
    breaking: bool,
}

impl Attempt {
    fn enter(&mut self, phase: Phase, now: Duration) {
        self.phase = phase;
        self.since = now;
    }
}

impl Gear {
    fn own_passage_site(&self, dimension: i32) -> Option<&Shelter> {
        if self.home_adopted {
            return None;
        }
        self.shelter.as_ref().filter(|s| s.dimension == dimension)
    }

    /// Whether filling `taken` would close the way into our own room or cut
    /// part of its floor off.
    pub(in crate::play::gear) fn closes_home_passage(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        taken: &[[i32; 3]],
    ) -> bool {
        let Some(site) = self.own_passage_site(stream.current_dimension()) else {
            return false;
        };
        let in_vestibule = taken.iter().any(|&c| {
            let (d, h, a) = site.local_coords(c);
            a == 0 && (0..ROOM_DEPTH).contains(&d) && (0..2).contains(&h)
        });
        if in_vestibule {
            return true;
        }
        if !taken.iter().any(|c| site.cavity.contains(c)) {
            return false;
        }
        let Some(plan) = site.passage_plan() else {
            return false;
        };
        let columns: Vec<[i32; 3]> = taken
            .iter()
            .filter(|c| (0..2).contains(&(c[1] - site.mouth[1])))
            .map(|c| [c[0], site.mouth[1], c[2]])
            .collect();
        !plan.keeps_open(&columns, |c| site.walkable(stream, collisions, c))
    }

    /// Whether filling `taken` would make `room_clear` fail on our own room.
    pub(in crate::play::gear) fn blocks_home_entry(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        taken: &[[i32; 3]],
    ) -> bool {
        let Some(plan) = self
            .own_passage_site(stream.current_dimension())
            .filter(|site| taken.iter().any(|c| site.cavity.contains(c)))
            .and_then(|site| site.passage_plan())
        else {
            return false;
        };
        if taken.iter().any(|c| plan.passage.contains(c)) {
            return true;
        }
        let onward = plan.onward();
        onward.iter().any(|c| taken.contains(c))
            && onward.iter().all(|&c| {
                taken.contains(&c)
                    || [c, up(c, 1)].into_iter().any(|q| {
                        terrain::identifier(stream, collisions, q).is_some_and(obstructs)
                    })
            })
    }

    fn owns_table_at(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        c: [i32; 3],
    ) -> bool {
        self.camp.owned.iter().any(|(q, id)| *q == c && id == TABLE)
            && terrain::identifier(stream, collisions, c) == Some(TABLE)
    }

    /// Best free room cell for our table. `freed` is a passage cell about to
    /// be emptied, and `spare` cells are used only when nothing else fits.
    fn room_table_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        freed: Option<[i32; 3]>,
        spare: &[[i32; 3]],
    ) -> Option<[i32; 3]> {
        let site = self.own_passage_site(stream.current_dimension())?;
        let plan = site.passage_plan()?;
        let (d_min, d_max, a_min, a_max, _) = site.room_bounds()?;
        let planned = site.cell(d_min, 0, Shelter::fixture_sides(a_min, a_max).0);
        let bed = site.cell((d_max - 1).max(2), 0, (a_min + a_max) / 2);
        let id = |c: [i32; 3]| terrain::identifier(stream, collisions, c);
        let open = |c: [i32; 3]| freed == Some(c) || site.walkable(stream, collisions, c);
        let reached = plan.reach(open);
        let alcove = self.blueprint_table_cell(stream, collisions);
        reached
            .iter()
            .copied()
            .filter(|&c| {
                !plan.passage.contains(&c)
                    && id(c) == Some("minecraft:air")
                    && id(up(c, 1)) == Some("minecraft:air")
                    && id(up(c, -1))
                        .is_some_and(|g| terrain::shelter_shell_solid(g) && !is_interactive_ground(g))
                    && !self
                        .survival
                        .table_mover
                        .failed
                        .iter()
                        .any(|(q, _)| *q == c)
                    && plan.keeps_open(&[c], open)
            })
            .min_by_key(|&c| {
                let (d, _, a) = site.local_coords(c);
                let walls = beside(c).into_iter().filter(|q| !reached.contains(q)).count();
                (
                    spare.contains(&c),
                    alcove != Some(c),
                    c != planned,
                    c == bed || a == 0,
                    std::cmp::Reverse(walls),
                    d,
                    a,
                )
            })
    }

    /// Where the camp's table belongs. A table of ours already standing clear
    /// of the passage is kept, so a moved table isn't built a second time.
    pub(in crate::play::gear) fn camp_table_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        planned: [i32; 3],
        spare: &[[i32; 3]],
    ) -> Option<[i32; 3]> {
        let Some(plan) = self
            .own_passage_site(stream.current_dimension())
            .and_then(|site| site.passage_plan())
        else {
            return Some(planned);
        };
        let usable = |c: [i32; 3]| plan.floor.contains(&c) && !plan.passage.contains(&c);
        if usable(planned) && self.owns_table_at(stream, collisions, planned) {
            return Some(planned);
        }
        if let Some((c, _)) = self
            .camp
            .owned
            .iter()
            .find(|(c, id)| id == TABLE && usable(*c) && self.owns_table_at(stream, collisions, *c))
        {
            return Some(*c);
        }
        if let Some(c) = self
            .blueprint_table_cell(stream, collisions)
            .filter(|&c| usable(c))
        {
            return Some(c);
        }
        if usable(planned) {
            match terrain::identifier(stream, collisions, planned) {
                Some(id) if terrain::natural_solid(id) => return Some(planned),
                Some("minecraft:air")
                    if !self.closes_home_passage(stream, collisions, &[planned]) =>
                {
                    return Some(planned);
                }
                _ => {}
            }
        }
        self.room_table_cell(stream, collisions, None, spare)
            .or_else(|| usable(planned).then_some(planned))
    }

    /// Lets the digging guard pass the one owned table this move is breaking.
    pub(in crate::play::gear) fn moving_own_table(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: [i32; 3],
    ) -> bool {
        !self.dark
            && !self.dusk_near
            && self.mine_exact
            && self
                .survival
                .table_mover
                .attempt
                .as_ref()
                .is_some_and(|a| a.breaking && a.job.from == target)
            && self
                .own_passage_site(stream.current_dimension())
                .is_some_and(|site| site.cavity.contains(&target))
            && self.owns_table_at(stream, collisions, target)
    }

    fn table_move_event(&mut self, reason: &str, job: TableMove, feet: [f32; 3], now: Duration) {
        self.home_bed_diagnostic(
            "home_table_move",
            json!({"table": job.from}),
            json!({"table": job.to}),
            reason,
            Some(feet),
            now,
        );
    }

    fn hold_still_for_table(&mut self) {
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
    }

    fn end_table_move(
        &mut self,
        reason: &str,
        job: TableMove,
        wait: Duration,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.survival.table_mover.attempt.take().is_some() {
            self.hold_still_for_table();
        }
        self.survival.table_mover.retry_after = now + wait;
        self.table_move_event(reason, job, feet, now);
        false
    }

    /// Records what the world shows of a saved move, also after an
    /// interruption or a restart.
    fn settle_table_move(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        let Some(job) = self.camp.table_move else {
            return;
        };
        let dim = stream.current_dimension();
        let Some(site) = self.own_passage_site(dim) else {
            return;
        };
        if !site.cavity.contains(&job.from) || !site.cavity.contains(&job.to) {
            self.camp.table_move = None;
            return;
        }
        let (Some(from), Some(to)) = (
            terrain::identifier(stream, collisions, job.from),
            terrain::identifier(stream, collisions, job.to),
        ) else {
            return;
        };
        if from == TABLE {
            return;
        }
        let recorded = self.camp.owned.iter().any(|(q, id)| *q == job.from && id == TABLE);
        let breaking = self
            .survival
            .table_mover
            .attempt
            .as_ref()
            .is_some_and(|a| a.phase == Phase::Break);
        if recorded || breaking {
            self.camp
                .owned
                .retain(|(q, id)| !(*q == job.from && id == TABLE));
            if self.table == Some(job.from) {
                self.table = None;
                self.table_dimension = None;
                self.table_misses = 0;
                self.table_unverified_until = Duration::ZERO;
            }
            if let Some(a) = self.survival.table_mover.attempt.as_mut() {
                a.breaking = false;
                a.enter(Phase::Pickup, now);
            }
            self.table_move_event("table_broken", job, feet, now);
        }
        if to == TABLE {
            self.record_placed_table(job.to, dim);
            self.camp.table_move = None;
            self.survival.table_mover = TableMover::default();
            self.table_move_event("table_placed", job, feet, now);
        }
    }

    /// Walks one cell toward the nearest reachable indoor cell that `goal`
    /// accepts. Returns false when there is none.
    pub(in crate::play::gear) fn step_indoors(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        goal: impl Fn([i32; 3]) -> bool,
    ) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let start = floor_cell(feet);
        let vestibule = site.cell(1, 0, 0);
        let mut came: HashMap<[i32; 3], [i32; 3]> = HashMap::from([(start, start)]);
        let mut queue = VecDeque::from([start]);
        let mut found = None;
        while let Some(cur) = queue.pop_front() {
            if site.walkable(stream, collisions, cur) && goal(cur) {
                found = Some(cur);
                break;
            }
            for next in beside(cur) {
                if !came.contains_key(&next)
                    && next[1] == site.mouth[1]
                    && (next == vestibule || site.cavity.contains(&next))
                    && site.walkable(stream, collisions, next)
                {
                    came.insert(next, cur);
                    queue.push_back(next);
                }
            }
        }
        let Some(mut next) = found else {
            return false;
        };
        while came[&next] != start {
            next = came[&next];
        }
        let shut = terrain::identifier(stream, collisions, next).is_some_and(door)
            && next != start
            && site.neck_door_open(stream, collisions, next) == Some(false);
        self.clear_pathfind_flags();
        self.goal = Some(cell_center(next));
        if shut {
            if now >= self.next_action {
                self.use_block = Some((next, false));
                self.use_face = None;
            }
        } else {
            self.pathfind_close = true;
        }
        self.note(WALKING);
        true
    }

    /// Returns true while this call holds the tick. The caller has already
    /// ruled out night, dusk and nearby threats.
    pub(super) fn move_table_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.dark || self.dusk_near {
            return false;
        }
        let dim = stream.current_dimension();
        if self.own_passage_site(dim).is_none() {
            return false;
        }
        self.settle_table_move(stream, collisions, feet, now);
        if now < self.survival.table_mover.retry_after || self.repair.is_some() {
            return false;
        }
        let carried = count(player, |id| id == TABLE);
        let state = &mut self.survival.table_mover;
        state.failed.retain(|(_, until)| now < *until);
        let current = state
            .attempt
            .take()
            .filter(|a| now.saturating_sub(a.ticked) <= STALE_AFTER);
        let mut attempt = match current {
            Some(attempt) => attempt,
            None => {
                if !self.at_home(feet) || self.waiting_craft.is_some() {
                    return false;
                }
                let Some(attempt) = self.begin_table_move(stream, collisions, player, feet, now)
                else {
                    return false;
                };
                self.clear_pathfind_flags();
                attempt
            }
        };
        attempt.ticked = now;
        attempt.breaking = false;
        let job = attempt.job;
        let spent = now.saturating_sub(attempt.since);
        let here = floor_cell(feet);
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let inside = here != site.mouth
            && here[1] == site.mouth[1]
            && (here == site.cell(1, 0, 0) || site.cavity.contains(&here));
        let expired = match attempt.phase {
            Phase::Approach | Phase::Carry if spent >= WALK_LIMIT => Some("walk_timeout"),
            Phase::Break if spent >= BREAK_LIMIT => Some("break_timeout"),
            Phase::Place if spent >= PLACE_LIMIT => Some("place_not_confirmed"),
            _ => None,
        };
        if let Some(reason) = expired {
            if attempt.phase == Phase::Place {
                self.survival
                    .table_mover
                    .failed
                    .push((job.to, now + FAILED_CELL_MEMORY));
            }
            self.survival.table_mover.attempt = Some(attempt);
            return self.end_table_move(reason, job, RETRY_SPACING, feet, now);
        }

        match attempt.phase {
            Phase::Approach | Phase::Break => {
                if !self.owns_table_at(stream, collisions, job.from) {
                    return false;
                }
                // Stay beside the table so the drop lands within pickup range.
                let close_by = horizontal_dist(feet, cell_center(job.from))
                    <= if attempt.phase == Phase::Break { 2.2 } else { 1.6 };
                if inside && close_by && can_interact_block(stream, collisions, feet, job.from) {
                    if attempt.phase != Phase::Break {
                        attempt.enter(Phase::Break, now);
                        attempt.carried_before = carried;
                        self.camp.table_move = Some(job);
                        self.table_move_event("breaking_table", job, feet, now);
                    }
                    self.hold_still_for_table();
                    close(player);
                    select_tool(player, "_axe");
                    self.mine = Some(job.from);
                    self.mine_exact = true;
                    attempt.breaking = true;
                    self.note("Taking our crafting table out of the home passage");
                } else if attempt.phase == Phase::Break {
                    self.hold_still_for_table();
                } else if !self.walk_for_table(stream, collisions, player, feet, now, inside, |c| {
                    steps(c, job.from) == 1
                        && can_interact_block(stream, collisions, cell_center(c), job.from)
                }) {
                    self.survival.table_mover.attempt = Some(attempt);
                    return self.end_table_move("table_unreachable", job, RETRY_SPACING, feet, now);
                }
            }
            Phase::Pickup => {
                if carried > attempt.carried_before {
                    attempt.enter(Phase::Carry, now);
                    self.hold_still_for_table();
                } else if spent >= PICKUP_LIMIT {
                    if carried == 0 {
                        self.camp.table_move = None;
                        self.survival.table_mover.attempt = Some(attempt);
                        return self.end_table_move(
                            "table_not_collected",
                            job,
                            RETRY_SPACING,
                            feet,
                            now,
                        );
                    }
                    attempt.enter(Phase::Carry, now);
                } else if horizontal_dist(feet, cell_center(job.from)) <= 0.3
                    || !self.step_indoors(stream, collisions, feet, now, |c| c == job.from)
                {
                    self.hold_still_for_table();
                    self.note("Picking up our crafting table");
                }
            }
            Phase::Carry | Phase::Place => {
                let slot = items(player).find(|(_, id, _)| *id == TABLE).map(|(s, _, _)| s);
                let ground = up(job.to, -1);
                let ready = inside
                    && !overlaps_player(feet, job.to)
                    && Self::sees_top(stream, collisions, ground, feet).0;
                match slot {
                    // The item can leave the inventory before the block shows.
                    None if attempt.phase == Phase::Place => self.hold_still_for_table(),
                    None => {
                        self.survival.table_mover.attempt = Some(attempt);
                        return self.end_table_move("table_missing", job, RETRY_SPACING, feet, now);
                    }
                    Some(slot) if ready => {
                        if attempt.phase != Phase::Place {
                            attempt.enter(Phase::Place, now);
                        }
                        self.hold_still_for_table();
                        if now >= self.next_action
                            && equip(player, slot, stream.local_player_runtime_id())
                        {
                            self.use_block = Some((ground, true));
                            self.use_face = None;
                        }
                        self.note("Placing our crafting table clear of the home passage");
                    }
                    Some(_) if attempt.phase == Phase::Place => self.hold_still_for_table(),
                    Some(_) => {
                        let stand = |c: [i32; 3]| {
                            (1..=2).contains(&steps(c, job.to))
                                && Self::sees_top(stream, collisions, ground, cell_center(c)).0
                        };
                        if !self.walk_for_table(stream, collisions, player, feet, now, inside, stand)
                        {
                            self.survival
                                .table_mover
                                .failed
                                .push((job.to, now + FAILED_CELL_MEMORY));
                            self.survival.table_mover.attempt = Some(attempt);
                            return self.end_table_move(
                                "cell_unreachable",
                                job,
                                RETRY_SPACING,
                                feet,
                                now,
                            );
                        }
                    }
                }
            }
        }
        self.survival.table_mover.attempt = Some(attempt);
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::play::gear) fn walk_for_table(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        inside: bool,
        goal: impl Fn([i32; 3]) -> bool,
    ) -> bool {
        if inside {
            return self.step_indoors(stream, collisions, feet, now, goal);
        }
        if self.stage_room0_entry(stream, collisions, player, feet, now, WALKING) {
            return true;
        }
        // Just short of the vestibule, or up on a fixture.
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let here = floor_cell(feet);
        let base = [here[0], site.mouth[1], here[2]];
        let target = if site.cavity.contains(&base) {
            beside(base)
                .into_iter()
                .find(|&c| site.cavity.contains(&c) && site.walkable(stream, collisions, c))
                .unwrap_or(base)
        } else {
            site.cell(1, 0, 0)
        };
        self.clear_pathfind_flags();
        self.goal = Some(cell_center(target));
        self.pathfind_close = true;
        self.note(WALKING);
        true
    }

    fn begin_table_move(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<Attempt> {
        let site = self.shelter.as_ref()?;
        let plan = site.passage_plan()?;
        let carried = count(player, |id| id == TABLE);
        let saved = self.camp.table_move;
        let fresh = |job, phase| Attempt {
            job,
            phase,
            since: now,
            ticked: now,
            carried_before: carried,
            breaking: false,
        };
        if let Some(job) = saved
            && terrain::identifier(stream, collisions, job.from).is_some_and(|id| id != TABLE)
        {
            let replaced = self.camp.owned.iter().any(|(c, id)| {
                id == TABLE && plan.floor.contains(c) && self.owns_table_at(stream, collisions, *c)
            });
            let ledger = player.inventory.ledger();
            if ledger.resync_required() || ledger.pending_request_count() != 0 {
                return None;
            }
            if replaced {
                self.camp.table_move = None;
                return None;
            }
            if carried == 0 {
                // The drop may still lie on the floor after an interruption.
                // The pickup phase gives the move up when it runs out.
                let near = horizontal_dist(feet, cell_center(job.from)) <= 4.;
                if near && (feet[1] - job.from[1] as f32).abs() < 0.5 {
                    return Some(fresh(job, Phase::Pickup));
                }
                self.camp.table_move = None;
                return None;
            }
            let Some(to) = self.room_table_cell(stream, collisions, None, &[]) else {
                self.end_table_move("no_room_cell", job, BLOCKED_SPACING, feet, now);
                return None;
            };
            let job = TableMove { from: job.from, to };
            self.camp.table_move = Some(job);
            self.table_move_event("resuming_move", job, feet, now);
            return Some(fresh(job, Phase::Carry));
        }
        let from = site.passage_blocker(&plan, stream, collisions)?;
        if !self.owns_table_at(stream, collisions, from)
            || (!site.contains(feet) && site.plugged_doorway(stream, collisions))
        {
            return None;
        }
        let unknown = TableMove { from, to: from };
        let ledger = player.inventory.ledger();
        if carried == 0
            && !(0..protocol::PLAYER_INVENTORY_SLOTS).any(|s| ledger.backing_stack(s).is_none())
        {
            self.end_table_move("inventory_full", unknown, BLOCKED_SPACING, feet, now);
            return None;
        }
        let Some(to) = self.room_table_cell(stream, collisions, Some(from), &[]) else {
            self.end_table_move("no_room_cell", unknown, BLOCKED_SPACING, feet, now);
            return None;
        };
        let job = TableMove { from, to };
        self.table_move_event("move_started", job, feet, now);
        Some(fresh(job, Phase::Approach))
    }
}
