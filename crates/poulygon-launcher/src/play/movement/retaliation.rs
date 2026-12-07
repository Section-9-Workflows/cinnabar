//! Short-lived defensive permission from nearby attack cues and local damage.
use std::time::Duration;

pub struct Retaliation {
    pub enabled: bool,
    sequence: Option<u64>,
    hurt_revision: u64,
    health: Option<f32>,
    swings: Vec<(u64, u64, Duration)>,
    hurt_at: Option<Duration>,
    target: Option<(u64, u64, u64, Duration)>,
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
        }
    }
}

impl Retaliation {
    pub fn clear(&mut self) {
        *self = Self {
            enabled: self.enabled,
            ..Self::default()
        };
    }

    pub fn permits(&self, actor: &client_world::ActorSnapshot, now: Duration) -> bool {
        self.enabled
            && !actor.life().dead
            && self.target.is_some_and(|(id, spawn, life, until)| {
                id == actor.runtime_id
                    && spawn == actor.spawn_revision
                    && life == actor.life().life
                    && now < until
            })
    }

    pub fn update(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        eye: [f32; 3],
        health: Option<f32>,
        now: Duration,
        active: bool,
    ) {
        let authority = stream.authority();
        let initialized = self.sequence.is_some();
        let mut hurt = initialized && self.health.zip(health).is_some_and(|(a, b)| b < a);
        self.health = health;
        for event in authority.combat_evidence() {
            if event.revision > self.hurt_revision && initialized {
                hurt |= event.runtime_id == stream.local_player_runtime_id()
                    && event.dimension == stream.current_dimension()
                    && event.kind == client_world::ActorCombatKind::Hurt;
            }
            self.hurt_revision = self.hurt_revision.max(event.revision);
        }
        self.swings
            .retain(|&(_, _, at)| now.saturating_sub(at) < Duration::from_millis(800));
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
            self.swings.clear();
            return;
        }
        if self
            .target
            .is_some_and(|(id, _, _, _)| authority.actor(id).is_none_or(|a| !self.permits(a, now)))
        {
            self.target = None;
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
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_millis(400))
        {
            self.hurt_at = None;
            return;
        }
        let mut candidates = authority.remote_actors().filter(|actor| {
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
            if !distance.is_finite() || distance > 4.0 || distance < 0.01 || horizontal < 0.01 {
                return false;
            }
            let yaw = actor.head_yaw.to_radians();
            if (-yaw.sin() * aim[0] + yaw.cos() * aim[2]) / horizontal < 0.65 {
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
            let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
            matches!(
                world.block_interaction_ray_current(
                    vector(source),
                    vector(aim.map(|v| v / distance)),
                    f64::from(distance)
                ),
                Ok(None)
            )
        });
        let Some(actor) = candidates.next() else {
            return;
        };
        if candidates.next().is_some() {
            return;
        }
        // shortcut: hurt has no attacker ID; replace swing/aim correlation when the server supplies one.
        self.target = Some((
            actor.runtime_id,
            actor.spawn_revision,
            actor.life().life,
            now + Duration::from_secs(2),
        ));
        self.hurt_at = None;
        self.swings.retain(|&(id, _, _)| id != actor.runtime_id);
        tracing::warn!(target = actor.runtime_id, kind = ?actor.kind,
            "Defensive retaliation armed by correlated damage and attack cue; attribution is approximate");
    }
}
