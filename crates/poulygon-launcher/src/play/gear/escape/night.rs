//! Cover for a player with no weapon: dig in first at night, and by day do not
//! spend the light digging in again and again.
use super::super::{Gear, close, count, strategy::Objective, sword, terrain};
use super::cuts::{dry_cut, natural_surroundings, soft_clearable};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

/// How far to look for soft ground, and how long to spend walking to it.
const REACH: i32 = 10;
const WALK_LIMIT: Duration = Duration::from_secs(10);
/// A refuge within this many blocks is worth running to unarmed in the dark.
/// Runs of 36 blocks from the respawn point ended in death within half a minute.
const DASH_HOME: f32 = 14.;
/// Daylight dig-ins this close and this recent count as one spot.
const DAY_RADIUS: f32 = 16.;
const DAY_MEMORY: Duration = Duration::from_secs(300);

impl Gear {
    /// Dark, unarmed and without a refuge to run to. Nights spent walking
    /// like this lasted under a minute.
    fn bare_at_night(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
    ) -> bool {
        self.dark
            && count(player, sword) == 0
            && !self.in_closed_refuge
            && !self.ready_to_craft_weapon(player)
            && !(self.shelter.as_ref().is_some_and(|site| {
                let center = site.center();
                (feet[0] - center[0]).hypot(feet[2] - center[2]) <= DASH_HOME
                    && (feet[1] - center[1]).abs() <= DASH_HOME
            }) && self.can_secure_refuge(stream, collisions, player))
    }

    /// Dig in where the player stands, or walk to the nearest soft ground and
    /// dig in there. Returns true when this handled the tick.
    pub(in super::super) fn take_night_cover(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
    ) -> bool {
        self.bare_night = self.bare_at_night(stream, collisions, player, feet);
        self.wood_first = !self.dark
            && count(player, sword) == 0
            && !self.in_closed_refuge
            && !self.refuge_near(feet);
        if !self.bare_night {
            self.end_night_platform_hold(now, if self.dark { "armed_or_refuge" } else { "daylight" });
            self.night_spot = None;
            return false;
        }
        if self.hide.is_some() && self.nourish(stream, player, now, escaping) {
            return true;
        }
        if self.dig_in(stream, collisions, player, feet, now, true, true, escaping) {
            self.end_night_platform_hold(now, "dug_in");
            self.night_spot = None;
            return true;
        }
        if self.night_platform_hold(stream, collisions, player, feet, now, escaping) {
            return true;
        }
        if let Some((spot, since)) = self.night_spot {
            let arrived = (feet[0] - spot[0]).hypot(feet[2] - spot[2]) < 1.
                && (feet[1] - spot[1]).abs() < 1.2;
            let spent = now.saturating_sub(since);
            if spent >= WALK_LIMIT || (arrived && spent >= Duration::from_secs(4)) {
                self.avoid_spot(spot, now);
                self.night_spot = None;
            }
        }
        if self.night_spot.is_none() && now >= self.night_search {
            self.night_search = now + Duration::from_secs(2);
            self.night_spot = self
                .soft_ground(stream, collisions, feet, now)
                .map(|spot| (spot, now));
        }
        let Some((spot, _)) = self.night_spot else {
            let dig = self.dig_refusal.unwrap_or("other");
            let fail = self.night_ground_fail;
            let key = format!(
                "{}:{}/{}/{}/{}/{}/{}",
                dig, fail[0], fail[1], fail[2], fail[3], fail[4], fail[5]
            );
            let due = self
                .night_refusal_at
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(10));
            if due && self.night_refusal_key.as_deref() != Some(key.as_str()) {
                self.night_refusal_at = Some(now);
                self.night_refusal_key = Some(key.clone());
                let id = |p: [i32; 3]| {
                    terrain::identifier(stream, collisions, p)
                        .unwrap_or("unknown")
                        .to_owned()
                };
                let base = feet.map(|v| v.floor() as i32);
                let around = [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)].map(|(dx, dz)| {
                    [base[0] + dx, base[1], base[2] + dz]
                });
                self.events.push(serde_json::json!({
                    "kind": "night_dig_refused", "reason": dig,
                    "not_soft": fail[0], "not_open": fail[1], "spot_avoided": fail[2],
                    "no_dry_step": fail[3], "structure_guard": fail[4], "check_cap": fail[5],
                    "position": feet,
                    "under": id([base[0], base[1] - 1, base[2]]),
                    "around": around.iter().map(|p| id(*p)).collect::<Vec<_>>(),
                    "below_around": around.iter()
                        .map(|p| id([p[0], p[1] - 1, p[2]])).collect::<Vec<_>>(),
                }));
            }
            return false;
        };
        close(player);
        self.goal = Some(spot);
        self.pursue(
            Objective::Escape,
            "Looking for ground to dig in for the night",
        );
        self.note("Looking for ground to dig in for the night");
        true
    }

    pub(super) fn note_quiet_hide(&mut self, feet: [f32; 3], now: Duration) {
        self.quiet_hides
            .retain(|(_, at)| now.saturating_sub(*at) < DAY_MEMORY);
        if !self.dark {
            self.quiet_hides.push((feet, now));
        }
    }

    /// Whether a daylight dig-in may start. One that ended quietly nearby is
    /// repeated only for a hit or a mob at arm's length, and never twice: the
    /// same distant mob otherwise kept a hurt player underground all day.
    pub(super) fn may_dig_in_by_day(
        &self,
        feet: [f32; 3],
        now: Duration,
        _hostile_close: bool,
    ) -> bool {
        let recent = self
            .quiet_hides
            .iter()
            .filter(|(p, at)| {
                (p[0] - feet[0]).hypot(p[2] - feet[2]) <= DAY_RADIUS
                    && now.saturating_sub(*at) < DAY_MEMORY
            })
            .count();
        let hit = self
            .hurt_at
            .is_some_and(|t| now.saturating_sub(t) < Duration::from_secs(8));
        self.dark || recent == 0 || (recent == 1 && hit)
    }

    /// The nearest open standing cell whose next two steps down clear by hand.
    fn soft_ground(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<[f32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let soft =
            |p: [i32; 3]| terrain::identifier(stream, collisions, p).is_some_and(soft_clearable);
        let open = |p: [i32; 3]| {
            matches!(
                terrain::identifier(stream, collisions, p),
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                        | "minecraft:snow_layer"
                )
            )
        };
        // The structure check is wide, and beside a large build every cell
        // fails it, so only the nearest few candidates are tried.
        let checks = std::cell::Cell::new(0_u8);
        let fail = std::cell::Cell::new([0_u32; 6]);
        let unguarded = |p: [i32; 3]| {
            let n = checks.get().saturating_add(1);
            checks.set(n);
            if n > 32 {
                let mut f = fail.get(); f[5] += 1; fail.set(f);
                return false;
            }
            if natural_surroundings(stream, collisions, p) {
                true
            } else {
                let mut f = fail.get(); f[4] += 1; fail.set(f);
                false
            }
        };
        let mut cells: Vec<(i32, [i32; 3])> = (-REACH..=REACH)
            .flat_map(|x| {
                (-REACH..=REACH).flat_map(move |z| {
                    (-4..=4).map(move |y| {
                        (
                            x * x + z * z + 4 * y * y,
                            [base[0] + x, base[1] + y, base[2] + z],
                        )
                    })
                })
            })
            .collect();
        cells.sort_unstable();
        let found = cells
            .into_iter()
            .map(|(_, p)| p)
            .find(|&[x, y, z]| {
                if !soft([x, y - 1, z]) {
                    let mut f = fail.get(); f[0] += 1; fail.set(f);
                    return false;
                }
                if !open([x, y, z]) || !open([x, y + 1, z]) {
                    let mut f = fail.get(); f[1] += 1; fail.set(f);
                    return false;
                }
                if !self.may_dig_in_at([x as f32 + 0.5, y as f32, z as f32 + 0.5], now) {
                    let mut f = fail.get(); f[2] += 1; fail.set(f);
                    return false;
                }
                let mut dry = false;
                let step = [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(dx, dz)| {
                    let first = [x + dx, y - 1, z + dz];
                    if !open([first[0], y, first[2]]) || !soft(first)
                        || !soft([first[0], y - 2, first[2]]) || !dry_cut(&world, first)
                    {
                        return false;
                    }
                    dry = true;
                    unguarded(first)
                });
                if !dry {
                    let mut f = fail.get(); f[3] += 1; fail.set(f);
                }
                step
            })
            .map(|[x, y, z]| [x as f32 + 0.5, y as f32, z as f32 + 0.5]);
        self.night_ground_fail = fail.get();
        found
    }

    /// End a platform hold once, with one event and every field cleared.
    pub(in super::super) fn end_night_platform_hold(&mut self, now: Duration, reason: &str) {
        let Some((_, _, started)) = self.night_hold.take() else {
            return;
        };
        self.events.push(serde_json::json!({
            "kind": "night_platform_hold_ended",
            "seconds": now.saturating_sub(started).as_secs_f32(),
            "reason": reason,
        }));
        self.night_hold_until = None;
        self.night_hold_step = None;
        self.holding_now = false;
    }

    /// Detect a cut-off night spot from the last finished search and hold on
    /// the platform instead of pacing toward unreachable ground. Retreats,
    /// committed exits, crossings and swimming keep priority; the caller has
    /// already tried `dig_in` this tick.
    fn night_platform_hold(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
    ) -> bool {
        let near_hold = self.night_hold.filter(|(cell, _, _)| {
            (feet[0] - cell[0] as f32).hypot(feet[2] - cell[2] as f32) <= 6.
                && (feet[1] - cell[1] as f32).abs() <= 3.
        });
        if near_hold.is_none() && self.night_hold.is_some() {
            if let Some((cell, _, _)) = self.night_hold {
                self.end_night_platform_hold(now, "left_area");
                let _ = cell;
            }
        }
        let interrupted = escaping
            || self.night_hold_blocked
            || self.ledge_exit.is_some()
            || self.ledge_walk.is_some()
            || self.pit_swim.is_some()
            || self.pit_swim_exclude.is_some()
            || self.hurt_recently(now);
        let cut_off = if !self.dark || interrupted {
            None
        } else {
            self.night_spot.and_then(|(spot, _)| {
                let finished = self.finished_search?;
                let same = finished.goal.is_some_and(|goal| {
                    (goal[0] - spot[0]).hypot(goal[2] - spot[2]) < 1.5
                        && (goal[1] - spot[1]).abs() < 1.5
                });
                (same && finished.exhausted && finished.expanded < 180).then_some(finished)
            })
        };
        if let Some(finished) = cut_off {
            if self.night_hold.is_none()
                || self
                    .night_hold
                    .is_some_and(|(cell, _, _)| cell != finished.start)
            {
                self.avoid_spot(
                    self.night_spot.map(|(s, _)| s).unwrap_or(feet),
                    now,
                );
                self.night_hold = Some((finished.start, now, now));
                self.night_hold_until = Some(now + Duration::from_secs(20));
                self.night_hold_step = None;
                self.holding_now = true;
                self.events.push(serde_json::json!({
                    "kind": "night_platform_hold", "position": feet,
                    "dropped": self.night_spot.map(|(s, _)| s),
                    "expanded": finished.expanded,
                }));
            }
            self.night_spot = None;
            self.night_search = now + Duration::from_secs(20);
        }
        let Some((_, held_since, started)) = self.night_hold else {
            return false;
        };
        if interrupted {
            let reason = if self.hurt_recently(now) {
                "hurt"
            } else {
                "retreat_or_movement"
            };
            self.end_night_platform_hold(now, reason);
            return false;
        }
        if let Some((goal, at)) = self.night_hold_step {
            let reached = (feet[0] - goal[0]).hypot(feet[2] - goal[2]) < 0.3;
            if reached || now.saturating_sub(at) >= Duration::from_secs(3) {
                self.night_hold_step = None;
            } else {
                self.note("Holding on a cut-off platform");
                self.holding_now = true;
                self.goal = Some(goal);
                return true;
            }
        }
        if self.night_hold_until.is_some_and(|until| now >= until) {
            self.end_night_platform_hold(now, "retry");
            self.night_search = now;
            return false;
        }
        if held_since == now {
            self.night_hold_step = None;
        }
        if self.night_hold_step.is_none() {
            let base = feet.map(|v| v.floor() as i32);
            let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
            let solid = |x: i32, z: i32| {
                id([x, base[1] - 1, z]).is_some_and(|b| {
                    !matches!(b, "minecraft:air" | "minecraft:water" | "minecraft:flowing_water")
                })
            };
            let open = |x: i32, z: i32| {
                matches!(id([x, base[1], z]), Some("minecraft:air"))
                    && matches!(id([x, base[1] + 1, z]), Some("minecraft:air"))
            };
            let open_below = |x: i32, z: i32| {
                (1..=4).all(|dy| matches!(id([x, base[1] - dy, z]), Some("minecraft:air")))
            };
            let edge_distance = |x: i32, z: i32| {
                [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .iter()
                    .filter(|(dx, dz)| open_below(x + dx, z + dz))
                    .count()
            };
            let here_edge = edge_distance(base[0], base[2]);
            let step = if here_edge > 0 {
                [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .map(|(dx, dz)| (base[0] + dx, base[2] + dz))
                    .filter(|(x, z)| solid(*x, *z) && open(*x, *z))
                    .min_by_key(|(x, z)| edge_distance(*x, *z))
            } else {
                None
            };
            if let Some((x, z)) = step.filter(|(x, z)| edge_distance(*x, *z) < here_edge) {
                let goal = [x as f32 + 0.5, base[1] as f32, z as f32 + 0.5];
                self.night_hold_step = Some((goal, now));
                self.note("Holding on a cut-off platform");
                self.holding_now = true;
                self.goal = Some(goal);
                close(player);
                return true;
            }
            self.night_hold_step = None;
        }
        self.note("Holding on a cut-off platform");
        self.holding_now = true;
        self.goal = None;
        self.pursue(Objective::Escape, "Holding on a cut-off platform");
        true
    }
}
