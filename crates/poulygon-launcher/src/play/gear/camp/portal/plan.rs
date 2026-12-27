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

/// Maximum vertical depth of a stone foundation pier beneath a sloped monument
/// cell before giving up on that column.
const MAX_PIER_DEPTH: i32 = 18;
/// Lowest Y allowed for a foundation pier block.
const MIN_PIER_Y: i32 = 46;

pub(super) fn build_plan_for_anchor(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    anchor: MonumentAnchor,
    include_hilltop: bool,
    include_piers: bool,
    own: &[[i32; 3]],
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

    // Foundation plinth piers: on sloped hillsides, monument cells can float
    // above natural ground. Emit pure-air stone pier cells bottom-up from natural
    // solid ground beneath each floating column so lower tiers support and
    // unlock the rest of the monument without modifying terrain. A non-own
    // constructed block ends the shaft; we never place on or against it.
    if include_piers {
        let mut piers: Vec<([i32; 3], Material)> = Vec::new();
        let mut seen_columns: Vec<(i32, i32)> = Vec::new();
        let mut base: Vec<[i32; 3]> = plan
            .iter()
            .filter(|(_, mat)| !matches!(mat, Material::Torch))
            .map(|(p, _)| *p)
            .collect();
        base.sort_by_key(|p| (p[0], p[2], p[1]));
        for p in base {
            let col = (p[0], p[2]);
            if seen_columns.contains(&col) {
                continue;
            }
            seen_columns.push(col);
            let p_id = terrain::identifier(stream, collisions, p);
            let p_is_open_or_ours = p_id == Some("minecraft:air")
                || (own.contains(&p) && p_id.is_some_and(is_solid_monument_block));
            if !p_is_open_or_ours {
                continue;
            }
            let min_y = (p[1] - MAX_PIER_DEPTH).max(MIN_PIER_Y);
            let mut col_pier: Vec<[i32; 3]> = Vec::new();
            let mut grounded = false;
            for y in (min_y..p[1]).rev() {
                let cell = [p[0], y, p[2]];
                match terrain::identifier(stream, collisions, cell) {
                    Some("minecraft:air") => col_pier.push(cell),
                    Some(id) if own.contains(&cell) && is_solid_monument_block(id) => {
                        col_pier.push(cell);
                    }
                    Some(id) if terrain::natural_solid(id) => {
                        grounded = true;
                        break;
                    }
                    _ => break,
                }
            }
            if grounded && !col_pier.is_empty() {
                for cell in col_pier.into_iter().rev() {
                    if !piers.iter().any(|(q, _)| *q == cell)
                        && !plan.iter().any(|(q, _)| *q == cell)
                    {
                        piers.push((cell, Material::Stone));
                    }
                }
            }
        }
        if !piers.is_empty() {
            piers.sort_by_key(|(p, _)| (p[1], p[0], p[2]));
            piers.extend(plan);
            plan = piers;
        }
    }

    plan.sort_by_key(|(p, _)| p[1]);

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

/// Checks whether any non-own constructed block sits within `radius` (and
/// `dy in -2..=4`) of `p`. Uses the empty-exempt fast path (`TerrainCache`)
/// whenever no block in `own` lies near `p`, avoiding uncached full-box scans.
/// Unlike digging/excavation guards, monument placement never breaks blocks and
/// only places into air, so deep underground excavation buffers (`threatens_structure`)
/// do not apply.
pub(super) fn cell_near_constructed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    radius: i32,
    own: &[[i32; 3]],
) -> bool {
    let has_local_own = own.iter().any(|q| {
        (q[0] - p[0]).abs() <= radius
            && (q[2] - p[2]).abs() <= radius
            && (q[1] - p[1]).abs() <= 4
    });
    let exempt: &[[i32; 3]] = if has_local_own { own } else { &[] };
    terrain::constructed_near_exempt(stream, collisions, p, radius, exempt)
}

#[derive(Clone, PartialEq, Eq)]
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
    pub support: [i32; 3],
    pub face: u8,
    pub stand: [f32; 3],
    pub mat: Material,
    pub item: String,
}

#[derive(Clone, Debug)]
pub(super) struct MonumentSupport {
    pub cell: [i32; 3],
    pub anchor: [i32; 3],
    pub face: u8,
    pub stand: [f32; 3],
    pub target: [i32; 3],
    pub block: String,
}

/// Whether the eye of a player standing at `feet` sees `aim` on `face` of
/// `block` within interaction reach, using an already-open `PaletteWorld`.
fn sees_aim_in(
    world: &sim::PaletteWorld<'_>,
    aim: [f32; 3],
    block: [i32; 3],
    face: u8,
    feet: [f32; 3],
) -> bool {
    let eye = [feet[0], feet[1] + 1.62, feet[2]];
    let delta: [f32; 3] = std::array::from_fn(|i| aim[i] - eye[i]);
    let distance = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !(0.01..=super::super::super::INTERACTION_DISTANCE).contains(&distance) {
        return false;
    }
    let hit = world
        .block_interaction_ray_current(
            sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
            sim::Vec3::new(
                (delta[0] / distance).into(),
                (delta[1] / distance).into(),
                (delta[2] / distance).into(),
            ),
            f64::from(distance) + 0.01,
        )
        .ok()
        .flatten();
    hit.is_some_and(|h| h.block_pos == block && h.face == face)
}

/// Whether the eye of a player standing at `feet` sees `face` of `block`
/// within interaction reach, without another block getting in the way.
pub(super) fn sees_face(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    block: [i32; 3],
    face: u8,
    feet: [f32; 3],
) -> bool {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    sees_aim_in(&world, terrain::face_center(block, face), block, face, feet)
}

/// Stand beside `cell` from which `face` of `anchor` is visible within reach.
pub(super) fn foundation_stand(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
    anchor: [i32; 3],
    face: u8,
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let aim = terrain::face_center(anchor, face);
    let target_y = cell[1] as f32;
    let mut best: Option<([f32; 3], f32)> = None;
    for dx in -3_i32..=3 {
        for dz in -3_i32..=3 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let col_gap = (dx as f32).hypot(dz as f32);
            if !(0.95..=3.8).contains(&col_gap) {
                continue;
            }
            let cx = cell[0] as f32 + dx as f32 + 0.5;
            let cz = cell[2] as f32 + dz as f32 + 0.5;
            let mut seen = [[0u32; 3]; 6];
            let mut seen_len = 0usize;
            for offset in [0.0_f32, 1.0, 2.0, -1.0, -2.0, 3.0] {
                let Some(stand) = crate::play::observer::navigation::standing_with_drop(
                    &world,
                    cx,
                    cz,
                    target_y + offset,
                    4.0,
                ) else {
                    continue;
                };
                let bits = [stand[0].to_bits(), stand[1].to_bits(), stand[2].to_bits()];
                if seen[..seen_len].contains(&bits) {
                    continue;
                }
                seen[seen_len] = bits;
                seen_len += 1;
                let dy = stand[1] - target_y;
                if !(-2.55..=3.0).contains(&dy) || overlaps_player(stand, cell) {
                    continue;
                }
                let gap = (stand[0] - (cell[0] as f32 + 0.5))
                    .hypot(stand[2] - (cell[2] as f32 + 0.5));
                if !(0.95..=3.8).contains(&gap) {
                    continue;
                }
                let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                    + dy.abs() * 2.0
                    + (gap - 2.0).abs();
                if best.is_some_and(|(_, b)| cost >= b) {
                    continue;
                }
                let stand_support = [
                    stand[0].floor() as i32,
                    (stand[1] - 0.1).floor() as i32,
                    stand[2].floor() as i32,
                ];
                if terrain::identifier(stream, collisions, stand_support)
                    .is_some_and(|id| id.ends_with("_leaves"))
                {
                    continue;
                }
                if !sees_aim_in(&world, aim, anchor, face, stand) {
                    continue;
                }
                best = Some((stand, cost));
            }
        }
    }
    best.map(|(p, _)| p)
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
/// onto `[target[0], target[1] - 1, target[2]]`. Scans multiple elevations so
/// sloped hillside ledges above or slightly below `target` remain usable.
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
    let aim = terrain::top_face(&world, ground)?;
    let target_y = target[1] as f32;
    let mut best: Option<([f32; 3], f32)> = None;
    for dx in -3_i32..=3 {
        for dz in -3_i32..=3 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let col_gap = (dx as f32).hypot(dz as f32);
            if !(0.95..=3.8).contains(&col_gap) {
                continue;
            }
            let cx = target[0] as f32 + dx as f32 + 0.5;
            let cz = target[2] as f32 + dz as f32 + 0.5;
            let mut seen = [[0u32; 3]; 6];
            let mut seen_len = 0usize;
            for offset in [0.0_f32, 1.0, 2.0, -1.0, -2.0, 3.0] {
                let Some(stand) = crate::play::observer::navigation::standing_with_drop(
                    &world,
                    cx,
                    cz,
                    target_y + offset,
                    4.0,
                ) else {
                    continue;
                };
                let bits = [stand[0].to_bits(), stand[1].to_bits(), stand[2].to_bits()];
                if seen[..seen_len].contains(&bits) {
                    continue;
                }
                seen[seen_len] = bits;
                seen_len += 1;
                let dy = stand[1] - target_y;
                if !(-2.55..=3.0).contains(&dy) || overlaps_player(stand, target) {
                    continue;
                }
                let gap = (stand[0] - (target[0] as f32 + 0.5))
                    .hypot(stand[2] - (target[2] as f32 + 0.5));
                if !(0.95..=3.8).contains(&gap) {
                    continue;
                }
                let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                    + dy.abs() * 2.0
                    + (gap - 2.0).abs();
                if best.is_some_and(|(_, b)| cost >= b) {
                    continue;
                }
                let stand_support = [
                    stand[0].floor() as i32,
                    (stand[1] - 0.1).floor() as i32,
                    stand[2].floor() as i32,
                ];
                if terrain::identifier(stream, collisions, stand_support)
                    .is_some_and(|id| id.ends_with("_leaves"))
                {
                    continue;
                }
                if !sees_aim_in(&world, aim, ground, 1, stand) {
                    continue;
                }
                best = Some((stand, cost));
            }
        }
    }
    best.map(|(p, _)| p)
}

/// Logs a concise cell-by-cell status summary for the active monument anchor.
pub(super) fn log_site_diagnostics(
    gear: &Gear,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    anchor: MonumentAnchor,
    own: &[[i32; 3]],
    exempt: &[[i32; 3]],
) {
    let (motif, plan) =
        build_plan_for_anchor(stream, collisions, anchor, !gear.home_adopted_now(), true, own);
    let center = anchor.center_pos();
    let mut placed = 0usize;
    let mut air = 0usize;
    let mut torch_air = 0usize;
    let mut safe_non_torch = 0usize;
    let mut stand_ok_non_torch = 0usize;
    let mut no_support = 0usize;
    let mut near_house = 0usize;
    let mut near_constructed = 0usize;
    let mut first_blocker: Option<(String, [i32; 3])> = None;
    let mut first_safe: Option<[i32; 3]> = None;
    let mut unsupported_samples: Vec<([i32; 3], String, bool)> = Vec::new();
    let mut non_air = 0usize;
    for (p, mat) in plan {
        let owned = own.contains(&p);
        match terrain::identifier(stream, collisions, p) {
            Some(id) if owned && is_monument_block(id, mat) => placed += 1,
            Some("minecraft:air") => {
                air += 1;
                if matches!(mat, Material::Torch) {
                    torch_air += 1;
                    continue;
                }
                if gear.home_adopted_now() && gear.too_close_to_adopted_house(p) {
                    near_house += 1;
                    continue;
                }
                let ground = [p[0], p[1] - 1, p[2]];
                let gid = terrain::identifier(stream, collisions, ground);
                let supported = gid.is_some_and(terrain::natural_solid)
                    || (own.contains(&ground)
                        && gid.is_some_and(|id| is_solid_monument_block(id) || terrain::natural_solid(id)));
                if !supported {
                    no_support += 1;
                    if unsupported_samples.len() < 8 {
                        unsupported_samples.push((
                            p,
                            gid.unwrap_or("unloaded").to_owned(),
                            monument_stand_beside(stream, collisions, p, center).is_some(),
                        ));
                    }
                } else if cell_near_constructed(stream, collisions, p, 3, exempt)
                    || cell_near_constructed(stream, collisions, ground, 3, exempt)
                {
                    near_constructed += 1;
                    if first_blocker.is_none() {
                        first_blocker = terrain::first_constructed(stream, collisions, p, exempt)
                            .or_else(|| terrain::first_constructed(stream, collisions, ground, exempt));
                    }
                } else if gear.monument_cell_safe(stream, collisions, p, own, exempt) {
                    safe_non_torch += 1;
                    if monument_stand_beside(stream, collisions, p, center).is_some() {
                        stand_ok_non_torch += 1;
                        if first_safe.is_none() {
                            first_safe = Some(p);
                        }
                    }
                }
            }
            Some(_) => non_air += 1,
            None => {}
        }
    }
    eprintln!(
        "Monument: site anchor={:?} facing={:?} motif={} placed={} air={} torch_air={} safe={} stand_ok={} no_support={} near_house={} near_constructed={} non_air={} exempt={} first_safe={:?} first_blocker={:?} unsupported={:?}",
        anchor.origin,
        anchor.facing,
        motif.short_label(),
        placed,
        air,
        torch_air,
        safe_non_torch,
        stand_ok_non_torch,
        no_support,
        near_house,
        near_constructed,
        non_air,
        exempt.len(),
        first_safe,
        first_blocker,
        unsupported_samples
    );
    tracing::info!(
        origin = ?anchor.origin,
        facing = ?anchor.facing,
        motif = motif.short_label(),
        placed,
        air,
        torch_air,
        safe_non_torch,
        stand_ok_non_torch,
        no_support,
        near_house,
        near_constructed,
        non_air,
        ?first_blocker,
        "Monument site diagnostics"
    );
}
