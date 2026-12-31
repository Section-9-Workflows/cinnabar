//! Brain-selected survival actions. See the launcher NOTICE for upstream credits.
use super::{Gear, Objective, count, menu, outfit, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries as Blocks;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::time::Duration;

mod evidence;
mod pocket_gate;

const STALL: Duration = Duration::from_secs(5);
const CLEAR: f32 = 7.;
/// Hard per-episode cap on server-confirmed placed-block breaks during a
/// basin escape (owner's builds rule).
pub(super) const BASIN_ESCAPE_PLACED_CAP: usize = 6;
/// Per-retry round limit on server-confirmed placed-block breaks during a
/// basin escape.
pub(super) const BASIN_ESCAPE_ROUND_LIMIT: usize = 3;

/// Containers that basin escape must never break.
pub(super) fn is_protected_container(block: &str) -> bool {
    matches!(
        block,
        "minecraft:chest"
            | "minecraft:trapped_chest"
            | "minecraft:ender_chest"
            | "minecraft:barrel"
            | "minecraft:shulker_box"
    )
}

#[derive(Default)]
pub(super) struct Survival {
    action: Option<Duration>,
    exposure: Option<evidence::Exposure>,
    anchor: Option<([f32; 3], Duration)>,
    stuck: bool,
    edge: Option<[f32; 3]>,
    reflex: Option<&'static str>,
    step: Option<[f32; 3]>,
    executor_ran_frame: bool,
    executor_ran_tick: Option<u64>,
    last_jump: Duration,
    light_scan: Duration,
    dark_floor: bool,
    doorway: Option<([i32; 3], Duration)>,
    /// Tick and walk step of the doorway owner's approach to its closed door.
    door_approach: Option<(Option<u64>, [f32; 3])>,
    door_approach_log_at: Option<Duration>,
    pub(super) door_restore: super::shelter::DoorRestore,
    pub(super) table_mover: super::shelter::TableMover,
    pub(super) landing_fill: super::shelter::LandingFill,
    pub(super) night_work: super::shelter::NightWork,
    yielded_to_retreat: bool,
    player_fight_log_at: std::cell::Cell<Option<Duration>>,
    player_door_log_at: Option<Duration>,
    player_sneak_log_at: Option<Duration>,
    decoy_unavailable_log_at: Option<Duration>,
    pocket_roof: Option<PocketRoof>,
    /// The player ended up outside any walled cell after a failed roof, so
    /// the older hide fallback in `tick_night_pocket` keeps this episode.
    pocket_hide_fallback: bool,
    pocket_gate: pocket_gate::PocketGate,
    /// Fill mined from inside the shell when a plug, reserve or pocket seal is short.
    pub(super) inside_fill: super::shelter::InsideFill,
    /// Daylight relocation away from room 0.
    pub(super) expedition: super::shelter::Expedition,
    /// When a dawn opening first held for a hostile with line of sight.
    pub(super) pocket_exit_hold_since: Option<Duration>,
    pub(super) pocket_exit_hold_log_at: Option<Duration>,
    /// Health and start time of the current pocket dawn exit.
    pub(super) pocket_exit_health: Option<f32>,
    pub(super) pocket_exit_started_at: Option<Duration>,
    /// Stair side chosen away from the last opening threat.
    pub(super) pocket_exit_away: Option<(i32, i32)>,
    /// Hostile still near when the dawn hold bound expired. The exit then
    /// leaves by the far side and does not start a second hold.
    pub(super) pocket_exit_bound_threat: Option<super::shelter::ExitThreat>,
    /// Last other player seen inside the dawn-exit player range: name,
    /// distance, position and when it was seen.
    pub(super) pocket_exit_player_seen: Option<(String, f32, [f32; 3], Duration)>,
}

/// How long step 5 retries a missing roof face against the anchored roof.
const ROOF_RETRY: Duration = Duration::from_secs(4);
/// Length of one reseal round after the retries fail.
const ROOF_RESEAL_ROUND: Duration = Duration::from_secs(10);
/// Extra blocks a reseal may dig below the planned pocket floor.
const ROOF_DEEPEN_LIMIT: u8 = 2;
/// Above this lift the player's head is inside the roof cell.
const ROOF_LIFT_CLEARANCE: f32 = 0.2;

/// Ceiling of the dig-down pocket, fixed when the dig begins, and the
/// recovery state used when that ceiling cannot be sealed at night.
#[derive(Clone, Copy)]
struct PocketRoof {
    cell: [i32; 3],
    /// False after a decoy burrow: the roof follows the feet until a miss.
    pinned: bool,
    reason: &'static str,
    miss_since: Option<Duration>,
    logged_at: Duration,
    retries: u32,
    reseal_round: u32,
    round_since: Duration,
    deepen_since: Option<Duration>,
    deepened: u8,
}

impl PocketRoof {
    fn at(cell: [i32; 3], pinned: bool) -> Self {
        Self {
            cell,
            pinned,
            reason: "",
            miss_since: None,
            logged_at: Duration::ZERO,
            retries: 0,
            reseal_round: 0,
            round_since: Duration::ZERO,
            deepen_since: None,
            deepened: 0,
        }
    }

    /// Forget one recovery episode and keep the ceiling and the dig budget.
    fn settled(self) -> Self {
        Self {
            deepened: self.deepened,
            ..Self::at(self.cell, self.pinned)
        }
    }
}

/// Horizontal distance for movement progress.
fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

/// Read the server ignition bit before selecting or striking a creeper.
pub(in crate::play) fn ignited(actor: &client_world::ActorSnapshot) -> bool {
    use protocol_ids::{ActorDataKey, ActorFlag};
    matches!(&actor.kind, protocol::ActorKind::Entity{identifier} if identifier.as_ref()=="minecraft:creeper")
        && matches!(actor.metadata.get(&ActorDataKey::Flags.wire_value()),
            Some(protocol::ActorMetadataValue::Flags(flags) | protocol::ActorMetadataValue::FlagsExtended(flags))
            if flags & (1_u64 << ActorFlag::Ignited.wire_value()) != 0)
}

/// Read the live actor list between brain observations.
fn creeper(stream: &WorldStream, feet: [f32; 3], lit_only: bool) -> Option<[f32; 3]> {
    stream
        .authority()
        .remote_actors()
        .filter(|a| {
            matches!(&a.kind, protocol::ActorKind::Entity { identifier }
            if identifier.as_ref() == "minecraft:creeper")
        })
        .filter(|a| !a.life().dead && (!lit_only || ignited(a)))
        .map(|a| a.position)
        .filter(|p| distance(*p, feet).hypot(p[1] - feet[1]) < CLEAR)
        .min_by(|a, b| distance(*a, feet).total_cmp(&distance(*b, feet)))
}

/// Detect contact with hazardous blocks, including water at eye height.
fn hazard(stream: &WorldStream, blocks: &Blocks, feet: [f32; 3]) -> Option<&'static str> {
    let at = |dy: f32| {
        terrain::identifier(
            stream,
            blocks,
            [feet[0], feet[1] + dy, feet[2]].map(|v| v.floor() as i32),
        )
    };
    let head = at(protocol::PLAYER_NETWORK_OFFSET);
    for id in [at(0.05), head].into_iter().flatten() {
        match id {
            "minecraft:lava" | "minecraft:flowing_lava" => return Some("lava"),
            "minecraft:fire" | "minecraft:soul_fire" => return Some("fire"),
            _ => {}
        }
    }
    if matches!(head, Some("minecraft:water" | "minecraft:flowing_water")) {
        return Some("submerged");
    }
    if head.is_some_and(terrain::natural_solid) {
        return Some("suffocating");
    }
    stream
        .authority()
        .actor(stream.local_player_runtime_id())
        .is_some_and(|a| a.is_on_fire())
        .then_some("fire")
}

/// Check the full player sweep before moving away from a threat. This also
/// admits grass, slabs and uneven ground where the body still fits.
fn backstep(
    stream: &WorldStream,
    blocks: &Blocks,
    feet: [f32; 3],
    threat: [f32; 3],
) -> Option<[f32; 3]> {
    use crate::play::observer::navigation::{PLANNED_DROP, passage_with_drop, standing_with_drop};
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        blocks.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let mut best = None;
    let d = distance(feet, threat);
    for dx in -1..=1 {
        for dz in -1..=1 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let x = feet[0].floor() + dx as f32 + 0.5;
            let z = feet[2].floor() + dz as f32 + 0.5;
            let gain = (x - threat[0]).hypot(z - threat[2]) - d;
            if gain <= 0. {
                continue;
            }
            let Some(goal) = standing_with_drop(&world, x, z, feet[1], PLANNED_DROP) else {
                continue;
            };
            let bad = |cell| {
                terrain::identifier(stream, blocks, cell).is_none_or(|id| {
                    matches!(
                        id,
                        "minecraft:fire"
                            | "minecraft:soul_fire"
                            | "minecraft:lava"
                            | "minecraft:flowing_lava"
                            | "minecraft:magma"
                            | "minecraft:cactus"
                            | "minecraft:campfire"
                            | "minecraft:soul_campfire"
                            | "minecraft:sweet_berry_bush"
                    )
                })
            };
            if [0.25, 0.5, 0.75, 1.].into_iter().any(|f| {
                let x = (feet[0] + (x - feet[0]) * f).floor() as i32;
                let z = (feet[2] + (z - feet[2]) * f).floor() as i32;
                let y = feet[1].max(goal[1]).floor() as i32;
                (y - 1..=y + 1).any(|h| bad([x, h, z]))
            }) || bad([
                x.floor() as i32,
                (goal[1] - 0.01).floor() as i32,
                z.floor() as i32,
            ]) || bad(goal.map(|v| v.floor() as i32))
            {
                continue;
            }
            let Some(jump) = passage_with_drop(&world, feet, goal, PLANNED_DROP) else {
                continue;
            };
            let score = gain - if jump { 0.45 } else { 0. } - (feet[1] - goal[1]).max(0.) * 0.12;
            if best.is_none_or(|(old, _)| score > old) {
                best = Some((score, goal));
            }
        }
    }
    best.map(|(_, goal)| goal)
}

/// Choose a loaded, dry landing without cutting any terrain.
fn step(
    stream: &WorldStream,
    blocks: &Blocks,
    feet: [f32; 3],
    away: Option<[f32; 3]>,
    burning: bool,
) -> Option<[f32; 3]> {
    let [x, y, z] = feet.map(|v| v.floor() as i32);
    let id = |cell| terrain::identifier(stream, blocks, cell);
    let mut best = None;
    for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        for dy in [0, 1, -1] {
            let p = [x + dx, y + dy, z + dz];
            let water =
                burning && matches!(id(p), Some("minecraft:water" | "minecraft:flowing_water"));
            if (!water && id(p) != Some("minecraft:air"))
                || id([p[0], p[1] + 1, p[2]]) != Some("minecraft:air")
                || !id([p[0], p[1] - 1, p[2]]).is_some_and(terrain::shelter_shell_solid)
                || (dy == 1 && id([x, y + 2, z]) != Some("minecraft:air"))
            {
                continue;
            }
            let goal = [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5];
            let gain = away.map_or(0., |a| distance(goal, a) - distance(feet, a));
            if away.is_some() && gain <= 0. {
                continue;
            }
            let score = gain - dy.abs() as f32 * 0.2 + if water { 10. } else { 0. };
            if best.is_none_or(|(s, _)| score > s) {
                best = Some((score, goal));
            }
        }
    }
    best.map(|(_, p)| p)
}

impl Gear {
    /// Return the current override separately from the brain's offers.
    pub(in crate::play) fn reflex_reason(&self) -> Option<&'static str> {
        self.survival.reflex
    }

    /// Nearest active player attacker within `max_dist` metres from `menu_state.threats`.
    pub(super) fn near_player_attacker(&self, max_dist: f64) -> Option<(String, f64, Option<u64>)> {
        self.menu_state
            .threats
            .iter()
            .filter(|t| t["kind"].as_str() == Some("player"))
            .filter_map(|t| {
                let dist = t["distance"].as_f64()?;
                (dist <= max_dist).then(|| {
                    (
                        t["name"].as_str().unwrap_or("player").to_owned(),
                        dist,
                        t["runtime_id"].as_u64(),
                    )
                })
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Rate-limited log when the menu suppresses `fight` against a player attacker.
    pub(super) fn note_player_fight_suppressed(
        &self,
        actor: &str,
        runtime_id: Option<u64>,
        distance: f64,
        now: Duration,
    ) {
        if self
            .survival
            .player_fight_log_at
            .get()
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(5))
        {
            return;
        }
        self.survival.player_fight_log_at.set(Some(now));
        tracing::info!(
            actor,
            runtime_id,
            distance,
            "Menu suppressed fight offer against player attacker"
        );
    }

    /// True when the player is inside room 0, no hostile is inside room 0,
    /// room 0 has a door or doorway plug, and a player attacker is within 16 m.
    fn inside_room_0_for_player_hold(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
    ) -> Option<(String, f64, Option<u64>)> {
        let attacker = self.near_player_attacker(16.0)?;
        let site = self.shelter.as_ref()?;
        if site.dimension != stream.current_dimension() {
            return None;
        }
        let mouth = site.mouth;
        let head = [mouth[0], mouth[1] + 1, mouth[2]];
        let vestibule = site.cell(1, 0, 0);
        let inside = site.cell(2, 0, 0);
        let feet_cell = feet.map(|v| v.floor() as i32);
        let inside_now = feet_cell != mouth
            && (site.contains(feet) || feet_cell == vestibule || feet_cell == inside);
        if !inside_now || self.room_0_has_hostile(mouth, head) {
            return None;
        }
        let has_door = site.has_door(stream, collisions);
        let plugged = !has_door
            && !self.home_adopted_now()
            && [head, mouth]
                .into_iter()
                .any(|c| self.own_home_mouth_plug(stream, collisions, c));
        (has_door || plugged).then_some(attacker)
    }

    /// Keep the proposed action distinct from the one that actually ran.
    pub(in crate::play) fn survival_proposals(&self, menu: &[Value]) -> Vec<Value> {
        let mut proposals: Vec<_> = menu
            .iter()
            .filter(|v| v["params"]["survival_skill"].is_string())
            .map(|v| {
                json!({"source":"survival_mode","id":v["id"],"params":v["params"],
                "reason":v["reason"],"offered":true})
            })
            .collect();
        if let Some(reason) = self.reflex_reason() {
            let id = "flee";
            let skill = if reason == "creeper_fuse" {
                "flee"
            } else {
                "self_preservation"
            };
            proposals.push(
                json!({"source":"survival_reflex","id":id,"params":{"hazard":reason,"survival_skill":skill,"survival_head":id},
                "reason":reason,"offered":menu.iter().any(|v| v["id"]==id)}),
            );
        }
        proposals
    }

    /// Extend the live menu without changing the brain's fight and flee IDs.
    pub(in crate::play) fn offer_survival(
        &mut self,
        stream: &WorldStream,
        blocks: &Blocks,
        player: &PlayerState,
        feet: [f32; 3],
        state: &menu::MenuState,
        now: Duration,
        out: &mut Vec<Value>,
    ) {
        let active = self.active_decision.as_ref().map(|a| a.choice.as_str());
        let mut add = |id: &str, reason: &str, goal: Option<[f32; 3]>| {
            if !out.iter().any(|v| v["id"] == id) {
                out.push(json!({"id":id,"reason":reason,"params":{},"goal":goal,
                    "active_choice":active == Some(id)}));
            }
        };
        if let Some(reason) =
            hazard(stream, blocks, feet).or(self.survival.edge.map(|_| "drop_over_three"))
        {
            add("self_preservation", reason, None);
        }
        if self.survival.stuck {
            add("unstuck", "No walking progress for five seconds", None);
        }
        if !self.in_closed_refuge && !self.walled_in {
            if let Some(t) = state.threats.first() {
                let d = t["distance"].as_f64().unwrap_or(f64::MAX);
                if d < 16. && state.health.is_some_and(|h| h <= 0.4) {
                    add(
                        "flee",
                        "Weak near a hostile",
                        self.flee_refuge(stream, blocks, feet),
                    );
                }
                if count(player, |id| id.ends_with("_sword") || id.ends_with("_axe")) > 0
                    && (creeper(stream, feet, false).is_some()
                        || (d < 16. && t["kind"] == "minecraft:skeleton"))
                {
                    add("fight", "Back off a creeper or close on an archer", None);
                }
            }
        }
        if self.home_adopted_now()
            && self.at_home(feet)
            && count(player, |id| {
                matches!(
                    id,
                    "minecraft:torch" | "minecraft:coal" | "minecraft:charcoal"
                )
            }) > 0
        {
            if now >= self.survival.light_scan {
                self.survival.light_scan = now + Duration::from_secs(3);
                self.survival.dark_floor =
                    self.dark_torch_spot(stream, blocks, feet, now).is_some();
            }
            if self.survival.dark_floor {
                add("torch_placing", "Unlit home floor or yard", None);
            }
        }
        if let Some(offer) = self.sealed_work_offer(feet, now) {
            out.push(offer);
        }
    }

    /// Seal the only opening of a natural one-by-two alcove from inside.
    fn close_pocket(
        &mut self,
        stream: &WorldStream,
        blocks: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        started: Duration,
        now: Duration,
    ) -> Option<Result<bool, &'static str>> {
        let [x, y, z] = feet.map(|v| v.floor() as i32);
        let id = |cell| terrain::identifier(stream, blocks, cell);
        let solid = |cell| id(cell).is_some_and(terrain::natural_solid);
        if !solid([x, y - 1, z]) || !solid([x, y + 2, z]) {
            return None;
        }
        let mut opening = None;
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let lower = [x + dx, y, z + dz];
            let upper = [x + dx, y + 1, z + dz];
            if solid(lower) && solid(upper) {
                continue;
            }
            if opening.is_some() {
                return None;
            }
            opening = Some(lower);
        }
        if let Some((door, at)) = self.survival.doorway
            && at == started
            && distance(feet, door.map(|v| v as f32 + 0.5)) < 1.6
            && id(door).is_some_and(super::escape::is_own_plug_block)
            && id([door[0], door[1] + 1, door[2]]).is_some_and(super::escape::is_own_plug_block)
            && Self::sides_closed(stream, blocks, [x, y, z])
        {
            return Some(Ok(true));
        }
        let door = opening?;
        let top = [door[0], door[1] + 1, door[2]];
        if !solid([door[0], door[1] - 1, door[2]]) || id(top) != Some("minecraft:air") {
            return None;
        }
        if self.survival.doorway != Some((door, started)) {
            if id(door) != Some("minecraft:air")
                || count(player, super::escape::is_own_plug_block) < 2
            {
                return None;
            }
            self.survival.doorway = Some((door, started));
        }
        let cell = if id(door) == Some("minecraft:air") {
            door
        } else if id(door).is_some_and(super::escape::is_own_plug_block) {
            top
        } else {
            return Some(Err("pocket_obstructed"));
        };
        let slot = super::items(player)
            .find(|(_, name, _)| {
                *name == "minecraft:dirt"
                    || matches!(
                        *name,
                        "minecraft:granite" | "minecraft:andesite" | "minecraft:diorite"
                    )
            })
            .map(|(slot, _, _)| slot);
        let Some(slot) = slot else {
            return Some(Err("no_natural_plugs"));
        };
        self.goal = None;
        self.pursue(Objective::Escape, super::escape::SEALING);
        self.note(super::escape::SEALING);
        if super::equip(player, slot, stream.local_player_runtime_id()) {
            super::close(player);
            self.use_block = Some(([cell[0], cell[1] - 1, cell[2]], true));
            self.use_face = Some(1);
            self.add_pending_plug(stream, blocks, cell, now);
        }
        Some(Ok(false))
    }

    /// Finish only on an observed change or a named execution failure.
    pub(super) fn run_survival(
        &mut self,
        stream: &WorldStream,
        blocks: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        blocked: bool,
    ) -> bool {
        // Sealed work only runs inside a hold. Out here its hold is over.
        if self.release_sealed_choice(player) {
            return true;
        }
        let Some(active) = self.active_decision.as_ref() else {
            return false;
        };
        if !matches!(
            active.choice.as_str(),
            "flee" | "fight" | "self_preservation" | "unstuck" | "torch_placing"
        ) {
            return false;
        }
        let active = active.clone();
        let choice = active.choice.as_str();
        let elapsed = now.saturating_sub(active.started_at);
        if self.survival.action != Some(active.started_at) {
            self.survival.action = Some(active.started_at);
            self.survival.exposure = (choice == "self_preservation")
                .then(|| evidence::Exposure::read(stream, blocks, feet, self.survival.edge));
            eprintln!("Survival picked choice={choice}");
            self.survival.step = None;
            tracing::info!(
                skill = match choice {
                    "fight" => "self_defense",
                    "flee" => "cowardice",
                    other => other,
                },
                choice,
                ?feet,
                "Brain selected survival skill"
            );
        }
        let pocket = choice == "flee"
            && self.dark
            && !self.in_closed_refuge
            && self.flee_refuge(stream, blocks, feet).is_none()
            && (self.hide.is_some()
                || (self.health_fraction.is_some_and(|h| h <= 0.4)
                    && creeper(stream, feet, false).is_none()
                    && !terrain::constructed_near(
                        stream,
                        blocks,
                        feet.map(|v| v.floor() as i32),
                        4,
                    )));
        if !pocket
            && !matches!(
                choice,
                "fight" | "self_preservation" | "unstuck" | "torch_placing"
            )
        {
            return false;
        }
        self.clear_pathfind_flags();
        let limit = match choice {
            "torch_placing" | "flee" => 60,
            "fight" => 20,
            _ => 8,
        };
        let result =
            if elapsed >= active.timeout.min(Duration::from_secs(limit)) {
                Err("survival_timeout")
            } else {
                match choice {
                    "flee" => {
                        if self.hide_sealed {
                            Ok(true)
                        } else if let Some(result) =
                            self.close_pocket(stream, blocks, player, feet, active.started_at, now)
                        {
                            result
                        } else if self.dig_in(stream, blocks, player, feet, now, true, true, true) {
                            Ok(false)
                        } else {
                            Err(self.dig_refusal.unwrap_or("no_safe_pocket"))
                        }
                    }
                    "torch_placing" => {
                        self.light_home(stream, blocks, player, feet, &active, blocked, now)
                    }
                    "fight" => if let Some(p) = creeper(stream, feet, false) {
                        self.goal = backstep(stream, blocks, feet, p);
                        if self.goal.is_none() {
                            eprintln!(
                                "Survival backstep blocked distance={:.1} fuse={}",
                                distance(feet, p),
                                creeper(stream, feet, true).is_some()
                            );
                        }
                        self.pursue(Objective::Escape, "Back away from the creeper");
                        self.goal.map(|_| false).ok_or("no_safe_backstep")
                    } else if let Some(actor) = stream
                        .authority()
                        .remote_actors()
                        .filter(|a| !a.life().dead && crate::play::observer::hostile(a))
                        .filter(|a| {
                            distance(feet, a.position).hypot(feet[1] - a.position[1])
                                <= if matches!(&a.kind,protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref()=="minecraft:skeleton")
                                {
                                    16.
                                } else {
                                    4.5
                                }
                        })
                        .min_by(|a, b| {
                            distance(feet, a.position).total_cmp(&distance(feet, b.position))
                        })
                    {
                        let weapon = super::items(player)
                            .filter(|(_, id, _)| id.ends_with("_sword") || id.ends_with("_axe"))
                            .max_by_key(|(_, id, _)| {
                                super::tool_tier(id).max(2) + u8::from(id.ends_with("_sword"))
                            })
                            .map(|(slot, _, _)| slot);
                        if let Some(slot) = weapon {
                            super::equip(player, slot, stream.local_player_runtime_id());
                        }
                        self.goal = Some(actor.position);
                        self.pursue(Objective::Defend, "Close on the nearest hostile");
                        Ok(false)
                    } else {
                        Ok(true)
                    },
                    _ => {
                        let danger = hazard(stream, blocks, feet);
                        if (choice == "unstuck" && distance(active.started_feet, feet) >= 0.85)
                            || (choice == "self_preservation"
                                && danger.is_none()
                                && self.survival.edge.is_none_or(|p| distance(feet, p) >= 1.45))
                        {
                            self.survival.edge = None;
                            self.survival.stuck = false;
                            Ok(true)
                        } else {
                            let goal = self
                                .survival
                                .step
                                .filter(|p| distance(*p, feet) > 0.25)
                                .or_else(|| {
                                    step(
                                        stream,
                                        blocks,
                                        feet,
                                        self.survival.edge,
                                        danger == Some("fire"),
                                    )
                                });
                            self.survival.step = goal;
                            self.goal = goal;
                            self.pursue(Objective::Escape, "Move to clear ground");
                            if goal.is_none() && !matches!(danger, Some("submerged" | "lava")) {
                                Err("no_clear_step")
                            } else {
                                Ok(false)
                            }
                        }
                    }
                }
            };
        if result != Ok(false) {
            let mut done = active;
            done.succeeded = result.is_ok();
            done.failure_reason = result.err().map(str::to_owned);
            tracing::info!(skill=%done.choice, ?result, ?feet, ?elapsed, "Survival outcome");
            let status = if done.succeeded {
                "succeeded"
            } else {
                "failed"
            };
            let mut record =
                self.decision_record(&done, status, done.failure_reason.clone(), player);
            if let Some(before) = self.survival.exposure.take() {
                let delta = before.delta(stream, blocks, feet);
                eprintln!(
                    "Survival transition decision_id={:?} before={} after={} server_acknowledged={} source={}",
                    done.decision_id,
                    delta["hazard_before"],
                    delta["hazard_after"],
                    delta["server_acknowledged"],
                    delta["ack_source"]
                );
                record["world_delta"] = delta;
            }
            self.menu_outcomes.push(record);
            self.active_decision = None;
            self.survival.step = None;
            self.survival.executor_ran_frame = false;
            self.survival.executor_ran_tick = None;
            self.goal = None;
        } else if matches!(choice, "unstuck" | "self_preservation") {
            self.survival.executor_ran_frame = true;
            self.survival.executor_ran_tick = self.last_tick;
        }
        true
    }

    /// Name the higher-priority owner holding the tick when a `self_preservation`
    /// decision cannot reach the survival skill executor.
    fn active_tick_owner_name(&self) -> &'static str {
        if self.basin_escape_active {
            "basin_escape"
        } else if self.flee_owner_active {
            "flee_owner"
        } else if self.combat_owner_kind.is_some() {
            "combat_owner"
        } else if self.home_route_active {
            "home_route"
        } else if self.doorway_breakout.is_some() {
            "doorway_breakout"
        } else if self.doorway_plug_active {
            "doorway_plug"
        } else if self.pocket_holding_sealed() || self.dig_pocket_step != 0 {
            "night_pocket"
        } else if self.in_closed_refuge {
            "closed_refuge"
        } else if self.repair.is_some() || self.fill_gather_until.is_some() {
            "shell_repair"
        } else if self.hide.is_some() {
            "hide_cover"
        } else {
            "other_owner"
        }
    }

    /// Track attempted walking and apply only the selected action or an enabled reflex.
    pub(in crate::play) fn survival_input(
        &mut self,
        stream: &WorldStream,
        blocks: &Blocks,
        player: &PlayerState,
        feet: [f32; 3],
        rotation: [f32; 2],
        grounded: bool,
        attack_after: Duration,
        now: Duration,
        retreat_path: bool,
        input: &mut crate::play::input::Input,
    ) {
        let executor_ran = std::mem::take(&mut self.survival.executor_ran_frame)
            && self.survival.executor_ran_tick == self.last_tick;
        if !executor_ran {
            let release_elapsed = self
                .active_decision
                .as_ref()
                .filter(|active| {
                    active.choice == "self_preservation"
                        && now.saturating_sub(active.started_at) >= Duration::from_secs(8)
                })
                .map(|active| now.saturating_sub(active.started_at));
            if let Some(elapsed) = release_elapsed
                && let Some(active) = self.active_decision.take()
            {
                let owner = self.active_tick_owner_name();
                let unstarted = self.survival.action != Some(active.started_at);
                let reason = if unstarted {
                    format!("not_started_8s_held_by_{owner}")
                } else {
                    format!("preempted_8s_held_by_{owner}")
                };
                self.events.push(json!({
                    "kind": "self_preservation_released",
                    "reason": reason,
                    "owner": owner,
                    "started": !unstarted,
                    "elapsed_seconds": elapsed.as_secs_f64(),
                    "position": feet,
                    "decision_id": active.decision_id,
                }));
                tracing::info!(
                    reason = %reason,
                    owner,
                    started = !unstarted,
                    elapsed_s = elapsed.as_secs_f64(),
                    position = ?feet,
                    "Released self_preservation held past 8 s by another owner"
                );
                let mut done = active;
                done.succeeded = false;
                done.failure_reason = Some(reason.clone());
                let record = self.decision_record(&done, "failed", Some(reason), player);
                self.menu_outcomes.push(record);
                self.survival.step = None;
                self.survival.edge = None;
                self.survival.exposure = None;
                self.survival.executor_ran_tick = None;
            }
        }
        let choice = self
            .active_decision
            .as_ref()
            .map_or("", |a| a.choice.as_str());
        let s = &mut self.survival;
        let [side, forward] = input.movement;
        let moving = side.hypot(forward) > 0.2;
        if s.anchor
            .is_some_and(|(origin, _)| distance(origin, feet) > 0.6)
        {
            s.stuck = false;
        }
        if !moving || input.attack.held || input.interact {
            s.anchor = None;
        } else {
            let (origin, at) = *s.anchor.get_or_insert((feet, now));
            if distance(origin, feet) > 0.6 || (origin[1] - feet[1]).abs() > 1.5 {
                s.anchor = Some((feet, now));
                s.stuck = false;
            } else if now.saturating_sub(at) >= STALL {
                s.stuck = true;
            }
        }
        if choice != "self_preservation" && choice != "unstuck" {
            s.step = None;
        }
        if choice != "self_preservation" && grounded {
            let (sin, cos) = rotation[1].to_radians().sin_cos();
            let next = [
                feet[0] - (side * cos + forward * sin),
                feet[1],
                feet[2] + forward * cos - side * sin,
            ];
            let [x, y, z] = next.map(|v| v.floor() as i32);
            s.edge = (moving
                && (1..=4).all(|d| {
                    terrain::identifier(stream, blocks, [x, y - d, z]) == Some("minecraft:air")
                }))
            .then_some(next);
        }
        let enabled = *{
            static REFLEXES: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            REFLEXES.get_or_init(|| {
                std::env::var_os("MANDERS_CLIENT_REFLEXES").is_some_and(|v| v == "1")
            })
        };
        let danger = hazard(stream, blocks, feet);
        let fuse = if enabled {
            creeper(stream, feet, true)
        } else {
            None
        };
        let reason = if !enabled {
            None
        } else if choice != "self_preservation"
            && matches!(danger, Some("lava" | "fire" | "submerged"))
        {
            danger
        } else if fuse.is_some_and(|p| {
            let (sin, cos) = rotation[1].to_radians().sin_cos();
            let next = [
                feet[0] - side * cos - forward * sin,
                feet[1],
                feet[2] + forward * cos - side * sin,
            ];
            distance(next, p) <= distance(feet, p)
        }) && choice != "fight"
        {
            Some("creeper_fuse")
        } else {
            None
        };
        if reason != s.reflex {
            tracing::info!(?reason, previous=?s.reflex, choice, ?feet, "MANDERS_CLIENT_REFLEXES");
            eprintln!(
                "Survival reflex reason={reason:?} previous={:?} choice={choice}",
                s.reflex
            );
            s.reflex = reason;
        }
        let backing = (choice == "fight")
            .then(|| creeper(stream, feet, false))
            .flatten();
        // Only mask movement for unstuck/self_preservation on a frame where the
        // survival skill executor actually ran and holds a step or retreat path;
        // otherwise a higher-priority owner owns the tick and must not have its
        // movement inputs zeroed.
        let skill_owns_input = matches!(choice, "unstuck" | "self_preservation")
            && executor_ran
            && (s.step.is_some() || retreat_path);
        if reason.is_some() || backing.is_some() || skill_owns_input {
            let goal = if let Some(threat) = backing.or(fuse) {
                backstep(stream, blocks, feet, threat)
            } else if reason.is_some() {
                step(stream, blocks, feet, None, danger == Some("fire"))
            } else {
                s.step
            };
            if goal.is_none() && retreat_path {
                // Keep Observer's retreat path steering intact when the 1-block
                // backstep/step has no candidate cell, instead of zeroing inputs
                // and freezing the player in place.
                if !s.yielded_to_retreat {
                    s.yielded_to_retreat = true;
                    tracing::info!(
                        choice,
                        ?reason,
                        ?feet,
                        "Survival input yielded to observer retreat path"
                    );
                }
                input.attack = Default::default();
                input.interact = false;
                if matches!(danger, Some("submerged" | "lava")) {
                    input.jump.held = true;
                    if grounded {
                        input.jump.pressed = true;
                    }
                }
            } else {
                s.yielded_to_retreat = false;
                input.look = [0.; 2];
                input.attack = Default::default();
                input.interact = false;
                input.buttons = Default::default();
                input.movement = [0.; 2];
                input.sneak = Default::default();
                input.jump = Default::default();
                if let Some([x, y, z]) = goal {
                    let heading = (feet[0] - x).atan2(z - feet[2]) - rotation[1].to_radians();
                    let (sin, cos) = heading.sin_cos();
                    input.movement = [sin, cos];
                    input.buttons.forward = cos > 0.1;
                    input.buttons.backward = cos < -0.1;
                    input.buttons.left = sin < -0.1;
                    input.buttons.right = sin > 0.1;
                    input.jump.held = y > feet[1] + 0.3 || (choice == "unstuck" && grounded);
                    input.sprint.held = cos > 0.8;
                }
                input.jump.held |= matches!(danger, Some("submerged" | "lava"));
                input.jump.pressed = input.jump.held && grounded;
            }
        } else if matches!(choice, "unstuck" | "self_preservation")
            && executor_ran
            && matches!(danger, Some("submerged" | "lava"))
        {
            s.yielded_to_retreat = false;
            input.jump.held = true;
            if grounded {
                input.jump.pressed = true;
            }
        } else if choice == "fight" {
            s.yielded_to_retreat = false;
            let shield = outfit::worn_outfit_map(player)
                .get("offhand")
                .is_some_and(|id| id == "minecraft:shield");
            let cooldown = attack_after.saturating_sub(now);
            input.sneak.held = shield && cooldown > Duration::from_millis(60);
            let [x, y, z] = feet.map(|v| v.floor() as i32);
            if grounded
                && !shield
                && danger.is_none()
                && s.edge.is_none()
                && self.goal.is_some_and(|g| distance(g, feet) < 2.6)
                && cooldown > Duration::from_millis(320)
                && now.saturating_sub(s.last_jump) > Duration::from_millis(800)
                && terrain::identifier(stream, blocks, [x, y + 3, z]) == Some("minecraft:air")
                && [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .all(|(dx, dz)| {
                        terrain::identifier(stream, blocks, [x + dx, y - 1, z + dz])
                            .is_some_and(terrain::shelter_shell_solid)
                    })
            {
                input.sprint = Default::default();
                input.jump.pressed = true;
                input.jump.held = true;
                s.last_jump = now;
            }
        } else if choice == "flee" && moving && !self.hide_sealed && self.hide.is_none() {
            s.yielded_to_retreat = false;
            input.sprint.held = true;
        } else {
            s.yielded_to_retreat = false;
        }
        let yield_input = retreat_path || reason.is_some() || backing.is_some() || skill_owns_input;
        self.landing_fill_input(feet, rotation, now, yield_input, input);
        let reflex_input = reason.is_some() || backing.is_some() || skill_owns_input;
        self.pocket_gate_input(stream, feet, rotation, grounded, now, reflex_input, input);
        // Sneak while holding a sealed pocket or closed room 0 whenever any
        // remote player is within tracking range, hiding the Bedrock gamertag
        // behind solid blocks without suppressing active block interactions.
        if (self.pocket_holding_sealed() || self.hide_sealed || self.in_closed_refuge)
            && !input.interact
            && self.use_block.is_none()
            && let Some((actor_id, actor_name, actor_dist, _, _)) =
                self.nearest_remote_player(stream, feet, 64.)
        {
            input.sneak.held = true;
            input.sprint = Default::default();
            if self
                .survival
                .player_sneak_log_at
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(15))
            {
                self.survival.player_sneak_log_at = Some(now);
                let cover = if self.in_closed_refuge {
                    "closed_room_0"
                } else {
                    "sealed_pocket"
                };
                self.events.push(json!({
                    "kind": "player_evasion_sneak",
                    "cover": cover,
                    "actor": actor_name,
                    "runtime_id": actor_id,
                    "distance": actor_dist,
                    "position": feet,
                }));
                tracing::info!(
                    cover,
                    actor = %actor_name,
                    runtime_id = actor_id,
                    distance = actor_dist,
                    position = ?feet,
                    "Sneaking under cover to hide gamertag from remote player"
                );
            }
        }
    }
}

/// Assign one meaning per scored action. Preserve a real flight route when
/// choosing a head for a different recovery action.
pub(in crate::play) fn score_survival(menu: &mut Vec<Value>) {
    for (skill, heads) in [
        ("self_preservation", &["flee", "heal"][..]),
        ("dig_out", &["follow_route", "flee"][..]),
        ("unstuck", &["follow_route", "flee"][..]),
        ("torch_placing", &["craft", "build_shelter"][..]),
        ("sealed_work", &["build_shelter"][..]),
    ] {
        let Some(i) = menu.iter().position(|c| c["id"] == skill) else {
            continue;
        };
        let mut offer = menu.remove(i);
        let head = if let Some(&free) = heads
            .iter()
            .find(|h| !menu.iter().any(|c| c["id"].as_str() == Some(**h)))
        {
            free
        } else {
            // A blocked route can be replaced by a recovery route. Preserve
            // targeted crafts, flight from a hostile and other survival offers.
            let replacement = match skill {
                "self_preservation" => "heal",
                "torch_placing" | "sealed_work" => "build_shelter",
                _ => "follow_route",
            };
            let Some(index) = menu
                .iter()
                .position(|c| c["id"] == replacement && c["params"]["survival_skill"].is_null())
            else {
                continue;
            };
            menu.remove(index);
            replacement
        };
        offer["id"] = json!(head);
        offer["params"]["survival_skill"] = json!(skill);
        offer["params"]["survival_head"] = json!(head);
        menu.push(offer);
    }
    for offer in menu {
        if matches!(offer["id"].as_str(), Some("fight" | "flee"))
            && offer["params"]["survival_skill"].is_null()
        {
            offer["params"]["survival_skill"] = offer["id"].clone();
            offer["params"]["survival_head"] = offer["id"].clone();
            if offer["goal"].is_array() {
                offer["params"]["goal"] = offer["goal"].clone();
            }
        }
    }
}

/// Retain only the survival parameters from each observation sent to the brain.
/// A delayed route decision must never start a newly offered dig or vice versa.
#[derive(Default)]
pub(in crate::play) struct Offers(std::collections::VecDeque<(u64, Vec<(String, Value)>)>);

impl Offers {
    /// Remember the exact offer that a decision sequence can refer to.
    pub(in crate::play) fn remember(&mut self, seq: u64, menu: &[Value]) {
        if seq == 0 || self.0.back().is_some_and(|(n, _)| *n == seq) {
            return;
        }
        let fields = menu
            .iter()
            .filter_map(|c| {
                c["params"]["survival_skill"].as_str()?;
                Some((c["id"].as_str()?.to_owned(), c["params"].clone()))
            })
            .collect();
        self.0.push_back((seq, fields));
        if self.0.len() > 128 {
            self.0.pop_front();
        }
    }

    /// Reject a changed binding even if the model's action name still matches.
    pub(in crate::play) fn matches(
        &self,
        seq: Option<u64>,
        candidate: &str,
        menu: &[Value],
    ) -> bool {
        let Some(live) = menu.iter().find(|c| c["id"] == candidate) else {
            return false;
        };
        let original = self
            .0
            .iter()
            .rev()
            .find(|(n, _)| Some(*n) == seq)
            .and_then(|(_, m)| m.iter().find(|(head, _)| head == candidate))
            .map(|(_, params)| params);
        match original {
            Some(params) => params["survival_skill"] == live["params"]["survival_skill"],
            None => live["params"]["survival_skill"].is_null(),
        }
    }

    /// Use the parameters the model saw, including a moving flight target.
    pub(in crate::play) fn resolve(
        &self,
        seq: Option<u64>,
        head: &str,
        params: &mut std::collections::BTreeMap<String, Value>,
    ) -> String {
        params.remove("survival_skill");
        params.remove("survival_head");
        if let Some((_, v)) = self
            .0
            .iter()
            .rev()
            .find(|(n, _)| Some(*n) == seq)
            .and_then(|(_, m)| m.iter().find(|(name, _)| name == head))
            && let (Some(skill), Some(fields)) = (v["survival_skill"].as_str(), v.as_object())
        {
            *params = fields.clone().into_iter().collect();
            // Sealed work keeps the head's name and is known by its params.
            if skill == "sealed_work" {
                return head.to_owned();
            }
            return skill.to_owned();
        }
        params.remove("sealed_work");
        head.to_owned()
    }
}

/// Annotate starts, terminal frames and outcomes using the original scored action.
pub(in crate::play) fn receipt(frame: &mut Value) {
    if frame["execution_source"] == "survival_reflex" {
        return;
    }
    let Some(head) = frame["params"]["survival_head"].as_str().map(str::to_owned) else {
        return;
    };
    let Some(skill) = frame["params"]["survival_skill"]
        .as_str()
        .map(str::to_owned)
    else {
        return;
    };
    let key = if frame["kind"] == "outcome" {
        "choice"
    } else {
        "skill"
    };
    if frame[key] != skill && !(skill == "sealed_work" && frame[key] == head) {
        return;
    }
    frame[key] = json!(head);
    frame["execution_source"] = json!("model");
    frame["teacher_id"] = json!(skill);
    frame["executed_skill"] = json!(skill);
    frame["executed_params"] = frame["params"].clone();
    if frame["model_proposal"].is_object() {
        frame["model_proposal"]["choice"] = json!(head);
    }
    if frame["kind"] == "skill_started"
        || frame["kind"] == "outcome" && frame["status"] != "started"
    {
        eprintln!(
            "Survival receipt kind={} decision_id={} head={} skill={} status={} reason={} execution_source=model",
            frame["kind"], frame["decision_id"], head, skill, frame["status"], frame["reason"]
        );
    }
}

impl Gear {
    /// Single client owner for the night and respawn "get safe" task.
    /// Returns true when the task owns the tick; `run_survival`, radius
    /// finishes and the four automatic missions report into it instead.
    pub(super) fn tick_get_safe(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if !alive {
            self.get_safe.active = false;
            return false;
        }
        self.settle_night_work(stream, collisions, player, feet, now);
        // A night join inside a closed cavity must adopt that pocket
        // before the expedition or a home route can walk out of it.
        if alive && self.adopt_closed_cavity_if_due(stream, collisions, feet, now) {
            return true;
        }
        // Night far from home (or an active pocket / dawn exit), the pocket
        // owns the tick. An active pocket episode is never displaced by a
        // re-served home route; it releases at dawn after exiting to surface.
        if self.night_pocket_due(feet) && alive {
            if self.home_route_active || self.home_route_interrupted_at.is_some() {
                self.events.push(json!({
                    "kind": "home_route_released", "reason": "night_far_from_home",
                    "position": feet,
                }));
                tracing::info!(position = ?feet, "Home route yielded to the night pocket owner");
                self.home_route_active = false;
                self.home_route_goal = None;
                self.home_route_interrupted_at = None;
                self.clear_pathfind_flags();
            }
        } else if (self.home_route_active || self.home_route_interrupted_at.is_some())
            && !self.landing_fill_under_way(now)
            && !self.doorway_approach_under_way(now)
            && !self.expedition_wants_tick()
        {
            if self.get_safe.active {
                self.get_safe.active = false;
            }
            return false;
        }
        if alive {
            self.resume_expedition_after_dawn(feet, now);
        }
        // Bed first: with no valid bed spawn the bed kit outranks the
        // expedition leg (owner direction, bed checkpoints). Emergencies
        // already ran in Gear::update; inside the pocket hold this
        // places and taps the checkpoint bed.
        if self.tick_bed_checkpoint(stream, collisions, player, feet, now) {
            return true;
        }
        if self.tick_expedition_hunt(stream, collisions, player, feet, now) {
            return true;
        }
        if self.tick_expedition(stream, collisions, player, feet, now, alive) {
            return true;
        }
        if self.tick_home_doorway_plug(stream, collisions, player, feet, now, alive) {
            return true;
        }
        if !self
            .pocket_preempt_flee_until
            .is_some_and(|until| now < until)
            && self.tick_night_pocket(stream, collisions, player, feet, now, alive)
        {
            return true;
        }
        // In the 15 s pocket window Gear.dark is still false, so the pocket
        // would otherwise yield and a brain go_home choice would walk toward
        // room 0. Map that choice to the night pocket where the player stands.
        if alive
            && self.expedition_room0_abandoned()
            && !self.expedition_wants_tick()
        {
            let go_home = self
                .active_decision
                .as_ref()
                .is_some_and(|a| a.choice == "go_home");
            if go_home {
                self.clear_wood_trip_for_choice("go_home");
            }
            if (go_home || self.expedition_dusk_pocket_due(feet))
                && !self
                    .pocket_preempt_flee_until
                    .is_some_and(|until| now < until)
                && self.tick_night_pocket(stream, collisions, player, feet, now, alive)
            {
                return true;
            }
            if go_home {
                self.pursue(
                    Objective::Escape,
                    "Holding for the night pocket while the expedition is open",
                );
                return true;
            }
        }
        if !self.get_safe.active {
            let should_start = (self.dark
                && !self.camp.bed_registered
                && !self.in_closed_refuge
                && !self.covered())
                || self.respawn_cave_until.is_some();
            if !should_start {
                return false;
            }
            self.get_safe = super::GetSafeTask {
                active: true,
                started_at: now,
                step: "reach_cover",
                logged_step: "",
                progress_blocks: 0.,
                blocked_reason: None,
                blocker_cell: None,
                no_seal_until: if !self.dark
                    && !self.menu_state.threats.iter().any(|t| {
                        t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
                    })
                {
                    now + Duration::from_secs(180)
                } else {
                    now
                },
                repath_at: now,
                leg_key: String::new(),
                leg_log_at: now,
                leg_goal: None,
                leg_index: 0,
                leg_started_at: now,
                leg_progress_at: now,
                leg_progress_blocks: 0.,
                leg_last_feet: Some(feet),
                last_feet: Some(feet),
            };
            self.events.push(json!({
                "kind": "get_safe_started", "position": feet, "reason": "night_or_respawn",
            }));
            tracing::info!(position = ?feet, "Get safe task started");
        }
        if let Some(last) = self.get_safe.last_feet {
            self.get_safe.progress_blocks += (feet[0] - last[0]).hypot(feet[2] - last[2]);
        }
        self.get_safe.last_feet = Some(feet);
        let base = feet.map(|v| v.floor() as i32);
        let close_hostile = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        });
        let low_health = self.health_fraction.is_some_and(|h| h <= 0.25);
        let daylight_clear = !self.dark && !close_hostile && !low_health;
        if daylight_clear {
            let choice = self
                .active_decision
                .as_ref()
                .map(|a| a.choice.as_str())
                .unwrap_or_default();
            if choice != "go_home" {
                let reason = format!("daylight_executor_{}", if choice.is_empty() { "none" } else { choice });
                self.events.push(json!({
                    "kind": "get_safe_handoff", "reason": reason,
                    "choice": choice, "position": feet,
                }));
                tracing::info!(reason, choice, position = ?feet, "Get safe released the daytime tick");
                self.get_safe.active = false;
                return false;
            }
            if self.get_safe.step == "hold" {
                self.set_get_safe_step("walk_home", feet);
            }
            if self.active_decision.as_ref().is_some_and(|a| a.choice == "go_home")
                && now >= self.get_safe_handoff_blocked_until
                && !self.expedition_room0_abandoned()
            {
                self.get_safe_handoff_blocked_until = now + Duration::from_secs(2);
                self.events.push(json!({
                    "kind": "get_safe_handoff", "choice": "go_home", "position": feet,
                }));
                tracing::info!(position = ?feet, "Get safe handed the tick to go_home");
                self.get_safe.active = false;
                self.home_route_active = true;
                self.home_route_goal = None;
                self.home_route_started_at = now;
                self.home_route_id = self.home_route_id.saturating_add(1);
                self.home_route_status = "started";
                self.home_route_reason = None;
                self.home_route_leg_index = 0;
                self.home_route_last_feet = Some(feet);
                self.home_route_progress_at = now;
                self.home_route_leg_started_at = now;
                self.home_route_repath_at = now;
                return self.tick_home_route(stream, collisions, player, feet, now, alive);
            }
        }
        let sky = stream
            .solved_light_at([feet[0], feet[1] + 1., feet[2]])
            .map(|(_, s)| s)
            .unwrap_or(0);
        let covered = self.covered() && sky < 12;
        if self.in_closed_refuge || covered {
            let step = self.get_safe.step;
            self.events.push(json!({
                "kind": "get_safe_completed", "step": step, "position": feet,
            }));
            tracing::info!(step = step, position = ?feet, "Get safe task completed");
            self.get_safe.active = false;
            return false;
        }
        let in_cave = self.spawn_death_zone.is_some_and(|z| {
            (feet[0] - z[0]).hypot(feet[2] - z[2]) <= 20. && feet[1] <= z[1] + 6.
        });
        if sky < 12 && in_cave && !self.covered() {
            self.set_get_safe_step("reach_cover", feet);
            self.pathfind
                .start_go_to([feet[0], feet[1] + 18., feet[2]], 1.5, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Get safe: lifting out of the spawn cave",
            );
            self.pursue(Objective::Escape, "Get safe: lifting out of the spawn cave");
            return true;
        }
        if daylight_clear && self.hide.is_some() && !self.covered() {
            self.hide = None;
            self.hide_seal_since = None;
            self.hide_seal_target = None;
            self.set_get_safe_step("walk_home", feet);
        }
        if !daylight_clear && self.hide.is_some() && !self.covered() {
            self.set_get_safe_step("seal", feet);
            self.gather_fill_step(stream, collisions, player, feet, now);
            if self.seal_shaft(stream, collisions, player, feet, None, now, false) {
                self.pursue(Objective::Escape, "Get safe: sealing the covered pocket");
                return true;
            }
            if self.pocket_origin.is_none()
                && now >= self.get_safe.no_seal_until
                && now.saturating_sub(self.get_safe.started_at) >= Duration::from_secs(25)
            {
                self.get_safe.no_seal_until = now + Duration::from_secs(60);
                self.note_get_safe_blocker("seal_no_fill", base, feet, now);
                self.hide = None;
                self.hide_seal_since = None;
                self.hide_seal_target = None;
            }
            self.pursue(Objective::Escape, "Get safe: seeking cover after unsealable pocket");
            return true;
        }
        if daylight_clear || now < self.get_safe.no_seal_until {
            if self.expedition_room0_abandoned() {
                self.get_safe.active = false;
                return false;
            }
            self.set_get_safe_step("walk_home", feet);
            if let Some(home) = self.home_center().or_else(|| self.home_entrance()) {
                let note = if now < self.get_safe.no_seal_until && !daylight_clear {
                    "Get safe: leaving unsealable pocket"
                } else {
                    "Get safe: walking home on costed legs"
                };
                return self.get_safe_walk_home(
                    stream, collisions, player, feet, home, base, now, note,
                );
            }
        }
        if covered || self.hide.is_some() {
            if self.dark {
                self.set_get_safe_step("hold", feet);
                if self.shaft_hold_ranged_threat(stream, collisions, player, feet, now) {
                    return true;
                }
                self.goal = None;
                self.pursue(Objective::Escape, "Get safe: holding sealed cover until daylight");
                return true;
            }
            self.set_get_safe_step("walk_home", feet);
        } else if daylight_clear {
            self.set_get_safe_step("walk_home", feet);
        } else {
            self.set_get_safe_step("reach_cover", feet);
            if self
                .get_safe
                .last_feet
                .is_some_and(|prev| prev[1] - feet[1] > 1.5)
            {
                self.events.push(json!({
                    "kind": "get_safe_fall_hold", "reason": "falling_stop_dig_in",
                    "drop": self.get_safe.last_feet.unwrap_or(feet)[1] - feet[1],
                    "position": feet, "cell": base,
                }));
                self.clear_pathfind_flags();
                self.mine = None;
                self.mine_exact = false;
                return true;
            }
            let before = self.dig_refusal;
            if self.dig_in(stream, collisions, player, feet, now, true, true, true) {
                self.pursue(Objective::Escape, "Get safe: cutting a covered pocket");
                return true;
            }
            if before.is_none()
                && now.saturating_sub(self.get_safe.started_at) >= Duration::from_secs(45)
            {
                self.get_safe_blocked("no_cover_step", base, feet, now);
                return false;
            }
            self.pursue(Objective::Escape, "Get safe: seeking natural cover");
            return true;
        }
        if self.expedition_room0_abandoned() {
            self.get_safe.active = false;
            return false;
        }
        if let Some(home) = self.home_center().or_else(|| self.home_entrance()) {
            return self.get_safe_walk_home(
                stream,
                collisions,
                player,
                feet,
                home,
                base,
                now,
                "Get safe: walking home after cover",
            );
        }
        self.get_safe_blocked("no_home_anchor", base, feet, now);
        false
    }

    fn get_safe_walk_home(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        home: [f32; 3],
        base: [i32; 3],
        now: Duration,
        note: &'static str,
    ) -> bool {
        use crate::play::observer::pathfind::home_reached;
        if self.expedition_room0_abandoned() {
            self.get_safe.active = false;
            return false;
        }
        if home_reached(feet, home) {
            self.events.push(json!({
                "kind": "route_leg_arrived", "leg_index": self.get_safe.leg_index,
                "cell": base, "position": feet, "home": true,
            }));
            self.events.push(json!({
                "kind": "get_safe_completed", "step": "walk_home", "position": feet,
            }));
            tracing::info!(cell = ?base, "Get safe route confirmed at home");
            self.get_safe.active = false;
            return false;
        }
        let skeleton_risk = f32::from(
            self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 20.
            }),
        );
        let dx = home[0] - feet[0];
        let dz = home[2] - feet[2];
        let dist = dx.hypot(dz).max(0.001);
        let span = (20. / dist).min(1.);
        let waypoint = [feet[0] + dx * span, feet[1], feet[2] + dz * span];
        if let Some(goal) = self.get_safe.leg_goal {
            let closer = (feet[0] - goal[0]).hypot(feet[2] - goal[2]) <= 2.5
                && (feet[1] - goal[1]).abs() <= 2.5;
            let prev = self.get_safe.leg_last_feet.unwrap_or(feet);
            let moved = (feet[0] - prev[0]).hypot(feet[2] - prev[2]);
            self.get_safe.leg_last_feet = Some(feet);
            if moved > 0.05 {
                self.get_safe.leg_progress_at = now;
                self.get_safe.leg_progress_blocks = 0.;
            } else {
                self.get_safe.leg_progress_blocks += moved;
            }
            if closer || (self.get_safe.leg_progress_blocks >= 2. && self.route_blocked_hint)
            {
                self.events.push(json!({
                    "kind": "route_leg_arrived", "leg_index": self.get_safe.leg_index,
                    "cell": base, "position": feet,
                    "distance_to_home": dist,
                }));
                tracing::info!(
                    leg_index = self.get_safe.leg_index, cell = ?base,
                    distance_to_home = dist, "Route leg arrival checked"
                );
                self.get_safe.leg_index += 1;
                self.get_safe.leg_goal = None;
                self.get_safe.leg_progress_blocks = 0.;
                self.get_safe.leg_last_feet = Some(feet);
                self.get_safe.leg_started_at = now;
                self.get_safe.leg_progress_at = now;
                self.clear_pathfind_flags();
                return true;
            }
            let elapsed = now.saturating_sub(self.get_safe.leg_started_at);
            let stalled = now.saturating_sub(self.get_safe.leg_progress_at) >= Duration::from_secs(8)
                && self.get_safe.leg_progress_blocks < 0.5;
            let failed = (self.route_blocked_hint && elapsed >= Duration::from_secs(10)) || stalled;
            if failed {
                let reason = if stalled { "leg_stalled" } else { "leg_no_route" };
                self.get_safe.no_seal_until = now + Duration::from_secs(180);
                self.hide = None;
                self.hide_seal_since = None;
                self.hide_seal_target = None;
                self.events.push(json!({
                    "kind": "route_leg_failed", "leg_index": self.get_safe.leg_index,
                    "reason": reason, "cell": base, "position": feet,
                    "goal": goal,
                }));
                tracing::info!(
                    leg_index = self.get_safe.leg_index, reason, cell = ?base,
                    "Route leg failed; replanning from current position"
                );
                self.get_safe.blocked_reason = Some(reason.to_owned());
                self.get_safe.blocker_cell = Some(base);
                self.get_safe.leg_index += 1;
                self.get_safe.leg_goal = None;
                self.get_safe.leg_progress_blocks = 0.;
                self.get_safe.leg_last_feet = Some(feet);
                self.get_safe.leg_started_at = now;
                self.get_safe.leg_progress_at = now;
                self.clear_pathfind_flags();
                if self.home_path_toward(stream, collisions, player, feet, home, now) {
                    self.pursue(Objective::SecureShelter, "Get safe: costed dig or climb leg toward home");
                }
                return true;
            }
            if now >= self.get_safe.repath_at {
                self.get_safe.repath_at = now + Duration::from_secs(3);
                self.pathfind.start_go_to(goal, 1.5, now);
            }
            let _ = self.tick_pathfind_drive(stream, collisions, player, feet, now, note);
            self.pursue(Objective::SecureShelter, note);
            return true;
        }
        let Some(leg) = crate::play::observer::navigation::leg_cost(
            |_, to| {
                super::terrain::identifier(stream, collisions, to.map(|v| v.floor() as i32))
                    .map(|id| id == "minecraft:air")
            },
            feet,
            waypoint,
            skeleton_risk,
        ) else {
            self.events.push(json!({
                "kind": "route_leg_failed", "leg_index": self.get_safe.leg_index,
                "reason": "leg_too_long", "cell": base, "position": feet,
                "goal": waypoint,
            }));
            self.get_safe.blocked_reason = Some("leg_too_long".to_owned());
            self.get_safe.blocker_cell = Some(base);
            return false;
        };
        self.get_safe.leg_goal = Some(waypoint);
        self.get_safe.leg_started_at = now;
        self.get_safe.leg_progress_at = now;
        self.get_safe.leg_progress_blocks = 0.;
        self.get_safe.leg_last_feet = Some(feet);
        self.get_safe.repath_at = now;
        self.get_safe.leg_log_at = now;
        self.get_safe.leg_key = format!("{}:{}", leg.kind, leg.cell[0] / 4);
        self.events.push(json!({
            "kind": "route_leg_planned", "leg_index": self.get_safe.leg_index,
            "kind_of_leg": leg.kind, "cell": leg.cell, "cost": leg.cost,
            "skeleton_risk": leg.skeleton_risk, "position": feet, "goal": waypoint,
        }));
        tracing::info!(
            leg_index = self.get_safe.leg_index, kind = leg.kind, cell = ?leg.cell,
            cost = leg.cost, "Planned costed route leg toward home"
        );
        if self.route_blocked_hint
            && self.home_path_toward(stream, collisions, player, feet, home, now)
        {
            self.pursue(Objective::SecureShelter, "Get safe: costed dig or fill leg toward home");
            return true;
        }
        self.pursue(Objective::SecureShelter, note);
        true
    }

    fn set_get_safe_step(&mut self, step: &'static str, feet: [f32; 3]) {
        self.get_safe.step = step;
        if self.get_safe.logged_step != step {
            self.get_safe.logged_step = step;
            tracing::info!(step = step, position = ?feet, "Get safe task step");
        }
    }

    fn note_get_safe_blocker(
        &mut self,
        reason: &str,
        cell: [i32; 3],
        feet: [f32; 3],
        now: Duration,
    ) {
        self.get_safe.blocked_reason = Some(reason.to_owned());
        self.get_safe.blocker_cell = Some(cell);
        self.events.push(json!({
            "kind": "get_safe_blocked", "reason": reason, "cell": cell, "position": feet,
        }));
        tracing::info!(reason, cell = ?cell, "Get safe task blocked");
        self.note_unreachable_failure(reason, now);
    }

    fn get_safe_blocked(
        &mut self,
        reason: &str,
        cell: [i32; 3],
        feet: [f32; 3],
        now: Duration,
    ) {
        self.note_get_safe_blocker(reason, cell, feet, now);
        self.get_safe.active = false;
    }
}

impl Gear {
    /// Whether `feet` is already inside `tick_home_route`'s arrival zone
    /// (either `home_reached` or the dusk/night roof handoff near home).
    pub(super) fn home_route_reached(&self, stream: &WorldStream, feet: [f32; 3], home: [f32; 3]) -> bool {
        // The roof handoff hands a player at room level (on the roof
        // or at the floor) to the room entry. The basin below the room
        // also sits within 8 across and 6 down, and counting it as
        // arrived re-armed the dusk return 120 times in 17 s on R103
        // without the player ever entering. Below floor level is not
        // arrived.
        // The horizontal bound stays near the room (3.5 m): at 8 m the
        // hillside east and west of the room counted as arrived, the
        // route handed to the doorway owner, the player dropped below
        // floor level, and the route took the tick back - 20 handbacks
        // mid-jump on R104 night 2 and 548 arm/arrive pairs in three
        // minutes. At 3.5 m the route keeps walking to the doorstep
        // instead of trading control at the y72 line.
        let roof_handoff = (self.dark || self.dusk_near)
            && (feet[0] - home[0]).hypot(feet[2] - home[2]) <= 3.5
            && (feet[1] - home[1]).abs() <= 6.
            && feet[1] >= home[1] - 1.
            && self
                .shelter
                .as_ref()
                .is_some_and(|site| site.dimension == stream.current_dimension());
        crate::play::observer::pathfind::home_reached(feet, home) || roof_handoff
    }

    /// One owned home route from the respawn point or a go_home leg.
    /// Only a close hostile or low health may interrupt it; the route
    /// resumes from the current feet without starting a new seal or pocket.
    /// Whether the doorway owner is inside its bounded approach at
    /// dusk or dark: plug active and inside its 45 s limit. While this
    /// holds, shared arbitration leaves the tick with the doorway
    /// owner even when its walking path leaves the 3.5 m arrival zone
    /// (R105: the 12-leg path around the crater left the circle on its
    /// first steps, the route took the tick back, and 709 arrivals in
    /// about 2 min starved the approach).
    pub(super) fn doorway_approach_under_way(&self, now: Duration) -> bool {
        (self.dark || self.dusk_near)
            && self.doorway_plug_active
            && now.saturating_sub(self.doorway_plug_started_at) < Duration::from_secs(45)
    }

    pub(super) fn tick_home_route(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        use crate::play::observer::pathfind::home_reached;
        if !alive {
            self.home_route_active = false;
            self.home_route_goal = None;
            self.home_route_interrupted_at = None;
            self.home_route_reason = None;
            return false;
        }
        // Night far from home (or an active pocket / dawn exit), the pocket
        // owns the tick, never the home route. Checking before both branches
        // prevents the respawn_cave_until else-branch from re-starting
        // home_route and wiping self.hide on every alternating tick.
        if self.night_pocket_due(feet) {
            if self.home_route_active || self.home_route_interrupted_at.is_some() {
                self.events.push(json!({
                    "kind": "home_route_released", "reason": "night_far_from_home",
                    "position": feet,
                }));
                tracing::info!(position = ?feet, "Home route yielded to the night pocket owner");
                self.home_route_active = false;
                self.home_route_goal = None;
                self.home_route_interrupted_at = None;
                self.clear_pathfind_flags();
            }
            return false;
        }
        if self.expedition_wants_tick() || self.expedition_room0_abandoned() {
            if self.home_route_active || self.home_route_interrupted_at.is_some() {
                self.events.push(json!({
                    "kind": "home_route_released", "reason": "expedition_active",
                    "position": feet,
                }));
                tracing::info!(position = ?feet, "Home route yielded to the open expedition");
                self.home_route_active = false;
                self.home_route_goal = None;
                self.home_route_interrupted_at = None;
                self.clear_pathfind_flags();
            }
            return false;
        }
        // The doorway owner keeps the tick for its whole bounded
        // approach once the route has handed over at dusk.
        if self.doorway_approach_under_way(now) {
            return false;
        }
        // While a dusk landing fill is walking or placing (bounded by
        // its own 15 s walk and 6 s place limits), the route leaves
        // the tick with the doorway owner. The fill walk leaves the
        // 3.5 m arrival zone on the east hillside, and taking the tick
        // back here is what logged no_reachable_stance.
        if self.landing_fill_under_way(now) {
            return false;
        }
        // A hostile within combat range, or any exposed hostile with a line of
        // sight within 20 m. The latter keeps a ranged attacker (skeleton at
        // 17-18 m shooting arrows) from being treated as out of range while it
        // still owns the tick; exposed_threat needs a live visible actor, so
        // remembered-only threats cannot restart the 30 Hz preempt loop.
        let close_hostile = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        }) || self.exposed_threat(stream, collisions, feet);
        let low_health = self.health_fraction.is_some_and(|h| h <= 0.25);
        let daylight_clear = !self.dark && !close_hostile && !low_health;
        if self.home_route_active {
            let creeper_fuse = self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                    && t["kind"].as_str().unwrap_or_default().contains("creeper")
            });
            let mob_attacking = self.hurt_at.is_some_and(|at| now.saturating_sub(at) <= Duration::from_secs(2))
                && self.menu_state.threats.iter().any(|t| {
                    t["distance"].as_f64().unwrap_or(f64::MAX) <= 3.
                });
            // Only preempt go_home for critical health when a close or exposed
            // hostile is present; otherwise tick_combat_owner immediately
            // releases with hostile_lost and the two owners thrash at 30 Hz
            // while Explorer wanders away with gear.goal == None.
            let preempt_reason = if low_health && close_hostile {
                Some("critical_health")
            } else if creeper_fuse {
                Some("creeper_fuse")
            } else if mob_attacking {
                Some("mob_attacking")
            } else {
                None
            };
            // Near home at dusk or dark, preempting hands the tick to
            // a combat owner that Gear::update will not let act within
            // 25 m of the mouth, and clears the movement goal: on R104
            // night 2 the player stood goal-less at critical health
            // 7 m from home and died 9 s later. The route itself is
            // the acting owner here - it ends in the doorway owner's
            // hands - so it keeps the tick.
            let near_home_at_dark = (self.dark || self.dusk_near)
                && self.shelter.as_ref().is_some_and(|site| {
                    (feet[0] - (site.mouth[0] as f32 + 0.5))
                        .hypot(feet[2] - (site.mouth[2] as f32 + 0.5))
                        <= 12.
                });
            if near_home_at_dark {
                if self.go_home_preempt_held_at.is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(30)) {
                    self.events.push(json!({
                        "kind": "go_home_preempt_held_near_home", "reason": preempt_reason,
                        "position": feet,
                    }));
                    tracing::info!(position = ?feet, "go_home preempt held near home: route keeps the tick");
                    self.go_home_preempt_held_at = Some(now);
                }
            } else if let Some(reason) = preempt_reason {
                if self.home_route_unstuck_active {
                    self.home_route_unstuck_active = false;
                    self.mine = None;
                    self.mine_exact = false;
                    self.home_route_unstuck_target = None;
                }
                if self.home_route_interrupted_at.is_none() {
                    let source = self.last_damage.as_ref().and_then(|(s, _)| s.clone());
                    self.events.push(json!({
                        "kind": "go_home_preempted", "reason": reason,
                        "source": source, "position": feet,
                        "cell": feet.map(|v| v.floor() as i32),
                    }));
                    tracing::info!(reason, position = ?feet, "go_home preempted");
                    self.home_route_interrupted_at = Some(now);
                    self.home_route_status = "blocked";
                    self.home_route_reason = Some(reason.to_owned());
                }
                self.clear_pathfind_flags();
                self.goal = None;
                if self.combat_owner_kind.is_none() {
                    let armed = super::count(player, super::sword) > 0;
                    let kind = if creeper_fuse || low_health || !armed { "flee" } else { "fight" };
                    self.combat_owner_kind = Some(kind);
                    self.combat_owner_started_at = now;
                    self.events.push(json!({
                        "kind": "combat_owner_started", "owner": kind,
                        "reason": "go_home_mob_attacking", "position": feet,
                    }));
                }
                self.pursue(Objective::Escape, "go_home preempted: combat owner taking the tick");
                return true;
            }
            if let Some(at) = self.home_route_interrupted_at {
                if now.saturating_sub(at) < Duration::from_secs(5) {
                    return false;
                }
                self.home_route_interrupted_at = None;
                self.home_route_status = "running";
                self.home_route_reason = None;
                self.events.push(json!({
                    "kind": "home_route_resumed", "position": feet,
                }));
                tracing::info!(position = ?feet, "Home route resumed from current position");
                self.home_route_goal = None;
                self.home_route_stall_streak = 0;
                self.home_route_unstuck_active = false;
            self.home_route_unstuck_places = 0;
            self.home_route_unstuck_origin = None;
            self.home_route_unstuck_target = None;
            self.home_route_unstuck_failures = 0;
            self.home_route_unstuck_failed_cells.clear();
            self.home_route_unstuck_cooldown = now;
            self.home_route_tunnel_cell = None;
            self.home_route_tunnel_tries = 0;
            self.home_route_tunnel_failed_cells.clear();
            self.home_route_tunnel_cooldown = now;
                self.home_route_last_feet = Some(feet);
                self.home_route_progress_at = now;
                self.home_route_leg_started_at = now;
            }
        } else {
            // An interrupted timestamp only belongs to an active home route;
            // clearing an orphaned timestamp here guarantees tick_get_safe
            // cannot stay permanently locked out of tick_home_doorway_plug.
            if self.home_route_interrupted_at.is_some() {
                self.home_route_interrupted_at = None;
                self.home_route_reason = None;
            }
            let wants_home = self.respawn_cave_until.is_some()
                || self.active_decision.as_ref().is_some_and(|a| a.choice == "go_home");
            if !wants_home || self.doorway_plug_active {
                return false;
            }
            let Some(home) = self.home_center().or_else(|| self.home_entrance()) else {
                return false;
            };
            let horiz_home = (feet[0] - home[0]).hypot(feet[2] - home[2]);
            let doorway_plug_owner = (self.dark || self.dusk_near)
                && horiz_home <= 16.
                && self.shelter.as_ref().is_some_and(|site| {
                    site.dimension == stream.current_dimension()
                });
            if home_reached(feet, home) || doorway_plug_owner {
                return false;
            }
            let takeback_reason = if self.dark {
                "night"
            } else if self.respawn_cave_until.is_some() {
                "respawn"
            } else {
                "go_home_choice"
            };
            self.events.push(json!({
                "kind": "get_safe_takeback", "reason": takeback_reason, "position": feet,
            }));
            tracing::info!(reason = takeback_reason, position = ?feet, "Get safe took the tick");
            self.hide = None;
            self.hide_sealed = false;
            self.hide_seal_since = None;
            self.hide_seal_target = None;
            self.home_route_active = true;
            self.home_route_go_home = false;
            self.home_route_goal = None;
            self.home_route_started_at = now;
            self.home_route_id = self.home_route_id.saturating_add(1);
            self.home_route_status = "started";
            self.home_route_reason = None;
            self.home_route_leg_index = 0;
            self.home_route_failed_cells.clear();
            self.home_route_stall_streak = 0;
            self.home_route_heading_offset = 0.;
            self.home_route_unstuck_active = false;
            self.home_route_unstuck_places = 0;
            self.home_route_unstuck_origin = None;
            self.home_route_unstuck_target = None;
            self.home_route_unstuck_failures = 0;
            self.home_route_unstuck_failed_cells.clear();
            self.home_route_unstuck_cooldown = now;
            self.home_route_tunnel_cell = None;
            self.home_route_tunnel_tries = 0;
            self.home_route_tunnel_failed_cells.clear();
            self.home_route_tunnel_cooldown = now;
            self.home_route_last_feet = Some(feet);
            self.home_route_progress_at = now;
            self.home_route_leg_started_at = now;
            self.home_route_repath_at = now;
            self.events.push(json!({
                "kind": "go_home_started", "position": feet, "goal": home,
                "reason": takeback_reason,
            }));
            self.events.push(json!({
                "kind": "home_route_started", "position": feet, "goal": home,
            }));
            tracing::info!(position = ?feet, goal = ?home, "go_home started");
        }
        let Some(home) = self.home_center().or_else(|| self.home_entrance()) else {
            self.home_route_active = false;
            self.home_route_go_home = false;
            self.home_route_goal = None;
            self.home_route_interrupted_at = None;
            self.home_route_reason = None;
            return false;
        };
        if self.hide.is_some() {
            self.hide = None;
            self.hide_sealed = false;
            self.hide_seal_since = None;
            self.hide_seal_target = None;
        }
        if self.home_route_reached(stream, feet, home) {
            self.events.push(json!({
                "kind": "home_route_arrived", "position": feet,
            }));
            tracing::info!(position = ?feet, "Home route arrived");
            self.home_route_status = "arrived";
            self.home_route_reason = None;
            if let Some(mut done) = self.active_decision.take() {
                if done.choice == "go_home" {
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.menu_outcomes.push(record);
                } else {
                    self.active_decision = Some(done);
                }
            }
            self.clear_pathfind_flags();
            self.home_route_active = false;
            self.home_route_go_home = false;
            self.home_route_goal = None;
            self.home_route_interrupted_at = None;
            self.respawn_cave_until = None;
            self.get_safe.active = false;
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let skeleton_risk = f32::from(
            self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 20.
            }),
        );
        let dx = home[0] - feet[0];
        let dz = home[2] - feet[2];
        let dist = dx.hypot(dz).max(0.001);
        let anchor = self.home_route_last_feet.unwrap_or(feet);
        let moved = (feet[0] - anchor[0]).hypot(feet[2] - anchor[2]);
        if self.home_route_last_feet.is_none() || moved >= 1.0 {
            self.home_route_last_feet = Some(feet);
            self.home_route_progress_at = now;
        }
        if let Some(goal) = self.home_route_goal {
            let goal_dist_home = (goal[0] - home[0]).hypot(goal[2] - home[2]);
            if goal_dist_home > dist + 4.0 {
                self.home_route_goal = None;
                if !self.home_route_go_home {
                    self.clear_pathfind_flags();
                }
                return true;
            }
            let arrived = (feet[0] - goal[0]).hypot(feet[2] - goal[2]) <= 2.5
                && (feet[1] - goal[1]).abs() <= 2.5;
            if arrived {
                self.events.push(json!({
                    "kind": "home_route_leg_arrived", "cell": base, "position": feet,
                    "distance_to_home": dist,
                }));
                tracing::info!(cell = ?base, distance_to_home = dist, "Home route leg arrived");
                self.home_route_status = "running";
                self.home_route_reason = None;
                self.home_route_leg_index = self.home_route_leg_index.saturating_add(1);
                self.home_route_stall_streak = 0;
                self.home_route_go_home = false;
                self.home_route_goal = None;
                self.clear_pathfind_flags();
                return true;
            }
            let stalled = now.saturating_sub(self.home_route_progress_at) >= Duration::from_secs(12);
            let failed = stalled || (self.route_blocked_hint
                && now.saturating_sub(self.home_route_leg_started_at) >= Duration::from_secs(12));
            if failed {
                let reason = if stalled { "leg_stalled" } else { "leg_no_route" };
                let goal_cell = goal.map(|v| v.floor() as i32);
                self.home_route_stall_streak = self.home_route_stall_streak.saturating_add(1);
                self.events.push(json!({
                    "kind": "home_route_leg_failed", "reason": reason,
                    "stall_streak": self.home_route_stall_streak,
                    "cell": base, "position": feet, "goal": goal,
                }));
                tracing::info!(
                    reason, streak = self.home_route_stall_streak, cell = ?base,
                    goal = ?goal, "Home route leg failed; freeing current feet"
                );
                self.home_route_status = "failed";
                self.home_route_reason = Some(reason.to_owned());
                self.home_route_leg_index = self.home_route_leg_index.saturating_add(1);
                self.home_route_goal = self.home_route_local_leg(feet, home);
                self.home_route_go_home = false;
                self.home_route_leg_started_at = now;
                self.home_route_last_feet = Some(feet);
                self.home_route_progress_at = now;
                self.pathfind.reset();
                self.clear_pathfind_flags();
                let prev_unstuck_origin = self.home_route_unstuck_origin;
                self.home_route_unstuck_active = true;
                self.home_route_unstuck_since = now;
                self.home_route_unstuck_origin = Some(feet);
                self.home_route_unstuck_places = 0;
                let same_feet = prev_unstuck_origin
                    .is_some_and(|origin| origin.map(|v| v.floor() as i32) == base);
                if same_feet {
                    self.home_route_goal = self.home_route_local_leg(feet, home);
                    if self.home_path_toward(stream, collisions, player, feet, goal, now) {
                        self.pursue(Objective::SecureShelter, "go_home: digging or bridging a step");
                        return true;
                    }
                    if now >= self.home_route_tunnel_cooldown {
                        self.events.push(json!({
                            "kind": "route_tunnel_from_stall", "reason": "unstuck_failed_same_feet",
                            "cell": base, "position": feet, "goal": home,
                        }));
                        tracing::info!(cell = ?base, position = ?feet, "Tunneling from a stalled feet cell");
                        let dug = self.route_tunnel_step(stream, collisions, player, feet, home, now);
                        if !dug {
                            self.home_route_tunnel_cooldown = now + Duration::from_secs(5);
                        }
                    }
                    if self.home_route_stall_streak >= 3 {
                        if !self.home_route_failed_cells.contains(&goal_cell) {
                            self.home_route_failed_cells.push(goal_cell);
                        }
                        let sign = if self.home_route_leg_index % 2 == 0 { 1. } else { -1. };
                        self.home_route_heading_offset += sign * 0.6;
                        self.home_route_goal = None;
                        self.home_route_unstuck_active = false;
                    }
                    self.pursue(Objective::SecureShelter, "Home route: tunnel leg from stall");
                    return true;
                }
                if self.route_unstuck(stream, collisions, player, feet, now, 3) {
                    return true;
                }
                if !self.home_route_failed_cells.contains(&goal_cell) {
                    self.home_route_failed_cells.push(goal_cell);
                }
                let sign = if self.home_route_leg_index % 2 == 0 { 1. } else { -1. };
                self.home_route_heading_offset += sign * 0.6;
                self.home_route_stall_streak = 0;
                self.home_route_unstuck_active = false;
                self.events.push(json!({
                    "kind": "home_route_waypoint_rejected", "reason": "unstuck_exhausted",
                    "cell": goal_cell, "position": feet,
                    "heading_offset": self.home_route_heading_offset,
                }));
                tracing::info!(
                    cell = ?goal_cell, heading_offset = self.home_route_heading_offset,
                    "No unstuck action available; pivoting the home route"
                );
                return true;
            }
            if self.home_route_unstuck_target.is_some() {
                if self.route_tunnel_step(stream, collisions, player, feet, home, now) {
                    self.pursue(Objective::SecureShelter, "Home route: tunneling toward home");
                    return true;
                }
            }
            if self.home_path_attempt.is_some()
                && self.home_path_toward(stream, collisions, player, feet, goal, now)
            {
                self.pursue(Objective::SecureShelter, "go_home: digging or bridging a step");
                return true;
            }
            // Latch GoHome once entered for this leg so mid-jump height or
            // distance jitter across 2.5 m / 24 m cannot flip between
            // start_go_home and start_go_to and reset pathfind every tick.
            let want_go_home = dist <= 24.
                || (feet[1] - home[1]).abs() > 2.5
                || self.home_route_stall_streak > 0;
            if want_go_home {
                self.home_route_go_home = true;
            }
            if self.home_route_go_home {
                self.pathfind.start_go_home(home, now);
            } else {
                self.pathfind.start_go_to(goal, 1.5, now);
            }
            match self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Home route: following costed leg",
            ) {
                crate::play::observer::pathfind::SkillOutcome::Active => {}
                crate::play::observer::pathfind::SkillOutcome::Succeeded { .. } => {
                    self.home_route_go_home = false;
                    self.home_route_goal = None;
                    self.home_route_stall_streak = 0;
                }
                crate::play::observer::pathfind::SkillOutcome::Failed { reason } => {
                    let goal_cell = goal.map(|v| v.floor() as i32);
                    if !self.home_route_failed_cells.contains(&goal_cell) {
                        self.home_route_failed_cells.push(goal_cell);
                    }
                    self.home_route_stall_streak = self.home_route_stall_streak.saturating_add(1);
                    let sign = if self.home_route_leg_index % 2 == 0 { 1. } else { -1. };
                    self.home_route_heading_offset += sign * 0.6;
                    self.home_route_go_home = false;
                    self.home_route_goal = None;
                    self.events.push(json!({
                        "kind": "home_route_leg_failed", "reason": reason,
                        "stall_streak": self.home_route_stall_streak,
                        "cell": base, "position": feet, "goal": goal,
                    }));
                    tracing::info!(%reason, cell = ?base, "Home route pathfind leg failed; replanning");
                }
            }
            self.pursue(Objective::SecureShelter, "Home route: following costed leg");
            return true;
        }
        if self.home_route_unstuck_active {
            let origin = self.home_route_unstuck_origin.unwrap_or(feet);
            let freed = (feet[0] - origin[0]).hypot(feet[2] - origin[2]) >= 1.5
                || (feet[1] - origin[1]).abs() >= 1.5
                || now.saturating_sub(self.home_route_unstuck_since) >= Duration::from_secs(12);
            if freed {
                self.events.push(json!({
                    "kind": "route_unstuck_freed", "position": feet,
                    "places": self.home_route_unstuck_places,
                }));
                tracing::info!(position = ?feet, "Home route freed the stuck feet");
                self.home_route_unstuck_active = false;
                self.home_route_unstuck_places = 0;
                self.home_route_stall_streak = 0;
                self.home_route_goal = None;
                self.clear_pathfind_flags();
                return true;
            }
            if self.route_unstuck(stream, collisions, player, feet, now, 3) {
                return true;
            }
            self.home_route_goal = self.home_route_local_leg(feet, home);
            if now >= self.home_route_tunnel_cooldown {
                let dug = self.route_tunnel_step(stream, collisions, player, feet, home, now);
                if !dug {
                    self.home_route_tunnel_cooldown = now + Duration::from_secs(5);
                }
            }
            self.pursue(Objective::SecureShelter, "Home route: tunnel leg from stall");
            return true;
        }
        if dist <= 20. && self.home_route_stall_streak == 0 {
            self.home_route_go_home = true;
            self.home_route_goal = Some(home);
            self.home_route_leg_started_at = now;
            self.home_route_progress_at = now;
            self.home_route_repath_at = now;
            self.home_route_status = "running";
            self.home_route_reason = None;
            self.pathfind.start_go_home(home, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Home route: final approach to home",
            );
            self.pursue(Objective::SecureShelter, "Home route: final approach to home");
            return true;
        }
        let base_angle = dz.atan2(dx);
        let span = 20f32.min(dist);
        let mut planned = None;
        for attempt in 0..6 {
            let angle = base_angle + self.home_route_heading_offset
                + (attempt as f32) * 0.6 * if attempt % 2 == 0 { 1. } else { -1. };
            let candidate = [
                feet[0] + angle.cos() * span,
                feet[1],
                feet[2] + angle.sin() * span,
            ];
            let cell = candidate.map(|v| v.floor() as i32);
            if self.home_route_failed_cells.contains(&cell) {
                continue;
            }
            if let Some(leg) = crate::play::observer::navigation::leg_cost(
                |_, to| {
                    super::terrain::identifier(stream, collisions, to.map(|v| v.floor() as i32))
                        .map(|id| id == "minecraft:air")
                },
                feet,
                candidate,
                skeleton_risk,
            ) {
                planned = Some((candidate, leg));
                break;
            }
        }
        let Some((waypoint, leg)) = planned else {
            self.events.push(json!({
                "kind": "go_home_blocked", "reason": "all_headings_blocked",
                "cell": base, "position": feet, "goal": home,
            }));
            self.events.push(json!({
                "kind": "home_route_leg_failed", "reason": "all_headings_blocked",
                "cell": base, "position": feet, "goal": home,
            }));
            self.home_route_status = "failed";
            self.home_route_reason = Some("all_headings_blocked".to_owned());
            self.home_route_heading_offset = 0.;
            self.home_route_failed_cells.clear();
            self.home_route_unstuck_active = true;
            self.home_route_unstuck_since = now;
            self.home_route_unstuck_origin = Some(feet);
            self.home_route_unstuck_places = 0;
            self.home_route_goal = self.home_route_local_leg(feet, home);
            self.route_tunnel_step(stream, collisions, player, feet, home, now);
            self.pursue(Objective::SecureShelter, "Home route: tunnel or staircase leg");
            return true;
        };
        self.home_route_goal = Some(waypoint);
        self.home_route_leg_started_at = now;
        self.home_route_progress_at = now;
        self.home_route_repath_at = now;
        self.events.push(json!({
            "kind": "home_route_leg_planned", "kind_of_leg": leg.kind,
            "cell": leg.cell, "cost": leg.cost, "skeleton_risk": leg.skeleton_risk,
            "position": feet, "goal": waypoint,
        }));
        tracing::info!(
            kind = leg.kind, cell = ?leg.cell, cost = leg.cost,
            "Planned home route leg"
        );
        self.home_route_status = "running";
        self.home_route_reason = None;
        if self.route_blocked_hint {
            self.route_tunnel_step(stream, collisions, player, feet, home, now);
            self.pursue(Objective::SecureShelter, "Home route: tunnel or staircase leg");
            return true;
        }
        self.pursue(Objective::SecureShelter, "Home route: following costed leg");
        true
    }
}


impl Gear {
    /// Seal a pocket where the player stands after a night respawn far from
    /// home, hold until dawn, then hand back to the home route.
    /// Next leg goal, capped at 20 blocks toward home and rotated away from
    /// cells previously rejected for this route. Never returns the far anchor.
    pub(super) fn home_route_local_leg(&self, feet: [f32; 3], home: [f32; 3]) -> Option<[f32; 3]> {
        let dx = home[0] - feet[0];
        let dz = home[2] - feet[2];
        let dist = dx.hypot(dz);
        let base_angle = dz.atan2(dx);
        let span = 20f32.min(dist.max(1.));
        let rise = ((home[1] - feet[1]) * (span / dist.max(1.))).clamp(-2., 3.);
        for attempt in 0..8 {
            let angle = base_angle + self.home_route_heading_offset
                + (attempt as f32) * 0.6 * if attempt % 2 == 0 { 1. } else { -1. };
            let candidate = [
                feet[0] + angle.cos() * span,
                feet[1] + rise,
                feet[2] + angle.sin() * span,
            ];
            if !self
                .home_route_failed_cells
                .contains(&candidate.map(|v| v.floor() as i32))
            {
                return Some(candidate);
            }
        }
        Some([
            feet[0] + dx / dist.max(1.) * span,
            feet[1] + rise,
            feet[2] + dz / dist.max(1.) * span,
        ])
    }

    /// Whether the player is more than 30 blocks horizontally from home.
    pub(in crate::play) fn far_from_home(&self, feet: [f32; 3]) -> bool {
        self.home_center()
            .or_else(|| self.home_entrance())
            .is_some_and(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]) > 30.)
    }

    /// Whether the single persistent night-pocket owner holds the tick:
    /// while holding a sealed pocket (step 6), climbing out at dawn (step 7),
    /// or below the surface mid-dig, or at night outside a closed refuge when
    /// far from home or already in an active pocket episode.
    pub(in crate::play) fn night_pocket_due(&self, feet: [f32; 3]) -> bool {
        let below_surface = self
            .dig_pocket_target
            .is_some_and(|anchor| feet[1] < anchor[1] as f32 - 0.5);
        if self.dig_pocket_step >= 6
            || self.pocket_state == "decoy_burrow"
            || (self.burrow_away.is_some() && self.decoy_active)
            || (matches!(self.dig_pocket_step, 1..=5) && below_surface)
        {
            return true;
        }
        if self.expedition_dusk_pocket_due(feet) && !self.in_closed_refuge {
            return true;
        }
        self.dark
            && !self.in_closed_refuge
            && !self.doorway_plug_active
            && (self.dig_pocket_step > 0
                || self.pocket_origin.is_some()
                || self.far_from_home(feet)
                || self.expedition_pocket_away(feet))
    }

    /// True while actively breaking, dropping, sealing, holding sealed, or
    /// exiting a verified pocket so melee retaliation and basin-escape do not
    /// steal aim or walk the player out of cover.
    pub(in crate::play) fn pocket_busy(&self) -> bool {
        self.dig_pocket_step >= 1
            || self.pocket_state == "decoy_burrow"
            || (self.burrow_away.is_some() && self.decoy_active)
    }

    /// True once the pocket cavity is verified sealed on all six sides.
    pub(in crate::play) fn pocket_holding_sealed(&self) -> bool {
        self.dig_pocket_step == 6 && self.hide_sealed
    }

    /// On a night join, keep a closed cavity instead of digging a new pocket.
    /// Feet and head must be air, and every face of the 1x2 cell must be solid
    /// in the loaded voxel grid.
    fn adopt_closed_cavity_if_due(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.dig_pocket_step != 0 || self.in_closed_refuge {
            return false;
        }
        if !(self.dark
            || self.dusk_near
            || self.after_dawn
            || self.expedition_pocket_window())
        {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let air = |cell: [i32; 3]| {
            terrain::identifier(stream, collisions, cell).is_some_and(pocket_air_id)
        };
        if !air(base) || !air([base[0], base[1] + 1, base[2]]) {
            return false;
        }
        let (sides, solid_flags, all_solid) = verify_cavity_six_sides(stream, collisions, base);
        if !all_solid {
            return false;
        }
        let roof = [base[0], base[1] + 2, base[2]];
        let mut surface_y = roof[1] + 1;
        for y in (roof[1] + 1)..=(roof[1] + 8) {
            let stand = [base[0], y, base[2]];
            let head = [base[0], y + 1, base[2]];
            let floor = [base[0], y - 1, base[2]];
            let floor_solid = terrain::identifier(stream, collisions, floor)
                .is_some_and(pocket_solid_id);
            if air(stand) && air(head) && floor_solid {
                surface_y = y;
                break;
            }
        }
        self.dig_pocket_step = 6;
        self.dig_pocket_target = Some([base[0], surface_y, base[2]]);
        self.dig_pocket_goal = None;
        self.dig_pocket_started_at = now;
        self.dig_pocket_sent_at = Duration::ZERO;
        self.pocket_origin = Some(feet);
        self.pocket_started_at = now;
        self.pocket_state = "sealed_verified";
        self.hide = Some((now, base[1] as f32, base[1] as f32));
        self.hide_sealed = true;
        self.hide_at_floor = true;
        self.hide_roof = Some(roof);
        self.hide_seal_target = Some(roof);
        self.hide_seal_column = Some([base[0], base[2]]);
        self.goal = None;
        self.mine = None;
        self.use_block = None;
        self.holding_now = true;
        self.set_get_safe_step("hold_pocket", feet);
        self.events.push(json!({
            "kind": "dig_pocket_adopted",
            "reason": "night_join_closed_cavity",
            "cell": base,
            "roof": roof,
            "surface_y": surface_y,
            "position": feet,
            "sides": sides,
            "solid": solid_flags,
            "all_solid": true,
        }));
        self.events.push(json!({
            "kind": "get_safe_pocket_sealed_verified",
            "cell": base,
            "roof": roof,
            "position": feet,
            "sides": sides,
            "solid": solid_flags,
            "all_solid": true,
            "reason": "night_join_closed_cavity",
        }));
        tracing::info!(
            cell = ?base,
            roof = ?roof,
            surface_y,
            position = ?feet,
            "Adopted the closed cavity as the sealed night pocket"
        );
        self.pursue(Objective::Escape, "Get safe: holding sealed pocket until dawn");
        self.note(super::escape::HIDING);
        true
    }

    fn reset_night_pocket_state(&mut self) {
        self.survival.pocket_roof = None;
        self.survival.pocket_hide_fallback = false;
        self.survival.pocket_gate.reset();
        self.survival.pocket_exit_hold_since = None;
        self.survival.pocket_exit_hold_log_at = None;
        self.survival.pocket_exit_health = None;
        self.survival.pocket_exit_started_at = None;
        self.survival.pocket_exit_away = None;
        self.survival.pocket_exit_bound_threat = None;
        self.survival.pocket_exit_player_seen = None;
        self.dig_pocket_step = 0;
        self.dig_pocket_target = None;
        self.dig_pocket_goal = None;
        self.dig_pocket_started_at = Duration::ZERO;
        self.dig_pocket_sent_at = Duration::ZERO;
        self.pocket_origin = None;
        self.pocket_started_at = Duration::ZERO;
        self.pocket_state = "";
        self.pocket_relocations = 0;
        self.get_safe.active = false;
        self.clear_pathfind_flags();
    }

    /// Drop a leftover gather_wood trip so its goal cannot survive into
    /// go_home or flee.
    pub(in crate::play::gear) fn clear_wood_trip_for_choice(&mut self, choice: &str) {
        let Some((dest, leg, _)) = self.wood_trip else {
            return;
        };
        if self.goal == Some(dest) || self.goal == Some(leg) {
            self.goal = None;
        }
        self.wood_trip = None;
        self.events.push(json!({
            "kind": "wood_trip_cleared",
            "reason": choice,
            "destination": dest,
            "leg": leg,
        }));
        tracing::info!(choice, destination = ?dest, "Cleared a leftover wood trip goal");
    }

    fn water_block(id: Option<&str>) -> bool {
        matches!(id, Some("minecraft:water" | "minecraft:flowing_water"))
    }

    pub(in crate::play::gear) fn player_in_water(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
    ) -> bool {
        let cell = feet.map(|v| v.floor() as i32);
        Self::water_block(terrain::identifier(stream, collisions, cell))
            || Self::water_block(terrain::identifier(
                stream,
                collisions,
                [cell[0], cell[1] + 1, cell[2]],
            ))
    }

    pub(in crate::play::gear) fn goal_cell_is_water(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        goal: [f32; 3],
    ) -> bool {
        let cell = goal.map(|v| v.floor() as i32);
        Self::water_block(terrain::identifier(stream, collisions, cell))
            || Self::water_block(terrain::identifier(
                stream,
                collisions,
                [cell[0], cell[1] - 1, cell[2]],
            ))
    }

    /// Nearest standable dry cell around a player in water.
    pub(in crate::play::gear) fn nearest_standable_dry_cell(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        let base = feet.map(|v| v.floor() as i32);
        for radius in 1..=16_i32 {
            let mut best: Option<([i32; 3], f32)> = None;
            for dx in -radius..=radius {
                for dz in -radius..=radius {
                    if dx.abs() != radius && dz.abs() != radius {
                        continue;
                    }
                    for dy in -4..=4 {
                        let p = [base[0] + dx, base[1] + dy, base[2] + dz];
                        let floor = terrain::identifier(
                            stream,
                            collisions,
                            [p[0], p[1] - 1, p[2]],
                        );
                        let feet_id = terrain::identifier(stream, collisions, p);
                        let head_id = terrain::identifier(
                            stream,
                            collisions,
                            [p[0], p[1] + 1, p[2]],
                        );
                        if floor.is_some_and(terrain::natural_solid)
                            && feet_id == Some("minecraft:air")
                            && head_id == Some("minecraft:air")
                        {
                            let d = (p[0] as f32 + 0.5 - feet[0])
                                .hypot(p[2] as f32 + 0.5 - feet[2]);
                            if best.is_none_or(|(_, bd)| d < bd) {
                                best = Some((p, d));
                            }
                        }
                    }
                }
            }
            if let Some((p, _)) = best {
                return Some([p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5]);
            }
        }
        None
    }

    /// If the current goal sits in water, replace it with a dry stand.
    pub(in crate::play::gear) fn keep_goal_out_of_water(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
        fallback: [f32; 3],
    ) {
        let Some(goal) = self.goal else {
            if self.player_in_water(stream, collisions, feet) {
                self.goal = Some(fallback);
                self.pathfind_close = true;
            }
            return;
        };
        if self.goal_cell_is_water(stream, collisions, goal) {
            let dry = if self.goal_cell_is_water(stream, collisions, fallback) {
                self.nearest_standable_dry_cell(stream, collisions, feet)
                    .unwrap_or(fallback)
            } else {
                fallback
            };
            self.goal = Some(dry);
            self.pathfind_close = true;
        }
    }

    /// Whether a flee or combat owner may take the tick from an
    /// unsealed pocket dig (steps 1 to 5), preempting the pocket when
    /// it may. The pocket keeps the tick only while the player is
    /// below the surface with no mob inside: a model flee served
    /// while the player still stands on the surface wins (R104: the
    /// flee at 9:01:03 PM EST was recorded and never carried out at
    /// full health), and a mob inside the shaft wins at any depth.
    fn pocket_dig_allows_owner(&mut self, feet: [f32; 3], now: Duration) -> bool {
        if !matches!(self.dig_pocket_step, 1..=5) {
            return true;
        }
        let creeper_fuse = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                && t["kind"].as_str().unwrap_or_default().contains("creeper")
        });
        let mob_in_shaft = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 2.5
        });
        let below_surface = self
            .dig_pocket_target
            .is_some_and(|anchor| feet[1] < anchor[1] as f32 - 0.5);
        let model_flee = self
            .active_decision
            .as_ref()
            .is_some_and(|active| active.choice == "flee");
        if creeper_fuse {
            self.preempt_night_pocket("creeper_fuse", feet, now);
            true
        } else if mob_in_shaft {
            self.preempt_night_pocket("mob_in_shaft", feet, now);
            // Hand the tick to an owner that acts: flee takes the next
            // 10 s even at full health, and the dig may not restart in
            // the same cell meanwhile (R105: preempt and restart every
            // 35 ms with no owner acting).
            self.pocket_preempt_flee_until = Some(now + Duration::from_secs(10));
            true
        } else if !below_surface && model_flee {
            self.preempt_night_pocket("model_flee_on_surface", feet, now);
            true
        } else {
            false
        }
    }

    /// Record an explicit emergency preemption of an unsealed night pocket
    /// (such as a fusing creeper within 5 blocks) and hand off cleanly.
    fn preempt_night_pocket(&mut self, reason: &str, feet: [f32; 3], _now: Duration) {
        let step = self.dig_pocket_step;
        let cell = feet.map(|v| v.floor() as i32);
        self.events.push(json!({
            "kind": "night_pocket_preempted",
            "reason": reason,
            "step": step,
            "cell": cell,
            "position": feet,
        }));
        self.menu_interventions.push(super::contract_v3::intervention_frame(
            self.active_decision.as_ref(),
            "night_pocket_preempted",
            reason,
            json!({ "step": step, "cell": cell, "position": feet }),
        ));
        tracing::info!(reason, step, position = ?feet, "Night pocket preempted by emergency");
        eprintln!(
            "Night pocket preempted reason={reason} step={step} pos={feet:?}"
        );
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
        self.hide = None;
        self.hide_sealed = false;
        self.hide_roof = None;
        self.hide_seal_target = None;
        self.reset_night_pocket_state();
    }

    pub(super) fn tick_night_pocket(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if !alive {
            if self.pocket_origin.is_some()
                || self.dig_pocket_step > 0
                || self.dig_pocket_goal.is_some()
            {
                self.events.push(json!({
                    "kind": "get_safe_pocket_release", "reason": "death",
                    "position": feet, "state": self.pocket_state,
                }));
                tracing::info!(reason = "death", position = ?feet, "Night pocket released");
            }
            self.reset_night_pocket_state();
            return false;
        }
        if self.adopt_closed_cavity_if_due(stream, collisions, feet, now) {
            return true;
        }
        // Deliberate dawn exit runs to completion even after self.dark flips false.
        if self.dig_pocket_step == 7 {
            return self.tick_dig_down_pocket(stream, collisions, player, feet, now);
        }
        // Active sideways decoy burrow runs through the natural-block tunnel
        // and seam seal behind the player before resuming the sealed pocket hold.
        if self.pocket_state == "decoy_burrow"
            || (self.burrow_away.is_some() && self.decoy_active)
        {
            self.pocket_state = "decoy_burrow";
            let drove = self.dig_in(stream, collisions, player, feet, now, true, true, true);
            if self.burrow_away.is_some() {
                self.dig_pocket_started_at = now;
            } else {
                let base = feet.map(|v| v.floor() as i32);
                let (sides, solid_flags, all_solid) =
                    verify_cavity_six_sides(stream, collisions, base);
                let seal_timed_out =
                    now.saturating_sub(self.dig_pocket_started_at) >= Duration::from_secs(20);
                if self.hide_sealed || all_solid || !drove || seal_timed_out {
                    let prev_surface_y = self
                        .dig_pocket_target
                        .map_or(base[1] + 2, |anchor| anchor[1].max(base[1] + 2));
                    self.dig_pocket_target = Some([base[0], prev_surface_y, base[2]]);
                    // The burrow left the dug column, so its ceiling is void.
                    self.survival.pocket_roof = None;
                    self.survival.pocket_hide_fallback = false;
                    self.dig_pocket_step = 6;
                    self.dig_pocket_started_at = now;
                    self.dig_pocket_sent_at = Duration::ZERO;
                    if self.pocket_seal_refused("decoy_seal", base, stream, collisions, feet, now) {
                        return true;
                    }
                    self.hide_sealed = self.hide_sealed || all_solid;
                    self.pocket_state = "sealed_verified";
                    self.set_get_safe_step("hold_pocket", feet);
                    self.events.push(json!({
                        "kind": "decoy_burrow_sealed",
                        "cell": base,
                        "position": feet,
                        "sides": sides,
                        "solid": solid_flags,
                        "all_solid": all_solid,
                        "hide_sealed": self.hide_sealed,
                    }));
                    tracing::info!(
                        cell = ?base,
                        position = ?feet,
                        all_solid,
                        hide_sealed = self.hide_sealed,
                        "Decoy burrow sealed at new offset"
                    );
                }
            }
            return true;
        }
        let dusk_pocket = self.expedition_dusk_pocket_due(feet);
        if !self.dark
            && !dusk_pocket
            && !(self.after_dawn && (self.pocket_holding_sealed() || self.covered()))
        {
            let below_surface = self
                .dig_pocket_target
                .is_some_and(|anchor| feet[1] < anchor[1] as f32 - 0.5);
            if self.pocket_state == "reseal_after_exit_damage" {
                return self.tick_dig_down_pocket(stream, collisions, player, feet, now);
            }
            if self.dig_pocket_step == 6
                || (matches!(self.dig_pocket_step, 1..=5) && below_surface)
            {
                let opening = self.hide_roof.unwrap_or_else(|| {
                    let cell = feet.map(|v| v.floor() as i32);
                    [cell[0], cell[1] + 2, cell[2]]
                });
                if self.hold_pocket_exit_for_threat(stream, collisions, feet, now, opening) {
                    return true;
                }
                self.events.push(json!({
                    "kind": "get_safe_pocket_release", "reason": "dawn",
                    "position": feet, "state": "dawn_exit",
                    "exit_side": self.survival.pocket_exit_away,
                }));
                tracing::info!(reason = "dawn", position = ?feet, "Night pocket dawn exit started");
                eprintln!("Night pocket dawn exit started pos={feet:?}");
                self.dig_pocket_step = 7;
                self.dig_pocket_started_at = now;
                self.dig_pocket_sent_at = Duration::ZERO;
                self.survival.pocket_exit_health = self.health_fraction;
                self.survival.pocket_exit_started_at = Some(now);
                self.hide = None;
                self.hide_sealed = false;
                // Keep hide_roof through the climb so the dawn-exit hold
                // still names the opening after the player starts to leave.
                self.hide_seal_target = None;
                self.pocket_state = "dawn_exit";
                self.note("Exiting night pocket at dawn");
                return self.tick_dig_down_pocket(stream, collisions, player, feet, now);
            }
            if self.pocket_origin.is_some()
                || self.dig_pocket_step > 0
                || self.dig_pocket_goal.is_some()
            {
                self.events.push(json!({
                    "kind": "get_safe_pocket_release", "reason": "dawn",
                    "position": feet, "state": self.pocket_state,
                }));
                tracing::info!(reason = "dawn", position = ?feet, "Night pocket released");
                self.reset_night_pocket_state();
            }
            return false;
        }
        if self.in_closed_refuge {
            if self.pocket_origin.is_some()
                || self.dig_pocket_step > 0
                || self.dig_pocket_goal.is_some()
            {
                self.events.push(json!({
                    "kind": "get_safe_pocket_release", "reason": "in_closed_refuge",
                    "position": feet, "state": self.pocket_state,
                }));
                tracing::info!(reason = "in_closed_refuge", position = ?feet, "Night pocket released");
                self.reset_night_pocket_state();
            }
            return false;
        }
        let Some(home) = self.home_center().or_else(|| self.home_entrance()) else {
            return false;
        };
        if self.doorway_plug_active {
            return false;
        }
        if !self.far_from_home(feet)
            && !self.expedition_pocket_away(feet)
            && !self.expedition_dusk_pocket_due(feet)
            && self.dig_pocket_step == 0
            && self.pocket_origin.is_none()
        {
            return false;
        }
        if !(self.dark && self.survival.pocket_hide_fallback)
            && self.tick_dig_down_pocket(stream, collisions, player, feet, now)
        {
            return true;
        }
        // Fallback if no eligible natural dig-down column exists within 24 blocks:
        // keep the existing hide/seal fallback while holding the night pocket owner.
        if alive && self.dark && self.covered() && self.pocket_origin.is_some()
            && self.pocket_state != "sealed_verified"
        {
            let base = feet.map(|v| v.floor() as i32);
            let (sides, solid, all_solid) = verify_cavity_six_sides(stream, collisions, base);
            if all_solid
                && self.pocket_seal_refused("fallback_seal", base, stream, collisions, feet, now)
            {
                return true;
            }
            if all_solid {
                self.pocket_state = "sealed_verified";
                self.events.push(json!({
                    "kind": "get_safe_pocket_sealed_verified", "cell": base,
                    "position": feet, "sides": sides, "solid": solid,
                    "all_solid": true,
                }));
                tracing::info!(cell = ?base, solid = ?solid, "Night pocket seal verified on six sides");
                eprintln!("Night pocket seal verified cell={base:?} solid={solid:?}");
            }
        }
        if self.covered() {
            self.goal = None;
            self.mine = None;
            self.use_block = None;
            self.holding_now = true;
            self.pursue(Objective::Escape, "Get safe: holding sealed pocket until dawn");
            self.note(super::escape::HIDING);
            return true;
        }
        let close_hostile = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        });
        let served_hide = self
            .active_decision
            .as_ref()
            .is_some_and(|active| active.choice == "hide");
        if close_hostile && !served_hide && self.pocket_origin.is_none() {
            return false;
        }
        let origin = *self.pocket_origin.get_or_insert(feet);
        if self.pocket_started_at == Duration::ZERO {
            self.pocket_started_at = now;
        }
        let base = feet.map(|v| v.floor() as i32);
        let set_state = |gear: &mut Gear, state: &'static str| {
            if gear.pocket_state != state {
                gear.pocket_state = state;
                gear.events.push(json!({
                    "kind": "get_safe_pocket_state", "state": state,
                    "cell": base, "position": feet,
                }));
                tracing::info!(state, cell = ?base, position = ?feet, "Night pocket state");
            }
        };
        let mut gear = self;
        let fills = pocket_fill_count(player);
        if fills >= 2 && gear.hide.is_none() && !gear.covered() {
            gear.dig_in(stream, collisions, player, feet, now, true, true, true);
            gear.events.push(json!({
                "kind": "get_safe_pocket_seal_attempt", "cell": base,
                "position": feet, "fill_count": fills,
                "reason": "established_hide_with_fill",
            }));
            tracing::info!(cell = ?base, fills, "Established a pocket hide with fill ready to seal");
        }
        if gear.hide.is_some() && !gear.covered() {
            if fills >= 2 {
                gear.gather_fill_step(stream, collisions, player, feet, now);
                set_state(gear, "seal_sides");
                if gear.seal_shaft(stream, collisions, player, feet, None, now, false) {
                    gear.events.push(json!({
                        "kind": "get_safe_pocket_sealed", "cell": base, "position": feet,
                        "reason": "natural_face_sealed", "fill_count": fills,
                    }));
                    tracing::info!(cell = ?base, fills, "Night pocket sealed");
                    return true;
                }
            } else {
                set_state(gear, "gather_fill");
                if gear.pocket_mine_attempt(stream, collisions, player, feet, now)
                    || now.saturating_sub(gear.pocket_log_at) < Duration::from_secs(5)
                {
                    return true;
                }
                gear.pocket_log_at = now;
                gear.pocket_rejected_fill_cells
                    .retain(|(_, until)| *until > now);
                let failed = gear.home_route_unstuck_target.unwrap_or(base);
                if !gear
                    .pocket_rejected_fill_cells
                    .iter()
                    .any(|(cell, _)| *cell == failed)
                {
                    let block = super::terrain::identifier(stream, collisions, failed)
                        .unwrap_or("unknown");
                    gear.pocket_rejected_fill_cells
                        .push((failed, now + Duration::from_secs(120)));
                    gear.events.push(json!({
                        "kind": "get_safe_pocket_cell_rejected", "cell": failed,
                        "block": block, "position": feet, "reason": "two_tries_no_break",
                        "rejected_for_seconds": 120,
                    }));
                    tracing::info!(
                        cell = ?failed, block, "Rejected pocket fill cell for 120 s after 2 tries"
                    );
                }
                gear.home_route_unstuck_target = None;
                gear.mine = None;
                gear.mine_exact = false;
                gear.pocket_log_at = now + Duration::from_secs(5);
                return true;
            }
            if now.saturating_sub(gear.pocket_started_at) >= Duration::from_secs(25)
                && now >= gear.pocket_log_at + Duration::from_secs(10)
            {
                gear.pocket_log_at = now;
                gear.pocket_relocations = gear.pocket_relocations.saturating_add(1);
                gear.events.push(json!({
                    "kind": "get_safe_pocket_relocate", "cell": base, "position": feet,
                    "attempt": gear.pocket_relocations, "reason": "seal_no_face",
                }));
                tracing::info!(cell = ?base, "Night pocket cannot be sealed here; relocating");
                gear.hide = None;
                gear.hide_seal_since = None;
                gear.hide_seal_target = None;
            }
            gear.pursue(Objective::Escape, "Get safe: sealing pocket sides");
            return true;
        }
        if gear.covered() {
            set_state(gear, "hold");
            if gear.shaft_hold_ranged_threat(stream, collisions, player, feet, now) {
                return true;
            }
            gear.goal = None;
            gear.pursue(Objective::Escape, "Get safe: holding sealed pocket until dawn");
            return true;
        }
        if gear.pocket_relocations >= 3 {
            set_state(gear, "hold_in_place");
            gear.goal = None;
            gear.pursue(Objective::Escape, "Get safe: holding where we stand");
            return true;
        }
        set_state(gear, "dig_or_pillar");
        let before = gear.dig_refusal;
        if gear.dig_in(stream, collisions, player, feet, now, true, true, true) {
            gear.events.push(json!({
                "kind": "get_safe_pocket_started", "cell": base, "position": feet,
                "reason": "night_far_from_home",
            }));
            tracing::info!(cell = ?base, "Night pocket dig started");
            gear.pursue(Objective::Escape, "Get safe: digging or pillaring a pocket");
            return true;
        }
        if before.is_none() && now.saturating_sub(gear.pocket_started_at) >= Duration::from_secs(20)
            && now >= gear.pocket_log_at + Duration::from_secs(10)
        {
            gear.pocket_log_at = now;
            gear.pocket_relocations = gear.pocket_relocations.saturating_add(1);
            let toward = [
                origin[0] + (home[0] - origin[0]).clamp(-10., 10.),
                origin[1],
                origin[2] + (home[2] - origin[2]).clamp(-10., 10.),
            ];
            gear.events.push(json!({
                "kind": "get_safe_pocket_relocate", "cell": base, "position": feet,
                "goal": toward, "attempt": gear.pocket_relocations,
                "reason": "no_diggable_ground",
            }));
            tracing::info!(cell = ?base, goal = ?toward, "Moving to a natural face to seal a pocket");
            gear.pathfind.start_go_to(toward, 1.5, now);
        }
        if gear.pocket_relocations > 0 {
            let _ = gear.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Get safe: seeking a natural face to seal",
            );
        }
        gear.pursue(Objective::Escape, "Get safe: seeking a natural face to seal");
        true
    }
}

/// Count fill blocks the pocket seal accepts, counting grass_block as dirt
/// for the gather decision (Bedrock breaks it while digging natural ground).
fn pocket_fill_count(player: &PlayerState) -> u32 {
    let mut count = 0;
    for (_, id, n) in super::items(player) {
        if matches!(
            id,
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:cobblestone"
                | "minecraft:cobbled_deepslate"
                | "minecraft:granite"
                | "minecraft:diorite"
                | "minecraft:andesite"
                | "minecraft:stone"
                | "minecraft:gravel"
                | "minecraft:sand"
        ) && n > 0
        {
            count += n;
        }
    }
    count
}

impl Gear {
    /// Mine one natural block for pocket fill and hold the intent until the
    /// server confirms the break, so its drop can be picked up.
    fn pocket_mine_attempt(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.pocket_rejected_fill_cells.retain(|(_, until)| *until > now);
        if self.home_route_unstuck_target.is_none() {
            self.home_route_unstuck_cooldown = Duration::ZERO;
        }
        if let Some(cell) = self.home_route_unstuck_target {
            if now.saturating_sub(self.home_route_unstuck_sent_at) < Duration::from_secs(4) {
                return true;
            }
            self.home_route_unstuck_target = None;
            self.mine = None;
            self.mine_exact = false;
        }
        if now < self.home_route_unstuck_cooldown {
            return true;
        }
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let cells = [
            [base[0] + 1, base[1], base[2]],
            [base[0] - 1, base[1], base[2]],
            [base[0], base[1], base[2] + 1],
            [base[0], base[1], base[2] - 1],
            [base[0], base[1] - 1, base[2]],
        ];
        let own = self.own_structure_cells(stream.current_dimension());
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let stage = |cell: [i32; 3], block: &str, name: &str, reason: &str| {
            tracing::info!(
                cell = ?cell, block, stage = name, reason,
                "Pocket fill gather stage"
            );
        };
        for cell in cells {
            let Some(block) = id(cell) else { continue };
            if self
                .pocket_rejected_fill_cells
                .iter()
                .any(|(rejected, _)| *rejected == cell)
            {
                stage(cell, block, "selection", "cell_rejected_120s");
                continue;
            }
            if self.dig_refusal.is_some() {
                stage(cell, block, "selection", "dig_refusal");
                continue;
            }
            if !matches!(
                block,
                "minecraft:dirt"
                    | "minecraft:grass_block"
                    | "minecraft:stone"
                    | "minecraft:cobblestone"
                    | "minecraft:gravel"
                    | "minecraft:sand"
            ) {
                stage(cell, block, "selection", "not_natural_fill");
                continue;
            }
            if super::terrain::is_constructed(block)
                || super::terrain::first_constructed(stream, collisions, cell, &own).is_some()
            {
                stage(cell, block, "builds_guard", "constructed_or_own_structure");
                continue;
            }
            // Keep the pocket closed: every neighbour that is not the pocket
            // itself has to stay solid, including the block under a floor cut.
            let pocket = [base, [base[0], base[1] + 1, base[2]]];
            let opens = [
                [1, 0, 0],
                [-1, 0, 0],
                [0, 0, 1],
                [0, 0, -1],
                [0, 1, 0],
                [0, -1, 0],
            ]
            .iter()
            .any(|&[dx, dy, dz]| {
                let next = [cell[0] + dx, cell[1] + dy, cell[2] + dz];
                if pocket.contains(&next) {
                    return false;
                }
                !id(next).is_some_and(super::terrain::shelter_shell_solid)
            });
            if opens || cell[1] >= base[1] + 2 {
                stage(cell, block, "shell_rule", "outer_neighbour_open");
                continue;
            }
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            let mut visible = false;
            let mut last_dist = 0.;
            for face in 0..6u8 {
                let aim = super::terrain::face_center(cell, face);
                let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                let delta = aim_vec - eye;
                let dist = delta.length_squared().sqrt();
                last_dist = dist;
                if dist <= 0.01 || dist > f64::from(super::INTERACTION_DISTANCE) {
                    stage(cell, block, "reach", "out_of_reach");
                    continue;
                }
                if world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.block_pos == cell)
                {
                    visible = true;
                    break;
                }
            }
            if !visible {
                stage(cell, block, "ray", "line_of_sight_blocked");
                self.events.push(json!({
                    "kind": "get_safe_pocket_mine_ray_miss", "cell": cell,
                    "block": block, "position": feet, "distance": last_dist,
                }));
                continue;
            }
            stage(cell, block, "reach_and_ray", "accepted");
            self.clear_pathfind_flags();
            super::close(player);
            let tool = if matches!(
                block,
                "minecraft:stone" | "minecraft:deepslate" | "minecraft:cobblestone"
            ) {
                "_pickaxe"
            } else {
                "_shovel"
            };
            super::select_tool(player, tool);
            stage(cell, block, "tool", tool);
            self.mine = Some(cell);
            self.mine_exact = true;
            self.home_route_unstuck_target = Some(cell);
            self.home_route_unstuck_sent_at = now;
            stage(cell, block, "dig_issued", "mine_exact");
            self.events.push(json!({
                "kind": "get_safe_pocket_gather_fill", "cell": cell,
                "block": block, "position": feet,
            }));
            tracing::info!(cell = ?cell, %block, "Gathering natural fill for the pocket");
            return true;
        }
        false
    }
}

/// Whether a block identifier is a solid barrier (non-air, non-fluid, non-plant)
/// suitable as a pocket wall, floor, or roof.
pub(super) fn pocket_solid_id(id: &str) -> bool {
    !matches!(
        id,
        "minecraft:air"
            | "minecraft:cave_air"
            | "minecraft:void_air"
            | "minecraft:water"
            | "minecraft:flowing_water"
            | "minecraft:lava"
            | "minecraft:flowing_lava"
            | "minecraft:short_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:deadbush"
            | "minecraft:snow_layer"
            | "minecraft:vine"
            | "minecraft:leaf_litter"
            | "minecraft:torch"
            | "minecraft:wall_torch"
            | "minecraft:dandelion"
            | "minecraft:poppy"
    )
}

/// Verify all six sides enclosing the 1x2x1 player cavity at `base` (feet) and
/// `base + [0, 1, 0]` (head): +X, -X, +Y (roof at y+2), -Y (floor at y-1),
/// +Z, -Z (each horizontal wall checked at both feet and head height).
fn verify_cavity_six_sides(
    stream: &WorldStream,
    collisions: &Blocks,
    base: [i32; 3],
) -> ([[i32; 3]; 6], [bool; 6], bool) {
    let solid = |cell: [i32; 3]| {
        super::terrain::identifier(stream, collisions, cell).is_some_and(pocket_solid_id)
    };
    let sides = [
        [base[0] + 1, base[1], base[2]],
        [base[0] - 1, base[1], base[2]],
        [base[0], base[1] + 2, base[2]],
        [base[0], base[1] - 1, base[2]],
        [base[0], base[1], base[2] + 1],
        [base[0], base[1], base[2] - 1],
    ];
    let ok = [
        solid([base[0] + 1, base[1], base[2]]) && solid([base[0] + 1, base[1] + 1, base[2]]),
        solid([base[0] - 1, base[1], base[2]]) && solid([base[0] - 1, base[1] + 1, base[2]]),
        solid([base[0], base[1] + 2, base[2]]),
        solid([base[0], base[1] - 1, base[2]]),
        solid([base[0], base[1], base[2] + 1]) && solid([base[0], base[1] + 1, base[2] + 1]),
        solid([base[0], base[1], base[2] - 1]) && solid([base[0], base[1] + 1, base[2] - 1]),
    ];
    let all_solid = ok.iter().all(|s| *s);
    (sides, ok, all_solid)
}

fn pocket_air_id(id: &str) -> bool {
    matches!(
        id,
        "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air"
    )
}

fn static_fill_id(id: &str) -> &'static str {
    match id {
        "minecraft:dirt" => "minecraft:dirt",
        "minecraft:coarse_dirt" => "minecraft:coarse_dirt",
        "minecraft:rooted_dirt" => "minecraft:rooted_dirt",
        "minecraft:podzol" => "minecraft:podzol",
        "minecraft:mud" => "minecraft:mud",
        "minecraft:cobblestone" => "minecraft:cobblestone",
        "minecraft:cobbled_deepslate" => "minecraft:cobbled_deepslate",
        "minecraft:granite" => "minecraft:granite",
        "minecraft:diorite" => "minecraft:diorite",
        "minecraft:andesite" => "minecraft:andesite",
        "minecraft:tuff" => "minecraft:tuff",
        "minecraft:netherrack" => "minecraft:netherrack",
        _ => "minecraft:dirt",
    }
}

impl Gear {
    /// Persistent dig-down pocket owner:
    /// step 0: check standing column or walk to eligible natural ground;
    /// step 1..3: break straight down (2 deep on a slope with side roof support,
    ///            or 3 deep flush into flat ground), holding self.mine across
    ///            ticks until server-confirmed air and landed Y;
    /// step 4: brief pickup wait for server-confirmed fill item;
    /// step 5: place one non-gravity roof block against a visible side wall and
    ///         verify all six sides of the 1x2x1 cavity;
    /// step 6: hold sealed inside the verified pocket until dawn;
    /// step 7: deliberate dawn exit (break roof + climb natural staircase to surface).
    pub(super) fn tick_dig_down_pocket(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let drove = self.dig_down_pocket_step(stream, collisions, player, feet, now);
        if drove {
            self.pocket_controls_taken(now);
        }
        drove
    }

    fn dig_down_pocket_step(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.dig_pocket_step != 7
            && (self.doorway_plug_active
                || (self.shelter.as_ref().is_some_and(|site| {
                    site.dimension == stream.current_dimension()
                        && (feet[0] - (site.mouth[0] as f32 + 0.5))
                            .hypot(feet[2] - (site.mouth[2] as f32 + 0.5))
                            <= 25.
                }) && !self.expedition_pocket_away(feet)
                    && !self.expedition_dusk_pocket_due(feet)))
        {
            if self.dig_pocket_step != 0 {
                self.reset_night_pocket_state();
            }
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let own = self.own_structure_cells(stream.current_dimension());
        let no_other_build = |p: [i32; 3]| {
            super::terrain::first_constructed(stream, collisions, p, &own).is_none()
        };
        let standable_open = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:cave_air"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                        | "minecraft:large_fern"
                        | "minecraft:deadbush"
                        | "minecraft:snow_layer"
                        | "minecraft:leaf_litter"
                        | "minecraft:dandelion"
                        | "minecraft:poppy"
                )
            )
        };
        let is_fluid = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:water"
                        | "minecraft:flowing_water"
                        | "minecraft:lava"
                        | "minecraft:flowing_lava"
                )
            )
        };
        let solid_block = |p: [i32; 3]| id(p).is_some_and(pocket_solid_id);
        let soft_fill_ground = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:dirt"
                        | "minecraft:grass_block"
                        | "minecraft:coarse_dirt"
                        | "minecraft:rooted_dirt"
                        | "minecraft:podzol"
                        | "minecraft:mud"
                        | "minecraft:mycelium"
                )
            ) && no_other_build(p)
        };
        let hard_fill_ground = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:stone"
                        | "minecraft:cobblestone"
                        | "minecraft:deepslate"
                        | "minecraft:cobbled_deepslate"
                        | "minecraft:granite"
                        | "minecraft:diorite"
                        | "minecraft:andesite"
                        | "minecraft:tuff"
                )
            ) && no_other_build(p)
        };
        let has_pickaxe = super::count(player, |b| b.ends_with("_pickaxe")) > 0;
        let diggable = |p: [i32; 3]| soft_fill_ground(p) || (has_pickaxe && hard_fill_ground(p));
        let sides_closed = |x: i32, y: i32, z: i32| {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .all(|(dx, dz)| solid_block([x + dx, y, z + dz]) && !is_fluid([x + dx, y, z + dz]))
        };
        let has_roof_support = |x: i32, y: i32, z: i32| {
            [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .any(|(dx, dz)| solid_block([x + dx, y, z + dz]))
        };
        let fluid_around = |x: i32, y: i32, z: i32| {
            is_fluid([x, y, z])
                || is_fluid([x, y + 1, z])
                || is_fluid([x, y + 2, z])
                || [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
                    is_fluid([x + dx, y, z + dz])
                        || is_fluid([x + dx, y - 1, z + dz])
                        || is_fluid([x + dx, y - 2, z + dz])
                })
        };
        let eligible_column = |x: i32, y: i32, z: i32, allow_hard_third: bool| -> bool {
            if !standable_open([x, y, z])
                || !standable_open([x, y + 1, z])
                || fluid_around(x, y, z)
            {
                return false;
            }
            if !diggable([x, y - 1, z]) || !diggable([x, y - 2, z]) {
                return false;
            }
            if !sides_closed(x, y - 1, z) || !sides_closed(x, y - 2, z) {
                return false;
            }
            // Mode B: 2-deep slope/wall pocket (roof at [x, y, z] has a solid horizontal support).
            if solid_block([x, y - 3, z]) && has_roof_support(x, y, z) {
                return true;
            }
            // Mode A: 3-deep flush pocket (roof at [x, y - 1, z] is surrounded on all 4 sides).
            let third_ok = diggable([x, y - 3, z])
                || (allow_hard_third && hard_fill_ground([x, y - 3, z]));
            third_ok
                && solid_block([x, y - 4, z])
                && sides_closed(x, y - 3, z)
                && ![(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .into_iter()
                    .any(|(dx, dz)| is_fluid([x + dx, y - 3, z + dz]))
        };

        self.pocket_rejected_fill_cells.retain(|(_, until)| *until > now);
        let mut rejected_cells: Vec<[i32; 3]> = self
            .pocket_rejected_fill_cells
            .iter()
            .map(|(c, _)| *c)
            .collect();

        // Ensure Contract v3 get_safe task state reflects our active night pocket owner.
        if !self.get_safe.active {
            self.get_safe.active = true;
            self.get_safe.started_at = now;
            self.get_safe.blocked_reason = None;
            self.get_safe.blocker_cell = None;
        }

        // STEP 0: Check standing column or walk to nearest eligible natural ground.
        if self.dig_pocket_step == 0 {
            let watch = self.pocket_watch(stream, collisions, feet, now);
            let deep = |x: i32, y: i32, z: i32| {
                !(solid_block([x, y - 3, z]) && has_roof_support(x, y, z))
            };
            // Remembers one good column that a mob ruled out.
            let mob_site = std::cell::Cell::new(None);
            let mob_free = |x: i32, y: i32, z: i32| {
                let free = watch.check([x, y, z], || deep(x, y, z)).is_none();
                if !free && mob_site.get().is_none() {
                    mob_site.set(Some([x, y, z]));
                }
                free
            };
            let refused = watch
                .check(base, || deep(base[0], base[1], base[2]))
                .map(|v| (v, "dig_start", base));
            if self.pocket_retreat(&watch, refused, stream, collisions, player, feet, now) {
                return true;
            }
            let under = [base[0], base[1] - 1, base[2]];
            let on_ground = (feet[1] - base[1] as f32).abs() <= 0.3;
            let dusk_here = self.expedition_dusk_pocket_due(feet);
            let standing_ok = on_ground
                && !rejected_cells.contains(&under)
                && (eligible_column(base[0], base[1], base[2], false)
                    || eligible_column(base[0], base[1], base[2], true));
            // After a respawn the dusk pocket should start where the player
            // stands. A short wait for the feet to settle beats a walk toward
            // room 0 while the stand is only a little off the floor.
            if dusk_here
                && !on_ground
                && (feet[1] - base[1] as f32).abs() <= 0.6
                && eligible_column(base[0], base[1], base[2], true)
            {
                if self.pocket_started_at == Duration::ZERO {
                    self.pocket_started_at = now;
                }
                if now.saturating_sub(self.pocket_started_at) < Duration::from_secs(2) {
                    self.set_get_safe_step("hold_pocket", feet);
                    self.goal = None;
                    self.mine = None;
                    self.holding_now = true;
                    self.pursue(
                        Objective::Escape,
                        "Get safe: waiting to start the night pocket where we stand",
                    );
                    return true;
                }
            }
            let active_attacker = self.player_attacker_within(stream, feet, 64.);
            let attacker_world = active_attacker.as_ref().map(|_| {
                sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                )
            });
            let attacker_sees = |att_pos: [f32; 3], x: i32, y: i32, z: i32| -> bool {
                let Some(ref world) = attacker_world else {
                    return false;
                };
                let att_eye = sim::Vec3::new(
                    f64::from(att_pos[0]),
                    f64::from(att_pos[1]) + 1.62,
                    f64::from(att_pos[2]),
                );
                let target = sim::Vec3::new(x as f64 + 0.5, y as f64 + 1.0, z as f64 + 0.5);
                let delta = target - att_eye;
                let dist = delta.length_squared().sqrt();
                if dist <= 0.5 {
                    return true;
                }
                world
                    .block_interaction_ray_current(att_eye, delta * (1. / dist), dist)
                    .ok()
                    .flatten()
                    .is_none()
            };
            let standing_exposed = active_attacker
                .as_ref()
                .is_some_and(|(_, _, _, att_pos)| attacker_sees(*att_pos, base[0], base[1], base[2]));
            let evade_standing_site = standing_ok && standing_exposed;
            if !standing_ok || evade_standing_site {
                let why = if evade_standing_site {
                    "player_attacker_line_of_sight"
                } else if !on_ground {
                    "not_standing_on_ground"
                } else if rejected_cells.contains(&under) {
                    "recently_rejected"
                } else if fluid_around(base[0], base[1], base[2]) {
                    "fluid_adjacent"
                } else if !standable_open(base) || !standable_open([base[0], base[1] + 1, base[2]]) {
                    "blocked_standing_space"
                } else if !diggable(under) || !diggable([base[0], base[1] - 2, base[2]]) {
                    "not_diggable_natural_ground"
                } else if !sides_closed(base[0], base[1] - 1, base[2])
                    || !sides_closed(base[0], base[1] - 2, base[2])
                {
                    "open_or_other_build_side"
                } else {
                    "no_roof_support_or_floor"
                };
                if !evade_standing_site
                    && now.saturating_sub(self.pocket_log_at) >= Duration::from_secs(2)
                {
                    self.pocket_log_at = now;
                    self.events.push(json!({
                        "kind": "dig_pocket_rejected", "reason": why,
                        "cell": under, "position": feet,
                    }));
                    tracing::info!(cell = ?under, reason = why, "Dig-down pocket cell rejected");
                }
                // Check if our current walk goal timed out or became blocked.
                // Use real movement progress (`basin_stuck_since`) so climbing
                // 20-30 blocks out of the spawn basin to natural ground is not
                // falsely aborted while actively moving.
                if let Some(goal) = self.dig_pocket_goal {
                    let gcell = [
                        goal[0].floor() as i32,
                        goal[1].floor() as i32 - 1,
                        goal[2].floor() as i32,
                    ];
                    let walk_elapsed = now.saturating_sub(self.dig_pocket_started_at);
                    let no_move = now.saturating_sub(self.basin_stuck_since) >= Duration::from_secs(8);
                    let stalled = (walk_elapsed >= Duration::from_secs(8) && no_move)
                        || walk_elapsed >= Duration::from_secs(35)
                        || (self.route_blocked_hint && walk_elapsed >= Duration::from_secs(4));
                    if stalled || rejected_cells.contains(&gcell) {
                        if !rejected_cells.contains(&gcell) {
                            self.pocket_rejected_fill_cells
                                .push((gcell, now + Duration::from_secs(60)));
                            rejected_cells.push(gcell);
                        }
                        self.dig_pocket_goal = None;
                        self.clear_pathfind_flags();
                    }
                }
                let goal = if let Some(existing) = self.dig_pocket_goal {
                    let gx = existing[0].floor() as i32;
                    let gy = existing[1].floor() as i32;
                    let gz = existing[2].floor() as i32;
                    let still_hidden = active_attacker
                        .as_ref()
                        .is_none_or(|(_, _, _, att_pos)| !attacker_sees(*att_pos, gx, gy, gz));
                    if eligible_column(gx, gy, gz, true)
                        && (!evade_standing_site || still_hidden)
                        && mob_free(gx, gy, gz)
                    {
                        Some(existing)
                    } else {
                        self.dig_pocket_goal = None;
                        None
                    }
                } else {
                    None
                };
                let goal = goal.or_else(|| {
                    let dy_order = [0i32, 1, -1, 2, -2, 3, -3, 4, -4, 5, 6];
                    if let Some((_, _, att_dist, att_pos)) = active_attacker.as_ref() {
                        let mut best: Option<(u8, f32, [f32; 3])> = None;
                        for allow_hard_third in [false, true] {
                            for radius in 1i32..=24 {
                                for dx in -radius..=radius {
                                    for dz in -radius..=radius {
                                        if dx.abs() != radius && dz.abs() != radius {
                                            continue;
                                        }
                                        let x = base[0] + dx;
                                        let z = base[2] + dz;
                                        for &dy in &dy_order {
                                            let y = base[1] + dy;
                                            let cu = [x, y - 1, z];
                                            if rejected_cells.contains(&cu)
                                                || !eligible_column(x, y, z, allow_hard_third)
                                                || !mob_free(x, y, z)
                                            {
                                                continue;
                                            }
                                            let cand = [x as f32 + 0.5, y as f32, z as f32 + 0.5];
                                            let occluded = !attacker_sees(*att_pos, x, y, z);
                                            let cand_att_dist = (cand[0] - att_pos[0])
                                                .hypot(cand[2] - att_pos[2]);
                                            let farther = cand_att_dist >= *att_dist + 2.0;
                                            let tier = match (occluded, farther) {
                                                (true, true) => 3,
                                                (true, false) => 2,
                                                (false, true) => 1,
                                                (false, false) => 0,
                                            };
                                            if evade_standing_site && tier == 0 {
                                                continue;
                                            }
                                            let walk_dist = (cand[0] - feet[0])
                                                .hypot(cand[2] - feet[2]);
                                            let score = walk_dist - cand_att_dist * 0.25;
                                            let better = best.is_none_or(|(bt, bs, _)| {
                                                tier > bt || (tier == bt && score < bs)
                                            });
                                            if better {
                                                best = Some((tier, score, cand));
                                            }
                                        }
                                    }
                                }
                            }
                            if best.is_some_and(|(t, _, _)| t >= 2) {
                                break;
                            }
                        }
                        if let Some((_, _, cand)) = best {
                            return Some(cand);
                        }
                        if evade_standing_site {
                            return None;
                        }
                    }
                    let home = self.home_center().or_else(|| self.home_entrance());
                    let home_now = home.map(|h| (feet[0] - h[0]).hypot(feet[2] - h[2]));
                    for allow_hard_third in [false, true] {
                        for radius in 1i32..=24 {
                            for dx in -radius..=radius {
                                for dz in -radius..=radius {
                                    if dx.abs() != radius && dz.abs() != radius {
                                        continue;
                                    }
                                    let x = base[0] + dx;
                                    let z = base[2] + dz;
                                    for &dy in &dy_order {
                                        let y = base[1] + dy;
                                        let cu = [x, y - 1, z];
                                        if rejected_cells.contains(&cu)
                                            || !eligible_column(x, y, z, allow_hard_third)
                                            || !mob_free(x, y, z)
                                        {
                                            continue;
                                        }
                                        let cand = [x as f32 + 0.5, y as f32, z as f32 + 0.5];
                                        if dusk_here
                                            && let (Some(h), Some(now_d)) = (home, home_now)
                                        {
                                            let cand_d =
                                                (cand[0] - h[0]).hypot(cand[2] - h[2]);
                                            if cand_d + 1.0 < now_d {
                                                continue;
                                            }
                                        }
                                        return Some(cand);
                                    }
                                }
                            }
                        }
                    }
                    // Secondary upward rim scan when deep inside a constructed
                    // basin (e.g. y=46..52) whose natural rim sits +7..+22
                    // blocks above: keeps us in the dig-down pocket owner
                    // instead of falling into legacy seal_shaft on built floors.
                    for allow_hard_third in [false, true] {
                        for radius in 1i32..=32 {
                            for dx in -radius..=radius {
                                for dz in -radius..=radius {
                                    if dx.abs() != radius && dz.abs() != radius {
                                        continue;
                                    }
                                    let x = base[0] + dx;
                                    let z = base[2] + dz;
                                    for dy in 7i32..=22 {
                                        let y = base[1] + dy;
                                        let cu = [x, y - 1, z];
                                        if !rejected_cells.contains(&cu)
                                            && eligible_column(x, y, z, allow_hard_third)
                                            && mob_free(x, y, z)
                                        {
                                            let cand = [x as f32 + 0.5, y as f32, z as f32 + 0.5];
                                            if dusk_here
                                                && let (Some(h), Some(now_d)) = (home, home_now)
                                            {
                                                let cand_d =
                                                    (cand[0] - h[0]).hypot(cand[2] - h[2]);
                                                if cand_d + 1.0 < now_d {
                                                    continue;
                                                }
                                            }
                                            return Some(cand);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None
                });
                if let Some(goal) = goal {
                    self.set_get_safe_step("walk_to_ground", feet);
                    self.pocket_origin.get_or_insert(feet);
                    if self.pocket_started_at == Duration::ZERO {
                        self.pocket_started_at = now;
                    }
                    if self.dig_pocket_goal != Some(goal) {
                        self.dig_pocket_goal = Some(goal);
                        self.dig_pocket_started_at = now;
                        self.events.push(json!({
                            "kind": "dig_pocket_walk_to_ground", "reason": why,
                            "cell": under, "goal": goal, "position": feet,
                        }));
                        if let Some((att_id, ref att_name, att_dist, att_pos)) = active_attacker {
                            let gx = goal[0].floor() as i32;
                            let gy = goal[1].floor() as i32;
                            let gz = goal[2].floor() as i32;
                            let occluded = !attacker_sees(att_pos, gx, gy, gz);
                            let goal_att_dist =
                                (goal[0] - att_pos[0]).hypot(goal[2] - att_pos[2]);
                            self.events.push(json!({
                                "kind": "player_evasion_pocket_site",
                                "actor": att_name,
                                "runtime_id": att_id,
                                "distance": att_dist,
                                "occluded": occluded,
                                "goal_distance_from_attacker": goal_att_dist,
                                "goal": goal,
                                "position": feet,
                            }));
                            tracing::info!(
                                actor = %att_name,
                                runtime_id = att_id,
                                distance = att_dist,
                                occluded,
                                goal_distance_from_attacker = goal_att_dist,
                                goal = ?goal,
                                "Moving to pocket site out of player attacker sight"
                            );
                        }
                        tracing::info!(cell = ?under, goal = ?goal, "Walking to eligible dig-down ground");
                        eprintln!("Dig-down pocket walk_to_ground goal={goal:?} from={feet:?}");
                    }
                    let dist_horiz = (feet[0] - goal[0]).hypot(feet[2] - goal[2]);
                    if dist_horiz <= 1.2 && (feet[1] - goal[1]).abs() <= 1.0 {
                        self.pathfind_close = true;
                        self.goal = Some(goal);
                    } else {
                        self.pathfind.start_go_to(goal, 0.8, now);
                        let _ = self.tick_pathfind_drive(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "Walking to eligible dig-down ground",
                        );
                    }
                    self.pursue(Objective::Escape, "Get safe: walking to natural ground for night pocket");
                    return true;
                }
                if !standing_ok {
                    if let Some(site) = mob_site.get()
                        && let Some(v) = Self::pocket_search_refused(&watch, site, feet)
                    {
                        let refused = Some((v, "site_search", site));
                        return self.pocket_retreat(&watch, refused, stream, collisions, player, feet, now);
                    }
                    return false;
                }
            }
            self.pocket_gate_passed(&watch, base, deep(base[0], base[1], base[2]), feet);
            if let Some((att_id, ref att_name, att_dist, _)) = active_attacker {
                self.events.push(json!({
                    "kind": "player_evasion_pocket_site_ready",
                    "actor": att_name,
                    "runtime_id": att_id,
                    "distance": att_dist,
                    "occluded": !standing_exposed,
                    "cell": base,
                    "position": feet,
                }));
                tracing::info!(
                    actor = %att_name,
                    runtime_id = att_id,
                    distance = att_dist,
                    occluded = !standing_exposed,
                    cell = ?base,
                    "Committed pocket site with player attacker in range"
                );
            }
            // Standing on eligible natural ground: commit anchor [cx, cy, cz]!
            self.dig_pocket_step = 1;
            self.dig_pocket_goal = None;
            self.dig_pocket_target = Some(base);
            // Same choice as `eligible_column`: a supported roof stays at the
            // start cell, otherwise the roof sits one block lower.
            let roof_y = if solid_block([base[0], base[1] - 3, base[2]])
                && has_roof_support(base[0], base[1], base[2])
            {
                base[1]
            } else {
                base[1] - 1
            };
            let planned_roof = [base[0], roof_y, base[2]];
            self.survival.pocket_roof = Some(PocketRoof::at(planned_roof, true));
            if self.dark {
                self.events.push(json!({
                    "kind": "dig_pocket_roof_anchored", "cell": planned_roof,
                    "anchor": base, "position": feet,
                }));
                tracing::info!(cell = ?planned_roof, anchor = ?base, "Dig-down pocket roof anchored");
                eprintln!("Dig-down pocket roof anchored cell={planned_roof:?} anchor={base:?}");
            }
            self.dig_pocket_started_at = now;
            self.dig_pocket_sent_at = Duration::ZERO;
            self.pocket_origin = Some(feet);
            self.pocket_started_at = now;
            self.pocket_state = "dig_pocket";
            self.set_get_safe_step("dig_pocket", feet);
            self.clear_pathfind_flags();
            self.events.push(json!({
                "kind": "dig_pocket_started", "cell": base, "under": under,
                "position": feet, "reason": "natural_ground_verified",
            }));
            tracing::info!(anchor = ?base, under = ?under, "Dig-down pocket started");
            eprintln!("Dig-down pocket started anchor={base:?} under={under:?}");
        }

        let anchor = self.dig_pocket_target.unwrap_or(base);
        let [cx, cy, cz] = anchor;
        let center_x = cx as f32 + 0.5;
        let center_z = cz as f32 + 0.5;

        // STEPS 1, 2, 3: Break straight down one block at a time and drop into it.
        if matches!(self.dig_pocket_step, 1..=3) {
            let depth = i32::from(self.dig_pocket_step);
            let target = [cx, cy - depth, cz];
            self.set_get_safe_step("dig_pocket", feet);
            let horiz_err = (feet[0] - center_x).hypot(feet[2] - center_z);
            let broken = standable_open(target);
            if !broken {
                if horiz_err > 0.40 {
                    self.mine = None;
                    self.mine_exact = false;
                    self.pathfind_close = true;
                    self.goal = Some([center_x, feet[1], center_z]);
                    self.pursue(Objective::Escape, "Get safe: centering over night pocket column");
                    return true;
                }
                if self.dig_pocket_sent_at == Duration::ZERO {
                    self.dig_pocket_sent_at = now;
                    self.events.push(json!({
                        "kind": "dig_pocket_break", "step": self.dig_pocket_step,
                        "cell": target, "block": id(target).unwrap_or("unknown"),
                        "position": feet,
                    }));
                    tracing::info!(step = self.dig_pocket_step, cell = ?target, "Dig-down pocket break");
                    eprintln!("Dig-down pocket break step={} cell={target:?} block={}", self.dig_pocket_step, id(target).unwrap_or("unknown"));
                }
                if now.saturating_sub(self.dig_pocket_sent_at) >= Duration::from_secs(12) {
                    self.pocket_rejected_fill_cells
                        .push((target, now + Duration::from_secs(120)));
                    self.events.push(json!({
                        "kind": "dig_pocket_aborted", "reason": "break_not_confirmed",
                        "step": self.dig_pocket_step, "cell": target, "position": feet,
                    }));
                    tracing::info!(step = self.dig_pocket_step, cell = ?target, "Dig-down pocket break timed out");
                    self.mine = None;
                    self.mine_exact = false;
                    if feet[1] < cy as f32 - 0.5 {
                        self.dig_pocket_step = 7;
                        self.dig_pocket_started_at = now;
                    } else {
                        self.dig_pocket_step = 0;
                        self.dig_pocket_target = None;
                    }
                    self.dig_pocket_sent_at = Duration::ZERO;
                    return true;
                }
                self.clear_pathfind_flags();
                self.goal = None;
                super::close(player);
                let tool = if soft_fill_ground(target) { "_shovel" } else { "_pickaxe" };
                super::select_tool(player, tool);
                self.mine = Some(target);
                self.mine_exact = true;
                self.pursue(Objective::Escape, "Get safe: digging night pocket");
                return true;
            }
            // Server confirmed target block is open air: record our cut and drop in.
            self.remember_cut(target);
            self.mine = None;
            self.mine_exact = false;
            let landed = feet[1] <= target[1] as f32 + 0.25 && horiz_err <= 0.45;
            if !landed {
                if self.dig_pocket_sent_at == Duration::ZERO {
                    self.dig_pocket_sent_at = now;
                }
                if now.saturating_sub(self.dig_pocket_sent_at) >= Duration::from_secs(10) {
                    self.dig_pocket_step = if feet[1] < cy as f32 - 0.5 { 7 } else { 0 };
                    self.dig_pocket_sent_at = Duration::ZERO;
                    return true;
                }
                self.pathfind_close = true;
                self.goal = Some([center_x, target[1] as f32, center_z]);
                self.pursue(Objective::Escape, "Get safe: dropping into night pocket");
                return true;
            }
            // Landed cleanly at y = cy - depth!
            self.dig_pocket_sent_at = Duration::ZERO;
            if self.dig_pocket_step == 1 {
                self.dig_pocket_step = 2;
            } else if self.dig_pocket_step == 2 {
                // If roof [cx, cy, cz] already has a solid horizontal support, 2 deep suffices;
                // otherwise dig a 3rd block so roof [cx, cy - 1, cz] sits flush with the ground.
                let two_deep_sealable =
                    solid_block([cx, cy - 3, cz]) && has_roof_support(cx, cy, cz);
                let can_dig_third = !two_deep_sealable
                    && (diggable([cx, cy - 3, cz]) || hard_fill_ground([cx, cy - 3, cz]))
                    && solid_block([cx, cy - 4, cz])
                    && sides_closed(cx, cy - 3, cz);
                // Follow the depth this dig really takes. The cell still
                // comes from the anchor and never from the live feet.
                let dug_roof = [cx, if can_dig_third { cy - 1 } else { cy }, cz];
                if self.survival.pocket_roof.is_none_or(|r| r.cell != dug_roof) {
                    self.survival.pocket_roof = Some(PocketRoof::at(dug_roof, true));
                    if self.dark {
                        self.events.push(json!({
                            "kind": "dig_pocket_roof_anchored", "cell": dug_roof,
                            "anchor": anchor, "position": feet, "reason": "dig_depth_changed",
                        }));
                        tracing::info!(cell = ?dug_roof, anchor = ?anchor, reason = "dig_depth_changed", "Dig-down pocket roof anchored");
                        eprintln!("Dig-down pocket roof anchored cell={dug_roof:?} anchor={anchor:?} reason=dig_depth_changed");
                    }
                }
                if can_dig_third {
                    self.dig_pocket_step = 3;
                } else {
                    self.dig_pocket_step = 4;
                    self.dig_pocket_sent_at = now;
                }
            } else {
                self.dig_pocket_step = 4;
                self.dig_pocket_sent_at = now;
            }
            return true;
        }

        // STEP 4: Brief wait for server item pickup of the dug dirt before sealing.
        if self.dig_pocket_step == 4 {
            self.set_get_safe_step("seal_pocket", feet);
            if self.place_fill_inventory(player).is_some() {
                self.dig_pocket_step = 5;
                self.dig_pocket_sent_at = Duration::ZERO;
                self.dig_pocket_started_at = now;
                return true;
            }
            let roof = [base[0], base[1] + 2, base[2]];
            if self.tick_inside_fill(
                stream,
                collisions,
                player,
                feet,
                now,
                super::shelter::InsideFillNeed::PocketSeal { base, roof },
            ) {
                return true;
            }
            if now.saturating_sub(self.dig_pocket_sent_at) >= Duration::from_secs(3) {
                self.events.push(json!({
                    "kind": "dig_pocket_aborted", "reason": "no_fill_after_dig",
                    "cell": base, "position": feet,
                }));
                tracing::info!(cell = ?base, "No fill collected after dig-down; exiting pit");
                self.dig_pocket_step = 7;
                self.dig_pocket_started_at = now;
                self.dig_pocket_sent_at = Duration::ZERO;
                return true;
            }
            self.goal = None;
            self.mine = None;
            self.pursue(Objective::Escape, "Get safe: collecting dug fill for pocket roof");
            return true;
        }

        // STEP 5: Place one non-gravity roof block and verify all six sides of
        // the 1x2x1 cavity. At night the roof is the cell anchored at dig
        // start, so a jump or knockback cannot move it. By day it stays at
        // [base[0], base[1] + 2, base[2]].
        if self.dig_pocket_step == 5 {
            self.set_get_safe_step("seal_pocket", feet);
            let live_roof = [base[0], base[1] + 2, base[2]];
            let mut night = self.dark.then(|| match self.survival.pocket_roof {
                Some(r) if r.pinned => r,
                _ => PocketRoof::at(live_roof, false),
            });
            if let Some(mut r) = night {
                let floor = [r.cell[0], r.cell[1] - 2, r.cell[2]];
                let in_column = base[0] == floor[0] && base[2] == floor[2];
                let lift = feet[1] - floor[1] as f32;
                let center = [floor[0] as f32 + 0.5, floor[1] as f32, floor[2] as f32 + 0.5];
                let off_center = (feet[0] - center[0]).hypot(feet[2] - center[2]);
                self.clear_pathfind_flags();
                self.goal = None;
                self.mine = None;
                self.mine_exact = false;

                // Reseal in progress: dig one block deeper inside step 5, so
                // a failed cut cannot reach the exit in steps 1 to 3.
                if let Some(since) = r.deepen_since {
                    let target = [floor[0], floor[1] - 1, floor[2]];
                    let expired = now.saturating_sub(since) >= Duration::from_secs(12);
                    let open = standable_open(target);
                    if open && (lift <= -0.75 || expired) {
                        self.remember_cut(target);
                        r.cell[1] -= 1;
                        r.deepen_since = None;
                        r.round_since = now;
                        self.dig_pocket_sent_at = Duration::ZERO;
                        self.log_pocket_roof("dig_pocket_roof_reseal", &r, "deepened", feet);
                    } else if expired || (!in_column && !open) {
                        r.deepen_since = None;
                        r.deepened = ROOF_DEEPEN_LIMIT;
                        r.round_since = now;
                        self.log_pocket_roof("dig_pocket_roof_reseal", &r, "deepen_failed", feet);
                    } else if open {
                        self.pathfind_close = true;
                        self.goal = Some([center[0], target[1] as f32, center[2]]);
                    } else if off_center > 0.40 {
                        self.pathfind_close = true;
                        self.goal = Some([center[0], feet[1], center[2]]);
                    } else {
                        super::close(player);
                        let tool = if soft_fill_ground(target) { "_shovel" } else { "_pickaxe" };
                        super::select_tool(player, tool);
                        self.mine = Some(target);
                        self.mine_exact = true;
                    }
                    self.survival.pocket_roof = Some(r);
                    self.pursue(Objective::Escape, "Get safe: deepening night pocket to reseal");
                    return true;
                }

                // Knocked out of the column, dropped below its floor, or
                // standing above a roof that is already closed.
                let above_closed = solid_block(r.cell) && lift > 1.0;
                if !in_column || lift < -0.5 || above_closed {
                    let settled = feet[1] - base[1] as f32 <= ROOF_LIFT_CLEARANCE
                        && solid_block([base[0], base[1] - 1, base[2]]);
                    let reseal = self.pocket_roof_miss(&mut r, "no_roof_reference_face", "outside_pocket_cell", feet, now);
                    // A stand on a partial block never reads as settled.
                    let waited = now.saturating_sub(r.round_since) >= ROOF_RETRY;
                    if reseal && (settled || waited) {
                        if !sides_closed(base[0], base[1], base[2]) {
                            // Already out in the open: there is no pocket
                            // cell here to reseal.
                            self.log_pocket_roof("dig_pocket_roof_hide_fallback", &r, "outside_pocket_cell", feet);
                            self.survival.pocket_roof = None;
                            self.survival.pocket_hide_fallback = true;
                            self.dig_pocket_step = 0;
                            self.dig_pocket_target = None;
                            self.dig_pocket_goal = None;
                            self.dig_pocket_sent_at = Duration::ZERO;
                            self.pocket_origin = Some(feet);
                            self.pocket_started_at = now;
                            self.pocket_relocations = 0;
                            self.pocket_state = "";
                            self.hide = None;
                            self.hide_sealed = false;
                            self.hide_roof = None;
                            self.hide_seal_target = None;
                            self.hide_seal_since = None;
                            return false;
                        }
                        r.cell = live_roof;
                        r.round_since = now;
                        r.logged_at = Duration::ZERO;
                        if cy < base[1] + 2 {
                            self.dig_pocket_target = Some([base[0], base[1] + 2, base[2]]);
                        }
                        self.log_pocket_roof("dig_pocket_roof_reseal", &r, "adopted_current_cell", feet);
                    } else if settled && off_center <= 1.6 && lift >= -0.5 && !above_closed {
                        self.pathfind_close = true;
                        self.goal = Some(center);
                    } else {
                        self.holding_now = true;
                    }
                    self.survival.pocket_roof = Some(r);
                    self.pursue(Objective::Escape, "Get safe: returning to night pocket cell");
                    return true;
                }
                self.survival.pocket_roof = Some(r);
            }
            let base = night.map_or(base, |r| [r.cell[0], r.cell[1] - 2, r.cell[2]]);
            let roof = [base[0], base[1] + 2, base[2]];
            if solid_block(roof) {
                if self.pocket_seal_refused("seal", base, stream, collisions, feet, now) {
                    self.remember_plug(stream.current_dimension(), roof);
                    return true;
                }
                if let Some(r) = night {
                    if r.miss_since.is_some() {
                        self.log_pocket_roof("dig_pocket_roof_recovered", &r, "roof_solid", feet);
                    }
                    self.survival.pocket_roof = Some(r.settled());
                }
                let (sides, solid_flags, all_solid) = verify_cavity_six_sides(stream, collisions, base);
                self.remember_plug(stream.current_dimension(), roof);
                let placed_id = static_fill_id(id(roof).unwrap_or("minecraft:dirt"));
                self.last_placed_block = Some((roof, placed_id));
                self.hide = Some((now, base[1] as f32, base[1] as f32));
                self.hide_sealed = true;
                self.hide_at_floor = true;
                self.hide_roof = Some(roof);
                self.hide_seal_target = Some(roof);
                self.hide_seal_column = Some([base[0], base[2]]);
                self.dig_pocket_step = 6;
                self.dig_pocket_sent_at = Duration::ZERO;
                self.pocket_state = "sealed_verified";
                self.set_get_safe_step("hold_pocket", feet);
                self.goal = None;
                self.mine = None;
                self.use_block = None;
                self.use_face = None;
                self.holding_now = true;
                self.events.push(json!({
                    "kind": "get_safe_pocket_sealed", "cell": roof, "position": feet,
                    "reason": "dig_down_verified", "block": placed_id,
                }));
                self.events.push(json!({
                    "kind": "get_safe_pocket_sealed_verified", "cell": base,
                    "roof": roof, "position": feet, "sides": sides,
                    "solid": solid_flags, "all_solid": all_solid,
                }));
                tracing::info!(
                    cell = ?base, roof = ?roof, solid = ?solid_flags, all_solid,
                    "Dig-down pocket sealed and verified on six sides"
                );
                eprintln!(
                    "Night pocket sealed_verified cell={base:?} roof={roof:?} all_solid={all_solid} solid={solid_flags:?}"
                );
                // Complete an active served hide decision so the brain receives
                // server-confirmed success + placed_block immediately.
                if let Some(mut done) = self.active_decision.take() {
                    if done.choice == "hide" {
                        done.succeeded = true;
                        let record = self.decision_record(&done, "succeeded", None, player);
                        self.menu_outcomes.push(record);
                    } else {
                        self.active_decision = Some(done);
                    }
                }
                self.pursue(Objective::Escape, "Get safe: holding sealed pocket until dawn");
                self.note(super::escape::HIDING);
                return true;
            }
            let timed_out = now.saturating_sub(self.dig_pocket_started_at) >= Duration::from_secs(15);
            if let Some(r) = night.as_mut()
                && timed_out
                && r.reseal_round == 0
            {
                r.pinned = true;
                r.reason = "roof_place_timeout";
                r.miss_since.get_or_insert(now);
                r.reseal_round = 1;
                r.round_since = now;
                r.logged_at = Duration::ZERO;
                self.log_pocket_roof("dig_pocket_roof_reseal", r, "reseal_started", feet);
            }
            if night.is_none() && timed_out {
                self.events.push(json!({
                    "kind": "dig_pocket_aborted", "reason": "roof_place_timeout",
                    "cell": roof, "position": feet,
                }));
                tracing::info!(cell = ?roof, "Dig-down pocket roof placement timed out");
                self.dig_pocket_step = 7;
                self.dig_pocket_started_at = now;
                self.dig_pocket_sent_at = Duration::ZERO;
                return true;
            }
            let fill = self.place_fill_inventory(player);
            if fill.is_none()
                && self.tick_inside_fill(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    super::shelter::InsideFillNeed::PocketSeal { base, roof },
                )
            {
                return true;
            }
            if let Some(mut r) = night {
                let lift = feet[1] - base[1] as f32;
                // A later reseal round tries anyway from a low stand that
                // never settles, so an odd floor cannot block every attempt.
                let clearance = if r.reseal_round >= 2 { 0.6 } else { ROOF_LIFT_CLEARANCE };
                let lifted = lift > clearance;
                let center = [base[0] as f32 + 0.5, feet[1], base[2] as f32 + 0.5];
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
                // The block over the roof is a fifth support, used only to reseal.
                let reach = if r.reseal_round > 0 { 5 } else { 4 };
                let supports: Vec<([i32; 3], u8)> = [
                    (1, 0, 0, 4u8),
                    (-1, 0, 0, 5u8),
                    (0, 0, 1, 2u8),
                    (0, 0, -1, 3u8),
                    (0, 1, 0, 0u8),
                ]
                .into_iter()
                .take(reach)
                .map(|(dx, dy, dz, face)| ([roof[0] + dx, roof[1] + dy, roof[2] + dz], face))
                .filter(|(support, _)| solid_block(*support))
                .collect();
                let visible: Vec<([i32; 3], u8)> = supports
                    .iter()
                    .copied()
                    .filter(|&(support, face)| {
                        let aim = super::terrain::face_center(support, face);
                        let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                        let delta = aim_vec - eye;
                        let dist = delta.length_squared().sqrt();
                        dist > 0.01
                            && dist <= f64::from(super::INTERACTION_DISTANCE)
                            && world
                                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                                .ok()
                                .flatten()
                                .is_some_and(|h| h.block_pos == support && h.face == face)
                    })
                    .collect();
                let has_any_support =
                    has_roof_support(roof[0], roof[1], roof[2]) || solid_block([roof[0], roof[1] + 1, roof[2]]);
                let blocked = if fill.is_none() {
                    Some(("no_fill_for_roof", "no_fill"))
                } else if lifted {
                    Some(("feet_lifted", "feet_lifted"))
                } else if visible.is_empty() {
                    Some((
                        "no_roof_reference_face",
                        if supports.is_empty() { "no_support" } else { "face_not_visible" },
                    ))
                } else {
                    None
                };
                if let Some((reason, cause)) = blocked {
                    self.pocket_roof_miss(&mut r, reason, cause, feet, now);
                } else if r.reseal_round == 0 && r.reason == "feet_lifted" {
                    // The feet came back down, so this was only a passing lift.
                    r = r.settled();
                }
                if r.reseal_round > 0 {
                    let next_round = now.saturating_sub(r.round_since) >= ROOF_RESEAL_ROUND;
                    if next_round {
                        r.reseal_round = r.reseal_round.saturating_add(1);
                        r.round_since = now;
                        r.logged_at = Duration::ZERO;
                    }
                    // `logged_at` is zero until this round has chosen its action.
                    if r.logged_at == Duration::ZERO && (!lifted || now.saturating_sub(r.round_since) >= ROOF_RETRY) {
                        r.logged_at = now.max(Duration::from_millis(1));
                        let floor = [base[0], base[1] - 1, base[2]];
                        let wants_deeper = !has_any_support || fill.is_none() || r.reseal_round >= 2;
                        let can_deepen = !lifted
                            && r.deepened < ROOF_DEEPEN_LIMIT
                            && diggable(floor)
                            && solid_block([floor[0], floor[1] - 1, floor[2]])
                            && sides_closed(floor[0], floor[1], floor[2])
                            && sides_closed(base[0], base[1], base[2])
                            && ![(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, -1, 0)]
                                .into_iter()
                                .any(|(dx, dy, dz)| {
                                    is_fluid([floor[0] + dx, floor[1] + dy, floor[2] + dz])
                                });
                        if wants_deeper && can_deepen {
                            r.deepened += 1;
                            r.deepen_since = Some(now);
                            self.log_pocket_roof("dig_pocket_roof_reseal", &r, "deepen_one_block", feet);
                            self.survival.pocket_roof = Some(r);
                            self.pursue(Objective::Escape, "Get safe: deepening night pocket to reseal");
                            return true;
                        }
                        let action = if blocked.is_none() { "retry_placement" } else { "hold_in_pocket" };
                        self.log_pocket_roof("dig_pocket_roof_reseal", &r, action, feet);
                    }
                }
                self.survival.pocket_roof = Some(r);
                if blocked.is_some() {
                    // Shift the stand inside the cell so the next try has a
                    // different line to the support face.
                    let shift = if r.reseal_round > 0 {
                        [(0., 0.), (0.15, 0.), (-0.15, 0.), (0., 0.15), (0., -0.15)]
                            [(r.reseal_round as usize) % 5]
                    } else {
                        (0., 0.)
                    };
                    let stand = [center[0] + shift.0, feet[1], center[2] + shift.1];
                    let gap = (feet[0] - stand[0]).hypot(feet[2] - stand[2]);
                    if !lifted && fill.is_some() && gap > 0.12 {
                        self.pathfind_close = true;
                        self.goal = Some(stand);
                    } else {
                        self.holding_now = true;
                    }
                    self.pursue(Objective::Escape, "Get safe: retrying night pocket roof");
                    return true;
                }
                let Some((slot, material)) = fill else {
                    return true;
                };
                super::close(player);
                if !super::equip(player, slot, stream.local_player_runtime_id()) {
                    self.pursue(Objective::Escape, "Get safe: equipping fill for pocket roof");
                    return true;
                }
                let pick = (r.reseal_round.saturating_sub(1) as usize) % visible.len();
                let (support, face) = visible[pick];
                if now >= self.next_action {
                    self.use_block = Some((support, true));
                    self.use_face = Some(face);
                    if self.dig_pocket_sent_at == Duration::ZERO
                        || now.saturating_sub(self.dig_pocket_sent_at) >= Duration::from_secs(2)
                    {
                        self.dig_pocket_sent_at = now;
                        self.events.push(json!({
                            "kind": "dig_pocket_place", "cell": roof,
                            "support": support, "face": face,
                            "block": material, "position": feet,
                        }));
                        tracing::info!(cell = ?roof, support = ?support, face, %material, "Placing one roof block on the dig-down pocket");
                        eprintln!("Dig-down pocket place roof={roof:?} support={support:?} face={face} block={material}");
                    }
                }
                self.pursue(Objective::Escape, "Get safe: sealing pocket roof");
                return true;
            }
            let Some((slot, material)) = fill else {
                self.events.push(json!({
                    "kind": "dig_pocket_aborted", "reason": "no_fill_for_roof",
                    "cell": roof, "position": feet,
                }));
                self.dig_pocket_step = 7;
                self.dig_pocket_started_at = now;
                return true;
            };
            self.clear_pathfind_flags();
            self.goal = None;
            self.mine = None;
            self.mine_exact = false;
            super::close(player);
            if !super::equip(player, slot, stream.local_player_runtime_id()) {
                self.pursue(Objective::Escape, "Get safe: equipping fill for pocket roof");
                return true;
            }
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            let chosen_support = [(1, 0, 4u8), (-1, 0, 5u8), (0, 1, 2u8), (0, -1, 3u8)]
                .into_iter()
                .find_map(|(dx, dz, face)| {
                    let support = [roof[0] + dx, roof[1], roof[2] + dz];
                    if !solid_block(support) {
                        return None;
                    }
                    let aim = super::terrain::face_center(support, face);
                    let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                    let delta = aim_vec - eye;
                    let dist = delta.length_squared().sqrt();
                    let visible = dist > 0.01
                        && dist <= f64::from(super::INTERACTION_DISTANCE)
                        && world
                            .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                            .ok()
                            .flatten()
                            .is_some_and(|h| h.block_pos == support && h.face == face);
                    visible.then_some((support, face))
                });
            let Some((support, face)) = chosen_support else {
                self.events.push(json!({
                    "kind": "dig_pocket_aborted", "reason": "no_roof_reference_face",
                    "cell": roof, "position": feet,
                }));
                tracing::info!(cell = ?roof, "No visible roof reference face for pocket seal");
                self.dig_pocket_step = 7;
                self.dig_pocket_started_at = now;
                return true;
            };
            if now >= self.next_action {
                self.use_block = Some((support, true));
                self.use_face = Some(face);
                if self.dig_pocket_sent_at == Duration::ZERO
                    || now.saturating_sub(self.dig_pocket_sent_at) >= Duration::from_secs(2)
                {
                    self.dig_pocket_sent_at = now;
                    self.events.push(json!({
                        "kind": "dig_pocket_place", "cell": roof,
                        "support": support, "face": face,
                        "block": material, "position": feet,
                    }));
                    tracing::info!(cell = ?roof, support = ?support, face, %material, "Placing one roof block on the dig-down pocket");
                    eprintln!("Dig-down pocket place roof={roof:?} support={support:?} face={face} block={material}");
                }
            }
            self.pursue(Objective::Escape, "Get safe: sealing pocket roof");
            return true;
        }

        // STEP 6: Hold sealed inside the verified 6-side pocket until dawn.
        if self.dig_pocket_step == 6 {
            let base = self.pocket_work_base(base);
            let roof = [base[0], base[1] + 2, base[2]];
            // Step 6 shuts out the flee and combat owners, so a mob that got
            // in after the seal has to end the hold here.
            let held = match self.survival.pocket_roof {
                Some(r) if r.pinned && r.cell[0] == base[0] && r.cell[2] == base[2] => {
                    [base[0], r.cell[1] - 2, base[2]]
                }
                _ => base,
            };
            if self.pocket_seal_refused("hold", held, stream, collisions, feet, now) {
                return true;
            }
            let widened = self.pocket_work_cell(base);
            let wall_breached = if widened {
                !self.pocket_work_closed(stream, collisions, base)
            } else {
                [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().any(|(dx, dz)| {
                    !solid_block([base[0] + dx, base[1], base[2] + dz])
                        || !solid_block([base[0] + dx, base[1] + 1, base[2] + dz])
                })
            };
            let pocket_breached = !solid_block(roof) || wall_breached;
            let decoy_trigger = if pocket_breached {
                self.nearest_remote_player(stream, feet, 6.)
                    .map(|(aid, aname, adist, apos, auuid)| {
                        if !self.hostile_players.contains(&auuid) {
                            self.hostile_players.push(auuid);
                        }
                        ("pocket_breached_within_6m", aid, aname, adist, apos, true)
                    })
            } else {
                None
            }
            .or_else(|| {
                self.player_attacker_within(stream, feet, 16.)
                    .map(|(aid, aname, adist, apos)| {
                        ("player_attacker_within_16m", aid, aname, adist, apos, false)
                    })
            });
            if let Some((trigger, aid, aname, adist, apos, bypass_cooldown)) = decoy_trigger {
                let on_cooldown = !bypass_cooldown
                    && self
                        .decoy_last_at
                        .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(60));
                if !on_cooldown {
                    self.hide = Some((now, base[1] as f32, base[1] as f32));
                    self.hide_at_floor = true;
                    self.hide_sealed = true;
                    self.hide_roof = Some(roof);
                    self.hide_seal_column = Some([base[0], base[2]]);
                    self.hide_last_cell = Some(base);
                    self.hide_bend_steps = 0;
                    self.hide_bend_from = None;
                    self.remember_cut(base);
                    self.remember_cut([base[0], base[1] + 1, base[2]]);
                    if self.start_decoy_burrow_for(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        trigger,
                        aid,
                        &aname,
                        adist,
                        apos,
                        bypass_cooldown,
                    ) {
                        // Stop resealing the first shaft: burrow 4 to 8 blocks sideways
                        // away from the attacker and leave the first shaft as a decoy.
                        self.dig_pocket_step = 0;
                        self.dig_pocket_started_at = now;
                        self.dig_pocket_sent_at = Duration::ZERO;
                        self.pocket_state = "decoy_burrow";
                        self.set_get_safe_step("decoy_burrow", feet);
                        let _ = self.dig_in(stream, collisions, player, feet, now, true, true, true);
                        return true;
                    }
                    if self
                        .survival
                        .decoy_unavailable_log_at
                        .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(10))
                    {
                        self.survival.decoy_unavailable_log_at = Some(now);
                        self.events.push(json!({
                            "kind": "decoy_burrow_unavailable",
                            "trigger": trigger,
                            "actor": aname,
                            "runtime_id": aid,
                            "distance": adist,
                            "position": feet,
                        }));
                        tracing::info!(
                            trigger,
                            actor = %aname,
                            runtime_id = aid,
                            distance = adist,
                            position = ?feet,
                            "Decoy burrow triggered but no covered natural heading available"
                        );
                    }
                }
            }
            if !solid_block(roof) {
                // Roof was broken or server rejected placement; re-seal immediately.
                self.survival.pocket_roof = self.survival.pocket_roof.map(PocketRoof::settled);
                self.hide_sealed = false;
                self.dig_pocket_step = 5;
                self.dig_pocket_started_at = now;
                self.dig_pocket_sent_at = Duration::ZERO;
                return true;
            }
            // If the brain re-serves hide while we are already sealed, finish it cleanly.
            if let Some(mut done) = self.active_decision.take() {
                if done.choice == "hide" {
                    done.succeeded = true;
                    let record = self.decision_record(&done, "succeeded", None, player);
                    self.menu_outcomes.push(record);
                } else {
                    self.active_decision = Some(done);
                }
            }
            self.set_get_safe_step("hold_pocket", feet);
            self.goal = None;
            self.mine = None;
            self.mine_exact = false;
            self.use_block = None;
            self.use_face = None;
            self.holding_now = true;
            if self.pocket_night_work(stream, collisions, player, feet, base, now) {
                return true;
            }
            self.pursue(Objective::Escape, "Get safe: holding sealed pocket until dawn");
            self.note(super::escape::HIDING);
            return true;
        }

        // STEP 7: Deliberate exit at dawn — break roof and climb grounded staircase to surface.
        if self.dig_pocket_step == 7 {
            self.set_get_safe_step("dawn_exit", feet);
            self.note("Exiting night pocket at dawn");
            let roof = self
                .hide_roof
                .unwrap_or([base[0], base[1] + 2, base[2]]);
            // The hold bound already expired once before this exit started.
            // A second hold in here would block the climb until the 35 s
            // exit timer ran out, which is how the R118 and R119 exits
            // aborted. A bound exit keeps cutting by the far side instead.
            let bound_threat = self.survival.pocket_exit_bound_threat.clone();
            let far_side_exit = bound_threat.is_some();
            if self.pocket_exit_drew_damage(now) {
                let fill = self.place_fill_inventory(player).is_some();
                self.reseal_pocket_after_exit_damage(feet, now, roof, fill);
                if fill {
                    return true;
                }
            }
            // Recheck live ranged and explosive hostiles before the roof
            // breaks, while climbing, and again at exit completion. A
            // bound exit skips the recheck, for the reason above.
            if !far_side_exit && self.hold_pocket_exit_for_threat(stream, collisions, feet, now, roof) {
                if !standable_open(roof) {
                    return true;
                }
                let fill = self.place_fill_inventory(player).is_some();
                self.reseal_pocket_after_exit_damage(feet, now, roof, fill);
                if fill {
                    return true;
                }
                return true;
            }
            let at_surface = feet[1] >= cy as f32 - 0.25
                && standable_open([base[0], base[1] + 1, base[2]])
                && standable_open([base[0], base[1] + 2, base[2]]);
            if at_surface {
                if !far_side_exit && self.hold_pocket_exit_for_threat(stream, collisions, feet, now, roof) {
                    let fill = self.place_fill_inventory(player).is_some();
                    self.reseal_pocket_after_exit_damage(feet, now, roof, fill);
                    return true;
                }
                self.events.push(json!({
                    "kind": "dig_pocket_exited", "reason": "dawn",
                    "position": feet, "surface_y": cy,
                    "exit_side": self.survival.pocket_exit_away,
                    "far_side_exit": far_side_exit,
                    "hostile": bound_threat.as_ref().map(|t| t.kind.clone()),
                    "hostile_distance": bound_threat.as_ref().map(|t| t.distance),
                    "hostile_position": bound_threat.as_ref().map(|t| t.position),
                }));
                self.events.push(json!({
                    "kind": "get_safe_completed", "step": "dawn_exit", "position": feet,
                }));
                tracing::info!(position = ?feet, surface_y = cy, far_side_exit, exit_side = ?self.survival.pocket_exit_away, hostile_distance = bound_threat.as_ref().map(|t| t.distance), "Night pocket dawn exit completed");
                eprintln!("Night pocket dawn exit completed pos={feet:?} surface_y={cy}");
                self.hide = None;
                self.hide_sealed = false;
                self.hide_roof = None;
                self.hide_seal_target = None;
                self.reset_night_pocket_state();
                return false;
            }
            if now.saturating_sub(self.dig_pocket_started_at) >= Duration::from_secs(35) {
                self.events.push(json!({
                    "kind": "dig_pocket_exit_aborted", "reason": "timeout_35s",
                    "position": feet, "surface_y": cy,
                }));
                tracing::info!(position = ?feet, surface_y = cy, "Night pocket dawn exit timed out");
                self.hide = None;
                self.hide_sealed = false;
                self.hide_roof = None;
                self.hide_seal_target = None;
                self.reset_night_pocket_state();
                return false;
            }
            // Phase 7a: Break any block directly above our head first. A
            // bound exit skips this, so it surfaces by the far side and not
            // through the roof the hostile is standing over.
            let overhead = [base[0], base[1] + 2, base[2]];
            if !far_side_exit
                && !standable_open(overhead)
                && self.hold_pocket_exit_for_threat(stream, collisions, feet, now, overhead)
            {
                return true;
            }
            if !far_side_exit
                && !standable_open(overhead)
                && (no_other_build(overhead)
                    || super::escape::own_plug_reopen(
                        stream,
                        collisions,
                        overhead,
                        &self.own_plugs,
                        stream.current_dimension(),
                    ))
            {
                self.clear_pathfind_flags();
                self.goal = None;
                super::close(player);
                let tool = if soft_fill_ground(overhead) { "_shovel" } else { "_pickaxe" };
                super::select_tool(player, tool);
                self.mine = Some(overhead);
                self.mine_exact = true;
                self.pursue(Objective::Escape, "Get safe: breaking pocket roof at dawn");
                return true;
            }
            // Phase 7b: Cut and climb a 1-block natural staircase step by step back to cy.
            let stair_cuttable = |p: [i32; 3]| {
                standable_open(p)
                    || (id(p).is_some_and(super::terrain::natural_solid)
                        && no_other_build(p)
                        && ![(1, 0), (-1, 0), (0, 1), (0, -1), (0, 0)]
                            .into_iter()
                            .any(|(dx, dz)| is_fluid([p[0] + dx, p[1], p[2] + dz]))
                        && !is_fluid([p[0], p[1] + 1, p[2]]))
            };
            let away = self.survival.pocket_exit_away;
            let mut stair_dirs = [(1, 0), (-1, 0), (0, 1), (0, -1)];
            if let Some(prefer) = away {
                stair_dirs.sort_by_key(|&dir| if dir == prefer { 0 } else { 1 });
            }
            let chosen_dir = stair_dirs.into_iter().find(|&(dx, dz)| {
                let step_floor = [base[0] + dx, base[1], base[2] + dz];
                let a1 = [base[0] + dx, base[1] + 1, base[2] + dz];
                let a2 = [base[0] + dx, base[1] + 2, base[2] + dz];
                solid_block(step_floor) && stair_cuttable(a1) && stair_cuttable(a2)
            });
            if let Some((dx, dz)) = chosen_dir {
                let a2 = [base[0] + dx, base[1] + 2, base[2] + dz];
                let a1 = [base[0] + dx, base[1] + 1, base[2] + dz];
                if !standable_open(a2) {
                    self.clear_pathfind_flags();
                    self.goal = None;
                    super::close(player);
                    super::select_tool(player, if soft_fill_ground(a2) { "_shovel" } else { "_pickaxe" });
                    self.mine = Some(a2);
                    self.mine_exact = true;
                    self.pursue(Objective::Escape, "Get safe: cutting dawn exit stair");
                    return true;
                }
                if !standable_open(a1) {
                    self.clear_pathfind_flags();
                    self.goal = None;
                    super::close(player);
                    super::select_tool(player, if soft_fill_ground(a1) { "_shovel" } else { "_pickaxe" });
                    self.mine = Some(a1);
                    self.mine_exact = true;
                    self.pursue(Objective::Escape, "Get safe: cutting dawn exit stair");
                    return true;
                }
                self.mine = None;
                self.mine_exact = false;
                self.pathfind_close = true;
                self.goal = Some([
                    (base[0] + dx) as f32 + 0.5,
                    (base[1] + 1) as f32,
                    (base[2] + dz) as f32 + 0.5,
                ]);
                self.pursue(Objective::Escape, "Get safe: climbing out of night pocket at dawn");
                return true;
            }
            // Fallback: route to surface anchor+offset if no direct stair step matches.
            self.pathfind.start_go_to([cx as f32 + 3.5, cy as f32, cz as f32 + 0.5], 1.5, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Get safe: exiting night pocket at dawn",
            );
            self.pursue(Objective::Escape, "Get safe: exiting night pocket at dawn");
            return true;
        }
        false
    }

    /// Count one tick on which the anchored roof cannot be placed. Logs a
    /// retry once a second, then moves to reseal. Returns true in reseal.
    fn pocket_roof_miss(
        &mut self,
        r: &mut PocketRoof,
        reason: &'static str,
        cause: &'static str,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        r.pinned = true;
        if r.reseal_round > 0 {
            return true;
        }
        let since = *r.miss_since.get_or_insert(now);
        let changed = r.reason != reason && reason != "feet_lifted";
        // Keep a real failure over a passing lift in the same episode.
        if r.reason.is_empty() || reason != "feet_lifted" {
            r.reason = reason;
        }
        if now.saturating_sub(since) >= ROOF_RETRY {
            r.reseal_round = 1;
            r.round_since = now;
            r.logged_at = Duration::ZERO;
            self.log_pocket_roof("dig_pocket_roof_reseal", r, "reseal_started", feet);
            return true;
        }
        if r.retries == 0 || changed || now.saturating_sub(r.logged_at) >= Duration::from_secs(1) {
            r.retries += 1;
            r.logged_at = now;
            let shown = PocketRoof { reason, ..*r };
            self.log_pocket_roof("dig_pocket_roof_retry", &shown, cause, feet);
        }
        false
    }

    fn log_pocket_roof(
        &mut self,
        kind: &'static str,
        r: &PocketRoof,
        cause: &'static str,
        feet: [f32; 3],
    ) {
        let attempt = if r.reseal_round > 0 { r.reseal_round } else { r.retries };
        let (reason, cell) = (r.reason, r.cell);
        self.events.push(json!({
            "kind": kind, "reason": reason, "cause": cause, "attempt": attempt,
            "cell": cell, "position": feet,
        }));
        tracing::info!(kind, reason, cause, attempt, cell = ?cell, position = ?feet, "Dig-down pocket roof recovery");
        eprintln!("Dig-down pocket roof recovery kind={kind} reason={reason} cause={cause} attempt={attempt} cell={cell:?} pos={feet:?}");
    }

    fn place_fill_inventory(&self, player: &PlayerState) -> Option<(u8, String)> {
        if let Some((slot, id, _)) =
            super::items(player).find(|(_, id, n)| *n > 0 && *id == "minecraft:dirt")
        {
            return Some((slot, id.to_owned()));
        }
        let (slot, id, _) = super::items(player).find(|(_, id, n)| {
            *n > 0
                && matches!(
                    *id,
                    "minecraft:coarse_dirt"
                        | "minecraft:rooted_dirt"
                        | "minecraft:podzol"
                        | "minecraft:mud"
                        | "minecraft:cobblestone"
                        | "minecraft:cobbled_deepslate"
                        | "minecraft:granite"
                        | "minecraft:diorite"
                        | "minecraft:andesite"
                        | "minecraft:tuff"
                        | "minecraft:netherrack"
                )
        })?;
        Some((slot, id.to_owned()))
    }
}

impl Gear {
    /// True while the current goal is the step `tick_home_doorway_plug`
    /// chose on this tick to reach its own closed door. That owner opens
    /// the door itself once it can see it.
    pub(super) fn door_approach_owned(&self) -> bool {
        self.doorway_plug_active
            && self.pathfind_close
            && self
                .survival
                .door_approach
                .is_some_and(|(tick, step)| tick == self.last_tick && self.goal == Some(step))
    }

    /// Rate-limited record of a shared door override skipped on that approach.
    pub(super) fn note_door_approach_kept(
        &mut self,
        reason: &'static str,
        door: [i32; 3],
        feet: [f32; 3],
        now: Duration,
    ) {
        if self
            .survival
            .door_approach_log_at
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(5))
        {
            return;
        }
        self.survival.door_approach_log_at = Some(now);
        let step = self.goal;
        self.events.push(json!({
            "kind": "home_door_approach_kept", "reason": reason,
            "door": door, "step": step, "position": feet,
        }));
        tracing::info!(
            reason, door = ?door, step = ?step, position = ?feet,
            "Kept the doorway owner's approach step past the closed door"
        );
        eprintln!(
            "Home door approach kept reason={reason} door={door:?} step={step:?} pos={feet:?}"
        );
    }

    /// At dusk or night near a doorless home, enter room 0 and plug the open
    /// doorway cells from inside with our own fill; at daylight break only
    /// those plug blocks so the player can leave.
    pub(super) fn tick_home_doorway_plug(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if !alive {
            self.doorway_plug_active = false;
            self.doorway_hold_since = None;
            self.doorway_breakout = None;
            self.home_door_night_held = false;
            return false;
        }
        let Some((dimension, mouth, vestibule, inside, approach, contains_feet)) = self
            .shelter
            .as_ref()
            .map(|site| {
                (
                    site.dimension,
                    site.mouth,
                    site.cell(1, 0, 0),
                    site.cell(2, 0, 0),
                    site.cell(-1, 0, 0),
                    site.contains(feet),
                )
            })
        else {
            return false;
        };
        if dimension != stream.current_dimension() {
            return false;
        }
        let head = [mouth[0], mouth[1] + 1, mouth[2]];
        let vestibule_pos = [
            vestibule[0] as f32 + 0.5,
            vestibule[1] as f32,
            vestibule[2] as f32 + 0.5,
        ];
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let solid = |p: [i32; 3]| {
            id(p).is_some_and(|b| super::terrain::natural_solid(b) || super::terrain::is_constructed(b))
        };
        let standable = |cell: [i32; 3]| -> bool {
            !solid(cell)
                && !solid([cell[0], cell[1] + 1, cell[2]])
                && solid([cell[0], cell[1] - 1, cell[2]])
        };
        // The deep hold target is the farthest reachable standable floor cell
        // of room 0, not an unreachable cached cavity cell: targeting a cell
        // behind an interior block made pathfind backtrack out through mouth.
        let deep_cell = self.shelter.as_ref().map_or(inside, |site| {
            let mut queue = std::collections::VecDeque::new();
            let mut visited = std::collections::HashSet::new();
            if standable(vestibule) && visited.insert(vestibule) {
                queue.push_back(vestibule);
            } else if standable(inside) && visited.insert(inside) {
                queue.push_back(inside);
            }
            let floor_cavity: std::collections::HashSet<[i32; 3]> = site
                .cavity
                .iter()
                .copied()
                .filter(|cell| cell[1] == mouth[1])
                .collect();
            let mut best: Option<[i32; 3]> = None;
            let mut best_key: (i32, i32) = (i32::MIN, i32::MIN);
            while let Some(cur) = queue.pop_front() {
                let (depth, _, across) = site.local_coords(cur);
                let key = (depth, -across.abs());
                if key > best_key {
                    best_key = key;
                    best = Some(cur);
                }
                for [dx, dz] in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                    let next = [cur[0] + dx, cur[1], cur[2] + dz];
                    if (next == inside || floor_cavity.contains(&next))
                        && standable(next)
                        && visited.insert(next)
                    {
                        queue.push_back(next);
                    }
                }
            }
            // The blueprint's spot is out of sight through the doorway.
            self.blueprint_rest()
                .filter(|c| visited.contains(c))
                .or(best)
                .unwrap_or(vestibule)
        });
        let inside_pos = [
            deep_cell[0] as f32 + 0.5,
            deep_cell[1] as f32,
            deep_cell[2] as f32 + 0.5,
        ];
        let approach_pos = [
            approach[0] as f32 + 0.5,
            approach[1] as f32,
            approach[2] as f32 + 0.5,
        ];
        let feet_cell = feet.map(|v| v.floor() as i32);
        // Standing in the vestibule or inside cell counts as inside even
        // when the body still overlaps the doorway cells: that overlap used
        // to flip the owner to its outside branch every other tick, so the
        // door flapped open and shut and the player never stepped deep.
        let inside_now = feet_cell != mouth
            && (contains_feet || feet_cell == vestibule || feet_cell == inside);
        let home_dist = (feet[0] - (mouth[0] as f32 + 0.5))
            .hypot(feet[2] - (mouth[2] as f32 + 0.5));
        let approach_dist = (feet[0] - approach_pos[0]).hypot(feet[2] - approach_pos[2]);
        // Only treat the player as staged for straight entry once standing on
        // the front doorstep landing or inside the mouth itself at door floor
        // level: wider thresholds fired mid-jump from one block off to the side
        // and steered into the wall.
        let staged_at_door = (approach_dist <= 0.65 || home_dist <= 0.65)
            && (feet[1] - mouth[1] as f32).abs() <= 0.35;
        let has_door = self
            .shelter
            .as_ref()
            .is_some_and(|site| site.has_door(stream, collisions));
        let door_open = self
            .shelter
            .as_ref()
            .and_then(|site| site.door_open(stream, collisions));
        let door_cells = [mouth, head];
        let cell_visible = |cell: [i32; 3]| -> bool {
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            (0..6u8).any(|face| {
                let aim = super::terrain::face_center(cell, face);
                let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                let delta = aim_vec - eye;
                let dist = delta.length_squared().sqrt();
                dist > 0.01
                    && dist <= f64::from(super::INTERACTION_DISTANCE)
                    && world
                        .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                        .ok()
                        .flatten()
                        .is_some_and(|h| h.block_pos == cell)
            })
        };
        let hostile_in_room_now = self.room_0_has_hostile(mouth, head);
        if let Some(bo) = self.doorway_breakout.clone()
            && bo.resealing
        {
            if hostile_in_room_now {
                self.events.push(json!({
                    "kind": "home_door_breakout_aborted",
                    "reason": "hostile_inside_room",
                    "resealing": false,
                    "mouth": mouth,
                    "pre_break": bo.pre_break,
                    "wall_lo": bo.wall_lo,
                    "wall_hi": bo.wall_hi,
                    "position": feet,
                }));
                tracing::info!(
                    mouth = ?mouth,
                    "Aborting breakout reseal: hostile inside room 0"
                );
                self.shell_repair_after = now;
                self.doorway_breakout = None;
                self.doorway_plug_active = false;
                self.doorway_hold_since = None;
                self.use_block = None;
                self.use_face = None;
                self.mine = None;
                self.mine_exact = false;
                self.goal = None;
                self.clear_pathfind_flags();
            } else {
                return self.tick_breakout_reseal(
                    stream, collisions, player, feet, now, mouth, bo,
                );
            }
        }
        if !self.dark && !self.dusk_near {
            if inside_now
                && !hostile_in_room_now
                && let Some((attacker_name, attacker_dist, attacker_id)) =
                    self.near_player_attacker(16.0)
            {
                let plugged_from_inside = !has_door
                    && !self.home_adopted_now()
                    && [head, mouth]
                        .into_iter()
                        .any(|c| self.own_home_mouth_plug(stream, collisions, c));
                if has_door && door_open == Some(true) {
                    if self
                        .survival
                        .player_door_log_at
                        .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(3))
                    {
                        self.survival.player_door_log_at = Some(now);
                        self.events.push(json!({
                            "kind": "player_attacker_door_close",
                            "actor": attacker_name,
                            "runtime_id": attacker_id,
                            "distance": attacker_dist,
                            "mouth": mouth,
                            "position": feet,
                        }));
                        tracing::info!(
                            actor = %attacker_name,
                            runtime_id = attacker_id,
                            distance = attacker_dist,
                            mouth = ?mouth,
                            position = ?feet,
                            "Closing home door in daylight against nearby player attacker"
                        );
                    }
                    self.doorway_breakout = None;
                    self.doorway_plug_active = true;
                    if home_dist > 3.5 {
                        self.pathfind.start_go_to(vestibule_pos, 0.8, now);
                        let _ = self.tick_pathfind_drive(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "Stepping to vestibule to close home door against player attacker",
                        );
                        self.pursue(
                            Objective::Escape,
                            "Stepping to vestibule to close home door against player attacker",
                        );
                        return true;
                    }
                    self.clear_pathfind_flags();
                    self.pathfind.reset();
                    self.goal = None;
                    if now >= self.next_action {
                        self.use_block = Some((mouth, false));
                        self.use_face = None;
                    }
                    self.pursue(
                        Objective::Escape,
                        "Closing home door in daylight against nearby player attacker",
                    );
                    return true;
                }
                if (has_door && door_open == Some(false)) || plugged_from_inside {
                    if self.doorway_plug_active {
                        self.events.push(json!({
                            "kind": "home_doorway_plugged",
                            "cells": door_cells,
                            "position": feet,
                            "reason": "player_attacker_door_closed",
                            "actor": attacker_name,
                            "runtime_id": attacker_id,
                            "distance": attacker_dist,
                        }));
                        tracing::info!(
                            actor = %attacker_name,
                            runtime_id = attacker_id,
                            distance = attacker_dist,
                            cells = ?door_cells,
                            position = ?feet,
                            "Home door verified closed in daylight against player attacker"
                        );
                        self.doorway_plug_active = false;
                    }
                    if self
                        .survival
                        .player_door_log_at
                        .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(5))
                    {
                        self.survival.player_door_log_at = Some(now);
                        self.events.push(json!({
                            "kind": "player_attacker_hold_inside",
                            "actor": attacker_name,
                            "runtime_id": attacker_id,
                            "distance": attacker_dist,
                            "mouth": mouth,
                            "position": feet,
                        }));
                        tracing::info!(
                            actor = %attacker_name,
                            runtime_id = attacker_id,
                            distance = attacker_dist,
                            mouth = ?mouth,
                            position = ?feet,
                            "Holding inside closed room 0 while player attacker stays near"
                        );
                    }
                    self.doorway_breakout = None;
                    let deep = (feet[0] - inside_pos[0]).hypot(feet[2] - inside_pos[2]) <= 0.9
                        && (feet[1] - inside_pos[1]).abs() <= 1.0;
                    if (deep || self.night_work_away())
                        && self.home_night_work(stream, collisions, player, feet, now)
                    {
                        return true;
                    }
                    if (feet[0] - inside_pos[0]).hypot(feet[2] - inside_pos[2]) > 0.9
                        || (feet[1] - inside_pos[1]).abs() > 1.0
                    {
                        self.pathfind.start_go_to(inside_pos, 0.8, now);
                        let outcome = self.tick_pathfind_drive(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "Stepping deep into room 0 while player attacker is near",
                        );
                        if matches!(
                            outcome,
                            crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                        ) {
                            self.goal = Some(inside_pos);
                            self.pathfind_close = true;
                        }
                        self.pursue(
                            Objective::Escape,
                            "Stepping deep into room 0 while player attacker is near",
                        );
                        return true;
                    }
                    self.clear_pathfind_flags();
                    self.pathfind.reset();
                    self.goal = None;
                    self.pursue(
                        Objective::Escape,
                        "Holding inside closed home: player attacker nearby",
                    );
                    return true;
                }
            }
            if let Some(mut bo) = self.doorway_breakout.clone() {
                let open_cell = |p: [i32; 3]| breakout_standable_open(id(p));
                let any_opened = bo.pre_break.is_some_and(open_cell)
                    || open_cell(bo.wall_hi)
                    || open_cell(bo.wall_lo);
                if hostile_in_room_now {
                    self.events.push(json!({
                        "kind": "home_door_breakout_aborted",
                        "reason": "hostile_inside_room",
                        "resealing": false,
                        "mouth": mouth,
                        "pre_break": bo.pre_break,
                        "wall_lo": bo.wall_lo,
                        "wall_hi": bo.wall_hi,
                        "position": feet,
                    }));
                    tracing::info!(
                        mouth = ?mouth,
                        "Aborting unarmed siege breakout: hostile inside room 0"
                    );
                    eprintln!(
                        "Home doorway breakout aborted reason=hostile_inside_room mouth={mouth:?} pos={feet:?}"
                    );
                    self.shell_repair_after = now;
                    self.doorway_breakout = None;
                    self.doorway_plug_active = false;
                    self.doorway_hold_since = None;
                    self.mine = None;
                    self.mine_exact = false;
                    self.goal = None;
                    self.clear_pathfind_flags();
                } else {
                    let creeper_close = if !any_opened {
                        self.menu_state.threats.iter().any(|t| {
                            t["kind"].as_str().is_some_and(|k| k.contains("creeper"))
                                && t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.
                        })
                    } else {
                        let world = sim::PaletteWorld::for_movement(
                            stream.collision_store(),
                            collisions.registry(stream.network_id_mode()),
                            stream.current_dimension(),
                        );
                        let exit_eye = sim::Vec3::new(
                            f64::from(bo.exit_outside[0]),
                            f64::from(bo.exit_outside[1]) + 1.2,
                            f64::from(bo.exit_outside[2]),
                        );
                        let player_eye = sim::Vec3::new(
                            f64::from(feet[0]),
                            f64::from(feet[1]) + 1.4,
                            f64::from(feet[2]),
                        );
                        let has_ray = |from: sim::Vec3, to: sim::Vec3| -> bool {
                            let delta = to - from;
                            let dist = delta.length_squared().sqrt();
                            dist <= 0.5
                                || world
                                    .block_interaction_ray_current(from, delta * (1. / dist), dist)
                                    .ok()
                                    .flatten()
                                    .is_none()
                        };
                        self.menu_state.threats.iter().any(|t| {
                            if !t["kind"].as_str().is_some_and(|k| k.contains("creeper")) {
                                return false;
                            }
                            let Some(pos) = t["position"].as_array() else {
                                return false;
                            };
                            let (Some(mx), Some(my), Some(mz)) = (
                                pos.first().and_then(|v| v.as_f64()),
                                pos.get(1).and_then(|v| v.as_f64()),
                                pos.get(2).and_then(|v| v.as_f64()),
                            ) else {
                                return false;
                            };
                            let mob_eye = sim::Vec3::new(mx, my + 1.2, mz);
                            let exit_dist = (mx - f64::from(bo.exit_outside[0]))
                                .hypot(mz - f64::from(bo.exit_outside[2]));
                            let feet_dist = t["distance"].as_f64().unwrap_or(f64::MAX);
                            (exit_dist <= 8. && has_ray(mob_eye, exit_eye))
                                || (feet_dist <= 6. && has_ray(mob_eye, player_eye))
                        })
                    };
                    let exit_blocked_hostile = any_opened
                        && inside_now
                        && self.menu_state.threats.iter().any(|t| {
                            let Some(pos) = t["position"].as_array() else {
                                return false;
                            };
                            let (Some(mx), Some(my), Some(mz)) = (
                                pos.first().and_then(|v| v.as_f64()),
                                pos.get(1).and_then(|v| v.as_f64()),
                                pos.get(2).and_then(|v| v.as_f64()),
                            ) else {
                                return false;
                            };
                            let exit_dist = (mx - f64::from(bo.exit_outside[0]))
                                .hypot(mz - f64::from(bo.exit_outside[2]));
                            let wall_dist = (mx - (f64::from(bo.wall_lo[0]) + 0.5))
                                .hypot(mz - (f64::from(bo.wall_lo[2]) + 0.5));
                            let dy = (my - f64::from(bo.wall_lo[1])).abs();
                            dy <= 2.5 && (exit_dist <= 2.5 || wall_dist <= 2.2)
                        });
                    if self.after_dawn
                        || creeper_close
                        || exit_blocked_hostile
                        || self.home_adopted_now()
                    {
                        let abort_reason = if self.after_dawn {
                            "after_dawn"
                        } else if creeper_close {
                            "creeper_within_8m"
                        } else if exit_blocked_hostile {
                            "hostile_at_exit"
                        } else {
                            "adopted_home"
                        };
                        self.events.push(json!({
                            "kind": "home_door_breakout_aborted",
                            "reason": abort_reason,
                            "resealing": any_opened,
                            "mouth": mouth,
                            "pre_break": bo.pre_break,
                            "wall_lo": bo.wall_lo,
                            "wall_hi": bo.wall_hi,
                            "position": feet,
                        }));
                        tracing::info!(
                            reason = abort_reason,
                            resealing = any_opened,
                            mouth = ?mouth,
                            "Unarmed siege breakout aborted"
                        );
                        self.shell_repair_after = now;
                        self.mine = None;
                        self.mine_exact = false;
                        self.goal = None;
                        if any_opened && !self.home_adopted_now() {
                            bo.resealing = true;
                            bo.started_at = now;
                            bo.last_logged_cell = None;
                            return self.tick_breakout_reseal(
                                stream, collisions, player, feet, now, mouth, bo,
                            );
                        }
                        self.doorway_breakout = None;
                        self.doorway_plug_active = false;
                        self.doorway_hold_since = Some(now);
                    } else {
                    // Defer shell repair and fill gathering while breaking out
                    // and briefly after stepping outside so repair does not
                    // immediately re-plug the breakout wall in front of the
                    // doorway hostile; repair runs automatically on return.
                    self.shell_repair_after =
                        self.shell_repair_after.max(now + Duration::from_secs(90));
                    if !inside_now && feet_cell != bo.wall_lo && feet_cell != mouth {
                        self.events.push(json!({
                            "kind": "home_door_breakout_completed",
                            "mouth": mouth,
                            "pre_break": bo.pre_break,
                            "wall_lo": bo.wall_lo,
                            "wall_hi": bo.wall_hi,
                            "exit_outside": bo.exit_outside,
                            "position": feet,
                        }));
                        tracing::info!(
                            mouth = ?mouth,
                            wall_lo = ?bo.wall_lo,
                            wall_hi = ?bo.wall_hi,
                            position = ?feet,
                            "Unarmed siege wall breakout completed"
                        );
                        eprintln!(
                            "Home unarmed siege breakout completed mouth={mouth:?} wall=[{:?},{:?}] pos={feet:?}",
                            bo.wall_lo, bo.wall_hi
                        );
                        if self.home_door_night_held {
                            self.home_door_night_held = false;
                            self.events.push(json!({
                                "kind": "home_door_dawn_exit",
                                "reason": "unarmed_siege_breakout",
                                "mouth": mouth,
                                "door_open": door_open,
                                "inside": inside_now,
                                "position": feet,
                            }));
                            self.events.push(json!({
                                "kind": "get_safe_completed",
                                "step": "dawn_exit",
                                "reason": "unarmed_siege_breakout",
                                "mouth": mouth,
                                "position": feet,
                            }));
                        }
                        self.doorway_breakout = None;
                        self.doorway_plug_active = false;
                        self.doorway_hold_since = None;
                        self.mine = None;
                        self.mine_exact = false;
                        self.goal = None;
                        self.clear_pathfind_flags();
                        return false;
                    }
                    if now.saturating_sub(bo.started_at) >= Duration::from_secs(30) {
                        self.events.push(json!({
                            "kind": "home_door_breakout_aborted",
                            "reason": "timeout_30s",
                            "resealing": any_opened,
                            "mouth": mouth,
                            "pre_break": bo.pre_break,
                            "wall_lo": bo.wall_lo,
                            "wall_hi": bo.wall_hi,
                            "position": feet,
                        }));
                        tracing::info!(mouth = ?mouth, resealing = any_opened, "Unarmed siege breakout timed out");
                        self.shell_repair_after = now;
                        self.mine = None;
                        self.mine_exact = false;
                        self.goal = None;
                        self.clear_pathfind_flags();
                        if any_opened && !self.home_adopted_now() {
                            bo.resealing = true;
                            bo.started_at = now;
                            bo.last_logged_cell = None;
                            return self.tick_breakout_reseal(
                                stream, collisions, player, feet, now, mouth, bo,
                            );
                        }
                        self.doorway_breakout = None;
                        self.doorway_plug_active = false;
                        self.doorway_hold_since = Some(now);
                        return true;
                    }
                    let next_break: Option<(&'static str, [i32; 3], [f32; 3])> =
                        if let Some(pb) = bo.pre_break.filter(|&c| !open_cell(c)) {
                            Some((
                                "pre_break",
                                pb,
                                [pb[0] as f32 + 0.5, (pb[1] - 2) as f32, pb[2] as f32 + 0.5],
                            ))
                        } else if !open_cell(bo.wall_hi) {
                            Some((
                                "wall_hi",
                                bo.wall_hi,
                                [
                                    bo.stand_inside[0] as f32 + 0.5,
                                    bo.stand_inside[1] as f32,
                                    bo.stand_inside[2] as f32 + 0.5,
                                ],
                            ))
                        } else if !open_cell(bo.wall_lo) {
                            Some((
                                "wall_lo",
                                bo.wall_lo,
                                [
                                    bo.stand_inside[0] as f32 + 0.5,
                                    bo.stand_inside[1] as f32,
                                    bo.stand_inside[2] as f32 + 0.5,
                                ],
                            ))
                        } else {
                            None
                        };
                    if let Some((stage, target, stand_pos)) = next_break {
                        let stand_horiz = (feet[0] - stand_pos[0]).hypot(feet[2] - stand_pos[2]);
                        let stand_dy = (feet[1] - stand_pos[1]).abs();
                        let need_walk = if stage == "pre_break" {
                            stand_horiz > 1.8 || !cell_visible(target)
                        } else {
                            stand_horiz > 0.85 || stand_dy > 0.6 || !cell_visible(target)
                        };
                        if need_walk {
                            self.mine = None;
                            self.mine_exact = false;
                            if stage == "pre_break" {
                                self.clear_pathfind_flags();
                                self.pathfind_close = true;
                                self.goal = Some(stand_pos);
                            } else {
                                self.pathfind.start_go_to(stand_pos, 0.7, now);
                                let outcome = self.tick_pathfind_drive(
                                    stream,
                                    collisions,
                                    player,
                                    feet,
                                    now,
                                    "Walking to side wall for unarmed siege breakout",
                                );
                                if matches!(
                                    outcome,
                                    crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                                ) || (self.goal.is_none() && self.mine.is_none())
                                {
                                    self.clear_pathfind_flags();
                                    self.pathfind_close = true;
                                    self.goal = Some(stand_pos);
                                }
                            }
                            self.doorway_plug_active = true;
                            self.doorway_breakout = Some(bo);
                            self.pursue(
                                Objective::SecureShelter,
                                "Walking to side wall for unarmed siege breakout",
                            );
                            return true;
                        }
                        if bo.last_logged_cell != Some(target) {
                            bo.last_logged_cell = Some(target);
                            bo.break_sent_at = now;
                            let block = id(target).unwrap_or("unknown");
                            self.events.push(json!({
                                "kind": "home_door_breakout_break",
                                "stage": stage,
                                "cell": target,
                                "block": block,
                                "mouth": mouth,
                                "position": feet,
                            }));
                            tracing::info!(
                                stage,
                                cell = ?target,
                                %block,
                                mouth = ?mouth,
                                "Breaking own wall cell for unarmed siege breakout"
                            );
                            eprintln!(
                                "Home unarmed siege breakout break stage={stage} cell={target:?} block={block}"
                            );
                        } else if now.saturating_sub(bo.break_sent_at) >= Duration::from_secs(15) {
                            self.events.push(json!({
                                "kind": "home_door_breakout_aborted",
                                "reason": "break_timeout",
                                "resealing": any_opened,
                                "stage": stage,
                                "cell": target,
                                "mouth": mouth,
                                "position": feet,
                            }));
                            self.shell_repair_after = now;
                            self.mine = None;
                            self.mine_exact = false;
                            self.goal = None;
                            if any_opened && !self.home_adopted_now() {
                                bo.resealing = true;
                                bo.started_at = now;
                                bo.last_logged_cell = None;
                                return self.tick_breakout_reseal(
                                    stream, collisions, player, feet, now, mouth, bo,
                                );
                            }
                            self.doorway_breakout = None;
                            self.doorway_plug_active = false;
                            self.doorway_hold_since = Some(now);
                            return true;
                        }
                        self.clear_pathfind_flags();
                        self.goal = None;
                        super::close(player);
                        let tool = if breakout_soft_block(id(target)) {
                            "_shovel"
                        } else {
                            "_pickaxe"
                        };
                        super::select_tool(player, tool);
                        self.mine = Some(target);
                        self.mine_exact = true;
                        self.doorway_plug_active = true;
                        self.doorway_breakout = Some(bo);
                        self.pursue(
                            Objective::SecureShelter,
                            "Breaking side wall for unarmed siege breakout",
                        );
                        return true;
                    }
                    // Both wall cells are server-confirmed open: align at
                    // stand_inside first so the player enters the 1-block-wide
                    // opening squarely instead of hitting the adjacent wall,
                    // then step straight out to exit_outside.
                    let stand_pos = [
                        bo.stand_inside[0] as f32 + 0.5,
                        bo.stand_inside[1] as f32,
                        bo.stand_inside[2] as f32 + 0.5,
                    ];
                    let axis_dx = (bo.wall_lo[0] - bo.stand_inside[0]) as f32;
                    let axis_dz = (bo.wall_lo[2] - bo.stand_inside[2]) as f32;
                    let lateral = if axis_dx.abs() > 0.5 {
                        (feet[2] - stand_pos[2]).abs()
                    } else {
                        (feet[0] - stand_pos[0]).abs()
                    };
                    let behind =
                        (stand_pos[0] - feet[0]) * axis_dx + (stand_pos[2] - feet[2]) * axis_dz;
                    let aligned_for_exit = feet_cell == bo.wall_lo
                        || (lateral <= 0.30
                            && behind <= 0.45
                            && (feet[1] - stand_pos[1]).abs() <= 0.6);
                    self.mine = None;
                    self.mine_exact = false;
                    if !aligned_for_exit {
                        let stand_horiz =
                            (feet[0] - stand_pos[0]).hypot(feet[2] - stand_pos[2]);
                        if stand_horiz > 1.2 {
                            self.pathfind.start_go_to(stand_pos, 0.35, now);
                            let outcome = self.tick_pathfind_drive(
                                stream,
                                collisions,
                                player,
                                feet,
                                now,
                                "Aligning at side wall for unarmed siege breakout",
                            );
                            if matches!(
                                outcome,
                                crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                            ) || (self.goal.is_none() && self.mine.is_none())
                            {
                                self.clear_pathfind_flags();
                                self.pathfind_close = true;
                                self.goal = Some(stand_pos);
                            }
                        } else {
                            self.clear_pathfind_flags();
                            self.pathfind_close = true;
                            self.goal = Some(stand_pos);
                        }
                        self.doorway_plug_active = true;
                        self.doorway_breakout = Some(bo);
                        self.pursue(
                            Objective::SecureShelter,
                            "Aligning at side wall for unarmed siege breakout",
                        );
                        return true;
                    }
                    self.clear_pathfind_flags();
                    self.pathfind_close = true;
                    self.goal = Some(bo.exit_outside);
                    self.doorway_plug_active = true;
                    self.doorway_breakout = Some(bo);
                    self.pursue(
                        Objective::SecureShelter,
                        "Stepping out through side-wall siege breakout",
                    );
                    return true;
                }
                }
            }
            let plugged_from_inside = inside_now
                && !has_door
                && !self.home_adopted_now()
                && [head, mouth]
                    .into_iter()
                    .any(|c| self.own_home_mouth_plug(stream, collisions, c));
            if inside_now && ((has_door && door_open == Some(false)) || plugged_from_inside) {
                // Keep a closed room 0 sealed at daylight while:
                // - a ranged hostile within 12 m has doorway line of sight,
                // - a melee hostile has doorway line of sight within 8 m or is
                //   within reach of the front doorstep (<= 4.5 m), or
                // - health is critical (<= 0.3) and any hostile is within 8 m.
                // Mobs behind walls in neighbouring buildings stay ignored.
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let approach_center = sim::Vec3::new(
                    f64::from(approach[0]) + 0.5,
                    f64::from(approach[1]) + 0.5,
                    f64::from(approach[2]) + 0.5,
                );
                // Judge from where the hold began, so a walk for sealed
                // work inside the room doesn't end it.
                let held_at = self.sealed_hold_spot();
                let eye_at = held_at.unwrap_or(feet);
                let targets = [
                    sim::Vec3::new(
                        f64::from(approach[0]) + 0.5,
                        f64::from(approach[1]) + 1.5,
                        f64::from(approach[2]) + 0.5,
                    ),
                    sim::Vec3::new(
                        f64::from(head[0]) + 0.5,
                        f64::from(head[1]) + 0.5,
                        f64::from(head[2]) + 0.5,
                    ),
                    sim::Vec3::new(
                        f64::from(mouth[0]) + 0.5,
                        f64::from(mouth[1]) + 0.5,
                        f64::from(mouth[2]) + 0.5,
                    ),
                    sim::Vec3::new(
                        f64::from(eye_at[0]),
                        f64::from(eye_at[1]) + 1.62,
                        f64::from(eye_at[2]),
                    ),
                ];
                let critical_health = self.health_fraction.is_some_and(|h| h <= 0.3);
                let has_los = |mob_eye: sim::Vec3| -> bool {
                    targets.iter().any(|&target| {
                        let delta = target - mob_eye;
                        let dist = delta.length_squared().sqrt();
                        if dist <= 0.5 {
                            return true;
                        }
                        match world.block_interaction_ray_current(
                            mob_eye,
                            delta * (1. / dist),
                            dist + 0.01,
                        ) {
                            Ok(None) => true,
                            Ok(Some(hit)) => hit.block_pos == mouth || hit.block_pos == head,
                            Err(_) => false,
                        }
                    })
                };
                let mut hold_reason: Option<&'static str> = None;
                let mut creeper_near_door = false;
                let mut close_door_hostiles = 0usize;
                let hostile_inside_room = hostile_in_room_now;
                for t in &self.menu_state.threats {
                    let Some(kind) = t["kind"].as_str() else {
                        continue;
                    };
                    let Some(dist) = t["distance"].as_f64() else {
                        continue;
                    };
                    let Some(pos) = t["position"].as_array() else {
                        continue;
                    };
                    let (Some(mx), Some(my), Some(mz)) = (
                        pos.first().and_then(|v| v.as_f64()),
                        pos.get(1).and_then(|v| v.as_f64()),
                        pos.get(2).and_then(|v| v.as_f64()),
                    ) else {
                        continue;
                    };
                    let dist = held_at.map_or(dist, |at| {
                        let (dx, dy, dz) = (mx - f64::from(at[0]), my - f64::from(at[1]), mz - f64::from(at[2]));
                        dist.min((dx * dx + dy * dy + dz * dz).sqrt())
                    });
                    let is_ranged = kind.contains("skeleton")
                        || kind.contains("stray")
                        || kind.contains("pillager")
                        || kind.contains("witch");
                    let mob_pos = sim::Vec3::new(mx, my + 0.5, mz);
                    let door_dist = (mob_pos - approach_center).length_squared().sqrt();
                    let dy = (my - f64::from(mouth[1])).abs();
                    let eye_offset = if kind.contains("spider") { 0.65 } else { 1.5 };
                    let mob_eye = sim::Vec3::new(mx, my + eye_offset, mz);
                    if (dist <= 8. || door_dist <= 8.) && dy <= 5.0 {
                        close_door_hostiles += 1;
                        if kind.contains("creeper") {
                            creeper_near_door = true;
                        }
                    }
                    if hold_reason.is_none() {
                        if is_ranged
                            && ((door_dist <= 4.5 && dy <= 3.0)
                                || (dist <= 12. && has_los(mob_eye)))
                        {
                            hold_reason = Some("Holding inside: ranged hostile at the doorway");
                        } else if !is_ranged
                            && ((door_dist <= 4.5 && dy <= 3.0)
                                || ((dist <= 8. || door_dist <= 8.) && has_los(mob_eye)))
                        {
                            hold_reason = Some("Holding inside: melee hostile at the doorway");
                        } else if critical_health && (dist <= 8. || door_dist <= 8.) && dy <= 5.0 {
                            hold_reason = Some(
                                "Holding inside: critical health with hostiles near the doorway",
                            );
                        } else if super::shelter::threat_holds_exit(
                            stream,
                            kind,
                            t["runtime_id"].as_u64(),
                        ) && dist <= f64::from(super::shelter::exit_hold_range(kind))
                            && has_los(mob_eye)
                        {
                            hold_reason = Some(
                                "Holding inside: hostile with line of sight to the opening",
                            );
                        }
                    }
                }
                if hostile_inside_room {
                    // A hostile is already inside room 0: never freeze behind a
                    // closed door while taking hits inside; open the door and
                    // release the hold immediately.
                    if !self.doorway_plug_active {
                        self.events.push(json!({
                            "kind": "home_door_siege_release",
                            "reason": "hostile_inside_room",
                            "mouth": mouth,
                            "position": feet,
                        }));
                        tracing::info!(
                            mouth = ?mouth,
                            position = ?feet,
                            "Releasing daylight doorway hold: hostile inside room 0"
                        );
                        eprintln!(
                            "Home doorway siege release reason=hostile_inside_room mouth={mouth:?} pos={feet:?}"
                        );
                    }
                    self.doorway_hold_since = None;
                } else if let Some(reason) = hold_reason {
                    let held_since = *self.doorway_hold_since.get_or_insert(now);
                    let held_secs = now.saturating_sub(held_since).as_secs();
                    let armed = super::count(player, super::sword) > 0;
                    let healthy = self.health_fraction.is_some_and(|h| h >= 0.7);
                    // A mob camping in the shaded doorstep alcove never burns or
                    // wanders off while the player stands behind the door. After
                    // 45 s of full daylight with no creeper near the door, let a
                    // healthy armed player facing at most two close hostiles open
                    // the door instead of staying sealed for whole days.
                    let safe_sortie = !self.after_dawn
                        && held_secs >= 45
                        && !creeper_near_door
                        && healthy
                        && armed
                        && close_door_hostiles <= 2;
                    if !safe_sortie {
                        let unarmed_breakout_due = !self.after_dawn
                            && held_secs >= 45
                            && !creeper_near_door
                            && !critical_health
                            && !armed
                            && !self.home_adopted_now();
                        if unarmed_breakout_due
                            && let Some(plan) = self.plan_siege_breakout(
                                stream, collisions, player, feet, now,
                            )
                        {
                            self.shell_repair_after =
                                self.shell_repair_after.max(now + Duration::from_secs(90));
                            self.events.push(json!({
                                "kind": "home_door_siege_release",
                                "reason": "unarmed_siege_breakout",
                                "held_seconds": held_secs,
                                "close_hostiles": close_door_hostiles,
                                "mouth": mouth,
                                "pre_break": plan.pre_break,
                                "stand_inside": plan.stand_inside,
                                "wall_lo": plan.wall_lo,
                                "wall_hi": plan.wall_hi,
                                "exit_outside": plan.exit_outside,
                                "position": feet,
                            }));
                            tracing::info!(
                                held_secs,
                                close_door_hostiles,
                                mouth = ?mouth,
                                pre_break = ?plan.pre_break,
                                wall_lo = ?plan.wall_lo,
                                wall_hi = ?plan.wall_hi,
                                exit_outside = ?plan.exit_outside,
                                "Starting unarmed siege breakout through own wall"
                            );
                            eprintln!(
                                "Home doorway siege release reason=unarmed_siege_breakout held_s={held_secs} pre={:?} wall=[{:?},{:?}] exit={:?}",
                                plan.pre_break, plan.wall_lo, plan.wall_hi, plan.exit_outside
                            );
                            self.doorway_breakout = Some(plan);
                            self.doorway_plug_active = true;
                            self.pursue(
                                Objective::SecureShelter,
                                "Starting unarmed siege breakout through side wall",
                            );
                            return true;
                        }
                        if self.home_night_work(stream, collisions, player, feet, now) {
                            return true;
                        }
                        self.goal = None;
                        self.pursue(Objective::SecureShelter, reason);
                        return true;
                    }
                    if !self.doorway_plug_active {
                        self.events.push(json!({
                            "kind": "home_door_siege_release",
                            "reason": "healthy_armed_sortie",
                            "held_seconds": held_secs,
                            "close_hostiles": close_door_hostiles,
                            "mouth": mouth,
                            "position": feet,
                        }));
                        tracing::info!(
                            held_secs,
                            close_door_hostiles,
                            mouth = ?mouth,
                            position = ?feet,
                            "Releasing daylight doorway hold for healthy armed sortie"
                        );
                        eprintln!(
                            "Home doorway siege release reason=healthy_armed_sortie held_s={held_secs} hostiles={close_door_hostiles} mouth={mouth:?}"
                        );
                    }
                } else {
                    self.doorway_hold_since = None;
                }
            } else {
                self.doorway_hold_since = None;
            }
            if inside_now
                && !hostile_in_room_now
                && ((has_door && door_open == Some(false)) || plugged_from_inside)
                && self.sealed_way_out(stream, collisions, player, feet, now)
            {
                return true;
            }
            if has_door && inside_now && door_open == Some(false) && home_dist <= 8. {
                self.doorway_plug_active = true;
                self.clear_pathfind_flags();
                self.pathfind.reset();
                self.goal = None;
                if now >= self.next_action {
                    self.use_block = Some((mouth, false));
                    self.use_face = None;
                }
                self.pursue(Objective::SecureShelter, "Opening our home door at daylight");
                return true;
            }
            if self.home_door_night_held {
                if has_door && (door_open == Some(true) || !inside_now) {
                    let reason = if door_open == Some(true) {
                        "door_open_confirmed"
                    } else {
                        "stepped_outside"
                    };
                    self.home_door_night_held = false;
                    self.doorway_plug_active = false;
                    self.events.push(json!({
                        "kind": "home_door_dawn_exit",
                        "reason": reason,
                        "mouth": mouth,
                        "door_open": door_open,
                        "inside": inside_now,
                        "position": feet,
                    }));
                    self.events.push(json!({
                        "kind": "get_safe_completed",
                        "step": "dawn_exit",
                        "reason": reason,
                        "mouth": mouth,
                        "position": feet,
                    }));
                    tracing::info!(
                        reason,
                        mouth = ?mouth,
                        door_open = ?door_open,
                        inside = inside_now,
                        position = ?feet,
                        "Home door dawn exit confirmed by server"
                    );
                    eprintln!(
                        "Home door dawn exit confirmed reason={reason} mouth={mouth:?} door_open={door_open:?} pos={feet:?}"
                    );
                } else if !has_door || !inside_now {
                    self.home_door_night_held = false;
                }
            }
            if !self.home_adopted_now()
                && home_dist <= 12.
                && (!inside_now || door_open == Some(true))
                && self.clear_home_approach_blocker(stream, collisions, player, feet, now)
            {
                return true;
            }
            if !self.home_adopted_now()
                && !has_door
                && home_dist <= 25.
                && let Some(cell) = [head, mouth]
                    .into_iter()
                    .find(|&c| self.own_home_mouth_plug(stream, collisions, c))
            {
                if let Some(threat) = self.opening_threat(stream, collisions, cell, feet) {
                    let held_since = *self.doorway_hold_since.get_or_insert(now);
                    if now.saturating_sub(held_since) < Duration::from_secs(90) {
                        let due = self
                            .survival
                            .pocket_exit_hold_log_at
                            .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(3));
                        if due {
                            self.survival.pocket_exit_hold_log_at = Some(now);
                            self.events.push(json!({
                                "kind": "home_door_exit_hold",
                                "reason": "hostile_los_to_opening",
                                "hostile": threat.kind,
                                "distance": threat.distance,
                                "opening": threat.opening,
                                "position": feet,
                            }));
                            tracing::info!(
                                reason = "hostile_los_to_opening",
                                hostile = %threat.kind,
                                distance = threat.distance,
                                position = ?feet,
                                "Holding the plugged doorway: hostile has line of sight to the opening"
                            );
                        }
                        self.pursue(
                            Objective::SecureShelter,
                            "Holding inside: hostile with line of sight to the opening",
                        );
                        return true;
                    }
                }
                if !cell_visible(cell) {
                    let stand = if inside_now { vestibule_pos } else { approach_pos };
                    self.pathfind.start_go_to(stand, 0.9, now);
                    let _ = self.tick_pathfind_drive(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Walking to unplug our home doorway at daylight",
                    );
                    self.pursue(Objective::Escape, "Walking to unplug our home doorway at daylight");
                    return true;
                }
                self.clear_pathfind_flags();
                super::close(player);
                super::select_tool(player, "_pickaxe");
                self.goal = None;
                self.mine = Some(cell);
                self.mine_exact = true;
                if self.basin_escape_target != Some(cell) {
                    self.basin_escape_target = Some(cell);
                    self.events.push(json!({
                        "kind": "home_doorway_unplug", "cell": cell, "position": feet,
                    }));
                    tracing::info!(cell = ?cell, "Breaking our doorway plug at daylight");
                }
                return true;
            }
            self.doorway_plugs.clear();
            self.doorway_plug_active = false;
            self.doorway_hold_since = None;
            self.doorway_breakout = None;
            return false;
        }
        self.doorway_hold_since = None;
        if let Some(mut bo) = self.doorway_breakout.clone() {
            let open_cell = |p: [i32; 3]| breakout_standable_open(id(p));
            let any_opened = bo.pre_break.is_some_and(open_cell)
                || open_cell(bo.wall_hi)
                || open_cell(bo.wall_lo);
            self.shell_repair_after = now;
            if any_opened && !self.home_adopted_now() {
                self.events.push(json!({
                    "kind": "home_door_breakout_aborted",
                    "reason": "dark_or_dusk",
                    "resealing": true,
                    "mouth": mouth,
                    "pre_break": bo.pre_break,
                    "wall_lo": bo.wall_lo,
                    "wall_hi": bo.wall_hi,
                    "position": feet,
                }));
                bo.resealing = true;
                bo.started_at = now;
                bo.last_logged_cell = None;
                return self.tick_breakout_reseal(
                    stream, collisions, player, feet, now, mouth, bo,
                );
            }
            self.doorway_breakout = None;
        }
        if home_dist > 25. {
            self.doorway_plug_active = false;
            return false;
        }
        // Never start or continue a shell repair inside room 0 at dusk or
        // night: repair_active walks to exterior hill stances or leaves to
        // gather fill, opening a closed door to mobs. Defer until daylight.
        if inside_now
            && (self.dark || self.dusk_near)
            && self.repair.as_ref().is_some_and(|job| job.shell)
            && let Some(job) = self.repair.take()
        {
            self.end_repair(&job, "deferred_until_daylight");
        }
        // If the doorstep floor block directly outside `mouth` was blown out
        // into a pit, fill it with one carried block before staging entry so
        // the player can step up onto `approach_pos` at `mouth[1]`.
        let approach_floor = [approach[0], approach[1] - 1, approach[2]];
        let own_fill = self.owns_landing_fill(dimension)
            && (super::shelter::carries_landing_fill(player)
                || self.place_fill_inventory(player).is_none());
        if own_fill
            && !inside_now
            && self.landing_fill_at_dusk(stream, collisions, player, feet, now)
        {
            // Lets the drive keep this walk while the observer sees a threat.
            if !self.doorway_plug_active {
                self.doorway_plug_active = true;
                self.doorway_plug_started_at = now;
            }
            return true;
        }
        if !own_fill
            && !inside_now
            && !solid(approach_floor)
            && id(approach_floor) == Some("minecraft:air")
            && approach_dist <= 4.5
            && let Some((slot, material)) = self.place_fill_inventory(player)
        {
            let player_head = [feet_cell[0], feet_cell[1] + 1, feet_cell[2]];
            if feet_cell == approach_floor || player_head == approach_floor {
                let stand = self.shelter.as_ref().and_then(|site| {
                    [site.cell(-1, 0, 1), site.cell(-1, 0, -1), site.cell(-2, 0, 0)]
                        .into_iter()
                        .find_map(|c| {
                            if !solid(c) && solid([c[0], c[1] - 1, c[2]]) {
                                Some([c[0] as f32 + 0.5, c[1] as f32, c[2] as f32 + 0.5])
                            } else if !solid([c[0], c[1] - 1, c[2]])
                                && !solid(c)
                                && solid([c[0], c[1] - 2, c[2]])
                            {
                                Some([c[0] as f32 + 0.5, (c[1] - 1) as f32, c[2] as f32 + 0.5])
                            } else {
                                None
                            }
                        })
                });
                if let Some(target) = stand {
                    self.clear_pathfind_flags();
                    self.pathfind.reset();
                    self.goal = Some(target);
                    self.pathfind_close = true;
                    self.pursue(
                        Objective::SecureShelter,
                        "Stepping aside to fill missing home doorstep floor",
                    );
                    return true;
                }
            } else {
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let eye = sim::Vec3::new(
                    feet[0].into(),
                    f64::from(feet[1]) + 1.62,
                    feet[2].into(),
                );
                let supports = [
                    ([approach_floor[0], approach_floor[1] - 1, approach_floor[2]], 1u8),
                    ([approach_floor[0] - 1, approach_floor[1], approach_floor[2]], 5u8),
                    ([approach_floor[0] + 1, approach_floor[1], approach_floor[2]], 4u8),
                    ([approach_floor[0], approach_floor[1], approach_floor[2] - 1], 3u8),
                    ([approach_floor[0], approach_floor[1], approach_floor[2] + 1], 2u8),
                ];
                for (support, face) in supports {
                    if !solid(support) {
                        continue;
                    }
                    let aim = super::terrain::face_center(support, face);
                    let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                    let delta = aim_vec - eye;
                    let dist = delta.length_squared().sqrt();
                    if dist <= 0.01 || dist > f64::from(super::INTERACTION_DISTANCE) {
                        continue;
                    }
                    if !world
                        .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                        .ok()
                        .flatten()
                        .is_some_and(|h| h.block_pos == support && h.face == face)
                    {
                        continue;
                    }
                    self.clear_pathfind_flags();
                    self.pathfind.reset();
                    self.goal = None;
                    if !super::equip(player, slot, stream.local_player_runtime_id()) {
                        self.pursue(
                            Objective::SecureShelter,
                            "Equipping fill to bridge home doorstep",
                        );
                        return true;
                    }
                    if now >= self.next_action {
                        self.use_block = Some((support, true));
                        self.use_face = Some(face);
                        self.events.push(json!({
                            "kind": "home_doorstep_fill", "cell": approach_floor,
                            "support": support, "face": face,
                            "block": material, "position": feet,
                        }));
                        tracing::info!(
                            cell = ?approach_floor, support = ?support, face, %material,
                            "Filling missing home doorstep floor"
                        );
                        eprintln!(
                            "Home doorstep fill cell={approach_floor:?} support={support:?} face={face} block={material}"
                        );
                    }
                    self.pursue(
                        Objective::SecureShelter,
                        "Filling missing home doorstep floor",
                    );
                    return true;
                }
            }
        }
        if has_door {
            if inside_now && door_open == Some(false) {
                if self.doorway_plug_active {
                    self.events.push(json!({
                        "kind": "home_doorway_plugged", "cells": door_cells,
                        "position": feet, "reason": "door_closed",
                    }));
                    tracing::info!(cells = ?door_cells, position = ?feet, "Home door verified closed from inside");
                }
                self.doorway_plug_active = false;
                if self.menu_state.night || self.after_dawn {
                    self.home_door_night_held = true;
                }
                if self.camp.bed_registered {
                    return false;
                }
                // Never open a closed room 0 door at dusk or night for a
                // shell repair; wait inside until daylight restores the shell.
                if self.repair.as_ref().is_some_and(|job| job.shell)
                    && let Some(job) = self.repair.take()
                {
                    self.end_repair(&job, "deferred_until_daylight");
                }
                // Hold deep in room 0, not at the vestibule by the door.
                let deep = (feet[0] - inside_pos[0]).hypot(feet[2] - inside_pos[2]) <= 0.9
                    && (feet[1] - inside_pos[1]).abs() <= 1.0;
                if (deep || self.night_work_away())
                    && self.home_night_work(stream, collisions, player, feet, now)
                {
                    return true;
                }
                if (feet[0] - inside_pos[0]).hypot(feet[2] - inside_pos[2]) > 0.9
                    || (feet[1] - inside_pos[1]).abs() > 1.0
                {
                    self.pathfind.start_go_to(inside_pos, 0.8, now);
                    let outcome = self.tick_pathfind_drive(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Stepping deep into room 0 to hold for the night",
                    );
                    if matches!(
                        outcome,
                        crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                    ) {
                        // The one-cell step deep has no planned route (the
                        // inside column may not read as a stand): steer
                        // straight at it instead of standing at the door.
                        self.goal = Some(inside_pos);
                        self.pathfind_close = true;
                        self.events.push(json!({
                            "kind": "home_deep_direct", "cell": inside,
                            "position": feet,
                        }));
                    }
                    self.pursue(
                        Objective::SecureShelter,
                        "Stepping deep into room 0 to hold for the night",
                    );
                    return true;
                }
                self.clear_pathfind_flags();
                self.pathfind.reset();
                self.goal = None;
                self.pursue(Objective::Escape, "Holding inside our closed home");
                return true;
            }
            if !self.doorway_plug_active {
                self.doorway_plug_active = true;
                self.doorway_plug_started_at = now;
            }
            if !inside_now
                && now.saturating_sub(self.doorway_plug_started_at) >= Duration::from_secs(45)
            {
                self.events.push(json!({
                    "kind": "home_doorway_plug_failed", "reason": "door_unreachable_45s",
                    "cell": mouth, "position": feet,
                }));
                self.doorway_plug_active = false;
                return false;
            }
            if !inside_now {
                if self.clear_home_approach_blocker(stream, collisions, player, feet, now) {
                    return true;
                }
                if door_open == Some(false) {
                    if !cell_visible(mouth)
                        || (home_dist > 3.2 && (feet[1] - mouth[1] as f32).abs() > 1.5)
                    {
                        self.pathfind.start_go_to(approach_pos, 0.8, now);
                        let outcome = self.tick_pathfind_drive(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "Approaching closed home door to enter room 0",
                        );
                        if matches!(
                            outcome,
                            crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                        ) {
                            // No walkable route to the landing (the search
                            // cannot pass the closed door and the ground
                            // beside it needs digging): steer straight at
                            // the landing instead of mining toward home.
                            self.goal = Some(approach_pos);
                            self.pathfind_close = true;
                            self.events.push(json!({
                                "kind": "home_door_approach_direct", "cell": mouth,
                                "position": feet,
                            }));
                        }
                        self.survival.door_approach =
                            self.goal.map(|step| (self.last_tick, step));
                        self.pursue(
                            Objective::SecureShelter,
                            "Approaching closed home door to enter room 0",
                        );
                        return true;
                    }
                    self.clear_pathfind_flags();
                    self.pathfind.reset();
                    self.goal = None;
                    if now >= self.next_action {
                        self.use_block = Some((mouth, false));
                        self.use_face = None;
                    }
                    self.pursue(
                        Objective::SecureShelter,
                        "Opening our home door to enter room 0",
                    );
                    return true;
                }
                // Stage through the doorstep landing first: targeting the
                // deep inside cell from beside the shell found no walkable
                // route and left the player walking the outside wall.
                if !staged_at_door {
                    self.pathfind.start_go_to(approach_pos, 0.5, now);
                    let outcome = self.tick_pathfind_drive(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Approaching home door landing to enter room 0",
                    );
                    if matches!(
                        outcome,
                        crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                    ) {
                        self.goal = Some(approach_pos);
                        self.pathfind_close = true;
                        self.events.push(json!({
                            "kind": "home_door_approach_direct", "cell": mouth,
                            "position": feet,
                        }));
                    }
                    self.pursue(
                        Objective::SecureShelter,
                        "Approaching home door landing to enter room 0",
                    );
                    return true;
                }
                self.pathfind.start_go_to(inside_pos, 0.8, now);
                let _ = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Entering room 0 through our home door",
                );
                if home_dist <= 2.2 && (feet[1] - mouth[1] as f32).abs() <= 0.8 {
                    self.goal = Some(vestibule_pos);
                    self.pathfind_close = true;
                }
                self.pursue(
                    Objective::SecureShelter,
                    "Entering room 0 through our home door",
                );
                return true;
            }
            if home_dist > 3.5 {
                self.pathfind.start_go_to(vestibule_pos, 0.8, now);
                let _ = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Stepping to vestibule to close our home door",
                );
                self.pursue(
                    Objective::SecureShelter,
                    "Stepping to vestibule to close our home door",
                );
                return true;
            }
            self.clear_pathfind_flags();
            self.pathfind.reset();
            self.goal = None;
            if now >= self.next_action {
                self.use_block = Some((mouth, false));
                self.use_face = None;
            }
            self.pursue(
                Objective::SecureShelter,
                "Closing our home door from inside",
            );
            return true;
        }
        if door_cells.iter().all(|&cell| solid(cell)) && inside_now {
            if self.doorway_plug_active {
                self.events.push(json!({
                    "kind": "home_doorway_plugged", "cells": door_cells,
                    "position": feet, "reason": "doorway_solid",
                }));
                tracing::info!(cells = ?door_cells, position = ?feet, "Home doorway verified solid");
                eprintln!("Home doorway plugged cells={door_cells:?} pos={feet:?}");
            }
            self.doorway_plug_active = false;
            if self.home_night_work(stream, collisions, player, feet, now) {
                return true;
            }
            self.clear_pathfind_flags();
            self.pathfind.reset();
            self.goal = None;
            self.pursue(Objective::Escape, "Holding inside the plugged home doorway");
            return true;
        }
        if !self.doorway_plug_active {
            self.doorway_plug_active = true;
            self.doorway_plug_started_at = now;
        }
        if !inside_now && now.saturating_sub(self.doorway_plug_started_at) >= Duration::from_secs(45)
        {
            self.events.push(json!({
                "kind": "home_doorway_plug_failed", "reason": "doorway_unreachable_45s",
                "cell": mouth, "position": feet,
            }));
            eprintln!("Home doorway plug failed reason=doorway_unreachable_45s mouth={mouth:?} pos={feet:?}");
            self.doorway_plug_active = false;
            return false;
        }
        if !inside_now {
            if self.clear_home_approach_blocker(stream, collisions, player, feet, now) {
                return true;
            }
            if !self.home_adopted_now()
                && let Some(cell) = [head, mouth]
                    .into_iter()
                    .find(|&c| self.own_home_mouth_plug(stream, collisions, c))
            {
                if cell_visible(cell) {
                    self.clear_pathfind_flags();
                    super::close(player);
                    super::select_tool(player, "_pickaxe");
                    self.goal = None;
                    self.mine = Some(cell);
                    self.mine_exact = true;
                    self.pursue(Objective::Escape, "Opening plugged home doorway to enter room 0");
                    return true;
                }
                self.pathfind.start_go_to(approach_pos, 0.9, now);
                let _ = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Approaching plugged home doorway to reopen it",
                );
                self.pursue(Objective::Escape, "Approaching plugged home doorway to reopen it");
                return true;
            }
            // Stage through the doorstep landing, as with the door entry:
            // targeting inside from beside the shell walks the outside wall.
            if !staged_at_door {
                self.pathfind.start_go_to(approach_pos, 0.5, now);
                let outcome = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Approaching home door landing to plug the doorway",
                );
                if matches!(
                    outcome,
                    crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                ) {
                    self.goal = Some(approach_pos);
                    self.pathfind_close = true;
                }
                self.pursue(
                    Objective::Escape,
                    "Approaching home door landing to plug the doorway",
                );
                return true;
            }
            self.pathfind.start_go_to(inside_pos, 0.8, now);
            let _ = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Entering room 0 to plug the doorway",
            );
            if home_dist <= 2.2 && (feet[1] - mouth[1] as f32).abs() <= 0.8 {
                self.goal = Some(vestibule_pos);
                self.pathfind_close = true;
            }
            self.pursue(Objective::Escape, "Entering room 0 to plug the doorway");
            return true;
        }
        let open_plugs = door_cells.iter().filter(|&&cell| !solid(cell)).count();
        if inside_now {
            self.seed_home_blueprint(stream, collisions, feet);
        }
        if super::repair::plug_fill_carried(player) < open_plugs
            && self.tick_inside_fill(
                stream,
                collisions,
                player,
                feet,
                now,
                super::shelter::InsideFillNeed::Doorway { needed: open_plugs },
            )
        {
            self.doorway_plug_active = true;
            return true;
        }
        if self.place_fill_inventory(player).is_none() {
            self.doorway_plug_active = false;
            if (feet[0] - inside_pos[0]).hypot(feet[2] - inside_pos[2]) > 0.9
                || (feet[1] - inside_pos[1]).abs() > 1.0
            {
                self.pathfind.start_go_to(inside_pos, 0.8, now);
                let outcome = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Stepping deep into room 0 to hold without plug fill",
                );
                if matches!(
                    outcome,
                    crate::play::observer::pathfind::SkillOutcome::Failed { .. }
                ) {
                    self.goal = Some(inside_pos);
                    self.pathfind_close = true;
                }
                self.pursue(
                    Objective::Escape,
                    "Stepping deep into room 0 to hold without plug fill",
                );
                return true;
            }
            self.clear_pathfind_flags();
            self.pathfind.reset();
            self.goal = None;
            self.pursue(
                Objective::Escape,
                "Holding deep in room 0 (no fill to plug doorway)",
            );
            return true;
        }
        if (feet[0] - (mouth[0] as f32 + 0.5)).hypot(feet[2] - (mouth[2] as f32 + 0.5)) > 3.5 {
            self.goal = Some(vestibule_pos);
            self.pursue(Objective::Escape, "Stepping to vestibule to plug the doorway");
            return true;
        }
        // Stepping just past mouth marks inside_now while the player hitbox
        // still clips the doorway cells, so Bedrock rejects every plug
        // placement. Step further inside before sending use_block.
        if door_cells
            .into_iter()
            .any(|cell| !solid(cell) && super::repair::player_intersects_cell(feet, cell))
        {
            let step_back = if standable(inside) {
                [
                    inside[0] as f32 + 0.5,
                    inside[1] as f32,
                    inside[2] as f32 + 0.5,
                ]
            } else {
                vestibule_pos
            };
            self.clear_pathfind_flags();
            self.pathfind.reset();
            self.mine = None;
            self.mine_exact = false;
            self.use_block = None;
            self.use_face = None;
            self.goal = Some(step_back);
            self.pathfind_close = true;
            self.pursue(
                Objective::SecureShelter,
                "Stepping back inside before plugging the doorway",
            );
            return true;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        for cell in door_cells {
            if solid(cell) || super::repair::player_intersects_cell(feet, cell) {
                continue;
            }
            let Some((slot, material)) = self.place_fill_inventory(player) else {
                return false;
            };
            let supports = [
                ([cell[0], cell[1] - 1, cell[2]], 1u8),
                ([cell[0] - 1, cell[1], cell[2]], 5u8),
                ([cell[0] + 1, cell[1], cell[2]], 4u8),
                ([cell[0], cell[1], cell[2] - 1], 3u8),
                ([cell[0], cell[1], cell[2] + 1], 2u8),
            ];
            for (support, face) in supports {
                if !solid(support) || id(cell).is_some_and(|b| b != "minecraft:air") {
                    continue;
                }
                let aim = super::terrain::face_center(support, face);
                let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
                let delta = aim_vec - eye;
                let dist = delta.length_squared().sqrt();
                if dist <= 0.01 || dist > f64::from(super::INTERACTION_DISTANCE) {
                    continue;
                }
                if !world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.block_pos == support && h.face == face)
                {
                    continue;
                }
                self.clear_pathfind_flags();
                self.pathfind.reset();
                self.goal = None;
                if !super::equip(player, slot, stream.local_player_runtime_id()) {
                    self.pursue(
                        Objective::SecureShelter,
                        "Equipping fill to plug our home doorway",
                    );
                    return true;
                }
                self.use_block = Some((support, true));
                self.use_face = Some(face);
                self.pursue(
                    Objective::SecureShelter,
                    "Placing our doorway plug from inside",
                );
                if !self.doorway_plugs.contains(&cell) {
                    self.doorway_plugs.push(cell);
                    self.events.push(json!({
                        "kind": "home_doorway_place", "cell": cell,
                        "block": material, "position": feet,
                    }));
                    tracing::info!(cell = ?cell, %material, "Placing our doorway plug from inside");
                }
                return true;
            }
            self.events.push(json!({
                "kind": "home_doorway_place_failed", "reason": "no_reference_face",
                "cell": cell, "position": feet,
            }));
        }
        false
    }
}

impl Gear {
    /// One persistent execution owner for fight and flee. Switches kind only
    /// on a named preemption and logs each switch with cell and position.
    pub(super) fn tick_combat_owner(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if !alive {
            if self.combat_owner_kind.take().is_some() {
                self.events.push(json!({
                    "kind": "combat_owner_released", "reason": "death", "position": feet,
                }));
            }
            return false;
        }
        if self.pocket_holding_sealed()
            || self.dig_pocket_step == 7
            || self.doorway_breakout.is_some()
        {
            self.combat_owner_kind = None;
            return false;
        }
        if !self.pocket_dig_allows_owner(feet, now) {
            return false;
        }
        let health = self.health_fraction.unwrap_or(1.);
        // Match tick_home_route's close_hostile so a live exposed hostile in
        // 16-20 m keeps the combat owner instead of the owner releasing with
        // hostile_lost on the next tick and the two owners thrashing at 30 Hz.
        let close_threat = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        }) || self.exposed_threat(stream, collisions, feet);
        if health <= 0.3 && close_threat {
            if now.saturating_sub(self.critical_health_log_at) >= Duration::from_secs(2) {
                self.critical_health_log_at = now;
                self.events.push(json!({
                    "kind": "critical_health", "reason": "combat_owner_flee",
                    "health": health, "position": feet,
                    "cell": feet.map(|v| v.floor() as i32),
                }));
                tracing::info!(health, position = ?feet, "Critical health reached combat owner");
                if self.combat_owner_kind != Some("flee") {
                    let from = self.combat_owner_kind.unwrap_or("none");
                    self.combat_owner_kind = Some("flee");
                    self.combat_owner_started_at = now;
                    self.combat_owner_reason = Some("critical_health".to_owned());
                    self.events.push(json!({
                        "kind": "combat_preemption", "from": from, "to": "flee",
                        "reason": "critical_health", "health": health, "position": feet,
                    }));
                }
            }
            self.pursue(Objective::Escape, "Get safe: critical health flee");
            return true;
        }
        let mob_attacking = self.hurt_at.is_some_and(|at| now.saturating_sub(at) <= Duration::from_secs(2))
            && self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 3.
            });
        let home_route_owned = self.dark
            || self.dusk_near
            || self
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "go_home");
        if self.home_route_active
            && home_route_owned
            && !mob_attacking
            && self.health_fraction.unwrap_or(1.) > 0.3
            && !self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                    && t["kind"].as_str().unwrap_or_default().contains("creeper")
            })
        {
            if let Some(kind) = self.combat_owner_kind.take() {
                self.events.push(json!({
                    "kind": "combat_owner_released", "reason": "go_home_owner",
                    "previous": kind, "position": feet,
                }));
                if self.home_route_active {
                    self.home_route_interrupted_at = None;
                }
            }
            return false;
        }
        if self
            .inside_room_0_for_player_hold(stream, collisions, feet)
            .is_some()
        {
            if let Some(kind) = self.combat_owner_kind.take() {
                self.events.push(json!({
                    "kind": "combat_owner_released",
                    "reason": "player_attacker_room_0_hold",
                    "previous": kind,
                    "position": feet,
                }));
            }
            return false;
        }
        let hostile = self.menu_state.threats.iter().find_map(|t| {
            let dist = t["distance"].as_f64().unwrap_or(f64::MAX);
            (dist <= 16.).then_some((dist, t))
        });
        let Some((dist, threat)) = hostile else {
            // A live exposed hostile in 16-20 m has no entry in
            // menu_state.threats within 16 m. Keep the combat owner so the
            // low-health flee response is not released on the next tick;
            // health <= 0.3 is handled by the critical-health branch above.
            if health <= 0.3 && self.exposed_threat(stream, collisions, feet) {
                self.pursue(Objective::Escape, "Get safe: critical health flee");
                return true;
            }
            if let Some(kind) = self.combat_owner_kind.take() {
                self.events.push(json!({
                    "kind": "combat_owner_released", "reason": "hostile_lost",
                    "previous": kind, "position": feet,
                }));
                tracing::info!(previous = kind, "Combat owner released; hostile lost");
                if self.home_route_active {
                    self.home_route_interrupted_at = None;
                    self.events.push(json!({
                        "kind": "go_home_resumed", "reason": "combat_owner_released",
                        "position": feet,
                    }));
                }
            }
            return false;
        };
        let served = self
            .active_decision
            .as_ref()
            .map(|a| a.choice.as_str())
            .unwrap_or_default();
        let health = self.health_fraction.unwrap_or(1.);
        let player_threat = threat["kind"].as_str() == Some("player");
        let threat_actor = threat["name"]
            .as_str()
            .or_else(|| threat["kind"].as_str())
            .unwrap_or("unknown");
        let creeper = threat["kind"].as_str().unwrap_or_default().contains("creeper")
            && dist <= 5.;
        let Some(mut kind) = self.combat_owner_kind else {
            let start = if player_threat && matches!(served, "flee" | "fight") {
                Some("flee")
            } else if served == "flee" {
                Some("flee")
            } else if served == "fight" {
                Some("fight")
            } else if creeper {
                Some("flee")
            } else {
                None
            };
            let Some(kind) = start else { return false };
            self.combat_owner_kind = Some(kind);
            self.combat_owner_started_at = now;
            self.combat_owner_last_preempt = now;
            let start_reason = if player_threat && served == "fight" {
                "player_attacker_no_fight"
            } else if served == kind {
                "brain_pick"
            } else {
                "close_hostile"
            };
            self.events.push(json!({
                "kind": "combat_owner_started", "owner": kind,
                "reason": start_reason, "actor": threat_actor,
                "position": feet, "hostile_distance": dist,
            }));
            tracing::info!(
                owner = kind,
                reason = start_reason,
                actor = threat_actor,
                distance = dist,
                position = ?feet,
                "Combat owner started"
            );
            self.pursue(
                Objective::Escape,
                if kind == "flee" { "Get safe: fleeing under one combat owner" } else { "Get safe: fighting under one combat owner" },
            );
            return true;
        };
        let mut reason = None;
        let mut next = kind;
        if player_threat && kind == "fight" {
            next = "flee";
            reason = Some("player_attacker_no_fight");
        } else if creeper && kind == "fight" {
            next = "flee";
            reason = Some("creeper_fuse");
        } else if health <= 0.3 && kind == "fight" {
            next = "flee";
            reason = Some("critical_health");
        } else if served == "flee" && kind == "fight" {
            next = "flee";
            reason = Some("brain_flee_pick");
        } else if !player_threat && served == "fight" && kind == "flee" && health > 0.6 && !creeper
        {
            next = "fight";
            reason = Some("brain_fight_pick_healthy");
        }
        if let Some(why) = reason {
            if now.saturating_sub(self.combat_owner_last_preempt) >= Duration::from_secs(2) {
                self.combat_owner_kind = Some(next);
                self.combat_owner_started_at = now;
                self.combat_owner_last_preempt = now;
                self.combat_owner_reason = Some(why.to_owned());
                self.events.push(json!({
                    "kind": "combat_preemption", "from": kind, "to": next,
                    "reason": why, "position": feet, "hostile_distance": dist,
                    "health": health,
                }));
                tracing::info!(from = kind, to = next, reason = why, "Combat owner preempted");
            }
            kind = next;
        } else if now.saturating_sub(self.combat_owner_started_at) >= Duration::from_secs(25) {
            self.combat_owner_kind = None;
            self.events.push(json!({
                "kind": "combat_owner_released", "reason": "timeout_25s",
                "previous": kind, "position": feet,
            }));
            return false;
        }
        self.pursue(
            Objective::Escape,
            if kind == "flee" { "Get safe: fleeing under one combat owner" } else { "Get safe: fighting under one combat owner" },
        );
        true
    }
}

impl Gear {
    fn clear_stale_flee_home_route(&mut self) {
        if self.dark
            || self.dusk_near
            || self
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "go_home")
        {
            return;
        }
        self.home_route_active = false;
        self.home_route_goal = None;
        self.home_route_interrupted_at = None;
        self.home_route_reason = None;
    }

    /// Diagnostic-only probe for a blocked flee. It walks the same nine
    /// rays the flee goal probe uses, one block at a time, and names why
    /// each ray ends. It chooses no goal and drives no movement. The work
    /// is bounded: nine rays, sixteen steps each, on a blocked tick only.
    fn flee_blocked_diagnostic(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        feet: [f32; 3],
        threat_pos: Option<[f32; 3]>,
    ) -> Value {
        let Some(threat) = threat_pos else {
            return json!({ "threat_position": null, "candidates": [] });
        };
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let dx = feet[0] - threat[0];
        let dz = feet[2] - threat[2];
        let len = dx.hypot(dz).max(0.01);
        let (ux, uz) = (dx / len, dz / len);
        let start_dist = len;
        let to_threat_x = threat[0] - feet[0];
        let to_threat_z = threat[2] - feet[2];
        let to_len = to_threat_x.hypot(to_threat_z).max(0.01);
        let bearing_deg = (to_threat_z / to_len).atan2(to_threat_x / to_len).to_degrees();
        let nearby: Vec<([f32; 3], bool)> = self
            .menu_state
            .threats
            .iter()
            .filter_map(|t| {
                let pos = t["position"].as_array()?;
                let kind = t["kind"].as_str().unwrap_or("");
                Some((
                    [
                        pos.first()?.as_f64()? as f32,
                        pos.get(1)?.as_f64()? as f32,
                        pos.get(2)?.as_f64()? as f32,
                    ],
                    is_ranged_hostile_kind(kind),
                ))
            })
            .collect();
        let mut candidates = Vec::new();
        for angle in [
            0.0_f32, 0.524, -0.524, 1.047, -1.047, 1.571, -1.571, 2.094, -2.094,
        ] {
            let (sin_a, cos_a) = angle.sin_cos();
            let dir_x = ux * cos_a - uz * sin_a;
            let dir_z = ux * sin_a + uz * cos_a;
            let mut cur_y = feet[1];
            let mut furthest: Option<(u32, f32, [f32; 3])> = None;
            let mut stopped_at: Option<u32> = None;
            for step in 1u32..=16 {
                let sx = feet[0] + dir_x * step as f32;
                let sz = feet[2] + dir_z * step as f32;
                let Some(next_y) =
                    crate::play::observer::navigation::standing(&world, sx, sz, cur_y)
                        .map(|landed| landed[1])
                else {
                    stopped_at = Some(step);
                    break;
                };
                cur_y = next_y;
                let end_dist = (sx - threat[0]).hypot(sz - threat[2]);
                furthest = Some((step, end_dist - start_dist, [sx, cur_y, sz]));
            }
            let (steps, gain, goal) = match furthest {
                Some((s, g, p)) => (s, g, Some(p)),
                None => (0, 0.0, None),
            };
            let secondary = goal.is_some_and(|g| {
                nearby.iter().any(|&(t, is_ranged)| {
                    if (t[0] - threat[0]).hypot(t[2] - threat[2]) <= 0.5 {
                        return false;
                    }
                    let t_start = (feet[0] - t[0]).hypot(feet[2] - t[2]);
                    let t_goal = (g[0] - t[0]).hypot(g[2] - t[2]);
                    if is_ranged {
                        t_goal < 20.0 && t_goal + 0.5 < t_start
                    } else {
                        t_goal < 4.5 && t_goal + 0.25 < t_start
                    }
                })
            });
            let rejected = if steps == 0 {
                "no_standable_cell"
            } else if steps < 3 {
                "no_standable_beyond_2_steps"
            } else if secondary {
                "secondary_threat"
            } else if steps < 6 || gain < 2.0 {
                "short_or_low_gain"
            } else {
                "standable_candidate"
            };
            candidates.push(json!({
                "angle_deg": (angle.to_degrees() * 10.0).round() / 10.0,
                "goal": goal,
                "furthest_step": steps,
                "threat_gain": gain,
                "stopped_at_step": stopped_at,
                "rejected_reason": rejected,
            }));
        }
        json!({
            "threat_position": threat,
            "threat_bearing_deg": (bearing_deg * 10.0).round() / 10.0,
            "threat_bearing": [to_threat_x / to_len, to_threat_z / to_len],
            "candidates": candidates,
        })
    }

    /// One persistent execution owner for a served flee choice. Moves away from
    /// the threat, preferring the home path when it leads away without closing
    /// on another known ranged hostile, and completes with release hysteresis
    /// once the nearest threat is outside the release radius.
    pub(super) fn tick_flee_owner(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        const FLEE_ENTER_DIST: f64 = 16.0;
        const FLEE_RELEASE_DIST: f64 = 22.0;
        if !alive
            || self.in_closed_refuge
            || self.doorway_breakout.is_some()
            || self.pocket_holding_sealed()
            || self.dig_pocket_step == 7
            || self
                .inside_room_0_for_player_hold(stream, collisions, feet)
                .is_some()
        {
            if self.flee_owner_active {
                let reason = if self.in_closed_refuge {
                    "in_closed_refuge"
                } else {
                    "owner_yielded"
                };
                let handoff = if self.in_closed_refuge {
                    "refuge"
                } else {
                    "other"
                };
                self.events.push(json!({
                    "kind": "flee_owner_completed", "reason": reason,
                    "handoff": handoff, "position": feet,
                    "server_confirmed": player.inventory.ledger().pending_request_count() == 0,
                }));
            }
            self.flee_owner_active = false;
            self.flee_owner_goal = None;
            self.flee_owner_astar_since = None;
            self.clear_stale_flee_home_route();
            return false;
        }
        if !self.pocket_dig_allows_owner(feet, now) {
            self.flee_owner_active = false;
            self.flee_owner_goal = None;
            self.flee_owner_astar_since = None;
            self.clear_stale_flee_home_route();
            return false;
        }
        let active_flee = self
            .active_decision
            .as_ref()
            .filter(|active| active.choice == "flee")
            .cloned();
        let threat_pos = self.menu_state.threats.iter().min_by(|a, b| {
            a["distance"].as_f64().unwrap_or(f64::MAX)
                .total_cmp(&b["distance"].as_f64().unwrap_or(f64::MAX))
        }).and_then(|t| {
            let pos = t["position"].as_array()?;
            Some([
                pos.first()?.as_f64()? as f32,
                pos.get(1)?.as_f64()? as f32,
                pos.get(2)?.as_f64()? as f32,
            ])
        });
        let (threat_dist, threat_kind) = self.menu_state.threats.iter().min_by(|a, b| {
            a["distance"].as_f64().unwrap_or(f64::MAX)
                .total_cmp(&b["distance"].as_f64().unwrap_or(f64::MAX))
        }).map(|t| (
            t["distance"].as_f64().unwrap_or(f64::MAX),
            t["kind"].as_str().unwrap_or("").to_owned(),
        )).unwrap_or((f64::MAX, String::new()));
        let health = self.health_fraction.unwrap_or(1.);
        // Enter critical flee at the same 16 m (or exposed within 20 m)
        // boundary where tick_home_route preempts, then hold the active flee
        // through the 22 m release hysteresis band so the two owners do not
        // thrash across 16 m.
        let critical_enter = active_flee.is_none()
            && health <= 0.3
            && (threat_dist <= FLEE_ENTER_DIST || self.exposed_threat(stream, collisions, feet));
        let critical_hold = active_flee.is_none()
            && self.flee_owner_active
            && health <= 0.3;
        let critical_flee = critical_enter || critical_hold;
        // While the expedition is open, room 0 is abandoned. A critical
        // flee, and the completion that follows it when health or range
        // recovers, must never route there. It flees to a safe dry cell,
        // and digs cover where the player stands when no route exists.
        let expedition_open = self.expedition_room0_abandoned();
        let critical_no_home = critical_flee && expedition_open;
        let pocket_emergency = self
            .pocket_preempt_flee_until
            .is_some_and(|until| now < until)
            && threat_dist <= 16.;
        if active_flee.is_none() && !critical_flee && !pocket_emergency {
            if self.flee_owner_active {
                self.flee_owner_active = false;
                self.flee_owner_goal = None;
                self.flee_owner_astar_since = None;
                self.clear_stale_flee_home_route();
                let handoff = if !expedition_open
                    && (self.home_route_active
                        || self.respawn_cave_until.is_some()
                        || self
                            .active_decision
                            .as_ref()
                            .is_some_and(|a| a.choice == "go_home")
                        || self.dark
                        || self.dusk_near)
                {
                    "home_route"
                } else {
                    "idle"
                };
                self.events.push(json!({
                    "kind": "flee_owner_completed", "reason": "health_recovered",
                    "handoff": handoff, "position": feet, "threat_distance": threat_dist,
                    "server_confirmed": player.inventory.ledger().pending_request_count() == 0,
                }));
                if handoff == "home_route" {
                    if self.home_route_active {
                        self.home_route_interrupted_at = None;
                        self.home_route_reason = None;
                    }
                    self.events.push(json!({
                        "kind": "flee_owner_handoff", "reason": "health_recovered",
                        "to": "home_route", "position": feet,
                        "threat_distance": threat_dist,
                    }));
                }
            }
            self.flee_owner_blocked = None;
            return false;
        }
        // After a no_escape_path or cornered block with no model flee decision,
        // back off briefly so critical_flee does not re-start and re-block in
        // place while another owner can move or take cover.
        if active_flee.is_none()
            && !self.flee_owner_active
            && matches!(
                self.flee_owner_blocked.as_deref(),
                Some("no_escape_path" | "cornered")
            )
            && now.saturating_sub(self.flee_owner_started_at) < Duration::from_secs(3)
        {
            return false;
        }
        let started_at = active_flee
            .as_ref()
            .map_or(self.flee_owner_started_at, |a| a.started_at);
        let elapsed = if self.flee_owner_active || active_flee.is_some() {
            now.saturating_sub(started_at)
        } else {
            Duration::ZERO
        };
        let threat_kind = threat_kind.as_str();
        let ranged = is_ranged_hostile_kind(threat_kind);
        if critical_flee && now.saturating_sub(self.critical_health_log_at) >= Duration::from_secs(2) {
            self.critical_health_log_at = now;
            self.events.push(json!({
                "kind": "critical_health", "reason": "flee_owner_escape",
                "health": health, "position": feet,
                "cell": feet.map(|v| v.floor() as i32),
            }));
            tracing::info!(health, position = ?feet, "Critical health driving flee owner");
        }
        if !self.flee_owner_active {
            self.flee_owner_active = true;
            self.flee_owner_started_at = now;
            self.flee_owner_last_feet = Some(feet);
            self.flee_owner_progress_at = now;
            self.flee_owner_goal = None;
            self.flee_owner_astar_since = None;
            self.flee_owner_blocked = None;
            self.clear_wood_trip_for_choice("flee");
            self.events.push(json!({
                "kind": "flee_owner_started", "position": feet,
                "threat_distance": threat_dist, "threat": threat_kind,
                "critical_health": critical_flee,
                "expedition_open": expedition_open,
                "route": if critical_no_home { "safe_cell" } else { "standard" },
            }));
            tracing::info!(position = ?feet, threat_dist, "Flee owner started");
        }
        if self.player_in_water(stream, collisions, feet) {
            let hostile_near = threat_dist <= 24.0;
            if hostile_near
                && let Some(dry) = self.nearest_standable_dry_cell(stream, collisions, feet)
            {
                self.flee_owner_goal = Some((dry, false, now));
                self.pathfind.start_go_to(dry, 1.2, now);
                let _ = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Flee owner: leaving water for dry ground",
                );
                self.keep_goal_out_of_water(stream, collisions, feet, dry);
                self.events.push(json!({
                    "kind": "flee_water_dry_goal",
                    "goal": dry,
                    "position": feet,
                    "threat_distance": threat_dist,
                    "threat": threat_kind,
                }));
                self.pursue(
                    Objective::Escape,
                    "Flee owner: leaving water for the nearest dry cell",
                );
                return true;
            }
        }
        let anchor = *self.flee_owner_last_feet.get_or_insert(feet);
        let moved_from_anchor = (feet[0] - anchor[0]).hypot(feet[2] - anchor[2]);
        if moved_from_anchor >= 2.0 {
            self.flee_owner_last_feet = Some(feet);
            self.flee_owner_progress_at = now;
        }
        let stalled_for = now.saturating_sub(self.flee_owner_progress_at);
        if threat_dist > FLEE_RELEASE_DIST {
            self.flee_owner_active = false;
            self.flee_owner_goal = None;
            self.flee_owner_astar_since = None;
            self.clear_stale_flee_home_route();
            if let Some(mut done) = active_flee {
                done.succeeded = true;
                let record = self.decision_record(&done, "succeeded", None, player);
                self.menu_outcomes.push(record);
                self.active_decision = None;
            }
            let handoff = if !expedition_open
                && (self.home_route_active
                    || self.respawn_cave_until.is_some()
                    || self
                        .active_decision
                        .as_ref()
                        .is_some_and(|a| a.choice == "go_home")
                    || self.dark
                    || self.dusk_near)
            {
                "home_route"
            } else {
                "idle"
            };
            if handoff == "home_route" && self.home_route_active {
                self.home_route_interrupted_at = None;
                self.home_route_reason = None;
            }
            self.events.push(json!({
                "kind": "flee_owner_completed", "reason": "threat_out_of_range",
                "position": feet, "threat_distance": threat_dist,
                "release_distance": FLEE_RELEASE_DIST, "handoff": handoff,
                "server_confirmed": player.inventory.ledger().pending_request_count() == 0,
            }));
            if handoff == "home_route" {
                self.events.push(json!({
                    "kind": "flee_owner_handoff", "reason": "threat_out_of_range",
                    "to": "home_route", "position": feet,
                    "threat_distance": threat_dist,
                    "release_distance": FLEE_RELEASE_DIST,
                }));
            }
            tracing::info!(
                position = ?feet,
                threat_dist,
                release_distance = FLEE_RELEASE_DIST,
                handoff,
                "Flee owner completed"
            );
            return false;
        }
        // Block checks run on the flee owner's own clock. The brain
        // decision clock can be far older: on R119 a flee that started on
        // the dawn-exit tick blocked at once with an elapsed of 48.39 s,
        // because the model decision had started 48 s earlier while the
        // player was still inside the pocket. That age stays visible as
        // a diagnostic, and it no longer blocks a new owner by itself.
        let owner_elapsed = if self.flee_owner_active {
            now.saturating_sub(self.flee_owner_started_at)
        } else {
            Duration::ZERO
        };
        let blocked_reason = if stalled_for >= Duration::from_secs(10)
            || (owner_elapsed >= Duration::from_secs(20) && moved_from_anchor < 1.)
        {
            Some("cornered")
        } else if ranged
            && threat_dist <= 12.
            && self.hide.is_none()
            && !self.in_closed_refuge
            && self.route_blocked_hint
            && owner_elapsed >= Duration::from_secs(10)
        {
            Some("ranged_threat")
        } else if self.route_blocked_hint && owner_elapsed >= Duration::from_secs(12) {
            Some("no_escape_path")
        } else {
            None
        };
        if let Some(reason) = blocked_reason {
            let diagnostic = self.flee_blocked_diagnostic(stream, collisions, feet, threat_pos);
            self.events.push(json!({
                "kind": "flee_owner_blocked", "reason": reason,
                "position": feet, "threat_distance": threat_dist,
                "elapsed_seconds": owner_elapsed.as_secs_f64(),
                "diagnostic": true,
                "decision_elapsed_seconds": elapsed.as_secs_f64(),
                "owner_elapsed_seconds": owner_elapsed.as_secs_f64(),
                "threat_position": diagnostic["threat_position"],
                "threat_bearing_deg": diagnostic["threat_bearing_deg"],
                "threat_bearing": diagnostic["threat_bearing"],
                "diagnostic_candidates": diagnostic["candidates"],
                "committed_goal": self.flee_owner_goal.map(|(g, _, _)| g),
                "route_blocked_hint": self.route_blocked_hint,
                "stalled_seconds": stalled_for.as_secs_f32(),
                "moved_from_anchor": moved_from_anchor,
            }));
            tracing::info!(reason, position = ?feet, diagnostic = true, "Flee owner blocked");
            self.flee_owner_blocked = Some(reason.to_owned());
            self.flee_owner_started_at = now;
            self.flee_owner_active = false;
            self.flee_owner_goal = None;
            self.flee_owner_astar_since = None;
            self.clear_stale_flee_home_route();
            if let Some(active) = active_flee {
                let record = self.decision_record(&active, "failed", Some(reason.to_owned()), player);
                self.menu_outcomes.push(record);
                self.active_decision = None;
            }
            return false;
        }
        let nearby_threats: Vec<([f32; 3], bool)> = self
            .menu_state
            .threats
            .iter()
            .filter_map(|t| {
                let dist = t["distance"].as_f64().unwrap_or(f64::MAX);
                let kind = t["kind"].as_str().unwrap_or("");
                let is_ranged = is_ranged_hostile_kind(kind) || kind == "player";
                if dist > if is_ranged { 24.0 } else { 16.0 } {
                    return None;
                }
                let pos = t["position"].as_array()?;
                Some((
                    [
                        pos.first()?.as_f64()? as f32,
                        pos.get(1)?.as_f64()? as f32,
                        pos.get(2)?.as_f64()? as f32,
                    ],
                    is_ranged,
                ))
            })
            .collect();
        let home = self.home_center().or_else(|| self.home_entrance());
        let prefer_home = home.is_some_and(|h| {
            let to_home_x = h[0] - feet[0];
            let to_home_z = h[2] - feet[2];
            let home_len = to_home_x.hypot(to_home_z).max(0.01);
            let (hx, hz) = (to_home_x / home_len, to_home_z / home_len);
            let away_x = threat_pos.map_or(to_home_x, |p| feet[0] - p[0]);
            let away_z = threat_pos.map_or(to_home_z, |p| feet[2] - p[2]);
            let away_from_primary = to_home_x * away_x + to_home_z * away_z > 0.;
            let closes_on_ranged = nearby_threats.iter().any(|&(t, is_ranged)| {
                if !is_ranged {
                    return false;
                }
                let rx = t[0] - feet[0];
                let rz = t[2] - feet[2];
                let r_dist = rx.hypot(rz);
                if r_dist > 20.0 || r_dist < 0.01 {
                    return false;
                }
                (hx * rx + hz * rz) / r_dist > 0.25
            });
            away_from_primary && !closes_on_ranged
        });
        if prefer_home && !critical_no_home && !self.night_pocket_due(feet) {
            if let Some(h) = home.filter(|h| !self.home_route_reached(stream, feet, *h)) {
                self.home_route_active = true;
                self.home_route_goal = self.home_route_local_leg(feet, h);
                self.home_route_leg_started_at = now;
                self.home_route_progress_at = now;
                if self.tick_home_route(stream, collisions, player, feet, now, alive)
                    && self.home_route_interrupted_at.is_none()
                {
                    self.flee_owner_goal = None;
                    self.flee_owner_astar_since = None;
                    self.pursue(Objective::Escape, "Flee owner: taking the home path away from the threat");
                    return true;
                }
            }
        }
        let base = feet.map(|v| v.floor() as i32);
        let close_creeper = self.menu_state.threats.iter().any(|t| {
            t["kind"].as_str().is_some_and(|k| k.contains("creeper"))
                && t["distance"].as_f64().unwrap_or(f64::MAX) <= 6.
        });
        let flee_home_bias = if !critical_no_home && !close_creeper && !self.night_pocket_due(feet) {
            home.filter(|h| !self.home_route_reached(stream, feet, *h))
        } else {
            None
        };
        // Keep an active A* flee commitment steady instead of letting mid-jump
        // height jitter re-enter GoTo and reset the planner every tick.
        if let Some(since) = self.flee_owner_astar_since {
            if now.saturating_sub(since) < Duration::from_secs(4)
                && stalled_for < Duration::from_secs(4)
            {
                self.pathfind.start_flee(now);
                let flee_outcome = self.tick_pathfind_drive(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "Flee owner: moving away from the threat",
                );
                if let Some(dry) = self.nearest_standable_dry_cell(stream, collisions, feet) {
                    self.keep_goal_out_of_water(stream, collisions, feet, dry);
                }
                if matches!(
                    flee_outcome,
                    crate::play::observer::pathfind::SkillOutcome::Active
                ) && (self.goal.is_some() || self.mine.is_some())
                {
                    self.pursue(Objective::Escape, "Flee owner: moving away from the threat");
                    return true;
                }
            }
            self.flee_owner_astar_since = None;
        }
        // Hold a committed GoTo flee target across ticks so start_go_to stays a
        // no-op instead of wiping pathfind state and flipping direction every
        // jump. Re-probe once the commitment expires, the target is reached,
        // the player stalls, or a threat closes on the target.
        let keep_goal = self.flee_owner_goal.filter(|&(g, _, since)| {
            now.saturating_sub(since) < Duration::from_secs(4)
                && stalled_for < Duration::from_secs(4)
                && (feet[0] - g[0]).hypot(feet[2] - g[2]) > 2.0
                && threat_pos.is_none_or(|tp| (g[0] - tp[0]).hypot(g[2] - tp[2]) >= 4.0)
                && !nearby_threats.iter().any(|&(t, is_ranged)| {
                    if !is_ranged
                        || threat_pos
                            .is_some_and(|tp| (t[0] - tp[0]).hypot(t[2] - tp[2]) <= 0.5)
                    {
                        return false;
                    }
                    let t_start = (feet[0] - t[0]).hypot(feet[2] - t[2]);
                    let t_goal = (g[0] - t[0]).hypot(g[2] - t[2]);
                    t_goal < 20.0 && t_goal + 0.5 < t_start
                })
        });
        let committed = keep_goal.or_else(|| {
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            threat_pos
                .and_then(|p| {
                    probe_safe_flee_goal(feet, p, &nearby_threats, flee_home_bias, |sx, sz, from_y| {
                        crate::play::observer::navigation::standing(&world, sx, sz, from_y)
                            .map(|landed| landed[1])
                    })
                })
                .map(|(goal, flanking)| (goal, flanking, now))
        });
        let committed = committed.and_then(|(goal, flanking, since)| {
            if self.goal_cell_is_water(stream, collisions, goal) {
                self.nearest_standable_dry_cell(stream, collisions, feet)
                    .map(|dry| (dry, flanking, since))
            } else {
                Some((goal, flanking, since))
            }
        });
        self.flee_owner_goal = committed;
        if let Some((goal, flanking_home, _)) = committed {
            let flee_reason = if flanking_home {
                "Flee owner: flanking threat toward home"
            } else {
                "Flee owner: moving away from the threat"
            };
            self.pathfind.start_flee_to(goal, 1.5, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                flee_reason,
            );
            self.keep_goal_out_of_water(stream, collisions, feet, goal);
            if matches!(
                outcome,
                crate::play::observer::pathfind::SkillOutcome::Active
            ) && (self.goal.is_some() || self.mine.is_some())
            {
                self.pursue(Objective::Escape, flee_reason);
                return true;
            }
            self.flee_owner_goal = None;
        }
        // Fallback to A* flee search (which checks terrain drops and climbs)
        // without resetting pathfind on every tick or falling back to raw
        // straight-line steering over an unchecked drop.
        self.pathfind.start_flee(now);
        let flee_outcome = self.tick_pathfind_drive(
            stream,
            collisions,
            player,
            feet,
            now,
            "Flee owner: moving away from the threat",
        );
        if let Some(dry) = self.nearest_standable_dry_cell(stream, collisions, feet) {
            self.keep_goal_out_of_water(stream, collisions, feet, dry);
        }
        if matches!(
            flee_outcome,
            crate::play::observer::pathfind::SkillOutcome::Active
        ) && (self.goal.is_some() || self.mine.is_some())
        {
            self.flee_owner_astar_since = Some(now);
            self.pursue(Objective::Escape, "Flee owner: moving away from the threat");
            return true;
        }
        self.flee_owner_astar_since = None;
        // No safe surface flee route exists: hand over with a named reason to
        // an alternative owner (home route or dig-in cover) instead of
        // re-blocking in place.
        if !prefer_home && !critical_no_home && !self.night_pocket_due(feet) {
            if let Some(h) = home.filter(|h| !self.home_route_reached(stream, feet, *h)) {
                self.home_route_active = true;
                self.home_route_goal = self.home_route_local_leg(feet, h);
                self.home_route_leg_started_at = now;
                self.home_route_progress_at = now;
                if self.tick_home_route(stream, collisions, player, feet, now, alive)
                    && self.home_route_interrupted_at.is_none()
                {
                    self.events.push(json!({
                        "kind": "flee_owner_handoff", "reason": "no_escape_path",
                        "to": "home_route", "cell": base, "position": feet,
                        "threat_distance": threat_dist,
                    }));
                    tracing::info!(
                        to = "home_route",
                        cell = ?base,
                        threat_dist,
                        "Flee owner handed over after no_escape_path"
                    );
                    self.flee_owner_blocked = Some("no_escape_path".to_owned());
                    self.flee_owner_started_at = now;
                    self.flee_owner_active = false;
                    if let Some(active) = active_flee {
                        let record = self.decision_record(
                            &active,
                            "failed",
                            Some("no_escape_path_handoff_home".to_owned()),
                            player,
                        );
                        self.menu_outcomes.push(record);
                        self.active_decision = None;
                    }
                    self.pursue(
                        Objective::Escape,
                        "Flee blocked: handing over to home route",
                    );
                    return true;
                }
                self.clear_stale_flee_home_route();
            }
        }
        let close_creeper = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                && t["kind"].as_str().unwrap_or_default().contains("creeper")
        });
        if !close_creeper && self.dig_in(stream, collisions, player, feet, now, true, true, true) {
            self.events.push(json!({
                "kind": "flee_owner_handoff", "reason": "no_escape_path",
                "to": "dig_cover", "cell": base, "position": feet,
                "threat_distance": threat_dist,
            }));
            tracing::info!(
                to = "dig_cover",
                cell = ?base,
                threat_dist,
                "Flee owner handed over after no_escape_path"
            );
            self.flee_owner_blocked = Some("no_escape_path".to_owned());
            self.flee_owner_started_at = now;
            self.flee_owner_active = false;
            self.clear_stale_flee_home_route();
            if let Some(active) = active_flee {
                let record = self.decision_record(
                    &active,
                    "failed",
                    Some("no_escape_path_handoff_cover".to_owned()),
                    player,
                );
                self.menu_outcomes.push(record);
                self.active_decision = None;
            }
            self.pursue(Objective::Escape, "Flee blocked: digging cover");
            return true;
        }
        let diagnostic = self.flee_blocked_diagnostic(stream, collisions, feet, threat_pos);
        self.events.push(json!({
            "kind": "flee_owner_blocked", "reason": "no_escape_path",
            "cell": base, "position": feet, "threat_distance": threat_dist,
            "diagnostic": true,
            "decision_elapsed_seconds": elapsed.as_secs_f64(),
            "owner_elapsed_seconds": if self.flee_owner_active {
                now.saturating_sub(self.flee_owner_started_at).as_secs_f64()
            } else {
                0.0
            },
            "threat_position": diagnostic["threat_position"],
            "threat_bearing_deg": diagnostic["threat_bearing_deg"],
            "threat_bearing": diagnostic["threat_bearing"],
            "diagnostic_candidates": diagnostic["candidates"],
            "committed_goal": self.flee_owner_goal.map(|(g, _, _)| g),
            "route_blocked_hint": self.route_blocked_hint,
        }));
        self.flee_owner_blocked = Some("no_escape_path".to_owned());
        self.flee_owner_started_at = now;
        self.flee_owner_active = false;
        self.clear_stale_flee_home_route();
        if let Some(active) = active_flee {
            let record = self.decision_record(&active, "failed", Some("no_escape_path".to_owned()), player);
            self.menu_outcomes.push(record);
            self.active_decision = None;
        }
        false
    }

    /// At night or with a hostile near, no Explorer, mining or manual movement
    /// may run between brain picks. Hold safely and log idle_hold with reason.
    pub(super) fn tick_idle_hold(&mut self, feet: [f32; 3], now: Duration, alive: bool) -> bool {
        // While a home route is running, clearing the goal here resets
        // the doorway approach between brain picks (R104 night 2: the
        // idle hold flipped in 541 times at one hillside cell and kept
        // wiping the route the dusk return had just re-armed).
        if !alive
            || self.active_decision.is_some()
            || self.home_route_active
            || self.doorway_approach_under_way(now)
            || self.night_work_under_way(now)
            || self.night_pocket_due(feet)
            || self.survival.expedition.under_way()
        {
            return false;
        }
        let hostile_close = self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        });
        if !self.dark && !hostile_close {
            return false;
        }
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
        let reason = if hostile_close { "hostile_close_no_action" } else { "night_no_action" };
        if now.saturating_sub(self.idle_hold_log_at) >= Duration::from_secs(2) {
            self.idle_hold_log_at = now;
            self.events.push(json!({
                "kind": "idle_hold", "reason": reason, "position": feet,
            }));
            tracing::info!(reason, position = ?feet, "Holding safely between brain picks");
        }
        self.pursue(Objective::SecureShelter, "Holding safely between brain picks");
        self.note("Holding safely between brain picks");
        true
    }
}

impl Gear {
    /// A shaft hold must not leave a skeleton a clear shot. Cover an open
    /// head-height face with our own fill, or release the hold so the flee
    /// owner can break line of sight, and log the reason.
    fn shaft_hold_ranged_threat(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let arrow_damage = self.hurt_at.is_some_and(|at| now.saturating_sub(at) <= Duration::from_secs(4))
            && self.last_damage.as_ref().is_some_and(|(src, _)| {
                src.as_deref()
                    .is_some_and(|s| s.contains("arrow") || s.contains("Skeleton"))
            });
        let ranged = self.menu_state.threats.iter().filter_map(|t| {
            let dist = t["distance"].as_f64().unwrap_or(f64::MAX);
            let kind = t["kind"].as_str().unwrap_or_default();
            (dist <= 20. && (kind.contains("skeleton") || kind.contains("stray"))).then_some(dist)
        }).fold(f64::INFINITY, f64::min);
        let ranged = (ranged < f64::INFINITY).then_some(ranged);
        if !arrow_damage && ranged.is_none() {
            return false;
        }
        if now.saturating_sub(self.idle_hold_log_at) < Duration::from_secs(2) {
            return false;
        }
        self.idle_hold_log_at = now;
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let solid = |p: [i32; 3]| id(p).is_some_and(|b| super::terrain::natural_solid(b) || super::terrain::is_constructed(b));
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let cell = [base[0] + dx, base[1] + 1, base[2] + dz];
            let support = [cell[0], cell[1] - 1, cell[2]];
            let face = if dx > 0 { 4u8 } else if dx < 0 { 5u8 } else if dz > 0 { 2u8 } else { 3u8 };
            if id(cell) != Some("minecraft:air") || !solid(support) {
                continue;
            }
            let Some((slot, material)) = self.place_fill_inventory(player) else {
                break;
            };
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let aim = super::terrain::face_center(support, face);
            let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            if dist <= 0.01 || dist > f64::from(super::INTERACTION_DISTANCE) {
                continue;
            }
            if !world
                .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                .ok()
                .flatten()
                .is_some_and(|h| h.block_pos == support && h.face == face)
            {
                continue;
            }
            self.clear_pathfind_flags();
            super::close(player);
            super::equip(player, slot, stream.local_player_runtime_id());
            self.use_block = Some((support, true));
            self.use_face = Some(face);
            self.events.push(json!({
                "kind": "shaft_hold_ranged_threat", "reason": "covered_opening",
                "cell": cell, "block": material, "position": feet,
                "ranged_distance": ranged, "arrow_damage": arrow_damage,
            }));
            tracing::info!(cell = ?cell, %material, "Covering a shaft opening against a ranged mob");
            return true;
        }
        self.events.push(json!({
            "kind": "shaft_hold_ranged_threat", "reason": "line_of_sight_open_no_fill",
            "cell": base, "position": feet,
            "ranged_distance": ranged, "arrow_damage": arrow_damage,
        }));
        tracing::info!(position = ?feet, "Shaft hold has no fill to cover the opening");
        self.hide = None;
        self.hide_sealed = false;
        false
    }
}

impl Gear {
    /// Get out of a player-built stone-brick basin where every route search
    /// fails. Dig natural blocks first; break the fewest placed blocks only
    /// when they are the sole way out, logging every break before sending it.
    /// Ends on a server-confirmed exit position or a named blocker.
    pub(super) fn tick_basin_escape(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
    ) -> bool {
        if !alive {
            self.basin_escape_active = false;
            self.basin_escape_placed_breaks = 0;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        // Never treat an intentional shelter or pocket hold as a stuck basin:
        // R52 run-1798582375-f2be42a0 (seq=6842..8543) showed tick_basin_escape
        // firing every 22 s inside plugged room 0 and targeting our own house
        // walls ([-110,73,-81], [-108,74,-81]).
        let holding_home_overnight = (self.dark || self.dusk_near || self.after_dawn)
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == stream.current_dimension()
                    && (site.contains(feet)
                        || base == site.cell(1, 0, 0)
                        || base == site.cell(2, 0, 0))
            });
        let holding_home_player_attacker = self
            .inside_room_0_for_player_hold(stream, collisions, feet)
            .is_some();
        if self.pocket_busy()
            || self.in_closed_refuge
            || self.covered()
            || self.doorway_plug_active
            || holding_home_overnight
            || holding_home_player_attacker
        {
            self.basin_stuck_feet = Some(feet);
            self.basin_stuck_since = now;
            self.basin_escape_active = false;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            return false;
        }
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let own = self.own_structure_cells(stream.current_dimension());
        let near_surrounds = [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .flat_map(|(dx, dz)| {
                [0, 1, 2].map(|dy| [base[0] + dx, base[1] + dy, base[2] + dz])
            })
            .collect::<Vec<_>>();
        let constructed_walls = near_surrounds
            .iter()
            .filter(|p| id(**p).is_some_and(super::terrain::is_constructed) && !own.contains(*p))
            .count();
        if let Some(prev) = self.basin_stuck_feet {
            if (feet[0] - prev[0]).hypot(feet[2] - prev[2]) > 0.5
                || (feet[1] - prev[1]).abs() > 0.5
            {
                self.basin_stuck_feet = Some(feet);
                self.basin_stuck_since = now;
            }
        } else {
            self.basin_stuck_feet = Some(feet);
            self.basin_stuck_since = now;
        }
        if now.saturating_sub(self.basin_stuck_log_at) >= Duration::from_secs(2) {
            self.basin_stuck_log_at = now;
            self.events.push(json!({
                "kind": "basin_stuck_check", "position": feet, "cell": base,
                "constructed_walls": constructed_walls,
                "route_blocked_hint": self.route_blocked_hint,
                "stuck_seconds": now.saturating_sub(self.basin_stuck_since).as_secs_f64(),
                "mine": self.mine,
                "breaks": self.basin_escape_breaks,
            }));
            tracing::info!(
                position = ?feet, constructed_walls, route_blocked = self.route_blocked_hint,
                stuck_s = now.saturating_sub(self.basin_stuck_since).as_secs_f64(),
                mine = ?self.mine, "Basin stuck check"
            );
        }
        if !self.basin_escape_active {
            let stuck = now.saturating_sub(self.basin_stuck_since) >= Duration::from_secs(4);
            // A home route whose legs cycle without progress (tunnel leg
            // from stall, no movement for 12 s) is blocked in practice even
            // when the observer does not flag the route blocked; the basin
            // escape must engage for that stall too, not only for a flagged
            // route. It never engaged at the respawn basin on R39/R40.
            let leg_stalled = self.home_route_active
                && now.saturating_sub(self.home_route_progress_at) >= Duration::from_secs(12);
            // Owner-agnostic truth: no net displacement (basin_stuck_since
            // resets on any 0.5-block move) for 20 s while some movement
            // owner holds the tick means the player is stuck, whatever the
            // owner reports. The Gathering owner at the respawn basin
            // reported metres travelled from attempted plan steps while the
            // server position never changed, so neither the route-blocked
            // flag nor the home-route leg stall ever fired.
            let no_real_progress =
                now.saturating_sub(self.basin_stuck_since) >= Duration::from_secs(20);
            if !stuck || (!self.route_blocked_hint && !leg_stalled && !no_real_progress) {
                return false;
            }
            self.basin_escape_active = true;
            self.basin_stuck_since = now;
            self.basin_escape_started_at = now;
            self.basin_escape_breaks.clear();
            self.basin_escape_placed_breaks = 0;
            self.basin_escape_origin = Some(feet);
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            self.mine = None;
            self.mine_exact = false;
            self.goal = None;
            self.events.push(json!({
                "kind": "basin_escape_started", "cell": base, "position": feet,
                "constructed_walls": constructed_walls,
            }));
            tracing::info!(cell = ?base, constructed_walls, "Basin escape started");
        }
        let origin = self.basin_escape_origin.unwrap_or(feet);
        let exited = (feet[0] - origin[0]).hypot(feet[2] - origin[2]) >= 2.0
            || (feet[1] - origin[1]).abs() >= 2.0;
        if exited {
            self.events.push(json!({
                "kind": "escape_exit_confirmed", "cell": base, "position": feet,
                "breaks": self.basin_escape_breaks,
            }));
            tracing::info!(position = ?feet, "Basin escape confirmed at server position");
            self.basin_stuck_feet = Some(feet);
            self.basin_stuck_since = now;
            self.basin_escape_active = false;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            self.basin_escape_placed_breaks = 0;
            self.home_route_active = false;
            self.home_route_goal = None;
            self.home_route_interrupted_at = None;
            self.home_route_progress_at = now;
            self.route_blocked_hint = false;
            self.clear_pathfind_flags();
            return false;
        }
        let timed_out = now.saturating_sub(self.basin_escape_started_at) >= Duration::from_secs(25);
        // `gear.rs` clears `self.mine` at the start of every tick, so track the
        // active target in `self.basin_escape_target` and hold mining across
        // ticks until the server confirms clearance (`air` / water). Count a
        // placed break only on that server confirmation, never on selection.
        if let Some(target) = self.basin_escape_target {
            match id(target) {
                Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water") => {
                    self.basin_escape_target = None;
                    if std::mem::take(&mut self.basin_escape_target_placed) {
                        if !self.basin_escape_breaks.contains(&target) {
                            self.basin_escape_breaks.push(target);
                        }
                        self.basin_escape_placed_breaks += 1;
                        self.events.push(json!({
                            "kind": "escape_break_confirmed",
                            "cell": target,
                            "position": feet,
                            "breaks": self.basin_escape_breaks,
                            "placed_breaks": self.basin_escape_placed_breaks,
                        }));
                        tracing::info!(
                            cell = ?target,
                            placed_breaks = self.basin_escape_placed_breaks,
                            "Basin escape break confirmed by server"
                        );
                    }
                }
                Some(_) if !timed_out => {
                    self.clear_pathfind_flags();
                    super::close(player);
                    super::select_tool(player, "_pickaxe");
                    self.goal = None;
                    self.mine = Some(target);
                    self.mine_exact = true;
                    self.pursue(Objective::Escape, "Digging out of the player-built basin");
                    return true;
                }
                _ => {
                    self.basin_escape_target = None;
                    self.basin_escape_target_placed = false;
                }
            }
        }
        let home = self.home_center().or_else(|| self.home_entrance());
        let toward = home.map_or([1, 0], |h| {
            let dx = h[0] - feet[0];
            let dz = h[2] - feet[2];
            if dx.abs() >= dz.abs() {
                [dx.signum() as i32, 0]
            } else {
                [0, dz.signum() as i32]
            }
        });
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let current_dist = (feet[0] - origin[0]).hypot(feet[2] - origin[2]);
        let mut walk_step: Option<([f32; 3], f32)> = None;
        for [dx, dz] in [toward, [1, 0], [-1, 0], [0, 1], [0, -1]] {
            if dx == 0 && dz == 0 {
                continue;
            }
            let nx = (base[0] + dx) as f32 + 0.5;
            let nz = (base[2] + dz) as f32 + 0.5;
            let Some(next) = crate::play::observer::navigation::standing(&world, nx, nz, feet[1])
            else {
                continue;
            };
            if crate::play::observer::navigation::passage(&world, feet, next).is_none() {
                continue;
            }
            let dist = (next[0] - origin[0]).hypot(next[2] - origin[2]);
            if dist > current_dist + 0.25 && walk_step.is_none_or(|(_, best)| dist > best) {
                walk_step = Some((next, dist));
            }
        }
        if walk_step.is_none() {
            let origin_cell = origin.map(|v| v.floor() as i32);
            let center = [base[0] as f32 + 0.5, feet[1], base[2] as f32 + 0.5];
            if base != origin_cell && (feet[0] - center[0]).hypot(feet[2] - center[2]) > 0.25 {
                walk_step = Some((center, current_dist));
            }
        }
        if let Some((next, _)) = walk_step {
            if !timed_out {
                self.clear_pathfind_flags();
                self.basin_escape_target = None;
                self.basin_escape_target_placed = false;
                self.mine = None;
                self.mine_exact = false;
                self.goal = Some(next);
                self.pursue(Objective::Escape, "Stepping out of the player-built basin");
                return true;
            }
        }
        if timed_out || self.basin_escape_breaks.len() >= BASIN_ESCAPE_ROUND_LIMIT {
            let reason = if self.basin_escape_breaks.len() >= BASIN_ESCAPE_ROUND_LIMIT {
                "break_limit_3"
            } else if timed_out && !self.basin_escape_breaks.is_empty() {
                "stale_world_no_progress"
            } else if constructed_walls > 0 {
                "placed_build_protected"
            } else {
                "basin_no_natural_exit"
            };
            self.events.push(json!({
                "kind": "escape_blocked", "reason": reason, "cell": base,
                "position": feet, "breaks": self.basin_escape_breaks,
            }));
            tracing::info!(reason, cell = ?base, "Basin escape blocked");
            // Still stuck in the same pit with the route blocked: keep the
            // escape as the one owner with a fresh break budget instead of
            // deactivating into flee/home owners that fail the same way
            // (flee no_escape_path thrash, then a Drowned kill at the pit
            // bottom). A new origin lets the next breaks staircase out.
            if self.route_blocked_hint {
                self.events.push(json!({
                    "kind": "escape_blocked_retry", "reason": reason, "cell": base,
                    "position": feet,
                }));
                self.basin_escape_breaks.clear();
                self.basin_escape_started_at = now;
                self.basin_escape_origin = Some(feet);
                self.basin_escape_target = None;
                self.basin_escape_target_placed = false;
                self.mine = None;
                self.mine_exact = false;
                return true;
            }
            self.basin_escape_active = false;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            return false;
        }
        let mut ordered = vec![
            [base[0] + toward[0], base[1], base[2] + toward[1]],
            [base[0] + toward[0], base[1] + 1, base[2] + toward[1]],
            [base[0], base[1] + 2, base[2]],
            [base[0] + 1, base[1], base[2]],
            [base[0] - 1, base[1], base[2]],
            [base[0], base[1], base[2] + 1],
            [base[0], base[1], base[2] - 1],
        ];
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for dy in [0, 1] {
                let p = [base[0] + dx, base[1] + dy, base[2] + dz];
                if !ordered.contains(&p) {
                    ordered.push(p);
                }
            }
        }
        let refuge_shell = self.refuge_shell(stream.current_dimension());
        let mut natural = None;
        let mut placed = None;
        for &cell in &ordered {
            let Some(block) = id(cell) else { continue };
            if block == "minecraft:air" || block == "minecraft:water" || block == "minecraft:flowing_water" {
                continue;
            }
            if refuge_shell.contains(&cell)
                || !super::terrain::natural_solid(block)
                || super::terrain::first_constructed(stream, collisions, cell, &own).is_some()
            {
                continue;
            }
            natural = Some((cell, block));
            break;
        }
        if natural.is_none() {
            for &cell in &ordered {
                let Some(block) = id(cell) else { continue };
                if refuge_shell.contains(&cell)
                    || !super::terrain::is_constructed(block)
                    || own.contains(&cell)
                    || is_protected_container(block)
                    || self.basin_escape_breaks.contains(&cell)
                {
                    continue;
                }
                placed = Some((cell, block));
                break;
            }
        }
        // Placed blocks have a hard per-episode cap (the owner's builds
        // rule): natural blocks keep the renewable retry budget, but once
        // 6 placed blocks are confirmed broken in one stuck episode the
        // escape stops breaking and names the blocker instead.
        let placed_capped =
            placed.is_some() && self.basin_escape_placed_breaks >= BASIN_ESCAPE_PLACED_CAP;
        let chosen = if placed_capped { natural } else { natural.or(placed) };
        let Some((cell, block)) = chosen else {
            let reason = if placed_capped {
                "placed_break_cap_6"
            } else {
                "no_breakable_wall"
            };
            self.events.push(json!({
                "kind": "escape_blocked", "reason": reason,
                "cell": base, "position": feet,
                "placed_breaks": self.basin_escape_placed_breaks,
            }));
            tracing::info!(reason, cell = ?base, "Basin escape blocked");
            self.basin_escape_active = false;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            return false;
        };
        let natural = natural.is_some();
        if !natural && self.basin_escape_breaks.len() >= BASIN_ESCAPE_ROUND_LIMIT {
            self.events.push(json!({
                "kind": "escape_blocked", "reason": "break_limit_3",
                "cell": cell, "position": feet, "breaks": self.basin_escape_breaks,
            }));
            self.basin_escape_active = false;
            self.basin_escape_target = None;
            self.basin_escape_target_placed = false;
            return false;
        }
        self.clear_pathfind_flags();
        super::close(player);
        super::select_tool(player, "_pickaxe");
        self.goal = None;
        self.mine = Some(cell);
        self.mine_exact = true;
        if self.basin_escape_target != Some(cell) {
            self.basin_escape_target = Some(cell);
            self.basin_escape_target_placed = !natural;
            self.events.push(json!({
                "kind": if natural { "escape_dig_natural" } else { "escape_break" },
                "cell": cell, "block": block, "position": feet,
                "breaks": self.basin_escape_breaks,
                "placed_breaks": self.basin_escape_placed_breaks,
            }));
            tracing::info!(cell = ?cell, %block, natural, placed_breaks = self.basin_escape_placed_breaks, "Basin escape break sent");
        }
        self.pursue(Objective::Escape, "Digging out of the player-built basin");
        true
    }
    /// Choose a safe back- or side-wall breakout path out of our own room 0
    /// during a full-daylight unarmed doorway siege. Searches reachable room
    /// cells (allowing at most one soft ceiling clearance over an interior
    /// step such as a crafting table), requires a 1-block-thick breakable wall
    /// into open air with <= 3 block drop, no creeper within 8 m, and >= 4.5 m
    /// clearance from all hostiles, preferring soft-only walls and blocked
    /// ranged line of sight.
    fn plan_siege_breakout(
        &self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<super::DoorwayBreakout> {
        let site = self.shelter.as_ref()?;
        if site.dimension != stream.current_dimension() || self.home_adopted_now() {
            return None;
        }
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let solid = |p: [i32; 3]| {
            let bid = id(p);
            bid.is_some() && !breakout_standable_open(bid) && !breakout_is_fluid(bid)
        };
        let standable = |p: [i32; 3]| {
            solid([p[0], p[1] - 1, p[2]])
                && breakout_standable_open(id(p))
                && breakout_standable_open(id([p[0], p[1] + 1, p[2]]))
                && !breakout_is_fluid(id(p))
                && !breakout_is_fluid(id([p[0], p[1] + 1, p[2]]))
        };
        let mut own = self.own_structure_cells(stream.current_dimension());
        own.extend(site.shell_cells());
        own.sort_unstable();
        own.dedup();
        let breakable_own_or_natural = |p: [i32; 3]| {
            !breakout_is_fluid(id(p))
                && super::terrain::first_constructed(stream, collisions, p, &own).is_none()
                && (breakout_soft_block(id(p)) || breakout_hard_block(id(p)))
        };
        let mouth = site.mouth;
        let approach = site.cell(-1, 0, 0);
        let mut room: std::collections::HashSet<[i32; 3]> = site.cavity.iter().copied().collect();
        for d in 0..=super::shelter::ROOM_DEPTH {
            for h in 0..2 {
                room.insert(site.cell(d, h, 0));
            }
        }
        let has_pickaxe = super::count(player, |b| b.ends_with("_pickaxe")) > 0;
        let start = feet.map(|v| v.floor() as i32);
        let mut best_pre: std::collections::HashMap<[i32; 3], Option<[i32; 3]>> =
            std::collections::HashMap::new();
        let mut queue = std::collections::VecDeque::new();
        best_pre.insert(start, None);
        queue.push_back((start, None));
        while let Some((cur, pre)) = queue.pop_front() {
            for [dx, dz] in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                let (nx, nz) = (cur[0] + dx, cur[2] + dz);
                for ny in [cur[1], cur[1] - 1] {
                    let next = [nx, ny, nz];
                    if room.contains(&next) && standable(next) && !best_pre.contains_key(&next) {
                        best_pre.insert(next, pre);
                        queue.push_back((next, pre));
                    }
                }
                let step_up = [nx, cur[1] + 1, nz];
                if room.contains(&step_up) && standable(step_up) && !best_pre.contains_key(&step_up)
                {
                    let head = [cur[0], cur[1] + 2, cur[2]];
                    if breakout_standable_open(id(head)) {
                        best_pre.insert(step_up, pre);
                        queue.push_back((step_up, pre));
                    } else if pre.is_none()
                        && (breakout_soft_block(id(head))
                            || (has_pickaxe
                                && id(head) == Some("minecraft:cobblestone")
                                && own.binary_search(&head).is_ok()))
                        && super::terrain::first_constructed(stream, collisions, head, &own)
                            .is_none()
                    {
                        best_pre.insert(step_up, Some(head));
                        queue.push_back((step_up, Some(head)));
                    }
                }
            }
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let threats: Vec<(&str, [f64; 3])> = self
            .menu_state
            .threats
            .iter()
            .filter_map(|t| {
                let kind = t["kind"].as_str()?;
                let pos = t["position"].as_array()?;
                Some((
                    kind,
                    [
                        pos.first()?.as_f64()?,
                        pos.get(1)?.as_f64()?,
                        pos.get(2)?.as_f64()?,
                    ],
                ))
            })
            .collect();
        let mut best: Option<((u8, u8, u8, i32), super::DoorwayBreakout)> = None;
        for (inside_cell, pre_break) in best_pre {
            if inside_cell[1] != mouth[1] {
                continue;
            }
            for [dx, dz] in [[1, 0], [-1, 0], [0, 1], [0, -1]] {
                let wall_lo = [inside_cell[0] + dx, inside_cell[1], inside_cell[2] + dz];
                let wall_hi = [wall_lo[0], wall_lo[1] + 1, wall_lo[2]];
                let out_lo = [wall_lo[0] + dx, wall_lo[1], wall_lo[2] + dz];
                let out_hi = [out_lo[0], out_lo[1] + 1, out_lo[2]];
                if wall_lo == mouth
                    || wall_lo == approach
                    || out_lo == approach
                    || room.contains(&wall_lo)
                    || room.contains(&out_lo)
                {
                    continue;
                }
                let mut hard_blocks = 0u8;
                let mut wall_ok = true;
                for wc in [wall_lo, wall_hi] {
                    if breakout_standable_open(id(wc)) {
                        continue;
                    }
                    if !breakable_own_or_natural(wc) {
                        wall_ok = false;
                        break;
                    }
                    if breakout_hard_block(id(wc)) {
                        hard_blocks = hard_blocks.saturating_add(1);
                    }
                }
                if !wall_ok || (hard_blocks > 0 && !has_pickaxe && hard_blocks > 1) {
                    continue;
                }
                if !breakout_standable_open(id(out_lo))
                    || !breakout_standable_open(id(out_hi))
                    || breakout_is_fluid(id(out_lo))
                    || breakout_is_fluid(id(out_hi))
                {
                    continue;
                }
                let Some(y_land) = (0..=3).find_map(|down| {
                    let y = inside_cell[1] - down;
                    let floor_ok = solid([out_lo[0], y - 1, out_lo[2]]);
                    let shaft_ok = (y..=(inside_cell[1] + 1)).all(|ky| {
                        let c = [out_lo[0], ky, out_lo[2]];
                        breakout_standable_open(id(c)) && !breakout_is_fluid(id(c))
                    });
                    (floor_ok && shaft_ok).then_some(y)
                }) else {
                    continue;
                };
                // Confirm exterior landing is not a 1x1 sealed pit.
                let has_exterior_outlet = [[1, 0], [-1, 0], [0, 1], [0, -1]].into_iter().any(
                    |[ox, oz]| {
                        let nx = out_lo[0] + ox;
                        let nz = out_lo[2] + oz;
                        if [nx, inside_cell[1], nz] == wall_lo {
                            return false;
                        }
                        (-1..=1).any(|dy| standable([nx, y_land + dy, nz]))
                    },
                );
                if !has_exterior_outlet {
                    continue;
                }
                let exit_outside = [
                    out_lo[0] as f32 + 0.5,
                    y_land as f32,
                    out_lo[2] as f32 + 0.5,
                ];
                let mut creeper_too_close = false;
                let mut min_threat = f64::MAX;
                let mut ranged_los = false;
                let exit_eye = sim::Vec3::new(
                    f64::from(exit_outside[0]),
                    f64::from(exit_outside[1]) + 1.4,
                    f64::from(exit_outside[2]),
                );
                for &(kind, tp) in &threats {
                    let dist = (f64::from(exit_outside[0]) - tp[0])
                        .hypot(f64::from(exit_outside[2]) - tp[2]);
                    if kind.contains("creeper") && dist <= 8. {
                        creeper_too_close = true;
                        break;
                    }
                    if dist < min_threat {
                        min_threat = dist;
                    }
                    let is_ranged = kind.contains("skeleton")
                        || kind.contains("stray")
                        || kind.contains("pillager")
                        || kind.contains("witch");
                    if is_ranged && dist <= 12. {
                        let mob_eye = sim::Vec3::new(tp[0], tp[1] + 1.5, tp[2]);
                        let delta = exit_eye - mob_eye;
                        let d3 = delta.length_squared().sqrt();
                        if d3 <= 0.5
                            || world
                                .block_interaction_ray_current(mob_eye, delta * (1. / d3), d3)
                                .ok()
                                .flatten()
                                .is_none()
                        {
                            ranged_los = true;
                        }
                    }
                }
                if creeper_too_close || min_threat < 4.5 {
                    continue;
                }
                let key = (
                    hard_blocks,
                    u8::from(ranged_los),
                    u8::from(pre_break.is_some()),
                    -((min_threat.min(100.) * 100.) as i32),
                );
                if best.as_ref().is_none_or(|(best_key, _)| key < *best_key) {
                    best = Some((
                        key,
                        super::DoorwayBreakout {
                            pre_break,
                            stand_inside: inside_cell,
                            wall_lo,
                            wall_hi,
                            exit_outside,
                            started_at: now,
                            break_sent_at: now,
                            last_logged_cell: None,
                            resealing: false,
                        },
                    ));
                }
            }
        }
        best.map(|(_, plan)| plan)
    }

    /// True when any live threat in `menu_state.threats` occupies an interior
    /// cell of room 0 (cavity plus corridor depths `1..=ROOM_DEPTH`, excluding
    /// the door `mouth` and `head`).
    fn room_0_has_hostile(&self, mouth: [i32; 3], head: [i32; 3]) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let mut room_cells: std::collections::HashSet<[i32; 3]> =
            site.cavity.iter().copied().collect();
        for d in 1..=super::shelter::ROOM_DEPTH {
            for h in 0..2 {
                room_cells.insert(site.cell(d, h, 0));
            }
        }
        room_cells.remove(&mouth);
        room_cells.remove(&head);
        self.menu_state.threats.iter().any(|t| {
            let Some(pos) = t["position"].as_array() else {
                return false;
            };
            let (Some(mx), Some(my), Some(mz)) = (
                pos.first().and_then(|v| v.as_f64()),
                pos.get(1).and_then(|v| v.as_f64()),
                pos.get(2).and_then(|v| v.as_f64()),
            ) else {
                return false;
            };
            let mob_cell = [mx.floor() as i32, my.floor() as i32, mz.floor() as i32];
            room_cells.contains(&mob_cell)
                || room_cells.contains(&[mob_cell[0], mob_cell[1] + 1, mob_cell[2]])
        })
    }

    /// Reseal any cell already opened by an aborted doorway breakout before
    /// returning to a closed-room hold so an abort never leaves a hole in the
    /// shell. Bounded to 10 s and requires carried fill.
    fn tick_breakout_reseal(
        &mut self,
        stream: &WorldStream,
        collisions: &Blocks,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        mouth: [i32; 3],
        mut bo: super::DoorwayBreakout,
    ) -> bool {
        let id = |p: [i32; 3]| super::terrain::identifier(stream, collisions, p);
        let open_cell = |p: [i32; 3]| breakout_standable_open(id(p));
        let solid_support = |p: [i32; 3]| {
            let bid = id(p);
            bid.is_some() && !breakout_standable_open(bid) && !breakout_is_fluid(bid)
        };
        let next_open: Option<([i32; 3], [f32; 3])> = if open_cell(bo.wall_lo) {
            Some((
                bo.wall_lo,
                [
                    bo.stand_inside[0] as f32 + 0.5,
                    bo.stand_inside[1] as f32,
                    bo.stand_inside[2] as f32 + 0.5,
                ],
            ))
        } else if open_cell(bo.wall_hi) {
            Some((
                bo.wall_hi,
                [
                    bo.stand_inside[0] as f32 + 0.5,
                    bo.stand_inside[1] as f32,
                    bo.stand_inside[2] as f32 + 0.5,
                ],
            ))
        } else if let Some(pb) = bo.pre_break.filter(|&c| open_cell(c)) {
            Some((
                pb,
                [
                    pb[0] as f32 + 0.5,
                    (pb[1] - 2).max(mouth[1]) as f32,
                    pb[2] as f32 + 0.5,
                ],
            ))
        } else {
            None
        };
        let Some((open_target, stand_pos)) = next_open else {
            self.events.push(json!({
                "kind": "home_door_breakout_resealed",
                "mouth": mouth,
                "pre_break": bo.pre_break,
                "wall_lo": bo.wall_lo,
                "wall_hi": bo.wall_hi,
                "position": feet,
            }));
            tracing::info!(mouth = ?mouth, position = ?feet, "Aborted breakout cells resealed");
            eprintln!("Home doorway breakout resealed mouth={mouth:?} pos={feet:?}");
            self.doorway_breakout = None;
            self.doorway_plug_active = false;
            self.doorway_hold_since = Some(now);
            self.use_block = None;
            self.use_face = None;
            self.mine = None;
            self.mine_exact = false;
            self.goal = None;
            self.clear_pathfind_flags();
            return true;
        };
        let fail_reason = if now.saturating_sub(bo.started_at) >= Duration::from_secs(10) {
            Some("timeout_10s")
        } else if self.place_fill_inventory(player).is_none() {
            Some("no_fill")
        } else {
            None
        };
        if let Some(reason) = fail_reason {
            self.events.push(json!({
                "kind": "home_door_breakout_reseal_failed",
                "reason": reason,
                "cell": open_target,
                "mouth": mouth,
                "position": feet,
            }));
            tracing::info!(reason, cell = ?open_target, mouth = ?mouth, "Breakout reseal failed");
            eprintln!(
                "Home doorway breakout reseal failed reason={reason} cell={open_target:?} mouth={mouth:?}"
            );
            self.doorway_breakout = None;
            self.doorway_plug_active = false;
            self.doorway_hold_since = Some(now);
            self.shell_repair_after = now;
            self.use_block = None;
            self.use_face = None;
            self.mine = None;
            self.mine_exact = false;
            self.goal = None;
            self.clear_pathfind_flags();
            return false;
        }
        let Some((slot, material)) = self.place_fill_inventory(player) else {
            return false;
        };
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        let eye = sim::Vec3::new(feet[0].into(), f64::from(feet[1]) + 1.62, feet[2].into());
        let support_face = [
            ([0, 0, 1], 2u8),
            ([0, 0, -1], 3u8),
            ([1, 0, 0], 4u8),
            ([-1, 0, 0], 5u8),
            ([0, -1, 0], 1u8),
            ([0, 1, 0], 0u8),
        ]
        .into_iter()
        .find_map(|([dx, dy, dz], face)| {
            let support = [open_target[0] + dx, open_target[1] + dy, open_target[2] + dz];
            if !solid_support(support) {
                return None;
            }
            let aim = super::terrain::face_center(support, face);
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            (dist > 0.01
                && dist <= f64::from(super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|h| h.block_pos == support && h.face == face))
            .then_some((support, face))
        });
        let Some((support, face)) = support_face else {
            self.mine = None;
            self.mine_exact = false;
            self.use_block = None;
            self.use_face = None;
            self.pathfind.start_go_to(stand_pos, 0.7, now);
            let outcome = self.tick_pathfind_drive(
                stream,
                collisions,
                player,
                feet,
                now,
                "Moving to reseal aborted breakout cell",
            );
            if matches!(
                outcome,
                crate::play::observer::pathfind::SkillOutcome::Failed { .. }
            ) || (self.goal.is_none() && self.mine.is_none())
            {
                self.clear_pathfind_flags();
                self.pathfind_close = true;
                self.goal = Some(stand_pos);
            }
            self.doorway_breakout = Some(bo);
            self.doorway_plug_active = true;
            self.pursue(
                Objective::SecureShelter,
                "Moving to reseal aborted breakout cell",
            );
            return true;
        };
        self.clear_pathfind_flags();
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        super::close(player);
        if !super::equip(player, slot, stream.local_player_runtime_id()) {
            self.doorway_breakout = Some(bo);
            self.doorway_plug_active = true;
            self.pursue(
                Objective::SecureShelter,
                "Equipping fill to reseal aborted breakout cell",
            );
            return true;
        }
        if now >= self.next_action {
            self.use_block = Some((support, true));
            self.use_face = Some(face);
        }
        if bo.last_logged_cell != Some(open_target) {
            bo.last_logged_cell = Some(open_target);
            self.events.push(json!({
                "kind": "home_door_breakout_reseal",
                "cell": open_target,
                "support": support,
                "face": face,
                "material": material,
                "mouth": mouth,
                "position": feet,
            }));
            tracing::info!(
                cell = ?open_target,
                support = ?support,
                face,
                %material,
                mouth = ?mouth,
                "Resealing aborted breakout cell"
            );
            eprintln!(
                "Home doorway breakout reseal cell={open_target:?} support={support:?} face={face} mat={material}"
            );
        }
        self.doorway_breakout = Some(bo);
        self.doorway_plug_active = true;
        self.pursue(Objective::SecureShelter, "Resealing aborted breakout cell");
        true
    }
}

fn breakout_standable_open(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:air"
                | "minecraft:cave_air"
                | "minecraft:short_grass"
                | "minecraft:tallgrass"
                | "minecraft:tall_grass"
                | "minecraft:fern"
                | "minecraft:large_fern"
                | "minecraft:deadbush"
                | "minecraft:snow_layer"
                | "minecraft:leaf_litter"
                | "minecraft:dandelion"
                | "minecraft:poppy"
                | "minecraft:torch"
                | "minecraft:wall_torch"
        )
    )
}

fn breakout_is_fluid(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:water"
                | "minecraft:flowing_water"
                | "minecraft:lava"
                | "minecraft:flowing_lava"
        )
    )
}

fn breakout_soft_block(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:dirt"
                | "minecraft:grass_block"
                | "minecraft:coarse_dirt"
                | "minecraft:rooted_dirt"
                | "minecraft:podzol"
                | "minecraft:mud"
                | "minecraft:mycelium"
                | "minecraft:sand"
                | "minecraft:red_sand"
                | "minecraft:gravel"
                | "minecraft:clay"
                | "minecraft:snow"
        )
    )
}

fn breakout_hard_block(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:stone"
                | "minecraft:cobblestone"
                | "minecraft:deepslate"
                | "minecraft:cobbled_deepslate"
                | "minecraft:granite"
                | "minecraft:diorite"
                | "minecraft:andesite"
                | "minecraft:tuff"
                | "minecraft:sandstone"
                | "minecraft:terracotta"
        )
    )
}

/// Returns true for ranged hostile mob kinds that attack from a distance.
fn is_ranged_hostile_kind(kind: &str) -> bool {
    kind.contains("skeleton")
        || kind.contains("stray")
        || kind.contains("pillager")
        || kind.contains("witch")
}

/// Walk candidate flee rays away from `threat_pos` one block at a time,
/// tracking the real terrain height at each intermediate cell via `stand_at`.
/// Stops any ray before an unchecked drop or impassable wall. When `home` is
/// set, scores every safe monotonic ray (`|angle| <= 90 deg`, which strictly
/// increases distance to `threat_pos` at every step) so a threat standing
/// between the player and home is flanked toward home rather than driving the
/// player straight away from it, while refusing headings that close on any
/// secondary melee threat (within 4.5 m) or secondary ranged hostile (within
/// 20 m).
fn probe_safe_flee_goal(
    feet: [f32; 3],
    threat_pos: [f32; 3],
    nearby_threats: &[([f32; 3], bool)],
    home: Option<[f32; 3]>,
    mut stand_at: impl FnMut(f32, f32, f32) -> Option<f32>,
) -> Option<([f32; 3], bool)> {
    let dx = feet[0] - threat_pos[0];
    let dz = feet[2] - threat_pos[2];
    let len = dx.hypot(dz).max(0.01);
    let (ux, uz) = (dx / len, dz / len);
    let start_dist = (feet[0] - threat_pos[0]).hypot(feet[2] - threat_pos[2]);
    let start_home_dist = home.map(|h| (feet[0] - h[0]).hypot(feet[2] - h[2]));
    let mut best_home: Option<(f32, [f32; 3], bool)> = None;
    let mut first_primary_clear: Option<[f32; 3]> = None;
    let mut first_primary: Option<[f32; 3]> = None;
    let mut fallback: Option<(u32, f32, [f32; 3])> = None;
    for angle in [
        0.0_f32, 0.524, -0.524, 1.047, -1.047, 1.571, -1.571, 2.094, -2.094,
    ] {
        let (sin_a, cos_a) = angle.sin_cos();
        let dir_x = ux * cos_a - uz * sin_a;
        let dir_z = ux * sin_a + uz * cos_a;
        let mut cur_y = feet[1];
        let mut furthest: Option<(u32, f32, [f32; 3])> = None;
        let mut furthest_clear: Option<(u32, f32, [f32; 3])> = None;
        let mut secondary_clear = true;
        for step in 1u32..=16 {
            let sx = feet[0] + dir_x * step as f32;
            let sz = feet[2] + dir_z * step as f32;
            let Some(next_y) = stand_at(sx, sz, cur_y) else {
                break;
            };
            cur_y = next_y;
            if secondary_clear {
                for &(t, is_ranged) in nearby_threats {
                    if (t[0] - threat_pos[0]).hypot(t[2] - threat_pos[2]) <= 0.5 {
                        continue;
                    }
                    let t_start = (feet[0] - t[0]).hypot(feet[2] - t[2]);
                    let t_now = (sx - t[0]).hypot(sz - t[2]);
                    let closes_melee = !is_ranged && t_now < 4.5 && t_now + 0.25 < t_start;
                    let closes_ranged = is_ranged && t_now < 20.0 && t_now + 0.5 < t_start;
                    if closes_melee || closes_ranged {
                        secondary_clear = false;
                        break;
                    }
                }
            }
            if step >= 3 {
                let end_dist = (sx - threat_pos[0]).hypot(sz - threat_pos[2]);
                let gain = end_dist - start_dist;
                if gain >= 0.5 || (angle.abs() >= 1.5 && gain >= -0.5) {
                    furthest = Some((step, gain, [sx, cur_y, sz]));
                    if secondary_clear {
                        furthest_clear = Some((step, gain, [sx, cur_y, sz]));
                    }
                }
            }
        }
        if let Some((steps, gain, goal)) = furthest_clear
            && steps >= 6
            && gain >= 2.0
        {
            if let (Some(h), Some(home_d0)) = (home, start_home_dist)
                && angle.abs() <= 1.58
            {
                let home_d1 = (goal[0] - h[0]).hypot(goal[2] - h[2]);
                let home_delta = home_d0 - home_d1;
                let score = gain * 0.5 + home_delta * 1.5;
                let flanking = angle.abs() > 0.1 && home_delta > 0.0;
                if best_home.is_none_or(|(best_score, _, _)| score > best_score) {
                    best_home = Some((score, goal, flanking));
                }
            }
            first_primary_clear.get_or_insert(goal);
        }
        if let Some((steps, gain, goal)) = furthest {
            if steps >= 6 && gain >= 2.0 {
                first_primary.get_or_insert(goal);
            }
            if fallback.is_none_or(|(best_steps, best_gain, _)| {
                steps > best_steps || (steps == best_steps && gain > best_gain)
            }) {
                fallback = Some((steps, gain, goal));
            }
        }
    }
    if let Some((_, goal, flanking)) = best_home {
        return Some((goal, flanking));
    }
    if let Some(goal) = first_primary_clear {
        return Some((goal, false));
    }
    if let Some(goal) = first_primary {
        return Some((goal, false));
    }
    fallback.map(|(_, _, goal)| (goal, false))
}
