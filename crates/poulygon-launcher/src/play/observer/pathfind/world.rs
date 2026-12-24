//! Live-world queries used by the path search. Missing chunks fail closed.

use super::Cell;
use crate::play::gear;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use sim::{BlockPhysicsFlags, CollisionWorld, PaletteWorld};

pub(in crate::play) struct LiveWorld<'a> {
    stream: &'a WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    world: PaletteWorld<'a>,
    hostiles: Vec<[f32; 3]>,
}

impl<'a> LiveWorld<'a> {
    pub fn open(stream: &'a WorldStream, collisions: &'a PhysicsCollisionRegistries) -> Self {
        let world = PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let hostiles = stream
            .authority()
            .remote_actors()
            .filter(|actor| {
                !actor.life().dead && crate::play::observer::survival::hostile(actor)
            })
            .map(|actor| actor.position)
            .collect();
        Self {
            stream,
            collisions,
            world,
            hostiles,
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

    pub fn runtime_id(&self, cell: Cell) -> Option<u32> {
        gear::terrain::runtime_id(self.stream, cell)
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

    pub fn light_penalty(&self, _point: [f32; 3]) -> u32 {
        0
    }

    pub fn mob_penalty(&self, point: [f32; 3]) -> u32 {
        let mut penalty = 0_u32;
        for h in &self.hostiles {
            if (h[1] - point[1]).abs() > 5.0 {
                continue;
            }
            let d = (h[0] - point[0]).hypot(h[2] - point[2]);
            if d <= 5.0 {
                penalty = penalty.saturating_add(35);
            } else if d <= 9.0 {
                penalty = penalty.saturating_add(14);
            }
        }
        penalty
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
        gear::terrain::first_constructed(self.stream, self.collisions, cell, &[]).is_some()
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
