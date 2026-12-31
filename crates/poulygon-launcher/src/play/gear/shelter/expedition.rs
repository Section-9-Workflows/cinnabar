//! Leave room 0 and settle at the tenth good stone site.
//!
//! Travel stays in daylight, scores only loaded ground, and digs the
//! existing night pocket when dusk is close. The new home is registered
//! only after the first room is carved and the seal matches real blocks.

use super::super::{Gear, Objective, terrain};
use super::Shelter;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;

const ROOM0: [i32; 3] = [-109, 73, -79];
const DEATH_PIT: [f32; 3] = [-101.0, 63.0, 4.0];
const LEG: f32 = 14.0;
const SITE_GAP: f32 = 32.0;
const BUILD_GAP: f32 = 48.0;
const SETTLE_AT: usize = 10;
/// Slow real dig-to-seal sample from earlier pocket nights, rounded up.
const POCKET_DIG_SECS: f32 = 10.0;
/// Extra daylight so the pocket can start where the player stands.
const POCKET_MARGIN_SECS: f32 = 5.0;
const YIELD_LEFT: f32 = POCKET_DIG_SECS + POCKET_MARGIN_SECS;
/// After the expedition has left room 0, dusk cover is the night pocket.
const DUSK_POCKET_DIST: f32 = 20.0;
const SCORE_EVERY: Duration = Duration::from_secs(4);

type Cell = [i32; 3];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Leave,
    Travel,
    Carve,
    Done,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::play::gear) struct Counted {
    mouth: Cell,
    inward: [i32; 2],
    score: i32,
    feet: [f32; 3],
}

impl Default for Counted {
    fn default() -> Self {
        Self {
            mouth: [0; 3],
            inward: [0, -1],
            score: 0,
            feet: [0.0; 3],
        }
    }
}

/// Camp copy of the trip. Survival resets on death and on a process
/// restart, so this is what the next walk reads.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(in crate::play::gear) struct ExpeditionProgress {
    pub started: bool,
    pub dir: [f32; 2],
    pub farthest: Option<[f32; 3]>,
    pub farthest_dist: f32,
    pub counted: Vec<Counted>,
    pub left_room0: bool,
}

/// Runtime state for one relocation expedition.
pub(in crate::play::gear) struct Expedition {
    phase: Phase,
    dir: [f32; 2],
    counted: Vec<Counted>,
    chosen: Option<Counted>,
    room0: Option<Shelter>,
    leg_from: [f32; 3],
    leg_at: Duration,
    scored_at: Duration,
    started: bool,
    yielded: bool,
    left_room0: bool,
    /// After a death, walk back to the farthest point before new legs.
    returning: bool,
    farthest: Option<[f32; 3]>,
    farthest_dist: f32,
    /// Start of the current walk back to the farthest point.
    recover_from: Option<[f32; 3]>,
    recover_gap: f32,
}

impl Default for Expedition {
    fn default() -> Self {
        Self {
            phase: Phase::Leave,
            dir: [0.0, -1.0],
            counted: Vec::new(),
            chosen: None,
            room0: None,
            leg_from: [0.0; 3],
            leg_at: Duration::ZERO,
            scored_at: Duration::ZERO,
            started: false,
            yielded: false,
            left_room0: false,
            returning: false,
            farthest: None,
            farthest_dist: 0.0,
            recover_from: None,
            recover_gap: 0.0,
        }
    }
}

impl Expedition {
    pub(in crate::play::gear) fn under_way(&self) -> bool {
        self.started && self.phase != Phase::Done && !self.yielded
    }
}

impl Gear {
    /// Daylight relocation. True while the expedition owns the tick.
    pub(in crate::play::gear) fn tick_expedition(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if self.survival.expedition.phase == Phase::Done {
            return false;
        }
        if self.survival.expedition.yielded {
            if self.expedition_can_resume() {
                self.clear_expedition_yield(feet, "dawn_or_daylight");
            } else {
                return false;
            }
        }
        // Login loads Camp from disk. Death keeps Camp and resets Survival.
        // Restore the saved trip before the night or dawn holds, so a
        // process restart keeps the heading the same way a respawn does.
        if !self.survival.expedition.started && self.camp.expedition.started {
            self.restore_expedition(feet, now);
        }
        if self.expedition_pocket_window() {
            if self.survival.expedition.under_way() {
                self.yield_expedition_for_pocket(feet, now);
            }
            return false;
        }
        if self.after_dawn && (self.in_closed_refuge || self.pocket_holding_sealed()) {
            return false;
        }
        let room0_home = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.mouth == ROOM0);
        if !self.survival.expedition.started {
            if self.camp.expedition.started {
                self.restore_expedition(feet, now);
            } else if !room0_home || self.home_adopted {
                return false;
            } else {
                self.begin_expedition(feet, now);
            }
        }
        // After the after-dawn hold, a sealed pocket or a dawn exit stays
        // with the expedition, the same way room 0 unplug does. R112 left
        // the join pocket sealed because travel started from inside it.
        if self.pocket_holding_sealed()
            || self.dig_pocket_step > 0
            || self.pocket_state == "reseal_after_exit_damage"
        {
            if self.tick_night_pocket(stream, collisions, player, feet, now, alive) {
                return true;
            }
        }
        if !self.survival.expedition.under_way() {
            return false;
        }
        if self.home_route_active || self.home_route_interrupted_at.is_some() {
            self.home_route_active = false;
            self.home_route_goal = None;
            self.home_route_interrupted_at = None;
        }
        match self.survival.expedition.phase {
            Phase::Leave => self.expedition_leave(stream, collisions, player, feet, now, alive),
            Phase::Travel => self.expedition_travel(stream, collisions, player, feet, now),
            Phase::Carve => self.expedition_carve(stream, collisions, player, feet, now),
            Phase::Done => false,
        }
    }

    pub(in crate::play::gear) fn expedition_pocket_window(&self) -> bool {
        let night_or_storm = self.dark && !self.dusk_near && !self.after_dawn;
        night_or_storm
            || self.seconds_until_dusk.is_none()
            || self
                .seconds_until_dusk
                .is_some_and(|left| left <= YIELD_LEFT)
    }

    fn expedition_can_resume(&self) -> bool {
        if self.dig_pocket_step > 0 || self.pocket_holding_sealed() || self.in_closed_refuge {
            return false;
        }
        if self.camp.expedition.started && !self.survival.expedition.started {
            return !self.expedition_pocket_window();
        }
        if self.after_dawn && (self.in_closed_refuge || self.pocket_holding_sealed()) {
            return false;
        }
        !self.expedition_pocket_window()
    }

    /// After a pocket or plug dawn exit, drop a dusk, join, or
    /// night_far_from_home yield so legs and the food hunt can run.
    pub(in crate::play::gear) fn resume_expedition_after_dawn(
        &mut self,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.home_adopted || self.survival.expedition.phase == Phase::Done {
            return;
        }
        if !self.expedition_can_resume() {
            return;
        }
        if !self.survival.expedition.started && self.camp.expedition.started {
            self.restore_expedition(feet, now);
        }
        if self.survival.expedition.yielded {
            self.clear_expedition_yield(feet, "dawn_exit");
        }
    }

    fn clear_expedition_yield(&mut self, feet: [f32; 3], reason: &str) {
        if !self.survival.expedition.yielded {
            return;
        }
        self.survival.expedition.yielded = false;
        // A dawn resume starts a fresh recovery, as a restore does. Without
        // this, a recover start left over from the join or a respawn stays
        // set and the dawn walk back logs no start or end of its own.
        self.survival.expedition.recover_from = None;
        self.survival.expedition.recover_gap = 0.0;
        self.events.push(json!({
            "kind": "expedition_resumed",
            "reason": reason,
            "position": feet,
            "direction": self.survival.expedition.dir,
            "counted": self.survival.expedition.counted.len(),
        }));
        tracing::info!(
            position = ?feet,
            reason,
            "Expedition cleared its yield after the dawn exit"
        );
    }

    /// Camp still has an open trip and no new home is registered, so
    /// room 0 is abandoned.
    pub(in crate::play::gear) fn expedition_room0_abandoned(&self) -> bool {
        if self.home_adopted || self.survival.expedition.phase == Phase::Done {
            return false;
        }
        self.survival.expedition.started || self.camp.expedition.started
    }

    fn yield_expedition_for_pocket(&mut self, feet: [f32; 3], now: Duration) {
        if self.survival.expedition.yielded {
            return;
        }
        let reason = if self.seconds_until_dusk.is_none() || (self.dark && !self.dusk_near) {
            "dusk"
        } else {
            "pocket_time"
        };
        self.finish_expedition_leg(feet, now, reason);
        self.survival.expedition.yielded = true;
        tracing::info!(
            position = ?feet,
            seconds_until_dusk = ?self.seconds_until_dusk,
            "Expedition yielded so the night pocket can be dug where the player stands"
        );
    }

    fn begin_expedition(&mut self, feet: [f32; 3], now: Duration) {
        let dx = feet[0] - DEATH_PIT[0];
        let dz = feet[2] - DEATH_PIT[2];
        let len = dx.hypot(dz).max(1.0);
        // Keep going away from the death pit. Room 0 sits south of it, so
        // the first heading is further south unless the player is elsewhere.
        let dir = [dx / len, dz / len];
        self.survival.expedition.started = true;
        self.survival.expedition.yielded = false;
        self.survival.expedition.left_room0 = false;
        self.survival.expedition.phase = Phase::Leave;
        self.survival.expedition.dir = dir;
        self.survival.expedition.room0 = self.shelter.clone();
        self.survival.expedition.leg_from = feet;
        self.survival.expedition.leg_at = now;
        self.survival.expedition.returning = false;
        self.survival.expedition.recover_from = None;
        self.survival.expedition.recover_gap = 0.0;
        self.survival.expedition.farthest = Some(feet);
        self.survival.expedition.farthest_dist = Self::home_span(feet);
        self.save_expedition_progress();
        self.events.push(json!({
            "kind": "expedition_started",
            "position": feet,
            "direction": dir,
            "death_pit": DEATH_PIT,
            "home": ROOM0,
        }));
        tracing::info!(position = ?feet, direction = ?dir, "Expedition leaving room 0");
    }

    fn restore_expedition(&mut self, feet: [f32; 3], now: Duration) {
        let saved = self.camp.expedition.clone();
        self.survival.expedition.started = true;
        self.survival.expedition.yielded = false;
        self.survival.expedition.left_room0 = saved.left_room0;
        self.survival.expedition.phase = if saved.left_room0 {
            Phase::Travel
        } else {
            Phase::Leave
        };
        self.survival.expedition.dir = saved.dir;
        self.survival.expedition.counted = saved.counted;
        self.survival.expedition.room0 = self.shelter.clone();
        self.survival.expedition.leg_from = feet;
        self.survival.expedition.leg_at = now;
        self.survival.expedition.farthest = saved.farthest;
        self.survival.expedition.farthest_dist = saved.farthest_dist;
        let far = saved.farthest.is_some_and(|at| {
            (feet[0] - at[0]).hypot(feet[2] - at[2]) > LEG
        });
        self.survival.expedition.returning = far;
        self.survival.expedition.recover_from = None;
        self.survival.expedition.recover_gap = 0.0;
        // After a death, the kit is gone and a farthest point over a
        // thousand metres behind cannot be walked back to on five minute
        // days. Re-anchor the trip at the respawn, on the same heading,
        // so outward legs count from here. A plain join keeps its anchor.
        let died = std::mem::take(&mut self.expedition_death_seen);
        if died && far {
            if let Some(old) = saved.farthest {
                self.survival.expedition.farthest = Some(feet);
                self.survival.expedition.farthest_dist = Self::home_span(feet);
                self.survival.expedition.returning = false;
                self.survival.expedition.leg_from = feet;
                self.save_expedition_progress();
                self.events.push(json!({
                    "kind": "expedition_reanchored",
                    "reason": "death_respawn",
                    "old_anchor": old,
                    "new_anchor": feet,
                    "direction": saved.dir,
                    "position": feet,
                }));
                tracing::info!(
                    old_anchor = ?old,
                    new_anchor = ?feet,
                    direction = ?saved.dir,
                    "Expedition re-anchored at the respawn after death"
                );
            }
        }
        self.events.push(json!({
            "kind": "expedition_restored",
            "position": feet,
            "direction": saved.dir,
            "farthest": saved.farthest,
            "counted": self.survival.expedition.counted.len(),
            "returning": far,
        }));
        tracing::info!(
            position = ?feet,
            direction = ?saved.dir,
            farthest = ?saved.farthest,
            counted = self.survival.expedition.counted.len(),
            returning = far,
            "Expedition restored from Camp"
        );
    }

    fn save_expedition_progress(&mut self) {
        if !self.survival.expedition.started {
            return;
        }
        self.camp.expedition = ExpeditionProgress {
            started: true,
            dir: self.survival.expedition.dir,
            farthest: self.survival.expedition.farthest,
            farthest_dist: self.survival.expedition.farthest_dist,
            counted: self.survival.expedition.counted.clone(),
            left_room0: self.survival.expedition.left_room0,
        };
    }

    fn note_expedition_farthest(&mut self, feet: [f32; 3]) {
        let dist = Self::home_span(feet);
        if dist > self.survival.expedition.farthest_dist {
            self.survival.expedition.farthest = Some(feet);
            self.survival.expedition.farthest_dist = dist;
            self.save_expedition_progress();
        }
    }

    fn home_span(feet: [f32; 3]) -> f32 {
        (feet[0] - ROOM0[0] as f32).hypot(feet[2] - ROOM0[2] as f32)
    }

    fn expedition_leave(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        let plugged = self.shelter.as_ref().is_some_and(|site| {
            let head = [site.mouth[0], site.mouth[1] + 1, site.mouth[2]];
            self.own_home_mouth_plug(stream, collisions, site.mouth)
                || self.own_home_mouth_plug(stream, collisions, head)
        });
        let still_in_room = self.shelter.as_ref().is_some_and(|site| {
            let cell = feet.map(|v| v.floor() as i32);
            site.contains(feet) || cell == site.mouth || cell == site.cell(1, 0, 0)
        });
        if plugged || (still_in_room && self.in_closed_refuge) {
            if self.tick_home_doorway_plug(stream, collisions, player, feet, now, alive) {
                self.pursue(Objective::SecureShelter, "Leaving room 0 for the expedition");
                return true;
            }
        }
        let outside = self.shelter.as_ref().is_none_or(|site| {
            let cell = feet.map(|v| v.floor() as i32);
            !site.contains(feet) && cell != site.mouth && cell != site.cell(1, 0, 0)
        });
        if outside {
            self.survival.expedition.phase = Phase::Travel;
            self.survival.expedition.left_room0 = true;
            self.survival.expedition.leg_from = feet;
            self.survival.expedition.leg_at = now;
            self.save_expedition_progress();
            return self.expedition_travel(stream, collisions, player, feet, now);
        }
        let goal = self.shelter.as_ref().map(|site| {
            let step = site.cell(-2, 0, 0);
            [
                step[0] as f32 + 0.5,
                step[1] as f32,
                step[2] as f32 + 0.5,
            ]
        });
        if let Some(goal) = goal {
            self.pathfind.start_go_to(goal, 0.8, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Leaving room 0 for the expedition",
            );
        }
        self.pursue(Objective::SecureShelter, "Leaving room 0 for the expedition");
        true
    }

    fn expedition_travel(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.note_expedition_farthest(feet);
        if self.survival.expedition.returning {
            if let Some(far) = self.survival.expedition.farthest {
                let gap = (feet[0] - far[0]).hypot(feet[2] - far[2]);
                if gap > LEG {
                    if self.survival.expedition.recover_from.is_none() {
                        self.survival.expedition.recover_from = Some(feet);
                        self.survival.expedition.recover_gap = gap;
                        self.events.push(json!({
                            "kind": "expedition_recover",
                            "phase": "start",
                            "start": feet,
                            "farthest": far,
                            "gap": gap,
                            "direction": self.survival.expedition.dir,
                        }));
                        tracing::info!(
                            position = ?feet,
                            farthest = ?far,
                            gap,
                            "Expedition heading recovery started"
                        );
                    }
                    self.clear_wood_trip_for_choice("expedition_recover");
                    let recover_goal = if self.player_in_water(stream, collisions, feet) {
                        self.nearest_standable_dry_cell(stream, collisions, feet)
                            .unwrap_or(far)
                    } else {
                        far
                    };
                    if self.goal_cell_is_water(stream, collisions, recover_goal) {
                        if let Some(dry) =
                            self.nearest_standable_dry_cell(stream, collisions, feet)
                        {
                            self.pathfind.start_go_to(dry, 1.2, now);
                            let _ = self.tick_pathfind_drive(
                                stream,
                                collisions,
                                player,
                                feet,
                                now,
                                "Walking back to the farthest expedition point",
                            );
                            self.keep_goal_out_of_water(stream, collisions, feet, dry);
                            self.events.push(json!({
                                "kind": "expedition_recover_dry_goal",
                                "goal": dry,
                                "farthest": far,
                                "position": feet,
                            }));
                            self.pursue(
                                Objective::SecureShelter,
                                "Leaving water for dry ground before the recovery walk",
                            );
                            return true;
                        }
                    }
                    self.pathfind.start_go_to(recover_goal, 1.2, now);
                    let _ = self.tick_pathfind_drive(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Walking back to the farthest expedition point",
                    );
                    self.keep_goal_out_of_water(stream, collisions, feet, recover_goal);
                    if recover_goal != far {
                        self.events.push(json!({
                            "kind": "expedition_recover_dry_goal",
                            "goal": recover_goal,
                            "farthest": far,
                            "position": feet,
                        }));
                    }
                    self.pursue(
                        Objective::SecureShelter,
                        "Walking back to the farthest expedition point",
                    );
                    return true;
                }
            }
            if let Some(start) = self.survival.expedition.recover_from {
                let closed = (self.survival.expedition.recover_gap
                    - self
                        .survival
                        .expedition
                        .farthest
                        .map(|far| (feet[0] - far[0]).hypot(feet[2] - far[2]))
                        .unwrap_or(0.0))
                .max(0.0);
                self.events.push(json!({
                    "kind": "expedition_recover",
                    "phase": "end",
                    "start": start,
                    "end": feet,
                    "farthest": self.survival.expedition.farthest,
                    "distance_closed": closed,
                    "direction": self.survival.expedition.dir,
                }));
                tracing::info!(
                    start = ?start,
                    end = ?feet,
                    distance_closed = closed,
                    "Expedition heading recovery finished"
                );
            }
            self.survival.expedition.returning = false;
            self.survival.expedition.recover_from = None;
            self.survival.expedition.recover_gap = 0.0;
            self.survival.expedition.leg_from = feet;
            self.survival.expedition.leg_at = now;
            self.events.push(json!({
                "kind": "expedition_return_done",
                "position": feet,
                "farthest": self.survival.expedition.farthest,
                "direction": self.survival.expedition.dir,
            }));
            tracing::info!(
                position = ?feet,
                farthest = ?self.survival.expedition.farthest,
                "Reached the farthest expedition point after respawn"
            );
        }
        if now.saturating_sub(self.survival.expedition.scored_at) >= SCORE_EVERY {
            self.survival.expedition.scored_at = now;
            if let Some(site) = score_loaded_site(stream, collisions, feet) {
                self.note_expedition_site(site, feet, now);
            }
        }
        if self.survival.expedition.counted.len() >= SETTLE_AT {
            self.survival.expedition.chosen = self.survival.expedition.counted.last().cloned();
            self.survival.expedition.phase = Phase::Carve;
            if let Some(chosen) = self.survival.expedition.chosen.clone() {
                self.events.push(json!({
                    "kind": "expedition_pick",
                    "mouth": chosen.mouth,
                    "inward": chosen.inward,
                    "score": chosen.score,
                    "counted": self.survival.expedition.counted.len(),
                    "runners_up": self.survival.expedition.counted.iter().rev().skip(1).take(3).map(|s| json!({"mouth": s.mouth, "score": s.score})).collect::<Vec<_>>(),
                    "position": feet,
                }));
            }
            return self.expedition_carve(stream, collisions, player, feet, now);
        }
        let dir = self.survival.expedition.dir;
        let goal = [
            feet[0] + dir[0] * LEG,
            feet[1],
            feet[2] + dir[1] * LEG,
        ];
        let moved = (feet[0] - self.survival.expedition.leg_from[0])
            .hypot(feet[2] - self.survival.expedition.leg_from[2]);
        if moved >= LEG * 0.7 {
            self.finish_expedition_leg(feet, now, "leg_done");
            self.survival.expedition.leg_from = feet;
            self.survival.expedition.leg_at = now;
        }
        self.pathfind.start_go_to(goal, 1.2, now);
        let _ = self.tick_pathfind_drive(
            stream,
            collisions,
            player,
            feet,
            now,
            "Walking the expedition leg",
        );
        self.pursue(Objective::SecureShelter, "Walking the expedition leg");
        true
    }

    fn note_expedition_site(&mut self, site: Counted, feet: [f32; 3], now: Duration) {
        let far_enough = self
            .survival
            .expedition
            .counted
            .last()
            .is_none_or(|last| {
                (site.feet[0] - last.feet[0]).hypot(site.feet[2] - last.feet[2]) >= SITE_GAP
            });
        self.events.push(json!({
            "kind": "expedition_site",
            "mouth": site.mouth,
            "score": site.score,
            "counted": far_enough,
            "position": feet,
            "at": now.as_secs_f32(),
        }));
        if far_enough {
            tracing::info!(mouth = ?site.mouth, score = site.score, "Counted expedition site");
            self.survival.expedition.counted.push(site);
            self.save_expedition_progress();
        }
    }

    fn expedition_carve(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(chosen) = self.survival.expedition.chosen.clone() else {
            self.survival.expedition.phase = Phase::Travel;
            return true;
        };
        let on_site = self.shelter.as_ref().is_some_and(|site| site.mouth == chosen.mouth);
        if !on_site {
            self.shelter = Some(Shelter {
                dimension: stream.current_dimension(),
                mouth: chosen.mouth,
                inward: chosen.inward,
                established: false,
                cavity: Vec::new(),
                rooms_planned: 0,
                exit: None,
                last_block: None,
                worked_at: now,
                fruitless: Duration::ZERO,
                nearest: f32::INFINITY,
            });
            self.camp.blueprint = serde_json::Value::Null;
            self.events.push(json!({
                "kind": "expedition_carve_started",
                "mouth": chosen.mouth,
                "score": chosen.score,
                "position": feet,
            }));
        }
        let sealed = self.shelter.as_ref().is_some_and(|site| {
            !site.cavity.is_empty()
                && site.intact_shell(stream, collisions)
                && site.loaded(stream, collisions)
        });
        if sealed {
            if let Some(site) = self.shelter.as_mut() {
                site.established = true;
            }
            self.survival.expedition.phase = Phase::Done;
            self.camp.expedition = ExpeditionProgress::default();
            self.events.push(json!({
                "kind": "expedition_home_registered",
                "mouth": chosen.mouth,
                "score": chosen.score,
                "position": feet,
            }));
            tracing::info!(mouth = ?chosen.mouth, "Registered the expedition home after the seal check");
            return false;
        }
        let _ = self.build_shelter(stream, collisions, player, feet, now);
        self.pursue(Objective::SecureShelter, "Carving the expedition home");
        true
    }

    fn finish_expedition_leg(&mut self, feet: [f32; 3], now: Duration, reason: &str) {
        if !self.survival.expedition.started {
            return;
        }
        let from = self.survival.expedition.leg_from;
        let dist = (feet[0] - from[0]).hypot(feet[2] - from[2]);
        self.events.push(json!({
            "kind": "expedition_leg",
            "reason": reason,
            "from": from,
            "to": feet,
            "distance": dist,
            "direction": self.survival.expedition.dir,
            "counted": self.survival.expedition.counted.len(),
            "seconds": now.saturating_sub(self.survival.expedition.leg_at).as_secs_f32(),
        }));
    }

    /// Keep an unfinished expedition carve from being dropped as a distant refuge.
    pub(in crate::play::gear) fn expedition_holds_site(&self) -> bool {
        self.survival.expedition.phase == Phase::Carve
    }

    /// Daylight expedition should take the tick instead of the home route.
    pub(in crate::play::gear) fn expedition_wants_tick(&self) -> bool {
        if self.home_adopted || self.survival.expedition.phase == Phase::Done {
            return false;
        }
        if self.expedition_pocket_window() {
            return false;
        }
        if self.after_dawn && (self.in_closed_refuge || self.pocket_holding_sealed()) {
            return false;
        }
        if self.dig_pocket_step > 0 {
            return false;
        }
        // A dusk, join, or night_far_from_home yield must not hand daylight
        // back to room 0 while the trip is still open.
        if self.survival.expedition.yielded {
            return self.expedition_room0_abandoned();
        }
        self.survival.expedition.under_way()
            || self.camp.expedition.started
            || self
                .shelter
                .as_ref()
                .is_some_and(|site| site.mouth == ROOM0)
    }

    /// True after the expedition has walked out of room 0 and has not settled.
    pub(in crate::play::gear) fn expedition_left_room0(&self) -> bool {
        (self.survival.expedition.started && self.survival.expedition.left_room0
            || self.camp.expedition.started && self.camp.expedition.left_room0)
            && self.survival.expedition.phase != Phase::Done
    }

    /// After a pocket-time yield away from room 0, dusk cover is the night pocket.
    pub(in crate::play::gear) fn expedition_pocket_away(&self, feet: [f32; 3]) -> bool {
        if !self.survival.expedition.yielded || !self.expedition_left_room0() {
            return false;
        }
        self.home_center()
            .or_else(|| self.home_entrance())
            .is_some_and(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]) > DUSK_POCKET_DIST)
    }

    /// In the 15 s pocket window, dusk cover is the night pocket where the
    /// player stands, even before dusk_near makes Gear.dark true.
    pub(in crate::play::gear) fn expedition_dusk_pocket_due(&self, feet: [f32; 3]) -> bool {
        if !self.expedition_room0_abandoned() || !self.expedition_left_room0() {
            return false;
        }
        if !self.expedition_pocket_window() {
            return false;
        }
        self.home_center()
            .or_else(|| self.home_entrance())
            .is_some_and(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]) > DUSK_POCKET_DIST)
    }
}

fn score_loaded_site(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
) -> Option<Counted> {
    let base = feet.map(|v| v.floor() as i32);
    let mut best: Option<Counted> = None;
    for dx in -6..=6 {
        for dz in -6..=6 {
            for dy in -2..=3 {
                let mouth = [base[0] + dx, base[1] + dy, base[2] + dz];
                if mouth[1] < 58 {
                    continue;
                }
                let Some(id) = terrain::identifier(stream, collisions, mouth) else {
                    continue;
                };
                if !matches!(
                    id,
                    "minecraft:stone"
                        | "minecraft:deepslate"
                        | "minecraft:andesite"
                        | "minecraft:granite"
                        | "minecraft:diorite"
                        | "minecraft:tuff"
                ) {
                    continue;
                }
                for inward in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                    let Some(score) = score_mouth(stream, collisions, mouth, inward, feet) else {
                        continue;
                    };
                    if best.as_ref().is_none_or(|b| score > b.score) {
                        best = Some(Counted {
                            mouth,
                            inward,
                            score,
                            feet,
                        });
                    }
                }
            }
        }
    }
    best.filter(|site| site.score >= 8)
}

fn score_mouth(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    mouth: Cell,
    inward: [i32; 2],
    feet: [f32; 3],
) -> Option<i32> {
    let site = Shelter {
        dimension: stream.current_dimension(),
        mouth,
        inward,
        established: false,
        cavity: Vec::new(),
        rooms_planned: 0,
        exit: None,
        last_block: None,
        worked_at: Duration::ZERO,
        fruitless: Duration::ZERO,
        nearest: f32::INFINITY,
    };
    // Two solid blocks of natural stone behind the face, and a clear stand outside.
    let mut stone = 0;
    for depth in 0..6 {
        for height in 0..3 {
            let cell = site.cell(depth, height, 0);
            let id = terrain::identifier(stream, collisions, cell)?;
            if id.contains("water") || id.contains("lava") || terrain::is_constructed(id) {
                return None;
            }
            if terrain::natural_solid(id) {
                stone += 1;
            }
        }
    }
    if stone < 12 {
        return None;
    }
    let stand = site.cell(-1, 0, 0);
    let stand_id = terrain::identifier(stream, collisions, stand)?;
    if stand_id != "minecraft:air" && stand_id != "minecraft:cave_air" {
        return None;
    }
    let floor = site.cell(-1, -1, 0);
    if !terrain::identifier(stream, collisions, floor).is_some_and(terrain::shelter_shell_solid) {
        return None;
    }
    if foreign_build_near(stream, collisions, mouth) {
        return None;
    }
    let mut score = stone;
    if nearby_block(stream, collisions, feet, |id| {
        id.ends_with("_log") || id == "minecraft:log"
    }) {
        score += 3;
    }
    if nearby_block(stream, collisions, feet, |id| id.contains("water")) {
        score += 2;
    }
    let pit = (mouth[0] as f32 - DEATH_PIT[0]).hypot(mouth[2] as f32 - DEATH_PIT[2]);
    score += (pit / 16.0) as i32;
    let animal = stream.authority().remote_actors().any(|actor| {
        let dx = actor.position[0] - mouth[0] as f32;
        let dz = actor.position[2] - mouth[2] as f32;
        dx.hypot(dz) <= 24.0
            && !crate::play::observer::hostile(actor)
            && !matches!(actor.kind, protocol::ActorKind::Player { .. })
    });
    if animal {
        score += 2;
    }
    Some(score)
}

fn foreign_build_near(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    mouth: Cell,
) -> bool {
    let radius = BUILD_GAP as i32;
    // Sample a coarse grid. A full 48 m scan is too wide for one tick.
    for dx in (-radius..=radius).step_by(4) {
        for dz in (-radius..=radius).step_by(4) {
            for dy in -2..=4 {
                let cell = [mouth[0] + dx, mouth[1] + dy, mouth[2] + dz];
                if terrain::identifier(stream, collisions, cell).is_some_and(terrain::is_constructed)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn nearby_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    pred: impl Fn(&str) -> bool,
) -> bool {
    let base = feet.map(|v| v.floor() as i32);
    for dx in (-16..=16).step_by(2) {
        for dz in (-16..=16).step_by(2) {
            for dy in -2..=6 {
                let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                if terrain::identifier(stream, collisions, cell).is_some_and(&pred) {
                    return true;
                }
            }
        }
    }
    false
}
