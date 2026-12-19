//! Giving up an activity that holds the player in place, and tunnelling out.
use super::super::{Gear, close, select_tool, strategy::Objective, terrain};
use super::cuts::{clearable, natural_surroundings, soft_clearable};
use super::hide::beside_fluid;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

const COOLDOWN: Duration = Duration::from_secs(300);
const HEADINGS: [(i32, i32); 4] = [(1, 0), (0, 1), (-1, 0), (0, -1)];

/// A staircase cut up and away from a spot that held the player twice.
pub(in super::super) struct TunnelOut {
    from: [f32; 3],
    until: Duration,
    heading: usize,
    cell: [i32; 3],
    cell_at: Duration,
}

impl Gear {
    /// Whether staying put is the plan: dug in or behind the refuge door
    /// through a night or storm, and dry.
    pub fn waiting_in_cover(&self) -> bool {
        (self.dark || self.after_dawn)
            && self.hide_flooded.is_none()
            && (self.sheltered()
                || self
                    .hide
                    // Halfway down the planned three blocks is already cover;
                    // standing at the top of an unstarted shaft is not.
                    .is_some_and(|(_, _, floor)| {
                        self.still.is_some_and(|(at, _)| at[1] <= floor + 1.5)
                    }))
    }

    /// Whether a dig-in may start here, away from spots just given up.
    pub(super) fn may_dig_in_at(&self, feet: [f32; 3], now: Duration) -> bool {
        !self.given_up.iter().any(|(p, until)| {
            *until > now
                && (p[0] - feet[0]).hypot(p[2] - feet[2]) <= 4.
                && (p[1] - feet[1]).abs() <= 6.
        })
    }

    pub(super) fn avoid_spot(&mut self, feet: [f32; 3], now: Duration) {
        self.given_up.retain(|(_, until)| *until > now);
        self.given_up.push((feet, now + COOLDOWN));
    }

    /// Drop the current activity, its target and its spot. The remembered
    /// refuge stays. A repeat nearby also cuts a way up and out.
    pub fn give_up_activity(&mut self, feet: [f32; 3], seconds: u64, again: bool, now: Duration) {
        self.events.push(serde_json::json!({
            "kind": "activity_abandoned",
            "activity": self.status,
            "objective_reason": self.objective_reason,
            "position": feet,
            "seconds": seconds,
            "again": again,
        }));
        self.avoid_spot(feet, now);
        let until = now + COOLDOWN;
        let goal = self.goal.take().map(|g| g.map(|v| v.floor() as i32));
        for target in [
            self.tree.take(),
            self.water_cell.take(),
            self.mine.take(),
            goal,
        ]
        .into_iter()
        .flatten()
        {
            self.rejected.push((target, until));
        }
        if let Some(heading) = self.pocket_dir.take() {
            self.pocket_tried.push(heading);
        }
        if self.status.starts_with("Returning to") && self.status.contains("crafting table") {
            self.table = None;
            self.table_dimension = None;
        }
        self.hide = None;
        self.hide_at_floor = false;
        self.hide_flooded = None;
        self.mine_exact = false;
        self.use_block = None;
        self.hunt_target = None;
        self.wood_site = None;
        self.next_search = now;
        self.recovery.abandon(now);
        if self.in_closed_refuge {
            self.cancel_recovery(now);
        } else if again {
            self.tunnel_out = Some(TunnelOut {
                from: feet,
                until: now + Duration::from_secs(60),
                heading: 0,
                cell: feet.map(|v| v.floor() as i32),
                cell_at: now,
            });
        }
        self.note("No progress here; trying something else");
    }

    /// Cut and climb a staircase until clear of the spot. Other players'
    /// structures, the refuge shell and blocks holding back fluid stay.
    pub(in super::super) fn cut_tunnel_out(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        in_water: bool,
    ) -> bool {
        let Some(mut out) = self.tunnel_out.take() else {
            return false;
        };
        let clear = (feet[0] - out.from[0])
            .hypot(feet[1] - out.from[1])
            .hypot(feet[2] - out.from[2])
            > 6.;
        if clear || now >= out.until {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        if out.cell != base {
            out.cell = base;
            out.cell_at = now;
        } else if now.saturating_sub(out.cell_at) > Duration::from_secs(12) {
            out.heading += 1;
            out.cell_at = now;
        }
        let shell = self.refuge_shell(stream.current_dimension());
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let open = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:water"
                        | "minecraft:flowing_water"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                )
            )
        };
        let legal = |p: [i32; 3]| {
            id(p).is_some_and(|id| clearable(id) || soft_clearable(id))
                && shell.binary_search(&p).is_err()
                && !beside_fluid(stream, collisions, p, !in_water)
                && natural_surroundings(stream, collisions, p)
        };
        // A floating built ledge has no cuttable step: every side is open
        // air and walking sideways just paces the same cells. Try a verified
        // drop to known ground before the ordinary staircase search.
        if self.ledge_exit(stream, collisions, feet, now) {
            return true;
        }
        for turn in 0..HEADINGS.len() {
            let heading = out.heading + turn;
            let (dx, dz) = HEADINGS[heading % HEADINGS.len()];
            let ahead = |dy: i32| [base[0] + dx, base[1] + dy, base[2] + dz];
            let step_up = !open(ahead(0));
            let cuts = if step_up {
                vec![[base[0], base[1] + 2, base[2]], ahead(2), ahead(1)]
            } else {
                vec![ahead(1)]
            };
            if !cuts.iter().all(|&p| open(p) || legal(p)) {
                continue;
            }
            out.heading = heading;
            close(player);
            if let Some(cell) = cuts.into_iter().find(|&p| !open(p)) {
                let soft = id(cell).is_some_and(soft_clearable);
                select_tool(player, if soft { "_shovel" } else { "_pickaxe" });
                self.mine = Some(cell);
                self.mine_exact = true;
            }
            let [x, y, z] = ahead(i32::from(step_up)).map(|v| v as f32);
            self.goal = Some([x + 0.5, y, z + 0.5]);
            self.tunnel_out = Some(out);
            self.pursue(Objective::Escape, "Tunnelling out after no progress");
            self.note("Tunnelling out after no progress");
            return true;
        }
        false
    }

    /// Walk off a built ledge toward a known landing below. Only called
    /// after ordinary routing stalled. The ledge itself is never cut or
    /// filled; the landing is checked by the navigation standing search,
    /// which rejects fluid, lava and blocked bodies. Emits one event when
    /// committed. Returns true when this call takes the tick.
    fn ledge_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        // The support under the player must be a build, with an open shaft
        // below it: natural ground is a normal walk, not a ledge escape.
        if !id([base[0], base[1] - 1, base[2]]).is_some_and(terrain::is_constructed) {
            return false;
        }
        if !matches!(
            id([base[0], base[1] - 2, base[2]]),
            Some("minecraft:air")
        ) {
            return false;
        }
        let health = self.health_fraction.unwrap_or(1.);
        if health < 0.8 {
            return false;
        }
        // Falls cost one heart per block beyond the first three. Keep at
        // least six hearts after landing, and never plan more than eight
        // blocks even at full health.
        let max_drop = (20. * health - 12.).clamp(0., 8.);
        if max_drop < 4. {
            return false;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        for distance in 1..=3_i32 {
            for (dx, dz) in HEADINGS {
                let x = (base[0] + dx * distance) as f32 + 0.5;
                let z = (base[2] + dz * distance) as f32 + 0.5;
                let Some(landing) =
                    crate::play::observer::navigation::standing_with_drop(&world, x, z, feet[1], max_drop)
                else {
                    continue;
                };
                let drop = feet[1] - landing[1];
                if drop < 4.
                    || crate::play::observer::navigation::passage_with_drop(
                        &world,
                        feet,
                        landing,
                        max_drop,
                    )
                    != Some(true)
                {
                    continue;
                }
                self.goal = Some(landing);
                self.mine = None;
                self.use_block = None;
                self.tunnel_out = None;
                self.pursue(Objective::Escape, "Stepping off a built ledge");
                self.note("Stepping off a built ledge");
                self.events.push(serde_json::json!({
                    "kind": "ledge_exit", "from": feet, "to": landing, "drop": drop,
                }));
                return true;
            }
        }
        false
    }
}
