//! Deterministic hillside monument plans and block-material definitions.
//!
//! Each anchor hashes deterministically into one of four terraced motifs,
//! ordered bottom-up so lower tiers act as walkable scaffolding for higher
//! tiers without modifying terrain.
use super::super::super::crafting::table::overlaps_player;
use super::super::super::terrain;
use super::super::super::Gear;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::{Deserialize, Serialize};

/// Persisted origin and facing of the monument so restarts build the same site.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(in super::super::super) struct MonumentAnchor {
    pub dimension: i32,
    pub origin: [i32; 3],
    pub facing: [i32; 2],
}

/// Server-confirmed monument block placement record, persisted in `Camp`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonumentPlacement {
    pub time: u64,
    pub position: [i32; 3],
    pub block: String,
}

impl MonumentAnchor {
    pub(super) fn cell(self, depth: i32, height: i32, across: i32) -> [i32; 3] {
        [
            self.origin[0] + depth * self.facing[0] - across * self.facing[1],
            self.origin[1] + height,
            self.origin[2] + depth * self.facing[1] + across * self.facing[0],
        ]
    }

    pub(super) fn center_pos(self) -> [f32; 3] {
        [
            self.origin[0] as f32 + 0.5,
            self.origin[1] as f32,
            self.origin[2] as f32 + 0.5,
        ]
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Material {
    Stone,
    Timber,
    Accent,
    Torch,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Motif {
    TwinSpireZiggurat,
    WatchtowerArch,
    SteppedTemple,
    TimberKeep,
}

impl Motif {
    pub(super) fn from_mouth(mouth: [i32; 3]) -> Self {
        let hash = (mouth[0].wrapping_mul(73856093))
            ^ (mouth[1].wrapping_mul(19349663))
            ^ (mouth[2].wrapping_mul(83492791));
        match hash.rem_euclid(4) {
            0 => Self::TwinSpireZiggurat,
            1 => Self::WatchtowerArch,
            2 => Self::SteppedTemple,
            _ => Self::TimberKeep,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::TwinSpireZiggurat => "twin-spire ziggurat facade",
            Self::WatchtowerArch => "cliffside watchtower & grand arch",
            Self::SteppedTemple => "stepped mountain temple facade",
            Self::TimberKeep => "timber-and-stone hillside keep",
        }
    }

    pub(super) fn short_label(self) -> &'static str {
        match self {
            Self::TwinSpireZiggurat => "Ziggurat",
            Self::WatchtowerArch => "Watchtower",
            Self::SteppedTemple => "Temple",
            Self::TimberKeep => "Timber Keep",
        }
    }
}

fn find_hilltop_crest(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    anchor: MonumentAnchor,
) -> Option<[i32; 3]> {
    for depth in 1..=4 {
        for across in [0, -1, 1] {
            let base = anchor.cell(depth, 0, across);
            let mut top_natural = None;
            for dy in 2..=9 {
                let p = [base[0], base[1] + dy, base[2]];
                if terrain::identifier(stream, collisions, p).is_some_and(terrain::natural_solid) {
                    top_natural = Some(dy);
                }
            }
            let Some(ground_dy) = top_natural else {
                continue;
            };
            let crest = [base[0], base[1] + ground_dy + 1, base[2]];
            let open_above = (0..=3).all(|h| {
                terrain::identifier(stream, collisions, [crest[0], crest[1] + h, crest[2]])
                    .is_some_and(|id| {
                        id == "minecraft:air"
                            || id == "minecraft:torch"
                            || id == "minecraft:cobblestone"
                            || super::super::super::planks(id)
                            || super::super::super::log(id)
                    })
            });
            if open_above {
                return Some(crest);
            }
        }
    }
    None
}

pub(super) fn build_plan_for_anchor(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    anchor: MonumentAnchor,
    include_hilltop: bool,
) -> (Motif, Vec<([i32; 3], Material)>) {
    let motif = Motif::from_mouth(anchor.origin);
    let mut plan: Vec<([i32; 3], Material)> = Vec::with_capacity(48);
    let mut push_rel = |d: i32, h: i32, a: i32, mat: Material| {
        plan.push((anchor.cell(d, h, a), mat));
    };

    // Phase A: Core monumental doorway gateposts (built first, visible immediately).
    for a in [-1, 1] {
        push_rel(-1, 0, a, Material::Stone);
        push_rel(-1, 1, a, Material::Timber);
    }

    // Phase B: Coordinate-seeded architectural signature.
    match motif {
        Motif::TwinSpireZiggurat => {
            for a in [-3, 3] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-2, 0, a, Material::Stone);
                push_rel(-2, 1, a, Material::Torch);
            }
            for a in [-2, 2] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-1, 1, a, Material::Stone);
                push_rel(-2, 0, a, Material::Timber);
            }
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Accent);
                push_rel(-1, 3, a, Material::Stone);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-2, 2] {
                push_rel(-1, 2, a, Material::Timber);
                push_rel(-1, 3, a, Material::Torch);
            }
            for a in [-2, 2] {
                push_rel(-4, 0, a, Material::Stone);
                push_rel(-4, 1, a, Material::Accent);
                push_rel(-4, 2, a, Material::Torch);
            }
        }
        Motif::WatchtowerArch => {
            push_rel(-2, 0, 2, Material::Stone);
            push_rel(-2, 0, 3, Material::Stone);
            push_rel(-1, 0, 3, Material::Stone);
            push_rel(-1, 0, 2, Material::Stone);
            push_rel(-1, 1, 3, Material::Timber);
            push_rel(-1, 1, 2, Material::Stone);
            push_rel(-2, 1, 2, Material::Timber);
            push_rel(-1, 2, 2, Material::Accent);
            push_rel(-1, 2, 1, Material::Stone);
            push_rel(-1, 3, 2, Material::Stone);
            push_rel(-1, 3, 1, Material::Timber);
            push_rel(-1, 4, 2, Material::Torch);
            push_rel(-1, 4, 1, Material::Torch);
            push_rel(-1, 0, -2, Material::Stone);
            push_rel(-1, 1, -2, Material::Timber);
            push_rel(-1, 2, -1, Material::Stone);
            push_rel(-1, 3, -1, Material::Torch);
            push_rel(-3, 0, -2, Material::Stone);
            push_rel(-3, 1, -2, Material::Torch);
            push_rel(-3, 0, 2, Material::Stone);
            push_rel(-3, 1, 2, Material::Torch);
        }
        Motif::SteppedTemple => {
            for a in [-3, -2, 2, 3] {
                push_rel(-1, 0, a, Material::Stone);
            }
            for a in [-2, 2] {
                push_rel(-1, 1, a, Material::Timber);
            }
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Stone);
                push_rel(-1, 3, a, Material::Accent);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-3, 3] {
                push_rel(-1, 1, a, Material::Torch);
            }
            for a in [-3, 3] {
                push_rel(-3, 0, a, Material::Stone);
                push_rel(-3, 1, a, Material::Timber);
                push_rel(-3, 2, a, Material::Stone);
                push_rel(-3, 3, a, Material::Torch);
            }
        }
        Motif::TimberKeep => {
            for a in [-2, 2] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-2, 0, a, Material::Stone);
                push_rel(-1, 1, a, Material::Accent);
                push_rel(-2, 1, a, Material::Timber);
                push_rel(-2, 2, a, Material::Torch);
            }
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Timber);
                push_rel(-1, 3, a, Material::Accent);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-3, 3] {
                push_rel(-3, 0, a, Material::Stone);
                push_rel(-3, 1, a, Material::Accent);
                push_rel(-3, 2, a, Material::Torch);
            }
        }
    }

    // Phase C: Summit Beacon Cairn crowning a self-dug hillside sanctuary.
    if include_hilltop && let Some(crest) = find_hilltop_crest(stream, collisions, anchor) {
        for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            plan.push(([crest[0] + dx, crest[1], crest[2] + dz], Material::Stone));
        }
        plan.push((crest, Material::Stone));
        plan.push(([crest[0], crest[1] + 1, crest[2]], Material::Accent));
        plan.push(([crest[0], crest[1] + 2, crest[2]], Material::Stone));
        plan.push(([crest[0], crest[1] + 3, crest[2]], Material::Torch));
        for (dx, dz) in [(-1, 0), (1, 0)] {
            plan.push((
                [crest[0] + dx, crest[1] + 1, crest[2] + dz],
                Material::Torch,
            ));
        }
    }

    (motif, plan)
}

pub(super) fn is_solid_monument_block(id: &str) -> bool {
    id == "minecraft:cobblestone"
        || super::super::super::planks(id)
        || super::super::super::log(id)
}

pub(super) fn is_monument_block(id: &str, mat: Material) -> bool {
    match mat {
        Material::Torch => id == "minecraft:torch",
        Material::Stone | Material::Timber | Material::Accent => is_solid_monument_block(id),
    }
}

pub(super) fn static_monument_block_id(id: &str) -> Option<&'static str> {
    match id {
        "minecraft:cobblestone" => Some("minecraft:cobblestone"),
        "minecraft:torch" => Some("minecraft:torch"),
        "minecraft:oak_planks" => Some("minecraft:oak_planks"),
        "minecraft:spruce_planks" => Some("minecraft:spruce_planks"),
        "minecraft:birch_planks" => Some("minecraft:birch_planks"),
        "minecraft:jungle_planks" => Some("minecraft:jungle_planks"),
        "minecraft:acacia_planks" => Some("minecraft:acacia_planks"),
        "minecraft:dark_oak_planks" => Some("minecraft:dark_oak_planks"),
        "minecraft:planks" => Some("minecraft:planks"),
        "minecraft:oak_log" => Some("minecraft:oak_log"),
        "minecraft:spruce_log" => Some("minecraft:spruce_log"),
        "minecraft:birch_log" => Some("minecraft:birch_log"),
        "minecraft:log" => Some("minecraft:log"),
        _ => None,
    }
}

pub(super) fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

pub(super) fn is_fluid(id: &str) -> bool {
    matches!(
        id,
        "minecraft:water"
            | "minecraft:flowing_water"
            | "minecraft:lava"
            | "minecraft:flowing_lava"
    )
}

/// Checks whether any non-own constructed block sits within `radius` or
/// structure-guard range of `p`. Uses the empty-exempt fast path (`TerrainCache`)
/// whenever no block in `own` lies near `p`, avoiding uncached full-box scans.
pub(super) fn cell_near_constructed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    radius: i32,
    own: &[[i32; 3]],
) -> bool {
    let check_radius = radius.max(3);
    let has_local_own = own.iter().any(|q| {
        (q[0] - p[0]).abs() <= check_radius
            && (q[2] - p[2]).abs() <= check_radius
            && (q[1] - p[1]).abs() <= 12
    });
    let exempt: &[[i32; 3]] = if has_local_own { own } else { &[] };
    terrain::constructed_near_exempt(stream, collisions, p, radius, exempt)
        || terrain::threatens_structure(stream, collisions, p, exempt)
}

pub(super) struct CarriedMaterials {
    stone: Option<String>,
    timber: Option<String>,
    accent: Option<String>,
    has_torch: bool,
}

impl CarriedMaterials {
    pub(super) fn from_player(player: &PlayerState) -> Self {
        let stone = super::super::super::items(player)
            .find(|(_, id, _)| *id == "minecraft:cobblestone")
            .or_else(|| {
                super::super::super::items(player).find(|(_, id, _)| super::super::super::planks(id))
            })
            .map(|(_, id, _)| id.to_owned());
        let timber = super::super::super::items(player)
            .find(|(_, id, _)| super::super::super::planks(id))
            .or_else(|| {
                super::super::super::items(player).find(|(_, id, _)| *id == "minecraft:cobblestone")
            })
            .map(|(_, id, _)| id.to_owned());
        let accent = super::super::super::items(player)
            .find(|(_, id, _)| super::super::super::log(id))
            .map(|(_, id, _)| id.to_owned())
            .or_else(|| timber.clone())
            .or_else(|| stone.clone());
        let has_torch = super::super::super::count(player, |id| id == "minecraft:torch") > 0;
        Self {
            stone,
            timber,
            accent,
            has_torch,
        }
    }

    pub(super) fn has_any(&self) -> bool {
        self.stone.is_some() || self.timber.is_some() || self.accent.is_some() || self.has_torch
    }

    pub(super) fn for_material(&self, mat: Material) -> Option<&str> {
        match mat {
            Material::Stone => self.stone.as_deref(),
            Material::Timber => self.timber.as_deref(),
            Material::Accent => self.accent.as_deref(),
            Material::Torch => self.has_torch.then_some("minecraft:torch"),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct MonumentTarget {
    pub cell: [i32; 3],
    pub ground: [i32; 3],
    pub stand: [f32; 3],
    pub mat: Material,
    pub item: String,
}

#[derive(Clone, Copy, Debug)]
pub(in super::super::super) struct PortalSummary {
    pub motif: &'static str,
    pub placed: usize,
    pub total: usize,
    pub can_place_more: bool,
}

/// Stand beside `target` at a gap that avoids overlapping `target` even within
/// the walker's 0.7 m arrival tolerance while keeping a clear top-face raycast
/// onto `[target[0], target[1] - 1, target[2]]`.
pub(super) fn monument_stand_beside(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let ground = [target[0], target[1] - 1, target[2]];
    let mut best: Option<([f32; 3], f32)> = None;
    for dx in -3_i32..=3 {
        for dz in -3_i32..=3 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let cx = target[0] as f32 + dx as f32 + 0.5;
            let cz = target[2] as f32 + dz as f32 + 0.5;
            let Some(stand) =
                crate::play::observer::navigation::standing(&world, cx, cz, target[1] as f32)
            else {
                continue;
            };
            if (stand[1] - target[1] as f32).abs() > 1.2 || overlaps_player(stand, target) {
                continue;
            }
            let gap =
                (stand[0] - (target[0] as f32 + 0.5)).hypot(stand[2] - (target[2] as f32 + 0.5));
            if !(1.45..=3.2).contains(&gap) {
                continue;
            }
            if !Gear::sees_top(stream, collisions, ground, stand).0 {
                continue;
            }
            let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2]) + (gap - 2.0).abs();
            if best.is_none_or(|(_, b)| cost < b) {
                best = Some((stand, cost));
            }
        }
    }
    best.map(|(p, _)| p)
}
