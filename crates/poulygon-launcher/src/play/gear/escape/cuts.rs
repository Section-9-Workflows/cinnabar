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
        let ok = clearable(id)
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
            );
        (!ok).then(|| (id.to_owned(), cell))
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
) -> Option<CutBlock> {
    if shell.binary_search(&target).is_ok() {
        return Some(CutBlock::Shell);
    }
    if !dry_cut(world, target) {
        return Some(CutBlock::Fluid);
    }
    let plug_ok = own_plug_reopen(stream, collisions, target, own_plugs, dimension);
    if !plug_ok {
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
