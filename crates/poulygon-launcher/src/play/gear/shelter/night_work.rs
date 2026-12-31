//! Useful work while the player waits inside a verified sealed hold.
//!
//! One owner covers our closed room at night, the same room while hiding
//! from an attack by day, and a sealed night pocket. Each tick it takes the
//! first useful thing in this order: defend the shell, craft from what is
//! carried, build the next blueprint stage, then mine stone and ore in a
//! bounded space. Damage, a mob inside or a broken seal stops it at once.

mod blueprint;
mod craft;
mod home;
mod pocket;

pub(super) use blueprint::{drawn_blueprint, outside_fill};

use super::super::crafting::table::{
    can_interact_block, cell_center, horizontal_dist, is_interactive_ground,
};
use super::super::repair::player_intersects_cell;
use super::super::{INTERACTION_DISTANCE, Objective, close, tool_tier};
use super::{Gear, ROOM_DEPTH, Shelter, count, door, equip, inventory_snapshot, items};
use super::{select_tool, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

const AIR: &str = "minecraft:air";
const TABLE: &str = "minecraft:crafting_table";
const FACES: [[i32; 3]; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 0, 1],
    [0, 0, -1],
    [0, 1, 0],
    [0, -1, 0],
];
/// Offset from a cell to its support, and the face of that support.
const SUPPORTS: [([i32; 3], u8); 6] = [
    ([0, -1, 0], 1),
    ([1, 0, 0], 4),
    ([-1, 0, 0], 5),
    ([0, 0, 1], 2),
    ([0, 0, -1], 3),
    ([0, 1, 0], 0),
];
/// Distance kept from another player's constructed blocks.
const BUILD_GAP: i32 = 2;
const SETTLE: Duration = Duration::from_secs(3);
const CUT_LIMIT: Duration = Duration::from_secs(15);
const PLACE_LIMIT: Duration = Duration::from_secs(6);
const WALK_LIMIT: Duration = Duration::from_secs(12);
const PICKUP: Duration = Duration::from_millis(1500);
const RECHECK: Duration = Duration::from_secs(15);
const LATE_CONFIRM: Duration = Duration::from_secs(10);
/// A hold that hasn't called in for this long is over.
const HOLD_GAP: Duration = Duration::from_secs(6);
/// Longest a chosen sealed-work decision runs before it reports back.
const CHOICE_SPAN: Duration = Duration::from_secs(90);
const MAX_FAILURES: usize = 5;
const REACH: f32 = INTERACTION_DISTANCE - 0.1;
const PLAN_REACH: f32 = INTERACTION_DISTANCE - 0.5;

const ORDER: [&str; 4] = ["defend", "craft", "build", "mine"];
/// Room 0 stays on a one-block shell. A later home keeps two.
const ROOM0_MOUTH: Cell = [-109, 73, -79];
const WORKING: &str = "Sealed work: using the time inside our cover";
const WALKING: &str = "Sealed work: walking inside our cover";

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

fn steps(a: Cell, b: Cell) -> i32 {
    (0..3).map(|i| (a[i] - b[i]).abs()).sum()
}

/// What breaking `id` drops and the pickaxe tier it needs, 0 for none.
fn yield_of(id: &str) -> Option<(&'static str, u8)> {
    let ore = id.strip_prefix("minecraft:deepslate_").unwrap_or(id);
    let ore = ore.strip_prefix("minecraft:").unwrap_or(ore);
    if ore.ends_with("_ore") {
        return Some(match ore {
            "coal_ore" => ("minecraft:coal", 1),
            "iron_ore" => ("minecraft:raw_iron", 3),
            "copper_ore" => ("minecraft:raw_copper", 3),
            "lapis_ore" => ("minecraft:lapis_lazuli", 3),
            "gold_ore" => ("minecraft:raw_gold", 4),
            "redstone_ore" | "lit_redstone_ore" => ("minecraft:redstone", 4),
            "diamond_ore" => ("minecraft:diamond", 4),
            "emerald_ore" => ("minecraft:emerald", 4),
            _ => return None,
        });
    }
    Some(match id {
        "minecraft:dirt" | "minecraft:grass_block" | "minecraft:grass" | "minecraft:podzol" => {
            ("minecraft:dirt", 0)
        }
        "minecraft:coarse_dirt" => ("minecraft:coarse_dirt", 0),
        "minecraft:rooted_dirt" => ("minecraft:rooted_dirt", 0),
        "minecraft:stone" => ("minecraft:cobblestone", 1),
        "minecraft:deepslate" => ("minecraft:cobbled_deepslate", 1),
        "minecraft:granite" => ("minecraft:granite", 1),
        "minecraft:diorite" => ("minecraft:diorite", 1),
        "minecraft:andesite" => ("minecraft:andesite", 1),
        "minecraft:tuff" => ("minecraft:tuff", 1),
        _ => return None,
    })
}

fn is_ore(id: &str) -> bool {
    id.ends_with("_ore") && yield_of(id).is_some()
}

fn is_soil(id: &str) -> bool {
    yield_of(id).is_some_and(|(_, tier)| tier == 0)
}

fn is_cobble(id: &str) -> bool {
    matches!(id, "minecraft:cobblestone" | "minecraft:cobbled_deepslate")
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

/// The best pickaxe carried, as slot and tier.
fn pickaxe(player: &PlayerState) -> Option<(u8, u8)> {
    items(player)
        .filter(|(_, id, _)| id.ends_with("_pickaxe"))
        .max_by_key(|(slot, id, _)| (tool_tier(id), *slot < protocol::HOTBAR_SLOT_COUNT))
        .map(|(slot, id, _)| (slot, tool_tier(id)))
}

fn pick_tier(player: &PlayerState) -> u8 {
    pickaxe(player).map_or(0, |(_, tier)| tier)
}

impl Gear {
    /// Shell thickness kept between a cut and the outside. Room 0 keeps one
    /// block. Any other home keeps two.
    pub(in crate::play::gear) fn shell_keep_thick(&self) -> i32 {
        match self.shelter.as_ref() {
            Some(site) if site.mouth != ROOM0_MOUTH => 2,
            _ => 1,
        }
    }
}

/// Cuts one hold may spend on a pickaxe, so it lasts past the hold.
fn pick_budget(tier: u8) -> u32 {
    match tier {
        0 => 0,
        1 | 2 => 36,
        3 => 70,
        _ => 120,
    }
}

fn slot_of(player: &PlayerState, wanted: &str) -> Option<u8> {
    items(player)
        .find(|(_, id, n)| *n > 0 && *id == wanted)
        .map(|(slot, _, _)| slot)
}

/// Whether a hostile or another player stands in one of `cells`.
fn intruder(stream: &WorldStream, cells: &HashSet<Cell>) -> bool {
    let local = stream.local_player_runtime_id();
    stream.authority().remote_actors().any(|actor| {
        let threat = match &actor.kind {
            protocol::ActorKind::Player { .. } => actor.runtime_id != local && !actor.life().dead,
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

fn inventory_change(before: &BTreeMap<String, u32>, player: &PlayerState) -> BTreeMap<String, i64> {
    let after = inventory_snapshot(player);
    let mut change = BTreeMap::new();
    for id in before.keys().chain(after.keys()) {
        let d = i64::from(after.get(id).copied().unwrap_or(0))
            - i64::from(before.get(id).copied().unwrap_or(0));
        if d != 0 {
            change.insert(id.clone(), d);
        }
    }
    change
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

    fn solid(&self, c: Cell) -> bool {
        self.id(c).is_some_and(terrain::shelter_shell_solid)
    }

    fn ray(&self, feet: [f32; 3], aim: [f32; 3], reach: f32) -> Option<(Cell, u8)> {
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let delta = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into()) - eye;
        let dist = delta.length_squared().sqrt();
        if dist <= 0.01 || dist > f64::from(reach) {
            return None;
        }
        self.world
            .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
            .ok()
            .flatten()
            .map(|hit| (hit.block_pos, hit.face))
    }

    /// The same aim points the drive tries.
    fn sees(&self, feet: [f32; 3], c: Cell, reach: f32) -> bool {
        std::iter::once(c.map(|v| v as f32 + 0.5))
            .chain((0..6u8).map(|face| terrain::face_center(c, face)))
            .any(|aim| self.ray(feet, aim, reach).is_some_and(|(hit, _)| hit == c))
    }

    /// A support face that puts a block into `c`. `floor_only` keeps to the
    /// top of the block below, as doors and fixtures need.
    fn support(&self, feet: [f32; 3], c: Cell, reach: f32, floor_only: bool) -> Option<(Cell, u8)> {
        if player_intersects_cell(feet, c) {
            return None;
        }
        SUPPORTS
            .into_iter()
            .take(if floor_only { 1 } else { 6 })
            .map(|(d, face)| (add(c, d), face))
            .find(|&(s, face)| {
                self.id(s)
                    .is_some_and(|id| terrain::shelter_shell_solid(id) && !is_interactive_ground(id))
                    && self.ray(feet, terrain::face_center(s, face), reach) == Some((s, face))
            })
    }

    /// Whether the drive can click the door at `c` from `feet`.
    fn reaches_door(&self, feet: [f32; 3], c: Cell) -> bool {
        let aim = terrain::block_center(&self.world, c);
        self.ray(feet, aim, REACH).is_some_and(|(hit, _)| hit == c || hit == up(c, 1))
    }

    fn usable(&self, feet: [f32; 3], c: Cell) -> bool {
        can_interact_block(self.stream, self.collisions, feet, c)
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
    /// Solid blocks that must stay between the cut and outside air, water or lava.
    thick: i32,
}

impl Guard<'_, '_> {
    /// Why opening `c` could breach the enclosure. `inside` names cells that
    /// belong to the space already or open together with `c`.
    fn refusal(&self, c: Cell, inside: impl Fn(Cell) -> bool) -> Option<&'static str> {
        if self.view.id(up(c, 1)).is_some_and(falls) {
            return Some("loose_block_overhead");
        }
        let thick = self.thick.max(1);
        for face in FACES {
            let mut q = add(c, face);
            if inside(q) {
                continue;
            }
            for step in 0..thick {
                if step > 0 {
                    q = add(q, face);
                    if inside(q) {
                        break;
                    }
                }
                let Some(id) = self.view.id(q) else {
                    return Some("unloaded");
                };
                if id.contains("water") {
                    return Some("water");
                }
                if id.contains("lava") {
                    return Some("lava");
                }
                let solid = if step == 0 {
                    terrain::natural_solid(id)
                        || (self.own_shell.contains(&q) && terrain::shelter_shell_solid(id))
                } else {
                    terrain::shelter_shell_solid(id)
                };
                if solid {
                    continue;
                }
                return Some(if terrain::is_constructed(id) {
                    "other_build"
                } else {
                    "open_side"
                });
            }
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

/// Whether another player's constructed block stands near `c`.
fn foreign_near(view: &View<'_>, c: Cell, ours: impl Fn(Cell) -> bool) -> bool {
    let r = -BUILD_GAP..=BUILD_GAP;
    r.clone().any(|x| {
        r.clone().any(|y| {
            r.clone().any(|z| {
                let q = add(c, [x, y, z]);
                view.id(q).is_some_and(terrain::is_constructed) && !ours(q)
            })
        })
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Act {
    /// Open a cell that joins the enclosed space.
    Carve,
    /// Take out a shell cell that gets a stone block right after.
    Strip,
    /// Put a block into an empty cell.
    Place,
    /// Toggle the inner door.
    Toggle,
    /// Visit our chest.
    Bank,
}

#[derive(Clone)]
struct Job {
    act: Act,
    cell: Cell,
    /// Block to cut, or item to place.
    block: String,
    /// Entry of `ORDER` this job serves.
    task: &'static str,
    /// Blueprint role of the cell.
    role: String,
    stance: Option<Cell>,
    since: Duration,
    working: bool,
    sent: bool,
}

impl Job {
    fn new(act: Act, cell: Cell, block: &str, task: &'static str, role: &str) -> Self {
        Self {
            act,
            cell,
            block: block.to_owned(),
            task,
            role: role.to_owned(),
            stance: None,
            since: Duration::ZERO,
            working: false,
            sent: false,
        }
    }

    fn floor_only(&self) -> bool {
        matches!(self.role.as_str(), "inner_door" | "table" | "chest" | "furnace" | "torch")
    }

    fn limit(&self) -> Duration {
        match (self.working, self.act) {
            (false, _) => WALK_LIMIT,
            (true, Act::Carve | Act::Strip) => CUT_LIMIT,
            (true, Act::Bank) => Duration::from_secs(20),
            (true, _) => PLACE_LIMIT,
        }
    }
}

/// One stretch of sealed work under a single owner.
struct Session {
    place: &'static str,
    hold: &'static str,
    anchor: Cell,
    since: Duration,
    seen: Duration,
    started: bool,
    health: Option<f32>,
    before: BTreeMap<String, u32>,
    job: Option<Job>,
    craft: Option<craft::Making>,
    craft_failed: Vec<&'static str>,
    failed: Vec<Cell>,
    skipped: HashSet<Cell>,
    done: BTreeMap<&'static str, u32>,
    picked: u32,
    paused: Option<&'static str>,
    stopped: Option<&'static str>,
    idle: &'static str,
    retry_at: Duration,
    // Home only.
    plan: Option<blueprint::Blueprint>,
    stage: Option<usize>,
    holes: Vec<Cell>,
    swap: Option<Cell>,
    own_shell: HashSet<Cell>,
    foreign: Vec<Cell>,
    pickup: Option<(Cell, Duration)>,
    rest: Option<Cell>,
    /// Where the player stood when the hold began.
    stood: Option<[f32; 3]>,
    /// Since when the player has been off the floor.
    adrift: Option<Duration>,
    leaving: Option<Duration>,
    door_shut: bool,
    /// Chest visits made in this hold: 1 took supplies, 2 banked spares.
    banked: u8,
    // Pocket only.
    cells: HashSet<Cell>,
}

impl Session {
    fn new(place: &'static str, hold: &'static str, anchor: Cell, now: Duration) -> Self {
        Self {
            place,
            hold,
            anchor,
            since: now,
            seen: now,
            started: false,
            health: None,
            before: BTreeMap::new(),
            job: None,
            craft: None,
            craft_failed: Vec::new(),
            failed: Vec::new(),
            skipped: HashSet::new(),
            done: BTreeMap::new(),
            picked: 0,
            paused: None,
            stopped: None,
            idle: "",
            retry_at: now,
            plan: None,
            stage: None,
            holes: Vec::new(),
            swap: None,
            own_shell: HashSet::new(),
            foreign: Vec::new(),
            pickup: None,
            rest: None,
            stood: None,
            adrift: None,
            leaving: None,
            door_shut: false,
            banked: 0,
            cells: HashSet::new(),
        }
    }

    fn progress(&self) -> u32 {
        self.done.values().sum()
    }

    fn count(&mut self, what: &'static str) {
        *self.done.entry(what).or_default() += 1;
        self.idle = "";
    }
}

/// A cut or placement sent at home and not yet seen in the world.
struct Issued {
    mouth: Cell,
    job: Job,
    at: Duration,
}

#[derive(Default)]
pub(in crate::play::gear) struct NightWork {
    session: Option<Session>,
    issued: Vec<Issued>,
    /// Last tick this work held, for the gap between brain picks.
    active_at: Option<Duration>,
    cut: Option<Cell>,
    /// Progress when the current chosen decision was taken up.
    chosen: Option<(Duration, u32)>,
    /// No new offer before this, after a hold with nothing to do.
    quiet_until: Duration,
    /// Start of a walk back to the way out, and when it may try again.
    way_out: Option<Duration>,
    way_out_after: Duration,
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
                && !view.air(up(c, -1))
                && !(view.id(c).is_some_and(door)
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

impl Gear {
    fn work_event(&mut self, kind: &str, place: &str, feet: [f32; 3], mut detail: Value) {
        detail["kind"] = json!(kind);
        detail["place"] = json!(place);
        detail["owner"] = json!("sealed_work");
        detail["position"] = json!(feet);
        tracing::info!(kind, place, detail = %detail, "Sealed work");
        self.events.push(detail);
    }

    fn work_still(&mut self) {
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
    }

    fn work_hold(&mut self, what: &str, now: Duration) {
        self.holding_now = true;
        self.door_hands_off = true;
        self.survival.night_work.active_at = Some(now);
        // Same objective as the holds around it, so no recorded job moves.
        self.pursue(Objective::Escape, WORKING);
        self.note(what);
    }

    fn work_walk(&mut self, to: Cell, now: Duration) {
        self.work_still();
        self.goal = Some(cell_center(to));
        self.work_hold(WALKING, now);
    }

    /// Whether sealed work ran a moment ago.
    pub(in crate::play::gear) fn night_work_under_way(&self, now: Duration) -> bool {
        self.in_closed_refuge
            && self
                .survival
                .night_work
                .active_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(2))
    }

    /// Whether sealed work looks after the chest in this hold.
    pub(in crate::play::gear) fn sealed_work_owns_stores(&self, now: Duration) -> bool {
        if !self.in_closed_refuge {
            return false;
        }
        match self.survival.night_work.session.as_ref() {
            Some(s) => s.place == "home" && s.stopped.is_none() && now.saturating_sub(s.seen) <= HOLD_GAP,
            None => {
                self.dark
                    && !self.after_dawn
                    && !self.home_adopted
                    && !self.camp.bed_registered
                    && self.shelter.as_ref().is_some_and(|h| !h.cavity.is_empty())
            }
        }
    }

    /// Whether the player has left its waiting spot for this work.
    pub(in crate::play::gear) fn night_work_away(&self) -> bool {
        self.survival
            .night_work
            .session
            .as_ref()
            .is_some_and(|s| s.rest.is_some() || s.leaving.is_some() || s.door_shut)
    }

    /// Where the player stood when a daytime hold in our room began.
    pub(in crate::play::gear) fn sealed_hold_spot(&self) -> Option<[f32; 3]> {
        self.survival
            .night_work
            .session
            .as_ref()
            .filter(|s| s.place == "home" && s.hold == "attack")
            .and_then(|s| s.stood)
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
            && terrain::identifier(stream, collisions, target)
                .is_some_and(|id| yield_of(id).is_some())
    }

    /// Whether this tick belongs to sealed work. The drive then keeps the
    /// player still or walks it straight to the next indoor cell.
    pub(in crate::play::gear) fn night_work_drives(&self) -> bool {
        self.holding_now && self.objective_reason == WORKING
    }

    fn hurt_since(&self, since: Duration, health: &mut Option<f32>) -> bool {
        let dropped =
            matches!((self.health_fraction, *health), (Some(h), Some(old)) if h < old - 0.001);
        if self.health_fraction.is_some() {
            *health = self.health_fraction;
        }
        dropped
            || self.hurt_at.is_some_and(|at| at >= since)
            || self.last_damage.as_ref().is_some_and(|(_, at)| *at >= since)
    }

    /// Served choices that run from the hold need it idle.
    fn work_yields(&self, s: &Session, view: &View<'_>, feet: [f32; 3], now: Duration) -> Option<&'static str> {
        let active = self.active_decision.as_ref()?;
        match active.choice.as_str() {
            "eat" => Some("served_eat"),
            "fight" => view
                .stream
                .authority()
                .remote_actors()
                .any(|a| {
                    matches!(&a.kind, protocol::ActorKind::Entity { identifier }
                        if identifier.as_ref() == "minecraft:creeper")
                        && horizontal_dist(a.position, feet).hypot(a.position[1] - feet[1]) < 8.
                })
                .then_some("served_fight"),
            "craft" => {
                let wooden = matches!(
                    active.params.get("item").and_then(|v| v.as_str()),
                    Some("minecraft:wooden_sword" | "minecraft:wooden_pickaxe")
                );
                let runs = self.in_closed_refuge
                    && wooden
                    && self
                        .known_crafting_table(view.stream, view.collisions, feet, self.menu_state.home, now)
                        .is_some_and(|t| {
                            self.shelter.as_ref().is_some_and(|h| h.contains(cell_center(t)))
                                && view.usable(feet, t)
                        });
                (runs || (self.waiting_craft.is_some() && s.craft.is_none())).then_some("served_craft")
            }
            _ => None,
        }
    }

    /// Holds the right tool. False while a pickaxe is still on its way.
    fn work_tool(&self, view: &View<'_>, player: &mut PlayerState, tier: u8) -> bool {
        if tier > 0 {
            return pickaxe(player)
                .is_some_and(|(slot, _)| equip(player, slot, view.stream.local_player_runtime_id()));
        }
        close(player);
        select_tool(player, "_shovel");
        true
    }

    fn monument_cells(&self) -> Vec<Cell> {
        self.camp.monument_placements.iter().map(|m| m.position).collect()
    }

    fn begin_work(&mut self, s: &mut Session, player: &PlayerState, feet: [f32; 3]) {
        if s.started {
            return;
        }
        s.started = true;
        s.before = inventory_snapshot(player);
        let chosen = self.sealed_choice().is_some();
        self.work_event(
            "sealed_work_started",
            s.place,
            feet,
            json!({"hold": s.hold, "anchor": s.anchor, "order": ORDER, "chosen": chosen,
                "inventory": s.before}),
        );
    }

    fn drop_job(&mut self, s: &mut Session, player: &mut PlayerState) {
        if s.job.take().is_some_and(|j| j.act == Act::Bank) {
            close(player);
        }
        s.pickup = None;
        if s.craft.take().is_some() {
            self.end_sealed_craft(player);
        }
    }

    fn pause_work(&mut self, s: &mut Session, reason: &'static str, player: &mut PlayerState, feet: [f32; 3]) {
        self.drop_job(s, player);
        if s.started && s.paused != Some(reason) {
            s.paused = Some(reason);
            self.work_event("sealed_work_preempted", s.place, feet,
                json!({"reason": reason, "resumes": true, "done": s.done}));
        }
    }

    fn resume_work(&mut self, s: &mut Session, feet: [f32; 3]) {
        if let Some(reason) = s.paused.take() {
            self.work_event("sealed_work_resumed", s.place, feet, json!({"after": reason}));
        }
    }

    /// Ends the work for the rest of this hold.
    fn stop_work(&mut self, s: &mut Session, reason: &'static str, player: &mut PlayerState, feet: [f32; 3], now: Duration) {
        if s.stopped.is_some() {
            return;
        }
        s.stopped = Some(reason);
        self.drop_job(s, player);
        let danger = matches!(reason, "damage" | "mob_inside" | "seal_broken");
        if danger {
            s.rest = None;
            s.leaving = None;
        } else if s.place == "home" && (s.rest.is_some() || s.door_shut) {
            s.leaving = Some(now);
        }
        // A cover that was never whole isn't news.
        let fresh_gap = reason == "seal_broken" && !s.started && now.saturating_sub(s.since) < SETTLE;
        if s.started || (danger && !fresh_gap) {
            let kind = if danger { "sealed_work_preempted" } else { "sealed_work_ended" };
            let change = if s.started { inventory_change(&s.before, player) } else { BTreeMap::new() };
            self.work_event(kind, s.place, feet, json!({"reason": reason, "resumes": false,
                "hold": s.hold, "done": s.done, "inventory_change": change,
                "seconds": now.saturating_sub(s.since).as_secs()}));
        }
        if reason != "hold_ended" {
            self.survival.night_work.quiet_until = now + Duration::from_secs(60);
        }
        self.finish_sealed_choice(s, player, Some(reason));
    }

    fn idle_work(&mut self, s: &mut Session, reason: &'static str, player: &PlayerState, feet: [f32; 3], now: Duration) {
        s.job = None;
        s.retry_at = now + RECHECK;
        let change = if s.started { inventory_change(&s.before, player) } else { BTreeMap::new() };
        if s.place == "home" && s.rest.is_some() && s.leaving.is_none() {
            s.leaving = Some(now);
        }
        if s.idle != reason {
            s.idle = reason;
            self.work_event("sealed_work_idle", s.place, feet, json!({"reason": reason,
                "done": s.done, "inventory_change": change}));
        }
        self.survival.night_work.quiet_until = now + Duration::from_secs(60);
        self.finish_sealed_choice(s, player, Some(reason));
    }

    fn skip_cell(&mut self, s: &mut Session, cell: Cell, reason: &str, feet: [f32; 3]) {
        if s.skipped.insert(cell) {
            self.work_event("sealed_work_skipped", s.place, feet, json!({"cell": cell, "reason": reason}));
        }
    }

    fn sealed_choice(&self) -> Option<Duration> {
        self.active_decision
            .as_ref()
            .filter(|a| a.params.contains_key("sealed_work"))
            .map(|a| a.started_at)
    }

    /// The menu entry for sealed work while a hold is open and has work.
    pub(in crate::play::gear) fn sealed_work_offer(&self, feet: [f32; 3], now: Duration) -> Option<Value> {
        let state = &self.survival.night_work;
        let s = state.session.as_ref()?;
        if !s.started
            || s.stopped.is_some()
            || s.paused.is_some()
            || !s.idle.is_empty()
            || now < state.quiet_until
            || now.saturating_sub(s.seen) > HOLD_GAP
        {
            return None;
        }
        Some(json!({"id": "sealed_work",
            "reason": "Use the time sealed inside: defend the shell, craft, build the home plan, mine stone",
            "params": {"sealed_work": "default", "order": ORDER, "place": s.place},
            "goal": feet, "active_choice": self.sealed_choice().is_some()}))
    }

    fn track_sealed_choice(&mut self, s: &Session, player: &PlayerState, now: Duration) {
        let Some(at) = self.sealed_choice() else {
            return;
        };
        if self.survival.night_work.chosen.is_none_or(|(c, _)| c != at) {
            self.survival.night_work.chosen = Some((at, s.progress()));
        }
        if s.stopped.is_some() || !s.idle.is_empty() {
            let why = s.stopped.unwrap_or(s.idle);
            self.finish_sealed_choice(s, player, Some(why));
        } else if now.saturating_sub(at) >= CHOICE_SPAN
            || self.active_decision.as_ref().is_some_and(|a| {
                now.saturating_sub(at) + Duration::from_secs(3) >= a.timeout
            })
        {
            self.finish_sealed_choice(s, player, None);
        }
    }

    fn finish_sealed_choice(&mut self, s: &Session, player: &PlayerState, why: Option<&'static str>) {
        let Some(at) = self.sealed_choice() else {
            return;
        };
        let base = self
            .survival
            .night_work
            .chosen
            .take()
            .filter(|(c, _)| *c == at)
            .map_or(s.progress(), |(_, n)| n);
        let made = s.progress().saturating_sub(base);
        self.close_sealed_choice(made > 0, why.unwrap_or("sealed_work_span"), player);
    }

    fn close_sealed_choice(&mut self, ok: bool, why: &str, player: &PlayerState) {
        let Some(mut done) = self.active_decision.take() else {
            return;
        };
        done.succeeded = ok;
        done.failure_reason = (!ok).then(|| why.to_owned());
        let status = if ok { "succeeded" } else { "failed" };
        let record = self.decision_record(&done, status, Some(why.to_owned()), player);
        self.menu_outcomes.push(record);
    }

    /// Closes a chosen sealed-work decision that outlived its hold.
    pub(in crate::play::gear) fn release_sealed_choice(&mut self, player: &mut PlayerState) -> bool {
        if self.sealed_choice().is_none() {
            return false;
        }
        if let Some(s) = self.survival.night_work.session.take() {
            self.finish_sealed_choice(&s, player, Some("hold_ended"));
            self.survival.night_work.session = Some(s);
        } else {
            self.close_sealed_choice(false, "hold_ended", player);
        }
        true
    }

    /// Runs on each tick ahead of the holds. Settles late results and ends
    /// a session whose hold is gone.
    pub(in crate::play::gear) fn settle_night_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.survival.night_work.cut = None;
        self.settle_issued(stream, collisions, feet, now);
        let Some(mut s) = self.survival.night_work.session.take() else {
            return;
        };
        let gone = if s.place == "pocket" {
            (self.dig_pocket_step != 6).then_some(if self.dig_pocket_step == 5 {
                "seal_broken"
            } else if self.dig_pocket_step == 7 {
                "dawn"
            } else {
                "hold_ended"
            })
        } else {
            let sealed = self.shelter.as_ref().is_some_and(|h| {
                h.closed_door(stream, collisions) || h.plugged_doorway(stream, collisions)
            });
            // At dawn the doorway owner opens up on purpose.
            let expected = s.hold == "night" && self.dark && !self.after_dawn;
            if !sealed && expected && s.stopped.is_none() {
                Some("seal_broken")
            } else if now.saturating_sub(s.seen) > HOLD_GAP {
                Some("hold_ended")
            } else {
                None
            }
        };
        match gone {
            Some(reason) => {
                self.stop_work(&mut s, reason, player, feet, now);
                self.finish_sealed_choice(&s, player, Some(reason));
            }
            None => self.survival.night_work.session = Some(s),
        }
    }
}
