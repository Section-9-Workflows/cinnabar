//! Sealed work inside a night pocket. The player stays in its column.

use super::*;

const POCKET_COBBLE: u32 = 16;

impl Gear {
    fn pocket_session(&self) -> Option<&Session> {
        self.survival
            .night_work
            .session
            .as_ref()
            .filter(|s| s.place == "pocket")
    }

    /// Whether `c` belongs to a pocket this work widened.
    pub(in crate::play::gear) fn pocket_work_cell(&self, c: Cell) -> bool {
        self.dig_pocket_step == 6
            && self
                .pocket_session()
                .is_some_and(|s| s.cells.len() > 2 && s.cells.contains(&c))
    }

    /// The column a widened pocket is judged from, should the player drift
    /// into a cell cut beside it.
    pub(in crate::play::gear) fn pocket_work_base(&self, base: Cell) -> Cell {
        match self.pocket_session() {
            Some(s) if self.pocket_work_cell(base) => s.anchor,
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
        self.pocket_work_cell(base)
            && self
                .pocket_session()
                .is_some_and(|s| pocket_closed(stream, collisions, s))
    }

    pub(in crate::play::gear) fn pocket_night_work(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        base: Cell,
        now: Duration,
    ) -> bool {
        let mut s = match self.survival.night_work.session.take() {
            Some(s) if s.place == "pocket" && s.anchor == base => s,
            other => {
                if let Some(mut old) = other {
                    self.stop_work(&mut old, "hold_ended", player, feet, now);
                }
                if !self.dark || !self.hide_sealed {
                    return false;
                }
                let mut s = Session::new("pocket", "night", base, now);
                s.health = self.health_fraction;
                s.cells = HashSet::from([base, up(base, 1)]);
                s
            }
        };
        s.seen = now;
        let view = View::new(stream, collisions);
        self.track_sealed_choice(&s, player, now);
        let busy = self.pocket_work_tick(&mut s, &view, player, feet, now);
        self.survival.night_work.session = Some(s);
        busy
    }

    fn pocket_work_tick(
        &mut self,
        s: &mut Session,
        view: &View<'_>,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let (stream, collisions) = (view.stream, view.collisions);
        // A cut counts even when it lands after the job was dropped.
        let landed: Vec<Cell> = s.holes.iter().copied().filter(|&c| view.air(c)).collect();
        for c in landed {
            s.holes.retain(|&h| h != c);
            s.count("mine");
            s.picked += 1;
            self.remember_cut(c);
            let block = s.job.as_ref().filter(|j| j.cell == c).map(|j| j.block.clone());
            if block.is_some() {
                s.job = None;
            }
            self.work_event("sealed_work_cut", s.place, feet,
                json!({"task": "mine", "cell": c, "block": block, "pocket_cells": s.cells.len()}));
        }
        let hurt = self.hurt_since(s.since, &mut s.health);
        if s.stopped.is_none() {
            let stop = if hurt {
                Some("damage")
            } else if intruder(stream, &s.cells) {
                Some("mob_inside")
            } else if !pocket_closed(stream, collisions, s) {
                Some("seal_broken")
            } else if self.after_dawn || !self.dark {
                Some("dawn")
            } else if s.failed.len() >= MAX_FAILURES {
                Some("too_many_failures")
            } else {
                None
            };
            if let Some(reason) = stop {
                self.stop_work(s, reason, player, feet, now);
            }
        }
        if floor_cell(feet) != s.anchor && s.cells.len() > 2 {
            self.work_walk(s.anchor, now);
            return true;
        }
        if s.stopped.is_some() || now.saturating_sub(s.since) < SETTLE {
            return false;
        }
        let pause = self.work_yields(s, view, feet, now).or_else(|| {
            self.nearest_remote_player(stream, feet, 64.)
                .is_some()
                .then_some("player_near")
        });
        if let Some(reason) = pause {
            self.pause_work(s, reason, player, feet);
            return false;
        }
        self.resume_work(s, feet);
        if s.craft.is_some() {
            return self.sealed_craft_tick(s, view, &[], player, feet, now);
        }
        if s.job.is_none() && now < s.retry_at {
            return false;
        }

        let own = self.own_structure_cells(stream.current_dimension());
        let guard = Guard {
            view,
            own_shell: HashSet::new(),
            foreign: Vec::new(),
            monument: self.monument_cells(),
            thick: self.shell_keep_thick(),
        };
        let tier = pick_tier(player);
        let cobble = count(player, is_cobble);
        let budget = s.picked < pick_budget(tier);
        let check = |c: Cell, cells: &HashSet<Cell>| -> Result<(), &'static str> {
            let id = view.id(c).ok_or("unloaded")?;
            if !(is_ore(id) || matches!(id, "minecraft:stone" | "minecraft:deepslate")) {
                return Err("not_stone");
            }
            let (drop, need) = yield_of(id).ok_or("not_stone")?;
            if tier < need {
                return Err("no_pickaxe");
            }
            if !budget {
                return Err("pickaxe_budget");
            }
            if !is_ore(id) && cobble >= POCKET_COBBLE {
                return Err("enough_cobblestone");
            }
            if !has_room_for(player, drop) {
                return Err("inventory_full");
            }
            if let Some(why) = guard.refusal(c, |n| cells.contains(&n)) {
                return Err(why);
            }
            if terrain::first_constructed(stream, collisions, c, &own).is_some() {
                return Err("other_build");
            }
            Ok(())
        };

        if let Some(job) = s.job.as_ref() {
            let cell = job.cell;
            let why = if now.saturating_sub(job.since) >= job.limit() {
                Some("cut_timeout")
            } else {
                check(cell, &s.cells).err()
            };
            if let Some(why) = why {
                s.failed.push(cell);
                s.job = None;
                self.skip_cell(s, cell, why, feet);
            }
        }
        if s.job.is_none() {
            // A pocket has no shell to patch. Crafting comes next.
            let bench = craft::Bench { wants_torches: true, ..Default::default() };
            if let Some(next) = craft::next_craft(player, &bench, &s.craft_failed) {
                self.begin_work(s, player, feet);
                self.start_sealed_craft(s, next, None, None, now);
                return self.sealed_craft_tick(s, view, &[], player, feet, now);
            }
            let sides = beside(s.anchor);
            // The dawn exit climbs out over one of these, so one stays.
            let stair = sides.into_iter().find(|&c| {
                !s.cells.contains(&c)
                    && view.natural(c)
                    && [up(c, 1), up(c, 2)].into_iter().all(|q| view.air(q) || view.natural(q))
            });
            let spare: Vec<Cell> = sides.into_iter().filter(|&c| stair.is_some_and(|k| k != c)).collect();
            let mut order: Vec<Cell> = sides.into_iter().map(|c| up(c, 1)).chain(spare.iter().copied()).collect();
            // One step down beside the column, once the cell over it is open.
            order.extend(spare.iter().filter(|&&c| view.air(c) && s.cells.contains(&c)).map(|&c| up(c, -1)));
            order.sort_by_key(|&c| !view.id(c).is_some_and(is_ore));
            let mut waiting = if tier == 0 { "no_pickaxe" } else { "no_safe_stone" };
            let mut next = None;
            let mut refused = Vec::new();
            for c in order {
                if s.failed.contains(&c) || view.air(c) {
                    continue;
                }
                match check(c, &s.cells) {
                    Ok(()) if view.sees(feet, c, REACH) => {
                        next = Some(c);
                        break;
                    }
                    Ok(()) => {}
                    Err(why @ ("no_pickaxe" | "pickaxe_budget" | "enough_cobblestone" | "inventory_full")) => waiting = why,
                    Err("not_stone") => {}
                    Err(why) => refused.push((c, why)),
                }
            }
            for (c, why) in refused {
                self.skip_cell(s, c, why, feet);
            }
            let Some(cell) = next else {
                self.idle_work(s, waiting, player, feet, now);
                return false;
            };
            self.begin_work(s, player, feet);
            s.cells.insert(cell);
            if !s.holes.contains(&cell) {
                s.holes.push(cell);
            }
            let mut job = Job::new(Act::Carve, cell, view.id(cell).unwrap_or_default(), "mine", "pocket");
            job.since = now;
            job.working = true;
            s.job = Some(job);
            s.idle = "";
        }
        let Some(job) = s.job.as_ref() else {
            return false;
        };
        let cell = job.cell;
        self.work_still();
        if self.work_tool(view, player, 1) {
            self.mine = Some(cell);
            self.mine_exact = true;
        }
        self.work_hold("Sealed work: mining stone beside our night pocket", now);
        true
    }
}

/// Whether every face around the pocket's cells is solid. The original
/// walls are judged as the pocket owner judges them.
fn pocket_closed(stream: &WorldStream, collisions: &PhysicsCollisionRegistries, s: &Session) -> bool {
    s.cells.iter().all(|&c| {
        let original = c == s.anchor || c == up(s.anchor, 1);
        FACES.iter().all(|&f| {
            let q = add(c, f);
            s.cells.contains(&q)
                || terrain::identifier(stream, collisions, q).is_some_and(|id| {
                    if original {
                        super::super::super::survival::pocket_solid_id(id)
                    } else {
                        terrain::shelter_shell_solid(id)
                    }
                })
        })
    })
}
