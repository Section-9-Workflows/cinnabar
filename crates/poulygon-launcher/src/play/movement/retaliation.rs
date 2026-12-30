//! Defensive permission from nearby attack cues and local damage.
//! Players and neutral actors are never targeted proactively; retaliation arms
//! only after correlated damage from that attacker.
use std::time::Duration;

const SWING_WINDOW: Duration = Duration::from_millis(1200);
const HURT_WINDOW: Duration = Duration::from_millis(600);
const RETALIATION_DURATION: Duration = Duration::from_secs(15);
const PLAYER_THREAT_MEMORY: Duration = Duration::from_secs(60);
const DISENGAGE_DISTANCE: f32 = 20.0;
const DISENGAGE_GRACE: Duration = Duration::from_secs(6);

/// Last damage received, retained for observation telemetry. The source is
/// only ever an attacker the retaliation correlation already identified; no
/// cause (fall, fire, explosion) is inferred from a bare health drop.
#[derive(Clone, Debug)]
pub struct DamageRecord {
    /// Mob identifier or player username of the correlated attacker, or
    /// `None` when the damage could not be attributed.
    pub source: Option<String>,
    /// Health lost in the units supplied to `update` (hearts).
    pub amount: f32,
    /// Session elapsed time when the damage arrived.
    pub at: Duration,
}

fn damage_source(actor: &client_world::ActorSnapshot) -> Option<String> {
    match &actor.kind {
        protocol::ActorKind::Entity { identifier } => Some(identifier.to_string()),
        protocol::ActorKind::Player { username, .. } => Some(username.to_string()),
    }
}

pub struct Retaliation {
    pub enabled: bool,
    sequence: Option<u64>,
    hurt_revision: u64,
    health: Option<f32>,
    swings: Vec<(u64, u64, Duration)>,
    hurt_at: Option<Duration>,
    target: Option<(u64, u64, u64, Duration)>,
    player_threat: Option<(u64, String, Duration)>,
    far_since: Option<Duration>,
    last_damage: Option<DamageRecord>,
}

impl Default for Retaliation {
    fn default() -> Self {
        Self {
            enabled: true,
            sequence: None,
            hurt_revision: 0,
            health: None,
            swings: Vec::new(),
            hurt_at: None,
            target: None,
            player_threat: None,
            far_since: None,
            last_damage: None,
        }
    }
}

fn is_projectile(actor: &client_world::ActorSnapshot) -> bool {
    matches!(
        &actor.kind,
        protocol::ActorKind::Entity { identifier }
            if matches!(
                identifier.as_ref(),
                "minecraft:arrow"
                    | "minecraft:thrown_trident"
                    | "minecraft:snowball"
                    | "minecraft:egg"
                    | "minecraft:wind_charge_projectile"
            )
    )
}

impl Retaliation {
    pub fn clear(&mut self) {
        let enabled = self.enabled;
        let last_damage = self.last_damage.take();
        *self = Self {
            enabled,
            last_damage,
            ..Self::default()
        };
    }

    /// Last attributed damage for the observation stream. Absence means no
    /// damage has been seen, not that the source was guessed.
    pub fn last_damage(&self) -> Option<&DamageRecord> {
        self.last_damage.as_ref()
    }

    pub fn active_target(&self, now: Duration) -> Option<u64> {
        self.enabled
            .then_some(self.target)
            .flatten()
            .filter(|&(_, _, _, until)| now < until)
            .map(|(id, _, _, _)| id)
    }

    /// Bounded memory of a player who attacked us, retained after the shorter
    /// retaliation window so flee, hide and shelter holds do not drop a
    /// ranged player attacker.
    pub fn active_player_attacker(&self, now: Duration) -> Option<(u64, &str)> {
        self.enabled
            .then_some(self.player_threat.as_ref())
            .flatten()
            .filter(|(_, _, until)| now < *until)
            .map(|(id, name, _)| (*id, name.as_str()))
    }

    fn tracks_target(&self, actor: &client_world::ActorSnapshot, now: Duration) -> bool {
        self.enabled
            && !actor.life().dead
            && self.target.is_some_and(|(id, spawn, life, until)| {
                id == actor.runtime_id
                    && spawn == actor.spawn_revision
                    && life == actor.life().life
                    && now < until
            })
    }

    /// Automatic melee retaliation permission. Never permits melee against a
    /// player attacker: aggressive players are handled by hiding and fleeing,
    /// never a straight fight.
    pub fn permits(&self, actor: &client_world::ActorSnapshot, now: Duration) -> bool {
        !matches!(actor.kind, protocol::ActorKind::Player { .. })
            && self.tracks_target(actor, now)
    }

    pub fn update(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        eye: [f32; 3],
        health: Option<f32>,
        now: Duration,
        active: bool,
        poison_exempt: bool,
    ) {
        let authority = stream.authority();
        let initialized = self.sequence.is_some();
        let damage_amount = self
            .health
            .zip(health)
            .map(|(before, after)| (before - after).max(0.0))
            .unwrap_or(0.0);
        let mut hurt = initialized && self.health.zip(health).is_some_and(|(a, b)| b < a);
        if poison_exempt
            && self
                .health
                .zip(health)
                .is_some_and(|(a, b)| b < a && b >= 0.05 && b >= a - 0.0501)
        {
            hurt = false;
        }
        self.health = health;
        for event in authority.combat_evidence() {
            if event.revision > self.hurt_revision && initialized {
                hurt |= event.runtime_id == stream.local_player_runtime_id()
                    && event.dimension == stream.current_dimension()
                    && event.kind == client_world::ActorCombatKind::Hurt;
            }
            self.hurt_revision = self.hurt_revision.max(event.revision);
        }
        if hurt {
            let source = self.target.and_then(|(id, spawn, life, _)| {
                authority
                    .actor(id)
                    .filter(|actor| actor.spawn_revision == spawn && actor.life().life == life)
                    .and_then(damage_source)
            });
            self.last_damage = Some(DamageRecord {
                source,
                amount: damage_amount,
                at: now,
            });
        }
        self.swings
            .retain(|&(_, _, at)| now.saturating_sub(at) < SWING_WINDOW);
        for actor in authority.remote_actors() {
            if authority
                .actor_action_history(actor.runtime_id)
                .iter()
                .any(|action| {
                    self.sequence
                        .is_some_and(|seq| action.event.ingress_sequence > seq)
                        && action.kind == protocol::ActorActionKind::SwingArm
                        && action.event.actor_lifetime == actor.spawn_revision
                })
            {
                self.swings.retain(|&(id, _, _)| id != actor.runtime_id);
                self.swings
                    .push((actor.runtime_id, actor.spawn_revision, now));
            }
        }
        self.sequence = Some(stream.committed_sequence());
        if !active || !self.enabled {
            self.target = None;
            self.hurt_at = None;
            self.far_since = None;
            self.swings.clear();
            return;
        }
        if let Some((id, spawn, life, until)) = self.target {
            let valid = authority.actor(id).filter(|a| self.tracks_target(a, now));
            if let Some(actor) = valid {
                let dist = (actor.position[0] - eye[0])
                    .hypot(actor.position[2] - eye[2])
                    .hypot(actor.position[1] - eye[1]);
                if dist > DISENGAGE_DISTANCE {
                    let far = *self.far_since.get_or_insert(now);
                    if now.saturating_sub(far) >= DISENGAGE_GRACE {
                        self.target = None;
                        self.far_since = None;
                    }
                } else {
                    self.far_since = None;
                    // Refresh timer if the already-confirmed attacker keeps pressing or hurting us.
                    let swung = self
                        .swings
                        .iter()
                        .any(|&(sid, sspawn, _)| sid == id && sspawn == spawn);
                    if (hurt && dist <= 10.0) || (swung && dist <= 6.0) {
                        self.target =
                            Some((id, spawn, life, until.max(now + RETALIATION_DURATION)));
                        if let protocol::ActorKind::Player { username, .. } = &actor.kind {
                            self.player_threat = Some((
                                id,
                                username.to_string(),
                                now + PLAYER_THREAT_MEMORY,
                            ));
                        }
                    }
                }
            } else {
                self.target = None;
                self.far_since = None;
            }
        }
        if self
            .player_threat
            .as_ref()
            .is_some_and(|(_, _, until)| now >= *until)
        {
            self.player_threat = None;
        }
        if hurt {
            self.hurt_at = Some(now);
            tracing::info!(
                ?health,
                "Defensive damage received; checking nearby attack cues"
            );
        }
        if !self
            .hurt_at
            .is_some_and(|at| now.saturating_sub(at) < HURT_WINDOW)
        {
            self.hurt_at = None;
            return;
        }
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        let has_los = |source: [f32; 3], aim: [f32; 3], distance: f32| {
            matches!(
                world.block_interaction_ray_current(
                    vector(source),
                    vector(aim.map(|v| v / distance)),
                    f64::from(distance)
                ),
                Ok(None)
            )
        };
        let mut melee_candidates = authority.remote_actors().filter(|actor| {
            if actor.life().dead
                || !matches!(
                    actor.kind,
                    protocol::ActorKind::Player { .. } | protocol::ActorKind::Entity { .. }
                )
            {
                return false;
            }
            let Some((min, max)) = actor.bounding_box() else {
                return false;
            };
            let source = [
                actor.position[0],
                max[1] - (max[1] - min[1]) * 0.1,
                actor.position[2],
            ];
            let aim: [f32; 3] = std::array::from_fn(|i| eye[i] - source[i]);
            let distance = aim.iter().map(|v| v * v).sum::<f32>().sqrt();
            let horizontal = aim[0].hypot(aim[2]);
            if !distance.is_finite() || distance > 5.5 || distance < 0.01 || horizontal < 0.01 {
                return false;
            }
            let yaw = actor.head_yaw.to_radians();
            if (-yaw.sin() * aim[0] + yaw.cos() * aim[2]) / horizontal < 0.35 {
                return false;
            }
            let swing = self
                .swings
                .iter()
                .any(|&(id, spawn, _)| id == actor.runtime_id && spawn == actor.spawn_revision);
            let targeted = !matches!(actor.kind, protocol::ActorKind::Player { .. })
                && actor.target_unique_id() == Some(authority.local_player_unique_id());
            if !swing && !targeted {
                return false;
            }
            has_los(source, aim, distance)
        });
        let matched = match (melee_candidates.next(), melee_candidates.next()) {
            (Some(actor), None) => Some(actor),
            (Some(_), Some(_)) => return,
            (None, _) => {
                // Check for unambiguous ranged attack by a player when a projectile is right beside us.
                let nearby_projectile = authority.remote_actors().any(|a| {
                    is_projectile(a)
                        && a.position.iter().all(|v| v.is_finite())
                        && (a.position[0] - eye[0])
                            .hypot(a.position[2] - eye[2])
                            .hypot(a.position[1] - eye[1])
                            <= 3.5
                });
                if !nearby_projectile {
                    return;
                }
                let mut ranged_candidates = authority.remote_actors().filter(|actor| {
                    if actor.life().dead
                        || !matches!(actor.kind, protocol::ActorKind::Player { .. })
                    {
                        return false;
                    }
                    let Some((min, max)) = actor.bounding_box() else {
                        return false;
                    };
                    let source = [
                        actor.position[0],
                        max[1] - (max[1] - min[1]) * 0.1,
                        actor.position[2],
                    ];
                    let aim: [f32; 3] = std::array::from_fn(|i| eye[i] - source[i]);
                    let distance = aim.iter().map(|v| v * v).sum::<f32>().sqrt();
                    let horizontal = aim[0].hypot(aim[2]);
                    if !distance.is_finite()
                        || distance > 24.0
                        || distance < 1.0
                        || horizontal < 0.01
                    {
                        return false;
                    }
                    let yaw = actor.head_yaw.to_radians();
                    if (-yaw.sin() * aim[0] + yaw.cos() * aim[2]) / horizontal < 0.75 {
                        return false;
                    }
                    has_los(source, aim, distance)
                });
                match (ranged_candidates.next(), ranged_candidates.next()) {
                    (Some(actor), None) => Some(actor),
                    _ => None,
                }
            }
        };
        let Some(actor) = matched else {
            return;
        };
        // shortcut: hurt has no attacker ID; replace swing/aim correlation when the server supplies one.
        let dist = (actor.position[0] - eye[0])
            .hypot(actor.position[2] - eye[2])
            .hypot(actor.position[1] - eye[1]);
        self.target = Some((
            actor.runtime_id,
            actor.spawn_revision,
            actor.life().life,
            now + RETALIATION_DURATION,
        ));
        self.far_since = None;
        self.hurt_at = None;
        self.swings.retain(|&(id, _, _)| id != actor.runtime_id);
        if let Some(record) = self.last_damage.as_mut()
            && record.at == now
            && record.source.is_none()
        {
            record.source = damage_source(actor);
        }
        if let protocol::ActorKind::Player { username, .. } = &actor.kind {
            self.player_threat = Some((
                actor.runtime_id,
                username.to_string(),
                now + PLAYER_THREAT_MEMORY,
            ));
            tracing::warn!(
                target = actor.runtime_id,
                username = %username,
                distance = dist,
                memory_secs = PLAYER_THREAT_MEMORY.as_secs(),
                melee_retaliation = false,
                "Player attacker recorded in bounded threat memory; automatic melee retaliation suppressed"
            );
        } else {
            tracing::warn!(
                target = actor.runtime_id,
                kind = ?actor.kind,
                distance = dist,
                "Defensive retaliation armed by correlated damage and attack cue; attribution is approximate"
            );
        }
    }
}
