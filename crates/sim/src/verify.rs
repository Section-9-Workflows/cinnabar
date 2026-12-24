//! Move verification for planners, built on the movement simulator.
//!
//! A planner calls [`verify_move`] before committing to a jump, drop or
//! climb. The simulator runs the real tick (gravity, jump impulse, step-up,
//! water and ladder handling from `Simulator::tick`) against the collision
//! world, so the verdict reflects the same shapes the live client collides
//! with instead of a planner-side height guess. Fall damage follows the
//! Bedrock rule used by prismarine-physics: no damage for the first three
//! blocks of fall distance, then one point per additional block, rounded
//! down. Water contact clears the accumulated distance inside the tick, so
//! a drop into water reports zero damage at any height.

use crate::{CollisionWorld, MovementInput, PlayerState, Simulator, Vec3};

/// Fall distance in blocks that deals no damage.
pub const SAFE_FALL_BLOCKS: f32 = 3.0;

/// Bedrock fall damage for an accumulated fall distance, in half-hearts.
///
/// Returns zero at or below [`SAFE_FALL_BLOCKS`]; above it, one point per
/// whole block beyond the safe distance.
#[must_use]
pub fn fall_damage(fall_distance: f32) -> u32 {
    if !fall_distance.is_finite() || fall_distance <= SAFE_FALL_BLOCKS {
        return 0;
    }
    (fall_distance - SAFE_FALL_BLOCKS).floor() as u32
}

/// How a verified move ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    /// Stood on ground within reach tolerance of the target.
    Reached,
    /// Stopped on ground short of the target (blocked or out of ticks).
    LandedShort,
    /// Still airborne when the tick budget ran out.
    Airborne,
    /// A tick failed against the world (unloaded or invalid terrain).
    WorldError,
}

/// Options for [`verify_move`].
#[derive(Debug, Clone, Copy)]
pub struct VerifyOptions {
    /// Maximum 20 Hz ticks to simulate.
    pub max_ticks: u32,
    /// Hold jump every tick (gap jumps and climbs that need it).
    pub jump: bool,
    /// Horizontal distance to the target that counts as reached.
    pub reach_xz: f64,
}

impl Default for VerifyOptions {
    fn default() -> Self {
        Self {
            max_ticks: 100,
            jump: false,
            reach_xz: 0.35,
        }
    }
}

/// Result of [`verify_move`].
#[derive(Debug, Clone, Copy)]
pub struct MoveVerdict {
    pub outcome: MoveOutcome,
    pub ticks: u32,
    pub final_position: Vec3,
    pub on_ground: bool,
    /// Largest fall distance seen, before any landing cleared it.
    pub peak_fall_distance: f32,
    /// Fall damage the landing deals, from [`fall_damage`].
    pub fall_damage: u32,
    /// Fall damage taken mid-verification is already in `fall_damage`;
    /// this is the distance that produced it.
    pub landing_fall_distance: f32,
}

/// Simulates walking (optionally jumping) from `start` toward `target`.
///
/// The input each tick steers straight at the target on the horizontal
/// plane. The caller's state is not modified; simulation runs on a clone.
#[must_use]
pub fn verify_move(
    world: &(impl CollisionWorld + ?Sized),
    start: &PlayerState,
    target: Vec3,
    options: VerifyOptions,
) -> MoveVerdict {
    let simulator = Simulator::default();
    let mut state = start.clone();
    let mut peak = state.fall_distance();
    let mut apex_y = state.position.y;
    let mut landing_distance = 0.0f32;
    let mut landed = false;
    let mut ticks = 0u32;
    for _ in 0..options.max_ticks.max(1) {
        let dx = target.x - state.position.x;
        let dz = target.z - state.position.z;
        let yaw = (-dx).atan2(dz).to_degrees();
        let input = MovementInput {
            forward: 1.0,
            yaw_degrees: yaw,
            jumping: options.jump,
            jump_pressed: options.jump,
            ..MovementInput::default()
        };
        let was_grounded = state.on_ground;
        let ticked = simulator.tick_with_controls(&mut state, input, world);
        if ticked.is_err() {
            return MoveVerdict {
                outcome: MoveOutcome::WorldError,
                ticks,
                final_position: state.position,
                on_ground: state.on_ground,
                peak_fall_distance: peak,
                fall_damage: fall_damage(landing_distance),
                landing_fall_distance: landing_distance,
            };
        }
        ticks += 1;
        peak = peak.max(state.fall_distance());
        if ticked
            .as_ref()
            .map(|out| out.tick_result.environment.in_water)
            .unwrap_or(false)
        {
            // Water contact clears fall distance in the tick; a later
            // grounding on the pool floor starts from the water surface.
            apex_y = state.position.y;
            landing_distance = 0.0;
        }
        if state.on_ground {
            if !was_grounded {
                // The tick clears fall distance on landing, so measure the
                // drop geometrically from the highest point of this fall.
                landing_distance = (apex_y - state.position.y).max(0.0) as f32;
                peak = peak.max(landing_distance);
                landed = true;
            }
            apex_y = state.position.y;
        } else {
            apex_y = apex_y.max(state.position.y);
        }
        let rest_dx = target.x - state.position.x;
        let rest_dz = target.z - state.position.z;
        if state.on_ground && (rest_dx * rest_dx + rest_dz * rest_dz).sqrt() <= options.reach_xz {
            return MoveVerdict {
                outcome: MoveOutcome::Reached,
                ticks,
                final_position: state.position,
                on_ground: true,
                peak_fall_distance: peak,
                fall_damage: fall_damage(landing_distance),
                landing_fall_distance: landing_distance,
            };
        }
    }
    MoveVerdict {
        outcome: if state.on_ground {
            MoveOutcome::LandedShort
        } else {
            MoveOutcome::Airborne
        },
        ticks,
        final_position: state.position,
        on_ground: state.on_ground,
        in_water: false,
        peak_fall_distance: peak,
        fall_damage: if landed {
            fall_damage(landing_distance)
        } else {
            0
        },
        landing_fall_distance: landing_distance,
    }
}
