//! Surface recovery for the walking navigator after an unexpected fall into water.
use sim::{Aabb, CollisionWorld, Vec3};
use std::time::Duration;

#[derive(Default)]
pub struct Swim {
    bank: Option<[f32; 3]>,
    next_search: Duration,
    last: Option<[f32; 3]>,
    stalled: Duration,
    avoid: Option<[f32; 3]>,
}

impl Swim {
    pub fn update(
        &mut self,
        world: &impl CollisionWorld,
        feet: [f32; 3],
        eye: [f32; 3],
        rotation: [f32; 2],
        input: &mut super::Input,
        now: Duration,
        delta: Duration,
    ) -> &'static str {
        input.jump = semantic_input::ActionPhase {
            held: true,
            ..Default::default()
        };
        input.sneak = Default::default();
        input.sprint = Default::default();
        if self
            .last
            .is_some_and(|p| (p[0] - feet[0]).hypot(p[2] - feet[2]) < 0.01)
        {
            self.stalled += delta.min(Duration::from_millis(100));
        } else {
            self.stalled = Duration::ZERO;
        }
        self.last = Some(feet);
        if self.stalled > Duration::from_secs(3) {
            self.avoid = self.bank.take();
            self.next_search = now;
            self.stalled = Duration::ZERO;
        }
        if now >= self.next_search {
            self.next_search = now + Duration::from_secs(1);
            let mut best = None;
            for radius in 1..=16 {
                for step in 0..32 {
                    let angle = step as f32 * std::f32::consts::TAU / 32.;
                    let x = (feet[0] + angle.sin() * radius as f32).floor() + 0.5;
                    let z = (feet[2] + angle.cos() * radius as f32).floor() + 0.5;
                    let Some(bank) = super::navigation::standing(world, x, z, eye[1] - 0.25) else {
                        continue;
                    };
                    if self
                        .avoid
                        .is_some_and(|a| (a[0] - bank[0]).hypot(a[2] - bank[2]) < 2.)
                    {
                        continue;
                    }
                    // Check the head-height corridor; the final bank step is taken while holding jump.
                    let from = Vec3::new(feet[0].into(), (eye[1] + 0.15).into(), feet[2].into());
                    let to = Vec3::new(
                        x.into(),
                        (bank[1] + 0.7).max(eye[1] + 0.15).into(),
                        z.into(),
                    );
                    let corridor = Aabb::new(from.component_min(to), from.component_max(to));
                    let Ok(shapes) = world.collision_boxes(corridor) else {
                        continue;
                    };
                    let delta = to - from;
                    if shapes
                        .value
                        .iter()
                        .any(|s| s.segment_entry(from, delta).is_some())
                    {
                        continue;
                    }
                    best = Some(bank);
                    break;
                }
                if best.is_some() {
                    break;
                }
            }
            self.bank = best;
        }
        if let Some(bank) = self.bank {
            super::steer(input, rotation, eye, [bank[0], eye[1], bank[2]], delta);
            let yaw = (-(bank[0] - feet[0])).atan2(bank[2] - feet[2]).to_degrees();
            if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 40. {
                input.movement = [0., 1.];
                input.buttons.forward = true;
            }
            "Swimming toward a bank | O manual"
        } else {
            input.look[1] =
                (-20. - rotation[0]).clamp(-60. * delta.as_secs_f32(), 60. * delta.as_secs_f32());
            "Swimming upward; looking for a bank | O manual"
        }
    }
}
