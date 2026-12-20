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
    // Only a walk off standing ground counts, not a fall already under way.
    if !standing_under(world, feet) {
        return false;
    }
    hole_at(
        world,
        stream,
        collisions,
        feet,
        feet[0] + heading[0] * LOOK_AHEAD,
        feet[2] + heading[1] * LOOK_AHEAD,
    )
}

/// Furthest a jump can carry: jump impulse 0.42 with gravity 0.08 gives about
/// five rising ticks and eleven in the air, at 0.1 per tick walking (0.13
/// sprinting plus a 0.2 sprint impulse). Two blocks covers the whole arc.
const JUMP_REACH: f32 = 2.;
const JUMP_SAMPLE: f32 = 0.5;

/// True when no sampled point along a jump has a landing: every sample is a
/// deep hole with no water or unknown terrain. A nearer valid landing keeps
/// ordinary gap jumps possible.
pub fn jump_hole_ahead(
    world: &sim::PaletteWorld<'_>,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    heading: [f32; 2],
) -> bool {
    let mut sample = JUMP_SAMPLE;
    while sample <= JUMP_REACH {
        if !hole_at(
            world,
            stream,
            collisions,
            feet,
            feet[0] + heading[0] * sample,
            feet[2] + heading[1] * sample,
        ) {
            return false;
        }
        sample += JUMP_SAMPLE;
    }
    true
}

/// Whether the player still stands on ground under its feet.
pub fn standing_under(world: &sim::PaletteWorld<'_>, feet: [f32; 3]) -> bool {
    let y = f64::from(feet[1]);
    let under = Aabb::new(
        Vec3::new(f64::from(feet[0]) - 0.3, y - 0.1, f64::from(feet[2]) - 0.3),
        Vec3::new(f64::from(feet[0]) + 0.3, y, f64::from(feet[2]) + 0.3),
    );
    world
        .collision_boxes(under)
        .is_ok_and(|found| !found.value.is_empty())
}

/// Whether one point ahead has no landing within `DEEPEST_FALL`. Water and
/// unknown terrain count as a landing, as in `hole_ahead`.
pub fn hole_at(
    world: &sim::PaletteWorld<'_>,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    x: f32,
    z: f32,
) -> bool {
    let y = f64::from(feet[1]);
    let body = Aabb::new(
        Vec3::new(f64::from(x) - 0.3, y - DEEPEST_FALL, f64::from(z) - 0.3),
        Vec3::new(f64::from(x) + 0.3, y + 1.2, f64::from(z) + 0.3),
    );
    let empty = world
        .collision_boxes(body)
        .is_ok_and(|found| found.value.is_empty());
    empty
        && !(0..=5).any(|down| {
            let cell = [x, feet[1] - down as f32, z].map(|v| v.floor() as i32);
            terrain::identifier(stream, collisions, cell)
                .is_none_or(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"))
        })
}
