//! The brain's 3D view: a 17x9x17 block grid around the player's feet.
//!
//! Built from the same collision store and registry the movement navigator
//! uses (`sim::PaletteWorld::for_movement`), at the normal observation rate.
//! See /home/agent/cluster-brain/neural/VOXEL-CONTRACT.md for the field shape.
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::{Value, json};
use sim::{Aabb, BlockPhysicsFlags, CollisionWorld, Vec3};

/// X (east), Y (up), Z (south) extent of the captured grid.
const DIMS: [i32; 3] = [17, 9, 17];
/// Offset of index 0 from the player's feet cell.
const OFFSET: [i32; 3] = [8, 3, 8];

/// Class ids; v1 (0..=18) and append-only v2 (19..=24) are recorded in VOXEL-CONTRACT.md.
mod class {
    pub const AIR: u8 = 0;
    pub const UNLOADED: u8 = 1;
    pub const WATER: u8 = 2;
    pub const LAVA: u8 = 3;
    pub const LOG: u8 = 4;
    pub const LEAVES: u8 = 5;
    pub const WOOD: u8 = 6;
    pub const STONE: u8 = 7;
    pub const SOIL: u8 = 8;
    pub const SAND: u8 = 9;
    pub const ORE: u8 = 10;
    pub const UTILITY: u8 = 11;
    pub const BED: u8 = 12;
    pub const OPENING: u8 = 13;
    pub const GLASS: u8 = 14;
    pub const OTHER: u8 = 15;
    pub const STONE_WORKED: u8 = 16;
    pub const FIXTURE: u8 = 17;
    pub const FABRIC: u8 = 18;
    pub const FOLIAGE: u8 = 19;
    pub const FLOWER: u8 = 20;
    pub const SNOW_LAYER: u8 = 21;
    pub const BERRY_BUSH: u8 = 22;
    pub const CROP: u8 = 23;
    pub const VINE: u8 = 24;
}

fn ends_with_any(id: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|s| id.ends_with(s))
}

fn is_foliage_ground_cover(id: &str) -> bool {
    matches!(
        id,
        "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:short_dry_grass"
            | "minecraft:tall_dry_grass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:leaf_litter"
            | "minecraft:deadbush"
            | "minecraft:bush"
            | "minecraft:firefly_bush"
            | "minecraft:moss_carpet"
            | "minecraft:glow_lichen"
            | "minecraft:pale_hanging_moss"
            | "minecraft:seagrass"
            | "minecraft:tall_seagrass"
            | "minecraft:kelp"
    ) || id.ends_with("_sapling")
}

fn is_flower_or_petal(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dandelion"
            | "minecraft:poppy"
            | "minecraft:wildflowers"
            | "minecraft:pink_petals"
            | "minecraft:red_flower"
            | "minecraft:yellow_flower"
            | "minecraft:blue_orchid"
            | "minecraft:allium"
            | "minecraft:azure_bluet"
            | "minecraft:oxeye_daisy"
            | "minecraft:cornflower"
            | "minecraft:lily_of_the_valley"
            | "minecraft:sunflower"
            | "minecraft:lilac"
            | "minecraft:rose_bush"
            | "minecraft:peony"
            | "minecraft:double_plant"
            | "minecraft:wither_rose"
            | "minecraft:torchflower"
            | "minecraft:pitcher_plant"
    ) || id.ends_with("_tulip")
        || id.ends_with("_flowers")
}

fn is_crop_or_edible_plant(id: &str) -> bool {
    matches!(
        id,
        "minecraft:wheat"
            | "minecraft:carrots"
            | "minecraft:potatoes"
            | "minecraft:beetroots"
            | "minecraft:melon_stem"
            | "minecraft:pumpkin_stem"
            | "minecraft:sugar_cane"
            | "minecraft:brown_mushroom"
            | "minecraft:red_mushroom"
            | "minecraft:nether_wart"
            | "minecraft:bamboo"
            | "minecraft:bamboo_sapling"
            | "minecraft:pitcher_crop"
    )
}

fn is_vine(id: &str) -> bool {
    id == "minecraft:vine" || id.ends_with("_vines")
}

/// Contract v1 class of one real block identifier. Kept unchanged for live
/// v1 checkpoints (`9679fee7`) and the Dreamglass observer export.
pub(super) fn class_of(id: &str) -> u8 {
    use class::*;
    if matches!(id, "minecraft:air" | "minecraft:short_grass" | "minecraft:tallgrass"
        | "minecraft:tall_grass" | "minecraft:fern" | "minecraft:large_fern"
        | "minecraft:leaf_litter" | "minecraft:snow_layer" | "minecraft:deadbush"
        | "minecraft:dandelion" | "minecraft:poppy" | "minecraft:wildflowers"
        | "minecraft:pink_petals" | "minecraft:red_flower" | "minecraft:yellow_flower")
    {
        return AIR;
    }
    if matches!(id, "minecraft:water" | "minecraft:flowing_water") {
        return WATER;
    }
    if matches!(id, "minecraft:lava" | "minecraft:flowing_lava" | "minecraft:fire") {
        return LAVA;
    }
    if id.ends_with("_log") && !id.contains("stripped") {
        return LOG;
    }
    if id.ends_with("_leaves") {
        return LEAVES;
    }
    if ends_with_any(id, &["_planks", "_sign", "_hanging_sign"]) {
        return WOOD;
    }
    if matches!(id, "minecraft:crafting_table" | "minecraft:furnace"
        | "minecraft:lit_furnace" | "minecraft:blast_furnace" | "minecraft:smoker"
        | "minecraft:chest" | "minecraft:trapped_chest" | "minecraft:ender_chest"
        | "minecraft:barrel" | "minecraft:bookshelf" | "minecraft:enchanting_table"
        | "minecraft:brewing_stand" | "minecraft:beacon" | "minecraft:anvil"
        | "minecraft:shulker_box" | "minecraft:hay_block")
    {
        return UTILITY;
    }
    if id.ends_with("_bed") || id == "minecraft:bed" {
        return BED;
    }
    if ends_with_any(id, &["_door", "_trapdoor", "_fence", "_fence_gate"])
        || matches!(id, "minecraft:fence" | "minecraft:fence_gate")
    {
        return OPENING;
    }
    if ends_with_any(id, &["_glass", "_glass_pane"])
        || matches!(id, "minecraft:ice" | "minecraft:packed_ice" | "minecraft:blue_ice")
    {
        return GLASS;
    }
    if id.ends_with("_ore") || id == "minecraft:ancient_debris" {
        return ORE;
    }
    if matches!(id, "minecraft:dirt" | "minecraft:grass_block" | "minecraft:grass"
        | "minecraft:coarse_dirt" | "minecraft:podzol" | "minecraft:rooted_dirt"
        | "minecraft:mud" | "minecraft:mycelium" | "minecraft:farmland")
    {
        return SOIL;
    }
    if matches!(id, "minecraft:sand" | "minecraft:gravel" | "minecraft:red_sand") {
        return SAND;
    }
    if matches!(id, "minecraft:stone" | "minecraft:cobblestone"
        | "minecraft:deepslate" | "minecraft:cobbled_deepslate" | "minecraft:stonebrick")
    {
        return STONE;
    }
    if matches!(id, "minecraft:stone_bricks" | "minecraft:andesite"
        | "minecraft:granite" | "minecraft:diorite" | "minecraft:stone_brick_slab"
        | "minecraft:stone_brick_stairs" | "minecraft:stone_brick_wall"
        | "minecraft:sandstone" | "minecraft:red_sandstone" | "minecraft:tuff"
        | "minecraft:calcite" | "minecraft:bricks")
        || ends_with_any(id, &["_bricks", "_slab", "_stairs", "_wall"])
    {
        return STONE_WORKED;
    }
    if matches!(id, "minecraft:torch" | "minecraft:lantern" | "minecraft:soul_lantern"
        | "minecraft:flower_pot" | "minecraft:iron_bars" | "minecraft:ladder"
        | "minecraft:soul_torch" | "minecraft:campfire")
    {
        return FIXTURE;
    }
    if ends_with_any(id, &["_wool", "_carpet", "_concrete", "_terracotta"])
        || matches!(id, "minecraft:snow" | "minecraft:snow_block")
    {
        return FABRIC;
    }
    OTHER
}

/// Contract v2 class of one real block identifier: keeps ids 0..=18 unrenumbered,
/// narrows class 0 to true air, and places vegetation and snow layers in 19..=24.
pub(super) fn class_of_v2(id: &str) -> u8 {
    use class::*;
    if matches!(id, "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air") {
        return AIR;
    }
    if id == "minecraft:soul_fire" {
        return LAVA;
    }
    if is_foliage_ground_cover(id) {
        return FOLIAGE;
    }
    if is_flower_or_petal(id) {
        return FLOWER;
    }
    if id == "minecraft:snow_layer" {
        return SNOW_LAYER;
    }
    if id == "minecraft:sweet_berry_bush" {
        return BERRY_BUSH;
    }
    if is_crop_or_edible_plant(id) {
        return CROP;
    }
    if is_vine(id) {
        return VINE;
    }
    class_of(id)
}

/// Whether the identifier is one of the placed blocks the structure guard protects.
fn constructed(id: &str) -> bool {
    super::gear::terrain::is_constructed(id)
}

/// Whether a door's canonical state has `open_bit` set.
fn door_open(
    collisions: &PhysicsCollisionRegistries,
    mode: assets::NetworkIdMode,
    runtime_id: u32,
) -> bool {
    let Some(raw) = collisions.block_canonical_state(mode, runtime_id) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return false;
    };
    let Some(state) = value.get("open_bit") else {
        return false;
    };
    let state = state.get("value").unwrap_or(state);
    state
        .as_bool()
        .or_else(|| state.as_i64().map(|v| v != 0))
        .unwrap_or(false)
}

/// Whether occupying `cell` triggers burning or immobilizing hazards.
fn is_hazard(world: &sim::PaletteWorld<'_>, cell: [i32; 3], id: &str) -> bool {
    matches!(id, "minecraft:fire" | "minecraft:soul_fire")
        || world.block_physics(cell).is_ok_and(|sample| {
            sample.layers.iter().any(|layer| {
                layer.flags.contains(BlockPhysicsFlags::LAVA)
                    || layer.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
                    || layer.flags.contains(BlockPhysicsFlags::COBWEB)
            })
        })
}

/// Packs one bit per cell in the contract's index order.
fn bitset(bits: &[bool]) -> String {
    let mut bytes = vec![0_u8; (bits.len() + 7) / 8];
    for (i, &bit) in bits.iter().enumerate() {
        if bit {
            bytes[i / 8] |= 1 << (i % 8);
        }
    }
    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
}

#[derive(Clone, Copy)]
struct CellFacts {
    class_v1: u8,
    class_v2: u8,
    guard: bool,
    solid: bool,
    passable: bool,
}

/// Reusable view: the grid is rebuilt only when the feet cell or the loaded
/// chunk generation changes; the class lookup and collision/passability verdicts
/// are cached per runtime id.
#[derive(Default)]
pub struct VoxelView {
    classes: Vec<u8>,
    classes_v2: Vec<u8>,
    guard: Vec<bool>,
    solid: Vec<bool>,
    passable: Vec<bool>,
    origin: Option<[i32; 3]>,
    generation: Option<u64>,
    unloaded: u32,
    ids: std::collections::BTreeMap<u32, CellFacts>,
}

impl VoxelView {
    fn rebuild(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        origin: [i32; 3],
    ) {
        let count = (DIMS[0] * DIMS[1] * DIMS[2]) as usize;
        self.classes.clear();
        self.classes.resize(count, class::UNLOADED);
        self.classes_v2.clear();
        self.classes_v2.resize(count, class::UNLOADED);
        self.guard.clear();
        self.guard.resize(count, false);
        self.solid.clear();
        self.solid.resize(count, false);
        self.passable.clear();
        self.passable.resize(count, false);
        self.unloaded = 0;
        self.ids.clear();
        let mode = stream.network_id_mode();
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(mode),
            stream.current_dimension(),
        );
        for y in 0..DIMS[1] {
            for z in 0..DIMS[2] {
                for x in 0..DIMS[0] {
                    let i = ((y * DIMS[2] + z) * DIMS[0] + x) as usize;
                    let cell = [origin[0] + x, origin[1] + y, origin[2] + z];
                    let Some(runtime_id) = super::gear::terrain::runtime_id(stream, cell) else {
                        self.unloaded += 1;
                        continue;
                    };
                    let facts = match self.ids.get(&runtime_id) {
                        Some(facts) => *facts,
                        None => {
                            let Some(id) = collisions.block_identifier(mode, runtime_id) else {
                                self.unloaded += 1;
                                continue;
                            };
                            let probe = Aabb::new(
                                Vec3::new(cell[0] as f64 + 0.001, cell[1] as f64 + 0.001, cell[2] as f64 + 0.001),
                                Vec3::new(cell[0] as f64 + 0.999, cell[1] as f64 + 0.999, cell[2] as f64 + 0.999),
                            );
                            let boxes = world.collision_boxes(probe).ok().map(|q| q.value);
                            let solid = boxes.as_ref().is_some_and(|b| !b.is_empty());
                            let steppable_snow = id == "minecraft:snow_layer"
                                && boxes
                                    .as_ref()
                                    .is_some_and(|b| b.iter().all(|aabb| aabb.max.y <= cell[1] as f64 + 0.5));
                            let open_door = id.ends_with("_door")
                                && !id.ends_with("_trapdoor")
                                && door_open(collisions, mode, runtime_id);
                            let passable = !is_hazard(&world, cell, id)
                                && (!solid || steppable_snow || open_door);
                            let facts = CellFacts {
                                class_v1: class_of(id),
                                class_v2: class_of_v2(id),
                                guard: constructed(id),
                                solid,
                                passable,
                            };
                            self.ids.insert(runtime_id, facts);
                            facts
                        }
                    };
                    self.classes[i] = facts.class_v1;
                    self.classes_v2[i] = facts.class_v2;
                    self.guard[i] = facts.guard;
                    self.solid[i] = facts.solid;
                    self.passable[i] = facts.passable;
                }
            }
        }
        // A cell touching or under a placed block is guarded too.
        let placed: Vec<usize> = (0..count).filter(|&i| self.guard[i]).collect();
        let x_len = DIMS[0] as usize;
        let z_len = DIMS[2] as usize;
        let y_len = DIMS[1] as usize;
        for i in placed {
            let y = i / (z_len * x_len);
            let z = (i / x_len) % z_len;
            let x = i % x_len;
            for (dy, dz, dx) in [
                (1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1),
            ] {
                let ny = y as i32 + dy;
                let nz = z as i32 + dz;
                let nx = x as i32 + dx;
                if ny >= 0 && ny < y_len as i32 && nz >= 0 && nz < z_len as i32 && nx >= 0 && nx < x_len as i32 {
                    self.guard[((ny * z_len as i32 + nz) * x_len as i32 + nx) as usize] = true;
                }
            }
            // Everything below in the same column sits under the placed block.
            for ny in 0..y {
                self.guard[(ny * z_len + z) * x_len + x] = true;
            }
        }
        self.origin = Some(origin);
        self.generation = Some(stream.committed_sequence());
    }

    /// Builds the `voxel` field for one observation, plus its serialized size.
    /// Keeps top-level v1 fields intact for live v1 checkpoints (`9679fee7`),
    /// brain `10d5d593`, and Dreamglass, while carrying v2 semantics in `v2`.
    pub fn build(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        yaw: f32,
        pitch: f32,
    ) -> (Value, usize) {
        use base64::Engine as _;
        let center = feet.map(|v| v.floor() as i32);
        let origin = [
            center[0] - OFFSET[0],
            center[1] - OFFSET[1],
            center[2] - OFFSET[2],
        ];
        if self.origin != Some(origin)
            || self.generation != Some(stream.committed_sequence())
            || self.classes.is_empty()
        {
            self.rebuild(stream, collisions, origin);
        }
        let value = json!({
            "v": 1,
            "dims": DIMS,
            "origin": origin,
            "yaw": yaw,
            "pitch": pitch,
            "classes": base64::engine::general_purpose::STANDARD.encode(&self.classes),
            "guard": bitset(&self.guard),
            "solid": bitset(&self.solid),
            "unloaded": self.unloaded,
            "v2": {
                "v": 2,
                "classes": base64::engine::general_purpose::STANDARD.encode(&self.classes_v2),
                "passable": bitset(&self.passable),
            },
        });
        let bytes = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
        (value, bytes)
    }
}
