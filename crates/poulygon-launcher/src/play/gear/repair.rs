//! Repair after an accidental structure encounter.
//!
//! The proximity guard stops most digging near other players'
//! builds, but a base walled in plain stone or dirt reads as
//! natural terrain until the bot breaks into it. When a cleared
//! block turns out to sit beside constructed blocks, the gear
//! stops, plugs the breach with solid blocks from its own
//! inventory (nearest the structure first), and backs out.
//! The encounter and its outcome are journal events, so the
//! owner can see where it happened and whether it was sealed.

use super::strategy::Objective;
use super::{Gear, equip, items, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

pub(super) struct Repair {
    pub cells: Vec<[i32; 3]>,
    pub anchor: [i32; 3],
    pub started: Duration,
    pub target_since: Duration,
    pub target: Option<[i32; 3]>,
    pub total: usize,
    /// Cells given up because no placement landed while in reach.
    pub skipped: usize,
    /// Whether this job ever actually sent a placement.
    pub placement_sent: bool,
    /// Short reason for the last skipped cell, for the outcome event.
    pub skip_reason: Option<String>,
    /// A fill of the player's own refuge shell, rather than a structure breach.
    pub shell: bool,
}

/// Solid blocks a fill may use, most expendable first.
const FILL_PRIORITY: &[&str] = &[
    "minecraft:dirt",
    "minecraft:cobblestone",
    "minecraft:cobbled_deepslate",
    "minecraft:stone",
    "minecraft:deepslate",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
    "minecraft:sand",
    "minecraft:gravel",
];

/// Horizontal distance from a fill cell inside which a cell that takes no
/// block for ten seconds is skipped.
const SKIP_RANGE: f32 = 8.0;

fn fill_material(player: &PlayerState) -> Option<(u8, String)> {
    let carried: Vec<(u8, &str)> = items(player)
        .filter(|(_, _, count)| *count > 0)
        .map(|(slot, id, _)| (slot, id))
        .collect();
    for wanted in FILL_PRIORITY {
        if let Some((slot, _)) = carried.iter().find(|(_, id)| id == wanted) {
            return Some((*slot, (*wanted).to_string()));
        }
    }
    carried
        .iter()
        .find(|(_, id)| id.ends_with("_planks") || id.ends_with("_log"))
        .map(|(slot, id)| (*slot, (*id).to_string()))
}

impl Gear {
    /// Begin sealing an excavation that broke beside another
    /// player's structure. Called by the progress tracker when
    /// a cleared block is confirmed next to constructed blocks.
    pub fn begin_repair(&mut self, cells: Vec<[i32; 3]>, anchor: [i32; 3], now: Duration) {
        if cells.is_empty() || self.repair.is_some() {
            return;
        }
        let total = cells.len();
        self.events.push(serde_json::json!({
            "kind": "structure_encountered",
            "position": anchor,
            "cells": total,
        }));
        self.repair = Some(Repair {
            cells,
            anchor,
            started: now,
            target_since: now,
            target: None,
            total,
            skipped: 0,
            placement_sent: false,
            skip_reason: None,
            shell: false,
        });
    }

    /// Begin filling open `cells` of the player's own refuge shell, whose
    /// door is at `mouth`. Uses the same fill job as a structure breach.
    pub(super) fn begin_shell_repair(
        &mut self,
        cells: Vec<[i32; 3]>,
        mouth: [i32; 3],
        now: Duration,
    ) {
        if cells.is_empty() || self.repair.is_some() {
            return;
        }
        let total = cells.len();
        self.repair = Some(Repair {
            cells,
            anchor: mouth,
            started: now,
            target_since: now,
            target: None,
            total,
            skipped: 0,
            placement_sent: false,
            skip_reason: None,
            shell: true,
        });
    }

    fn end_repair(&mut self, job: &Repair, reason: &str) {
        let reason = if reason == "sealed" && job.skipped > 0 {
            "skipped"
        } else {
            reason
        };
        self.events.push(serde_json::json!({
            "kind": "structure_repaired",
            "position": job.anchor,
            "reason": reason,
            "placement_sent": job.placement_sent,
            "skip_reason": job.skip_reason,
            "filled": job.total.saturating_sub(job.cells.len() + job.skipped),
            "skipped": job.skipped,
            "remaining": job.cells.len(),
        }));
    }

    /// Run the repair job for one tick; returns true while the
    /// job owns the tick. Badly hurt bots pause the job and let
    /// survival logic run instead.
    pub(super) fn repair_active(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(mut job) = self.repair.take() else {
            return false;
        };
        if self.health_fraction.is_some_and(|h| h <= 0.25) {
            self.repair = Some(job);
            return false;
        }
        if now.saturating_sub(job.started) > Duration::from_secs(180) {
            self.end_repair(&job, "timeout");
            return false;
        }
        job.cells
            .retain(|c| terrain::identifier(stream, collisions, *c) == Some("minecraft:air"));
        if job.cells.is_empty() {
            self.end_repair(&job, "sealed");
            return false;
        }
        let Some((slot, material)) = fill_material(player) else {
            self.end_repair(&job, "no_material");
            return false;
        };
        let feet_cell = feet.map(|v| v.floor() as i32);
        let target = job
            .cells
            .iter()
            .filter(|c| **c != feet_cell && **c != [feet_cell[0], feet_cell[1] + 1, feet_cell[2]])
            .min_by_key(|c| {
                (c[0] - job.anchor[0]).abs()
                    + (c[1] - job.anchor[1]).abs()
                    + (c[2] - job.anchor[2]).abs()
            })
            .copied();
        let Some(target) = target else {
            self.repair = Some(job);
            return false;
        };
        if job.target != Some(target) {
            job.target = Some(target);
            job.target_since = now;
        }
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.repair = Some(job);
            self.note("Preparing fill material");
            return true;
        }
        let below = [target[0], target[1] - 1, target[2]];
        let below_solid = terrain::identifier(stream, collisions, below)
            .is_some_and(|id| id != "minecraft:air");
        // A roof hole opens into the passage below: the top of that block
        // cannot be clicked. Find a real solid neighbour and the face that
        // looks into the hole, as cap_shaft does.
        let mut support_face = None;
        if below_solid {
            support_face = Some((below, 1));
        } else {
            let solid = |p: [i32; 3]| {
                terrain::identifier(stream, collisions, p)
                    .is_some_and(|id| id != "minecraft:air")
            };
            let options = [
                ([target[0] + 1, target[1], target[2]], 4),
                ([target[0] - 1, target[1], target[2]], 5),
                ([target[0], target[1], target[2] + 1], 2),
                ([target[0], target[1], target[2] - 1], 3),
                ([target[0], target[1] + 1, target[2]], 0),
                ([target[0], target[1] - 1, target[2]], 1),
            ];
            support_face = options.into_iter().find(|(cell, face)| {
                solid(*cell)
                    && terrain::stand_for_fill_face(
                        stream,
                        collisions,
                        target,
                        *cell,
                        *face,
                        feet,
                    )
                    .is_some()
            });
        }
        let (support, face) = support_face.unwrap_or((below, 1));
        let stand = if below_solid {
            terrain::stand_beside(stream, collisions, target, feet)
        } else {
            terrain::stand_for_fill_face(stream, collisions, target, support, face, feet)
        }
        .unwrap_or_else(|| {
            [
                target[0] as f32 + 1.5,
                target[1] as f32,
                target[2] as f32 + 0.5,
            ]
        });
        self.goal = Some(stand);
        let horizontal =
            (feet[0] - (target[0] as f32 + 0.5)).hypot(feet[2] - (target[2] as f32 + 0.5));
        let stand_gap = (feet[0] - stand[0]).hypot(feet[2] - stand[2]);
        let stand_dy = (feet[1] - stand[1]).abs();
        // The skip clock runs only near the cell; walking there from afar
        // is bounded by the job timeout instead.
        if horizontal > SKIP_RANGE {
            job.target_since = now;
        }
        if now.saturating_sub(job.target_since) > Duration::from_secs(10) {
            // Near the cell but no placement lands (no reachable face);
            // skip this cell once, with a short reason, and move on.
            job.cells.retain(|c| *c != target);
            job.skipped += 1;
            job.skip_reason = Some(if below_solid {
                "no_visible_face".into()
            } else {
                "no_solid_face".into()
            });
            job.target = None;
            self.repair = Some(job);
            return true;
        }
        if horizontal < 0.95
            || horizontal > 3.5
            || (below_solid && stand_dy > 0.6 && stand_gap > 0.5)
        {
            self.note("Stepping into position to repair the excavation");
            self.repair = Some(job);
            return true;
        }
        job.placement_sent = true;
        if job.shell {
            self.shell_repair_sent = true;
        }
        self.use_block = Some((support, true));
        self.use_face = Some(face);
        self.pursue(Objective::Escape, "Repairing an accidental excavation");
        self.note(&format!(
            "Sealing the excavation with {}",
            material.trim_start_matches("minecraft:")
        ));
        self.repair = Some(job);
        true
    }
}
