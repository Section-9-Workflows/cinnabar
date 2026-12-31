//! A clear view of a fixture's support before clicking it.
//!
//! A block use only goes out when the aim ray meets the top face of the cell
//! under the fixture. Inside a half-dug refuge the nearest spot within reach
//! can sit diagonal to that cell, with the shell wall between the eye and the
//! face, so the click never fires and the placement times out.
use super::*;

/// Eye height above the feet of a standing player.
const EYE_HEIGHT: f32 = 1.62;
/// How far from a stand's centre counts as standing in it. Below the 0.7 m
/// at which the walker reports a work goal reached, so it keeps walking.
const STAND_TOLERANCE: f32 = 0.6;

/// Cells beside `p` at its height. From one of them the eye looks down
/// through `p` itself onto the support's top face.
fn beside(p: [i32; 3]) -> [[i32; 3]; 4] {
    [
        [p[0] + 1, p[1], p[2]],
        [p[0] - 1, p[1], p[2]],
        [p[0], p[1], p[2] + 1],
        [p[0], p[1], p[2] - 1],
    ]
}

/// The next step toward a clear view of a fixture's support.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewStep {
    /// Walk to this cell and look from there.
    Stand([i32; 3]),
    /// Dig out this cell first.
    Dig([i32; 3]),
}

/// Plans a view of the support under `p` from a `room` cell beside it,
/// nearest to `feet` first. A cell whose feet and head are `clear` is a
/// stand; otherwise its first blocked cell is dug when `diggable`, and a
/// cell blocked by anything else is skipped.
fn view_step(
    p: [i32; 3],
    feet: [f32; 3],
    room: impl Fn([i32; 3]) -> bool,
    clear: impl Fn([i32; 3]) -> bool,
    diggable: impl Fn([i32; 3]) -> bool,
) -> Option<ViewStep> {
    let gap = |q: &[i32; 3]| (q[0] as f32 + 0.5 - feet[0]).hypot(q[2] as f32 + 0.5 - feet[2]);
    let mut cells: Vec<_> = beside(p).into_iter().filter(|q| room(*q)).collect();
    cells.sort_by(|a, b| gap(a).total_cmp(&gap(b)));
    cells.into_iter().find_map(|q| {
        match [q, [q[0], q[1] + 1, q[2]]].into_iter().find(|c| !clear(*c)) {
            None => Some(ViewStep::Stand(q)),
            Some(c) if room(c) && diggable(c) => Some(ViewStep::Dig(c)),
            Some(_) => None,
        }
    })
}

impl Gear {
    /// Whether the eye of a player standing at `feet` sees the top face of
    /// `ground` within reach. When it does not, also returns the first block
    /// the aim ray meets instead.
    pub(in crate::play::gear) fn sees_top(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        ground: [i32; 3],
        feet: [f32; 3],
    ) -> (bool, Option<[i32; 3]>) {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let Some(aim) = terrain::top_face(&world, ground) else {
            return (false, None);
        };
        let eye = [feet[0], feet[1] + EYE_HEIGHT, feet[2]];
        let delta: [f32; 3] = std::array::from_fn(|i| aim[i] - eye[i]);
        let distance = delta.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !(0.01..=super::super::INTERACTION_DISTANCE).contains(&distance) {
            return (false, None);
        }
        let hit = world
            .block_interaction_ray_current(
                sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                sim::Vec3::new(
                    (delta[0] / distance).into(),
                    (delta[1] / distance).into(),
                    (delta[2] / distance).into(),
                ),
                f64::from(distance) + 0.01,
            )
            .ok()
            .flatten();
        match hit {
            Some(hit) if hit.block_pos == ground && hit.face == 1 => (true, None),
            Some(hit) => (false, Some(hit.block_pos)),
            None => (false, None),
        }
    }

    /// Works toward a clear view of the support under refuge cell `p`:
    /// digs the block in the way of the aim, or a blocked stand, when it is
    /// wild terrain in the room's own planned space, otherwise walks to a
    /// clear stand beside `p`.
    /// Walls of the shell and anything placed are never dug. Returns `true`
    /// while it has set a dig or a walk.
    pub(super) fn restore_view(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        p: [i32; 3],
        feet: [f32; 3],
        id: &str,
    ) -> bool {
        let (_, blocker) = Self::sees_top(stream, collisions, [p[0], p[1] - 1, p[2]], feet);
        let Some(site) = self
            .shelter
            .as_ref()
            .filter(|site| site.dimension == stream.current_dimension())
        else {
            return false;
        };
        // The vestibule behind the door and the planned room.
        let room = |q: [i32; 3]| {
            site.cavity.contains(&q) || q == site.cell(1, 0, 0) || q == site.cell(1, 1, 0)
        };
        let owned = &self.camp.owned;
        let wild = |q: [i32; 3]| {
            !owned.iter().any(|(o, _)| *o == q)
                && !self.camp.lining.contains(&q)
                && terrain::identifier(stream, collisions, q).is_some_and(terrain::natural_solid)
        };
        let air = |q: [i32; 3]| terrain::identifier(stream, collisions, q) == Some("minecraft:air");
        let step = blocker
            .filter(|q| room(*q) && wild(*q))
            .map(ViewStep::Dig)
            .or_else(|| view_step(p, feet, &room, &air, &wild));
        let item = id.trim_start_matches("minecraft:");
        if let Some(ViewStep::Dig(q)) = step {
            let soil = terrain::identifier(stream, collisions, q).is_some_and(|block| {
                matches!(
                    block,
                    "minecraft:dirt" | "minecraft:grass_block" | "minecraft:coarse_dirt"
                )
            });
            select_tool(player, if soil { "_shovel" } else { "_pickaxe" });
            self.mine = Some(q);
            self.mine_exact = true;
            self.goal = Some(q.map(|v| v as f32 + 0.5));
            self.note(&format!("Clearing the view to place {item}"));
            return true;
        }
        let Some(ViewStep::Stand(q)) = step else {
            return false;
        };
        let centre = [q[0] as f32 + 0.5, q[1] as f32, q[2] as f32 + 0.5];
        if (centre[0] - feet[0]).hypot(centre[2] - feet[2]) <= STAND_TOLERANCE {
            return false;
        }
        self.goal = Some(centre);
        self.note(&format!("Stepping into view to place {item}"));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{ViewStep, view_step};

    /// The live refuge: door at x -200, vestibule at x -201, planned room
    /// from x -202 to -204, table cell diagonal to the waiting player. The
    /// shell cell [-201, 64, 53] beside the table is wall, not room.
    fn room(q: [i32; 3]) -> bool {
        ((-204..=-202).contains(&q[0]) && (51..=53).contains(&q[2]) && (64..=65).contains(&q[1]))
            || q == [-201, 64, 52]
            || q == [-201, 65, 52]
    }
    const TABLE: [i32; 3] = [-202, 64, 53];
    const WAITING: [f32; 3] = [-200.3, 64.0, 52.5];

    #[test]
    fn diagonal_wait_walks_to_the_room_cell_beside_the_table() {
        let step = view_step(TABLE, WAITING, room, room, |_| false);
        assert_eq!(step, Some(ViewStep::Stand([-202, 64, 52])));
    }

    #[test]
    fn blocked_head_of_the_nearest_stand_is_dug_first() {
        let clear = |q: [i32; 3]| room(q) && q != [-202, 65, 52];
        let step = view_step(TABLE, WAITING, room, clear, |_| true);
        assert_eq!(step, Some(ViewStep::Dig([-202, 65, 52])));
    }

    #[test]
    fn placed_blocks_are_never_dug_for_a_view() {
        let clear = |q: [i32; 3]| room(q) && q != [-202, 65, 52] && q != [-203, 64, 53];
        assert_eq!(view_step(TABLE, WAITING, room, clear, |_| false), None);
    }
}
