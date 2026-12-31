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
use serde_json::json;
use std::time::Duration;

const ROOM0: [i32; 3] = [-109, 73, -79];
const DEATH_PIT: [f32; 3] = [-101.0, 63.0, 4.0];
const LEG: f32 = 14.0;
const SITE_GAP: f32 = 32.0;
const BUILD_GAP: f32 = 48.0;
const SETTLE_AT: usize = 10;
/// About 40% of a 10 minute daylight remains, so 60% has been used.
const DAYLIGHT_LEFT: f32 = 240.0;
const SCORE_EVERY: Duration = Duration::from_secs(4);

type Cell = [i32; 3];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Leave,
    Travel,
    Carve,
    Done,
}

#[derive(Clone)]
struct Counted {
    mouth: Cell,
    inward: [i32; 2],
    score: i32,
    feet: [f32; 3],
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
        }
    }
}

impl Expedition {
    pub(in crate::play::gear) fn under_way(&self) -> bool {
        self.started && self.phase != Phase::Done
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
    ) -> bool {
        if self.survival.expedition.phase == Phase::Done {
            return false;
        }
        if self.dark || self.dusk_near {
            if self.survival.expedition.under_way() {
                self.finish_expedition_leg(feet, now, "dusk");
            }
            return false;
        }
        if self
            .seconds_until_dusk
            .is_some_and(|left| left <= DAYLIGHT_LEFT)
        {
            if self.survival.expedition.under_way() {
                self.finish_expedition_leg(feet, now, "daylight_used");
            }
            return false;
        }
        let room0_home = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.mouth == ROOM0);
        if !self.survival.expedition.started {
            if !room0_home || self.home_adopted {
                return false;
            }
            self.begin_expedition(feet, now);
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
            Phase::Leave => self.expedition_leave(stream, collisions, player, feet, now),
            Phase::Travel => self.expedition_travel(stream, collisions, player, feet, now),
            Phase::Carve => self.expedition_carve(stream, collisions, player, feet, now),
            Phase::Done => false,
        }
    }

    fn begin_expedition(&mut self, feet: [f32; 3], now: Duration) {
        let dx = feet[0] - DEATH_PIT[0];
        let dz = feet[2] - DEATH_PIT[2];
        let len = dx.hypot(dz).max(1.0);
        // Keep going away from the death pit. Room 0 sits south of it, so
        // the first heading is further south unless the player is elsewhere.
        let dir = [dx / len, dz / len];
        self.survival.expedition.started = true;
        self.survival.expedition.phase = Phase::Leave;
        self.survival.expedition.dir = dir;
        self.survival.expedition.room0 = self.shelter.clone();
        self.survival.expedition.leg_from = feet;
        self.survival.expedition.leg_at = now;
        self.events.push(json!({
            "kind": "expedition_started",
            "position": feet,
            "direction": dir,
            "death_pit": DEATH_PIT,
            "home": ROOM0,
        }));
        tracing::info!(position = ?feet, direction = ?dir, "Expedition leaving room 0");
    }

    fn expedition_leave(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let outside = self.shelter.as_ref().is_none_or(|site| {
            let cell = feet.map(|v| v.floor() as i32);
            !site.contains(feet) && cell != site.mouth && cell != site.cell(1, 0, 0)
        });
        if outside {
            self.survival.expedition.phase = Phase::Travel;
            self.survival.expedition.leg_from = feet;
            self.survival.expedition.leg_at = now;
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
        if self.dark || self.dusk_near || self.home_adopted {
            return false;
        }
        if self
            .seconds_until_dusk
            .is_some_and(|left| left <= DAYLIGHT_LEFT)
        {
            return false;
        }
        if self.survival.expedition.phase == Phase::Done {
            return false;
        }
        self.survival.expedition.under_way()
            || self
                .shelter
                .as_ref()
                .is_some_and(|site| site.mouth == ROOM0)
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
