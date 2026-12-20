//! Leaving a dig-in by the way the player came in.
use super::super::{Gear, close, select_tool, strategy::Objective, terrain};
use super::cuts::{clearable, natural_surroundings_exempt, soft_clearable};
use super::hide::beside_fluid;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

const LEAVING: &str = "Leaving the shelter by the way in";
/// Steps remembered, enough for a shaft and a tunnel behind it.
const TRAIL: usize = 96;
/// Sky light from which a cell counts as outside.
const OUTSIDE: u8 = 10;
/// Longest time on one step. A cobblestone plug takes about ten seconds by hand.
const STEP_LIMIT: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(in super::super) struct Trail {
    /// Cells walked through, oldest first, without loops.
    cells: Vec<[i32; 3]>,
    was_hidden: bool,
    pub(in super::super) out: Option<WayOut>,
}

pub(in super::super) struct WayOut {
    /// Cells still to walk, the next one last.
    steps: Vec<[i32; 3]>,
    since: Duration,
    /// One committed step away from a mob found at the way out, instead of
    /// opening several sides of the same cell on successive attempts.
    detour: Option<[i32; 3]>,
    /// Lowest number of shut cells seen for the current step and its
    /// headroom, used to credit a block that really opened.
    lowest_shut: Option<(Vec<[i32; 3]>, usize)>,
}

impl Trail {
    fn record(&mut self, cell: [i32; 3]) {
        if let Some(last) = self.cells.last_mut() {
            if (last[0], last[2]) == (cell[0], cell[2]) {
                // A jump enters a cell high and then lands in it.
                last[1] = last[1].min(cell[1]);
                return;
            }
            if (last[0] - cell[0]).abs() > 2 || (last[2] - cell[2]).abs() > 2 {
                // Moved by the server.
                self.cells.clear();
            }
        }
        if let Some(seen) = self
            .cells
            .iter()
            .position(|c| (c[0], c[2]) == (cell[0], cell[2]) && (c[1] - cell[1]).abs() <= 1)
        {
            self.cells.truncate(seen + 1);
            return;
        }
        if self.cells.len() >= TRAIL {
            self.cells.remove(0);
        }
        self.cells.push(cell);
    }
}

impl Gear {
    /// Trail cells saved next to `own_plugs`, with their dimension.
    pub(crate) fn trail_snapshot(&self, dimension: i32) -> serde_json::Value {
        serde_json::json!({
            "dimension": dimension,
            "cells": self.trail.cells,
        })
    }

    /// Validate a saved trail. A wrong shape, an over-long list or a missing
    /// dimension gives an empty trail rather than a panic.
    pub(crate) fn restore_trail(&mut self, value: &serde_json::Value) {
        self.pending_trail = None;
        let Some(dimension) = value["dimension"].as_i64().and_then(|d| i32::try_from(d).ok())
        else {
            return;
        };
        let Some(cells) = value["cells"].as_array() else {
            return;
        };
        if cells.len() > TRAIL {
            return;
        }
        let cells: Option<Vec<[i32; 3]>> = cells
            .iter()
            .map(|v| serde_json::from_value::<[i32; 3]>(v.clone()).ok())
            .collect();
        if let Some(cells) = cells {
            self.pending_trail = Some((dimension, cells));
        }
    }

    /// Adopt the restored trail only when cover was resumed in the same
    /// dimension and the player is still in its last cell.
    pub(in super::super) fn adopt_pending_trail(
        &mut self,
        dimension: i32,
        feet: [f32; 3],
    ) {
        let Some((saved_dim, cells)) = self.pending_trail.take() else {
            return;
        };
        if saved_dim != dimension {
            return;
        }
        let Some(last) = cells.last() else {
            return;
        };
        let column = feet.map(|v| v.floor() as i32);
        if (last[0] - column[0]).abs() > 0
            || (last[2] - column[2]).abs() > 0
            || (last[1] - column[1]).abs() > 1
        {
            return;
        }
        self.trail.cells = cells;
        self.trail.was_hidden = true;
        self.trail.out = None;
    }

    /// After a dig-in ends, open its plugs and walk back out along the steps
    /// that led in. Returns true while that needs the tick. Gives up, leaving
    /// the ordinary tunnelling to take over, when a mob or fluid is in the way.
    pub(in super::super) fn walk_out(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        blocked: bool,
    ) -> bool {
        let base = [
            feet[0].floor() as i32,
            (feet[1] + 0.05).floor() as i32,
            feet[2].floor() as i32,
        ];
        let hidden = self.hide.is_some();
        let left = self.trail.was_hidden && !hidden;
        self.trail.was_hidden = hidden;
        if left && !self.burrow_away_used {
            self.trail.out = self.way_out(stream, base, now);
        }
        if self.trail.out.is_none() || hidden {
            self.trail.out = None;
            self.trail.record(base);
            return false;
        }
        let failure = if blocked {
            Some("threat")
        } else {
            self.step_out(stream, collisions, player, base, now)
        };
        if let Some(reason) = failure {
            self.trail.out = None;
            self.events.push(serde_json::json!({
                "kind": "way_out_ended", "reason": reason, "position": feet,
            }));
            return false;
        }
        self.pursue(Objective::Escape, LEAVING);
        self.note(LEAVING);
        true
    }

    /// The steps back to the last cell under open sky, if the player is under
    /// cover and can climb every one of them.
    fn way_out(&mut self, stream: &WorldStream, base: [i32; 3], now: Duration) -> Option<WayOut> {
        self.trail.record(base);
        let outside = |c: &[i32; 3]| {
            stream
                .solved_light_at([c[0] as f32 + 0.5, c[1] as f32 + 1., c[2] as f32 + 0.5])
                .is_some_and(|(_, sky)| sky >= OUTSIDE)
        };
        if outside(&base) {
            return None;
        }
        let exit = self.trail.cells.iter().rposition(outside)?;
        let steps = self.trail.cells[exit..self.trail.cells.len() - 1].to_vec();
        let climbable = self.trail.cells[exit..]
            .windows(2)
            .all(|pair| pair[0][1] - pair[1][1] <= 1);
        self.events.push(serde_json::json!({
            "kind": "way_out_planned", "from": base, "exit": self.trail.cells[exit],
            "steps": steps.len(), "climbable": climbable,
        }));
        climbable.then_some(WayOut {
            steps,
            since: now,
            detour: None,
            lowest_shut: None,
        })
    }

    /// Open and take the next step. Returns why the way out has ended, if it has.
    fn step_out(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        base: [i32; 3],
        now: Duration,
    ) -> Option<&'static str> {
        let shell = self.refuge_shell(stream.current_dimension());
        let feet = [base[0] as f32 + 0.5, base[1] as f32, base[2] as f32 + 0.5];
        let existing = self.trail.out.as_ref()?;
        let mob = stream.authority().remote_actors().find(|a| {
            crate::play::observer::hostile(a)
                && existing.steps.iter().any(|c| {
                    (a.position[0] - c[0] as f32 - 0.5).hypot(a.position[2] - c[2] as f32 - 0.5)
                        < 4.
                        && (a.position[1] - c[1] as f32).abs() < 3.
                })
        });
        let new_detour = if mob.is_some() && existing.detour.is_none() {
            self.detour_heading(
                stream,
                collisions,
                player,
                feet,
                mob.map(|a| a.position).unwrap_or(feet),
            )
        } else {
            None
        };
        let out = self.trail.out.as_mut()?;
        // Also drop steps the walker skipped.
        if let Some(reached) = out
            .steps
            .iter()
            .position(|c| (c[0], c[2]) == (base[0], base[2]) && base[1] >= c[1])
        {
            out.steps.truncate(reached);
            out.since = now;
        }
        if out.detour == Some(base) {
            out.detour = None;
            out.since = now;
        }
        if let Some(cell) = new_detour {
            out.detour = Some(cell);
            self.events.push(serde_json::json!({
                "kind": "way_out_detour", "reason": "mob_at_the_way_out",
                "position": feet, "step": cell,
            }));
        } else if mob.is_some() && out.detour.is_none() {
            return Some("mob_at_the_way_out");
        }
        let detour = out.detour;
        let Some(next) = detour.or_else(|| out.steps.last().copied()) else {
            return Some("outside");
        };
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let open = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                )
            )
        };
        // Headroom for the jump first, then the body cells from the top down.
        let mut cells = Vec::new();
        if next[1] > base[1] {
            cells.push([base[0], base[1] + 2, base[2]]);
        }
        cells.extend(
            (next[1]..=next[1].max(base[1]) + 1)
                .rev()
                .map(|y| [next[0], y, next[2]]),
        );
        let shut_cells: Vec<[i32; 3]> = cells.iter().copied().filter(|&p| !open(p)).collect();
        let shut_count = shut_cells.len();
        match &out.lowest_shut {
            Some((key, lowest)) if *key == cells => {
                if shut_count < *lowest {
                    out.since = now;
                    out.lowest_shut = Some((cells.clone(), shut_count));
                }
            }
            _ => out.lowest_shut = Some((cells.clone(), shut_count)),
        }
        if now.saturating_sub(out.since) > STEP_LIMIT {
            return Some("no_progress");
        }
        if detour.is_none()
            && ((next[0] - base[0]).abs() > 1
                || (next[2] - base[2]).abs() > 1
                || next[1] > base[1] + 1)
        {
            return Some("off_the_way");
        }
        let shut = shut_cells.into_iter().next();
        if let Some(cell) = shut {
            // Cobblestone counts as someone's build, except where it fills a
            // hole this player cut: that is its own plug.
            let dimension = stream.current_dimension();
            let mut plugs: Vec<_> = self
                .hide_dug
                .iter()
                .copied()
                .filter(|&p| id(p) == Some("minecraft:cobblestone"))
                .collect();
            // After a restart hide_dug is empty, but a cobblestone plug this
            // player placed is remembered in own_plugs and may be reopened.
            plugs.extend(
                self.own_plugs
                    .iter()
                    .filter(|(d, p)| {
                        *d == dimension && id(*p) == Some("minecraft:cobblestone")
                    })
                    .map(|(_, p)| *p),
            );
            plugs.sort_unstable();
            plugs.dedup();
            let legal = (plugs.contains(&cell)
                || id(cell).is_some_and(|id| clearable(id) || soft_clearable(id)))
                && shell.binary_search(&cell).is_err()
                && !beside_fluid(stream, collisions, cell, true)
                && natural_surroundings_exempt(stream, collisions, cell, &plugs);
            if !legal {
                return Some(if beside_fluid(stream, collisions, cell, true) {
                    "flooded"
                } else {
                    "closed"
                });
            }
        }
        close(player);
        if let Some(cell) = shut {
            let soft = id(cell).is_some_and(soft_clearable);
            select_tool(player, if soft { "_shovel" } else { "_pickaxe" });
            self.mine = Some(cell);
            self.mine_exact = true;
        }
        self.goal = Some([next[0] as f32 + 0.5, next[1] as f32, next[2] as f32 + 0.5]);
        None
    }
}
