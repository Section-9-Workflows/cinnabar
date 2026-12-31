//! Per-tick interaction driving: aim, visibility and held attack for mining and block use.
use super::{Gear, PIT_SWIM};
use chunk_pipeline::WorldStream;
use std::time::Duration;

const STUCK_LEDGE: &str = "Dropping off a stuck ledge toward the goal";
/// How far from the remembered house door a block still counts as the house.
const HOME_REACH: i32 = 24;
/// How long one answer about a placed cut holds before it is checked again.
const PLACED_CUT_RECHECK: Duration = Duration::from_secs(2);
const CHECKED_LANDING: &str = "Descending onto the checked landing";
/// How close a walk has to end to a stand before the last step takes over.
pub(super) const STEP_RADIUS: f32 = 0.85;

/// Whether the last step can take the player from `feet` onto `stand`: level
/// with it, or one block down. The walk itself stops this close and moves the
/// player no further, so both must use the same distance.
pub(super) fn one_step_away(feet: [f32; 3], stand: [f32; 3]) -> bool {
    (stand[0] - feet[0]).hypot(stand[2] - feet[2]) <= STEP_RADIUS
        && (-1.1..=0.6).contains(&(stand[1] - feet[1]))
}

impl Gear {
    /// Whether the player is meant to step off an edge right now.
    pub(in crate::play) fn stepping_off(&self) -> bool {
        self.status == STUCK_LEDGE
            || self.status == CHECKED_LANDING
            || self.ledge_exit.is_some()
            || self.stepping_into_cover()
            || self.bed_stepping()
            || (matches!(self.dig_pocket_step, 1..=3)
                && self.mine.is_none()
                && self.goal.is_some())
            || (self.pathfind_close && self.steering().dropping)
            || self.status == "Collect2: dropping"
    }

    /// Adopt a route-planned dig target when gear logic chose none this
    /// frame or only a trunk still being approached; returns whether a
    /// dig target is pending either way.
    pub fn adopt_dig_request(&mut self, target: Option<[i32; 3]>) -> bool {
        // Waiting in a finished dig-in is not a trip; no route may cut out of it.
        if self.status == super::escape::HIDING || self.night_work_drives() {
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
        dig_request: Option<[i32; 3]>,
        route_active: bool,
        player: &player_state::PlayerState,
    ) {
        if !self.enabled || (in_water && self.mine.is_none() && !self.pathfind_close) {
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
            && !self.status.starts_with("Pathfind:")
        {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.look = [0.; 2];
            input.jump = Default::default();
        }
        // Night work moves only between indoor cells it checked.
        if !waving && self.night_work_drives() {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = Default::default();
            input.sprint = Default::default();
            if self.mine.is_none() && self.use_block.is_none() {
                input.look = [0.; 2];
                if let Some(goal) = self.goal {
                    let (dx, dz) = (goal[0] - eye[0], goal[2] - eye[2]);
                    let yaw = (-dx).atan2(dz).to_degrees();
                    let (sin, cos) = (yaw - rotation[1]).to_radians().sin_cos();
                    let speed = (dx.hypot(dz) * 2.).clamp(0.25, 0.7);
                    input.movement = [sin * speed, cos * speed];
                    input.buttons.forward = input.movement[1] > 0.1;
                    input.buttons.backward = input.movement[1] < -0.1;
                    input.buttons.right = input.movement[0] > 0.1;
                    input.buttons.left = input.movement[0] < -0.1;
                    // Climb back out of a cell cut one step down.
                    if goal[1] > eye[1] - 1.62 + 0.55 {
                        input.jump = semantic_input::ActionPhase {
                            pressed: true,
                            held: true,
                            released: false,
                        };
                        input.sneak = Default::default();
                    }
                }
                return;
            }
        }
        // Back off from the gap without turning away from it. The walker counts
        // a goal 0.7 blocks away as reached, so it would not move at all.
        if self.status == super::escape::SEALING
            || self.status == super::home::NIGHT_WALL
            || (self.status == super::repair::ROOF_CENTERING
                && self.mine.is_none()
                && self.use_block.is_none())
        {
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
        if self.basin_escape_active && self.mine.is_none() {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = Default::default();
            if let Some(goal) = self.goal {
                let target = [goal[0], eye[1], goal[2]];
                if crate::play::observer::steer(input, rotation, eye, target, delta) {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    if goal[1] > eye[1] - 1.62 + 0.4 {
                        input.jump = semantic_input::ActionPhase {
                            pressed: true,
                            held: true,
                            released: false,
                        };
                    }
                }
            }
            return;
        }
        // Direct step-off when perched on a stuck 1x1 pillar/ledge or descending
        // onto a checked landing whose drop exceeds normal A* walking height limits.
        // A committed swim out of a pit must reach the water even when a
        // route-less retreat owns movement; a retreat with a route keeps
        // priority.
        let pit_swim_drive = self.status == PIT_SWIM
            && self.retreat_has_route.is_none_or(|has| !has);
        if pit_swim_drive && let Some(goal) = self.goal {
            crate::play::observer::steer(input, rotation, eye, [goal[0], eye[1], goal[2]], delta);
            let yaw = (-(goal[0] - eye[0])).atan2(goal[2] - eye[2]).to_degrees();
            let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
            input.movement = [sin, cos];
            input.buttons = semantic_input::MovementButtons {
                right: sin > 0.1, left: sin < -0.1, forward: cos > 0.1, backward: cos < -0.1,
            };
            input.jump = Default::default();
            return;
        }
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
        // The walker calls a goal within 0.7 reached, but a way-out step only
        // advances on a cell change; the bot stopped 0.02 from the edge. Drive
        // straight to the planned step when it is that close and level.
        if self.trail.out.is_some()
            && self.mine.is_none()
            && self.use_block.is_none()
            && self.goal.is_some_and(|goal| {
                let feet_y = eye[1] - 1.62;
                (goal[0] - eye[0]).hypot(goal[2] - eye[2]) <= 0.7
                    && goal[1] >= feet_y - 0.1
                    && goal[1] <= feet_y + 1.0
            })
        {
            if let Some(goal) = self.goal {
                let target = [goal[0], eye[1], goal[2]];
                crate::play::observer::steer(input, rotation, eye, target, delta);
                let yaw = (-(goal[0] - eye[0])).atan2(goal[2] - eye[2]).to_degrees();
                if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 35. {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    input.buttons.right = false;
                    input.buttons.left = false;
                    input.buttons.backward = false;
                }
                input.jump = Default::default();
            }
            return;
        }
        // The observer marks a work goal within 0.7 m as reached and stops.
        // Pathfind still needs the player to close that last gap, or the
        // current step never finishes and gather wood stands still.
        // Observer drop_limit is 5, and a live observer route or an
        // in-progress observer search used to keep this walk from running.
        // Pathfind already planned the step, including drops the observer
        // will not take, so walk that goal whenever pathfind owns the tick.
        if self.pathfind_close
            && self.mine.is_none()
            && self.use_block.is_none()
            && self.goal.is_some()
        {
            if let Some(goal) = self.goal {
                let feet_y = eye[1] - 1.62;
                let target = [goal[0], eye[1], goal[2]];
                crate::play::observer::steer(input, rotation, eye, target, delta);
                let yaw = (-(goal[0] - eye[0])).atan2(goal[2] - eye[2]).to_degrees();
                if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 35. {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    input.buttons.right = false;
                    input.buttons.left = false;
                    input.buttons.backward = false;
                    input.sprint.held = self.steering().sprint;
                } else {
                    input.sprint = Default::default();
                    // Defence keeps the camera on an attacker, so the step may
                    // never come ahead. Walk sideways or backward to it.
                    let (sin, cos) = (yaw - rotation[1] - input.look[0])
                        .to_radians()
                        .sin_cos();
                    input.movement = [sin, cos];
                    input.buttons = semantic_input::MovementButtons {
                        right: sin > 0.1,
                        left: sin < -0.1,
                        forward: cos > 0.1,
                        backward: cos < -0.1,
                    };
                }
                if goal[1] > feet_y + 0.55 {
                    input.jump = semantic_input::ActionPhase {
                        pressed: true,
                        held: true,
                        released: false,
                    };
                    input.sneak = Default::default();
                } else if in_water && goal[1] < feet_y - 0.6 {
                    // A planned drop through the house pool needs a dive.
                    // Walking at the landing xz only swims on the surface.
                    input.jump = Default::default();
                    input.sneak = semantic_input::ActionPhase {
                        pressed: true,
                        held: true,
                        released: false,
                    };
                } else {
                    // Sneaking stops the player at an edge it would run over.
                    let edge = self.steering().edge;
                    input.jump = Default::default();
                    input.sneak = semantic_input::ActionPhase {
                        pressed: edge,
                        held: edge,
                        released: false,
                    };
                }
            }
            return;
        }
        // Close the final 0.85 m onto a crafting-table stand or placement
        // cell: the observer marks goals within 0.7 m as reached without
        // moving, which can leave the player overlapping the placement cell
        // or behind a wall corner.
        if (self.craft_stepping() || self.bed_stepping())
            && self.mine.is_none()
            && self.use_block.is_none()
            && let Some(goal) = self.goal
        {
            let feet_y = eye[1] - 1.62;
            if one_step_away([eye[0], feet_y, eye[2]], goal) {
                let target = [goal[0], eye[1], goal[2]];
                crate::play::observer::steer(input, rotation, eye, target, delta);
                let yaw = (-(goal[0] - eye[0])).atan2(goal[2] - eye[2]).to_degrees();
                if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 35. {
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    input.buttons.right = false;
                    input.buttons.left = false;
                    input.buttons.backward = false;
                }
                input.jump = Default::default();
                return;
            }
        }
        let Some(mut target) = self.mine.or(self.use_block.map(|(p, _)| p)) else {
            return;
        };
        // Final guard at the point of digging, covering every
        // branch that can set a mine target: a cut that would
        // hollow out the ground under another player's build
        // never swings, whatever planned it. The bot's own
        // shelter cells are exempt, as in the planning checks.
        if self.mine == Some(target) {
            let dimension = stream.current_dimension();
            let mut own_cells = self.own_structure_cells(dimension);
            if let Some(site) = self
                .shelter
                .as_ref()
                .filter(|site| site.dimension == dimension)
            {
                own_cells.extend(site.placed_shell_cells(stream, collisions));
            }
            let plug_allowed = super::escape::own_plug_reopen(
                stream,
                collisions,
                target,
                &self.own_plugs,
                dimension,
            ) || self.own_home_wall(stream, collisions, target)
                || self.own_home_mouth_plug(stream, collisions, target)
                || self.moving_own_table(stream, collisions, target)
                || self.night_work_cut(stream, collisions, target)
                || self.inside_fill_cut(stream, collisions, target)
                || self
                    .own_home_approach_blocker_at(stream, collisions, target)
                    .is_some();
            let feet = [eye[0], eye[1] - 1.62, eye[2]];
            let allow_trapped = self.dig_out_active || self.trapped_climb(stream, collisions, feet);
            let trapped = allow_trapped.then(|| {
                super::escape::trapped_cut_verdict(stream, collisions, target, &own_cells, true)
            });
            let target_id = super::terrain::identifier(stream, collisions, target);
            let pathfind_natural = self.pathfind_natural_cut
                && target_id.is_some_and(|id| {
                    crate::play::observer::pathfind::natural_breakable(id)
                        && !super::terrain::is_constructed(id)
                });
            let pathfind_placed = self.pathfind_placed_cut
                && target_id.is_some_and(super::terrain::is_constructed)
                && !matches!(
                    target_id,
                    Some(
                        "minecraft:chest"
                            | "minecraft:trapped_chest"
                            | "minecraft:ender_chest"
                            | "minecraft:barrel"
                    )
                );
            // Every way to cut a placed block meets here, whoever planned it.
            // It needs a player who is boxed in.
            if let Some(id) = target_id
                && super::terrain::is_constructed(id)
                && !plug_allowed
                && pathfind_placed
            {
                let near_home = self.home_adopted_now()
                    && self.shelter.as_ref().is_some_and(|site| {
                        site.dimension == dimension
                            && (site.mouth[0] - target[0]).abs() <= HOME_REACH
                            && (site.mouth[2] - target[2]).abs() <= HOME_REACH
                    });
                let stand = feet.map(|v| v.floor() as i32);
                let known = self
                    .placed_cut_check
                    .filter(|(cell, from, _, at)| {
                        *cell == target && *from == stand && at.elapsed() < PLACED_CUT_RECHECK
                    });
                let cut = known.map_or_else(
                    || {
                        let world = crate::play::observer::pathfind::LiveWorld::open(
                            stream, collisions,
                        );
                        crate::play::observer::pathfind::boxed_in(&world, feet, player)
                    },
                    |(_, _, cut, _)| cut,
                );
                if known.is_none() {
                    self.placed_cut_check = Some((target, stand, cut, std::time::Instant::now()));
                    tracing::info!(
                        position = ?target, block = id, ?feet, allowed = cut, near_home,
                        "Placed block cut checked"
                    );
                }
                if !cut {
                    self.mine = None;
                    self.mine_exact = false;
                    return;
                }
            }
            let basin_escape_allowed = self.basin_escape_active
                && self.mine == Some(target)
                && target_id.is_some_and(|id| {
                    !super::terrain::is_constructed(id)
                        || (self.basin_escape_target == Some(target)
                            && self.basin_escape_placed_breaks
                                < super::survival::BASIN_ESCAPE_PLACED_CAP
                            && self.basin_escape_breaks.len()
                                < super::survival::BASIN_ESCAPE_ROUND_LIMIT
                            && !super::survival::is_protected_container(id))
                });
            let breakout_exempt_reason = if !self.home_adopted_now()
                && self.doorway_breakout.as_ref().is_some_and(|bo| {
                    bo.pre_break == Some(target) || bo.wall_lo == target || bo.wall_hi == target
                })
            {
                let own_shell = self.shelter.as_ref().is_some_and(|site| {
                    site.dimension == dimension && site.shell_cells().contains(&target)
                });
                if own_cells.contains(&target) || own_shell {
                    Some("own_recorded_cell")
                } else if target_id.is_some_and(|id| {
                    super::terrain::natural_solid(id) && !super::terrain::is_constructed(id)
                }) {
                    Some("natural_ground")
                } else {
                    None
                }
            } else {
                if self.doorway_breakout.is_none() {
                    self.breakout_exempt_cell = None;
                }
                None
            };
            let allowed = plug_allowed
                || trapped.as_ref().is_some_and(|v| v.allowed)
                || pathfind_natural
                || pathfind_placed
                || basin_escape_allowed
                || breakout_exempt_reason.is_some();
            if let Some(reason) = breakout_exempt_reason
                && self.breakout_exempt_cell != Some(target)
            {
                self.breakout_exempt_cell = Some(target);
                let block = target_id.unwrap_or("unknown");
                self.events.push(serde_json::json!({
                    "kind": "home_door_breakout_guard_exempt",
                    "cell": target,
                    "block": block,
                    "reason": reason,
                }));
                tracing::info!(
                    cell = ?target,
                    %block,
                    reason,
                    "Structure guard exempted active doorway breakout cell"
                );
                eprintln!(
                    "Home doorway breakout guard exempt cell={target:?} block={block} reason={reason}"
                );
            }
            if let Some(cut) = trapped
                .as_ref()
                .filter(|v| v.allowed && v.nearest.is_some())
            {
                if self.trapped_cut_event_cell != Some(target) {
                    self.trapped_cut_event_cell = Some(target);
                    let (id, cell, distance) = cut.nearest.as_ref().expect("nearest placed block");
                    self.events.push(serde_json::json!({
                        "kind": "trapped_dig_cut", "position": target,
                        "block_id": cut.ground,
                        "nearest_placed": {
                            "identifier": id, "cell": cell, "distance": distance,
                        },
                    }));
                }
            }
            let blocker = (!allowed).then(|| {
                super::terrain::first_constructed(stream, collisions, target, &own_cells)
            }).flatten();
            if let Some((id, cell)) = blocker {
                if self.structure_veto_cell != Some(target) {
                    self.structure_veto_cell = Some(target);
                    let verdict = if allow_trapped {
                        Some(super::escape::trapped_cut_verdict(stream, collisions, target, &own_cells, true))
                    } else {
                        None
                    };
                    let reason = verdict.as_ref().and_then(|v| v.reason.clone());
                    super::record_structure_refusal(&self.dig_out_refusals, &id, cell, reason.clone());
                    let reason_text = reason
                        .clone()
                        .unwrap_or_else(|| "constructed_block_protected".to_owned());
                    let mut event = serde_json::json!({
                        "kind": "structure_guard_veto",
                        "position": target, "identifier": id, "block_cell": cell,
                    });
                    if let Some(reason) = reason {
                        event["reason"] = serde_json::json!(reason);
                    }
                    self.events.push(event);
                    self.menu_interventions.push(super::contract_v3::intervention_frame(
                        self.active_decision.as_ref(),
                        "structure_guard",
                        &reason_text,
                        serde_json::json!({
                            "position": target,
                            "identifier": id,
                            "block_cell": cell,
                        }),
                    ));
                }
                self.mine = None;
                self.mine_exact = false;
                return;
            }
        }
        let placing = self.use_block.is_some_and(|(_, p)| p);
        if placing {
            let face = self.use_face.unwrap_or(1);
            let placed = match face {
                0 => [target[0], target[1] - 1, target[2]],
                1 => [target[0], target[1] + 1, target[2]],
                2 => [target[0], target[1], target[2] - 1],
                3 => [target[0], target[1], target[2] + 1],
                4 => [target[0] - 1, target[1], target[2]],
                5 => [target[0] + 1, target[1], target[2]],
                _ => [target[0], target[1] + 1, target[2]],
            };
            if self.is_home_approach_cell(placed, stream.current_dimension()) {
                tracing::info!(
                    cell = ?placed,
                    support = ?target,
                    face,
                    "Blocked block placement onto protected home approach cell"
                );
                self.use_block = None;
                self.use_face = None;
                return;
            }
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        // A torch in the eye cell sits on the wall face. The ray then hits
        // the torch and never the planned stone, so the break never starts.
        // Break the torch first when a pathfind cut already owns the tick.
        // Only a checked placed cut may take the torch.
        if self.mine == Some(target) && self.pathfind_placed_cut {
            let aim = super::terrain::block_center(&world, target);
            let distance = std::array::from_fn::<_, 3, _>(|i| aim[i] - eye[i])
                .iter()
                .map(|v| v * v)
                .sum::<f32>()
                .sqrt();
            let toward = std::array::from_fn::<_, 3, _>(|i| (aim[i] - eye[i]) / distance.max(0.01));
            if let Some(hit) = world
                .block_interaction_ray_current(
                    sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                    sim::Vec3::new(toward[0].into(), toward[1].into(), toward[2].into()),
                    f64::from(super::INTERACTION_DISTANCE),
                )
                .ok()
                .flatten()
            {
                if hit.block_pos != target
                    && super::terrain::identifier(stream, collisions, hit.block_pos).is_some_and(
                        |id| id.contains("torch") && !id.contains("torchflower"),
                    )
                {
                    tracing::info!(
                        occluder = ?hit.block_pos,
                        block = super::terrain::identifier(stream, collisions, hit.block_pos)
                            .unwrap_or("unknown"),
                        planned = ?target,
                        "Pathfind mining a torch that blocks the placed break"
                    );
                    self.mine = Some(hit.block_pos);
                    self.mine_exact = true;
                    target = hit.block_pos;
                }
            }
        }
        // Low leaves can hide a whole trunk, and the player then stood beside it
        // without a swing. Cut the wild leaf in the way first.
        if self.mine == Some(target) && self.pathfind_natural_cut {
            let hit_at = |point: [f32; 3]| {
                let to = std::array::from_fn::<_, 3, _>(|i| f64::from(point[i] - eye[i]));
                let length = to.iter().map(|v| v * v).sum::<f64>().sqrt().max(0.01);
                world
                    .block_interaction_ray_current(
                        sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                        sim::Vec3::new(to[0] / length, to[1] / length, to[2] / length),
                        f64::from(super::INTERACTION_DISTANCE),
                    )
                    .ok()
                    .flatten()
                    .map(|hit| hit.block_pos)
            };
            let first = hit_at(super::terrain::block_center(&world, target));
            let hidden = first != Some(target)
                && !(0..6)
                    .any(|face| hit_at(super::terrain::face_center(target, face)) == Some(target));
            if let Some(leaf) = first.filter(|_| hidden).filter(|cell| {
                super::terrain::identifier(stream, collisions, *cell)
                    .is_some_and(|id| id.ends_with("_leaves"))
                    && super::terrain::first_constructed(stream, collisions, *cell, &[]).is_none()
            }) {
                self.mine = Some(leaf);
                self.mine_exact = true;
                target = leaf;
            }
        }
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
            // Right beside a trunk, the line to the centre of the bottom log
            // passes through the log above it. A side of the block facing the
            // player can still be in view, so aim there instead.
            let center = super::terrain::block_center(&world, target);
            let in_view = |point: [f32; 3]| {
                let to = std::array::from_fn::<_, 3, _>(|i| f64::from(point[i] - eye[i]));
                let length = to.iter().map(|v| v * v).sum::<f64>().sqrt().max(0.01);
                world
                    .block_interaction_ray_current(
                        sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                        sim::Vec3::new(to[0] / length, to[1] / length, to[2] / length),
                        f64::from(super::INTERACTION_DISTANCE),
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == target)
            };
            // Grass or another bush can hide the middle of a berry bush too.
            let bush = super::terrain::identifier(stream, collisions, target)
                == Some("minecraft:sweet_berry_bush");
            if (self.mine.is_none() && !bush) || in_view(center) {
                center
            } else {
                (0..6)
                    .map(|face| super::terrain::face_center(target, face))
                    .find(|point| in_view(*point))
                    .unwrap_or(center)
            }
        };
        // Only an engine Bridge step may sneak to an edge. Bed placement and
        // refuge sealing also set `use_face` and must keep their stand.
        let bridge_placing = placing && self.steering().bridging(target, self.use_face);
        let distance = std::array::from_fn::<_, 3, _>(|i| aim[i] - eye[i])
            .iter()
            .map(|v| v * v)
            .sum::<f32>()
            .sqrt();
        if distance > super::INTERACTION_DISTANCE
            && !(self.mine.is_some() && distance <= super::INTERACTION_DISTANCE + 2.5)
            && !(bridge_placing && distance <= super::INTERACTION_DISTANCE + 2.0)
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
                (hit.block_pos == target && (!placing || hit.face == self.use_face.unwrap_or(1)))
                    || (self.use_block.is_some_and(|(_, p)| !p)
                        && hit.block_pos == [target[0], target[1] + 1, target[2]]
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(super::door))
                    || (self.use_block.is_some_and(|(_, p)| !p)
                        && hit.block_pos[1] == target[1]
                        && (hit.block_pos[0] - target[0]).abs()
                            + (hit.block_pos[2] - target[2]).abs()
                            == 1
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(super::crafting::is_bed)
                        && super::terrain::identifier(stream, collisions, target)
                            .is_some_and(super::crafting::is_bed))
                    || (self.mine.is_some()
                        && !self.mine_exact
                        && super::terrain::identifier(stream, collisions, hit.block_pos)
                            .is_some_and(|id| id.ends_with("_leaves")))
            });
        if !visible {
            // Side-face bridging (and shallow top-face fills) need the player
            // to sneak to the block edge so the target face clears the top of
            // the supporting block without falling off.
            if bridge_placing {
                let (fdx, fdz) = match self.use_face {
                    Some(2) => (0.0_f32, -1.0_f32),
                    Some(3) => (0.0, 1.0),
                    Some(4) => (-1.0, 0.0),
                    Some(5) => (1.0, 0.0),
                    _ => (0.0, 0.0),
                };
                let ex = target[0] as f32 + 0.5 + fdx * 0.72;
                let ez = target[2] as f32 + 0.5 + fdz * 0.72;
                let (mx, mz) = (ex - eye[0], ez - eye[2]);
                crate::play::observer::steer(input, rotation, eye, aim, delta);
                let yaw = (-mx).atan2(mz).to_degrees();
                let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
                input.movement = [sin, cos];
                input.buttons = semantic_input::MovementButtons {
                    right: sin > 0.1,
                    left: sin < -0.1,
                    forward: cos > 0.1,
                    backward: cos < -0.1,
                };
                input.jump = Default::default();
                input.sneak = semantic_input::ActionPhase {
                    pressed: true,
                    held: true,
                    released: false,
                };
                return;
            }
            // Off the pillar's column the block below is out of view. Come down
            // here; the next grounded tick walks back to the middle.
            if self.pathfind_pillar && placing && !in_water {
                input.movement = [0.; 2];
                input.buttons = Default::default();
                input.jump = Default::default();
                crate::play::observer::steer(input, rotation, eye, aim, delta);
                return;
            }
            // A route dig step whose block cannot be aimed at from
            // the current cell froze the bot for minutes: the
            // observer waits for the dig, the dig waits for a clear
            // aim, and neither moves. Walk up to the block so the
            // ray can reach it, as a player would.
            if self.night_work_drives() {
                return;
            }
            let is_dig_request = dig_request.is_some() && self.mine == dig_request;
            let pathfind_cut = self.pathfind_placed_cut || self.pathfind_natural_cut;
            if !is_dig_request && route_active && !pathfind_cut {
                return;
            }
            if self.mine.is_some() && distance <= super::INTERACTION_DISTANCE + 2.5 {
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
        // Swimming in place makes a cut five times slower. In shallow water the
        // player stands on the bottom while it cuts, but only for a block it can
        // still see from there. It sank out of view of a higher one, came back up
        // and started the cut again each second.
        let settles = || {
            let [x, y, z] = [eye[0], eye[1] - 1.62, eye[2]].map(|v| v.floor() as i32);
            (0..=2)
                .find(|down| {
                    super::terrain::identifier(stream, collisions, [x, y - down, z]).is_some_and(
                        |id| {
                            !matches!(
                                id,
                                "minecraft:air" | "minecraft:water" | "minecraft:flowing_water"
                            )
                        },
                    )
                })
                .is_some_and(|down| target[1] <= y - down + 2)
        };
        let water_cut = in_water && self.pathfind_natural_cut && self.mine.is_some();
        let stand = water_cut && settles();
        let float = water_cut && !stand && target[1] as f32 > eye[1] - 1.62;
        if !in_water || stand || float {
            input.movement = [0.; 2];
            input.buttons = Default::default();
            input.jump = semantic_input::ActionPhase {
                pressed: float,
                held: float,
                released: false,
            };
        }
        if bridge_placing {
            input.sneak = semantic_input::ActionPhase {
                pressed: true,
                held: true,
                released: false,
            };
        }
        if self.pathfind_pillar && placing {
            input.jump = semantic_input::ActionPhase {
                pressed: true,
                held: true,
                released: false,
            };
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
