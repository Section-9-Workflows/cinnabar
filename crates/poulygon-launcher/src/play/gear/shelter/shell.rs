//! Holes in a remembered refuge's shell that a patch may fill.
use super::{ROOM_DEPTH, Shelter, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;

impl Shelter {
    /// Cells of the shell that `intact_shell` requires solid but that are
    /// open air now: the only cells a patch may fill. Anything else in the
    /// shell, including another player's blocks, is left alone.
    pub(in crate::play::gear) fn shell_holes(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Vec<[i32; 3]> {
        let air =
            |p: &[i32; 3]| terrain::identifier(stream, collisions, *p) == Some("minecraft:air");
        if self.cavity.is_empty() {
            let mut holes = Vec::new();
            for depth in 0..=3 {
                for across in -1..=1 {
                    for height in -1..=2 {
                        if depth < 3 && across == 0 && (0..=1).contains(&height) {
                            continue;
                        }
                        let p = self.cell(depth, height, across);
                        if air(&p) {
                            holes.push(p);
                        }
                    }
                }
            }
            return holes;
        }
        let mut room: std::collections::HashSet<_> = self.cavity.iter().copied().collect();
        for d in 0..ROOM_DEPTH {
            for h in 0..2 {
                room.insert(self.cell(d, h, 0));
            }
        }
        let mut openings = vec![self.cell(-1, 0, 0), self.cell(-1, 1, 0)];
        if let Some((_, outside)) = self.exit {
            openings.push(outside);
            openings.push([outside[0], outside[1] + 1, outside[2]]);
        }
        let mut holes: Vec<_> = room
            .iter()
            .flat_map(|p| {
                [
                    [1, 0, 0],
                    [-1, 0, 0],
                    [0, 1, 0],
                    [0, -1, 0],
                    [0, 0, 1],
                    [0, 0, -1],
                ]
                .map(|v| [p[0] + v[0], p[1] + v[1], p[2] + v[2]])
            })
            .filter(|q| !room.contains(q) && !openings.contains(q) && air(q))
            .collect();
        holes.sort_unstable();
        holes.dedup();
        holes
    }

    pub(in crate::play::gear) fn shelter_torch_spot(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        existing: &[[i32; 3]],
    ) -> Option<([i32; 3], [f32; 3])> {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let approach = self.cell(-1, 0, 0);
        let candidates = [
            [approach[0] + 1, approach[1], approach[2]],
            [approach[0] - 1, approach[1], approach[2]],
            [approach[0], approach[1], approach[2] + 1],
            [self.cell(-1, 0, 0)[0] - 1, self.cell(-1, 0, 0)[1], self.cell(-2, 0, 0)[2]],
            [self.cell(-1, 0, 0)[0] + 1, self.cell(-1, 0, 0)[1], self.cell(-2, 0, 0)[2]],
        ];
        for cell in candidates {
            let ground = [cell[0], cell[1] - 1, cell[2]];
            if terrain::identifier(stream, collisions, cell) != Some("minecraft:air") {
                continue;
            }
            if !terrain::identifier(stream, collisions, ground)
                .is_some_and(terrain::shelter_shell_solid)
            {
                continue;
            }
            if existing.iter().any(|p| {
                (p[0] - cell[0]).abs() <= 4 && (p[2] - cell[2]).abs() <= 4
            }) {
                continue;
            }
            let aim = terrain::face_center(ground, 1_u8);
            let Some(stand) = terrain::stand_for_fill_face(
                stream, collisions, cell, ground, 1_u8, feet,
            ) else {
                continue;
            };
            let eye = sim::Vec3::new(
                stand[0].into(),
                f64::from(stand[1]) + 1.62,
                stand[2].into(),
            );
            let target = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = target - eye;
            let dist = delta.length_squared().sqrt();
            if dist <= 0.01 || dist > f64::from(super::super::INTERACTION_DISTANCE) {
                continue;
            }
            let visible = world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten()
                .is_some_and(|hit| hit.block_pos == ground && hit.face == 1);
            if visible {
                return Some((ground, stand));
            }
        }
        None
    }

    pub(in crate::play::gear) fn dirt_shell_cells(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Vec<[i32; 3]> {
        if self.cavity.is_empty() {
            return Vec::new();
        }
        let mut room: std::collections::HashSet<_> = self.cavity.iter().copied().collect();
        for d in 0..ROOM_DEPTH {
            for h in 0..2 {
                room.insert(self.cell(d, h, 0));
            }
        }
        let mut openings = vec![self.cell(-1, 0, 0), self.cell(-1, 1, 0)];
        if let Some((_, outside)) = self.exit {
            openings.push(outside);
            openings.push([outside[0], outside[1] + 1, outside[2]]);
        }
        let mut cells: Vec<_> = room
            .iter()
            .flat_map(|p| {
                [
                    [1, 0, 0],
                    [-1, 0, 0],
                    [0, 1, 0],
                    [0, -1, 0],
                    [0, 0, 1],
                    [0, 0, -1],
                ]
                .map(|v| [p[0] + v[0], p[1] + v[1], p[2] + v[2]])
            })
            .filter(|q| !room.contains(q) && !openings.contains(q))
            .filter(|q| {
                matches!(
                    terrain::identifier(stream, collisions, *q),
                    Some("minecraft:dirt" | "minecraft:coarse_dirt" | "minecraft:grass_block")
                )
            })
            .collect();
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    pub(in crate::play::gear) fn shell_status(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> (bool, Vec<[i32; 3]>) {
        if self.cavity.is_empty() {
            return (self.intact_shell(stream, collisions), Vec::new());
        }
        let mut holes = self.shell_holes(stream, collisions);
        let mut room: std::collections::HashSet<_> = self.cavity.iter().copied().collect();
        for d in 0..ROOM_DEPTH {
            for h in 0..2 {
                room.insert(self.cell(d, h, 0));
            }
        }
        let mut openings = vec![self.cell(-1, 0, 0), self.cell(-1, 1, 0)];
        if let Some((_, outside)) = self.exit {
            openings.push(outside);
            openings.push([outside[0], outside[1] + 1, outside[2]]);
        }
        let invalid: Vec<_> = room
            .iter()
            .flat_map(|p| {
                [
                    [1, 0, 0],
                    [-1, 0, 0],
                    [0, 1, 0],
                    [0, -1, 0],
                    [0, 0, 1],
                    [0, 0, -1],
                ]
                .map(|v| [p[0] + v[0], p[1] + v[1], p[2] + v[2]])
            })
            .filter(|q| !room.contains(q) && !openings.contains(q))
            .filter(|q| {
                terrain::identifier(stream, collisions, *q)
                    .is_some_and(|id| id != "minecraft:air" && !terrain::shelter_shell_solid(id))
            })
            .collect();
        holes.extend(invalid);
        holes.sort_unstable();
        holes.dedup();
        (holes.is_empty() && self.intact_shell(stream, collisions), holes)
    }
}
