//! A small hillside refuge uses native mining and door placement.
use super::crafting::table::horizontal_dist;
use super::super::observer::navigation;
use super::{
    Gear, count, door, equip, items, menu::ActiveDecision, menu::inventory_snapshot,
    menu::timeout_for, planks, select_tool, terrain,
};
use chunk_pipeline::WorldStream;
use sim::CollisionWorld;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

mod door_restore;
mod excavation;
mod expedition;
mod inside_fill;
mod landing_fill;
mod night_work;
mod passage;
mod pocket_exit;
mod shell;
pub(super) use door_restore::DoorRestore;
pub(super) use expedition::{Expedition, ExpeditionProgress};
pub(super) use pocket_exit::{ExitThreat, exit_hold_range, threat_holds_exit};
pub(super) use inside_fill::{InsideFill, InsideFillNeed};
pub(super) use landing_fill::{LandingFill, carries_landing_fill};
pub(super) use night_work::NightWork;
pub(super) use passage::{TableMove, TableMover};
use excavation::SITE_PATIENCE;

pub(super) const ROOM_DEPTH: i32 = 2;
/// Patch attempts on a holed refuge shell before giving the refuge up.
const SHELL_REPAIR_TRIES: u8 = 12;
/// Least time between two patch attempts on the same shell.
const SHELL_REPAIR_SPACING: Duration = Duration::from_secs(15);
/// Horizontal distance from the shelter approach within which a shell
/// repair attempt may start.
const SHELL_REPAIR_REACH: f32 = 6.0;
/// Maximum horizontal distance from the respawn/monument living area before
/// an unexpanded (`camp.rooms == 0`) self-built refuge is released to
/// re-anchor closer to where the player already lives.
const MAX_UNEXPANDED_REFUGE_ANCHOR_DIST: f32 = 80.0;
/// Distance from `living_area_anchor` within which `build_shelter` searches
/// for a new hillside refuge instead of walking closer first.
const LIVING_AREA_APPROACH_DIST: f32 = 36.0;
/// Horizontal search radius around `living_area_anchor` when picking a new
/// hillside refuge near our respawn bed and monument.
const LIVING_AREA_SEARCH_RADIUS: i32 = 36;
/// Status while walking straight in through the open door.
pub(super) const ENTERING: &str = "Stepping through the open shelter doorway";

#[derive(Clone)]
pub(super) struct Shelter {
    pub dimension: i32,
    /// A confirmed home stays ours even if the entrance is destroyed.
    pub(super) established: bool,
    pub(super) mouth: [i32; 3],
    pub(super) cavity: Vec<[i32; 3]>,
    pub(super) rooms_planned: usize,
    pub(super) exit: Option<([i32; 3], [i32; 3])>,
    inward: [i32; 2],
    last_block: Option<[i32; 3]>,
    /// When excavation last ran, and how long it has run without progress.
    /// Time spent on other work does not count against the site.
    worked_at: Duration,
    fruitless: Duration,
    nearest: f32,
}

fn soil(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt" | "minecraft:grass_block" | "minecraft:grass" | "minecraft:coarse_dirt"
    )
}

impl Shelter {
    pub(super) fn loaded(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.dimension == stream.current_dimension()
            && (0..=3).all(|d| {
                (-1..=1).all(|a| {
                    (-1..=2).all(|h| {
                        terrain::identifier(stream, collisions, self.cell(d, h, a)).is_some()
                    })
                })
            })
    }

    pub(super) fn room_clear(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        (0..ROOM_DEPTH).all(|d| {
            (0..2).all(|h| {
                let id = terrain::identifier(stream, collisions, self.cell(d, h, 0));
                id == Some("minecraft:air") || (d == 0 && id.is_some_and(door))
            })
        }) && self.passage_clear(stream, collisions)
    }
    pub fn resume(&mut self) {
        self.last_block = None;
    }

    pub(super) fn cell(&self, depth: i32, height: i32, across: i32) -> [i32; 3] {
        [
            self.mouth[0] + depth * self.inward[0] - across * self.inward[1],
            self.mouth[1] + height,
            self.mouth[2] + depth * self.inward[1] + across * self.inward[0],
        ]
    }

    pub(in crate::play) fn center(&self) -> [f32; 3] {
        let p = self.cell(ROOM_DEPTH - 1, 0, 0);
        [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5]
    }

    /// True when the bot stands in the pit below the entrance landing:
    /// close horizontally, but more than a step beneath it, so walking
    /// cannot finish the approach and the fixed climb must dig.
    pub(super) fn below_entrance(&self, feet: [f32; 3]) -> bool {
        let approach = self.cell(-1, 0, 0);
        (feet[0] - (approach[0] as f32 + 0.5)).hypot(feet[2] - (approach[2] as f32 + 0.5)) <= 6.
            && approach[1] as f32 - feet[1] > 1.6
    }

    /// Doorway, entry and planned room cells: the space the shell encloses.
    fn interior(&self) -> impl Iterator<Item = [i32; 3]> + '_ {
        (0..ROOM_DEPTH)
            .flat_map(|depth| (0..2).map(move |height| (depth, height)))
            .map(move |(depth, height)| self.cell(depth, height, 0))
            .chain(self.cavity.iter().copied())
    }

    /// Doorstep and landing corridor outside the home mouth, ordered top-down
    /// so stacked blockers clear from head to feet.
    pub(super) fn approach_cells(&self) -> [[i32; 3]; 4] {
        [
            self.cell(-1, 1, 0),
            self.cell(-1, 0, 0),
            self.cell(-2, 1, 0),
            self.cell(-2, 0, 0),
        ]
    }

    /// Approach cells pathfind must never pillar or place blocks onto: the two
    /// landing columns and the cell above the doorstep head.
    pub(super) fn protected_approach_cells(&self) -> [[i32; 3]; 5] {
        [
            self.cell(-1, 0, 0),
            self.cell(-1, 1, 0),
            self.cell(-1, 2, 0),
            self.cell(-2, 0, 0),
            self.cell(-2, 1, 0),
        ]
    }

    /// Cells a travel route must not cut or place onto: the interior, the
    /// surrounding shell, the floor under the approach, and the approach
    /// corridor itself.
    pub(super) fn shell_cells(&self) -> Vec<[i32; 3]> {
        let mut cells: Vec<_> = self
            .interior()
            .flat_map(|p| {
                (-1..=1).flat_map(move |x| {
                    (-1..=1)
                        .flat_map(move |y| (-1..=1).map(move |z| [p[0] + x, p[1] + y, p[2] + z]))
                })
            })
            .filter(|p| self.local_coords(*p).0 >= 0)
            .chain([self.cell(-1, -1, 0), self.cell(-2, -1, 0)])
            .chain(self.protected_approach_cells())
            .collect();
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    /// Constructed blocks that now sit on this refuge's shell faces.
    /// Repair and lining place these, and the intact-shell check already
    /// counts them as solid. The digging guard has to treat them as ours.
    pub(in crate::play::gear) fn placed_shell_cells(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Vec<[i32; 3]> {
        let mut room: std::collections::HashSet<_> = self.cavity.iter().copied().collect();
        for d in 0..ROOM_DEPTH {
            for h in 0..2 {
                room.insert(self.cell(d, h, 0));
            }
        }
        let mut cells: Vec<_> = room
            .iter()
            .flat_map(|p| {
                [
                    [1, 0, 0],
                    [-1, 0, 0],
                    [0, 1, 0],
                    [0, -1, 0],
                    [0, 0, 1],
                    [0, 0, -1],
                ]
                .map(|v| [p[0] + v[0], p[1] + v[1], p[2] + v[2]])
            })
            .filter(|q| {
                !room.contains(q)
                    && terrain::identifier(stream, collisions, *q)
                        .is_some_and(terrain::is_constructed)
            })
            .collect();
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    /// True when the player is physically inside the shelter vestibule or planned interior cavity.
    pub(super) fn contains(&self, feet: [f32; 3]) -> bool {
        let center = self.center();
        if (feet[0] - center[0]).hypot(feet[2] - center[2]) < 0.9
            && (feet[1] - center[1]).abs() < 0.6
        {
            return true;
        }
        let cell = feet.map(|v| v.floor() as i32);
        self.cavity.iter().any(|&p| p == cell)
    }

    pub(super) fn closed_door(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.dimension == stream.current_dimension()
            && self.has_door(stream, collisions)
            && self.door_open(stream, collisions) == Some(false)
    }

    /// True when both doorway mouth cells are sealed with solid non-door blocks.
    pub(super) fn plugged_doorway(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        if self.dimension != stream.current_dimension() || self.has_door(stream, collisions) {
            return false;
        }
        let head = [self.mouth[0], self.mouth[1] + 1, self.mouth[2]];
        [self.mouth, head].into_iter().all(|cell| {
            terrain::identifier(stream, collisions, cell).is_some_and(|b| {
                !door(b) && (terrain::natural_solid(b) || terrain::is_constructed(b))
            })
        })
    }

    pub fn has_door(&self, stream: &WorldStream, collisions: &PhysicsCollisionRegistries) -> bool {
        terrain::identifier(stream, collisions, self.mouth).is_some_and(door)
    }

    /// True when the mouth door leaves the entry walkable, false when it blocks it.
    pub(super) fn door_open(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Option<bool> {
        self.neck_door_open(stream, collisions, self.mouth)
    }

    /// Judges a door in the entry neck by whether its panel stands across the neck.
    /// A door hung sideways to the neck blocks it while its state says open.
    pub(super) fn neck_door_open(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        p: [i32; 3],
    ) -> Option<bool> {
        let state = open_bit(stream, collisions, p)?;
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        // Walk the middle of the cell: full depth along the neck, body width across it.
        let half = self.inward.map(|v| if v == 0 { 0.25 } else { 0.49 });
        let [x, y, z] = p.map(f64::from);
        let walk = sim::Aabb {
            min: sim::Vec3::new(x + 0.5 - half[0], y + 0.1, z + 0.5 - half[1]),
            max: sim::Vec3::new(x + 0.5 + half[0], y + 1.7, z + 0.5 + half[1]),
        };
        // Unreadable collision data falls back to the door's own state.
        Some(
            sim::CollisionWorld::collision_boxes(&world, walk).map_or(state, |boxes| {
                !boxes.value.iter().any(|shape| walk.intersects(*shape))
            }),
        )
    }

    pub(super) fn intact_shell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        if !self.cavity.is_empty() {
            return self.safe_cavity(stream, collisions, &self.cavity);
        }
        for depth in 0..=3 {
            for across in -1..=1 {
                for height in -1..=2 {
                    if depth < 3 && across == 0 && (0..=1).contains(&height) {
                        continue;
                    }
                    if !terrain::identifier(stream, collisions, self.cell(depth, height, across))
                        .is_some_and(terrain::shelter_shell_solid)
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub(super) fn near_shell(&self, p: [i32; 3]) -> bool {
        self.cavity
            .iter()
            .chain(std::iter::once(&self.mouth))
            .any(|q| {
                (p[0] - q[0]).abs() <= 2 && (p[1] - q[1]).abs() <= 3 && (p[2] - q[2]).abs() <= 2
            })
    }

    /// Project world cell `p` back into `(depth, height, across)` coordinates relative to mouth.
    pub(super) fn local_coords(&self, p: [i32; 3]) -> (i32, i32, i32) {
        let dx = p[0] - self.mouth[0];
        let dy = p[1] - self.mouth[1];
        let dz = p[2] - self.mouth[2];
        let depth = dx * self.inward[0] + dz * self.inward[1];
        let across = -dx * self.inward[1] + dz * self.inward[0];
        (depth, dy, across)
    }

    /// Bounding `(d_min, d_max, a_min, a_max, max_height)` of the planned main chamber, if any.
    pub(super) fn room_bounds(&self) -> Option<(i32, i32, i32, i32, i32)> {
        let mut d_min = i32::MAX;
        let mut d_max = i32::MIN;
        let mut a_min = i32::MAX;
        let mut a_max = i32::MIN;
        let mut h_max = 0;
        let mut found = false;
        for &p in &self.cavity {
            let (d, h, a) = self.local_coords(p);
            if d >= 2 {
                // Only count cells inside the wider room (not the narrow entry neck if room starts deeper).
                d_min = d_min.min(d);
                d_max = d_max.max(d);
                a_min = a_min.min(a);
                a_max = a_max.max(a);
                h_max = h_max.max(h);
                found = true;
            }
        }
        if !found {
            return None;
        }
        // Refine d_min to where the room widens past the neck. A room grown
        // unevenly may reach its full width only further in.
        let wide_d_min = self
            .cavity
            .iter()
            .map(|&p| self.local_coords(p))
            .filter(|&(d, h, a)| d >= 2 && h == 0 && a != 0 && a_max > a_min)
            .map(|(d, _, _)| d)
            .min()
            .unwrap_or(d_min);
        Some((wide_d_min, d_max, a_min, a_max, h_max + 1))
    }

    /// Check whether this hillside mouth can accommodate at least a compact 3x3x2 sanctuary chamber.
    pub(super) fn has_expansion_room(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        for (d_start, d_end, a_half, h_end) in [(3, 5, 1, 3), (2, 4, 1, 2)] {
            for offset in [0, -1, 1] {
                let mut cells = Vec::new();
                for d in 2..d_start {
                    for h in 0..2 {
                        cells.push(self.cell(d, h, 0));
                    }
                }
                for d in d_start..=d_end {
                    for a in -a_half..=a_half {
                        for h in 0..h_end {
                            cells.push(self.cell(d, h, a + offset));
                        }
                    }
                }
                if self.safe_cavity(stream, collisions, &cells) {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn safe_cavity(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        extension: &[[i32; 3]],
    ) -> bool {
        let mut cavity: std::collections::HashSet<_> = extension.iter().copied().collect();
        for d in 0..ROOM_DEPTH {
            for h in 0..2 {
                cavity.insert(self.cell(d, h, 0));
            }
        }
        let mut openings = vec![self.cell(-1, 0, 0), self.cell(-1, 1, 0)];
        if let Some((_, outside)) = self.exit {
            openings.push(outside);
            openings.push([outside[0], outside[1] + 1, outside[2]]);
        }
        for p in &cavity {
            for v in [
                [1, 0, 0],
                [-1, 0, 0],
                [0, 1, 0],
                [0, -1, 0],
                [0, 0, 1],
                [0, 0, -1],
            ] {
                let q = [p[0] + v[0], p[1] + v[1], p[2] + v[2]];
                if cavity.contains(&q) || openings.contains(&q) {
                    continue;
                }
                if !terrain::identifier(stream, collisions, q)
                    .is_some_and(terrain::shelter_shell_solid)
                {
                    return false;
                }
            }
            let Some(id) = terrain::identifier(stream, collisions, *p) else {
                return false;
            };
            // Existing furnishings belong to already planned interior cells only.
            if !terrain::natural_solid(id)
                && id != "minecraft:air"
                && !door(id)
                && !self.cavity.contains(p)
            {
                return false;
            }
        }
        true
    }

    fn find(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        rejected: &[([i32; 3], Duration)],
    ) -> Option<Self> {
        Self::find_near(stream, collisions, feet, None, 20, now, rejected)
    }

    fn find_near(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        center: [f32; 3],
        monument: Option<[f32; 3]>,
        radius: i32,
        now: Duration,
        rejected: &[([i32; 3], Duration)],
    ) -> Option<Self> {
        let base = center.map(|v| v.floor() as i32);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let clock = std::time::Instant::now();
        let mut best = None;
        let mut best_score = f32::INFINITY;
        let mut shells = 0;
        let mut approaches = 0;
        let y_range = if radius > 20 { -6..=8 } else { -4..=4 };
        'search: for r in 1..=radius {
            for x in -r..=r {
                for z in -r..=r {
                    if x.abs().max(z.abs()) != r {
                        continue;
                    }
                    let budget = if radius > 20 {
                        Duration::from_millis(if best.is_some() { 8 } else { 16 })
                    } else {
                        Duration::from_millis(if best.is_some() { 4 } else { 8 })
                    };
                    if clock.elapsed() >= budget {
                        break 'search;
                    }
                    for y in y_range.clone() {
                        let mouth = [base[0] + x, base[1] + y, base[2] + z];
                        if rejected.iter().any(|(p, until)| {
                            *until > now
                                && (p[0] - mouth[0]).abs() <= 3
                                && (p[2] - mouth[2]).abs() <= 3
                        }) {
                            continue;
                        }
                        let monument_penalty = monument.map_or(0.0, |m| {
                            (mouth[0] as f32 - m[0]).hypot(mouth[2] as f32 - m[2]) * 4.0
                        });
                        let score = (x * x + z * z + 9 * y * y) as f32 + monument_penalty;
                        if score - 150.0 >= best_score
                            || !terrain::identifier(stream, collisions, mouth)
                                .is_some_and(terrain::natural_solid)
                        {
                            continue;
                        }
                        let near_actor = stream.authority().remote_actors().any(|a| {
                            let distance = (a.position[0] - mouth[0] as f32)
                                .hypot(a.position[2] - mouth[2] as f32);
                            distance < 12.
                                && (a.position[1] - mouth[1] as f32).abs() < 6.
                                && (super::super::observer::hostile(a)
                                    || matches!(a.kind, protocol::ActorKind::Player { .. }))
                        });
                        if near_actor {
                            continue;
                        }
                        for inward in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                            let site = Self {
                                dimension: stream.current_dimension(),
                                mouth,
                                inward,
                                established: false,
                                cavity: Vec::new(),
                                rooms_planned: 0,
                                exit: None,
                                last_block: None,
                                worked_at: now,
                                fruitless: Duration::ZERO,
                                nearest: f32::INFINITY,
                            };
                            // Keep shelters on sunlit surface hillsides instead of underground caves/ravines.
                            if mouth[1] < 58 {
                                continue;
                            }
                            let approach_cell = site.cell(-1, 1, 0);
                            let approach_sky = stream
                                .solved_light_at([
                                    approach_cell[0] as f32 + 0.5,
                                    approach_cell[1] as f32 + 0.5,
                                    approach_cell[2] as f32 + 0.5,
                                ])
                                .map_or(0, |(_, s)| s);
                            if approach_sky < 10 {
                                continue;
                            }
                            // Reject buried interior rock in 2 lookups before scanning all 36 shell blocks.
                            if terrain::identifier(stream, collisions, site.cell(-1, 0, 0))
                                != Some("minecraft:air")
                                || terrain::identifier(stream, collisions, site.cell(-1, 1, 0))
                                    != Some("minecraft:air")
                            {
                                continue;
                            }
                            if !site.intact_shell(stream, collisions) {
                                continue;
                            }
                            shells += 1;
                            let mut excavation = 0;
                            let tunnel = (0..ROOM_DEPTH).all(|d| {
                                (0..2).all(|h| {
                                    terrain::identifier(stream, collisions, site.cell(d, h, 0))
                                        .is_some_and(|id| {
                                            excavation += if id == "minecraft:air" {
                                                0
                                            } else if soil(id) {
                                                1
                                            } else {
                                                8
                                            };
                                            id == "minecraft:air" || terrain::natural_solid(id)
                                        })
                                })
                            });
                            let outer = site.cell(-2, 0, 0).map(|v| v as f32);
                            let inner = site.cell(-1, 0, 0).map(|v| v as f32);
                            let outer = [outer[0] + 0.5, outer[1], outer[2] + 0.5];
                            let inner = [inner[0] + 0.5, inner[1], inner[2] + 0.5];
                            let approach =
                                navigation::standing(&world, outer[0], outer[2], outer[1])
                                    .is_some_and(|p| (p[1] - outer[1]).abs() < 0.1)
                                    && navigation::passage(&world, outer, inner) == Some(false);
                            if !tunnel || !approach {
                                continue;
                            }
                            approaches += 1;
                            // Avoid excavation beside player-built structures, while allowing natural biomes.
                            let natural = (-3..=4).all(|d| {
                                (-3..=3).all(|a| {
                                    (-1..=4).all(|h| {
                                        terrain::identifier(stream, collisions, site.cell(d, h, a))
                                            .is_some_and(|id| !terrain::is_constructed(id))
                                    })
                                })
                            });
                            // Strongly prefer hillsides that can expand into a real sanctuary chamber
                            // and sit near surface level rather than deep underground pits.
                            let expandable_bonus = if site.has_expansion_room(stream, collisions) {
                                -120.0
                            } else {
                                0.0
                            };
                            let surface_bonus = if mouth[1] >= 60 { -30.0 } else { 0.0 };
                            let score =
                                score + excavation as f32 * 4. + expandable_bonus + surface_bonus;
                            if natural && score < best_score {
                                best_score = score;
                                best = Some(site);
                                break;
                            }
                        }
                    }
                }
            }
        }
        tracing::info!(
            shells,
            approaches,
            selected = best.is_some(),
            "Shelter site search"
        );
        best
    }
}

impl Gear {
    /// Where the player already lives: prefers our registered Overworld respawn
    /// bed, falling back to our started natural-ground monument anchor.
    pub(in crate::play) fn living_area_anchor(&self, dimension: i32) -> Option<[i32; 3]> {
        if dimension == 0
            && self.camp.bed_registered
            && let Some(bed) = self.camp.bed_cell()
        {
            return Some(bed);
        }
        self.camp
            .monument_anchor
            .filter(|a| a.dimension == dimension && !self.camp.monument_placements.is_empty())
            .map(|a| a.origin)
    }

    /// World position of `living_area_anchor` (respawn bed or started monument).
    pub(in crate::play) fn living_area_pos(&self, dimension: i32) -> Option<[f32; 3]> {
        self.living_area_anchor(dimension)
            .map(|a| [a[0] as f32 + 0.5, a[1] as f32, a[2] as f32 + 0.5])
    }

    /// True when a non-adopted refuge with no excavated Room 0 sits far from
    /// our registered bed or monument, so it should stay in `shelters` history
    /// only while home re-anchors near the living area.
    pub(in crate::play) fn is_far_unexpanded_refuge(
        &self,
        dimension: i32,
        mouth: [i32; 3],
        adopted: bool,
    ) -> bool {
        if adopted || self.camp.rooms > 0 {
            return false;
        }
        let Some(anchor) = self.living_area_anchor(dimension) else {
            return false;
        };
        let dist = ((mouth[0] - anchor[0]) as f32).hypot((mouth[2] - anchor[2]) as f32);
        dist > MAX_UNEXPANDED_REFUGE_ANCHOR_DIST
    }

    /// Releases an unexpanded (`camp.rooms == 0`) self-built refuge stranded far
    /// from our respawn bed / monument so `build_shelter` re-anchors near the
    /// living area while keeping the old refuge in `shelters` history only.
    pub(super) fn relocate_distant_unexpanded_refuge(&mut self, now: Duration) {
        let Some(site) = self.shelter.as_ref() else {
            return;
        };
        if site.established
            || self.expedition_holds_site()
            || !self.is_far_unexpanded_refuge(site.dimension, site.mouth, self.home_adopted)
        {
            return;
        }
        let mouth = site.mouth;
        let dimension = site.dimension;
        let anchor = self.living_area_anchor(dimension);
        self.events.push(serde_json::json!({
            "kind": "shelter_reanchored",
            "dimension": dimension,
            "previous_mouth": mouth,
            "anchor": anchor,
            "reason": "Unexpanded self-built refuge sits far from respawn bed and monument; re-anchoring near living area",
        }));
        self.rejected.push((mouth, now + Duration::from_secs(3600)));
        self.shelter = None;
        self.shelter_habitable = false;
        self.shelter_search = now;
        self.camp.rooms = 0;
        self.camp.blocked = None;
        self.camp.blocked_at = None;
    }

    /// Cells of the remembered refuge that route digging must leave alone.
    pub fn refuge_shell(&self, dimension: i32) -> Vec<[i32; 3]> {
        self.shelter
            .as_ref()
            .filter(|site| site.dimension == dimension)
            .map(Shelter::shell_cells)
            .unwrap_or_default()
    }

    /// Doorstep outside our refuge when the player stands inside it, regardless
    /// of where an outbound trip is headed.
    pub(super) fn doorstep_exit(&self, feet: [f32; 3]) -> Option<[f32; 3]> {
        let site = self.shelter.as_ref()?;
        let cell = feet.map(|v| v.floor() as i32);
        if !site.interior().any(|q| q == cell) {
            return None;
        }
        let step = site.cell(-1, 0, 0);
        Some([
            step[0] as f32 + 0.5 - 0.4 * site.inward[0] as f32,
            step[1] as f32,
            step[2] as f32 + 0.5 - 0.4 * site.inward[1] as f32,
        ])
    }

    /// Where to walk first from inside the refuge toward a goal outside it:
    /// the doorstep. Aiming at the goal itself missed the door unless the
    /// door happened to lie on the straight line.
    pub(super) fn doorstep_first(&self, feet: [f32; 3], goal: [f32; 3]) -> Option<[f32; 3]> {
        let site = self.shelter.as_ref()?;
        let within = |p: [f32; 3]| {
            let cell = p.map(|v| v.floor() as i32);
            site.interior().any(|q| q == cell)
        };
        let beside = |p: [f32; 3]| {
            let cell = p.map(|v| v.floor() as i32);
            site.shell_cells().binary_search(&cell).is_ok()
        };
        if !within(feet) || beside(goal) {
            return None;
        }
        let step = site.cell(-1, 0, 0);
        // The walker stops 0.7 blocks short; aim past the middle so that
        // stopping there is already outside the doorway.
        Some([
            step[0] as f32 + 0.5 - 0.4 * site.inward[0] as f32,
            step[1] as f32,
            step[2] as f32 + 0.5 - 0.4 * site.inward[1] as f32,
        ])
    }

    /// Standing in the cleared room of an intact own refuge, with or without
    /// its door. The mouth is the way out, never a cut through the shell.
    pub(super) fn in_own_refuge(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        self.shelter.as_ref().is_some_and(|site| {
            site.contains(feet)
                && site.room_clear(stream, collisions)
                && site.intact_shell(stream, collisions)
        })
    }

    pub(super) fn refuge_immediate(&self, feet: [f32; 3]) -> bool {
        self.shelter.as_ref().is_some_and(|site| {
            let center = site.center();
            (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 8.
                && (feet[1] - center[1]).abs() <= 2.
        })
    }

    pub(super) fn refuge_near(&self, feet: [f32; 3]) -> bool {
        self.shelter.as_ref().is_some_and(|site| {
            let center = site.center();
            (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 48.
                && (feet[1] - center[1]).abs() <= 14.
        })
    }

    /// Release bare underground legacy pits (Y < 58 with no placed camp fixtures)
    /// so surface sanctuaries are never blocked by deep ravine holes.
    pub(super) fn release_cramped_legacy_refuge(&mut self, _feet: [f32; 3], now: Duration) {
        if !self.camp.owned.is_empty() {
            return;
        }
        let Some(site) = self.shelter.as_ref() else {
            return;
        };
        let center = site.center();
        if !site.established && center[1] < 58.0 {
            let mouth = site.mouth;
            let dimension = site.dimension;
            self.events.push(serde_json::json!({
                "kind": "shelter_relocating",
                "dimension": dimension,
                "mouth": mouth,
                "reason": "Releasing bare underground legacy pit to build a sunlit surface sanctuary"
            }));
            self.rejected.push((mouth, now + Duration::from_secs(1800)));
            self.shelter = None;
            self.shelter_search = now;
            self.camp.rooms = 0;
            self.camp.blocked = None;
            self.camp.blocked_at = None;
        }
    }

    /// The remembered home is loaded here and its shell has a hole.
    pub(super) fn home_holed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        let loaded = self.shelter.as_ref().is_some_and(|s| {
            s.dimension == stream.current_dimension() && s.loaded(stream, collisions)
        });
        if !loaded {
            return false;
        }
        let holed = self
            .shelter
            .as_ref()
            .is_some_and(|s| !s.intact_shell(stream, collisions));
        self.home_last_holed = holed;
        holed
    }

    /// A holed home, or one whose terrain is not loaded but whose last
    /// loaded check found a hole. A patched home is not remembered as holed.
    pub(super) fn home_holed_or_last(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.home_holed(stream, collisions)
            || (self.home_last_holed
                && self.shelter.as_ref().is_some_and(|s| {
                    s.dimension == stream.current_dimension() && !s.loaded(stream, collisions)
                }))
    }

    pub(super) fn can_secure_refuge(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
    ) -> bool {
        self.shelter.as_ref().is_some_and(|s| {
            s.dimension == stream.current_dimension()
                && s.intact_shell(stream, collisions)
                && s.room_clear(stream, collisions)
                && (s.has_door(stream, collisions) || items(player).any(|(_, id, _)| door(id)))
        })
    }

    /// Where a return trip should aim: the landing outside the door
    /// while the bot is outside, the centre once inside. Routing to
    /// the centre from the hill above the mouth left the bot digging
    /// around its own door under fire; the landing is the cell the
    /// door interaction actually starts from.
    pub(super) fn entry_destination(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        let site = self.shelter.as_ref()?;
        if site.has_door(stream, collisions) && !site.contains(feet) {
            let approach = site.cell(-1, 0, 0);
            Some([
                approach[0] as f32 + 0.5,
                approach[1] as f32,
                approach[2] as f32 + 0.5,
            ])
        } else {
            Some(site.center())
        }
    }

    pub(super) fn refuge_ready(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.shelter.as_ref().is_some_and(|s| {
            s.dimension == stream.current_dimension()
                && s.intact_shell(stream, collisions)
                && s.room_clear(stream, collisions)
                && s.has_door(stream, collisions)
        })
    }

    /// Run to the prepared refuge under fire. Returns true when this call
    /// handled the tick: fleeing *to* the door beats fleeing away from the
    /// mob, and this outranks terrain recovery, which otherwise digs escape
    /// passages inside bow range. The mouth can perch above the valley
    /// floor with no walkable ramp, so a blocked route digs a fixed
    /// recovery up to the refuge centre, as the calm return does.
    pub(super) fn run_home_under_fire(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
    ) -> bool {
        if !(self.refuge_ready(stream, collisions)
            && self.refuge_near(feet)
            && self.can_secure_refuge(stream, collisions, player))
        {
            return false;
        }
        self.pursue(
            super::strategy::Objective::SecureShelter,
            "Run to the prepared refuge under fire",
        );
        self.securing_refuge = true;
        self.refuge_return_until = now + Duration::from_secs(240);
        let fixed_dest = self.entry_destination(stream, collisions, feet);
        if (route_blocked || self.recovering())
            && self.recover_ground(
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                true,
                None,
                fixed_dest,
                None,
            )
        {
            return true;
        }
        self.build_shelter(stream, collisions, player, feet, now);
        true
    }
    pub(super) fn restore_shelter(&mut self, value: &serde_json::Value) {
        let (Ok(mouth), Ok(inward), Some(dimension)) = (
            serde_json::from_value::<[i32; 3]>(value["mouth"].clone()),
            serde_json::from_value::<[i32; 2]>(value["inward"].clone()),
            value["dimension"]
                .as_i64()
                .and_then(|d| i32::try_from(d).ok()),
        ) else {
            return;
        };
        if ![[1, 0], [-1, 0], [0, 1], [0, -1]].contains(&inward)
            || mouth.iter().any(|v| v.unsigned_abs() > 30_000_000)
        {
            return;
        }
        self.home_last_holed = false;
        if value["adopted"] == true && !self.home_revoked {
            self.home_adopted = true;
            if self.home_entrance.is_none() {
                self.home_entrance = Some([
                    mouth[0] as f32 + 0.5,
                    mouth[1] as f32,
                    mouth[2] as f32 + 0.5,
                ]);
            }
        }
        self.shelter_habitable = self.home_adopted
            || value["complete"] == true
            || value["door_present"] == true
            || (value["shell_verified"] == true
                && value["required_cells"]
                    .as_u64()
                    .is_some_and(|req| req > 0 && value["clear_cells"].as_u64() == Some(req)));
        self.shelter = Some(Shelter {
            established: value["established"] == true
                || value["door_present"] == true
                || value["complete"] == true,
            cavity: serde_json::from_value(value["cavity"].clone()).unwrap_or_default(),
            exit: serde_json::from_value(value["exit"].clone()).unwrap_or_default(),
            rooms_planned: value["rooms_planned"].as_u64().unwrap_or(0).min(3) as usize,
            dimension,
            mouth,
            inward,
            last_block: None,
            worked_at: Duration::ZERO,
            fruitless: Duration::ZERO,
            nearest: f32::INFINITY,
        });
    }

    pub fn site_snapshot(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> serde_json::Value {
        let Some(site) = &self.shelter else {
            return serde_json::Value::Null;
        };
        let current = site.dimension == stream.current_dimension();
        let cells: Vec<_> = (0..ROOM_DEPTH).flat_map(|d| (0..2).map(move |h| (d,h))).map(|(d,h)| {
            let p = site.cell(d,h,0);
            let id = current.then(|| terrain::identifier(stream,collisions,p)).flatten();
            serde_json::json!({"position":p,"block":id,"clear":id.map(|id| id == "minecraft:air" || (d==0 && door(id)))})
        }).collect();
        let clear = cells.iter().filter(|v| v["clear"] == true).count();
        let known = cells.iter().filter(|v| !v["block"].is_null()).count();
        let required = cells.len();
        let shell = current && site.intact_shell(stream, collisions);
        let has_door = current && site.has_door(stream, collisions);
        let open = if current {
            site.door_open(stream, collisions)
        } else {
            None
        };
        let mut snapshot = serde_json::json!({"key":super::super::progress::location(site.dimension,site.mouth),
            "dimension":site.dimension,"mouth":site.mouth,"inward":site.inward,
            "established":site.established || has_door,
            "cavity":site.cavity,"rooms_planned":site.rooms_planned,"exit":site.exit,
            "cells":cells,"clear_cells":clear,"required_cells":required,"known_cells":known,
            "shell_verified":shell,"door_present":has_door,"door_open":open,
            "adopted":self.home_adopted,
            "complete":known==required && clear==required && shell && has_door && open==Some(false)});
        if !self.home_adopted
            && let Some(plan) = night_work::drawn_blueprint(&self.camp.blueprint, site.mouth)
        {
            snapshot["blueprint"] = plan;
        }
        snapshot
    }

    pub(in crate::play::gear) fn home_shell_repair_if_due(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.repair.is_some()
            || self.dark
            || self.dusk_near
            || now < self.shell_repair_after
            || !self.at_home(feet)
            || self.active_decision.as_ref().is_some_and(|active| {
                matches!(
                    active.choice.as_str(),
                    "sleep_in_bed" | "rest" | "flee" | "fight"
                )
            })
        {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if site.dimension != stream.current_dimension() || !site.loaded(stream, collisions) {
            return false;
        }
        let holes = site.shell_holes(stream, collisions);
        let mouth = site.mouth;
        if holes.is_empty() {
            return false;
        }
        if self.shell_diag_attempt != self.shell_attempt_seq.wrapping_add(1) {
            self.shell_attempt_seq = self.shell_attempt_seq.wrapping_add(1);
            self.shell_diag_attempt = self.shell_attempt_seq;
            self.home_bed_diagnostic(
                "home_shell_repair",
                serde_json::Value::Null,
                serde_json::json!({
                    "mouth": mouth,
                    "missing_count": holes.len(),
                    "missing_cells": holes.iter().take(12).collect::<Vec<_>>(),
                }),
                "at_home_daylight",
                Some(feet),
                now,
            );
        }
        self.begin_shell_repair(holes, mouth, now);
        let active = self.repair_active(stream, collisions, player, feet, now);
        if active {
            self.door_hands_off = true;
        } else if self.repair.is_none() {
            self.shell_repair_after = now + SHELL_REPAIR_SPACING;
        }
        active
    }

    /// Patch a holed home shell by day when the player is at its approach and
    /// the retry spacing has elapsed, gathering nearby natural fill if empty.
    /// Returns true while a repair job owns the tick.
    pub(super) fn shell_repair_due(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.dark || self.dusk_near {
            if self.repair.as_ref().is_some_and(|job| job.shell)
                && let Some(job) = self.repair.take()
            {
                self.end_repair(&job, "deferred_until_daylight");
            }
            return false;
        }
        if self.repair.as_ref().is_some_and(|job| job.shell) {
            if self.repair.as_ref().is_some_and(|job| {
                now.saturating_sub(job.started) > Duration::from_secs(90)
            }) {
                if let Some(job) = self.repair.take() {
                    self.end_repair(&job, "timeout");
                }
                self.shell_repairs = self.shell_repairs.saturating_add(1);
                self.shell_repair_after = now + SHELL_REPAIR_SPACING;
                return false;
            }
            return self.repair_active(stream, collisions, player, feet, now);
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if site.intact_shell(stream, collisions)
            || now < self.shell_repair_after
            || self.shell_repairs >= SHELL_REPAIR_TRIES
        {
            return false;
        }
        let holes = site.shell_holes(stream, collisions);
        if holes.is_empty() {
            return false;
        }
        let approach = site.cell(-2, 0, 0);
        if (feet[0] - (approach[0] as f32 + 0.5)).hypot(feet[2] - (approach[2] as f32 + 0.5))
            > SHELL_REPAIR_REACH
            || (feet[1] - approach[1] as f32).abs() > 2.5
        {
            return false;
        }
        let (dimension, mouth) = (site.dimension, site.mouth);
        if self.shell_diag_attempt != self.shell_attempt_seq.wrapping_add(1) {
            self.shell_attempt_seq = self.shell_attempt_seq.wrapping_add(1);
            self.shell_diag_attempt = self.shell_attempt_seq;
            self.events.push(serde_json::json!({
                "kind": "shelter_repair_started",
                "dimension": dimension,
                "mouth": mouth,
                "cells": &holes,
                "attempt": self.shell_attempt_seq,
            }));
            self.home_bed_diagnostic(
                "home_shell_repair",
                serde_json::Value::Null,
                serde_json::json!({
                    "mouth": mouth,
                    "missing_count": holes.len(),
                    "missing_cells": holes.iter().take(12).collect::<Vec<_>>(),
                }),
                "shell_holes_detected",
                Some(feet),
                now,
            );
        }
        self.begin_shell_repair(holes, mouth, now);
        let active = self.repair_active(stream, collisions, player, feet, now);
        if !active && self.repair.is_none() {
            self.shell_repairs = self.shell_repairs.saturating_add(1);
            self.shell_repair_after = now + SHELL_REPAIR_SPACING;
        }
        active
    }

    /// A remembered home with a hole whose next patch is not due yet: the
    /// shelter branch must not claim the tick, so other work continues.
    pub(super) fn home_patch_not_due(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        now: Duration,
    ) -> bool {
        self.repair.is_none()
            && self.shelter.as_ref().is_some_and(|site| {
                !site.intact_shell(stream, collisions) && now < self.shell_repair_after
            })
    }

    pub(in crate::play::gear) fn home_door_mission(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if !self.at_home(feet) {
            return;
        }
        let blocked = |gear: &mut Gear, reason: &'static str, now: Duration| {
            if gear
                .last_door_mission_at
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(60))
            {
                gear.last_door_mission_at = Some(now);
                gear.home_bed_diagnostic(
                    "door_craft_blocked",
                    serde_json::Value::Null,
                    serde_json::json!({"reason": reason}),
                    reason,
                    Some(feet),
                    now,
                );
            }
        };
        if !self.enabled || self.home_adopted_now() {
            return;
        }
        let Some(site) = self.shelter.as_ref() else {
            blocked(self, "no_refuge", now);
            return;
        };
        if site.dimension != stream.current_dimension() {
            blocked(self, "wrong_dimension", now);
            return;
        }
        // Only treat carried doors as a door-craft blocker while the refuge
        // doorway still lacks a door; spare doors from a 3-door craft must not
        // log door_carried once the door is installed.
        if site.has_door(stream, collisions) {
            return;
        }
        if count(player, door) > 0 {
            blocked(self, "door_carried", now);
            return;
        }
        if let Some(active) = self.active_decision.as_ref() {
            if active.choice == "craft" {
                return;
            }
            if matches!(
                active.choice.as_str(),
                "sleep_in_bed" | "rest" | "flee" | "fight" | "place_bed"
            ) {
                blocked(self, "active_decision", now);
                return;
            }
        }
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        let mut boards: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        let mut logs: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        for (_, id, n) in items(player) {
            if planks(id) {
                *boards.entry(id.to_owned()).or_default() += n;
            } else if super::crafting::is_log(id) {
                *logs.entry(id.to_owned()).or_default() += n;
            }
        }
        let board_total = count(player, planks);
        let log_total: u32 = logs.values().sum();
        let choice = if !table {
            if board_total >= 4 {
                "minecraft:crafting_table"
            } else if log_total >= 1 {
                "minecraft:planks"
            } else {
                blocked(self, "no_crafting_table", now);
                return;
            }
        } else if boards.values().any(|n| *n >= 6) {
            "minecraft:door"
        } else if log_total >= 1 {
            "minecraft:planks"
        } else {
            blocked(self, "need_six_planks_or_two_logs", now);
            return;
        };
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), serde_json::json!(choice));
        let timeout = timeout_for("craft", &params, &self.menu_state, feet, player);
        let preempted = self
            .active_decision
            .as_ref()
            .map(|active| active.choice.clone());
        self.last_chest_mission_at = Some(now);
        self.active_decision = Some(ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: crate::play::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
            before_inventory: inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
        self.last_door_mission_at = Some(now);
        self.home_bed_diagnostic(
            "home_door_mission",
            serde_json::Value::Null,
            serde_json::json!({"choice": choice, "boards": board_total, "preempted": preempted}),
            "door_materials_ready",
            Some(feet),
            now,
        );
    }

    /// True when `target` is a non-door solid plug sitting in our own
    /// self-built shelter's doorway cells (`mouth` or `mouth + y`).
    pub(in crate::play::gear) fn own_home_mouth_plug(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: [i32; 3],
    ) -> bool {
        if self.home_adopted_now() {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if site.dimension != stream.current_dimension() {
            return false;
        }
        let head = [site.mouth[0], site.mouth[1] + 1, site.mouth[2]];
        if target != site.mouth && target != head {
            return false;
        }
        terrain::identifier(stream, collisions, target).is_some_and(|b| {
            !door(b)
                && (terrain::natural_solid(b) || terrain::is_constructed(b))
                && !matches!(
                    b,
                    "minecraft:chest"
                        | "minecraft:trapped_chest"
                        | "minecraft:ender_chest"
                        | "minecraft:barrel"
                        | "minecraft:shulker_box"
                )
        })
    }

    /// True when `cell` lies inside our home's interior (room cavity/vestibule
    /// for a self-built shelter, or within the adopted house footprint).
    pub(in crate::play::gear) fn cell_inside_home(&self, cell: [i32; 3], dimension: i32) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if site.dimension != dimension {
            return false;
        }
        if !site.cavity.is_empty() {
            let center = [
                cell[0] as f32 + 0.5,
                cell[1] as f32,
                cell[2] as f32 + 0.5,
            ];
            return site.contains(center);
        }
        if self.home_adopted_now() {
            let c = site.center();
            return (cell[0] as f32 + 0.5 - c[0]).hypot(cell[2] as f32 + 0.5 - c[2]) <= 12.5
                && (cell[1] as f32 - c[1]).abs() <= 4.0;
        }
        false
    }

    /// True when an owned `expected` block is present inside the home.
    pub(in crate::play::gear) fn owned_block_inside_home(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        expected: &str,
    ) -> bool {
        let dim = stream.current_dimension();
        self.camp.owned.iter().any(|(cell, id)| {
            id == expected
                && self.cell_inside_home(*cell, dim)
                && terrain::identifier(stream, collisions, *cell)
                    .is_none_or(|actual| actual == expected)
        })
    }

    /// True when `cell` lies in the doorstep or landing corridor of our own
    /// self-built home where pathfind must never pillar or place a block.
    pub(in crate::play::gear) fn is_home_approach_cell(
        &self,
        cell: [i32; 3],
        dimension: i32,
    ) -> bool {
        !self.home_adopted_now()
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == dimension
                    && site.protected_approach_cells().contains(&cell)
            })
    }

    /// Returns `(block_id, own_logged)` when `target` is a blocking placement
    /// on our own self-built home's approach that we are allowed to clear
    /// without touching another player's build: either one of our own logged
    /// placements in `own_plugs`, or a natural earth/dirt fill block on the
    /// immediate two-high doorstep (`cell(-1, 0..=1, 0)`). Never breaks doors,
    /// beds, containers, or another player's constructed blocks.
    pub(in crate::play::gear) fn own_home_approach_blocker_at(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: [i32; 3],
    ) -> Option<(String, bool)> {
        if self.home_adopted_now() {
            return None;
        }
        let dim = stream.current_dimension();
        let site = self.shelter.as_ref()?;
        if site.dimension != dim {
            return None;
        }
        let immediate = target == site.cell(-1, 0, 0) || target == site.cell(-1, 1, 0);
        let outer = target == site.cell(-2, 0, 0) || target == site.cell(-2, 1, 0);
        if !immediate && !outer {
            return None;
        }
        let id = terrain::identifier(stream, collisions, target)?;
        if door(id)
            || super::crafting::is_bed(id)
            || matches!(
                id,
                "minecraft:chest"
                    | "minecraft:trapped_chest"
                    | "minecraft:ender_chest"
                    | "minecraft:barrel"
                    | "minecraft:shulker_box"
                    | "minecraft:furnace"
                    | "minecraft:blast_furnace"
                    | "minecraft:smoker"
                    | "minecraft:crafting_table"
            )
        {
            return None;
        }
        let own_logged = self
            .own_plugs
            .iter()
            .any(|(d, cell)| *d == dim && *cell == target);
        let earth_fill = matches!(
            id,
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:coarse_dirt"
                | "minecraft:rooted_dirt"
                | "minecraft:sand"
                | "minecraft:gravel"
                | "minecraft:snow_layer"
                | "minecraft:snow"
        );
        if own_logged && (terrain::natural_solid(id) || terrain::is_constructed(id)) {
            return Some((id.to_owned(), true));
        }
        if immediate && earth_fill {
            return Some((id.to_owned(), false));
        }
        None
    }

    /// First blocking placement on our own self-built home approach, checked
    /// top-down across `approach_cells`.
    pub(in crate::play::gear) fn own_home_approach_blocker(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Option<([i32; 3], String, bool)> {
        let site = self.shelter.as_ref()?;
        if self.home_adopted_now() || site.dimension != stream.current_dimension() {
            return None;
        }
        for cell in site.approach_cells() {
            if let Some((block, own_logged)) =
                self.own_home_approach_blocker_at(stream, collisions, cell)
            {
                return Some((cell, block, own_logged));
            }
        }
        None
    }

    /// Clear our own blocking placement on the room 0 approach before staging
    /// through the doorstep. Logs each break with exact cell and block type.
    /// Returns `true` while walking to or breaking the blocker.
    pub(in crate::play::gear) fn clear_home_approach_blocker(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some((cell, block, own_logged)) = self.own_home_approach_blocker(stream, collisions)
        else {
            self.approach_clear_logged = None;
            return false;
        };
        let outer = self
            .shelter
            .as_ref()
            .map(|site| site.cell(-2, 0, 0))
            .unwrap_or(cell);
        let outer_pos = [
            outer[0] as f32 + 0.5,
            outer[1] as f32,
            outer[2] as f32 + 0.5,
        ];
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let ray_hits = |point: [f32; 3]| -> bool {
            let aim = sim::Vec3::new(point[0].into(), point[1].into(), point[2].into());
            let delta = aim - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.block_pos == cell)
        };
        let visible = ray_hits(terrain::block_center(&world, cell))
            || (0..6u8).any(|face| ray_hits(terrain::face_center(cell, face)));
        if !visible {
            self.pathfind.start_go_to(outer_pos, 0.9, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Approaching blocked home doorstep to clear our placement",
            );
            if matches!(
                outcome,
                crate::play::observer::pathfind::SkillOutcome::Failed { .. }
            ) {
                self.goal = Some(outer_pos);
                self.pathfind_close = true;
            }
            self.pursue(
                super::Objective::SecureShelter,
                "Approaching blocked home doorstep to clear our placement",
            );
            return true;
        }
        self.clear_pathfind_flags();
        self.pathfind.reset();
        super::close(player);
        if matches!(
            block.as_str(),
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:coarse_dirt"
                | "minecraft:rooted_dirt"
                | "minecraft:sand"
                | "minecraft:gravel"
                | "minecraft:snow_layer"
                | "minecraft:snow"
        ) {
            select_tool(player, "_shovel");
        } else {
            select_tool(player, "_pickaxe");
        }
        self.goal = None;
        self.mine = Some(cell);
        self.mine_exact = true;
        if self.approach_clear_logged != Some(cell) {
            self.approach_clear_logged = Some(cell);
            self.events.push(serde_json::json!({
                "kind": "home_approach_blocker_break",
                "cell": cell,
                "block": block,
                "own_logged": own_logged,
                "position": feet,
            }));
            tracing::info!(
                cell = ?cell,
                block = %block,
                own_logged,
                position = ?feet,
                "Breaking own blocking placement on home approach"
            );
            eprintln!(
                "Home approach blocker break cell={cell:?} block={block} own_logged={own_logged} pos={feet:?}"
            );
        }
        self.pursue(
            super::Objective::SecureShelter,
            "Clearing our blocking placement from the home approach",
        );
        true
    }

    /// Stage outside-to-inside entry through room 0's doorstep and doorway
    /// before walking to an indoor fixture or bed stand. Returns `true` while
    /// still staging into room 0; returns `false` once inside room 0 (or when
    /// using an adopted house).
    pub(in crate::play::gear) fn stage_room0_entry(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        note: &'static str,
    ) -> bool {
        if self.home_adopted_now() {
            return false;
        }
        let Some((mouth, approach, vestibule, inside, contains_feet, closed_door)) =
            self.shelter.as_ref().and_then(|site| {
                (site.dimension == stream.current_dimension()).then(|| {
                    (
                        site.mouth,
                        site.cell(-1, 0, 0),
                        site.cell(1, 0, 0),
                        site.cell(2, 0, 0),
                        site.contains(feet),
                        site.closed_door(stream, collisions),
                    )
                })
            })
        else {
            return false;
        };
        let feet_cell = feet.map(|v| v.floor() as i32);
        let inside_now = feet_cell != mouth
            && (contains_feet || feet_cell == vestibule || feet_cell == inside);
        if inside_now {
            return false;
        }
        if self.clear_home_approach_blocker(stream, collisions, player, feet, now) {
            return true;
        }
        let approach_pos = [
            approach[0] as f32 + 0.5,
            approach[1] as f32,
            approach[2] as f32 + 0.5,
        ];
        let vestibule_pos = [
            vestibule[0] as f32 + 0.5,
            vestibule[1] as f32,
            vestibule[2] as f32 + 0.5,
        ];
        let home_dist = (feet[0] - (mouth[0] as f32 + 0.5))
            .hypot(feet[2] - (mouth[2] as f32 + 0.5));
        let approach_dist = (feet[0] - approach_pos[0]).hypot(feet[2] - approach_pos[2]);
        let staged_at_door = (approach_dist <= 0.65 || home_dist <= 0.65)
            && (feet[1] - mouth[1] as f32).abs() <= 0.35;
        super::close(player);
        if !staged_at_door {
            if !self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                approach_pos,
                0.5,
                now,
                "Pathfind: staging at home doorstep",
            ) {
                self.goal = Some(approach_pos);
                self.pathfind_close = true;
            }
            self.note(note);
            return true;
        }
        if closed_door {
            self.clear_pathfind_flags();
            self.door_hands_off = false;
            self.goal = Some(approach_pos);
            if now >= self.next_action {
                self.use_block = Some((mouth, false));
                self.use_face = None;
            }
            self.note("Opening our home door to enter room 0");
            return true;
        }
        self.clear_pathfind_flags();
        self.goal = Some(vestibule_pos);
        self.pathfind_close = true;
        self.note(note);
        true
    }

    pub(in crate::play::gear) fn home_chest_mission(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if !self.enabled
            || self.dark
            || !self.at_home(feet)
            || self
                .last_chest_mission_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(30))
        {
            return;
        }
        if !self.needs_home_chest(stream, collisions) {
            return;
        }
        if self.active_decision.as_ref().is_some_and(|active| {
            matches!(
                active.choice.as_str(),
                "craft" | "sleep_in_bed" | "rest" | "flee" | "fight" | "place_bed"
            )
        }) {
            return;
        }
        let carrying_chest = count(player, |id| id == "minecraft:chest") > 0;
        let has_door = self.home_adopted_now()
            || self
                .shelter
                .as_ref()
                .is_some_and(|site| site.has_door(stream, collisions));
        if !carrying_chest && !has_door {
            return;
        }
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        let board_total = count(player, planks);
        let log_total = count(player, |id| super::crafting::is_log(id));
        let choice = if carrying_chest {
            "place_chest"
        } else if !table {
            if board_total >= 4 {
                "minecraft:crafting_table"
            } else if log_total >= 1 {
                "minecraft:planks"
            } else {
                return;
            }
        } else if board_total >= 8 {
            "minecraft:chest"
        } else if log_total >= 1 {
            "minecraft:planks"
        } else {
            return;
        };
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), serde_json::json!(choice));
        let timeout = timeout_for("craft", &params, &self.menu_state, feet, player);
        let preempted = self
            .active_decision
            .as_ref()
            .map(|active| active.choice.clone());
        self.last_chest_mission_at = Some(now);
        self.active_decision = Some(ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: crate::play::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
            before_inventory: inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
        self.home_bed_diagnostic(
            "home_chest_mission",
            serde_json::Value::Null,
            serde_json::json!({"choice": choice, "boards": board_total, "preempted": preempted}),
            "room0_chest_ready",
            Some(feet),
            now,
        );
    }

    pub(in crate::play::gear) fn home_wood_mission(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if !self.enabled
            || self.dark
            || self.dusk_near
            || self.home_adopted_now()
            || self.camp.bed_registered
            || self
                .last_wood_mission_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(30))
        {
            return;
        }
        let has_door = self.home_adopted_now()
            || self
                .shelter
                .as_ref()
                .is_some_and(|site| site.has_door(stream, collisions));
        // Spare carried doors only defer wood gathering while room 0 still
        // needs a door placed; once the doorway has its door, continue
        // gathering wood for the chest and bed.
        if !has_door && count(player, door) > 0 {
            return;
        }
        let needs_chest = self.needs_home_chest(stream, collisions)
            && count(player, |id| id == "minecraft:chest") == 0;
        let has_table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        let needed_boards = if !has_door {
            if has_table { 6 } else { 10 }
        } else if needs_chest {
            if has_table { 8 } else { 12 }
        } else if !self.camp.bed_registered {
            if has_table { 3 } else { 7 }
        } else {
            return;
        };
        let mut boards_by_species: std::collections::BTreeMap<String, u32> =
            std::collections::BTreeMap::new();
        for (_, id, n) in items(player) {
            if planks(id) {
                *boards_by_species.entry(id.to_owned()).or_default() += n;
            }
        }
        let max_species_boards = boards_by_species.values().copied().max().unwrap_or(0);
        let boards = count(player, planks);
        let logs = count(player, |id| super::crafting::is_log(id));
        // A Bedrock door recipe requires six planks of one wood species, so
        // match home_door_mission before stopping wood gathering for a door.
        let boards_ready = if !has_door {
            max_species_boards >= 6 && boards >= needed_boards
        } else {
            boards >= needed_boards
        };
        let choice = if boards_ready {
            return;
        } else if logs > 0 {
            "minecraft:planks"
        } else {
            let home = self.craft_home_anchor(self.menu_state.home).unwrap_or(feet);
            if horizontal_dist(feet, home) > 40. {
                return;
            }
            let tree = self
                .menu_state
                .tree_cells
                .iter()
                .copied()
                .filter(|cell| {
                    let p = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
                    horizontal_dist(p, home) <= 40. || horizontal_dist(p, feet) <= 24.
                })
                // Only name a tree the gather executor would accept:
                // a trunk base on natural solid ground with leaves in
                // its canopy. A bare log sighting (a canopy log, a
                // placed log, a roof beam) sends gather_wood out with
                // known=true and it fails collect2_no_log in the same
                // second, while the grounded scan around home finds
                // no trunk at all (R103: 9,409 columns, all no_log).
                .filter(|cell| {
                    terrain::identifier(stream, collisions, [cell[0], cell[1] - 1, cell[2]])
                        .is_some_and(|id| terrain::natural_solid(id))
                        && (-2..=2).any(|dx| {
                            (-2..=2).any(|dz| {
                                (cell[1] + 2..=cell[1] + 8).any(|y| {
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [cell[0] + dx, y, cell[2] + dz],
                                    )
                                    .is_some_and(|id| id.ends_with("_leaves"))
                                })
                            })
                        })
                })
                .min_by(|a, b| {
                    let pa = [a[0] as f32 + 0.5, a[1] as f32, a[2] as f32 + 0.5];
                    let pb = [b[0] as f32 + 0.5, b[1] as f32, b[2] as f32 + 0.5];
                    horizontal_dist(feet, pa).total_cmp(&horizontal_dist(feet, pb))
                });
            if let Some(active) = self.active_decision.as_ref()
                && !matches!(
                    active.choice.as_str(),
                    "hunt_animals"
                        | "explore"
                        | "follow_route"
                        | "continue"
                        | "collect_drops"
                )
            {
                return;
            }
            let mut params = std::collections::BTreeMap::new();
            params.insert("known".to_owned(), serde_json::json!(tree.is_some()));
            let timeout = timeout_for("gather_wood", &params, &self.menu_state, feet, player);
            self.last_wood_mission_at = Some(now);
            self.active_decision = Some(ActiveDecision {
                choice: "gather_wood".to_owned(),
                params,
                decision_id: None,
                answered_observation_seq: None,
                started_epoch: crate::play::progress::stamp() as f64,
                started_at: now,
                timeout,
                started_feet: feet,
                before_health: self.health_fraction,
                before_hunger: player
                    .facts
                    .hunger()
                    .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
                before_inventory: inventory_snapshot(player),
                before_monument_placed: self.camp.monument_placements.len(),
                pinned_target: None,
                started_emitted: false,
                succeeded: false,
                failure_reason: None,
            });
            self.home_bed_diagnostic(
                "home_wood_mission",
                serde_json::Value::Null,
                serde_json::json!({"tree": tree, "known": tree.is_some(), "boards": boards}),
                "local_log_for_door_and_bed",
                Some(feet),
                now,
            );
            self.pursue(
                super::strategy::Objective::EquipWeapon,
                "Gathering a log for the home door",
            );
            return;
        };
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), serde_json::json!(choice));
        let timeout = timeout_for("craft", &params, &self.menu_state, feet, player);
        self.last_wood_mission_at = Some(now);
        self.active_decision = Some(ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: crate::play::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
            before_inventory: inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
    }

    pub(in crate::play::gear) fn restore_home_at_day(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.enabled
            || self.dark
            || self.dusk_near
            || self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.
            })
            || self.active_decision.as_ref().is_some_and(|active| {
                matches!(active.choice.as_str(), "sleep_in_bed" | "rest" | "flee" | "fight")
            })
        {
            return false;
        }
        self.confirm_door_restore(stream, collisions, feet, now);
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if self.repair.as_ref().is_some_and(|job| job.shell) {
            let active = self.repair_active(stream, collisions, player, feet, now);
            if active {
                self.door_hands_off = true;
                return true;
            } else if self.repair.is_none() {
                self.shell_repair_after = now + SHELL_REPAIR_SPACING;
            }
            return false;
        }
        let approach = site.cell(-2, 0, 0);
        let approach = [
            approach[0] as f32 + 0.5,
            approach[1] as f32,
            approach[2] as f32 + 0.5,
        ];
        let at_approach = (feet[0] - approach[0]).hypot(feet[2] - approach[2])
            <= SHELL_REPAIR_REACH
            && (feet[1] - approach[1]).abs() <= 2.5;
        let carrying_door = count(player, door) > 0;
        if self.home_adopted_now()
            || site.dimension != stream.current_dimension()
            || !site.loaded(stream, collisions)
        {
            return false;
        }
        // The floor under the entry isn't covered by `shell_holes`, and the
        // spot to fill it from can lie outside the approach ring.
        if self.landing_fill_by_day(stream, collisions, player, feet, now) {
            return true;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        if !site.contains(feet) && !at_approach && !(carrying_door && self.at_home(feet)) {
            return self.move_table_step(stream, collisions, player, feet, now);
        }
        let holes = site.shell_holes(stream, collisions);
        let has_door = site.has_door(stream, collisions);
        let room_clear = site.room_clear(stream, collisions);
        let mouth = site.mouth;
        let door_cell = site.cell(0, -1, 0);
        drop(site);
        if !holes.is_empty()
            && self
                .last_restore_skip_at
                .is_none_or(|at| now.saturating_sub(at) >= SHELL_REPAIR_SPACING)
        {
            let reason = if self.repair.is_some() {
                "repair_in_progress"
            } else if now < self.shell_repair_after {
                "repair_cooldown"
            } else {
                "ready"
            };
            if reason != "ready" {
                self.last_restore_skip_at = Some(now);
                self.home_bed_diagnostic(
                    "home_restore_skip",
                    serde_json::Value::Null,
                    serde_json::json!({
                        "reason": reason,
                        "missing_count": holes.len(),
                        "missing_cells": holes.iter().take(12).collect::<Vec<_>>(),
                        "cool_down_remaining": self.shell_repair_after.saturating_sub(now).as_secs_f64(),
                        "shell_repairs": self.shell_repairs,
                    }),
                    reason,
                    Some(feet),
                    now,
                );
            }
        }
        if !holes.is_empty()
            && self.repair.is_none()
            && now >= self.shell_repair_after
        {
            if self.shell_diag_attempt != self.shell_attempt_seq.wrapping_add(1) {
                self.shell_attempt_seq = self.shell_attempt_seq.wrapping_add(1);
                self.shell_diag_attempt = self.shell_attempt_seq;
                self.home_bed_diagnostic(
                    "home_shell_repair",
                    serde_json::Value::Null,
                    serde_json::json!({
                        "mouth": mouth,
                        "missing_count": holes.len(),
                        "missing_cells": holes.iter().take(12).collect::<Vec<_>>(),
                    }),
                    "daylight_home_restore",
                    Some(feet),
                    now,
                );
            }
            self.begin_shell_repair(holes, mouth, now);
            if self.repair_active(stream, collisions, player, feet, now) {
                self.door_hands_off = true;
                self.note("Restoring the home shell by day");
                return true;
            } else if self.repair.is_none() {
                self.shell_repair_after = now + SHELL_REPAIR_SPACING;
            }
            return false;
        }
        // The door waits for a clear passage, so the table moves first.
        if self.move_table_step(stream, collisions, player, feet, now) {
            return true;
        }
        let door_floor_solid = terrain::identifier(stream, collisions, door_cell)
            .is_some_and(terrain::shelter_shell_solid);
        if !has_door && room_clear && door_floor_solid {
            let Some(slot) = items(player).find(|(_, id, _)| door(id)).map(|(s, _, _)| s)
            else {
                self.shelter_torch_step(stream, collisions, player, feet, now);
                self.harden_shell_step(stream, collisions, player, feet, now);
                return false;
            };
            if self.restore_door_step(stream, collisions, player, slot, feet, now) {
                return true;
            }
        }
        self.shelter_torch_step(stream, collisions, player, feet, now);
        self.harden_shell_step(stream, collisions, player, feet, now);
        false
    }

    fn shelter_torch_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.last_torch_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(20)) {
            return;
        }
        let existing: Vec<[i32; 3]> = self
            .camp
            .owned
            .iter()
            .filter(|(_, kind)| kind == "minecraft:torch")
            .map(|(p, _)| *p)
            .collect();
        if existing.len() >= 6 {
            return;
        }
        let torch_slot = items(player)
            .find(|(_, id, n)| *n > 0 && *id == "minecraft:torch")
            .map(|(s, _, _)| s);
        if let Some(slot) = torch_slot {
            let Some(site) = self.shelter.as_ref() else {
                return;
            };
            let spot = site.shelter_torch_spot(stream, collisions, feet, &existing);
            drop(site);
            let Some((ground, stand)) = spot else {
                return;
            };
            if (feet[0] - stand[0]).hypot(feet[2] - stand[2]) > 2.5
                || (feet[1] - stand[1]).abs() > 1.2
            {
                self.goal = Some(stand);
                return;
            }
            if !equip(player, slot, stream.local_player_runtime_id()) {
                return;
            }
            super::close(player);
            self.use_block = Some((ground, true));
            self.use_face = Some(1);
            self.last_torch_at = Some(now);
            self.home_bed_diagnostic(
                "home_torch_placed",
                serde_json::Value::Null,
                serde_json::json!({"ground": ground}),
                "doorstep_light",
                Some(feet),
                now,
            );
            self.note("Lighting the outside of our home");
            return;
        }
        if self.active_decision.is_some() {
            return;
        }
        let fuel = count(player, |id| {
            matches!(id, "minecraft:coal" | "minecraft:charcoal")
        });
        let choice = if fuel > 0 {
            Some("minecraft:torch")
        } else if count(player, |id| super::crafting::is_log(id)) > 0
            && self.camp.owned.iter().any(|(_, kind)| kind == "minecraft:furnace")
        {
            Some("minecraft:charcoal")
        } else {
            None
        };
        let Some(choice) = choice else {
            return;
        };
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), serde_json::json!(choice));
        let timeout = timeout_for("craft", &params, &self.menu_state, feet, player);
        self.active_decision = Some(ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: crate::play::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
            before_inventory: inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
        self.last_torch_at = Some(now);
        self.home_bed_diagnostic(
            "home_torch_craft",
            serde_json::Value::Null,
            serde_json::json!({"item": choice}),
            "doorstep_light",
            Some(feet),
            now,
        );
    }

    fn harden_shell_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.last_hardened_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(20))
        {
            return;
        }
        let stone: u32 = count(player, |id| {
            matches!(
                id,
                "minecraft:cobblestone" | "minecraft:stone" | "minecraft:cobbled_deepslate"
            )
        });
        if stone < 8 {
            return;
        }
        let Some(site) = self.shelter.as_ref() else {
            return;
        };
        let dirt_cells = site.dirt_shell_cells(stream, collisions);
        let mouth = site.mouth;
        drop(site);
        let Some(target) = dirt_cells.first().copied() else {
            return;
        };
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let full_solid = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p).is_some_and(|id| {
                terrain::shelter_shell_solid(id)
                    || matches!(id, "minecraft:dirt" | "minecraft:coarse_dirt" | "minecraft:grass_block")
            }) && !matches!(p, c if c == target)
        };
        let options = [
            ([target[0] + 1, target[1], target[2]], 4),
            ([target[0] - 1, target[1], target[2]], 5),
            ([target[0], target[1], target[2] + 1], 2),
            ([target[0], target[1], target[2] - 1], 3),
            ([target[0], target[1] + 1, target[2]], 0),
            ([target[0], target[1] - 1, target[2]], 1),
        ];
        let eye = sim::Vec3::new(
            feet[0].into(),
            f64::from(feet[1]) + 1.62,
            feet[2].into(),
        );
        let Some((support, face)) = options.into_iter().find(|(support, face)| {
            if !full_solid(*support) {
                return false;
            }
            let aim = terrain::face_center(*support, *face);
            let target_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = target_vec - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == *support && hit.face == *face)
        }) else {
            return;
        };
        let slot = items(player)
            .find(|(_, id, n)| {
                *n > 0
                    && matches!(
                        *id,
                        "minecraft:cobblestone" | "minecraft:stone" | "minecraft:cobbled_deepslate"
                    )
            })
            .map(|(s, _, _)| s);
        let Some(slot) = slot else {
            return;
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            return;
        }
        super::close(player);
        self.use_block = Some((support, true));
        self.use_face = Some(face);
        self.last_hardened_at = Some(now);
        self.home_bed_diagnostic(
            "home_shell_hardened",
            serde_json::Value::Null,
            serde_json::json!({"target": target, "support": support, "face": face, "mouth": mouth}),
            "cobble_over_dirt",
            Some(feet),
            now,
        );
        self.note("Replacing a dirt shell block with cobblestone");
    }

    pub(super) fn build_shelter(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.home_patch_not_due(stream, collisions, now) {
            return false;
        }
        self.build_shelter_inner(stream, collisions, player, feet, now);
        true
    }

    fn build_shelter_inner(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        // Never treat an adopted built house as a carved hillside dugout:
        // running shell-hole repair or shelter_invalidated here broke and
        // wiped the adopted house whenever go_home ran.
        if self.home_adopted_now() {
            if self.shelter.is_some() {
                super::close(player);
                self.goal = self.home_center();
                self.note("Heading to the adopted house");
            }
            return;
        }
        if self.shelter.is_none() {
            let dim = stream.current_dimension();
            if let Some(anchor) = self.living_area_anchor(dim)
                && let Some(anchor_pos) = self.living_area_pos(dim)
            {
                if (feet[0] - anchor_pos[0]).hypot(feet[2] - anchor_pos[2])
                    > LIVING_AREA_APPROACH_DIST
                {
                    super::close(player);
                    if !self.bed_walk_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        anchor_pos,
                        16.0,
                        now,
                        "Pathfind: heading to respawn area for hillside shelter",
                    ) {
                        self.goal = Some(anchor_pos);
                    }
                    self.note("Heading near respawn bed to choose a hillside shelter");
                    return;
                }
                if now >= self.shelter_search {
                    self.shelter_search = now + Duration::from_secs(5);
                    let monument_pos = self
                        .camp
                        .monument_anchor
                        .filter(|a| a.dimension == dim)
                        .map(|a| {
                            [
                                a.origin[0] as f32 + 0.5,
                                a.origin[1] as f32,
                                a.origin[2] as f32 + 0.5,
                            ]
                        });
                    self.shelter = Shelter::find_near(
                        stream,
                        collisions,
                        anchor_pos,
                        monument_pos,
                        LIVING_AREA_SEARCH_RADIUS,
                        now,
                        &self.rejected,
                    )
                    .or_else(|| Shelter::find(stream, collisions, feet, now, &self.rejected));
                    if let Some(site) = &self.shelter {
                        tracing::info!(
                            mouth = ?site.mouth,
                            inward = ?site.inward,
                            anchor = ?anchor,
                            "Selected dry hillside shelter near respawn and monument"
                        );
                    }
                }
            } else if now >= self.shelter_search {
                self.shelter_search = now + Duration::from_secs(5);
                self.shelter = Shelter::find(stream, collisions, feet, now, &self.rejected);
                if let Some(site) = &self.shelter {
                    tracing::info!(mouth=?site.mouth, inward=?site.inward, "Selected dry hillside shelter with level approach and solid shell");
                }
            }
        }
        // Run an active shell-repair job inside neural build_shelter/go_home
        // ticks too, since legacy autonomy below Gear::update's neural return
        // never executes while a brain choice owns the tick.
        if self.repair.as_ref().is_some_and(|job| job.shell) {
            if self.repair_active(stream, collisions, player, feet, now) {
                self.door_hands_off = true;
                return;
            }
        }
        let Some(site) = &mut self.shelter else {
            super::close(player);
            select_tool(player, "_sword");
            self.note("Exploring for a safe hillside shelter");
            return;
        };
        if !site.loaded(stream, collisions) {
            let approach = site.cell(-2, 0, 0);
            self.goal = Some([
                approach[0] as f32 + 0.5,
                approach[1] as f32,
                approach[2] as f32 + 0.5,
            ]);
            self.note("Returning to the remembered shelter to load and check its terrain");
            return;
        }
        if site.intact_shell(stream, collisions) {
            self.shell_repairs = 0;
            self.shell_skip_streak = 0;
            self.home_last_holed = false;
        } else {
            // A remembered home with a hole is patched, not given up: the
            // player re-fills only open air cells of its own shell, and gives
            // the home up only when a few spaced attempts cannot close it.
            if self.repair.is_some() {
                return;
            }
            if self.dark || self.dusk_near {
                self.note("Deferring home shell repair until daylight");
                return;
            }
            let holes = site.shell_holes(stream, collisions);
            let door = site.has_door(stream, collisions);
            if !holes.is_empty() && self.shell_repairs < SHELL_REPAIR_TRIES {
                if now < self.shell_repair_after {
                    self.note("Waiting to patch the refuge shell again");
                    return;
                }
                // Tries count only once the player is home to place blocks.
                let approach = site.cell(-2, 0, 0);
                if feet[1] < approach[1] as f32 - 4. {
                    self.dig_out_to_surface(feet, now);
                    self.cut_tunnel_out(stream, collisions, player, feet, now, false);
                    self.note("Digging out of the shaft before patching the shell");
                    return;
                }
                if (feet[0] - (approach[0] as f32 + 0.5))
                    .hypot(feet[2] - (approach[2] as f32 + 0.5))
                    > SHELL_REPAIR_REACH
                    || (feet[1] - approach[1] as f32).abs() > 2.5
                {
                    let approach_pos = [
                        approach[0] as f32 + 0.5,
                        approach[1] as f32,
                        approach[2] as f32 + 0.5,
                    ];
                    if !self.bed_walk_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        approach_pos,
                        SHELL_REPAIR_REACH - 1.0,
                        now,
                        "Pathfind: returning home to patch the refuge shell",
                    ) {
                        self.goal = Some(approach_pos);
                    }
                    self.note("Returning home to patch the refuge shell");
                    return;
                }
                let (dimension, mouth) = (site.dimension, site.mouth);
                // Only a completed patch or an attempt that sent a placement
                // counts as a try, and the cooldown starts only once the job
                // finishes; otherwise a running job would abort on the next tick.
                let no_placement = !self.shell_repair_sent;
                self.shell_repair_sent = false;
                if self.shell_diag_attempt != self.shell_attempt_seq.wrapping_add(1) {
                    self.shell_attempt_seq = self.shell_attempt_seq.wrapping_add(1);
                    self.shell_diag_attempt = self.shell_attempt_seq;
                    self.events
                        .push(serde_json::json!({"kind":"shelter_repair_started",
                        "dimension":dimension,"mouth":mouth,"cells":&holes,
                        "attempt":self.shell_attempt_seq}));
                    self.home_bed_diagnostic(
                        "home_shell_repair",
                        serde_json::Value::Null,
                        serde_json::json!({"mouth": mouth, "missing_count": holes.len(), "missing_cells": holes.iter().take(12).collect::<Vec<_>>()}),
                        "shell_holes_detected",
                        Some(feet),
                        now,
                    );
                }
                self.begin_shell_repair(holes, mouth, now);
                let repairing = self.repair_active(stream, collisions, player, feet, now);
                if repairing {
                    self.door_hands_off = true;
                } else if self.repair.is_none() {
                    if no_placement {
                        self.shell_skip_streak = self.shell_skip_streak.saturating_add(1);
                    } else {
                        self.shell_repairs += 1;
                        self.shell_skip_streak = 0;
                    }
                    self.shell_repair_after = now
                        + if no_placement && self.shell_skip_streak >= SHELL_REPAIR_TRIES {
                            self.shell_skip_streak = 0;
                            Duration::from_secs(300)
                        } else {
                            SHELL_REPAIR_SPACING
                        };
                }
                return;
            }
            // A roof hole is not a lost home while the door still stands:
            // keep the site and retry after the usual spacing instead.
            if door || site.established {
                let spent = self.shell_repairs >= SHELL_REPAIR_TRIES;
                self.shell_repairs = 0;
                self.shell_skip_streak = 0;
                self.shell_repair_after = now
                    + if spent {
                        Duration::from_secs(300)
                    } else {
                        SHELL_REPAIR_SPACING
                    };
                return;
            }
            self.shell_repairs = 0;
            self.events.push(serde_json::json!({"kind":"shelter_invalidated","dimension":site.dimension,"mouth":site.mouth}));
            self.rejected
                .push((site.mouth, now + Duration::from_secs(300)));
            self.shelter = None;
            self.home_last_holed = false;
            self.shelter_search = now + Duration::from_secs(5);
            self.note("Exploring for another shelter; the previous shell changed");
            return;
        }
        let center = site.center();
        let landing = site.landing();
        let at_workface = site.at_workface(feet);
        let has_door = site.has_door(stream, collisions);
        let at_center = (feet[0] - center[0]).hypot(feet[2] - center[2]) < 0.65
            && (feet[1] - center[1]).abs() < 0.3;
        let inside = at_center
            || (has_door
                && site.door_open(stream, collisions) == Some(false)
                && site.contains(feet));
        let next = (0..ROOM_DEPTH)
            .flat_map(|depth| [1, 0].map(move |height| (depth, height)))
            .find_map(|(d, h)| {
                let p = site.cell(d, h, 0);
                let id = terrain::identifier(stream, collisions, p);
                if id == Some("minecraft:air") || (d == 0 && id.is_some_and(door)) {
                    None
                } else {
                    Some((p, id))
                }
            });
        if let Some((target, id)) = next {
            if !id.is_some_and(terrain::natural_solid) {
                self.note("Shelter excavation stopped at changed terrain");
                return;
            }
            if site.excavation_tick(target, feet, now) > SITE_PATIENCE {
                if !site.established && !site.has_door(stream, collisions) && site.cavity.is_empty() {
                    tracing::info!(mouth = ?site.mouth, "Unfinished shelter mouth unreachable; selecting another hillside");
                    self.rejected
                        .push((site.mouth, now + Duration::from_secs(300)));
                    self.shelter = None;
                    self.shelter_search = now + Duration::from_secs(2);
                    self.note("Exploring for a more accessible hillside shelter");
                    return;
                }
                self.note("Shelter excavation stalled; G pauses or resumes");
                return;
            }
            super::close(player);
            // Mining aims straight at its block, so starting it from the side
            // left the planned route for the pit below the landing.
            if !at_workface {
                self.goal = Some(landing);
                self.note("Walking to the shelter entrance before digging");
                return;
            }
            select_tool(
                player,
                if id.is_some_and(soil) {
                    "_shovel"
                } else {
                    "_pickaxe"
                },
            );
            self.goal = Some(target.map(|v| v as f32 + 0.5));
            self.mine = Some(target);
            self.mine_exact = true;
            self.note("Excavating shelter; preserving floor and roof");
            return;
        }
        if !inside {
            super::close(player);
            if has_door {
                // A door blocks navigation until the player is close enough
                // to open it; approach the outside landing first. An open
                // door is walked through, while a closed or unreadable one
                // is used from the landing (an unreadable state otherwise
                // left the bot routing into the closed door forever).
                let approach = site.cell(-1, 0, 0);
                let approach = [
                    approach[0] as f32 + 0.5,
                    approach[1] as f32,
                    approach[2] as f32 + 0.5,
                ];
                // The mouth perches above the valley floor, so the bot
                // often stands a step below and beside the landing after
                // digging up to it; the old 1.2-block window was never
                // reached and the door was never opened. Interacting
                // from interaction range is enough to try the door.
                let far = (feet[0] - approach[0]).hypot(feet[2] - approach[2]) > 2.4
                    || (feet[1] - approach[1]).abs() > 1.6;
                if far {
                    self.goal = Some(approach);
                    self.note("Approaching the shelter entrance before opening it");
                } else if site.door_open(stream, collisions) == Some(true) {
                    // Line up on the landing, then walk straight in. The
                    // route planner stalls at the open door panel and
                    // sent the bot around the hill and back all night.
                    let (dx, dz) = (feet[0] - approach[0], feet[2] - approach[2]);
                    let [ix, iz] = site.inward.map(|v| v as f32);
                    let depth = dx * ix + dz * iz;
                    let aside = (dz * ix - dx * iz).abs();
                    let lined_up = depth > 0.6 || (depth > -0.8 && aside < 0.15);
                    let level = (feet[1] - approach[1]).abs() < 0.6;
                    self.goal = Some(if lined_up { center } else { approach });
                    if level && (lined_up || dx.hypot(dz) < 1.2) {
                        self.note(ENTERING);
                    } else {
                        self.note("Lining up with the open shelter door");
                    }
                } else {
                    self.goal = Some(approach);
                    self.use_block = Some((site.mouth, false));
                    self.note("Opening shelter door to return inside");
                }
            } else {
                self.goal = Some(center);
                self.note("Moving into shelter before securing entrance");
            }
            return;
        }
        self.goal = Some(center);
        // The interior cell leaves the doorway clear for the server's two-block door placement.
        if has_door {
            super::close(player);
            match site.door_open(stream, collisions) {
                Some(true) => {
                    self.use_block = Some((site.mouth, false));
                    self.note("Closing shelter door");
                }
                Some(false) => {
                    self.goal = None;
                    select_tool(player, "_sword");
                    self.note("Sheltered behind a closed door | O manual");
                }
                None => self.note("Waiting for confirmed shelter door state"),
            }
            return;
        }
        let slot = items(player)
            .find(|(_, id, _)| door(id))
            .map(|(slot, _, _)| slot);
        let Some(slot) = slot else {
            self.note("Shelter excavated; crafting an entrance door");
            return;
        };
        if equip(player, slot, stream.local_player_runtime_id()) {
            self.use_block = Some((site.cell(0, -1, 0), true));
            let mouth = site.mouth;
            self.home_bed_diagnostic(
                "home_door_replaced",
                serde_json::Value::Null,
                serde_json::json!({"mouth": mouth}),
                "door_placement_sent",
                Some(feet),
                now,
            );
            self.note("Placing shelter door from inside");
        } else {
            self.note("Moving shelter door into the hotbar");
        }
    }
}

pub(super) fn open_bit(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<bool> {
    let id = terrain::runtime_id(stream, p)?;
    let value: serde_json::Value =
        serde_json::from_str(collisions.block_canonical_state(stream.network_id_mode(), id)?)
            .ok()?;
    let state = value.get("open_bit")?;
    let state = state.get("value").unwrap_or(state);
    state.as_bool().or_else(|| state.as_i64().map(|v| v != 0))
}
