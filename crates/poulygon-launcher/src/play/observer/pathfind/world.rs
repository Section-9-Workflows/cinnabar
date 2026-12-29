//! Live-world queries used by the path search. Missing chunks fail closed.

use super::Cell;
use super::terrain_cache::TerrainCache;
use crate::play::gear;
use crate::play::gear::terrain::Blocks;
use crate::play::observer::navigation::standing_with_drop;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::{BlockPhysicsFlags, PaletteWorld};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

/// Depth checked before a full drop scan. Most columns have a floor this close.
const SHALLOW_DROP: f32 = 2.;

pub(in crate::play) struct LiveWorld<'a> {
    blocks: Blocks<'a>,
    collisions: &'a PhysicsCollisionRegistries,
    terrain: TerrainCache<'a>,
    hostiles: Vec<[f32; 3]>,
    refuge_shell: Vec<Cell>,
    /// Answers for this view. The borrowed stream cannot change while it lives,
    /// and a search asks for the same column from each of its neighbours.
    stands: RefCell<HashMap<[u32; 4], Option<[f32; 3]>>>,
    swims: RefCell<HashMap<[u32; 3], Option<[f32; 3]>>>,
}

/// One step among berry bushes costs half a heart or more, so a long walk around
/// is the better route.
const HURT_COST: u32 = 60;
/// A few extra steps: enough to walk one block further in, not for a long detour.
const LEDGE_COST: u32 = 6;
/// One cave step costs as much as this many more steps in the open.
const CAVE_COST: u32 = 8;
/// Highest feet cell that can count as a cave.
const CAVE_TOP: i32 = 60;

impl<'a> LiveWorld<'a> {
    pub fn open(stream: &'a WorldStream, collisions: &'a PhysicsCollisionRegistries) -> Self {
        Self::open_with_shell(stream, collisions, Vec::new())
    }

    pub fn open_with_shell(
        stream: &'a WorldStream,
        collisions: &'a PhysicsCollisionRegistries,
        refuge_shell: Vec<Cell>,
    ) -> Self {
        let hostiles = stream
            .authority()
            .remote_actors()
            .filter(|actor| {
                !actor.life().dead && crate::play::observer::survival::hostile(actor)
            })
            .map(|actor| actor.position)
            .collect();
        Self::over(Blocks::of(stream), collisions, hostiles, refuge_shell)
    }

    fn over(
        blocks: Blocks<'a>,
        collisions: &'a PhysicsCollisionRegistries,
        hostiles: Vec<[f32; 3]>,
        refuge_shell: Vec<Cell>,
    ) -> Self {
        let world = PaletteWorld::for_movement(
            blocks.store,
            collisions.registry(blocks.mode),
            blocks.dimension,
        );
        Self {
            blocks,
            collisions,
            terrain: TerrainCache::new(world),
            hostiles,
            refuge_shell,
            stands: RefCell::default(),
            swims: RefCell::default(),
        }
    }

    /// The uncached world, for the movement simulator.
    pub fn collision(&self) -> &PaletteWorld<'a> {
        self.terrain.live()
    }

    /// Cached terrain for box and standing checks.
    pub fn terrain(&self) -> &TerrainCache<'a> {
        &self.terrain
    }

    /// Keeps the terrain as it is now, for a search on another thread.
    pub fn retain(&self) -> RetainedWorld {
        RetainedWorld {
            store: self.blocks.store.collision_snapshot(),
            mode: self.blocks.mode,
            dimension: self.blocks.dimension,
            collisions: self.collisions.clone(),
            hostiles: self.hostiles.clone(),
            refuge_shell: self.refuge_shell.clone(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.blocks.store.collision_generation()
    }

    pub fn identifier(&self, cell: Cell) -> Option<&str> {
        self.blocks.identifier(self.collisions, cell)
    }

    pub fn runtime_id(&self, cell: Cell) -> Option<u32> {
        self.blocks.runtime_id(cell)
    }

    /// Whether a door in `cell` currently leaves its cell walkable, judged by
    /// the door's own open state. `None` when the state cannot be read.
    pub fn door_open(&self, cell: Cell) -> Option<bool> {
        let id = self.runtime_id(cell)?;
        let value: serde_json::Value =
            serde_json::from_str(self.collisions.block_canonical_state(self.blocks.mode, id)?)
                .ok()?;
        let state = value.get("open_bit")?;
        let state = state.get("value").unwrap_or(state);
        state.as_bool().or_else(|| state.as_i64().map(|v| v != 0))
    }

    pub fn loaded(&self, cell: Cell) -> bool {
        self.blocks.store.is_sub_chunk_loaded(world_key(
            self.blocks.dimension,
            cell,
        ))
    }

    pub fn water_at(&self, cell: Cell) -> bool {
        self.terrain
            .layers(cell)
            .is_ok_and(|layers| layers.iter().any(|layer| layer.fluid_height_blocks > 0.))
    }

    pub fn lava_or_hazard(&self, cell: Cell) -> bool {
        self.terrain.layers(cell).is_ok_and(|layers| {
            layers.iter().any(|layer| {
                layer.flags.contains(BlockPhysicsFlags::LAVA)
                    || layer.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
                    || layer.flags.contains(BlockPhysicsFlags::COBWEB)
            })
        })
    }

    pub fn in_water_at(&self, feet: [f32; 3]) -> bool {
        let cell = [
            feet[0].floor() as i32,
            feet[1].floor() as i32,
            feet[2].floor() as i32,
        ];
        self.water_at(cell)
            || (self.water_at([cell[0], cell[1] - 1, cell[2]])
                && feet[1] - feet[1].floor() < 0.25)
    }

    /// Highest standing point at or below `from_y`, down to `max_drop`.
    pub fn stand(&self, x: f32, z: f32, from_y: f32, max_drop: f32) -> Option<[f32; 3]> {
        let key = [x, z, from_y, max_drop].map(f32::to_bits);
        if let Some(known) = self.stands.borrow().get(&key) {
            return *known;
        }
        let shallow = max_drop.min(SHALLOW_DROP);
        let found = standing_with_drop(&self.terrain, x, z, from_y, shallow).or_else(|| {
            (max_drop > shallow)
                .then(|| standing_with_drop(&self.terrain, x, z, from_y, max_drop))
                .flatten()
        });
        self.stands.borrow_mut().insert(key, found);
        found
    }

    /// Water surface a swimmer can hold at or below `from_y`.
    pub fn swim_at(&self, x: f32, z: f32, from_y: f32) -> Option<[f32; 3]> {
        let key = [x, z, from_y].map(f32::to_bits);
        if let Some(known) = self.swims.borrow().get(&key) {
            return *known;
        }
        let found = self.find_swim(x, z, from_y);
        self.swims.borrow_mut().insert(key, found);
        found
    }

    fn find_swim(&self, x: f32, z: f32, from_y: f32) -> Option<[f32; 3]> {
        let bx = x.floor() as i32;
        let bz = z.floor() as i32;
        let fy = from_y.floor() as i32;
        // Check water at or one block above `fy` (pond surface or waterfall
        // climb), stopping at any solid roof or hazard.
        let mut water_y = None;
        for dy in 0..=1 {
            let cell = [bx, fy + dy, bz];
            if !self.loaded(cell) || self.lava_or_hazard(cell) {
                break;
            }
            if self.water_at(cell) {
                water_y = Some(fy + dy);
            } else if dy > 0 && water_y.is_some() {
                break;
            } else if !self.identifier(cell).is_none_or(non_solid_passable) {
                break;
            }
        }
        if let Some(y) = water_y {
            let head = [bx, y + 1, bz];
            if !self.loaded(head) || self.lava_or_hazard(head) {
                return None;
            }
            return Some([x, y as f32 + 0.4, z]);
        }
        // Otherwise scan down through open air for a pond or stream below
        // (up to PATHFIND_DROP), stopping at the first solid floor so dry
        // bridges and roofs never look like water.
        let max_drop = super::PATHFIND_DROP as i32;
        for dy in 1..=max_drop {
            let y = fy - dy;
            let cell = [bx, y, bz];
            if !self.loaded(cell) || self.lava_or_hazard(cell) {
                return None;
            }
            if self.water_at(cell) {
                let head = [bx, y + 1, bz];
                if !self.loaded(head) || self.lava_or_hazard(head) {
                    return None;
                }
                return Some([x, y as f32 + 0.4, z]);
            }
            if !self.identifier(cell).is_none_or(non_solid_passable) {
                return None;
            }
        }
        None
    }

    /// Extra cost of a stand in a cave: below sea level with rock overhead. Mobs
    /// live there by day too, and routes home led a hurt player through them.
    pub fn cave_penalty(&self, point: [f32; 3]) -> u32 {
        let [x, y, z] = point.map(|v| v.floor() as i32);
        let roofed = y <= CAVE_TOP
            && [4, 8].iter().any(|up| {
                self.identifier([x, y + up, z]).is_some_and(|id| {
                    !non_solid_passable(id)
                        && !id.ends_with("_leaves")
                        && !id.ends_with("_log")
                        && !matches!(id, "minecraft:water" | "minecraft:flowing_water")
                })
            });
        if roofed { CAVE_COST } else { 0 }
    }

    /// Extra cost of a stand near a hostile. The band reaches past the distance
    /// at which a walking trip turns back, so a route in the open stays clear.
    pub fn mob_penalty(&self, point: [f32; 3]) -> u32 {
        let mut penalty = 0_u32;
        for h in &self.hostiles {
            if (h[1] - point[1]).abs() > 5.0 {
                continue;
            }
            let d = (h[0] - point[0]).hypot(h[2] - point[2]);
            if d <= 4.0 {
                penalty = penalty.saturating_add(10);
            } else if d <= 8.0 {
                penalty = penalty.saturating_add(4);
            }
        }
        penalty
    }

    /// Extra cost of standing in or on a block that hurts. It is not a wall,
    /// because a player already among berry bushes must still get out.
    pub fn hurt_penalty(&self, point: [f32; 3]) -> u32 {
        let feet = point.map(|v| v.floor() as i32);
        let inside = [feet, [feet[0], feet[1] + 1, feet[2]]].iter().any(|cell| {
            matches!(
                self.identifier(*cell),
                Some(
                    "minecraft:sweet_berry_bush"
                        | "minecraft:fire"
                        | "minecraft:soul_fire"
                        | "minecraft:wither_rose"
                        | "minecraft:campfire"
                        | "minecraft:soul_campfire"
                )
            )
        });
        let on_top = matches!(
            self.identifier([feet[0], feet[1] - 1, feet[2]]),
            Some(
                "minecraft:magma"
                    | "minecraft:cactus"
                    | "minecraft:campfire"
                    | "minecraft:soul_campfire"
            )
        );
        if inside || on_top { HURT_COST } else { 0 }
    }

    /// Extra cost of a stand right beside a drop of more than three blocks. A
    /// jump lands there with speed left over, and the feet slid off the edge.
    pub fn ledge_penalty(&self, point: [f32; 3]) -> u32 {
        let feet = point.map(|v| v.floor() as i32);
        let drop = [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dz)| {
            (0..=4).all(|down| {
                self.identifier([feet[0] + dx, feet[1] - down, feet[2] + dz])
                    == Some("minecraft:air")
            })
        });
        if drop { LEDGE_COST } else { 0 }
    }

    pub fn hostile_near(&self, point: [f32; 3], radius: f32) -> bool {
        self.hostiles.iter().any(|h| {
            (h[1] - point[1]).abs() <= 5.0 && (h[0] - point[0]).hypot(h[2] - point[2]) <= radius
        })
    }

    pub fn constructed(&self, cell: Cell) -> bool {
        self.identifier(cell)
            .is_some_and(gear::terrain::is_constructed)
    }

    /// True when cutting this cell could damage a player build.
    pub fn guarded(&self, cell: Cell) -> bool {
        gear::terrain::first_constructed_in(self.blocks, self.collisions, cell, &[]).is_some()
    }

    /// True when `cell` belongs to our own hillside sanctuary shell and must
    /// not be mined or broken by route planning.
    pub fn is_refuge_shell(&self, cell: Cell) -> bool {
        self.refuge_shell.binary_search(&cell).is_ok()
    }
}

/// Terrain and hostiles as they were when a search began.
pub(super) struct RetainedWorld {
    store: Arc<world::ChunkStore>,
    mode: assets::NetworkIdMode,
    dimension: i32,
    collisions: PhysicsCollisionRegistries,
    hostiles: Vec<[f32; 3]>,
    refuge_shell: Vec<Cell>,
}

impl RetainedWorld {
    pub fn open(&self) -> LiveWorld<'_> {
        LiveWorld::over(
            Blocks {
                store: &self.store,
                mode: self.mode,
                dimension: self.dimension,
            },
            &self.collisions,
            self.hostiles.clone(),
            self.refuge_shell.clone(),
        )
    }
}

fn non_solid_passable(id: &str) -> bool {
    matches!(
        id,
        "minecraft:air"
            | "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:snow_layer"
            | "minecraft:ladder"
            | "minecraft:vine"
    )
}

/// Cells a placed scaffold block can replace (air, water, or low foliage).
pub(in crate::play) fn replaceable_for_place(id: &str) -> bool {
    matches!(
        id,
        "minecraft:air"
            | "minecraft:water"
            | "minecraft:flowing_water"
            | "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:snow_layer"
    )
}

fn world_key(dimension: i32, cell: Cell) -> world::SubChunkKey {
    ::world::SubChunkKey::new(dimension, cell[0] >> 4, cell[1] >> 4, cell[2] >> 4)
}

/// Natural blocks the engine may mine with the matching tool.
pub(in crate::play) fn natural_breakable(id: &str) -> bool {
    gear::log(id)
        || (id.starts_with("minecraft:") && id.ends_with("_leaves"))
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
                | "minecraft:stone"
                | "minecraft:granite"
                | "minecraft:diorite"
                | "minecraft:andesite"
                | "minecraft:deepslate"
                | "minecraft:tuff"
                | "minecraft:sandstone"
                | "minecraft:red_sandstone"
        )
}

/// Blocks the engine may place on a route. Sand and gravel are left out because
/// they fall when bridged over water. Planks are kept for the bed and tools.
pub(in crate::play) fn scaffold_item(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:cobblestone"
            | "minecraft:stone"
            | "minecraft:andesite"
            | "minecraft:diorite"
            | "minecraft:granite"
            | "minecraft:netherrack"
            | "minecraft:deepslate"
            | "minecraft:cobbled_deepslate"
    )
}

pub(in crate::play) fn tool_suffix_for(id: &str) -> Option<&'static str> {
    if gear::log(id) || id.ends_with("_leaves") {
        Some("_axe")
    } else if matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:coarse_dirt"
            | "minecraft:podzol"
            | "minecraft:rooted_dirt"
            | "minecraft:sand"
            | "minecraft:red_sand"
            | "minecraft:gravel"
            | "minecraft:clay"
    ) {
        Some("_shovel")
    } else if natural_breakable(id)
        || id.ends_with("_bricks")
        || matches!(
            id,
            "minecraft:cobblestone" | "minecraft:cobbled_deepslate" | "minecraft:stonebrick"
        )
    {
        // By hand, one cobblestone of a night wall took ten seconds.
        Some("_pickaxe")
    } else {
        None
    }
}

/// Steer a swimming player toward `goal`. Hold jump to rise, except when
/// closing on a nearby drop: constant jump launches the player off the item.
pub(in crate::play) fn swim_toward(
    input: &mut crate::play::input::Input,
    rotation: [f32; 2],
    eye: [f32; 3],
    feet: [f32; 3],
    goal: [f32; 3],
    delta: std::time::Duration,
    jumping: &mut bool,
) {
    crate::play::observer::steer(input, rotation, eye, [goal[0], eye[1], goal[2]], delta);
    let yaw = (-(goal[0] - feet[0])).atan2(goal[2] - feet[2]).to_degrees();
    let (sin, cos) = (yaw - rotation[1] - input.look[0]).to_radians().sin_cos();
    input.movement = [sin, cos];
    input.buttons = semantic_input::MovementButtons {
        right: sin > 0.1,
        left: sin < -0.1,
        forward: cos > 0.1,
        backward: cos < -0.1,
    };
    let close_pickup = (goal[0] - feet[0]).hypot(goal[2] - feet[2]) <= 2.5
        && (goal[1] - feet[1]).abs() <= 1.5;
    // Holding jump keeps the player on the pool surface. A planned drop
    // needs the jump released so the body can sink.
    let rise = goal[1] >= feet[1] - 0.6 && (!close_pickup || goal[1] > feet[1] + 0.4);
    *jumping = rise;
    input.jump = if rise {
        semantic_input::ActionPhase {
            pressed: true,
            held: true,
            released: false,
        }
    } else {
        semantic_input::ActionPhase::default()
    };
}
