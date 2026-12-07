//! Recovery destinations come from loaded terrain, solved skylight and walkable exits.
use super::*;
use crate::play::observer::navigation;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Search {
    anchor: Option<[i32; 3]>,
    column: usize,
    best: Option<([f32; 3], f32)>,
    retry: Duration,
}

pub(super) fn usable(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    point: [f32; 3],
) -> bool {
    let p = point.map(|v| v.floor() as i32);
    if !terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
        .is_some_and(terrain::natural_solid)
        || !stream
            .solved_light_at([point[0], point[1] + 1., point[2]])
            .is_some_and(|(_, sky)| sky == 15)
        || !(0..4).all(|y| {
            terrain::identifier(stream, collisions, [p[0], p[1] + y, p[2]]) == Some("minecraft:air")
        })
    {
        return false;
    }
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    if !navigation::standing(&world, point[0], point[2], point[1])
        .is_some_and(|s| (s[1] - point[1]).abs() < 0.1)
    {
        return false;
    }
    [(1., 0.), (-1., 0.), (0., 1.), (0., -1.)]
        .into_iter()
        .filter(|(x, z)| {
            navigation::standing(&world, point[0] + x, point[2] + z, point[1]).is_some_and(|q| {
                navigation::passage(&world, point, q).is_some()
                    && navigation::passage(&world, q, point).is_some()
            })
        })
        .count()
        >= 2
}

pub(super) fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2]) + (a[1] - b[1]).abs() * 2.
}

impl Search {
    pub fn poll(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        preferred: Option<[f32; 3]>,
        rejected: &[([f32; 3], Duration)],
        now: Duration,
    ) -> Option<[f32; 3]> {
        if now < self.retry {
            return None;
        }
        let anchor = *self.anchor.get_or_insert(feet.map(|v| v.floor() as i32));
        let clock = Instant::now();
        // Search a loaded neighbourhood over several frames, without blocking movement ticks.
        while self.column < 65 * 65 {
            let x = anchor[0] + (self.column % 65) as i32 - 32;
            let z = anchor[2] + (self.column / 65) as i32 - 32;
            self.column += 1;
            for y in anchor[1] - 16..=anchor[1] + 48 {
                let p = [x as f32 + 0.5, y as f32, z as f32 + 0.5];
                let score = distance(feet, p) + preferred.map_or(0., |g| distance(g, p) * 0.2);
                if self.best.is_some_and(|(_, best)| score >= best)
                    || distance(feet, p) < 3.
                    || rejected.iter().any(|(q, _)| distance(*q, p) < 6.)
                    || !usable(stream, collisions, p)
                {
                    continue;
                }
                if stream
                    .authority()
                    .remote_actors()
                    .any(|a| crate::play::observer::hostile(a) && distance(a.position, p) < 16.)
                {
                    continue;
                }
                self.best = Some((p, score));
            }
            if clock.elapsed() >= Duration::from_millis(1) {
                return None;
            }
        }
        let result = self.best.take().map(|(p, _)| p);
        self.anchor = None;
        self.column = 0;
        self.retry = now + Duration::from_secs(3);
        result
    }
}
