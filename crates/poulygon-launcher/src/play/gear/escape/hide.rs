//! Emergency dig-in, stuck-pocket breakout, and flooded-cave breakout.
use super::cuts::{clearable, dry_cut, natural_surroundings, soft_clearable};
use super::super::{Gear, count, select_tool, sword, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use sim::CollisionWorld;
use std::time::Duration;

impl Gear {
    /// Emergency dig-in for floor-level respawns: unarmed below elevation
    /// 55 under threat, dig straight down three blocks and hold in the
    /// shaft until the threat passes. A floor respawn otherwise dies in
    /// the mob swarm within seconds, before any climb or run can work.
    /// Skeletons lose line of sight down the shaft, and a single zombie
    /// that drops in meets the unarmed shove. Returns true when this call
    /// handled the tick; reaching elevation 58 cancels the hide.
    pub(in super::super) fn dig_in(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        threatened: bool,
    ) -> bool {
        if self
            .hide
            .is_some_and(|(_, floor_y)| feet[1] >= 58. || feet[1] > floor_y + 3.5)
        {
            self.hide = None;
            self.events
                .push(serde_json::json!({"kind":"hide_ended", "position":feet}));
        }
        if threatened && self.hide.is_some() {
            self.hide_threat_at = now;
        }
        // Quiet for half a minute: the swarm has moved on, so leave the
        // shaft and let terrain recovery climb back to the surface.
        if self.hide.is_some()
            && !threatened
            && now.saturating_sub(self.hide_threat_at) >= Duration::from_secs(30)
        {
            self.hide = None;
            self.events
                .push(serde_json::json!({"kind":"hide_ended", "position":feet}));
            return false;
        }
        let has_supplies_to_protect = count(player, super::super::log) > 0
            || count(player, super::super::planks) > 0
            || count(player, |id| id.ends_with("_pickaxe")) > 0;
        if threatened
            && self.hide.is_none()
            && has_supplies_to_protect
            && count(player, sword) == 0
            && feet[1] >= 46.
            && feet[1] < 55.
            && now >= self.next_action
        {
            self.hide = Some((now, (feet[1] - 3.).max(44.)));
            self.hide_threat_at = now;
            self.events
                .push(serde_json::json!({"kind":"hide_started", "position":feet}));
        }
        // Breakout tunnel: two minutes without moving while recovery or a
        // goal is active means the step logic is cycling steps it cannot
        // execute (a notch, a crack, a camping mob). Tunnel straight at
        // the goal: mine the feet-level then head-level block ahead, then
        // walk into the cell. Any real movement resets the tracker.
        match self.still {
            Some((at, _))
                if (feet[0] - at[0]).hypot(feet[2] - at[2]) > 0.75
                    || (feet[1] - at[1]).abs() > 0.4 =>
            {
                self.still = Some((feet, now));
            }
            None => self.still = Some((feet, now)),
            _ => {}
        }
        let stuck_limit = if self.mine.is_none() && self.use_block.is_none() {
            Duration::from_secs(25)
        } else {
            Duration::from_secs(120)
        };
        let stuck = !self.in_closed_refuge
            && self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) >= stuck_limit);
        if stuck && self.hide.is_none() {
            // Direction: the current work goal, the refuge centre, or a default
            // heading when neither is set so a shelterless ledge still unsticks.
            let goal = self
                .goal
                .or_else(|| self.shelter.as_ref().map(|s| s.center()))
                .unwrap_or([feet[0], feet[1], feet[2] + 8.]);
            {
                let base = feet.map(|v| v.floor() as i32);
                // Try every heading, most goal-aligned first: mine the
                // first walled one, else walk the first with standing
                // ground. Aiming only at the goal crossed open air over a
                // crack and walked nowhere.
                let mut dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
                dirs.sort_by_key(|(x, z)| {
                    let dot = *x as f32 * (goal[0] - feet[0]) + *z as f32 * (goal[2] - feet[2]);
                    std::cmp::Reverse((dot * 100.) as i32)
                });
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                for (ux, uz) in dirs {
                    let ahead = [base[0] + ux, base[2] + uz];
                    let lower = [ahead[0], base[1], ahead[1]];
                    let upper = [ahead[0], base[1] + 1, ahead[1]];
                    let blocked = [lower, upper].into_iter().find(|p| {
                        terrain::identifier(stream, collisions, *p)
                            .is_some_and(|id| clearable(id) || soft_clearable(id))
                    });
                    if let Some(cell) = blocked {
                        self.mine = Some(cell);
                        self.pursue(
                            super::super::strategy::Objective::Escape,
                            "Tunnelling out of a stuck pocket",
                        );
                        self.note("Tunnelling out of a stuck pocket");
                        return true;
                    }
                    if crate::play::observer::navigation::standing(
                        &world,
                        ahead[0] as f32 + 0.5,
                        ahead[1] as f32 + 0.5,
                        feet[1],
                    )
                    .is_some_and(|p| (p[1] - feet[1]).abs() <= 0.6)
                    {
                        self.goal = Some([ahead[0] as f32 + 0.5, feet[1], ahead[1] as f32 + 0.5]);
                        self.note("Breaking out of a stuck pocket");
                        return true;
                    }
                }
                // Open air on every side with the ground far below: a
                // high ledge. Drop diagonally, one mined front-below
                // block at a time, toward the goal, as the dig-in does.
                let (ux, uz) = if (goal[0] - feet[0]).abs() >= (goal[2] - feet[2]).abs() {
                    ((goal[0] - feet[0]).signum() as i32, 0)
                } else {
                    (0, (goal[2] - feet[2]).signum() as i32)
                };
                let front = [base[0] + ux, base[2] + uz];
                let below_front = [front[0], base[1] - 1, front[1]];
                if terrain::identifier(stream, collisions, below_front)
                    .is_some_and(|id| clearable(id) || soft_clearable(id))
                {
                    self.mine = Some(below_front);
                    self.goal = Some([
                        front[0] as f32 + 0.5,
                        base[1] as f32,
                        front[1] as f32 + 0.5,
                    ]);
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Dropping off a stuck ledge toward the goal",
                    );
                    self.note("Dropping off a stuck ledge toward the goal");
                    return true;
                }
                if terrain::identifier(stream, collisions, below_front)
                    == Some("minecraft:air")
                {
                    // Pick the safest cardinal drop (prefer water or smallest drop <= 6, never lava).
                    let mut best_drop: Option<([i32; 2], i32)> = None;
                    for (dx, dz) in [(ux, uz), (uz, ux), (-uz, -ux), (-ux, -uz)] {
                        let fx = base[0] + dx;
                        let fz = base[2] + dz;
                        let clear_body = [0, 1].into_iter().all(|dy| {
                            terrain::identifier(stream, collisions, [fx, base[1] + dy, fz])
                                .is_some_and(|id| id == "minecraft:air")
                        });
                        if !clear_body {
                            continue;
                        }
                        let mut landing: Option<i32> = None;
                        for dy in 1..=8 {
                            let Some(id) =
                                terrain::identifier(stream, collisions, [fx, base[1] - dy, fz])
                            else {
                                break;
                            };
                            if matches!(id, "minecraft:lava" | "minecraft:flowing_lava") {
                                landing = None;
                                break;
                            }
                            if matches!(id, "minecraft:water" | "minecraft:flowing_water") {
                                landing = Some(0);
                                break;
                            }
                            if id != "minecraft:air" {
                                if dy <= 7 {
                                    landing = Some(dy);
                                }
                                break;
                            }
                        }
                        if let Some(cost) = landing {
                            if best_drop.is_none_or(|(_, best)| cost < best) {
                                best_drop = Some(([fx, fz], cost));
                            }
                        }
                    }
                    let drop = best_drop.map(|(p, _)| p).unwrap_or(front);
                    self.goal = Some([
                        drop[0] as f32 + 0.5,
                        (base[1] - 1) as f32,
                        drop[1] as f32 + 0.5,
                    ]);
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Dropping off a stuck ledge toward the goal",
                    );
                    self.note("Dropping off a stuck ledge toward the goal");
                    return true;
                }
            }
        }
        // A threat that followed the bot into the shaft deepens it: keep
        // digging down away from the swarm instead of holding a shaft a
        // zombie can drop into and win. Capped so the dig stops shortly
        // after the threat does.
        if threatened {
            if let Some((started, floor)) = self.hide {
                if feet[1] <= floor + 0.1 && floor > feet[1] - 6. && floor > 44. {
                    self.hide = Some((started, (floor - 2.).max(44.)));
                }
            }
        }
        let Some((_, floor_y)) = self.hide else {
            return false;
        };
        if feet[1] > floor_y + 0.1 {
            // Diagonal drop-in, the same geometry as staircase steps:
            // mining straight down from on top of a block never lands in
            // this driver, so clear the front-below block and drop into
            // the hole, one block at a time, toward the refuge.
            let base = feet.map(|v| v.floor() as i32);
            let goal = self.shelter.as_ref().map(|s| s.center()).unwrap_or([
                feet[0],
                feet[1],
                feet[2] - 8.,
            ]);
            let (ux, uz) = if (goal[0] - feet[0]).abs() >= (goal[2] - feet[2]).abs() {
                ((goal[0] - feet[0]).signum() as i32, 0)
            } else {
                (0, (goal[2] - feet[2]).signum() as i32)
            };
            let front = [base[0] + ux, base[2] + uz];
            let below_front = [front[0], base[1] - 1, front[1]];
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let supported_below = (1..=2).any(|dy| {
                terrain::identifier(stream, collisions, [front[0], base[1] - 1 - dy, front[1]])
                    .is_some_and(terrain::natural_solid)
            });
            // Only cut dry natural ground with verified footing below so dig-in
            // never breaks into flooded aquifers or deep vertical chasms.
            if dry_cut(&world, below_front)
                && supported_below
                && terrain::identifier(stream, collisions, below_front)
                    .is_some_and(|id| clearable(id) || soft_clearable(id))
            {
                self.mine = Some(below_front);
                self.goal = Some([front[0] as f32 + 0.5, base[1] as f32, front[1] as f32 + 0.5]);
            } else if supported_below
                && terrain::identifier(stream, collisions, below_front) == Some("minecraft:air")
            {
                self.goal = Some([
                    front[0] as f32 + 0.5,
                    (base[1] - 1) as f32,
                    front[1] as f32 + 0.5,
                ]);
            } else {
                self.hide = None;
                self.events
                    .push(serde_json::json!({"kind":"hide_ended", "position":feet}));
                return false;
            }
            self.pursue(
                super::super::strategy::Objective::Escape,
                "Digging in below the mob swarm",
            );
            self.note("Digging in below the mob swarm");
        } else {
            self.goal = None;
            self.pursue(
                super::super::strategy::Objective::Escape,
                "Hiding in a dug shaft until the threat passes",
            );
            self.note("Hiding in a dug shaft until the threat passes");
        }
        true
    }

    /// When wedged underwater under a cave ceiling for >= 15 s with no bank,
    /// mine directly through the overhead ceiling or side wall to create an air
    /// pocket and escape instead of floating in place indefinitely.
    pub(in super::super) fn break_out_of_water(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        match self.still {
            Some((at, _))
                if (feet[0] - at[0]).hypot(feet[2] - at[2]) > 0.75
                    || (feet[1] - at[1]).abs() > 0.4 =>
            {
                self.still = Some((feet, now));
            }
            None => self.still = Some((feet, now)),
            _ => {}
        }
        let wedged = self
            .still
            .is_some_and(|(_, since)| now.saturating_sub(since) >= Duration::from_secs(15));
        if !wedged {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let lava_free = |p: [i32; 3]| {
            [[0, 0, 0], [1, 0, 0], [-1, 0, 0], [0, 0, 1], [0, 0, -1], [0, 1, 0]]
                .into_iter()
                .all(|d| {
                    world
                        .block_physics([p[0] + d[0], p[1] + d[1], p[2] + d[2]])
                        .is_ok_and(|s| {
                            s.layers
                                .iter()
                                .all(|l| !l.flags.contains(sim::BlockPhysicsFlags::LAVA))
                        })
                })
        };
        let mut candidates = vec![
            [base[0], base[1] + 2, base[2]],
            [base[0], base[1] + 1, base[2]],
        ];
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            candidates.push([base[0] + dx, base[1] + 2, base[2] + dz]);
            candidates.push([base[0] + dx, base[1] + 1, base[2] + dz]);
            candidates.push([base[0] + dx, base[1], base[2] + dz]);
        }
        let eye = sim::Vec3::new(
            f64::from(feet[0]),
            f64::from(feet[1]) + 1.62,
            f64::from(feet[2]),
        );
        let target = candidates.into_iter().find(|&p| {
            if !terrain::identifier(stream, collisions, p)
                .is_some_and(|id| clearable(id) || soft_clearable(id))
                || !lava_free(p)
                || !natural_surroundings(stream, collisions, p)
            {
                return false;
            }
            let aim = sim::Vec3::new(p[0] as f64 + 0.5, p[1] as f64 + 0.5, p[2] as f64 + 0.5);
            let delta = aim - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(
                        eye,
                        delta * (1.0 / dist),
                        f64::from(super::super::INTERACTION_DISTANCE),
                    )
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == p)
        });
        let Some(cell) = target else {
            return false;
        };
        let is_soil = terrain::identifier(stream, collisions, cell)
            .is_some_and(|id| id.contains("dirt") || id.contains("grass") || id.contains("sand") || id.contains("gravel"));
        select_tool(player, if is_soil { "_shovel" } else { "_pickaxe" });
        self.mine = Some(cell);
        self.mine_exact = true;
        self.pursue(
            super::super::strategy::Objective::Escape,
            "Mining out of a flooded cave pocket",
        );
        self.note("Mining out of a flooded cave pocket");
        true
    }
}
