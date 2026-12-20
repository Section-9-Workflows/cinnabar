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
    allowed_blocks: &[[i32; 3]],
) -> Option<(String, [i32; 3])> {
    (-1..=1).flat_map(|x| {
        (-1..=1).flat_map(move |z| {
            (-1..=1).map(move |y| [target[0] + x, target[1] + y, target[2] + z])
        })
    })
    .find_map(|cell| {
        if exempt.contains(&cell) || allowed_blocks.contains(&cell) {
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

/// The two exact placed blocks the owner allows a dig-out to cut beside.
pub const OWNER_BLOCKS: [[i32; 3]; 2] = [[-164, 61, 23], [-163, 61, 22]];

/// A cut allowed by one of the dig-out exceptions.
pub struct IsolatedCut {
    pub rule: &'static str,
    pub blocks: Vec<(String, [i32; 3])>,
}

/// The isolation verdict for a cut's placed blocks. `allowed` records the
/// rule and blocks that pass; `block` is the first block examined for logs;
/// `reason` explains a refusal under the isolated-block exception.
pub struct Isolation {
    pub allowed: bool,
    pub rule: &'static str,
    pub blocks: Vec<(String, [i32; 3])>,
    pub block: Option<(String, [i32; 3])>,
    pub reason: Option<String>,
    pub found: Vec<(String, [i32; 3])>,
}

impl Isolation {
    fn refused(block: Option<(String, [i32; 3])>, reason: String) -> Self {
        Self { allowed: false, rule: "", blocks: Vec::new(), block, reason: Some(reason), found: Vec::new() }
    }

    fn allowed(rule: &'static str, blocks: Vec<(String, [i32; 3])>) -> Self {
        Self {
            allowed: true,
            rule,
            block: blocks.first().cloned(),
            blocks,
            reason: None,
            found: Vec::new(),
        }
    }
}

/// The verdict for a proposed cut, used in refusal logs during a dig-out.
pub(in crate::play) fn isolation_verdict(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
) -> Isolation {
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
    let owner_pair = !found.is_empty()
        && found.len() <= 2
        && found.iter().all(|(id, cell)| {
            id == "minecraft:cobblestone" && OWNER_BLOCKS.contains(cell)
        });
    if found.len() > 1 && !owner_pair {
        let third = found.iter().find(|(id, cell)| {
            !(id == "minecraft:cobblestone" && OWNER_BLOCKS.contains(cell))
        });
        let (id, cell) = third.cloned().unwrap_or_else(|| found[1].clone());
        let detail = if third.is_some() {
            format!("third constructed {id} at {cell:?}")
        } else {
            format!("identifier check failed: {id} at {cell:?}")
        };
        let mut verdict = Isolation::refused(Some(found[0].clone()), detail);
        verdict.found = found.clone();
        return verdict;
    }
    if found.is_empty() {
        return Isolation { allowed: false, rule: "", blocks: Vec::new(), block: None, reason: None, found: Vec::new() };
    }
    // The owner exception uses both exact cells even when only one is in this
    // cut's window. A removed block is simply skipped.
    let owner_cells: Vec<[i32; 3]> = OWNER_BLOCKS
        .iter()
        .copied()
        .filter(|cell| {
            terrain::identifier(stream, collisions, *cell) == Some("minecraft:cobblestone")
        })
        .collect();
    let allowed_cells: Vec<[i32; 3]> = if owner_pair {
        owner_cells.clone()
    } else {
        found.iter().map(|(_, cell)| *cell).collect()
    };
    let scan_cells: Vec<[i32; 3]> = if owner_pair { owner_cells.clone() } else { allowed_cells.clone() };
    for block in &scan_cells {
        for x in -4..=4 {
            for y in -4..=4 {
                for z in -4..=4 {
                    let cell = [block[0] + x, block[1] + y, block[2] + z];
                    if exempt.contains(&cell) || allowed_cells.contains(&cell) {
                        continue;
                    }
                    match terrain::identifier(stream, collisions, cell) {
                        None => {
                            return Isolation::refused(
                                Some(found[0].clone()),
                                format!("unknown cell {cell:?}"),
                            );
                        }
                        Some(id) if terrain::is_constructed(id) => {
                            return Isolation::refused(
                                Some(found[0].clone()),
                                format!("second constructed {id} at {cell:?}"),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    let Some(ground) = terrain::identifier(stream, collisions, target) else {
        return Isolation::refused(Some(found[0].clone()), format!("unknown cell {target:?}"));
    };
    if !(terrain::natural_solid(ground) || matches!(ground, "minecraft:gravel" | "minecraft:sand")) {
        return Isolation::refused(Some(found[0].clone()), format!("not natural {ground}"));
    }
    if scan_cells.iter().any(|block| {
        target.iter().zip(block.iter()).all(|(a, b)| (a - b).abs() <= 1)
    }) {
        return Isolation::refused(Some(found[0].clone()), "neighbour of B".to_owned());
    }
    if scan_cells.iter().any(|block| {
        target[0] == block[0] && target[2] == block[2] && target[1] < block[1]
    }) {
        return Isolation::refused(Some(found[0].clone()), "below B".to_owned());
    }
    Isolation::allowed(
        if owner_pair { "owner_two_cobblestones" } else { "single" },
        if owner_pair {
            owner_cells
                .iter()
                .map(|cell| ("minecraft:cobblestone".to_owned(), *cell))
                .collect()
        } else {
            found
        },
    )
}

/// Whether this natural cut may be made beside one isolated placed block.
pub(in crate::play) fn isolated_cut_ok(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    exempt: &[[i32; 3]],
) -> Option<IsolatedCut> {
    let verdict = isolation_verdict(stream, collisions, target, exempt);
    verdict.allowed.then(|| IsolatedCut {
        rule: verdict.rule,
        blocks: verdict.blocks,
    })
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
    let isolated = allow_isolated.then(|| isolated_cut_ok(stream, collisions, target, exempt)).flatten();
    if !plug_ok && isolated.is_none() {
        if let Some((id, cell)) = terrain::first_constructed(stream, collisions, target, exempt) {
            return Some(CutBlock::Structure(id, cell));
        }
    }
    unrecognised_cell(stream, collisions, target, exempt, wide, plug_ok, &isolated.as_ref().map(|cut| cut.blocks.iter().map(|(_, cell)| *cell).collect::<Vec<_>>()).unwrap_or_default())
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
