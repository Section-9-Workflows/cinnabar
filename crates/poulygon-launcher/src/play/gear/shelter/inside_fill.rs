//! Mine plug fill from inside the shell when the doorway, the dirt reserve
//! or a pocket seal is short. The room grows along the blueprint first.
//! Otherwise a floor-level cell or a wall cell is cut only while the outer
//! neighbours stay solid. Plug cells, the landing, the shell and the roof
//! stay closed.

use super::super::repair::plug_fill_carried;
use super::super::{Gear, Objective, close, equip, items, select_tool, terrain};
use super::{ROOM_DEPTH, Shelter};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

const FACES: [[i32; 3]; 6] = [
    [1, 0, 0],
    [-1, 0, 0],
    [0, 0, 1],
    [0, 0, -1],
    [0, 1, 0],
    [0, -1, 0],
];
const CUT_LIMIT: Duration = Duration::from_secs(15);
const PICKUP: Duration = Duration::from_millis(1500);
const REJECT: Duration = Duration::from_secs(180);

type Cell = [i32; 3];

/// Why fill is being mined from inside.
#[derive(Clone, Copy)]
pub(in crate::play::gear) enum InsideFillNeed {
    Doorway { needed: usize },
    DirtReserve { needed: usize },
    PocketSeal { base: Cell, roof: Cell },
}

impl InsideFillNeed {
    fn purpose(self) -> &'static str {
        match self {
            Self::Doorway { .. } => "doorway_plug",
            Self::DirtReserve { .. } => "dirt_reserve",
            Self::PocketSeal { .. } => "pocket_seal",
        }
    }

    fn needed(self) -> usize {
        match self {
            Self::Doorway { needed } | Self::DirtReserve { needed } => needed,
            Self::PocketSeal { .. } => 1,
        }
    }
}

#[derive(Clone)]
struct Job {
    cell: Cell,
    block: String,
    source: &'static str,
    purpose: &'static str,
    started: Duration,
    broken_at: Option<Duration>,
    carried_before: usize,
}

/// Runtime state for one inside-fill cut and the cells it refused.
#[derive(Default)]
pub(in crate::play::gear) struct InsideFill {
    job: Option<Job>,
    rejected: Vec<(Cell, Duration)>,
    none_logged_at: Option<Duration>,
}

fn add(c: Cell, d: Cell) -> Cell {
    [c[0] + d[0], c[1] + d[1], c[2] + d[2]]
}

fn soil(id: &str) -> bool {
    matches!(
        id,
        "minecraft:dirt"
            | "minecraft:grass_block"
            | "minecraft:grass"
            | "minecraft:coarse_dirt"
            | "minecraft:podzol"
            | "minecraft:rooted_dirt"
    )
}

fn stone(id: &str) -> bool {
    matches!(
        id,
        "minecraft:stone"
            | "minecraft:deepslate"
            | "minecraft:granite"
            | "minecraft:diorite"
            | "minecraft:andesite"
            | "minecraft:tuff"
    )
}

fn drop_of(id: &str) -> Option<&'static str> {
    Some(match id {
        "minecraft:dirt" | "minecraft:grass_block" | "minecraft:grass" | "minecraft:podzol" => {
            "minecraft:dirt"
        }
        "minecraft:coarse_dirt" => "minecraft:coarse_dirt",
        "minecraft:rooted_dirt" => "minecraft:rooted_dirt",
        "minecraft:stone" => "minecraft:cobblestone",
        "minecraft:deepslate" => "minecraft:cobbled_deepslate",
        "minecraft:granite" => "minecraft:granite",
        "minecraft:diorite" => "minecraft:diorite",
        "minecraft:andesite" => "minecraft:andesite",
        "minecraft:tuff" => "minecraft:tuff",
        _ => return None,
    })
}

fn planned_carve(saved: &serde_json::Value, mouth: Cell) -> (Vec<Cell>, i32) {
    let at = saved
        .get("mouth")
        .and_then(|v| serde_json::from_value::<Cell>(v.clone()).ok());
    if at != Some(mouth) {
        return (Vec::new(), 1);
    }
    let thick = saved
        .get("carve_shell")
        .and_then(|v| v.as_i64())
        .unwrap_or(1)
        .max(1) as i32;
    let cells = saved
        .get("carve")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|entry| serde_json::from_value(entry.get("cell")?.clone()).ok())
        .collect();
    (cells, thick)
}

impl Gear {
    /// Mine one safe inside cell when carried plug fill is short. True while
    /// this cut, the walk to it, or the pickup owns the tick.
    pub(in crate::play::gear) fn tick_inside_fill(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        need: InsideFillNeed,
    ) -> bool {
        self.survival
            .inside_fill
            .rejected
            .retain(|(_, until)| *until > now);
        self.seed_home_blueprint(stream, collisions, feet);
        let carried = plug_fill_carried(player);
        if carried >= need.needed() {
            self.survival.inside_fill.job = None;
            self.mine = None;
            self.mine_exact = false;
            return false;
        }
        if let Some(job) = self.survival.inside_fill.job.clone() {
            return self.drive_inside_fill(stream, collisions, player, feet, now, need, job);
        }
        let Some((cell, block, source)) = self.choose_inside_fill(stream, collisions, player, feet, need)
        else {
            self.log_inside_fill_none(need, feet, now);
            return false;
        };
        let job = Job {
            cell,
            block,
            source,
            purpose: need.purpose(),
            started: now,
            broken_at: None,
            carried_before: carried,
        };
        self.events.push(json!({
            "kind": "inside_fill_started",
            "purpose": job.purpose,
            "source": job.source,
            "cell": job.cell,
            "block": job.block,
            "carried": carried,
            "needed": need.needed(),
            "position": feet,
        }));
        tracing::info!(
            purpose = job.purpose,
            source = job.source,
            cell = ?job.cell,
            block = %job.block,
            "Mining fill from inside the shell"
        );
        eprintln!(
            "Mining fill from inside the shell purpose={} source={} cell={:?} block={}",
            job.purpose, job.source, job.cell, job.block
        );
        self.survival.inside_fill.job = Some(job.clone());
        self.drive_inside_fill(stream, collisions, player, feet, now, need, job)
    }

    fn drive_inside_fill(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        need: InsideFillNeed,
        mut job: Job,
    ) -> bool {
        let seen = terrain::identifier(stream, collisions, job.cell);
        if seen == Some("minecraft:air") || seen == Some("minecraft:cave_air") {
            if job.broken_at.is_none() {
                job.broken_at = Some(now);
                if matches!(
                    need,
                    InsideFillNeed::Doorway { .. } | InsideFillNeed::DirtReserve { .. }
                ) {
                    self.register_inside_cut(job.cell);
                }
            }
            let carried = plug_fill_carried(player);
            if carried > job.carried_before || carried >= need.needed() {
                self.events.push(json!({
                    "kind": "inside_fill_gathered",
                    "purpose": job.purpose,
                    "source": job.source,
                    "cell": job.cell,
                    "block": job.block,
                    "carried": carried,
                    "position": feet,
                }));
                tracing::info!(
                    purpose = job.purpose,
                    source = job.source,
                    cell = ?job.cell,
                    carried,
                    "Picked up fill mined from inside the shell"
                );
                eprintln!(
                    "Picked up fill mined from inside the shell purpose={} source={} cell={:?} carried={carried}",
                    job.purpose, job.source, job.cell
                );
                self.survival.inside_fill.job = None;
                self.mine = None;
                self.mine_exact = false;
                return carried < need.needed();
            }
            let broken_at = job.broken_at.unwrap_or(now);
            if now.saturating_sub(broken_at) >= PICKUP {
                self.survival.inside_fill.job = None;
                self.mine = None;
                self.mine_exact = false;
                return false;
            }
            let stand = [
                job.cell[0] as f32 + 0.5,
                job.cell[1] as f32,
                job.cell[2] as f32 + 0.5,
            ];
            self.mine = None;
            self.mine_exact = false;
            if (feet[0] - stand[0]).hypot(feet[2] - stand[2]) > 0.8
                || (feet[1] - stand[1]).abs() > 1.2
            {
                self.pathfind.start_go_to(stand, 0.6, now);
                let _ = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Walking to fill mined inside the shell",
                );
            } else {
                self.clear_pathfind_flags();
                self.goal = None;
            }
            self.pursue(
                Objective::SecureShelter,
                "Picking up fill mined from inside the shell",
            );
            self.survival.inside_fill.job = Some(job);
            return true;
        }
        if let Some(site) = self.shelter.as_ref()
            && matches!(need, InsideFillNeed::Doorway { .. } | InsideFillNeed::DirtReserve { .. })
            && !cut_keeps_shell(
                site,
                stream,
                collisions,
                job.cell,
                self.shell_keep_thick(),
            )
        {
            self.survival
                .inside_fill
                .rejected
                .push((job.cell, now + REJECT));
            self.survival.inside_fill.job = None;
            self.mine = None;
            self.mine_exact = false;
            return false;
        }
        if now.saturating_sub(job.started) >= CUT_LIMIT {
            self.survival
                .inside_fill
                .rejected
                .push((job.cell, now + REJECT));
            self.survival.inside_fill.job = None;
            self.mine = None;
            self.mine_exact = false;
            return false;
        }
        let center = [
            job.cell[0] as f32 + 0.5,
            job.cell[1] as f32 + 0.5,
            job.cell[2] as f32 + 0.5,
        ];
        let eye = [feet[0], feet[1] + 1.62, feet[2]];
        let dist = ((center[0] - eye[0]).powi(2)
            + (center[1] - eye[1]).powi(2)
            + (center[2] - eye[2]).powi(2))
        .sqrt();
        if dist > super::super::INTERACTION_DISTANCE - 0.2 || !self.sees_cell(stream, collisions, feet, job.cell)
        {
            let stand = self.inside_fill_stand(stream, collisions, feet, job.cell, need);
            let Some(stand) = stand else {
                self.survival
                    .inside_fill
                    .rejected
                    .push((job.cell, now + REJECT));
                self.survival.inside_fill.job = None;
                return false;
            };
            self.mine = None;
            self.mine_exact = false;
            self.pathfind.start_go_to(stand, 0.7, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Walking inside to mine plug fill",
            );
            if matches!(
                outcome,
                crate::play::observer::pathfind::SkillOutcome::Failed { .. }
            ) {
                self.survival
                    .inside_fill
                    .rejected
                    .push((job.cell, now + REJECT));
                self.survival.inside_fill.job = None;
                self.clear_pathfind_flags();
                return false;
            }
            self.pursue(
                Objective::SecureShelter,
                "Walking inside to mine plug fill",
            );
            self.survival.inside_fill.job = Some(job);
            return true;
        }
        self.clear_pathfind_flags();
        self.pathfind.reset();
        self.goal = None;
        close(player);
        if stone(&job.block) {
            let picked = items(player)
                .filter(|(_, id, n)| *n > 0 && id.ends_with("_pickaxe"))
                .max_by_key(|(_, id, _)| super::super::tool_tier(id))
                .map(|(slot, _, _)| slot);
            let Some(slot) = picked else {
                self.survival
                    .inside_fill
                    .rejected
                    .push((job.cell, now + REJECT));
                self.survival.inside_fill.job = None;
                return false;
            };
            if !equip(player, slot, stream.local_player_runtime_id()) {
                self.pursue(Objective::SecureShelter, "Equipping a pickaxe to mine stone fill");
                self.survival.inside_fill.job = Some(job);
                return true;
            }
        } else {
            select_tool(player, "_shovel");
        }
        // Same mine_exact issue the pocket gather uses once the cell is in
        // reach and a face is visible. The structure guard then lets this
        // natural cut through beside our own cobble shell.
        self.mine = Some(job.cell);
        self.mine_exact = true;
        self.home_route_unstuck_target = Some(job.cell);
        self.home_route_unstuck_sent_at = now;
        self.pursue(
            Objective::SecureShelter,
            "Mining fill from inside the shell",
        );
        self.survival.inside_fill.job = Some(job);
        true
    }

    fn choose_inside_fill(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        need: InsideFillNeed,
    ) -> Option<(Cell, String, &'static str)> {
        let has_pick = items(player).any(|(_, id, n)| n > 0 && id.ends_with("_pickaxe"));
        let rejected = |cell: Cell| {
            self.survival
                .inside_fill
                .rejected
                .iter()
                .any(|(c, _)| *c == cell)
        };
        let usable = |cell: Cell| -> Option<String> {
            if rejected(cell) {
                return None;
            }
            let id = terrain::identifier(stream, collisions, cell)?;
            if drop_of(id).is_none() || (!soil(id) && !stone(id)) {
                return None;
            }
            if stone(id) && !has_pick {
                return None;
            }
            if terrain::is_constructed(id) {
                return None;
            }
            Some(id.to_owned())
        };
        match need {
            InsideFillNeed::PocketSeal { base, roof } => {
                self.choose_pocket_fill(stream, collisions, feet, base, roof, &usable)
            }
            InsideFillNeed::Doorway { .. } | InsideFillNeed::DirtReserve { .. } => {
                self.choose_room_fill(stream, collisions, feet, &usable)
            }
        }
    }

    fn choose_room_fill(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        usable: &dyn Fn(Cell) -> Option<String>,
    ) -> Option<(Cell, String, &'static str)> {
        let site = self.shelter.as_ref()?;
        if site.dimension != stream.current_dimension() {
            return None;
        }
        let (carve, planned_thick) = planned_carve(&self.camp.blueprint, site.mouth);
        let thick = planned_thick.max(self.shell_keep_thick());
        let interior = room_interior(site);
        for cell in carve {
            if self.forbidden_room_cell(site, cell, true) {
                continue;
            }
            let Some(block) = usable(cell) else {
                continue;
            };
            if !exposed(stream, collisions, cell, &interior) {
                continue;
            }
            if !outer_solid(stream, collisions, cell, &interior, thick) {
                continue;
            }
            if !cut_keeps_shell(site, stream, collisions, cell, thick) {
                continue;
            }
            return Some((cell, block, "blueprint_carve"));
        }
        let mut floor = Vec::new();
        let mut wall = Vec::new();
        for cell in room_candidates(site) {
            if self.forbidden_room_cell(site, cell, false) {
                continue;
            }
            let Some(block) = usable(cell) else {
                continue;
            };
            if !exposed(stream, collisions, cell, &interior) {
                continue;
            }
            if !outer_solid(stream, collisions, cell, &interior, thick) {
                continue;
            }
            if !cut_keeps_shell(site, stream, collisions, cell, thick) {
                continue;
            }
            let (_, height, _) = site.local_coords(cell);
            let below = terrain::identifier(stream, collisions, [cell[0], cell[1] - 1, cell[2]]);
            if height == 0 && below.is_some_and(terrain::shelter_shell_solid) {
                floor.push((cell, block));
            } else if (0..2).contains(&height) {
                wall.push((cell, block));
            }
        }
        let nearest = |cells: Vec<(Cell, String)>| {
            cells.into_iter().min_by(|a, b| {
                let da = dist2(feet, a.0);
                let db = dist2(feet, b.0);
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
        };
        if let Some((cell, block)) = nearest(floor) {
            return Some((cell, block, "floor"));
        }
        nearest(wall).map(|(cell, block)| (cell, block, "wall"))
    }

    fn choose_pocket_fill(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        base: Cell,
        roof: Cell,
        usable: &dyn Fn(Cell) -> Option<String>,
    ) -> Option<(Cell, String, &'static str)> {
        let interior = [base, [base[0], base[1] + 1, base[2]]];
        let mut walls = Vec::new();
        for cell in [
            [base[0] + 1, base[1], base[2]],
            [base[0] - 1, base[1], base[2]],
            [base[0], base[1], base[2] + 1],
            [base[0], base[1], base[2] - 1],
            [base[0] + 1, base[1] + 1, base[2]],
            [base[0] - 1, base[1] + 1, base[2]],
            [base[0], base[1] + 1, base[2] + 1],
            [base[0], base[1] + 1, base[2] - 1],
        ] {
            if cell == roof {
                continue;
            }
            let Some(block) = usable(cell) else {
                continue;
            };
            if !outer_solid(stream, collisions, cell, &interior, self.shell_keep_thick()) {
                continue;
            }
            walls.push((cell, block));
        }
        if let Some((cell, block)) = walls.into_iter().min_by(|a, b| {
            dist2(feet, a.0)
                .partial_cmp(&dist2(feet, b.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        }) {
            return Some((cell, block, "wall"));
        }
        let floor = [base[0], base[1] - 1, base[2]];
        let below = [floor[0], floor[1] - 1, floor[2]];
        if floor != roof
            && usable(floor).is_some()
            && terrain::identifier(stream, collisions, below).is_some_and(terrain::shelter_shell_solid)
            && outer_solid(stream, collisions, floor, &interior, self.shell_keep_thick())
        {
            return usable(floor).map(|block| (floor, block, "floor"));
        }
        None
    }

    fn forbidden_room_cell(&self, site: &Shelter, cell: Cell, planned: bool) -> bool {
        let (depth, height, _) = site.local_coords(cell);
        let mouth = site.mouth;
        let head = [mouth[0], mouth[1] + 1, mouth[2]];
        if cell == mouth || cell == head || depth < 0 || height < -1 || height > 2 {
            return true;
        }
        if site.protected_approach_cells().contains(&cell)
            || site.approach_cells().contains(&cell)
            || cell == site.cell(-1, -1, 0)
            || cell == site.cell(-2, -1, 0)
        {
            return true;
        }
        // A planned carve may open the top of the room. Any other cell sitting
        // on the interior is the roof and stays closed.
        if !planned && height >= 2 {
            let under = [cell[0], cell[1] - 1, cell[2]];
            if site.cavity.contains(&under) || site.local_coords(under).0 >= 0 {
                return true;
            }
        }
        false
    }

    fn inside_fill_stand(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        cell: Cell,
        need: InsideFillNeed,
    ) -> Option<[f32; 3]> {
        let mut stands = Vec::new();
        match need {
            InsideFillNeed::PocketSeal { base, .. } => {
                stands.push(base);
                stands.push([base[0], base[1] + 1, base[2]]);
            }
            _ => {
                if let Some(site) = self.shelter.as_ref() {
                    stands.extend(room_interior(site));
                }
            }
        }
        stands
            .into_iter()
            .filter(|&stand| {
                let open = |c: Cell| {
                    matches!(
                        terrain::identifier(stream, collisions, c),
                        Some("minecraft:air" | "minecraft:cave_air")
                    )
                };
                open(stand)
                    && open([stand[0], stand[1] + 1, stand[2]])
                    && terrain::identifier(stream, collisions, [stand[0], stand[1] - 1, stand[2]])
                        .is_some_and(terrain::shelter_shell_solid)
            })
            .min_by(|a, b| {
                dist2(feet, *a)
                    .partial_cmp(&dist2(feet, *b))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| dist2_cell(*a, cell).cmp(&dist2_cell(*b, cell)))
            })
            .map(|stand| {
                [
                    stand[0] as f32 + 0.5,
                    stand[1] as f32,
                    stand[2] as f32 + 0.5,
                ]
            })
            .filter(|stand| {
                let dx = stand[0] - (cell[0] as f32 + 0.5);
                let dy = stand[1] + 1.62 - (cell[1] as f32 + 0.5);
                let dz = stand[2] - (cell[2] as f32 + 0.5);
                (dx * dx + dy * dy + dz * dz).sqrt() <= super::super::INTERACTION_DISTANCE
            })
    }

    fn sees_cell(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        cell: Cell,
    ) -> bool {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        (0..6u8).any(|face| {
            let aim = terrain::face_center(cell, face);
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            dist > 0.01
                && dist <= f64::from(super::super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == cell)
        })
    }

    /// A finished inside cut becomes part of the room, so the intact-shell
    /// check follows the new shape instead of counting the old wall as a hole.
    fn register_inside_cut(&mut self, cell: Cell) {
        let Some(site) = self.shelter.as_mut() else {
            return;
        };
        if site.cavity.contains(&cell) {
            return;
        }
        site.cavity.push(cell);
        site.cavity.sort_unstable();
    }

    /// Lets the digging guard pass the natural cell this inside cut chose.
    pub(in crate::play::gear) fn inside_fill_cut(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: Cell,
    ) -> bool {
        self.mine_exact
            && self
                .survival
                .inside_fill
                .job
                .as_ref()
                .is_some_and(|job| job.cell == target)
            && terrain::identifier(stream, collisions, target)
                .is_some_and(|id| soil(id) || stone(id))
    }

    fn log_inside_fill_none(&mut self, need: InsideFillNeed, feet: [f32; 3], now: Duration) {
        if self
            .survival
            .inside_fill
            .none_logged_at
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(5))
        {
            return;
        }
        self.survival.inside_fill.none_logged_at = Some(now);
        self.events.push(json!({
            "kind": "inside_fill_unavailable",
            "purpose": need.purpose(),
            "needed": need.needed(),
            "position": feet,
        }));
        tracing::info!(
            purpose = need.purpose(),
            "No safe inside cell to mine for fill"
        );
    }
}

fn room_interior(site: &Shelter) -> Vec<Cell> {
    let mut cells: Vec<Cell> = (0..ROOM_DEPTH)
        .flat_map(|depth| (0..2).map(move |height| site.cell(depth, height, 0)))
        .chain(site.cavity.iter().copied())
        .collect();
    cells.sort_unstable();
    cells.dedup();
    cells
}

fn room_candidates(site: &Shelter) -> Vec<Cell> {
    let interior = room_interior(site);
    let mut cells = Vec::new();
    for &inside in &interior {
        for face in FACES {
            cells.push(add(inside, face));
        }
        // A floor-level block still standing inside the room keeps the floor
        // under it when it is cut.
        cells.push(inside);
    }
    cells.sort_unstable();
    cells.dedup();
    cells
}

fn exposed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: Cell,
    interior: &[Cell],
) -> bool {
    FACES.iter().any(|&face| {
        let next = add(cell, face);
        interior.contains(&next)
            && matches!(
                terrain::identifier(stream, collisions, next),
                Some("minecraft:air" | "minecraft:cave_air")
            )
    })
}

/// True when opening `cell` leaves the required solid shell between the new
/// room and outside air, water or lava. The opened cell is counted as room.
fn cut_keeps_shell(
    site: &Shelter,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: Cell,
    thick: i32,
) -> bool {
    let mut room: Vec<Cell> = room_interior(site);
    if !room.contains(&cell) {
        room.push(cell);
    }
    let mouth = site.mouth;
    let openings = [
        mouth,
        [mouth[0], mouth[1] + 1, mouth[2]],
        site.cell(-1, 0, 0),
        site.cell(-1, 1, 0),
    ];
    let thick = thick.max(1);
    // Judge this cut only. An older hole elsewhere is a repair job, and it
    // must not block a cut that itself leaves the shell closed.
    for face in FACES {
        let mut q = add(cell, face);
        if room.contains(&q) || openings.contains(&q) {
            continue;
        }
        for step in 0..thick {
            if step > 0 {
                q = add(q, face);
                if room.contains(&q) || openings.contains(&q) {
                    break;
                }
            }
            let Some(id) = terrain::identifier(stream, collisions, q) else {
                return false;
            };
            if id.contains("water") || id.contains("lava") {
                return false;
            }
            if !terrain::shelter_shell_solid(id) {
                return false;
            }
        }
    }
    true
}

fn outer_solid(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: Cell,
    interior: &[Cell],
    thick: i32,
) -> bool {
    for face in FACES {
        let mut q = add(cell, face);
        if interior.contains(&q) {
            continue;
        }
        for step in 0..thick.max(1) {
            if step > 0 {
                q = add(q, face);
            }
            if interior.contains(&q) {
                break;
            }
            let Some(id) = terrain::identifier(stream, collisions, q) else {
                return false;
            };
            if id.contains("water") || id.contains("lava") {
                return false;
            }
            if !terrain::shelter_shell_solid(id) && !terrain::natural_solid(id) {
                return false;
            }
        }
    }
    true
}

fn dist2(feet: [f32; 3], cell: Cell) -> f32 {
    let dx = feet[0] - (cell[0] as f32 + 0.5);
    let dy = feet[1] - cell[1] as f32;
    let dz = feet[2] - (cell[2] as f32 + 0.5);
    dx * dx + dy * dy + dz * dz
}

fn dist2_cell(a: Cell, b: Cell) -> i32 {
    (a[0] - b[0]).abs() + (a[1] - b[1]).abs() + (a[2] - b[2]).abs()
}
