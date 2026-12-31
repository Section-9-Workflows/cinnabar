//! Emergency dig-in, stuck-pocket breakout, and flooded-cave breakout.
use super::super::{Gear, close, count, select_tool, sword, terrain};
use super::cuts::{clearable, dry_cut, natural_surroundings, soft_clearable};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use sim::CollisionWorld;
use std::time::Duration;

/// Clearable cover too thin to hide the block below it from the mining ray.
fn thin_cover(id: &str) -> bool {
    matches!(
        id,
        "minecraft:vine" | "minecraft:leaf_litter" | "minecraft:snow_layer"
    )
}

/// Mining order for a head-height and feet-height pair. A full block at head
/// height hides the one below it from the mining ray, so it goes first. This
/// only orders the pair; callers still decide what may be mined.
fn front_order(head_id: Option<&str>, head: [i32; 3], feet: [i32; 3]) -> [[i32; 3]; 2] {
    if head_id.is_some_and(thin_cover) {
        [feet, head]
    } else {
        [head, feet]
    }
}

/// Hunger below the 90% regeneration band with no edible food carried: the
/// band where cover cannot heal the player but critical-hunger release is
/// still out of reach, so an otherwise quiet hold would never end.
fn sub_regen_foodless(player: &PlayerState) -> bool {
    player.facts.hunger().is_some_and(|h| {
        u32::from(h.current()) * 10 < u32::from(h.maximum()).max(1) * 9
    }) && count(player, super::super::health::edible_food) == 0
}

/// Whether opening this cell would let in lava, or water too with `water`.
pub(super) fn beside_fluid(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
    water: bool,
) -> bool {
    [[1, 0, 0], [-1, 0, 0], [0, 1, 0], [0, 0, 1], [0, 0, -1]]
        .iter()
        .any(|d| {
            match terrain::identifier(stream, collisions, [p[0] + d[0], p[1] + d[1], p[2] + d[2]]) {
                Some("minecraft:lava" | "minecraft:flowing_lava") => true,
                Some("minecraft:water" | "minecraft:flowing_water") => water,
                _ => false,
            }
        })
}

/// Status while the dig-in is still on its way down to the shaft floor.
const DIGGING_IN: &str = "Digging in below the mob swarm";

/// Status while waiting on the shaft floor with nothing left to dig.
pub(in super::super) const HIDING: &str = "Hiding in a dug shaft until the threat passes";

/// Longest a sealed hide keeps the bot still, so no stuck hide state can hold
/// it for good. Longer than a night or an ordinary thunderstorm.
const COVER_HOLD_LIMIT: Duration = Duration::from_secs(1200);

/// Longest a hide stays sealed for a hostile waiting at the surface in
/// daylight. After this the shaft ends on today's quiet timer anyway, so a
/// live mob above can never pin the player underground forever.
const SURFACE_HOLD_LIMIT: Duration = Duration::from_secs(240);

/// A covered tunnel away from a mob that outlasted a surface hold.
#[derive(Clone)]
pub(crate) struct BurrowAway {
    pub started: Duration,
    pub origin: [f32; 3],
    pub mob: u64,
    pub distance_taken: f32,
    pub goal: [f32; 3],
    pub last_cell: [i32; 3],
    pub came_from: Option<[i32; 3]>,
    pub heading: Option<([i32; 3], i32, i32)>,
    pub cells: u8,
}

impl Gear {
    /// Remember, for this client session only, the uuid of a player that
    /// retaliation armed against or that the death reason names. Ordinary
    /// players are never treated as hostile; these are just attackers to
    /// avoid by leaving the sealed shaft as a decoy.
    pub(in crate::play) fn remember_attackers(
        &mut self,
        stream: &WorldStream,
        retaliation_target: Option<u64>,
        death_reason: &str,
    ) {
        if let Some(id) = retaliation_target {
            if let Some(uuid) = stream.authority().actor(id).and_then(|a| match &a.kind {
                protocol::ActorKind::Player { uuid, .. } => Some(*uuid),
                _ => None,
            }) {
                if !self.hostile_players.contains(&uuid) {
                    self.hostile_players.push(uuid);
                }
            }
        }
        if !death_reason.is_empty() {
            for actor in stream.authority().remote_actors() {
                let (uuid, username) = match &actor.kind {
                    protocol::ActorKind::Player { uuid, username } => (*uuid, username.as_ref()),
                    _ => continue,
                };
                if username.is_empty() || self.hostile_players.contains(&uuid) {
                    continue;
                }
                if death_reason
                    .strip_suffix(username)
                    .is_some_and(|prefix| prefix.ends_with(" by "))
                    && !self.hostile_players.contains(&uuid)
                {
                    self.hostile_players.push(uuid);
                }
            }
        }
    }

    /// Nearest live remote player within `max_dist` blocks horizontally.
    pub(in super::super) fn nearest_remote_player(
        &self,
        stream: &WorldStream,
        feet: [f32; 3],
        max_dist: f32,
    ) -> Option<(u64, String, f32, [f32; 3], [u8; 16])> {
        let local_id = stream.local_player_runtime_id();
        stream
            .authority()
            .remote_actors()
            .filter(|a| {
                a.runtime_id != local_id
                    && !a.life().dead
                    && !a.is_owned_or_tamed()
                    && a.position.iter().all(|v| v.is_finite())
            })
            .filter_map(|a| {
                let (uuid, username) = match &a.kind {
                    protocol::ActorKind::Player { uuid, username } => (*uuid, username.as_ref()),
                    _ => return None,
                };
                let d = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
                (d <= max_dist).then(|| {
                    let name = if username.is_empty() {
                        format!("player_{}", a.runtime_id)
                    } else {
                        username.to_owned()
                    };
                    (a.runtime_id, name, d, a.position, uuid)
                })
            })
            .min_by(|a, b| a.2.total_cmp(&b.2))
    }

    /// Nearest known remote player attacker within `max_dist` blocks horizontally,
    /// checking both session-remembered attackers (`hostile_players`) and live
    /// `kind == "player"` entries in `menu_state.threats`.
    pub(in super::super) fn player_attacker_within(
        &self,
        stream: &WorldStream,
        feet: [f32; 3],
        max_dist: f32,
    ) -> Option<(u64, String, f32, [f32; 3])> {
        let local_id = stream.local_player_runtime_id();
        let threat_player_names: Vec<&str> = self
            .menu_state
            .threats
            .iter()
            .filter(|t| t["kind"].as_str() == Some("player"))
            .filter_map(|t| t["name"].as_str())
            .collect();
        let threat_player_ids: Vec<u64> = self
            .menu_state
            .threats
            .iter()
            .filter(|t| t["kind"].as_str() == Some("player"))
            .filter_map(|t| t["runtime_id"].as_u64())
            .collect();
        if self.hostile_players.is_empty()
            && threat_player_names.is_empty()
            && threat_player_ids.is_empty()
        {
            return None;
        }
        stream
            .authority()
            .remote_actors()
            .filter(|a| {
                a.runtime_id != local_id
                    && !a.life().dead
                    && !a.is_owned_or_tamed()
                    && a.position.iter().all(|v| v.is_finite())
            })
            .filter_map(|a| {
                let (uuid, username) = match &a.kind {
                    protocol::ActorKind::Player { uuid, username } => (*uuid, username.as_ref()),
                    _ => return None,
                };
                let known = self.hostile_players.contains(&uuid)
                    || threat_player_ids.contains(&a.runtime_id)
                    || (!username.is_empty() && threat_player_names.contains(&username));
                if !known {
                    return None;
                }
                let d = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
                (d <= max_dist).then(|| {
                    let name = if username.is_empty() {
                        format!("player_{}", a.runtime_id)
                    } else {
                        username.to_owned()
                    };
                    (a.runtime_id, name, d, a.position)
                })
            })
            .min_by(|a, b| a.2.total_cmp(&b.2))
    }

    /// A remembered attacker currently close enough to the covered shaft
    /// that leaving it would hand them a defenceless player.
    fn decoy_near(&self, stream: &WorldStream, feet: [f32; 3]) -> Option<(u64, String, f32, [f32; 3])> {
        self.player_attacker_within(stream, feet, 16.)
    }

    /// Shared decoy-burrow launcher reused by both `dig_in` (`start_decoy_burrow`)
    /// and sealed field pockets (`tick_dig_down_pocket`). Burrows 4 to 8 blocks
    /// sideways away from the attacker through natural blocks only, plugging
    /// the seam behind the player and leaving the first shaft as a decoy.
    pub(in super::super) fn start_decoy_burrow_for(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        trigger: &str,
        actor: u64,
        actor_name: &str,
        distance: f32,
        actor_pos: [f32; 3],
        bypass_cooldown: bool,
    ) -> bool {
        if self.hide.is_none()
            || !self.hide_sealed
            || self.burrow_away.is_some()
            || self.decoy_active
        {
            return false;
        }
        if !bypass_cooldown
            && self
                .decoy_last_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(60))
        {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
        let has_heading = [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
            self.usable_burrow_heading(stream, collisions, base, dx, dz, None, no_pickaxe)
        });
        if !has_heading {
            return false;
        }
        let dx = actor_pos[0] - feet[0];
        let dz = actor_pos[2] - feet[2];
        let horiz = dx.hypot(dz);
        let goal = if horiz > 0.01 {
            [
                feet[0] - dx * 8. / horiz,
                feet[1],
                feet[2] - dz * 8. / horiz,
            ]
        } else {
            self.burrow_goal(stream, feet)
        };
        self.burrow_away = Some(BurrowAway {
            started: now,
            origin: feet,
            mob: actor,
            distance_taken: distance,
            goal,
            last_cell: base,
            came_from: None,
            heading: None,
            cells: 0,
        });
        self.burrow_camped = false;
        self.decoy_active = true;
        self.decoy_last_at = Some(now);
        self.burrow_clear_since = None;
        self.events.push(serde_json::json!({
            "kind": "decoy_burrow_started",
            "trigger": trigger,
            "actor": actor_name,
            "runtime_id": actor,
            "distance": distance,
            "origin": feet,
            "goal": goal,
            "position": feet,
            "seconds": now.as_secs(),
        }));
        self.events.push(serde_json::json!({
            "kind": "decoy_left",
            "trigger": trigger,
            "actor": actor_name,
            "runtime_id": actor,
            "position": feet,
            "distance": distance,
            "goal": goal,
            "seconds": now.as_secs(),
        }));
        tracing::info!(
            trigger,
            actor = %actor_name,
            runtime_id = actor,
            distance,
            origin = ?feet,
            goal = ?goal,
            "Started sideways decoy burrow away from player attacker"
        );
        true
    }

    /// Leave the sealed shaft as a decoy when a remembered attacker comes
    /// close. Reuses the burrow's cut checks and the seam plug behind each
    /// step; the one use per approach is spaced by a minute.
    fn start_decoy_burrow(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some((actor, actor_name, distance, actor_pos)) = self.decoy_near(stream, feet) else {
            return false;
        };
        self.start_decoy_burrow_for(
            stream,
            collisions,
            player,
            feet,
            now,
            "player_attacker_within_16m",
            actor,
            &actor_name,
            distance,
            actor_pos,
            false,
        )
    }

    /// Nearest live hostile waiting near the shaft mouth on the surface.
    ///
    /// Tracked actors are checked without any line of sight, because the
    /// plug hides the mob from the survival observer's `covered` rule. A
    /// candidate is within `SURFACE_REACH` horizontally, is not deep below
    /// the buried player, and stands where the sky is bright enough to be
    /// open air rather than a cave. Spiders are neutral in daylight and are
    /// skipped there, matching the survival observer's exception.
    fn surface_hold_threat(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        dark: bool,
        hp: f32,
        trail_cells: &[[i32; 3]],
    ) -> Option<(u64, String, f32, bool)> {
        const SURFACE_REACH: f32 = 16.;
        let base = feet.map(|v| v.floor() as i32);
        let view_cells: Vec<[i32; 3]> = trail_cells
            .iter()
            .copied()
            .chain([base, [base[0], base[1] + 1, base[2]]])
            .collect();
        // Present limits: a surface threat is within 16 horizontally and
        // from 2 below to 16 above the player; a close one within 8/8 needs
        // no sky light. A wounded player also counts a ranged mob at 24.
        let ranged_reach = if hp <= 0.35 { 24. } else { SURFACE_REACH };
        stream
            .authority()
            .remote_actors()
            .filter(|a| crate::play::observer::hostile(a))
            .filter(|a| a.position.iter().all(|v| v.is_finite()))
            .filter(|a| {
                let horizontal = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
                let ranged = hp <= 0.35
                    && matches!(
                        &a.kind,
                        protocol::ActorKind::Entity { identifier }
                            if matches!(identifier.as_ref(),
                                "minecraft:skeleton" | "minecraft:stray" | "minecraft:bogged"
                                    | "minecraft:pillager" | "minecraft:witch" | "minecraft:blaze")
                    );
                horizontal <= if ranged { ranged_reach } else { SURFACE_REACH }
                    && a.position[1] >= feet[1] - 2.
                    && a.position[1] - feet[1] < 16.
            })
            .filter(|a| {
                if !dark
                    && matches!(
                        &a.kind,
                        protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref() == "minecraft:spider"
                    )
                {
                    return false;
                }
                let horizontal = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
                let light = stream
                    .solved_light_at([a.position[0], a.position[1] + 0.5, a.position[2]]);
                let creeper = matches!(
                    &a.kind,
                    protocol::ActorKind::Entity { identifier }
                        if identifier.as_ref() == "minecraft:creeper"
                );
                // Test enclosure first: a rock-bound mob cannot hold the
                // player even when it is close or the player is wounded.
                // Unknown light or terrain remains a threat.
                let enclosed = !creeper
                    && light.is_some_and(|(_, sky)| sky == 0)
                    && !super::way_out::actor_sees_cells(
                        stream, collisions, a, &view_cells,
                    );
                if enclosed && !self.surface_ignored_sent.get() {
                    self.surface_ignored_sent.set(true);
                    self.events.push(serde_json::json!({
                        "kind": "way_out_hostile_ignored", "mob": a.runtime_id,
                        "identifier": match &a.kind {
                            protocol::ActorKind::Entity { identifier } => identifier.to_string(),
                            _ => String::new(),
                        },
                        "position": a.position,
                        "distance": horizontal,
                        "line_clear": false,
                    }));
                }
                if enclosed {
                    return false;
                }
                // A close hostile is a threat whatever the light at its
                // position: shade, leaves or a hollow do not make it leave.
                if horizontal <= 8.
                    && a.position[1] >= feet[1] - 2.
                    && a.position[1] - feet[1] <= 8.
                {
                    return true;
                }
                if hp <= 0.35
                    && horizontal <= 24.
                    && matches!(
                        &a.kind,
                        protocol::ActorKind::Entity { identifier }
                            if matches!(identifier.as_ref(),
                                "minecraft:skeleton" | "minecraft:stray" | "minecraft:bogged"
                                    | "minecraft:pillager" | "minecraft:witch" | "minecraft:blaze")
                    )
                {
                    return true;
                }
                light.is_none_or(|(_, sky)| sky >= 12)
            })
            .map(|a| {
                let distance = (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]);
                let identifier = match &a.kind {
                    protocol::ActorKind::Entity { identifier } => identifier.to_string(),
                    _ => String::new(),
                };
                (a.runtime_id, identifier, distance)
            })
            .fold(None, |best, item| {
                let all_creepers = match &best {
                    None => item.1 == "minecraft:creeper",
                    Some((_, _, _, all)) => *all && item.1 == "minecraft:creeper",
                };
                let best = match best {
                    None => (item.0, item.1.clone(), item.2, all_creepers),
                    Some((id, name, d, _)) => {
                        if item.2 < d { (item.0, item.1, item.2, all_creepers) }
                        else { (id, name, d, all_creepers) }
                    }
                };
                Some(best)
            })
    }

    /// One covered heading away from a mob at the way out. The caller keeps
    /// this single step instead of opening several sides of the same cell.
    pub(in super::super) fn detour_heading(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        mob: [f32; 3],
    ) -> Option<[i32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
        [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .filter(|(dx, dz)| {
                self.usable_burrow_heading(stream, collisions, base, *dx, *dz, None, no_pickaxe)
            })
            .filter(|(dx, dz)| {
                (feet[0] - mob[0]) * *dx as f32 + (feet[2] - mob[2]) * *dz as f32 > 0.
            })
            .max_by(|(ax, az), (bx, bz)| {
                let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
                let soft = |dx: i32, dz: i32| {
                    id([base[0] + dx, base[1], base[2] + dz]).is_some_and(soft_clearable)
                };
                let dot = |dx: i32, dz: i32| {
                    (feet[0] - mob[0]) * dx as f32 + (feet[2] - mob[2]) * dz as f32
                };
                soft(*ax, *az)
                    .cmp(&soft(*bx, *bz))
                    .then_with(|| dot(*ax, *az).total_cmp(&dot(*bx, *bz)))
            })
            .map(|(dx, dz)| [base[0] + dx, base[1], base[2] + dz])
    }

    /// A covered step out of the shaft that leads away from a nearby mob.
    /// No pickaxe prefers a soft heading; only headings this player may cut
    /// and that stay covered are offered, so no foreign structure is opened.
    fn away_heading_goal(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        mob: [f32; 3],
    ) -> Option<[f32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
        [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .filter(|(dx, dz)| {
                self.usable_burrow_heading(stream, collisions, base, *dx, *dz, None, no_pickaxe)
            })
            .filter(|(dx, dz)| {
                let away = (feet[0] - mob[0]) * *dx as f32 + (feet[2] - mob[2]) * *dz as f32;
                away > 0.
            })
            .max_by(|(ax, az), (bx, bz)| {
                let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
                let soft = |dx: i32, dz: i32| {
                    id([base[0] + dx, base[1], base[2] + dz]).is_some_and(soft_clearable)
                };
                let dot = |dx: i32, dz: i32| {
                    (feet[0] - mob[0]) * dx as f32 + (feet[2] - mob[2]) * dz as f32
                };
                soft(*ax, *az)
                    .cmp(&soft(*bx, *bz))
                    .then_with(|| dot(*ax, *az).total_cmp(&dot(*bx, *bz)))
            })
            .map(|(dx, dz)| [base[0] as f32 + dx as f32 + 0.5, base[1] as f32, base[2] as f32 + dz as f32 + 0.5])
    }

    /// At the surface-hold limit with a hostile still seeing the dug trail,
    /// switch to a covered burrow away from it. With no usable covered
    /// heading the hide stays sealed: opening here walks into the mob that
    /// was watching the way out. Starving, dusk, night and healing exits are
    /// all decided before this helper is reached.
    fn keep_sealed_or_burrow(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.sighted_surface_threat(stream, collisions, feet) {
            return false;
        }
        if self.start_burrow_away(stream, collisions, player, feet, now) {
            self.pursue(
                super::super::strategy::Objective::Escape,
                "Tunnelling away from the surface mob",
            );
            self.note("Tunnelling away from the surface mob");
        }
        true
    }

    /// Whether the current hide must stay sealed because a hostile waits at
    /// the surface. A starving player keeps today's exit. Holding is bounded
    /// to `SURFACE_HOLD_LIMIT` of daylight per hide; once it expires the
    /// normal quiet exit applies, unless a hostile still sees the trail.
    /// One event is emitted when a hold begins.
    fn holds_for_surface(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        starving: bool,
        player: &PlayerState,
    ) -> bool {
        // A foodless player short of regeneration cannot gain anything by
        // waiting: release unless a hostile actually sees the dug trail, in
        // which case the sealed dawn hold still applies.
        if starving
            || (sub_regen_foodless(player)
                && !self.sighted_surface_threat(stream, collisions, feet))
        {
            return false;
        }
        // A burrow that ended with the mob still close must not trade a
        // safe shaft for the same mob standing six blocks away at a third
        // health. Keep the cover sealed unless armed and nearly whole, and
        // only while the threat is actually still near. Dusk owns its own
        // path and is never held here.
        if self.decoy_camped {
            if self.dusk_near || self.dark || self.decoy_near(stream, feet).is_none() {
                self.decoy_camped = false;
            } else if !self.burrow_camped_sent {
                self.events.push(serde_json::json!({
                    "kind": "burrow_away_camped", "reason": "decoy", "position": feet,
                }));
                self.burrow_camped_sent = true;
                return true;
            } else {
                return true;
            }
        }
        if self.burrow_camped && !self.dusk_near && !self.dark {
            let hp = self.health_fraction.unwrap_or(1.);
            let close_threat = stream
                .authority()
                .remote_actors()
                .filter(|a| crate::play::observer::hostile(a))
                .filter(|a| {
                    !matches!(
                        &a.kind,
                        protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref() == "minecraft:creeper"
                    )
                })
                .map(|a| {
                    (
                        a.runtime_id,
                        (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]),
                        a.position,
                    )
                })
                .filter(|(_, d, _)| *d <= 8.)
                .min_by(|(_, a, _), (_, b, _)| a.total_cmp(b));
            match close_threat {
                Some((actor, distance, mob)) if distance <= 6. => {
                    if !(count(player, sword) > 0 && hp >= 0.8) {
                        if !self.burrow_camped_sent {
                            self.events.push(serde_json::json!({
                                "kind": "burrow_away_camped", "mob": actor,
                                "distance": distance, "health": hp, "position": feet,
                            }));
                            self.burrow_camped_sent = true;
                        }
                        return true;
                    }
                    // The cover opens, but not toward the mob: walk out by
                    // the first covered soft heading that leads away.
                    if let Some(goal) =
                        self.away_heading_goal(stream, collisions, player, feet, mob)
                    {
                        self.goal = Some(goal);
                    }
                }
                _ => self.burrow_camped = false,
            }
        }
        let cells = self.trail.cells.clone();
        let Some((actor, identifier, distance, all_creepers)) =
            self.surface_hold_threat(
                stream,
                collisions,
                feet,
                self.dark,
                self.health_fraction.unwrap_or(1.), &cells,
            )
        else {
            // Only a hide that has actually seen a threat waits for the
            // surface to stay clear for thirty seconds. The wait also ends
            // at the overall surface-hold limit.
            if !self.hide_surface_hold_sent {
                return false;
            }
            if self.hide_surface_hold_at.is_some_and(|at| {
                now.saturating_sub(at)
                    >= Duration::from_secs(self.surface_hold_limit_seconds.max(60))
            }) {
                if self.keep_sealed_or_burrow(stream, collisions, player, feet, now) {
                    return true;
                }
                self.hide_surface_bound_expired = true;
                return false;
            }
            let clear_since = *self.surface_clear_since.get_or_insert(now);
            return now.saturating_sub(clear_since) < Duration::from_secs(30);
        };
        self.surface_clear_since = None;
        self.hide_daylight_anchor.get_or_insert(now);
        let held = stream.authority().actor(actor);
        let mob_position = held.map(|a| a.position);
        self.surface_hold_identifier = Some(identifier.clone());
        self.surface_hold_mob_position = mob_position;
        self.surface_hold_mob_id = Some(actor);
        let limit_seconds = self.daylight_budget_seconds(stream, collisions, feet, now);
        self.surface_hold_limit_seconds = limit_seconds;
        let since = *self.hide_surface_hold_at.get_or_insert(now);
        if now.saturating_sub(since) >= Duration::from_secs(limit_seconds) {
            if self.keep_sealed_or_burrow(stream, collisions, player, feet, now) {
                return true;
            }
            self.hide_surface_bound_expired = true;
            return false;
        }
        if !self.hide_surface_hold_sent {
            let sky = held.and_then(|a| {
                stream
                    .solved_light_at([a.position[0], a.position[1] + 0.5, a.position[2]])
                    .map(|(_, sky)| sky)
            });
            let sees = held.is_some_and(|a| {
                let cells = self.trail.cells.clone();
                super::way_out::actor_sees_cells(stream, collisions, a, &cells)
            });
            self.events.push(serde_json::json!({
                "kind":"hide_surface_hold", "actor":actor,
                "identifier":identifier, "distance":distance, "position":feet,
                "mob_position": mob_position, "mob_sky_light": sky, "mob_sees_trail": sees,
                "limit_seconds":limit_seconds,
            }));
            self.hide_surface_hold_sent = true;
        }
        true
    }

    /// Emit one `hide_hold_reason` when the set of daylight reasons holding a
    /// sealed player in changes, at most once every ten seconds. Night holds
    /// are ordinary cover and are not reported.
    fn note_hide_hold_reason(
        &mut self,
        reasons: &[String],
        feet: [f32; 3],
        now: Duration,
        threat_ago: u64,
    ) {
        if self.dark || self.hide.is_none() || reasons.is_empty() {
            return;
        }
        let mut reasons = reasons.to_vec();
        reasons.sort();
        reasons.dedup();
        let key = reasons.join(",");
        let changed = self
            .hide_hold_reason_last
            .as_ref()
            .is_none_or(|(last, _)| *last != key);
        let due = self
            .hide_hold_reason_last
            .as_ref()
            .is_none_or(|(_, at)| now.saturating_sub(*at) >= Duration::from_secs(10));
        if !changed || !due {
            return;
        }
        self.hide_hold_reason_last = Some((key.clone(), now));
        self.events.push(serde_json::json!({
            "kind": "hide_hold_reason", "reasons": reasons, "position": feet,
            "hide_threat_ago": threat_ago,
        }));
    }

    /// Whether cutting a heading leaves the new cell covered overhead and
    /// around its sides. Cells this tunnel already opened do not count as
    /// cover, and an unloaded cell is not covered.
    fn covered_heading(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        dx: i32,
        dz: i32,
    ) -> bool {
        let cell_id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let own: Vec<[i32; 3]> = self.hide_dug.iter().copied().collect();
        let solid = |p: [i32; 3]| {
            cell_id(p).is_some_and(|id| {
                !matches!(
                    id,
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:tall_grass"
                        | "minecraft:fern"
                        | "minecraft:snow_layer"
                        | "minecraft:vine"
                        | "minecraft:leaf_litter"
                )
            }) || own.contains(&p)
        };
        let x = base[0] + dx;
        let z = base[2] + dz;
        if !solid([x, base[1] + 2, z]) {
            return false;
        }
        let around = [(dx, dz), (-dz, dx), (dz, -dx)];
        [base[1], base[1] + 1].into_iter().all(|y| {
            around.iter().all(|(ax, az)| solid([x + ax, y, z + az]))
        })
    }

    /// One test for every place that chooses a burrow heading: floor,
    /// seal, material, legality of the cell to cut, and remaining cover.
    fn usable_burrow_heading(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        ux: i32,
        uz: i32,
        back: Option<(i32, i32)>,
        no_pickaxe: bool,
    ) -> bool {
        if back == Some((ux, uz)) {
            return false;
        }
        let front = [base[0] + ux, base[2] + uz];
        let below = [front[0], base[1] - 1, front[1]];
        if self.hide_seal_target == Some([front[0], base[1] + 1, front[1]])
            || self.hide_seal_target == Some([front[0], base[1], front[1]])
            || self.hide_seal_target == Some(below)
            || !terrain::identifier(stream, collisions, below).is_some_and(terrain::natural_solid)
        {
            return false;
        }
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let passable = |id: Option<&str>| {
            matches!(
                id,
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                        | "minecraft:snow_layer"
                )
            )
        };
        let clearable_now = |id: Option<&str>| {
            if no_pickaxe {
                id.is_some_and(soft_clearable)
            } else {
                id.is_some_and(|id| clearable(id) || soft_clearable(id))
            }
        };
        let feet_cell = [front[0], base[1], front[1]];
        let head_cell = [front[0], base[1] + 1, front[1]];
        let feet_id = id(feet_cell);
        let head_id = id(head_cell);
        let cell_ok = |p: [i32; 3], i: Option<&str>| {
            passable(i) || (clearable_now(i) && self.may_open(stream, collisions, p))
        };
        cell_ok(feet_cell, feet_id)
            && cell_ok(head_cell, head_id)
            && self.covered_heading(stream, collisions, base, ux, uz)
    }

    /// Begin a covered tunnel away when the surface hold expired with a mob
    /// still in view. Called from the quiet branch before the hide ends; only
    /// one heading has to pass the same checks the bend loop uses.
    fn start_burrow_away(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &player_state::PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.hide.is_none()
            || self.dusk_near
            || self.dark
            || self.burrow_away_used
        {
            return false;
        }
        let cells = self.trail.cells.clone();
        let Some((actor, _, _, _)) = self.surface_hold_threat(
            stream, collisions, feet, self.dark, self.health_fraction.unwrap_or(1.), &cells,
        ) else {
            return false;
        };
        let base = feet.map(|v| v.floor() as i32);
        let goal = self.burrow_goal(stream, feet);
        let mob = stream.authority().actor(actor).map(|a| a.position);
        let goal = match mob {
            Some(m)
                if (goal[0] - feet[0]) * (feet[0] - m[0])
                    + (goal[2] - feet[2]) * (feet[2] - m[2]) < 0. =>
            {
                [feet[0] - (m[0] - feet[0]) * 14. / (m[0] - feet[0]).hypot(m[2] - feet[2]).max(0.01),
                 feet[1],
                 feet[2] - (m[2] - feet[2]) * 14. / (m[0] - feet[0]).hypot(m[2] - feet[2]).max(0.01)]
            }
            _ => goal,
        };
        let has_heading = [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
            self.usable_burrow_heading(
                stream,
                collisions,
                base,
                dx,
                dz,
                None,
                count(player, |id| id.ends_with("_pickaxe")) == 0,
            )
        });
        if !has_heading {
            return false;
        }
        self.burrow_away = Some(BurrowAway {
            started: now,
            origin: feet,
            mob: actor,
            distance_taken: stream.authority().actor(actor).map_or(0., |a| {
                (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])
            }),
            goal,
            last_cell: base,
            came_from: None,
            heading: None,
            cells: 0,
        });
        self.burrow_away_used = true;
        self.burrow_clear_since = None;
        self.events.push(serde_json::json!({
            "kind": "burrow_away_started", "position": feet, "mob": actor,
            "distance": (stream.authority().actor(actor).map_or(0., |a| {
                (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])
            })), "goal": goal,
        }));
        true
    }

    /// Check the tunnel's bounds and clear-surface condition every tick.
    /// Returns the end reason when it is time to stop digging.
    fn advance_burrow_away(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &player_state::PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<&'static str> {
        let away = self.burrow_away.clone()?;
        if !self.decoy_active && (self.dusk_near || self.dark) {
            return Some("dusk");
        }
        let cells = self.trail.cells.clone();
        let threat = self.surface_hold_threat(
            stream, collisions, feet, self.dark, self.health_fraction.unwrap_or(1.), &cells,
        );
        let decoy_near = self.decoy_near(stream, feet);
        if threat.is_some() || decoy_near.is_some() {
            self.burrow_clear_since = None;
        } else {
            self.burrow_clear_since.get_or_insert(now);
        }
        let traveled = (feet[0] - away.origin[0]).hypot(feet[2] - away.origin[2]);
        let base = feet.map(|v| v.floor() as i32);
        let back = away.came_from.map(|old| {
            let dx = base[0] - old[0];
            let dz = base[2] - old[2];
            (-dx, -dz)
        });
        let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
        let covered = [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
            self.usable_burrow_heading(
                stream,
                collisions,
                base,
                dx,
                dz,
                back,
                no_pickaxe,
            )
        });
        let dist_to_goal = (feet[0] - away.goal[0]).hypot(feet[2] - away.goal[2]);
        let reason = if !covered {
            Some("no_covered_heading")
        } else if now.saturating_sub(away.started) >= Duration::from_secs(100) {
            Some("time")
        } else if self.decoy_active {
            if away.cells >= 8 {
                Some("decoy_distance_8")
            } else if away.cells >= 4 && traveled >= 4. && decoy_near.is_none() {
                Some("decoy_clear")
            } else if away.cells >= 4 && dist_to_goal <= 1.5 {
                Some("decoy_goal")
            } else {
                None
            }
        } else if away.cells >= 14 {
            Some("cells")
        } else if decoy_near.is_none()
            && traveled >= 8.
            && self
                .burrow_clear_since
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(3))
        {
            Some("clear")
        } else if dist_to_goal <= 3. && threat.is_none() && decoy_near.is_none() {
            Some("goal")
        } else {
            None
        };
        if let Some(reason) = reason {
            self.end_burrow_away(stream, feet, now, reason);
        }
        reason
    }

    /// One end path for every tunnel reason: clears active state, keeps the
    /// used flag, and emits the single end event with real values.
    fn end_burrow_away(
        &mut self,
        stream: &WorldStream,
        feet: [f32; 3],
        now: Duration,
        reason: &str,
    ) {
        let Some(away) = self.burrow_away.take() else {
            return;
        };
        let actor_snap = stream.authority().actor(away.mob);
        let mob_pos = actor_snap.map(|a| a.position);
        let actor_name = actor_snap.and_then(|a| match &a.kind {
            protocol::ActorKind::Player { username, .. } if !username.is_empty() => {
                Some(username.as_ref().to_owned())
            }
            _ => None,
        });
        let distance = mob_pos.map_or(away.distance_taken, |m| {
            (m[0] - feet[0]).hypot(m[2] - feet[2])
        });
        let was_decoy = self.decoy_active;
        self.events.push(serde_json::json!({
            "kind": "burrow_away_ended",
            "reason": reason,
            "decoy": was_decoy,
            "actor": actor_name,
            "cells": away.cells,
            "seconds": now.saturating_sub(away.started).as_secs(),
            "position": feet,
            "mob": away.mob,
            "distance": distance,
        }));
        if was_decoy {
            tracing::info!(
                reason,
                actor = ?actor_name,
                runtime_id = away.mob,
                cells = away.cells,
                distance,
                position = ?feet,
                "Decoy burrow finished; sealing seam behind"
            );
        }
        self.burrow_clear_since = None;
        if self.decoy_active && reason != "clear" {
            self.decoy_camped = true;
        }
        self.decoy_active = false;
        // A tunnel stopped by its budget, or by arriving while a mob is still
        // at the way out, must not open the cover into a potion or a sword.
        // Dusk and a confirmed clear are ordinary endings, not a camp.
        if !matches!(reason, "clear" | "dusk") && !self.burrow_camped_expired {
            self.burrow_camped = true;
            self.burrow_camped_sent = false;
        }
    }

    fn clear_burrow_away(&mut self) {
        self.burrow_away = None;
        self.burrow_clear_since = None;
        self.decoy_active = false;
    }

    /// The cell a covered burrow tunnels toward. Shared so the seal step and
    /// the floor driver agree on whether the burrow has arrived.
    fn burrow_goal(&self, stream: &WorldStream, feet: [f32; 3]) -> [f32; 3] {
        self.tree
            .map(|t| [t[0] as f32 + 0.5, t[1] as f32 + 0.5, t[2] as f32 + 0.5])
            .or_else(|| {
                self.wood_site
                    .filter(|(dimension, _)| *dimension == stream.current_dimension())
                    .map(|(_, site)| site)
            })
            .or_else(|| self.shelter.as_ref().map(|s| s.center()))
            .unwrap_or([feet[0], feet[1], feet[2] - 8.])
    }

    /// Whether a heading can be cut with bare hands: every block this step
    /// would actually open (feet and head, when not already open) is soil.
    /// The block below is only stood on, so it does not count.
    fn soft_cut_heading(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        ux: i32,
        uz: i32,
    ) -> bool {
        let open = |id: Option<&str>| {
            matches!(
                id,
                Some(
                    "minecraft:air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                        | "minecraft:snow_layer"
                        | "minecraft:vine"
                        | "minecraft:leaf_litter"
                )
            )
        };
        let cells = [
            [base[0] + ux, base[1], base[2] + uz],
            [base[0] + ux, base[1] + 1, base[2] + uz],
        ];
        cells.into_iter().all(|cell| {
            let id = terrain::identifier(stream, collisions, cell);
            open(id) || id.is_some_and(soft_clearable)
        }) && cells
            .into_iter()
            .any(|cell| terrain::identifier(stream, collisions, cell).is_some_and(soft_clearable))
    }

    /// Clear the per-hide surface-hold memory when a new dig-in starts.
    fn reset_surface_hold(&mut self) {
        self.hide_surface_hold_at = None;
        self.hide_surface_hold_sent = false;
        self.surface_ignored_sent.set(false);
        self.surface_hold_identifier = None;
        self.surface_hold_mob_position = None;
        self.surface_hold_mob_id = None;
        self.daylight_budget_expired.set(false);
        self.hide_daylight_anchor = None;
        self.hide_surface_bound_expired = false;
        self.surface_hold_limit_seconds = 240;
        self.surface_clear_since = None;
        self.burrow_camped = false;
        self.burrow_camped_sent = false;
        self.burrow_camped_expired = false;
        self.decoy_camped = false;
        self.hide_hold_reason_last = None;
    }

    /// Whether the bot should sit still behind its own shaft plug this tick.
    ///
    /// A hidden bot with no goal would otherwise be read as free to explore,
    /// and the route out digs through the plug. A nearby hostile is a reason
    /// to stay sealed, not to dig out, so excavation safety plays no part:
    /// only a threat that got *inside* the shaft releases cover. Any chosen
    /// goal or work, a missing plug, an open roof, the end of the hide or the
    /// time limit also releases it. Call after `update`.
    pub(in crate::play) fn holding_cover(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        // The dig-down pocket moves and aims by itself. An observer route
        // here turned the camera away from the roof and tried to climb out.
        if self.pocket_owns_controls(now) {
            return true;
        }
        if !self.enabled
            || self.goal.is_some()
            || self.mine.is_some()
            || self.use_block.is_some()
        {
            return false;
        }
        let holding_home = self.in_closed_refuge
            || self.objective_reason == "Holding deep in room 0 (no fill to plug doorway)";
        let holding_shaft = self.hide_sealed
            && self
                .hide
                .is_some_and(|(started, _, _)| now.saturating_sub(started) < COVER_HOLD_LIMIT)
            && (Self::sides_closed(stream, collisions, feet.map(|v| v.floor() as i32))
                || self.pocket_work_closed(stream, collisions, feet.map(|v| v.floor() as i32)))
            && [self.hide_seal_target, self.hide_roof].iter().all(|cell| {
                cell.is_some_and(|cell| {
                    terrain::identifier(stream, collisions, cell)
                        .is_some_and(|id| id != "minecraft:air")
                })
            });
        if !holding_home && !holding_shaft {
            return false;
        }
        // A mob or another player that reached the shaft itself must be
        // fought or fled, not waited out: standing still lets it kill the
        // player in its own cover. A threat at the mouth or behind the plug
        // is the reason to hold, so only an actor whose box overlaps the
        // player's own feet or head cell counts, as in `seal_shaft`.
        let base = feet.map(|v| v.floor() as i32);
        let cells = [[base[0], base[1], base[2]], [base[0], base[1] + 1, base[2]]];
        !stream.authority().remote_actors().any(|actor| {
            let threat = match &actor.kind {
                protocol::ActorKind::Player { .. } => !actor.is_owned_or_tamed(),
                protocol::ActorKind::Entity { .. } => crate::play::observer::hostile(actor),
            };
            threat
                && actor.bounding_box().is_some_and(|(min, max)| {
                    cells.iter().any(|cell| {
                        (0..3).all(|i| max[i] > cell[i] as f32 && min[i] < cell[i] as f32 + 1.)
                    })
                })
        })
    }

    /// Whether the dig-in has cut its next step and only needs to drop into
    /// it. Every other dig-in step has a block to mine or place.
    pub(in super::super) fn stepping_into_cover(&self) -> bool {
        self.hide.is_some()
            && self.mine.is_none()
            && self.use_block.is_none()
            && self.goal.is_some()
            && self.status == DIGGING_IN
    }

    /// Whether a dig-in may cut this cell: it lets in no fluid, and the
    /// structure guard would not refuse the swing.
    fn may_open(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        cell: [i32; 3],
    ) -> bool {
        !beside_fluid(stream, collisions, cell, true)
            && !terrain::threatens_structure(
                stream,
                collisions,
                cell,
                &self.own_structure_cells(stream.current_dimension()),
            )
    }

    /// Cells a descent step in `ux`/`uz` would have to open.
    fn heading_cells(base: [i32; 3], ux: i32, uz: i32) -> ([i32; 3], [i32; 3], [i32; 3]) {
        let front = [base[0] + ux, base[2] + uz];
        (
            [front[0], base[1] - 1, front[1]],
            [front[0], base[1], front[1]],
            [front[0], base[1] + 1, front[1]],
        )
    }

    /// A cell already open to the player, never cut by this step.
    fn cell_open(id: Option<&str>) -> bool {
        matches!(
            id,
            Some(
                "minecraft:air"
                    | "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
                    | "minecraft:vine"
                    | "minecraft:leaf_litter"
            )
        )
    }

    /// Whether this step cuts a plug that drops dirt when broken by hand.
    /// Grass blocks and dirt do; sand, gravel, leaves and snow do not.
    fn heading_dirt_plug(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        ux: i32,
        uz: i32,
    ) -> bool {
        let (below, feet_cell, head) = Self::heading_cells(base, ux, uz);
        [below, feet_cell, head].into_iter().any(|cell| {
            !Self::cell_open(terrain::identifier(stream, collisions, cell))
                && matches!(
                    terrain::identifier(stream, collisions, cell),
                    Some("minecraft:dirt" | "minecraft:grass_block")
                )
        })
    }

    /// Whether this step cuts only soft soil, with at least one solid soil
    /// block to break. Beside an open drop with no solid soil there is
    /// nothing soft to cut, so it must not count as a soft heading.
    fn heading_soft(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        ux: i32,
        uz: i32,
    ) -> bool {
        let (below, feet_cell, head) = Self::heading_cells(base, ux, uz);
        let mut solid = false;
        [below, feet_cell, head].into_iter().all(|cell| {
            let id = terrain::identifier(stream, collisions, cell);
            if Self::cell_open(id) {
                return true;
            }
            solid = true;
            id.is_some_and(soft_clearable)
        }) && solid
    }

    /// The step a heading would actually take, with all the existing fluid,
    /// support, structure and reach checks. None means no valid step.
    fn heading_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        world: &sim::PaletteWorld<'_>,
        base: [i32; 3],
        ux: i32,
        uz: i32,
    ) -> Option<([i32; 3], [f32; 3])> {
        let (below_front, feet_cell, head_cell) = Self::heading_cells(base, ux, uz);
        let front_id = terrain::identifier(stream, collisions, feet_cell);
        let below_id = terrain::identifier(stream, collisions, below_front);
        let below_stands = below_id.is_some_and(|id| {
            !matches!(
                id,
                "minecraft:air"
                    | "minecraft:water"
                    | "minecraft:flowing_water"
                    | "minecraft:lava"
                    | "minecraft:flowing_lava"
            )
        });
        // The bend rule already refuses to dig back into the sealed corner;
        // the descent must not aim through a solid plug either.
        if self.hide_seal_target == Some(head_cell)
            && !Self::cell_open(terrain::identifier(stream, collisions, head_cell))
        {
            return None;
        }
        let goal = |y: f32| {
            [
                (base[0] + ux) as f32 + 0.5,
                y,
                (base[2] + uz) as f32 + 0.5,
            ]
        };
        if below_stands && front_id.is_some_and(|id| clearable(id) || soft_clearable(id)) {
            let head_first = self.hide_seal_target != Some(head_cell)
                && terrain::identifier(stream, collisions, head_cell).is_some_and(|id| {
                    (clearable(id) || soft_clearable(id)) && !thin_cover(id)
                });
            let cell = if head_first { head_cell } else { feet_cell };
            if !self.may_open(stream, collisions, cell) {
                return None;
            }
            return Some((cell, goal(base[1] as f32)));
        }
        if matches!(
            front_id,
            Some(
                "minecraft:air"
                    | "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
            )
        ) && terrain::identifier(stream, collisions, head_cell)
            .is_some_and(|id| clearable(id) || soft_clearable(id))
        {
            if !self.may_open(stream, collisions, head_cell) {
                return None;
            }
            return Some((head_cell, goal(base[1] as f32)));
        }
        let supported_below = (1..=4).any(|dy| {
            terrain::identifier(stream, collisions, [below_front[0], below_front[1] - dy, below_front[2]])
                .is_some_and(terrain::natural_solid)
        });
        if !supported_below {
            return None;
        }
        let dry = dry_cut(world, below_front)
            || [
                [0, 0, 0],
                [1, 0, 0],
                [-1, 0, 0],
                [0, 1, 0],
                [0, 0, 1],
                [0, 0, -1],
            ]
            .iter()
            .all(|d| {
                terrain::identifier(
                    stream,
                    collisions,
                    [
                        below_front[0] + d[0],
                        below_front[1] + d[1],
                        below_front[2] + d[2],
                    ],
                )
                .is_some_and(|id| {
                    !matches!(
                        id,
                        "minecraft:water"
                            | "minecraft:flowing_water"
                            | "minecraft:lava"
                            | "minecraft:flowing_lava"
                    )
                })
            });
        if dry
            && self.may_open(stream, collisions, below_front)
            && below_id.is_some_and(|id| clearable(id) || soft_clearable(id))
        {
            return Some((below_front, goal(base[1] as f32)));
        }
        if below_id == Some("minecraft:air") {
            return Some((below_front, goal((base[1] - 1) as f32)));
        }
        None
    }

    /// Try to climb a one-block natural step out of a pit, or enter a
    /// shallow water column that reaches open air. No structure guard is
    /// loosened: every cut is refused when threatens_structure says so.
    fn pit_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        base: [i32; 3],
        dirs: &[(i32, i32)],
        goal: [f32; 3],
        now: Duration,
    ) -> bool {
        let own = self.own_structure_cells(stream.current_dimension());
        let guarded = |cell: [i32; 3]| {
            terrain::threatens_structure(stream, collisions, cell, &own)
        };
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let open = |p: [i32; 3]| {
            matches!(id(p), Some(
                "minecraft:air" | "minecraft:short_grass" | "minecraft:tallgrass"
                    | "minecraft:fern" | "minecraft:snow_layer"
            ))
        };
        let step_up = |d: (i32, i32)| {
            let front = [base[0] + d.0, base[1], base[2] + d.1];
            id(front).is_some_and(terrain::natural_solid)
        };
        for &(dx, dz) in dirs {
            if !step_up((dx, dz)) || self.pocket_tried.contains(&(dx, dz)) {
                continue;
            }
            let front = [base[0] + dx, base[1], base[2] + dz];
            let needed = [
                [front[0], base[1] + 1, front[2]],
                [front[0], base[1] + 2, front[2]],
                [base[0], base[1] + 2, base[2]],
            ];
            let mut cuts = Vec::new();
            let mut ok = true;
            for cell in needed {
                if open(cell) {
                    continue;
                }
                if !id(cell).is_some_and(|cid| {
                    terrain::natural_solid(cid) || clearable(cid) || soft_clearable(cid)
                }) || guarded(cell) || !self.may_open(stream, collisions, cell)
                {
                    ok = false;
                    break;
                }
                cuts.push(cell);
            }
            if !ok {
                continue;
            }
            self.pocket_dir = Some((dx, dz));
            cuts.sort_by_key(|c| (c[1] - (feet[1] + 1.62).floor() as i32).abs());
            close(player);
            if let Some(cell) = cuts.first() {
                select_tool(player, "_pickaxe");
                self.mine = Some(*cell);
                self.mine_exact = true;
            }
            self.goal = Some([front[0] as f32 + 0.5, (base[1] + 1) as f32, front[2] as f32 + 0.5]);
            self.pursue(super::super::strategy::Objective::Escape, "Climbing out of a pit");
            self.note("Climbing out of a pit");
            self.note_hide_hold_reason(
                &["returned_before_quiet_ready=pit_climb".to_owned()],
                feet, now, now.saturating_sub(self.hide_threat_at).as_secs(),
            );
            return true;
        }
        // Water exit: a side cell at feet level holding water, or a one-block
        // pool with two open cells above it, reaching open air within six.
        if self
            .pit_swim
            .is_some_and(|(cell, until)| now < until
                && (feet[0] - cell[0] as f32).hypot(feet[2] - cell[2] as f32) > 0.8)
        {
            let (cell, _) = self.pit_swim.unwrap();
            self.goal = Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
            self.pursue(super::super::strategy::Objective::Escape, "Swimming out of a pit");
            self.note("Swimming out of a pit");
            self.note_hide_hold_reason(
                &["returned_before_quiet_ready=pit_swim".to_owned()],
                feet, now, now.saturating_sub(self.hide_threat_at).as_secs(),
            );
            return true;
        }
        if self.pit_swim.is_some_and(|(_, until)| now >= until) {
            if let Some((cell, started)) = self.pit_swim.take() {
                self.pit_swim_blocked.push((cell, now + Duration::from_secs(120)));
                let _ = started;
            }
        }
        if self.pit_swim.is_none() {
            for &(dx, dz) in dirs {
                let cell = [base[0] + dx, base[1], base[2] + dz];
                if !matches!(id(cell), Some("minecraft:water" | "minecraft:flowing_water"))
                    || self
                        .pit_swim_blocked
                        .iter()
                        .any(|(c, until)| *c == cell && *until > now)
                {
                    continue;
                }
                let shallow = open([cell[0], cell[1] + 1, cell[2]])
                    && open([cell[0], cell[1] + 2, cell[2]]);
                let deep = (1..=6).any(|up| {
                    open([cell[0], cell[1] + up, cell[2]])
                        && matches!(id([cell[0], cell[1] + up - 1, cell[2]]),
                            Some("minecraft:water" | "minecraft:flowing_water"))
                });
                if !shallow && !deep {
                    continue;
                }
                let surface_y = if shallow { cell[1] + 2 } else { cell[1] + 6 };
                let neighbors = [(1, 0), (-1, 0), (0, 1), (0, -1)].map(|(ax, az)| {
                    [
                        [cell[0] + ax, cell[1], cell[2] + az],
                        [cell[0] + ax, cell[1] + 1, cell[2] + az],
                        [cell[0] + ax, cell[1] + 2, cell[2] + az],
                    ]
                    .map(|p| id(p).unwrap_or("unknown").to_owned())
                });
                self.pit_swim = Some((cell, now + Duration::from_secs(10)));
                self.pit_swim_exclude = Some((base, now + Duration::from_secs(30)));
                self.pit_swim_wet = false;
                self.pit_swim_dry_since = None;
                self.goal = Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
                self.pursue(super::super::strategy::Objective::Escape, "Swimming out of a pit");
                self.note("Swimming out of a pit");
                self.events.push(serde_json::json!({
                    "kind": "pit_swim_out", "cell": cell, "surface_y": surface_y,
                    "neighbours": neighbors,
                }));
                self.note_hide_hold_reason(
                    &["returned_before_quiet_ready=pit_swim_out".to_owned()],
                    feet, now, now.saturating_sub(self.hide_threat_at).as_secs(),
                );
                return true;
            }
        }
        let _ = goal;
        false
    }

    /// End an unsealed dig-in the player has walked away from. A trip can start
    /// before the shaft reaches its floor, and the forgotten dig-in then held
    /// the player still wherever that trip paused.
    pub(in super::super) fn end_distant_hide(&mut self, feet: [f32; 3], now: Duration) {
        let far = self
            .hide_start_pos
            .is_some_and(|start| (feet[0] - start[0]).hypot(feet[2] - start[2]) > 12.);
        if self.hide.is_none() || self.hide_sealed || self.burrow_away.is_some() || !far {
            return;
        }
        self.hide = None;
        self.hide_at_floor = false;
        self.hide_start_pos = None;
        self.hide_seal_target = None;
        self.hide_roof = None;
        self.hide_retry_at = now + Duration::from_secs(3);
        self.events.push(serde_json::json!({
            "kind":"hide_ended", "reason":"walked_away", "position":feet,
        }));
    }

    /// Emergency dig-in under threat: an unarmed bot that is hurt, low
    /// in the spawn pit, or carrying supplies worth protecting digs down
    /// three blocks and holds in the shaft until the threat passes. A
    /// floor respawn otherwise dies in the mob swarm within seconds,
    /// before any climb or run can work. Skeletons lose line of sight
    /// down the shaft, and a single zombie that drops in meets the
    /// unarmed shove. Returns true when this call handled the tick;
    /// climbing back above the shaft floor cancels the hide.
    pub(in super::super) fn dig_in(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        threatened: bool,
        force: bool,
        followed: bool,
    ) -> bool {
        // Every call starts with a fresh refusal reason; a value from an
        // earlier tick must never be reported as this tick's outcome.
        self.dig_refusal = None;
        // The camped hold is a daylight measure only: it ends at the next
        // dark and does not come back in the same hide.
        if self.dark && self.burrow_camped {
            self.burrow_camped = false;
            self.burrow_camped_expired = true;
        }
        // Remember the previous hide cell for the corner seal and clear
        // the trail whenever the hide ends, so a later shaft never seals
        // against stale coordinates.
        let base = feet.map(|v| v.floor() as i32);
        if self.hide.is_none() {
            self.hide_deepen_to = None;
            self.hide_deepen_blocked = None;
            self.hide_hold_since = None;
        } else if self.hide_deepen_blocked.is_some_and(|cell| cell != base) {
            self.hide_deepen_blocked = None;
        }
        let vacated = if self.hide.is_some() {
            let vacated = self.hide_last_cell.filter(|c| *c != base);
            self.hide_last_cell = Some(base);
            vacated
        } else {
            self.hide_last_cell = None;
            None
        };
        if self
            .hide
            .is_some_and(|(_, floor_y, _)| feet[1] <= floor_y + 0.1)
        {
            self.hide_at_floor = true;
        }
        // The shaft floor sits three blocks below the start, so a
        // floor+3.5 cancel left only half a block of headroom: one
        // uphill step while digging in ended the hide and restarted
        // it every second. Two blocks of rise is a real climb-out,
        // but only once the floor was actually reached: a hide still
        // descending on a slope walks up two blocks without leaving.
        if self.hide_at_floor
            && self
                .hide
                .is_some_and(|(_, floor_y, _)| feet[1] > floor_y + 5.)
        {
            self.hide = None;
            self.hide_at_floor = false;
            // A follower that drove the bot up out of its shaft is
            // still right there: re-digging the same shaft on the
            // spot ground health away in a hide/re-hide cycle.
            // Give fleeing and fighting a window first.
            self.hide_retry_at = now + Duration::from_secs(10);
            self.events.push(
                serde_json::json!({"kind":"hide_ended", "reason":"climbed_out", "position":feet}),
            );
            self.dig_refusal = Some("returned_early");
        }
        if threatened && self.hide.is_some() {
            self.hide_threat_at = now;
        }
        // A starving, hurt bot with nothing to eat must not resurface
        // into the waiting swarm every thirty seconds of quiet: the
        // hide becomes a covered burrow toward wood (then food) and
        // only ends when it nears the goal, eats, or heals.
        let starving = super::super::health::critically_hungry(player);
        let carried_food = count(player, super::super::health::safe_food) > 0;
        let hurt = self.health_fraction.is_some_and(|h| h <= 0.6);
        // Night, and the minutes after it while its mobs are still about.
        let stay_under = self.dark || self.after_dawn;
        // By full day, armed and unseen, walking to food beats tunnelling to it.
        let fit_to_leave = !stay_under
            && count(player, sword) > 0
            && now.saturating_sub(self.hide_threat_at) >= Duration::from_secs(30);
        let burrowing = self.hide.is_some()
            && (self.burrow_away.is_some()
                || (starving && !carried_food && hurt && !fit_to_leave));
        let goal_here = self
            .burrow_away
            .as_ref()
            .map_or_else(|| self.burrow_goal(stream, feet), |b| b.goal);
        let arrived = if self.decoy_active {
            self.burrow_away.as_ref().is_some_and(|b| {
                b.cells >= 4
                    && (feet[0] - goal_here[0]).hypot(feet[2] - goal_here[2]) <= 1.5
            })
        } else {
            (feet[0] - goal_here[0]).hypot(feet[2] - goal_here[2])
                <= if self.burrow_away.is_some() { 3. } else { 6. }
        };
        let burrow_digging = burrowing && (!stay_under || self.decoy_active) && !arrived;
        // A fight or a fall can carry the player far from the shaft. Once it
        // is off the built cover and none of this hide's cuts is near, the
        // hide is over; otherwise `hide_active` keeps it standing still in
        // the open and blocks a fresh dig-in.
        if self.hide.is_some()
            && !self.hide_sealed
            && !burrowing
            && self.hide_at_floor
            && self
                .hide_start_pos
                .is_some_and(|start| (feet[0] - start[0]).hypot(feet[2] - start[2]) > 6.)
            && !self.hide_cuts
                .iter()
                .any(|c| {
                    (feet[0] - c[0] as f32).hypot(feet[2] - c[2] as f32) <= 4.
                        && (feet[1] - c[1] as f32).abs() <= 3.
                })
        {
            self.hide = None;
            self.hide_start_pos = None;
            self.hide_seal_target = None;
            self.hide_roof = None;
            self.hide_sealed = false;
            self.hide_retry_at = now + Duration::from_secs(3);
            self.events.push(serde_json::json!({
                "kind":"hide_ended", "reason":"left_shaft", "position":feet,
            }));
        }
        // Plug the step behind the bot once it is two blocks down: a follower
        // or an arrow cannot chase it into a sealed shaft. A burrow digging
        // on by day cuts fresh sides; its seam is resealed behind the player
        // without treating the new cut as an opening to plug.
        if self.seal_shaft(stream, collisions, player, feet, vacated, now, burrow_digging) {
            self.dig_refusal = Some("returned_early");
            self.note_hide_hold_reason(
                &["returned_before_quiet_ready=seal_shaft".to_owned()],
                feet, now, now.saturating_sub(self.hide_threat_at).as_secs(),
            );
            return true;
        }
        // Deception, not a fight: a remembered attacker near the sealed
        // shaft makes it a decoy. Tunnel away now, day or night, without
        // waiting for a surface hold.
        if self.start_decoy_burrow(stream, collisions, player, feet, now) {
            self.pursue(
                super::super::strategy::Objective::Escape,
                "Leaving the shelter as a decoy",
            );
            self.note("Leaving the shelter as a decoy");
            self.note_hide_hold_reason(
                &["returned_before_quiet_ready=decoy".to_owned()],
                feet, now, now.saturating_sub(self.hide_threat_at).as_secs(),
            );
            return true;
        }
        // Hurt and still able to regenerate (hunger near full): stay
        // under cover until healed instead of climbing out at a third
        // health into whatever waited at the shaft mouth. The quiet
        // timer only proves the swarm lost sight, not that it left.
        // Regen-capable hurt holds until healed; critical hurt that
        // cannot regenerate (hunger too low) holds only three quiet
        // minutes for the swarm to wander off, then must break for
        // food or wood rather than wait in the shaft forever.
        let foodless_starving = starving && count(player, super::super::health::edible_food) == 0;
        let mut healing_hold =
            self.health_recovery
                && !foodless_starving
                && !sub_regen_foodless(player)
                && (player.facts.hunger().is_some_and(|h| {
                    u32::from(h.current()) * 10 >= u32::from(h.maximum()).max(1) * 9
                }) || (self.health_fraction.is_some_and(|h| h <= 0.35)
                    && now.saturating_sub(self.hide_threat_at) < Duration::from_secs(180)));
        // In sealed cover, keep waiting while food that nourish would eat is
        // still carried and health or hunger can improve. A food that cannot
        // actually be used must not hold the player underground: after three
        // minutes with no rise in either, release this part of the hold.
        let hunger_now = player
            .facts
            .hunger()
            .map_or(0, |h| u32::from(h.current()));
        let hp_now = self.health_fraction.unwrap_or(1.);
        let progress = (hp_now, hunger_now);
        if self
            .hide_heal_hold_progress
            .is_none_or(|(hp, hunger)| hp < progress.0 || hunger < progress.1)
        {
            self.hide_heal_hold_progress = Some(progress);
            self.hide_heal_hold_at = Some(now);
        }
        let heal_progress_stalled = self
            .hide_heal_hold_at
            .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(180));
        let cover_food_hold = self.covered()
            && self.health_recovery
            && !heal_progress_stalled
            && !foodless_starving
            && count(player, super::super::health::edible_food) > 0
            && player.facts.hunger().is_some_and(|h| {
                u32::from(h.current()) * 10 < u32::from(h.maximum()).max(1) * 9
            });
        healing_hold |= cover_food_hold;
        // SURFACE_HOLD_LIMIT counts only daylight the surface hold is really
        // keeping the player in. Darkness, dusk, dawn and healing holds are
        // separate cover: do not burn the daylight budget while they apply,
        // and allow a fresh surface-hold event once full daylight returns.
        if self.dark
            || self.dusk_near
            || self.after_dawn
            || healing_hold
        {
            self.hide_surface_hold_at = None;
            self.hide_daylight_anchor = None;
            self.surface_hold_limit_seconds = 240;
            self.surface_clear_since = None;
            self.hide_surface_hold_sent = false;
            self.hide_surface_bound_expired = false;
        }
        // Quiet for half a minute: the swarm has moved on, so leave the
        // shaft and let terrain recovery climb back to the surface. A
        // hostile camped at the mouth is invisible to the survival observer
        // once the shaft is plugged, so check tracked actors at the surface
        // before trusting the stale quiet timer.
        let quiet_ready = self.hide.is_some()
            && !threatened
            && !burrowing
            && self.decoy_near(stream, feet).is_none()
            && !healing_hold
            // Night is the hide's cover even for an armed player near an
            // intact home, where night_exposed is false: wait for morning,
            // unless a foodless player short of regeneration has to leave.
            && (!self.dark || starving || sub_regen_foodless(player))
            // Leaving a plugged shaft just before dark meant digging the next
            // one by hand with the night's mobs already out.
            && !(self.hide_sealed && self.dusk_near)
            // Coming up at first light met the night's mobs at the top.
            && (!self.after_dawn || starving || sub_regen_foodless(player))
            && now.saturating_sub(self.hide_threat_at) >= Duration::from_secs(30);
        let mut hold_reasons: Vec<String> = Vec::new();
        if threatened {
            hold_reasons.push("threatened".into());
        }
        if healing_hold {
            hold_reasons.push("healing_hold".into());
        }
        if cover_food_hold {
            hold_reasons.push("cover_food_hold".into());
        }
        if self.after_dawn {
            hold_reasons.push("after_dawn".into());
        }
        if self.dusk_near {
            hold_reasons.push("dusk_near".into());
        }
        if starving {
            hold_reasons.push("starving".into());
        }
        if burrowing {
            hold_reasons.push("burrowing".into());
        }
        if self.burrow_camped {
            hold_reasons.push("burrow_camped".into());
        }
        self.note_hide_hold_reason(
            &hold_reasons,
            feet, now,
            now.saturating_sub(self.hide_threat_at).as_secs(),
        );
        if quiet_ready {
            let holds = self.holds_for_surface(stream, collisions, feet, now, starving, player);
            if !holds
                && self.hide_surface_bound_expired
                && self.start_burrow_away(stream, collisions, player, feet, now)
            {
                self.pursue(super::super::strategy::Objective::Escape, "Tunnelling away from the surface mob");
                self.note("Tunnelling away from the surface mob");
                return true;
            }
            if !holds {
            let held_seconds = self
                .hide_surface_hold_at
                .map_or(0, |at| now.saturating_sub(at).as_secs());
            let bound_expired = self.hide_surface_bound_expired;
            self.hide = None;
            self.clear_burrow_away();
            self.dig_out_to_surface(feet, now);
            self.note_quiet_hide(feet, now);
            self.events.push(serde_json::json!({
                "kind":"hide_ended", "reason":"quiet", "position":feet,
                "held_seconds":held_seconds, "bound_expired":bound_expired,
                "limit_seconds":self.surface_hold_limit_seconds,
            }));
            return false;
            }
        }
        let has_supplies_to_protect = count(player, super::super::log) > 0
            || count(player, super::super::planks) > 0
            || count(player, |id| id.ends_with("_pickaxe")) > 0;
        // Hiding used to require supplies worth protecting, so a fresh
        // respawn with empty hands never dug in and died in the open.
        // Being hurt or trapped low in the pit is reason enough.
        let hurt_or_trapped = feet[1] < 55. || self.health_fraction.is_some_and(|h| h <= 0.8);
        // A working climb normally outranks a shaft, but at critical
        // health one more arrow or bite ends the life before the climb
        // can: immediate cover wins, then the climb resumes when quiet.
        let critical = self.health_fraction.is_some_and(|h| h <= 0.25);
        // Bare-handed on stone, a shaft takes longer than the swarm
        // needs to arrive: three crater respawns died mid-dig on the
        // stone floor. With no pickaxe and no soft soil in any
        // heading, sprinting for the rim is the better cover.
        let base = feet.map(|v| v.floor() as i32);
        let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
        // Stone broken by hand drops nothing, so soil is needed only when
        // the pack has no plug to close the shaft with. A player already
        // carrying dirt can dig in on hard ground as one on soft ground can.
        let plug_in_pack = super::seal::carries_plug(player);
        let slow_bare_handed = !force
            && no_pickaxe
            && !plug_in_pack
            && ![(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(x, z)| {
                Self::heading_soft(stream, collisions, base, *x, *z)
            });
        let hand_plug_heading = if !force && no_pickaxe && !plug_in_pack {
            let early_world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            [(1, 0), (-1, 0), (0, 1), (0, -1)].iter().any(|(x, z)| {
                Self::heading_dirt_plug(stream, collisions, base, *x, *z)
                    && self
                        .heading_step(stream, collisions, &early_world, base, *x, *z)
                        .is_some()
            })
        } else {
            true
        };
        // Unarmed at night there is no better cover to run for, so do not wait
        // to be chased first, unless the mob is already at arm's length.
        let bare = force && count(player, sword) == 0;
        let hostile_close = stream.authority().remote_actors().any(|a| {
            crate::play::observer::hostile(a)
                && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 5.
                && (a.position[1] - feet[1]).abs() < 4.
        });
        // Right at its own doorstep a hide is the wrong cover: it dug
        // a shaft below the entrance, surfaced under the mouth, and
        // repeated that instead of climbing the last blocks inside.
        // Within a short climb of the shelter centre, the refuge
        // branches (entry dig, run-home) own the escape.
        let at_home_doorstep = self.shelter.as_ref().is_some_and(|site| {
            let center = site.center();
            (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 9.
                && (feet[1] - center[1]).abs() <= 6.
        });
        // Compute the start condition once as named bools; the decision and
        // the refusal reason below read the same values.
        let sprint_first = critical
            || (bare && !hostile_close)
            || self
                .escape_since
                .is_none_or(|s| now.saturating_sub(s) >= Duration::from_secs(4));
        let mob_close_escape_first = !sprint_first;
        let after_hit = critical
            || self
                .hurt_at
                .is_none_or(|t| now.saturating_sub(t) >= Duration::from_millis(2500));
        let climbing = !self.recovery.climbing_recently(now) || critical || bare;
        let supplies = has_supplies_to_protect
            || hurt_or_trapped
            || force
            || (count(player, sword) == 0
                && self
                    .escape_since
                    .is_some_and(|s| now.saturating_sub(s) >= Duration::from_secs(6)));
        let armed_gate = force
            || count(player, sword) == 0
            || self.health_fraction.is_some_and(|h| h <= 0.6);
        let low = feet[1] >= 46.;
        let high = force || feet[1] < 76.;
        let action_ready = now >= self.next_action;
        let retry_ready = now >= self.hide_retry_at || bare;
        let spot_ok = self.may_dig_in_at(feet, now);
        let day_ok = self.may_dig_in_by_day(feet, now, hostile_close);
        let start_ok = threatened
            && self.hide.is_none()
            && !at_home_doorstep
            && !slow_bare_handed
            && (self.dark || !hostile_close || critical)
            && hand_plug_heading
            && sprint_first
            && after_hit
            && climbing
            && supplies
            && armed_gate
            && low
            && high
            && action_ready
            && retry_ready
            && spot_ok
            && day_ok;
        // Pick the first failing clause, in the order the condition tests them.
        let dig_refusal = if !threatened || self.hide.is_some() {
            None
        } else if at_home_doorstep {
            Some("at_home_doorstep")
        } else if slow_bare_handed {
            Some("slow_bare_handed")
        } else if !hand_plug_heading {
            Some("no_hand_plug_heading")
        } else if !self.dark && hostile_close && !critical {
            Some("hostile_close")
        } else if mob_close_escape_first {
            Some("mob_close_escape_first")
        } else if !after_hit {
            Some("hurt_recently")
        } else if !climbing {
            Some("climbing_recently")
        } else if !supplies {
            Some("other")
        } else if !armed_gate {
            Some("other")
        } else if !low || !high {
            Some("height")
        } else if !action_ready {
            Some("waiting_next_action")
        } else if !retry_ready {
            Some("hide_retry_at")
        } else if !spot_ok {
            Some("spot_avoided")
        } else if !day_ok {
            Some("day_limit")
        } else {
            None
        };
        self.dig_refusal = dig_refusal;
        if start_ok        {
            let floor = (feet[1] - 3.).max(44.);
            self.hide = Some((now, floor, floor));
            self.pending_trail = None;
            if self.tree.is_some() {
                self.tree_threatened = true;
            }
            self.hide_start_pos = Some(feet);
            self.hide_cuts.clear();
            self.hide_at_floor = false;
            self.reset_surface_hold();
            self.clear_burrow_away();
            self.end_wait("hide_started", None, feet, now);
            self.end_dig_out("hide", feet, now);
            self.fallback_away = None;
            self.burrow_away_used = false;
            self.burrow_camped = false;
            self.burrow_camped_sent = false;
            self.surface_hold_limit_seconds = 240;
            self.surface_clear_since = None;
            self.hide_bend_steps = 0;
            self.hide_bend_from = None;
            self.hide_last_cell = None;
            self.hide_dig_heading = None;
            self.hide_dig_tried.clear();
            self.hide_seal_target = None;
            self.hide_entry_cell = None;
            self.hide_roof = None;
            self.hide_cap = None;
            self.hide_seal_since = None;
            self.hide_seal_retry = now;
            self.hide_sealed = false;
            self.hide_seal_column = None;
            self.hide_cap_mine_cell = None;
            self.plug_drop_until = None;
            self.hide_cap_shallow_sent = false;
            self.hide_deepen_to = None;
            self.boxed_in_sent = false;
            self.pit_swim = None;
            self.pit_swim_exclude = None;
            self.pit_swim_wet = false;
            self.pit_swim_dry_since = None;
            self.pit_swim_blocked.clear();
            self.hide_shuffles = 0;
            self.hide_threat_at = now;
            self.hide_heal_hold_at = None;
            self.hide_heal_hold_progress = None;
            self.reuse_pocket(stream, collisions, player, feet, now);
            self.events
                .push(serde_json::json!({"kind":"hide_started", "position":feet}));
        }
        // Breakout tunnel: two minutes without moving while recovery or a
        // goal is active means the step logic is cycling steps it cannot
        // execute (a notch, a crack, a camping mob). Tunnel straight at
        // the goal: mine the feet-level then head-level block ahead, then
        // walk into the cell. Any real movement resets the tracker.
        match self.still {
            Some((at, _))
                if (feet[0] - at[0]).hypot(feet[2] - at[2]) > 0.75
                    || (feet[1] - at[1]).abs() > 0.4 =>
            {
                self.still = Some((feet, now));
            }
            None => self.still = Some((feet, now)),
            _ => {}
        }
        let stuck_limit = if self.mine.is_none() && self.use_block.is_none() {
            Duration::from_secs(25)
        } else {
            Duration::from_secs(120)
        };
        let stuck = !self.in_closed_refuge
            && self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) >= stuck_limit);
        if stuck && self.hide.is_none() {
            // Direction: the current work goal, the refuge centre, or a default
            // heading when neither is set so a shelterless ledge still unsticks.
            let goal = self
                .goal
                .or_else(|| self.shelter.as_ref().map(|s| s.center()))
                .unwrap_or([feet[0], feet[1], feet[2] + 8.]);
            // Inside the active home the pocket breakout must not mine:
            // the tunnel twice cut through the finished enclosure and
            // reopened the refuge to the night swarm. Within the home
            // footprint only walking steps run, and the door is the
            // exit. Mining also selects the right tool below so a
            // carried sword is never ground down against stone.
            let home_inside = self.shelter.as_ref().is_some_and(|s| {
                let c = s.center();
                let near =
                    (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 4.5 && (feet[1] - c[1]).abs() <= 3.5;
                s.contains(feet) || near
            });
            {
                let base = feet.map(|v| v.floor() as i32);
                // Rotate headings when an attempt makes no movement:
                // the goal-aligned wall was re-chosen forever on a
                // spawn knob while its block could not be hit. Shuffling
                // between neighbouring cells keeps the memory: clearing
                // it on every cell change re-mined the same walls in a
                // two-cell loop on the crater rim.
                let near_old_cell = self.pocket_cell.is_some_and(|old| {
                    (old[0] - base[0]).abs() <= 2
                        && (old[1] - base[1]).abs() <= 2
                        && (old[2] - base[2]).abs() <= 2
                });
                if self.pocket_cell != Some(base) && !near_old_cell {
                    self.pocket_cell = Some(base);
                    self.boxed_in_sent = false;
                    self.pocket_tried.clear();
                    self.pocket_dir = None;
                    self.pocket_attempt_at = now;
                } else if now.saturating_sub(self.pocket_attempt_at) > Duration::from_secs(20) {
                    if let Some(d) = self.pocket_dir {
                        if !self.pocket_tried.contains(&d) {
                            self.pocket_tried.push(d);
                        }
                    }
                    self.pocket_attempt_at = now;
                    if self.pocket_tried.len() >= 4 {
                        self.pocket_tried.clear();
                    }
                }
                // Try every heading, most goal-aligned first: mine the
                // first walled one, else walk the first with standing
                // ground. Aiming only at the goal crossed open air over a
                // crack and walked nowhere.
                let mut dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
                dirs.sort_by_key(|(x, z)| {
                    let dot = *x as f32 * (goal[0] - feet[0]) + *z as f32 * (goal[2] - feet[2]);
                    std::cmp::Reverse((dot * 100.) as i32)
                });
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                for (ux, uz) in dirs {
                    if self.pocket_tried.contains(&(ux, uz)) {
                        continue;
                    }
                    let ahead = [base[0] + ux, base[2] + uz];
                    // A one-block step up is a walk, not a wall: mining
                    // the step block dug ramps into the crater rim
                    // instead of climbing them. Only drops stay capped
                    // at the old half-block limit.
                    let step = crate::play::observer::navigation::standing(
                        &world,
                        ahead[0] as f32 + 0.5,
                        ahead[1] as f32 + 0.5,
                        feet[1],
                    )
                    .filter(|p| {
                        p[1] - feet[1] <= 1.05
                            && feet[1] - p[1] <= 0.6
                            && crate::play::observer::navigation::passage(&world, feet, *p)
                                .is_some()
                    });
                    if let Some(p) = step {
                        self.pocket_dir = Some((ux, uz));
                        self.goal = Some(p);
                        self.note("Breaking out of a stuck pocket");
                        self.door_hands_off = true;
                        return true;
                    }
                    let lower = [ahead[0], base[1], ahead[1]];
                    let upper = [ahead[0], base[1] + 1, ahead[1]];
                    let upper_id = terrain::identifier(stream, collisions, upper);
                    let blocked = front_order(upper_id, upper, lower).into_iter().find(|p| {
                        terrain::identifier(stream, collisions, *p)
                            .is_some_and(|id| clearable(id) || soft_clearable(id))
                    });
                    if let Some(cell) = blocked {
                        // The drive guard would refuse this cut later, after
                        // twenty seconds waiting on a mine that never starts.
                        // Mark the heading tried now instead of flipping
                        // between refused headings every tick.
                        let own = self.own_structure_cells(stream.current_dimension());
                        if terrain::threatens_structure(stream, collisions, cell, &own) {
                            if !self.pocket_tried.contains(&(ux, uz)) {
                                self.pocket_tried.push((ux, uz));
                            }
                            self.pocket_dir = None;
                            self.pocket_attempt_at = now;
                            // With all four refused, keep the wait: the
                            // ordinary twenty-second retry clears the list.
                            continue;
                        }
                        self.pocket_dir = Some((ux, uz));
                        if home_inside {
                            // Walk another heading first; the enclosure
                            // walls stay intact.
                            continue;
                        }
                        close(player);
                        select_tool(
                            player,
                            if terrain::identifier(stream, collisions, cell)
                                .is_some_and(soft_clearable)
                            {
                                "_shovel"
                            } else {
                                "_pickaxe"
                            },
                        );
                        self.mine = Some(cell);
                        // Walk into the opening as it clears, as the
                        // dig-in steps do; without the goal the bot
                        // idled at the mouth until the next wedge.
                        self.goal =
                            Some([ahead[0] as f32 + 0.5, base[1] as f32, ahead[1] as f32 + 0.5]);
                        self.pursue(
                            super::super::strategy::Objective::Escape,
                            "Tunnelling out of a stuck pocket",
                        );
                        self.note("Tunnelling out of a stuck pocket");
                        self.door_hands_off = true;
                        return true;
                    }
                }
                // Before mining a drop, try a walkable natural step or a
                // shallow water column out of this pit.
                if self.pit_exit(stream, collisions, player, feet, base, &dirs, goal, now) {
                    return true;
                }
                // Open air on every side with the ground far below: a
                // high ledge. Drop diagonally, one mined front-below
                // block at a time, toward the goal, as the dig-in does.
                // Try every heading in goal order: the goal face may be
                // an unmineable structure wall (stone bricks here) with
                // a mineable block hidden below it, and aiming only at
                // that face re-chose an unreachable cell forever.
                let (ux, uz) = if (goal[0] - feet[0]).abs() >= (goal[2] - feet[2]).abs() {
                    ((goal[0] - feet[0]).signum() as i32, 0)
                } else {
                    (0, (goal[2] - feet[2]).signum() as i32)
                };
                let pit_own = self.own_structure_cells(stream.current_dimension());
                for (dx, dz) in dirs {
                    if self.pocket_tried.contains(&(dx, dz)) {
                        continue;
                    }
                    let front = [base[0] + dx, base[2] + dz];
                    let below_front = [front[0], base[1] - 1, front[1]];
                    // A solid block at feet or head height hides the block
                    // below it from the mining ray, so this branch re-aimed
                    // at an unreachable cell forever on a ledge. Clear the
                    // obstructing front block first, as a staircase does.
                    let head = [front[0], base[1] + 1, front[1]];
                    let mut guard_refused = false;
                    let front_blocked = front_order(
                        terrain::identifier(stream, collisions, head),
                        head,
                        [front[0], base[1], front[1]],
                    )
                    .into_iter()
                    .find(|p| {
                        terrain::identifier(stream, collisions, *p).is_some_and(|id| {
                            clearable(id)
                                || soft_clearable(id)
                                || (super::super::log(id)
                                    && !terrain::constructed_near(stream, collisions, *p, 2))
                        })
                    })
                    .filter(|cell| {
                        let refused = terrain::threatens_structure(stream, collisions, *cell, &pit_own);
                        guard_refused |= refused;
                        !refused
                    });
                    if let Some(cell) = front_blocked {
                        self.pocket_dir = Some((dx, dz));
                        if !home_inside {
                            close(player);
                            select_tool(
                                player,
                                if terrain::identifier(stream, collisions, cell)
                                    .is_some_and(soft_clearable)
                                {
                                    "_shovel"
                                } else {
                                    "_pickaxe"
                                },
                            );
                            self.mine = Some(cell);
                            self.goal = Some([
                                front[0] as f32 + 0.5,
                                base[1] as f32,
                                front[1] as f32 + 0.5,
                            ]);
                            self.pursue(
                                super::super::strategy::Objective::Escape,
                                "Dropping off a stuck ledge toward the goal",
                            );
                            self.note("Dropping off a stuck ledge toward the goal");
                            return true;
                        }
                    }
                    if terrain::identifier(stream, collisions, below_front)
                        .is_some_and(|id| clearable(id) || soft_clearable(id))
                        && {
                            let refused = terrain::threatens_structure(stream, collisions, below_front, &pit_own);
                            guard_refused |= refused;
                            !refused
                        }
                    {
                        self.pocket_dir = Some((dx, dz));
                        if !home_inside {
                            close(player);
                            select_tool(
                                player,
                                if terrain::identifier(stream, collisions, below_front)
                                    .is_some_and(soft_clearable)
                                {
                                    "_shovel"
                                } else {
                                    "_pickaxe"
                                },
                            );
                            self.mine = Some(below_front);
                            self.goal = Some([
                                front[0] as f32 + 0.5,
                                base[1] as f32,
                                front[1] as f32 + 0.5,
                            ]);
                            self.pursue(
                                super::super::strategy::Objective::Escape,
                                "Dropping off a stuck ledge toward the goal",
                            );
                            self.note("Dropping off a stuck ledge toward the goal");
                            return true;
                        }
                    }
                    if guard_refused && self.mine.is_none() && self.goal.is_none() {
                        if !self.pocket_tried.contains(&(dx, dz)) {
                            self.pocket_tried.push((dx, dz));
                        }
                    }
                }
                let front = [base[0] + ux, base[2] + uz];
                let below_front = [front[0], base[1] - 1, front[1]];
                if terrain::identifier(stream, collisions, below_front) == Some("minecraft:air") {
                    // Pick the safest cardinal drop (prefer water or smallest drop <= 6, never lava).
                    let mut best_drop: Option<([i32; 2], i32)> = None;
                    for (dx, dz) in [(ux, uz), (uz, ux), (-uz, -ux), (-ux, -uz)] {
                        let fx = base[0] + dx;
                        let fz = base[2] + dz;
                        let clear_body = [0, 1].into_iter().all(|dy| {
                            terrain::identifier(stream, collisions, [fx, base[1] + dy, fz])
                                .is_some_and(|id| id == "minecraft:air")
                        });
                        if !clear_body {
                            continue;
                        }
                        let mut landing: Option<i32> = None;
                        for dy in 1..=8 {
                            let Some(id) =
                                terrain::identifier(stream, collisions, [fx, base[1] - dy, fz])
                            else {
                                break;
                            };
                            if matches!(id, "minecraft:lava" | "minecraft:flowing_lava") {
                                landing = None;
                                break;
                            }
                            if matches!(id, "minecraft:water" | "minecraft:flowing_water") {
                                landing = Some(0);
                                break;
                            }
                            if id != "minecraft:air" {
                                if dy <= 7 {
                                    landing = Some(dy);
                                }
                                break;
                            }
                        }
                        if let Some(cost) = landing {
                            if best_drop.is_none_or(|(_, best)| cost < best) {
                                best_drop = Some(([fx, fz], cost));
                            }
                        }
                    }
                    let drop = best_drop.map(|(p, _)| p).unwrap_or(front);
                    self.goal = Some([
                        drop[0] as f32 + 0.5,
                        (base[1] - 1) as f32,
                        drop[1] as f32 + 0.5,
                    ]);
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Dropping off a stuck ledge toward the goal",
                    );
                    self.note("Dropping off a stuck ledge toward the goal");
                    return true;
                }
            }
            if self.pocket_tried.len() >= 4
                && self.mine.is_none()
                && self.goal.is_none()
                && !self.boxed_in_sent
            {
                self.boxed_in_sent = true;
                self.pocket_attempt_at = now + Duration::from_secs(60);
                let id = |p: [i32; 3]| {
                    terrain::identifier(stream, collisions, p)
                        .unwrap_or("unknown")
                        .to_owned()
                };
                let around = [(1, 0), (-1, 0), (0, 1), (0, -1)].map(|(dx, dz)| {
                    [
                        [base[0] + dx, base[1], base[2] + dz],
                        [base[0] + dx, base[1] + 1, base[2] + dz],
                        [base[0] + dx, base[1] + 2, base[2] + dz],
                    ]
                });
                let nearest = around
                    .iter()
                    .flatten()
                    .find(|cell| {
                        terrain::identifier(stream, collisions, **cell)
                            .is_some_and(terrain::is_constructed)
                    });
                self.events.push(serde_json::json!({
                    "kind": "boxed_in", "position": feet,
                    "neighbours": around.iter().map(|cells| cells.map(id)).collect::<Vec<_>>(),
                    "above_head": id([base[0], base[1] + 2, base[2]]),
                    "nearest_constructed": nearest.map(|cell| serde_json::json!({
                        "cell": cell, "identifier": id(*cell),
                        "offset": [cell[0] - base[0], cell[1] - base[1], cell[2] - base[2]],
                    })),
                }));
                return false;
            }
            if home_inside {
                // The refuge mouth is the way out; open it rather than
                // cutting the shell. A closed or unreadable door is
                // still worth one use attempt per stuck pass.
                if let Some(site) = &self.shelter {
                    if site.has_door(stream, collisions)
                        && site.door_open(stream, collisions) != Some(true)
                    {
                        self.use_block = Some((site.mouth, false));
                        self.note("Opening the refuge door to leave the stuck pocket");
                        return true;
                    }
                }
                // No walkable step and no door to open: hold in place
                // and let the next rotation reconsider instead of
                // destroying the home.
                return false;
            }
        }
        // A threat that followed the bot into the shaft deepens it: keep
        // digging down away from the swarm instead of holding a shaft a
        // zombie can drop into and win. Only a real following threat
        // deepens, never the synthetic night threat: that stayed on all
        // night and the bot dug a 20-block shaft at spawn and died in
        // it. Total deepening is capped at six blocks below the start
        // floor so the climb back out stays short.
        // A plugged shaft is never deepened: the mob outside is walled off.
        if followed && !self.hide_sealed && self.hide_deepen_to.is_none() {
            if let Some((started, floor, start_floor)) = self.hide {
                let lowest = (start_floor - 6.).max(44.);
                if feet[1] <= floor + 0.1 && floor > lowest {
                    self.hide = Some((started, (floor - 2.).max(lowest), start_floor));
                }
            }
        }
        let Some((_, floor_y, _)) = self.hide else {
            return false;
        };
        if feet[1] > floor_y + 0.1 {
            // Diagonal drop-in, the same geometry as staircase steps:
            // mining straight down from on top of a block never lands in
            // this driver, so clear the front-below block and drop into
            // the hole, one block at a time, toward the refuge.
            let base = feet.map(|v| v.floor() as i32);
            let goal = self.shelter.as_ref().map(|s| s.center()).unwrap_or([
                feet[0],
                feet[1],
                feet[2] - 8.,
            ]);
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            // Try every heading, most goal-aligned first: a single chosen
            // direction whose front-below cell hangs over a cave ended
            // the hide on the spot, and it restarted every second in
            // the spawn pit without ever digging. An already cut notch
            // outranks fresh soil: cutting a second notch while standing
            // beside an open one left the shaft open all night.
            let mut dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
            // Rank lexicographically: an already cut notch first, then
            // soft soil, then direction home. Adding a raw distance to
            // the bonuses let a far-away home outvote both: bare-handed
            // dig-ins a hundred blocks out picked stone while soil stood
            // beside them.
            // A notch this dig-in already cut from this cell and can enter
            // outranks every fresh heading, whatever the pack holds. Compute
            // it once so the sort and both preference pools agree.
            let own_cut = |ux: i32, uz: i32| {
                let front = [base[0] + ux, base[2] + uz];
                let below = [front[0], base[1] - 1, front[1]];
                terrain::identifier(stream, collisions, below) == Some("minecraft:air")
                    && self.hide_dug.contains(&below)
            };
            let rank_dirt = no_pickaxe && !plug_in_pack;
            dirs.sort_by_key(|(x, z)| {
                let cut = own_cut(*x, *z);
                let dirt = rank_dirt && Self::heading_dirt_plug(stream, collisions, base, *x, *z);
                let soft = Self::heading_soft(stream, collisions, base, *x, *z);
                let dot = (*x as f32 * (goal[0] - feet[0]) + *z as f32 * (goal[2] - feet[2])) as i32;
                std::cmp::Reverse((cut, dirt, soft, dot))
            });
            // Commit to one heading per standing cell. Re-pick only when the
            // base cell changes, or an enterable notch has gone unentered for
            // about eight seconds; then try each other heading once rather
            // than flipping as the raw position drifts between two notches.
            // The clock starts when the notch first opens, not when the
            // heading was chosen: cutting stone by hand takes far longer
            // than eight seconds and must not drop a half-cut notch.
            let clear = |p: [i32; 3]| {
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
            let enterable = |ux: i32, uz: i32| {
                let front = [base[0] + ux, base[2] + uz];
                clear([front[0], base[1] - 1, front[1]])
                    && clear([front[0], base[1], front[1]])
                    && clear([front[0], base[1] + 1, front[1]])
            };
            // Bare-handed, soil beats stone at any distance. Only skip a
            // stone heading when a soft one has a real step: with no soft
            // exit, keep digging stone rather than stranding the player.
            let bare_handed = no_pickaxe;
            let plug_in_pack_now = super::seal::carries_plug(player);
            let valid_step = |ux: i32, uz: i32| {
                self.heading_step(stream, collisions, &world, base, ux, uz)
                    .is_some()
            };
            let cut_valid: Vec<(i32, i32)> = dirs
                .iter()
                .copied()
                .filter(|&(ux, uz)| {
                    !self.hide_dig_tried.contains(&(ux, uz))
                        && own_cut(ux, uz)
                        && valid_step(ux, uz)
                })
                .collect();
            let dirt_valid: Vec<(i32, i32)> = if no_pickaxe && !plug_in_pack_now {
                dirs.iter()
                    .copied()
                    .filter(|&(ux, uz)| {
                        !self.hide_dig_tried.contains(&(ux, uz))
                            && !own_cut(ux, uz)
                            && Self::heading_dirt_plug(stream, collisions, base, ux, uz)
                            && valid_step(ux, uz)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let soft_valid: Vec<(i32, i32)> = if bare_handed {
                dirs.iter()
                    .copied()
                    .filter(|&(ux, uz)| {
                        !self.hide_dig_tried.contains(&(ux, uz))
                            && Self::heading_soft(stream, collisions, base, ux, uz)
                            && valid_step(ux, uz)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            // An own open notch wins outright; dirt ranking only applies
            // when there is no such notch from this standing cell.
            let preferred: &[(i32, i32)] = if !cut_valid.is_empty() {
                &cut_valid
            } else if !dirt_valid.is_empty() {
                &dirt_valid
            } else {
                &soft_valid
            };
            let mut recommit = false;
            let committed = match self.hide_dig_heading {
                Some((ux, uz, cell, enterable_at)) if cell == base => {
                    let enterable_at = if enterable(ux, uz) {
                        Some(enterable_at.unwrap_or(now))
                    } else {
                        // Blocked again (a placed block, a cave-in): restart
                        // the clock when it reopens.
                        None
                    };
                    self.hide_dig_heading = Some((ux, uz, cell, enterable_at));
                    if enterable_at.is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(8))
                    {
                        self.hide_dig_tried.push((ux, uz));
                        self.hide_dig_heading = None;
                        recommit = true;
                        None
                    } else {
                        Some((ux, uz))
                    }
                }
                _ => {
                    self.hide_dig_tried.clear();
                    self.hide_dig_heading = None;
                    recommit = true;
                    None
                }
            };
            let prefer_soft = !preferred.is_empty();
            let committed = committed.filter(|d| !prefer_soft || preferred.contains(d));
            if prefer_soft && committed.is_none() && self.hide_dig_heading.is_some() {
                // Committed to a stone heading while a soil, valid one exists.
                self.hide_dig_heading = None;
                recommit = true;
            }
            let committed = committed.or_else(|| {
                let pool: &[(i32, i32)] = if prefer_soft { preferred } else { &dirs };
                pool.iter()
                    .copied()
                    .find(|d| !self.hide_dig_tried.contains(d))
            });
            if recommit && let Some((ux, uz)) = committed {
                let at = enterable(ux, uz).then_some(now);
                self.hide_dig_heading = Some((ux, uz, base, at));
            }
            let mut ordered = Vec::with_capacity(4);
            if let Some(d) = committed {
                ordered.push(d);
            }
            let remaining: Vec<_> = dirs
                .iter()
                .copied()
                .filter(|d| !ordered.contains(d))
                .filter(|d| !prefer_soft || preferred.contains(d))
                .collect();
            ordered.extend(remaining);
            let mut chosen = None;
            let mut stepped = false;
            for (ux, uz) in ordered {
                let Some((cell, goal)) =
                    self.heading_step(stream, collisions, &world, base, ux, uz)
                else {
                    continue;
                };
                if terrain::identifier(stream, collisions, cell) != Some("minecraft:air") {
                    self.mine = Some(cell);
                }
                self.goal = Some(goal);
                chosen = Some((ux, uz));
                stepped = true;
                break;
            }
            if let Some((ux, uz)) = chosen
                && self
                    .hide_dig_heading
                    .is_none_or(|(cu, cuz, _, _)| (cu, cuz) != (ux, uz))
            {
                let at = enterable(ux, uz).then_some(now);
                self.hide_dig_heading = Some((ux, uz, base, at));
                self.hide_dig_tried.clear();
            }
            if !stepped
                && let Some((started, _, start_floor)) = self.hide
                && feet[1] <= start_floor + 1.5
            {
                // Water or hollow ground below a shaft that already hides the
                // player: stop here instead of climbing back into the open.
                // A deepening with no legal step from this cell ends here too:
                // leave the floor at the current height and unblock the seal,
                // but never deepen again from this cell.
                if self.hide_deepen_to.is_some() {
                    self.hide_deepen_to = None;
                    self.hide_deepen_blocked = Some(base);
                }
                self.hide = Some((started, feet[1], start_floor));
                return true;
            }
            if !stepped {
                // No legal cut from this cell: on the crater floor
                // the diggable soil is often one cell away, ringed
                // by pond water or stone, and ending the hide here
                // left the bot standing in the open while the swarm
                // closed. Walk one cell onto diggable soil and let
                // the step search retry from there; only a hide
                // that keeps failing gives up as before.
                if self.hide_shuffles < 6 {
                    let soil = dirs.iter().find(|&&(ux, uz)| {
                        let front = [base[0] + ux, base[2] + uz];
                        let body_clear = [0, 1].iter().all(|dy| {
                            matches!(
                                terrain::identifier(
                                    stream,
                                    collisions,
                                    [front[0], base[1] + dy, front[1]],
                                ),
                                Some(
                                    "minecraft:air"
                                        | "minecraft:short_grass"
                                        | "minecraft:tallgrass"
                                        | "minecraft:fern"
                                        | "minecraft:snow_layer"
                                )
                            )
                        });
                        body_clear
                            && terrain::identifier(
                                stream,
                                collisions,
                                [front[0], base[1] - 1, front[1]],
                            )
                            .is_some_and(soft_clearable)
                    });
                    if let Some(&(ux, uz)) = soil {
                        self.hide_shuffles = self.hide_shuffles.saturating_add(1);
                        self.goal = Some([
                            (base[0] + ux) as f32 + 0.5,
                            base[1] as f32,
                            (base[2] + uz) as f32 + 0.5,
                        ]);
                        self.pursue(
                            super::super::strategy::Objective::Escape,
                            "Seeking diggable ground to dig in",
                        );
                        self.note("Seeking diggable ground to dig in");
                        return true;
                    }
                }
                // A retreating bot starts this dig-in mid-jump: the block
                // under its feet is solid but it has no contact yet, so the
                // step search finds no legal cut and the old code ended the
                // hide within a second, leaving it in the night swarm. At
                // night (or once dusk has turned into night) there is no
                // better cover to walk to: hold where it is and retry the
                // step once it has landed instead of surfacing. Daytime
                // hides still give up so a stuck bot is not pinned forever.
                if self.dark || force {
                    let held = *self.hide_hold_since.get_or_insert(now);
                    if now.saturating_sub(held) >= Duration::from_secs(4) {
                        let own = self.own_structure_cells(stream.current_dimension());
                        let diggable = |p: [i32; 3]| {
                            terrain::identifier(stream, collisions, p)
                                .is_some_and(|id| terrain::natural_solid(id) && !terrain::is_constructed(id))
                                && terrain::first_constructed(stream, collisions, p, &own).is_none()
                                && (terrain::identifier(stream, collisions, [p[0], p[1] + 1, p[2]])
                                    == Some("minecraft:air"))
                        };
                        let below = [base[0], base[1] - 2, base[2]];
                        let side = dirs.iter().find_map(|&(ux, uz)| {
                            let p = [base[0] + ux, base[1], base[2] + uz];
                            diggable(p).then_some(p)
                        });
                        let cut = side.or_else(|| diggable(below).then_some(below));
                        if let Some(cell) = cut {
                            let block = terrain::identifier(stream, collisions, cell);
                            self.hide_hold_since = None;
                            self.hide_shuffles = 0;
                            self.mine = Some(cell);
                            self.mine_exact = true;
                            self.goal = None;
                            if cell[1] < base[1] {
                                self.hide_at_floor = false;
                            }
                            self.events.push(serde_json::json!({
                                "kind": "hide_hold_cut",
                                "cell": cell,
                                "block": block,
                                "position": feet,
                            }));
                            tracing::info!(cell = ?cell, ?block, "Cutting a 1x2 pocket after holding for footing");
                            self.pursue(super::super::strategy::Objective::Escape, "Cutting natural cover to seal the night hide");
                            return true;
                        }
                        if self.hide_shuffles < 12 {
                            let soil = dirs.iter().find(|&&(ux, uz)| {
                                let p = [base[0] + ux, base[1], base[2] + uz];
                                terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                                    .is_some_and(soft_clearable)
                            });
                            if let Some(&(ux, uz)) = soil {
                                self.hide_hold_since = None;
                                self.hide_shuffles = self.hide_shuffles.saturating_add(1);
                                self.goal = Some([
                                    (base[0] + ux) as f32 + 0.5,
                                    base[1] as f32,
                                    (base[2] + uz) as f32 + 0.5,
                                ]);
                                self.pursue(super::super::strategy::Objective::Escape, "Stepping onto diggable soil to finish the hide");
                                self.note("Stepping onto diggable soil to finish the hide");
                                return true;
                            }
                        }
                        if now.saturating_sub(held) >= Duration::from_secs(12) {
                            self.hide_hold_since = None;
                            self.hide = None;
                            self.avoid_spot(feet, now);
                            self.events.push(serde_json::json!({
                                "kind": "hide_ended", "reason": "no_step_hold_expired", "position": feet,
                            }));
                            return false;
                        }
                    }
                    self.goal = None;
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Holding for footing to finish the dig-in",
                    );
                    self.note("Holding for footing to finish the dig-in");
                    return true;
                }
                self.hide_hold_since = None;
                self.hide = None;
                self.avoid_spot(feet, now);
                self.hide_retry_at = now + Duration::from_secs(1);
                self.events.push(
                    serde_json::json!({"kind":"hide_ended", "reason":"no_step", "position":feet}),
                );
                if self.burrow_away_used {
                    self.events.push(serde_json::json!({
                        "kind":"hide_ended", "reason":"burrow_away", "position":feet,
                    }));
                }
                self.dig_refusal = Some("no_step");
                return false;
            }
            self.pursue(super::super::strategy::Objective::Escape, DIGGING_IN);
            self.note(DIGGING_IN);
        } else {
            // At the floor with a real threat still following, an
            // open-top shaft is a shooting gallery: skeletons at the
            // mouth and zombies dropping in killed the bot in its
            // hide. Bend the shaft sideways a few cells so the mouth
            // loses line of sight, then hold there.
            let base = feet.map(|v| v.floor() as i32);
            if self.hide_bend_from.is_some_and(|c| c != base) {
                self.hide_bend_steps = self.hide_bend_steps.saturating_add(1);
                self.hide_bend_from = None;
            }
            if let Some(away) = self.burrow_away.as_mut() {
                if away.last_cell != base {
                    away.came_from = Some(away.last_cell);
                    away.cells = away.cells.saturating_add(1);
                    away.last_cell = base;
                    away.heading = None;
                }
            }
            let mut bent = false;
            let bend_goal = if self.burrow_away.is_some() {
                goal_here
            } else if burrowing {
                self.burrow_goal(stream, feet)
            } else {
                self.shelter.as_ref().map(|s| s.center()).unwrap_or([
                    feet[0],
                    feet[1],
                    feet[2] - 8.,
                ])
            };
            let bend_budget: u8 = if self.decoy_active {
                8
            } else if self.burrow_away.is_some() {
                14
            } else if burrowing {
                64
            } else {
                3
            };
            // A mob is out of sight the moment the plug goes in. Ending the
            // burrow on that alone walked a dying player back to a witch.
            // Check the surface as the quiet exit above does: the stale quiet
            // timer cannot tell a mob camped above from one that left.
            let safe_to_surface = !threatened
                && !stay_under
                && self.decoy_near(stream, feet).is_none()
                && !healing_hold
                && now.saturating_sub(self.hide_threat_at) >= Duration::from_secs(30)
                && !self.holds_for_surface(stream, collisions, feet, now, starving, player);
            // Surfacing beside the burrow target ends the dig: normal
            // gathering and recovery take over at the wood area. Only
            // surface when quiet; a visible swarm keeps the cover on.
            if burrowing && self.burrow_away.is_none() && safe_to_surface && arrived {
                self.hide = None;
                self.clear_burrow_away();
                self.hide_retry_at = now + Duration::from_secs(10);
                self.events.push(
                    serde_json::json!({"kind":"hide_ended", "reason":"burrow_reached_goal_area", "position":feet}),
                );
                return false;
            }
            // A burrow that already covered its full budget without
            // reaching the target must not hold a starving bot under
            // ground forever: once the surface is quiet, end the hide
            // where it is and let terrain recovery walk the rest.
            // Not before full day: the burrow is the night's cover.
            if burrowing
                && self.burrow_away.is_none()
                && safe_to_surface
                && self.hide_bend_steps >= bend_budget
            {
                self.hide = None;
                self.hide_retry_at = now + Duration::from_secs(10);
                self.events.push(
                    serde_json::json!({"kind":"hide_ended", "reason":"burrow_budget_spent", "position":feet}),
                );
                return false;
            }
            // Waiting still costs no hunger. Tunnelling all night wore out the
            // only pickaxe and could have opened onto a hillside.
            let dig_on = burrowing && (!stay_under || self.decoy_active) && !arrived;
            if self.burrow_away.is_some()
                && arrived
                && {
                    let cells = self.trail.cells.clone();
                    self.surface_hold_threat(
                        stream, collisions, feet, self.dark, self.health_fraction.unwrap_or(1.), &cells,
                    ).is_some()
                }
                && self
                    .burrow_away
                    .as_ref()
                    .is_some_and(|b| (feet[0] - b.goal[0]).hypot(feet[2] - b.goal[2]) <= 3.)
            {
                self.end_burrow_away(stream, feet, now, "goal");
                return false;
            }
            if self.burrow_away.is_some()
                && let Some(reason) = self.advance_burrow_away(stream, collisions, player, feet, now)
            {
                // The hold has already expired, so the normal quiet exit runs
                // from this place on the next tick; do not end the hide here.
                // Dusk keeps the seal and owns this tick instead.
                self.clear_burrow_away();
                return reason == "dusk";
            }
            if ((followed && !self.hide_sealed) || dig_on || self.burrow_away.is_some())
                && self.hide_bend_steps < bend_budget
            {
                let goal = bend_goal;
                let mut dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
                let no_pickaxe = count(player, |id| id.ends_with("_pickaxe")) == 0;
                let back = self.burrow_away.as_ref().and_then(|b| {
                    let old = b.came_from?;
                    let dx = base[0] - old[0];
                    let dz = base[2] - old[2];
                    ((dx.abs() + dz.abs()) == 1).then_some((-dx, -dz))
                });
                let tunnelling = self.burrow_away.is_some();
                let chosen = self.burrow_away.as_ref().and_then(|b| b.heading);
                let keep = chosen.filter(|(from, _, _)| *from == base);
                dirs.sort_by_key(|(x, z)| {
                    let dot = *x as f32 * (goal[0] - feet[0]) + *z as f32 * (goal[2] - feet[2]);
                    if tunnelling {
                        let preferred = keep.is_some_and(|(_, hx, hz)| hx == *x && hz == *z);
                        let soft = if no_pickaxe {
                            self.soft_cut_heading(stream, collisions, base, *x, *z)
                        } else {
                            true
                        };
                        std::cmp::Reverse((preferred, soft, (dot * 100.) as i32))
                    } else {
                        std::cmp::Reverse((false, false, (dot * 100.) as i32))
                    }
                });
                for (ux, uz) in dirs {
                    if tunnelling
                        && !self.usable_burrow_heading(
                            stream,
                            collisions,
                            base,
                            ux,
                            uz,
                            back,
                            no_pickaxe,
                        )
                    {
                        continue;
                    }
                    if back == Some((ux, uz)) {
                        continue;
                    }
                    let front = [base[0] + ux, base[2] + uz];
                    let below_front = [front[0], base[1] - 1, front[1]];
                    // Never bend back into the sealed corner: reopening
                    // the plug would hand the follower the shaft again.
                    if self.hide_seal_target == Some([front[0], base[1] + 1, front[1]])
                        || self.hide_seal_target == Some([front[0], base[1], front[1]])
                        || self.hide_seal_target == Some(below_front)
                    {
                        continue;
                    }
                    if !terrain::identifier(stream, collisions, below_front)
                        .is_some_and(terrain::natural_solid)
                    {
                        continue;
                    }
                    let feet_cell = [front[0], base[1], front[1]];
                    let head_cell = [front[0], base[1] + 1, front[1]];
                    let feet_id = terrain::identifier(stream, collisions, feet_cell);
                    let head_id = terrain::identifier(stream, collisions, head_cell);
                    let passable = |id: Option<&str>| {
                        matches!(
                            id,
                            Some(
                                "minecraft:air"
                                    | "minecraft:short_grass"
                                    | "minecraft:tallgrass"
                                    | "minecraft:fern"
                                    | "minecraft:snow_layer"
                            )
                        )
                    };
                    let blocked = if feet_id.is_some_and(|id| clearable(id) || soft_clearable(id)) {
                        // A full head-height block hides the feet block
                        // from the mining ray, so it goes first.
                        let head_first = head_id.is_some_and(|id| {
                            (clearable(id) || soft_clearable(id)) && !thin_cover(id)
                        });
                        Some(if head_first { head_cell } else { feet_cell })
                    } else if passable(feet_id)
                        && head_id.is_some_and(|id| clearable(id) || soft_clearable(id))
                    {
                        Some(head_cell)
                    } else {
                        None
                    };
                    if let Some(cell) = blocked {
                        if !self.may_open(stream, collisions, cell) {
                            continue;
                        }
                        self.mine = Some(cell);
                    } else if !passable(feet_id) || !passable(head_id) {
                        continue;
                    }
                    self.goal =
                        Some([front[0] as f32 + 0.5, base[1] as f32, front[1] as f32 + 0.5]);
                    if tunnelling {
                        if let Some(away) = self.burrow_away.as_mut() {
                            away.heading = Some((base, ux, uz));
                        }
                    }
                    bent = true;
                    break;
                }
            }
            if bent {
                if self.hide_bend_from.is_none() {
                    self.hide_bend_from = Some(base);
                }
                if burrowing {
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Burrowing a covered path toward food and wood",
                    );
                    self.note("Burrowing a covered path toward food and wood");
                } else {
                    self.pursue(
                        super::super::strategy::Objective::Escape,
                        "Bending the hide shaft out of sight",
                    );
                    self.note("Bending the hide shaft out of sight");
                }
            } else if self.burrow_away.is_some()
                && no_pickaxe
                && ![(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
                    let back = self.burrow_away.as_ref().and_then(|b| b.came_from).map(|old| {
                        let dx = base[0] - old[0];
                        let dz = base[2] - old[2];
                        (-dx, -dz)
                    });
                    self.usable_burrow_heading(
                        stream,
                        collisions,
                        base,
                        dx,
                        dz,
                        back,
                        no_pickaxe,
                    )
                })
            {
                self.end_burrow_away(stream, feet, now, "no_soft_heading");
                if self.decoy_camped || self.burrow_camped {
                    // The cover still has a mob or attacker beside it: keep
                    // the seal and let the normal hold rules decide next tick.
                    self.goal = None;
                    self.pursue(super::super::strategy::Objective::Escape, HIDING);
                    self.note(HIDING);
                    return true;
                }
                self.events.push(serde_json::json!({
                    "kind":"hide_ended", "reason":"burrow_away", "position":feet,
                }));
                self.hide = None;
                self.hide_retry_at = now + Duration::from_secs(3);
                return false;
            } else if dig_on {
                // No mineable or walkable heading on any side. If the
                // surface has been quiet for a while and the bot is not
                // moving, holding here cannot help: end the hide and let
                // the stuck-pocket breakout above take over.
                if !threatened
                    && self.still.is_some_and(|(_, since)| {
                        now.saturating_sub(since) >= Duration::from_secs(45)
                    })
                {
                    self.hide = None;
                    self.hide_retry_at = now + Duration::from_secs(10);
                    self.events.push(
                        serde_json::json!({"kind":"hide_ended", "reason":"burrow_no_heading", "position":feet}),
                    );
                    if self.burrow_away_used {
                        self.events.push(serde_json::json!({
                            "kind":"hide_ended", "reason":"burrow_away", "position":feet,
                        }));
                    }
                    return false;
                }
                self.goal = None;
                self.pursue(
                    super::super::strategy::Objective::Escape,
                    "Holding in the burrow until a heading opens",
                );
                self.note("Holding in the burrow until a heading opens");
            } else {
                self.goal = None;
                self.pursue(super::super::strategy::Objective::Escape, HIDING);
                self.note(HIDING);
            }
        }
        if let Some(cell) = self.mine {
            self.remember_cut(cell);
            let soft = terrain::identifier(stream, collisions, cell).is_some_and(soft_clearable);
            select_tool(player, if soft { "_shovel" } else { "_pickaxe" });
        }
        true
    }

    /// Give up a dig-in whose shaft stays flooded. Floating, the player cannot
    /// hold one block in view long enough to dig on, and the dig-in keeps the
    /// way out of water from running.
    pub(in super::super) fn leave_flooded_shaft(
        &mut self,
        in_water: bool,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.hide.is_none() {
            self.hide_flooded = None;
            return;
        }
        let since = match self.hide_flooded {
            // Bobbing clear of the surface is still the same flood.
            Some((since, last)) if now.saturating_sub(last) <= Duration::from_secs(2) => since,
            _ if in_water => now,
            _ => {
                self.hide_flooded = None;
                return;
            }
        };
        if in_water {
            self.hide_flooded = Some((since, now));
        }
        if now.saturating_sub(since) >= Duration::from_secs(8) {
            self.hide = None;
            self.hide_flooded = None;
            // Cover may be needed again at once, only not in this spot.
            self.avoid_spot(feet, now);
            self.hide_retry_at = now + Duration::from_secs(3);
            self.events.push(
                serde_json::json!({"kind":"hide_ended", "reason":"flooded", "position":feet}),
            );
        }
    }

    /// When wedged underwater under a cave ceiling for >= 15 s with no bank,
    /// mine directly through the overhead ceiling or side wall to create an air
    /// pocket and escape instead of floating in place indefinitely.
    pub(in super::super) fn break_out_of_water(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        match self.still {
            Some((at, _))
                if (feet[0] - at[0]).hypot(feet[2] - at[2]) > 0.75
                    // Treading water bobs most of a block up and down.
                    || (feet[1] - at[1]).abs() > 1.5 =>
            {
                self.still = Some((feet, now));
            }
            None => self.still = Some((feet, now)),
            _ => {}
        }
        let wedged = self
            .still
            .is_some_and(|(_, since)| now.saturating_sub(since) >= Duration::from_secs(15));
        if !wedged {
            self.water_cell = None;
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let lava_free = |p: [i32; 3]| {
            [
                [0, 0, 0],
                [1, 0, 0],
                [-1, 0, 0],
                [0, 0, 1],
                [0, 0, -1],
                [0, 1, 0],
            ]
            .into_iter()
            .all(|d| {
                world
                    .block_physics([p[0] + d[0], p[1] + d[1], p[2] + d[2]])
                    .is_ok_and(|s| {
                        s.layers
                            .iter()
                            .all(|l| !l.flags.contains(sim::BlockPhysicsFlags::LAVA))
                    })
            })
        };
        let mut candidates = vec![
            [base[0], base[1] + 2, base[2]],
            [base[0], base[1] + 1, base[2]],
        ];
        let id_at = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let surface = (-2..=2)
            .rev()
            .map(|dy| base[1] + dy)
            .find(|y| {
                matches!(
                    id_at([base[0], *y, base[2]]),
                    Some("minecraft:water" | "minecraft:flowing_water")
                )
            })
            .filter(|y| id_at([base[0], y + 1, base[2]]) == Some("minecraft:air"));
        if let Some(y) = surface {
            // Open air above the water: cut a step two high just over the
            // waterline, lower block first, so the bot can climb out onto it.
            candidates.clear();
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                let step = [1, 2].map(|dy| [base[0] + dx, y + dy, base[2] + dz]);
                if step.iter().all(|&p| id_at(p) == Some("minecraft:air")) {
                    // One open step is the way out; more cutting only holds
                    // the bot in the water beside it.
                    self.water_cell = None;
                    return false;
                }
                if step.iter().all(|&p| {
                    id_at(p).is_some_and(|id| {
                        id == "minecraft:air" || clearable(id) || soft_clearable(id)
                    })
                }) {
                    candidates.extend(step);
                }
            }
        } else {
            for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
                candidates.push([base[0] + dx, base[1] + 2, base[2] + dz]);
                candidates.push([base[0] + dx, base[1] + 1, base[2] + dz]);
                candidates.push([base[0] + dx, base[1], base[2] + dz]);
            }
        }
        let eye = sim::Vec3::new(
            f64::from(feet[0]),
            f64::from(feet[1]) + 1.62,
            f64::from(feet[2]),
        );
        // Bobbing changes which block is nearest and which is in view several
        // times a second, and every switch restarts the mining. Stay on the
        // chosen block until it is gone; only then pick the next one.
        let pinned = self.water_cell.filter(|&p| {
            let reach = sim::Vec3::new(p[0] as f64 + 0.5, p[1] as f64 + 0.5, p[2] as f64 + 0.5);
            terrain::identifier(stream, collisions, p)
                .is_some_and(|id| clearable(id) || soft_clearable(id))
                && (reach - eye).length_squared().sqrt()
                    <= f64::from(super::super::INTERACTION_DISTANCE)
        });
        let target = pinned.or_else(|| {
            candidates.into_iter().find(|&p| {
                if self
                    .rejected
                    .iter()
                    .any(|(cell, until)| *cell == p && *until > now)
                {
                    return false;
                }
                if !terrain::identifier(stream, collisions, p)
                    .is_some_and(|id| clearable(id) || soft_clearable(id))
                    || !lava_free(p)
                    || !natural_surroundings(stream, collisions, p)
                {
                    return false;
                }
                let aim = sim::Vec3::new(p[0] as f64 + 0.5, p[1] as f64 + 0.5, p[2] as f64 + 0.5);
                let delta = aim - eye;
                let dist = delta.length_squared().sqrt();
                dist > 0.01
                    && dist <= f64::from(super::super::INTERACTION_DISTANCE)
                    && world
                        .block_interaction_ray_current(
                            eye,
                            delta * (1.0 / dist),
                            f64::from(super::super::INTERACTION_DISTANCE),
                        )
                        .ok()
                        .flatten()
                        .is_some_and(|hit| hit.block_pos == p)
            })
        });
        self.water_cell = target;
        let Some(cell) = target else {
            return false;
        };
        let is_soil = terrain::identifier(stream, collisions, cell).is_some_and(|id| {
            id.contains("dirt")
                || id.contains("grass")
                || id.contains("sand")
                || id.contains("gravel")
        });
        select_tool(player, if is_soil { "_shovel" } else { "_pickaxe" });
        self.mine = Some(cell);
        self.mine_exact = true;
        self.pursue(
            super::super::strategy::Objective::Escape,
            "Mining out of a flooded cave pocket",
        );
        self.note("Mining out of a flooded cave pocket");
        true
    }
}
