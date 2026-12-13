//! Emergency dig-in and stuck-pocket breakout for floor-level respawns.
use super::cuts::{clearable, soft_clearable};
use super::super::{Gear, count, sword, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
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
        if threatened
            && self.hide.is_none()
            && count(player, sword) == 0
            && feet[1] < 55.
            && now >= self.next_action
        {
            self.hide = Some((now, feet[1] - 3.));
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
        let stuck = !self.in_closed_refuge
            && self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) >= Duration::from_secs(120));
        if stuck && self.hide.is_none() {
            // Direction: the current work goal, or the refuge centre when
            // the tick's branch has not assigned a goal yet.
            let goal = self
                .goal
                .or_else(|| self.shelter.as_ref().map(|s| s.center()));
            if let Some(goal) = goal {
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
                    self.goal = Some([
                        front[0] as f32 + 0.5,
                        (base[1] - 1) as f32,
                        front[1] as f32 + 0.5,
                    ]);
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
                if feet[1] <= floor + 0.1 && floor > feet[1] - 6. {
                    self.hide = Some((started, floor - 2.));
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
            // Only natural ground may be cut: a cobblestone clearance at
            // depth showed this path could dismantle built structures.
            if terrain::identifier(stream, collisions, below_front)
                .is_some_and(|id| clearable(id) || soft_clearable(id))
            {
                self.mine = Some(below_front);
                self.goal = Some([front[0] as f32 + 0.5, base[1] as f32, front[1] as f32 + 0.5]);
            } else {
                self.goal = Some([
                    front[0] as f32 + 0.5,
                    (base[1] - 1) as f32,
                    front[1] as f32 + 0.5,
                ]);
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
}
