//! Free floor spots in the adopted house for the player's own fixtures.
//!
//! The spots come from the blocks seen in the house now. Nothing is broken to
//! make room, and no spot closes a way through the house.
use super::super::crafting::table::{
    cell_center, horizontal_dist, is_interactive_ground, overlaps_player, replaceable_for_table,
    stand_near_table,
};
use super::super::{Gear, door, terrain};
use super::{SIDES, air_id, blocked, cell_of, constructed_id, support};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use std::time::Duration;

/// How far from the middle of the house a fixture may stand.
const FIXTURE_REACH: f32 = 12.5;
/// How far away a wall of the same room may be.
const ROOM_REACH: i32 = 10;
/// A cell with walls on this many sides is inside a room.
const ROOM_SIDES: usize = 3;
/// How far from the crafting table its neighbour may stand.
const TABLE_REACH: i32 = 2;
/// The cells around one cell, in order, so that neighbours in the list touch.
const RING: [[i32; 2]; 8] = [
    [1, 0], [1, 1], [0, 1], [-1, 1], [-1, 0], [-1, -1], [0, -1], [1, -1],
];

/// A free cell for a fixture, the block under it to click on top, and where to
/// stand for that click.
#[derive(Clone, Copy, Debug)]
pub(in crate::play::gear) struct FixtureSpot {
    pub cell: [i32; 3],
    pub ground: [i32; 3],
    pub stand: [f32; 3],
}

/// Two different free spots, each absent when the house has none.
#[derive(Clone, Copy, Debug, Default)]
pub(in crate::play::gear) struct FixtureSpots {
    /// On the floor against an inside wall, for the storage chest.
    pub against_wall: Option<FixtureSpot>,
    /// Next to the player's own crafting table, for a furnace.
    pub beside_table: Option<FixtureSpot>,
}

fn near(a: [i32; 3], b: [i32; 3], reach: i32) -> bool {
    (0..3).all(|i| (a[i] - b[i]).abs() <= reach)
}

fn holds_items(id: &str) -> bool {
    id.contains("chest") || id.contains("barrel") || id.contains("shulker")
}

impl Gear {
    /// Free spots in the adopted house for the player's own fixtures. Both are
    /// absent when the player has no house or is not at it.
    pub(in crate::play::gear) fn home_fixture_spots(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> FixtureSpots {
        if !self.home_adopted_now() {
            let Some(site) = self.shelter.as_ref().filter(|s| {
                s.dimension == stream.current_dimension()
                    && !s.cavity.is_empty()
                    && self.at_home(feet)
            }) else {
                return FixtureSpots::default();
            };
            let table = self.known_crafting_table(stream, collisions, feet, None, now);
            let mouth = site.mouth;
            let vestibule = site.cell(1, 0, 0);
            let inside = site.cell(2, 0, 0);
            let cavity = site.cavity.clone();
            let mut wall: Option<(f32, FixtureSpot)> = None;
            let mut beside: Option<(f32, FixtureSpot)> = None;
            let (chest_spot, furnace_spot, reserved) = self.blueprint_fixture_spots();
            for cell in &cavity {
                let cell = *cell;
                if cell[1] != mouth[1]
                    || cell == mouth
                    || cell == vestibule
                    || !self.fixture_fits(stream, collisions, cell, now)
                    || self.touches_storage(stream, collisions, cell)
                {
                    continue;
                }
                let solid_walls = SIDES
                    .iter()
                    .filter(|([dx, dz], _)| {
                        let low = [cell[0] + dx, cell[1], cell[2] + dz];
                        let high = [cell[0] + dx, cell[1] + 1, cell[2] + dz];
                        support(stream, collisions, low)
                            && [low, high].into_iter().all(|p| {
                                terrain::identifier(stream, collisions, p).is_some_and(|id| {
                                    terrain::is_constructed(id) || terrain::natural_solid(id)
                                })
                            })
                    })
                    .count();
                let Some(spot) = room0_spot_at(
                    stream, collisions, mouth, vestibule, inside, &cavity, cell, feet,
                ) else {
                    continue;
                };
                let mouth_dist = horizontal_dist(cell_center(cell), cell_center(mouth));
                // The blueprint's alcove first, its other reserved cells last.
                let bias = |own: Option<[i32; 3]>| {
                    if own == Some(cell) {
                        -1000.
                    } else if reserved.contains(&cell) {
                        1000.
                    } else {
                        0.
                    }
                };
                let wall_cost = -2. * solid_walls as f32 - mouth_dist * 0.5 + bias(chest_spot);
                if (solid_walls > 0 || chest_spot == Some(cell))
                    && wall.is_none_or(|(least, _)| wall_cost < least)
                {
                    wall = Some((wall_cost, spot));
                }
                if let Some(table) = table
                    && (near(table, cell, TABLE_REACH) || furnace_spot == Some(cell))
                {
                    let cost = horizontal_dist(cell_center(cell), cell_center(table)) + bias(furnace_spot);
                    if beside.is_none_or(|(least, _)| cost < least) {
                        beside = Some((cost, spot));
                    }
                }
            }
            return FixtureSpots {
                against_wall: wall.map(|(_, s)| s),
                beside_table: beside.map(|(_, s)| s),
            };
        }
        let Some(home) = self
            .home_center()
            .filter(|_| self.home_adopted_now() && self.at_home(feet))
        else {
            return FixtureSpots::default();
        };
        let table = self.known_crafting_table(stream, collisions, feet, None, now);
        let middle = cell_of(home);
        let reach = FIXTURE_REACH as i32;
        let mut wall: Option<(f32, FixtureSpot)> = None;
        for dy in -2..=2 {
            for dx in -reach..=reach {
                for dz in -reach..=reach {
                    let cell = [middle[0] + dx, middle[1] + dy, middle[2] + dz];
                    if horizontal_dist(cell_center(cell), home) > FIXTURE_REACH
                        || !self.fixture_fits(stream, collisions, cell, now)
                    {
                        continue;
                    }
                    let walls = self.walls_beside(stream, collisions, cell);
                    if walls == 0
                        || self.touches_storage(stream, collisions, cell)
                        || !self.inside_room(stream, collisions, cell)
                    {
                        continue;
                    }
                    let anchor = table.map_or(home, cell_center);
                    let cost = horizontal_dist(cell_center(cell), anchor) - 2. * walls as f32;
                    if wall.is_none_or(|(least, _)| cost < least)
                        && let Some(spot) = spot_at(stream, collisions, cell, feet)
                    {
                        wall = Some((cost, spot));
                    }
                }
            }
        }
        let against_wall = wall.map(|(_, spot)| spot);
        let beside_table = table.and_then(|table| {
            let mut best: Option<(f32, FixtureSpot)> = None;
            for dy in -1..=1 {
                for dx in -TABLE_REACH..=TABLE_REACH {
                    for dz in -TABLE_REACH..=TABLE_REACH {
                        let cell = [table[0] + dx, table[1] + dy, table[2] + dz];
                        if against_wall.is_some_and(|spot| near(spot.cell, cell, 1))
                            || !self.fixture_fits(stream, collisions, cell, now)
                        {
                            continue;
                        }
                        let cost = horizontal_dist(cell_center(cell), cell_center(table))
                            + dy.abs() as f32;
                        if best.is_some_and(|(least, _)| cost >= least) {
                            continue;
                        }
                        // The place to stand at the table stays free.
                        let table_stand =
                            stand_near_table(stream, collisions, table, cell_center(table));
                        if table_stand.is_some_and(|stand| cell_of(stand) == cell) {
                            continue;
                        }
                        if let Some(spot) = spot_at(stream, collisions, cell, feet) {
                            best = Some((cost, spot));
                        }
                    }
                }
            }
            best.map(|(_, spot)| spot)
        });
        FixtureSpots { against_wall, beside_table }
    }

    /// Whether a fixture can stand in `cell`: free, on a full floor block of the
    /// house, clear of the bed, the doorway and doors, and not in a passage.
    pub(in crate::play::gear) fn fixture_fits(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        cell: [i32; 3],
        now: Duration,
    ) -> bool {
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let [x, y, z] = cell;
        let ground = [x, y - 1, z];
        let in_shelter_cavity = self
            .shelter
            .as_ref()
            .is_some_and(|s| s.dimension == stream.current_dimension() && s.cavity.contains(&cell));
        let ground_ok = if in_shelter_cavity {
            id(ground).is_some_and(|b| terrain::is_constructed(b) || terrain::natural_solid(b))
        } else {
            constructed_id(id(ground))
        };
        // A chest does not open under a solid block.
        if !air_id(id([x, y + 1, z]))
            || !ground_ok
            || id(ground).is_none_or(is_interactive_ground)
            || self.own_home_wall(stream, collisions, ground)
            || self.rejected.iter().any(|(p, until)| *p == cell && *until > now)
            || (in_shelter_cavity && self.blocks_home_entry(stream, collisions, &[cell]))
        {
            return false;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        if !replaceable_for_table(stream, collisions, &world, cell)
            || !support(stream, collisions, ground)
        {
            return false;
        }
        // Room 0 of a self-built shelter is two cells deep and one wide, so
        // its back floor cell is always within one cell of the mouth and in
        // the passage line. It is the only floor a chest can stand on there,
        // so the doorway and passage checks below do not apply to it.
        let room_back = self.shelter.as_ref().is_some_and(|site| {
            let (depth, height, across) = site.local_coords(cell);
            site.dimension == stream.current_dimension()
                && depth >= 1
                && height == 0
                && across == 0
                && site.cavity.contains(&cell)
                && !site.cavity.contains(&site.cell(depth + 1, height, across))
        });
        let doorway = self.home_entrance.map(cell_of);
        let mouth = self.shelter.as_ref().map(|site| site.mouth);
        if !room_back
            && [doorway, mouth].into_iter().flatten().any(|p| near(p, cell, 1))
        {
            return false;
        }
        // The cells around the bed are where the player stands to use it.
        if self.camp.bed_cell().is_some_and(|bed| {
            self.owned_bed_halves(stream, collisions, bed)
                .iter()
                .any(|half| near(*half, cell, 1))
        }) {
            return false;
        }
        if !room_back && RING.iter().any(|[dx, dz]| id([x + dx, y, z + dz]).is_some_and(door)) {
            return false;
        }
        if room_back {
            return true;
        }
        // Open cells around it that touch each other still connect once it is
        // full. Two separate groups mean that it stands in a passage.
        let open = RING.map(|[dx, dz]| !blocked(stream, collisions, [x + dx, y, z + dz]));
        let groups = (0..RING.len())
            .filter(|&i| open[i] && !open[(i + RING.len() - 1) % RING.len()])
            .count();
        groups == 1 || open.iter().all(|free| *free)
    }

    /// How many sides of `cell` have a house wall two blocks high.
    fn walls_beside(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        [x, y, z]: [i32; 3],
    ) -> usize {
        SIDES
            .iter()
            .filter(|([dx, dz], _)| {
                let low = [x + dx, y, z + dz];
                let high = [x + dx, y + 1, z + dz];
                support(stream, collisions, low)
                    && [low, high].into_iter().all(|p| {
                        constructed_id(terrain::identifier(stream, collisions, p))
                            && !self.own_home_wall(stream, collisions, p)
                    })
            })
            .count()
    }

    /// Whether house walls stand around `cell` on most sides.
    fn inside_room(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        [x, y, z]: [i32; 3],
    ) -> bool {
        SIDES
            .iter()
            .filter(|([dx, dz], _)| {
                (1..=ROOM_REACH).any(|n| {
                    (0..=1).any(|up| {
                        let p = [x + dx * n, y + up, z + dz * n];
                        constructed_id(terrain::identifier(stream, collisions, p))
                            && !self.own_home_wall(stream, collisions, p)
                    })
                })
            })
            .count()
            >= ROOM_SIDES
    }

    /// Whether another container touches `cell`. Two chests side by side join
    /// into one, and the one already there may belong to somebody else.
    fn touches_storage(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        [x, y, z]: [i32; 3],
    ) -> bool {
        RING.iter().any(|[dx, dz]| {
            terrain::identifier(stream, collisions, [x + dx, y, z + dz]).is_some_and(holds_items)
        })
    }
}

fn spot_at(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
    feet: [f32; 3],
) -> Option<FixtureSpot> {
    Some(FixtureSpot {
        cell,
        ground: [cell[0], cell[1] - 1, cell[2]],
        stand: terrain::stand_beside(stream, collisions, cell, feet)?,
    })
}

/// Floor-level indoor stand inside a self-built room 0 (`y == mouth[1]`) with
/// line of sight to the top face of `ground`, avoiding `y + 1` ledges or stands
/// outside the shelter walls.
#[allow(clippy::too_many_arguments)]
fn room0_spot_at(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    mouth: [i32; 3],
    vestibule: [i32; 3],
    inside: [i32; 3],
    cavity: &[[i32; 3]],
    cell: [i32; 3],
    feet: [f32; 3],
) -> Option<FixtureSpot> {
    let floor_y = mouth[1];
    if cell[1] != floor_y {
        return None;
    }
    let ground = [cell[0], cell[1] - 1, cell[2]];
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let mut best: Option<([f32; 3], f32)> = None;
    for cand in cavity.iter().copied().chain([vestibule, inside]) {
        if cand[1] != floor_y || cand == cell || cand == mouth {
            continue;
        }
        let cx = cand[0] as f32 + 0.5;
        let cz = cand[2] as f32 + 0.5;
        let Some(stand) = super::super::super::observer::navigation::standing(
            &world,
            cx,
            cz,
            floor_y as f32,
        ) else {
            continue;
        };
        if (stand[1] - floor_y as f32).abs() > 0.35
            || overlaps_player(stand, cell)
            || !Gear::sees_top(stream, collisions, ground, stand).0
        {
            continue;
        }
        let gap = (stand[0] - (cell[0] as f32 + 0.5)).hypot(stand[2] - (cell[2] as f32 + 0.5));
        if !(0.9..=3.8).contains(&gap) {
            continue;
        }
        let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2]) + (gap - 1.6).abs();
        if best.is_none_or(|(_, b)| cost < b) {
            best = Some((stand, cost));
        }
    }
    best.map(|(stand, _)| FixtureSpot {
        cell,
        ground,
        stand,
    })
}
