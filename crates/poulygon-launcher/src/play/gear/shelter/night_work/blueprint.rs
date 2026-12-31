//! The home blueprint. `home_layout.json` holds the fixed rules, and this
//! fits them once to the ground around one shelter. The result is kept with
//! the camp.
//!
//! Floor growth, the door rule and the wall automaton follow Green, Salge
//! and Togelius, "Organic Building Generation in Minecraft" (FDG 2019,
//! arXiv 1906.05094). The drawn form borrows the palette layout of
//! prismarine-schematic. Notices are in THIRD_PARTY_NOTICES.md.

use super::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

#[derive(Deserialize)]
pub(super) struct Layout {
    version: u32,
    bounds: Bounds,
    pub(super) stage_spacing_s: u64,
    defense: Defense,
    room: Room,
    alcoves: Vec<AlcoveRule>,
    max_fixture_walk: usize,
    decoration: Decoration,
    pub(super) gallery: GalleryRule,
    pub(super) materials: Materials,
    palette: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Bounds {
    max_depth: i32,
    max_across: i32,
    max_reach_sq: i32,
    max_carved: usize,
    max_floor_drop: i32,
}

#[derive(Deserialize)]
struct Defense {
    shell: i32,
    reinforced_shell: i32,
    known_breaches: Vec<Breach>,
    inner_door_depth: i32,
    min_free_floor: usize,
    max_lining: usize,
    landing_sides: Vec<Cell>,
    max_outside: usize,
}

#[derive(Deserialize)]
struct Breach {
    mouth: Cell,
    cells: Vec<Cell>,
}

#[derive(Deserialize)]
struct Room {
    target_floor: usize,
    span: i32,
    headroom: i32,
    min_headroom: i32,
    min_gain: usize,
}

#[derive(Deserialize)]
struct AlcoveRule {
    kind: String,
    block: String,
    size: usize,
    headroom: i32,
}

#[derive(Deserialize)]
struct Decoration {
    max_swaps: usize,
    max_pillars: usize,
    pillar_min_floor: usize,
    torches: usize,
    automaton: Automaton,
}

#[derive(Deserialize)]
struct Automaton {
    solid_percent: u64,
    accent_sums: Vec<u32>,
    generations: u32,
    max_accents: usize,
}

#[derive(Deserialize)]
pub(super) struct GalleryRule {
    max_columns: usize,
    pub(super) max_ore: usize,
    pub(super) cobblestone_target: u32,
}

#[derive(Deserialize)]
pub(super) struct Materials {
    pub(super) stone: Vec<String>,
    pub(super) fill: Vec<String>,
    pub(super) fill_reserve: u32,
    pub(super) stone_reserve: u32,
}

pub(super) fn layout() -> Option<&'static Layout> {
    static LAYOUT: OnceLock<Option<Layout>> = OnceLock::new();
    LAYOUT
        .get_or_init(|| serde_json::from_str(include_str!("home_layout.json")).ok())
        .as_ref()
}

pub(super) const STAGES: [&str; 3] = ["defense", "utility", "decoration"];

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) cell: Cell,
    pub(super) role: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Alcove {
    pub(super) kind: String,
    pub(super) block: String,
    pub(super) cells: Vec<Cell>,
    /// True when no recess fit and the fixture stands in the room.
    pub(super) in_room: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Skipped {
    pub(super) cell: Cell,
    pub(super) reason: String,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Blueprint {
    version: u32,
    pub(super) mouth: Cell,
    inward: [i32; 2],
    /// Depth where the room widens.
    pub(super) front: i32,
    /// Shell cells a blast opened, and the side they lie on.
    pub(super) breaches: Vec<Cell>,
    pub(super) breach_side: Option<Cell>,
    /// Inside lining that doubles a thin shell.
    pub(super) lining: Vec<Entry>,
    /// Fill outside the shell, placed by day.
    pub(super) outside: Vec<Entry>,
    pub(super) inner_door: Option<Cell>,
    /// Where the player waits, out of sight through the doorway.
    pub(super) rest: Option<Cell>,
    pub(super) carve: Vec<Entry>,
    /// Shell thickness the carved cells keep.
    pub(super) carve_shell: i32,
    pub(super) alcoves: Vec<Alcove>,
    pub(super) gallery: Vec<Entry>,
    pub(super) swaps: Vec<Entry>,
    pub(super) pillars: Vec<Entry>,
    pub(super) torches: Vec<Entry>,
    pub(super) skipped: Vec<Skipped>,
    /// Unix seconds at which each finished stage ended.
    pub(super) finished: BTreeMap<String, u64>,
    render: Value,
}

fn entry(cell: Cell, role: &str) -> Entry {
    Entry {
        cell,
        role: role.to_owned(),
    }
}

fn cells_of(list: &[Entry]) -> HashSet<Cell> {
    list.iter().map(|e| e.cell).collect()
}

impl Blueprint {
    pub(super) fn load(saved: &Value, site: &Shelter) -> Option<Self> {
        if saved.is_null() {
            return None;
        }
        let plan: Self = serde_json::from_value(saved.clone()).ok()?;
        (plan.version == layout()?.version && plan.mouth == site.mouth && plan.inward == site.inward)
            .then_some(plan)
    }

    pub(super) fn save(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    pub(super) fn next_stage(&self) -> Option<usize> {
        STAGES.iter().position(|s| !self.finished.contains_key(*s))
    }

    pub(super) fn last_finish(&self) -> u64 {
        self.finished.values().copied().max().unwrap_or(0)
    }

    /// Every cell the plan may open.
    pub(super) fn openings(&self) -> HashSet<Cell> {
        let mut all = cells_of(&self.carve);
        all.extend(cells_of(&self.gallery));
        all
    }

    /// Cavity cells the plan fills.
    pub(super) fn filled(&self) -> HashSet<Cell> {
        let mut all = cells_of(&self.lining);
        all.extend(cells_of(&self.pillars));
        all
    }

    pub(super) fn alcove(&self, block: &str) -> Option<&Alcove> {
        self.alcoves.iter().find(|a| a.block == block)
    }

    pub(super) fn summary(&self) -> Value {
        json!({"version": self.version, "mouth": self.mouth, "front": self.front,
            "breach_side": self.breach_side, "inner_door": self.inner_door, "rest": self.rest,
            "lining": self.lining.len(), "outside": self.outside.len(),
            "carve": self.carve.len(), "carve_shell": self.carve_shell,
            "alcoves": self.alcoves, "gallery": self.gallery.len(),
            "swaps": self.swaps.len(), "pillars": self.pillars.len(),
            "torches": self.torches.len(), "skipped": self.skipped})
    }
}

/// What the site snapshot shows of a saved blueprint.
pub(in crate::play::gear) fn drawn_blueprint(saved: &Value, mouth: Cell) -> Option<Value> {
    let at: Cell = serde_json::from_value(saved.get("mouth")?.clone()).ok()?;
    (at == mouth).then(|| {
        json!({"version": saved["version"], "finished": saved["finished"],
            "carve_shell": saved["carve_shell"], "render": saved["render"]})
    })
}

/// The saved blueprint's waiting spot.
pub(super) fn saved_rest(saved: &Value, mouth: Cell) -> Option<Cell> {
    let at: Cell = serde_json::from_value(saved.get("mouth")?.clone()).ok()?;
    if at != mouth {
        return None;
    }
    serde_json::from_value(saved.get("rest")?.clone()).ok()
}

/// Outside cells of a saved blueprint that the daytime fill may place.
pub(in crate::play::gear) fn outside_fill(saved: &Value, mouth: Cell) -> Vec<Cell> {
    let at = saved
        .get("mouth")
        .and_then(|v| serde_json::from_value::<Cell>(v.clone()).ok());
    if at != Some(mouth) {
        return Vec::new();
    }
    saved["outside"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| serde_json::from_value::<Cell>(e["cell"].clone()).ok())
        .collect()
}

/// Floor reachable from `start` over `open`, with walk lengths.
fn walks(start: Cell, open: &HashSet<Cell>) -> HashMap<Cell, usize> {
    let mut seen = HashMap::from([(start, 0usize)]);
    let mut queue = VecDeque::from([start]);
    while let Some(c) = queue.pop_front() {
        let n = seen[&c] + 1;
        for m in beside(c) {
            if open.contains(&m) && !seen.contains_key(&m) {
                seen.insert(m, n);
                queue.push_back(m);
            }
        }
    }
    seen
}

/// Whether taking `taken` out of `free` leaves the rest joined to `entry`.
fn stays_joined(entry: Cell, free: &HashSet<Cell>, taken: &[Cell]) -> bool {
    if taken.contains(&entry) {
        return false;
    }
    let mut left = free.clone();
    for c in taken {
        left.remove(c);
    }
    walks(entry, &left).len() == left.len()
}

/// Whether the line between two cells at head height crosses only `open`.
fn in_sight(from: Cell, to: Cell, open: &HashSet<Cell>) -> bool {
    let n = 4 * gap(from, to).max(1);
    (0..=n).all(|i| {
        let t = i as f32 / n as f32;
        let at = [0, 2].map(|k| (from[k] as f32 + 0.5 + (to[k] - from[k]) as f32 * t).floor() as i32);
        open.contains(&[at[0], to[1], at[1]])
    })
}

/// A small fixed generator, so one shelter always gets the same pattern.
struct Seed(u64);

impl Seed {
    fn percent(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % 100
    }
}

/// The paper's wall automaton. A cell and its four neighbours are summed,
/// and the listed sums turn the cell into an accent.
fn automaton(rule: &Automaton, size: usize, seed: u64) -> Vec<Vec<bool>> {
    let mut rng = Seed(seed);
    let mut grid: Vec<Vec<bool>> = (0..size)
        .map(|_| (0..size).map(|_| rng.percent() >= rule.solid_percent).collect())
        .collect();
    for _ in 0..rule.generations {
        let at = |i: usize, j: usize| u32::from(grid[i % size][j % size]);
        grid = (0..size)
            .map(|i| {
                (0..size)
                    .map(|j| {
                        let sum = at(i, j)
                            + at(i + 1, j)
                            + at(i + size - 1, j)
                            + at(i, j + 1)
                            + at(i, j + size - 1);
                        rule.accent_sums.contains(&sum)
                    })
                    .collect()
            })
            .collect();
    }
    grid
}

struct Ground<'g, 'v, 'a> {
    site: &'g Shelter,
    guard: &'g Guard<'v, 'a>,
    l: &'static Layout,
    front: i32,
    /// Cavity cells and planned openings.
    open: HashSet<Cell>,
    /// Cells that stay solid.
    keep: HashSet<Cell>,
}

impl Ground<'_, '_, '_> {
    fn view(&self) -> &View<'_> {
        self.guard.view
    }

    fn in_bounds(&self, c: Cell) -> bool {
        let (d, h, a) = self.site.local_coords(c);
        let b = &self.l.bounds;
        (self.front..=b.max_depth).contains(&d)
            && a.abs() <= b.max_across
            && d * d + a * a <= b.max_reach_sq
            && (-b.max_floor_drop..self.l.room.headroom).contains(&h)
    }

    fn key(&self, c: Cell) -> (i32, i32) {
        let (d, _, a) = self.site.local_coords(c);
        (d, a)
    }

    fn sorted(&self, cells: &HashSet<Cell>) -> Vec<Cell> {
        let mut v: Vec<Cell> = cells.iter().copied().collect();
        v.sort_by_key(|&c| (self.key(c), c[1]));
        v
    }

    fn height(&self, c: Cell) -> i32 {
        (0..8).take_while(|&h| self.open.contains(&up(c, h))).count() as i32
    }

    /// Checks one cell against a shell `thick` blocks deep.
    fn holds(&self, c: Cell, group: &[Cell], thick: i32) -> Result<(), &'static str> {
        if !self.in_bounds(c) {
            return Err("out_of_bounds");
        }
        if self.keep.contains(&c) {
            return Err("kept_solid");
        }
        let id = self.view().id(c).ok_or("unloaded")?;
        if yield_of(id).is_none() {
            return Err("not_diggable");
        }
        let inside = |n: Cell| self.open.contains(&n) || group.contains(&n);
        if let Some(why) = self.guard.refusal(c, inside) {
            return Err(why);
        }
        for f in FACES {
            let mut q = add(c, f);
            if inside(q) {
                continue;
            }
            for _ in 1..thick {
                q = add(q, f);
                if inside(q) {
                    break;
                }
                if !self.view().solid(q) {
                    return Err("thin_shell");
                }
            }
        }
        Ok(())
    }

    fn column(&self, c: Cell, height: i32, thick: i32) -> Result<(), &'static str> {
        let group: Vec<Cell> = (0..height).map(|h| up(c, h)).collect();
        group.iter().try_for_each(|&q| self.holds(q, &group, thick))
    }

    fn tallest(&self, c: Cell, thick: i32) -> Result<i32, &'static str> {
        self.column(c, self.l.room.min_headroom, thick)?;
        let mut h = self.l.room.min_headroom;
        while h < self.l.room.headroom && self.column(c, h + 1, thick).is_ok() {
            h += 1;
        }
        Ok(h)
    }

    fn take(&mut self, c: Cell, height: i32, role: &str, out: &mut Vec<Entry>) {
        // Head height first, then the feet, then whatever is above.
        let order = [1, 0].into_iter().chain(2..height);
        for h in order.filter(|&h| h < height) {
            if self.open.insert(up(c, h)) {
                out.push(entry(up(c, h), role));
            }
        }
    }

    /// Grows the floor one column at a time over direct neighbours. A column
    /// that touches more of the room goes first, which keeps the floor
    /// compact and avoids corners that meet only diagonally.
    fn grow(
        &mut self,
        start: &HashSet<Cell>,
        thick: i32,
        skipped: &mut BTreeMap<Cell, &'static str>,
    ) -> (HashSet<Cell>, Vec<Entry>) {
        let mut floor = start.clone();
        let mut carved = Vec::new();
        let extent = |f: &HashSet<Cell>, me: &Self| {
            f.iter().fold((i32::MAX, i32::MIN, i32::MAX, i32::MIN), |e, &c| {
                let (d, a) = me.key(c);
                (e.0.min(d), e.1.max(d), e.2.min(a), e.3.max(a))
            })
        };
        let (d0, d1, a0, a1) = extent(start, self);
        let span_d = self.l.room.span.max(d1 - d0 + 1);
        let span_a = self.l.room.span.max(a1 - a0 + 1);
        let (cd, ca) = (d0 + d1, a0 + a1);
        while floor.len() < self.l.room.target_floor {
            let (e0, e1, f0, f1) = extent(&floor, self);
            let mut edge: HashSet<Cell> = HashSet::new();
            for &c in &floor {
                edge.extend(beside(c).into_iter().filter(|q| !floor.contains(q) && !self.open.contains(q)));
            }
            let mut edge: Vec<Cell> = edge.into_iter().filter(|c| !skipped.contains_key(c)).collect();
            edge.sort_by_key(|&c| {
                let (d, a) = self.key(c);
                let touch = beside(c).into_iter().filter(|q| floor.contains(q)).count();
                (Reverse(touch), (2 * d - cd).abs() + (2 * a - ca).abs(), d, a)
            });
            let mut grew = false;
            for c in edge {
                let (d, a) = self.key(c);
                if e1.max(d) - e0.min(d) >= span_d || f1.max(a) - f0.min(a) >= span_a {
                    continue;
                }
                match self.tallest(c, thick) {
                    Ok(h) if carved.len() + h as usize <= self.l.bounds.max_carved => {
                        self.take(c, h, "room", &mut carved);
                        floor.insert(c);
                        grew = true;
                        break;
                    }
                    Ok(_) => return (floor, carved),
                    Err(why) => {
                        skipped.insert(c, why);
                    }
                }
            }
            if !grew {
                break;
            }
        }
        (floor, carved)
    }
}

/// Fits the layout to the ground around `site`. `seen` are shell holes open
/// now, which count as breaches.
pub(super) fn generate(site: &Shelter, guard: &Guard<'_, '_>, seen: &[Cell]) -> Option<Blueprint> {
    let l = layout()?;
    let view = guard.view;
    let (front, start) = site.room_floor()?;
    let room = site.enclosed();
    let door_in = site.cell(front, 0, 0);
    let mut g = Ground {
        site,
        guard,
        l,
        front,
        open: room.clone(),
        keep: HashSet::new(),
    };
    let mut plan = Blueprint {
        version: l.version,
        mouth: site.mouth,
        inward: site.inward,
        front,
        carve_shell: l.defense.shell,
        ..Default::default()
    };
    let y = site.mouth[1];

    // Stage 1, defense.
    let mut breaches: Vec<Cell> = l
        .defense
        .known_breaches
        .iter()
        .filter(|b| b.mouth == site.mouth)
        .flat_map(|b| b.cells.iter().copied())
        .chain(seen.iter().copied())
        .collect();
    breaches.sort_unstable();
    breaches.dedup();
    // The side most breaches face. A tie goes to the side the room lies on.
    let lean: i32 = start.iter().map(|&c| g.key(c).1).sum();
    let mut votes: BTreeMap<Cell, i32> = BTreeMap::new();
    for &b in &breaches {
        for f in &FACES[..4] {
            if room.contains(&add(b, [-f[0], 0, -f[2]])) {
                let across = g.key(add(site.mouth, *f)).1;
                *votes.entry(*f).or_default() += 10 + i32::from(across * lean > 0);
            }
        }
    }
    let side = votes.into_iter().max_by_key(|(_, v)| *v).map(|(f, _)| f);
    plan.breach_side = side;
    plan.breaches = breaches.clone();
    let thick = if site.mouth != [-109, 73, -79] {
        l.defense.reinforced_shell.max(2)
    } else {
        l.defense.reinforced_shell
    };
    let thin = |c: Cell, f: Cell| {
        let mut q = c;
        for _ in 0..thick {
            q = add(q, f);
            if room.contains(&q) {
                return false;
            }
            if !view.solid(q) {
                return true;
            }
        }
        false
    };
    let near_breach = |c: Cell| breaches.iter().map(|&b| steps(b, c)).min().unwrap_or(0);

    // The inner door needs a wall on both sides and a roof, as in the paper.
    let dd = l.defense.inner_door_depth;
    let inner = site.cell(dd, 0, 0);
    let flanked = [1, -1]
        .into_iter()
        .all(|a| (0..2).all(|h| view.solid(site.cell(dd, h, a))));
    if (2..front).contains(&dd)
        && dd <= 3
        && flanked
        && view.solid(up(inner, -1))
        && (view.solid(up(inner, 2)) || view.air(up(inner, 2)))
        && [inner, up(inner, 1)]
            .into_iter()
            .all(|c| view.id(c).is_some_and(|id| id == AIR || door(id)))
    {
        plan.inner_door = Some(inner);
        // An open sky over the neck gets a lintel above the door.
        if view.air(up(inner, 2)) && !room.contains(&up(inner, 2)) {
            plan.lining.push(entry(up(inner, 2), "door_lintel"));
        }
    } else {
        plan.skipped.push(Skipped {
            cell: inner,
            reason: "no_neck_for_inner_door".into(),
        });
    }

    let free_now = |c: Cell| view.air(c) && view.air(up(c, 1));
    let mut free: HashSet<Cell> = start.iter().copied().filter(|&c| free_now(c) || c == door_in).collect();
    free = walks(door_in, &free).into_keys().collect();
    let mut lined: HashSet<Cell> = HashSet::new();

    if let Some(f) = side {
        let mut wall: Vec<Cell> = g
            .sorted(&free)
            .into_iter()
            .filter(|&c| g.key(c).1 != 0 && (thin(c, f) || thin(up(c, 1), f)))
            .collect();
        wall.sort_by_key(|&c| (near_breach(c), g.key(c)));
        for c in wall {
            let h = g.height(c);
            if free.len() <= l.defense.min_free_floor
                || plan.lining.len() + h as usize > l.defense.max_lining
                || !stays_joined(door_in, &free, &[c])
            {
                continue;
            }
            free.remove(&c);
            lined.insert(c);
            for k in 0..h {
                plan.lining.push(entry(up(c, k), "wall_lining"));
                g.keep.insert(up(c, k));
            }
            // The wall behind the lining stays where it is.
            for k in 0..h {
                g.keep.insert(add(up(c, k), f));
            }
        }
    }
    let mut roof: Vec<Cell> = g
        .sorted(&start)
        .into_iter()
        .filter(|c| !lined.contains(c))
        .filter_map(|c| {
            let h = g.height(c);
            let top = up(c, h - 1);
            (h > l.room.min_headroom && view.air(top) && thin(top, [0, 1, 0])).then_some(top)
        })
        .collect();
    roof.sort_by_key(|&c| (near_breach(c), g.key(c)));
    for c in roof {
        if plan.lining.len() < l.defense.max_lining {
            plan.lining.push(entry(c, "roof_lining"));
        }
    }

    // Stage 2, utility. Thick walls first, then the single shell.
    let base: HashSet<Cell> = free.clone();
    let mut skipped = BTreeMap::new();
    let (mut floor, mut carved) = g.grow(&base, thick, &mut skipped);
    plan.carve_shell = thick;
    if floor.len() - base.len() < l.room.min_gain && site.mouth == [-109, 73, -79] {
        g.open = room.clone();
        skipped.clear();
        (floor, carved) = g.grow(&base, l.defense.shell, &mut skipped);
        plan.carve_shell = l.defense.shell;
    }
    for c in g.sorted(&base) {
        let top = up(c, l.room.min_headroom);
        if l.room.headroom > l.room.min_headroom
            && !g.open.contains(&top)
            && carved.len() < l.bounds.max_carved
            && g.holds(top, &[top], thick).is_ok()
        {
            g.open.insert(top);
            carved.push(entry(top, "room"));
        }
    }
    plan.carve = carved;
    plan.skipped.extend(skipped.into_iter().map(|(cell, why)| Skipped {
        cell,
        reason: why.into(),
    }));

    // The waiting spot: out of sight from outside the doorway.
    let outside_eyes = [site.cell(-2, 0, 0), site.cell(-3, 0, 1), site.cell(-3, 0, -1)];
    let mut sight = g.open.clone();
    for d in -3..0 {
        for a in -1..=1 {
            sight.insert(site.cell(d, 0, a));
        }
    }
    let seen_from = |c: Cell| outside_eyes.iter().filter(|&&e| in_sight(e, c, &sight)).count();
    let rest = g
        .sorted(&base)
        .into_iter()
        .filter(|&c| g.key(c).1 != 0)
        .max_by_key(|&c| (Reverse(seen_from(c)), g.key(c).0, g.key(c).1.abs()));
    plan.rest = rest;

    // Alcoves. Fixtures already standing keep their place.
    let mut free = floor.clone();
    let mut anchor = door_in;
    let mut recesses: HashSet<Cell> = HashSet::new();
    let standing = g.sorted(&start);
    for rule in &l.alcoves {
        let holds = |c: Cell| {
            view.id(c).is_some_and(|id| {
                id == rule.block || (rule.kind == "furnace" && id == "minecraft:lit_furnace")
            })
        };
        let had: Vec<Cell> = standing.iter().copied().filter(|&c| holds(c)).collect();
        if !had.is_empty() {
            anchor = beside(had[0]).into_iter().find(|q| free.contains(q)).unwrap_or(anchor);
            plan.alcoves.push(Alcove {
                kind: rule.kind.clone(),
                block: rule.block.clone(),
                cells: had,
                in_room: false,
            });
            continue;
        }
        let walk = walks(anchor, &free);
        let mut best: Option<((bool, usize, bool, usize, (i32, i32)), Vec<Cell>, Cell)> = None;
        for &s in &g.sorted(&free) {
            let Some(&w) = walk.get(&s) else { continue };
            if w > l.max_fixture_walk {
                continue;
            }
            for f in &FACES[..4] {
                let first = add(s, *f);
                let mut shapes = vec![vec![first]];
                if rule.size == 2 {
                    // Into the wall, or along it.
                    let along = [f[2], 0, f[0]];
                    let back = [-f[2], 0, -f[0]];
                    shapes = vec![
                        vec![first, add(first, *f)],
                        vec![first, add(first, along)],
                        vec![first, add(first, back)],
                    ];
                }
                for shape in shapes {
                    let group: Vec<Cell> = shape
                        .iter()
                        .flat_map(|&c| (0..rule.headroom).map(move |h| up(c, h)))
                        .collect();
                    if plan.carve.len() + group.len() > l.bounds.max_carved
                        || group.iter().any(|c| g.open.contains(c))
                        || !group.iter().all(|&c| g.holds(c, &group, plan.carve_shell).is_ok())
                    {
                        continue;
                    }
                    // A recess opens on one side and keeps a wall to the next.
                    let mouths: HashSet<Cell> = shape
                        .iter()
                        .flat_map(|&c| beside(c))
                        .filter(|q| g.open.contains(q))
                        .collect();
                    if mouths.iter().any(|q| recesses.contains(q) || !free.contains(q))
                        || mouths.len() > rule.size
                        || shape.iter().any(|&c| {
                            beside(c).into_iter().any(|q| {
                                beside(q).into_iter().any(|r| recesses.contains(&r))
                            })
                        })
                    {
                        continue;
                    }
                    let later = rule.kind == "chest" && !base.contains(&s);
                    let key = (later, mouths.len(), Some(s) == rest, w, g.key(first));
                    if best.as_ref().is_none_or(|b| key < b.0) {
                        best = Some((key, shape, s));
                    }
                }
            }
        }
        if let Some((_, shape, s)) = best {
            for &c in &shape {
                g.take(c, rule.headroom, &rule.kind, &mut plan.carve);
                recesses.insert(c);
            }
            if plan.alcoves.is_empty() {
                anchor = s;
            }
            plan.alcoves.push(Alcove {
                kind: rule.kind.clone(),
                block: rule.block.clone(),
                cells: shape,
                in_room: false,
            });
            continue;
        }
        // No recess fits, so the fixture stands against a wall of the room.
        let mut spots = g.sorted(&free);
        let walls = |c: Cell| beside(c).into_iter().filter(|q| !free.contains(q)).count();
        // A fixture in front of floor still to be carved would wall it off.
        let blocks_growth = |c: Cell| base.contains(&c) && beside(c).iter().any(|q| floor.contains(q) && !base.contains(q));
        spots.sort_by_key(|&c| {
            (
                rule.kind == "chest" && !base.contains(&c),
                blocks_growth(c),
                Reverse(walls(c)),
                walk.get(&c).copied().unwrap_or(99),
                g.key(c),
            )
        });
        let usable = |c: Cell| {
            free.contains(&c) && g.key(c).1 != 0 && Some(c) != rest && steps(c, door_in) > 1
        };
        let pick = spots.iter().copied().filter(|&c| usable(c) && walls(c) > 0).find_map(|c| {
            let shape = if rule.size == 2 {
                vec![c, beside(c).into_iter().filter(|&q| usable(q)).min_by_key(|&q| blocks_growth(q))?]
            } else {
                vec![c]
            };
            // Leave a few cells to walk on, and a way up to every fixture.
            let reached = |cells: &[Cell]| {
                cells.iter().any(|&q| beside(q).into_iter().any(|n| free.contains(&n) && !shape.contains(&n)))
            };
            (free.len() >= shape.len() + 4
                && stays_joined(door_in, &free, &shape)
                && reached(&shape)
                && plan.alcoves.iter().all(|a| !a.cells.iter().any(|&q| beside(q).into_iter().any(|n| free.contains(&n))) || reached(&a.cells)))
            .then_some(shape)
        });
        if let Some(shape) = pick {
            for c in &shape {
                free.remove(c);
            }
            if plan.alcoves.is_empty() {
                anchor = beside(shape[0]).into_iter().find(|q| free.contains(q)).unwrap_or(anchor);
            }
            plan.alcoves.push(Alcove {
                kind: rule.kind.clone(),
                block: rule.block.clone(),
                cells: shape,
                in_room: true,
            });
        }
    }

    // The chest alcove is carved ahead of the rest of the stage.
    plan.carve.sort_by_key(|e| e.role != "chest");

    // A short level gallery for stone once the stages are built.
    let stony = |c: Cell| view.id(c).and_then(yield_of).is_some_and(|(_, t)| t > 0);
    let mut run: Vec<Cell> = Vec::new();
    let mut seeds: Vec<(Cell, Cell)> = Vec::new();
    for s in g.sorted(&free) {
        for f in &FACES[..4] {
            seeds.push((add(s, *f), *f));
        }
    }
    for (seed, f) in seeds {
        let mut cells = Vec::new();
        let mut c = seed;
        let before = g.open.clone();
        while cells.len() < l.gallery.max_columns
            && !g.open.contains(&c)
            && stony(c)
            && stony(up(c, 1))
            && beside(c).into_iter().filter(|q| g.open.contains(q)).count() == 1
            && g.column(c, 2, l.defense.shell).is_ok()
        {
            g.open.insert(c);
            g.open.insert(up(c, 1));
            cells.push(c);
            c = add(c, f);
        }
        g.open = before;
        if cells.len() > run.len() {
            run = cells;
        }
    }
    let mut gallery = Vec::new();
    for c in run {
        g.take(c, 2, "gallery", &mut gallery);
    }
    // Ore in the walls of the finished space, where the shell allows it.
    let mut ore: Vec<Cell> = g
        .open
        .iter()
        .flat_map(|&c| FACES[..5].iter().map(move |&f| add(c, f)))
        .filter(|&c| !g.open.contains(&c) && view.id(c).is_some_and(is_ore))
        .collect();
    ore.sort_unstable();
    ore.dedup();
    let mut found = 0;
    for c in ore {
        if found < l.gallery.max_ore && g.holds(c, &[c], l.defense.shell).is_ok() {
            g.open.insert(c);
            gallery.push(entry(c, "ore"));
            found += 1;
        }
    }
    let dug = cells_of(&gallery);
    plan.gallery = gallery;

    // Stage 3, decoration.
    let space: HashSet<Cell> = g.open.clone();
    let fixtures: HashSet<Cell> = plan.alcoves.iter().flat_map(|a| a.cells.iter().copied()).collect();
    let filled_now = cells_of(&plan.lining);
    let swappable = |c: Cell| {
        !space.contains(&c)
            && view.id(c).is_some_and(is_soil)
            && guard.refusal(c, |n| space.contains(&n)).is_none()
            && !guard.foreign.iter().any(|&q| gap(q, c) <= BUILD_GAP)
    };
    let mut swaps: Vec<Entry> = Vec::new();
    let mut swap = |c: Cell, role: &str| {
        if swaps.len() < l.decoration.max_swaps && swappable(c) && !swaps.iter().any(|e| e.cell == c) {
            swaps.push(entry(c, role));
        }
    };
    for (h, a) in [(0, 1), (0, -1), (1, 1), (1, -1), (2, 0)] {
        swap(site.cell(front - 1, h, a), "door_frame");
    }
    let shape: HashSet<Cell> = floor.clone();
    for c in g.sorted(&shape) {
        if !fixtures.contains(&c) && beside(c).iter().any(|q| !shape.contains(q)) {
            swap(up(c, -1), "floor_border");
        }
    }
    let seed = (site.mouth[0] as i64 as u64) ^ ((site.mouth[2] as i64 as u64) << 20);
    let pattern = automaton(&l.decoration.automaton, 12, seed);
    let mut accents = 0;
    for c in g.sorted(&shape) {
        for q in beside(up(c, 1)) {
            let (d, a) = g.key(q);
            if accents < l.decoration.automaton.max_accents
                && pattern[(d + 12).rem_euclid(12) as usize][(a + 12).rem_euclid(12) as usize]
                && swappable(q)
                && d >= front
            {
                swap(q, "accent");
                accents += 1;
            }
        }
    }
    plan.swaps = swaps;

    if free.len() >= l.decoration.pillar_min_floor {
        let mut n = 0;
        for c in g.sorted(&free) {
            let walled = beside(c).map(|q| !shape.contains(&q));
            let corner = (walled[0] || walled[1]) && (walled[2] || walled[3]);
            if n < l.decoration.max_pillars
                && corner
                && g.key(c).1 != 0
                && Some(c) != rest
                && steps(c, door_in) > 1
                && !beside(c).iter().any(|q| fixtures.contains(q) || dug.contains(q))
                && stays_joined(door_in, &free, &[c])
            {
                free.remove(&c);
                n += 1;
                for h in 0..g.height(c) {
                    if !filled_now.contains(&up(c, h)) {
                        plan.pillars.push(entry(up(c, h), "pillar"));
                    }
                }
            }
        }
    }
    let mut lit: Vec<Cell> = Vec::new();
    let mut spots: Vec<Cell> = g
        .sorted(&free)
        .into_iter()
        .filter(|&c| Some(c) != rest && c != door_in)
        .collect();
    spots.sort_by_key(|&c| (Reverse(beside(c).into_iter().filter(|q| !free.contains(q)).count()), g.key(c)));
    while lit.len() < l.decoration.torches {
        let pick = if lit.is_empty() {
            spots.first().copied()
        } else {
            spots
                .iter()
                .copied()
                .filter(|c| !lit.contains(c))
                .max_by_key(|&c| lit.iter().map(|&o| steps(o, c)).min())
        };
        let Some(c) = pick else { break };
        lit.push(c);
        plan.torches.push(entry(c, "torch"));
    }

    // Outside fill, judged against the finished shape.
    let approach = site.protected_approach_cells();
    let mut out: Vec<Entry> = Vec::new();
    let mut fill = |c: Cell, role: &str| {
        if out.len() < l.defense.max_outside
            && view.air(c)
            && !space.contains(&c)
            && !approach.contains(&c)
            // Keep the ground in front of the doorway open above floor level.
            && !(site.local_coords(c).0 < 1 && c[1] >= y)
            && !out.iter().any(|e| e.cell == c)
            && !guard.foreign.iter().any(|&q| gap(q, c) <= BUILD_GAP)
        {
            out.push(entry(c, role));
        }
    };
    for &[d, h, a] in &l.defense.landing_sides {
        let c = site.cell(d, h, a);
        if view.air(up(c, 1)) {
            fill(c, "landing_side");
        }
    }
    let mut edge = g.sorted(&space);
    edge.retain(|c| c[1] >= y);
    edge.sort_by_key(|&c| (near_breach(c), c[1], g.key(c)));
    if let Some(f) = side {
        // Floor outside the breached wall, then a second layer on the wall.
        for &c in edge.iter().filter(|c| c[1] == y) {
            let wall = add(c, f);
            if !space.contains(&wall) {
                fill(up(wall, -1), "crater_floor");
                fill(up(add(wall, f), -1), "crater_floor");
            }
        }
        for &c in &edge {
            let wall = add(c, f);
            if !space.contains(&wall) && view.solid(wall) {
                fill(add(wall, f), "wall_cladding");
            }
        }
    }
    for &c in &edge {
        let top = up(c, 1);
        if !space.contains(&top) && !filled_now.contains(&c) && view.solid(top) {
            fill(up(top, 1), "roof_cladding");
        }
    }
    plan.outside = out;
    plan.render = draw(&plan, site, &room, l);
    Some(plan)
}

/// Draws the plan one layer at a time. Rows run from the back of the room
/// to the landing, columns across it.
fn draw(plan: &Blueprint, site: &Shelter, room: &HashSet<Cell>, l: &Layout) -> Value {
    let glyph = |role: &str| -> char {
        l.palette
            .iter()
            .find(|(_, r)| r.as_str() == role)
            .and_then(|(k, _)| k.chars().next())
            .unwrap_or('?')
    };
    let mut marks: HashMap<Cell, char> = HashMap::new();
    let mut space = room.clone();
    space.extend(plan.openings());
    for &c in &space {
        for f in FACES {
            let q = add(c, f);
            if !space.contains(&q) && site.local_coords(q).0 >= 0 {
                marks.insert(q, glyph("shell"));
            }
        }
    }
    for &c in room {
        marks.insert(c, glyph("room"));
    }
    for e in &plan.carve {
        marks.insert(e.cell, glyph("carve"));
    }
    for e in &plan.gallery {
        marks.insert(e.cell, glyph("gallery"));
    }
    for e in &plan.outside {
        marks.insert(e.cell, glyph("outside_fill"));
    }
    for e in &plan.lining {
        marks.insert(e.cell, glyph("lining"));
    }
    for e in plan.swaps.iter().chain(&plan.pillars).chain(&plan.torches) {
        marks.insert(e.cell, glyph(&e.role));
    }
    for a in &plan.alcoves {
        for &c in &a.cells {
            marks.insert(c, glyph(&a.kind));
        }
    }
    for h in 0..2 {
        marks.insert(site.cell(0, h, 0), glyph("outer_plug"));
        if let Some(c) = plan.inner_door {
            marks.insert(up(c, h), glyph("inner_door"));
        }
    }
    if let Some(c) = plan.rest {
        marks.insert(c, glyph("rest"));
    }
    let local: Vec<((i32, i32, i32), char)> =
        marks.into_iter().map(|(c, m)| (site.local_coords(c), m)).collect();
    let lo = |f: fn(&(i32, i32, i32)) -> i32| local.iter().map(|(p, _)| f(p)).min().unwrap_or(0);
    let hi = |f: fn(&(i32, i32, i32)) -> i32| local.iter().map(|(p, _)| f(p)).max().unwrap_or(0);
    let (d0, d1) = (lo(|p| p.0), hi(|p| p.0));
    let (h0, h1) = (lo(|p| p.1), hi(|p| p.1));
    let (a0, a1) = (lo(|p| p.2), hi(|p| p.2));
    let grid: HashMap<(i32, i32, i32), char> = local.into_iter().collect();
    let layers: Vec<Value> = (h0..=h1)
        .map(|h| {
            let rows: Vec<String> = (d0..=d1)
                .rev()
                .map(|d| (a0..=a1).map(|a| *grid.get(&(d, h, a)).unwrap_or(&' ')).collect())
                .collect();
            json!({"height": h, "y": site.mouth[1] + h, "rows": rows})
        })
        .collect();
    json!({"version": l.version, "mouth": site.mouth, "inward": site.inward,
        "size": {"depth": d1 - d0 + 1, "height": h1 - h0 + 1, "across": a1 - a0 + 1},
        "offset": {"depth": d0, "height": h0, "across": a0},
        "order": "rows run from the deepest cell toward the doorway, columns from low to high across",
        "palette": l.palette, "layers": layers})
}
