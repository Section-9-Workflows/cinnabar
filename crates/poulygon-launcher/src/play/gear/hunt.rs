//! Hunting wild animals for wool and meat, foraging natural food, and eating.
//!
//! Keeps every animal, drop, and berry check behind the same guarded-build
//! rules: players, tamed or named mobs, babies, and animals inside pens or
//! constructed builds are never targeted.
mod recover;
mod scan;
pub(super) use scan::{observe_animals, wild_animal_allowed};

use super::{
    Gear, Objective, close, count, equip, health, items, menu, planks, select_tool, sword,
    terrain,
};
use crate::play::observer::pathfind::{scaffold_item, tool_suffix_for, SkillDrive, SkillOutcome};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use scan::{
    actor_kind_str, animal_stand, animal_vertical_limit,
    berry_stand_position, best_edible_food, distance3, horizontal, is_underground,
    loaded_food_animal_present, loaded_sheep_present, nearest_wild_drop, nearest_wild_food_block,
    needs_bed_wool, open_grass_goal, outward_search_goal, pick_live_animal, still_roaming, trip_leg,
    wool_travel_goal,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// How long to try a ripe bush in reach before another one is picked.
const HARVEST_PATIENCE: Duration = Duration::from_secs(8);

/// Maximum horizontal distance to collect dropped food, wool, or leather.
const DROP_COLLECT_RADIUS: f32 = 16.;
/// Radius around a kill site to finish collecting remaining drops.
const KILL_DROP_RADIUS: f32 = 16.;
/// Minimum time to wait at a kill site so Bedrock's death animation finishes
/// and drops spawn before concluding the kill yielded nothing.
const POST_KILL_MIN_WAIT: Duration = Duration::from_secs(3);
/// Maximum time spent collecting drops from a single kill site.
const POST_KILL_MAX_WAIT: Duration = Duration::from_secs(30);
/// Give up on an animal if approach makes no closer progress for this long.
const APPROACH_GIVEUP: Duration = Duration::from_secs(20);
/// Cooldown before retrying an unreachable animal.
const ANIMAL_AVOID_TTL: Duration = Duration::from_secs(180);
/// Keep chasing the last known position if the actor drops out of tracking.
const MISSING_GRACE: Duration = Duration::from_secs(5);
/// Restart pathfind go_to when the live target has moved this far.
const RETARGET_DISTANCE: f32 = 6.0;
/// A hostile this close interrupts a bite before it finishes.
const EAT_THREAT_DISTANCE: f32 = 5.0;
/// Melee range where hunt stops pathfind and attacks. Kept inside
/// the survival attack reach (3.0 m from the eye to the hitbox, less
/// the pick bias): at 3.5 the hunt counted an animal as in reach
/// while every swing read block or misses, and locked sheep, chicken
/// and cow were dropped at 3.1 to 3.5 m on R116 and R117.
const MELEE_RANGE: f32 = 2.8;
/// This close to an animal the hunt stands still to swing.
const STAND_AND_SWING: f32 = 1.2;
/// An animal in reach this long without being hurt is left alone.
const NO_HIT_GIVEUP: Duration = Duration::from_secs(12);
/// Most blocks to cut on the way to one animal. A tunnel wears out the pickaxe,
/// and the animal has moved on by its end.
const MAX_DIGS_PER_ANIMAL: usize = 10;

/// Result of one tick executing `eat`, `forage_food`, or `hunt_animals`.
pub(super) enum FoodChoiceStep {
    Active,
    Succeeded,
    Failed(&'static str),
}

pub(super) enum HuntPath {
    Active,
    Arrived,
    Failed(&'static str),
}

/// Sightings this close together are the same ground.
const SHEEP_GROUND_RADIUS: f32 = 16.;
/// How many searched places to remember, and how far apart to note them on a walk.
const SEARCHED_PLACES: usize = 256;
const CROSSED_SPACING: f32 = 12.;
/// How many separate sheep grounds to remember.
const SHEEP_GROUNDS: usize = 8;
/// How long searched ground counts as searched.
const SEARCHED_SECONDS: u64 = 1500;

/// Berry patches kept, and the blocks that count as one patch.
const BERRY_PATCHES: usize = 12;
const BERRY_PATCH_RADIUS: f32 = 16.;

/// A place where ripe wild berries grew.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
struct BerryPatch {
    pos: [f32; 3],
    /// Epoch second it was last picked or found bare, or 0 while ripe.
    checked: u64,
}

#[derive(Clone, Debug)]
struct TrackedPrey {
    runtime_id: u64,
    kind: String,
    last_pos: [f32; 3],
    was_close: bool,
    missing_since: Option<Duration>,
}

#[derive(Clone, Copy, Debug)]
struct KillSite {
    pos: [f32; 3],
    at: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HuntStage {
    Locked,
    KillConfirmed,
    Drops,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct HuntOwner {
    runtime_id: u64,
    stage: HuntStage,
    started_at: Duration,
}

#[derive(Default)]
pub(super) struct HuntState {
    /// One hunt owner holds the tick from target lock to drop pickup.
    owner: Option<HuntOwner>,
    /// Committed bounded outward search leg.
    search_leg: Option<[f32; 3]>,
    /// After a flee or emergency ends a hunt, no new lock until this
    /// instant: re-approaching the same ground at once is the cycle
    /// the owner watched on R106.
    flee_break_until: Option<Duration>,
    target: Option<TrackedPrey>,
    /// Committed short travel leg toward a far live animal: (runtime_id, leg, started_at).
    approach_leg: Option<(u64, [f32; 3], Duration)>,
    kill_site: Option<KillSite>,
    drop_stuck: Option<([f32; 3], Duration)>,
    search_trip: Option<([f32; 3], [f32; 3], Duration)>,
    unreachable_animals: Vec<(u64, Duration)>,
    /// Animals hunt has targeted, each seen roaming wild at the time.
    wild_seen: Vec<u64>,
    approach: Option<(u64, f32, Duration)>,
    /// Animal in reach, and when it came into reach or was last seen hurt.
    in_reach: Option<(u64, Duration)>,
    route_blocked_since: Option<Duration>,
    /// Blocks cut on the way to one animal.
    dug_for: Option<(u64, Vec<[i32; 3]>)>,
    forage_block: Option<[i32; 3]>,
    forage_block_since: Option<Duration>,
    /// Ripe bush in reach, and when its harvest began.
    harvesting: Option<([i32; 3], Duration)>,
    decision_key: Option<String>,
    pathfind_goal: Option<[f32; 3]>,
    /// Way out of the house this choice walks to. The scan for it depends on the
    /// player's exact cell, so a new one on each tick turned the feet around.
    home_exit: Option<[f32; 3]>,
    /// The way out was walked, or has no route.
    home_exit_done: bool,
    exploring: bool,
    /// Where sheep were seen, oldest first, kept across decisions and restarts.
    sheep_seen: Vec<[f32; 3]>,
    /// Wild berry patches, oldest first, kept across decisions and restarts.
    berry_patches: Vec<BerryPatch>,
    /// Sheep the hunt is leaving alone, each logged once.
    sheep_skipped: Vec<u64>,
    /// Ground searched for sheep, each with the epoch second it is worth
    /// another look. Kept across a restart.
    searched: Vec<([f32; 3], u64)>,
    /// Last open-grass scan: when, the feet cell and the ground it found.
    grass_scan: std::cell::Cell<Option<(Duration, [i32; 3], Option<[f32; 3]>)>>,
    wool_scan: std::cell::Cell<Option<(Duration, [i32; 3], Option<[f32; 3]>)>>,
    /// What the last death dropped, until it is fetched or gone.
    lost: Option<recover::LostDrops>,
    recover: recover::RecoverWatch,
    /// This decision has been fetching dropped items.
    recovering: bool,
    /// Whether the bed's wool was already carried when this choice began. Such a
    /// hunt is for food, so the wool does not end it.
    began_with_wool: Option<bool>,
    /// A wool bank trip handed to the owned go_home route task: (started, distance, wool).
    pub(super) wool_bank: Option<(Duration, f32, u32)>,
    /// This decision already logged its no-target search diagnostic.
    search_logged: bool,
    /// Last feet position that counted as travel progress, and when.
    travel_anchor: Option<([f32; 3], Duration)>,
    /// Committed step-down off a stuck cell: (goal, deadline).
    step_down: Option<([f32; 3], Duration)>,
    /// The dusk gate skip for this expedition day already logged, so a
    /// shut gate logs once a day instead of once a tick.
    expedition_gate_skip_logged: bool,
    /// No new expedition hunt starts before this time. Set when a hunt
    /// fails within a tick, so one need gets one start and then a
    /// logged wait instead of a start and fail loop.
    expedition_backoff_until: Option<Duration>,
}

impl HuntState {
    fn reset_for_decision(&mut self, key: Option<&str>) {
        if self.decision_key.as_deref() != key {
            *self = Self {
                decision_key: key.map(str::to_owned),
                ..self.take_memory()
            };
        }
    }

    /// Begin one hunt owner when a live target is locked by entity id.
    fn lock_owner(&mut self, runtime_id: u64, now: Duration) {
        if self.owner.is_none_or(|owner| owner.runtime_id != runtime_id) {
            tracing::info!(runtime_id, "Hunt owner locked target by entity id");
            self.owner = Some(HuntOwner {
                runtime_id,
                stage: HuntStage::Locked,
                started_at: now,
            });
        }
    }

    /// Advance the owner through the confirmed kill and its drops.
    fn owner_stage(&mut self, stage: HuntStage, runtime_id: u64, now: Duration) {
        if let Some(owner) = self.owner.as_mut()
            && owner.runtime_id == runtime_id
            && owner.stage != stage
        {
            tracing::info!(runtime_id, ?stage, "Hunt owner advanced");
            owner.stage = stage;
            owner.started_at = now;
        }
    }

    /// End the owner after the drops are collected, with the reason logged.
    fn release_owner(&mut self, reason: &str, now: Duration) {
        if reason.contains("flee") || reason.contains("emergency") || reason.contains("hostile") {
            self.flee_break_until = Some(now + Duration::from_secs(20));
        }
        if let Some(owner) = self.owner.take() {
            tracing::info!(
                runtime_id = owner.runtime_id,
                ?owner.stage,
                seconds = now.saturating_sub(owner.started_at).as_secs_f64(),
                reason,
                "Hunt owner released"
            );
        }
    }

    /// Commit one bounded outward leg so travel does not flip waypoints.
    fn commit_search_leg(&mut self, leg: [f32; 3]) {
        self.search_leg = Some(leg);
    }

    /// Counts the blocks cut on the way to animal `id`, `cell` among them.
    fn digs_for(&mut self, id: u64, cell: [i32; 3]) -> usize {
        if self.dug_for.as_ref().is_none_or(|(at, _)| *at != id) {
            self.dug_for = Some((id, Vec::new()));
        }
        let Some((_, cells)) = &mut self.dug_for else {
            return 0;
        };
        if !cells.contains(&cell) {
            cells.push(cell);
        }
        cells.len()
    }

    /// Take what outlives one decision and one life: sheep ground, searched
    /// ground, animals out of reach and items dropped at a death.
    pub(super) fn take_memory(&mut self) -> Self {
        Self {
            unreachable_animals: std::mem::take(&mut self.unreachable_animals),
            wild_seen: std::mem::take(&mut self.wild_seen),
            sheep_seen: std::mem::take(&mut self.sheep_seen),
            berry_patches: std::mem::take(&mut self.berry_patches),
            searched: std::mem::take(&mut self.searched),
            lost: self.lost.take(),
            recover: std::mem::take(&mut self.recover),
            expedition_gate_skip_logged: self.expedition_gate_skip_logged,
            expedition_backoff_until: self.expedition_backoff_until,
            ..Self::default()
        }
    }

    /// Remember ground this search reached, crossed or could not reach.
    fn note_searched(&mut self, ground: [f32; 3]) {
        let time = crate::play::progress::stamp();
        self.searched.retain(|(_, until)| *until > time);
        if self.searched.len() >= SEARCHED_PLACES {
            self.searched.remove(0);
        }
        self.searched.push((ground, time + SEARCHED_SECONDS));
    }

    /// Count the ground underfoot as searched, one place every few blocks.
    fn note_crossed(&mut self, feet: [f32; 3]) {
        let time = crate::play::progress::stamp();
        if !self
            .searched
            .iter()
            .any(|(place, until)| *until > time && horizontal(*place, feet) < CROSSED_SPACING)
        {
            self.note_searched(feet);
        }
    }

    fn note_wild(&mut self, id: u64) {
        if !self.seen_wild(id) {
            if self.wild_seen.len() >= 64 {
                self.wild_seen.remove(0);
            }
            self.wild_seen.push(id);
        }
    }

    fn seen_wild(&self, id: u64) -> bool {
        self.wild_seen.contains(&id)
    }

    pub(super) fn note_sheep(&mut self, pos: [f32; 3]) {
        self.sheep_seen
            .retain(|seen| horizontal(*seen, pos) > SHEEP_GROUND_RADIUS);
        if self.sheep_seen.len() >= SHEEP_GROUNDS {
            self.sheep_seen.remove(0);
        }
        self.sheep_seen.push(pos);
    }

    /// Remember ripe wild berries, so a hungry player can come back to them.
    pub(super) fn note_berries(&mut self, pos: [f32; 3]) {
        if let Some(patch) = self
            .berry_patches
            .iter_mut()
            .find(|patch| horizontal(patch.pos, pos) <= BERRY_PATCH_RADIUS)
        {
            patch.checked = 0;
            return;
        }
        if self.berry_patches.len() >= BERRY_PATCHES {
            self.berry_patches.remove(0);
        }
        tracing::info!(?pos, "Remembering a wild berry patch");
        self.berry_patches.push(BerryPatch { pos, checked: 0 });
    }

    /// Record that this patch was picked, is bare, or has no route.
    fn berries_gone(&mut self, pos: [f32; 3]) {
        for patch in &mut self.berry_patches {
            if horizontal(patch.pos, pos) <= BERRY_PATCH_RADIUS {
                patch.checked = crate::play::progress::stamp();
            }
        }
    }

    pub(self) fn is_avoided(&self, id: u64, now: Duration) -> bool {
        self.unreachable_animals
            .iter()
            .any(|(avoided, until)| *avoided == id && *until > now)
    }

    fn avoid(&mut self, id: u64, now: Duration) {
        self.unreachable_animals.retain(|(_, until)| *until > now);
        if !self.unreachable_animals.iter().any(|(a, _)| *a == id) {
            self.unreachable_animals.push((id, now + ANIMAL_AVOID_TTL));
        }
    }
}

fn is_wool(id: &str) -> bool {
    id == "minecraft:wool" || id.ends_with("_wool")
}

/// Whether the straight walk from `feet` to `to` crosses open air more than
/// three blocks deep. Such a fall hurts, and the walk itself never looks down.
fn drop_ahead(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    to: [f32; 3],
) -> bool {
    let (dx, dz) = (to[0] - feet[0], to[2] - feet[2]);
    let floor = (feet[1] + 0.1).floor() as i32;
    let steps = (dx.hypot(dz) / 0.4).ceil().max(1.) as i32;
    (1..=steps).any(|i| {
        let part = i as f32 / steps as f32;
        let x = (feet[0] + dx * part).floor() as i32;
        let z = (feet[2] + dz * part).floor() as i32;
        (floor - 4..=floor).all(|y| {
            terrain::identifier(stream, collisions, [x, y, z]) == Some("minecraft:air")
        })
    })
}

/// True when a hostile stands close enough to hit a player who stops to eat.
fn eating_under_attack(gear: &Gear, stream: &WorldStream, feet: [f32; 3]) -> bool {
    !gear.in_closed_refuge
        && stream.authority().remote_actors().any(|actor| {
            crate::play::observer::hostile(actor)
                && horizontal(feet, actor.position) <= EAT_THREAT_DISTANCE
                && (actor.position[1] - feet[1]).abs() <= 2.5
        })
}

fn is_hunt_drop(id: &str) -> bool {
    is_wool(id)
        || health::safe_food(id)
        || id == "minecraft:chicken"
        || id == "minecraft:leather"
        || id == "minecraft:feather"
}

fn is_hunt_gain(id: &str) -> bool {
    is_wool(id)
        || health::safe_food(id)
        || id == "minecraft:chicken"
        || id == "minecraft:leather"
}

fn is_forage_drop(id: &str) -> bool {
    health::safe_food(id) || id == "minecraft:chicken" || is_wool(id)
}

fn is_forage_gain(id: &str) -> bool {
    health::safe_food(id) || id == "minecraft:chicken" || is_wool(id)
}

/// What a wool trip is for, so the brain can tell it from a hunt for food.
fn bed_wool_params(
    player: &PlayerState,
    feet: [f32; 3],
    source: &str,
    goal: Option<[f32; 3]>,
) -> Value {
    json!({
        "kind": "bed_wool",
        "source": source,
        "wool_held": health::wool_of_one_colour(player),
        "wool_needed": 3,
        "planks_held": super::count(player, |id| id.ends_with("_planks")),
        "distance": goal.map(|goal| f64::from((horizontal(feet, goal) * 10.).round()) / 10.),
    })
}

impl Gear {
    /// Home bounds a wool trip even when the player is returning from spawn.
    pub(super) fn wool_in_range(&self, goal: [f32; 3]) -> bool {
        self.distance_from_home(goal)
            .is_none_or(|d| d <= self.supply_trip_radius())
    }

    /// Health at or below this fraction hunts under the low-health
    /// rules. On R106 the player hunted beside a creeper at 0.36 and
    /// was hit down to 0.23 within the minute.
    pub(super) fn low_health_hunting(&self) -> bool {
        self.health_fraction.is_some_and(|h| h <= 0.35)
    }

    /// Whether the instant-failure backoff from the last expedition
    /// hunt is still running.
    pub(super) fn expedition_hunt_backed_off(&self, now: Duration) -> bool {
        self.hunt
            .expedition_backoff_until
            .is_some_and(|until| now < until)
    }

    /// A listed hostile inside this distance ends or blocks a hunt.
    /// The R106 cycle ran on a creeper listed at 6.7 to 9.3 m while
    /// the hunt kept re-approaching its ground.
    pub(super) fn hunt_hostile_close(&self) -> bool {
        self.menu_state.threats.iter().any(|t| {
            t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
        })
    }

    /// Whether the expedition should yield to a bounded food hunt:
    /// travelling, hungry, daylight with margin before the dusk
    /// pocket, and a live food animal within the search radius
    /// (24 m, growing under hunger 0.3 with the daylight left). On
    /// R113 sheep came within 3 to 24 m of the line at least 12
    /// times while the expedition held the tick and no food choice
    /// ran. On R119 the old 240 s dusk gate shut for almost the
    /// whole short day and no hunt ran at all.
    pub(in crate::play::gear) fn tick_expedition_hunt(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if let Some(active) = self.expedition_hunt.clone() {
            // Bounded search: a hunt that holds no live target and no
            // kill site for 20 s, or that gains no food in 45 s, ends so
            // the leg resumes. On R116 the hunt locked sheep, chicken
            // and pig in turn from 3:12:21 AM EST, stood in reach without
            // a hit, and still ran the full 120 s to timeout at
            // 3:14:21 AM with no kill, while hunger fell to 0.30.
            if self.hunt.target.is_some() || self.hunt.kill_site.is_some() {
                self.expedition_hunt_last_target = Some(now);
            }
            let last_target = self
                .expedition_hunt_last_target
                .unwrap_or(active.started_at);
            let no_target = now.saturating_sub(last_target) > Duration::from_secs(20);
            let gained = gained_matching(
                &menu::inventory_snapshot(player),
                &active.before_inventory,
                is_forage_gain,
            );
            let no_gain = !gained
                && now.saturating_sub(active.started_at) > Duration::from_secs(45);
            if no_target || no_gain {
                let reason = if no_target {
                    "no_live_target"
                } else {
                    "no_kill_within_bound"
                };
                if reason == "no_kill_within_bound"
                    && let Some(target) = &self.hunt.target
                {
                    // Skip an animal the hunt could not kill in its
                    // bound for the avoid TTL, so the next hunt does
                    // not spend another bound on the same target.
                    // On R122 three hunts chased chickens to this
                    // end with no kill and only one eat in the day.
                    let skipped_id = target.runtime_id;
                    let skipped_kind = target.kind.clone();
                    self.hunt.avoid(skipped_id, now);
                    self.events.push(serde_json::json!({
                        "kind": "expedition_hunt",
                        "phase": "skipped_target",
                        "actor": skipped_id,
                        "kind_name": skipped_kind,
                        "skip_seconds": 180,
                        "position": feet,
                    }));
                    tracing::info!(
                        actor = skipped_id,
                        kind = skipped_kind.as_str(),
                        skip_seconds = 180,
                        position = ?feet,
                        "Expedition hunt skips an animal it could not kill"
                    );
                }
                self.expedition_hunt = None;
                self.expedition_hunt_last_target = None;
                self.hunt.release_owner(reason, now);
                self.hunt.target = None;
                self.events.push(serde_json::json!({
                    "kind": "expedition_hunt",
                    "phase": "failed",
                    "reason": reason,
                    "position": feet,
                }));
                tracing::info!(reason, position = ?feet, "Expedition hunt ended; resuming the heading");
                return false;
            }
            if now.saturating_sub(active.started_at) > Duration::from_secs(120) {
                self.expedition_hunt = None;
                self.expedition_hunt_last_target = None;
                self.hunt.release_owner("expedition_hunt_timeout", now);
                self.hunt.target = None;
                self.events.push(serde_json::json!({
                    "kind": "expedition_hunt",
                    "phase": "timeout",
                    "position": feet,
                }));
                return false;
            }
            return match self.execute_food_choice(
                &active,
                stream,
                collisions,
                player,
                feet,
                now,
                false,
            ) {
                FoodChoiceStep::Active => true,
                FoodChoiceStep::Succeeded => {
                    self.expedition_hunt = None;
                    self.expedition_hunt_last_target = None;
                    self.hunt.expedition_backoff_until = None;
                    self.events.push(serde_json::json!({
                        "kind": "expedition_hunt",
                        "phase": "succeeded",
                        "position": feet,
                    }));
                    tracing::info!(position = ?feet, "Expedition hunt done; resuming the heading");
                    true
                }
                FoodChoiceStep::Failed(reason) => {
                    self.expedition_hunt = None;
                    self.expedition_hunt_last_target = None;
                    self.events.push(serde_json::json!({
                        "kind": "expedition_hunt",
                        "phase": "failed",
                        "reason": reason,
                        "position": feet,
                    }));
                    // One start per need: a hunt that fails within a
                    // tick on a threat, a flee break or a far target
                    // at low health would otherwise restart next tick
                    // and fail again. On R120 after the second dawn,
                    // at health 0.281, 465 of 470 starts failed this
                    // way in a few minutes. The leg resumes during
                    // the wait, and the next start comes 30 s later,
                    // past the 20 s flee break.
                    if matches!(
                        reason,
                        "hostile_close" | "hunt_flee_break" | "low_health_far_target"
                    ) {
                        const EXPEDITION_HUNT_BACKOFF_SECONDS: u64 = 30;
                        self.hunt.expedition_backoff_until =
                            Some(now + Duration::from_secs(EXPEDITION_HUNT_BACKOFF_SECONDS));
                        self.events.push(serde_json::json!({
                            "kind": "expedition_hunt",
                            "phase": "backoff",
                            "reason": reason,
                            "backoff_seconds": EXPEDITION_HUNT_BACKOFF_SECONDS,
                            "position": feet,
                        }));
                        tracing::info!(
                            reason,
                            backoff_seconds = EXPEDITION_HUNT_BACKOFF_SECONDS,
                            position = ?feet,
                            "Expedition hunt backing off after an instant failure"
                        );
                    }
                    false
                }
            };
        }
        // Tools: a carried table, pickaxe and sword come from the same
        // craft flow, in daylight, when no hunt is running. The table
        // stays placed where it was used: the craft flow never breaks
        // placed blocks, so there is no pick-up to run.
        if let Some(active) = self.expedition_tools.clone() {
            return match self.execute_craft_choice(
                stream,
                collisions,
                player,
                feet,
                &active,
                false,
                now,
            ) {
                Ok(true) => {
                    self.expedition_tools = None;
                    self.events.push(serde_json::json!({
                        "kind": "expedition_tools",
                        "phase": "item_done",
                        "item": active.params.get("item").cloned().unwrap_or(serde_json::Value::Null),
                        "position": feet,
                    }));
                    tracing::info!(position = ?feet, "Expedition tool step done");
                    true
                }
                Ok(false) => true,
                Err(reason) => {
                    self.expedition_tools = None;
                    self.events.push(serde_json::json!({
                        "kind": "expedition_tools",
                        "phase": "failed",
                        "reason": reason,
                        "position": feet,
                    }));
                    tracing::info!(reason, position = ?feet, "Expedition tool craft failed; resuming the heading");
                    false
                }
            };
        }
        // The gate is sized from the real cost, not a round number:
        // the 45 s hunt bound, the worst measured dig-and-seal of a
        // night pocket (69.7 s on R119 day 1; 4.0 and 9.5 s on the
        // other R119 dusks, 5.8 and 6.0 s on R118), and a 15 s margin
        // comes to 130 s. The pocket is dug where the player stands,
        // so no return travel is owed. On R119 the old 240 s gate
        // closed before the dawn exit on day 1 and 19 s after it on
        // day 2, and no hunt ran on either day.
        const EXPEDITION_HUNT_DUSK_GATE_SECONDS: f32 = 130.;
        let hunger_frac = player
            .facts
            .hunger()
            .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.));
        // Under hunger 0.3 the search radius grows with the daylight
        // left over the gate, at a 4 m/s terrain walk: the extra
        // seconds can be spent walking to a farther animal, and the
        // pocket is still dug where the hunt ends. Loaded actors
        // bound how far that can reach in practice.
        let search_radius = if hunger_frac.is_some_and(|hf| hf < 0.3) {
            24. + (self.seconds_until_dusk.unwrap_or(EXPEDITION_HUNT_DUSK_GATE_SECONDS)
                - EXPEDITION_HUNT_DUSK_GATE_SECONDS)
                .max(0.)
                * 4.
        } else {
            24.
        };
        if !self.survival.expedition.under_way() || self.dark {
            return false;
        }
        if self
            .seconds_until_dusk
            .is_some_and(|left| left <= EXPEDITION_HUNT_DUSK_GATE_SECONDS)
        {
            if !self.hunt.expedition_gate_skip_logged
                && hunger_frac.is_some_and(|hf| hf < 0.6)
            {
                self.hunt.expedition_gate_skip_logged = true;
                self.events.push(serde_json::json!({
                    "kind": "expedition_hunt",
                    "phase": "skipped_gate",
                    "gate_seconds": EXPEDITION_HUNT_DUSK_GATE_SECONDS,
                    "seconds_until_dusk": self.seconds_until_dusk,
                    "search_radius": search_radius,
                    "position": feet,
                }));
                tracing::info!(
                    gate_seconds = EXPEDITION_HUNT_DUSK_GATE_SECONDS,
                    seconds_until_dusk = ?self.seconds_until_dusk,
                    search_radius,
                    position = ?feet,
                    "Expedition hunt skipped: not enough daylight left for the hunt and the pocket"
                );
            }
            return false;
        }
        self.hunt.expedition_gate_skip_logged = false;
        if self.dusk_near {
            return false;
        }
        // Healing: natural regeneration needs hunger at 0.9 or more, so
        // under health 0.6 the hunt keeps eating to 0.9, not 0.6. On
        // R116 health sat at 0.41 while hunger topped out at 0.75.
        let healing = self.health_fraction.is_some_and(|hp| hp < 0.6);
        let hungry = hunger_frac.is_some_and(|hf| hf < 0.6 || (healing && hf < 0.9));
        if !hungry || self.hunt_hostile_close() {
            // No hunt runs, so the day can make tools instead.
            return !self.hunt_hostile_close()
                && self.start_expedition_tools(stream, collisions, player, feet, now, hunger_frac);
        }
        // At critical health a hunt may only start on an animal it
        // can reach inside the 45 s bound: 30 m at a terrain walk,
        // with the hostile gate (16 m) still applied separately.
        // On R121 every start locked a sheep 45 to 90 m away and
        // failed within a tick, because the far-target guard below
        // measured the animal from home, hundreds of metres away
        // on an expedition, so no animal could ever pass it.
        let start_radius = if self.low_health_hunting() {
            search_radius.min(30.)
        } else {
            search_radius
        };
        let animal_near = stream.authority().remote_actors().any(|actor| {
            matches!(
                scan::actor_kind_str(actor),
                "minecraft:sheep" | "minecraft:cow" | "minecraft:pig" | "minecraft:chicken"
            ) && horizontal(feet, actor.position) <= start_radius
        });
        if !animal_near {
            // Hungry but nothing to hunt here: make tools while the
            // day lasts instead of holding the leg for a hunt.
            return self.start_expedition_tools(stream, collisions, player, feet, now, hunger_frac);
        }
        if self
            .hunt
            .expedition_backoff_until
            .is_some_and(|until| now < until)
        {
            // The backoff after an instant failure is still running:
            // the leg keeps the tick and no new start is logged.
            return false;
        }
        let mut params = std::collections::BTreeMap::new();
        params.insert("kind".to_owned(), serde_json::json!("food"));
        self.expedition_hunt = Some(menu::ActiveDecision {
            choice: "hunt_animals".to_owned(),
            params,
            decision_id: Some("expedition_hunt".to_owned()),
            answered_observation_seq: None,
            started_epoch: 0.,
            started_at: now,
            timeout: Duration::from_secs(300),
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player.facts.hunger().map(|h| {
                h.current() as f32 / h.maximum().max(1) as f32
            }),
            before_inventory: menu::inventory_snapshot(player),
            before_monument_placed: 0,
            pinned_target: None,
            started_emitted: true,
            succeeded: false,
            failure_reason: None,
        });
        self.expedition_hunt_last_target = Some(now);
        self.events.push(serde_json::json!({
            "kind": "expedition_hunt",
            "phase": "started",
            "gate_seconds": EXPEDITION_HUNT_DUSK_GATE_SECONDS,
            "seconds_until_dusk": self.seconds_until_dusk,
            "search_radius": start_radius,
            "position": feet,
        }));
        tracing::info!(
            gate_seconds = EXPEDITION_HUNT_DUSK_GATE_SECONDS,
            seconds_until_dusk = ?self.seconds_until_dusk,
            search_radius = start_radius,
            position = ?feet,
            "Expedition yielded to a food hunt"
        );
        true
    }

    /// The next expedition tool item to craft, in table, pickaxe,
    /// sword order, or None when both tools are carried or the
    /// materials for the next step are not. Stone replaces wood once
    /// cobblestone is carried.
    fn expedition_tool_item(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<&'static str> {
        let has_pick = count(player, |id| id.ends_with("_pickaxe")) > 0;
        let has_sword = count(player, sword) > 0;
        if has_pick && has_sword {
            return None;
        }
        let boards = count(player, planks);
        let logs = count(player, super::crafting::is_log);
        let sticks = count(player, |id| id == "minecraft:stick");
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let placed = self.known_crafting_table(stream, collisions, feet, self.menu_state.home, now);
        if placed.is_none() {
            if count(player, |id| id == "minecraft:crafting_table") > 0 {
                return Some(super::crafting::PLACE_TABLE_ITEM);
            }
            if boards >= 4 {
                return Some("minecraft:crafting_table");
            }
            if logs > 0 {
                return Some("minecraft:planks");
            }
            return None;
        }
        if !has_pick {
            if cobble >= 3 && sticks >= 2 {
                return Some("minecraft:stone_pickaxe");
            }
            if sticks < 2 {
                if boards >= 2 {
                    return Some("minecraft:stick");
                }
                if logs > 0 {
                    return Some("minecraft:planks");
                }
                return None;
            }
            if boards >= 3 {
                return Some("minecraft:wooden_pickaxe");
            }
            if logs > 0 {
                return Some("minecraft:planks");
            }
            return None;
        }
        if cobble >= 2 && sticks >= 1 {
            return Some("minecraft:stone_sword");
        }
        if sticks < 1 {
            if boards >= 2 {
                return Some("minecraft:stick");
            }
            if logs > 0 {
                return Some("minecraft:planks");
            }
            return None;
        }
        if boards >= 2 {
            return Some("minecraft:wooden_sword");
        }
        if logs > 0 {
            return Some("minecraft:planks");
        }
        None
    }

    /// Start one expedition tool craft decision. Returns true when a
    /// craft started, so the survival tick holds for it.
    fn start_expedition_tools(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        hunger_frac: Option<f32>,
    ) -> bool {
        let Some(item) = self.expedition_tool_item(stream, collisions, player, feet, now) else {
            return false;
        };
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), serde_json::json!(item));
        self.expedition_tools = Some(menu::ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: Some(format!("expedition_tools:{item}")),
            answered_observation_seq: None,
            started_epoch: 0.,
            started_at: now,
            timeout: Duration::from_secs(300),
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: hunger_frac,
            before_inventory: menu::inventory_snapshot(player),
            before_monument_placed: 0,
            pinned_target: None,
            started_emitted: true,
            succeeded: false,
            failure_reason: None,
        });
        self.events.push(serde_json::json!({
            "kind": "expedition_tools",
            "phase": "started",
            "item": item,
            "position": feet,
        }));
        tracing::info!(item, position = ?feet, "Expedition yielded to tool crafting");
        true
    }

    /// Start the home route after a hunt abort or a low-health kill,
    /// logging what displaced the hunt.
    pub(super) fn hunt_home_return(&mut self, feet: [f32; 3], now: Duration, reason: &str) {
        let Some(home) = self.menu_state.home else {
            return;
        };
        if horizontal(feet, home) <= 3. {
            return;
        }
        self.home_route_active = true;
        self.home_route_goal = self.home_route_local_leg(feet, home);
        self.home_route_leg_started_at = now;
        self.home_route_progress_at = now;
        self.events.push(serde_json::json!({
            "kind": "hunt_aborted_home",
            "reason": reason,
            "position": feet,
        }));
        tracing::info!(reason, position = ?feet, "Hunt aborted: returning home");
    }

    pub(in crate::play::gear) fn wool_step_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &menu::MenuState,
        now: Duration,
    ) -> Option<Value> {
        if state.night
            || state.storm
            || self.camp.bed_registered
            || !needs_bed_wool(player, self.camp.bed_registered)
        {
            return None;
        }
        // A hungry player with a live food animal in view needs that animal
        // exposed through the action the fixed model actually picks. The bed
        // wool step otherwise replaces hunt_animals with a wool-only target.
        if food_target_needed(player)
            && let Some((runtime_id, kind, pos)) = food_animal_in_view(&state.animals)
        {
            return Some(json!({
                "id": "hunt_animals",
                "reason": "Wild food animal within range",
                "params": {
                    "kind": "food",
                    "source": "food_in_sight",
                    "entity": {"runtime_id": runtime_id, "kind": kind, "position": pos},
                },
                "goal": pos,
                "active_choice": false,
            }));
        }
        let live = pick_live_animal(
            stream,
            collisions,
            self,
            player,
            feet,
            state.home,
            now,
            true,
        );
        // No live sheep: offer one bounded outward leg toward open grass.
        // Remembered sheep ground is a decaying hint, never a waypoint.
        let (goal, source) = match live.filter(|a| self.wool_in_range(a.position)) {
            Some(animal) => (animal.position, "sheep_in_sight"),
            None => {
                let leg = open_grass_goal(stream, collisions, self, feet, now)
                    .filter(|p| self.wool_in_range(*p))
                    .or_else(|| {
                        outward_search_goal(stream, collisions, self, feet, now)
                            .filter(|p| self.wool_in_range(*p))
                    });
                match leg {
                    Some(leg) if self.home_by_dark(feet, leg) => (leg, "search"),
                    _ => return None,
                }
            }
        };
        let mut params = bed_wool_params(player, feet, source, Some(goal))
            .as_object()
            .cloned()
            .unwrap_or_default();
        if let Some(animal) = live {
            params.insert(
                "entity".to_owned(),
                json!({
                    "runtime_id": animal.runtime_id,
                    "kind": "minecraft:sheep",
                    "position": animal.position,
                }),
            );
        }
        Some(json!({
            "id": "hunt_animals",
            "reason": if source == "sheep_in_sight" {
                "Bed wool step: live sheep in sight"
            } else {
                "Bed wool step: search open grass for sheep"
            },
            "params": Value::Object(params),
            "goal": goal,
            "active_choice": false,
        }))
    }

    /// Only a known source gets the daylight exception. A grass search still
    /// follows the ordinary trip rules.
    pub(super) fn daylight_wool_target(
        &self, state: &menu::MenuState, choice: &str, source: Option<&str>, goal: Option<[f32; 3]>,
    ) -> bool {
        !state.night && !state.storm && !self.camp.bed_registered
            && choice == "hunt_animals"
            && matches!(source, Some("sheep_in_sight" | "sheep_sighting" | "wool_drop"))
            && goal.is_some_and(|p| self.wool_in_range(p))
    }

    fn drop_pickup_stalled(
        &mut self,
        drop_pos: [f32; 3],
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let near = horizontal(feet, drop_pos) <= 1.5 && (feet[1] - drop_pos[1]).abs() <= 2.5;
        if !near {
            if self
                .hunt
                .drop_stuck
                .is_some_and(|(pos, _)| (pos[0] - drop_pos[0]).abs() > 0.1 || (pos[2] - drop_pos[2]).abs() > 0.1)
            {
                self.hunt.drop_stuck = None;
            }
            return false;
        }
        let since = match self.hunt.drop_stuck {
            Some((pos, at)) if (pos[0] - drop_pos[0]).abs() <= 0.1 && (pos[2] - drop_pos[2]).abs() <= 0.1 => at,
            _ => {
                self.hunt.drop_stuck = Some((drop_pos, now));
                return false;
            }
        };
        if now.saturating_sub(since) < Duration::from_secs(6) {
            return false;
        }
        self.hunt.drop_stuck = None;
        self.rejected
            .push((drop_pos.map(|v| v.floor() as i32), now + Duration::from_secs(120)));
        self.home_bed_diagnostic(
            "bed_wool_drop_unreachable",
            serde_json::Value::Null,
            json!({"drop": drop_pos, "feet": feet}),
            "drop_pickup_stalled",
            Some(feet),
            now,
        );
        true
    }

    pub(in crate::play::gear) fn auto_bed_wool_mission(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if !self.enabled
            || self.dark
            || self.active_decision.is_some()
            || !needs_bed_wool(player, self.camp.bed_registered)
        {
            return;
        }
        let home = self.craft_home_anchor(self.menu_state.home);
        let Some(animal) = pick_live_animal(
            stream,
            collisions,
            self,
            player,
            feet,
            home,
            now,
            true,
        ) else {
            return;
        };
        if actor_kind_str(animal) != "minecraft:sheep" {
            return;
        }
        let goal = animal.position;
        if home.is_some_and(|h| horizontal(feet, h) > 48. || horizontal(goal, h) > 48.) {
            return;
        }
        let mut params = BTreeMap::new();
        let wool = bed_wool_params(player, feet, "sheep_in_sight", Some(goal));
        if let Some(obj) = wool.as_object() {
            for (k, v) in obj {
                params.insert(k.clone(), v.clone());
            }
        }
        let choice = "hunt_animals";
        let timeout = menu::timeout_for(choice, &params, &self.menu_state, feet, player);
        self.active_decision = Some(menu::ActiveDecision {
            choice: choice.to_owned(),
            params,
            decision_id: None,
            answered_observation_seq: None,
            started_epoch: super::super::progress::stamp() as f64,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0)),
            before_inventory: menu::inventory_snapshot(player),
            before_monument_placed: self.camp.monument_placements.len(),
            pinned_target: None,
            started_emitted: false,
            succeeded: false,
            failure_reason: None,
        });
        self.home_bed_diagnostic(
            "bed_mission_started",
            Value::Null,
            json!({"choice": choice, "goal": goal, "wool_held": health::wool_of_one_colour(player)}),
            "bed_wool_trip",
            Some(feet),
            now,
        );
    }

    /// Whether a trip to `goal` leaves time to walk back to our bed
    /// before dusk. In the dark no time is left. Always true without a
    /// registered bed.
    pub(super) fn home_by_dark(&self, feet: [f32; 3], goal: [f32; 3]) -> bool {
        self.home_by_dark_with_margin(feet, goal, 0.)
    }

    /// Like `home_by_dark`, requiring `extra_blocks` of spare travel distance
    /// before dusk so newly offered trips do not immediately hit curfew.
    pub(super) fn home_by_dark_with_margin(
        &self,
        feet: [f32; 3],
        goal: [f32; 3],
        extra_blocks: f32,
    ) -> bool {
        /// Straight-line blocks per second over rough ground, as seen live.
        const TRIP_SPEED: f32 = 2.;
        let Some(anchor) = self
            .camp
            .bed_cell()
            .filter(|_| self.camp.bed_registered)
            .map(|bed| bed.map(|v| v as f32 + 0.5))
            .or_else(|| self.home_center())
        else {
            return true;
        };
        let seconds = match self.seconds_until_dusk {
            Some(seconds) => seconds,
            None if self.dark => 0.,
            None => return true,
        };
        horizontal(feet, goal) + horizontal(goal, anchor) + extra_blocks <= seconds * TRIP_SPEED
    }
}

/// Offer `eat`, `forage_food`, and `hunt_animals` with honest preconditions
/// derived strictly from executable world and inventory state.
#[allow(clippy::too_many_arguments)]
pub(super) fn offer_food_choices(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    player: &PlayerState,
    gear: &Gear,
    feet: [f32; 3],
    state: &menu::MenuState,
    now: Duration,
    add: &mut impl FnMut(&str, &str, Value, Option<[f32; 3]>),
) -> bool {
    let can_use = player
        .facts
        .game_mode_capabilities()
        .is_some_and(|caps| caps.can_use_items);
    let hungry_any = player
        .facts
        .hunger()
        .is_some_and(|h| h.current() < h.maximum());
    if can_use
        && hungry_any
        && !eating_under_attack(gear, stream, feet)
        && let Some((_, food_id)) =
            best_edible_food(stream, player, state.hunger, state.health, None)
    {
        add(
            "eat",
            "Carried food available while hungry",
            json!({"item": food_id}),
            None,
        );
    }

    let underground = is_underground(state.home, feet);
    let carried_food = super::count(player, health::safe_food);
    let want_wool = needs_bed_wool(player, gear.camp.bed_registered);
    let starving = state.hunger.is_some_and(|h| h < 0.9);
    let want_food = starving || carried_food < 4;
    // Below the regeneration threshold, a food trip stays offered by day even
    // when dusk is close: waiting at home with no food cannot heal the player.
    let critical_food_by_day = !gear.dark
        && (state.health.is_some_and(|h| h < 0.3)
            || state.hunger.is_some_and(|h| h < 0.35));

    // Targets come from live entity data only. A remembered sighting is a
    // decaying hint for where to start a sweep, never a destination.
    let live_hunt = pick_live_animal(
        stream,
        collisions,
        gear,
        player,
        feet,
        state.home,
        now,
        want_wool,
    );
    let live_food = food_animal_in_view(&state.animals);
    let sighting = (!underground)
        .then(|| gear.sightings.nearest_sighting(stream, collisions, feet, now))
        .flatten();
    let hunt_drop = nearest_wild_drop(
        stream,
        collisions,
        feet,
        feet,
        DROP_COLLECT_RADIUS,
        &gear.rejected,
        now,
        if want_wool { is_wool } else { is_hunt_drop },
    ).filter(|goal| !want_wool || gear.wool_in_range(*goal));
    let wool_goal = want_wool
        .then(|| wool_travel_goal(stream, collisions, gear, feet, now))
        .flatten();
    // A search leg is bounded by the daylight curfew and by the material
    // radius. Grass is preferred so a leg ends near where animals spawn.
    let search_goal = want_food
        .then(|| outward_search_goal(stream, collisions, gear, feet, now))
        .flatten()
        .filter(|goal| {
            gear.within_material_radius(*goal)
                && (critical_food_by_day || gear.home_by_dark(feet, *goal))
        });
    // A remembered loss can outlive the trip permission. Keep the wool
    // offer independent so rejecting recovery still leaves a local hunt.
    let recovery = gear.recover_drops_offer(stream.current_dimension(), feet, now);
    let recovery_offered = recovery.is_some();
    if let Some((goal, reason, mut params)) = recovery {
        if !want_wool {
            add("hunt_animals", reason, params.clone(), Some(goal));
        }
        params["position"] = json!(goal);
        add("collect_drops", reason, params, Some(goal));
        if !want_wool {
            return true;
        }
    }
    if let Some(animal) = live_hunt.filter(|_| !want_wool || hunt_drop.is_none()) {
        let kind = actor_kind_str(animal);
        let params = if want_wool && kind == "minecraft:sheep" {
            let mut params = bed_wool_params(player, feet, "sheep_in_sight", Some(animal.position));
            params["entity"] = json!({
                "runtime_id": animal.runtime_id, "kind": kind, "position": animal.position,
            });
            params
        } else {
            json!({})
        };
        let reason = if kind == "minecraft:sheep" {
            "Wild sheep within range"
        } else {
            "Wild food animal within range"
        };
        add("hunt_animals", reason, params, Some(animal.position));
    } else if let Some(drop_pos) = hunt_drop {
        add(
            "hunt_animals",
            "Wool or meat drops within range",
            if want_wool {
                bed_wool_params(player, feet, "wool_drop", Some(drop_pos))
            } else {
                json!({})
            },
            Some(drop_pos),
        );
    } else if want_wool {
        if let Some(goal) = wool_goal {
            let (reason, source) = if open_grass_goal(
                stream, collisions, gear, feet, now,
            ).is_some_and(|grass| horizontal(grass, goal) < 1.)
            {
                ("Search open grass for wild sheep for bed wool", "search")
            } else {
                ("Walk a bounded leg toward open grass for bed wool", "search")
            };
            let params = bed_wool_params(player, feet, source, Some(goal));
            add("hunt_animals", reason, params, Some(goal));
        }
    } else if let Some(goal) = search_goal.filter(|_| want_food) {
        add(
            "hunt_animals",
            "Hungry below regeneration threshold, search open ground for wild food animals",
            json!({"kind": "search", "source": "search"}),
            Some(goal),
        );
    }

    let food_drop = nearest_wild_drop(
        stream,
        collisions,
        feet,
        feet,
        DROP_COLLECT_RADIUS,
        &gear.rejected,
        now,
        is_forage_drop,
    );
    let berry_goal = state.nearest.get("berries").copied().or_else(|| {
        nearest_wild_food_block(stream, collisions, feet, &gear.rejected, now)
            .map(|(p, _)| [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5])
    });
    if let Some(drop_pos) = food_drop {
        add(
            "forage_food",
            "Dropped food within range",
            json!({}),
            Some(drop_pos),
        );
    } else if let Some(pos) = berry_goal {
        add(
            "forage_food",
            "Ripe wild berries or melon within range",
            json!({}),
            Some(pos),
        );
    } else if let Some((runtime_id, kind, pos)) = live_food {
        let mut params = serde_json::Map::new();
        params.insert("kind".to_owned(), json!("food"));
        params.insert("entity".to_owned(), json!({
            "runtime_id": runtime_id, "kind": kind, "position": pos,
        }));
        add(
            "forage_food",
            "Wild food animal within range",
            Value::Object(params),
            Some(pos),
        );
    } else if let Some(goal) = search_goal.filter(|_| want_food) {
        add(
            "forage_food",
            "Hungry below regeneration threshold, search open ground for wild food",
            json!({"kind": "search", "source": "search"}),
            Some(goal),
        );
    } else if let Some(pos) = sighting.filter(|_| want_food && critical_food_by_day) {
        // A decaying hint only biases the first leg; it is not a waypoint.
        add(
            "forage_food",
            "Search open ground near a remembered food animal sighting",
            json!({"kind": "search", "source": "sighting_hint"}),
            Some(pos),
        );
    }
    recovery_offered
}

/// One bounded outward search leg with a grass preference. A remembered
/// sighting never becomes a destination.
fn search_leg_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    feet: [f32; 3],
    now: Duration,
) -> Option<[f32; 3]> {
    open_grass_goal(stream, collisions, gear, feet, now)
        .or_else(|| outward_search_goal(stream, collisions, gear, feet, now))
        .filter(|goal| gear.within_material_radius(*goal))
}

/// Whether a live food target should take the `hunt_animals` offer. Uses the
/// eat path's own hunger test (`current < maximum`) and no carried edible food,
/// so a player at 7/20 hunger with nothing to eat qualifies.
fn food_target_needed(player: &PlayerState) -> bool {
    let hungry_any = player
        .facts
        .hunger()
        .is_some_and(|h| h.current() < h.maximum());
    hungry_any && super::count(player, health::edible_food) == 0
}

/// First live entity from `nearby_animals` that yields food (and wool for a
/// sheep). Targets never come from remembered coordinates.
fn food_animal_in_view(animals: &[Value]) -> Option<(u64, &str, [f32; 3])> {
    animals.iter().find_map(|animal| {
        let kind = animal["kind"].as_str()?;
        if !matches!(
            kind,
            "minecraft:sheep" | "minecraft:cow" | "minecraft:pig" | "minecraft:chicken"
        ) {
            return None;
        }
        let id = animal["runtime_id"].as_u64()?;
        let pos = animal["position"].as_array()?;
        Some((
            id,
            kind,
            [
                pos.first()?.as_f64()? as f32,
                pos.get(1)?.as_f64()? as f32,
                pos.get(2)?.as_f64()? as f32,
            ],
        ))
    })
}

fn gained_matching(
    inv: &BTreeMap<String, u32>,
    before: &BTreeMap<String, u32>,
    predicate: fn(&str) -> bool,
) -> bool {
    inv.iter()
        .any(|(id, &n)| predicate(id) && n > before.get(id).copied().unwrap_or(0))
}

fn edible_count(inv: &BTreeMap<String, u32>) -> u32 {
    inv.iter()
        .filter(|(id, _)| health::edible_food(id))
        .map(|(_, &n)| n)
        .sum()
}

fn select_best_weapon(player: &mut PlayerState, stream: &WorldStream) {
    let weapon_slot = items(player)
        .filter(|(_, id, _)| id.ends_with("_sword") || id.ends_with("_axe"))
        .max_by_key(|(_, id, _)| (u8::from(id.ends_with("_sword")), super::tool_tier(id)))
        .map(|(s, _, _)| s);
    let Some(slot) = weapon_slot else {
        return;
    };
    if slot >= protocol::HOTBAR_SLOT_COUNT {
        equip(player, slot, stream.local_player_runtime_id());
    } else if super::count(player, super::sword) > 0 {
        select_tool(player, "_sword");
    } else {
        select_tool(player, "_axe");
    }
}

impl Gear {
    /// Sheep ground and dropped items to keep across a client restart.
    pub(in crate::play) fn hunt_memory(&self) -> Value {
        json!({
            "sheep_seen": self.hunt.sheep_seen,
            "searched": self.hunt.searched,
            "lost_drops": self.lost_drops_memory(),
            "berry_patches": self.hunt.berry_patches,
        })
    }

    /// Restore what `hunt_memory` saved. Missing or malformed parts are skipped.
    pub(in crate::play) fn restore_hunt_memory(&mut self, saved: &Value) {
        if let Ok(seen) = serde_json::from_value::<Vec<Value>>(saved["sheep_seen"].clone()) {
            self.hunt.sheep_seen = seen
                .iter()
                .filter_map(|entry| {
                    let pos = entry["pos"].as_array().or_else(|| entry.as_array())?;
                    Some([
                        pos.first()?.as_f64()? as f32,
                        pos.get(1)?.as_f64()? as f32,
                        pos.get(2)?.as_f64()? as f32,
                    ])
                })
                .collect();
        } else if let Ok(position) =
            serde_json::from_value::<[f32; 3]>(saved["last_sheep"].clone())
        {
            // Saved by a client that kept only one sighting.
            self.hunt.note_sheep(position);
        }
        if let Ok(searched) = serde_json::from_value(saved["searched"].clone()) {
            self.hunt.searched = searched;
        }
        if let Ok(patches) = serde_json::from_value(saved["berry_patches"].clone()) {
            self.hunt.berry_patches = patches;
        }
        self.restore_lost_drops(saved);
    }

    pub(in crate::play::gear) fn food_animal_avoided(&self, id: u64, now: Duration) -> bool {
        self.hunt.is_avoided(id, now)
    }

    /// The target cap for an expedition hunt, matching the start
    /// radius in `tick_expedition_hunt`: 30 m at critical health,
    /// 24 m normally, growing under hunger 0.3 with the daylight
    /// left over the dusk gate.
    fn expedition_pick_cap(&self, player: &PlayerState) -> f32 {
        if self.low_health_hunting() {
            return 30.;
        }
        let hunger_frac = player
            .facts
            .hunger()
            .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.));
        if hunger_frac.is_some_and(|hf| hf < 0.3) {
            24. + (self.seconds_until_dusk.unwrap_or(130.) - 130.).max(0.) * 4.
        } else {
            24.
        }
    }

    /// Pick an expedition hunt target inside the active cap, with
    /// sheep, cow and pig ahead of chicken and rabbit when both
    /// are in range. On R122 target picking chose chicken 20250
    /// at 33.6 m over an animal inside 30 m, because the standing
    /// cell rank ran before distance, and three hunts then spent
    /// their 45 s bounds on chickens with no kill. Returns the
    /// animal, the candidate list and the reason for the pick.
    fn pick_expedition_target<'a>(
        &self,
        stream: &'a WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        home: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<(&'a client_world::ActorSnapshot, String, &'static str)> {
        let cap = self.expedition_pick_cap(player);
        let dy_limit = scan::animal_vertical_limit(home, feet);
        let mut best: Option<(u8, f32, &'a client_world::ActorSnapshot)> = None;
        let mut candidates: Vec<String> = Vec::new();
        for actor in stream.authority().remote_actors() {
            let kind = scan::actor_kind_str(actor);
            let tier = match kind {
                "minecraft:sheep" | "minecraft:cow" | "minecraft:mooshroom"
                | "minecraft:pig" => 0u8,
                "minecraft:chicken" | "minecraft:rabbit" => 1u8,
                _ => continue,
            };
            let roaming =
                self.hunt.seen_wild(actor.runtime_id) && scan::still_roaming(stream, collisions, actor);
            if !roaming && !scan::wild_animal_allowed(stream, collisions, actor) {
                continue;
            }
            if self.food_animal_avoided(actor.runtime_id, now) {
                continue;
            }
            let hdist = horizontal(feet, actor.position);
            if hdist > cap || (actor.position[1] - feet[1]).abs() > dy_limit {
                continue;
            }
            candidates.push(format!(
                "{} {}@{:.1}m",
                kind.trim_start_matches("minecraft:"),
                actor.runtime_id,
                hdist
            ));
            if best.is_none_or(|(t, d, _)| (tier, hdist) < (t, d)) {
                best = Some((tier, hdist, actor));
            }
        }
        best.map(|(tier, _, actor)| {
            let reason = if tier == 0 {
                "nearest sheep, cow or pig inside the cap"
            } else {
                "only chicken or rabbit inside the cap"
            };
            let candidates = candidates.join(", ");
            tracing::info!(
                candidates,
                reason,
                cap,
                actor = actor.runtime_id,
                "Expedition hunt candidates"
            );
            (actor, candidates, reason)
        })
    }

    /// Whether a wool hunt would go for this sheep now. Logs each one it skips.
    pub(in crate::play::gear) fn sheep_wanted(
        &mut self,
        _player: &PlayerState,
        actor: &client_world::ActorSnapshot,
        now: Duration,
    ) -> bool {
        let avoided = self.hunt.is_avoided(actor.runtime_id, now);
        let wanted = !avoided && self.wool_in_range(actor.position);
        if wanted {
            self.hunt.sheep_skipped.retain(|id| *id != actor.runtime_id);
        } else if !self.hunt.sheep_skipped.contains(&actor.runtime_id) {
            if self.hunt.sheep_skipped.len() >= SEARCHED_PLACES {
                self.hunt.sheep_skipped.remove(0);
            }
            self.hunt.sheep_skipped.push(actor.runtime_id);
            tracing::info!(
                actor = actor.runtime_id,
                position = ?actor.position,
                wool = scan::sheep_wool_id(actor),
                avoided,
                "Hunt leaves a sheep alone"
            );
        }
        wanted
    }

    fn drop_unreachable_animal(&mut self, id: u64, now: Duration) {
        tracing::info!(actor = id, "Hunt gives up on an animal it cannot reach");
        self.hunt.avoid(id, now);
        if self.hunt.target.as_ref().is_some_and(|t| t.runtime_id == id) {
            self.hunt.release_owner("unreachable_animal", now);
            self.hunt.target = None;
        }
        self.hunt.approach_leg = None;
        self.hunt.approach = None;
        self.hunt.route_blocked_since = None;
        self.hunt_target = None;
        self.reset_hunt_pathfind();
    }

    fn reset_hunt_pathfind(&mut self) {
        self.pathfind.reset();
        self.hunt.pathfind_goal = None;
        self.hunt.exploring = false;
        self.pathfind_natural_cut = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.pathfind_close = false;
    }

    fn apply_hunt_pathfind_drive(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        mut drive: SkillDrive<'_>,
    ) {
        if self.fighting_armed {
            drive.keep_weapon();
        }
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
            self.pathfind_close = true;
        }
        if let Some(mine) = drive.mine {
            self.mine = Some(mine);
            self.mine_exact = drive.mine_exact;
            if let Some(id) = terrain::identifier(stream, collisions, mine)
                && let Some(suffix) = tool_suffix_for(id)
            {
                select_tool(player, suffix);
            }
        }
        if drive.need_scaffold {
            let slot = items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some(use_block) = drive.use_block {
            self.use_block = Some(use_block);
            self.use_face = drive.use_face;
        }
        self.note(drive.note);
    }

    #[allow(clippy::too_many_arguments)]
    fn tick_hunt_pathfind(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        note: &'static str,
    ) -> HuntPath {
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note,
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        self.apply_hunt_pathfind_drive(stream, collisions, player, drive);
        match outcome {
            SkillOutcome::Active => HuntPath::Active,
            SkillOutcome::Succeeded { detail } => {
                tracing::info!(%detail, position = ?feet, "Hunt pathfind skill finished");
                self.reset_hunt_pathfind();
                HuntPath::Arrived
            }
            SkillOutcome::Failed { reason } => {
                tracing::info!(%reason, position = ?feet, "Hunt pathfind skill failed");
                self.reset_hunt_pathfind();
                HuntPath::Failed("no_route")
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn go_to_with_pathfind(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        goal: [f32; 3],
        radius: f32,
        note: &'static str,
    ) -> HuntPath {
        if horizontal(feet, goal) <= radius && (feet[1] - goal[1]).abs() <= 2. {
            self.reset_hunt_pathfind();
            self.cut_bush_ahead(stream, collisions, feet, goal);
            return HuntPath::Arrived;
        }
        if let Some(step) = self.doorstep_first(feet, goal) {
            self.reset_hunt_pathfind();
            self.goal = Some(step);
            self.note("Exiting sanctuary doorway");
            return HuntPath::Active;
        }
        let retarget = self.hunt.exploring
            || self.hunt.pathfind_goal.is_none_or(|held| {
                horizontal(held, goal) > RETARGET_DISTANCE || (held[1] - goal[1]).abs() > 2.
            });
        if retarget {
            self.pathfind.start_go_to(goal, radius, now);
            self.hunt.pathfind_goal = Some(goal);
            self.hunt.exploring = false;
        }
        let path = self.tick_hunt_pathfind(stream, collisions, player, feet, now, note);
        if !matches!(path, HuntPath::Failed(_)) {
            let toward = self.goal.unwrap_or(goal);
            self.cut_bush_ahead(stream, collisions, feet, toward);
        }
        path
    }

    /// Cut a wild berry bush the next steps would walk through. A bush hurts
    /// only a moving player and breaks in one hit, so cutting costs less than
    /// crossing. Bushes near a build may be planted and are left alone.
    fn cut_bush_ahead(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        toward: [f32; 3],
    ) {
        // Picked bushes grow new berries, and a broken one does not.
        if self.mine.is_some() || self.use_block.is_some() || self.hunt.forage_block.is_some() {
            return;
        }
        let (dx, dz) = (toward[0] - feet[0], toward[2] - feet[2]);
        let length = dx.hypot(dz);
        let (dx, dz) = if length > 0.05 {
            (dx / length, dz / length)
        } else {
            (0., 0.)
        };
        let floor = (feet[1] + 0.1).floor() as i32;
        let bush = [0., 0.5, 1., 1.5]
            .into_iter()
            .filter(|step| *step <= length + 0.5)
            .flat_map(|step| [0., -0.35, 0.35].map(|side| (step, side)))
            .flat_map(|(step, side)| {
                let x = (feet[0] + dx * step - dz * side).floor() as i32;
                let z = (feet[2] + dz * step + dx * side).floor() as i32;
                [0, 1, -1].map(|up| [x, floor + up, z])
            })
            .find(|cell| {
                terrain::identifier(stream, collisions, *cell)
                    == Some("minecraft:sweet_berry_bush")
                    && !terrain::constructed_near(stream, collisions, *cell, 3)
            });
        if let Some(cell) = bush {
            tracing::info!(?cell, ?feet, "Hunt cuts a berry bush in the way");
            self.mine = Some(cell);
            self.mine_exact = true;
            self.pathfind_natural_cut = true;
            self.pathfind_placed_cut = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn explore_with_pathfind(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        note: &'static str,
    ) -> HuntPath {
        if !self.hunt.exploring {
            self.pathfind.start_explore(now);
            self.hunt.exploring = true;
            self.hunt.pathfind_goal = None;
        }
        self.tick_hunt_pathfind(stream, collisions, player, feet, now, note)
    }

    /// After three matching wool, walk them back to the adopted house before
    /// the hunt choice ends, so the wool is still held for the bed craft.
    #[allow(clippy::too_many_arguments)]
    fn carry_wool_home(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<FoodChoiceStep> {
        let home = self
            .home_entrance()
            .or_else(|| self.craft_home_anchor(self.menu_state.home))?;
        if horizontal(feet, home) <= 8. && (feet[1] - home[1]).abs() <= 4. {
            return None;
        }
        match self.go_to_with_pathfind(
            stream,
            collisions,
            player,
            feet,
            now,
            home,
            6.,
            "Hunt pathfind: carrying bed wool home",
        ) {
            HuntPath::Failed(_) => None,
            HuntPath::Active | HuntPath::Arrived => {
                self.pursue(Objective::StockFood, "Brain choice: carry bed wool home");
                self.note("Hunting: carrying bed wool home");
                Some(FoodChoiceStep::Active)
            }
        }
    }

    /// Whether the active brain choice is hunting or foraging for food.
    pub(in crate::play) fn hunting_active(&self) -> bool {
        self.active_decision
            .as_ref()
            .is_some_and(|a| matches!(a.choice.as_str(), "hunt_animals" | "forage_food"))
    }

    /// Whether a served `go_home` must take the tick from a held hunt at
    /// once. A routine return in safe daylight is not an emergency: night
    /// or an approaching dusk, the active dusk return, health at or below
    /// half, a hostile within 8 blocks, or a player attacker makes it one.
    /// A player attacker counts at any listed distance and for 60 seconds
    /// after the last damage from them, matching the threat memory the
    /// retaliation reader keeps.
    pub(in crate::play) fn go_home_is_urgent(&self, now: Duration) -> bool {
        self.dark
            || self.dusk_near
            || self.dusk_return_active
            || self.health_fraction.is_some_and(|h| h <= 0.5)
            || self.menu_state.threats.iter().any(|t| {
                t["kind"].as_str() == Some("player")
                    || t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.
            })
            || self.last_damage.as_ref().is_some_and(|(source, at)| {
                source.as_deref().is_some_and(|name| !name.is_empty())
                    && now.saturating_sub(*at) <= Duration::from_secs(60)
            })
    }

    /// One hunt owner holds the tick from the entity-id target lock until the
    /// server-confirmed drops are picked up. An emergency or the curfew ends
    /// the hold with a logged interruption.
    pub(in crate::play) fn hunt_owner_holds_tick(&mut self, now: Duration) -> bool {
        if self.hunt.owner.is_none() {
            return false;
        }
        if !self.hunting_active() {
            self.hunt.release_owner("not_hunting", now);
            return false;
        }
        let curfew = self.dark
            || self.dusk_near
            || self.dusk_return_active
            || self.menu_state.night
            || self.menu_state.storm
            || self.health_fraction.is_some_and(|h| h < 0.3);
        // escape.rs counts the hunt's own walk as emergency work, so the
        // explicit non-hunt emergencies keep the owner from cancelling itself.
        let emergency = self.flee_owner_active
            || self.securing_refuge
            || self.stepping_into_cover()
            || self.doorway_plug_active
            || self.dig_pocket_step > 0
            || self.dig_pocket_goal.is_some()
            || self.in_closed_refuge
            || self.basin_escape_active;
        if curfew || emergency {
            self.hunt.release_owner("emergency_or_curfew", now);
            return false;
        }
        true
    }

    /// Release a held hunt owner when another choice takes the tick.
    pub(in crate::play) fn release_hunt_owner(&mut self, choice: &str, now: Duration) {
        self.hunt.release_owner(choice, now);
    }

    /// Execute one tick of `eat`, `forage_food`, or `hunt_animals`.
    #[allow(clippy::too_many_arguments)]
    /// A way down off a stuck hunt cell: the home door landing when the
    /// player is above its own mouth, else the first downhill neighbour
    /// with solid ground and air above it, drops of one to three blocks.
    fn hunt_step_down_target(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> Option<([f32; 3], &'static str)> {
        if let Some(site) = &self.shelter
            && feet[1] > site.mouth[1] as f32
            && (feet[0] - (site.mouth[0] as f32 + 0.5)).hypot(feet[2] - (site.mouth[2] as f32 + 0.5))
                <= 12.
        {
            let landing = site.cell(-2, 0, 0);
            return Some((
                [
                    landing[0] as f32 + 0.5,
                    landing[1] as f32,
                    landing[2] as f32 + 0.5,
                ],
                "home_door_exit",
            ));
        }
        let (fx, fy, fz) = (
            feet[0].floor() as i32,
            feet[1].floor() as i32,
            feet[2].floor() as i32,
        );
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for drop in 1..=3 {
                let support = [fx + dx, fy - drop, fz + dz];
                let standing = support[1] + 1;
                let solid = terrain::identifier(stream, collisions, support)
                    .is_some_and(|id| id != "minecraft:air");
                let clear = terrain::identifier(stream, collisions, [support[0], standing, support[2]])
                    == Some("minecraft:air")
                    && terrain::identifier(
                        stream,
                        collisions,
                        [support[0], standing + 1, support[2]],
                    ) == Some("minecraft:air");
                if solid && clear {
                    return Some((
                        [
                            support[0] as f32 + 0.5,
                            standing as f32,
                            support[2] as f32 + 0.5,
                        ],
                        "downhill_neighbour",
                    ));
                }
            }
        }
        None
    }

    pub(super) fn execute_food_choice(
        &mut self,
        active: &menu::ActiveDecision,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
    ) -> FoodChoiceStep {
        if self.hunt.decision_key.as_deref() != active.decision_id.as_deref() {
            self.pathfind.reset();
        }
        self.hunt.reset_for_decision(active.decision_id.as_deref());
        match active.choice.as_str() {
            "eat" => self.execute_eat_choice(active, stream, player, feet, now),
            "hunt_animals" => self.execute_hunt_or_forage(
                active,
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                true,
            ),
            "forage_food" => self.execute_hunt_or_forage(
                active,
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                false,
            ),
            _ => FoodChoiceStep::Failed("unsupported_choice"),
        }
    }

    fn execute_eat_choice(
        &mut self,
        active: &menu::ActiveDecision,
        stream: &WorldStream,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> FoodChoiceStep {
        let inv = menu::inventory_snapshot(player);
        let cur_hunger = player
            .facts
            .hunger()
            .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0));
        let hunger_up = active
            .before_hunger
            .zip(cur_hunger)
            .is_some_and(|(before, now_h)| now_h > before + 0.001);
        let food_consumed = edible_count(&inv) < edible_count(&active.before_inventory);
        if hunger_up || food_consumed {
            self.eating = false;
            return FoodChoiceStep::Succeeded;
        }
        if eating_under_attack(self, stream, feet) {
            return FoodChoiceStep::Failed("threat_near");
        }
        let Some(hunger) = player.facts.hunger() else {
            return FoodChoiceStep::Failed("no_hunger_state");
        };
        if hunger.current() >= hunger.maximum() {
            return FoodChoiceStep::Failed("full");
        }
        if !player
            .facts
            .game_mode_capabilities()
            .is_some_and(|caps| caps.can_use_items)
        {
            return FoodChoiceStep::Failed("cannot_use_items");
        }
        let wanted = active.params.get("item").and_then(|v| v.as_str());
        let Some((slot, id)) =
            best_edible_food(stream, player, cur_hunger, self.health_fraction, wanted)
        else {
            return FoodChoiceStep::Failed("no_food");
        };
        self.pursue(Objective::RecoverHealth, "Brain choice: eat carried food");
        if slot >= protocol::HOTBAR_SLOT_COUNT {
            equip(player, slot, stream.local_player_runtime_id());
            self.note("Eating: moving food into hotbar");
            self.last_progress = now;
            return FoodChoiceStep::Active;
        }
        close(player);
        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().window_kind().is_some()
        {
            self.note("Eating: preparing inventory");
            return FoodChoiceStep::Active;
        }
        if equip(player, slot, stream.local_player_runtime_id()) {
            self.eating = true;
            self.note(&format!("Eating: {}", id.trim_start_matches("minecraft:")));
        } else {
            self.note("Eating: selecting food in hotbar");
        }
        self.last_progress = now;
        FoodChoiceStep::Active
    }

    /// Opportunistically eat a bite of pre-carried safe food during a long hunt
    /// or forage trip when hunger drops low, without touching newly gained drops
    /// or interrupting close-range melee.
    pub(super) fn maybe_eat_mid_trip(
        &mut self,
        active: &menu::ActiveDecision,
        stream: &WorldStream,
        player: &mut PlayerState,
        close_to_prey: bool,
    ) {
        // Another trip does not wait for the drops of the last kill.
        let hunting = matches!(active.choice.as_str(), "hunt_animals" | "forage_food");
        if close_to_prey || (hunting && self.hunt.kill_site.is_some()) {
            return;
        }
        let Some(hunger) = player.facts.hunger() else {
            return;
        };
        let frac = f32::from(hunger.current()) / f32::from(hunger.maximum()).max(1.0);
        let hp = self.health_fraction.unwrap_or(1.0);
        if frac > 0.65 && !(hp <= 0.65 && frac < 0.9) {
            return;
        }
        if !player
            .facts
            .game_mode_capabilities()
            .is_some_and(|caps| caps.can_use_items)
        {
            return;
        }
        let Some((slot, _)) = best_edible_food(stream, player, Some(frac), Some(hp), None) else {
            return;
        };
        let id = items(player)
            .find(|(s, _, _)| *s == slot)
            .map(|(_, id, _)| id.to_owned());
        if id.as_deref().is_none_or(|i| {
            !health::safe_food(i) || active.before_inventory.get(i).copied().unwrap_or(0) == 0
        }) {
            return;
        }
        if slot < protocol::HOTBAR_SLOT_COUNT
            && equip(player, slot, stream.local_player_runtime_id())
        {
            self.eating = true;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_hunt_or_forage(
        &mut self,
        active: &menu::ActiveDecision,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
        hunt_mode: bool,
    ) -> FoodChoiceStep {
        if hunt_mode && active.params.get("kind").and_then(Value::as_str) == Some("recover_drops")
            && let Some(step) = self.recover_drops(stream, collisions, player, feet, now)
        {
            return step;
        }
        let began_with_wool = *self
            .hunt
            .began_with_wool
            .get_or_insert_with(|| health::wool_of_one_colour(player) >= 3);
        let inv = menu::inventory_snapshot(player);
        // A food-kind hunt targets food animals even while the bed still
        // needs wool; the bed wool step no longer replaces that offer.
        // Bounded travel progress: a hunt with no locked target that does
        // not move for 6 seconds is stuck on its cell. Step down off it
        // through the home door or a downhill neighbour first; if that
        // also makes no progress in 10 seconds, end the trip as
        // no_progress so it cannot hold the tick for its full timeout.
        if self.hunt.target.is_none() {
            let moved = self.hunt.travel_anchor.is_some_and(|(pos, _)| {
                (feet[0] - pos[0]).hypot(feet[2] - pos[2]) > 1.0
                    || (feet[1] - pos[1]).abs() > 1.0
            });
            if moved || self.hunt.travel_anchor.is_none() {
                self.hunt.travel_anchor = Some((feet, now));
                if moved {
                    self.hunt.step_down = None;
                }
            }
            if let Some((goal, deadline)) = self.hunt.step_down {
                if now >= deadline {
                    let cell = feet.map(|v| v.floor() as i32);
                    self.events.push(serde_json::json!({
                        "kind": "hunt_trip_no_progress",
                        "cell": cell,
                        "decision_id": active.decision_id.clone(),
                    }));
                    tracing::info!(?cell, "Hunt trip made no progress off its stuck cell");
                    self.hunt.step_down = None;
                    self.hunt.travel_anchor = None;
                    return FoodChoiceStep::Failed("no_progress");
                }
                self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    goal,
                    1.0,
                    "Hunt pathfind: stepping down off a stuck cell",
                );
                return FoodChoiceStep::Active;
            }
            if self
                .hunt
                .travel_anchor
                .is_some_and(|(_, at)| now.saturating_sub(at) >= Duration::from_secs(6))
            {
                if let Some((goal, via)) = self.hunt_step_down_target(stream, collisions, feet) {
                    self.events.push(serde_json::json!({
                        "kind": "hunt_trip_step_down",
                        "from": feet,
                        "goal": goal,
                        "via": via,
                        "decision_id": active.decision_id.clone(),
                    }));
                    tracing::info!(?feet, ?goal, via, "Hunt trip stepping down off a stuck cell");
                    self.hunt.step_down = Some((goal, now + Duration::from_secs(10)));
                    self.go_to_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        goal,
                        1.0,
                        "Hunt pathfind: stepping down off a stuck cell",
                    );
                    return FoodChoiceStep::Active;
                }
                let cell = feet.map(|v| v.floor() as i32);
                self.events.push(serde_json::json!({
                    "kind": "hunt_trip_no_progress",
                    "cell": cell,
                    "decision_id": active.decision_id.clone(),
                }));
                tracing::info!(?cell, "Hunt trip stuck with no step down off its cell");
                self.hunt.travel_anchor = None;
                return FoodChoiceStep::Failed("no_progress");
            }
        } else {
            self.hunt.travel_anchor = None;
            self.hunt.step_down = None;
        }
        // Cheapest food first: anything edible already carried is
        // eaten before the hunt walks anywhere. On R106 the player
        // hunted at hunger 0.25 to 0.30 with nothing edible carried,
        // so this is a guard for the days it does carry food.
        if self.hunt.kill_site.is_none()
            && super::count(player, health::edible_food) > 0
            && player.facts.hunger().is_some_and(|h| {
                u32::from(h.current()) * 10 < u32::from(h.maximum()).max(1) * 9
            })
            && self.nourish(stream, collisions, player, feet, now, false)
        {
            return FoodChoiceStep::Active;
        }
        let food_hunt = hunt_mode
            && active.params.get("kind").and_then(Value::as_str) == Some("food");
        let want_wool = hunt_mode && !food_hunt && needs_bed_wool(player, self.camp.bed_registered);
        let more_wool_needed = want_wool && health::wool_of_one_colour(player) < 3;
        let gain_pred: fn(&str) -> bool = if hunt_mode { is_hunt_gain } else { is_forage_gain };
        // A wool hunt also collects the meat its kills drop: a sheep kill
        // that only fetches wool leaves the mutton on the ground, and the
        // player can starve beside a successful wool trip.
        let drop_pred: fn(&str) -> bool = if hunt_mode {
            is_hunt_drop
        } else {
            is_forage_drop
        };
        let gained = gained_matching(&inv, &active.before_inventory, gain_pred);
        let wool_gained = gained_matching(&inv, &active.before_inventory, is_wool);
        let carried_wool: u32 = inv
            .iter()
            .filter(|(id, _)| is_wool(id))
            .map(|(_, n)| *n)
            .sum();
        // No bank trip while an expedition is open and no new home is
        // registered: the bank target is room 0's chest, far behind the
        // line, so the start failed its target check and restarted
        // every tick (166 starts in 5 s on R114, 370 in 12 s on R115,
        // for one wool each, with no chest transfer). Carry the wool
        // for the bed instead. One start per pickup: a bank already
        // recorded does not start again until stores records its
        // terminal result.
        if hunt_mode
            && !self.dark
            && !self.camp.bed_registered
            && !self.survival.expedition.under_way()
            && self.hunt.wool_bank.is_none()
            && wool_gained
            && carried_wool > 0
            && health::wool_of_one_colour(player) < 3
            && self.owned_block_inside_home(stream, collisions, "minecraft:chest")
            && let Some(home) = self
                .home_entrance()
                .or_else(|| self.craft_home_anchor(self.menu_state.home))
        {
            let distance = horizontal(feet, home);
            self.hunt.wool_bank = Some((now, distance, carried_wool));
            self.active_decision = Some(menu::ActiveDecision {
                choice: "go_home".to_owned(),
                params: std::collections::BTreeMap::new(),
                decision_id: None,
                answered_observation_seq: None,
                started_epoch: crate::play::progress::stamp() as f64,
                started_at: now,
                timeout: menu::timeout_for("go_home", &std::collections::BTreeMap::new(), &self.menu_state, feet, player),
                started_feet: feet,
                before_health: self.health_fraction,
                before_hunger: player.facts.hunger().map(|h| {
                    f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
                }),
                before_inventory: menu::inventory_snapshot(player),
                before_monument_placed: self.camp.monument_placements.len(),
                pinned_target: None,
                started_emitted: false,
                succeeded: false,
                failure_reason: None,
            });
            self.reset_hunt_pathfind();
            self.pursue(Objective::SecureShelter, "Banking bed wool at home");
            self.note("Hunting: banking wool at home before the next sheep");
            self.home_bed_diagnostic(
                "wool_bank_trip",
                serde_json::Value::Null,
                serde_json::json!({"distance": distance, "wool": carried_wool, "result": "started"}),
                "wool_gained",
                Some(feet),
                now,
            );
            return FoodChoiceStep::Active;
        }
        // A food gain must be eaten before the choice ends: with hunger
        // falling to starvation the brain's next choice may never be "eat".
        // Consuming the carried food here is the server-confirmed hunger
        // rise the food trip exists to produce.
        // During a wool hunt that still needs more wool, do not clear target
        // or pathfind state on every tick after the first sheep's drops.
        if !more_wool_needed && edible_count(&inv) < edible_count(&active.before_inventory) {
            if hunt_mode && !began_with_wool && health::wool_of_one_colour(player) >= 3 {
                if let Some(step) = self.carry_wool_home(stream, collisions, player, feet, now) {
                    return step;
                }
            }
            self.hunt.release_owner("food_eaten", now);
            if self.low_health_hunting() {
                self.hunt_home_return(feet, now, "kill_at_low_health");
            }
            self.hunt.kill_site = None;
            self.hunt.target = None;
            self.hunt.approach_leg = None;
            self.reset_hunt_pathfind();
            return FoodChoiceStep::Succeeded;
        }
        if gained
            && self.hunt.kill_site.is_none()
            && self.hunt_target.is_none()
            && player.facts.hunger().is_some_and(|h| {
                u32::from(h.current()) * 10 < u32::from(h.maximum()).max(1) * 9
            })
            && super::count(player, health::safe_food) > 0
            && self.nourish(stream, collisions, player, feet, now, false)
        {
            return FoodChoiceStep::Active;
        }

        if gained && !more_wool_needed {
            let sibling_center = self.hunt.kill_site.map(|k| k.pos).unwrap_or(feet);
            let still_waiting = self
                .hunt
                .kill_site
                .is_none_or(|k| now.saturating_sub(k.at) < POST_KILL_MAX_WAIT);
            if still_waiting
                && let Some(drop_pos) = nearest_wild_drop(
                    stream,
                    collisions,
                    feet,
                    sibling_center,
                    KILL_DROP_RADIUS,
                    &self.rejected,
                    now,
                    drop_pred,
                )
            {
                close(player);
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    drop_pos,
                    1.2,
                    "Hunt pathfind: collecting remaining wool and food drops",
                ) {
                    HuntPath::Failed(_) => {
                        self.rejected.push((
                            drop_pos.map(|v| v.floor() as i32),
                            now + Duration::from_secs(120),
                        ));
                    }
                    HuntPath::Active | HuntPath::Arrived => {
                        if !self.drop_pickup_stalled(drop_pos, feet, now) {
                            self.pursue(
                                Objective::RecoverItems,
                                if hunt_mode {
                                    "Brain choice: collect remaining hunt drops"
                                } else {
                                    "Brain choice: collect remaining food drops"
                                },
                            );
                            self.note("Collecting remaining wool and food drops");
                            return FoodChoiceStep::Active;
                        }
                    }
                }
            }
            if hunt_mode && !began_with_wool && health::wool_of_one_colour(player) >= 3 {
                if let Some(step) = self.carry_wool_home(stream, collisions, player, feet, now) {
                    return step;
                }
            }
            self.hunt.release_owner("hunt_gain_confirmed", now);
            if self.low_health_hunting() {
                self.hunt_home_return(feet, now, "kill_at_low_health");
            }
            self.hunt.kill_site = None;
            self.hunt.target = None;
            self.hunt.approach_leg = None;
            self.reset_hunt_pathfind();
            return FoodChoiceStep::Succeeded;
        }

        if let Some(site) = self.hunt.kill_site {
            if let Some(drop_pos) = nearest_wild_drop(
                stream,
                collisions,
                feet,
                site.pos,
                KILL_DROP_RADIUS,
                &self.rejected,
                now,
                drop_pred,
            ) {
                close(player);
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    drop_pos,
                    1.2,
                    "Hunt pathfind: collecting drops from kill",
                ) {
                    HuntPath::Failed(_) => {
                        self.rejected.push((
                            drop_pos.map(|v| v.floor() as i32),
                            now + Duration::from_secs(120),
                        ));
                    }
                    HuntPath::Active | HuntPath::Arrived => {
                        if !self.drop_pickup_stalled(drop_pos, feet, now) {
                            if let Some(owner) = self.hunt.owner {
                                self.hunt.owner_stage(
                                    HuntStage::Drops,
                                    owner.runtime_id,
                                    now,
                                );
                            }
                            self.pursue(Objective::RecoverItems, "Brain choice: collect hunt drops");
                            self.note("Hunting: collecting drops from kill");
                            return FoodChoiceStep::Active;
                        }
                    }
                }
            }
            let age = now.saturating_sub(site.at);
            if age < POST_KILL_MIN_WAIT
                || (age < POST_KILL_MAX_WAIT && horizontal(feet, site.pos) > 1.5)
            {
                close(player);
                let _ = self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    site.pos,
                    1.5,
                    "Hunt pathfind: moving to kill spot for drops",
                );
                self.pursue(
                    Objective::RecoverItems,
                    "Brain choice: wait for kill drops",
                );
                self.note("Hunting: moving to kill spot for drops");
                return FoodChoiceStep::Active;
            }
            self.hunt.release_owner("no_drops_at_kill_site", now);
            self.hunt.kill_site = None;
        }

        while let Some(drop_pos) = nearest_wild_drop(
            stream,
            collisions,
            feet,
            feet,
            DROP_COLLECT_RADIUS,
            &self.rejected,
            now,
            drop_pred,
        ) {
            close(player);
            match self.go_to_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                now,
                drop_pos,
                1.2,
                "Hunt pathfind: collecting nearby wool or food drops",
            ) {
                HuntPath::Failed(_) => {
                    self.rejected.push((
                        drop_pos.map(|v| v.floor() as i32),
                        now + Duration::from_secs(120),
                    ));
                }
                HuntPath::Active | HuntPath::Arrived => {
                    if self.drop_pickup_stalled(drop_pos, feet, now) {
                        continue;
                    }
                    self.pursue(
                        Objective::RecoverItems,
                        if hunt_mode {
                            "Brain choice: collect hunt drops"
                        } else {
                            "Brain choice: collect dropped food"
                        },
                    );
                    self.note("Collecting nearby wool or food drops");
                    return FoodChoiceStep::Active;
                }
            }
        }

        if hunt_mode && !began_with_wool && health::wool_of_one_colour(player) >= 3 {
            if let Some(step) =
                self.carry_wool_home(stream, collisions, player, feet, now)
            {
                return step;
            }
            tracing::info!(
                wool_held = health::wool_of_one_colour(player),
                position = ?feet,
                "Hunt carried 3 wool home"
            );
            self.hunt.release_owner("wool_carried_home", now);
            self.hunt.kill_site = None;
            self.hunt.target = None;
            self.reset_hunt_pathfind();
            return FoodChoiceStep::Succeeded;
        }

        if !hunt_mode {
            if let Some(block) = self.hunt.forage_block {
                let valid = health::wild_food_block(stream, collisions, block).is_some()
                    && !terrain::constructed_near(stream, collisions, block, 3);
                if !valid {
                    self.hunt.berries_gone(block.map(|v| v as f32));
                    self.hunt.forage_block = None;
                    self.hunt.harvesting = None;
                    self.hunt.forage_block_since = None;
                } else if route_blocked
                    && self
                        .hunt
                        .forage_block_since
                        .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(12))
                {
                    self.rejected.push((block, now + Duration::from_secs(120)));
                    self.hunt.forage_block = None;
                    self.hunt.forage_block_since = None;
                }
            }
            if self.hunt.forage_block.is_none()
                && let Some((cell, _)) =
                    nearest_wild_food_block(stream, collisions, feet, &self.rejected, now)
            {
                self.hunt.forage_block = Some(cell);
                self.hunt.note_berries(cell.map(|v| v as f32));
                self.hunt.forage_block_since = Some(now);
            }
            if let Some(cell) = self.hunt.forage_block
                && let Some(use_right_click) = health::wild_food_block(stream, collisions, cell)
            {
                close(player);
                if use_right_click {
                    let stand = berry_stand_position(stream, collisions, cell, feet);
                    let approach = if horizontal(feet, stand) > 8. || (stand[1] - feet[1]).abs() > 2. {
                        trip_leg(stream, collisions, feet, stand, &self.rejected, now).unwrap_or(stand)
                    } else {
                        stand
                    };
                    match self.go_to_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        approach,
                        1.5,
                        "Hunt pathfind: walking to wild berries",
                    ) {
                        HuntPath::Failed(_) => {
                            self.rejected.push((cell, now + Duration::from_secs(120)));
                            self.hunt.forage_block = None;
                            self.hunt.forage_block_since = None;
                        }
                        HuntPath::Arrived
                            if horizontal(feet, stand) <= 1.8
                                && (feet[1] - stand[1]).abs() <= 2. =>
                        {
                            let since = match self.hunt.harvesting {
                                Some((bush, since)) if bush == cell => since,
                                _ => now,
                            };
                            self.hunt.harvesting = Some((cell, since));
                            // The bush is still ripe, so no click has reached it.
                            if now.saturating_sub(since) >= HARVEST_PATIENCE {
                                tracing::info!(?cell, ?feet, "Leaving a berry bush out of view");
                                self.rejected.push((cell, now + Duration::from_secs(120)));
                                self.hunt.harvesting = None;
                                self.hunt.forage_block = None;
                                self.hunt.forage_block_since = None;
                                return FoodChoiceStep::Active;
                            }
                            self.use_block = Some((cell, false));
                            self.pursue(Objective::StockFood, "Brain choice: harvest wild berries");
                            self.note("Foraging: harvesting ripe wild berries");
                            return FoodChoiceStep::Active;
                        }
                        HuntPath::Arrived | HuntPath::Active => {
                            self.hunt.harvesting = None;
                            self.pursue(Objective::StockFood, "Brain choice: harvest wild berries");
                            self.note("Foraging: walking to ripe wild berries");
                            return FoodChoiceStep::Active;
                        }
                    }
                } else {
                    let stand = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
                    let approach = if horizontal(feet, stand) > 8. || (stand[1] - feet[1]).abs() > 2. {
                        trip_leg(stream, collisions, feet, stand, &self.rejected, now).unwrap_or(stand)
                    } else {
                        stand
                    };
                    match self.go_to_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        approach,
                        2.5,
                        "Hunt pathfind: walking to wild melon",
                    ) {
                        HuntPath::Failed(_) => {
                            self.rejected.push((cell, now + Duration::from_secs(120)));
                            self.hunt.forage_block = None;
                            self.hunt.forage_block_since = None;
                        }
                        HuntPath::Arrived
                            if horizontal(feet, stand) <= 2.5
                                && (feet[1] - stand[1]).abs() <= 2. =>
                        {
                            select_tool(player, "_axe");
                            self.mine = Some(cell);
                            self.mine_exact = true;
                            self.pursue(Objective::StockFood, "Brain choice: harvest wild melon");
                            self.note("Foraging: harvesting wild melon");
                            return FoodChoiceStep::Active;
                        }
                        HuntPath::Arrived | HuntPath::Active => {
                            self.pursue(Objective::StockFood, "Brain choice: harvest wild melon");
                            self.note("Foraging: walking to wild melon");
                            return FoodChoiceStep::Active;
                        }
                    }
                }
            }
        }

        let home = self.menu_state.home;
        if want_wool
            && self
                .hunt
                .target
                .as_ref()
                .is_some_and(|t| t.kind != "minecraft:sheep")
        {
            self.hunt.release_owner("wool_target_required", now);
            self.hunt.target = None;
            self.hunt.approach_leg = None;
            self.hunt.approach = None;
            self.hunt.route_blocked_since = None;
        }
        if let Some(tracked) = self.hunt.target.clone() {
            match stream.authority().actor(tracked.runtime_id) {
                None => {
                    if tracked.was_close {
                        self.hunt.owner_stage(
                            HuntStage::KillConfirmed,
                            tracked.runtime_id,
                            now,
                        );
                        self.hunt.target = None;
                        self.hunt.approach_leg = None;
                        self.hunt.approach = None;
                        self.hunt.route_blocked_since = None;
                        self.hunt.kill_site = Some(KillSite {
                            pos: tracked.last_pos,
                            at: now,
                        });
                        let _ = self.go_to_with_pathfind(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            tracked.last_pos,
                            1.5,
                            "Hunt pathfind: collecting drops from kill",
                        );
                        self.pursue(Objective::RecoverItems, "Brain choice: collect kill drops");
                        self.note(&format!(
                            "Hunting: {} killed, collecting drops",
                            tracked.kind.trim_start_matches("minecraft:")
                        ));
                        return FoodChoiceStep::Active;
                    }
                    let missing_since = tracked.missing_since.unwrap_or(now);
                    if now.saturating_sub(missing_since) < MISSING_GRACE {
                        if let Some(t) = self.hunt.target.as_mut() {
                            t.missing_since = Some(missing_since);
                        }
                        match self.go_to_with_pathfind(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            tracked.last_pos,
                            MELEE_RANGE,
                            "Hunt pathfind: chasing last seen animal position",
                        ) {
                            HuntPath::Failed(_) => {
                                self.goal = Some(tracked.last_pos);
                            }
                            HuntPath::Active | HuntPath::Arrived => {}
                        }
                        self.pursue(
                            Objective::StockFood,
                            if hunt_mode {
                                "Brain choice: hunt wild animal"
                            } else {
                                "Brain choice: hunt wild animal for food"
                            },
                        );
                        self.note(&format!(
                            "Hunting: approaching {}",
                            tracked.kind.trim_start_matches("minecraft:")
                        ));
                        return FoodChoiceStep::Active;
                    }
                    self.hunt.release_owner("target_lost", now);
                    self.hunt.target = None;
                    self.hunt.approach_leg = None;
                    self.hunt.approach = None;
                    self.hunt.route_blocked_since = None;
                }
                Some(actor) if actor.life().dead => {
                    self.hunt.owner_stage(
                        HuntStage::KillConfirmed,
                        tracked.runtime_id,
                        now,
                    );
                    tracing::info!(
                        kind = %tracked.kind,
                        actor = tracked.runtime_id,
                        position = ?actor.position,
                        wool_held = health::wool_of_one_colour(player),
                        "Hunt kill confirmed, collecting drops"
                    );
                    let pos = actor.position;
                    self.hunt.target = None;
                    self.hunt.approach_leg = None;
                    self.hunt.approach = None;
                    self.hunt.route_blocked_since = None;
                    self.hunt.kill_site = Some(KillSite { pos, at: now });
                    let _ = self.go_to_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        pos,
                        1.5,
                        "Hunt pathfind: collecting drops from kill",
                    );
                    self.pursue(Objective::RecoverItems, "Brain choice: collect kill drops");
                    self.note(&format!(
                        "Hunting: {} killed, collecting drops",
                        tracked.kind.trim_start_matches("minecraft:")
                    ));
                    return FoodChoiceStep::Active;
                }
                Some(actor) => {
                    let hdist = horizontal(feet, actor.position);
                    let dy = (actor.position[1] - feet[1]).abs();
                    if hdist > MELEE_RANGE && self.hunt_hostile_close() {
                        self.hunt.release_owner("hostile_close", now);
                        self.hunt.target = None;
                        self.hunt.approach_leg = None;
                        self.hunt.approach = None;
                        self.hunt.route_blocked_since = None;
                        if self.low_health_hunting() {
                            self.hunt_home_return(feet, now, "low_health_hostile_close");
                        }
                        return FoodChoiceStep::Failed("hostile_close");
                    }
                    let still_allowed = still_roaming(stream, collisions, actor)
                        && if want_wool {
                            self.wool_in_range(actor.position)
                        } else {
                            hdist <= self.supply_trip_radius() + 8.
                                && dy <= animal_vertical_limit(home, feet) + 4.
                        };
                    if !still_allowed {
                        // Drop a target that left the hunt rules, but do not
                        // hide a still-loaded animal from the next scan.
                        tracing::info!(
                            kind = %tracked.kind,
                            position = ?actor.position,
                            hdist,
                            dy,
                            "Hunt target left the hunt rules"
                        );
                        self.hunt.release_owner("target_left_rules", now);
                        self.hunt.target = None;
                        self.hunt.approach_leg = None;
                        self.hunt.approach = None;
                        self.hunt.route_blocked_since = None;
                    } else {
                        let stalled = match &mut self.hunt.approach {
                            Some((id, best, since)) if *id == actor.runtime_id => {
                                if hdist < *best - 1. || hdist <= 4. {
                                    *best = hdist;
                                    *since = now;
                                    false
                                } else {
                                    now.saturating_sub(*since) > APPROACH_GIVEUP
                                }
                            }
                            _ => {
                                self.hunt.approach = Some((actor.runtime_id, hdist, now));
                                false
                            }
                        };
                        let blocked_long = if route_blocked && hdist > 4.5 {
                            let since = *self.hunt.route_blocked_since.get_or_insert(now);
                            now.saturating_sub(since) >= APPROACH_GIVEUP
                        } else {
                            self.hunt.route_blocked_since = None;
                            false
                        };
                        if stalled || blocked_long {
                            // Pathfind or the observer made no closer progress.
                            // Mark this animal unreachable and try another.
                            self.drop_unreachable_animal(actor.runtime_id, now);
                        }
                        if let Some(t) = self.hunt.target.as_mut() {
                            t.last_pos = actor.position;
                            t.missing_since = None;
                            if distance3(feet, actor.position) <= 6. {
                                t.was_close = true;
                            }
                        }
                        if tracked.kind == "minecraft:sheep" {
                            self.hunt.note_sheep(actor.position);
                        }
                        // Keep this animal unless a loaded sheep, or a
                        // reachable stand, is a better food or wool target.
                        if let Some(better) = pick_live_animal(
                            stream, collisions, self, player, feet, home, now, want_wool,
                        ) && better.runtime_id != actor.runtime_id
                        {
                            let better_kind = actor_kind_str(better);
                            let sheep_now = better_kind == "minecraft:sheep"
                                && tracked.kind != "minecraft:sheep";
                            let current_stand = health::relocation_standing_cell(
                                stream,
                                collisions,
                                actor.position,
                            );
                            let better_stand = health::relocation_standing_cell(
                                stream,
                                collisions,
                                better.position,
                            );
                            if sheep_now || (current_stand.is_none() && better_stand.is_some()) {
                                self.hunt.note_wild(better.runtime_id);
                                self.hunt.lock_owner(better.runtime_id, now);
                                self.hunt.target = Some(TrackedPrey {
                                    runtime_id: better.runtime_id,
                                    kind: better_kind.to_owned(),
                                    last_pos: better.position,
                                    was_close: horizontal(feet, better.position) <= 6.,
                                    missing_since: None,
                                });
                                self.hunt.approach =
                                    Some((better.runtime_id, horizontal(feet, better.position), now));
                                self.hunt.approach_leg = None;
                                self.hunt.route_blocked_since = None;
                                self.reset_hunt_pathfind();
                            }
                        }
                    }
                }
            }
        }

        for _ in 0..4 {
            if self.hunt.target.is_none() {
                // One owner keeps a hunt until a kill, a real threat or
                // the daylight deadline. A listed hostile within 16 m
                // is that threat: it blocks a new lock, and after a
                // flee ends a hunt a 20 s break stops the immediate
                // re-approach the owner watched cycling on R106.
                if self.hunt_hostile_close() {
                    if self.low_health_hunting() {
                        self.hunt_home_return(feet, now, "low_health_hostile_close");
                    }
                    return FoodChoiceStep::Failed("hostile_close");
                }
                if self.hunt.flee_break_until.is_some_and(|until| now < until) {
                    return FoodChoiceStep::Failed("hunt_flee_break");
                }
                if self.low_health_hunting() && want_wool {
                    self.hunt_home_return(feet, now, "low_health_wool_trip");
                    return FoodChoiceStep::Failed("low_health_wool_trip");
                }
            }
            if self.hunt.target.is_none()
                && let Some(animal) = if self.expedition_hunt.is_some() && !want_wool {
                    self.pick_expedition_target(stream, collisions, player, feet, home, now)
                        .map(|(animal, _, _)| animal)
                } else {
                    pick_live_animal(stream, collisions, self, player, feet, home, now, want_wool)
                }
            {
                // Near home the guard measures from home, where
                // the hunt must return. On an expedition home is
                // hundreds of metres away and the pocket is dug
                // where the hunt ends, so the reach that matters
                // is from the player: 30 m inside the 45 s bound.
                // On R121 this guard, measured from home, failed
                // every expedition hunt within a tick.
                let too_far = if self.survival.expedition.under_way() {
                    horizontal(feet, animal.position) > 30.
                } else {
                    self.distance_from_home(animal.position)
                        .is_some_and(|d| d > 24.)
                };
                if self.low_health_hunting() && too_far {
                    tracing::info!(
                        actor = animal.runtime_id,
                        position = ?animal.position,
                        distance = horizontal(feet, animal.position),
                        "Low-health hunt: animal too far to reach"
                    );
                    return FoodChoiceStep::Failed("low_health_far_target");
                }
                let hdist = horizontal(feet, animal.position);
                tracing::info!(
                    kind = actor_kind_str(animal),
                    actor = animal.runtime_id,
                    distance = hdist,
                    want_wool,
                    wool_held = health::wool_of_one_colour(player),
                    "Hunt target acquired"
                );
                self.hunt.note_wild(animal.runtime_id);
                self.hunt.lock_owner(animal.runtime_id, now);
                self.hunt.target = Some(TrackedPrey {
                    runtime_id: animal.runtime_id,
                    kind: actor_kind_str(animal).to_owned(),
                    last_pos: animal.position,
                    was_close: hdist <= 6.,
                    missing_since: None,
                });
                self.hunt.approach = Some((animal.runtime_id, hdist, now));
                self.hunt.route_blocked_since = None;
                self.hunt.search_trip = None;
            }

            let Some(tracked) = self.hunt.target.clone() else {
                break;
            };
            let Some(actor) = stream.authority().actor(tracked.runtime_id) else {
                break;
            };
            let hdist = horizontal(feet, actor.position);
            let dy = (actor.position[1] - feet[1]).abs();
            // In water the route ends at the surface above the animal, so
            // swim straight down to it.
            let in_water = |p: [f32; 3]| {
                terrain::identifier(stream, collisions, p.map(|v| v.floor() as i32))
                    .is_some_and(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"))
            };
            let swim_to_prey = hdist <= MELEE_RANGE
                && dy > 1.
                && dy <= 6.
                && in_water(feet)
                && in_water(actor.position);
            let close_to_prey = (hdist <= MELEE_RANGE && dy <= 2.) || swim_to_prey;
            if close_to_prey {
                let since = match self.hunt.in_reach {
                    Some((id, since)) if id == actor.runtime_id && !actor.hurt_overlay_active() => {
                        since
                    }
                    _ => now,
                };
                self.hunt.in_reach = Some((actor.runtime_id, since));
                if now.saturating_sub(since) > NO_HIT_GIVEUP {
                    tracing::info!(
                        actor = actor.runtime_id,
                        ?feet,
                        position = ?actor.position,
                        "Hunt stood in reach of an animal without a hit"
                    );
                    self.hunt.in_reach = None;
                    self.drop_unreachable_animal(actor.runtime_id, now);
                    continue;
                }
            }

            if self.home_adopted
                && !self.home_revoked
                && self.shelter.as_ref().is_some_and(|site| site.contains(feet))
                && let Some(exit) = self.home_exit(stream, collisions, feet)
                && horizontal(feet, exit) > 1.
            {
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    exit,
                    1.5,
                    "Hunt pathfind: leaving home toward prey",
                ) {
                    HuntPath::Failed(_) => {}
                    HuntPath::Active | HuntPath::Arrived => {
                        self.pursue(
                            Objective::StockFood,
                            "Brain choice: leave home to hunt wild animal",
                        );
                        self.note("Hunting: walking out of home toward prey");
                        return FoodChoiceStep::Active;
                    }
                }
            }

            if close_to_prey {
                self.hunt_target = Some(actor.runtime_id);
                close(player);
                if !swim_to_prey && drop_ahead(stream, collisions, feet, actor.position) {
                    // Straight at the animal would step into a hole. Take a
                    // planned route round it, or stand still and swing.
                    let stand = animal_stand(stream, collisions, actor.position);
                    if let HuntPath::Failed(_) = self.go_to_with_pathfind(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        stand,
                        1.5,
                        "Hunt pathfind: walking round a drop to the animal",
                    ) {
                        self.goal = Some(feet);
                    }
                } else {
                    self.reset_hunt_pathfind();
                    // Inside the animal every step turns the aim, so stand
                    // still and swing from there.
                    self.goal = Some(if !swim_to_prey && hdist <= STAND_AND_SWING {
                        feet
                    } else {
                        actor.position
                    });
                    self.pathfind_close = swim_to_prey;
                    self.cut_bush_ahead(stream, collisions, feet, actor.position);
                }
                select_best_weapon(player, stream);
            } else {
                self.hunt_target = None;
                let stand = animal_stand(stream, collisions, actor.position);
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    stand,
                    MELEE_RANGE,
                    "Hunt pathfind: approaching wild animal",
                ) {
                    HuntPath::Failed(_) => {
                        self.drop_unreachable_animal(actor.runtime_id, now);
                        continue;
                    }
                    HuntPath::Arrived => {
                        close(player);
                        self.goal = Some(stand);
                        select_best_weapon(player, stream);
                    }
                    HuntPath::Active => {
                        if let Some(cell) = self.mine
                            && self.hunt.digs_for(actor.runtime_id, cell) > MAX_DIGS_PER_ANIMAL
                        {
                            tracing::info!(
                                actor = actor.runtime_id,
                                ?feet,
                                position = ?actor.position,
                                "Hunt stops a long dig toward an animal"
                            );
                            self.mine = None;
                            self.drop_unreachable_animal(actor.runtime_id, now);
                            continue;
                        }
                        // The route picks what it needs in hand for a cut or a
                        // block. Taking the sword on the same tick changed the
                        // hand on every tick, and the cut never started.
                        if self.mine.is_none() && self.use_block.is_none() {
                            select_best_weapon(player, stream);
                        }
                    }
                }
            }
            if self.mine.is_none() && self.use_block.is_none() {
                self.maybe_eat_mid_trip(active, stream, player, close_to_prey);
            }
            self.pursue(
                Objective::StockFood,
                if hunt_mode {
                    "Brain choice: hunt wild animal"
                } else {
                    "Brain choice: hunt wild animal for food"
                },
            );
            let label = tracked.kind.trim_start_matches("minecraft:");
            self.note(&format!(
                "Hunting: {} {label}",
                if close_to_prey { "attacking" } else { "approaching" }
            ));
            return FoodChoiceStep::Active;
        }

        if self.hunt.target.is_none()
            && if want_wool {
                loaded_sheep_present(stream, collisions, player, feet, home)
            } else {
                loaded_food_animal_present(stream, collisions, feet, home)
            }
            && pick_live_animal(stream, collisions, self, player, feet, home, now, want_wool)
                .is_none()
            && (hunt_mode
                || nearest_wild_food_block(stream, collisions, feet, &self.rejected, now).is_none())
        {
            return FoodChoiceStep::Failed("no_reachable_target");
        }

        if self.home_adopted
            && !self.home_revoked
            && self.shelter.as_ref().is_some_and(|site| site.contains(feet))
            && !self.hunt.home_exit_done
            && let Some(exit) =
                self.hunt.home_exit.or_else(|| self.home_exit(stream, collisions, feet))
            && horizontal(feet, exit) > 1.
        {
            self.hunt.home_exit = Some(exit);
            match self.go_to_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                now,
                exit,
                1.5,
                "Hunt pathfind: leaving home to search for animals",
            ) {
                HuntPath::Failed(_) | HuntPath::Arrived => self.hunt.home_exit_done = true,
                HuntPath::Active => {
                    self.pursue(
                        Objective::StockFood,
                        "Brain choice: leave home to search for animals",
                    );
                    self.note("Hunting: leaving home to search open ground");
                    return FoodChoiceStep::Active;
                }
            }
        }

        if want_wool {
            // Stop the search on the first live sighting. The target loop
            // above already locked it by entity id on this tick.
            if self.hunt.target.is_some() {
                self.hunt.search_leg = None;
                return FoodChoiceStep::Active;
            }
            if let Some(prev) = self.hunt.search_leg
                && horizontal(feet, prev) <= 6.
            {
                self.hunt.note_crossed(prev);
                self.hunt.search_leg = None;
            }
            let goal = self.hunt.search_leg.filter(|leg| horizontal(feet, *leg) > 6.).or_else(|| {
                let leg = search_leg_goal(stream, collisions, self, feet, now)?;
                self.hunt.commit_search_leg(leg);
                Some(leg)
            });
            if let Some(goal) = goal {
                if !self.home_by_dark(feet, goal) || !self.wool_in_range(goal) {
                    self.hunt.release_owner("too_late_in_day", now);
                    self.hunt.search_leg = None;
                    self.reset_hunt_pathfind();
                    return FoodChoiceStep::Failed("too_late_in_day");
                }
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    goal,
                    6.,
                    "Hunt pathfind: bounded outward leg for sheep",
                ) {
                    HuntPath::Failed(_) => {
                        self.hunt.search_leg = None;
                        self.hunt.note_searched(goal);
                    }
                    HuntPath::Arrived => {
                        self.hunt.search_leg = None;
                        self.hunt.note_searched(goal);
                    }
                    HuntPath::Active => {
                        self.maybe_eat_mid_trip(active, stream, player, false);
                        self.pursue(Objective::StockFood, "Brain choice: travel for bed wool");
                        self.note("Hunting: deliberate outward search leg for sheep");
                        return FoodChoiceStep::Active;
                    }
                }
            }
            // No grass leg only means the loaded ground is searched, not
            // that no sheep exists: fall through to the explore walk below.
            if !self.hunt.search_logged {
                self.hunt.search_logged = true;
                tracing::info!(
                    position = ?feet,
                    home_distance = self.distance_from_home(feet),
                    searched = self.hunt.searched.len(),
                    loaded_sheep = loaded_sheep_present(stream, collisions, player, feet, home),
                    loaded_food_animal = loaded_food_animal_present(stream, collisions, feet, home),
                    wool_held = health::wool_of_one_colour(player),
                    "Hunt search diagnostic: no sheep acquired, exploring"
                );
            }
        }

        if !want_wool {
            // Stop the search on the first live sighting. The target loop
            // above already locked it by entity id on this tick.
            if self.hunt.target.is_some() {
                self.hunt.search_leg = None;
                return FoodChoiceStep::Active;
            }
            // A remembered sighting is a decaying hint. The first visit that
            // finds nothing deletes it instead of sending another trip there.
            if let Some(hint) = self.sightings.nearest_sighting(stream, collisions, feet, now)
                && horizontal(feet, hint) <= 10.
            {
                tracing::info!(?hint, "Hunt sighting hint visited and empty, deleting");
                self.sightings.forget_visited(stream.current_dimension(), hint);
            }
            if let Some(prev) = self.hunt.search_leg
                && horizontal(feet, prev) <= 6.
            {
                self.hunt.note_crossed(prev);
                self.hunt.search_leg = None;
            }
            let pos = self.hunt.search_leg.filter(|leg| horizontal(feet, *leg) > 6.).or_else(|| {
                let leg = search_leg_goal(stream, collisions, self, feet, now)?;
                self.hunt.commit_search_leg(leg);
                Some(leg)
            });
            if let Some(pos) = pos {
                if !self.home_by_dark(feet, pos) || !self.within_material_radius(pos) {
                    self.hunt.release_owner("too_late_in_day", now);
                    self.hunt.search_leg = None;
                    self.reset_hunt_pathfind();
                    return FoodChoiceStep::Failed("too_late_in_day");
                }
                match self.go_to_with_pathfind(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    pos,
                    6.,
                    "Hunt pathfind: bounded outward search leg",
                ) {
                    HuntPath::Failed(_) => {
                        self.hunt.search_leg = None;
                        self.hunt.note_searched(pos);
                    }
                    HuntPath::Arrived => {
                        self.hunt.search_leg = None;
                        self.hunt.note_searched(pos);
                    }
                    HuntPath::Active => {
                        self.maybe_eat_mid_trip(active, stream, player, false);
                        self.pursue(
                            Objective::StockFood,
                            if hunt_mode {
                                "Brain choice: search open ground for sheep and food animals"
                            } else {
                                "Brain choice: search open ground for wild food"
                            },
                        );
                        self.note(if hunt_mode {
                            "Hunting: deliberate outward search leg"
                        } else {
                            "Foraging: deliberate outward search leg"
                        });
                        return FoodChoiceStep::Active;
                    }
                }
            }
        }

        close(player);
        match self.explore_with_pathfind(
            stream,
            collisions,
            player,
            feet,
            now,
            if hunt_mode {
                "Hunt pathfind: exploring for sheep and food animals"
            } else {
                "Hunt pathfind: exploring for wild food"
            },
        ) {
            HuntPath::Failed(_) => {
                self.reset_hunt_pathfind();
                let live_food = pick_live_animal(
                    stream, collisions, self, player, feet, home, now, want_wool,
                )
                .is_some();
                let loaded_food = if want_wool {
                    loaded_sheep_present(stream, collisions, player, feet, home)
                } else {
                    loaded_food_animal_present(stream, collisions, feet, home)
                };
                let visible_block = nearest_wild_food_block(
                    stream,
                    collisions,
                    feet,
                    &self.rejected,
                    now,
                )
                .is_some();
                let visible_drop = nearest_wild_drop(
                    stream,
                    collisions,
                    feet,
                    feet,
                    DROP_COLLECT_RADIUS,
                    &self.rejected,
                    now,
                    drop_pred,
                )
                .is_some();
                if live_food || visible_block || visible_drop {
                    self.pursue(
                        Objective::StockFood,
                        if hunt_mode {
                            "Brain choice: hunt wild animal"
                        } else {
                            "Brain choice: hunt wild animal for food"
                        },
                    );
                    self.note(if hunt_mode {
                        "Hunting: retrying a visible food animal"
                    } else {
                        "Foraging: retrying a visible food source"
                    });
                    FoodChoiceStep::Active
                } else if loaded_food {
                    FoodChoiceStep::Failed("no_reachable_target")
                } else {
                    FoodChoiceStep::Failed(if hunt_mode {
                        "no_target"
                    } else {
                        "no_food_source"
                    })
                }
            }
            HuntPath::Arrived | HuntPath::Active => {
                self.maybe_eat_mid_trip(active, stream, player, false);
                self.pursue(
                    Objective::StockFood,
                    if hunt_mode {
                        "Brain choice: search open ground for sheep and food animals"
                    } else {
                        "Brain choice: search open ground for wild food"
                    },
                );
                self.note(if hunt_mode {
                    "Hunting: exploring for sheep and food animals"
                } else {
                    "Foraging: exploring for wild food"
                });
                FoodChoiceStep::Active
            }
        }
    }
}
