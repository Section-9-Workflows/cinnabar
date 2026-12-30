//! Where food animals were last seen, so a hungry player has somewhere to go.
use super::{Gear, close, health, select_tool, strategy::Objective};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use protocol::ActorKind;
use std::time::Duration;

/// How long a sighting stays worth walking to.
/// It outlasts a night under cover, so the morning has somewhere to start.
const FRESH: Duration = Duration::from_secs(900);
/// Longest walk to a remembered animal, in blocks.
const VISIT_RANGE: f32 = 64.;
/// Within this of an old sighting the animal would be in view again.
const ARRIVED: f32 = 10.;
/// A chase or walk that gets no closer for this long is given up.
const NO_GAIN: Duration = Duration::from_secs(20);
const AVOID: Duration = Duration::from_secs(120);

#[derive(Clone, Copy)]
struct Sighting {
    animal: u64,
    dimension: i32,
    position: [f32; 3],
    at: Duration,
}

#[derive(Default)]
pub(super) struct Sightings {
    seen: Vec<Sighting>,
    next_look: Duration,
    /// Animal being approached, the closest approach, and when that was.
    approach: Option<(u64, f32, Duration)>,
    avoided: Vec<(u64, Duration)>,
}

impl Sightings {
    /// Whether an animal may be approached now: not one given up recently.
    pub fn allowed(&self, animal: u64, now: Duration) -> bool {
        !self
            .avoided
            .iter()
            .any(|(id, until)| *id == animal && *until > now)
    }

    /// Temporarily exclude an animal from sighting visits after a hunt gave up on it.
    pub(super) fn avoid(&mut self, animal: u64, now: Duration) {
        self.avoided.retain(|(_, until)| *until > now);
        if !self.avoided.iter().any(|(id, _)| *id == animal) {
            self.avoided.push((animal, now + AVOID));
        }
    }

    /// Record the approach to an animal. False once it has stopped getting
    /// closer, after which the animal is left alone for a while.
    pub fn gaining(&mut self, animal: u64, distance: f32, now: Duration) -> bool {
        match &mut self.approach {
            Some((id, best, since)) if *id == animal => {
                // In reach, the fight itself is the progress.
                if distance < *best - 1. || distance < 4. {
                    *best = distance;
                    *since = now;
                } else if now.saturating_sub(*since) > NO_GAIN {
                    self.avoided.retain(|(_, until)| *until > now);
                    self.avoided.push((animal, now + AVOID));
                    self.approach = None;
                    return false;
                }
            }
            _ => self.approach = Some((animal, distance, now)),
        }
        true
    }

    /// Delete a sighting on the first visit that finds nothing there.
    pub(super) fn forget_visited(&mut self, dimension: i32, position: [f32; 3]) {
        self.seen.retain(|s| {
            s.dimension != dimension || flat(s.position, position) > ARRIVED
        });
        self.approach = None;
    }

    /// Nearest fresh sighting on natural open ground in the current dimension.
    /// A sighting is a decaying hint for where to start a sweep, not a trip
    /// destination.
    pub(super) fn nearest_sighting(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<[f32; 3]> {
        let dimension = stream.current_dimension();
        self.seen
            .iter()
            .filter(|s| {
                s.dimension == dimension
                    && now.saturating_sub(s.at) < FRESH
                    && flat(s.position, feet) < VISIT_RANGE
                    && flat(s.position, feet) > ARRIVED
                    && self.allowed(s.animal, now)
                    && health::open_ground(stream, collisions, s.position)
            })
            .min_by(|a, b| flat(a.position, feet).total_cmp(&flat(b.position, feet)))
            .map(|s| s.position)
    }
}

impl Gear {
    /// Remember the wild food and wool animals in view. Cheap enough for every update.
    pub(super) fn watch_prey(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if now < self.sightings.next_look {
            return;
        }
        self.sightings.next_look = now + Duration::from_secs(1);
        if let Some(berries) = self.menu_state.nearest.get("berries") {
            self.hunt.note_berries(*berries);
        }
        let dimension = stream.current_dimension();
        // A place already in view with no animal left there is forgotten.
        self.sightings.seen.retain(|s| {
            now.saturating_sub(s.at) < FRESH
                && (s.dimension != dimension || flat(s.position, feet) > ARRIVED)
        });
        for actor in stream.authority().remote_actors() {
            if !super::hunt::wild_animal_allowed(stream, collisions, actor) {
                continue;
            }
            if matches!(
                &actor.kind,
                ActorKind::Entity { identifier } if identifier.as_ref() == "minecraft:sheep"
            ) {
                // Remembering a sheep the hunt will not take sent the player
                // back to it each time it turned away.
                if self.sheep_wanted(player, actor, now) {
                    self.hunt.note_sheep(actor.position);
                }
            }
            let sighting = Sighting {
                animal: actor.runtime_id,
                dimension,
                position: actor.position,
                at: now,
            };
            match self
                .sightings
                .seen
                .iter_mut()
                .find(|s| s.animal == actor.runtime_id)
            {
                Some(known) => *known = sighting,
                None => self.sightings.seen.push(sighting),
            }
        }
    }

    /// Walk to the nearest animal remembered from the last few minutes.
    pub(super) fn visit_prey(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let dimension = stream.current_dimension();
        let danger = self.unsafe_area();
        let target = self
            .sightings
            .seen
            .iter()
            .filter(|s| {
                s.dimension == dimension
                    && now.saturating_sub(s.at) < FRESH
                    && flat(s.position, feet) < VISIT_RANGE
                    && danger.is_none_or(|d| flat(s.position, d) > 40.)
                    && self.sightings.allowed(s.animal, now)
                    && health::open_ground(stream, collisions, s.position)
            })
            .min_by(|a, b| flat(a.position, feet).total_cmp(&flat(b.position, feet)))
            .copied();
        let Some(target) = target else {
            return false;
        };
        if !self
            .sightings
            .gaining(target.animal, flat(target.position, feet), now)
        {
            return false;
        }
        close(player);
        select_tool(player, "_sword");
        self.goal = Some(target.position);
        self.pursue(
            Objective::RecoverHealth,
            "Return to where a food animal was seen",
        );
        self.note("Recovery: returning to where a food animal was seen");
        true
    }
}

fn flat(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}
