//! Optional console observer, using ordinary inputs and the live collision palette.
use super::input::Input;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use semantic_input::{ActionPhase, MovementButtons};
use sim::{Aabb, BlockPhysicsFlags, CollisionWorld, Vec3};
use std::time::Duration;

pub struct Observer {
    pub enabled: bool,
    pub status: String,
    pub target: Option<i64>,
    next_target: Duration,
    dimension: Option<i32>,
    jumping: bool,
    roam_heading: Option<f32>,
    turn_at: Duration,
    checkpoint: Option<[f32; 3]>,
    checkpoint_at: Duration,
}

impl Observer {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            status: String::new(),
            target: None,
            next_target: Duration::ZERO,
            dimension: None,
            jumping: false,
            roam_heading: None,
            turn_at: Duration::ZERO,
            checkpoint: None,
            checkpoint_at: Duration::ZERO,
        }
    }

    pub fn update(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        input: &mut Input,
        eye: [f32; 3],
        feet: Option<[f32; 3]>,
        rotation: [f32; 2],
        elapsed: Duration,
        delta: Duration,
    ) {
        input.movement = [0.; 2];
        input.look = [0.; 2];
        input.buttons = MovementButtons::default();
        input.sprint = ActionPhase::default();
        input.sneak = ActionPhase::default();
        let was_jumping = self.jumping;
        input.jump = ActionPhase {
            released: was_jumping,
            ..Default::default()
        };
        self.jumping = false;
        if self.dimension != Some(stream.current_dimension()) {
            self.dimension = Some(stream.current_dimension());
            self.target = None;
            self.roam_heading = None;
            self.checkpoint = None;
        }
        let mut players: Vec<_> = stream
            .authority()
            .present_remote_players()
            .filter(|a| a.position.iter().all(|v| v.is_finite()))
            .collect();
        players.sort_unstable_by_key(|a| a.unique_id);
        if players.is_empty() {
            self.target = None;
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            self.explore(&world, input, feet, rotation, elapsed, delta, was_jumping);
            return;
        }
        let current = players
            .iter()
            .position(|a| Some(a.unique_id) == self.target);
        if current.is_none() || elapsed >= self.next_target {
            let index = current.map_or(0, |i| (i + 1) % players.len());
            self.target = Some(players[index].unique_id);
            self.next_target = elapsed + Duration::from_secs(40);
            tracing::info!(target = ?self.target, nearby = players.len(), "Observer selected player");
        }
        let Some(target) = players.iter().find(|a| Some(a.unique_id) == self.target) else {
            return;
        };
        let name = stream
            .authority()
            .actor_display_name(target.unique_id)
            .map(|name| crate::app::terminal(&name))
            .unwrap_or_else(|| "player".into());
        let aim = target.bounding_box().map_or(target.position, |(min, max)| {
            [
                target.position[0],
                min[1] + (max[1] - min[1]) * 0.85,
                target.position[2],
            ]
        });
        let dx = aim[0] - eye[0];
        let dz = aim[2] - eye[2];
        let distance = dx.hypot(dz);
        let yaw = (-dx).atan2(dz).to_degrees();
        let pitch = (-(aim[1] - eye[1]))
            .atan2(distance)
            .to_degrees()
            .clamp(-75., 75.);
        let turn = 100. * delta.as_secs_f32().min(0.1);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let route = feet.and_then(|feet| {
            [0., 35., -35., 70., -70.].into_iter().find_map(|offset| {
                let heading = yaw + offset;
                safe_step(&world, feet, heading).map(|jump| (heading, jump))
            })
        });
        let desired_yaw = if distance > 4.5 {
            route.map_or(yaw, |r| r.0)
        } else {
            yaw
        };
        let difference = (desired_yaw - rotation[1] + 180.).rem_euclid(360.) - 180.;
        input.look = [
            difference.clamp(-turn, turn),
            (pitch - rotation[0]).clamp(-turn, turn),
        ];
        let mut action = "watching";
        if distance > 4.5 {
            action = "waiting for a clear route";
            if let (Some(feet), Some(_)) = (feet, route) {
                if difference.abs() < 12. {
                    if let Some(jump) = safe_step(&world, feet, rotation[1] + input.look[0]) {
                        input.movement = [0., 1.];
                        input.buttons.forward = true;
                        input.jump = ActionPhase {
                            pressed: jump && !was_jumping,
                            held: jump,
                            released: !jump && was_jumping,
                        };
                        self.jumping = jump;
                        action = "following";
                    }
                } else {
                    action = "turning";
                }
            }
        }
        self.status = format!(
            "Observer: {action} {name} ({distance:.0} m, {} nearby) | O manual",
            players.len()
        );
    }

    fn explore(
        &mut self,
        world: &impl CollisionWorld,
        input: &mut Input,
        feet: Option<[f32; 3]>,
        rotation: [f32; 2],
        elapsed: Duration,
        delta: Duration,
        was_jumping: bool,
    ) {
        let Some(feet) = feet else {
            self.status = "Explorer: waiting for player position | O manual".into();
            return;
        };
        let heading = self.roam_heading.get_or_insert(rotation[1]);
        if elapsed >= self.checkpoint_at {
            if let Some(previous) = self.checkpoint {
                if (feet[0] - previous[0]).hypot(feet[2] - previous[2]) < 0.3 {
                    *heading += 95.;
                }
            }
            self.checkpoint = Some(feet);
            self.checkpoint_at = elapsed + Duration::from_secs(3);
        }
        if elapsed >= self.turn_at {
            *heading += if (elapsed.as_secs() / 14).is_multiple_of(2) {
                30.
            } else {
                -55.
            };
            self.turn_at = elapsed + Duration::from_secs(14);
        }
        let route = [0., 45., -45., 90., -90., 135., -135., 180.]
            .into_iter()
            .find_map(|offset| {
                let yaw = *heading + offset;
                safe_step(world, feet, yaw).map(|_| yaw)
            });
        if let Some(yaw) = route {
            *heading = (yaw + 180.).rem_euclid(360.) - 180.;
        }
        let difference = (*heading - rotation[1] + 180.).rem_euclid(360.) - 180.;
        let turn = 75. * delta.as_secs_f32().min(0.1);
        input.look = [
            difference.clamp(-turn, turn),
            (12. - rotation[0]).clamp(-turn, turn),
        ];
        let mut action = "looking for a clear route";
        if route.is_some() {
            action = "turning";
            if difference.abs() < 12. {
                if let Some(jump) = safe_step(world, feet, rotation[1] + input.look[0]) {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    input.jump = ActionPhase {
                        pressed: jump && !was_jumping,
                        held: jump,
                        released: !jump && was_jumping,
                    };
                    self.jumping = jump;
                    action = "walking";
                }
            }
        }
        self.status = format!("Explorer: {action}; no nearby players | O manual");
    }
}

// shortcut: local steering cannot solve mazes; add pathfinding if real routes need it.
fn safe_step(world: &impl CollisionWorld, feet: [f32; 3], yaw: f32) -> Option<bool> {
    let (sin, cos) = yaw.to_radians().sin_cos();
    let origin = Vec3::new(feet[0].into(), feet[1].into(), feet[2].into());
    let mut jump = false;
    for distance in [0.4, 0.9] {
        let next = origin + Vec3::new(f64::from(-sin) * distance, 0., f64::from(cos) * distance);
        let support = Aabb::new(
            next + Vec3::new(-0.25, -0.55, -0.25),
            next + Vec3::new(0.25, 1.05, 0.25),
        );
        let ground = world
            .collision_boxes(support)
            .ok()?
            .value
            .into_iter()
            .filter(|b| b.intersects(support) && b.max.y <= origin.y + 1.05)
            .map(|b| b.max.y)
            .max_by(f64::total_cmp)?;
        if ground < origin.y - 0.5 {
            return None;
        }
        jump |= ground > origin.y + 0.55;
        let clear = Aabb::new(
            next + Vec3::new(-0.3, (ground - origin.y).max(0.) + 0.02, -0.3),
            next + Vec3::new(0.3, (ground - origin.y).max(0.) + 1.82, 0.3),
        );
        if world
            .collision_boxes(clear)
            .ok()?
            .value
            .iter()
            .any(|b| b.intersects(clear))
        {
            return None;
        }
        for y in [ground - 0.05, ground + 0.1, ground + 1.] {
            let sample = world
                .block_physics([
                    next.x.floor() as i32,
                    y.floor() as i32,
                    next.z.floor() as i32,
                ])
                .ok()?;
            if sample.layers.iter().any(|facts| {
                facts.fluid_height_blocks > 0.
                    || facts.flags.contains(BlockPhysicsFlags::LAVA)
                    || facts.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
            }) {
                return None;
            }
        }
    }
    if jump {
        let headroom = Aabb::new(
            origin + Vec3::new(-0.3, 1.8, -0.3),
            origin + Vec3::new(0.3, 3., 0.3),
        );
        if world
            .collision_boxes(headroom)
            .ok()?
            .value
            .iter()
            .any(|b| b.intersects(headroom))
        {
            return None;
        }
    }
    Some(jump)
}

/// Draws depth-tested player silhouettes from the server's current body bounds.
pub fn draw_players(
    frame: &mut poulygon::geometry::Frame,
    stream: &WorldStream,
    eye: [f32; 3],
    matrix: [[f32; 4]; 4],
    target: Option<i64>,
) -> anyhow::Result<()> {
    for actor in stream.authority().present_remote_players() {
        let Some((min, max)) = actor.bounding_box() else {
            continue;
        };
        let min = std::array::from_fn::<_, 3, _>(|i| min[i] - eye[i]);
        let max = std::array::from_fn::<_, 3, _>(|i| max[i] - eye[i]);
        let height = max[1] - min[1];
        let color = if Some(actor.unique_id) == target {
            [240, 185, 60, 255]
        } else {
            [80, 180, 220, 255]
        };
        cuboid(
            frame,
            min,
            [max[0], max[1] - height * 0.25, max[2]],
            color,
            matrix,
        )?;
        let inset = (max[0] - min[0]) * 0.15;
        cuboid(
            frame,
            [min[0] + inset, max[1] - height * 0.25, min[2] + inset],
            [max[0] - inset, max[1], max[2] - inset],
            [220, 200, 170, 255],
            matrix,
        )?;
    }
    Ok(())
}

fn cuboid(
    frame: &mut poulygon::geometry::Frame,
    min: [f32; 3],
    max: [f32; 3],
    color: [u8; 4],
    matrix: [[f32; 4]; 4],
) -> anyhow::Result<()> {
    let [x, y, z] = min;
    let [a, b, c] = max;
    let faces = [
        [[x, y, z], [a, y, z], [a, b, z], [x, b, z]],
        [[a, y, c], [x, y, c], [x, b, c], [a, b, c]],
        [[x, y, c], [x, y, z], [x, b, z], [x, b, c]],
        [[a, y, z], [a, y, c], [a, b, c], [a, b, z]],
        [[x, b, z], [a, b, z], [a, b, c], [x, b, c]],
        [[x, y, c], [a, y, c], [a, y, z], [x, y, z]],
    ];
    for (i, points) in faces.into_iter().enumerate() {
        let mut shaded = color;
        for channel in &mut shaded[..3] {
            *channel = (u16::from(*channel) * (78 + i as u16 * 4) / 100) as u8;
        }
        let quad = poulygon::geometry::Quad::new(points, shaded).map_err(anyhow::Error::msg)?;
        frame.append(&[quad], matrix).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}
