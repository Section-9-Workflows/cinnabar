//! Recovery destinations come from loaded terrain, solved skylight and walkable exits.
use super::*;
use crate::play::observer::navigation;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Search {
    anchor: Option<[i32; 3]>,
    column: usize,
    walking: Vec<[f32; 3]>,
    cursor: usize,
    seen: HashSet<[i32; 3]>,
    walked: bool,
    best: Option<([f32; 3], f32)>,
    retry: Duration,
}

fn open_surface_block(id: &str) -> bool {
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
            .is_some_and(|(_, sky)| sky >= 12)
        || !(0..2).all(|y| {
            terrain::identifier(stream, collisions, [p[0], p[1] + y, p[2]])
                .is_some_and(open_surface_block)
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
        visited: &HashSet<[i32; 3]>,
        shell: &[[i32; 3]],
        avoid: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<[f32; 3]> {
        if now < self.retry {
            return None;
        }
        if self.anchor.is_some_and(|a| {
            (feet[0] - a[0] as f32).hypot(feet[2] - a[2] as f32) > 8.
                || (feet[1] - a[1] as f32).abs() > 4.
        }) {
            *self = Self::default();
        }
        let anchor = *self.anchor.get_or_insert(feet.map(|v| v.floor() as i32));
        let clock = Instant::now();
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let cur_sky = stream
            .solved_light_at([feet[0], feet[1] + 1.0, feet[2]])
            .map_or(15, |(_, s)| s);
        let underground = feet[1] < 62.0 || cur_sky < 6;
        let eligible = |p: [f32; 3]| {
            let [x, y, z] = p.map(|v| v.floor() as i32);
            let min_gap = if underground { 3. } else { 6. };
            let hostile_margin = if underground { 12. } else { 16. };
            let not_rejected = !rejected.iter().any(|(q, _)| distance(*q, p) < 6.);
            let in_shell = shell.binary_search(&[x, y, z]).is_ok();
            let visit_ok = underground
                || !(-2..=2).any(|dx| {
                    (-2..=2)
                        .any(|dz| (-1..=1).any(|dy| visited.contains(&[x + dx, y + dy, z + dz])))
                });
            (feet[0] - p[0]).hypot(feet[2] - p[2]) >= min_gap
                && not_rejected
                && !in_shell
                && visit_ok
                && usable(stream, collisions, p)
                && !stream.authority().remote_actors().any(|a| {
                    crate::play::observer::hostile(a) && distance(a.position, p) < hostile_margin
                })
                && avoid.is_none_or(|block| {
                    (p[0] - feet[0]) * (block[0] - feet[0])
                        + (p[2] - feet[2]) * (block[2] - feet[2])
                        <= 0.
                })
        };
        // Prefer a connected exit before choosing terrain that would require excavation.
        if !self.walked {
            if self.walking.is_empty() {
                if let Some(start) = navigation::standing(&world, feet[0], feet[2], feet[1]) {
                    self.walking.push(start);
                    self.seen.insert([
                        start[0].floor() as i32,
                        (start[1] * 16.).round() as i32,
                        start[2].floor() as i32,
                    ]);
                }
            }
            while let Some(&point) = self.walking.get(self.cursor) {
                self.cursor += 1;
                let range = (point[0] - anchor[0] as f32).hypot(point[2] - anchor[2] as f32);
                let surface_bias = if underground {
                    if point[1] >= 62.0 {
                        -80.
                    } else if point[1] >= feet[1] + 2.0 {
                        -20.
                    } else {
                        40.
                    }
                } else {
                    0.
                };
                let score = if underground {
                    range
                        + surface_bias
                        + (feet[1] - point[1]).max(0.) * 4.
                        + preferred.map_or(0., |g| distance(g, point) * 0.6)
                } else {
                    -range
                        + surface_bias
                        + (feet[1] - point[1]).max(0.) * 3.
                        + preferred.map_or(0., |g| distance(g, point) * 0.6)
                };
                if self.best.is_none_or(|(_, best)| score < best) && eligible(point) {
                    self.best = Some((point, score));
                }
                for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                    let x = point[0].floor() as i32 + dx;
                    let z = point[2].floor() as i32 + dz;
                    if (x - anchor[0]).abs() > 14 || (z - anchor[2]).abs() > 14 {
                        continue;
                    }
                    let Some(next) =
                        navigation::standing(&world, x as f32 + 0.5, z as f32 + 0.5, point[1])
                    else {
                        continue;
                    };
                    let key = [x, (next[1] * 16.).round() as i32, z];
                    if !self.seen.contains(&key)
                        && navigation::passage(&world, point, next).is_some()
                        && navigation::passage(&world, next, point).is_some()
                    {
                        self.seen.insert(key);
                        self.walking.push(next);
                    }
                }
                if clock.elapsed() >= Duration::from_millis(1) {
                    return None;
                }
            }
            self.walked = true;
            // A tiny isolated island/ridge (<180 cells) needs an exit OFF the island, unless we're
            // below surface elevation (y < 62) and found a connected walkable ramp up to y >= 62.
            let walks_to_surface =
                feet[1] < 62.0 && self.best.is_some_and(|(point, _)| point[1] >= 62.0);
            if self.walking.len() >= 180 || walks_to_surface {
                if let Some((point, _)) = self.best.take() {
                    tracing::info!(origin=?feet, destination=?point, connected_cells=self.walking.len(), underground, "Recovery chose connected walking terrain");
                    *self = Self {
                        retry: now + Duration::from_secs(3),
                        ..Self::default()
                    };
                    return Some(point);
                }
            } else {
                self.best = None;
            }
        }
        // Search a loaded neighbourhood over several frames, without blocking movement ticks.
        let small_island = feet[1] >= 62.0 && self.walking.len() < 180;
        while self.column < 65 * 65 {
            let x = anchor[0] + (self.column % 65) as i32 - 32;
            let z = anchor[2] + (self.column / 65) as i32 - 32;
            self.column += 1;
            for y in anchor[1] - 36..=anchor[1] + 48 {
                let p = [x as f32 + 0.5, y as f32, z as f32 + 0.5];
                if small_island {
                    let key = [x, (p[1] * 16.).round() as i32, z];
                    if self.seen.contains(&key) || (feet[0] - p[0]).hypot(feet[2] - p[2]) < 10. {
                        continue;
                    }
                }
                let score = if underground {
                    let horiz = (feet[0] - p[0]).hypot(feet[2] - p[2]);
                    let surface_bias = if p[1] >= 62.0 {
                        -80.
                    } else if p[1] >= feet[1] + 4.0 {
                        -20.
                    } else {
                        80.
                    };
                    // Steer the crater/cave exit toward the preferred goal
                    // (forest or refuge heading), preferring valley exits
                    // over digging up into high mountain peaks.
                    let climb_cost = (p[1] - feet[1]).max(0.) * 1.5;
                    let high_peak_cost = (p[1] - 74.0).max(0.) * 3.0;
                    horiz * 1.5
                        + (64.0 - p[1]).max(0.) * 3.0
                        + climb_cost
                        + high_peak_cost
                        + surface_bias
                        + preferred.map_or(0., |g| distance(g, p) * 0.6)
                } else {
                    let peak_descent_bias = if feet[1] > 78.0 {
                        (p[1] - 68.0).max(0.) * 2.5
                    } else {
                        0.
                    };
                    distance(feet, p)
                        + peak_descent_bias
                        + preferred.map_or(0., |g| distance(g, p) * 0.6)
                };
                if self.best.is_some_and(|(_, best)| score >= best) || !eligible(p) {
                    continue;
                }
                self.best = Some((p, score));
            }
            if clock.elapsed() >= Duration::from_millis(1) {
                return None;
            }
        }
        let result = self.best.take().map(|(p, _)| p);
        *self = Self {
            retry: now + Duration::from_secs(3),
            ..Self::default()
        };
        result
    }
}
