//! Dawn exit hold for a sealed pocket or a plugged doorway.
//!
//! A listed hostile within 16 m that can see the opening keeps the
//! enclosure shut. The wait is bounded so the expedition still has
//! most of the day. Damage during an opening puts the fill back.

use super::super::{Gear, Objective};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::json;
use std::time::Duration;

/// Hostiles named for the dawn opening check.
const EXIT_RANGE: f32 = 16.0;
/// Recheck and log cadence while the opening stays shut.
const RECHECK: Duration = Duration::from_secs(3);
/// Extra hold after the after-dawn window. Daylight is about 11 minutes,
/// so this still leaves most of the day for the expedition.
const HOLD_LIMIT: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub(in crate::play::gear) struct ExitThreat {
    pub kind: String,
    pub distance: f32,
    pub position: [f32; 3],
    pub opening: [i32; 3],
}

pub(in crate::play::gear) fn listed_exit_hostile(kind: &str) -> bool {
    kind.contains("witch")
        || kind.contains("skeleton")
        || kind.contains("zombie")
        || kind.contains("creeper")
        || kind.contains("spider")
}

impl Gear {
    /// Closest listed hostile within 16 m that has line of sight to `opening`.
    pub(in crate::play::gear) fn opening_threat(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        opening: [i32; 3],
        feet: [f32; 3],
    ) -> Option<ExitThreat> {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let target = sim::Vec3::new(
            f64::from(opening[0]) + 0.5,
            f64::from(opening[1]) + 0.5,
            f64::from(opening[2]) + 0.5,
        );
        let mut best: Option<ExitThreat> = None;
        for actor in stream.authority().remote_actors() {
            if !crate::play::observer::hostile(actor) {
                continue;
            }
            let protocol::ActorKind::Entity { identifier } = &actor.kind else {
                continue;
            };
            let kind = identifier.as_ref();
            if !listed_exit_hostile(kind) {
                continue;
            }
            let pos = actor.position;
            let dist = (pos[0] - feet[0])
                .hypot(pos[2] - feet[2])
                .hypot(pos[1] - feet[1]);
            let open_dist = (pos[0] - (opening[0] as f32 + 0.5))
                .hypot(pos[2] - (opening[2] as f32 + 0.5))
                .hypot(pos[1] - (opening[1] as f32 + 0.5));
            let distance = dist.min(open_dist);
            if distance > EXIT_RANGE {
                continue;
            }
            let eye_offset = if kind.contains("spider") { 0.65 } else { 1.5 };
            let mob_eye = sim::Vec3::new(
                f64::from(pos[0]),
                f64::from(pos[1]) + eye_offset,
                f64::from(pos[2]),
            );
            if !opening_los(&world, mob_eye, target, opening) {
                continue;
            }
            if best.as_ref().is_none_or(|seen| distance < seen.distance) {
                best = Some(ExitThreat {
                    kind: kind.to_owned(),
                    distance,
                    position: pos,
                    opening,
                });
            }
        }
        best
    }

    /// Stair direction opposite the threat, or the first open side.
    pub(in crate::play::gear) fn exit_side_away(
        feet: [f32; 3],
        threat: Option<&ExitThreat>,
    ) -> (i32, i32) {
        let Some(threat) = threat else {
            return (1, 0);
        };
        let dx = feet[0] - threat.position[0];
        let dz = feet[2] - threat.position[2];
        if dx.abs() >= dz.abs() {
            (if dx >= 0.0 { 1 } else { -1 }, 0)
        } else {
            (0, if dz >= 0.0 { 1 } else { -1 })
        }
    }

    /// Keep a sealed pocket shut while a listed hostile can see the roof.
    /// Returns true while the hold owns the tick.
    pub(in crate::play::gear) fn hold_pocket_exit_for_threat(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        opening: [i32; 3],
    ) -> bool {
        let threat = self.opening_threat(stream, collisions, opening, feet);
        if let Some(threat) = threat.as_ref() {
            let held_since = *self.survival.pocket_exit_hold_since.get_or_insert(now);
            let held = now.saturating_sub(held_since);
            if held < HOLD_LIMIT {
                let due = self
                    .survival
                    .pocket_exit_hold_log_at
                    .is_none_or(|at| now.saturating_sub(at) >= RECHECK);
                if due {
                    self.survival.pocket_exit_hold_log_at = Some(now);
                    self.events.push(json!({
                        "kind": "pocket_exit_hold",
                        "reason": "hostile_los_to_opening",
                        "hostile": threat.kind,
                        "distance": threat.distance,
                        "hostile_position": threat.position,
                        "opening": threat.opening,
                        "held_seconds": held.as_secs_f32(),
                        "position": feet,
                    }));
                    tracing::info!(
                        reason = "hostile_los_to_opening",
                        hostile = %threat.kind,
                        distance = threat.distance,
                        opening = ?threat.opening,
                        held_seconds = held.as_secs_f32(),
                        position = ?feet,
                        "Holding the sealed pocket: hostile has line of sight to the opening"
                    );
                }
                self.survival.pocket_exit_away =
                    Some(Self::exit_side_away(feet, Some(threat)));
                self.goal = None;
                self.mine = None;
                self.holding_now = true;
                self.pursue(
                    Objective::Escape,
                    "Get safe: holding sealed pocket, hostile at the opening",
                );
                return true;
            }
            self.events.push(json!({
                "kind": "pocket_exit_hold",
                "reason": "hold_limit",
                "hostile": threat.kind,
                "distance": threat.distance,
                "opening": threat.opening,
                "held_seconds": held.as_secs_f32(),
                "position": feet,
            }));
            tracing::info!(
                reason = "hold_limit",
                hostile = %threat.kind,
                distance = threat.distance,
                position = ?feet,
                "Pocket dawn exit hold reached its limit"
            );
            self.survival.pocket_exit_away = Some(Self::exit_side_away(feet, Some(threat)));
        } else if self.survival.pocket_exit_hold_since.is_some() {
            self.events.push(json!({
                "kind": "pocket_exit_hold",
                "reason": "opening_clear",
                "position": feet,
                "opening": opening,
            }));
            tracing::info!(
                reason = "opening_clear",
                position = ?feet,
                "Pocket dawn exit hold released: opening is clear"
            );
        }
        self.survival.pocket_exit_hold_since = None;
        self.survival.pocket_exit_hold_log_at = None;
        if self.survival.pocket_exit_away.is_none() {
            self.survival.pocket_exit_away = Some(Self::exit_side_away(feet, threat.as_ref()));
        }
        false
    }

    /// True when the dawn opening has drawn damage and the pocket should reseal.
    pub(in crate::play::gear) fn pocket_exit_drew_damage(&self, now: Duration) -> bool {
        if let (Some(start), Some(now_health)) =
            (self.survival.pocket_exit_health, self.health_fraction)
        {
            if now_health + 0.001 < start {
                return true;
            }
        }
        self.last_damage.as_ref().is_some_and(|(_, at)| {
            now.saturating_sub(*at) <= Duration::from_millis(1500)
                && self
                    .survival
                    .pocket_exit_started_at
                    .is_some_and(|started| *at >= started)
        })
    }

    pub(in crate::play::gear) fn reseal_pocket_after_exit_damage(
        &mut self,
        feet: [f32; 3],
        now: Duration,
        roof: [i32; 3],
        carried_fill: bool,
    ) {
        let reason = if carried_fill {
            "exit_drew_damage"
        } else {
            "exit_drew_damage_no_fill"
        };
        self.events.push(json!({
            "kind": "pocket_exit_reseal",
            "reason": reason,
            "roof": roof,
            "health": self.health_fraction,
            "position": feet,
        }));
        tracing::info!(
            reason,
            roof = ?roof,
            position = ?feet,
            "Resealing the night pocket after dawn-exit damage"
        );
        if !carried_fill {
            return;
        }
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.goal = None;
        self.hide = Some((now, feet[1], feet[1]));
        self.hide_sealed = false;
        self.hide_roof = Some(roof);
        self.hide_seal_target = Some(roof);
        self.dig_pocket_step = 5;
        self.dig_pocket_started_at = now;
        self.dig_pocket_sent_at = Duration::ZERO;
        self.pocket_state = "reseal_after_exit_damage";
        self.survival.pocket_exit_health = None;
        self.survival.pocket_exit_started_at = None;
    }
}

fn opening_los(
    world: &sim::PaletteWorld,
    mob_eye: sim::Vec3,
    target: sim::Vec3,
    opening: [i32; 3],
) -> bool {
    let delta = target - mob_eye;
    let dist = delta.length_squared().sqrt();
    if dist <= 0.5 {
        return true;
    }
    match world.block_interaction_ray_current(mob_eye, delta * (1. / dist), dist + 0.01) {
        Ok(None) => true,
        Ok(Some(hit)) => hit.block_pos == opening,
        Err(_) => false,
    }
}
