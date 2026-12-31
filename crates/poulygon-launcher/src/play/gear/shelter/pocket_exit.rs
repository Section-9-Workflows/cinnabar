//! Dawn exit hold for a sealed pocket or a plugged doorway.
//!
//! A listed hostile that can see the opening keeps the enclosure shut.
//! Melee and other listed hostiles count within 16 m. Skeleton, stray,
//! bogged and pillager count within 24 m. A creeper also counts within
//! 24 m. Ranged and explosive hostiles are read from the live entity
//! list, not the observation voxel window. The pocket hold rechecks
//! before the roof breaks and again at exit completion. While rain or
//! thunder keeps undead from burning, a nearby shooter or creeper keeps
//! the pocket shut. An enderman counts only when it is angry or
//! targeting the player. The wait is bounded so the expedition still
//! has most of the day. Damage during an opening puts the fill back.
//! When the bound expires with the hostile still near, the exit does
//! not hold a second time and does not break the roof over the pocket.
//! It cuts the stair on the side farthest from the hostile, tunnels
//! at least one cell away underground, and surfaces there. The exit
//! event names that side and the hostile distance at the bound.
//! Another player within 32 m gates the same hold with reason
//! `player_near`, and so does a player seen inside 32 m in the last
//! 20 s. The local player never gates it. When the bound expires with
//! a player still near, the far side is chosen away from that player.

use super::super::{Gear, Objective};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::json;
use std::time::Duration;

/// Hostiles named for the dawn opening check.
const EXIT_RANGE: f32 = 16.0;
/// Skeleton, stray, bogged and pillager can shoot from farther out.
const RANGED_EXIT_RANGE: f32 = 24.0;
/// Recheck and log cadence while the opening stays shut.
const RECHECK: Duration = Duration::from_secs(3);
/// Other players gate the dawn exit inside this range. It sits past
/// the 24 m ranged mob range, since a player can close that gap in
/// the seconds an exit takes.
const PLAYER_NEAR_RANGE: f32 = 32.0;
/// A player seen inside the range still gates the exit for this long
/// after the sighting, so a player who steps out of view at the
/// opening does not clear it at once.
const PLAYER_SEEN_WINDOW: Duration = Duration::from_secs(20);
/// Extra hold after the after-dawn window. Daylight is about 11 minutes,
/// so this still leaves most of the day for the expedition.
const HOLD_LIMIT: Duration = Duration::from_secs(90);
/// Logged with every pocket dawn-exit hold so the live bound is visible.
const HOLD_LIMIT_SECS: u64 = 90;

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
        || kind.contains("bogged")
        || kind.contains("stray")
        || kind.contains("husk")
        || kind.contains("drowned")
        || kind.contains("pillager")
        || kind.contains("vindicator")
        || kind.contains("slime")
}

/// Skeleton, stray, bogged and pillager use the wider opening range.
pub(in crate::play::gear) fn ranged_exit_shooter(kind: &str) -> bool {
    kind.contains("skeleton")
        || kind.contains("stray")
        || kind.contains("bogged")
        || kind.contains("pillager")
}

/// Creeper is the explosive hostile that can kill at the opening.
pub(in crate::play::gear) fn explosive_exit_hostile(kind: &str) -> bool {
    kind.contains("creeper")
}

/// Undead that burn in clear daylight. Rain or thunder keeps them alive.
pub(in crate::play::gear) fn undead_exit_hostile(kind: &str) -> bool {
    kind.contains("skeleton")
        || kind.contains("stray")
        || kind.contains("bogged")
        || kind.contains("zombie")
        || kind.contains("husk")
        || kind.contains("drowned")
}

/// Range for a listed opening hostile. Ranged shooters use 24 m.
pub(in crate::play::gear) fn exit_hold_range(kind: &str) -> f32 {
    if ranged_exit_shooter(kind) {
        RANGED_EXIT_RANGE
    } else {
        EXIT_RANGE
    }
}

fn actor_has_flag(actor: &client_world::ActorSnapshot, bit: protocol_ids::ActorFlag) -> bool {
    use protocol_ids::ActorDataKey;
    matches!(
        actor.metadata.get(&ActorDataKey::Flags.wire_value()),
        Some(
            protocol::ActorMetadataValue::Flags(flags)
                | protocol::ActorMetadataValue::FlagsExtended(flags)
        ) if flags & (1_u64 << bit.wire_value()) != 0
    )
}

/// True when this enderman is angry or targeting the local player.
pub(in crate::play::gear) fn angry_or_aggro_enderman(
    actor: &client_world::ActorSnapshot,
    local_player_unique_id: i64,
) -> bool {
    let protocol::ActorKind::Entity { identifier } = &actor.kind else {
        return false;
    };
    identifier.as_ref() == "minecraft:enderman"
        && !actor.life().dead
        && (actor_has_flag(actor, protocol_ids::ActorFlag::Angry)
            || actor.target_unique_id() == Some(local_player_unique_id))
}

/// True when this actor should hold a dawn opening.
pub(in crate::play::gear) fn exit_hold_actor(
    actor: &client_world::ActorSnapshot,
    local_player_unique_id: i64,
) -> bool {
    if angry_or_aggro_enderman(actor, local_player_unique_id) {
        return true;
    }
    if !crate::play::observer::hostile(actor) {
        return false;
    }
    let protocol::ActorKind::Entity { identifier } = &actor.kind else {
        return false;
    };
    listed_exit_hostile(identifier.as_ref())
}

/// Doorway threats carry a kind and runtime id. Endermen need the live actor.
pub(in crate::play::gear) fn threat_holds_exit(
    stream: &WorldStream,
    kind: &str,
    runtime_id: Option<u64>,
) -> bool {
    if listed_exit_hostile(kind) {
        return true;
    }
    if !kind.contains("enderman") {
        return false;
    }
    let Some(runtime_id) = runtime_id else {
        return false;
    };
    stream.authority().actor(runtime_id).is_some_and(|actor| {
        angry_or_aggro_enderman(actor, stream.authority().local_player_unique_id())
    })
}

impl Gear {
    /// Closest listed hostile in range that has line of sight to `opening`.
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
        let local_id = stream.authority().local_player_unique_id();
        let mut best: Option<ExitThreat> = None;
        for actor in stream.authority().remote_actors() {
            if !exit_hold_actor(actor, local_id) {
                continue;
            }
            let protocol::ActorKind::Entity { identifier } = &actor.kind else {
                continue;
            };
            let kind = identifier.as_ref();
            let pos = actor.position;
            let dist = (pos[0] - feet[0])
                .hypot(pos[2] - feet[2])
                .hypot(pos[1] - feet[1]);
            let open_dist = (pos[0] - (opening[0] as f32 + 0.5))
                .hypot(pos[2] - (opening[2] as f32 + 0.5))
                .hypot(pos[1] - (opening[1] as f32 + 0.5));
            let distance = dist.min(open_dist);
            if distance > exit_hold_range(kind) {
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

    /// Closest ranged or explosive hostile within 24 m on the live entity
    /// list. This does not use the observation voxel window or a line of
    /// sight ray. A shooter that the sky is burning does not hold.
    pub(in crate::play::gear) fn dawn_exit_presence_threat(
        &self,
        stream: &WorldStream,
        opening: [i32; 3],
        feet: [f32; 3],
    ) -> Option<ExitThreat> {
        let local_id = stream.authority().local_player_unique_id();
        let mut best: Option<ExitThreat> = None;
        for actor in stream.authority().remote_actors() {
            if !exit_hold_actor(actor, local_id) {
                continue;
            }
            let protocol::ActorKind::Entity { identifier } = &actor.kind else {
                continue;
            };
            let kind = identifier.as_ref();
            if !ranged_exit_shooter(kind) && !explosive_exit_hostile(kind) {
                continue;
            }
            if undead_exit_hostile(kind) && self.undead_burn {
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
            if distance > RANGED_EXIT_RANGE {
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

    /// The nearest other player inside the exit range, or one seen
    /// inside it in the last 20 s. The local player is never returned,
    /// since the actor scan drops the local runtime id.
    fn exit_player_near(
        &mut self,
        stream: &WorldStream,
        feet: [f32; 3],
        now: Duration,
        opening: [i32; 3],
    ) -> Option<(ExitThreat, String, f32)> {
        if let Some((_id, name, distance, position, _uuid)) =
            self.nearest_remote_player(stream, feet, PLAYER_NEAR_RANGE)
        {
            self.survival.pocket_exit_player_seen =
                Some((name.clone(), distance, position, now));
            return Some((
                ExitThreat {
                    kind: "minecraft:player".to_owned(),
                    distance,
                    position,
                    opening,
                },
                name,
                0.0,
            ));
        }
        if let Some((name, distance, position, seen_at)) =
            self.survival.pocket_exit_player_seen.clone()
        {
            let age = now.saturating_sub(seen_at);
            if age <= PLAYER_SEEN_WINDOW {
                return Some((
                    ExitThreat {
                        kind: "minecraft:player".to_owned(),
                        distance,
                        position,
                        opening,
                    },
                    name,
                    age.as_secs_f32(),
                ));
            }
            self.survival.pocket_exit_player_seen = None;
        }
        None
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
        let presence = self.dawn_exit_presence_threat(stream, opening, feet);
        let los = self.opening_threat(stream, collisions, opening, feet);
        let los = los.filter(|threat| {
            !(undead_exit_hostile(&threat.kind) && self.undead_burn)
        });
        let (threat, reason) = match (presence, los) {
            (Some(threat), _) => (Some(threat), "hostile_present"),
            (None, Some(threat)) => (Some(threat), "hostile_los_to_opening"),
            (None, None) => (None, "opening_clear"),
        };
        // A nearby player outranks the mob check for the side choice,
        // since the exit leaves away from whoever can reach it first.
        let player = self.exit_player_near(stream, feet, now, opening);
        let (threat, reason, player_name, seen_ago) = match player {
            Some((threat, name, ago)) => (Some(threat), "player_near", Some(name), ago),
            None => (threat, reason, None, 0.0),
        };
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
                        "reason": reason,
                        "hostile": threat.kind,
                        "distance": threat.distance,
                        "hostile_position": threat.position,
                        "opening": threat.opening,
                        "held_seconds": held.as_secs_f32(),
                        "hold_limit_seconds": HOLD_LIMIT_SECS,
                        "undead_burn": self.undead_burn,
                        "position": feet,
                        "player": player_name,
                        "seen_seconds_ago": seen_ago,
                    }));
                    tracing::info!(
                        reason,
                        hostile = %threat.kind,
                        distance = threat.distance,
                        opening = ?threat.opening,
                        held_seconds = held.as_secs_f32(),
                        hold_limit_seconds = HOLD_LIMIT_SECS,
                        undead_burn = self.undead_burn,
                        position = ?feet,
                        "Holding the sealed pocket for a dawn-exit hostile"
                    );
                }
                self.survival.pocket_exit_away =
                    Some(Self::exit_side_away(feet, Some(threat)));
                self.goal = None;
                self.mine = None;
                self.holding_now = true;
                self.pursue(
                    Objective::Escape,
                    if player_name.is_some() {
                        "Get safe: holding sealed pocket, player near the opening"
                    } else {
                        "Get safe: holding sealed pocket, hostile at the opening"
                    },
                );
                return true;
            }
            self.survival.pocket_exit_bound_threat = Some(threat.clone());
            self.events.push(json!({
                "kind": "pocket_exit_hold",
                "reason": "hold_limit",
                "hostile": threat.kind,
                "distance": threat.distance,
                "opening": threat.opening,
                "held_seconds": held.as_secs_f32(),
                "hold_limit_seconds": HOLD_LIMIT_SECS,
                "undead_burn": self.undead_burn,
                "position": feet,
                "player": player_name,
                "bound_reason": reason,
                "seen_seconds_ago": seen_ago,
            }));
            tracing::info!(
                reason = "hold_limit",
                hostile = %threat.kind,
                distance = threat.distance,
                hold_limit_seconds = HOLD_LIMIT_SECS,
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
                "hold_limit_seconds": HOLD_LIMIT_SECS,
                "undead_burn": self.undead_burn,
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
