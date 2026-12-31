//! Adopt the built structure as our home, and give it up on an ownership claim.
//!
//! The home is registered through the existing shelter/site path, so go_home,
//! hide, rest and build_shelter treat it as our own refuge. A revoked home is
//! remembered for this session and in persisted progress; afterwards full
//! protection applies to its blocks again.
mod fixture_spots;
use super::super::home_claim::{HomeClaim, HomeClaimSource};
use super::{Gear, equip, items};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::time::Duration;

pub(super) use fixture_spots::FixtureSpot;

/// Horizontal radius searched for the built structure and its best interior cell.
const HOME_RADIUS: i32 = 8;
/// Constructed cells nearby that make this a player-made structure.
const HOME_STRUCTURE_CELLS: usize = 12;
/// Daylight travel radius around our own home, in horizontal blocks.
pub(super) const DAY_HOME_RADIUS: f32 = 40.;
/// Daylight material-trip radius for wood and bed wool, in horizontal blocks.
pub(super) const MATERIAL_TRIP_RADIUS: f32 = 90.;
/// How long a revoked area is kept out of the trip's candidate set.
const REVOKED_MEMORY: Duration = Duration::from_secs(300);

/// Status while walling in, which also steers the feet to the middle of the cell.
pub(super) const NIGHT_WALL: &str = "Walling in for the night";
/// Farther than this from the middle of the cell, the body overlaps a wall.
const CENTERED: f32 = 0.15;
/// How far from the middle of the house to look for a night spot.
const STAND_SEARCH: i32 = 4;
/// The walk to the night spot ends this close to the middle of its cell.
const STAND_RADIUS: f32 = 0.4;
/// With no spot found, look again after this long.
const REPLAN_AFTER: Duration = Duration::from_secs(3);
/// Longest one spot is worked on before another one is tried.
const WALLING_LIMIT: Duration = Duration::from_secs(45);
/// Each side of a cell, with the face of the block beyond it that looks back.
const SIDES: [([i32; 2], u8); 4] = [([1, 0], 4), ([-1, 0], 5), ([0, 1], 2), ([0, -1], 3)];

/// The walls of one night stay: the go_home choice they belong to, when work on
/// this plan began, and the cell to stand in, if one in the house can be closed.
#[derive(Clone, Copy)]
pub(super) struct NightWalls {
    trip: Duration,
    began: Duration,
    stand: Option<[i32; 3]>,
}

fn cell_of(feet: [f32; 3]) -> [i32; 3] {
    [feet[0], feet[1] + 0.1, feet[2]].map(|v| v.floor() as i32)
}

/// The eight cells around a standing player, feet height first, each with the
/// face of the block beyond it that looks back.
fn side_cells(base: [i32; 3]) -> Vec<([i32; 3], u8)> {
    (0..2)
        .flat_map(|dy| {
            SIDES.map(|([dx, dz], face)| ([base[0] + dx, base[1] + dy, base[2] + dz], face))
        })
        .collect()
}

/// Whether the middle of `cell` is filled, so nothing can stand in it. A ladder
/// or an open trapdoor hugs one side and leaves the cell open.
fn blocked(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> bool {
    use sim::CollisionWorld;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let [x, y, z] = cell.map(f64::from);
    world
        .collision_boxes(sim::Aabb::new(
            sim::Vec3::new(x + 0.3, y + 0.05, z + 0.3),
            sim::Vec3::new(x + 0.7, y + 0.95, z + 0.7),
        ))
        .is_ok_and(|boxes| !boxes.value.is_empty())
}

/// A full block that a wall block can be placed against. A click would use some
/// blocks instead of placing against them, and those are left out.
fn support(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> bool {
    use sim::CollisionWorld;
    const USED_BY_A_CLICK: [&str; 27] = [
        "chest", "barrel", "table", "furnace", "smoker", "loom", "stonecutter", "shulker",
        "jukebox", "note", "lectern", "dispenser", "dropper", "crafter", "beacon", "command",
        "anvil", "door", "gate", "button", "lever", "bed", "cauldron", "campfire", "hive",
        "nest", "sign",
    ];
    let Some(id) = super::terrain::identifier(stream, collisions, cell) else {
        return false;
    };
    if id != "minecraft:bedrock" && USED_BY_A_CLICK.iter().any(|part| id.contains(part)) {
        return false;
    }
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let [x, y, z] = cell.map(f64::from);
    world
        .collision_boxes(sim::Aabb::new(
            sim::Vec3::new(x + 0.05, y + 0.05, z + 0.05),
            sim::Vec3::new(x + 0.95, y + 0.95, z + 0.95),
        ))
        .is_ok_and(|boxes| {
            boxes.value.iter().any(|solid| {
                solid.min.x <= x + 0.01
                    && solid.min.y <= y + 0.01
                    && solid.min.z <= z + 0.01
                    && solid.max.x >= x + 0.99
                    && solid.max.y >= y + 0.99
                    && solid.max.z >= z + 0.99
            })
        })
}

/// The block and face to click so that a block lands in `cell`, a side cell of
/// `base`: the block below it, the one beyond it, or one next to it.
fn wall_support(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    base: [i32; 3],
    (cell, back): ([i32; 3], u8),
) -> Option<([i32; 3], u8)> {
    std::iter::once(([0, -1, 0], 1))
        .chain(SIDES.map(|([dx, dz], face)| ([dx, 0, dz], face)))
        .filter(|(_, face)| *face == 1 || *face == back || face / 2 != back / 2)
        .map(|(d, face)| ([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]], face))
        .find(|(p, _)| {
            (p[0], p[2]) != (base[0], base[2])
                && support(stream, collisions, *p)
        })
}

/// How many blocks it takes to close every side of `base`, or nothing when the
/// player cannot stand there or a side cannot be closed.
fn walls_needed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    base: [i32; 3],
) -> Option<usize> {
    let id = |cell| super::terrain::identifier(stream, collisions, cell);
    let [x, y, z] = base;
    if !support(stream, collisions, [x, y - 1, z]) || !air_id(id(base)) || !air_id(id([x, y + 1, z])) {
        return None;
    }
    let mut needed = 0;
    let mut filled = Vec::new();
    for side in side_cells(base) {
        let cell = side.0;
        if blocked(stream, collisions, cell) {
            continue;
        }
        let on_new_wall = filled.contains(&[cell[0], cell[1] - 1, cell[2]]);
        if !air_id(id(cell))
            || (!on_new_wall && wall_support(stream, collisions, base, side).is_none())
        {
            return None;
        }
        filled.push(cell);
        needed += 1;
    }
    Some(needed)
}

/// The next open side of `base`, with the block and face to click.
fn next_wall(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    base: [i32; 3],
) -> Option<([i32; 3], [i32; 3], u8)> {
    side_cells(base)
        .into_iter()
        .filter(|(cell, _)| !blocked(stream, collisions, *cell))
        .find_map(|side| {
            wall_support(stream, collisions, base, side)
                .map(|(support, face)| (side.0, support, face))
        })
}

/// The cell over the head of a player standing in `base`.
fn roof_cell(base: [i32; 3]) -> [i32; 3] {
    [base[0], base[1] + 2, base[2]]
}

/// The open cell overhead, with the block and face to click to close it.
/// Nothing when it is closed or has no block to place against.
fn next_roof(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    base: [i32; 3],
) -> Option<([i32; 3], [i32; 3], u8)> {
    let cell = roof_cell(base);
    if blocked(stream, collisions, cell)
        || !air_id(super::terrain::identifier(stream, collisions, cell))
    {
        return None;
    }
    SIDES
        .map(|([dx, dz], face)| ([dx, 0, dz], face))
        .into_iter()
        .chain(std::iter::once(([0, 1, 0], 0)))
        .map(|(d, face)| ([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]], face))
        .find(|(against, _)| support(stream, collisions, *against))
        .map(|(against, face)| (cell, against, face))
}

fn constructed_id(id: Option<&str>) -> bool {
    id.is_some_and(super::terrain::is_constructed)
}

fn air_id(id: Option<&str>) -> bool {
    id == Some("minecraft:air")
}

impl Gear {
    /// Horizontal distance from the registered home anchor to `goal`.
    pub(super) fn distance_from_home(&self, goal: [f32; 3]) -> Option<f32> {
        self.home_center()
            .map(|center| (goal[0] - center[0]).hypot(goal[2] - center[2]))
    }

    /// Whether the world is daylight, including the last two minutes before
    /// dusk where `dark` is set to keep the player from starting new trips.
    pub(super) fn daylight(&self) -> bool {
        !self.dark || self.dusk_near
    }

    /// How far a supply trip may range from home, from the real
    /// limits: the daylight left to walk out and back before dusk
    /// (the day runs about 9.1 minutes), at the speeds the home route
    /// itself plans with (about 4 m/s out, 2 m/s back), less a minute
    /// of reserve. Chunk loading binds first in practice: targets
    /// only exist in loaded chunks. The old fixed 40 m and 90 m radii
    /// were arbitrary, so they are gone; at night the local bound
    /// still applies because there is no supply trip to range on.
    pub(super) fn supply_trip_radius(&self) -> f32 {
        if self.dark && !self.dusk_near {
            return DAY_HOME_RADIUS;
        }
        let Some(left) = self.seconds_until_dusk else {
            return MATERIAL_TRIP_RADIUS;
        };
        let budget = (left - 60.).max(0.);
        (budget * 4. / 3.).clamp(DAY_HOME_RADIUS, 1024.)
    }

    /// Whether `goal` stays inside the daylight work radius around home.
    /// Without a registered home no bound applies.
    pub(super) fn within_day_home_radius(&self, goal: [f32; 3]) -> bool {
        self.distance_from_home(goal)
            .is_none_or(|dist| dist <= self.supply_trip_radius())
    }

    /// Whether a goal sits inside the wider daylight material-trip radius.
    pub(super) fn within_material_radius(&self, goal: [f32; 3]) -> bool {
        self.distance_from_home(goal)
            .is_none_or(|dist| dist <= self.supply_trip_radius())
    }

    /// Like `outside_day_home_radius` for a wider material trip.
    pub(super) fn outside_material_radius(
        &self,
        feet: [f32; 3],
        goal: Option<[f32; 3]>,
    ) -> bool {
        self.home_center().is_some_and(|center| {
            let foot_dist = (feet[0] - center[0]).hypot(feet[2] - center[2]);
            match goal {
                Some(goal) => {
                    let goal_dist = (goal[0] - center[0]).hypot(goal[2] - center[2]);
                    goal_dist > self.supply_trip_radius() && goal_dist >= foot_dist - 1.
                }
                None => foot_dist > self.supply_trip_radius(),
            }
        })
    }

    /// Whether a daylight position or goal has crossed the home radius.
    /// A trip that heads inward toward home stays allowed even when the
    /// player is already outside the radius.
    pub(super) fn outside_day_home_radius(&self, feet: [f32; 3], goal: Option<[f32; 3]>) -> bool {
        self.home_center().is_some_and(|center| {
            let foot_dist = (feet[0] - center[0]).hypot(feet[2] - center[2]);
            match goal {
                Some(goal) => {
                    let goal_dist = (goal[0] - center[0]).hypot(goal[2] - center[2]);
                    goal_dist > DAY_HOME_RADIUS && goal_dist >= foot_dist - 1.
                }
                None => foot_dist > DAY_HOME_RADIUS,
            }
        })
    }

    /// Whether the built structure was adopted as home this session.
    pub(in crate::play) fn home_adopted_now(&self) -> bool {
        self.home_adopted && !self.home_revoked
    }

    /// True when `self.shelter` is either an unrevoked adopted house or a
    /// self-built hillside shelter (never a revoked adopted house).
    pub(super) fn has_own_home(&self) -> bool {
        self.shelter.is_some() && (self.home_adopted_now() || !self.home_adopted)
    }

    /// True when our current shelter is ready to return to and shelter inside
    /// (adopted house or a dug-out/doored self-built hillside shelter).
    pub(super) fn home_ready_for_return(&self) -> bool {
        self.home_adopted_now() || (self.has_own_home() && self.shelter_habitable)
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

    /// Whether `cell` holds a block this player placed around itself at home.
    pub(super) fn own_home_wall(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        cell: [i32; 3],
    ) -> bool {
        self.has_own_home()
            && self.at_home(cell.map(|v| v as f32 + 0.5))
            && self
                .own_plugs
                .iter()
                .any(|(dim, own)| *dim == stream.current_dimension() && *own == cell)
            && super::terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                super::escape::is_own_plug_block(id) || id == "minecraft:grass_block"
            })
    }

    /// Walls the player in for the night with its own dirt or cobblestone. The
    /// house has more openings than the player can close, so mobs walk in; two
    /// blocks on each side of the feet keep them off, and one overhead stops
    /// what comes from above. Returns true while it needs the tick. Breaks
    /// nothing.
    pub(super) fn wall_in_for_night(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        trip: Duration,
        now: Duration,
    ) -> bool {
        let carried: usize = items(player)
            .filter(|(_, id, _)| super::escape::is_own_plug_block(id))
            .map(|(_, _, count)| count as usize)
            .sum();
        let kept = self.night_walls.filter(|walls| {
            walls.trip == trip
                && (walls.stand.is_some() || now.saturating_sub(walls.began) < REPLAN_AFTER)
        });
        let walls = kept.unwrap_or_else(|| {
            let stand = self.night_stand(stream, collisions, feet, carried, now);
            tracing::info!(?stand, ?feet, carried, "Night walls planned");
            NightWalls { trip, began: now, stand }
        });
        self.night_walls = Some(walls);
        // The sides come first; the player is safe enough without a roof.
        let roof = self
            .walled_in
            .then(|| next_roof(stream, collisions, cell_of(feet)))
            .flatten();
        let Some(stand) = walls.stand.filter(|_| !self.walled_in || roof.is_some()) else {
            return false;
        };
        let late = now.saturating_sub(walls.began) > WALLING_LIMIT;
        if self.walled_in && (late || cell_of(feet) != stand) {
            return false;
        }
        if late {
            self.give_up_night_stand(stand, trip, now, "too_slow");
            return false;
        }
        let center = [stand[0] as f32 + 0.5, stand[1] as f32, stand[2] as f32 + 0.5];
        if cell_of(feet) != stand {
            // Standing under the spot, on the floor below it.
            let below = (feet[0] - center[0]).hypot(feet[2] - center[2]) <= STAND_RADIUS
                && feet[1] < center[1] - 0.6;
            if below
                || !self.bed_walk_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    center,
                    STAND_RADIUS,
                    now,
                    "Pathfind: walking to the night spot",
                )
            {
                self.give_up_night_stand(stand, trip, now, "unreachable");
                return false;
            }
            return true;
        }
        self.clear_pathfind_flags();
        if (feet[0] - center[0]).abs().max((feet[2] - center[2]).abs()) > CENTERED {
            self.goal = Some(center);
            self.note(NIGHT_WALL);
            return true;
        }
        let Some((cell, support, face)) =
            next_wall(stream, collisions, stand).or(roof)
        else {
            return false;
        };
        let Some(slot) = items(player)
            .find(|(_, id, count)| *count > 0 && super::escape::is_own_plug_block(id))
            .map(|(slot, _, _)| slot)
        else {
            return false;
        };
        self.note(NIGHT_WALL);
        if equip(player, slot, stream.local_player_runtime_id()) {
            super::close(player);
            self.use_block = Some((support, true));
            self.use_face = Some(face);
            let own = (stream.current_dimension(), cell);
            if !self.own_plugs.contains(&own) {
                self.own_plugs.push(own);
                self.events
                    .push(json!({"kind": "night_wall_placing", "position": cell}));
            }
        }
        true
    }

    /// The cell in the house that takes the least work to close: few open sides
    /// and a short walk.
    fn night_stand(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        carried: usize,
        now: Duration,
    ) -> Option<[i32; 3]> {
        let home = cell_of(self.home_center()?);
        let base = cell_of(feet);
        let mut best: Option<(i32, [i32; 3])> = None;
        for dx in -STAND_SEARCH..=STAND_SEARCH {
            for dz in -STAND_SEARCH..=STAND_SEARCH {
                for dy in -1..=1 {
                    let cell = [home[0] + dx, home[1] + dy, home[2] + dz];
                    if self.rejected.iter().any(|(p, until)| *p == cell && *until > now) {
                        continue;
                    }
                    let Some(needed) =
                        walls_needed(stream, collisions, cell).filter(|n| *n <= carried)
                    else {
                        continue;
                    };
                    let walk: i32 = (0..3).map(|i| (cell[i] - base[i]).abs()).sum();
                    // Prefer a spot under cover, or one that can get a roof.
                    let above = if blocked(stream, collisions, roof_cell(cell)) {
                        0
                    } else if next_roof(stream, collisions, cell).is_some() {
                        2
                    } else {
                        6
                    };
                    let cost = needed as i32 * 2 + walk + above;
                    if best.is_none_or(|(least, _)| cost < least) {
                        best = Some((cost, cell));
                    }
                }
            }
        }
        best.map(|(_, cell)| cell)
    }

    /// Sets a night spot aside, so the next plan takes another one.
    fn give_up_night_stand(
        &mut self,
        stand: [i32; 3],
        trip: Duration,
        now: Duration,
        reason: &str,
    ) {
        tracing::info!(?stand, reason, "Night walls given up at this spot");
        self.rejected.push((stand, now + Duration::from_secs(120)));
        self.night_walls = Some(NightWalls { trip, began: now, stand: None });
        self.clear_pathfind_flags();
    }

    /// Whether the running go_home choice is at work on its night walls.
    pub(super) fn walling(&self, trip: Duration) -> bool {
        self.night_walls
            .is_some_and(|walls| walls.trip == trip && walls.stand.is_some())
    }

    /// The walls the player placed around `feet` at home. The last one comes out
    /// first: the roof, then the sides.
    pub(super) fn own_walls_around(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Vec<[i32; 3]> {
        if !self.at_home(feet) {
            return Vec::new();
        }
        let base = cell_of(feet);
        side_cells(base)
            .into_iter()
            .map(|(cell, _)| cell)
            .chain(std::iter::once(roof_cell(base)))
            .filter(|cell| self.own_home_wall(stream, collisions, *cell))
            .collect()
    }

    /// Whether the player's own night walls still stand around it. Then this
    /// takes up the tool for the next one, and `tend_night_walls` digs it out. A
    /// route that runs on the same ticks digs its own block and changes the
    /// tool, and then neither block breaks.
    pub(super) fn clearing_own_walls(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
    ) -> bool {
        let Some(wall) = self.own_walls_around(stream, collisions, feet).pop() else {
            return false;
        };
        super::close(player);
        self.clear_pathfind_flags();
        self.goal = None;
        if !self.fighting_armed
            && let Some(suffix) = super::terrain::identifier(stream, collisions, wall)
                .and_then(super::super::observer::pathfind::tool_suffix_for)
        {
            super::select_tool(player, suffix);
        }
        true
    }

    /// Notes whether the player is walled in at home, and takes its own walls
    /// down by day or when the brain chooses to leave. Only blocks the player
    /// placed itself come out.
    pub(in crate::play) fn tend_night_walls(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) {
        self.walled_in = false;
        if !self.has_own_home() || !self.at_home(feet) {
            return;
        }
        let base = cell_of(feet);
        let own = self.own_walls_around(stream, collisions, feet);
        if own.is_empty() {
            return;
        }
        self.walled_in = side_cells(base)
            .into_iter()
            .all(|(cell, _)| blocked(stream, collisions, cell));
        let staying = self.dark
            && self.active_decision.as_ref().is_none_or(|active| {
                matches!(active.choice.as_str(), "go_home" | "heal" | "rest" | "flee")
            });
        if staying || self.roof_work_active() {
            return;
        }
        // The roof and then the head height come out first.
        let Some(cell) = own.last().copied() else {
            return;
        };
        self.goal = None;
        self.use_block = None;
        self.use_face = None;
        self.pathfind_close = false;
        self.pathfind_natural_cut = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.mine = Some(cell);
        self.mine_exact = true;
        self.bed_state.wait_for_walls();
        self.note("Taking our own night walls down");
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
        if !self.home_adopted {
            self.pursue(
                super::strategy::Objective::Escape,
                "Hostile at our own home; retreat and return",
            );
            let record = json!({
                "kind": "home_revoked_ignored_own_build",
                "sender": claim.sender,
                "source": match claim.source {
                    HomeClaimSource::Chat => "chat",
                    HomeClaimSource::Attack => "attack",
                },
                "text": claim.text,
                "claim_id": claim.claim_id,
                "position": feet,
                "session_seconds": now.as_secs_f64(),
            });
            self.home_bed_diagnostic(
                "home_revoked_ignored_own_build",
                json!(self.shelter.as_ref().map(|s| s.center())),
                json!(self.shelter.as_ref().map(|s| s.center())),
                "own_build_keep_home",
                Some(feet),
                now,
            );
            self.events.push(record.clone());
            return record;
        }
        self.home_bed_diagnostic(
            "home_revoked",
            json!(self.shelter.as_ref().map(|s| s.center())),
            Value::Null,
            match claim.source {
                HomeClaimSource::Chat => "adopted_home_chat_claim",
                HomeClaimSource::Attack => "adopted_home_attack",
            },
            Some(feet),
            now,
        );
        self.home_revoked = true;
        self.home_adopted = false;
        self.shelter = None;
        self.shelter_habitable = false;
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
