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
