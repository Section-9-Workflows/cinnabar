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
use super::{Gear, close, equip, items, terrain};
use crate::play::observer::pathfind::scaffold_item;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

pub(crate) struct Repair {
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
    /// Cached (target, support, face, stance) for the current fill, so the
    /// full stance search does not run again every tick.
    pub plan: Option<([i32; 3], [i32; 3], u8, [f32; 3])>,
    /// Temporary pillar column used to reach a high shell hole.
    pub pillar: Option<([i32; 3], u8, [i32; 3])>,
    pub pillar_target: Option<[i32; 3]>,
    pub pillar_since: Option<Duration>,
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
/// Highest level above a shell hole to which a temporary repair pillar may rise.
const MAX_PILLAR_RISE: i32 = 5;
/// Time allowed to build one pillar step before giving up on that stance.
const PILLAR_PATIENCE: Duration = Duration::from_secs(8);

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
            plan: None,
            pillar: None,
            pillar_target: None,
            pillar_since: None,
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
            plan: None,
            pillar: None,
            pillar_target: None,
            pillar_since: None,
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
        let scaffold_slot = items(player)
            .find(|(_, id, n)| *n > 0 && scaffold_item(id))
            .map(|(slot, _, _)| slot);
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
        let full_solid = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p).is_some_and(|id| {
                (terrain::natural_solid(id)
                    || terrain::shelter_shell_solid(id)
                    || matches!(
                        id,
                        "minecraft:dirt" | "minecraft:coarse_dirt" | "minecraft:grass_block"
                    ))
                    && !matches!(
                        id,
                        "minecraft:air"
                            | "minecraft:water"
                            | "minecraft:flowing_water"
                            | "minecraft:lava"
                            | "minecraft:flowing_lava"
                            | "minecraft:short_grass"
                            | "minecraft:tallgrass"
                            | "minecraft:fern"
                            | "minecraft:snow_layer"
                            | "minecraft:vine"
                            | "minecraft:leaf_litter"
                    )
                    && !id.contains("flower")
                    && !id.contains("torch")
                    && !id.ends_with("_carpet")
                    && !id.ends_with("_slab")
                    && !super::door(id)
            })
        };
        // Keep the chosen face and stance for this target until the target
        // or its support changes; the stance search is too costly to repeat.
        let stale = job.plan.as_ref().is_none_or(|(t, support, _, _)| {
            *t != target || !full_solid(*support)
        });
        if stale {
            let mut plan = None;
            if full_solid(below) {
                if let Some(stand) = terrain::stand_beside(stream, collisions, target, feet) {
                    plan = Some((target, below, 1_u8, stand));
                }
            } else {
                // A roof hole opens into the passage below: the top of that
                // block cannot be clicked. Find a solid neighbour and the
                // face that looks into the hole, as cap_shaft does.
                let options = [
                    ([target[0] + 1, target[1], target[2]], 4),
                    ([target[0] - 1, target[1], target[2]], 5),
                    ([target[0], target[1], target[2] + 1], 2),
                    ([target[0], target[1], target[2] - 1], 3),
                    ([target[0], target[1] + 1, target[2]], 0),
                ];
                for (cell, face) in options {
                    if full_solid(cell) {
                        if let Some(stand) = terrain::stand_for_fill_face(
                            stream, collisions, target, cell, face, feet,
                        ) {
                            plan = Some((target, cell, face, stand));
                            break;
                        }
                    }
                }
            }
            job.plan = plan;
        }
        self.goal = job.plan.map(|(_, _, _, stand)| stand);
        let horizontal =
            (feet[0] - (target[0] as f32 + 0.5)).hypot(feet[2] - (target[2] as f32 + 0.5));
        let stance_y = job
            .plan
            .map_or(target[1] as f32, |(_, _, _, stand)| stand[1]);
        // The skip clock runs only near the cell; walking there from afar
        // is bounded by the job timeout instead. A player far above or
        // below the stance is not near the cell even when x/z overlap.
        if horizontal > SKIP_RANGE || (feet[1] - stance_y).abs() > 2.5 {
            job.target_since = now;
        }
        // A stance that cannot be reached must not hold the tick for the
        // whole job: the ten-second limit runs even while walking.
        let expired = now.saturating_sub(job.target_since) > Duration::from_secs(10);
        if expired {
            let face_seen = job.plan.is_some();
            job.cells.retain(|c| *c != target);
            job.skipped += 1;
            job.skip_reason = Some(if face_seen {
                "face_chosen_but_no_landed_placement"
            } else {
                "stance_not_reached"
            }.into());
            job.target = None;
            job.plan = None;
            self.repair = Some(job);
            return true;
        }
        let Some((_, support, face, stand)) = job.plan else {
            // No solid neighbour gives a face at all, or the below cell is
            // solid but no stance can see its top: skip once with the reason.
            let reason = if full_solid(below) {
                "no_visible_face"
            } else {
                "no_solid_face"
            };
            job.cells.retain(|c| *c != target);
            job.skipped += 1;
            job.skip_reason = Some(reason.into());
            job.target = None;
            job.plan = None;
            self.repair = Some(job);
            return true;
        };
        let face_visible = |at: [f32; 3]| -> bool {
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let aim = terrain::face_center(support, face);
            let eye = sim::Vec3::new(at[0].into(), f64::from(at[1]) + 1.62, at[2].into());
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == support && hit.face == face)
        };
        let stand_gap = (feet[0] - stand[0]).hypot(feet[2] - stand[2]);
        let stand_dy = (feet[1] - stand[1]).abs();
        let at_stance = stand_gap <= 0.35 && stand_dy <= 0.35;
        if !at_stance && !face_visible(feet) {
            if job.shell
                && stand_dy > 1.2
                && self.pillar_step(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    &mut job,
                    target,
                    stand,
                    scaffold_slot,
                )
            {
                job.target_since = now;
                self.repair = Some(job);
                return true;
            }
            self.note("Stepping into position to repair the excavation");
            self.repair = Some(job);
            return true;
        }
        job.pillar = None;
        job.pillar_target = None;
        job.pillar_since = None;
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

    /// Build a temporary scaffold column under an elevated repair stance.
    /// Roof holes above the entrance have no standing surface from which to
    /// click their support face, so the player pillars up beside the hole,
    /// places the fill, and leaves the scaffold for later salvage.
    fn pillar_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        job: &mut Repair,
        target: [i32; 3],
        stand: [f32; 3],
        scaffold_slot: Option<u8>,
    ) -> bool {
        let Some(slot) = scaffold_slot else {
            return false;
        };
        let column = stand.map(|v| v.floor() as i32);
        if column[1] - target[1] > MAX_PILLAR_RISE {
            return false;
        }
        if job.pillar_target != Some(target) || job.pillar.is_none() {
            let base = Self::pillar_base(stream, collisions, column, feet, target, &job.cells);
            let Some((place_at, against, against_face)) = base else {
                return false;
            };
            job.pillar = Some((place_at, against_face, against));
            job.pillar_target = Some(target);
            job.pillar_since = Some(now);
        }
        if job
            .pillar_since
            .is_some_and(|since| now.saturating_sub(since) > PILLAR_PATIENCE)
        {
            job.pillar = None;
            job.pillar_target = None;
            job.pillar_since = None;
            return false;
        }
        job.target_since = now;
        let Some((place_at, against_face, against)) = job.pillar else {
            return false;
        };
        if terrain::identifier(stream, collisions, place_at)
            .is_some_and(|id| id != "minecraft:air")
        {
            job.pillar = None;
            job.pillar_since = Some(now);
            return true;
        }
        let stand_pos = [
            place_at[0] as f32 + 0.5,
            (place_at[1] - 1) as f32,
            place_at[2] as f32 + 0.5,
        ];
        self.goal = Some(stand_pos);
        let gap = (feet[0] - stand_pos[0]).hypot(feet[2] - stand_pos[2]);
        let dy = (feet[1] - stand_pos[1]).abs();
        if gap > 0.5 || dy > 0.4 {
            self.note("Walking to the shell repair pillar");
            return true;
        }
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.note("Preparing scaffold for the shell repair pillar");
            return true;
        }
        close(player);
        self.use_block = Some((against, true));
        self.use_face = Some(against_face);
        self.pursue(Objective::SecureShelter, "Pillaring up to patch the refuge shell");
        self.note(&format!(
            "Pillaring up to patch shell hole {:?}",
            target
        ));
        true
    }

    /// Next air cell of the pillar column above the highest solid support
    /// reachable from the player's current feet, with the face to click.
    fn pillar_base(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        column: [i32; 3],
        feet: [f32; 3],
        target: [i32; 3],
        holes: &[[i32; 3]],
    ) -> Option<([i32; 3], [i32; 3], u8)> {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let air = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p)
                .is_none_or(|id| id == "minecraft:air" || id.ends_with("_grass") || id == "minecraft:fern")
        };
        let foot_y = feet[1].floor() as i32;
        for y in foot_y..=column[1] {
            let cell = [column[0], y, column[2]];
            if cell == target || holes.contains(&cell) || !air(cell) {
                continue;
            }
            let below = [cell[0], cell[1] - 1, cell[2]];
            if !air(below) {
                return Some((cell, below, 1));
            }
            for (neighbour, face) in [
                ([cell[0] + 1, cell[1], cell[2]], 4),
                ([cell[0] - 1, cell[1], cell[2]], 5),
                ([cell[0], cell[1], cell[2] + 1], 2),
                ([cell[0], cell[1], cell[2] - 1], 3),
            ] {
                if !air(neighbour) {
                    let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
                    let aim = super::terrain::face_center(neighbour, face);
                    let delta = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into()) - eye;
                    let dist = delta.length_squared().sqrt();
                    if dist > 0.01
                        && dist <= f64::from(super::INTERACTION_DISTANCE)
                        && world
                            .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                            .ok()
                            .flatten()
                            .is_some_and(|hit| hit.block_pos == neighbour && hit.face == face)
                    {
                        return Some((cell, neighbour, face));
                    }
                }
            }
        }
        None
    }
}
