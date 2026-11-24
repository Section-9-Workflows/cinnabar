//! Conservative observer policy: avoid hostile mobs and defend only after damage.
use std::time::Duration;

#[derive(Default)]
pub struct Survival {
    health: Option<f32>,
    hurt_revision: u64,
    initialized: bool,
    hurt_until: Duration,
    threat: Option<u64>,
    goal: Option<[f32; 3]>,
    reconsider_at: Duration,
}

pub struct Escape {
    pub goal: [f32; 3],
    pub threat: u64,
    pub position: [f32; 3],
    pub defend: bool,
    pub changed: bool,
}

/// Neutral mobs and custom actors require additional evidence before retaliation is safe.
pub fn hostile(actor: &client_world::ActorSnapshot) -> bool {
    let protocol::ActorKind::Entity { identifier } = &actor.kind else {
        return false;
    };
    !actor.life().dead
        && matches!(
            identifier.as_ref(),
            "minecraft:zombie"
                | "minecraft:husk"
                | "minecraft:drowned"
                | "minecraft:skeleton"
                | "minecraft:stray"
                | "minecraft:wither_skeleton"
                | "minecraft:bogged"
                | "minecraft:creeper"
                | "minecraft:witch"
                | "minecraft:pillager"
                | "minecraft:vindicator"
                | "minecraft:evocation_illager"
                | "minecraft:ravager"
                | "minecraft:vex"
                | "minecraft:blaze"
                | "minecraft:phantom"
                | "minecraft:hoglin"
                | "minecraft:zoglin"
                | "minecraft:piglin_brute"
                | "minecraft:silverfish"
                | "minecraft:endermite"
        )
}

impl Survival {
    pub fn update(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        feet: [f32; 3],
        health: Option<f32>,
        now: Duration,
    ) -> Option<Escape> {
        let mut hurt = self.health.zip(health).is_some_and(|(old, new)| new < old);
        self.health = health;
        for event in stream.authority().combat_evidence() {
            if self.initialized && event.revision > self.hurt_revision {
                hurt |= event.runtime_id == stream.local_player_runtime_id()
                    && event.kind == client_world::ActorCombatKind::Hurt;
            }
            self.hurt_revision = self.hurt_revision.max(event.revision);
        }
        self.initialized = true;
        if hurt {
            self.hurt_until = now + Duration::from_secs(12);
            tracing::warn!(?health, "Observer took damage; prioritizing escape");
        }
        let threat = stream
            .authority()
            .remote_actors()
            .filter(|a| hostile(a) && a.position.iter().all(|v| v.is_finite()))
            .filter(|a| (a.position[1] - feet[1]).abs() < 5.0)
            .map(|a| (a, (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])))
            .filter(|(_, d)| *d < if now < self.hurt_until { 16.0 } else { 8.0 })
            .min_by(|(_, a), (_, b)| a.total_cmp(b));
        let Some((actor, distance)) = threat else {
            self.threat = None;
            self.goal = None;
            return None;
        };
        let changed = self.threat != Some(actor.runtime_id) || now >= self.reconsider_at;
        if changed {
            let dx = feet[0] - actor.position[0];
            let dz = feet[2] - actor.position[2];
            let length = dx.hypot(dz);
            let (dx, dz) = if length > 0.1 {
                (dx / length, dz / length)
            } else {
                (1.0, 0.0)
            };
            self.goal = Some([feet[0] + dx * 12.0, feet[1], feet[2] + dz * 12.0]);
            self.threat = Some(actor.runtime_id);
            self.reconsider_at = now + Duration::from_secs(2);
            tracing::info!(actor = actor.runtime_id, kind = ?actor.kind, distance, "Observer avoiding nearby hostile mob");
        }
        let creeper = matches!(&actor.kind, protocol::ActorKind::Entity { identifier } if identifier.as_ref() == "minecraft:creeper");
        Some(Escape {
            goal: self.goal?,
            threat: actor.runtime_id,
            position: actor.position,
            changed,
            // Damage does not identify its source. Only an already hostile mob in contact
            // range qualifies; creepers are escaped without stopping to trade blows.
            defend: !creeper && now < self.hurt_until && distance < 3.0,
        })
    }
}
