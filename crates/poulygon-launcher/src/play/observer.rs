//! Optional console observer, using ordinary inputs and the live collision palette.
mod navigation;
use super::input::Input;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use semantic_input::{ActionPhase, MovementButtons};
use std::time::Duration;

pub struct Observer {
    pub enabled: bool,
    pub status: String,
    pub target: Option<i64>,
    next_target: Duration,
    dimension: Option<i32>,
    jumping: bool,
    jump_until: Duration,
    jump_again: Duration,
    navigation: navigation::Navigator,
    waypoint: Option<[f32; 3]>,
    best_distance: f32,
    stalled: Duration,
    last_update: Duration,
    last_feet: Option<[f32; 3]>,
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
            jump_until: Duration::ZERO,
            jump_again: Duration::ZERO,
            navigation: Default::default(),
            waypoint: None,
            best_distance: f32::INFINITY,
            stalled: Duration::ZERO,
            last_update: Duration::ZERO,
            last_feet: None,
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
        self.jumping = false;
        input.jump = ActionPhase {
            released: was_jumping,
            ..Default::default()
        };
        if self.dimension != Some(stream.current_dimension()) {
            self.dimension = Some(stream.current_dimension());
            self.target = None;
            self.navigation = Default::default();
        }
        if elapsed.saturating_sub(self.last_update) > Duration::from_secs(1) {
            self.navigation.clear_route();
            self.waypoint = None;
            self.stalled = Duration::ZERO;
        }
        self.last_update = elapsed;
        let Some(feet) = feet.filter(|p| p.iter().all(|v| v.is_finite())) else {
            self.status = "Explorer: waiting for player position | O manual".into();
            return;
        };
        let vertical_motion = self
            .last_feet
            .is_some_and(|previous| (feet[1] - previous[1]).abs() > 0.02);
        self.last_feet = Some(feet);
        self.navigation.visit(feet, elapsed);
        let mut players: Vec<_> = stream
            .authority()
            .present_remote_players()
            .filter(|a| a.position.iter().all(|v| v.is_finite()))
            .collect();
        players.sort_unstable_by_key(|a| a.unique_id);
        let previous_target = self.target;
        if players.is_empty() {
            self.target = None;
        } else if elapsed >= self.next_target
            || !players.iter().any(|a| Some(a.unique_id) == self.target)
        {
            let index = players
                .iter()
                .position(|a| Some(a.unique_id) == self.target)
                .map_or(0, |i| (i + 1) % players.len());
            self.target = Some(players[index].unique_id);
            self.next_target = elapsed + Duration::from_secs(40);
        }
        let target = players.iter().find(|a| Some(a.unique_id) == self.target);
        let goal = target.map(|a| a.position);
        let name = target
            .and_then(|a| stream.authority().actor_display_name(a.unique_id))
            .map(|n| crate::app::terminal(&n))
            .unwrap_or_else(|| "player".into());
        if previous_target != self.target {
            self.navigation.clear_route();
            tracing::info!(target = ?self.target, nearby = players.len(), "Observer selected player");
        }
        if let (Some(goal), Some(end)) = (goal, self.navigation.route.back()) {
            if (goal[0] - end[0]).hypot(goal[2] - end[2]) > 12.
                && (goal[0] - feet[0]).hypot(goal[2] - feet[2]) < 16.
            {
                self.navigation.clear_route();
            }
        }
        if let Some(goal) = goal {
            let distance = (goal[0] - eye[0]).hypot(goal[2] - eye[2]);
            if distance < 4.5 && (goal[1] - eye[1]).abs() < 3. {
                self.navigation.clear_route();
                steer(input, rotation, eye, goal, delta);
                self.status = format!("Observer: watching {name} ({distance:.0} m) | O manual");
                return;
            }
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        while self.navigation.route.front().is_some_and(|p| {
            (p[0] - feet[0]).hypot(p[2] - feet[2]) < 0.3 && (p[1] - feet[1]).abs() < 0.3
        }) {
            self.navigation.route.pop_front();
        }
        self.navigation
            .plan(&world, feet, goal, rotation[1], elapsed);
        let Some(next) = self.navigation.route.front().copied() else {
            let action = if self.navigation.planning() {
                "planning route"
            } else {
                "waiting for walkable terrain"
            };
            self.status = format!("Explorer: {action} | O manual");
            return;
        };
        let distance = (next[0] - feet[0]).hypot(next[2] - feet[2]);
        if self.waypoint != Some(next) {
            self.waypoint = Some(next);
            self.best_distance = distance;
            self.stalled = Duration::ZERO;
        }
        if distance < self.best_distance - 0.1 {
            self.best_distance = distance;
            self.stalled = Duration::ZERO;
        }
        if distance > 2.5 {
            self.navigation.blocked(elapsed);
            self.status = "Explorer: recovering route after position change | O manual".into();
            return;
        }
        // Looking below a nearby waypoint makes pitch oscillate at every step.
        let facing = steer(
            input,
            rotation,
            eye,
            [next[0], eye[1], next[2]],
            delta,
        );
        let mut action = "turning";
        if facing {
            let airborne_jump = elapsed < self.jump_until;
            let passage = navigation::passage(&world, feet, next);
            let descending_step =
                vertical_motion && feet[1] >= next[1] - 0.1 && feet[1] <= next[1] + 1.5;
            if passage.is_none() && !airborne_jump && !descending_step {
                self.navigation.blocked(elapsed);
                self.status = "Explorer: replanning blocked passage | O manual".into();
                return;
            }
            if passage == Some(true) && elapsed >= self.jump_again {
                self.jump_until = elapsed + Duration::from_millis(650);
                self.jump_again = elapsed + Duration::from_millis(950);
            }
            self.jumping = elapsed < self.jump_until;
            input.jump = ActionPhase {
                pressed: self.jumping && !was_jumping,
                held: self.jumping,
                released: !self.jumping && was_jumping,
            };
            input.movement = [0., (distance * 2.).clamp(0.3, 1.)];
            input.buttons.forward = true;
            self.stalled += delta.min(Duration::from_millis(500));
            action = if self.jumping { "jumping" } else { "walking" };
            if self.stalled >= Duration::from_secs(3) {
                self.navigation.blocked(elapsed);
                input.movement = [0.; 2];
                input.buttons.forward = false;
                action = "recovering";
            }
        }
        self.status = if self.target.is_some() {
            format!("Observer: {action} toward {name} | O manual")
        } else {
            format!(
                "Explorer: {action}, {} steps, {} m explored | O manual",
                self.navigation.route.len(),
                self.navigation.distance as u64
            )
        };
    }
}

fn steer(
    input: &mut Input,
    rotation: [f32; 2],
    eye: [f32; 3],
    aim: [f32; 3],
    delta: Duration,
) -> bool {
    let dx = aim[0] - eye[0];
    let dz = aim[2] - eye[2];
    let yaw = (-dx).atan2(dz).to_degrees();
    let pitch = (-(aim[1] - eye[1]))
        .atan2(dx.hypot(dz))
        .to_degrees()
        .clamp(-60., 60.);
    let difference = (yaw - rotation[1] + 180.).rem_euclid(360.) - 180.;
    let turn = 100. * delta.as_secs_f32().min(0.15);
    input.look = [
        difference.clamp(-turn, turn),
        (pitch - rotation[0]).clamp(-turn, turn),
    ];
    difference.abs() < 10.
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
