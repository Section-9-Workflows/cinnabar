//! Keyboard-like movement for the automatic walker.
use super::super::gear::terrain;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::{Aabb, CollisionWorld, Vec3};

/// Deepest fall the walker may start without a deliberate step-off.
const DEEPEST_FALL: f64 = 5.3;
/// How far ahead to look for ground: one sprinting step and the slide after it.
const LOOK_AHEAD: f32 = 0.45;

/// Turns a partial walking speed into full key presses on some ticks.
///
/// The server moves a keyboard player at full speed whatever fraction the
/// client asks for, so a gentle approach used to end 0.7 blocks past its mark.
/// Each tick's push adds the same distance, so pressing on a share of the
/// ticks gives that share of the speed on both sides.
#[derive(Default)]
pub struct Pulse {
    tick: u64,
    credit: f32,
    pressed: bool,
}

impl Pulse {
    /// The movement to hold until the next tick: a full press or none.
    pub fn press(&mut self, movement: [f32; 2], tick: u64) -> [f32; 2] {
        let share = movement[0].hypot(movement[1]);
        if !(0.01..0.99).contains(&share) {
            *self = Self {
                tick,
                credit: 0.5,
                pressed: share >= 0.99,
            };
            return movement;
        }
        let ran = tick.saturating_sub(self.tick).min(4) as f32;
        if ran > 0. {
            self.credit += ran * (share - if self.pressed { 1. } else { 0. });
            self.credit = self.credit.clamp(-2., 1.);
            self.tick = tick;
            self.pressed = self.credit > 0.;
        }
        if self.pressed {
            movement.map(|v| v / share)
        } else {
            [0.; 2]
        }
    }
}

/// Whether walking on along `heading` would step into a hole too deep to drop
/// into. Water counts as a landing; unknown terrain does not count as a hole.
pub fn hole_ahead(
    world: &sim::PaletteWorld<'_>,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    heading: [f32; 2],
) -> bool {
    let ahead = [
        feet[0] + heading[0] * LOOK_AHEAD,
        feet[2] + heading[1] * LOOK_AHEAD,
    ];
    let y = f64::from(feet[1]);
    let body = |x: f32, z: f32| {
        Aabb::new(
            Vec3::new(f64::from(x) - 0.3, y - DEEPEST_FALL, f64::from(z) - 0.3),
            Vec3::new(f64::from(x) + 0.3, y + 1.2, f64::from(z) + 0.3),
        )
    };
    // Only a walk off standing ground counts, not a fall already under way.
    let under = Aabb::new(
        Vec3::new(f64::from(feet[0]) - 0.3, y - 0.1, f64::from(feet[2]) - 0.3),
        Vec3::new(f64::from(feet[0]) + 0.3, y, f64::from(feet[2]) + 0.3),
    );
    if !world
        .collision_boxes(under)
        .is_ok_and(|found| !found.value.is_empty())
    {
        return false;
    }
    let empty = world
        .collision_boxes(body(ahead[0], ahead[1]))
        .is_ok_and(|found| found.value.is_empty());
    empty
        && !(0..=5).any(|down| {
            let cell = [ahead[0], feet[1] - down as f32, ahead[1]].map(|v| v.floor() as i32);
            terrain::identifier(stream, collisions, cell)
                .is_none_or(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"))
        })
}
