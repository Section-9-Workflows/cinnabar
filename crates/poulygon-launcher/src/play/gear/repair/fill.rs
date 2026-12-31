//! Fill inventory predicates, doorway-plug reserves and natural fill gathering.

use super::super::strategy::Objective;
use super::super::{Gear, crafting, items, select_tool, terrain};
use crate::play::observer::pathfind::SkillOutcome;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

/// Solid blocks a fill may use, most expendable first.
const FILL_PRIORITY: &[&str] = &[
    "minecraft:cobblestone",
    "minecraft:stone",
    "minecraft:cobbled_deepslate",
    "minecraft:deepslate",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
    "minecraft:dirt",
    "minecraft:sand",
    "minecraft:gravel",
];

/// Blocks accepted by `place_fill_inventory` when plugging room 0's doorway at dusk.
fn is_plug_fill(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:coarse_dirt"
            | "minecraft:rooted_dirt"
            | "minecraft:podzol"
            | "minecraft:mud"
            | "minecraft:cobblestone"
            | "minecraft:cobbled_deepslate"
            | "minecraft:granite"
            | "minecraft:diorite"
            | "minecraft:andesite"
            | "minecraft:tuff"
            | "minecraft:netherrack"
    )
}

/// Blocks the doorway plug and the pocket roof can place.
pub(in crate::play::gear) fn plug_fill_carried(player: &PlayerState) -> usize {
    fill_counts(player).1
}

/// Carried `(shell_fill, doorway_plug_fill)` block totals.
pub(super) fn fill_counts(player: &PlayerState) -> (usize, usize) {
    let mut shell = 0;
    let mut plug = 0;
    for (_, id, n) in items(player) {
        if n == 0 {
            continue;
        }
        if FILL_PRIORITY.contains(&id) {
            shell += n as usize;
        }
        if is_plug_fill(id) {
            plug += n as usize;
        }
    }
    (shell, plug)
}

/// Choose one carried shell-repair fill block while preserving at least
/// `plug_reserve` doorway-plug blocks when room 0 has no door.
pub(super) fn fill_material_shell_reserved(
    player: &PlayerState,
    plug_reserve: usize,
) -> Option<(u8, String)> {
    let (_, plug_count) = fill_counts(player);
    let carried: Vec<(u8, &str)> = items(player)
        .filter(|(_, _, count)| *count > 0)
        .map(|(slot, id, _)| (slot, id))
        .collect();
    for wanted in FILL_PRIORITY {
        if plug_reserve > 0 && is_plug_fill(wanted) && plug_count <= plug_reserve {
            continue;
        }
        if let Some((slot, _)) = carried.iter().find(|(_, id)| id == wanted) {
            return Some((*slot, (*wanted).to_string()));
        }
    }
    None
}

/// Carried blocks a roof may use, in fill order. Sand and gravel fall out of
/// a roof, and the doorway reserve stays untouched. Returns `(slot, id, count)`.
fn roof_stock(player: &PlayerState, plug_reserve: usize) -> Vec<(u8, &'static str, usize)> {
    let (_, plug_count) = fill_counts(player);
    let mut spare_plugs = plug_count.saturating_sub(plug_reserve);
    let carried: Vec<(u8, &str, u32)> = items(player).filter(|(_, _, n)| *n > 0).collect();
    let mut stock = Vec::new();
    for &wanted in FILL_PRIORITY {
        if !terrain::shelter_shell_solid(wanted) {
            continue;
        }
        for &(slot, id, n) in &carried {
            if id != wanted {
                continue;
            }
            let mut usable = n as usize;
            if is_plug_fill(wanted) {
                usable = usable.min(spare_plugs);
                spare_plugs -= usable;
            }
            if usable > 0 {
                stock.push((slot, wanted, usable));
            }
        }
    }
    stock
}

pub(super) fn roof_material(player: &PlayerState, plug_reserve: usize) -> Option<u8> {
    roof_stock(player, plug_reserve).first().map(|(slot, _, _)| *slot)
}

pub(super) fn roof_material_count(player: &PlayerState, plug_reserve: usize) -> usize {
    roof_stock(player, plug_reserve).iter().map(|(_, _, n)| n).sum()
}

/// Blocks for a temporary pillar that come out again quickly and that the
/// digging guard accepts as our own.
fn pillar_stock(player: &PlayerState, plug_reserve: usize) -> Vec<(u8, &'static str, usize)> {
    let pickaxe = items(player).any(|(_, id, n)| n > 0 && id.ends_with("_pickaxe"));
    let mut stock: Vec<_> = roof_stock(player, plug_reserve)
        .into_iter()
        .filter(|(_, id, _)| {
            super::super::escape::is_own_plug_block(id) && (pickaxe || *id == "minecraft:dirt")
        })
        .collect();
    stock.sort_by_key(|(_, id, _)| *id != "minecraft:dirt");
    stock
}

pub(super) fn pillar_material(player: &PlayerState, plug_reserve: usize) -> Option<u8> {
    pillar_stock(player, plug_reserve).first().map(|(slot, _, _)| *slot)
}

pub(super) fn pillar_material_count(player: &PlayerState, plug_reserve: usize) -> usize {
    pillar_stock(player, plug_reserve).iter().map(|(_, _, n)| n).sum()
}

pub(in crate::play::gear) fn fill_material_shell(player: &PlayerState) -> Option<(u8, String)> {
    fill_material_shell_reserved(player, 0)
}

pub(in crate::play::gear) fn fill_material(player: &PlayerState) -> Option<(u8, String)> {
    if let Some(found) = fill_material_shell_reserved(player, 0) {
        return Some(found);
    }
    items(player)
        .find(|(_, id, count)| *count > 0 && (id.ends_with("_planks") || id.ends_with("_log")))
        .map(|(slot, id, _)| (slot, id.to_string()))
}

pub(in crate::play::gear) fn placeable_count(player: &PlayerState) -> u32 {
    items(player)
        .filter(|(_, id, count)| {
            *count > 0
                && (FILL_PRIORITY.contains(id)
                    || id.ends_with("_planks")
                    || id.ends_with("_log"))
        })
        .map(|(_, _, count)| count)
        .sum()
}

impl Gear {
    /// Doorway-plug fill reserve (2 blocks for mouth and head when room 0 has
    /// no door) and total fill target for `open_holes` plus that reserve.
    pub(super) fn shell_fill_demand(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        open_holes: Option<usize>,
    ) -> (usize, usize) {
        let dim = stream.current_dimension();
        let site = self.shelter.as_ref().filter(|s| s.dimension == dim);
        let plug_reserve = if site.is_some_and(|s| !s.has_door(stream, collisions)) {
            2
        } else {
            0
        };
        let holes = open_holes.unwrap_or_else(|| {
            site.filter(|s| s.loaded(stream, collisions))
                .map(|s| s.shell_holes(stream, collisions).len())
                .unwrap_or(0)
        });
        ((holes + plug_reserve).max(1), plug_reserve)
    }

    pub(in crate::play::gear) fn gather_fill_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let (target_fill, plug_reserve) = self.shell_fill_demand(stream, collisions, None);
        self.gather_fill_target(
            stream,
            collisions,
            player,
            feet,
            now,
            target_fill,
            plug_reserve,
        )
    }

    /// Gather nearby natural fill until the player holds at least `target_fill`
    /// shell blocks and `plug_reserve` doorway-plug blocks, or the batch timer ends.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn gather_fill_target(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        target_fill: usize,
        plug_reserve: usize,
    ) -> bool {
        if self.dark || self.dusk_near {
            self.fill_gather_until = None;
            self.last_fill_dig = None;
            return false;
        }
        if self.fill_gather_until.is_some_and(|until| now >= until) {
            self.fill_gather_until = None;
        }
        let (shell_carried, plug_carried) = fill_counts(player);
        let inside_home = self.shelter.as_ref().is_some_and(|site| {
            site.dimension == stream.current_dimension() && site.contains(feet)
        });
        if inside_home
            && plug_reserve > 0
            && plug_carried < plug_reserve
            && self.tick_inside_fill(
                stream,
                collisions,
                player,
                feet,
                now,
                super::super::shelter::InsideFillNeed::DirtReserve {
                    needed: plug_reserve,
                },
            )
        {
            return true;
        }
        if self.fill_gather_until.is_none()
            || (shell_carried >= target_fill && plug_carried >= plug_reserve)
            || self.repair.is_some()
        {
            self.last_fill_dig = None;
            return false;
        }
        let Some(home) = self.menu_state.home else {
            self.last_fill_dig = None;
            return false;
        };
        if let Some((cell, started)) = self.last_fill_dig
            && now.saturating_sub(started) >= Duration::from_secs(15)
        {
            self.rejected.push((cell, now + Duration::from_secs(180)));
            self.last_fill_dig = None;
            self.mine = None;
            self.mine_exact = false;
            self.clear_pathfind_flags();
        }
        // Keep one chosen fill cell until it is broken, invalidated,
        // unreachable, or its reject timer fires; re-scanning every tick
        // flipped targets whenever feet.y crossed an integer boundary.
        let pinned = self.last_fill_dig.map(|(c, _)| c);
        let Some((cell, id)) = self.natural_fill_cell(
            stream,
            collisions,
            player,
            feet,
            14,
            22.,
            Some(home),
            pinned,
            now,
        ) else {
            self.last_fill_dig = None;
            return false;
        };
        if self.last_fill_dig.is_none_or(|(c, _)| c != cell) {
            self.last_fill_dig = Some((cell, now));
            self.home_bed_diagnostic(
                "home_fill_gathered",
                serde_json::Value::Null,
                serde_json::json!({
                    "cell": cell,
                    "block": id,
                    "carried": shell_carried,
                    "target": target_fill,
                    "plug_reserve": plug_reserve,
                }),
                "no_fill_material",
                Some(feet),
                now,
            );
        }
        let center = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
        let eye = [feet[0], feet[1] + 1.62, feet[2]];
        let dist = ((center[0] - eye[0]).powi(2)
            + (center[1] + 0.5 - eye[1]).powi(2)
            + (center[2] - eye[2]).powi(2))
        .sqrt();
        if dist > 4.0 {
            self.mine = None;
            self.mine_exact = false;
            self.pathfind.start_go_to(center, 2.0, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Walking to natural ground beside home for shell repair",
            );
            if matches!(outcome, SkillOutcome::Failed { .. }) {
                self.rejected.push((cell, now + Duration::from_secs(180)));
                self.last_fill_dig = None;
                self.mine = None;
                self.mine_exact = false;
                self.clear_pathfind_flags();
            }
        } else {
            self.clear_pathfind_flags();
            self.goal = None;
            self.mine = Some(cell);
            self.mine_exact = true;
            select_tool(
                player,
                if id == "minecraft:stone" {
                    "_pickaxe"
                } else {
                    "_shovel"
                },
            );
        }
        self.pursue(
            Objective::SecureShelter,
            "Gathering natural fill for our home shell",
        );
        self.note("Digging natural ground beside home for shell repair");
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn natural_fill_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        radius: i32,
        max_home_dist: f32,
        home: Option<[f32; 3]>,
        pinned: Option<[i32; 3]>,
        now: Duration,
    ) -> Option<([i32; 3], String)> {
        let dim = stream.current_dimension();
        let own = self.own_structure_cells(dim);
        let shell = self.refuge_shell(dim);
        let has_pick = items(player)
            .any(|(_, id, count)| count > 0 && crafting::is_stone_or_better_pickaxe(id));
        let valid_fill = |cell: [i32; 3]| -> Option<String> {
            let center = [
                cell[0] as f32 + 0.5,
                cell[1] as f32,
                cell[2] as f32 + 0.5,
            ];
            if home.is_some_and(|h| crafting::table::horizontal_dist(center, h) > max_home_dist) {
                return None;
            }
            let id = terrain::identifier(stream, collisions, cell)?;
            let natural = matches!(
                id,
                "minecraft:dirt" | "minecraft:coarse_dirt" | "minecraft:grass_block"
            ) || (has_pick && id == "minecraft:stone");
            let protects_home = self
                .shelter
                .as_ref()
                .is_some_and(|s| s.dimension == dim && s.near_shell(cell));
            if !natural
                || own.contains(&cell)
                || shell.contains(&cell)
                || protects_home
                || terrain::first_constructed(stream, collisions, cell, &[]).is_some()
                || self
                    .rejected
                    .iter()
                    .any(|(c, until)| *until > now && *c == cell)
            {
                return None;
            }
            let above = [cell[0], cell[1] + 1, cell[2]];
            if terrain::identifier(stream, collisions, above)
                .is_some_and(|above_id| above_id != "minecraft:air")
            {
                return None;
            }
            Some(id.to_owned())
        };
        if let Some(cell) = pinned
            && let Some(id) = valid_fill(cell)
        {
            return Some((cell, id));
        }
        let base = feet.map(|v| v.floor() as i32);
        let mut best: Option<(f32, [i32; 3], String)> = None;
        for dy in -3_i32..=2 {
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                    let Some(id) = valid_fill(cell) else {
                        continue;
                    };
                    let center = [
                        cell[0] as f32 + 0.5,
                        cell[1] as f32,
                        cell[2] as f32 + 0.5,
                    ];
                    let mut cost = crafting::table::horizontal_dist(feet, center)
                        + (feet[1] - center[1]).abs() * 2.;
                    if let Some(h) = home {
                        let foot_dist = crafting::table::horizontal_dist(feet, h);
                        let cell_dist = crafting::table::horizontal_dist(center, h);
                        if cell_dist > foot_dist + 1. {
                            cost += (cell_dist - foot_dist) * 2.;
                        }
                    }
                    if best.as_ref().is_none_or(|(b, _, _)| cost < *b) {
                        best = Some((cost, cell, id));
                    }
                }
            }
        }
        best.map(|(_, cell, id)| (cell, id))
    }

    pub(in crate::play::gear) fn respawn_fill_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.respawn_fill_until.is_none()
            || now >= self.respawn_fill_until.unwrap_or(now)
            || self.at_home(feet)
            || self.repair.is_some()
            || placeable_count(player) >= 16
        {
            self.respawn_fill_until = None;
            return;
        }
        if self.respawn_fill_count >= 24 {
            self.respawn_fill_until = None;
            return;
        }
        let home = self.menu_state.home;
        let max_home_dist = home
            .map(|h| crafting::table::horizontal_dist(feet, h) + 4.)
            .unwrap_or(24.)
            .min(96.);
        let Some((cell, id)) = self.natural_fill_cell(
            stream,
            collisions,
            player,
            feet,
            8,
            max_home_dist,
            home,
            None,
            now,
        ) else {
            return;
        };
        if self
            .last_respawn_fill_dig
            .is_some_and(|(at, c)| c == cell && now.saturating_sub(at) < Duration::from_secs(10))
            && self.mine == Some(cell)
        {
            return;
        }
        let center = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
        self.goal = Some(center);
        self.mine = Some(cell);
        self.mine_exact = true;
        select_tool(
            player,
            if id == "minecraft:stone" {
                "_pickaxe"
            } else {
                "_shovel"
            },
        );
        self.pursue(Objective::SecureShelter, "Gathering fill after respawn");
        self.note("Gathering natural ground for the trip home");
        if self
            .last_respawn_fill_dig
            .is_none_or(|(at, c)| c != cell || now.saturating_sub(at) >= Duration::from_secs(10))
        {
            self.last_respawn_fill_dig = Some((now, cell));
            self.respawn_fill_count += 1;
            self.home_bed_diagnostic(
                "respawn_fill_gather",
                serde_json::Value::Null,
                serde_json::json!({
                    "cell": cell,
                    "block": id,
                    "carried": placeable_count(player),
                    "cap": 24,
                    "home_distance": home
                        .map(|h| crafting::table::horizontal_dist(feet, h)),
                }),
                "respawn_fill",
                Some(feet),
                now,
            );
        }
    }
}
