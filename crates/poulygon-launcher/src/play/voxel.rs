//! The brain's 3D view: a 17x9x17 block grid around the player's feet.
//!
//! Built from the same collision store and registry the movement navigator
//! uses (`sim::PaletteWorld::for_movement`), at the normal observation rate.
//! See /home/agent/cluster-brain/neural/VOXEL-CONTRACT.md for the field shape.
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::{Value, json};
use sim::{Aabb, CollisionWorld, Vec3};

/// X (east), Y (up), Z (south) extent of the captured grid.
const DIMS: [i32; 3] = [17, 9, 17];
/// Offset of index 0 from the player's feet cell.
const OFFSET: [i32; 3] = [8, 3, 8];

/// Class ids; the final table is recorded in VOXEL-CONTRACT.md.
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
}

fn ends_with_any(id: &str, suffixes: &[&str]) -> bool {
    suffixes.iter().any(|s| id.ends_with(s))
}

/// Final class of one real block identifier, in the live hashed id mode.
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

/// Whether the identifier is one of the placed blocks the structure guard protects.
fn constructed(id: &str) -> bool {
    super::gear::terrain::is_constructed(id)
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

/// Reusable view: the grid is rebuilt only when the feet cell or the loaded
/// chunk generation changes; the class lookup and collision-shape verdict are
/// cached per runtime id.
#[derive(Default)]
pub struct VoxelView {
    classes: Vec<u8>,
    guard: Vec<bool>,
    solid: Vec<bool>,
    origin: Option<[i32; 3]>,
    generation: Option<u64>,
    unloaded: u32,
    ids: std::collections::BTreeMap<u32, (u8, bool, bool)>,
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
        self.guard.clear();
        self.guard.resize(count, false);
        self.solid.clear();
        self.solid.resize(count, false);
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
                            let solid = world
                                .collision_boxes(probe)
                                .is_ok_and(|q| !q.value.is_empty());
                            let facts = (class_of(id), constructed(id), solid);
                            self.ids.insert(runtime_id, facts);
                            facts
                        }
                    };
                    self.classes[i] = facts.0;
                    self.guard[i] = facts.1;
                    self.solid[i] = facts.2;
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
        });
        let bytes = serde_json::to_vec(&value).map(|v| v.len()).unwrap_or(0);
        (value, bytes)
    }
}
