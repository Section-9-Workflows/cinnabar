//! Leaving a dig-in by the way the player came in.
use super::super::{Gear, close, select_tool, strategy::Objective, terrain};
use super::cuts::{clearable, cut_blocker, falling_above, soft_clearable, CutBlock};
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

/// Waiting out a hostile at the way out before replanning the same trail.
#[derive(Clone)]
struct WayOutWait {
    cell: [i32; 3],
    steps: Vec<[i32; 3]>,
    since: Duration,
    next_plan: Duration,
}

#[derive(Default)]
pub(in super::super) struct Trail {
    /// Cells walked through, oldest first, without loops.
    pub(in crate::play) cells: Vec<[i32; 3]>,
    was_hidden: bool,
    pub(in super::super) out: Option<WayOut>,
    wait: Option<WayOutWait>,
    /// One clock for all waits in the current dig-in; reset only when a new
    /// hide starts or the player leaves the cell.
    wait_started: Option<Duration>,
    ignored_wait_blocker_sent: bool,
}

impl Trail {
    pub(in super::super) fn clear_wait(&mut self) {
        self.wait = None;
        self.wait_started = None;
        self.ignored_wait_blocker_sent = false;
    }
}

pub(in super::super) struct WayOut {
    /// Cells still to walk, the next one last.
    steps: Vec<[i32; 3]>,
    since: Duration,
    /// One committed step away from a mob found at the way out, instead of
    /// opening several sides of the same cell on successive attempts.
    detour: Option<[i32; 3]>,
    /// Cells seen open earlier in this way out, and the falling blocks that
    /// refilled them. Two refills per cell per minute bound a sand loop.
    seen_open: Vec<[i32; 3]>,
    refills: Vec<([i32; 3], Duration, u8)>,
    ignored_blocker_sent: bool,
    last_blocker: Option<(u64, String, [f32; 3], f32, bool)>,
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

/// A clear line to one exact cell, used for a single proposed cut.
pub(in crate::play) fn actor_sees_cell(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    actor: &client_world::ActorSnapshot,
    cell: [i32; 3],
) -> bool {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let eye = sim::Vec3::new(
        actor.position[0].into(),
        (actor.position[1] + 1.62).into(),
        actor.position[2].into(),
    );
    let target = [cell[0] as f32 + 0.5, cell[1] as f32 + 0.5, cell[2] as f32 + 0.5];
    let delta = [
        target[0] - actor.position[0],
        target[1] - actor.position[1] - 1.62,
        target[2] - actor.position[2],
    ];
    let len = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
    if len < 0.01 {
        return true;
    }
    match world.block_interaction_ray_current(
        eye,
        sim::Vec3::new(
            (delta[0] / len).into(),
            (delta[1] / len).into(),
            (delta[2] / len).into(),
        ),
        f64::from(len) + 0.01,
    ) {
        Err(_) | Ok(None) => true,
        Ok(Some(hit)) => hit.block_pos == cell,
    }
}

/// A clear line from a hostile to any of several cells, body and head.
pub(in crate::play) fn actor_sees_cells(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    actor: &client_world::ActorSnapshot,
    cells: &[[i32; 3]],
) -> bool {
    cells.iter().any(|cell| {
        [0, 1].into_iter().any(|dy| {
            let target = [
                cell[0] as f32 + 0.5,
                cell[1] as f32 + 0.5 + dy as f32,
                cell[2] as f32 + 0.5,
            ];
            let delta = [
                target[0] - actor.position[0],
                target[1] - actor.position[1] - 1.62,
                target[2] - actor.position[2],
            ];
            let len = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
            if len < 0.01 {
                return true;
            }
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let eye = sim::Vec3::new(
                actor.position[0].into(),
                (actor.position[1] + 1.62).into(),
                actor.position[2].into(),
            );
            match world.block_interaction_ray_current(
                eye,
                sim::Vec3::new(
                    (delta[0] / len).into(),
                    (delta[1] / len).into(),
                    (delta[2] / len).into(),
                ),
                f64::from(len) + 0.01,
            ) {
                Err(_) | Ok(None) => true,
                Ok(Some(hit)) => hit.block_pos == *cell,
            }
        })
    })
}

/// Whether a hostile has a clear line to the player's own body or head.
pub(in super::super) fn actor_sees_player(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    actor: &client_world::ActorSnapshot,
    feet: [f32; 3],
) -> bool {
    let base = feet.map(|v| v.floor() as i32);
    actor_sees_cells(stream, collisions, actor, &[base, [base[0], base[1] + 1, base[2]]])
}

/// A hostile that can actually reach or shoot the way out. Creepers keep
/// the plain distance rule; other mobs behind solid rock do not count. An
/// unloaded cell on the ray counts as clear, so doubt keeps the player in.
fn way_out_blocker(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    world: &sim::PaletteWorld<'_>,
    steps: &[[i32; 3]],
    feet: [f32; 3],
) -> Option<(u64, String, [f32; 3], f32, bool)> {
    let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
    let base = feet.map(|v| v.floor() as i32);
    let cells: Vec<[i32; 3]> = steps
        .iter()
        .copied()
        .chain([base, [base[0], base[1] + 1, base[2]]])
        .collect();
    let open = |p: [i32; 3]| {
        matches!(
            id(p),
            Some(
                "minecraft:air"
                    | "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
            )
        )
    };
    let candidates: Vec<(u64, String, [f32; 3], f32, bool)> = stream
        .authority()
        .remote_actors()
        .filter(|a| crate::play::observer::hostile(a) && !a.life().dead)
        .filter_map(|a| {
            let near = cells.iter().any(|c| {
                (a.position[0] - c[0] as f32 - 0.5).hypot(a.position[2] - c[2] as f32 - 0.5)
                    < 4.
                    && (a.position[1] - c[1] as f32).abs() < 3.
            });
            if !near {
                return None;
            }
            let distance = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
            let creeper = matches!(
                &a.kind,
                protocol::ActorKind::Entity { identifier }
                    if identifier.as_ref() == "minecraft:creeper"
            );
            let clear = if creeper {
                true
            } else {
                let eye = sim::Vec3::new(
                    a.position[0].into(),
                    (a.position[1] + 1.62).into(),
                    a.position[2].into(),
                );
                cells
                    .iter()
                    .filter(|c| open(**c))
                    .any(|c| {
                        let mob_cell = [
                            a.position[0].floor() as i32,
                            a.position[1].floor() as i32,
                            a.position[2].floor() as i32,
                        ];
                        if mob_cell == *c {
                            return true;
                        }
                        [0, 1].into_iter().any(|dy| {
                            let target = [c[0] as f32 + 0.5, c[1] as f32 + 0.5 + dy as f32, c[2] as f32 + 0.5];
                            let delta = [
                                target[0] - a.position[0],
                                target[1] - a.position[1] - 1.62,
                                target[2] - a.position[2],
                            ];
                            let len = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
                            if len < 0.01 {
                                return true;
                            }
                            let hit = world.block_interaction_ray_current(
                                eye,
                                sim::Vec3::new(
                                    (delta[0] / len).into(),
                                    (delta[1] / len).into(),
                                    (delta[2] / len).into(),
                                ),
                                f64::from(len) + 0.01,
                            );
                            match hit {
                                // Error means unloaded; doubt keeps the player in.
                                Err(_) | Ok(None) => true,
                                Ok(Some(h)) => h.block_pos == *c,
                            }
                        })
                    })
            };
            Some((
                a.runtime_id,
                match &a.kind {
                    protocol::ActorKind::Entity { identifier } => identifier.to_string(),
                    protocol::ActorKind::Player { .. } => "minecraft:player".to_owned(),
                },
                a.position,
                distance,
                clear,
            ))
        })
        .collect::<Vec<_>>();
    let nearest = |list: &[(u64, String, [f32; 3], f32, bool)]| {
        list.iter()
            .min_by(|(_, _, _, a, _), (_, _, _, b, _)| a.total_cmp(b))
            .cloned()
    };
    let clear = candidates
        .iter()
        .filter(|(_, _, _, _, ok)| *ok)
        .cloned()
        .collect::<Vec<_>>();
    if !clear.is_empty() {
        nearest(&clear)
    } else {
        nearest(&candidates)
    }
}

/// Unknown terrain is not an open side: while waiting, doubt keeps the seal.
fn wait_cell_closed(
    stream: &WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    base: [i32; 3],
) -> bool {
    let open = |p: [i32; 3]| {
        matches!(
            terrain::identifier(stream, collisions, p),
            Some(
                "minecraft:air"
                    | "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
            )
        )
    };
    !(0..=1).any(|dy| {
        [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .any(|(dx, dz)| open([base[0] + dx, base[1] + dy, base[2] + dz]))
    }) && !open([base[0], base[1] + 2, base[2]])
}

impl Gear {
    /// Emit the single end event whenever an active wait is cleared.
    pub(in super::super) fn end_wait(
        &mut self,
        condition: &str,
        cell_id: Option<String>,
        feet: [f32; 3],
        now: Duration,
    ) {
        if condition == "hide_started" {
            self.trail.clear_wait();
            return;
        }
        let Some(_wait) = self.trail.wait.take() else {
            return;
        };
        let seconds = self
            .trail
            .wait_started
            .map_or(0, |at| now.saturating_sub(at).as_secs());
        if condition == "moved" {
            self.trail.clear_wait();
        } else {
            self.trail.ignored_wait_blocker_sent = false;
        }
        self.events.push(serde_json::json!({
            "kind": "way_out_wait_ended", "condition": condition,
            "seconds": seconds, "health": self.health_fraction,
            "cell": feet.map(|v| v.floor() as i32), "position": feet,
            "cell_id": cell_id,
        }));
    }

    /// An active way-out wait is deliberate stillness, not a stuck activity.
    pub(in crate::play) fn way_out_waiting(&self) -> bool {
        self.trail.wait.is_some()
    }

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
        // A wait is only cover while the cell is still sealed on all sides
        // and above. Once a plug is open, behave as before and keep moving.
        let closed = Self::sides_closed(stream, collisions, base)
            && terrain::identifier(stream, collisions, [base[0], base[1] + 2, base[2]])
                .is_some_and(|id| id != "minecraft:air");
        let wait_closed = self.trail.wait.is_some() && wait_cell_closed(stream, collisions, base);
        let budget = self.daylight_budget_seconds(stream, collisions, feet, now);
        if !blocked && (closed || wait_closed) {
            let attacked = self
                .hurt_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(2));
            if let Some(wait) = self.trail.wait.clone() {
                let moved = wait.cell != base;
                let timed_out = self
                    .trail
                    .wait_started
                    .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(budget));
                if moved || attacked || timed_out {
                    let condition = if moved {
                        "moved"
                    } else if attacked {
                        "attacked"
                    } else {
                        "timeout"
                    };
                    self.end_wait(condition, None, feet, now);
                    self.trail.out = None;
                } else {
                    let world = sim::PaletteWorld::for_movement(
                        stream.collision_store(),
                        collisions.registry(stream.network_id_mode()),
                        stream.current_dimension(),
                    );
                    let blocker = way_out_blocker(
                        stream, collisions, &world, &wait.steps, feet,
                    );
                    if let Some((actor, identifier, position, distance, false)) = &blocker {
                        if !self.trail.ignored_wait_blocker_sent {
                            self.events.push(serde_json::json!({
                                "kind": "way_out_hostile_ignored", "mob": actor,
                                "identifier": identifier.clone(), "position": *position, "distance": *distance,
                                "line_clear": false,
                            }));
                            self.trail.ignored_wait_blocker_sent = true;
                        }
                    }
                    let hostile = blocker.is_some_and(|(_, _, _, _, clear)| clear);
                    if !hostile && now >= wait.next_plan {
                        let planned = self.way_out(stream, base, now);
                        if planned.is_some() {
                            self.end_wait("replanned", None, feet, now);
                            self.trail.out = planned;
                        } else {
                            self.trail.wait = Some(WayOutWait {
                                cell: wait.cell,
                                steps: wait.steps,
                                since: wait.since,
                                next_plan: now + Duration::from_secs(20),
                            });
                        }
                    } else {
                        self.trail.wait = Some(wait);
                    }
                    if self.trail.wait.is_some() {
                        self.goal = None;
                        self.pursue(Objective::Escape, LEAVING);
                        self.note(LEAVING);
                        return true;
                    }
                }
            }
        }
        if left && !self.burrow_away_used {
            self.trail.out = self.way_out(stream, base, now);
        }
        if self.trail.out.is_none() || hidden {
            if self.trail.wait.is_some() {
                let open_cell = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .flat_map(|(dx, dz)| [(dx, dz, 0), (dx, dz, 1)])
                    .chain([(0, 0, 2)])
                    .map(|(dx, dz, dy)| [base[0] + dx, base[1] + dy, base[2] + dz])
                    .find(|p| {
                        matches!(
                            terrain::identifier(stream, collisions, *p),
                            Some(
                                "minecraft:air"
                                    | "minecraft:short_grass"
                                    | "minecraft:tallgrass"
                                    | "minecraft:fern"
                                    | "minecraft:snow_layer"
                            )
                        )
                    });
                let moved = base != self.trail.wait.as_ref().map_or(base, |w| w.cell);
                if open_cell.is_some() || moved {
                    let condition = if open_cell.is_some() {
                        "cell_open"
                    } else {
                        "moved"
                    };
                    let detail = open_cell.map(|p| {
                        terrain::identifier(stream, collisions, p)
                            .unwrap_or("unknown")
                            .to_owned()
                    });
                    self.end_wait(condition, detail, feet, now);
                    if condition == "moved" {
                        self.fallback_away = None;
                    }
                } else if self.dusk_near || self.dark {
                    self.end_wait("dusk", None, feet, now);
                } else if blocked || hidden {
                    // A passing blocked tick or an active hide keeps the wait
                    // and its clock, but must not take the tick.
                    return false;
                }
            }
            self.trail.out = None;
            self.trail.record(base);
            return false;
        }
        if blocked || self.dusk_near || self.dark {
            let condition = if self.dusk_near || self.dark {
                "dusk"
            } else {
                "threat"
            };
            self.end_wait(condition, None, feet, now);
        }
        let failure = if blocked || self.dusk_near || self.dark {
            Some("threat".to_owned())
        } else {
            self.step_out(stream, collisions, player, base, now)
        };
        if let Some(reason) = failure {
            let spent = self
                .hide_daylight_anchor
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(budget));
            if reason == "mob_at_the_way_out"
                && spent
                && !self.dusk_near
                && !self.dark
                && self.seconds_until_dusk.is_some_and(|s| s >= 60.)
            {
                self.end_wait("budget_spent", None, feet, now);
                let blocker = self.trail.out.as_ref().and_then(|out| out.last_blocker.clone());
                if let Some((_, _, position, _, _)) = &blocker {
                    let away = [
                        feet[0] - (position[0] - feet[0]) * 14.,
                        feet[1],
                        feet[2] - (position[2] - feet[2]) * 14.,
                    ];
                    self.goal = Some(away);
                    self.fallback_away = Some(away);
                }
                self.trail.out = None;
                let mut event = serde_json::json!({
                    "kind": "way_out_ended", "reason": reason, "position": feet,
                });
                if let Some((actor, identifier, position, distance, clear)) = blocker {
                    event["mob"] = serde_json::json!(actor);
                    event["identifier"] = serde_json::json!(identifier);
                    event["mob_position"] = serde_json::json!(position);
                    event["distance"] = serde_json::json!(distance);
                    event["line_clear"] = serde_json::json!(clear);
                }
                self.events.push(event);
                return false;
            }
            if !blocked
                && closed
                && reason == "mob_at_the_way_out"
                && self
                    .trail
                    .wait_started
                    .is_none_or(|at| now.saturating_sub(at) < Duration::from_secs(budget))
            {
                let steps = self
                    .trail
                    .out
                    .as_ref()
                    .map(|out| out.steps.clone())
                    .unwrap_or_default();
                let anchor = self.hide_daylight_anchor.unwrap_or(now);
                let since = *self.trail.wait_started.get_or_insert(anchor);
                self.trail.wait = Some(WayOutWait {
                    cell: base,
                    steps,
                    since,
                    next_plan: now + Duration::from_secs(20),
                });
            }
            let last_blocker = self.trail.out.as_ref().and_then(|out| out.last_blocker.clone());
            self.trail.out = None;
            let mut event = serde_json::json!({
                "kind": "way_out_ended", "reason": reason, "position": feet,
            });
            if reason == "mob_at_the_way_out" {
                if let Some((actor, identifier, position, distance, clear)) = last_blocker {
                    event["mob"] = serde_json::json!(actor);
                    event["identifier"] = serde_json::json!(identifier);
                    event["mob_position"] = serde_json::json!(position);
                    event["distance"] = serde_json::json!(distance);
                    event["line_clear"] = serde_json::json!(clear);
                }
            }
            self.events.push(event);
            return self.trail.wait.is_some() && !blocked;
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
            seen_open: Vec::new(),
            refills: Vec::new(),
            ignored_blocker_sent: false,
            last_blocker: None,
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
    ) -> Option<String> {
        let dimension = stream.current_dimension();
        let shell = self.refuge_shell(dimension);
        let own_cells = self.own_structure_cells(dimension);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            dimension,
        );
        let feet = [base[0] as f32 + 0.5, base[1] as f32, base[2] as f32 + 0.5];
        let existing = self.trail.out.as_ref()?;
        let existing_detour = existing.detour;
        let blocker = way_out_blocker(
            stream,
            collisions,
            &world,
            &existing.steps,
            feet,
        );
        self.trail.out.as_mut().expect("way out active").last_blocker = blocker.clone();
        let mob = blocker.clone().filter(|(_, _, _, _, clear)| *clear);
        if let Some((actor, identifier, position, distance, false)) = &blocker {
            let out = self.trail.out.as_mut().expect("way out active");
            if !out.ignored_blocker_sent {
                self.events.push(serde_json::json!({
                    "kind": "way_out_hostile_ignored", "mob": actor,
                    "identifier": identifier, "position": position,
                    "distance": distance, "line_clear": false,
                }));
                out.ignored_blocker_sent = true;
            }
        }
        let new_detour = if mob.is_some() && existing_detour.is_none() {
            self.detour_heading(
                stream,
                collisions,
                player,
                feet,
                mob.as_ref().map(|(_, _, position, _, _)| *position).unwrap_or(feet),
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
                let mut event = serde_json::json!({
                    "kind": "way_out_detour", "reason": "mob_at_the_way_out",
                    "position": feet, "step": cell,
                });
                if let Some((actor, identifier, position, distance, clear)) = mob {
                    event["mob"] = serde_json::json!(actor);
                    event["identifier"] = serde_json::json!(identifier);
                    event["mob_position"] = serde_json::json!(position);
                    event["distance"] = serde_json::json!(distance);
                    event["line_clear"] = serde_json::json!(clear);
                }
                self.events.push(event);
        } else if mob.is_some() && out.detour.is_none() {
            return Some("mob_at_the_way_out".to_owned());
        }
        let detour = out.detour;
        let Some(next) = detour.or_else(|| out.steps.last().copied()) else {
            return Some("outside".to_owned());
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
        for cell in cells.iter().copied().filter(|&p| open(p)) {
            if !out.seen_open.contains(&cell) {
                out.seen_open.push(cell);
            }
        }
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
        for cell in &shut_cells {
            if !out.seen_open.contains(cell)
                || !matches!(
                    id(*cell),
                    Some("minecraft:gravel" | "minecraft:sand" | "minecraft:red_sand")
                )
            {
                continue;
            }
            let found = out.refills.iter().position(|(c, _, _)| c == cell);
            let index = found.unwrap_or_else(|| {
                out.refills.push((*cell, now, 0));
                out.refills.len() - 1
            });
            let refill_count = {
                let (_, at, count) = &mut out.refills[index];
                if now.saturating_sub(*at) >= Duration::from_secs(60) {
                    *at = now;
                    *count = 0;
                }
                *count += 1;
                *count
            };
            out.seen_open.retain(|c| c != cell);
            out.since = now;
            if refill_count > 2 {
                return Some("falling refills".to_owned());
            }
        }
        if now.saturating_sub(out.since) > STEP_LIMIT {
            return Some("no_progress".to_owned());
        }
        if detour.is_none()
            && ((next[0] - base[0]).abs() > 1
                || (next[2] - base[2]).abs() > 1
                || next[1] > base[1] + 1)
        {
            return Some("off_the_way".to_owned());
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
            let legal = plugs.contains(&cell)
                || id(cell).is_some_and(|id| clearable(id) || soft_clearable(id));
            if !legal {
                let id = id(cell).unwrap_or("unknown");
                let reason = if super::super::terrain::is_constructed(id) {
                    format!("structure {id} at {cell:?}")
                } else {
                    format!("unrecognised block {id} at {cell:?}")
                };
                return Some(reason);
            }
            if self.dig_out_active && self.dig_mob_sees(stream, collisions, cell) {
                return Some("mob_sees_cut".to_owned());
            }
            let blocker = cut_blocker(
                stream, collisions, &world, cell, &shell, &plugs, true, &self.own_plugs, stream.current_dimension(), false,
            )
            .map(|reason| {
                if let CutBlock::Structure(id, cell) = &reason {
                    super::super::record_structure_refusal(&self.dig_out_refusals, id, *cell, None);
                }
                reason.label()
            })
            .or_else(|| {
                falling_above(stream, collisions, cell, feet)
                    .then(|| "falling block above the player".to_owned())
            });
            if let Some(reason) = blocker {
                return Some(reason);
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
