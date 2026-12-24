//! Live-world queries used by the path search. Missing chunks fail closed.

use super::Cell;
use crate::play::gear;
use crate::play::observer::survival::hostile;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::{BlockPhysicsFlags, CollisionWorld, PaletteWorld};

pub(in crate::play) struct LiveWorld<'a> {
    stream: &'a WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    world: PaletteWorld<'a>,
}

impl<'a> LiveWorld<'a> {
    pub fn open(stream: &'a WorldStream, collisions: &'a PhysicsCollisionRegistries) -> Self {
        let world = PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        Self {
            stream,
            collisions,
            world,
        }
    }

    pub fn collision(&self) -> &PaletteWorld<'a> {
        &self.world
    }

    pub fn stream(&self) -> &WorldStream {
        self.stream
    }

    pub fn collisions(&self) -> &PhysicsCollisionRegistries {
        self.collisions
    }

    pub fn generation(&self) -> u64 {
        self.stream.collision_store().collision_generation()
    }

    pub fn identifier(&self, cell: Cell) -> Option<&str> {
        gear::terrain::identifier(self.stream, self.collisions, cell)
    }

    pub fn loaded(&self, cell: Cell) -> bool {
        self.stream.collision_store().is_sub_chunk_loaded(world_key(
            self.stream.current_dimension(),
            cell,
        ))
    }

    pub fn water_at(&self, cell: Cell) -> bool {
        self.world.block_physics(cell).is_ok_and(|sample| {
            sample
                .layers
                .iter()
                .any(|layer| layer.fluid_height_blocks > 0.)
        })
    }

    pub fn lava_or_hazard(&self, cell: Cell) -> bool {
        self.world.block_physics(cell).is_ok_and(|sample| {
            sample.layers.iter().any(|layer| {
                layer.flags.contains(BlockPhysicsFlags::LAVA)
                    || layer.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
                    || layer.flags.contains(BlockPhysicsFlags::COBWEB)
            })
        })
    }

    pub fn swim_at(&self, x: f32, z: f32, from_y: f32) -> Option<[f32; 3]> {
        let bx = x.floor() as i32;
        let bz = z.floor() as i32;
        let top = from_y.floor() as i32 + 2;
        let bottom = from_y.floor() as i32 - 4;
        for y in (bottom..=top).rev() {
            let cell = [bx, y, bz];
            if !self.loaded(cell) {
                return None;
            }
            if self.lava_or_hazard(cell) {
                return None;
            }
            if !self.water_at(cell) {
                continue;
            }
            let head = [bx, y + 1, bz];
            if self.lava_or_hazard(head) {
                return None;
            }
            let feet_y = y as f32 + 0.4;
            return Some([x, feet_y, z]);
        }
        None
    }

    pub fn light_penalty(&self, point: [f32; 3]) -> u32 {
        match self
            .stream
            .solved_light_at([point[0], point[1] + 1., point[2]])
        {
            Some((block, sky)) => {
                let light = block.max(sky);
                if light >= 8 {
                    0
                } else {
                    u32::from(8 - light) * 4
                }
            }
            None => 6,
        }
    }

    pub fn mob_penalty(&self, point: [f32; 3]) -> u32 {
        let mut penalty = 0;
        for actor in self.stream.authority().remote_actors() {
            if !hostile(actor) || !actor.position.iter().all(|v| v.is_finite()) {
                continue;
            }
            let dx = actor.position[0] - point[0];
            let dy = actor.position[1] - point[1];
            let dz = actor.position[2] - point[2];
            let dist = (dx * dx + dy * dy + dz * dz).sqrt();
            if dist < 8. {
                penalty += ((8. - dist) * 20.) as u32;
            }
        }
        penalty
    }

    pub fn constructed(&self, cell: Cell) -> bool {
        self.identifier(cell)
            .is_some_and(gear::terrain::is_constructed)
    }

    pub fn touches_constructed(&self, cell: Cell) -> bool {
        const DIRS: [Cell; 6] = [
            [1, 0, 0],
            [-1, 0, 0],
            [0, 1, 0],
            [0, -1, 0],
            [0, 0, 1],
            [0, 0, -1],
        ];
        DIRS.iter().any(|d| {
            self.constructed([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]])
        })
    }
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
            | "minecraft:sand"
            | "minecraft:gravel"
            | "minecraft:netherrack"
            | "minecraft:deepslate"
            | "minecraft:cobbled_deepslate"
    ) || (id.starts_with("minecraft:") && id.ends_with("_planks"))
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
    } else if natural_breakable(id) {
        Some("_pickaxe")
    } else {
        None
    }
}

/// Steer a swimming player toward `goal` and hold jump so they rise in water.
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
    *jumping = true;
    input.jump = semantic_input::ActionPhase {
        pressed: true,
        held: true,
        released: false,
    };
}
