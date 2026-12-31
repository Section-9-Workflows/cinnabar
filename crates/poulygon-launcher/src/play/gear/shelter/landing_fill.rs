//! Puts back the floor blocks the doorway entry stands on.
//!
//! The doorway owner stages entry on the landing outside the mouth. The
//! block under that landing isn't part of `shell_holes`, so a creeper blast
//! can remove it while the shell still checks out. This fills it by day and
//! at dusk, and walks to a spot that sees a support face when needed.

use super::super::crafting::table::{cell_center, horizontal_dist};
use super::super::repair::player_intersects_cell;
use super::super::strategy::Objective;
use super::super::{INTERACTION_DISTANCE, close};
use super::{Gear, ROOM_DEPTH, Shelter, count, door, equip, items, navigation, terrain};
use crate::play::observer::pathfind::SkillOutcome;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

const AIR: &str = "minecraft:air";
/// Longer than the usual working reach and inside the game's own. Beside a
/// blast crater the nearest ground that sees a support face is often past 3.4 m.
const REACH: f32 = 4.5;
/// Planned stances keep a margin, because the player rarely stops dead center.
const PLAN_REACH: f32 = 4.2;
const DAY_WALK: Duration = Duration::from_secs(25);
const DUSK_WALK: Duration = Duration::from_secs(15);
const STEP_LIMIT: Duration = Duration::from_secs(4);
const PLACE_LIMIT: Duration = Duration::from_secs(6);
const RETRY_SPACING: Duration = Duration::from_secs(20);
const DUSK_RETRY: Duration = Duration::from_secs(10);
const BLOCKED_LOG_SPACING: Duration = Duration::from_secs(30);
const FAILED_STANCE_MEMORY: Duration = Duration::from_secs(90);
/// An attempt left alone this long by other work starts over.
const STALE_AFTER: Duration = Duration::from_secs(4);
const START_RANGE: f32 = 10.;
const MAX_WALK_CELLS: usize = 900;
const WALKING: &str = "Walking to a spot that sees under our home doorway";
const FILLING: &str = "Filling the floor under our home doorway";
/// Outside cells of the home blueprint.
const BLUEPRINT: &str = "blueprint_outside";
/// Blocks kept back when filling those.
const BLUEPRINT_RESERVE: u32 = 8;
const BLUEPRINT_RECHECK: Duration = Duration::from_secs(60);
const BLUEPRINT_BACKOFF: Duration = Duration::from_secs(300);
const BLUEPRINT_TRIES: usize = 4;

/// Stone first, so the dirt stays free for the doorway plug.
const MATERIALS: [&str; 4] = [
    "minecraft:cobblestone",
    "minecraft:cobbled_deepslate",
    "minecraft:dirt",
    "minecraft:coarse_dirt",
];

/// Offset from a hole to its support, and the face of that support.
const SUPPORTS: [([i32; 3], u8); 5] = [
    ([0, -1, 0], 1),
    ([1, 0, 0], 4),
    ([-1, 0, 0], 5),
    ([0, 0, 1], 2),
    ([0, 0, -1], 3),
];

#[derive(Default)]
pub(in crate::play::gear) struct LandingFill {
    attempt: Option<Attempt>,
    retry_after: Duration,
    /// Whether the cooldown above was set at dusk.
    retry_dusk: bool,
    blocked_log: Option<(&'static str, Duration)>,
    failed: Vec<([i32; 3], Duration)>,
    /// No blueprint cell is looked for before this.
    blueprint_after: Duration,
    /// Blueprint cells that failed, skipped until the given time.
    blueprint_failed: Vec<([i32; 3], Duration)>,
    /// Input for this frame, applied after the drive.
    steer: Option<(Steer, Duration)>,
}

#[derive(Clone, Copy)]
enum Steer {
    Aim([i32; 3], u8),
    Ease([f32; 3]),
}

#[derive(Clone, Copy, PartialEq)]
struct Gap {
    cell: [i32; 3],
    part: &'static str,
}

struct Attempt {
    mouth: [i32; 3],
    gap: Gap,
    dusk: bool,
    stance: [i32; 3],
    /// Cells to walk, ending at the stance. Empty when pathfind walks there.
    path: Vec<[i32; 3]>,
    replans: u8,
    next: usize,
    stepped: Duration,
    started: Duration,
    ticked: Duration,
    placing_since: Option<Duration>,
    requested: bool,
}

fn up(c: [i32; 3], by: i32) -> [i32; 3] {
    [c[0], c[1] + by, c[2]]
}

fn add(c: [i32; 3], d: [i32; 3]) -> [i32; 3] {
    [c[0] + d[0], c[1] + d[1], c[2] + d[2]]
}

fn beside(c: [i32; 3]) -> [[i32; 3]; 4] {
    [1, 2, 3, 4].map(|i| add(c, SUPPORTS[i].0))
}

fn floor_cell(p: [f32; 3]) -> [i32; 3] {
    [p[0], p[1] + 0.05, p[2]].map(|v| v.floor() as i32)
}

fn material(player: &PlayerState) -> Option<(u8, &'static str)> {
    MATERIALS.into_iter().find_map(|wanted| {
        items(player)
            .find(|(_, id, n)| *n > 0 && *id == wanted)
            .map(|(slot, _, _)| (slot, wanted))
    })
}

fn material_count(player: &PlayerState) -> u32 {
    count(player, |id| MATERIALS.contains(&id))
}

/// Whether this filler has a block it may use.
pub(in crate::play::gear) fn carries_landing_fill(player: &PlayerState) -> bool {
    material(player).is_some()
}

struct View<'a> {
    stream: &'a WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    world: sim::PaletteWorld<'a>,
    /// Cached collision answers for the walk search.
    solid_cache: RefCell<HashMap<[i32; 3], bool>>,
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
            solid_cache: RefCell::default(),
        }
    }

    fn id(&self, c: [i32; 3]) -> Option<&'a str> {
        terrain::identifier(self.stream, self.collisions, c)
    }

    fn air(&self, c: [i32; 3]) -> bool {
        self.id(c) == Some(AIR)
    }

    /// Whether something in `c` stops a player. Unloaded cells and liquids count.
    fn blocked(&self, c: [i32; 3]) -> bool {
        if let Some(&known) = self.solid_cache.borrow().get(&c) {
            return known;
        }
        let blocked = match self.id(c) {
            None => true,
            Some(AIR) => false,
            Some(id) if terrain::shelter_shell_solid(id) => true,
            Some(id) if id.contains("water") || id.contains("lava") || id.contains("fire") => true,
            Some(_) => {
                let [x, y, z] = c.map(f64::from);
                sim::CollisionWorld::collision_boxes(
                    &self.world,
                    sim::Aabb::new(
                        sim::Vec3::new(x + 0.3, y + 0.2, z + 0.3),
                        sim::Vec3::new(x + 0.7, y + 0.95, z + 0.7),
                    ),
                )
                .map_or(true, |boxes| !boxes.value.is_empty())
            }
        };
        self.solid_cache.borrow_mut().insert(c, blocked);
        blocked
    }

    fn open(&self, c: [i32; 3]) -> bool {
        !self.blocked(c) && !self.blocked(up(c, 1))
    }

    fn standable(&self, c: [i32; 3]) -> bool {
        self.open(c)
            && self.blocked(up(c, -1))
            && self
                .id(up(c, -1))
                .is_some_and(|id| !id.contains("water") && !id.contains("lava"))
    }

    fn supports(&self, c: [i32; 3]) -> Vec<([i32; 3], u8)> {
        SUPPORTS
            .into_iter()
            .map(|(d, face)| (add(c, d), face))
            .filter(|(s, _)| self.id(*s).is_some_and(terrain::shelter_shell_solid))
            .collect()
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

    fn face_from(
        &self,
        feet: [f32; 3],
        cell: [i32; 3],
        supports: &[([i32; 3], u8)],
        reach: f32,
    ) -> Option<([i32; 3], u8)> {
        if player_intersects_cell(feet, cell) {
            return None;
        }
        supports
            .iter()
            .copied()
            .find(|&(s, face)| self.sees(feet, s, face, reach))
    }

    fn grounded(&self, feet: [f32; 3]) -> bool {
        navigation::standing_with_drop(&self.world, feet[0], feet[2], feet[1], 0.2)
            .is_some_and(|ground| (ground[1] - feet[1]).abs() <= 0.1)
    }

    /// The cell under the player, also when it stands on an edge.
    fn footing(&self, feet: [f32; 3]) -> Option<[i32; 3]> {
        let here = floor_cell(feet);
        if self.standable(here) {
            return Some(here);
        }
        [(-0.3, -0.3), (0.3, -0.3), (-0.3, 0.3), (0.3, 0.3)]
            .into_iter()
            .map(|(dx, dz)| floor_cell([feet[0] + dx, feet[1], feet[2] + dz]))
            .find(|&c| self.standable(c))
    }

    /// Where one walking step from `c` toward `side` ends.
    fn step(&self, c: [i32; 3], side: [i32; 3]) -> Option<[i32; 3]> {
        if self.open(side) {
            return (0..=2)
                .map(|down| up(side, -down))
                .take_while(|&q| !self.blocked(q))
                .find(|&q| self.standable(q));
        }
        let higher = up(side, 1);
        (!self.blocked(up(c, 2)) && self.standable(higher)).then_some(higher)
    }

    /// Shortest walk from `start` to the first cell `goal` accepts.
    fn walk(
        &self,
        start: [i32; 3],
        allowed: impl Fn([i32; 3]) -> bool,
        goal: impl Fn([i32; 3]) -> bool,
    ) -> Option<Vec<[i32; 3]>> {
        let mut came: HashMap<[i32; 3], [i32; 3]> = HashMap::from([(start, start)]);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            if goal(cur) {
                let mut path = vec![cur];
                let mut at = cur;
                while at != start {
                    at = came[&at];
                    path.push(at);
                }
                path.reverse();
                return Some(path);
            }
            for side in beside(cur) {
                if let Some(next) = self.step(cur, side)
                    && came.len() < MAX_WALK_CELLS
                    && !came.contains_key(&next)
                    && allowed(next)
                {
                    came.insert(next, cur);
                    queue.push_back(next);
                }
            }
        }
        None
    }
}

impl Shelter {
    fn in_doorway_or_room(&self, c: [i32; 3]) -> bool {
        let (depth, height, across) = self.local_coords(c);
        ((0..ROOM_DEPTH).contains(&depth) && across == 0 && (0..2).contains(&height))
            || self.cavity.contains(&c)
    }

    /// Missing floor blocks on the way in, most important first.
    fn entry_gaps(&self, view: &View<'_>, dusk: bool) -> Vec<Gap> {
        let mut gaps: Vec<Gap> = [(0, "mouth_floor"), (-1, "landing_floor"), (1, "vestibule_floor")]
            .into_iter()
            .map(|(depth, part)| Gap {
                cell: self.cell(depth, -1, 0),
                part,
            })
            .filter(|gap| view.air(gap.cell))
            .collect();
        // The outer doorstep only matters when nothing else leads onto the landing.
        let outer = self.cell(-2, -1, 0);
        if !dusk
            && view.air(outer)
            && view.open(up(outer, 1))
            && [(-2, 0), (-1, 1), (-1, -1)].into_iter().all(|(d, a)| {
                (-1..=1).all(|h| {
                    let c = self.cell(d, h, a);
                    view.id(up(c, -1)).is_some() && !view.standable(c)
                })
            })
        {
            gaps.push(Gap {
                cell: outer,
                part: "outer_step",
            });
        }
        gaps
    }

    /// Cells to fill for `gap`: the gap itself, or a neighbor that gives it
    /// something to rest on when every side is open.
    fn fill_targets(&self, view: &View<'_>, gap: Gap) -> Vec<Gap> {
        if !view.supports(gap.cell).is_empty() {
            return vec![gap];
        }
        let protected = self.protected_approach_cells();
        SUPPORTS
            .into_iter()
            .map(|(d, _)| add(gap.cell, d))
            .filter(|&c| {
                view.air(c)
                    && !protected.contains(&c)
                    && !self.in_doorway_or_room(c)
                    && !view.supports(c).is_empty()
            })
            .map(|cell| Gap {
                cell,
                part: "anchor",
            })
            .collect()
    }
}

impl Gear {
    /// Whether a dusk landing-fill walk or placement is under way and
    /// still inside its own limits: 15 s of walk from the attempt
    /// start, then 6 s of placement. Shared arbitration reads this so
    /// the home route leaves the tick with the doorway owner for
    /// exactly that long and no longer.
    pub(in crate::play::gear) fn landing_fill_under_way(&self, now: Duration) -> bool {
        let Some(attempt) = self.survival.landing_fill.attempt.as_ref() else {
            return false;
        };
        if !attempt.dusk {
            return false;
        }
        match attempt.placing_since {
            Some(since) => now.saturating_sub(since) <= Duration::from_secs(6),
            None => now.saturating_sub(attempt.started) <= Duration::from_secs(15),
        }
    }

    /// Whether the landing fill looks after this home's entry.
    pub(in crate::play::gear) fn owns_landing_fill(&self, dimension: i32) -> bool {
        !self.home_adopted
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == dimension && (site.established || !site.cavity.is_empty())
            })
    }

    fn landing_event(
        &mut self,
        reason: &str,
        gap: Gap,
        dusk: bool,
        stance: Option<[i32; 3]>,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.home_bed_diagnostic(
            "home_landing_fill",
            Value::Null,
            json!({
                "cell": gap.cell,
                "part": gap.part,
                "phase": if dusk { "dusk" } else { "day" },
                "stance": stance,
            }),
            reason,
            Some(feet),
            now,
        );
    }

    fn landing_blocked(
        &mut self,
        reason: &'static str,
        gap: Gap,
        dusk: bool,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let state = &mut self.survival.landing_fill;
        state.attempt = None;
        state.retry_after = now + Duration::from_secs(5);
        state.retry_dusk = dusk;
        if state
            .blocked_log
            .is_none_or(|(last, at)| last != reason || now.saturating_sub(at) >= BLOCKED_LOG_SPACING)
        {
            state.blocked_log = Some((reason, now));
            self.landing_event(reason, gap, dusk, None, feet, now);
        }
        false
    }

    fn landing_hold(&mut self) {
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
    }

    fn end_landing_fill(
        &mut self,
        reason: &str,
        attempt: &Attempt,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.landing_hold();
        let state = &mut self.survival.landing_fill;
        state.attempt = None;
        state.retry_after = now + if attempt.dusk { DUSK_RETRY } else { RETRY_SPACING };
        state.retry_dusk = attempt.dusk;
        if attempt.gap.part == BLUEPRINT {
            state.blueprint_failed.push((attempt.gap.cell, now + BLUEPRINT_BACKOFF));
            state.blueprint_after = now + BLUEPRINT_RECHECK;
        }
        state.failed.push((attempt.stance, now + FAILED_STANCE_MEMORY));
        self.landing_event(reason, attempt.gap, attempt.dusk, Some(attempt.stance), feet, now);
        false
    }

    /// Records a requested block once the world shows it.
    fn confirm_landing_fill(&mut self, view: &View<'_>, feet: [f32; 3], now: Duration) {
        let Some(attempt) = self.survival.landing_fill.attempt.as_ref() else {
            return;
        };
        let (gap, dusk, stance, requested) =
            (attempt.gap, attempt.dusk, attempt.stance, attempt.requested);
        if view.id(gap.cell).is_none_or(|id| id == AIR) {
            return;
        }
        self.survival.landing_fill.attempt = None;
        if requested {
            self.survival.landing_fill.failed.clear();
            self.survival.landing_fill.blocked_log = None;
            self.landing_event("fill_confirmed", gap, dusk, Some(stance), feet, now);
        }
    }

    /// Daytime entry. Returns true while this call holds the tick.
    pub(super) fn landing_fill_by_day(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if horizontal_dist(feet, site.center()) > 16. || !self.owns_landing_fill(stream.current_dimension()) {
            return false;
        }
        // This runs ahead of the flee and combat owners, so danger goes first.
        let critical = self.health_fraction.is_some_and(|h| h <= 0.3);
        let danger = self.menu_state.threats.iter().any(|t| {
            t["kind"].as_str() == Some("player")
                || t["distance"].as_f64().unwrap_or(f64::MAX) <= if critical { 22. } else { 16. }
        }) || (critical && self.exposed_threat(stream, collisions, feet))
            || self
            .hurt_at
            .is_some_and(|at| now.saturating_sub(at) <= Duration::from_secs(8))
            || self
                .last_damage
                .as_ref()
                .is_some_and(|(_, at)| now.saturating_sub(*at) <= Duration::from_secs(8));
        let busy = self.repair.is_some()
            || self.flee_owner_active
            || self.combat_owner_kind.is_some()
            || self.basin_escape_active
            || self.doorway_breakout.is_some()
            || self.waiting_craft.is_some()
            || self.tunnel_out.is_some()
            || self.dig_pocket_step > 0
            || self.hide.is_some()
            || self.walled_in
            || self.sleeping()
            || self.camp.table_move.is_some();
        let choice = self
            .active_decision
            .as_ref()
            .map_or("", |a| a.choice.as_str());
        if danger
            || busy
            || matches!(
                choice,
                "eat" | "heal" | "hide" | "craft" | "place_bed" | "dig_out" | "unstuck" | "self_preservation"
            )
        {
            return false;
        }
        // Drops can despawn, so only fill from where the player already stands.
        let walk = choice != "collect_drops" && !self.lost_drops_open(stream.current_dimension());
        // Shell repair gets the first try at holes it owns.
        let fresh = self.survival.landing_fill.attempt.is_none();
        if fresh
            && !critical
            && now >= self.shell_repair_after
            && self.shell_repairs < super::SHELL_REPAIR_TRIES
            && !site.shell_holes(stream, collisions).is_empty()
        {
            return false;
        }
        self.landing_fill_step(stream, collisions, player, feet, now, false, walk)
    }

    /// Dusk entry from the doorway owner, for a player still outside.
    pub(in crate::play::gear) fn landing_fill_at_dusk(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.owns_landing_fill(stream.current_dimension()) {
            return false;
        }
        self.landing_fill_step(stream, collisions, player, feet, now, true, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn landing_fill_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        dusk: bool,
        may_walk: bool,
    ) -> bool {
        let state = &self.survival.landing_fill;
        if state.attempt.is_none() && state.retry_dusk == dusk && now < state.retry_after {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        // Cheap exit for the usual case of a whole floor.
        let blueprint_due = !dusk
            && may_walk
            && now >= state.blueprint_after
            && !self.camp.blueprint.is_null()
            && material_count(player) > BLUEPRINT_RESERVE;
        if state.attempt.is_none()
            && !blueprint_due
            && (-2..=1).all(|d| {
                terrain::identifier(stream, collisions, site.cell(d, -1, 0)) != Some(AIR)
            })
        {
            return false;
        }
        let mouth = site.mouth;
        let view = View::new(stream, collisions);
        self.confirm_landing_fill(&view, feet, now);

        let state = &mut self.survival.landing_fill;
        state.failed.retain(|(_, until)| now < *until);
        let current = state.attempt.take().filter(|a| {
            a.mouth == mouth && a.dusk == dusk && now.saturating_sub(a.ticked) <= STALE_AFTER
        });
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let grounded = view.grounded(feet);
        let stock = material(player);

        let mut attempt = match current {
            Some(attempt) => attempt,
            None => {
                let landing = cell_center(site.cell(-1, 0, 0));
                if horizontal_dist(feet, landing) > START_RANGE
                    || (feet[1] - landing[1]).abs() > 8.
                    || !grounded
                {
                    return false;
                }
                let mut gaps = site.entry_gaps(&view, dusk);
                // Keep two blocks for the plug before spending one on the outer step.
                let spare = if site.has_door(stream, collisions) { 1 } else { 3 };
                let carried = material_count(player);
                gaps.retain(|gap| gap.part != "outer_step" || carried >= spare);
                let Some(&first) = gaps.first() else {
                    if !blueprint_due {
                        return false;
                    }
                    let Some(attempt) = self.plan_blueprint_fill(&view, feet, now) else {
                        return false;
                    };
                    return self.start_blueprint_fill(attempt, feet, now);
                };
                if stock.is_none() {
                    return self.landing_blocked("no_fill_material", first, dusk, feet, now);
                }
                let targets: Vec<Gap> = gaps
                    .iter()
                    .flat_map(|&gap| site.fill_targets(&view, gap))
                    .collect();
                if targets.is_empty() {
                    return self.landing_blocked("no_support_face", first, dusk, feet, now);
                }
                match self.plan_landing_fill(&view, &targets, feet, now, dusk, may_walk) {
                    Some(attempt) => attempt,
                    None if !may_walk => {
                        let state = &mut self.survival.landing_fill;
                        state.retry_after = now + Duration::from_secs(1);
                        state.retry_dusk = dusk;
                        return false;
                    }
                    None => {
                        return self.landing_blocked("no_reachable_stance", first, dusk, feet, now);
                    }
                }
            }
        };
        let fresh = attempt.started == now;
        attempt.ticked = now;
        let gap = attempt.gap;
        let Some((slot, block)) = stock else {
            // The last block may be on its way to the server.
            if attempt.requested
                && attempt
                    .placing_since
                    .is_some_and(|since| now.saturating_sub(since) < PLACE_LIMIT)
            {
                self.landing_hold();
                self.pursue(Objective::SecureShelter, FILLING);
                self.note(FILLING);
                self.survival.landing_fill.attempt = Some(attempt);
                return true;
            }
            self.landing_hold();
            return self.landing_blocked("no_fill_material", gap, dusk, feet, now);
        };

        let stand = cell_center(attempt.stance);
        let off = horizontal_dist(feet, stand);
        let level = (feet[1] - stand[1]).abs();
        let at_stance = off <= 0.3 && level <= 0.35;
        let reach = if at_stance || attempt.placing_since.is_some() {
            REACH
        } else {
            REACH - 0.15
        };
        let supports = view.supports(gap.cell);
        let face = if grounded {
            view.face_from(feet, gap.cell, &supports, reach)
        } else {
            None
        };
        let limit = if dusk { DUSK_WALK } else { DAY_WALK };
        match attempt.placing_since {
            Some(since) if now.saturating_sub(since) >= PLACE_LIMIT => {
                return self.end_landing_fill("fill_not_confirmed", &attempt, feet, now);
            }
            None if face.is_none() && now.saturating_sub(attempt.started) >= limit => {
                return self.end_landing_fill("stance_timeout", &attempt, feet, now);
            }
            _ => {}
        }

        if let Some((support, side)) = face {
            attempt.placing_since.get_or_insert(now);
            self.landing_hold();
            if equip(player, slot, stream.local_player_runtime_id()) {
                close(player);
                if now >= self.next_action {
                    // An old record here would let the night wall cleanup dig it out.
                    self.own_plugs.retain(|(_, c)| *c != gap.cell);
                    self.use_block = Some((support, true));
                    self.use_face = Some(side);
                    self.survival.landing_fill.steer = Some((Steer::Aim(support, side), now));
                    if !attempt.requested {
                        attempt.requested = true;
                        if dusk {
                            self.events.push(json!({
                                "kind": "home_doorstep_fill", "cell": gap.cell,
                                "support": support, "face": side,
                                "block": block, "position": feet,
                            }));
                        }
                        self.home_bed_diagnostic(
                            "home_landing_fill",
                            Value::Null,
                            json!({
                                "cell": gap.cell,
                                "part": gap.part,
                                "phase": if dusk { "dusk" } else { "day" },
                                "stance": attempt.stance,
                                "support": support,
                                "face": side,
                                "block": block,
                            }),
                            "placing_fill",
                            Some(feet),
                            now,
                        );
                    }
                }
            }
            self.pursue(Objective::SecureShelter, FILLING);
            self.note(FILLING);
            self.survival.landing_fill.attempt = Some(attempt);
            return true;
        }

        if fresh {
            self.landing_hold();
            self.landing_event("walking_to_stance", gap, dusk, Some(attempt.stance), feet, now);
        }
        self.door_hands_off = true;
        let footing = if grounded { view.footing(feet) } else { None };
        let lost = footing.is_some_and(|c| !attempt.path.contains(&c));
        if lost
            && !attempt.path.is_empty()
            && (attempt.path.len() == 1
                || now.saturating_sub(attempt.stepped) > Duration::from_secs(1))
        {
            // Drifted off the path. Plan again and keep the same clock.
            let again = if attempt.replans < 3 {
                self.plan_landing_fill(&view, &[gap], feet, now, dusk, may_walk)
            } else {
                None
            };
            let Some(again) = again else {
                return self.end_landing_fill("stance_unreachable", &attempt, feet, now);
            };
            self.landing_hold();
            self.pursue(Objective::SecureShelter, WALKING);
            self.note(WALKING);
            self.survival.landing_fill.attempt = Some(Attempt {
                replans: attempt.replans + 1,
                started: attempt.started,
                placing_since: attempt.placing_since,
                requested: attempt.requested,
                ..again
            });
            return true;
        }
        let straight = footing.is_some_and(|c| {
            c[1] == attempt.stance[1] && (c[0] == attempt.stance[0] || c[2] == attempt.stance[2])
        });
        if off <= 0.8 && level <= 0.35 && straight {
            if now.saturating_sub(attempt.stepped) >= STEP_LIMIT {
                return self.end_landing_fill("stance_unreachable", &attempt, feet, now);
            }
            self.landing_hold();
            self.goal = Some(stand);
            self.survival.landing_fill.steer = Some((Steer::Ease(stand), now));
        } else if !attempt.path.is_empty() {
            if let Some(i) = footing.and_then(|c| attempt.path.iter().position(|&p| p == c)) {
                let next = (i + 1).min(attempt.path.len() - 1);
                if next != attempt.next {
                    attempt.next = next;
                    attempt.stepped = now;
                }
            }
            if now.saturating_sub(attempt.stepped) >= STEP_LIMIT {
                return self.end_landing_fill("stance_unreachable", &attempt, feet, now);
            }
            self.landing_hold();
            self.goal = Some(cell_center(attempt.path[attempt.next]));
            self.pathfind_close = true;
        } else {
            attempt.stepped = now;
            self.pathfind.start_go_to(stand, 0.25, now);
            let outcome = self.tick_pathfind_drive(stream, collisions, player, feet, now, WALKING);
            if off <= 0.85 && level <= 0.5 {
                self.goal = Some(stand);
                self.pathfind_close = true;
            } else if matches!(
                outcome,
                SkillOutcome::Failed { .. } | SkillOutcome::Succeeded { .. }
            ) {
                return self.end_landing_fill("stance_unreachable", &attempt, feet, now);
            }
        }
        self.pursue(Objective::SecureShelter, WALKING);
        self.note(WALKING);
        self.survival.landing_fill.attempt = Some(attempt);
        true
    }

    /// Picks one outside cell of the home blueprint to fill by day.
    fn plan_blueprint_fill(&mut self, view: &View<'_>, feet: [f32; 3], now: Duration) -> Option<Attempt> {
        let state = &mut self.survival.landing_fill;
        state.blueprint_after = now + BLUEPRINT_RECHECK;
        state.blueprint_failed.retain(|(_, until)| now < *until);
        let site = self.shelter.as_ref()?;
        let here = view.footing(feet)?;
        // These cells are outside, so wait until the player is too.
        if site.in_doorway_or_room(here) {
            self.survival.landing_fill.blueprint_after = now + Duration::from_secs(5);
            return None;
        }
        let failed = &self.survival.landing_fill.blueprint_failed;
        let mut targets: Vec<Gap> = super::night_work::outside_fill(&self.camp.blueprint, site.mouth)
            .into_iter()
            .filter(|&c| {
                view.air(c)
                    && !site.in_doorway_or_room(c)
                    && !failed.iter().any(|(f, _)| *f == c)
                    && !view.supports(c).is_empty()
            })
            .map(|cell| Gap { cell, part: BLUEPRINT })
            .collect();
        // Low cells first, then the nearest.
        targets.sort_by_key(|g| (g.cell[1], (g.cell[0] - here[0]).abs() + (g.cell[2] - here[2]).abs()));
        targets.truncate(BLUEPRINT_TRIES);
        if targets.is_empty() {
            return None;
        }
        let attempt = self.plan_landing_fill(view, &targets, feet, now, false, true);
        let state = &mut self.survival.landing_fill;
        if attempt.is_some() {
            state.blueprint_after = now;
        } else {
            state
                .blueprint_failed
                .extend(targets.iter().map(|g| (g.cell, now + BLUEPRINT_BACKOFF)));
        }
        attempt
    }

    fn start_blueprint_fill(&mut self, attempt: Attempt, feet: [f32; 3], now: Duration) -> bool {
        self.landing_hold();
        self.landing_event("walking_to_stance", attempt.gap, false, Some(attempt.stance), feet, now);
        self.pursue(Objective::SecureShelter, WALKING);
        self.note(WALKING);
        self.survival.landing_fill.attempt = Some(attempt);
        true
    }

    fn plan_landing_fill(
        &self,
        view: &View<'_>,
        targets: &[Gap],
        feet: [f32; 3],
        now: Duration,
        dusk: bool,
        may_walk: bool,
    ) -> Option<Attempt> {
        let site = self.shelter.as_ref()?;
        let failed = |c: [i32; 3]| {
            self.survival
                .landing_fill
                .failed
                .iter()
                .any(|(f, _)| *f == c)
        };
        let begin = |gap: Gap, stance: [i32; 3], path: Vec<[i32; 3]>| Attempt {
            mouth: site.mouth,
            gap,
            dusk,
            stance,
            next: path.len().saturating_sub(1).min(1),
            path,
            replans: 0,
            stepped: now,
            started: now,
            ticked: now,
            placing_since: None,
            requested: false,
        };
        let here = floor_cell(feet);
        let plans: Vec<(Gap, Vec<([i32; 3], u8)>)> = targets
            .iter()
            .map(|&gap| (gap, view.supports(gap.cell)))
            .collect();
        if !failed(here) {
            for (gap, supports) in &plans {
                if view.face_from(feet, gap.cell, supports, REACH - 0.15).is_some() {
                    let c = view.footing(feet).unwrap_or(here);
                    return Some(begin(*gap, c, vec![c]));
                }
            }
        }
        if !may_walk {
            return None;
        }
        let start = view.footing(feet);
        let inside = site.in_doorway_or_room(start.unwrap_or(here));
        let center = site.center();
        // Outside the arrival zone the home route takes the tick back.
        let held = dusk && self.home_route_reached(view.stream, feet, center);
        let allowed = |c: [i32; 3]| {
            let at = cell_center(c);
            // Stay on the side of the doorway the player is on.
            site.in_doorway_or_room(c) == inside
                && horizontal_dist(at, center) <= 14.
                && (!held || self.home_route_reached(view.stream, at, center))
        };
        let sees = |c: [i32; 3], gap: Gap, supports: &[([i32; 3], u8)]| {
            !failed(c)
                && !view.id(c).is_some_and(door)
                && view
                    .face_from(cell_center(c), gap.cell, supports, PLAN_REACH)
                    .is_some()
        };
        if let Some(start) = start {
            for (gap, supports) in &plans {
                if let Some(path) = view.walk(start, allowed, |c| sees(c, *gap, supports)) {
                    let stance = path[path.len() - 1];
                    return Some(begin(*gap, stance, path));
                }
            }
        }
        if dusk || inside || targets.iter().any(|gap| gap.part == BLUEPRINT) {
            return None;
        }
        // No plain walk. Let pathfind try a nearby stance.
        for (gap, supports) in &plans {
            let mut best: Option<([i32; 3], f32)> = None;
            for dx in -4..=4 {
                for dz in -4..=4 {
                    for dy in -5..=3 {
                        let c = add(gap.cell, [dx, dy, dz]);
                        let at = cell_center(c);
                        let cost = horizontal_dist(at, feet) + (at[1] - feet[1]).abs() * 1.5;
                        if best.is_some_and(|(_, b)| cost >= b)
                            || !allowed(c)
                            || !view.standable(c)
                            || !sees(c, *gap, supports)
                        {
                            continue;
                        }
                        best = Some((c, cost));
                    }
                }
            }
            if let Some((stance, _)) = best {
                return Some(begin(*gap, stance, Vec::new()));
            }
        }
        None
    }

    /// Applies this frame's aim or fine step. The drive stops aiming past its
    /// usual reach, and its full-speed step overshoots a narrow stance.
    pub(in crate::play::gear) fn landing_fill_input(
        &mut self,
        feet: [f32; 3],
        rotation: [f32; 2],
        now: Duration,
        yield_input: bool,
        input: &mut crate::play::input::Input,
    ) {
        let Some((steer, at)) = self.survival.landing_fill.steer.take() else {
            return;
        };
        if yield_input
            || self.fighting_armed
            || self.mine.is_some()
            || now.saturating_sub(at) > Duration::from_millis(500)
        {
            return;
        }
        match steer {
            Steer::Aim(support, face) => {
                if self.use_block != Some((support, true)) || self.use_face != Some(face) {
                    return;
                }
                let eye = [feet[0], feet[1] + 1.62, feet[2]];
                let aim = terrain::face_center(support, face);
                let dist = (0..3).map(|i| (aim[i] - eye[i]).powi(2)).sum::<f32>().sqrt();
                if dist <= INTERACTION_DISTANCE - 0.05 {
                    return;
                }
                input.movement = [0.; 2];
                input.buttons = Default::default();
                input.jump = Default::default();
                input.sprint = Default::default();
                input.sneak = Default::default();
                crate::play::observer::steer(input, rotation, eye, aim, Duration::from_millis(100));
            }
            Steer::Ease(goal) => {
                if self.goal != Some(goal) || self.use_block.is_some() {
                    return;
                }
                let (dx, dz) = (goal[0] - feet[0], goal[2] - feet[2]);
                let yaw = (-dx).atan2(dz).to_degrees();
                let (sin, cos) = (yaw - rotation[1]).to_radians().sin_cos();
                let speed = (dx.hypot(dz) * 2.).clamp(0.2, 0.6);
                input.look = [0.; 2];
                input.jump = Default::default();
                input.sprint = Default::default();
                input.movement = [sin * speed, cos * speed];
                input.buttons = Default::default();
                input.buttons.forward = input.movement[1] > 0.1;
                input.buttons.backward = input.movement[1] < -0.1;
                input.buttons.right = input.movement[0] > 0.1;
                input.buttons.left = input.movement[0] < -0.1;
            }
        }
    }
}
