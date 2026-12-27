//! Holes in a remembered refuge's shell that a patch may fill.
use super::{ROOM_DEPTH, Shelter, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;

impl Shelter {
    /// Cells of the shell that `intact_shell` requires solid but that are
    /// open air now: the only cells a patch may fill. Anything else in the
    /// shell, including another player's blocks, is left alone.
    pub(super) fn shell_holes(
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
