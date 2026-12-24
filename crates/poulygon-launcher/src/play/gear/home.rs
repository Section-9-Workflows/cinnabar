//! Adopt the built structure as our home, and give it up on an ownership claim.
//!
//! The home is registered through the existing shelter/site path, so go_home,
//! hide, rest and build_shelter treat it as our own refuge. A revoked home is
//! remembered for this session and in persisted progress; afterwards full
//! protection applies to its blocks again.
use super::super::home_claim::{HomeClaim, HomeClaimSource};
use super::{Gear, equip, items};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::time::Duration;

/// Horizontal radius searched for the built structure and its best interior cell.
const HOME_RADIUS: i32 = 8;
/// Constructed cells nearby that make this a player-made structure.
const HOME_STRUCTURE_CELLS: usize = 12;
/// How long a revoked area is kept out of the trip's candidate set.
const REVOKED_MEMORY: Duration = Duration::from_secs(300);

/// A doorway plug is placed only from this close, without walking to it.
const PLUG_REACH: f32 = 3.5;

fn constructed_id(id: Option<&str>) -> bool {
    id.is_some_and(super::terrain::is_constructed)
}

fn air_id(id: Option<&str>) -> bool {
    id == Some("minecraft:air")
}

impl Gear {
    /// Whether the built structure was adopted as home this session.
    pub(in crate::play) fn home_adopted_now(&self) -> bool {
        self.home_adopted && !self.home_revoked
    }

    /// True when the adopted house is in the current dimension and, whenever
    /// its chunks are loaded, real constructed wall blocks still surround its
    /// remembered anchor.
    pub(super) fn adopted_home_verified(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        if !self.home_adopted_now() {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if site.dimension != stream.current_dimension() {
            return false;
        }
        if super::terrain::identifier(stream, collisions, site.mouth).is_none() {
            return true;
        }
        let walls = (-2..=2_i32)
            .flat_map(|wx| (-2..=2_i32).map(move |wz| (wx, wz)))
            .filter(|&(wx, wz)| {
                (wx != 0 || wz != 0)
                    && (0..=1).any(|wy| {
                        constructed_id(super::terrain::identifier(
                            stream,
                            collisions,
                            [site.mouth[0] + wx, site.mouth[1] + wy, site.mouth[2] + wz],
                        ))
                    })
            })
            .count();
        walls >= 3
    }

    /// Whether the player is well below the house and the planner has not
    /// moved it for 20 seconds: a cave or dug shaft that walking cannot fix.
    pub(in crate::play) fn needs_surface_digout(
        &self,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.home_center()
            .is_some_and(|home| feet[1] < home[1] - 4.)
            && !self.open_sky_recently(now)
            && self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) >= Duration::from_secs(20))
    }

    /// Whether the adopted home was revoked for this session.
    pub(in crate::play) fn home_revoked_now(&self) -> bool {
        self.home_revoked
    }

    /// Session-side latch used when persisted progress says the home was revoked.
    pub(in crate::play) fn set_home_revoked(&mut self) {
        self.home_revoked = true;
        self.home_adopted = false;
    }

    /// The doorway or opening used to leave and return.
    pub(in crate::play) fn home_entrance(&self) -> Option<[f32; 3]> {
        self.home_entrance
    }

    /// Finds the wall opening (doorway) between the interior and the outside:
    /// an air cell with constructed blocks on two opposite sides.
    fn home_opening(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[i32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        for radius in 2..=7_i32 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx.abs().max(dz.abs()) != radius {
                        continue;
                    }
                    let cell = [base[0] + dx, base[1], base[2] + dz];
                    if !air_id(super::terrain::identifier(stream, collisions, cell))
                        || !air_id(super::terrain::identifier(
                            stream, collisions, [cell[0], cell[1] + 1, cell[2]],
                        ))
                    {
                        continue;
                    }
                    let built = |p: [i32; 3]| {
                        super::terrain::identifier(stream, collisions, p)
                            .is_some_and(super::terrain::is_constructed)
                    };
                    if (built([cell[0] + 1, cell[1], cell[2]])
                        && built([cell[0] - 1, cell[1], cell[2]]))
                        || (built([cell[0], cell[1], cell[2] + 1])
                            && built([cell[0], cell[1], cell[2] - 1]))
                    {
                        return Some(cell);
                    }
                }
            }
        }
        None
    }

    /// Closes the adopted house doorway at night with a cobblestone from our
    /// pack (never breaking placed blocks), and reopens our own plug by day.
    /// Only acts while the player is inside the house and has no other owned
    /// placement or mining job. It never takes the feet from a trip or a flight.
    pub(in crate::play) fn seal_home_opening(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.home_revoked
            || self.mine.is_some()
            || self.use_block.is_some()
            || self.tunnel_out.is_some()
            || self.pathfind_close
            || self.active_decision.as_ref().is_some_and(|active| active.choice == "flee")
            || !self.shelter.as_ref().is_some_and(|site| site.contains(feet))
        {
            return;
        }
        let Some(opening) = self.home_opening(stream, collisions, feet) else {
            return;
        };
        let id = super::terrain::identifier(stream, collisions, opening);
        let own_plug = self
            .own_plugs
            .iter()
            .any(|(dim, cell)| *dim == stream.current_dimension() && *cell == opening);
        if !self.dark {
            if own_plug {
                self.mine = Some(opening);
                self.mine_exact = true;
                self.note("Reopening the house doorway in daylight");
            }
            return;
        }
        if !id.is_some_and(|v| v == "minecraft:air")
            || (opening[0] as f32 + 0.5 - feet[0]).hypot(opening[2] as f32 + 0.5 - feet[2])
                > PLUG_REACH
        {
            return;
        }
        let slot = items(player)
            .find(|(_, name, count)| *name == "minecraft:cobblestone" && *count > 0)
            .map(|(slot, _, _)| slot);
        let Some(slot) = slot else {
            // No plug in the pack: mine a natural stone cell near the house for
            // one, which only a pickaxe yields. Never cut a placed block or
            // anything guarded.
            if !items(player).any(|(_, id, n)| n > 0 && id.ends_with("_pickaxe")) {
                return;
            }
            let base = feet.map(|v| v.floor() as i32);
            for dy in -2..=3 {
                for dx in -4..=4 {
                    for dz in -4..=4 {
                        let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                        if super::terrain::identifier(stream, collisions, cell)
                            .is_some_and(|id| {
                                id == "minecraft:stone"
                                    || id == "minecraft:cobblestone"
                            })
                            && !super::terrain::constructed_near(stream, collisions, cell, 3)
                            && !super::terrain::threatens_structure(
                                stream, collisions, cell, &[],
                            )
                        {
                            self.mine = Some(cell);
                            self.mine_exact = true;
                            self.note("Mining natural stone for the doorway plug");
                            return;
                        }
                    }
                }
            }
            return;
        };
        if equip(player, slot, stream.local_player_runtime_id()) {
            self.use_block = Some((opening, true));
            if !own_plug {
                self.own_plugs.push((stream.current_dimension(), opening));
                self.events.push(json!({
                    "kind": "home_opening_seal_started", "position": opening,
                    "at": now.as_secs_f64(),
                }));
            }
            self.note("Closing the house doorway for the night");
        }
    }

    /// Nearest outside air cell reachable from `feet` through a straight
    /// line of air cells: the existing opening, not a new doorway.
    pub(in crate::play) fn home_exit(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        let mut best: Option<(f32, [f32; 3])> = None;
        for dx in -12_i32..=12 {
            for dz in -12_i32..=12 {
                if dx.abs().max(dz.abs()) < 4 {
                    continue;
                }
                let x = base[0] + dx;
                let z = base[2] + dz;
                let cell = [x, base[1], z];
                if !air_id(super::terrain::identifier(stream, collisions, cell))
                    || !air_id(super::terrain::identifier(
                        stream, collisions, [x, base[1] + 1, z],
                    ))
                    || !super::terrain::natural_solid(
                        super::terrain::identifier(stream, collisions, [x, base[1] - 1, z])
                            .unwrap_or(""),
                    )
                {
                    continue;
                }
                let near_built = (-2..=2).any(|wx| {
                    (-2..=2).any(|wz| {
                        constructed_id(super::terrain::identifier(
                            stream, collisions, [x + wx, base[1], z + wz],
                        ))
                    })
                });
                if near_built {
                    continue;
                }
                let steps = dx.abs().max(dz.abs());
                let clear = (1..=steps).all(|s| {
                    let px = base[0] + dx * s / steps;
                    let pz = base[2] + dz * s / steps;
                    air_id(super::terrain::identifier(stream, collisions, [px, base[1], pz]))
                        && air_id(super::terrain::identifier(
                            stream, collisions, [px, base[1] + 1, pz],
                        ))
                });
                if !clear {
                    continue;
                }
                let distance = (dx as f32).hypot(dz as f32);
                if best.as_ref().is_none_or(|(d, _)| distance < *d) {
                    best = Some((distance, [x as f32 + 0.5, base[1] as f32, z as f32 + 0.5]));
                }
            }
        }
        best.map(|(_, p)| p)
    }

    /// Blocks broken while opening the entrance, logged for audit.
    pub(in crate::play) fn home_blocks_broken(&self) -> u32 {
        self.home_blocks_broken
    }

    /// Registers the built structure around `feet` as our home when we are
    /// inside it and no claim has revoked it. Existing openings and doors are
    /// preferred; this never breaks a block.
    pub(in crate::play) fn adopt_home(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.home_revoked || self.home_adopted {
            return false;
        }
        // Reconcile a persisted adopted house restored from a pre-"adopted"
        // home_site snapshot once its chunks load with constructed walls and no door.
        if let Some(site) = self.shelter.as_ref() {
            if site.dimension == stream.current_dimension()
                && !site.has_door(stream, collisions)
                && !site.cavity.is_empty()
                && super::terrain::identifier(stream, collisions, site.mouth).is_some()
            {
                let walls = (-2..=2_i32)
                    .flat_map(|wx| (-2..=2_i32).map(move |wz| (wx, wz)))
                    .filter(|&(wx, wz)| {
                        (wx != 0 || wz != 0)
                            && (0..=1).any(|wy| {
                                constructed_id(super::terrain::identifier(
                                    stream,
                                    collisions,
                                    [site.mouth[0] + wx, site.mouth[1] + wy, site.mouth[2] + wz],
                                ))
                            })
                    })
                    .count();
                if walls >= 3 {
                    self.home_adopted = true;
                    if self.home_entrance.is_none() {
                        self.home_entrance = Some([
                            site.mouth[0] as f32 + 0.5,
                            site.mouth[1] as f32,
                            site.mouth[2] as f32 + 0.5,
                        ]);
                    }
                    return true;
                }
            }
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let mut built = 0;
        for dy in -2..=4 {
            for dx in -HOME_RADIUS..=HOME_RADIUS {
                for dz in -HOME_RADIUS..=HOME_RADIUS {
                    let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                    if constructed_id(super::terrain::identifier(stream, collisions, cell)) {
                        built += 1;
                    }
                }
            }
        }
        if built < HOME_STRUCTURE_CELLS {
            return false;
        }
        let mut best: Option<(f32, [i32; 3], [i32; 2])> = None;
        for dy in -2..=2 {
            for dx in -6..=6 {
                for dz in -6..=6 {
                    let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                    if !air_id(super::terrain::identifier(stream, collisions, cell))
                        || !air_id(super::terrain::identifier(
                            stream, collisions, [cell[0], cell[1] + 1, cell[2]],
                        ))
                    {
                        continue;
                    }
                    let walls = (-2..=2)
                        .flat_map(|wx| (-2..=2).map(move |wz| (wx, wz)))
                        .filter(|&(wx, wz)| {
                            (wx != 0 || wz != 0)
                                && (0..=1).any(|wy| {
                                    constructed_id(super::terrain::identifier(
                                        stream, collisions,
                                        [cell[0] + wx, cell[1] + wy, cell[2] + wz],
                                    ))
                                })
                        })
                        .count();
                    if walls < 3 {
                        continue;
                    }
                    let distance = (cell[0] as f32 + 0.5 - feet[0]).hypot(cell[2] as f32 + 0.5 - feet[2]);
                    if best.as_ref().is_none_or(|(d, _, _)| distance < *d) {
                        best = Some((distance, cell, [dx.signum(), dz.signum()]));
                    }
                }
            }
        }
        let Some((_, cell, heading)) = best else {
            return false;
        };
        let inward = if heading[0] != 0 {
            [heading[0], 0]
        } else if heading[1] != 0 {
            [0, heading[1]]
        } else {
            [1, 0]
        };
        let cavity: Vec<[i32; 3]> = (-1..=1)
            .flat_map(|dx| (-1..=1).map(move |dz| [cell[0] + dx, cell[1], cell[2] + dz]))
            .filter(|p| air_id(super::terrain::identifier(stream, collisions, *p)))
            .collect();
        let site = json!({
            "key": format!("{}:{},{},{}", stream.current_dimension(), cell[0], cell[1], cell[2]),
            "dimension": stream.current_dimension(),
            "mouth": cell,
            "inward": inward,
            "cavity": cavity,
            "rooms_planned": 1,
            "adopted": true,
            "complete": true,
        });
        self.restore_site(&site);
        if self.shelter.is_none() {
            return false;
        }
        self.home_adopted = true;
        self.home_entrance = Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
        self.events.push(json!({
            "kind": "home_adopted",
            "position": [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5],
            "at": now.as_secs_f64(),
        }));
        self.pursue(super::strategy::Objective::EquipWeapon, "Adopted the built structure as home");
        self.note("Home adopted: using the existing entrance");
        true
    }

    /// Single path for chat claims and attack-triggered claims: give the home
    /// up, leave through the entrance and restore full protection to its blocks.
    pub(in crate::play) fn home_revoked(
        &mut self,
        claim: &HomeClaim,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Value {
        if self.home_revoked {
            return json!({"kind": "home_revoked", "already": true});
        }
        self.home_revoked = true;
        self.home_adopted = false;
        self.shelter = None;
        self.home_entrance = None;
        self.wood_trip = None;
        self.goal = None;
        self.tree = None;
        self.mine = None;
        let base = feet.map(|v| v.floor() as i32);
        for dx in -HOME_RADIUS..=HOME_RADIUS {
            for dz in -HOME_RADIUS..=HOME_RADIUS {
                if constructed_id(super::terrain::identifier(
                    stream, collisions, [base[0] + dx, base[1], base[2] + dz],
                )) {
                    self.rejected.push((
                        [base[0] + dx, base[1], base[2] + dz],
                        now + REVOKED_MEMORY,
                    ));
                }
            }
        }
        let exit = self.nearest_unguarded_exit(stream, collisions, feet);
        if let Some(exit) = exit {
            self.goal = Some(exit);
        }
        self.pursue(
            super::strategy::Objective::Escape,
            "Home revoked; leaving through the entrance",
        );
        self.note("Home revoked; leaving the built structure");
        let record = json!({
            "kind": "home_revoked",
            "sender": claim.sender,
            "at": claim.at,
            "source": match claim.source {
                HomeClaimSource::Chat => "chat",
                HomeClaimSource::Attack => "attack",
            },
            "text": claim.text,
            "claim_id": claim.claim_id,
            "position": feet,
            "blocks_broken": self.home_blocks_broken,
            "session_seconds": now.as_secs_f64(),
        });
        self.events.push(record.clone());
        self.menu_interventions.push(super::contract_v3::intervention_frame(
            self.active_decision.as_ref(),
            "rule",
            "home_revoked",
            serde_json::json!({
                "sender": claim.sender,
                "source": match claim.source {
                    HomeClaimSource::Chat => "chat",
                    HomeClaimSource::Attack => "attack",
                },
                "claim_id": claim.claim_id,
                "position": feet,
            }),
        ));
        record
    }

    /// Nearest air cell outside the constructed footprint, used as the exit leg.
    fn nearest_unguarded_exit(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        for radius in 9_i32..=16 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx.abs().max(dz.abs()) != radius {
                        continue;
                    }
                    let cell = [base[0] + dx, base[1], base[2] + dz];
                    if !air_id(super::terrain::identifier(stream, collisions, cell))
                        || !air_id(super::terrain::identifier(
                            stream, collisions, [cell[0], cell[1] + 1, cell[2]],
                        ))
                    {
                        continue;
                    }
                    let near_built = (-2..=2).any(|wx| {
                        (-2..=2).any(|wz| {
                            constructed_id(super::terrain::identifier(
                                stream, collisions,
                                [cell[0] + wx, cell[1], cell[2] + wz],
                            ))
                        })
                    });
                    if !near_built {
                        return Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
                    }
                }
            }
        }
        None
    }
}
