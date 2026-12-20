//! Per-tick interaction driving: aim, visibility and held attack for mining and block use.
use super::Gear;
use chunk_pipeline::WorldStream;
use std::time::Duration;

const STUCK_LEDGE: &str = "Dropping off a stuck ledge toward the goal";
const CHECKED_LANDING: &str = "Descending onto the checked landing";

impl Gear {
    /// Whether the player is meant to step off an edge right now.
    pub(in crate::play) fn stepping_off(&self) -> bool {
        self.status == STUCK_LEDGE || self.status == CHECKED_LANDING || self.stepping_into_cover()
    }

    /// Adopt a route-planned dig target when gear logic chose none this
    /// frame or only a trunk still being approached; returns whether a
    /// dig target is pending either way.
    pub fn adopt_dig_request(&mut self, target: Option<[i32; 3]>) -> bool {
        // Waiting in a finished dig-in is not a trip; no route may cut out of it.
        if self.status == super::escape::HIDING {
            return false;
        }
        // The route only asks for a cut while the trunk is still out of reach,
        // so the cut comes before the trunk.
        let approaching_trunk = !self.mine_exact && self.mine.is_some() && self.mine == self.tree;
        if self.mine.is_none() || approaching_trunk {
            if let Some(target) = target {
                self.mine = Some(target);
                self.mine_exact = true;
            }
        }
        target.is_some()
    }

    pub fn drive(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        input: &mut crate::play::input::Input,
        eye: [f32; 3],
        rotation: [f32; 2],
        delta: Duration,
        in_water: bool,
        waving: bool,
    ) {
        if !self.enabled || (in_water && self.mine.is_none()) {
            return;
        }
        // A one-block pocket climb owns the aim and jump. The observer may
        // have chosen a different look or movement this tick; override it so
        // the body stays centred and the jump is held until the placement.
        if let Some(climb) = self.pocket_climb.as_mut() {
            use sim::CollisionWorld;
            let aim = [
                climb.floor[0] as f32 + 0.5,
                climb.floor[1] as f32 + 0.95,
                climb.floor[2] as f32 + 0.5,
            ];
            crate::play::observer::steer(input, rotation, eye, aim, delta);
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = semantic_input::ActionPhase {
                pressed: false,
                held: true,
                released: false,
            };
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let eye_vec = sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into());
            let target = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta_v = target - eye_vec;
            let length = delta_v.length_squared().sqrt();
            climb.aim_ok = length > 0.01
                && world
                    .block_interaction_ray_current(
                        eye_vec,
                        delta_v * (1. / length),
                        length + 0.01,
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == climb.floor && hit.face == 1);
            return;
        }
        let was_digging = self.digging;
        self.digging = false;
        // A player wave owns the arm and the look direction for its brief
        // greeting; do not clear either here.
        if !waving {
            input.attack = Default::default();
        }
        if !waving
            && self.goal.is_none()
            // Wandering on from a finished dig-in hopped out of its own shaft.
            && (self.status == super::escape::HIDING
                || !matches!(
                    self.objective,
                    super::strategy::Objective::Escape | super::strategy::Objective::Defend
                ))
            && !self.status.starts_with("Exploring")
            && !self.status.starts_with("Looking for clear ground")
        {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.look = [0.; 2];
            input.jump = Default::default();
        }
        // Back off from the gap without turning away from it. The walker counts
        // a goal 0.7 blocks away as reached, so it would not move at all.
        if self.status == super::escape::SEALING {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = Default::default();
            if let Some(goal) = self.goal {
                let (dx, dz) = (goal[0] - eye[0], goal[2] - eye[2]);
                let yaw = (-dx).atan2(dz).to_degrees();
                let (sin, cos) = (yaw - rotation[1]).to_radians().sin_cos();
                let speed = (dx.hypot(dz) * 2.).clamp(0.2, 1.);
                input.look = [0.; 2];
                input.movement = [sin * speed, cos * speed];
                input.buttons.forward = input.movement[1] > 0.1;
                input.buttons.backward = input.movement[1] < -0.1;
                input.buttons.right = input.movement[0] > 0.1;
                input.buttons.left = input.movement[0] < -0.1;
                return;
            }
        }
        if self.status == super::shelter::ENTERING {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = Default::default();
            if let Some(goal) = self.goal {
                let target = [goal[0], eye[1], goal[2]];
                if crate::play::observer::steer(input, rotation, eye, target, delta) {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                }
            }
            return;
        }
        // Direct step-off when perched on a stuck 1x1 pillar/ledge or descending
        // onto a checked landing whose drop exceeds normal A* walking height limits.
        // The walker counts a goal 0.7 blocks away as reached, so it stops on
        // the rim of a dig-in's finished hole; step in from there as well.
        let direct_drop = self.status == STUCK_LEDGE
            || (self.stepping_into_cover()
                && self.goal.is_some_and(|g| {
                    g[1] < eye[1] - 2.2 && (g[0] - eye[0]).hypot(g[2] - eye[2]) <= 2.2
                }))
            || (self.status == CHECKED_LANDING
                && self.goal.is_some_and(|g| {
                    g[1] < eye[1] - 3.0 && (g[0] - eye[0]).hypot(g[2] - eye[2]) <= 2.2
                }));
        if self.mine.is_none() && self.use_block.is_none() && direct_drop {
            if self.stepping_into_cover() {
                // A leftover jump would carry the bot across its own hole.
                input.movement = [0.; 2];
                input.buttons = Default::default();
                input.jump = Default::default();
            }
            if let Some(goal) = self.goal {
                let target = [goal[0], eye[1], goal[2]];
                crate::play::observer::steer(input, rotation, eye, target, delta);
                let yaw = (-(goal[0] - eye[0])).atan2(goal[2] - eye[2]).to_degrees();
                if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 35. {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                }
            }
            return;
        }
        let Some(target) = self.mine.or(self.use_block.map(|(p, _)| p)) else {
            return;
        };
        // Final guard at the point of digging, covering every
        // branch that can set a mine target: a cut that would
        // hollow out the ground under another player's build
        // never swings, whatever planned it. The bot's own
        // shelter cells are exempt, as in the planning checks.
        if self.mine == Some(target) {
            let own_cells = self.own_structure_cells(stream.current_dimension());
            if super::terrain::threatens_structure(stream, collisions, target, &own_cells) {
                if self.structure_veto_cell != Some(target) {
                    self.structure_veto_cell = Some(target);
                    self.events.push(serde_json::json!({
                        "kind": "structure_guard_veto",
                        "position": target,
                    }));
                }
                self.mine = None;
                self.mine_exact = false;
                return;
            }
        }
        let placing = self.use_block.is_some_and(|(_, p)| p);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let aim = if placing {
            let aim = match self.use_face {
                Some(face) => Some(super::terrain::face_center(target, face)),
                None => super::terrain::top_face(&world, target),
            };
            let Some(aim) = aim else {
                return;
            };
            aim
        } else {
            super::terrain::block_center(&world, target)
        };
        let distance = std::array::from_fn::<_, 3, _>(|i| aim[i] - eye[i])
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt();
        if distance > super::INTERACTION_DISTANCE
            && !(self.mine.is_some() && distance <= super::INTERACTION_DISTANCE + 2.5)
        {
            return;
        }
        let toward = std::array::from_fn::<_, 3, _>(|i| (aim[i] - eye[i]) / distance.max(0.01));
        let visible = world
            .block_interaction_ray_current(
                sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                sim::Vec3::new(toward[0].into(), toward[1].into(), toward[2].into()),
                f64::from(super::INTERACTION_DISTANCE),
            )
            .ok()
            .flatten()
            .is_some_and(|hit| {
                hit.block_pos == target
                    || (self.use_block.is_some_and(|(_, p)| !p)
                        && hit.block_pos == [target[0], target[1] + 1, target[2]]
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(super::door))
                    || (self.mine.is_some()
                        && !self.mine_exact
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(|id| id.ends_with("_leaves")))
            });
        if !visible {
            // A route dig step whose block cannot be aimed at from
            // the current cell froze the bot for minutes: the
            // observer waits for the dig, the dig waits for a clear
            // aim, and neither moves. Walk up to the block so the
            // ray can reach it, as a player would.
            if self.mine.is_some() && !in_water && distance <= super::INTERACTION_DISTANCE + 2.5 {
                let target = [aim[0], eye[1], aim[2]];
                crate::play::observer::steer(input, rotation, eye, target, delta);
                let yaw = (-(aim[0] - eye[0])).atan2(aim[2] - eye[2]).to_degrees();
                if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 35. {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                }
            }
            return;
        }
        if !in_water {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = Default::default();
        }
        crate::play::observer::steer(input, rotation, eye, aim, delta);
        let (sy, cy) = rotation[1].to_radians().sin_cos();
        let (sp, cp) = rotation[0].to_radians().sin_cos();
        let ray = world
            .block_interaction_ray_current(
                sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                sim::Vec3::new((-sy * cp).into(), (-sp).into(), (cy * cp).into()),
                4.5,
            )
            .ok()
            .flatten();
        let held = self.mine.is_some()
            && ray.is_some_and(|hit| {
                hit.block_pos == target
                    || (!self.mine_exact
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(|id| id.ends_with("_leaves")))
            });
        input.attack = semantic_input::ActionPhase {
            pressed: held && !was_digging,
            held,
            released: !held && was_digging,
        };
        self.digging = held;
    }
}
