//! Which blocks an excavation may cut, and where a cut is safe to make.
use super::terrain;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::CollisionWorld;

pub(super) fn tree_support(id: &str) -> bool {
    id.starts_with("minecraft:") && (id.ends_with("_leaves") || id.ends_with("_log"))
}

pub(super) fn clearable(id: &str) -> bool {
    terrain::natural_solid(id)
        || matches!(id, "minecraft:leaf_litter" | "minecraft:vine")
        || (id.starts_with("minecraft:") && id.ends_with("_leaves"))
}

pub(super) fn soft_clearable(id: &str) -> bool {
    (id.starts_with("minecraft:") && id.ends_with("_leaves"))
        || matches!(
            id,
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:grass"
                | "minecraft:coarse_dirt"
                | "minecraft:podzol"
                | "minecraft:rooted_dirt"
                | "minecraft:sand"
                | "minecraft:red_sand"
                | "minecraft:gravel"
                | "minecraft:clay"
                | "minecraft:mud"
                | "minecraft:snow"
                | "minecraft:snow_layer"
                | "minecraft:leaf_litter"
                | "minecraft:vine"
        )
}

pub(super) fn dry_cut(world: &impl CollisionWorld, target: [i32; 3]) -> bool {
    [
        [0, 0, 0],
        [1, 0, 0],
        [-1, 0, 0],
        [0, 0, 1],
        [0, 0, -1],
        [0, 1, 0],
    ]
    .into_iter()
    .all(|d| {
        world
            .block_physics([target[0] + d[0], target[1] + d[1], target[2] + d[2]])
            .is_ok_and(|s| {
                s.layers.iter().all(|l| {
                    l.fluid_height_blocks <= 0. && !l.flags.contains(sim::BlockPhysicsFlags::LAVA)
                })
            })
    })
}

// Protection belongs to the proposed cut, not every possible exit from the player's cell.
pub(super) fn natural_surroundings(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
) -> bool {
    natural_surroundings_exempt(stream, collisions, target, &[])
}

/// As above, but the bot's own shelter cells (its door, its placed
/// fixtures, its cavity) do not count as protected structures: the
/// safeguard exists for other players' builds, and beside its own
/// door it rejected every recovery climb into the refuge.
pub(super) fn natural_surroundings_exempt(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
) -> bool {
    // A cut can be surrounded by natural blocks on every side
    // and still hollow out the ground under a build above it.
    if terrain::threatens_structure(stream, collisions, target, exempt) {
        return false;
    }
    (-1..=1).all(|x| {
        (-1..=1).all(|z| {
            (-1..=1).all(|y| {
                let cell = [target[0] + x, target[1] + y, target[2] + z];
                exempt.contains(&cell)
                    || terrain::identifier(stream, collisions, cell).is_some_and(|id| {
                        clearable(id)
                            || tree_support(id)
                            || matches!(
                                id,
                                "minecraft:air"
                                    | "minecraft:water"
                                    | "minecraft:flowing_water"
                                    | "minecraft:short_grass"
                                    | "minecraft:tallgrass"
                                    | "minecraft:fern"
                            )
                    })
            })
        })
    })
}

/// Blocks the natural-surroundings rule recognises as natural ground or air.
pub(in crate::play) fn natural_or_air(id: &str, wide: bool) -> bool {
    clearable(id)
        || (wide && soft_clearable(id))
        || tree_support(id)
        || matches!(
            id,
            "minecraft:air"
                | "minecraft:water"
                | "minecraft:flowing_water"
                | "minecraft:short_grass"
                | "minecraft:tallgrass"
                | "minecraft:fern"
        )
}

/// A cell whose block the natural-surroundings rule does not recognise.
fn unrecognised_cell(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
    wide: bool,
    plug_ok: bool,
) -> Option<(String, [i32; 3])> {
    (-1..=1).flat_map(|x| {
        (-1..=1).flat_map(move |z| {
            (-1..=1).map(move |y| [target[0] + x, target[1] + y, target[2] + z])
        })
    })
    .find_map(|cell| {
        if exempt.contains(&cell) {
            return None;
        }
        let Some(id) = terrain::identifier(stream, collisions, cell) else {
            return Some(("unknown".to_owned(), cell));
        };
        // Reopening an own plug ignores a constructed block that only sits at
        // an edge or corner of the 3x3x3 neighbourhood. Face contact and the
        // block above were already refused by own_plug_reopen. Unknown cells
        // and every other unrecognised block still refuse.
        if plug_ok && cell != target {
            let face = cell
                .iter()
                .zip(target.iter())
                .filter(|(a, b)| a != b)
                .count()
                == 1;
            if !face && terrain::is_constructed(id) {
                return None;
            }
        }
        (!natural_or_air(id, wide)).then(|| (id.to_owned(), cell))
    })
}

/// Whether this cell is a plug this player both cut and placed itself, and
/// may be reopened despite a constructed block in the wider structure range.
/// A constructed block touching any of its six faces, or above it, still
/// protects the other player's build. Unknown above also refuses.
pub(in crate::play) fn own_plug_reopen(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    own_plugs: &[(i32, [i32; 3])],
    dimension: i32,
) -> bool {
    if !own_plugs
        .iter()
        .any(|(d, cell)| *d == dimension && *cell == target)
    {
        return false;
    }
    let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
    if !id(target).is_some_and(|block| {
        super::seal::is_own_plug_block(block) || block == "minecraft:grass_block"
    }) {
        return false;
    }
    let faces = [
        [1, 0, 0],
        [-1, 0, 0],
        [0, 1, 0],
        [0, -1, 0],
        [0, 0, 1],
        [0, 0, -1],
    ];
    if faces.iter().any(|d| {
        let cell = [target[0] + d[0], target[1] + d[1], target[2] + d[2]];
        id(cell).is_some_and(terrain::is_constructed)
    }) {
        return false;
    }
    matches!(
        id([target[0], target[1] + 1, target[2]]),
        Some(block) if !terrain::is_constructed(block)
    )
}

/// The single constructed block in the structure window that is isolated from
/// every other constructed block and unknown cell in its 9x9x9 neighbourhood.
/// Own structure cells and own plugs never count.
pub(in crate::play) fn isolated_constructed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
) -> Option<(String, [i32; 3])> {
    let mut found: Vec<(String, [i32; 3])> = Vec::new();
    for dy in -6..=12 {
        let radius = if (-2..=2).contains(&dy) { 3 } else { 2 };
        for x in -radius..=radius {
            for z in -radius..=radius {
                let cell = [target[0] + x, target[1] + dy, target[2] + z];
                if exempt.contains(&cell) {
                    continue;
                }
                if let Some(id) = terrain::identifier(stream, collisions, cell) {
                    if terrain::is_constructed(id) {
                        found.push((id.to_owned(), cell));
                    }
                }
            }
        }
    }
    let (id, block) = found.pop()?;
    if !found.is_empty() {
        return None;
    }
    for x in -4..=4 {
        for y in -4..=4 {
            for z in -4..=4 {
                let cell = [block[0] + x, block[1] + y, block[2] + z];
                if exempt.contains(&cell) || cell == block {
                    continue;
                }
                let Some(other) = terrain::identifier(stream, collisions, cell) else {
                    return None;
                };
                if terrain::is_constructed(other) {
                    return None;
                }
            }
        }
    }
    Some((id, block))
}

/// The verdict for a cut a trapped player wants to make through natural
/// ground while a dig-out is active.
pub struct TrappedVerdict {
    pub allowed: bool,
    pub ground: Option<String>,
    pub nearest: Option<(String, [i32; 3], f32)>,
    pub reason: Option<String>,
    pub found: Vec<(String, [i32; 3])>,
}

impl TrappedVerdict {
    fn refused(
        ground: Option<String>,
        nearest: Option<(String, [i32; 3], f32)>,
        found: Vec<(String, [i32; 3])>,
        reason: String,
    ) -> Self {
        Self { allowed: false, ground, nearest, found, reason: Some(reason) }
    }
}

/// A trapped player may cut natural ground only when no placed block touches
/// it and none sits above it. Own structure cells and own plugs are exempt.
pub(in crate::play) fn trapped_cut_verdict(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
    wide: bool,
) -> TrappedVerdict {
    let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
    let ground = id(target).map(str::to_owned);
    let Some(ground_id) = ground.clone() else {
        return TrappedVerdict::refused(None, None, Vec::new(), format!("unknown cell {target:?}"));
    };
    if !(terrain::natural_solid(&ground_id)
        || matches!(ground_id.as_str(), "minecraft:gravel" | "minecraft:sand"))
    {
        return TrappedVerdict::refused(
            ground,
            None,
            Vec::new(),
            format!("not natural {ground_id}"),
        );
    }
    let mut found: Vec<(String, [i32; 3])> = Vec::new();
    let mut nearest: Option<(String, [i32; 3], f32)> = None;
    let mut check = |cell: [i32; 3], above: bool, found: &mut Vec<(String, [i32; 3])>| {
        if exempt.contains(&cell) {
            return None;
        }
        let Some(block) = id(cell) else {
            return Some(TrappedVerdict::refused(
                ground.clone(),
                nearest.clone(),
                found.clone(),
                format!("unknown cell {cell:?}"),
            ));
        };
        if terrain::is_constructed(block) || !natural_or_air(block, wide) {
            let pair = (block.to_owned(), cell);
            found.push(pair.clone());
            let distance = (cell[0] as f32 - target[0] as f32)
                .hypot(cell[1] as f32 - target[1] as f32)
                .hypot(cell[2] as f32 - target[2] as f32);
            if nearest.as_ref().is_none_or(|(_, _, d)| distance < *d) {
                nearest = Some((pair.0, pair.1, distance));
            }
            let reason = if above {
                format!("under {block} at {cell:?}")
            } else {
                format!("touches placed {block} at {cell:?}")
            };
            return Some(TrappedVerdict::refused(
                ground.clone(),
                nearest.clone(),
                found.clone(),
                reason,
            ));
        }
        None
    };
    for x in -1..=1 {
        for y in -1..=1 {
            for z in -1..=1 {
                if x == 0 && y == 0 && z == 0 {
                    continue;
                }
                let cell = [target[0] + x, target[1] + y, target[2] + z];
                if let Some(verdict) = check(cell, false, &mut found) {
                    return verdict;
                }
            }
        }
    }
    for dy in 1..=12 {
        let cell = [target[0], target[1] + dy, target[2]];
        if let Some(verdict) = check(cell, true, &mut found) {
            return verdict;
        }
    }
    TrappedVerdict {
        allowed: true,
        ground,
        nearest,
        reason: None,
        found,
    }
}

/// The first reason a proposed cut is refused, in the order the checks run.
pub(super) fn cut_blocker(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    world: &impl CollisionWorld,
    target: [i32; 3],
    shell: &[[i32; 3]],
    exempt: &[[i32; 3]],
    wide: bool,
    own_plugs: &[(i32, [i32; 3])],
    dimension: i32,
    allow_isolated: bool,
) -> Option<CutBlock> {
    if shell.binary_search(&target).is_ok() {
        return Some(CutBlock::Shell);
    }
    if !dry_cut(world, target) {
        return Some(CutBlock::Fluid);
    }
    let plug_ok = own_plug_reopen(stream, collisions, target, own_plugs, dimension);
    let trapped = if allow_isolated {
        Some(trapped_cut_verdict(stream, collisions, target, exempt, wide))
    } else {
        None
    };
    if !plug_ok && trapped.as_ref().is_none_or(|v| !v.allowed) {
        if let Some((id, cell)) = terrain::first_constructed(stream, collisions, target, exempt) {
            return Some(CutBlock::Structure(id, cell));
        }
    }
    unrecognised_cell(stream, collisions, target, exempt, wide, plug_ok)
        .map(|(id, cell)| CutBlock::Unknown(id, cell))
}

/// A block that can fall into the player's own column if the cell below it
/// is opened. Gravel and sand are never cut from above a low-health player.
pub(super) fn falling_above(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cut: [i32; 3],
    feet: [f32; 3],
) -> bool {
    let column = feet.map(|v| v.floor() as i32);
    cut[0] == column[0]
        && cut[2] == column[2]
        && matches!(
            terrain::identifier(stream, collisions, [cut[0], cut[1] + 1, cut[2]]),
            Some("minecraft:gravel" | "minecraft:sand" | "minecraft:red_sand")
        )
}

/// Why a proposed cut is not allowed, split so a stuck player can tell a
/// protected build from a block the cut rules do not recognise.
pub(super) enum CutBlock {
    Shell,
    Fluid,
    Structure(String, [i32; 3]),
    Unknown(String, [i32; 3]),
}

impl CutBlock {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Shell => "refuge shell".to_owned(),
            Self::Fluid => "fluid".to_owned(),
            Self::Structure(id, cell) => format!("structure {id} at {cell:?}"),
            Self::Unknown(id, cell) => format!("unrecognised block {id} at {cell:?}"),
        }
    }
}

/// Reuse excavation's fluid and structure checks for resource gathering.
pub(in super::super) fn safe_resource_cut(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
) -> bool {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    dry_cut(&world, p) && natural_surroundings(stream, collisions, p)
}
