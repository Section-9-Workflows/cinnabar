//! Crafting from carried items while sealed in.

use super::super::super::crafting::{
    is_bed, is_log, matching_wool_count, sealed_craft_needs_table, sealed_craft_ready,
};
use super::super::planks;
use super::*;

const CRAFT_LIMIT: Duration = Duration::from_secs(30);

pub(super) struct Making {
    item: &'static str,
    /// The item this step leads to.
    goal: &'static str,
    table: Option<Cell>,
    stance: Option<Cell>,
    since: Duration,
    begun: bool,
}

/// What the surroundings allow this craft to aim for.
#[derive(Default)]
pub(super) struct Bench {
    /// A table standing in the sealed space.
    pub(super) table: Option<Cell>,
    /// A carried table could be set down here.
    pub(super) can_set_table: bool,
    pub(super) wants_door: bool,
    /// The mouth has no door, so the first door goes ahead of the chest.
    pub(super) door_first: bool,
    pub(super) wants_bed: bool,
    pub(super) wants_chest: bool,
    pub(super) wants_furnace: bool,
    pub(super) wants_torches: bool,
}

fn best_tier(player: &PlayerState, suffix: &str) -> u8 {
    items(player)
        .filter(|(_, id, _)| id.ends_with(suffix))
        .map(|(_, id, _)| tool_tier(id))
        .max()
        .unwrap_or(0)
}

/// The next recipe to run and the item it serves.
pub(super) fn next_craft(player: &PlayerState, bench: &Bench, failed: &[&'static str]) -> Option<(&'static str, &'static str)> {
    let n = |want: &str| count(player, |id| id == want);
    let boards = count(player, planks);
    let wood = boards + 4 * count(player, is_log);
    let sticks = n("minecraft:stick");
    let cobble = n("minecraft:cobblestone");
    let iron = n("minecraft:iron_ingot");
    let fuel = n("minecraft:coal") + n("minecraft:charcoal");
    let carried_table = n(TABLE) > 0;
    let bench_ok = bench.table.is_some() || (bench.can_set_table && (carried_table || wood >= 4));
    let table_cost = if bench.table.is_some() || carried_table { 0 } else { 4 };

    // (item, wanted, planks, sticks)
    let pick = pick_tier(player);
    let blade = best_tier(player, "_sword");
    let axe = best_tier(player, "_axe");
    let door_wanted = bench.wants_door && count(player, door) == 0;
    let bed_wanted = bench.wants_bed && count(player, is_bed) == 0 && matching_wool_count(player) >= 3;
    let wishes: [(&'static str, bool, u32, u32); 14] = [
        ("minecraft:iron_pickaxe", pick < 4 && iron >= 3, 0, 2),
        ("minecraft:stone_pickaxe", pick < 3 && cobble >= 3, 0, 2),
        ("minecraft:wooden_pickaxe", pick == 0, 3, 2),
        ("minecraft:iron_sword", blade < 4 && iron >= 2, 0, 1),
        ("minecraft:stone_sword", blade < 3 && cobble >= 2, 0, 1),
        ("minecraft:wooden_sword", blade == 0, 2, 1),
        ("minecraft:door", door_wanted && bench.door_first, 6, 0),
        ("minecraft:bed", bed_wanted, 3, 0),
        ("minecraft:chest", bench.wants_chest && n("minecraft:chest") == 0, 8, 0),
        ("minecraft:door", door_wanted && !bench.door_first, 6, 0),
        ("minecraft:torch", bench.wants_torches && fuel > 0 && n("minecraft:torch") < 2, 0, 1),
        ("minecraft:stone_axe", axe < 3 && cobble >= 3, 0, 2),
        ("minecraft:furnace", bench.wants_furnace && cobble >= 8 && n("minecraft:furnace") == 0, 0, 0),
        ("minecraft:shield", iron >= 1 && n("minecraft:shield") == 0, 6, 0),
    ];
    for (goal, wanted, need_boards, need_sticks) in wishes {
        if !wanted || failed.contains(&goal) {
            continue;
        }
        let at_table = sealed_craft_needs_table(goal);
        if at_table && !bench_ok {
            continue;
        }
        let stick_boards = if sticks < need_sticks { 2 } else { 0 };
        let setup = if at_table { table_cost } else { 0 };
        if wood < need_boards + stick_boards + setup {
            continue;
        }
        let step = if boards < need_boards + stick_boards + setup {
            "minecraft:planks"
        } else if setup > 0 {
            TABLE
        } else if stick_boards > 0 {
            "minecraft:stick"
        } else if at_table && bench.table.is_none() {
            // The caller sets the carried table down first.
            return Some((TABLE_FIRST, goal));
        } else {
            goal
        };
        if !failed.contains(&step) && sealed_craft_ready(player, step) {
            return Some((step, goal));
        }
    }
    None
}

/// Marks that the carried table has to stand before the craft can go on.
pub(super) const TABLE_FIRST: &str = "set_table_first";

impl Gear {
    pub(super) fn start_sealed_craft(
        &mut self,
        s: &mut Session,
        (item, goal): (&'static str, &'static str),
        table: Option<Cell>,
        stance: Option<Cell>,
        now: Duration,
    ) {
        let table = table.filter(|_| sealed_craft_needs_table(item));
        s.craft = Some(Making { item, goal, table, stance, since: now, begun: false });
        s.idle = "";
    }

    pub(super) fn end_sealed_craft(&mut self, player: &mut PlayerState) {
        self.end_sealed_recipe(player);
    }

    /// One tick of the running craft. `reach` is the indoor walk at home.
    pub(super) fn sealed_craft_tick(
        &mut self,
        s: &mut Session,
        view: &View<'_>,
        reach: &[(Cell, Cell)],
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(mut m) = s.craft.take() else {
            return false;
        };
        let mut result = Ok(false);
        if now.saturating_sub(m.since) >= CRAFT_LIMIT {
            result = Err("craft_timeout");
        } else if !m.begun {
            match m.table {
                Some(t) if !view.usable(feet, t) => {
                    let step = m.stance.and_then(|c| reach.iter().find(|(q, _)| *q == c));
                    if let Some(&(_, first)) = step {
                        s.craft = Some(m);
                        self.work_walk(first, now);
                        return true;
                    }
                    result = Err("table_unreachable");
                }
                _ => {
                    self.begin_sealed_recipe(now);
                    m.begun = true;
                }
            }
        }
        if m.begun && result.is_ok() {
            self.work_still();
            result = self.sealed_recipe_step(view.stream, view.collisions, player, feet, m.item, m.table, now);
        } else {
            self.work_still();
        }
        match result {
            Ok(false) => {
                s.craft = Some(m);
                let what = self.status.clone();
                self.work_hold(&what, now);
            }
            Ok(true) => {
                self.end_sealed_recipe(player);
                s.count("craft");
                self.work_event("sealed_work_crafted", s.place, feet,
                    json!({"task": "craft", "item": m.item, "for": m.goal, "table": m.table}));
                self.work_hold(WORKING, now);
            }
            Err(reason) => {
                self.end_sealed_recipe(player);
                s.craft_failed.push(m.goal);
                if m.item != m.goal {
                    s.craft_failed.push(m.item);
                }
                self.work_event("sealed_work_skipped", s.place, feet,
                    json!({"task": "craft", "item": m.item, "for": m.goal, "reason": reason}));
                self.work_hold(WORKING, now);
            }
        }
        true
    }
}
