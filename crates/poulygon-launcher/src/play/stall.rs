//! Notices a player held in one place with nothing to show for it.
use std::time::Duration;

/// How long one spot may be held without progress.
const PATIENCE: Duration = Duration::from_secs(150);
/// Getting this far from everywhere already held counts as progress. Pacing
/// back and forth over the same ground does not.
const HELD_RADIUS: f32 = 3.;
/// A second stall this close and this soon needs a stronger way out.
const REPEAT_RADIUS: f32 = 8.;
const REPEAT_WINDOW: Duration = Duration::from_secs(600);

/// Enough spots for a path far longer than one can pace within the patience.
const MAX_SPOTS: usize = 64;

#[derive(Default)]
pub struct Stall {
    spots: Vec<[f32; 3]>,
    since: Duration,
    health: Option<f32>,
    last: Option<([f32; 3], Duration)>,
}

/// One stall: how long the spot was held, and whether it follows another nearby.
pub struct Held {
    pub seconds: u64,
    pub again: bool,
}

fn apart(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

impl Stall {
    /// `progress` is an observed outcome since the last call: an inventory
    /// change, or a worked block broken or placed. Healing counts as well.
    /// `waiting` is a deliberate wait or a player not in control.
    pub fn observe(
        &mut self,
        feet: [f32; 3],
        health: Option<f32>,
        progress: bool,
        waiting: bool,
        now: Duration,
    ) -> Option<Held> {
        let healed = matches!((self.health, health), (Some(was), Some(is)) if is > was);
        self.health = health;
        if progress || waiting || healed || self.spots.is_empty() {
            self.spots.clear();
            self.spots.push(feet);
            self.since = now;
            return None;
        }
        if self
            .spots
            .iter()
            .all(|&spot| apart(spot, feet) > HELD_RADIUS)
        {
            if self.spots.len() == MAX_SPOTS {
                self.spots.remove(0);
            }
            self.spots.push(feet);
            self.since = now;
            return None;
        }
        let seconds = now.saturating_sub(self.since);
        if seconds < PATIENCE {
            return None;
        }
        let again = self.last.is_some_and(|(spot, at)| {
            apart(spot, feet) <= REPEAT_RADIUS && now.saturating_sub(at) <= REPEAT_WINDOW
        });
        self.last = Some((feet, now));
        self.spots.clear();
        self.spots.push(feet);
        self.since = now;
        Some(Held {
            seconds: seconds.as_secs(),
            again,
        })
    }
}
