//! Crafting-table discovery, approach, and placement near the adopted house.
//!
//! Placement uses only already-empty cells on solid, non-interactive ground so
//! it never breaks placed blocks and never clicks chests, barrels, or doors.
use super::super::{Gear, INTERACTION_DISTANCE, close, door, equip, items, terrain};
use super::{
    CraftState, HOME_TABLE_APPROACH_DIST, HOME_TABLE_APPROACH_DY, MAX_TABLE_PLACE_ATTEMPTS,
    ROUTE_BLOCKED_TIMEOUT, TABLE_PLACE_CONFIRM_TIMEOUT, is_bed,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

/// Interactive blocks must never be right-clicked as placement support: a normal
/// click opens a chest, barrel, furnace, or door instead of placing a block.
fn is_interactive_ground(id: &str) -> bool {
    door(id)
        || is_bed(id)
        || id.ends_with("_chest")
        || id.ends_with("_shulker_box")
        || id.ends_with("_trapdoor")
        || id.ends_with("_fence_gate")
        || id.ends_with("_button")
        || id.ends_with("_sign")
        || id.ends_with("_hanging_sign")
        || matches!(
            id,
            "minecraft:chest"
                | "minecraft:trapped_chest"
                | "minecraft:ender_chest"
                | "minecraft:barrel"
                | "minecraft:shulker_box"
                | "minecraft:furnace"
                | "minecraft:lit_furnace"
                | "minecraft:blast_furnace"
                | "minecraft:lit_blast_furnace"
                | "minecraft:smoker"
                | "minecraft:lit_smoker"
                | "minecraft:crafting_table"
                | "minecraft:anvil"
                | "minecraft:enchanting_table"
                | "minecraft:brewing_stand"
                | "minecraft:hopper"
                | "minecraft:dispenser"
                | "minecraft:dropper"
                | "minecraft:lectern"
                | "minecraft:loom"
                | "minecraft:cartography_table"
                | "minecraft:stonecutter_block"
                | "minecraft:stonecutter"
                | "minecraft:grindstone"
                | "minecraft:smithing_table"
                | "minecraft:beacon"
                | "minecraft:bell"
                | "minecraft:lever"
                | "minecraft:jukebox"
                | "minecraft:noteblock"
                | "minecraft:composter"
                | "minecraft:campfire"
                | "minecraft:soul_campfire"
                | "minecraft:fence_gate"
                | "minecraft:trapdoor"
        )
}

fn replaceable_for_table(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    world: &sim::PaletteWorld<'_>,
    cell: [i32; 3],
) -> bool {
    world.is_air(cell) == Ok(true)
        || terrain::identifier(stream, collisions, cell).is_some_and(|id| {
            matches!(
                id,
                "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:tall_grass"
                    | "minecraft:fern"
                    | "minecraft:leaf_litter"
                    | "minecraft:deadbush"
                    | "minecraft:snow_layer"
            )
        })
}

fn overlaps_player(feet: [f32; 3], cell: [i32; 3]) -> bool {
    (feet[0] + 0.35) > cell[0] as f32
        && (feet[0] - 0.35) < (cell[0] + 1) as f32
        && (feet[2] + 0.35) > cell[2] as f32
        && (feet[2] - 0.35) < (cell[2] + 1) as f32
        && (feet[1] + 1.8) > cell[1] as f32
        && feet[1] < (cell[1] + 1) as f32
}

pub(super) fn cell_center(cell: [i32; 3]) -> [f32; 3] {
    [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]
}

pub(super) fn horizontal_dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

/// True when a player standing at `feet` can click `target` directly within
/// interaction reach.
pub(super) fn can_interact_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    target: [i32; 3],
) -> bool {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let aim = terrain::block_center(&world, target);
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let delta: [f32; 3] = std::array::from_fn(|i| aim[i] - eye[i]);
    let distance = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !(0.01..=INTERACTION_DISTANCE).contains(&distance) {
        return false;
    }
    world
        .block_interaction_ray_current(
            sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
            sim::Vec3::new(
                (delta[0] / distance).into(),
                (delta[1] / distance).into(),
                (delta[2] / distance).into(),
            ),
            f64::from(distance) + 0.05,
        )
        .ok()
        .flatten()
        .is_some_and(|hit| hit.block_pos == target)
}

/// Nearest walkable standing spot beside `table` with line of sight to click it.
pub(super) fn stand_near_table(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    table: [i32; 3],
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let mut best: Option<([f32; 3], f32)> = None;
    for dx in -2_i32..=2 {
        for dz in -2_i32..=2 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let cx = table[0] as f32 + dx as f32 + 0.5;
            let cz = table[2] as f32 + dz as f32 + 0.5;
            let Some(stand) = super::super::super::observer::navigation::standing(
                &world,
                cx,
                cz,
                table[1] as f32 + 0.35,
            ) else {
                continue;
            };
            if (stand[1] - table[1] as f32).abs() > 1.5 {
                continue;
            }
            if !can_interact_block(stream, collisions, stand, table) {
                continue;
            }
            let cost = horizontal_dist(stand, feet);
            if best.is_none_or(|(_, b)| cost < b) {
                best = Some((stand, cost));
            }
        }
    }
    best.map(|(p, _)| p)
}

impl Gear {
    /// Preferred home anchor for crafting-table placement, respecting home
    /// revocation claims.
    pub(super) fn craft_home_anchor(&self, menu_home: Option<[f32; 3]>) -> Option<[f32; 3]> {
        if self.home_revoked {
            return None;
        }
        self.home_center().or(menu_home)
    }

    /// Returns a known or nearby placed crafting table in the current dimension.
    /// Keeps persisted tables whose chunk is not yet loaded so an excursion for
    /// wood does not craft duplicate tables; drops a table only once loaded
    /// terrain confirms it is gone.
    pub(super) fn known_crafting_table(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        menu_home: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<[i32; 3]> {
        let dim = stream.current_dimension();
        if let Some(table) = self.table
            && self.table_dimension == Some(dim)
        {
            match terrain::identifier(stream, collisions, table) {
                Some("minecraft:crafting_table") | None => return Some(table),
                Some(_) if now < self.table_unverified_until => return Some(table),
                Some(_) => {}
            }
        }
        for &(cell, ref kind) in &self.camp.owned {
            if kind == "minecraft:crafting_table" {
                match terrain::identifier(stream, collisions, cell) {
                    Some("minecraft:crafting_table") | None => return Some(cell),
                    Some(_) => {}
                }
            }
        }
        let scan_around = |anchor: [f32; 3], radius: i32, y_min: i32, y_max: i32| {
            let base = anchor.map(|v| v.floor() as i32);
            let mut best: Option<([i32; 3], f32)> = None;
            for dx in -radius..=radius {
                for dy in y_min..=y_max {
                    for dz in -radius..=radius {
                        let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                        if terrain::identifier(stream, collisions, cell)
                            == Some("minecraft:crafting_table")
                        {
                            let d = horizontal_dist(feet, cell_center(cell));
                            if best.is_none_or(|(_, bd)| d < bd) {
                                best = Some((cell, d));
                            }
                        }
                    }
                }
            }
            best.map(|(p, _)| p)
        };
        if let Some(home) = self.craft_home_anchor(menu_home)
            && let Some(found) = scan_around(home, 8, -2, 3)
        {
            return Some(found);
        }
        scan_around(feet, 12, -4, 4)
    }

    /// Places a carried crafting table inside or right next to the adopted house
    /// without breaking any placed blocks or clicking interactive containers.
    pub(super) fn execute_place_table(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        let dim = stream.current_dimension();
        if let Some((dest, _, _)) = self.craft_state.place_target
            && terrain::identifier(stream, collisions, dest) == Some("minecraft:crafting_table")
        {
            self.record_placed_table(dest, dim);
            close(player);
            self.craft_state = CraftState::default();
            self.note("Crafting table placed at the adopted house");
            return Ok(true);
        }
        if let Some(table) = self.known_crafting_table(
            stream,
            collisions,
            feet,
            self.menu_state.home,
            now,
        ) && terrain::identifier(stream, collisions, table) == Some("minecraft:crafting_table")
        {
            self.record_placed_table(table, dim);
            close(player);
            self.craft_state = CraftState::default();
            self.note("Confirmed existing crafting table");
            return Ok(true);
        }

        if let Some(sent_at) = self.craft_state.place_sent_at {
            if now.saturating_sub(sent_at) < TABLE_PLACE_CONFIRM_TIMEOUT {
                self.goal = None;
                self.note("Waiting for server confirmation of crafting-table placement");
                return Ok(false);
            }
            if let Some((dest, _, _)) = self.craft_state.place_target {
                self.rejected.push((dest, now + Duration::from_secs(60)));
                if self.table == Some(dest) {
                    self.table = None;
                    self.table_dimension = None;
                    self.table_unverified_until = Duration::ZERO;
                }
            }
            self.craft_state.place_target = None;
            self.craft_state.place_sent_at = None;
            if self.craft_state.place_attempts >= MAX_TABLE_PLACE_ATTEMPTS {
                close(player);
                self.craft_state = CraftState::default();
                return Err("table_placement_failed");
            }
        }

        let Some(slot) = items(player)
            .find(|(_, id, _)| *id == "minecraft:crafting_table")
            .map(|(s, _, _)| s)
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("missing_crafting_table");
        };

        let home_anchor = self.craft_home_anchor(self.menu_state.home);
        if let Some(home) = home_anchor
            && (horizontal_dist(feet, home) > HOME_TABLE_APPROACH_DIST
                || (feet[1] - home[1]).abs() > HOME_TABLE_APPROACH_DY)
        {
            if route_blocked {
                let blocked_at = *self.craft_state.route_blocked_since.get_or_insert(now);
                if now.saturating_sub(blocked_at) >= ROUTE_BLOCKED_TIMEOUT {
                    close(player);
                    self.craft_state = CraftState::default();
                    return Err("home_unreachable");
                }
            } else {
                self.craft_state.route_blocked_since = None;
            }
            close(player);
            self.goal = Some(home);
            self.note("Walking to the adopted house to place crafting table");
            return Ok(false);
        }

        let target = self
            .craft_state
            .place_target
            .filter(|(dest, ground, _)| {
                self.table_spot_still_valid(stream, collisions, *dest, *ground, now)
            })
            .or_else(|| self.find_table_placement(stream, collisions, feet, home_anchor, now));
        let Some((dest, ground, stand)) = target else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("no_table_placement_spot");
        };
        self.craft_state.place_target = Some((dest, ground, stand));

        let in_position =
            !overlaps_player(feet, dest) && Self::sees_top(stream, collisions, ground, feet).0;
        if !in_position {
            if route_blocked {
                let blocked_at = *self.craft_state.route_blocked_since.get_or_insert(now);
                if now.saturating_sub(blocked_at) >= Duration::from_secs(10) {
                    self.rejected.push((dest, now + Duration::from_secs(60)));
                    self.craft_state.place_target = None;
                    self.craft_state.route_blocked_since = None;
                    self.craft_state.place_attempts =
                        self.craft_state.place_attempts.saturating_add(1);
                    if self.craft_state.place_attempts >= MAX_TABLE_PLACE_ATTEMPTS {
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("table_placement_unreachable");
                    }
                    return Ok(false);
                }
            } else {
                self.craft_state.route_blocked_since = None;
            }
            close(player);
            self.goal = Some(stand);
            self.note("Stepping into position to place crafting table");
            return Ok(false);
        }

        self.craft_state.route_blocked_since = None;
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.goal = None;
            self.note("Moving crafting table into the hotbar");
            return Ok(false);
        }
        self.goal = None;
        if now >= self.next_action {
            self.use_block = Some((ground, true));
            self.use_face = None;
            self.placing_table = true;
            self.note("Placing crafting table at the adopted house");
        }
        Ok(false)
    }

    fn record_placed_table(&mut self, dest: [i32; 3], dimension: i32) {
        self.table = Some(dest);
        self.table_dimension = Some(dimension);
        self.table_misses = 0;
        self.table_use_attempts = 0;
        if !self
            .camp
            .owned
            .iter()
            .any(|(cell, kind)| *cell == dest && kind == "minecraft:crafting_table")
        {
            self.camp
                .owned
                .push((dest, "minecraft:crafting_table".to_owned()));
        }
        self.events.push(json!({
            "kind": "crafting_table_placed",
            "position": dest,
            "dimension": dimension,
        }));
    }

    fn table_spot_still_valid(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        dest: [i32; 3],
        ground: [i32; 3],
        now: Duration,
    ) -> bool {
        use sim::CollisionWorld;
        if self.rejected.iter().any(|(c, until)| *c == dest && *until > now) {
            return false;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        if !replaceable_for_table(stream, collisions, &world, dest) {
            return false;
        }
        let Some(ground_id) = terrain::identifier(stream, collisions, ground) else {
            return false;
        };
        if is_interactive_ground(ground_id) {
            return false;
        }
        let Ok(sample) = world.block_physics(ground) else {
            return false;
        };
        !sample.layers.iter().any(|l| l.fluid_height_blocks > 0.)
            && terrain::top_face(&world, ground).is_some()
    }

    /// Finds an already-empty placement cell inside or right next to the adopted
    /// house without breaking any block or clicking interactive containers.
    fn find_table_placement(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        home_anchor: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<([i32; 3], [i32; 3], [f32; 3])> {
        let Some(home) = home_anchor else {
            return terrain::placement(stream, collisions, feet)
                .map(|(ground, dest)| (dest, ground, feet));
        };
        let home_cell = home.map(|v| v.floor() as i32);
        let shelter_mouth = self.shelter.as_ref().map(|s| s.mouth);
        let mut best: Option<((u8, i32), [i32; 3], [i32; 3], [f32; 3])> = None;

        for dy in -2_i32..=2 {
            for dx in -6_i32..=6 {
                for dz in -6_i32..=6 {
                    let dest = [home_cell[0] + dx, home_cell[1] + dy, home_cell[2] + dz];
                    if shelter_mouth == Some(dest) {
                        continue;
                    }
                    let near_door = (-1..=1).any(|ox| {
                        (-1..=1).any(|oz| {
                            terrain::identifier(
                                stream,
                                collisions,
                                [dest[0] + ox, dest[1], dest[2] + oz],
                            )
                            .is_some_and(door)
                        })
                    });
                    if near_door {
                        continue;
                    }
                    let ground = [dest[0], dest[1] - 1, dest[2]];
                    if !self.table_spot_still_valid(stream, collisions, dest, ground, now) {
                        continue;
                    }
                    let stand = if !overlaps_player(feet, dest)
                        && Self::sees_top(stream, collisions, ground, feet).0
                    {
                        feet
                    } else if let Some(s) = terrain::stand_beside(stream, collisions, dest, feet) {
                        s
                    } else {
                        continue;
                    };
                    let in_cavity = self
                        .shelter
                        .as_ref()
                        .is_some_and(|s| s.cavity.contains(&dest));
                    let walls = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                        .into_iter()
                        .filter(|&(wx, wz)| {
                            terrain::identifier(
                                stream,
                                collisions,
                                [dest[0] + wx, dest[1], dest[2] + wz],
                            )
                            .is_some_and(terrain::is_constructed)
                        })
                        .count();
                    let home_d = horizontal_dist(home, cell_center(dest));
                    let tier = if in_cavity || (home_d <= 4. && walls >= 2) {
                        0
                    } else if home_d <= 4. {
                        1
                    } else {
                        2
                    };
                    let feet_d = horizontal_dist(feet, stand);
                    let score = (
                        tier,
                        (home_d * 10.) as i32 + dy.abs() * 15 + (feet_d * 2.) as i32,
                    );
                    if best.is_none_or(|(b, _, _, _)| score < b) {
                        best = Some((score, dest, ground, stand));
                    }
                }
            }
        }
        best.map(|(_, dest, ground, stand)| (dest, ground, stand))
            .or_else(|| {
                terrain::placement(stream, collisions, feet)
                    .map(|(ground, dest)| (dest, ground, feet))
            })
    }
}
