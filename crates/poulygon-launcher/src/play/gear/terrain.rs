use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use std::cell::RefCell;
use std::collections::HashMap;

/// Observation scans thousands of nearby cells, then asks `constructed_near`
/// and `threatens_structure` for every tree and stone. Those checks walk
/// overlapping neighborhoods, so the same collision-store lookup repeats
/// hundreds of times. Live 193ba06e still spent about 700 ms in
/// `observe_state` at y 55 because `content_revision` changed while that
/// scan ran, and the cache keyed on that revision was wiped every time.
/// Keep each decoded id until that sub-chunk's `Arc` is replaced. A block
/// update replaces the `Arc`, so a stale id cannot survive a real change.
struct CachedRuntime {
    section: usize,
    id: Option<u32>,
}

struct TerrainCache {
    dimension: i32,
    runtime: HashMap<[i32; 3], CachedRuntime>,
    sections: HashMap<[i32; 3], usize>,
    constructed_near: HashMap<([i32; 3], i32), bool>,
    first_constructed: HashMap<[i32; 3], Option<(String, [i32; 3])>>,
}

impl TerrainCache {
    fn new() -> Self {
        Self {
            dimension: i32::MIN,
            runtime: HashMap::new(),
            sections: HashMap::new(),
            constructed_near: HashMap::new(),
            first_constructed: HashMap::new(),
        }
    }

    fn sync_dimension(&mut self, dimension: i32) {
        if self.dimension == dimension {
            if self.runtime.len() > 150_000 {
                self.runtime.clear();
                self.sections.clear();
                self.constructed_near.clear();
                self.first_constructed.clear();
            }
            return;
        }
        self.dimension = dimension;
        self.runtime.clear();
        self.sections.clear();
        self.constructed_near.clear();
        self.first_constructed.clear();
    }

    /// Record the block data now behind a sub-chunk. When it was replaced, read
    /// every cached cell of it again and drop only the answers whose window
    /// holds a cell that really changed. Every cell a cached answer relied on
    /// was read through this cache.
    fn sync_section(&mut self, cell: [i32; 3], ptr: usize, section: Option<&world::SubChunk>) {
        let key = cell.map(|v| v >> 4);
        if self.sections.insert(key, ptr).is_none_or(|old| old == ptr) {
            return;
        }
        let mut changed = Vec::new();
        for x in 0..16 {
            for y in 0..16 {
                for z in 0..16 {
                    let p = [(key[0] << 4) + x, (key[1] << 4) + y, (key[2] << 4) + z];
                    if let Some(cached) = self.runtime.get_mut(&p) {
                        let id = section
                            .and_then(|section| section.runtime_id(0, x as u8, y as u8, z as u8));
                        if cached.id != id {
                            changed.push(p);
                        }
                        *cached = CachedRuntime { section: ptr, id };
                    }
                }
            }
        }
        if changed.is_empty() {
            return;
        }
        // A sub-chunk that loads or unloads changes everywhere at once.
        if changed.len() > 64 {
            self.constructed_near.retain(|(p, radius), _| {
                !query_overlaps_section(*p, *radius, -2, 4, key[0], key[1], key[2])
            });
            self.first_constructed.retain(|p, _| {
                !query_overlaps_section(*p, 3, -6, 12, key[0], key[1], key[2])
            });
            return;
        }
        let holds = |p: [i32; 3], radius: i32, low: i32, high: i32| {
            changed.iter().any(|c| {
                (c[0] - p[0]).abs() <= radius
                    && (c[2] - p[2]).abs() <= radius
                    && (low..=high).contains(&(c[1] - p[1]))
            })
        };
        self.constructed_near.retain(|(p, radius), _| !holds(*p, *radius, -2, 4));
        self.first_constructed.retain(|p, _| !holds(*p, 3, -6, 12));
    }
}

thread_local! {
    static CACHE: RefCell<TerrainCache> = RefCell::new(TerrainCache::new());
}

fn query_overlaps_section(
    p: [i32; 3],
    radius: i32,
    dy_lo: i32,
    dy_hi: i32,
    sx: i32,
    sy: i32,
    sz: i32,
) -> bool {
    let min_x = p[0] - radius;
    let max_x = p[0] + radius;
    let min_y = p[1] + dy_lo;
    let max_y = p[1] + dy_hi;
    let min_z = p[2] - radius;
    let max_z = p[2] + radius;
    let sec_min_x = sx << 4;
    let sec_min_y = sy << 4;
    let sec_min_z = sz << 4;
    min_x <= sec_min_x + 15
        && max_x >= sec_min_x
        && min_y <= sec_min_y + 15
        && max_y >= sec_min_y
        && min_z <= sec_min_z + 15
        && max_z >= sec_min_z
}

/// Solid natural terrain that can be excavated without dismantling a structure.
pub(in super::super) fn natural_solid(id: &str) -> bool {
    (id.starts_with("minecraft:") && id.ends_with("_ore"))
        || matches!(
            id,
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:grass"
                | "minecraft:coarse_dirt"
                | "minecraft:podzol"
                | "minecraft:rooted_dirt"
                | "minecraft:stone"
                | "minecraft:granite"
                | "minecraft:diorite"
                | "minecraft:andesite"
                | "minecraft:deepslate"
                | "minecraft:tuff"
                | "minecraft:calcite"
                | "minecraft:sandstone"
                | "minecraft:red_sandstone"
        )
}

/// Structural blocks placed by our own shelter builder that may form valid enclosure walls.
pub(super) fn shelter_shell_solid(id: &str) -> bool {
    natural_solid(id)
        || super::planks(id)
        || super::log(id)
        || matches!(
            id,
            "minecraft:cobblestone" | "minecraft:cobbled_deepslate" | "minecraft:stonebrick"
        )
}

/// Blocks that indicate a player-built pen, house, or farm to leave undisturbed.
pub(in super::super) fn is_constructed(id: &str) -> bool {
    super::planks(id)
        || super::door(id)
        || id.ends_with("_fence")
        || id.ends_with("_fence_gate")
        || id.ends_with("_wall")
        || id.ends_with("_trapdoor")
        || id.ends_with("_stairs")
        || id.ends_with("_slab")
        || id.ends_with("_bricks")
        || id.ends_with("_glass")
        || id.ends_with("_glass_pane")
        || id.ends_with("_bed")
        || id.ends_with("_wool")
        || id.ends_with("_carpet")
        || id.ends_with("_concrete")
        || id.ends_with("_terracotta")
        || id.ends_with("_sign")
        || id.ends_with("_hanging_sign")
        || matches!(
            id,
            "minecraft:fence"
                | "minecraft:fence_gate"
                | "minecraft:cobblestone"
                | "minecraft:stonebrick"
                | "minecraft:brick_block"
                | "minecraft:glass"
                | "minecraft:glass_pane"
                | "minecraft:bed"
                | "minecraft:chest"
                | "minecraft:trapped_chest"
                | "minecraft:ender_chest"
                | "minecraft:barrel"
                | "minecraft:furnace"
                | "minecraft:lit_furnace"
                | "minecraft:blast_furnace"
                | "minecraft:smoker"
                | "minecraft:crafting_table"
                | "minecraft:bookshelf"
                | "minecraft:iron_bars"
                | "minecraft:lantern"
                | "minecraft:soul_lantern"
                | "minecraft:torch"
                | "minecraft:farmland"
                | "minecraft:hay_block"
                | "minecraft:anvil"
                | "minecraft:enchanting_table"
                | "minecraft:brewing_stand"
                | "minecraft:beacon"
                | "minecraft:shulker_box"
        )
}

/// True when any constructed block sits near `p`, so harvesting or digging
/// there could dismantle another player's build. Natural terrain almost
/// never contains these blocks; villages and player bases do, and both are
/// left alone. The bot's own camp work never goes through this check.
pub(in super::super) fn constructed_near(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    radius: i32,
) -> bool {
    constructed_near_exempt(stream, collisions, p, radius, &[])
}

/// As `constructed_near`, ignoring cells in `exempt` (the player's own plugs).
pub(in super::super) fn constructed_near_exempt(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    radius: i32,
    exempt: &[[i32; 3]],
) -> bool {
    let exempt: &[[i32; 3]] = if exempt.iter().any(|e| {
        (e[0] - p[0]).abs() <= radius
            && (e[2] - p[2]).abs() <= radius
            && (p[1] - 2..=p[1] + 4).contains(&e[1])
    }) {
        exempt
    } else {
        &[]
    };
    if exempt.is_empty() {
        let dimension = stream.current_dimension();
        if let Some(hit) = CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.sync_dimension(dimension);
            cache.constructed_near.get(&(p, radius)).copied()
        }) {
            return hit;
        }
    }
    let found = (p[0] - radius..=p[0] + radius).any(|x| {
        (p[1] - 2..=p[1] + 4).any(|y| {
            (p[2] - radius..=p[2] + radius).any(|z| {
                let cell = [x, y, z];
                identifier(stream, collisions, cell).is_some_and(is_constructed)
                    && !exempt.contains(&cell)
            })
        })
    });
    if exempt.is_empty() {
        let dimension = stream.current_dimension();
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.dimension == dimension {
                cache.constructed_near.insert((p, radius), found);
            }
        });
    }
    found
}

/// True when removing the natural block at `p` could threaten
/// a player-built structure. Two shapes count:
///
/// - Undermining: a constructed block in the columns within
///   two blocks horizontally and up to twelve blocks above
///   the cut. Sideways-only checks let a tunnel hollow out
///   the ground beneath a build while never touching a
///   constructed block itself.
/// - Buried builds: a base can sit beside or below the cut
///   with only dirt between it and the tunnel, its entrance
///   a small protrusion far above. Near the cut's own level
///   the scan widens to three blocks horizontally, and it
///   reaches six blocks down, so a dig cannot hollow the
///   envelope around an underground room or break through
///   its roof from above.
///
/// The bot's own shelter cells pass through `exempt`, as with
/// the surroundings check.
pub(in super::super) fn first_constructed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    exempt: &[[i32; 3]],
) -> Option<(String, [i32; 3])> {
    first_constructed_in(Blocks::of(stream), collisions, p, exempt)
}

/// [`first_constructed`] over any block data.
pub(in super::super) fn first_constructed_in(
    blocks: Blocks<'_>,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    exempt: &[[i32; 3]],
) -> Option<(String, [i32; 3])> {
    let exempt: &[[i32; 3]] = if exempt.iter().any(|e| {
        (e[0] - p[0]).abs() <= 3
            && (e[2] - p[2]).abs() <= 3
            && (p[1] - 6..=p[1] + 12).contains(&e[1])
    }) {
        exempt
    } else {
        &[]
    };
    if exempt.is_empty() {
        let dimension = blocks.dimension;
        if let Some(hit) = CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.sync_dimension(dimension);
            cache.first_constructed.get(&p).cloned()
        }) {
            return hit;
        }
    }
    let found = (-6..=12).find_map(|dy| {
        let radius = if (-2..=2).contains(&dy) { 3 } else { 2 };
        (-radius..=radius).find_map(|x| {
            (-radius..=radius).find_map(|z| {
                let cell = [p[0] + x, p[1] + dy, p[2] + z];
                if exempt.contains(&cell) {
                    return None;
                }
                blocks.identifier(collisions, cell)
                    .filter(|id| is_constructed(id))
                    .map(|id| (id.to_owned(), cell))
            })
        })
    });
    if exempt.is_empty() {
        let dimension = blocks.dimension;
        CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.dimension == dimension {
                cache.first_constructed.insert(p, found.clone());
            }
        });
    }
    found
}

pub(in super::super) fn threatens_structure(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    exempt: &[[i32; 3]],
) -> bool {
    first_constructed(stream, collisions, p, exempt).is_some()
}

/// Choose a clear walkable standing spot adjacent to `target` (never overlapping `target`'s cell)
/// with line-of-sight to the top face of `[target[0], target[1] - 1, target[2]]`.
pub(super) fn stand_beside(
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
    let aim = top_face(&world, ground);
    let mut best: Option<([f32; 3], f32)> = None;
    for dx in -2_i32..=2 {
        for dz in -2_i32..=2 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let cx = target[0] as f32 + dx as f32 + 0.5;
            let cz = target[2] as f32 + dz as f32 + 0.5;
            let Some(stand) =
                super::super::observer::navigation::standing(&world, cx, cz, target[1] as f32)
            else {
                continue;
            };
            if (stand[1] - target[1] as f32).abs() > 1.2 {
                continue;
            }
            let gap =
                (stand[0] - (target[0] as f32 + 0.5)).hypot(stand[2] - (target[2] as f32 + 0.5));
            if !(1.1..=3.2).contains(&gap) {
                continue;
            }
            if let Some(aim_pos) = aim {
                let eye =
                    sim::Vec3::new(stand[0].into(), f64::from(stand[1]) + 1.62, stand[2].into());
                let aim_vec =
                    sim::Vec3::new(aim_pos[0].into(), aim_pos[1].into(), aim_pos[2].into());
                let delta = aim_vec - eye;
                let dist = delta.length_squared().sqrt();
                if dist > f64::from(super::INTERACTION_DISTANCE) || dist < 0.01 {
                    continue;
                }
                let ok = world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == ground && hit.face == 1);
                if !ok {
                    continue;
                }
            }
            let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2]) + (gap - 1.6).abs();
            if best.is_none_or(|(_, b)| cost < b) {
                best = Some((stand, cost));
            }
        }
    }
    best.map(|(p, _)| p)
}

/// A stance from which `face` of `support` can actually be clicked, for a
/// block placed into the adjacent hole. Searches the roof beside the hole and
/// the passage below it, and uses the same interaction ray as `stand_beside`.
pub(super) fn stand_for_fill_face(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    hole: [i32; 3],
    support: [i32; 3],
    face: u8,
    feet: [f32; 3],
) -> Option<[f32; 3]> {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let aim = face_center(support, face);
    let mut best: Option<([f32; 3], f32)> = None;
    for height in [hole[1] + 1, hole[1], hole[1] - 1, hole[1] - 2] {
        for dx in -2_i32..=2 {
            for dz in -2_i32..=2 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                let cx = hole[0] as f32 + dx as f32 + 0.5;
                let cz = hole[2] as f32 + dz as f32 + 0.5;
                let Some(stand) =
                    super::super::observer::navigation::standing(&world, cx, cz, height as f32)
                else {
                    continue;
                };
                // Never place into the player's own body.
                let stand_cell = stand.map(|v| v.floor() as i32);
                if stand_cell == hole || stand_cell == [hole[0], hole[1] + 1, hole[2]] {
                    continue;
                }
                let eye = sim::Vec3::new(
                    stand[0].into(),
                    f64::from(stand[1]) + 1.62,
                    stand[2].into(),
                );
                let target = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                let delta = target - eye;
                let dist = delta.length_squared().sqrt();
                if dist > f64::from(super::INTERACTION_DISTANCE) || dist < 0.01 {
                    continue;
                }
                let ok = world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == support && hit.face == face);
                if !ok {
                    continue;
                }
                let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                    + (stand[1] - feet[1]).abs();
                if best.is_none_or(|(_, b)| cost < b) {
                    best = Some((stand, cost));
                }
            }
        }
    }
    best.map(|(p, _)| p)
}

/// The block data of one dimension: the live stream's, or a retained copy.
#[derive(Clone, Copy)]
pub(in super::super) struct Blocks<'a> {
    pub store: &'a world::ChunkStore,
    pub mode: assets::NetworkIdMode,
    pub dimension: i32,
}

impl<'a> Blocks<'a> {
    pub fn of(stream: &'a WorldStream) -> Self {
        Self {
            store: stream.collision_store(),
            mode: stream.network_id_mode(),
            dimension: stream.current_dimension(),
        }
    }

    pub fn identifier<'c>(
        self,
        collisions: &'c PhysicsCollisionRegistries,
        p: [i32; 3],
    ) -> Option<&'c str> {
        collisions.block_identifier(self.mode, self.runtime_id(p)?)
    }

    pub fn runtime_id(self, p: [i32; 3]) -> Option<u32> {
        runtime_id_in(self.store, self.dimension, p)
    }
}

pub fn identifier<'a>(
    stream: &WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<&'a str> {
    Blocks::of(stream).identifier(collisions, p)
}

pub fn runtime_id(stream: &WorldStream, p: [i32; 3]) -> Option<u32> {
    Blocks::of(stream).runtime_id(p)
}

/// Read a block identifier straight from the chunk store without inserting into
/// `TerrainCache`, so wide-area scans never evict the local observation cache.
pub(in super::super) fn identifier_uncached<'a>(
    stream: &WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<&'a str> {
    let section = stream.collision_store().sub_chunk_ref(world::SubChunkKey::new(
        stream.current_dimension(),
        p[0] >> 4,
        p[1] >> 4,
        p[2] >> 4,
    ))?;
    let id = section.runtime_id(0, (p[0] & 15) as u8, (p[1] & 15) as u8, (p[2] & 15) as u8)?;
    collisions.block_identifier(stream.network_id_mode(), id)
}

/// Find the lowest cell in column `(wx, wz)` across `y_min..=y_max` matching
/// `predicate`, looking up each 16-block sub-chunk once without touching
/// `TerrainCache`.
pub(in super::super) fn first_in_column_uncached(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    wx: i32,
    wz: i32,
    y_min: i32,
    y_max: i32,
    mut predicate: impl FnMut(&str) -> bool,
) -> Option<[i32; 3]> {
    let store = stream.collision_store();
    let dimension = stream.current_dimension();
    let mode = stream.network_id_mode();
    let sx = wx >> 4;
    let sz = wz >> 4;
    let lx = (wx & 15) as u8;
    let lz = (wz & 15) as u8;
    let mut y = y_min;
    while y <= y_max {
        let sy = y >> 4;
        let section_end = (((sy + 1) << 4) - 1).min(y_max);
        if let Some(section) = store.sub_chunk_ref(world::SubChunkKey::new(dimension, sx, sy, sz)) {
            for cy in y..=section_end {
                if let Some(runtime) = section.runtime_id(0, lx, (cy & 15) as u8, lz)
                    && let Some(id) = collisions.block_identifier(mode, runtime)
                    && predicate(id)
                {
                    return Some([wx, cy, wz]);
                }
            }
        }
        y = section_end + 1;
    }
    None
}

fn runtime_id_in(store: &world::ChunkStore, dimension: i32, p: [i32; 3]) -> Option<u32> {
    let section = store.sub_chunk_ref(world::SubChunkKey::new(
        dimension,
        p[0] >> 4,
        p[1] >> 4,
        p[2] >> 4,
    ));
    let ptr = section
        .map(|section| section as *const world::SubChunk as usize)
        .unwrap_or(0);
    if let Some(hit) = CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.sync_dimension(dimension);
        cache.runtime.get(&p).and_then(|cached| {
            (cached.section == ptr).then_some(cached.id)
        })
    }) {
        return hit;
    }
    let value = section.and_then(|section| {
        section.runtime_id(0, (p[0] & 15) as u8, (p[1] & 15) as u8, (p[2] & 15) as u8)
    });
    CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.dimension != dimension {
            return;
        }
        cache.sync_section(p, ptr, section);
        cache.runtime.insert(p, CachedRuntime { section: ptr, id: value });
    });
    value
}

fn passable_forest_floor(id: &str) -> bool {
    matches!(
        id,
        "minecraft:air"
            | "minecraft:short_grass"
            | "minecraft:tallgrass"
            | "minecraft:tall_grass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:leaf_litter"
            | "minecraft:snow_layer"
            | "minecraft:deadbush"
            | "minecraft:dandelion"
            | "minecraft:poppy"
            | "minecraft:wildflowers"
            | "minecraft:pink_petals"
            | "minecraft:red_flower"
            | "minecraft:yellow_flower"
    )
}

fn crosses_water(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    base: [i32; 3],
    target: [i32; 3],
) -> bool {
    let low_y = base[1].min(target[1]).min(63) - 1;
    let high_y = base[1].max(target[1]).min(66);
    if high_y < low_y {
        return false;
    }
    let dx = (target[0] - base[0]) as f32;
    let dz = (target[2] - base[2]) as f32;
    let steps = (dx.hypot(dz) / 2.0).ceil().clamp(2.0, 26.0) as i32;
    for i in 1..steps {
        let sx = base[0] + (target[0] - base[0]) * i / steps;
        let sz = base[2] + (target[2] - base[2]) * i / steps;
        for sy in low_y..=high_y {
            if identifier(stream, collisions, [sx, sy, sz])
                .is_some_and(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"))
            {
                return true;
            }
        }
    }
    false
}

/// Radius within which a passed-over trunk is worth explaining in the log.
const NEARBY: i32 = 12;

/// Extra cost for a trunk beyond water. Far ones lose to any trunk on this
/// shore; one a few steps across a puddle still beats a hundred-block trip.
fn water_cost(h2: i32) -> i32 {
    if h2 <= NEARBY * NEARBY {
        h2 * 8
    } else {
        10_000
    }
}

/// Candidate trunk base cells within `radius` blocks, before route-cost ranking.
pub fn tree_cells(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    rejected: &[([i32; 3], std::time::Duration)],
    radius: i32,
) -> Vec<[i32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    let mut out = Vec::new();
    let clock = std::time::Instant::now();
    for dy in -6..=6 {
        for dx in -radius..=radius {
            for dz in -radius..=radius {
                if clock.elapsed() >= std::time::Duration::from_millis(10) {
                    return out;
                }
                let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                if !identifier(stream, collisions, cell).is_some_and(super::log) {
                    continue;
                }
                if identifier(stream, collisions, [cell[0], cell[1] - 1, cell[2]])
                    .is_some_and(super::log)
                {
                    continue;
                }
                if rejected.iter().any(|(p, _)| p[0] == cell[0] && p[2] == cell[2]) {
                    continue;
                }
                out.push(cell);
            }
        }
    }
    out
}

pub fn tree(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    rejected: &[([i32; 3], std::time::Duration)],
    own: &[[i32; 3]],
) -> Option<[i32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    let dim = stream.current_dimension();
    let store = stream.collision_store();
    let mode = stream.network_id_mode();
    let mut best: Option<([i32; 3], i32)> = None;
    // Nearest trunk base passed over, and the check that did it.
    let mut skipped: Option<([i32; 3], i32, &'static str)> = None;
    let mut skip = |p: [i32; 3], h2: i32, check: &'static str| {
        if h2 <= NEARBY * NEARBY && skipped.is_none_or(|(_, nearest, _)| h2 <= nearest) {
            skipped = Some((p, h2, check));
        }
    };
    let clock = std::time::Instant::now();
    // Expand in concentric rings so nearby trees are found quickly instead
    // of scanning 200k+ blocks. Beyond radius 48 we step by 2 horizontally so
    // the scan reaches the 76-block forest belt well within the 25 ms budget.
    for radius in 1_i32..=76 {
        if best.is_some_and(|(_, s)| radius * radius >= s)
            || clock.elapsed() >= std::time::Duration::from_millis(25)
        {
            break;
        }
        let step = if radius > 48 { 2_usize } else { 1_usize };
        for x in (-radius..=radius).step_by(step) {
            for z in (-radius..=radius).step_by(step) {
                if x.abs() != radius && z.abs() != radius {
                    continue;
                }
                let h2 = x * x + z * z;
                if best.is_some_and(|(_, s)| h2 >= s) {
                    continue;
                }
                let wx = base[0] + x;
                let wz = base[2] + z;
                let cx = wx >> 4;
                let cz = wz >> 4;
                let lx = (wx & 15) as u8;
                let lz = (wz & 15) as u8;
                let mut cached_cy = i32::MIN;
                let mut cached_section = None;
                // Restrict uphill tree selection (+6) so sheer cliff-top trunks never trap the bot
                // below them, while scanning down into the y>=62 valley when perched on a high ridge.
                let min_dy = if base[1] > 74 {
                    -(base[1] - 62).min(36)
                } else {
                    -8
                };
                for y in min_dy..=6 {
                    let v_cost = if y > 0 { y * y * 24 } else { (-y) * 16 };
                    let score = h2 + v_cost;
                    if best.is_some_and(|(_, s)| score >= s) {
                        continue;
                    }
                    let wy = base[1] + y;
                    let cy = wy >> 4;
                    if cy != cached_cy {
                        cached_cy = cy;
                        cached_section =
                            store.sub_chunk_ref(world::SubChunkKey::new(dim, cx, cy, cz));
                    }
                    let Some(section) = cached_section else {
                        continue;
                    };
                    let Some(rid) = section.runtime_id(0, lx, (wy & 15) as u8, lz) else {
                        continue;
                    };
                    let Some(id) = collisions.block_identifier(mode, rid) else {
                        continue;
                    };
                    if !super::log(id) {
                        continue;
                    }
                    let p = [wx, wy, wz];
                    let below = identifier(stream, collisions, [p[0], p[1] - 1, p[2]]);
                    let trunk_base = !below.is_some_and(super::log);
                    if rejected
                        .iter()
                        .any(|(point, _)| point[0] == p[0] && point[2] == p[2])
                    {
                        if trunk_base {
                            skip(p, h2, "recently rejected");
                        }
                        continue;
                    }
                    // Prefer trunks grounded on soil/wood with at least one adjacent dry footing
                    // cell so we never target trunks perched on sheer cliffs or over water.
                    // The top of a partly cut tree hangs over its old base. It
                    // still counts while a player on that ground can reach it.
                    let overhang = if trunk_base {
                        (0..=3)
                            .find(|n| {
                                !identifier(stream, collisions, [p[0], p[1] - 1 - n, p[2]])
                                    .is_some_and(passable_forest_floor)
                            })
                            .unwrap_or(0)
                    } else {
                        0
                    };
                    let foot = p[1] - overhang;
                    // A log block is a tree whatever lies beneath it; the
                    // structure guard below is what protects other players'
                    // builds, so ground material must never veto a trunk.
                    let _ = foot;
                    // Stand cells within a 2-block ring, matching the ~4.5
                    // block mining reach and the 1-block step/jump allowance.
                    // Cardinal-only footing vetoed the decoded rim stands two
                    // blocks from the trunk on the crater edge.
                    let reachable_footing =
                        (-2_i32..=2)
                            .flat_map(|dx| (-2_i32..=2).map(move |dz| (dx, dz)))
                            .filter(|&(dx, dz)| dx.abs().max(dz.abs()) <= 2 && (dx != 0 || dz != 0))
                            .any(|(dx, dz)| {
                                (-1..=0).any(|dy| {
                                    let stand = [p[0] + dx, foot + dy, p[2] + dz];
                                    identifier(
                                        stream,
                                        collisions,
                                        [stand[0], stand[1] - 1, stand[2]],
                                    )
                                    .is_some_and(natural_solid)
                                        && identifier(stream, collisions, stand)
                                            .is_some_and(passable_forest_floor)
                                        && identifier(
                                            stream,
                                            collisions,
                                            [stand[0], stand[1] + 1, stand[2]],
                                        )
                                        .is_some_and(passable_forest_floor)
                                })
                            });
                    if !reachable_footing {
                        if trunk_base {
                            skip(p, h2, "footing");
                        }
                        continue;
                    }
                    // Strongly prefer same-shore trees over trunks across a river
                    // (exceeds max 76^2 radius score so any same-shore tree wins).
                    let water_penalty = if h2 >= 9 && crosses_water(stream, collisions, base, p) {
                        skip(p, h2, "water");
                        water_cost(h2)
                    } else {
                        0
                    };
                    let total_score = score + water_penalty;
                    if best.is_some_and(|(_, s)| total_score >= s) {
                        continue;
                    }
                    let leaves = (1..=10).any(|dy| {
                        (-2..=2).any(|dx| {
                            (-2..=2).any(|dz| {
                                identifier(stream, collisions, [p[0] + dx, p[1] + dy, p[2] + dz])
                                    .is_some_and(|id| id.ends_with("_leaves"))
                            })
                        })
                    });
                    // A guard-0 log is proven natural and outside every
                    // structure, so missing leaves cannot mean a log wall in
                    // somebody's build. Keep the construction guards below.
                    let guard_zero = !constructed_near(stream, collisions, p, 3)
                        && !threatens_structure(stream, collisions, p, own);
                    // Never harvest a trunk beside built structures: a log
                    // cabin or treehouse reads as logs plus leaves, so the
                    // construction veto is what keeps it standing.
                    if !leaves && !guard_zero {
                        skip(p, h2, "no leaves");
                    } else if constructed_near(stream, collisions, p, 3) {
                        skip(p, h2, "structure");
                    } else if threatens_structure(stream, collisions, p, own) {
                        // Wide guard last: it reads hundreds of cells, so it
                        // runs only for a candidate that would become best.
                        skip(p, h2, "structure_wide");
                    } else {
                        best = Some((p, total_score));
                    }
                }
            }
        }
    }
    let chosen = best.map(|(p, _)| p);
    if let (Some(tree), Some((trunk, h2, check))) =
        (chosen, skipped.filter(|(p, _, _)| Some(*p) != chosen))
    {
        // The trunk column, then each side, from two below to one above.
        let around = [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)].map(|(dx, dz)| {
            [-2, -1, 0, 1].map(|dy| {
                let p = [trunk[0] + dx, trunk[1] + dy, trunk[2] + dz];
                identifier(stream, collisions, p).unwrap_or("unknown")
            })
        });
        tracing::info!(
            ?tree,
            ?trunk,
            distance = (h2 as f32).sqrt(),
            check,
            ?around,
            "Gathering passed over a nearby trunk"
        );
    }
    chosen
}

/// Find reachable foliage on the approach to a trunk without removing footing.
pub(super) fn tree_obstruction(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    trunk: [i32; 3],
) -> Option<[i32; 3]> {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
    let target = sim::Vec3::new(
        trunk[0] as f64 + 0.5,
        trunk[1] as f64 + 0.5,
        trunk[2] as f64 + 0.5,
    );
    let delta = target - eye;
    let length = delta.length_squared().sqrt();
    if length < 0.01 {
        return None;
    }
    let hit = world
        .block_interaction_ray_current(
            eye,
            delta * (1. / length),
            f64::from(super::INTERACTION_DISTANCE),
        )
        .ok()??;
    let p = hit.block_pos;
    (p[1] as f32 >= feet[1].floor()
        && identifier(stream, collisions, p).is_some_and(|id| id.ends_with("_leaves"))
        && super::escape::safe_resource_cut(stream, collisions, p))
    .then_some(p)
}

/// Resolve an exposed top face from collision geometry, including partial-height blocks.
pub fn top_face(world: &sim::PaletteWorld<'_>, block: [i32; 3]) -> Option<[f32; 3]> {
    let origin = sim::Vec3::new(
        block[0] as f64 + 0.5,
        block[1] as f64 + 1.01,
        block[2] as f64 + 0.5,
    );
    let hit = world
        .block_interaction_ray_current(origin, sim::Vec3::new(0., -1., 0.), 1.02)
        .ok()??;
    (hit.block_pos == block && hit.face == 1).then_some([
        block[0] as f32 + hit.hit_local.x as f32,
        block[1] as f32 + hit.hit_local.y as f32 - 0.001,
        block[2] as f32 + hit.hit_local.z as f32,
    ])
}

/// Just inside the middle of one side of a full block. Sides are numbered down,
/// up, north, south, west, east.
pub fn face_center(block: [i32; 3], face: u8) -> [f32; 3] {
    let mut point = block.map(|v| v as f32 + 0.5);
    let axis = [1, 2, 0][usize::from(face / 2).min(2)];
    point[axis] += if face % 2 == 1 { 0.499 } else { -0.499 };
    point
}

/// Returns the center of a block's collision box (falling back to the cell center),
/// so thin blocks such as open or closed doors are aimed directly at their actual hitbox.
pub fn block_center(world: &sim::PaletteWorld<'_>, block: [i32; 3]) -> [f32; 3] {
    use sim::CollisionWorld;
    let probe = sim::Aabb::new(
        sim::Vec3::new(
            block[0] as f64 + 0.001,
            block[1] as f64 + 0.001,
            block[2] as f64 + 0.001,
        ),
        sim::Vec3::new(
            block[0] as f64 + 0.999,
            block[1] as f64 + 0.999,
            block[2] as f64 + 0.999,
        ),
    );
    if let Ok(boxes) = world.collision_boxes(probe) {
        if let Some(aabb) = boxes.value.first() {
            return [
                ((aabb.min.x + aabb.max.x) * 0.5) as f32,
                ((aabb.min.y + aabb.max.y) * 0.5) as f32,
                ((aabb.min.z + aabb.max.z) * 0.5) as f32,
            ];
        }
    }
    block.map(|v| v as f32 + 0.5)
}

pub fn placement(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
) -> Option<([i32; 3], [i32; 3])> {
    use sim::CollisionWorld;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let base = feet.map(|v| v.floor() as i32);
    for (dx, dz) in [
        (1, 0),
        (-1, 0),
        (0, 1),
        (0, -1),
        (1, 1),
        (-1, -1),
        (1, -1),
        (-1, 1),
        (2, 0),
        (-2, 0),
        (0, 2),
        (0, -2),
    ] {
        let destination = [base[0] + dx, base[1], base[2] + dz];
        // Never try to place a solid block into a cell overlapping the player's own hitbox.
        let overlaps_player = (feet[0] + 0.35) > destination[0] as f32
            && (feet[0] - 0.35) < (destination[0] + 1) as f32
            && (feet[2] + 0.35) > destination[2] as f32
            && (feet[2] - 0.35) < (destination[2] + 1) as f32
            && (feet[1] + 1.8) > destination[1] as f32
            && feet[1] < (destination[1] + 1) as f32;
        if overlaps_player {
            continue;
        }
        let ground = [destination[0], destination[1] - 1, destination[2]];
        let replaceable = world.is_air(destination) == Ok(true)
            || identifier(stream, collisions, destination).is_some_and(|id| {
                matches!(
                    id,
                    "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                        | "minecraft:leaf_litter"
                        | "minecraft:deadbush"
                        | "minecraft:snow_layer"
                )
            });
        if !replaceable {
            continue;
        }
        let Ok(sample) = world.block_physics(ground) else {
            continue;
        };
        if sample.layers.iter().any(|v| v.fluid_height_blocks > 0.) {
            continue;
        }
        let Some(aim) = top_face(&world, ground) else {
            continue;
        };
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let target = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
        let delta = target - eye;
        let distance = delta.length_squared().sqrt();
        if distance > f64::from(super::INTERACTION_DISTANCE) || distance < 0.01 {
            continue;
        }
        // A vertical support check alone can select a face hidden from the player.
        if world
            .block_interaction_ray_current(eye, delta * (1. / distance), distance + 0.01)
            .ok()
            .flatten()
            .is_some_and(|hit| hit.block_pos == ground && hit.face == 1)
        {
            return Some((ground, destination));
        }
    }
    None
}
