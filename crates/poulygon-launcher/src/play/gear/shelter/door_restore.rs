//! Hangs a carried door back on the refuge mouth by day, from a spot where
//! the top face under the mouth is in reach and in view.
use super::super::repair::player_intersects_cell;
use super::super::{INTERACTION_DISTANCE, close};
use super::{Gear, Shelter, equip, navigation, terrain};
use crate::play::observer::pathfind::SkillOutcome;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::collections::{HashSet, VecDeque};
use std::time::Duration;

const WALK_LIMIT: Duration = Duration::from_secs(20);
const PLACE_LIMIT: Duration = Duration::from_secs(6);
const RETRY_SPACING: Duration = Duration::from_secs(20);
const FAILED_STANCE_MEMORY: Duration = Duration::from_secs(120);
/// An attempt left alone this long by other work starts over.
const STALE_AFTER: Duration = Duration::from_secs(5);
/// Keeps a chosen stance clear of the reach limit when the player stops off center.
const STANCE_REACH_MARGIN: f32 = 0.3;
const WALKING: &str = "Walking to the doorway to place our home door";

#[derive(Default)]
pub(in crate::play::gear) struct DoorRestore {
    attempt: Option<Attempt>,
    retry_after: Duration,
    failed: Vec<([i32; 3], Duration)>,
}

struct Attempt {
    mouth: [i32; 3],
    stand: [f32; 3],
    /// Whether the stance lies on the neck axis, so the door hangs across it.
    aligned: bool,
    started: Duration,
    ticked: Duration,
    placing_since: Option<Duration>,
    placing: bool,
    requested: bool,
}

fn cell_of(p: [f32; 3]) -> [i32; 3] {
    [p[0], p[1] + 0.05, p[2]].map(|v| v.floor() as i32)
}

fn center_of(c: [i32; 3]) -> [f32; 3] {
    [c[0] as f32 + 0.5, c[1] as f32, c[2] as f32 + 0.5]
}

fn up(c: [i32; 3], by: i32) -> [i32; 3] {
    [c[0], c[1] + by, c[2]]
}

/// The same reach and ray test `drive.rs` applies before it sends the use.
fn sees_door_floor(world: &sim::PaletteWorld<'_>, at: [f32; 3], mouth: [i32; 3], reach: f32) -> bool {
    if player_intersects_cell(at, mouth) || player_intersects_cell(at, up(mouth, 1)) {
        return false;
    }
    let floor = up(mouth, -1);
    let aim = terrain::face_center(floor, 1);
    let eye = sim::Vec3::new(at[0].into(), f64::from(at[1]) + 1.62, at[2].into());
    let delta = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into()) - eye;
    let dist = delta.length_squared().sqrt();
    dist > 0.01
        && dist <= f64::from(reach)
        && world
            .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
            .ok()
            .flatten()
            .is_some_and(|hit| hit.block_pos == floor && hit.face == 1)
}

impl Shelter {
    /// A placed door faces the way the player looks, so look along the neck.
    fn faces_along_neck(&self, at: [f32; 3]) -> bool {
        let mid = center_of(self.mouth);
        let (dx, dz) = (at[0] - mid[0], at[2] - mid[2]);
        let [ix, iz] = self.inward.map(|v| v as f32);
        let along = (dx * ix + dz * iz).abs();
        let aside = (dz * ix - dx * iz).abs();
        along >= aside + 0.25
    }

    /// Floor cells a player inside a sealed room can walk to. `None` when the
    /// walk reaches the mouth or the start cell can't be read.
    fn sealed_side(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<HashSet<[i32; 3]>> {
        let start = cell_of(feet);
        if !self.cavity.contains(&start)
            || self.local_coords(start).0 < 2
            || !self.intact_shell(stream, collisions)
        {
            return None;
        }
        let blocked = |c: [i32; 3]| {
            terrain::identifier(stream, collisions, c).is_none_or(|id| {
                terrain::shelter_shell_solid(id)
                    || (terrain::is_constructed(id)
                        && !super::door(id)
                        && !id.ends_with("_carpet")
                        && !id.ends_with("_sign")
                        && !id.ends_with("_trapdoor"))
            })
        };
        let open = |c: [i32; 3]| !blocked(c) && !blocked(up(c, 1));
        let standable = |c: [i32; 3]| open(c) && blocked(up(c, -1));
        if !standable(start) {
            return None;
        }
        let mut seen = HashSet::from([start]);
        let mut queue = VecDeque::from([start]);
        while let Some(cur) = queue.pop_front() {
            if cur == self.mouth || seen.len() >= 400 {
                return None;
            }
            for [dx, dz] in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                let side = [cur[0] + dx, cur[1], cur[2] + dz];
                let next = if open(side) {
                    if standable(side) { side } else { up(side, -1) }
                } else if !blocked(up(cur, 2)) {
                    up(side, 1)
                } else {
                    continue;
                };
                if standable(next) && seen.insert(next) {
                    queue.push_back(next);
                }
            }
        }
        Some(seen)
    }

    fn door_stance(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        failed: &[([i32; 3], Duration)],
    ) -> Option<[f32; 3]> {
        let sealed = self.sealed_side(stream, collisions, feet);
        let mut best: Option<([f32; 3], f32)> = None;
        for depth in -3..=3 {
            for across in -3..=3 {
                if depth == 0 && across == 0 {
                    continue;
                }
                let base = center_of(self.cell(depth, 0, across));
                for lift in [0., -1.] {
                    let Some(stand) =
                        navigation::standing_with_drop(world, base[0], base[2], base[1] + lift, 1.)
                    else {
                        continue;
                    };
                    let cell = cell_of(stand);
                    if (stand[1] - base[1]).abs() > 1.1
                        || failed.iter().any(|(c, _)| *c == cell)
                        || sealed.as_ref().is_some_and(|side| !side.contains(&cell))
                    {
                        continue;
                    }
                    let cost = (stand[0] - feet[0]).hypot(stand[2] - feet[2])
                        + (stand[1] - feet[1]).abs() * 1.25
                        + if across == 0 { 0. } else { 20. };
                    if best.is_some_and(|(_, b)| cost >= b) {
                        continue;
                    }
                    if sees_door_floor(
                        world,
                        stand,
                        self.mouth,
                        INTERACTION_DISTANCE - STANCE_REACH_MARGIN,
                    ) {
                        best = Some((stand, cost));
                    }
                }
            }
        }
        best.map(|(stand, _)| stand)
    }
}

impl Gear {
    fn door_restore_event(
        &mut self,
        reason: &str,
        mouth: [i32; 3],
        stand: Option<[f32; 3]>,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.home_bed_diagnostic(
            "home_door_restore",
            serde_json::Value::Null,
            serde_json::json!({"mouth": mouth, "stand": stand}),
            reason,
            Some(feet),
            now,
        );
    }

    fn end_door_restore(
        &mut self,
        reason: &str,
        mouth: [i32; 3],
        stand: Option<[f32; 3]>,
        feet: [f32; 3],
        now: Duration,
    ) {
        let state = &mut self.survival.door_restore;
        state.attempt = None;
        state.retry_after = now + RETRY_SPACING;
        if let Some(stand) = stand {
            state.failed.push((cell_of(stand), now + FAILED_STANCE_MEMORY));
            self.clear_pathfind_flags();
            self.goal = None;
            self.mine = None;
            self.mine_exact = false;
            self.use_block = None;
            self.use_face = None;
        }
        self.door_restore_event(reason, mouth, stand, feet, now);
    }

    /// Records that the door asked for by the last attempt is really there.
    pub(super) fn confirm_door_restore(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        let Some(attempt) = self.survival.door_restore.attempt.as_ref() else {
            return;
        };
        let (mouth, stand, requested) = (attempt.mouth, attempt.stand, attempt.requested);
        let hung = self.shelter.as_ref().is_some_and(|site| {
            site.mouth == mouth
                && site.dimension == stream.current_dimension()
                && site.has_door(stream, collisions)
        });
        if hung {
            self.survival.door_restore.attempt = None;
            if requested {
                self.survival.door_restore.failed.clear();
                self.door_restore_event("door_confirmed", mouth, Some(stand), feet, now);
            }
        }
    }

    /// Returns true while this call holds the tick.
    pub(super) fn restore_door_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        slot: u8,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if now < self.survival.door_restore.retry_after {
            return false;
        }
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let mouth = site.mouth;
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let visible = sees_door_floor(&world, feet, mouth, INTERACTION_DISTANCE);
        let aligned_here = site.faces_along_neck(feet);
        // Stopping mid-jump dropped the walk before the player had landed.
        let grounded = navigation::standing_with_drop(&world, feet[0], feet[2], feet[1], 0.2)
            .is_some_and(|ground| (ground[1] - feet[1]).abs() <= 0.1);

        let state = &mut self.survival.door_restore;
        state.failed.retain(|(_, until)| now < *until);
        let current = state.attempt.take().filter(|a| {
            a.mouth == mouth && now.saturating_sub(a.ticked) <= STALE_AFTER
        });
        let fresh = current.is_none();
        let mut attempt = match current {
            Some(attempt) => attempt,
            None => {
                let here = visible
                    && grounded
                    && !state.failed.iter().any(|(c, _)| *c == cell_of(feet));
                let chosen = if here && aligned_here {
                    Some(feet)
                } else {
                    site.door_stance(stream, collisions, &world, feet, &state.failed)
                        .or(here.then_some(feet))
                };
                let Some(stand) = chosen else {
                    self.end_door_restore("no_visible_stance", mouth, None, feet, now);
                    return false;
                };
                Attempt {
                    mouth,
                    stand,
                    aligned: site.faces_along_neck(stand),
                    started: now,
                    ticked: now,
                    placing_since: None,
                    placing: false,
                    requested: false,
                }
            }
        };
        attempt.ticked = now;
        let stand = attempt.stand;
        let gap = (feet[0] - stand[0]).hypot(feet[2] - stand[2]);
        let dy = (feet[1] - stand[1]).abs();
        let at_stance = gap <= 0.35 && dy <= 0.35;
        let place = visible
            && (attempt.placing
                || at_stance
                || (grounded && (aligned_here || !attempt.aligned)));

        let expired = match attempt.placing_since {
            Some(since) if now.saturating_sub(since) >= PLACE_LIMIT => Some("door_not_confirmed"),
            None if !place && now.saturating_sub(attempt.started) >= WALK_LIMIT => {
                Some("stance_timeout")
            }
            _ => None,
        };
        if let Some(reason) = expired {
            self.end_door_restore(reason, mouth, Some(stand), feet, now);
            return false;
        }

        attempt.placing = place;
        if place {
            attempt.placing_since.get_or_insert(now);
            self.clear_pathfind_flags();
            self.goal = None;
            if equip(player, slot, stream.local_player_runtime_id()) {
                close(player);
                self.use_block = Some((up(mouth, -1), true));
                self.use_face = Some(1);
                if !attempt.requested {
                    attempt.requested = true;
                    self.home_bed_diagnostic(
                        "home_door_replaced",
                        serde_json::Value::Null,
                        serde_json::json!({"mouth": mouth, "stand": stand}),
                        "daylight_home_restore",
                        Some(feet),
                        now,
                    );
                }
                self.note("Replacing our home door by day");
            }
            self.survival.door_restore.attempt = Some(attempt);
            return true;
        }

        if fresh {
            self.clear_pathfind_flags();
            self.door_restore_event("walking_to_stance", mouth, Some(stand), feet, now);
        }
        self.pathfind.start_go_to(stand, 0.25, now);
        let outcome = self.tick_pathfind_drive(stream, collisions, player, feet, now, WALKING);
        if gap <= 0.85 && dy <= 0.5 {
            self.goal = Some(stand);
            self.pathfind_close = true;
        } else if matches!(
            outcome,
            SkillOutcome::Failed { .. } | SkillOutcome::Succeeded { .. }
        ) {
            self.end_door_restore("stance_unreachable", mouth, Some(stand), feet, now);
            return false;
        }
        self.note(WALKING);
        self.survival.door_restore.attempt = Some(attempt);
        true
    }
}
