//! Sealed work inside our own room, bounded by its blueprint.

use super::blueprint::{Blueprint, Entry, Layout, STAGES, generate, layout};
use super::*;

const CHEST: &str = "minecraft:chest";
const FURNACE: &str = "minecraft:furnace";
const TORCH: &str = "minecraft:torch";
const BED: &str = "minecraft:bed";
/// Cobblestone kept in hand when spares go into the chest.
const KEEP_COBBLE: u32 = 16;

fn holds(id: &str, kind: &str) -> bool {
    id == kind || (kind == FURNACE && id == "minecraft:lit_furnace")
}

fn static_id(id: &str) -> &'static str {
    match id {
        "minecraft:cobblestone" => "minecraft:cobblestone",
        "minecraft:cobbled_deepslate" => "minecraft:cobbled_deepslate",
        "minecraft:dirt" => "minecraft:dirt",
        "minecraft:coarse_dirt" => "minecraft:coarse_dirt",
        TABLE => TABLE,
        CHEST => CHEST,
        FURNACE => FURNACE,
        TORCH => TORCH,
        _ => "minecraft:wooden_door",
    }
}

/// A block from `list` to spend while more than `reserve` of them are carried.
fn material<'l>(player: &PlayerState, list: &'l [String], reserve: u32) -> Option<&'l str> {
    if count(player, |id| list.iter().any(|m| m == id)) <= reserve {
        return None;
    }
    list.iter().map(String::as_str).find(|m| slot_of(player, m).is_some())
}

fn flat(a: Cell, b: Cell) -> i32 {
    (a[0] - b[0]).abs() + (a[2] - b[2]).abs()
}

/// What one tick sees of the room.
struct Scene<'s, 'v, 'a> {
    view: &'v View<'a>,
    guard: Guard<'v, 'a>,
    plan: &'s Blueprint,
    l: &'static Layout,
    room: HashSet<Cell>,
    reach: Vec<(Cell, Cell)>,
    feet: [f32; 3],
    here: Cell,
    tier: u8,
    picked: u32,
    failed: Vec<Cell>,
    refused: Vec<(Cell, &'static str)>,
    waiting: &'static str,
}

impl Scene<'_, '_, '_> {
    fn wait(&mut self, why: &'static str) {
        if self.waiting == "plan_done" {
            self.waiting = why;
        }
    }

    /// Whether `job` can be done standing at `at`.
    fn can(&self, site: &Shelter, job: &Job, at: [f32; 3], reach: f32) -> bool {
        can_do(self.view, site, job, at, reach)
    }

    /// Gives `job` a place to stand, or notes that there is none.
    fn fit(&mut self, site: &Shelter, mut job: Job) -> Option<Job> {
        if self.failed.contains(&job.cell) {
            return None;
        }
        let near = flat(self.here, job.cell) <= 2;
        if near && self.can(site, &job, self.feet, REACH) {
            job.working = true;
            job.stance = Some(self.here);
            return Some(job);
        }
        let mut stances: Vec<Cell> = self
            .reach
            .iter()
            .map(|(c, _)| *c)
            .filter(|&c| gap(c, [job.cell[0], c[1], job.cell[2]]) <= 2)
            .filter(|&c| !self.view.id(c).is_some_and(door))
            .collect();
        stances.sort_by_key(|&c| flat(c, job.cell));
        let found = stances.into_iter().find(|&c| self.can(site, &job, cell_center(c), PLAN_REACH));
        match found {
            Some(c) => {
                job.stance = Some(c);
                Some(job)
            }
            None => {
                self.refused.push((job.cell, "no_stance"));
                None
            }
        }
    }

    fn place(&mut self, site: &Shelter, cell: Cell, block: &str, task: &'static str, role: &str) -> Option<Job> {
        if !self.view.air(cell) {
            return None;
        }
        self.fit(site, Job::new(Act::Place, cell, block, task, role))
    }

    fn carve(&mut self, site: &Shelter, player: &PlayerState, e: &Entry, task: &'static str) -> Option<Job> {
        if self.room.contains(&e.cell) || self.failed.contains(&e.cell) {
            return None;
        }
        match carve_check(&self.guard, site, &self.room, player, e.cell, self.tier, self.picked) {
            Ok(id) => self.fit(site, Job::new(Act::Carve, e.cell, id, task, &e.role)),
            Err("not_exposed") => None,
            Err(why @ ("no_pickaxe" | "pickaxe_budget" | "inventory_full")) => {
                self.wait(why);
                None
            }
            Err(why) => {
                self.refused.push((e.cell, why));
                None
            }
        }
    }

    fn standing(&self, kind: &str) -> Option<Cell> {
        self.room.iter().copied().find(|&c| self.view.id(c).is_some_and(|id| holds(id, kind)))
    }

    /// The open alcove cell for a fixture.
    fn alcove_cell(&self, kind: &str) -> Option<(Cell, String)> {
        let a = self.plan.alcove(kind)?;
        let c = *a.cells.first()?;
        (self.room.contains(&c) && self.view.air(c) && self.view.air(up(c, 1)) && !self.failed.contains(&c))
            .then(|| (c, a.kind.clone()))
    }
}

fn can_do(view: &View<'_>, site: &Shelter, job: &Job, at: [f32; 3], reach: f32) -> bool {
    let c = job.cell;
    let here = floor_cell(at);
    match job.act {
        Act::Carve => view.sees(at, c, reach),
        // A door hung from the side stands along the neck.
        Act::Place if job.role == "inner_door" => {
            site.local_coords(here).2 == 0 && view.support(at, c, reach, true).is_some()
        }
        Act::Place => view.support(at, c, reach, job.floor_only()).is_some(),
        Act::Toggle => here != c && view.reaches_door(at, c),
        Act::Bank => view.usable(at, c),
        Act::Strip => {
            // Stand right beside the cell, so the face behind it shows
            // once it is open.
            let beside_it = flat(here, c) == 1 || (c[1] >= here[1] + 2 && flat(here, c) == 0);
            beside_it
                && horizontal_dist(at, cell_center(here)) <= 0.35
                && view.sees(at, c, reach)
                && site.local_coords(here).0 >= 1
        }
    }
}

fn carve_check<'a>(
    guard: &Guard<'_, 'a>,
    site: &Shelter,
    room: &HashSet<Cell>,
    player: &PlayerState,
    c: Cell,
    tier: u8,
    picked: u32,
) -> Result<&'a str, &'static str> {
    let view = guard.view;
    let id = view.id(c).ok_or("unloaded")?;
    let (drop, need) = yield_of(id).ok_or("not_diggable")?;
    if !FACES.iter().any(|&f| room.contains(&add(c, f)) && view.air(add(c, f))) {
        return Err("not_exposed");
    }
    let tool = |need: u8, used: u32| {
        if need == 0 {
            Ok(())
        } else if tier < need {
            Err("no_pickaxe")
        } else if used >= pick_budget(tier) {
            Err("pickaxe_budget")
        } else {
            Ok(())
        }
    };
    tool(need, picked)?;
    if !has_room_for(player, drop) {
        return Err("inventory_full");
    }
    if let Some(why) = guard.refusal(c, |n| room.contains(&n)) {
        return Err(why);
    }
    // Don't open half a column that can't be finished.
    let h = c[1] - site.mouth[1];
    if (0..2).contains(&h) {
        let other = [c[0], site.mouth[1] + 1 - h, c[2]];
        if !room.contains(&other) {
            let (_, need2) = view.id(other).and_then(yield_of).ok_or("not_diggable")?;
            tool(need2, picked + u32::from(need > 0))?;
            if let Some(why) = guard.refusal(other, |n| n == c || room.contains(&n)) {
                return Err(why);
            }
        }
    }
    Ok(id)
}

fn strip_check<'a>(guard: &Guard<'_, 'a>, room: &HashSet<Cell>, c: Cell) -> Result<&'a str, &'static str> {
    let id = guard.view.id(c).ok_or("unloaded")?;
    if !is_soil(id) {
        return Err("not_soil");
    }
    match guard.refusal(c, |n| room.contains(&n)) {
        Some(why) => Err(why),
        None => Ok(id),
    }
}

impl Gear {
    fn save_plan(&mut self, plan: &Blueprint) {
        self.camp.blueprint = plan.save();
    }

    fn saved_plan(&self) -> Option<Blueprint> {
        if self.home_adopted {
            return None;
        }
        Blueprint::load(&self.camp.blueprint, self.shelter.as_ref()?)
    }

    /// Fits and saves the home blueprint on the first hold, even while the
    /// doorway is still open. Inside fill then takes carve cells first.
    pub(in crate::play::gear) fn seed_home_blueprint(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) {
        if self.home_adopted || self.saved_plan().is_some() {
            return;
        }
        let Some(holes) = self.shelter.as_ref().and_then(|site| {
            (!site.cavity.is_empty() && site.dimension == stream.current_dimension())
                .then(|| site.shell_holes(stream, collisions))
        }) else {
            return;
        };
        let view = View::new(stream, collisions);
        let (own_shell, foreign) = self.home_guard_cells(&view);
        let monument = self.monument_cells();
        let guard = Guard {
            view: &view,
            own_shell,
            foreign,
            monument,
            thick: self.shell_keep_thick(),
        };
        let Some((plan, cavity)) = self.shelter.as_ref().and_then(|site| {
            let plan = generate(site, &guard, &holes)?;
            let cavity: HashSet<Cell> = site.cavity.iter().copied().collect();
            Some((plan, cavity))
        }) else {
            return;
        };
        self.camp.lining.retain(|c| cavity.contains(c));
        self.save_plan(&plan);
        self.work_event("sealed_work_planned", "home", feet, plan.summary());
    }

    /// The blueprint's waiting spot, out of sight through the doorway.
    pub(in crate::play::gear) fn blueprint_rest(&self) -> Option<Cell> {
        if self.home_adopted || self.camp.blueprint.is_null() {
            return None;
        }
        blueprint::saved_rest(&self.camp.blueprint, self.shelter.as_ref()?.mouth)
    }

    /// Settles cuts and placements the world now shows. Runs on each tick,
    /// so one that lands after the work stopped still counts.
    pub(super) fn settle_issued(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.survival.night_work.issued.is_empty() {
            return;
        }
        for issued in std::mem::take(&mut self.survival.night_work.issued) {
            let Issued { mouth, job, at } = issued;
            let Some(site) = self
                .shelter
                .as_mut()
                .filter(|s| s.mouth == mouth && s.dimension == stream.current_dimension())
            else {
                continue;
            };
            let seen = terrain::identifier(stream, collisions, job.cell);
            let landed = match job.act {
                Act::Carve | Act::Strip => seen == Some(AIR),
                Act::Place if job.role == "inner_door" => seen.is_some_and(door),
                Act::Place => seen.is_some_and(|id| holds(id, &job.block)),
                _ => false,
            };
            if !landed {
                if now.saturating_sub(at) < LATE_CONFIRM {
                    self.survival.night_work.issued.push(Issued { mouth, job, at });
                }
                continue;
            }
            if job.act == Act::Carve && !site.cavity.contains(&job.cell) {
                site.cavity.push(job.cell);
                site.cavity.sort_unstable();
            }
            let size = site.cavity.len();
            let intact = site.intact_shell(stream, collisions);
            let in_cavity = site.cavity.contains(&job.cell);
            let kind = match job.act {
                Act::Carve => {
                    self.remember_cut(job.cell);
                    "sealed_work_cut"
                }
                Act::Strip => "sealed_work_cut",
                _ => {
                    self.own_plugs.retain(|(_, c)| *c != job.cell);
                    self.last_placed_block = Some((job.cell, static_id(&job.block)));
                    match job.role.as_str() {
                        "table" => self.record_placed_table(job.cell, stream.current_dimension()),
                        "chest" | "furnace" | "torch" | "inner_door" => {
                            if matches!(job.role.as_str(), "chest" | "furnace") {
                                // One of each, as the daytime placement keeps it.
                                self.camp.owned.retain(|(_, k)| *k != job.block);
                            }
                            if !self.camp.owned.iter().any(|(c, _)| *c == job.cell) {
                                self.camp.owned.push((job.cell, job.block.clone()));
                            }
                        }
                        _ if in_cavity && !self.camp.lining.contains(&job.cell) => {
                            self.camp.lining.push(job.cell);
                        }
                        _ => {}
                    }
                    "sealed_work_placed"
                }
            };
            if let Some(s) = self
                .survival
                .night_work
                .session
                .as_mut()
                .filter(|s| s.place == "home" && s.anchor == mouth)
            {
                // A swap counts once, when its stone is in.
                if job.act != Act::Strip {
                    s.count(job.task);
                }
                match job.act {
                    Act::Carve => {
                        if yield_of(&job.block).is_some_and(|(_, t)| t > 0) {
                            s.picked += 1;
                        }
                        s.pickup = Some((job.cell, now));
                    }
                    Act::Strip => s.swap = Some(job.cell),
                    _ => {
                        if s.swap == Some(job.cell) {
                            s.swap = None;
                        }
                        s.holes.retain(|&h| h != job.cell);
                        if !in_cavity {
                            s.own_shell.insert(job.cell);
                        }
                    }
                }
                if s.job.as_ref().is_some_and(|j| j.cell == job.cell) {
                    s.job = None;
                }
            }
            self.work_event(kind, "home", feet, json!({"task": job.task, "role": job.role,
                "cell": job.cell, "block": job.block, "cavity_cells": size, "intact_shell": intact}));
        }
    }

    /// One tick of work inside our sealed room. False hands the tick back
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
        if self.home_adopted || !self.in_closed_refuge {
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
        let view = View::new(stream, collisions);
        let mut s = match self.survival.night_work.session.take() {
            Some(s) if s.place == "home" && s.anchor == mouth => s,
            other => {
                if let Some(mut old) = other {
                    self.stop_work(&mut old, "hold_ended", player, feet, now);
                }
                let hold = if self.dark { "night" } else { "attack" };
                let mut s = Session::new("home", hold, mouth, now);
                s.health = self.health_fraction;
                s.stood = Some(feet);
                if let Some(site) = self.shelter.as_ref() {
                    s.holes = site.shell_holes(stream, collisions);
                }
                self.survival.night_work.quiet_until = Duration::ZERO;
                s
            }
        };
        s.seen = now;
        self.track_sealed_choice(&s, player, now);
        let busy = self.home_work_tick(&mut s, &view, player, feet, now);
        self.survival.night_work.session = Some(s);
        busy
    }

    fn home_guard_cells(&self, view: &View<'_>) -> (HashSet<Cell>, Vec<Cell>) {
        let Some(site) = self.shelter.as_ref() else {
            return Default::default();
        };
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
            .chain(blueprint::outside_fill(&self.camp.blueprint, site.mouth))
            .collect();
        let corners = [site.cell(-2, -2, -7), site.cell(10, 5, 7)];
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
        (own_shell, foreign)
    }

    fn load_home_plan(&mut self, s: &mut Session, view: &View<'_>, feet: [f32; 3]) -> bool {
        let Some(l) = layout() else {
            return false;
        };
        let (own_shell, foreign) = self.home_guard_cells(view);
        s.own_shell = own_shell;
        s.foreign = foreign;
        let plan = match self.saved_plan() {
            Some(plan) => plan,
            None => {
                let Some(site) = self.shelter.as_ref() else {
                    return false;
                };
                let guard = Guard {
                    view,
                    own_shell: s.own_shell.clone(),
                    foreign: s.foreign.clone(),
                    monument: self.monument_cells(),
                    thick: self.shell_keep_thick(),
                };
                let Some(plan) = generate(site, &guard, &s.holes) else {
                    return false;
                };
                let cavity: HashSet<Cell> = site.cavity.iter().copied().collect();
                self.camp.lining.retain(|c| cavity.contains(c));
                self.save_plan(&plan);
                self.work_event("sealed_work_planned", "home", feet, plan.summary());
                plan
            }
        };
        let clock = crate::play::progress::stamp();
        s.stage = plan
            .next_stage()
            .filter(|_| clock.saturating_sub(plan.last_finish()) >= l.stage_spacing_s);
        s.plan = Some(plan);
        true
    }

    /// Walks back to the waiting spot and, when the hold is over, opens the
    /// inner door again.
    fn leave_home_work(&mut self, s: &mut Session, view: &View<'_>, since: Duration, feet: [f32; 3], now: Duration) -> bool {
        let here = floor_cell(feet);
        let done = |s: &mut Session| {
            s.leaving = None;
            s.rest = None;
            if s.stopped.is_some() {
                s.door_shut = false;
            }
            false
        };
        let Some(site) = self.shelter.as_ref() else {
            return done(s);
        };
        if now.saturating_sub(since) >= WALK_LIMIT {
            return done(s);
        }
        let reach = site.indoor_reach(view, here);
        if s.stopped.is_some()
            && s.door_shut
            && let Some(d) = s.plan.as_ref().and_then(|p| p.inner_door)
        {
            if site.neck_door_open(view.stream, view.collisions, d) == Some(false) {
                return self.open_way(d, &reach, view, feet, now) || done(s);
            }
            s.door_shut = false;
        }
        let step = s
            .rest
            .filter(|&r| r != here)
            .and_then(|r| reach.iter().find(|(c, _)| *c == r))
            .map(|(_, f)| *f);
        match step {
            Some(step) => {
                self.work_walk(step, now);
                true
            }
            None => done(s),
        }
    }

    /// Opens the door at `d`, walking up to it first.
    fn open_way(&mut self, d: Cell, reach: &[(Cell, Cell)], view: &View<'_>, feet: [f32; 3], now: Duration) -> bool {
        if view.reaches_door(feet, d) {
            self.work_still();
            close_free_click(self, d, now);
            self.work_hold("Sealed work: opening the inner door", now);
            return true;
        }
        let step = reach
            .iter()
            .find(|(c, _)| view.reaches_door(cell_center(*c), d))
            .map(|(_, f)| *f);
        if let Some(step) = step {
            self.work_walk(step, now);
            return true;
        }
        false
    }

    /// Before the doorway owner opens up by day: open a shut inner door and
    /// bring the player back within reach of the mouth.
    pub(in crate::play::gear) fn sealed_way_out(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.home_adopted || self.camp.blueprint.is_null() || now < self.survival.night_work.way_out_after {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let here = floor_cell(feet);
        let (depth, h, _) = site.local_coords(here);
        if h != 0 || depth < 3 || !site.cavity.contains(&here) {
            self.survival.night_work.way_out = None;
            return false;
        }
        let shut = (2..depth.min(4))
            .map(|d| site.cell(d, 0, 0))
            .find(|&c| {
                terrain::identifier(stream, collisions, c).is_some_and(door)
                    && site.neck_door_open(stream, collisions, c) == Some(false)
            });
        let far = horizontal_dist(feet, cell_center(site.mouth)) > 3.2 && here != site.cell(3, 0, 0);
        if shut.is_none() && !far {
            self.survival.night_work.way_out = None;
            return false;
        }
        let view = View::new(stream, collisions);
        let reach = site.indoor_reach(&view, here);
        let front = site.cell(3, 0, 0);
        let step = reach.iter().find(|(c, _)| *c == front).map(|(_, f)| *f);
        let since = *self.survival.night_work.way_out.get_or_insert(now);
        if let Some(mut s) = self.survival.night_work.session.take() {
            self.stop_work(&mut s, "hold_ended", player, feet, now);
        }
        if now.saturating_sub(since) < WALK_LIMIT {
            close(player);
            if let Some(d) = shut {
                if self.open_way(d, &reach, &view, feet, now) {
                    return true;
                }
            } else if let Some(step) = step {
                self.work_walk(step, now);
                return true;
            }
        }
        self.survival.night_work.way_out = None;
        self.survival.night_work.way_out_after = now + Duration::from_secs(30);
        self.work_event("sealed_work_skipped", "home", feet, json!({"reason": "way_out_blocked", "door": shut}));
        false
    }

    fn home_work_tick(
        &mut self,
        s: &mut Session,
        view: &View<'_>,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let (stream, collisions) = (view.stream, view.collisions);
        let hurt = self.hurt_since(s.since, &mut s.health);
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let mouth = site.mouth;
        let mut room = site.enclosed();
        room.remove(&mouth);
        room.remove(&up(mouth, 1));
        let here = floor_cell(feet);
        let grounded = here[1] == mouth[1] && (feet[1] - mouth[1] as f32).abs() < 0.2;

        let inside = self.hostile_in_room(site) || intruder(stream, &room);
        if s.stopped.is_none() {
            // A swap in flight opens one shell cell on purpose.
            let swapping = |c: &Cell| {
                s.swap == Some(*c)
                    || self.survival.night_work.issued.iter().any(|i| i.job.act == Act::Strip && i.job.cell == *c)
            };
            let holes = site.shell_holes(stream, collisions);
            let breached = holes.iter().any(|c| !s.holes.contains(c) && !swapping(c));
            let stop = if inside {
                Some("mob_inside")
            } else if hurt {
                Some("damage")
            } else if breached {
                Some("seal_broken")
            } else if s.hold == "night" && (self.after_dawn || !self.dark) && s.swap.is_none() {
                Some("dawn")
            } else if s.failed.len() >= MAX_FAILURES && s.swap.is_none() {
                Some("too_many_failures")
            } else {
                None
            };
            if let Some(reason) = stop {
                self.stop_work(s, reason, player, feet, now);
                if inside || hurt || breached {
                    return false;
                }
            }
        } else if s.leaving.is_some() && (hurt || inside) {
            s.leaving = None;
            s.rest = None;
            s.door_shut = false;
        }

        if s.swap.is_none()
            && let Some(reason) = self.work_yields(s, view, feet, now)
        {
            self.pause_work(s, reason, player, feet);
            return false;
        }
        self.resume_work(s, feet);

        if let Some(since) = s.leaving {
            return self.leave_home_work(s, view, since, feet, now);
        }
        if s.stopped.is_some() || now.saturating_sub(s.since) < SETTLE {
            return false;
        }
        if !grounded {
            if s.rest.is_some() {
                let since = *s.adrift.get_or_insert(now);
                if now.saturating_sub(since) < Duration::from_secs(3) {
                    self.work_still();
                    self.work_hold(WORKING, now);
                    return true;
                }
                s.adrift = None;
                self.stop_work(s, "off_the_floor", player, feet, now);
                s.leaving = None;
                s.rest = None;
                s.door_shut = false;
            }
            return false;
        }
        s.adrift = None;
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let reach = site.indoor_reach(view, here);

        if let Some((cell, at)) = s.pickup {
            if now.saturating_sub(at) < PICKUP && horizontal_dist(feet, cell_center(cell)) > 0.9 {
                if let Some(&(c, first)) = reach.iter().min_by_key(|(c, _)| flat(*c, cell))
                    && flat(c, cell) < flat(here, cell)
                {
                    self.work_walk(first, now);
                    return true;
                }
            }
            s.pickup = None;
        }
        if s.craft.is_some() {
            return self.sealed_craft_tick(s, view, &reach, player, feet, now);
        }
        if s.job.is_none() && s.swap.is_none() && now < s.retry_at {
            return false;
        }
        if s.plan.is_none() {
            // An unfinished room 0 belongs to its own excavation.
            if self.room_needs_digging(stream, collisions) {
                self.idle_work(s, "room_unfinished", player, feet, now);
                return false;
            }
            if !self.load_home_plan(s, view, feet) {
                self.idle_work(s, "no_room_layout", player, feet, now);
                return false;
            }
        }
        let Some(l) = layout() else {
            return false;
        };

        if let Some(job) = s.job.clone() {
            let finished = match job.act {
                Act::Toggle => self.shelter.as_ref().and_then(|h| h.neck_door_open(stream, collisions, job.cell)) == Some(false),
                Act::Place | Act::Carve | Act::Strip => {
                    // Someone else changed the cell.
                    !job.sent && if job.act == Act::Place { !view.air(job.cell) } else { view.air(job.cell) }
                }
                Act::Bank => false,
            };
            if finished {
                s.job = None;
                if job.act == Act::Toggle {
                    s.door_shut = true;
                    self.work_event("sealed_work_door", "home", feet, json!({"cell": job.cell, "shut": true}));
                }
            } else if now.saturating_sub(job.since) >= job.limit() {
                let why = match (job.working, job.act) {
                    (false, _) => "walk_timeout",
                    (true, Act::Carve | Act::Strip) => "cut_timeout",
                    (true, Act::Bank) => "chest_timeout",
                    _ => "place_timeout",
                };
                s.job = None;
                close(player);
                if job.act == Act::Bank {
                    s.banked = 2;
                } else {
                    s.failed.push(job.cell);
                }
                if s.swap == Some(job.cell) && job.act == Act::Place {
                    // Leave the gap to the repair rules.
                    s.holes.push(job.cell);
                    s.swap = None;
                }
                self.skip_cell(s, job.cell, why, feet);
            }
        }

        if s.job.is_none() {
            let Some(mut plan) = s.plan.take() else {
                return false;
            };
            let outcome = self.choose_home_work(s, &mut plan, l, view, &room, &reach, player, feet, now);
            s.plan = Some(plan);
            match outcome {
                Choice::Job(mut job) => {
                    if job.act != Act::Toggle && job.act != Act::Bank {
                        self.begin_work(s, player, feet);
                        s.idle = "";
                    }
                    job.since = now;
                    s.rest.get_or_insert(s.plan.as_ref().and_then(|p| p.rest).filter(|r| reach.iter().any(|(c, _)| c == r)).unwrap_or(here));
                    s.job = Some(job);
                }
                Choice::Craft(next, table, stance) => {
                    self.begin_work(s, player, feet);
                    s.rest.get_or_insert(here);
                    self.start_sealed_craft(s, next, table, stance, now);
                    return self.sealed_craft_tick(s, view, &reach, player, feet, now);
                }
                Choice::Idle(why) => {
                    self.idle_work(s, why, player, feet, now);
                    if let Some(since) = s.leaving {
                        return self.leave_home_work(s, view, since, feet, now);
                    }
                    return false;
                }
            }
        }
        self.run_home_job(s, l, view, &reach, player, feet, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn choose_home_work(
        &mut self,
        s: &mut Session,
        plan: &mut Blueprint,
        l: &'static Layout,
        view: &View<'_>,
        room: &HashSet<Cell>,
        reach: &[(Cell, Cell)],
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Choice {
        let (stream, collisions) = (view.stream, view.collisions);
        let Some(site) = self.shelter.as_ref() else {
            return Choice::Idle("no_room_layout");
        };
        let snapshot = plan.clone();
        let mut sc = Scene {
            view,
            guard: Guard { view, own_shell: s.own_shell.clone(), foreign: s.foreign.clone(), monument: self.monument_cells(), thick: self.shell_keep_thick() },
            plan: &snapshot,
            l,
            room: site.enclosed(),
            reach: reach.to_vec(),
            feet,
            here: floor_cell(feet),
            tier: pick_tier(player),
            picked: s.picked,
            failed: s.failed.clone(),
            refused: Vec::new(),
            waiting: "plan_done",
        };
        let m = &l.materials;
        let plan_ref = sc.plan;

        // Close a stripped cell before anything else.
        if let Some(c) = s.swap {
            let block = material(player, &m.stone, 0).or_else(|| material(player, &m.fill, 0));
            sc.failed.retain(|&f| f != c);
            if view.air(c)
                && let Some(block) = block
                && let Some(job) = sc.place(site, c, block, "build", "swap")
            {
                return Choice::Job(job);
            }
            s.swap = None;
            if view.air(c) {
                s.holes.push(c);
                s.failed.push(c);
            }
            sc.failed = s.failed.clone();
        }

        let chest = self
            .camp
            .owned
            .iter()
            .find(|(c, k)| k == CHEST && room.contains(c) && view.id(*c) == Some(CHEST))
            .map(|(c, _)| *c);
        let mut finished = None;
        let choice = 'pick: {
            // 1. Defend.
            let mut holes = s.holes.clone();
            holes.sort_by_key(|c| c[1]);
            for c in holes {
                if !view.air(c) {
                    continue;
                }
                let Some(block) = material(player, &m.fill, 0) else {
                    sc.wait("no_fill");
                    break;
                };
                if let Some(job) = sc.place(site, c, block, "defend", "patch") {
                    break 'pick Choice::Job(job);
                }
            }
            let whole = site.intact_shell(stream, collisions);
            let mouth_door = site.has_door(stream, collisions);
            let doors = count(player, door);
            let inner = plan_ref.inner_door;
            let inner_open_spot = inner.filter(|&c| view.air(c) && view.air(up(c, 1)));
            if let Some(c) = inner_open_spot
                && doors > u32::from(!mouth_door)
                && let Some(id) = items(player).find(|(_, id, _)| door(id)).map(|(_, id, _)| id.to_owned())
                && let Some(job) = sc.place(site, c, &id, "defend", "inner_door")
            {
                break 'pick Choice::Job(job);
            }
            if s.hold == "night"
                && let Some(c) = inner
                && !s.door_shut
                && view.id(c).is_some_and(door)
                && site.local_coords(sc.here).0 > site.local_coords(c).0
                && site.neck_door_open(stream, collisions, c) == Some(true)
                && let Some(job) = sc.fit(site, Job::new(Act::Toggle, c, "door", "defend", "inner_door"))
            {
                break 'pick Choice::Job(job);
            }
            for e in &plan_ref.lining {
                if !view.air(e.cell) || !(room.contains(&e.cell) || e.role == "door_lintel") {
                    continue;
                }
                let Some(block) = material(player, &m.fill, m.fill_reserve) else {
                    sc.wait("no_fill");
                    break;
                };
                if self.closes_home_passage(stream, collisions, &[e.cell]) {
                    continue;
                }
                if let Some(job) = sc.place(site, e.cell, block, "defend", &e.role) {
                    break 'pick Choice::Job(job);
                }
            }

            // 2. Craft, with what the chest holds.
            if let Some(c) = chest
                && s.banked == 0
            {
                s.banked = 1;
                if (self.camp.storage_verified.is_none() || !self.camp.stored.is_empty())
                    && let Some(job) = sc.fit(site, Job::new(Act::Bank, c, "take", "craft", "chest"))
                {
                    break 'pick Choice::Job(job);
                }
            }
            let table = sc
                .standing(TABLE)
                .filter(|t| !self.rejected.iter().any(|(c, until)| c == t && *until > now));
            let table_spot = if sc.standing(TABLE).is_some() {
                None
            } else {
                sc.alcove_cell(TABLE).map(|(c, _)| c).or_else(|| {
                    let (d, _, a0, a1, _) = site.room_bounds()?;
                    let want = site.cell(d, 0, Shelter::fixture_sides(a0, a1).0);
                    let filled = plan_ref.filled();
                    let reserved: Vec<Cell> = plan_ref.alcoves.iter().flat_map(|a| a.cells.iter().copied()).collect();
                    let spare: Vec<Cell> = filled.into_iter().chain(reserved).chain(plan_ref.rest).chain(s.failed.iter().copied()).collect();
                    self.camp_table_cell(stream, collisions, want, &spare)
                        .filter(|c| !spare.contains(c) && view.air(*c) && view.air(up(*c, 1)))
                        .or_else(|| {
                            let mut cells: Vec<Cell> = reach.iter().map(|(c, _)| *c).collect();
                            cells.sort_unstable();
                            cells.into_iter().find(|&c| {
                                site.local_coords(c).2 != 0
                                    && !spare.contains(&c)
                                    && view.air(c)
                                    && view.air(up(c, 1))
                                    && !self.closes_home_passage(stream, collisions, &[c])
                            })
                        })
                })
            };
            // The chest goes in as soon as one is carried.
            let has_chest = sc.standing(CHEST).is_some();
            if !has_chest && slot_of(player, CHEST).is_some() && whole {
                for e in plan_ref.carve.iter().filter(|e| e.role == "chest") {
                    if let Some(job) = sc.carve(site, player, e, "craft") {
                        break 'pick Choice::Job(job);
                    }
                }
                if let Some((c, _)) = sc.alcove_cell(CHEST)
                    && !self.closes_home_passage(stream, collisions, &[c])
                    && let Some(job) = sc.place(site, c, CHEST, "craft", "chest")
                {
                    break 'pick Choice::Job(job);
                }
                // An alcove that can't be opened now doesn't keep the chest
                // in the pack. It stands against a wall of the room instead.
                let unopened = plan_ref
                    .alcove(CHEST)
                    .and_then(|a| a.cells.first())
                    .is_some_and(|c| !room.contains(c));
                if unopened {
                    let mut spare = plan_ref.filled();
                    spare.extend(plan_ref.alcoves.iter().flat_map(|a| a.cells.iter().copied()));
                    spare.extend(plan_ref.rest);
                    spare.extend(table_spot);
                    spare.extend(s.failed.iter().copied());
                    let walls = |c: Cell| beside(c).iter().filter(|&&q| view.solid(q)).count();
                    let entry_cell = site.cell(plan_ref.front, 0, 0);
                    let mut cells: Vec<Cell> = reach
                        .iter()
                        .map(|(c, _)| *c)
                        .filter(|&c| {
                            site.local_coords(c).2 != 0
                                && steps(c, entry_cell) > 1
                                && !spare.contains(&c)
                                && walls(c) > 0
                                && view.air(c)
                                && view.air(up(c, 1))
                        })
                        .collect();
                    cells.sort_by_key(|&c| (std::cmp::Reverse(walls(c)), c));
                    for c in cells {
                        if !self.closes_home_passage(stream, collisions, &[c])
                            && let Some(job) = sc.place(site, c, CHEST, "craft", "chest")
                        {
                            break 'pick Choice::Job(job);
                        }
                    }
                }
            }
            let stage = s.stage.filter(|i| !plan.finished.contains_key(STAGES[*i]));
            let built = |i: usize| plan_ref.finished.contains_key(STAGES[i]) || stage == Some(i);
            let bench = craft::Bench {
                table,
                can_set_table: table_spot.is_some(),
                wants_door: !mouth_door || inner_open_spot.is_some(),
                door_first: !mouth_door,
                wants_bed: !self.camp.bed_registered && sc.standing(BED).is_none(),
                wants_chest: !has_chest && plan_ref.alcove(CHEST).is_some(),
                wants_furnace: built(1) && sc.standing(FURNACE).is_none() && plan_ref.alcove(FURNACE).is_some(),
                wants_torches: built(2),
            };
            if let Some(next) = craft::next_craft(player, &bench, &s.craft_failed) {
                if next.0 == craft::TABLE_FIRST {
                    if let Some(c) = table_spot
                        && let Some(job) = sc.place(site, c, TABLE, "craft", "table")
                    {
                        break 'pick Choice::Job(job);
                    }
                    s.craft_failed.push(next.1);
                } else {
                    let stance = table.and_then(|t| {
                        reach.iter().map(|(c, _)| *c).find(|&c| view.usable(cell_center(c), t))
                    });
                    break 'pick Choice::Craft(next, table, stance);
                }
            }
            if !whole {
                break 'pick Choice::Idle("shell_not_intact");
            }

            // Fixtures carried for an alcove that is already open.
            for kind in [TABLE, CHEST, FURNACE] {
                if slot_of(player, kind).is_some()
                    && sc.standing(kind).is_none()
                    && let Some((c, role)) = sc.alcove_cell(kind)
                    && (built(1) || kind != FURNACE)
                    && !self.closes_home_passage(stream, collisions, &[c])
                    && let Some(job) = sc.place(site, c, kind, "build", &role)
                {
                    break 'pick Choice::Job(job);
                }
            }

            // 3. This hold's stage.
            if let Some(i) = stage {
                let before = sc.waiting;
                sc.waiting = "plan_done";
                match i {
                    1 => {
                        for e in &plan_ref.carve {
                            if has_chest && e.role == "chest" {
                                continue;
                            }
                            if let Some(job) = sc.carve(site, player, e, "build") {
                                break 'pick Choice::Job(job);
                            }
                        }
                    }
                    2 => {
                        let stone = material(player, &m.stone, m.stone_reserve);
                        for e in &plan_ref.swaps {
                            if !view.id(e.cell).is_some_and(is_soil) || sc.failed.contains(&e.cell) {
                                continue;
                            }
                            if stone.is_none() {
                                sc.wait("no_stone");
                                break;
                            }
                            match strip_check(&sc.guard, &sc.room, e.cell) {
                                Ok(id) => {
                                    if let Some(job) = sc.fit(site, Job::new(Act::Strip, e.cell, id, "build", &e.role)) {
                                        break 'pick Choice::Job(job);
                                    }
                                }
                                Err(why) => sc.refused.push((e.cell, why)),
                            }
                        }
                        for e in &plan_ref.pillars {
                            if !view.air(e.cell) || !room.contains(&e.cell) {
                                continue;
                            }
                            let Some(block) = stone else {
                                sc.wait("no_stone");
                                break;
                            };
                            if self.closes_home_passage(stream, collisions, &[e.cell]) {
                                continue;
                            }
                            if let Some(job) = sc.place(site, e.cell, block, "build", &e.role) {
                                break 'pick Choice::Job(job);
                            }
                        }
                    }
                    _ => {}
                }
                let held_up = sc.waiting;
                sc.waiting = if before == "plan_done" { held_up } else { before };
                // Missing stone doesn't hold the stage open for good once
                // the gallery could supply it, so only tools and space do.
                if held_up == "plan_done"
                    || (held_up == "no_stone" && gallery_spent(plan_ref, &sc.room, player, sc.l))
                {
                    plan.finished.insert(STAGES[i].to_owned(), crate::play::progress::stamp());
                    finished = Some((i, held_up));
                }
            }
            if built(2) && slot_of(player, TORCH).is_some() {
                for e in &plan_ref.torches {
                    if room.contains(&e.cell)
                        && let Some(job) = sc.place(site, e.cell, TORCH, "build", "torch")
                    {
                        break 'pick Choice::Job(job);
                    }
                }
            }

            // 4. Mine the blueprint's gallery and ore.
            let enough = count(player, is_cobble) >= l.gallery.cobblestone_target;
            let mut digs: Vec<&Entry> = plan_ref.gallery.iter().collect();
            digs.sort_by_key(|e| e.role != "ore");
            for e in digs {
                if enough && !view.id(e.cell).is_some_and(is_ore) {
                    continue;
                }
                if let Some(job) = sc.carve(site, player, e, "mine") {
                    break 'pick Choice::Job(job);
                }
            }

            Choice::Idle(sc.waiting)
        };
        // Bank the spares once nothing else is left to do.
        let choice = match (choice, chest) {
            (Choice::Idle(why), Some(c)) if s.banked < 2 => {
                s.banked = 2;
                sc.fit(site, Job::new(Act::Bank, c, "bank", "build", "chest"))
                    .map_or(Choice::Idle(why), Choice::Job)
            }
            (choice, _) => choice,
        };
        if let Some((i, held_up)) = finished {
            self.save_plan(plan);
            self.work_event("sealed_work_stage_done", "home", feet,
                json!({"stage": STAGES[i], "left": held_up, "done": s.done}));
        }
        for (c, why) in sc.refused {
            self.skip_cell(s, c, why, feet);
        }
        choice
    }

    #[allow(clippy::too_many_arguments)]
    fn run_home_job(
        &mut self,
        s: &mut Session,
        l: &'static Layout,
        view: &View<'_>,
        reach: &[(Cell, Cell)],
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(mut job) = s.job.take() else {
            return false;
        };
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let here = floor_cell(feet);
        let cell = job.cell;
        let cutting = matches!(job.act, Act::Carve | Act::Strip);
        if cutting && !view.air(cell) {
            let guard = Guard { view, own_shell: s.own_shell.clone(), foreign: s.foreign.clone(), monument: self.monument_cells(), thick: self.shell_keep_thick() };
            let all = site.enclosed();
            let checked = if job.act == Act::Carve {
                carve_check(&guard, site, &all, player, cell, pick_tier(player), s.picked)
            } else {
                strip_check(&guard, &all, cell)
            };
            let outside = blueprint::outside_fill(&self.camp.blueprint, site.mouth);
            let foreign = !job.sent
                && foreign_near(view, cell, |q| {
                    s.own_shell.contains(&q) || all.contains(&q) || outside.contains(&q)
                        || self.camp.owned.iter().any(|(o, _)| *o == q)
                        || self.own_plugs.iter().any(|(_, o)| *o == q)
                });
            let why = checked.err().or(foreign.then_some("other_build"));
            if let Some(why) = why {
                s.failed.push(cell);
                self.skip_cell(s, cell, why, feet);
                self.work_still();
                self.work_hold(WORKING, now);
                return true;
            }
        }

        let ready = if job.act == Act::Strip && job.working {
            view.sees(feet, cell, INTERACTION_DISTANCE)
        } else {
            can_do(view, site, &job, feet, if job.working { INTERACTION_DISTANCE } else { REACH })
        };
        if !job.working {
            let stance = job.stance.unwrap_or(here);
            let settled = here == stance || (job.act == Act::Carve && flat(here, cell) <= 1);
            if ready && settled {
                job.working = true;
                job.since = now;
            } else if let Some(&(_, step)) = reach.iter().find(|(c, _)| *c == stance) {
                s.job = Some(job);
                self.work_walk(step, now);
                return true;
            } else {
                s.failed.push(cell);
                if s.swap == Some(cell) {
                    s.holes.push(cell);
                    s.swap = None;
                }
                self.work_still();
                self.work_hold(WORKING, now);
                return true;
            }
        } else if !ready && !job.sent {
            job.working = false;
            s.job = Some(job);
            self.work_still();
            self.work_hold(WORKING, now);
            return true;
        }

        let mouth = site.mouth;
        self.work_still();
        let mut issued = false;
        let what = match job.act {
            Act::Carve | Act::Strip => {
                let need = yield_of(&job.block).map_or(0, |(_, t)| t);
                if !view.air(cell) && self.work_tool(view, player, need) {
                    self.mine = Some(cell);
                    self.mine_exact = true;
                    self.survival.night_work.cut = Some(cell);
                    issued = true;
                }
                "Sealed work: digging to the home plan"
            }
            Act::Place => {
                if let Some(slot) = slot_of(player, &job.block) {
                    if let Some((support, face)) = view.support(feet, cell, INTERACTION_DISTANCE, job.floor_only())
                        && equip(player, slot, view.stream.local_player_runtime_id())
                        && now >= self.next_action
                    {
                        self.own_plugs.retain(|(_, c)| *c != cell);
                        self.use_block = Some((support, true));
                        self.use_face = Some(face);
                        issued = true;
                    }
                } else if !job.sent {
                    self.work_hold(WORKING, now);
                    return true;
                }
                "Sealed work: building to the home plan"
            }
            Act::Toggle => {
                close(player);
                close_free_click(self, cell, now);
                "Sealed work: shutting the inner door"
            }
            Act::Bank => {
                let ledger = player.inventory.ledger();
                if ledger.window_position() == Some(cell) {
                    let take = job.block == "take";
                    let keep = KEEP_COBBLE.max(l.materials.fill_reserve);
                    let had = self.continuity.pending.is_some();
                    if !self.sealed_bank_step(player, cell, take, keep, now) {
                        close(player);
                        if job.sent {
                            s.count("store");
                        }
                        self.work_event("sealed_work_stored", "home", feet,
                            json!({"cell": cell, "mode": job.block, "moved": job.sent, "stored": self.camp.stored}));
                        self.work_hold(WORKING, now);
                        return true;
                    }
                    if !had && self.continuity.pending.is_some() && !job.sent {
                        job.sent = true;
                        self.begin_work(s, player, feet);
                    }
                } else if ledger.window_kind().is_some() {
                    close(player);
                } else {
                    close_free_click(self, cell, now);
                }
                "Sealed work: using our chest"
            }
        };
        if issued {
            job.sent = true;
            let list = &mut self.survival.night_work.issued;
            list.retain(|i| i.job.cell != cell);
            list.push(Issued { mouth, job: job.clone(), at: now });
        }
        s.job = Some(job);
        self.work_hold(what, now);
        true
    }

    /// Where a camp fixture planned at `planned` goes. A fixture of ours
    /// already in the room is kept. Then the blueprint's spot, and last the
    /// nearest free floor cell.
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
        if let Some((c, _)) = self.camp.owned.iter().find(|(c, k)| {
            k == kind && !taken.contains(c) && site.cavity.contains(c) && id(*c).is_some_and(|a| holds(a, kind))
        }) {
            return *c;
        }
        let mut avoid: HashSet<Cell> = HashSet::new();
        if let Some(plan) = self.saved_plan() {
            let open = |c: &Cell| site.cavity.contains(c) && !taken.contains(c) && id(*c) == Some(AIR);
            let spot = if kind == TORCH {
                plan.torches.iter().map(|e| e.cell).find(open)
            } else {
                plan.alcove(kind).and_then(|a| a.cells.first().copied()).filter(open)
            };
            if let Some(c) = spot
                && (kind == TORCH || !self.closes_home_passage(stream, collisions, &[c]))
            {
                return c;
            }
            avoid = plan.filled();
            avoid.extend(plan.alcoves.iter().flat_map(|a| a.cells.iter().copied()));
            avoid.extend(plan.rest);
        }
        if site.cavity.contains(&planned) && !taken.contains(&planned) && !avoid.contains(&planned) {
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
                    && !avoid.contains(&c)
                    && id(c) == Some(AIR)
                    && id(up(c, 1)) == Some(AIR)
                    && !self.closes_home_passage(stream, collisions, &[c])
            })
            .min_by_key(|&c| (flat(c, planned), c))
            .unwrap_or(planned)
    }

    /// The blueprint's cells for the chest and the furnace, and every cell
    /// it keeps for something.
    pub(in crate::play::gear) fn blueprint_fixture_spots(&self) -> (Option<Cell>, Option<Cell>, HashSet<Cell>) {
        let Some(plan) = self.saved_plan() else {
            return Default::default();
        };
        let spot = |kind: &str| plan.alcove(kind).and_then(|a| a.cells.first().copied());
        let mut reserved = plan.filled();
        reserved.extend(plan.alcoves.iter().flat_map(|a| a.cells.iter().copied()));
        reserved.extend(plan.rest);
        (spot(CHEST), spot(FURNACE), reserved)
    }

    /// The blueprint's open cell for the table.
    pub(in crate::play::gear) fn blueprint_table_cell(&self, stream: &WorldStream, collisions: &PhysicsCollisionRegistries) -> Option<Cell> {
        let plan = self.saved_plan()?;
        let site = self.shelter.as_ref()?;
        let c = *plan.alcove(TABLE)?.cells.first()?;
        (site.cavity.contains(&c)
            && terrain::identifier(stream, collisions, c) == Some(AIR)
            && !self.closes_home_passage(stream, collisions, &[c]))
        .then_some(c)
    }

    /// Where the camp's bed belongs. A bed already in the room is kept.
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
        let bed = |c: Cell| id(c) == Some(BED) && beside(c).into_iter().any(|q| id(q) == Some(BED));
        if bed(planned) {
            return planned;
        }
        if let Some((c, _)) = self.camp.owned.iter().find(|(c, k)| k == BED && site.cavity.contains(c) && bed(*c)) {
            return *c;
        }
        let fits = |c: Cell| {
            site.cavity.contains(&c)
                && id(c) == Some(AIR)
                && beside(c).into_iter().any(|q| site.cavity.contains(&q) && id(q) == Some(AIR))
        };
        if let Some(plan) = self.saved_plan()
            && let Some(a) = plan.alcove(BED)
            && a.cells.len() == 2
            && a.cells.iter().all(|&c| fits(c))
        {
            return a.cells[0];
        }
        if site.cavity.is_empty() || fits(planned) {
            return planned;
        }
        let Some((_, floor)) = site.room_floor() else {
            return planned;
        };
        let mut cells: Vec<Cell> = floor.into_iter().filter(|&c| site.local_coords(c).2 != 0 && fits(c)).collect();
        cells.sort_by_key(|&c| (std::cmp::Reverse(site.local_coords(c).0), c));
        cells
            .into_iter()
            .find(|&c| {
                beside(c).into_iter().any(|q| {
                    site.cavity.contains(&q) && id(q) == Some(AIR) && !self.closes_home_passage(stream, collisions, &[c, q])
                })
            })
            .unwrap_or(planned)
    }
}

enum Choice {
    Job(Job),
    Craft((&'static str, &'static str), Option<Cell>, Option<Cell>),
    Idle(&'static str),
}

fn close_free_click(gear: &mut Gear, c: Cell, now: Duration) {
    if now >= gear.next_action {
        gear.use_block = Some((c, false));
        gear.use_face = None;
    }
}

/// Whether no more stone can come out of the gallery.
fn gallery_spent(plan: &Blueprint, room: &HashSet<Cell>, player: &PlayerState, l: &Layout) -> bool {
    count(player, is_cobble) >= l.gallery.cobblestone_target
        || plan.gallery.iter().all(|e| e.role == "ore" || room.contains(&e.cell))
}
