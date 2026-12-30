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
use crate::play::observer::pathfind::SkillOutcome;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

pub(crate) struct Repair {
    pub cells: Vec<[i32; 3]>,
    pub anchor: [i32; 3],
    pub started: Duration,
    pub last_tick: Duration,
    pub target_since: Duration,
    pub target_deadline: Option<Duration>,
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
    /// Alternative stances tried for the current target after unreachable timeouts.
    pub stance_retries: u8,
}

/// Solid blocks a fill may use, most expendable first.
const FILL_PRIORITY: &[&str] = &[
    "minecraft:cobblestone",
    "minecraft:stone",
    "minecraft:cobbled_deepslate",
    "minecraft:deepslate",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
    "minecraft:dirt",
    "minecraft:sand",
    "minecraft:gravel",
];

/// Horizontal distance from a fill cell inside which a cell that takes no
/// block for ten seconds is skipped.
const SKIP_RANGE: f32 = 8.0;

/// True when the player's collision box (plus a small margin for server sync)
/// overlaps `cell`, so a block placed in `cell` would be rejected by the server.
pub(super) fn player_intersects_cell(feet: [f32; 3], cell: [i32; 3]) -> bool {
    const HALF: f32 = 0.35;
    const HEIGHT: f32 = 1.85;
    feet[0] + HALF > cell[0] as f32
        && feet[0] - HALF < cell[0] as f32 + 1.0
        && feet[2] + HALF > cell[2] as f32
        && feet[2] - HALF < cell[2] as f32 + 1.0
        && feet[1] + HEIGHT > cell[1] as f32
        && feet[1] < cell[1] as f32 + 1.0
}

pub(super) fn fill_material_shell(player: &PlayerState) -> Option<(u8, String)> {
    let carried: Vec<(u8, &str)> = items(player)
        .filter(|(_, _, count)| *count > 0)
        .map(|(slot, id, _)| (slot, id))
        .collect();
    for wanted in FILL_PRIORITY {
        if let Some((slot, _)) = carried.iter().find(|(_, id)| id == wanted) {
            return Some((*slot, (*wanted).to_string()));
        }
    }
    None
}

pub(super) fn fill_material(player: &PlayerState) -> Option<(u8, String)> {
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
            last_tick: now,
            target_since: now,
            target_deadline: None,
            target: None,
            total,
            skipped: 0,
            placement_sent: false,
            skip_reason: None,
            shell: false,
            plan: None,
            stance_retries: 0,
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
            last_tick: now,
            target_since: now,
            target_deadline: None,
            target: None,
            total,
            skipped: 0,
            placement_sent: false,
            skip_reason: None,
            shell: true,
            plan: None,
            stance_retries: 0,
        });
    }

    pub(super) fn end_repair(&mut self, job: &Repair, reason: &str) {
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
        if job.shell {
            self.home_bed_diagnostic(
                "home_restore_result",
                serde_json::Value::Null,
                serde_json::json!({
                    "reason": reason,
                    "skip_reason": job.skip_reason,
                    "placement_sent": job.placement_sent,
                    "remaining": job.cells.len(),
                    "filled": job.total.saturating_sub(job.cells.len() + job.skipped),
                    "target": job.target,
                    "plan": job.plan,
                    "skip_reason_last": job.skip_reason,
                    "skipped": job.skipped,
                }),
                "shell_repair_finished",
                None,
                std::time::Duration::ZERO,
            );
        }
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
        if job.shell && (self.dark || self.dusk_near) {
            self.end_repair(&job, "deferred_until_daylight");
            return false;
        }
        if self.health_fraction.is_some_and(|h| h <= 0.25) {
            self.repair = Some(job);
            return false;
        }
        if now.saturating_sub(job.started) > Duration::from_secs(180) {
            self.end_repair(&job, "timeout");
            return false;
        }
        if now.saturating_sub(job.last_tick) > Duration::from_secs(2) {
            job.target_since = now;
            if job.target.is_some() {
                job.target_deadline = Some(now + Duration::from_secs(25));
            }
        }
        job.last_tick = now;
        self.repair_failed_stances
            .retain(|(_, _, until)| *until > now);
        job.cells
            .retain(|c| terrain::identifier(stream, collisions, *c) == Some("minecraft:air"));
        if job.cells.is_empty() {
            self.end_repair(&job, "sealed");
            return false;
        }
        let material_choice = if job.shell {
            fill_material_shell(player)
        } else {
            fill_material(player)
        };
        let Some((slot, material)) = material_choice else {
            // A shell job that runs dry gathers more fill instead of
            // ending: ending here made the doorway owner restart it every
            // tick, logging no_material many times per second while the
            // holes stayed open. The job is restored before returning so
            // gathering and placing stay one continuous job.
            if job.shell && !self.dark && !self.dusk_near {
                if self.fill_gather_until.is_none() {
                    self.fill_gather_until = Some(now + Duration::from_secs(45));
                }
                let gathering = self.gather_fill_step(stream, collisions, player, feet, now);
                if gathering || fill_material_shell(player).is_some() {
                    self.repair = Some(job);
                    return true;
                }
            }
            self.end_repair(&job, "no_material");
            return false;
        };
        // Reset the fill-gather deadline once fill is in hand so later dry
        // spells in a multi-cell daytime repair each get a fresh budget.
        self.fill_gather_until = None;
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
        let has_support = |c: [i32; 3]| {
            [
                [c[0], c[1] - 1, c[2]],
                [c[0] + 1, c[1], c[2]],
                [c[0] - 1, c[1], c[2]],
                [c[0], c[1], c[2] + 1],
                [c[0], c[1], c[2] - 1],
                [c[0], c[1] + 1, c[2]],
            ]
            .into_iter()
            .any(full_solid)
        };
        let feet_cell = feet.map(|v| v.floor() as i32);
        // Fill the doorway sill cell directly under the mouth first so a
        // replacement door has solid support before the rest of the shell.
        let door_floor = [job.anchor[0], job.anchor[1] - 1, job.anchor[2]];
        let target = job
            .cells
            .iter()
            .filter(|c| **c != feet_cell && **c != [feet_cell[0], feet_cell[1] + 1, feet_cell[2]])
            .min_by_key(|c| {
                (
                    !has_support(**c),
                    !(job.shell && **c == door_floor),
                    (c[0] - job.anchor[0]).abs()
                        + (c[1] - job.anchor[1]).abs()
                        + (c[2] - job.anchor[2]).abs(),
                )
            })
            .copied();
        let Some(target) = target else {
            self.repair = Some(job);
            return false;
        };
        if job.target != Some(target) {
            job.target = Some(target);
            job.target_since = now;
            job.target_deadline = Some(now + Duration::from_secs(25));
            job.stance_retries = 0;
            self.home_bed_diagnostic(
                "shell_repair_target",
                serde_json::Value::Null,
                serde_json::json!({
                    "target": target,
                    "material": material,
                    "feet": feet,
                    "remaining": job.cells.len(),
                    "anchor": job.anchor,
                }),
                "target_selected",
                Some(feet),
                now,
            );
        }
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.repair = Some(job);
            self.note("Preparing fill material");
            return true;
        }
        let below = [target[0], target[1] - 1, target[2]];
        // Keep the chosen face and stance for this target until the target
        // or its support changes; the stance search is too costly to repeat.
        let stale = job.plan.as_ref().is_none_or(|(t, support, _, _)| {
            *t != target || !full_solid(*support)
        });
        if stale {
            job.plan =
                self.best_fill_plan(stream, collisions, target, feet, job.shell, &full_solid);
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
        let expired = job
            .target_deadline
            .is_some_and(|deadline| now >= deadline)
            || now.saturating_sub(job.target_since) > Duration::from_secs(10);
        if expired {
            if let Some((t, _, _, failed_stand)) = job.plan {
                let stand_cell = failed_stand.map(|v| v.floor() as i32);
                self.repair_failed_stances
                    .retain(|(prev_t, prev_s, _)| !(*prev_t == t && *prev_s == stand_cell));
                self.repair_failed_stances
                    .push((t, stand_cell, now + Duration::from_secs(180)));
                if job.stance_retries < 3
                    && let Some(next_plan) =
                        self.best_fill_plan(stream, collisions, target, feet, job.shell, &full_solid)
                {
                    job.stance_retries = job.stance_retries.saturating_add(1);
                    job.plan = Some(next_plan);
                    job.target_since = now;
                    job.target_deadline = Some(now + Duration::from_secs(20));
                    self.clear_pathfind_flags();
                    self.home_bed_diagnostic(
                        "shell_repair_stance_retry",
                        serde_json::Value::Null,
                        serde_json::json!({
                            "target": target,
                            "failed_stand": failed_stand,
                            "failed_stand_cell": stand_cell,
                            "next_plan": next_plan,
                            "retry": job.stance_retries,
                            "feet": feet,
                        }),
                        "retrying_alternate_stance",
                        Some(feet),
                        now,
                    );
                    self.repair = Some(job);
                    return true;
                }
            }
            let face_seen = job.plan.is_some();
            self.home_bed_diagnostic(
                "shell_repair_skip",
                serde_json::Value::Null,
                serde_json::json!({
                    "target": target,
                    "reason": if face_seen { "face_chosen_but_no_landed_placement" } else { "stance_not_reached" },
                    "plan": job.plan,
                    "feet": feet,
                    "horizontal": horizontal,
                    "stance_y": stance_y,
                    "placement_sent": job.placement_sent,
                }),
                if face_seen { "face_chosen_but_no_landed_placement" } else { "stance_not_reached" },
                Some(feet),
                now,
            );
            job.cells.retain(|c| *c != target);
            job.skipped += 1;
            job.skip_reason = Some(if face_seen {
                "face_chosen_but_no_landed_placement"
            } else {
                "stance_not_reached"
            }.into());
            job.target = None;
            job.target_deadline = None;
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
            self.home_bed_diagnostic(
                "shell_repair_skip",
                serde_json::Value::Null,
                serde_json::json!({"target": target, "reason": reason, "below": below, "feet": feet}),
                reason,
                Some(feet),
                now,
            );
            job.cells.retain(|c| *c != target);
            job.skipped += 1;
            job.skip_reason = Some(reason.into());
            job.target = None;
            job.target_deadline = None;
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
        let clips_body = player_intersects_cell(feet, target);
        let can_place_here = (at_stance || face_visible(feet)) && !clips_body;
        if !can_place_here {
            self.active_decision = None;
            self.pathfind.start_go_to(stand, 0.25, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Stepping into position to repair the excavation",
            );
            if stand_gap <= 0.85 && stand_dy <= 0.5 {
                self.goal = Some(stand);
                self.pathfind_close = true;
            }
            if self
                .last_stance_diag
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(10))
            {
                self.last_stance_diag = Some(now);
                self.home_bed_diagnostic(
                    "shell_repair_stance",
                    serde_json::Value::Null,
                    serde_json::json!({
                        "target": target,
                        "support": support,
                        "face": face,
                        "stand": stand,
                        "feet": feet,
                        "stand_gap": stand_gap,
                        "stand_dy": stand_dy,
                        "face_visible": face_visible(feet),
                        "clips_body": clips_body,
                    }),
                    "walking_to_stance",
                    Some(feet),
                    now,
                );
            }
        }
        if !can_place_here {
            self.note("Stepping into position to repair the excavation");
            self.repair = Some(job);
            return true;
        }
        self.home_bed_diagnostic(
            "shell_repair_place",
            serde_json::Value::Null,
            serde_json::json!({
                "target": target,
                "support": support,
                "face": face,
                "stand": stand,
                "feet": feet,
                "at_stance": at_stance,
                "face_visible": face_visible(feet),
            }),
            "placing_fill",
            Some(feet),
            now,
        );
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

    /// Choose the best reachable-candidate `(hole, support, face, stand)` across
    /// all 6 adjacent solid faces and heights from `hole.y + 2` down to
    /// `hole.y - 3`, skipping stances that recently timed out on `hole`. For
    /// refuge shell holes, exterior stances are preferred over interior cavity
    /// cells so indoor obstructions (such as a crafting table in the entry neck)
    /// do not trap exterior wall repairs.
    fn best_fill_plan(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        hole: [i32; 3],
        feet: [f32; 3],
        shell: bool,
        full_solid: &impl Fn([i32; 3]) -> bool,
    ) -> Option<([i32; 3], [i32; 3], u8, [f32; 3])> {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        // (offset from hole to support, face on support that looks into hole)
        // Face ids: 0 down, 1 up, 2 north(-z), 3 south(+z), 4 west(-x), 5 east(+x).
        let supports: Vec<([i32; 3], u8, [f32; 3])> = [
            ([0, -1, 0], 1_u8),
            ([1, 0, 0], 4),
            ([-1, 0, 0], 5),
            ([0, 0, 1], 2),
            ([0, 0, -1], 3),
            ([0, 1, 0], 0),
        ]
        .into_iter()
        .filter_map(|(offset, face)| {
            let support = [
                hole[0] + offset[0],
                hole[1] + offset[1],
                hole[2] + offset[2],
            ];
            full_solid(support).then(|| (support, face, terrain::face_center(support, face)))
        })
        .collect();
        if supports.is_empty() {
            return None;
        }
        let cavity: Option<&[[i32; 3]]> = shell
            .then(|| {
                self.shelter
                    .as_ref()
                    .filter(|site| site.dimension == stream.current_dimension())
                    .map(|site| site.cavity.as_slice())
            })
            .flatten();
        let mut stands: Vec<([i32; 3], [f32; 3])> = Vec::new();
        for dx in -3_i32..=3 {
            for dz in -3_i32..=3 {
                let cx = hole[0] as f32 + dx as f32 + 0.5;
                let cz = hole[2] as f32 + dz as f32 + 0.5;
                for height in [
                    hole[1] + 2,
                    hole[1] + 1,
                    hole[1],
                    hole[1] - 1,
                    hole[1] - 2,
                    hole[1] - 3,
                ] {
                    let Some(stand) =
                        super::super::observer::navigation::standing(&world, cx, cz, height as f32)
                    else {
                        continue;
                    };
                    let stand_cell = stand.map(|v| v.floor() as i32);
                    if stand_cell == hole
                        || stand_cell == [hole[0], hole[1] + 1, hole[2]]
                        || player_intersects_cell(stand, hole)
                        || self
                            .repair_failed_stances
                            .iter()
                            .any(|(t, s, _)| *t == hole && *s == stand_cell)
                        || stands.iter().any(|(prev, _)| *prev == stand_cell)
                    {
                        continue;
                    }
                    stands.push((stand_cell, stand));
                }
            }
        }
        let mut best: Option<([i32; 3], u8, [f32; 3], f32)> = None;
        for (stand_cell, stand) in stands {
            let eye = sim::Vec3::new(stand[0].into(), f64::from(stand[1]) + 1.62, stand[2].into());
            let interior_penalty = if cavity.is_some_and(|c| c.contains(&stand_cell)) {
                16.0
            } else {
                0.0
            };
            let base_cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                + (stand[1] - feet[1]).abs() * 1.25
                + interior_penalty;
            if best.as_ref().is_some_and(|(_, _, _, b)| base_cost >= *b) {
                continue;
            }
            for &(support, face, aim) in &supports {
                let target = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                let delta = target - eye;
                let dist = delta.length_squared().sqrt();
                if dist <= 0.01 || dist > f64::from(super::INTERACTION_DISTANCE) {
                    continue;
                }
                let visible = world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == support && hit.face == face);
                if !visible {
                    continue;
                }
                if best.as_ref().is_none_or(|(_, _, _, b)| base_cost < *b) {
                    best = Some((support, face, stand, base_cost));
                }
                break;
            }
        }
        best.map(|(support, face, stand, _)| (hole, support, face, stand))
    }

    pub(in crate::play::gear) fn gather_fill_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.dark || self.dusk_near {
            self.fill_gather_until = None;
            self.last_fill_dig = None;
            return false;
        }
        if self.fill_gather_until.is_some_and(|until| now >= until) {
            self.fill_gather_until = None;
        }
        if self.fill_gather_until.is_none()
            || fill_material_shell(player).is_some()
            || self.repair.is_some()
        {
            self.last_fill_dig = None;
            return false;
        }
        let Some(home) = self.menu_state.home else {
            self.last_fill_dig = None;
            return false;
        };
        if let Some((cell, started)) = self.last_fill_dig
            && now.saturating_sub(started) >= Duration::from_secs(15)
        {
            self.rejected.push((cell, now + Duration::from_secs(180)));
            self.last_fill_dig = None;
            self.mine = None;
            self.mine_exact = false;
            self.clear_pathfind_flags();
        }
        // Keep one chosen fill cell until it is broken, invalidated,
        // unreachable, or its reject timer fires; re-scanning every tick
        // flipped targets whenever feet.y crossed an integer boundary.
        let pinned = self.last_fill_dig.map(|(c, _)| c);
        let Some((cell, id)) = self.natural_fill_cell(
            stream,
            collisions,
            player,
            feet,
            14,
            22.,
            Some(home),
            pinned,
            now,
        ) else {
            self.last_fill_dig = None;
            return false;
        };
        if self.last_fill_dig.is_none_or(|(c, _)| c != cell) {
            self.last_fill_dig = Some((cell, now));
            self.home_bed_diagnostic(
                "home_fill_gathered",
                serde_json::Value::Null,
                serde_json::json!({"cell": cell, "block": id}),
                "no_fill_material",
                Some(feet),
                now,
            );
        }
        let center = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
        let eye = [feet[0], feet[1] + 1.62, feet[2]];
        let dist = ((center[0] - eye[0]).powi(2)
            + (center[1] + 0.5 - eye[1]).powi(2)
            + (center[2] - eye[2]).powi(2))
        .sqrt();
        if dist > 4.0 {
            self.mine = None;
            self.mine_exact = false;
            self.pathfind.start_go_to(center, 2.0, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Walking to natural ground beside home for shell repair",
            );
            if matches!(outcome, SkillOutcome::Failed { .. }) {
                self.rejected.push((cell, now + Duration::from_secs(180)));
                self.last_fill_dig = None;
                self.mine = None;
                self.mine_exact = false;
                self.clear_pathfind_flags();
            }
        } else {
            self.clear_pathfind_flags();
            self.goal = None;
            self.mine = Some(cell);
            self.mine_exact = true;
            super::select_tool(
                player,
                if id == "minecraft:stone" {
                    "_pickaxe"
                } else {
                    "_shovel"
                },
            );
        }
        self.pursue(
            Objective::SecureShelter,
            "Gathering natural fill for our home shell",
        );
        self.note("Digging natural ground beside home for shell repair");
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn natural_fill_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        radius: i32,
        max_home_dist: f32,
        home: Option<[f32; 3]>,
        pinned: Option<[i32; 3]>,
        now: Duration,
    ) -> Option<([i32; 3], String)> {
        let dim = stream.current_dimension();
        let own = self.own_structure_cells(dim);
        let shell = self.refuge_shell(dim);
        let has_pick = items(player)
            .any(|(_, id, count)| count > 0 && super::crafting::is_stone_or_better_pickaxe(id));
        let valid_fill = |cell: [i32; 3]| -> Option<String> {
            let center = [
                cell[0] as f32 + 0.5,
                cell[1] as f32,
                cell[2] as f32 + 0.5,
            ];
            if home.is_some_and(|h| {
                super::crafting::table::horizontal_dist(center, h) > max_home_dist
            }) {
                return None;
            }
            let id = terrain::identifier(stream, collisions, cell)?;
            let natural = matches!(
                id,
                "minecraft:dirt" | "minecraft:coarse_dirt" | "minecraft:grass_block"
            ) || (has_pick && id == "minecraft:stone");
            let protects_home = self
                .shelter
                .as_ref()
                .is_some_and(|s| s.dimension == dim && s.near_shell(cell));
            if !natural
                || own.contains(&cell)
                || shell.contains(&cell)
                || protects_home
                || terrain::first_constructed(stream, collisions, cell, &[]).is_some()
                || self
                    .rejected
                    .iter()
                    .any(|(c, until)| *until > now && *c == cell)
            {
                return None;
            }
            let above = [cell[0], cell[1] + 1, cell[2]];
            if terrain::identifier(stream, collisions, above)
                .is_some_and(|above_id| above_id != "minecraft:air")
            {
                return None;
            }
            Some(id.to_owned())
        };
        if let Some(cell) = pinned
            && let Some(id) = valid_fill(cell)
        {
            return Some((cell, id));
        }
        let base = feet.map(|v| v.floor() as i32);
        let mut best: Option<(f32, [i32; 3], String)> = None;
        for dy in -3_i32..=2 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                    let Some(id) = valid_fill(cell) else {
                        continue;
                    };
                    let center = [
                        cell[0] as f32 + 0.5,
                        cell[1] as f32,
                        cell[2] as f32 + 0.5,
                    ];
                    let mut cost = super::crafting::table::horizontal_dist(feet, center)
                        + (feet[1] - center[1]).abs() * 2.;
                    if let Some(h) = home {
                        let foot_dist = super::crafting::table::horizontal_dist(feet, h);
                        let cell_dist = super::crafting::table::horizontal_dist(center, h);
                        if cell_dist > foot_dist + 1. {
                            cost += (cell_dist - foot_dist) * 2.;
                        }
                    }
                    if best.as_ref().is_none_or(|(b, _, _)| cost < *b) {
                        best = Some((cost, cell, id));
                    }
                }
            }
        }
        best.map(|(_, cell, id)| (cell, id))
    }

    pub(in crate::play::gear) fn respawn_fill_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.respawn_fill_until.is_none()
            || now >= self.respawn_fill_until.unwrap_or(now)
            || self.at_home(feet)
            || self.repair.is_some()
            || placeable_count(player) >= 16
        {
            self.respawn_fill_until = None;
            return;
        }
        if self.respawn_fill_count >= 24 {
            self.respawn_fill_until = None;
            return;
        }
        let home = self.menu_state.home;
        let max_home_dist = home
            .map(|h| super::crafting::table::horizontal_dist(feet, h) + 4.)
            .unwrap_or(24.)
            .min(96.);
        let Some((cell, id)) = self.natural_fill_cell(
            stream,
            collisions,
            player,
            feet,
            8,
            max_home_dist,
            home,
            None,
            now,
        ) else {
            return;
        };
        if self
            .last_respawn_fill_dig
            .is_some_and(|(at, c)| c == cell && now.saturating_sub(at) < Duration::from_secs(10))
            && self.mine == Some(cell)
        {
            return;
        }
        let center = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
        self.goal = Some(center);
        self.mine = Some(cell);
        self.mine_exact = true;
        super::select_tool(
            player,
            if id == "minecraft:stone" {
                "_pickaxe"
            } else {
                "_shovel"
            },
        );
        self.pursue(Objective::SecureShelter, "Gathering fill after respawn");
        self.note("Gathering natural ground for the trip home");
        if self
            .last_respawn_fill_dig
            .is_none_or(|(at, c)| c != cell || now.saturating_sub(at) >= Duration::from_secs(10))
        {
            self.last_respawn_fill_dig = Some((now, cell));
            self.respawn_fill_count += 1;
            self.home_bed_diagnostic(
                "respawn_fill_gather",
                serde_json::Value::Null,
                serde_json::json!({
                    "cell": cell,
                    "block": id,
                    "carried": placeable_count(player),
                    "cap": 24,
                    "home_distance": home
                        .map(|h| super::crafting::table::horizontal_dist(feet, h)),
                }),
                "respawn_fill",
                Some(feet),
                now,
            );
        }
    }
}

pub(super) fn placeable_count(player: &PlayerState) -> u32 {
    items(player)
        .filter(|(_, id, count)| {
            *count > 0
                && (FILL_PRIORITY.contains(id)
                    || id.ends_with("_planks")
                    || id.ends_with("_log"))
        })
        .map(|(_, _, count)| count)
        .sum()
}