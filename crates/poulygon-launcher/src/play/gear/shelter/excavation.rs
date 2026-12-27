//! Progress on an unfinished refuge, and when to give its hillside up.
use super::{Gear, ROOM_DEPTH, Shelter};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use std::time::Duration;

/// Fruitless work on an unfinished site before another hillside is tried.
pub(super) const SITE_PATIENCE: Duration = Duration::from_secs(120);

impl Shelter {
    /// The landing in front of the mouth, where excavation starts.
    pub(in crate::play::gear) fn landing(&self) -> [f32; 3] {
        let p = self.cell(-1, 0, 0);
        [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5]
    }

    /// True on the landing or in the dug entry, where the next block is in
    /// plain view. The walker stops 0.7 blocks short of a goal.
    pub(super) fn at_workface(&self, feet: [f32; 3]) -> bool {
        let landing = self.landing();
        let (depth, _, across) = self.local_coords(feet.map(|v| v.floor() as i32));
        let near = (feet[0] - landing[0]).hypot(feet[2] - landing[2]) <= 1.;
        (feet[1] - landing[1]).abs() < 0.6
            && (near || (across == 0 && (-1..ROOM_DEPTH).contains(&depth)))
    }

    /// Account for one excavation tick, and return the fruitless time so far.
    /// A new block or getting closer to the landing is progress.
    pub(super) fn excavation_tick(
        &mut self,
        target: [i32; 3],
        feet: [f32; 3],
        now: Duration,
    ) -> Duration {
        let landing = self.landing();
        let distance = (feet[0] - landing[0]).hypot(feet[2] - landing[2]);
        if self.last_block != Some(target) {
            self.last_block = Some(target);
            self.fruitless = Duration::ZERO;
            self.nearest = distance;
            tracing::info!(?target, "Shelter excavation next block");
        } else if distance < self.nearest - 0.5 {
            self.fruitless = Duration::ZERO;
            self.nearest = distance;
        } else {
            self.fruitless += now
                .saturating_sub(self.worked_at)
                .min(Duration::from_millis(500));
        }
        self.worked_at = now;
        self.fruitless
    }
}

impl Gear {
    pub(in crate::play::gear) fn reconsider_unfinished_refuge(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        now: Duration,
    ) {
        // A slow walk back is no reason to forget the house we live in: without
        // it there is no way home, no cover for the night and no bed spot.
        if self.home_adopted {
            return;
        }
        let Some(site) = &self.shelter else {
            return;
        };
        // An unfinished excavation keeps its own count of fruitless work.
        if site.established || (!site.room_clear(stream, collisions) && site.fruitless <= SITE_PATIENCE) {
            return;
        }
        if site.loaded(stream, collisions) && !site.has_door(stream, collisions) {
            self.events
                .push(serde_json::json!({"kind":"shelter_approach_abandoned",
                "dimension":site.dimension,"mouth":site.mouth,
                "reason":"Unproductive approach; retain excavation and choose a local refuge"}));
            self.rejected
                .push((site.mouth, now + Duration::from_secs(300)));
            self.shelter = None;
            self.shelter_search = now;
        }
    }
}
