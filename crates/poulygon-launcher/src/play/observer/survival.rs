//! Fight or retreat goals for automatic travel; shared melee admission owns each strike.
use sim::{Aabb, CollisionWorld, Vec3};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Survival {
    health: Option<f32>,
    hurt_revision: u64,
    initialized: bool,
    hurt_until: Duration,
    threat: Option<u64>,
    goal: Option<[f32; 3]>,
    engaging: bool,
    retreat_origin: Option<[f32; 3]>,
    /// The mob a walking trip is passing, so its distance wavering around the
    /// limit does not turn the trip back every tick.
    passing: Option<u64>,
    retreat_started: Option<Duration>,
    ignored_threats: Vec<(u64, Duration)>,
    threat_memory: Option<(u64, Duration)>,
    clear_since: Option<Duration>,
    progress: Option<([f32; 3], Duration)>,
    goal_at: Duration,
    /// Feet position and time since the feet last moved during a retreat;
    /// kept separate from `progress`, which the commitment path resets.
    retreat_still_feet: Option<[f32; 3]>,
    retreat_still_since: Option<Duration>,
    /// Closest the player has come to the current goal, and when that
    /// improved by half a block; unlike `progress` this is not reset by
    /// any small movement, so it detects pacing beside the same goal.
    best_goal_distance: f32,
    best_goal_at: Duration,
    /// The current goal is only a heading, not a checked landing.
    unchecked: bool,
    /// Area of repeated deaths; retreats lead out of it.
    pub avoid: Option<[f32; 3]>,
    engage_target: Option<u64>,
    engage_anchor: [f32; 3],
    engage_since: Duration,
}

pub struct Response {
    pub goal: [f32; 3],
    pub changed: bool,
    pub engage: Option<u64>,
    /// The driving threat shoots, so the flee path should serpentine.
    pub ranged: bool,
    /// Checked steps to walk at once. Planning the same way again left the
    /// player standing beside the mob for seconds. Empty when there are none.
    pub path: Vec<[f32; 3]>,
}

/// Longest the checked-exit search may take. It runs once per commitment.
const RETREAT_BUDGET: Duration = Duration::from_millis(25);
/// A player plugged into its own shaft answers only a mob this close.
const COVER_REACH: f32 = 3.5;

/// Threats in range at which the bot stops starting melee fights and
/// retreats or digs in instead.
const HORDE: usize = 3;

/// Neutral mobs and custom actors require additional evidence before retaliation is safe.
pub fn hostile(actor: &client_world::ActorSnapshot) -> bool {
    let protocol::ActorKind::Entity { identifier } = &actor.kind else {
        return false;
    };
    !actor.is_owned_or_tamed()
        && !actor.life().dead
        && matches!(
            identifier.as_ref(),
            "minecraft:zombie"
                | "minecraft:husk"
                | "minecraft:drowned"
                | "minecraft:skeleton"
                | "minecraft:stray"
                | "minecraft:wither_skeleton"
                | "minecraft:bogged"
                | "minecraft:creeper"
                | "minecraft:witch"
                | "minecraft:pillager"
                | "minecraft:vindicator"
                | "minecraft:evocation_illager"
                | "minecraft:ravager"
                | "minecraft:vex"
                | "minecraft:blaze"
                | "minecraft:phantom"
                | "minecraft:hoglin"
                | "minecraft:zoglin"
                | "minecraft:piglin_brute"
                | "minecraft:spider"
                | "minecraft:cave_spider"
                | "minecraft:zombie_villager"
                | "minecraft:zombie_villager_v2"
                | "minecraft:silverfish"
                | "minecraft:endermite"
                | "minecraft:slime"
                | "minecraft:magma_cube"
                | "minecraft:breeze"
                | "minecraft:creaking"
                | "minecraft:guardian"
                | "minecraft:elder_guardian"
                | "minecraft:warden"
                | "minecraft:ghast"
                | "minecraft:shulker"
        )
}

/// A shooter, or another mob, at least this far away does not stop a trip that
/// is walking.
const SHOOTER_KEEP_WALKING: f32 = 6.;
const MOB_KEEP_WALKING: f32 = 8.;
/// How much nearer a mob being passed must come, or how much farther a mob
/// being fled must be, before the answer changes.
const PASSING_MARGIN: f32 = 2.;

fn ranged(actor: &client_world::ActorSnapshot) -> bool {
    matches!(&actor.kind, protocol::ActorKind::Entity { identifier }
        if matches!(identifier.as_ref(), "minecraft:skeleton" | "minecraft:stray"
            | "minecraft:bogged" | "minecraft:pillager" | "minecraft:witch" | "minecraft:blaze"))
}

fn kind_is(actor: &client_world::ActorSnapshot, name: &str) -> bool {
    matches!(&actor.kind, protocol::ActorKind::Entity { identifier }
        if identifier.as_ref() == name)
}

pub(crate) fn exposed(
    world: &sim::PaletteWorld<'_>,
    feet: [f32; 3],
    actor: &client_world::ActorSnapshot,
) -> bool {
    let Some((min, max)) = actor.bounding_box() else {
        return false;
    };
    let eye = Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
    [0.5, 0.9].into_iter().any(|height| {
        let target = Vec3::new(
            f64::from((min[0] + max[0]) * 0.5),
            f64::from(min[1] + (max[1] - min[1]) * height),
            f64::from((min[2] + max[2]) * 0.5),
        );
        let delta = target - eye;
        let length = delta.length_squared().sqrt();
        length < 0.01
            || world
                .block_interaction_ray_current(eye, delta * (1. / length), length)
                .is_ok_and(|hit| hit.is_none())
    })
}

/// Whether a mob matters to the player where it stands: in sight, or hidden but
/// near its level, from where it can walk up. Mobs in the cave under the house
/// are neither, and kept the player fleeing by day.
pub(crate) fn can_threaten(
    world: &sim::PaletteWorld<'_>,
    feet: [f32; 3],
    actor: &client_world::ActorSnapshot,
) -> bool {
    /// Blocks up or down within which a hidden mob still counts.
    const SAME_LEVEL: f32 = 4.;
    (actor.position[1] - feet[1]).abs() < SAME_LEVEL || exposed(world, feet, actor)
}

/// Prefer a checked local exit before committing the navigator to a distant
/// heading. Returns the destination and the steps there, or no steps when
/// nothing walkable leads away.
fn retreat(
    stream: &chunk_pipeline::WorldStream,
    world: &sim::PaletteWorld<'_>,
    feet: [f32; 3],
    actor: &client_world::ActorSnapshot,
    avoid: Option<[f32; 3]>,
    floor: f32,
) -> ([f32; 3], Vec<[f32; 3]>) {
    let away = [feet[0] - actor.position[0], feet[2] - actor.position[2]];
    let length = away[0].hypot(away[1]);
    let direction = if length > 0.1 {
        [away[0] / length, away[1] / length]
    } else {
        [1., 0.]
    };
    let threats: Vec<_> = stream
        .authority()
        .remote_actors()
        .filter(|a| hostile(a) && a.position.iter().all(|v| v.is_finite()))
        .filter(|a| {
            (a.position[1] - feet[1]).abs() < 16.
                && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 32.
        })
        .filter(|a| exposed(world, feet, a))
        .collect();
    let safety = |point: [f32; 3]| {
        threats
            .iter()
            .map(|a| {
                let gap = (point[0] - a.position[0]).hypot(point[2] - a.position[2]);
                gap + if ranged(a) && !exposed(world, point, a) {
                    12.
                } else {
                    0.
                }
            })
            .min_by(f32::total_cmp)
            .unwrap_or(32.)
    };
    let clock = Instant::now();
    let initial_safety = safety(feet);
    let mut best = None;
    let mut seen = std::collections::HashSet::new();
    // Every landing reached, with the one before it.
    let mut trail: Vec<([f32; 3], usize, u32)> = vec![(feet, 0, 0)];
    let mut queue = std::collections::VecDeque::from([(0_usize, 0_u8, true, 0_u32)]);
    let nest_gap =
        |point: [f32; 3]| avoid.map_or(0., |nest| (point[0] - nest[0]).hypot(point[2] - nest[2]));
    let key = |p: [f32; 3]| {
        [
            p[0].floor() as i32,
            p[1].floor() as i32,
            p[2].floor() as i32,
        ]
    };
    seen.insert(key(feet));
    while let Some((index, steps, reversible, berry_cost)) = queue.pop_front() {
        let point = trail[index].0;
        let neighbors = [(1, 0), (-1, 0), (0, 1), (0, -1)].map(|(x, z)| {
            (
                (x, z),
                super::navigation::standing(
                    world,
                    point[0] + x as f32,
                    point[2] + z as f32,
                    point[1],
                ),
            )
        });
        if steps > 0 {
            let separation = (point[0] - actor.position[0]).hypot(point[2] - actor.position[2]);
            // Never score a retreat that descends below the floor the escape
            // began on: fleeing downhill herded the bot into the spawn-crater
            // mob pit again and again. `floor` is the height of the first
            // commitment, held for this whole retreat so a step-at-a-time
            // descent cannot ratchet the player down into the crater. The
            // same-height fallback heading below covers "no candidate".
            let descends_from_surface = point[1] < floor - 0.5;
            if separation >= length - 0.5 && !descends_from_surface {
                let clearance = safety(point);
                if clearance + 0.5 >= initial_safety {
                    // Prefer escaping upward into daylight and never herd the player down into caves/ravines.
                    let sky = stream
                        .solved_light_at([point[0], point[1] + 1.0, point[2]])
                        .map_or(0, |(_, s)| s);
                    let sky_bias = if sky == 15 {
                        10.
                    } else if sky < 12 {
                        -12.
                    } else {
                        0.
                    };
                    let climb_bonus = if feet[1] < 64.0 {
                        (point[1] - feet[1]).max(0.) * 8.
                    } else {
                        (point[1] - feet[1]).max(0.) * 2.
                    };
                    let cave_penalty = (62.0 - point[1]).max(0.) * 3.;
                    // Penalize actual >2-block drops without treating walls or tree trunks as cliffs.
                    let cliff_edge = neighbors.iter().any(|&((cx, cz), landing)| {
                        landing.is_none() && {
                            let nx = f64::from(point[0] + cx as f32);
                            let nz = f64::from(point[2] + cz as f32);
                            let py = f64::from(point[1]);
                            let probe = Aabb::new(
                                Vec3::new(nx - 0.1, py - 2.2, nz - 0.1),
                                Vec3::new(nx + 0.1, py + 1.5, nz + 0.1),
                            );
                            world
                                .collision_boxes(probe)
                                .is_ok_and(|q| q.value.is_empty())
                        }
                    });
                    let score = clearance - initial_safety
                        - berry_cost as f32 * 0.6
                        + f32::from(steps) * 0.85
                        + (nest_gap(point) - nest_gap(feet)) * 0.6
                        + sky_bias
                        + climb_bonus
                        - cave_penalty
                        - (feet[1] - point[1]).max(0.) * 8.
                        - if cliff_edge { 14. } else { 0. }
                        - if reversible { 0. } else { 12. };
                    if best.is_none_or(|(_, previous)| score > previous) {
                        best = Some((index, score));
                    }
                }
            }
        }
        if steps >= 12 || seen.len() >= 256 || clock.elapsed() >= RETREAT_BUDGET {
            if clock.elapsed() >= RETREAT_BUDGET {
                break;
            }
            continue;
        }
        for (_, next) in neighbors {
            let Some(next) = next else {
                continue;
            };
            // Never leap off a steep drop while fleeing (prevents fatal cliff/ravine falls).
            if point[1] - next[1] > 1.1 {
                continue;
            }
            if super::navigation::passage(world, point, next).is_none() {
                continue;
            }
            if seen.insert(key(next)) {
                let step_cost = super::navigation::berry_body_cost(world, next, point);
                trail.push((next, index, berry_cost + step_cost));
                queue.push_back((
                    trail.len() - 1,
                    steps + 1,
                    reversible && super::navigation::passage(world, next, point).is_some(),
                    berry_cost + step_cost,
                ));
            }
        }
    }
    if let Some((mut index, _)) = best {
        // Replan from this checked landing instead of projecting beyond verified terrain.
        let goal = trail[index].0;
        let mut path = Vec::new();
        while index != 0 {
            path.push(trail[index].0);
            index = trail[index].1;
        }
        path.reverse();
        (goal, path)
    } else {
        // No walkable exit: terrain recovery can cut along this heading.
        let heading = [
            feet[0] + direction[0] * super::navigation::RADIUS as f32,
            feet[1],
            feet[2] + direction[1] * super::navigation::RADIUS as f32,
        ];
        (heading, Vec::new())
    }
}

impl Survival {
    pub fn clear_engage(&mut self) {
        self.engaging = false;
        self.engage_target = None;
    }

    fn reset_goal_progress(&mut self, now: Duration) {
        self.best_goal_distance = f32::INFINITY;
        self.best_goal_at = now;
    }

    fn set_goal(&mut self, goal: Option<[f32; 3]>, now: Duration) {
        self.goal = goal;
        self.reset_goal_progress(now);
    }

    pub fn can_excavate(
        &self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        now: Duration,
        retaliation_target: Option<u64>,
    ) -> bool {
        now >= self.hurt_until
            && !stream.authority().remote_actors().any(|actor| {
                (hostile(actor) || retaliation_target == Some(actor.runtime_id))
                    && exposed(world, feet, actor)
                    && (actor.position[1] - feet[1]).abs() < 16.
                    && (actor.position[0] - feet[0]).hypot(actor.position[2] - feet[2])
                        < if ranged(actor) { 18. } else { 8. }
            })
    }

    pub fn update(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        feet: [f32; 3],
        health: Option<f32>,
        now: Duration,
        armed: bool,
        dark: bool,
        retaliation_target: Option<u64>,
        desperate: bool,
        covered: bool,
        walking_trip: bool,
    ) -> Option<Response> {
        let mut hurt = self.health.zip(health).is_some_and(|(old, new)| new < old);
        self.health = health;
        for event in stream.authority().combat_evidence() {
            if self.initialized && event.revision > self.hurt_revision {
                hurt |= event.runtime_id == stream.local_player_runtime_id()
                    && event.kind == client_world::ActorCombatKind::Hurt;
            }
            self.hurt_revision = self.hurt_revision.max(event.revision);
        }
        self.initialized = true;
        if hurt {
            self.hurt_until = now + Duration::from_secs(12);
            self.ignored_threats.clear();
            // Do not restart the retreat clock on damage: a skeleton that
            // shoots every few seconds kept resetting it, so the ranged
            // stalemate breaker never reached its threshold and the bot
            // retreated into the crater wall until it died. `retreat_started`
            // is set when a retreat is first committed and cleared when one
            // actually ends, so it measures the whole escape.
            tracing::warn!(
                ?health,
                armed,
                ?retaliation_target,
                "Observer took damage; assessing combat response"
            );
        }
        self.ignored_threats.retain(|(_, until)| *until > now);
        // A mob seen through the gap over the plug is no reason to climb out
        // and meet it, sword or not.
        let reached = |a: &client_world::ActorSnapshot| {
            (hostile(a) || retaliation_target == Some(a.runtime_id))
                && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < COVER_REACH
                && (a.position[1] - feet[1]).abs() < COVER_REACH
        };
        if covered && !stream.authority().remote_actors().any(reached) {
            self.threat = None;
            self.threat_memory = None;
            self.set_goal(None, now);
            self.engaging = false;
            self.engage_target = None;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        }
        let is_threat = |a: &client_world::ActorSnapshot| {
            if a.life().dead {
                return false;
            }
            if retaliation_target == Some(a.runtime_id) {
                return true;
            }
            if !hostile(a) {
                return false;
            }
            // Spiders are neutral in daylight unless they have already attacked us.
            if !dark
                && matches!(
                    &a.kind,
                    protocol::ActorKind::Entity { identifier }
                        if identifier.as_ref() == "minecraft:spider"
                )
                && stream
                    .solved_light_at([a.position[0], a.position[1] + 0.5, a.position[2]])
                    .is_some_and(|(_, sky)| sky >= 12)
            {
                return false;
            }
            true
        };
        let nearby_threats: Vec<_> = stream
            .authority()
            .remote_actors()
            .filter(|a| is_threat(a) && a.position.iter().all(|v| v.is_finite()))
            .filter(|a| {
                let y_limit = if ranged(a) || retaliation_target == Some(a.runtime_id) {
                    16.0
                } else {
                    5.0
                };
                (a.position[1] - feet[1]).abs() < y_limit
            })
            .filter(|actor| exposed(world, feet, actor))
            .map(|a| (a, (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])))
            .filter(|(a, d)| {
                // Ignore a previously unreachable threat while it stays well beyond melee danger.
                !self
                    .ignored_threats
                    .iter()
                    .any(|(id, _)| *id == a.runtime_id)
                    || *d < 6.0
            })
            .filter(|(a, d)| {
                // A latched threat keeps a wider exit radius than the entry
                // radius, so a mob wandering at the boundary cannot toggle
                // the retreat response (and the gear objective) every tick.
                let latched = self.threat == Some(a.runtime_id);
                let limit = if retaliation_target == Some(a.runtime_id) {
                    20.0
                } else if ranged(a) {
                    if now < self.hurt_until || latched {
                        20.0
                    } else {
                        14.0
                    }
                } else if self.retreat_origin.is_some() {
                    11.5
                } else if !armed || now < self.hurt_until || latched {
                    10.0
                } else {
                    9.0
                };
                // Ranged threats keep their existing latched limit above:
                // a wider one would hold a retreat from a skeleton that is
                // already beyond arrow danger and cannot be out-walked.
                *d < limit + if latched && !ranged(a) { 4.0 } else { 0.0 }
            })
            .collect();
        let close_count = nearby_threats.iter().filter(|(_, d)| *d < 7.5).count();
        let nearby_threat_count = nearby_threats.len();
        let outnumbered = nearby_threat_count >= HORDE;
        let creeper_close = nearby_threats.iter().any(|(a, d)| {
            *d < 8.0
                && matches!(
                    &a.kind,
                    protocol::ActorKind::Entity { identifier }
                        if identifier.as_ref() == "minecraft:creeper"
                )
        });
        let threat = nearby_threats.into_iter().min_by(|(a, da), (b, db)| {
            let score = |actor: &client_world::ActorSnapshot, distance: f32| {
                let mut s = distance;
                if retaliation_target == Some(actor.runtime_id) {
                    s *= 0.5;
                } else if self.threat == Some(actor.runtime_id) {
                    s *= 0.75;
                }
                s
            };
            score(a, *da).total_cmp(&score(b, *db))
        });
        // Remember the last threat for a short window. Without this, the
        // retreat ended after five clear seconds and work resumed toward
        // the same still-nearby mob, so escape and gathering flipped every
        // few seconds without either making progress.
        let mut remembered_only = false;
        let threat = match threat {
            Some(found) => {
                self.threat_memory = Some((found.0.runtime_id, now));
                Some(found)
            }
            None => self.threat_memory.and_then(|(id, seen)| {
                if now.saturating_sub(seen) >= Duration::from_secs(25) {
                    return None;
                }
                if self
                    .ignored_threats
                    .iter()
                    .any(|(ignored, _)| *ignored == id)
                {
                    return None;
                }
                let actor = stream
                    .authority()
                    .remote_actors()
                    .find(|a| a.runtime_id == id && is_threat(a))?;
                let distance = (actor.position[0] - feet[0]).hypot(actor.position[2] - feet[2]);
                if distance >= 18. || (actor.position[1] - feet[1]).abs() >= 16. {
                    return None;
                }
                remembered_only = true;
                Some((actor, distance))
            }),
        };
        let Some((actor, distance)) = threat else {
            // A fight clears the retreat origin, so without this the
            // first tick with no visible threat (a leaf wall, a turn)
            // dropped the whole escape and cleared the route; the mob
            // was visible again next tick and work/escape/defend
            // flipped every second without any of them progressing.
            // Hold the last response through a sustained clear window
            // whatever the previous response was.
            if self.retreat_origin.is_some() || self.threat.is_some() {
                let origin = self.retreat_origin.unwrap_or(feet);
                let clear_since = *self.clear_since.get_or_insert(now);
                let separation = (feet[0] - origin[0]).hypot(feet[2] - origin[2]);
                if now.saturating_sub(clear_since) < Duration::from_secs(5) || now < self.hurt_until
                {
                    if self.engaging {
                        if let (Some(id), Some(goal)) = (self.threat, self.goal) {
                            return Some(Response {
                                goal,
                                changed: false,
                                engage: Some(id),
                                ranged: false,
                                path: Vec::new(),
                            });
                        }
                    }
                    // Require sustained cover and no recent damage before resuming supplies.
                    let mut goal = self.goal?;
                    let reached = (goal[0] - feet[0]).hypot(goal[2] - feet[2]) < 3.0;
                    if reached {
                        let dx = goal[0] - origin[0];
                        let dz = goal[2] - origin[2];
                        let length = dx.hypot(dz).max(0.1);
                        goal = [
                            feet[0] + dx / length * super::navigation::RADIUS as f32,
                            feet[1],
                            feet[2] + dz / length * super::navigation::RADIUS as f32,
                        ];
                        self.set_goal(Some(goal), now);
                    }
                    return Some(Response {
                        goal,
                        changed: reached,
                        engage: None,
                        ranged: false,
                        path: Vec::new(),
                    });
                }
                tracing::info!(separation, "Observer completed sustained retreat");
            }
            self.threat = None;
            self.threat_memory = None;
            self.set_goal(None, now);
            self.engaging = false;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        };
        self.clear_since = None;
        let creeper = matches!(&actor.kind, protocol::ActorKind::Entity { identifier }
            if identifier.as_ref() == "minecraft:creeper");
        let is_retaliation = retaliation_target == Some(actor.runtime_id);
        let is_player_actor = matches!(actor.kind, protocol::ActorKind::Player { .. });
        let hp = health.unwrap_or(0.);
        // Unarmed shove: at high health, one close melee mob gets punched
        // for knockback separation instead of landing free hits on a
        // fleeing back. The health gate self-limits it: once hurt, the bot
        // disengages and runs, so it never trades fists to the death.
        // Cornered inside its dug shaft there is nowhere to run, so a
        // hidden bot shoves at any health instead of letting the follower
        // land free hits while bare hands mine stone at a tenth of a
        // zombie's walking speed.
        // A fight already under way keeps a wider exit radius than
        // the entry radius: a mob hovering at the boundary used to
        // toggle engage/retreat (and the gear objective) every tick.
        let engage_latched = self.engaging && self.engage_target == Some(actor.runtime_id);
        // The bare-handed shove started full-health fights against
        // zombies at spawn: fists need twenty hits while the zombie
        // needs seven, so the trade was lost again and again. Only
        // desperation (no way to dig or run) still starts one.
        // The shove also requires the mob on the same floor: a zombie
        // standing at the shaft mouth, two blocks above the hidden bot,
        // triggered it every few seconds, and each Defend tick pulled
        // the bot out of its dig to punch at air. Once the follower
        // drops to the shaft floor it is level and the shove applies.
        let unarmed_shove = !armed
            && !ranged(actor)
            && desperate
            && (actor.position[1] - feet[1]).abs() <= 1.0
            && distance < if engage_latched { 3.5 } else { 2.5 }
            && close_count <= 1
            // A barehanded shove cannot win against a camped horde. When more
            // than one hostile is in range, standing to punch one while the
            // rest close in only spent respawn health; keep digging or fleeing.
            && nearby_threat_count <= 1;
        // Facing a horde, a sword fight with the nearest mob holds the
        // bot in place while the rest close in: at night near the old
        // home four zombies, three creepers and a skeleton killed it
        // while it toggled between fighting one and fleeing.
        // A close shooter with no checked exit gives retreat only free hits.
        // Compute the exit once, and only for a mob that already passed the
        // other gates, so ordinary ticks do not pay for a path search.
        let nowhere_to_go = armed
            && ranged(actor)
            && !creeper
            && (!remembered_only || engage_latched)
            && !outnumbered
            && close_count <= 1
            && (actor.position[1] - feet[1]).abs() <= 1.5
            && distance < if engage_latched { 3.5 } else { 3.0 }
            && retreat(stream, world, feet, actor, self.avoid, feet[1])
                .1
                .iter()
                .map(|p| (p[0] - feet[0]).hypot(p[2] - feet[2]))
                .max_by(f32::total_cmp)
                .unwrap_or(0.)
                < 3.0;
        // A witch that has us at potion range punishes every step away with
        // another lingering potion. Inside four blocks, armed and not
        // outnumbered, closing and finishing it beats walking away at any
        // health; retreating only buys the witch free throws.
        let witch_close = armed
            && matches!(
                &actor.kind,
                protocol::ActorKind::Entity { identifier }
                    if identifier.as_ref() == "minecraft:witch"
            )
            && !outnumbered
            && !creeper_close
            && (!remembered_only || engage_latched)
            && close_count <= 1
            && (actor.position[1] - feet[1]).abs() <= 1.5
            && distance <= if engage_latched { 5. } else { 4. };
        if is_player_actor {
            if self.engaging || self.threat != Some(actor.runtime_id) {
                tracing::info!(
                    actor = actor.runtime_id,
                    kind = ?actor.kind,
                    distance,
                    "Observer refusing straight fight against player attacker; retreating instead"
                );
            }
            if self.engage_target == Some(actor.runtime_id) {
                self.engaging = false;
                self.engage_target = None;
            }
        }
        let can_engage = !is_player_actor
            && (armed || unarmed_shove || nowhere_to_go || witch_close)
            && !(walking_trip && !is_retaliation && distance >= SHOOTER_KEEP_WALKING)
            && !outnumbered
            && (!remembered_only || nowhere_to_go || witch_close)
            && !creeper
            && !creeper_close
            && close_count <= 2
            && if witch_close {
                true
            } else if unarmed_shove {
                true
            } else if ranged(actor) {
                nowhere_to_go
                    || (hp >= 12.
                        && close_count <= 1
                        && distance < if engage_latched { 14. } else { 11. })
            } else {
                // A lone melee mob is fought through a hit: dropping
                // the fight at eight health let a doorstep zombie
                // toggle engage/retreat on every landed blow, so the
                // sword never finished it.
                let hp_gate = if close_count <= 1 { 6. } else { 8. };
                hp >= hp_gate && distance < if engage_latched { 12.5 } else { 9.0 }
            };
        if can_engage {
            // A fight where neither side can land a hit (a trunk or a
            // leaf wall between the two) froze the bot mid-forest,
            // swinging at air for minutes. Twenty seconds without
            // moving is a blocked fight: break it off like a pocket
            // standoff and let work resume while the mob re-paths.
            if self.engage_target != Some(actor.runtime_id) {
                self.engage_target = Some(actor.runtime_id);
                self.engage_anchor = feet;
                self.engage_since = now;
            }
            if (feet[0] - self.engage_anchor[0]).hypot(feet[2] - self.engage_anchor[2]) > 0.8 {
                self.engage_anchor = feet;
                self.engage_since = now;
            }
            if now.saturating_sub(self.engage_since) > Duration::from_secs(20) {
                tracing::info!(
                    actor = actor.runtime_id,
                    kind = ?actor.kind,
                    distance,
                    "Observer breaking off a blocked fight with no contact"
                );
                self.ignored_threats
                    .push((actor.runtime_id, now + Duration::from_secs(10)));
                self.threat = None;
                self.threat_memory = None;
                self.engaging = false;
                self.engage_target = None;
                self.set_goal(None, now);
                self.clear_since = None;
                return None;
            }
            let changed = !self.engaging || self.threat != Some(actor.runtime_id);
            self.engaging = true;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.threat = Some(actor.runtime_id);
            self.set_goal(Some(actor.position), now);
            if changed {
                tracing::info!(
                    actor = actor.runtime_id,
                    kind = ?actor.kind,
                    distance,
                    retaliation = is_retaliation,
                    "Observer engaging threat with equipped weapon available"
                );
            }
            return Some(Response {
                goal: actor.position,
                changed,
                engage: self.threat,
                ranged: ranged(actor),
                path: Vec::new(),
            });
        }
        // A distant shooter cannot be out-walked in short legs: each retreat
        // kept the player inside arrow range and stopped the trip that was
        // leaving it. A zombie 15 blocks away held the player in circles the
        // same way. Let a trip that is already walking its route go on.
        // A drowned may hold a trident. Turning back at 10 blocks and walking on
        // at 12 kept the player inside its throwing range.
        let far_enough =
            if ranged(actor) || is_player_actor || kind_is(actor, "minecraft:drowned") {
                SHOOTER_KEEP_WALKING
            } else {
                MOB_KEEP_WALKING
            };
        // Live, a skeleton at 6 blocks flipped this answer several times a
        // second and the player stood still under its arrows. A zombie standing
        // beside the route turned it back at 10 blocks and let it go at 12 for
        // most of a minute, so the player walks on past a melee mob until it is
        // as near as a shooter may be. The route itself bends around mobs. A
        // hurt player follows the same rule: turning back held it in place at
        // four health, no farther from the zombie.
        let far_enough = if self.passing == Some(actor.runtime_id) {
            if far_enough > SHOOTER_KEEP_WALKING {
                SHOOTER_KEEP_WALKING
            } else {
                far_enough - PASSING_MARGIN
            }
        } else if self.retreat_origin.is_some() && far_enough < MOB_KEEP_WALKING {
            far_enough + PASSING_MARGIN
        } else {
            far_enough
        };
        if walking_trip && !creeper && distance >= far_enough {
            self.passing = Some(actor.runtime_id);
            if self.retreat_origin.is_some() || self.engaging {
                tracing::info!(
                    actor = actor.runtime_id,
                    kind = ?actor.kind,
                    distance,
                    "Observer keeps the trip walking past a distant threat"
                );
            }
            self.threat = None;
            self.threat_memory = None;
            self.set_goal(None, now);
            self.engaging = false;
            self.engage_target = None;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        }
        self.passing = None;
        // Pocket break: a lone melee mob camping the only exit at arm's
        // length, with no retreat progress for 45 seconds, is ignored for
        // ten seconds so the bot can sprint past it. It may land one hit;
        // the eternal standoff it replaces ends in death anyway.
        let pocketed = self
            .progress
            .is_some_and(|(_, at)| now.saturating_sub(at) >= Duration::from_secs(45));
        if pocketed && !ranged(actor) && !is_player_actor && !creeper && !self.engaging {
            tracing::info!(
                actor = actor.runtime_id,
                distance,
                "Observer breaking pocket standoff and sprinting past blocker"
            );
            self.ignored_threats
                .push((actor.runtime_id, now + Duration::from_secs(10)));
            self.threat = None;
            self.threat_memory = None;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        }
        // Break dead-end cave/corridor retreat loops: if we have been retreating for >= 15s
        // without taking any damage and the mob is stuck well outside strike range, ignore it
        // temporarily so terrain escape or normal gathering can resume.
        // Skeletons can shoot up to ~16 blocks, so only ignore ranged threats beyond 18m.
        // Creepers only endanger within fuse range, so a distant stationary
        // creeper also stalemates: fleeing it forever wedged the bot in a
        // crater niche while it never closed the distance.
        let stalemate_distance = if ranged(actor) {
            18.0
        } else if creeper {
            12.0
        } else {
            8.5
        };
        if !is_retaliation
            && (!creeper || distance >= 12.0)
            && (now >= self.hurt_until || (ranged(actor) && distance >= 12.0))
            && distance >= stalemate_distance
            && self
                .retreat_started
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(15))
        {
            tracing::info!(
                actor = actor.runtime_id,
                kind = ?actor.kind,
                distance,
                "Observer ignoring unreachable distant threat after retreat stalemate"
            );
            self.ignored_threats
                .push((actor.runtime_id, now + Duration::from_secs(45)));
            self.threat = None;
            self.threat_memory = None;
            self.set_goal(None, now);
            self.engaging = false;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        }
        let useful_goal = self.goal.is_some_and(|g| {
            let (dx, dz) = (g[0] - feet[0], g[2] - feet[2]);
            dx.hypot(dz) > 3.
                && dx * (feet[0] - actor.position[0]) + dz * (feet[2] - actor.position[2]) > 0.
        });
        if self
            .progress
            .is_none_or(|(p, _)| (p[0] - feet[0]).hypot(p[2] - feet[2]) > 0.8)
        {
            self.progress = Some((feet, now));
        }
        if self
            .retreat_still_feet
            .is_none_or(|p| (p[0] - feet[0]).hypot(p[2] - feet[2]) > 0.8)
        {
            self.retreat_still_feet = Some(feet);
            self.retreat_still_since = Some(now);
        }
        let stalled = self
            .progress
            .is_some_and(|(_, at)| now.saturating_sub(at) > Duration::from_secs(3));
        // A sustained retreat that has not moved the feet for five seconds
        // owns no terrain it can escape through. End it with a logged reason
        // and hand the tick back to the chosen executor; a retreat that is
        // making progress resets `progress` and is never cut here.
        if !self.engaging
            && self.retreat_origin.is_some()
            && self
                .retreat_still_since
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(5))
        {
            tracing::info!(
                actor = actor.runtime_id,
                kind = ?actor.kind,
                distance,
                "Observer retreat_no_progress; releasing movement to the executor"
            );
            self.ignored_threats
                .push((actor.runtime_id, now + Duration::from_secs(10)));
            self.threat = None;
            self.threat_memory = None;
            self.set_goal(None, now);
            self.engaging = false;
            self.retreat_origin = None;
            self.retreat_started = None;
            self.clear_since = None;
            self.progress = None;
            self.retreat_still_feet = None;
            self.retreat_still_since = None;
            return None;
        }
        // Hold one retreat commitment until it is reached: rebuilding the
        // goal every two seconds cleared the route each time, so the bot
        // shuffled in place within the mob's reach instead of sprinting
        // the full leg away. A new leg is chosen on arrival, after four
        // seconds standing still, or after eight without getting nearer.
        let goal_reached = self
            .goal
            .is_some_and(|g| (g[0] - feet[0]).hypot(g[2] - feet[2]) <= 3.);
        if let Some(goal) = self.goal {
            let distance = (goal[0] - feet[0]).hypot(goal[2] - feet[2]);
            if distance + 0.5 < self.best_goal_distance {
                self.best_goal_distance = distance;
                self.best_goal_at = now;
            }
        }
        let no_nearer = self
            .goal
            .is_some_and(|_| now.saturating_sub(self.best_goal_at) >= Duration::from_secs(8));
        let recompute = self.engaging
            || self.retreat_origin.is_none()
            || goal_reached
            || (stalled && now.saturating_sub(self.goal_at) >= Duration::from_secs(4))
            || (!useful_goal && now.saturating_sub(self.goal_at) >= Duration::from_secs(8))
            || no_nearer;
        let mut changed = self.engaging || self.retreat_origin.is_none();
        let mut path = Vec::new();
        // A heading chosen in mid-fall or against a wall is only a guess: look
        // again shortly, and switch only once there is something to walk on.
        let mut found = (recompute
            || (self.unchecked && now.saturating_sub(self.goal_at) >= Duration::from_millis(700)))
        .then(|| {
            let floor = self.retreat_origin.map_or(feet[1], |origin| origin[1]);
            retreat(stream, world, feet, actor, self.avoid, floor)
        });
        if !recompute && found.as_ref().is_some_and(|(_, steps)| steps.is_empty()) {
            self.goal_at = now;
            found = None;
        }
        if let Some((mut next_goal, steps)) = found {
            // Past the checked steps a stretched goal is only a heading too:
            // look again once they are walked.
            self.unchecked =
                (next_goal[0] - feet[0]).hypot(next_goal[2] - feet[2]) <= 3. || steps.is_empty();
            path = steps;
            // A checked exit only a step or two away is reached at once
            // and replaced, so the bot shuffles within strike range.
            // Stretch a too-close goal into a full leg directly away
            // from the attacker; the navigator's partial routes and
            // dig moves work toward that heading as far as terrain allows.
            if (next_goal[0] - feet[0]).hypot(next_goal[2] - feet[2]) <= 3. {
                let away = [feet[0] - actor.position[0], feet[2] - actor.position[2]];
                let length = away[0].hypot(away[1]);
                if length > 0.1 {
                    next_goal = [
                        feet[0] + away[0] / length * 12.,
                        feet[1],
                        feet[2] + away[1] / length * 12.,
                    ];
                }
            }
            let moved = !path.is_empty()
                || self.goal.is_none_or(|old| {
                    (old[0] - next_goal[0]).hypot(old[2] - next_goal[2]) > 0.5
                        || (old[1] - next_goal[1]).abs() > 0.5
                });
            self.set_goal(Some(next_goal), now);
            self.goal_at = now;
            self.retreat_origin.get_or_insert(feet);
            self.retreat_started.get_or_insert(now);
            if changed || moved {
                changed = true;
                self.progress = Some((feet, now));
                tracing::info!(actor = actor.runtime_id, kind = ?actor.kind, distance, armed,
                    goal = ?self.goal, steps = path.len(), ranged = ranged(actor), stalled, "Observer committing to sustained retreat");
            }
        }
        self.engaging = false;
        self.threat = Some(actor.runtime_id);
        Some(Response {
            goal: self.goal?,
            changed,
            engage: None,
            ranged: ranged(actor),
            path,
        })
    }
}
