//! Surface recovery and intentional water crossings for the walking navigator.
use sim::{Aabb, BlockPhysicsFlags, CollisionWorld, Vec3};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::Duration,
};

/// A checked shoreline launch and across-water dry bank to escape an island or cross a channel.
#[derive(Clone, Copy, Debug)]
pub struct WaterCrossing {
    pub launch: [f32; 3],
    pub water_step: [f32; 3],
    pub shore: [f32; 3],
    pub avoid_origin: [f32; 3],
    pub started_at: Duration,
    pub entered_water: bool,
}

#[derive(Default)]
pub struct Swim {
    bank: Option<[f32; 3]>,
    next_search: Duration,
    last: Option<[f32; 3]>,
    stalled: Duration,
    avoid: Option<[f32; 3]>,
    /// A natural bank block to mine when no climbable bank exists, so a
    /// steep-walled pond is a dig problem, not a life sentence. The
    /// observer revalidates it against the construction veto before
    /// any mining starts.
    pub dig: Option<[i32; 3]>,
}

/// Nearest solid waterline block whose removal opens a step out: solid
/// at feet level or one above, with clear space over it.
fn bank_block(world: &impl CollisionWorld, feet: [f32; 3]) -> Option<[i32; 3]> {
    let base_y = feet[1].floor() as i32;
    let mut best: Option<([i32; 3], f32)> = None;
    for dx in -5..=5_i32 {
        for dz in -5..=5_i32 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let cx = feet[0].floor() as i32 + dx;
            let cz = feet[2].floor() as i32 + dz;
            let dist = (dx as f32).hypot(dz as f32);
            for cy in [base_y, base_y + 1] {
                let cell = Aabb::new(
                    Vec3::new(cx as f64, cy as f64, cz as f64),
                    Vec3::new(cx as f64 + 1., cy as f64 + 1., cz as f64 + 1.),
                );
                let solid = world
                    .collision_boxes(cell)
                    .is_ok_and(|q| !q.value.is_empty());
                if !solid {
                    continue;
                }
                let above = Aabb::new(
                    Vec3::new(cx as f64, cy as f64 + 1., cz as f64),
                    Vec3::new(cx as f64 + 1., cy as f64 + 2., cz as f64 + 1.),
                );
                let clear_above = world
                    .collision_boxes(above)
                    .is_ok_and(|q| q.value.is_empty());
                if clear_above && best.is_none_or(|(_, d)| dist < d) {
                    best = Some(([cx, cy, cz], dist));
                }
            }
        }
    }
    best.map(|(cell, _)| cell)
}

/// Checks whether stepping from dry `launch` into `(wx, wz)` enters safe open-sky water.
pub(super) fn safe_water_step(
    world: &impl CollisionWorld,
    launch: [f32; 3],
    wx: f32,
    wz: f32,
) -> Option<[f32; 3]> {
    let bx = wx.floor() as i32;
    let bz = wz.floor() as i32;
    let base_y = launch[1].floor() as i32;
    let mut surface_y: Option<f32> = None;
    for y in (base_y - 5..=base_y + 1).rev() {
        let sample = world.block_physics([bx, y, bz]).ok()?;
        if sample.layers.iter().any(|l| {
            l.flags.contains(BlockPhysicsFlags::LAVA)
                || l.flags.contains(BlockPhysicsFlags::POWDER_SNOW)
                || l.flags.contains(BlockPhysicsFlags::COBWEB)
        }) {
            return None;
        }
        if let Some(h) = sample
            .layers
            .iter()
            .map(|l| l.fluid_height_blocks)
            .find(|&h| h > 0.)
        {
            surface_y = Some(y as f32 + h as f32);
            break;
        }
    }
    let surface_y = surface_y?;
    // Ensure clear open air above the water entry and clear sweep from launch.
    let head_bottom = f64::from(launch[1].max(surface_y)) + 0.05;
    let sweep = Aabb::new(
        Vec3::new(
            f64::from(launch[0].min(wx)) - 0.3,
            head_bottom,
            f64::from(launch[2].min(wz)) - 0.3,
        ),
        Vec3::new(
            f64::from(launch[0].max(wx)) + 0.3,
            head_bottom + 1.85,
            f64::from(launch[2].max(wz)) + 0.3,
        ),
    );
    if !world.collision_boxes(sweep).ok()?.value.is_empty() {
        return None;
    }
    Some([wx, surface_y, wz])
}

/// Counts walkable dry cells reachable within a small radius from `shore` (capped at 32)
/// so crossings prefer real mainland over 1-block rocks.
fn shore_area(world: &impl CollisionWorld, shore: [f32; 3]) -> usize {
    let key = |p: [f32; 3]| {
        [
            p[0].floor() as i32,
            (p[1] * 4.).round() as i32,
            p[2].floor() as i32,
        ]
    };
    let mut seen = HashSet::from([key(shore)]);
    let mut queue = VecDeque::from([shore]);
    while let Some(point) = queue.pop_front() {
        if seen.len() >= 32 {
            break;
        }
        let base = [point[0].floor() as i32, point[2].floor() as i32];
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let nx = (base[0] + dx) as f32 + 0.5;
            let nz = (base[1] + dz) as f32 + 0.5;
            if (nx - shore[0]).hypot(nz - shore[2]) > 8. {
                continue;
            }
            let Some(next) = super::navigation::standing(world, nx, nz, point[1]) else {
                continue;
            };
            let k = key(next);
            if !seen.contains(&k) && super::navigation::passage(world, point, next).is_some() {
                seen.insert(k);
                queue.push_back(next);
            }
        }
    }
    seen.len()
}

/// Checks that the water surface corridor between `from` and `to` is free of lava and solid ceilings.
fn open_water_corridor(world: &impl CollisionWorld, from: [f32; 3], to: [f32; 3]) -> bool {
    let dx = to[0] - from[0];
    let dz = to[2] - from[2];
    let dist = dx.hypot(dz);
    if dist < 2.0 {
        return true;
    }
    let steps = (dist / 2.0).ceil() as i32;
    let y = from[1].floor() as i32;
    let mut solid_hits = 0_u32;
    for i in 1..steps {
        let t = i as f32 / steps as f32;
        let x = from[0] + dx * t;
        let z = from[2] + dz * t;
        let bx = x.floor() as i32;
        let bz = z.floor() as i32;
        if let Ok(sample) = world.block_physics([bx, y, bz]) {
            if sample
                .layers
                .iter()
                .any(|l| l.flags.contains(BlockPhysicsFlags::LAVA))
            {
                return false;
            }
        }
        let probe = Aabb::new(
            Vec3::new(
                f64::from(x) - 0.3,
                f64::from(from[1]) + 0.25,
                f64::from(z) - 0.3,
            ),
            Vec3::new(
                f64::from(x) + 0.3,
                f64::from(from[1]) + 1.85,
                f64::from(z) + 0.3,
            ),
        );
        if world
            .collision_boxes(probe)
            .ok()
            .is_some_and(|q| !q.value.is_empty())
        {
            solid_hits += 1;
            if solid_hits > 1 {
                return false;
            }
        }
    }
    true
}

/// Finds a checked water crossing from the exhausted dry component `nodes` to a different landmass.
pub(super) fn find_water_crossing(
    world: &impl CollisionWorld,
    nodes: &[[f32; 3]],
    seen: &HashMap<[i32; 3], usize>,
    feet: [f32; 3],
    goal: Option<[f32; 3]>,
    avoid_shores: &[([f32; 3], Duration)],
    now: Duration,
) -> Option<WaterCrossing> {
    if nodes.is_empty() {
        return None;
    }
    // Collect dry shoreline launch points bordering safe open water.
    let mut launches: Vec<([f32; 3], [f32; 3])> = Vec::new();
    let mut seen_water: HashSet<[i32; 2]> = HashSet::new();
    for &node in nodes {
        let bx = node[0].floor() as i32;
        let bz = node[2].floor() as i32;
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let wx = bx + dx;
            let wz = bz + dz;
            if !seen_water.insert([wx, wz]) {
                continue;
            }
            if let Some(step) = safe_water_step(world, node, wx as f32 + 0.5, wz as f32 + 0.5) {
                launches.push((node, step));
            }
        }
    }
    if launches.is_empty() {
        return None;
    }
    // Compute island centroid so swimming refuses to turn back onto the departure patch.
    let inv = 1.0 / nodes.len() as f32;
    let avoid_origin = [
        nodes.iter().map(|p| p[0]).sum::<f32>() * inv,
        nodes.iter().map(|p| p[1]).sum::<f32>() * inv,
        nodes.iter().map(|p| p[2]).sum::<f32>() * inv,
    ];
    let water_y = launches[0].1[1];
    // Underground puddles/aquifers cannot be swum across to reach surface banks.
    if water_y < 58.0 {
        return None;
    }
    let shore_ref_y = water_y;
    // Scan outward for climbable dry banks belonging to a DIFFERENT landmass.
    let clock = std::time::Instant::now();
    let mut best: Option<(WaterCrossing, f32)> = None;
    for step_idx in 0..24 {
        if clock.elapsed() >= Duration::from_millis(3) {
            break;
        }
        let angle = step_idx as f32 * std::f32::consts::TAU / 24.0;
        let (sin, cos) = angle.sin_cos();
        for radius in (8..=48).step_by(3) {
            let sx = (feet[0] + sin * radius as f32).floor() + 0.5;
            let sz = (feet[2] + cos * radius as f32).floor() + 0.5;
            let Some(shore) = super::navigation::standing(world, sx, sz, shore_ref_y + 0.35) else {
                continue;
            };
            // Must be climbable directly out of water while holding jump.
            if shore[1] > shore_ref_y + 1.25 || shore[1] < water_y - 1.0 {
                continue;
            }
            let key = [
                shore[0].floor() as i32,
                (shore[1] * 16.).round() as i32,
                shore[2].floor() as i32,
            ];
            if seen.contains_key(&key) {
                continue;
            }
            if nodes
                .iter()
                .any(|n| (n[0] - shore[0]).hypot(n[2] - shore[2]) < 4.5)
            {
                continue;
            }
            if avoid_shores
                .iter()
                .any(|(a, until)| *until > now && (a[0] - shore[0]).hypot(a[2] - shore[2]) < 6.0)
            {
                continue;
            }
            // Pick the shoreline launch closest to this target shore.
            let Some(&(launch, water_step)) = launches.iter().min_by(|a, b| {
                let da = (a.1[0] - shore[0]).hypot(a.1[2] - shore[2]);
                let db = (b.1[0] - shore[0]).hypot(b.1[2] - shore[2]);
                da.total_cmp(&db)
            }) else {
                continue;
            };
            let swim_dist = (water_step[0] - shore[0]).hypot(water_step[2] - shore[2]);
            if swim_dist < 4.0
                || shore[1] > water_step[1] + 1.25
                || shore[1] < water_step[1] - 1.0
                || !open_water_corridor(world, water_step, shore)
            {
                continue;
            }
            let area = shore_area(world, shore);
            if area < 4 {
                continue;
            }
            let goal_bonus = goal.map_or(0.0, |g| {
                let current_gap = (feet[0] - g[0]).hypot(feet[2] - g[2]);
                let shore_gap = (shore[0] - g[0]).hypot(shore[2] - g[2]);
                (current_gap - shore_gap) * 2.5
            });
            let score = area as f32 * 1.5 + goal_bonus - swim_dist * 0.7;
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((
                    WaterCrossing {
                        launch,
                        water_step,
                        shore,
                        avoid_origin,
                        started_at: now,
                        entered_water: false,
                    },
                    score,
                ));
            }
            // Stop scanning further along this ray once we hit a valid opposite shore.
            break;
        }
    }
    best.map(|(crossing, _)| crossing)
}

/// Eye height above the feet while swimming upright.
const EYE_HEIGHT: f32 = 1.62;

impl Swim {
    /// Tread water at the height that faces a cut in the wall beside it.
    ///
    /// Holding jump at the surface bobs the bot half a block up and down, so
    /// the block left its view on every bob and its mining started over. With
    /// the lower block already open, stay there and reach the upper one
    /// through the gap. Does nothing while there is a bank to swim to.
    pub fn face_cut(
        &self,
        input: &mut super::Input,
        feet: [f32; 3],
        cell: [i32; 3],
        lower_open: bool,
    ) {
        if self.bank.is_some() {
            return;
        }
        let level = cell[1] - i32::from(lower_open);
        input.jump.held = feet[1] < level as f32 + 0.5 - EYE_HEIGHT;
        input.movement = [0.; 2];
        input.buttons = Default::default();
    }

    pub fn update(
        &mut self,
        world: &impl CollisionWorld,
        feet: [f32; 3],
        eye: [f32; 3],
        rotation: [f32; 2],
        input: &mut super::Input,
        now: Duration,
        delta: Duration,
        crossing: Option<&WaterCrossing>,
        pit_cell: Option<[i32; 3]>,
    ) -> &'static str {
        input.jump = semantic_input::ActionPhase {
            held: true,
            ..Default::default()
        };
        input.sneak = Default::default();
        input.sprint = Default::default();
        if self
            .last
            .is_some_and(|p| (p[0] - feet[0]).hypot(p[2] - feet[2]) < 0.015)
        {
            self.stalled += delta.min(Duration::from_millis(100));
        } else {
            self.stalled = Duration::ZERO;
        }
        self.last = Some(feet);
        if self.stalled > Duration::from_secs(3) {
            self.avoid = self.bank.take();
            self.next_search = now;
            self.stalled = Duration::ZERO;
        }
        let target_shore = crossing.map(|c| c.shore);
        let avoid_origin = crossing.map(|c| c.avoid_origin);
        if now >= self.next_search {
            self.next_search = now + Duration::from_secs(1);
            let mut best: Option<([f32; 3], f32)> = None;
            for radius in 1..=20 {
                for step in 0..32 {
                    let angle = step as f32 * std::f32::consts::TAU / 32.;
                    let x = (feet[0] + angle.sin() * radius as f32).floor() + 0.5;
                    let z = (feet[2] + angle.cos() * radius as f32).floor() + 0.5;
                    let Some(bank) = super::navigation::standing(world, x, z, feet[1] + 0.35)
                    else {
                        continue;
                    };
                    // Require a bank low enough to climb directly from floating water height.
                    if bank[1] > feet[1] + 1.25 {
                        continue;
                    }
                    // Never swim straight back into the pit just left, or
                    // onto a bank directly beside it at pit-floor height.
                    if let Some(pit) = pit_cell {
                        let bx = bank[0].floor() as i32;
                        let bz = bank[2].floor() as i32;
                        let by = bank[1].floor() as i32;
                        if (bx == pit[0] && bz == pit[2])
                            || ((bx - pit[0]).abs() + (bz - pit[2]).abs() == 1
                                && by <= pit[1])
                        {
                            continue;
                        }
                    }
                    if self
                        .avoid
                        .is_some_and(|a| (a[0] - bank[0]).hypot(a[2] - bank[2]) < 3.)
                    {
                        continue;
                    }
                    // When intentionally crossing away from an island, refuse banks on that island
                    // or banks behind our direction of travel.
                    let shore_near = target_shore.is_some_and(|shore| {
                        (shore[0] - bank[0]).hypot(shore[2] - bank[2]) <= 2.5
                    });
                    if !shore_near {
                        if let Some(origin) = avoid_origin {
                            if (origin[0] - bank[0]).hypot(origin[2] - bank[2]) < 9.0 {
                                continue;
                            }
                        }
                        // Refuse the departure bank by comparison, not by a
                        // fixed radius: a narrow crossing starts four blocks
                        // from a shore that is itself close to the launch.
                        if let Some(crossing) = crossing {
                            let to_launch = (crossing.launch[0] - bank[0])
                                .hypot(crossing.launch[2] - bank[2]);
                            let to_shore = (crossing.shore[0] - bank[0])
                                .hypot(crossing.shore[2] - bank[2]);
                            if to_launch < to_shore {
                                continue;
                            }
                        }
                    }
                    if let Some(shore) = target_shore {
                        let bank_to_shore = (bank[0] - shore[0]).hypot(bank[2] - shore[2]);
                        let feet_to_shore = (feet[0] - shore[0]).hypot(feet[2] - shore[2]);
                        if bank_to_shore > feet_to_shore + 2.0 {
                            continue;
                        }
                    }
                    // Check the head-height corridor; the final bank step is taken while holding jump.
                    let from = Vec3::new(feet[0].into(), (eye[1] + 0.15).into(), feet[2].into());
                    let to = Vec3::new(
                        x.into(),
                        (bank[1] + 0.7).max(eye[1] + 0.15).into(),
                        z.into(),
                    );
                    let corridor = Aabb::new(from.component_min(to), from.component_max(to));
                    let Ok(shapes) = world.collision_boxes(corridor) else {
                        continue;
                    };
                    let seg = to - from;
                    if shapes
                        .value
                        .iter()
                        .any(|s| s.segment_entry(from, seg).is_some())
                    {
                        continue;
                    }
                    let score = if let Some(shore) = target_shore {
                        -((bank[0] - shore[0]).hypot(bank[2] - shore[2])) - radius as f32 * 0.25
                    } else {
                        -(radius as f32)
                    };
                    if best.is_none_or(|(_, s)| score > s) {
                        best = Some((bank, score));
                    }
                }
                // Without a crossing target, nearest reachable climbable bank wins immediately.
                if target_shore.is_none() && best.is_some() {
                    break;
                }
            }
            self.bank = best.map(|(b, _)| b).or(target_shore);
            // Pin the dig target until its block is gone: the search
            // runs every second and the bobbing feet kept picking a
            // different waterline cell, which restarted the mining
            // each time and no bank block ever broke.
            self.dig = if self.bank.is_none() && crossing.is_none() {
                match self.dig {
                    Some(cell) => {
                        let aabb = Aabb::new(
                            Vec3::new(cell[0] as f64, cell[1] as f64, cell[2] as f64),
                            Vec3::new(
                                cell[0] as f64 + 1.,
                                cell[1] as f64 + 1.,
                                cell[2] as f64 + 1.,
                            ),
                        );
                        if world
                            .collision_boxes(aabb)
                            .is_ok_and(|q| !q.value.is_empty())
                        {
                            Some(cell)
                        } else {
                            bank_block(world, feet)
                        }
                    }
                    None => bank_block(world, feet),
                }
            } else {
                None
            };
        }
        if let Some(bank) = self.bank.or(target_shore) {
            super::steer(input, rotation, eye, [bank[0], eye[1], bank[2]], delta);
            let yaw = (-(bank[0] - feet[0])).atan2(bank[2] - feet[2]).to_degrees();
            if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 45. {
                input.movement = [0., 1.];
                input.buttons.forward = true;
            }
            if target_shore.is_some() {
                "Swimming across water toward opposite shore | O manual"
            } else {
                "Swimming toward a bank | O manual"
            }
        } else if let Some(cell) = self.dig {
            // Press into the bank wall while the gear drive mines the
            // pinned block: bobbing in open water kept the aim wandering
            // off the block and the mining never finished.
            let target = [cell[0] as f32 + 0.5, eye[1], cell[2] as f32 + 0.5];
            super::steer(input, rotation, eye, target, delta);
            let yaw = (-(target[0] - feet[0]))
                .atan2(target[2] - feet[2])
                .to_degrees();
            if ((yaw - rotation[1] + 180.).rem_euclid(360.) - 180.).abs() < 45. {
                input.movement = [0., 1.];
                input.buttons.forward = true;
            }
            "Swimming into a bank block | O manual"
        } else {
            // Check if a solid cave ceiling blocks vertical swimming; if so, swim
            // horizontally toward open water instead of pinning against the roof forever.
            let ceiling = Aabb::new(
                Vec3::new(
                    f64::from(feet[0]) - 0.28,
                    f64::from(eye[1]) + 0.08,
                    f64::from(feet[2]) - 0.28,
                ),
                Vec3::new(
                    f64::from(feet[0]) + 0.28,
                    f64::from(eye[1]) + 0.55,
                    f64::from(feet[2]) + 0.28,
                ),
            );
            let roof_blocked = world
                .collision_boxes(ceiling)
                .ok()
                .is_some_and(|q| !q.value.is_empty());
            if roof_blocked || self.stalled > Duration::from_secs(2) {
                let dirs = [(1, 0), (0, 1), (-1, 0), (0, -1)];
                let phase = ((now.as_secs() / 4) as usize) % dirs.len();
                let open_dir = (0..dirs.len()).find_map(|offset| {
                    let (dx, dz) = dirs[(phase + offset) % dirs.len()];
                    let nx = feet[0] + dx as f32;
                    let nz = feet[2] + dz as f32;
                    let probe = Aabb::new(
                        Vec3::new(
                            f64::from(nx) - 0.25,
                            f64::from(feet[1]) + 0.1,
                            f64::from(nz) - 0.25,
                        ),
                        Vec3::new(
                            f64::from(nx) + 0.25,
                            f64::from(feet[1]) + 1.65,
                            f64::from(nz) + 0.25,
                        ),
                    );
                    let clear = world
                        .collision_boxes(probe)
                        .ok()
                        .is_some_and(|q| q.value.is_empty());
                    let safe = world
                        .block_physics([
                            nx.floor() as i32,
                            feet[1].floor() as i32,
                            nz.floor() as i32,
                        ])
                        .ok()
                        .is_some_and(|s| {
                            s.layers
                                .iter()
                                .all(|l| !l.flags.contains(BlockPhysicsFlags::LAVA))
                        });
                    (clear && safe).then_some([nx, eye[1], nz])
                });
                if let Some(target) = open_dir {
                    super::steer(input, rotation, eye, target, delta);
                    input.movement = [0., 1.];
                    input.buttons.forward = true;
                    return "Swimming out from under cave ceiling | O manual";
                }
            }
            input.look[1] =
                (-20. - rotation[0]).clamp(-60. * delta.as_secs_f32(), 60. * delta.as_secs_f32());
            "Swimming upward; looking for a bank | O manual"
        }
    }
}
