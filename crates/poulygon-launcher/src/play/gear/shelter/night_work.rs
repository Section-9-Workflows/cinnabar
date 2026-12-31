//! Digging while the player waits out the night under cover.
//!
//! Inside our sealed room the player widens the floor toward a planned
//! shape and raises the ceiling. Each opened cell joins `cavity` once the
//! world shows it empty, so the shell check and the repairs follow the new
//! shape. In a sealed night pocket the same checks allow a few sideways
//! cuts into stone for cobblestone. Nothing here places a block, so the
//! doorway plug and the carried dirt reserve stay as they are.

use super::super::crafting::table::{can_interact_block, cell_center, horizontal_dist};
use super::super::{INTERACTION_DISTANCE, Objective, close};
use super::{Gear, ROOM_DEPTH, Shelter, count, equip, items, select_tool, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Duration;

const AIR: &str = "minecraft:air";
const FACES: [[i32; 3]; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 0, 1],
    [0, 0, -1],
    [0, 1, 0],
    [0, -1, 0],
];
/// Side of the square the room grows toward.
const SPAN: i32 = 5;
/// Floor cells in the finished room.
const MAX_FLOOR: usize = 25;
/// New floor stays this close to the mouth, inside the ranges the doorway
/// owner and bed placement use.
const MAX_DEPTH: i32 = 8;
const MAX_ACROSS: i32 = 5;
/// Squared distance from the mouth. The doorway owner opens a door at dawn
/// only within 8 blocks, and it may hold in the deepest cell.
const MAX_REACH_SQ: i32 = 50;
/// A rectangle that adds fewer columns than this gives way to open growth.
const MIN_GAIN: usize = 4;
/// Distance kept from another player's constructed blocks.
const BUILD_GAP: i32 = 2;
/// Cuts with a pickaxe in one night, so a wooden pickaxe lasts past it.
const PICK_BUDGET: u32 = 36;
const POCKET_COBBLE: u32 = 16;
const SETTLE: Duration = Duration::from_secs(3);
const CUT_LIMIT: Duration = Duration::from_secs(15);
const WALK_LIMIT: Duration = Duration::from_secs(10);
const PICKUP: Duration = Duration::from_millis(1500);
const RECHECK: Duration = Duration::from_secs(20);
const LATE_CONFIRM: Duration = Duration::from_secs(10);
const MAX_FAILURES: usize = 5;
const REACH: f32 = INTERACTION_DISTANCE - 0.1;
const PLAN_REACH: f32 = INTERACTION_DISTANCE - 0.5;

const DIGGING: &str = "Night work: enlarging our home room";
const WALKING: &str = "Night work: walking inside our home room";
const POCKET_DIGGING: &str = "Night work: mining stone beside our night pocket";

type Cell = [i32; 3];

fn add(c: Cell, d: Cell) -> Cell {
    [c[0] + d[0], c[1] + d[1], c[2] + d[2]]
}

fn up(c: Cell, by: i32) -> Cell {
    [c[0], c[1] + by, c[2]]
}

fn beside(c: Cell) -> [Cell; 4] {
    [0, 1, 2, 3].map(|i| add(c, FACES[i]))
}

fn floor_cell(p: [f32; 3]) -> Cell {
    [p[0], p[1] + 0.05, p[2]].map(|v| v.floor() as i32)
}

fn gap(a: Cell, b: Cell) -> i32 {
    (0..3).map(|i| (a[i] - b[i]).abs()).max().unwrap_or(0)
}

/// What breaking `id` drops and whether that needs a pickaxe. Ores are left
/// in the wall because a wooden pickaxe destroys most of them.
fn yield_of(id: &str) -> Option<(&'static str, bool)> {
    Some(match id {
        "minecraft:dirt"
        | "minecraft:grass_block"
        | "minecraft:grass"
        | "minecraft:podzol" => ("minecraft:dirt", false),
        "minecraft:coarse_dirt" => ("minecraft:coarse_dirt", false),
        "minecraft:rooted_dirt" => ("minecraft:rooted_dirt", false),
        "minecraft:stone" => ("minecraft:cobblestone", true),
        "minecraft:deepslate" => ("minecraft:cobbled_deepslate", true),
        "minecraft:granite" => ("minecraft:granite", true),
        "minecraft:diorite" => ("minecraft:diorite", true),
        "minecraft:andesite" => ("minecraft:andesite", true),
        "minecraft:tuff" => ("minecraft:tuff", true),
        _ => return None,
    })
}

fn falls(id: &str) -> bool {
    matches!(
        id,
        "minecraft:sand"
            | "minecraft:red_sand"
            | "minecraft:gravel"
            | "minecraft:suspicious_sand"
            | "minecraft:suspicious_gravel"
    ) || id.ends_with("concrete_powder")
        || id.ends_with("anvil")
}

fn has_room_for(player: &PlayerState, drop: &str) -> bool {
    items(player).any(|(_, id, n)| id == drop && n < 64)
        || (0..protocol::PLAYER_INVENTORY_SLOTS)
            .any(|s| player.inventory.ledger().backing_stack(s).is_none())
}

fn pickaxe(player: &PlayerState) -> Option<u8> {
    items(player)
        .filter(|(_, id, _)| id.ends_with("_pickaxe"))
        .max_by_key(|(slot, id, _)| {
            (*slot < protocol::HOTBAR_SLOT_COUNT, super::super::tool_tier(id))
        })
        .map(|(slot, _, _)| slot)
}

/// Whether a hostile or another player stands in one of `cells`.
fn intruder(stream: &WorldStream, cells: &HashSet<Cell>) -> bool {
    let local = stream.local_player_runtime_id();
    stream.authority().remote_actors().any(|actor| {
        let threat = match &actor.kind {
            protocol::ActorKind::Player { .. } => {
                actor.runtime_id != local && !actor.life().dead
            }
            protocol::ActorKind::Entity { .. } => crate::play::observer::hostile(actor),
        };
        if !threat {
            return false;
        }
        let at = floor_cell(actor.position);
        cells.contains(&at)
            || cells.contains(&up(at, 1))
            || actor.bounding_box().is_some_and(|(min, max)| {
                cells.iter().any(|c| {
                    (0..3).all(|i| max[i] > c[i] as f32 + 0.1 && min[i] < c[i] as f32 + 0.9)
                })
            })
    })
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

    fn id(&self, c: Cell) -> Option<&'a str> {
        terrain::identifier(self.stream, self.collisions, c)
    }

    fn air(&self, c: Cell) -> bool {
        self.id(c) == Some(AIR)
    }

    fn natural(&self, c: Cell) -> bool {
        self.id(c).is_some_and(terrain::natural_solid)
    }

    /// The same aim points the drive tries.
    fn sees(&self, feet: [f32; 3], c: Cell, reach: f32) -> bool {
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        std::iter::once(c.map(|v| v as f32 + 0.5))
            .chain((0..6u8).map(|face| terrain::face_center(c, face)))
            .any(|aim| {
                let delta = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into()) - eye;
                let dist = delta.length_squared().sqrt();
                dist > 0.01
                    && dist <= f64::from(reach)
                    && self
                        .world
                        .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                        .ok()
                        .flatten()
                        .is_some_and(|hit| hit.block_pos == c)
            })
    }
}

/// Rules for opening one more cell off an enclosed space.
struct Guard<'v, 'a> {
    view: &'v View<'a>,
    /// Shell cells of our own that may be built material.
    own_shell: HashSet<Cell>,
    /// Constructed blocks that aren't ours.
    foreign: Vec<Cell>,
    monument: Vec<Cell>,
}

impl Guard<'_, '_> {
    /// Why opening `c` could breach the enclosure. `inside` names cells that
    /// belong to the space already or open together with `c`.
    fn refusal(&self, c: Cell, inside: impl Fn(Cell) -> bool) -> Option<&'static str> {
        if self.view.id(up(c, 1)).is_some_and(falls) {
            return Some("loose_block_overhead");
        }
        for face in FACES {
            let q = add(c, face);
            if inside(q) {
                continue;
            }
            let Some(id) = self.view.id(q) else {
                return Some("unloaded");
            };
            if terrain::natural_solid(id)
                || (self.own_shell.contains(&q) && terrain::shelter_shell_solid(id))
            {
                continue;
            }
            return Some(if id.contains("water") {
                "water"
            } else if id.contains("lava") {
                "lava"
            } else if terrain::is_constructed(id) {
                "other_build"
            } else {
                "open_side"
            });
        }
        if self.foreign.iter().any(|&q| gap(q, c) <= BUILD_GAP) {
            return Some("other_build");
        }
        if self
            .monument
            .iter()
            .any(|q| (q[0] - c[0]).abs() <= 2 && (q[2] - c[2]).abs() <= 2)
        {
            return Some("under_monument");
        }
        None
    }
}

#[derive(Default)]
pub(in crate::play::gear) struct NightWork {
    home: Option<HomeWork>,
    /// Cuts sent but not yet seen open: mouth, cell, block, last sent.
    issued: Vec<(Cell, Cell, String, Duration)>,
    pocket: Option<PocketWork>,
    /// Last tick this work held, for the gap between brain picks.
    active_at: Option<Duration>,
    cut: Option<Cell>,
}

struct HomeWork {
    mouth: Cell,
    since: Duration,
    health: Option<f32>,
    plan: Option<Plan>,
    replan_at: Duration,
    job: Option<Job>,
    pickup: Option<(Cell, Duration)>,
    failed: Vec<Cell>,
    picked: u32,
    opened: u32,
    stopped: Option<&'static str>,
    /// Where the player stood before the work, to wait there again after.
    rest: Option<Cell>,
    returning: Option<Duration>,
    logged: &'static str,
    planned: bool,
}

struct Plan {
    /// Cells to open, in order.
    cells: Vec<Cell>,
    own_shell: HashSet<Cell>,
    foreign: Vec<Cell>,
}

struct Job {
    cell: Cell,
    block: String,
    stance: Option<Cell>,
    since: Duration,
    cutting: bool,
    /// Times the cut lost sight of its block.
    lost: u8,
}

struct PocketWork {
    base: Cell,
    since: Duration,
    health: Option<f32>,
    /// The pocket's own cells plus every cut sent.
    cells: HashSet<Cell>,
    job: Option<Job>,
    failed: Vec<Cell>,
    opened: u32,
    stopped: bool,
}

impl Shelter {
    fn enclosed(&self) -> HashSet<Cell> {
        self.interior().collect()
    }

    /// Floor columns of the room proper and the depth where it widens.
    fn room_floor(&self) -> Option<(i32, HashSet<Cell>)> {
        let all: HashSet<Cell> = self.cavity.iter().copied().collect();
        let floor: HashSet<Cell> = all
            .iter()
            .copied()
            .filter(|&c| {
                c[1] == self.mouth[1]
                    && all.contains(&up(c, 1))
                    && self.local_coords(c).0 >= ROOM_DEPTH
            })
            .collect();
        let mut front = ROOM_DEPTH;
        loop {
            if !floor.contains(&self.cell(front, 0, 0)) {
                return None;
            }
            if floor.contains(&self.cell(front, 0, 1)) || floor.contains(&self.cell(front, 0, -1))
            {
                break;
            }
            front += 1;
        }
        let room = floor
            .into_iter()
            .filter(|&c| self.local_coords(c).0 >= front)
            .collect();
        Some((front, room))
    }

    /// Indoor floor reachable from `start`, nearest first, with the first
    /// step toward each cell. Shut inner doors end the walk.
    fn indoor_reach(&self, view: &View<'_>, start: Cell) -> Vec<(Cell, Cell)> {
        let vestibule = self.cell(1, 0, 0);
        let open = |c: Cell| {
            (c == vestibule || self.cavity.contains(&c))
                && self.walkable(view.stream, view.collisions, c)
                && !(view.id(c).is_some_and(super::door)
                    && self.neck_door_open(view.stream, view.collisions, c) == Some(false))
        };
        let mut seen = HashSet::from([start]);
        let mut out = vec![(start, start)];
        let mut i = 0;
        while i < out.len() {
            let (cur, first) = out[i];
            i += 1;
            for next in beside(cur) {
                if !seen.contains(&next) && open(next) {
                    seen.insert(next);
                    out.push((next, if cur == start { next } else { first }));
                }
            }
        }
        out
    }
}

/// Spots for a bed, a chest and a table on `floor`, off the line in from
/// the door. Each needs a free neighbour to stand on.
fn furniture(site: &Shelter, floor: &HashSet<Cell>) -> (Option<[Cell; 2]>, Vec<Cell>) {
    let mut cells: Vec<Cell> = floor
        .iter()
        .copied()
        .filter(|&c| site.local_coords(c).2 != 0)
        .collect();
    let walls = |c: Cell| beside(c).into_iter().filter(|q| !floor.contains(q)).count();
    cells.sort_by_key(|&c| {
        let (d, _, a) = site.local_coords(c);
        (std::cmp::Reverse(walls(c)), std::cmp::Reverse(d), a)
    });
    let mut taken: Vec<Cell> = Vec::new();
    let served = |c: Cell, taken: &[Cell]| {
        beside(c)
            .into_iter()
            .any(|q| floor.contains(&q) && !taken.contains(&q) && q != c)
    };
    let mut bed = None;
    for &c in &cells {
        let (d, _, a) = site.local_coords(c);
        let pair = [site.cell(d - 1, 0, a), site.cell(d, 0, a + a.signum())]
            .into_iter()
            .find(|q| cells.contains(q))
            .map(|q| [c, q]);
        if let Some(pair) = pair
            && pair.iter().any(|&q| served(q, &pair))
        {
            taken.extend(pair);
            bed = Some(pair);
            break;
        }
    }
    let mut singles = Vec::new();
    for &c in cells.iter().rev() {
        if singles.len() == 2 {
            break;
        }
        if walls(c) > 0 && !taken.contains(&c) && served(c, &taken) {
            taken.push(c);
            singles.push(c);
        }
    }
    (bed, singles)
}

impl Gear {
    fn night_event(&mut self, kind: &str, place: &str, feet: [f32; 3], mut detail: Value) {
        detail["kind"] = json!(kind);
        detail["place"] = json!(place);
        detail["position"] = json!(feet);
        tracing::info!(kind, place, detail = %detail, "Night work");
        self.events.push(detail);
    }

    fn night_still(&mut self) {
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
    }

    fn night_hold(&mut self, what: &'static str, now: Duration) {
        self.holding_now = true;
        self.door_hands_off = true;
        self.survival.night_work.active_at = Some(now);
        // Same objective as the holds around it, so no recorded job moves.
        self.pursue(Objective::Escape, if what == POCKET_DIGGING { what } else { DIGGING });
        self.note(what);
    }

    fn night_walk(&mut self, to: Cell, now: Duration) {
        self.night_still();
        self.goal = Some(cell_center(to));
        self.night_hold(WALKING, now);
    }

    /// Whether night work in our room ran a moment ago.
    pub(in crate::play::gear) fn night_work_under_way(&self, now: Duration) -> bool {
        self.in_closed_refuge
            && self.dark
            && self
                .survival
                .night_work
                .active_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(2))
    }

    /// Whether the player has left its waiting spot for this work.
    pub(in crate::play::gear) fn night_work_away(&self) -> bool {
        self.survival
            .night_work
            .home
            .as_ref()
            .is_some_and(|w| w.rest.is_some())
    }

    /// Lets the digging guard pass the natural block this work checked.
    pub(in crate::play::gear) fn night_work_cut(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: Cell,
    ) -> bool {
        self.in_closed_refuge
            && self.night_work_drives()
            && self.mine_exact
            && self.survival.night_work.cut == Some(target)
            && terrain::identifier(stream, collisions, target).is_some_and(|id| yield_of(id).is_some())
    }

    /// Whether this tick belongs to night work. The drive then keeps the
    /// player still or walks it straight to the next indoor cell.
    pub(in crate::play::gear) fn night_work_drives(&self) -> bool {
        self.holding_now && matches!(self.objective_reason, DIGGING | POCKET_DIGGING)
    }

    /// Adds every cut the world now shows open to the home cavity. Runs on
    /// each tick, so a cut that lands after the work stopped still counts.
    pub(in crate::play::gear) fn settle_night_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.survival.night_work.cut = None;
        if !self.dark && !self.after_dawn {
            self.survival.night_work.home = None;
        }
        if self.dig_pocket_step != 6 {
            self.survival.night_work.pocket = None;
        }
        if self.survival.night_work.issued.is_empty() {
            return;
        }
        for (mouth, cell, block, at) in std::mem::take(&mut self.survival.night_work.issued) {
            let Some(site) = self
                .shelter
                .as_mut()
                .filter(|s| s.mouth == mouth && s.dimension == stream.current_dimension())
            else {
                continue;
            };
            if terrain::identifier(stream, collisions, cell) != Some(AIR) {
                if now.saturating_sub(at) < LATE_CONFIRM {
                    self.survival.night_work.issued.push((mouth, cell, block, at));
                }
                continue;
            }
            if !site.cavity.contains(&cell) {
                site.cavity.push(cell);
                site.cavity.sort_unstable();
            }
            let size = site.cavity.len();
            let intact = site.intact_shell(stream, collisions);
            self.remember_cut(cell);
            if let Some(work) = self.survival.night_work.home.as_mut() {
                work.opened += 1;
                if yield_of(&block).is_some_and(|(_, hard)| hard) {
                    work.picked += 1;
                }
                if !intact && work.stopped.is_none() {
                    work.stopped = Some("shell_breached");
                    work.job = None;
                    work.rest = None;
                }
                if work.job.as_ref().is_some_and(|j| j.cell == cell) {
                    work.job = None;
                    work.pickup = Some((cell, now));
                }
            }
            self.night_event(
                "night_work_cut",
                "home",
                feet,
                json!({"cell": cell, "block": block, "cavity_cells": size, "intact_shell": intact}),
            );
        }
    }

    fn hurt_since(&self, since: Duration, health: &mut Option<f32>) -> bool {
        let dropped = matches!((self.health_fraction, *health), (Some(h), Some(old)) if h < old - 0.001);
        if self.health_fraction.is_some() {
            *health = self.health_fraction;
        }
        dropped
            || self.hurt_at.is_some_and(|at| at >= since)
            || self.last_damage.as_ref().is_some_and(|(_, at)| *at >= since)
    }

    /// Served choices that run from the hold need it idle.
    fn night_yields(&self, view: &View<'_>, feet: [f32; 3], now: Duration) -> bool {
        let Some(active) = self.active_decision.as_ref() else {
            return false;
        };
        match active.choice.as_str() {
            "eat" => true,
            "fight" => view.stream.authority().remote_actors().any(|a| {
                matches!(&a.kind, protocol::ActorKind::Entity { identifier }
                    if identifier.as_ref() == "minecraft:creeper")
                    && horizontal_dist(a.position, feet).hypot(a.position[1] - feet[1]) < 8.
            }),
            "craft" => {
                self.waiting_craft.is_some() || matches!(
                    active.params.get("item").and_then(|v| v.as_str()),
                    Some("minecraft:wooden_sword" | "minecraft:wooden_pickaxe")
                ) && self.in_closed_refuge
                    && self
                        .known_crafting_table(
                            view.stream,
                            view.collisions,
                            feet,
                            self.menu_state.home,
                            now,
                        )
                        .is_some_and(|t| {
                            self.shelter
                                .as_ref()
                                .is_some_and(|s| s.contains(cell_center(t)))
                                && can_interact_block(view.stream, view.collisions, feet, t)
                        })
            }
            _ => false,
        }
    }

    /// Holds the right tool. False while a pickaxe is still on its way.
    fn night_tool(&self, view: &View<'_>, player: &mut PlayerState, hard: bool) -> bool {
        if hard {
            return pickaxe(player)
                .is_some_and(|slot| equip(player, slot, view.stream.local_player_runtime_id()));
        }
        close(player);
        select_tool(player, "_shovel");
        true
    }

    fn monument_cells(&self) -> Vec<Cell> {
        self.camp
            .monument_placements
            .iter()
            .map(|m| m.position)
            .collect()
    }

    fn plan_night_work(&mut self, view: &View<'_>, feet: [f32; 3], log: bool) -> Option<Plan> {
        let site = self.shelter.as_ref()?;
        let (front, floor) = site.room_floor()?;
        let room = site.enclosed();
        let own_shell: HashSet<Cell> = room
            .iter()
            .flat_map(|&c| FACES.map(|f| add(c, f)))
            .filter(|q| !room.contains(q))
            .collect();
        let own: HashSet<Cell> = self
            .own_structure_cells(site.dimension)
            .into_iter()
            .chain(own_shell.iter().copied())
            .chain(room.iter().copied())
            .collect();
        let back = front.max(MAX_DEPTH);
        let corners = [site.cell(front, -1, -MAX_ACROSS), site.cell(back, 4, MAX_ACROSS)];
        let lo = |i: usize| corners[0][i].min(corners[1][i]) - BUILD_GAP;
        let hi = |i: usize| corners[0][i].max(corners[1][i]) + BUILD_GAP;
        let mut foreign = Vec::new();
        for x in lo(0)..=hi(0) {
            for y in lo(1)..=hi(1) {
                for z in lo(2)..=hi(2) {
                    let c = [x, y, z];
                    if view.id(c).is_some_and(terrain::is_constructed) && !own.contains(&c) {
                        foreign.push(c);
                    }
                }
            }
        }
        let guard = Guard {
            view,
            own_shell,
            foreign,
            monument: self.monument_cells(),
        };
        let diggable = |c: Cell| view.id(c).and_then(yield_of).is_some();

        // A column left half open on an earlier night can be finished.
        let fits_cache: RefCell<HashMap<Cell, bool>> = RefCell::default();
        let fits = |c: Cell| -> bool {
            if let Some(&known) = fits_cache.borrow().get(&c) {
                return known;
            }
            let (d, _, a) = site.local_coords(c);
            let pair = [c, up(c, 1)];
            let ok = (front..=MAX_DEPTH).contains(&d)
                && a.abs() <= MAX_ACROSS
                && d * d + a * a <= MAX_REACH_SQ
                && pair.iter().all(|&q| {
                    (room.contains(&q) && view.air(q))
                        || (diggable(q)
                            && guard
                                .refusal(q, |n| room.contains(&n) || pair.contains(&n))
                                .is_none())
                });
            fits_cache.borrow_mut().insert(c, ok);
            ok
        };
        let budget = MAX_FLOOR.saturating_sub(floor.len());
        let mut seeds: Vec<Cell> = floor.iter().copied().collect();
        seeds.sort_unstable();
        let grow = |allowed: &dyn Fn(i32, i32) -> bool| -> Vec<Cell> {
            let mut seen = floor.clone();
            let mut queue: VecDeque<Cell> = seeds.iter().copied().collect();
            let mut out = Vec::new();
            while let Some(cur) = queue.pop_front() {
                for next in beside(cur) {
                    let (d, _, a) = site.local_coords(next);
                    if out.len() < budget && !seen.contains(&next) && allowed(d, a) && fits(next) {
                        seen.insert(next);
                        queue.push_back(next);
                        out.push(next);
                    }
                }
            }
            out
        };

        let mut best: Option<((usize, i32), Vec<Cell>, (i32, i32, i32))> = None;
        for (deep, wide) in [(SPAN, SPAN), (SPAN + 1, SPAN - 1), (SPAN - 1, SPAN + 1)] {
            for a0 in -MAX_ACROSS..=MAX_ACROSS - wide + 1 {
                let a1 = a0 + wide - 1;
                let d1 = front + deep - 1;
                let within = |d: i32, a: i32| d <= d1 && (a0..=a1).contains(&a);
                let grown = grow(&within);
                let mut shape = floor.clone();
                shape.extend(grown.iter().copied());
                let filled = shape
                    .iter()
                    .filter(|&&c| {
                        let (d, _, a) = site.local_coords(c);
                        within(d, a)
                    })
                    .count();
                let (bed, singles) = furniture(site, &shape);
                let furnished = usize::from(bed.is_some()) + singles.len();
                let key = (filled + 2 * furnished, -(a0 + a1).abs() - (deep - SPAN).abs());
                if best.as_ref().is_none_or(|(k, _, _)| key > *k) {
                    best = Some((key, grown, (d1, a0, a1)));
                }
            }
        }
        let (_, mut grown, (mut d1, mut a0, mut a1)) = best?;
        let mut shape_name = "rectangle";
        if grown.len() < MIN_GAIN.min(budget) {
            // The hillside leaves no rectangle. Take what fits, keeping the
            // floor compact by filling in beside two neighbours first.
            shape_name = "fitted";
            (d1, a0, a1) = (front, 0, 0);
            grown.clear();
            let mut shape = floor.clone();
            while grown.len() < budget {
                let next = shape
                    .iter()
                    .flat_map(|&c| beside(c))
                    .filter(|c| !shape.contains(c) && fits(*c))
                    .min_by_key(|&c| {
                        let (d, _, a) = site.local_coords(c);
                        let touching = beside(c).into_iter().filter(|q| shape.contains(q)).count();
                        (std::cmp::Reverse(touching), d - front + a.abs(), c)
                    });
                let Some(next) = next else { break };
                shape.insert(next);
                grown.push(next);
            }
        }

        let mut shape = floor.clone();
        shape.extend(grown.iter().copied());
        if shape_name == "fitted" {
            for &c in &shape {
                let (d, _, a) = site.local_coords(c);
                (d1, a0, a1) = (d1.max(d), a0.min(a), a1.max(a));
            }
        }
        let mut space = room.clone();
        let mut cells = Vec::new();
        for &c in &grown {
            for q in [up(c, 1), c] {
                if space.insert(q) {
                    cells.push(q);
                }
            }
            let top = up(c, 2);
            if diggable(top) && guard.refusal(top, |n| space.contains(&n)).is_none() {
                space.insert(top);
                cells.push(top);
            }
        }
        // Headroom over the floor we had. A fourth layer needs two solid
        // layers left above it and stays off the walls.
        let mut order: Vec<Cell> = shape.iter().copied().collect();
        order.sort_by_key(|&c| {
            let (d, _, a) = site.local_coords(c);
            (d, a)
        });
        for &c in &order {
            let top = up(c, 2);
            if !space.contains(&top)
                && diggable(top)
                && guard.refusal(top, |n| space.contains(&n)).is_none()
            {
                space.insert(top);
                cells.push(top);
            }
        }
        for &c in &order {
            let top = up(c, 3);
            if space.contains(&up(c, 2))
                && !space.contains(&top)
                && beside(c).into_iter().all(|q| shape.contains(&q))
                && diggable(top)
                && view.natural(up(c, 4))
                && view.natural(up(c, 5))
                && guard.refusal(top, |n| space.contains(&n)).is_none()
            {
                space.insert(top);
                cells.push(top);
            }
        }
        let (bed, singles) = furniture(site, &shape);
        let detail = json!({
            "mouth": site.mouth, "shape": shape_name,
            "depth": [front, d1], "across": [a0, a1],
            "floor_before": floor.len(), "floor_after": shape.len(),
            "new_floor": grown, "cells": cells.len(),
            "bed": bed, "chest": singles.first(), "table": singles.get(1),
        });
        let plan = Plan {
            cells,
            own_shell: guard.own_shell,
            foreign: guard.foreign,
        };
        if log {
            self.night_event("night_work_planned", "home", feet, detail);
        }
        Some(plan)
    }

    /// One tick of digging inside our sealed room. False hands the tick back
    /// to the doorway owner's hold.
    pub(in crate::play::gear) fn home_night_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.survival.night_work.cut = None;
        if self.home_adopted || !self.in_closed_refuge || !self.dark {
            return false;
        }
        let Some(mouth) = self
            .shelter
            .as_ref()
            .filter(|s| !s.cavity.is_empty() && s.dimension == stream.current_dimension())
            .map(|s| s.mouth)
        else {
            return false;
        };
        let mut work = match self.survival.night_work.home.take() {
            Some(work) if work.mouth == mouth => work,
            _ => HomeWork {
                mouth,
                since: now,
                health: self.health_fraction,
                plan: None,
                replan_at: now,
                job: None,
                pickup: None,
                failed: Vec::new(),
                picked: 0,
                opened: 0,
                stopped: None,
                rest: None,
                returning: None,
                logged: "",
                planned: false,
            },
        };
        let view = View::new(stream, collisions);
        let busy = self.home_night_tick(&mut work, &view, player, feet, now);
        self.survival.night_work.home = Some(work);
        busy
    }

    fn stop_home_work(
        &mut self,
        work: &mut HomeWork,
        reason: &'static str,
        feet: [f32; 3],
        now: Duration,
    ) {
        work.stopped = Some(reason);
        work.job = None;
        work.pickup = None;
        if matches!(reason, "mob_inside" | "damage") {
            work.rest = None;
            work.returning = None;
        } else if work.rest.is_some() {
            work.returning = Some(now);
        }
        self.night_event(
            "night_work_stopped",
            "home",
            feet,
            json!({"reason": reason, "opened": work.opened}),
        );
    }

    fn idle_home_work(&mut self, work: &mut HomeWork, reason: &'static str, feet: [f32; 3], now: Duration) {
        work.plan = None;
        work.job = None;
        work.replan_at = now + RECHECK;
        if work.rest.is_some() && work.returning.is_none() {
            work.returning = Some(now);
        }
        if work.logged != reason {
            work.logged = reason;
            self.night_event(
                "night_work_idle",
                "home",
                feet,
                json!({"reason": reason, "opened": work.opened}),
            );
        }
    }

    fn home_night_tick(
        &mut self,
        work: &mut HomeWork,
        view: &View<'_>,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let (stream, collisions) = (view.stream, view.collisions);
        let hurt = self.hurt_since(work.since, &mut work.health);
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let mouth = site.mouth;
        let mut room = site.enclosed();
        room.remove(&mouth);
        room.remove(&up(mouth, 1));
        let here = floor_cell(feet);
        let grounded = here[1] == mouth[1] && (feet[1] - mouth[1] as f32).abs() < 0.2;

        if work.stopped.is_none() {
            if self.hostile_in_room(site) || intruder(stream, &room) {
                self.stop_home_work(work, "mob_inside", feet, now);
                return false;
            }
            if hurt {
                self.stop_home_work(work, "damage", feet, now);
                return false;
            }
            if self.after_dawn {
                if work.opened == 0 && work.job.is_none() {
                    work.stopped = Some("dawn");
                } else {
                    self.stop_home_work(work, "dawn", feet, now);
                }
            } else if work.failed.len() >= MAX_FAILURES {
                self.stop_home_work(work, "too_many_failures", feet, now);
            }
        } else if work.returning.is_some() && (hurt || intruder(stream, &room)) {
            work.returning = None;
            work.rest = None;
        }

        if self.night_yields(view, feet, now) {
            if let Some(job) = work.job.as_mut() {
                job.since = now;
            }
            return false;
        }

        if let Some(since) = work.returning {
            let Some(site) = self.shelter.as_ref() else {
                return false;
            };
            let reach = site.indoor_reach(view, here);
            let step = work
                .rest
                .filter(|&r| r != here && now.saturating_sub(since) < WALK_LIMIT)
                .and_then(|r| reach.iter().find(|(c, _)| *c == r))
                .map(|(_, first)| *first);
            if let Some(step) = step {
                self.night_walk(step, now);
                return true;
            }
            work.returning = None;
            work.rest = None;
            return false;
        }
        if work.stopped.is_some() || now.saturating_sub(work.since) < SETTLE || !grounded {
            return false;
        }
        if self.near_player_attacker(16.).is_some() {
            return false;
        }

        if let Some((cell, at)) = work.pickup {
            let spot = [cell[0], mouth[1], cell[2]];
            if now.saturating_sub(at) < PICKUP
                && horizontal_dist(feet, cell_center(spot)) > 0.9
                && let Some(site) = self.shelter.as_ref()
            {
                let reach = site.indoor_reach(view, here);
                let near = |c: Cell| (c[0] - spot[0]).abs() + (c[2] - spot[2]).abs();
                if let Some(&(c, first)) = reach.iter().min_by_key(|(c, _)| near(*c))
                    && near(c) < near(here)
                {
                    self.night_walk(first, now);
                    return true;
                }
            }
            work.pickup = None;
        }

        if work.plan.is_none() {
            if now < work.replan_at {
                return false;
            }
            let Some(site) = self.shelter.as_ref() else {
                return false;
            };
            if !site.intact_shell(stream, collisions) {
                self.idle_home_work(work, "shell_not_intact", feet, now);
                return false;
            }
            // An unfinished room 0 belongs to its own excavation.
            if self.room_needs_digging(stream, collisions) {
                self.idle_home_work(work, "room_unfinished", feet, now);
                return false;
            }
            if work.logged == "plan_done" {
                work.replan_at = now + RECHECK;
                return false;
            }
            match self.plan_night_work(view, feet, !work.planned) {
                Some(plan) => {
                    work.planned = true;
                    work.plan = Some(plan);
                }
                None => {
                    self.idle_home_work(work, "no_room_layout", feet, now);
                    return false;
                }
            }
        }

        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let Some(plan) = work.plan.take() else {
            return false;
        };
        let guard = Guard {
            view,
            own_shell: plan.own_shell.clone(),
            foreign: plan.foreign.clone(),
            monument: self.monument_cells(),
        };
        let can_pick = work.picked < PICK_BUDGET && pickaxe(player).is_some();
        let no_pick = if work.picked >= PICK_BUDGET { "pickaxe_budget" } else { "no_pickaxe" };
        let usable = |c: Cell| -> Result<&'static str, &'static str> {
            let id = view.id(c).ok_or("unloaded")?;
            let (drop, hard) = yield_of(id).ok_or("not_diggable")?;
            if hard && !can_pick {
                return Err(no_pick);
            }
            if !has_room_for(player, drop) {
                return Err("inventory_full");
            }
            if !FACES.iter().any(|&f| room.contains(&add(c, f)) && view.air(add(c, f))) {
                return Err("not_exposed");
            }
            if let Some(reason) = guard.refusal(c, |n| room.contains(&n)) {
                return Err(reason);
            }
            // Don't open half a column that can't be finished.
            let h = c[1] - mouth[1];
            if h < 2 {
                let other = [c[0], mouth[1] + 1 - h, c[2]];
                if !room.contains(&other) {
                    let (_, other_hard) = view.id(other).and_then(yield_of).ok_or("not_diggable")?;
                    if other_hard && (!can_pick || (hard && work.picked + 1 >= PICK_BUDGET)) {
                        return Err(if can_pick { "pickaxe_budget" } else { no_pick });
                    }
                    if let Some(reason) =
                        guard.refusal(other, |n| n == c || room.contains(&n))
                    {
                        return Err(reason);
                    }
                }
            }
            Ok(drop)
        };

        let mut dropped: Option<(Cell, &'static str)> = None;
        if let Some(job) = work.job.as_ref() {
            let limit = if job.cutting { CUT_LIMIT } else { WALK_LIMIT };
            if let Err(reason) = usable(job.cell) {
                dropped = Some((job.cell, reason));
            } else if now.saturating_sub(job.since) >= limit {
                dropped = Some((job.cell, if job.cutting { "cut_timeout" } else { "walk_timeout" }));
            }
            if let Some((cell, reason)) = dropped {
                work.job = None;
                if reason.ends_with("timeout") {
                    work.failed.push(cell);
                }
            }
        }

        let reach = site.indoor_reach(view, here);
        let mut waiting = "plan_done";
        if work.job.is_none() {
            for &c in &plan.cells {
                if room.contains(&c) || work.failed.contains(&c) {
                    continue;
                }
                if let Err(reason) = usable(c) {
                    if reason != "not_exposed" && (waiting == "plan_done" || waiting == "not_diggable") {
                        waiting = reason;
                    }
                    continue;
                }
                let block = view.id(c).unwrap_or_default().to_owned();
                let close_by = horizontal_dist(feet, cell_center(c)) <= 1.8;
                if close_by && view.sees(feet, c, REACH) {
                    work.job = Some(Job { cell: c, block, stance: None, since: now, cutting: true, lost: 0 });
                    break;
                }
                let mut stances: Vec<Cell> = reach
                    .iter()
                    .map(|(s, _)| *s)
                    .filter(|&s| gap(s, [c[0], s[1], c[2]]) <= 2)
                    .collect();
                stances.sort_by_key(|s| (s[0] - c[0]).abs() + (s[2] - c[2]).abs());
                if let Some(s) = stances
                    .into_iter()
                    .find(|&s| view.sees(cell_center(s), c, PLAN_REACH))
                {
                    work.job = Some(Job { cell: c, block, stance: Some(s), since: now, cutting: false, lost: 0 });
                    break;
                }
                if waiting == "plan_done" {
                    waiting = "no_stance";
                }
            }
        }
        // Builds placed since the plan was made count too.
        if let Some(cell) = work.job.as_ref().map(|j| j.cell)
            && foreign_near(view, cell, &guard.own_shell, &room, &self.camp.owned)
        {
            work.job = None;
            work.failed.push(cell);
            dropped = Some((cell, "other_build"));
        }
        work.plan = Some(plan);
        if let Some((cell, reason)) = dropped {
            self.night_event(
                "night_work_skipped",
                "home",
                feet,
                json!({"cell": cell, "reason": reason}),
            );
        }
        let Some(job) = work.job.as_mut() else {
            self.idle_home_work(work, waiting, feet, now);
            return false;
        };
        work.logged = "";
        work.rest.get_or_insert(here);
        let cell = job.cell;

        if !job.cutting {
            let stance = job.stance.unwrap_or(here);
            if here == stance && view.sees(feet, cell, REACH) {
                job.cutting = true;
                job.since = now;
            } else {
                let step = reach.iter().find(|(c, _)| *c == stance).map(|(_, f)| *f);
                let Some(step) = step else {
                    work.failed.push(cell);
                    work.job = None;
                    return false;
                };
                self.night_walk(step, now);
                return true;
            }
        } else if !view.sees(feet, cell, INTERACTION_DISTANCE) {
            job.lost += 1;
            if job.lost > 3 || job.stance.is_none() {
                work.failed.push(cell);
                work.job = None;
            } else {
                job.cutting = false;
                job.since = now;
            }
            self.night_still();
            self.night_hold(DIGGING, now);
            return true;
        }

        let hard = yield_of(&job.block).is_some_and(|(_, hard)| hard);
        let block = job.block.clone();
        self.night_still();
        if self.night_tool(view, player, hard) {
            self.mine = Some(cell);
            self.mine_exact = true;
            self.survival.night_work.cut = Some(cell);
            let issued = &mut self.survival.night_work.issued;
            issued.retain(|(_, c, _, _)| *c != cell);
            issued.push((mouth, cell, block, now));
        }
        self.night_hold(DIGGING, now);
        true
    }

    /// Whether `c` is a cell this work opened beside the sealed pocket.
    pub(in crate::play::gear) fn pocket_work_cell(&self, c: Cell) -> bool {
        self.dig_pocket_step == 6
            && self
                .survival
                .night_work
                .pocket
                .as_ref()
                .is_some_and(|w| w.cells.len() > 2 && w.cells.contains(&c))
    }

    /// The column a widened pocket is judged from, should the player drift
    /// into a cell cut beside it.
    pub(in crate::play::gear) fn pocket_work_base(&self, base: Cell) -> Cell {
        match self.survival.night_work.pocket.as_ref() {
            Some(w) if self.pocket_work_cell(base) => w.base,
            _ => base,
        }
    }

    /// Whether a pocket widened by this work is still closed all around.
    pub(in crate::play::gear) fn pocket_work_closed(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: Cell,
    ) -> bool {
        let Some(work) = self.survival.night_work.pocket.as_ref() else {
            return false;
        };
        self.pocket_work_cell(base) && pocket_closed(stream, collisions, work)
    }

    /// One tick of cutting stone beside the sealed pocket at `base`. The
    /// player stays in its column under the roof.
    pub(in crate::play::gear) fn pocket_night_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        base: Cell,
        now: Duration,
    ) -> bool {
        if !self.dark || !self.hide_sealed {
            return false;
        }
        let mut work = match self.survival.night_work.pocket.take() {
            Some(work) if work.base == base => work,
            _ => PocketWork {
                base,
                since: now,
                health: self.health_fraction,
                cells: HashSet::from([base, up(base, 1)]),
                job: None,
                failed: Vec::new(),
                opened: 0,
                stopped: false,
            },
        };
        let busy = self.pocket_night_tick(&mut work, stream, collisions, player, feet, now);
        self.survival.night_work.pocket = Some(work);
        busy
    }

    fn pocket_night_tick(
        &mut self,
        work: &mut PocketWork,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let id = |c: Cell| terrain::identifier(stream, collisions, c);
        if let Some(job) = work.job.as_ref()
            && id(job.cell) == Some(AIR)
        {
            work.opened += 1;
            let detail = json!({"cell": job.cell, "block": job.block, "opened": work.opened});
            self.remember_cut(job.cell);
            work.job = None;
            self.night_event("night_work_cut", "pocket", feet, detail);
        }
        if floor_cell(feet) != work.base && work.cells.len() > 2 {
            self.night_walk(work.base, now);
            return true;
        }
        if work.stopped {
            return false;
        }
        let hurt = self.hurt_since(work.since, &mut work.health);
        let cobble = count(player, |b| {
            matches!(b, "minecraft:cobblestone" | "minecraft:cobbled_deepslate")
        });
        let stop = if hurt {
            Some("damage")
        } else if intruder(stream, &work.cells) {
            Some("mob_inside")
        } else if !pocket_closed(stream, collisions, work) {
            Some("shell_open")
        } else if self.after_dawn {
            Some("dawn")
        } else if cobble >= POCKET_COBBLE {
            Some("enough_cobblestone")
        } else {
            None
        };
        if let Some(reason) = stop {
            work.stopped = true;
            work.job = None;
            self.night_event(
                "night_work_stopped",
                "pocket",
                feet,
                json!({"reason": reason, "opened": work.opened, "cobblestone": cobble}),
            );
            return false;
        }
        if now.saturating_sub(work.since) < SETTLE
            || pickaxe(player).is_none()
            || self.nearest_remote_player(stream, feet, 64.).is_some()
        {
            return false;
        }
        let view = View::new(stream, collisions);
        if self.night_yields(&view, feet, now) {
            if let Some(job) = work.job.as_mut() {
                job.since = now;
            }
            return false;
        }
        let own = self.own_structure_cells(stream.current_dimension());
        let guard = Guard {
            view: &view,
            own_shell: HashSet::new(),
            foreign: Vec::new(),
            monument: self.monument_cells(),
        };
        let usable = |c: Cell, cells: &HashSet<Cell>| {
            matches!(id(c), Some("minecraft:stone" | "minecraft:deepslate"))
                && id(c)
                    .and_then(yield_of)
                    .is_some_and(|(drop, _)| has_room_for(player, drop))
                && guard.refusal(c, |n| cells.contains(&n)).is_none()
                && terrain::first_constructed(stream, collisions, c, &own).is_none()
        };
        if let Some(job) = work.job.as_ref() {
            let late = now.saturating_sub(job.since) >= CUT_LIMIT;
            if late || !usable(job.cell, &work.cells) {
                let cell = job.cell;
                work.failed.push(cell);
                work.job = None;
                let reason = if late { "cut_timeout" } else { "check_failed" };
                self.night_event(
                    "night_work_skipped",
                    "pocket",
                    feet,
                    json!({"cell": cell, "reason": reason}),
                );
            }
        }
        if work.job.is_none() {
            let sides = beside(work.base);
            // The dawn exit climbs out over one of these, so one stays.
            let stair = sides.into_iter().find(|&c| {
                !work.cells.contains(&c)
                    && view.natural(c)
                    && [up(c, 1), up(c, 2)]
                        .into_iter()
                        .all(|q| view.air(q) || view.natural(q))
            });
            let next = sides
                .into_iter()
                .map(|c| up(c, 1))
                .chain(sides.into_iter().filter(|&c| stair.is_some_and(|s| s != c)))
                .find(|&c| {
                    !work.failed.contains(&c)
                        && usable(c, &work.cells)
                        && view.sees(feet, c, REACH)
                });
            let Some(cell) = next else {
                work.stopped = true;
                self.night_event(
                    "night_work_stopped",
                    "pocket",
                    feet,
                    json!({"reason": "no_safe_stone", "opened": work.opened, "cobblestone": cobble}),
                );
                return false;
            };
            work.cells.insert(cell);
            work.job = Some(Job {
                cell,
                block: id(cell).unwrap_or_default().to_owned(),
                stance: None,
                since: now,
                cutting: true,
                lost: 0,
            });
        }
        let Some(cell) = work.job.as_ref().map(|j| j.cell) else {
            return false;
        };
        self.night_still();
        if self.night_tool(&view, player, true) {
            self.mine = Some(cell);
            self.mine_exact = true;
        }
        self.night_hold(POCKET_DIGGING, now);
        true
    }

    /// Where a camp fixture planned at `planned` goes. A fixture of ours
    /// already in the room is kept, and a spot outside an uneven room moves
    /// to the nearest free floor cell.
    pub(in crate::play::gear) fn camp_fixture_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        planned: Cell,
        kind: &str,
        taken: &[Cell],
    ) -> Cell {
        let Some(site) = self.shelter.as_ref().filter(|_| !self.home_adopted) else {
            return planned;
        };
        let id = |c: Cell| terrain::identifier(stream, collisions, c);
        let held = |c: Cell| {
            id(c).is_some_and(|a| {
                a == kind || (kind == "minecraft:furnace" && a == "minecraft:lit_furnace")
            })
        };
        if let Some((c, _)) = self.camp.owned.iter().find(|(c, k)| {
            k == kind && !taken.contains(c) && site.cavity.contains(c) && held(*c)
        }) {
            return *c;
        }
        if site.cavity.contains(&planned) && !taken.contains(&planned) {
            return planned;
        }
        let Some((_, floor)) = site.room_floor() else {
            return planned;
        };
        floor
            .into_iter()
            .filter(|&c| {
                site.local_coords(c).2 != 0
                    && !taken.contains(&c)
                    && id(c) == Some(AIR)
                    && id(up(c, 1)) == Some(AIR)
                    && !self.closes_home_passage(stream, collisions, &[c])
            })
            .min_by_key(|&c| ((c[0] - planned[0]).abs() + (c[2] - planned[2]).abs(), c))
            .unwrap_or(planned)
    }

    /// Where the camp's bed belongs. A bed already in the room is kept, and
    /// a spot with no room for both halves moves to one that has it.
    pub(in crate::play::gear) fn camp_bed_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        planned: Cell,
    ) -> Cell {
        let Some(site) = self.shelter.as_ref().filter(|_| !self.home_adopted) else {
            return planned;
        };
        let id = |c: Cell| terrain::identifier(stream, collisions, c);
        let bed = |c: Cell| id(c) == Some("minecraft:bed") && beside(c).into_iter().any(|q| id(q) == Some("minecraft:bed"));
        if bed(planned) {
            return planned;
        }
        if let Some((c, _)) = self
            .camp
            .owned
            .iter()
            .find(|(c, k)| k == "minecraft:bed" && site.cavity.contains(c) && bed(*c))
        {
            return *c;
        }
        let fits = |c: Cell| {
            site.cavity.contains(&c)
                && id(c) == Some(AIR)
                && beside(c)
                    .into_iter()
                    .any(|q| site.cavity.contains(&q) && id(q) == Some(AIR))
        };
        if site.cavity.is_empty() || fits(planned) {
            return planned;
        }
        let Some((_, floor)) = site.room_floor() else {
            return planned;
        };
        let free: HashSet<Cell> = floor.into_iter().filter(|&c| id(c) == Some(AIR)).collect();
        match furniture(site, &free).0 {
            Some([c, q]) if !self.closes_home_passage(stream, collisions, &[c, q]) => c,
            _ => planned,
        }
    }
}

/// Whether another player's constructed block stands near `c`.
fn foreign_near(
    view: &View<'_>,
    c: Cell,
    own_shell: &HashSet<Cell>,
    room: &HashSet<Cell>,
    owned: &[(Cell, String)],
) -> bool {
    let r = -BUILD_GAP..=BUILD_GAP;
    r.clone().any(|x| {
        r.clone().any(|y| {
            r.clone().any(|z| {
                let q = add(c, [x, y, z]);
                view.id(q).is_some_and(terrain::is_constructed)
                    && !own_shell.contains(&q)
                    && !room.contains(&q)
                    && !owned.iter().any(|(o, _)| *o == q)
            })
        })
    })
}

/// Whether every face around the pocket's cells is solid. The original
/// walls are judged as the pocket owner judges them.
fn pocket_closed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    work: &PocketWork,
) -> bool {
    work.cells.iter().all(|&c| {
        let original = c == work.base || c == up(work.base, 1);
        FACES.iter().all(|&f| {
            let q = add(c, f);
            work.cells.contains(&q)
                || terrain::identifier(stream, collisions, q).is_some_and(|id| {
                    if original {
                        super::super::survival::pocket_solid_id(id)
                    } else {
                        terrain::shelter_shell_solid(id)
                    }
                })
        })
    })
}
