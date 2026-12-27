//! Natural-ground monument site selection, safety guards, and block placement.
//!
//! Monument plans come from `portal::plan`. Every placement targets a confirmed
//! air cell supported by natural ground or our own previously placed monument
//! blocks, clear of other players' constructed blocks and home doorways.
mod plan;

pub(in super::super) use plan::{MonumentAnchor, PortalSummary};
pub use plan::MonumentPlacement;
use plan::{
    CarriedMaterials, Material, MonumentSupport, MonumentTarget, build_plan_for_anchor,
    cell_near_constructed, foundation_stand, horizontal, is_fluid, is_monument_block,
    is_solid_monument_block, log_site_diagnostics, monument_stand_beside, sees_face,
    static_monument_block_id,
};
use super::super::crafting::table::overlaps_player;
use super::super::menu::ActiveDecision;
use super::*;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::time::Instant;

/// Guard radius around every monument cell against non-own constructed blocks.
const MONUMENT_GUARD_RADIUS: i32 = 3;
/// Minimum horizontal distance from an adopted house anchor or doorway.
const HOUSE_CLEARANCE: f32 = 10.0;
/// Unobstructed corridor length in front of the adopted house doorway.
const DOOR_PATH_LENGTH: f32 = 24.0;
/// Half-width of the unobstructed corridor in front of the adopted house doorway.
const DOOR_PATH_HALF_WIDTH: f32 = 4.5;
/// Minimum and maximum horizontal distance from home for a dedicated monument site.
const ANCHOR_MIN_RADIUS: i32 = 12;
const ANCHOR_MAX_RADIUS: i32 = 48;
/// Minimum surface elevation for dedicated monument anchors (keeps them out of the spawn crater).
const MIN_SURFACE_ANCHOR_Y: i32 = 61;
/// Original sunlit hillside Ziggurat site where our first unrecorded birch plank landed.
const PREFERRED_HILLSIDE_ORIGIN: [i32; 3] = [-118, 66, -12];
const RECOVERED_PLANK_CELL: [i32; 3] = [-121, 66, -11];
const RECOVERED_PLANK_ID: &str = "minecraft:birch_planks";
/// Minimum immediately placeable ground-tier air cells required for a new anchor.
const MIN_PLACEABLE_GROUND: usize = 1;
/// Stop expanding anchor search rings early once we have a flat site with this
/// many immediately placeable ground-tier air cells.
const PREFERRED_PLACEABLE_GROUND: usize = 4;
/// Maximum horizontal distance from the monument at which `work_on_monument` is offered.
const MONUMENT_OFFER_MAX_DISTANCE: f32 = 320.0;
/// Wall-clock cap per natural-ground anchor search to keep frame times bounded.
const ANCHOR_SCAN_BUDGET: Duration = Duration::from_millis(35);
/// Throttle between anchor searches when no anchor has been chosen yet.
const ANCHOR_SCAN_INTERVAL: Duration = Duration::from_secs(4);
/// Minimum settle time after a click before counting a server-confirmed block.
const MONUMENT_SETTLE: Duration = Duration::from_secs(1);
/// Maximum wait for server confirmation of a placed monument block.
const MONUMENT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
/// Maximum wait to walk to a single monument cell before trying another.
const MONUMENT_WALK_LIMIT: Duration = Duration::from_secs(45);
/// Maximum wait to aim at a single support face before trying another cell.
const MONUMENT_AIM_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum failed cell attempts within one `work_on_monument` decision.
const MAX_MONUMENT_ATTEMPTS: u8 = 4;
/// Maximum time to keep walking to the monument site while no cell is ready.
const MONUMENT_SITE_WAIT: Duration = Duration::from_secs(120);

/// Throttle between monument offer diagnostics when chunks are loaded.
const MONUMENT_DIAG_INTERVAL: Duration = Duration::from_secs(60);
/// Cache window for `monument_offer` target selection so menu offers do not
/// rescan the monument plan and stands on every world-loop tick.
const MONUMENT_OFFER_CACHE_TTL: Duration = Duration::from_secs(2);

struct MonumentOfferCache {
    at: Duration,
    dimension: i32,
    anchor: MonumentAnchor,
    mats: CarriedMaterials,
    owned_len: usize,
    plugs_len: usize,
    rejected_active: usize,
    monument_placed: usize,
    monument_total: usize,
    anchor_loaded: bool,
    home_adopted: bool,
    feet_cell: [i32; 3],
    target: Option<([f32; 3], [i32; 3], String)>,
}

/// Transient per-decision state for `work_on_monument`.
#[derive(Default)]
pub(in super::super) struct MonumentState {
    decision_id: Option<String>,
    started_at: Option<Duration>,
    target: Option<MonumentTarget>,
    armed_next_action: Option<Duration>,
    aim_wait_since: Option<Duration>,
    position_wait_since: Option<Duration>,
    site_wait_since: Option<Duration>,
    foundation: Option<MonumentSupport>,
    foundation_sent_at: Option<Duration>,
    walk_limit: Duration,
    sent_at: Option<Duration>,
    attempts: u8,
    next_anchor_scan: Duration,
    next_diag_log: Duration,
    offer_cache: RefCell<Option<MonumentOfferCache>>,
}

impl MonumentState {
    fn reset_execution(&mut self) {
        self.target = None;
        self.armed_next_action = None;
        self.aim_wait_since = None;
        self.position_wait_since = None;
        self.site_wait_since = None;
        self.foundation = None;
        self.foundation_sent_at = None;
        self.walk_limit = Duration::ZERO;
        self.sent_at = None;
        self.attempts = 0;
        self.offer_cache.borrow_mut().take();
    }
}

impl Gear {
    /// Cells we placed in `camp.owned`. Used for counting monument progress and
    /// verifying solid support; never includes the adopted house or other builds.
    fn own_placed_cells(&self) -> Vec<[i32; 3]> {
        self.camp.owned.iter().map(|(p, _)| *p).collect()
    }

    /// Cells placed by this bot (camp blocks plus our own escape/night plugs in
    /// `dimension`) exempt from the other-player structure guard. Never exempts
    /// an adopted house or any other player's build.
    fn own_guard_exempt_cells(&self, dimension: i32) -> Vec<[i32; 3]> {
        let mut cells = self.own_placed_cells();
        for &(dim, cell) in &self.own_plugs {
            if dim == dimension && !cells.contains(&cell) {
                cells.push(cell);
            }
        }
        cells
    }

    pub(super) fn too_close_to_adopted_house(&self, p: [i32; 3]) -> bool {
        let px = p[0] as f32 + 0.5;
        let pz = p[2] as f32 + 0.5;
        let close_to = |q: [f32; 3]| (px - q[0]).hypot(pz - q[2]) < HOUSE_CLEARANCE;
        if self.home_center().is_some_and(close_to)
            || self.home_entrance().is_some_and(close_to)
            || self.shelter.as_ref().is_some_and(|s| {
                close_to([
                    s.mouth[0] as f32 + 0.5,
                    s.mouth[1] as f32,
                    s.mouth[2] as f32 + 0.5,
                ])
            })
        {
            return true;
        }
        // Keep the path out from the adopted house doorway unobstructed.
        if let (Some(center), Some(door)) = (self.home_center(), self.home_entrance()) {
            let dx = door[0] - center[0];
            let dz = door[2] - center[2];
            let len = dx.hypot(dz);
            if len >= 0.5 {
                let ux = dx / len;
                let uz = dz / len;
                let rx = px - door[0];
                let rz = pz - door[2];
                let along = rx * ux + rz * uz;
                let perp = (rx * uz - rz * ux).abs();
                if (-2.0..=DOOR_PATH_LENGTH).contains(&along) && perp < DOOR_PATH_HALF_WIDTH {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn monument_cell_safe(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        p: [i32; 3],
        own: &[[i32; 3]],
        exempt: &[[i32; 3]],
    ) -> bool {
        if terrain::identifier(stream, collisions, p) != Some("minecraft:air") {
            return false;
        }
        if self.home_adopted_now() && self.too_close_to_adopted_house(p) {
            return false;
        }
        let ground = [p[0], p[1] - 1, p[2]];
        let Some(ground_id) = terrain::identifier(stream, collisions, ground) else {
            return false;
        };
        let own_solid_support = own.contains(&ground)
            && (is_solid_monument_block(ground_id) || terrain::natural_solid(ground_id));
        let natural_support = terrain::natural_solid(ground_id);
        if !natural_support && !own_solid_support {
            return false;
        }
        if cell_near_constructed(stream, collisions, p, MONUMENT_GUARD_RADIUS, exempt)
            || cell_near_constructed(stream, collisions, ground, MONUMENT_GUARD_RADIUS, exempt)
        {
            return false;
        }
        true
    }

    fn active_monument_anchor(&self, dimension: i32) -> Option<MonumentAnchor> {
        self.camp
            .monument_anchor
            .filter(|a| a.dimension == dimension)
    }

    /// Selects and persists a verified natural-ground monument anchor near home
    /// so the monument never touches an adopted house or any other player's
    /// build and stays fixed across restarts.
    pub(in super::super) fn ensure_monument_anchor(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        _feet: [f32; 3],
        now: Duration,
    ) {
        let dimension = stream.current_dimension();
        let home_ok = self.home_ready_for_return()
            || self.refuge_ready(stream, collisions)
            || self.adopted_home_verified(stream, collisions);
        if !home_ok {
            return;
        }
        if let Some(anchor) = self.active_monument_anchor(dimension) {
            // One-time move off a y < 61 crater-rim anchor while zero placements exist yet.
            let move_off_crater = self.camp.monument_placements.is_empty()
                && anchor.origin[1] < MIN_SURFACE_ANCHOR_Y;
            if !move_off_crater {
                if now >= self.camp.monument.next_diag_log
                    && terrain::identifier(stream, collisions, anchor.origin).is_some()
                {
                    self.camp.monument.next_diag_log = now + MONUMENT_DIAG_INTERVAL;
                    let own = self.own_placed_cells();
                    let exempt = self.own_guard_exempt_cells(dimension);
                    log_site_diagnostics(self, stream, collisions, anchor, &own, &exempt);
                }
                return;
            }
            let chunks_loaded = self.home_center().is_some_and(|home| {
                terrain::identifier(
                    stream,
                    collisions,
                    [
                        home[0].floor() as i32,
                        home[1].floor() as i32,
                        home[2].floor() as i32,
                    ],
                )
                .is_some()
            }) && terrain::identifier(stream, collisions, PREFERRED_HILLSIDE_ORIGIN)
                .is_some();
            if !chunks_loaded {
                return;
            }
            tracing::info!(
                old_origin = ?anchor.origin,
                "Relocating unstarted crater-rim monument anchor to sunlit surface (y >= 61)"
            );
            self.camp.monument_anchor = None;
            self.camp.monument.next_anchor_scan = Duration::ZERO;
        }
        if now < self.camp.monument.next_anchor_scan {
            return;
        }
        self.camp.monument.next_anchor_scan = now + ANCHOR_SCAN_INTERVAL;

        // Self-dug hillside sanctuary: keep its entrance anchor only when the
        // full plan stays clear of other players' constructed blocks.
        let hillside_site = (!self.home_adopted_now())
            .then(|| {
                self.shelter
                    .as_ref()
                    .filter(|s| s.dimension == dimension)
                    .map(|s| {
                        let next = s.cell(1, 0, 0);
                        (s.mouth, [next[0] - s.mouth[0], next[2] - s.mouth[2]])
                    })
            })
            .flatten();
        if let Some((mouth, inward)) = hillside_site {
            let own = self.own_placed_cells();
            let exempt = self.own_guard_exempt_cells(dimension);
            let cand = MonumentAnchor {
                dimension,
                origin: mouth,
                facing: inward,
            };
            if terrain::identifier(stream, collisions, cand.origin).is_some() {
                let (motif, plan) =
                    build_plan_for_anchor(stream, collisions, cand, true, false, &own);
                let all_clear = plan
                    .iter()
                    .all(|(p, _)| !cell_near_constructed(stream, collisions, *p, MONUMENT_GUARD_RADIUS, &exempt));
                let placeable = plan
                    .iter()
                    .filter(|(p, _)| self.monument_cell_safe(stream, collisions, *p, &own, &exempt))
                    .count();
                if all_clear && placeable >= PREFERRED_PLACEABLE_GROUND {
                    self.camp.monument_anchor = Some(cand);
                    tracing::info!(
                        origin = ?cand.origin,
                        facing = ?cand.facing,
                        motif = motif.short_label(),
                        placeable,
                        "Monument hillside anchor locked"
                    );
                    return;
                }
            }
        }

        let Some(home) = self.home_center() else {
            return;
        };
        let home_cell = [
            home[0].floor() as i32,
            home[1].floor() as i32,
            home[2].floor() as i32,
        ];
        if terrain::identifier(stream, collisions, home_cell).is_none() {
            return;
        }

        // Prefer the original sunlit hillside site [-118, 66, -12], reclaiming our
        // previously placed birch plank at [-121, 66, -11] if still present on server.
        if self.home_adopted_now()
            && dimension == 0
            && terrain::identifier(stream, collisions, PREFERRED_HILLSIDE_ORIGIN).is_some()
        {
            if terrain::identifier(stream, collisions, RECOVERED_PLANK_CELL)
                == Some(RECOVERED_PLANK_ID)
                && !self
                    .camp
                    .owned
                    .iter()
                    .any(|(q, _)| *q == RECOVERED_PLANK_CELL)
            {
                self.camp
                    .owned
                    .push((RECOVERED_PLANK_CELL, RECOVERED_PLANK_ID.to_owned()));
                tracing::info!(
                    position = ?RECOVERED_PLANK_CELL,
                    block = RECOVERED_PLANK_ID,
                    "Recorded previously placed monument birch plank in camp.owned"
                );
            }
            let own = self.own_placed_cells();
            let exempt = self.own_guard_exempt_cells(dimension);
            for facing in [[0, -1], [1, 0], [-1, 0], [0, 1]] {
                let cand = MonumentAnchor {
                    dimension,
                    origin: PREFERRED_HILLSIDE_ORIGIN,
                    facing,
                };
                let (motif, plan) =
                    build_plan_for_anchor(stream, collisions, cand, false, false, &own);
                let footprint_safe = plan.iter().all(|(p, _)| {
                    terrain::identifier(stream, collisions, *p).is_some()
                        && terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                            .is_some()
                        && !self.too_close_to_adopted_house(*p)
                        && !cell_near_constructed(
                            stream,
                            collisions,
                            *p,
                            MONUMENT_GUARD_RADIUS,
                            &exempt,
                        )
                });
                if !footprint_safe {
                    continue;
                }
                let placeable_ground = plan
                    .iter()
                    .filter(|(p, mat)| {
                        p[1] == PREFERRED_HILLSIDE_ORIGIN[1]
                            && !matches!(mat, Material::Torch)
                            && self.monument_cell_safe(stream, collisions, *p, &own, &exempt)
                            && terrain::identifier(stream, collisions, [p[0], p[1] + 1, p[2]])
                                == Some("minecraft:air")
                            && monument_stand_beside(stream, collisions, *p, home).is_some()
                    })
                    .count();
                if placeable_ground >= MIN_PLACEABLE_GROUND {
                    self.camp.monument_anchor = Some(cand);
                    tracing::info!(
                        origin = ?cand.origin,
                        facing = ?cand.facing,
                        motif = motif.short_label(),
                        placeable_ground,
                        "Monument anchor restored to preferred sunlit hillside site"
                    );
                    self.events.push(json!({
                        "kind": "monument_anchor_selected",
                        "dimension": dimension,
                        "origin": cand.origin,
                        "facing": cand.facing,
                        "motif": motif.short_label(),
                        "placeable_ground": placeable_ground,
                    }));
                    return;
                }
            }
        }

        let started = Instant::now();
        let mut best: Option<(f32, MonumentAnchor, &'static str, usize, f32)> = None;
        let mut checked_cols = 0usize;
        let mut surface_found = 0usize;
        let mut clear_origin = 0usize;
        let mut footprint_safe_count = 0usize;
        'rings: for radius in (ANCHOR_MIN_RADIUS..=ANCHOR_MAX_RADIUS).step_by(2) {
            for dx in (-radius..=radius).step_by(2) {
                for dz in (-radius..=radius).step_by(2) {
                    if dx.abs() != radius && dz.abs() != radius {
                        continue;
                    }
                    if started.elapsed() >= ANCHOR_SCAN_BUDGET {
                        break 'rings;
                    }
                    let cx = home_cell[0] + dx;
                    let cz = home_cell[2] + dz;
                    let dist = (dx as f32).hypot(dz as f32);
                    if dist < ANCHOR_MIN_RADIUS as f32 || dist > ANCHOR_MAX_RADIUS as f32 {
                        continue;
                    }
                    if self.home_adopted_now()
                        && self.too_close_to_adopted_house([cx, home_cell[1], cz])
                    {
                        continue;
                    }
                    checked_cols += 1;
                    let min_y = (home_cell[1] - 2).max(MIN_SURFACE_ANCHOR_Y);
                    let max_y = home_cell[1] + 16;
                    // Scan top-down so we land on the open sunlit surface rather than a cave floor.
                    let Some(cy) = (min_y..=max_y).rfind(|&y| {
                        terrain::identifier(stream, collisions, [cx, y - 1, cz])
                            .is_some_and(terrain::natural_solid)
                            && terrain::identifier(stream, collisions, [cx, y, cz])
                                == Some("minecraft:air")
                            && terrain::identifier(stream, collisions, [cx, y + 1, cz])
                                == Some("minecraft:air")
                            && terrain::identifier(stream, collisions, [cx, y + 2, cz])
                                == Some("minecraft:air")
                    }) else {
                        continue;
                    };
                    let sky_ok = stream
                        .solved_light_at([cx as f32 + 0.5, cy as f32 + 0.5, cz as f32 + 0.5])
                        .is_none_or(|(_, sky)| sky >= 10);
                    if !sky_ok {
                        continue;
                    }
                    surface_found += 1;
                    let origin = [cx, cy, cz];
                    let wet = (-1..=1).any(|wx| {
                        (-1..=1).any(|wz| {
                            (-1..=0).any(|wy| {
                                terrain::identifier(stream, collisions, [cx + wx, cy + wy, cz + wz])
                                    .is_some_and(is_fluid)
                            })
                        })
                    });
                    if wet || cell_near_constructed(stream, collisions, origin, 5, &[]) {
                        continue;
                    }
                    // Avoid crater rims and sheer drops right beside the anchor.
                    let rim_drop = [(-2, 0), (2, 0), (0, -2), (0, 2)].iter().any(|&(wx, wz)| {
                        !((cy - 3).max(MIN_SURFACE_ANCHOR_Y - 1)..=cy + 2).any(|y| {
                            terrain::identifier(stream, collisions, [cx + wx, y, cz + wz])
                                .is_some_and(terrain::natural_solid)
                        })
                    });
                    if rim_drop {
                        continue;
                    }
                    clear_origin += 1;
                    for facing in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                        let cand = MonumentAnchor {
                            dimension,
                            origin,
                            facing,
                        };
                        let (motif, plan) =
                            build_plan_for_anchor(stream, collisions, cand, false, false, &[]);
                        let footprint_safe = plan.iter().all(|(p, _)| {
                            terrain::identifier(stream, collisions, *p).is_some()
                                && terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                                    .is_some()
                                && (!self.home_adopted_now() || !self.too_close_to_adopted_house(*p))
                                && !cell_near_constructed(
                                    stream,
                                    collisions,
                                    *p,
                                    MONUMENT_GUARD_RADIUS,
                                    &[],
                                )
                        });
                        if !footprint_safe {
                            continue;
                        }
                        footprint_safe_count += 1;
                        let mut placeable_ground = 0usize;
                        for (p, mat) in &plan {
                            if p[1] != cy || matches!(mat, Material::Torch) {
                                continue;
                            }
                            if self.monument_cell_safe(stream, collisions, *p, &[], &[])
                                && terrain::identifier(stream, collisions, [p[0], p[1] + 1, p[2]])
                                    == Some("minecraft:air")
                                && monument_stand_beside(stream, collisions, *p, home).is_some()
                            {
                                placeable_ground += 1;
                            }
                        }
                        if placeable_ground < MIN_PLACEABLE_GROUND {
                            continue;
                        }
                        let score = dist
                            + (cy - home_cell[1]).abs() as f32 * 1.5
                            - placeable_ground as f32 * 8.0;
                        if best.as_ref().is_none_or(|(b, _, _, _, _)| score < *b) {
                            best = Some((score, cand, motif.short_label(), placeable_ground, dist));
                        }
                    }
                }
            }
            if best
                .as_ref()
                .is_some_and(|(_, _, _, ground, _)| *ground >= PREFERRED_PLACEABLE_GROUND)
                && radius >= 24
            {
                break;
            }
        }

        if let Some((_, anchor, motif, placeable_ground, distance)) = best {
            self.camp.monument_anchor = Some(anchor);
            tracing::info!(
                origin = ?anchor.origin,
                facing = ?anchor.facing,
                motif,
                placeable_ground,
                distance,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Monument natural-ground anchor selected"
            );
            self.events.push(json!({
                "kind": "monument_anchor_selected",
                "dimension": dimension,
                "origin": anchor.origin,
                "facing": anchor.facing,
                "motif": motif,
                "placeable_ground": placeable_ground,
            }));
        } else {
            tracing::info!(
                ?home_cell,
                checked_cols,
                surface_found,
                clear_origin,
                footprint_safe_count,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "Monument natural-ground anchor scan found no candidate"
            );
        }
    }

    /// Reports live monument motif and block completion derived from our persisted
    /// natural-ground monument anchor. Counts `placed` strictly from server-confirmed
    /// cells recorded in `self.camp.owned`.
    pub(in super::super) fn portal_summary(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Option<PortalSummary> {
        let dimension = stream.current_dimension();
        let anchor = self.active_monument_anchor(dimension)?;
        let own = self.own_placed_cells();
        let exempt = self.own_guard_exempt_cells(dimension);
        let (motif, plan) =
            build_plan_for_anchor(stream, collisions, anchor, !self.home_adopted_now(), true, &own);
        let anchor_loaded = terrain::identifier(stream, collisions, anchor.origin).is_some();
        let center = anchor.center_pos();
        let mut placed = 0usize;
        let mut total = 0usize;
        let mut can_place_more = false;
        for (p, mat) in plan {
            let owned = own.contains(&p);
            match terrain::identifier(stream, collisions, p) {
                Some(id) if owned && is_monument_block(id, mat) => {
                    placed += 1;
                    total += 1;
                }
                Some("minecraft:air") => {
                    total += 1;
                    if !can_place_more
                        && self.monument_cell_safe(stream, collisions, p, &own, &exempt)
                        && monument_stand_beside(stream, collisions, p, center).is_some()
                    {
                        can_place_more = true;
                    }
                }
                None => {
                    if owned {
                        placed += 1;
                    }
                    total += 1;
                }
                _ => {
                    // Occupied by natural terrain or non-monument block; skipped.
                }
            }
        }
        if !anchor_loaded && placed < total {
            can_place_more = true;
        }
        Some(PortalSummary {
            motif: motif.short_label(),
            placed,
            total,
            can_place_more,
        })
    }

    /// Finds a natural block foundation cell that unlocks a plan cell whose
    /// ground is air. Only empty air cells clear of other players' constructed
    /// blocks are eligible, and the foundation block is placed against natural
    /// terrain or our own blocks, never against another player's build.
    fn monument_foundation(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<MonumentSupport> {
        let dimension = stream.current_dimension();
        let anchor = self.active_monument_anchor(dimension)?;
        let block = super::super::items(player)
            .find(|(_, id, _)| *id == "minecraft:dirt")
            .or_else(|| super::super::items(player).find(|(_, id, _)| *id == "minecraft:cobblestone"))
            .map(|(_, id, _)| id.to_owned())?;
        let own = self.own_placed_cells();
        let exempt = self.own_guard_exempt_cells(dimension);
        let (_, plan) =
            build_plan_for_anchor(stream, collisions, anchor, !self.home_adopted_now(), true, &own);
        let mut best: Option<(MonumentSupport, f32)> = None;
        for (p, mat) in plan {
            if matches!(mat, Material::Torch)
                || terrain::identifier(stream, collisions, p) != Some("minecraft:air")
                || self.rejected.iter().any(|(c, until)| *c == p && *until > now)
                || (self.home_adopted_now() && self.too_close_to_adopted_house(p))
            {
                continue;
            }
            let candidates = [
                ([p[0], p[1] - 1, p[2]], [p[0], p[1] - 2, p[2]], 1),
                ([p[0] + 1, p[1], p[2]], [p[0] + 2, p[1], p[2]], 4),
                ([p[0] - 1, p[1], p[2]], [p[0] - 2, p[1], p[2]], 5),
                ([p[0], p[1], p[2] + 1], [p[0], p[1], p[2] + 2], 2),
                ([p[0], p[1], p[2] - 1], [p[0], p[1], p[2] - 2], 3),
            ];
            let mut p_checked = false;
            for (cell, click, face) in candidates {
                if terrain::identifier(stream, collisions, cell) != Some("minecraft:air") {
                    continue;
                }
                let Some(click_id) = terrain::identifier(stream, collisions, click) else {
                    continue;
                };
                if !terrain::natural_solid(click_id)
                    && !(own.contains(&click) && is_solid_monument_block(click_id))
                {
                    continue;
                }
                if !p_checked {
                    if cell_near_constructed(stream, collisions, p, MONUMENT_GUARD_RADIUS, &exempt)
                        || monument_stand_beside(stream, collisions, p, feet).is_none()
                    {
                        break;
                    }
                    p_checked = true;
                }
                if cell_near_constructed(stream, collisions, cell, MONUMENT_GUARD_RADIUS, &exempt)
                    || cell_near_constructed(
                        stream,
                        collisions,
                        click,
                        MONUMENT_GUARD_RADIUS,
                        &exempt,
                    )
                {
                    continue;
                }
                let Some(stand) =
                    foundation_stand(stream, collisions, cell, click, face, feet)
                else {
                    continue;
                };
                let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                    + (stand[1] - feet[1]).abs() * 2.0;
                if best.as_ref().is_none_or(|(_, b)| cost < *b) {
                    best = Some((
                        MonumentSupport {
                            cell,
                            anchor: click,
                            face,
                            stand,
                            target: p,
                            block: block.clone(),
                        },
                        cost,
                    ));
                }
            }
        }
        best.map(|(s, _)| s)
    }

    fn monument_target_safe(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        t: &MonumentTarget,
        own: &[[i32; 3]],
        exempt: &[[i32; 3]],
    ) -> bool {
        if terrain::identifier(stream, collisions, t.cell) != Some("minecraft:air")
            || (self.home_adopted_now() && self.too_close_to_adopted_house(t.cell))
            || cell_near_constructed(stream, collisions, t.cell, MONUMENT_GUARD_RADIUS, exempt)
        {
            return false;
        }
        let Some(sid) = terrain::identifier(stream, collisions, t.support) else {
            return false;
        };
        let own_support =
            own.contains(&t.support) && (is_solid_monument_block(sid) || terrain::natural_solid(sid));
        if !(terrain::natural_solid(sid) || own_support) {
            return false;
        }
        t.face == 1
            || !cell_near_constructed(stream, collisions, t.support, MONUMENT_GUARD_RADIUS, exempt)
    }

    fn next_monument_target(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<MonumentTarget> {
        let dimension = stream.current_dimension();
        let anchor = self.active_monument_anchor(dimension)?;
        let mats = CarriedMaterials::from_player(player);
        if !mats.has_any() {
            return None;
        }
        let own = self.own_placed_cells();
        let exempt = self.own_guard_exempt_cells(dimension);
        let (_, plan) =
            build_plan_for_anchor(stream, collisions, anchor, !self.home_adopted_now(), true, &own);
        for (p, mat) in plan {
            if terrain::identifier(stream, collisions, p) != Some("minecraft:air")
                || self.rejected.iter().any(|(c, until)| *c == p && *until > now)
                || (self.home_adopted_now() && self.too_close_to_adopted_house(p))
            {
                continue;
            }
            let Some(item) = mats.for_material(mat) else {
                continue;
            };
            let ground = [p[0], p[1] - 1, p[2]];
            let options = [
                (ground, 1, true),
                ([p[0] + 1, p[1], p[2]], 4, false),
                ([p[0] - 1, p[1], p[2]], 5, false),
                ([p[0], p[1], p[2] + 1], 2, false),
                ([p[0], p[1], p[2] - 1], 3, false),
            ];
            let mut p_clear: Option<bool> = None;
            for (support, face, is_bottom) in options {
                let Some(sid) = terrain::identifier(stream, collisions, support) else {
                    continue;
                };
                let own_support = own.contains(&support)
                    && (is_solid_monument_block(sid) || terrain::natural_solid(sid));
                if !(terrain::natural_solid(sid) || own_support) {
                    continue;
                }
                let clear = *p_clear.get_or_insert_with(|| {
                    !cell_near_constructed(stream, collisions, p, MONUMENT_GUARD_RADIUS, &exempt)
                });
                if !clear {
                    break;
                }
                if !is_bottom
                    && cell_near_constructed(
                        stream,
                        collisions,
                        support,
                        MONUMENT_GUARD_RADIUS,
                        &exempt,
                    )
                {
                    continue;
                }
                let stand = if is_bottom {
                    monument_stand_beside(stream, collisions, p, feet)
                } else {
                    foundation_stand(stream, collisions, p, support, face, feet)
                };
                let Some(stand) = stand else {
                    continue;
                };
                return Some(MonumentTarget {
                    cell: p,
                    ground,
                    support,
                    face,
                    stand,
                    mat,
                    item: item.to_owned(),
                });
            }
        }
        None
    }

    /// Menu offer for `work_on_monument`: offered only when home is established
    /// (self-dug refuge or verified adopted house), a safe natural-ground anchor
    /// exists within feasible travel distance, and carried materials can place a
    /// block into a confirmed air plan cell.
    pub(in super::super) fn monument_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<([f32; 3], &'static str, Value)> {
        let home_ok = self.home_ready_for_return()
            || self.refuge_ready(stream, collisions)
            || self.adopted_home_verified(stream, collisions);
        if !home_ok {
            return None;
        }
        let dimension = stream.current_dimension();
        let anchor = self.active_monument_anchor(dimension)?;
        let mats = CarriedMaterials::from_player(player);
        if !mats.has_any() {
            return None;
        }
        if self.campaign.monument_total == 0
            || self.campaign.monument_placed >= self.campaign.monument_total
        {
            return None;
        }
        let anchor_loaded = terrain::identifier(stream, collisions, anchor.origin).is_some();
        let target_info = if anchor_loaded {
            let feet_cell = feet.map(|v| v.floor() as i32);
            let owned_len = self.camp.owned.len();
            let plugs_len = self.own_plugs.len();
            let rejected_active = self
                .rejected
                .iter()
                .filter(|(_, until)| *until > now)
                .count();
            let home_adopted = self.home_adopted_now();
            let cached = self.camp.monument.offer_cache.borrow();
            let hit = cached.as_ref().filter(|entry| {
                now.saturating_sub(entry.at) < MONUMENT_OFFER_CACHE_TTL
                    && entry.dimension == dimension
                    && entry.anchor == anchor
                    && entry.mats == mats
                    && entry.owned_len == owned_len
                    && entry.plugs_len == plugs_len
                    && entry.rejected_active == rejected_active
                    && entry.monument_placed == self.campaign.monument_placed
                    && entry.monument_total == self.campaign.monument_total
                    && entry.anchor_loaded == anchor_loaded
                    && entry.home_adopted == home_adopted
                    && (entry.feet_cell[0] - feet_cell[0]).abs() <= 4
                    && (entry.feet_cell[1] - feet_cell[1]).abs() <= 2
                    && (entry.feet_cell[2] - feet_cell[2]).abs() <= 4
            });
            if let Some(entry) = hit {
                entry.target.clone()
            } else {
                drop(cached);
                let computed = self
                    .next_monument_target(stream, collisions, player, feet, now)
                    .map(|t| (t.stand, t.cell, t.item));
                *self.camp.monument.offer_cache.borrow_mut() = Some(MonumentOfferCache {
                    at: now,
                    dimension,
                    anchor,
                    mats,
                    owned_len,
                    plugs_len,
                    rejected_active,
                    monument_placed: self.campaign.monument_placed,
                    monument_total: self.campaign.monument_total,
                    anchor_loaded,
                    home_adopted,
                    feet_cell,
                    target: computed.clone(),
                });
                computed
            }
        } else {
            None
        };
        if let Some((stand, cell, item)) = target_info {
            if horizontal(feet, stand) > MONUMENT_OFFER_MAX_DISTANCE {
                return None;
            }
            return Some((
                stand,
                "Place monument block on natural ground",
                json!({
                    "anchor": anchor.origin,
                    "target": cell,
                    "block": item,
                }),
            ));
        }
        let goal = anchor.center_pos();
        if horizontal(feet, goal) > MONUMENT_OFFER_MAX_DISTANCE {
            return None;
        }
        Some((
            goal,
            "Walk to monument site and place block",
            json!({ "anchor": anchor.origin }),
        ))
    }

    fn skip_monument_target(
        &mut self,
        player: &mut PlayerState,
        cell: [i32; 3],
        now: Duration,
        reason: &'static str,
    ) -> Result<bool, &'static str> {
        self.rejected.push((cell, now + Duration::from_secs(60)));
        self.camp.monument.offer_cache.borrow_mut().take();
        self.clear_pathfind_flags();
        self.camp.monument.target = None;
        self.camp.monument.armed_next_action = None;
        self.camp.monument.aim_wait_since = None;
        self.camp.monument.position_wait_since = None;
        self.camp.monument.sent_at = None;
        self.camp.monument.attempts = self.camp.monument.attempts.saturating_add(1);
        if self.camp.monument.attempts < MAX_MONUMENT_ATTEMPTS {
            return Ok(false);
        }
        close(player);
        self.camp.monument.reset_execution();
        Err(reason)
    }

    fn monument_foundation_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        f: MonumentSupport,
    ) -> Result<bool, &'static str> {
        let actual = terrain::identifier(stream, collisions, f.cell);
        if actual.is_some_and(|id| {
            id == f.block || terrain::natural_solid(id) || is_solid_monument_block(id)
        }) {
            let block_id = actual.unwrap_or(&f.block).to_owned();
            if !self.camp.owned.iter().any(|(q, _)| *q == f.cell) {
                self.camp.owned.push((f.cell, block_id.clone()));
            }
            self.camp.monument.foundation = None;
            self.camp.monument.foundation_sent_at = None;
            self.camp.monument.target = None;
            self.camp.monument.site_wait_since = None;
            eprintln!(
                "Monument: foundation confirmed cell={:?} block={} target={:?}",
                f.cell, block_id, f.target
            );
            tracing::info!(
                position = ?f.cell,
                block = %block_id,
                target = ?f.target,
                "Monument foundation confirmed by server"
            );
            self.events.push(json!({
                "kind": "monument_foundation_confirmed",
                "position": f.cell,
                "block": block_id,
                "target": f.target,
            }));
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Foundation ready for monument block");
            return Ok(false);
        }
        if let Some(sent) = self.camp.monument.foundation_sent_at {
            if now.saturating_sub(sent) >= MONUMENT_CONFIRM_TIMEOUT {
                self.rejected.push((f.cell, now + Duration::from_secs(60)));
                self.camp.monument.foundation = None;
                self.camp.monument.foundation_sent_at = None;
                self.clear_pathfind_flags();
            }
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Waiting for server confirmation of monument foundation");
            return Ok(false);
        }
        if super::super::count(player, |id| id == f.block) == 0 {
            self.camp.monument.foundation = None;
            return Err("missing_materials");
        }
        close(player);
        let in_position =
            !overlaps_player(feet, f.cell) && sees_face(stream, collisions, f.anchor, f.face, feet);
        if !in_position {
            if horizontal(feet, f.stand) > 1.2 || (feet[1] - f.stand[1]).abs() > 0.8 {
                if !self.bed_walk_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    f.stand,
                    0.85,
                    now,
                    "Pathfind: walking to the monument site",
                ) {
                    self.goal = Some(f.stand);
                }
                if self.pathfind_placed_cut
                    || self.mine.is_some_and(|c| {
                        terrain::identifier(stream, collisions, c)
                            .is_some_and(terrain::is_constructed)
                    })
                {
                    self.mine = None;
                    self.mine_exact = false;
                    self.pathfind_placed_cut = false;
                }
            } else {
                self.clear_pathfind_flags();
                self.goal = Some(f.stand);
            }
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Walking into position to place a monument foundation block");
            return Ok(false);
        }
        self.clear_pathfind_flags();
        self.goal = None;
        let Some(slot) = items(player)
            .find(|(_, id, _)| *id == f.block)
            .map(|(slot, _, _)| slot)
        else {
            self.camp.monument.foundation = None;
            return Ok(false);
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Preparing monument foundation block");
            return Ok(false);
        }
        if now >= self.next_action {
            self.use_block = Some((f.anchor, true));
            self.use_face = Some(f.face);
            self.camp.monument.foundation_sent_at = Some(now);
            eprintln!(
                "Monument: foundation sent cell={:?} anchor={:?} face={} block={} target={:?}",
                f.cell, f.anchor, f.face, f.block, f.target
            );
            self.events.push(json!({
                "kind": "monument_foundation_requested",
                "position": f.cell,
                "anchor": f.anchor,
                "face": f.face,
                "block": f.block,
                "target": f.target,
            }));
        }
        self.pursue(Objective::BuildHome, "Brain choice: work on monument");
        self.note("Placing natural foundation for the monument");
        Ok(false)
    }

    /// Executes one tick of the brain's `work_on_monument` choice: walks to the
    /// persisted natural-ground monument site, places one block into a confirmed
    /// air cell on verified support, waits for server confirmation, logs every
    /// sent and confirmed placement, and updates `campaign.monument_placed`.
    pub(in super::super) fn execute_work_on_monument(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &ActiveDecision,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if self.camp.monument.decision_id != active.decision_id
            || self.camp.monument.started_at != Some(active.started_at)
        {
            let foundation = self.camp.monument.foundation.clone();
            let foundation_sent_at = self.camp.monument.foundation_sent_at;
            self.camp.monument.reset_execution();
            self.camp.monument.foundation = foundation;
            self.camp.monument.foundation_sent_at = foundation_sent_at;
            self.camp.monument.decision_id = active.decision_id.clone();
            self.camp.monument.started_at = Some(active.started_at);
            self.clear_pathfind_flags();
        }

        // Detect when the movement layer transmitted the armed placement click,
        // or when the server already updated the target cell from air to our block.
        let armed_confirmed = self.camp.monument.target.as_ref().is_some_and(|t| {
            terrain::identifier(stream, collisions, t.cell)
                .is_some_and(|id| id == t.item || is_monument_block(id, t.mat))
        });
        if let Some(armed_next) = self.camp.monument.armed_next_action
            && (self.next_action > armed_next || armed_confirmed)
        {
            self.camp.monument.armed_next_action = None;
            self.camp.monument.aim_wait_since = None;
            self.camp.monument.sent_at = Some(now);
            if let Some(target) = self.camp.monument.target.clone() {
                eprintln!(
                    "Monument: placement sent cell={:?} support={:?} face={} block={}",
                    target.cell, target.support, target.face, target.item
                );
                tracing::info!(
                    position = ?target.cell,
                    support = ?target.support,
                    face = target.face,
                    block = %target.item,
                    "Monument block placement sent"
                );
                self.events.push(json!({
                    "kind": "monument_place_requested",
                    "position": target.cell,
                    "support": target.support,
                    "face": target.face,
                    "block": target.item,
                }));
                self.camp.pending_place = Some((target.cell, target.item));
                self.camp.pending_since = Some(now);
            }
        }

        // Wait for server terrain confirmation before counting the placement.
        if let Some(sent_at) = self.camp.monument.sent_at {
            let Some(target) = self.camp.monument.target.clone() else {
                self.camp.monument.reset_execution();
                return Ok(false);
            };
            let waited = now.saturating_sub(sent_at);
            let actual = terrain::identifier(stream, collisions, target.cell);
            let confirmed =
                actual.is_some_and(|id| id == target.item || is_monument_block(id, target.mat));
            if confirmed && waited >= MONUMENT_SETTLE {
                let block_id = actual.unwrap_or(&target.item).to_owned();
                if !self.camp.owned.iter().any(|(q, _)| *q == target.cell) {
                    self.camp.owned.push((target.cell, block_id.clone()));
                }
                if !self
                    .camp
                    .monument_placements
                    .iter()
                    .any(|p| p.position == target.cell)
                {
                    self.camp.monument_placements.push(MonumentPlacement {
                        time: crate::play::progress::stamp(),
                        position: target.cell,
                        block: block_id.clone(),
                    });
                }
                self.camp.pending_place = None;
                self.camp.pending_since = None;
                self.last_placed_block =
                    static_monument_block_id(&block_id).map(|id| (target.cell, id));
                self.jobs.confirmed();
                eprintln!(
                    "Monument: placement confirmed cell={:?} block={} requested={}",
                    target.cell, block_id, target.item
                );
                tracing::info!(
                    position = ?target.cell,
                    block = %block_id,
                    requested = %target.item,
                    "Monument block confirmed by server"
                );
                self.events.push(json!({
                    "kind": "construction_confirmed",
                    "position": target.cell,
                    "block": block_id,
                    "monument": true,
                }));
                self.refresh_campaign_now(stream, collisions, player, feet, now);
                close(player);
                self.clear_pathfind_flags();
                self.camp.monument.reset_execution();
                self.pursue(Objective::BuildHome, "Brain choice: work on monument");
                self.note("Monument block placed");
                return Ok(true);
            }
            if confirmed || waited < MONUMENT_CONFIRM_TIMEOUT {
                self.goal = None;
                self.pursue(Objective::BuildHome, "Brain choice: work on monument");
                self.note("Waiting for server confirmation of monument block");
                return Ok(false);
            }
            tracing::info!(
                position = ?target.cell,
                block = %target.item,
                actual = ?actual,
                "Monument placement not confirmed by server"
            );
            self.camp.pending_place = None;
            self.camp.pending_since = None;
            return self.skip_monument_target(player, target.cell, now, "monument_unconfirmed");
        }

        self.ensure_monument_anchor(stream, collisions, feet, now);
        let dimension = stream.current_dimension();
        let Some(anchor) = self.active_monument_anchor(dimension) else {
            return Err("no_plan");
        };

        // Take down our own night walls before walking out to the monument.
        if self.clearing_own_walls(stream, collisions, player, feet) {
            return Ok(false);
        }

        // Walk toward the persisted anchor while its chunks are unloaded or no
        // placeable cell is ready yet; the site's local terrain is loaded on
        // arrival, where the next tick picks a confirmed air cell.
        let anchor_loaded = terrain::identifier(stream, collisions, anchor.origin).is_some();
        let own = self.own_placed_cells();
        let exempt = self.own_guard_exempt_cells(dimension);
        let current_target = self.camp.monument.target.clone();
        let keep_target = anchor_loaded
            && current_target.as_ref().is_some_and(|t| {
                !self
                    .rejected
                    .iter()
                    .any(|(c, until)| *c == t.cell && *until > now)
                    && self.monument_target_safe(stream, collisions, t, &own, &exempt)
                    && super::super::count(player, |id| id == t.item) > 0
            });
        let fresh_target = if anchor_loaded && !keep_target {
            self.next_monument_target(stream, collisions, player, feet, now)
        } else {
            None
        };
        let has_ready_target = keep_target || fresh_target.is_some();
        if !anchor_loaded || (!has_ready_target && horizontal(feet, anchor.center_pos()) > 2.0) {
            if !CarriedMaterials::from_player(player).has_any() {
                return Err("missing_materials");
            }
            let goal = anchor.center_pos();
            close(player);
            if !self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                goal,
                1.5,
                now,
                "Pathfind: walking to the monument site",
            ) {
                self.goal = Some(goal);
            }
            if self.pathfind_placed_cut
                || self.mine.is_some_and(|c| {
                    terrain::identifier(stream, collisions, c)
                        .is_some_and(terrain::is_constructed)
                })
            {
                self.mine = None;
                self.mine_exact = false;
                self.pathfind_placed_cut = false;
            }
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Walking to the monument site");
            return Ok(false);
        }
        if let Some(foundation) = self.camp.monument.foundation.clone() {
            return self.monument_foundation_step(
                stream,
                collisions,
                player,
                feet,
                now,
                foundation,
            );
        }
        if !has_ready_target
            && let Some(foundation) =
                self.monument_foundation(stream, collisions, player, feet, now)
        {
            self.camp.monument.foundation = Some(foundation.clone());
            self.camp.monument.foundation_sent_at = None;
            self.camp.monument.target = None;
            return self.monument_foundation_step(
                stream,
                collisions,
                player,
                feet,
                now,
                foundation,
            );
        }
        if !keep_target {
            self.camp.monument.target = fresh_target;
            self.camp.monument.position_wait_since = None;
            self.camp.monument.aim_wait_since = None;
            self.camp.monument.armed_next_action = None;
            self.camp.monument.walk_limit = self
                .camp
                .monument
                .target
                .as_ref()
                .map_or(MONUMENT_WALK_LIMIT, |t| {
                    let secs = (horizontal(feet, t.stand) / 2.0).ceil() as u64 + 45;
                    Duration::from_secs(secs.clamp(MONUMENT_WALK_LIMIT.as_secs(), 120))
                });
        }
        let Some(target) = self.camp.monument.target.clone() else {
            if !CarriedMaterials::from_player(player).has_any() {
                return Err("missing_materials");
            }
            let since = *self.camp.monument.site_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= MONUMENT_SITE_WAIT {
                return Err("monument_no_target");
            }
            let goal = anchor.center_pos();
            close(player);
            self.goal = Some(goal);
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Standing by the monument site for a placeable cell");
            return Ok(false);
        };
        self.camp.monument.site_wait_since = None;

        let in_position = !overlaps_player(feet, target.cell)
            && sees_face(stream, collisions, target.support, target.face, feet);
        if !in_position {
            self.camp.monument.armed_next_action = None;
            self.camp.monument.aim_wait_since = None;
            let since = *self.camp.monument.position_wait_since.get_or_insert(now);
            let walk_limit = self.camp.monument.walk_limit.max(MONUMENT_WALK_LIMIT);
            if now.saturating_sub(since) >= walk_limit {
                return self.skip_monument_target(
                    player,
                    target.cell,
                    now,
                    "monument_unreachable",
                );
            }
            close(player);
            if horizontal(feet, target.stand) > 1.2 || (feet[1] - target.stand[1]).abs() > 0.8 {
                if !self.bed_walk_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    target.stand,
                    0.85,
                    now,
                    "Pathfind: walking to the monument site",
                ) {
                    self.goal = Some(target.stand);
                }
                if self.pathfind_placed_cut
                    || self.mine.is_some_and(|c| {
                        terrain::identifier(stream, collisions, c)
                            .is_some_and(terrain::is_constructed)
                    })
                {
                    self.mine = None;
                    self.mine_exact = false;
                    self.pathfind_placed_cut = false;
                }
            } else {
                self.clear_pathfind_flags();
                self.goal = Some(target.stand);
            }
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Walking into position to place a monument block");
            return Ok(false);
        }

        // Re-verify cell safety right before equipping and clicking.
        if !self.monument_target_safe(stream, collisions, &target, &own, &exempt) {
            return self.skip_monument_target(player, target.cell, now, "structure_guard");
        }
        self.clear_pathfind_flags();
        self.camp.monument.position_wait_since = None;
        self.goal = None;
        let Some(slot) = items(player)
            .find(|(_, id, _)| *id == target.item)
            .map(|(slot, _, _)| slot)
        else {
            self.camp.monument.target = None;
            return Ok(false);
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.camp.monument.aim_wait_since = None;
            self.camp.monument.armed_next_action = None;
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note("Preparing monument block");
            return Ok(false);
        }
        if now >= self.next_action {
            let since = *self.camp.monument.aim_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= MONUMENT_AIM_TIMEOUT {
                return self.skip_monument_target(player, target.cell, now, "monument_aim_timeout");
            }
            self.camp.monument.armed_next_action = Some(self.next_action);
            self.use_block = Some((target.support, true));
            self.use_face = Some(target.face);
            self.pursue(Objective::BuildHome, "Brain choice: work on monument");
            self.note(&format!(
                "Placing {} on the monument",
                target.item.trim_start_matches("minecraft:")
            ));
        }
        Ok(false)
    }

    /// Progressively builds the monument from legacy `camp_work` (self-dug
    /// hillside refuges only), enforcing the same structure guard as
    /// `execute_work_on_monument`.
    pub(super) fn build_portal(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let dimension = stream.current_dimension();
        let Some(anchor) = self.active_monument_anchor(dimension) else {
            return false;
        };
        let mats = CarriedMaterials::from_player(player);
        if !mats.has_any() {
            return false;
        }
        let own = self.own_placed_cells();
        let exempt = self.own_guard_exempt_cells(dimension);
        let (motif, plan) =
            build_plan_for_anchor(stream, collisions, anchor, !self.home_adopted_now(), true, &own);
        for (p, mat) in plan {
            let Some(item) = mats.for_material(mat) else {
                continue;
            };
            if !self.monument_cell_safe(stream, collisions, p, &own, &exempt) {
                continue;
            }
            if monument_stand_beside(stream, collisions, p, feet).is_none() {
                continue;
            }
            let action = if matches!(mat, Material::Torch) {
                format!("Lighting the {}", motif.label())
            } else {
                format!("Building the {}", motif.label())
            };
            self.note(&action);
            self.place_owned(stream, collisions, player, p, feet, item, now);
            return true;
        }
        false
    }
}
