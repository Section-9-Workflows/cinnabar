//! Hunting wild animals for wool and meat, foraging natural food, and eating.
//!
//! Keeps every animal, drop, and berry check behind the same guarded-build
//! rules: players, tamed or named mobs, babies, and animals inside pens or
//! constructed builds are never targeted.
mod scan;
pub(super) use scan::{observe_animals, wild_animal_allowed};

use super::{
    Gear, Objective, close, equip, health, items, menu, select_tool, terrain,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use scan::{
    HUNT_SCAN_RADIUS, HUNT_TRIP_LEG, actor_kind_str, animal_vertical_limit,
    berry_stand_position, best_edible_food, distance3, horizontal,
    is_underground, nearest_wild_drop, nearest_wild_food_block, needs_bed_wool,
    outward_search_goal, pick_live_animal, trip_leg,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// Maximum horizontal distance to collect dropped food, wool, or leather.
const DROP_COLLECT_RADIUS: f32 = 16.;
/// Radius around a kill site to finish collecting remaining drops.
const KILL_DROP_RADIUS: f32 = 10.;
/// Minimum time to wait at a kill site so Bedrock's death animation finishes
/// and drops spawn before concluding the kill yielded nothing.
const POST_KILL_MIN_WAIT: Duration = Duration::from_secs(3);
/// Maximum time spent collecting drops from a single kill site.
const POST_KILL_MAX_WAIT: Duration = Duration::from_secs(12);
/// Maximum duration for one outward search trip before choosing another goal.
const SEARCH_TRIP_TIMEOUT: Duration = Duration::from_secs(180);
/// Give up on an animal if approach makes no closer progress for this long.
const APPROACH_GIVEUP: Duration = Duration::from_secs(25);
/// Cooldown before retrying an unreachable animal.
const ANIMAL_AVOID_TTL: Duration = Duration::from_secs(120);

/// Result of one tick executing `eat`, `forage_food`, or `hunt_animals`.
pub(super) enum FoodChoiceStep {
    Active,
    Succeeded,
    Failed(&'static str),
}

#[derive(Clone, Debug)]
struct TrackedPrey {
    runtime_id: u64,
    kind: String,
    last_pos: [f32; 3],
    was_close: bool,
}

#[derive(Clone, Copy, Debug)]
struct KillSite {
    pos: [f32; 3],
    at: Duration,
}

#[derive(Default)]
pub(super) struct HuntState {
    target: Option<TrackedPrey>,
    /// Committed short travel leg toward a far live animal: (runtime_id, leg, started_at).
    approach_leg: Option<(u64, [f32; 3], Duration)>,
    kill_site: Option<KillSite>,
    search_trip: Option<([f32; 3], [f32; 3], Duration)>,
    unreachable_animals: Vec<(u64, Duration)>,
    approach: Option<(u64, f32, Duration)>,
    route_blocked_since: Option<Duration>,
    forage_block: Option<[i32; 3]>,
    forage_block_since: Option<Duration>,
    decision_key: Option<String>,
}

impl HuntState {
    fn reset_for_decision(&mut self, key: Option<&str>) {
        if self.decision_key.as_deref() != key {
            let avoid = std::mem::take(&mut self.unreachable_animals);
            *self = Self {
                unreachable_animals: avoid,
                decision_key: key.map(str::to_owned),
                ..Self::default()
            };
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
) {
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

    let live_hunt = pick_live_animal(stream, collisions, gear, player, feet, state.home, now, true);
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
        is_hunt_drop,
    );
    // Below the natural regeneration threshold, commit to a whole food trip
    // even with no animal in view. A short leg is enough to leave the built
    // pocket and reach natural ground where animals and berries spawn.
    let search_goal = (starving || want_wool)
        .then(|| outward_search_goal(stream, collisions, gear, feet, now))
        .flatten();

    if let Some(animal) = live_hunt {
        let kind = actor_kind_str(animal);
        let reason = if kind == "minecraft:sheep" {
            "Wild sheep within range"
        } else {
            "Wild food animal within range"
        };
        add("hunt_animals", reason, json!({}), Some(animal.position));
    } else if let Some(drop_pos) = hunt_drop {
        add(
            "hunt_animals",
            "Wool or meat drops within range",
            json!({}),
            Some(drop_pos),
        );
    } else if let Some(pos) = sighting {
        add(
            "hunt_animals",
            "Remembered wild animal sighting",
            json!({}),
            Some(pos),
        );
    } else if let Some(goal) = search_goal.filter(|_| want_wool || want_food) {
        add(
            "hunt_animals",
            if want_wool {
                "Search open ground for wild sheep for bed wool"
            } else {
                "Hungry below regeneration threshold, search open ground for wild food animals"
            },
            json!({}),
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
    } else if let Some(animal) = live_hunt {
        add(
            "forage_food",
            "Wild food animal within range",
            json!({}),
            Some(animal.position),
        );
    } else if let Some(pos) = sighting {
        add(
            "forage_food",
            "Remembered food animal sighting",
            json!({}),
            Some(pos),
        );
    } else if let Some(goal) = search_goal.filter(|_| want_food) {
        add(
            "forage_food",
            "Hungry below regeneration threshold, search open ground for wild food",
            json!({}),
            Some(goal),
        );
    }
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

impl Gear {
    /// Whether the active brain choice is hunting or foraging for food.
    pub(in crate::play) fn hunting_active(&self) -> bool {
        self.active_decision
            .as_ref()
            .is_some_and(|a| matches!(a.choice.as_str(), "hunt_animals" | "forage_food"))
    }

    /// Execute one tick of `eat`, `forage_food`, or `hunt_animals`.
    #[allow(clippy::too_many_arguments)]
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
        self.hunt.reset_for_decision(active.decision_id.as_deref());
        match active.choice.as_str() {
            "eat" => self.execute_eat_choice(active, stream, player, now),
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
    fn maybe_eat_mid_trip(
        &mut self,
        active: &menu::ActiveDecision,
        stream: &WorldStream,
        player: &mut PlayerState,
        close_to_prey: bool,
    ) {
        if close_to_prey || self.hunt.kill_site.is_some() {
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
        let inv = menu::inventory_snapshot(player);
        let gain_pred: fn(&str) -> bool = if hunt_mode { is_hunt_gain } else { is_forage_gain };
        let drop_pred: fn(&str) -> bool = if hunt_mode { is_hunt_drop } else { is_forage_drop };
        let gained = gained_matching(&inv, &active.before_inventory, gain_pred);
        // A food gain must be eaten before the choice ends: with hunger
        // falling to starvation the brain's next choice may never be "eat".
        // Consuming the carried food here is the server-confirmed hunger
        // rise the food trip exists to produce.
        if edible_count(&inv) < edible_count(&active.before_inventory) {
            self.hunt.kill_site = None;
            self.hunt.target = None;
            self.hunt.approach_leg = None;
            return FoodChoiceStep::Succeeded;
        }
        if gained
            && player.facts.hunger().is_some_and(|h| {
                u32::from(h.current()) * 10 < u32::from(h.maximum()).max(1) * 9
            })
            && super::count(player, health::safe_food) > 0
            && self.nourish(stream, collisions, player, feet, now, false)
        {
            return FoodChoiceStep::Active;
        }

        if gained {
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
                self.goal = Some(drop_pos);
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
            self.hunt.kill_site = None;
            self.hunt.target = None;
            self.hunt.approach_leg = None;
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
                self.goal = Some(drop_pos);
                self.pursue(Objective::RecoverItems, "Brain choice: collect hunt drops");
                self.note("Hunting: collecting drops from kill");
                return FoodChoiceStep::Active;
            }
            let age = now.saturating_sub(site.at);
            if age < POST_KILL_MIN_WAIT
                || (age < POST_KILL_MAX_WAIT && horizontal(feet, site.pos) > 1.5)
            {
                close(player);
                self.goal = Some(site.pos);
                self.pursue(
                    Objective::RecoverItems,
                    "Brain choice: wait for kill drops",
                );
                self.note("Hunting: moving to kill spot for drops");
                return FoodChoiceStep::Active;
            }
            self.hunt.kill_site = None;
        }

        if let Some(drop_pos) = nearest_wild_drop(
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
            self.goal = Some(drop_pos);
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

        if !hunt_mode {
            if let Some(block) = self.hunt.forage_block {
                let valid = health::wild_food_block(stream, collisions, block).is_some()
                    && !terrain::constructed_near(stream, collisions, block, 3);
                if !valid {
                    self.hunt.forage_block = None;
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
                self.hunt.forage_block_since = Some(now);
            }
            if let Some(cell) = self.hunt.forage_block
                && let Some(use_right_click) = health::wild_food_block(stream, collisions, cell)
            {
                close(player);
                if use_right_click {
                    self.goal = Some(berry_stand_position(stream, collisions, cell, feet));
                    self.use_block = Some((cell, false));
                    self.pursue(Objective::StockFood, "Brain choice: harvest wild berries");
                    self.note("Foraging: harvesting ripe wild berries");
                } else {
                    select_tool(player, "_axe");
                    self.goal =
                        Some([cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]);
                    self.mine = Some(cell);
                    self.mine_exact = true;
                    self.pursue(Objective::StockFood, "Brain choice: harvest wild melon");
                    self.note("Foraging: harvesting wild melon");
                }
                return FoodChoiceStep::Active;
            }
        }

        let home = self.menu_state.home;
        if let Some(tracked) = self.hunt.target.clone() {
            match stream.authority().actor(tracked.runtime_id) {
                None => {
                    self.hunt.target = None;
                    self.hunt.approach_leg = None;
                    self.hunt.approach = None;
                    self.hunt.route_blocked_since = None;
                    if tracked.was_close {
                        self.hunt.kill_site = Some(KillSite {
                            pos: tracked.last_pos,
                            at: now,
                        });
                        self.goal = Some(tracked.last_pos);
                        self.pursue(Objective::RecoverItems, "Brain choice: collect kill drops");
                        self.note(&format!(
                            "Hunting: {} killed, collecting drops",
                            tracked.kind.trim_start_matches("minecraft:")
                        ));
                        return FoodChoiceStep::Active;
                    }
                }
                Some(actor) if actor.life().dead => {
                    let pos = actor.position;
                    self.hunt.target = None;
                    self.hunt.approach_leg = None;
                    self.hunt.approach = None;
                    self.hunt.route_blocked_since = None;
                    self.hunt.kill_site = Some(KillSite { pos, at: now });
                    self.goal = Some(pos);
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
                    let still_allowed = wild_animal_allowed(stream, collisions, actor)
                        && hdist <= HUNT_SCAN_RADIUS + 8.
                        && dy <= animal_vertical_limit(home, feet) + 4.;
                    if !still_allowed {
                        self.hunt.avoid(tracked.runtime_id, now);
                        self.sightings.avoid(tracked.runtime_id, now);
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
                            self.hunt.avoid(actor.runtime_id, now);
                            self.sightings.avoid(actor.runtime_id, now);
                            self.hunt.target = None;
                            self.hunt.approach_leg = None;
                            self.hunt.approach = None;
                            self.hunt.route_blocked_since = None;
                        } else if let Some(t) = self.hunt.target.as_mut() {
                            t.last_pos = actor.position;
                            if distance3(feet, actor.position) <= 6. {
                                t.was_close = true;
                            }
                        }
                    }
                }
            }
        }

        if self.hunt.target.is_none()
            && let Some(animal) =
                pick_live_animal(stream, collisions, self, player, feet, home, now, hunt_mode)
        {
            let hdist = horizontal(feet, animal.position);
            self.hunt.target = Some(TrackedPrey {
                runtime_id: animal.runtime_id,
                kind: actor_kind_str(animal).to_owned(),
                last_pos: animal.position,
                was_close: hdist <= 6.,
            });
            self.hunt.approach = Some((animal.runtime_id, hdist, now));
            self.hunt.route_blocked_since = None;
            self.hunt.search_trip = None;
        }

        if let Some(tracked) = self.hunt.target.clone()
            && let Some(actor) = stream.authority().actor(tracked.runtime_id)
        {
            let hdist = horizontal(feet, actor.position);
            let close_to_prey = hdist <= 5.0;
            if !close_to_prey {
                let weapon_slot = items(player)
                    .filter(|(_, id, _)| id.ends_with("_sword") || id.ends_with("_axe"))
                    .max_by_key(|(_, id, _)| {
                        (u8::from(id.ends_with("_sword")), super::tool_tier(id))
                    })
                    .map(|(s, _, _)| s);
                if let Some(slot) = weapon_slot {
                    if slot >= protocol::HOTBAR_SLOT_COUNT {
                        equip(player, slot, stream.local_player_runtime_id());
                    } else if super::count(player, super::sword) > 0 {
                        select_tool(player, "_sword");
                    } else {
                        select_tool(player, "_axe");
                    }
                }
            } else {
                close(player);
                if super::count(player, super::sword) > 0 {
                    select_tool(player, "_sword");
                } else {
                    select_tool(player, "_axe");
                }
            }

            if self.home_adopted
                && !self.home_revoked
                && self.shelter.as_ref().is_some_and(|site| site.contains(feet))
                && let Some(exit) = self.home_exit(stream, collisions, feet)
                && horizontal(feet, exit) > 1.
            {
                self.goal = Some(exit);
                self.pursue(
                    Objective::StockFood,
                    "Brain choice: leave home to hunt wild animal",
                );
                self.note("Hunting: walking out of home toward prey");
                return FoodChoiceStep::Active;
            }

            self.hunt_target = Some(actor.runtime_id);
            let approach_goal = if hdist > HUNT_TRIP_LEG {
                let held_leg = self.hunt.approach_leg.filter(|(id, leg, at)| {
                    *id == actor.runtime_id
                        && now.saturating_sub(*at) < Duration::from_secs(15)
                        && horizontal(feet, *leg) > 2.5
                        && horizontal(*leg, actor.position) <= hdist + 4.
                        && !route_blocked
                });
                match held_leg {
                    Some((_, leg, _)) => leg,
                    None => match trip_leg(stream, collisions, feet, actor.position, &self.rejected, now) {
                        Some(leg) => {
                            self.hunt.approach_leg = Some((actor.runtime_id, leg, now));
                            leg
                        }
                        None => {
                            let dx = actor.position[0] - feet[0];
                            let dz = actor.position[2] - feet[2];
                            let len = dx.hypot(dz).max(0.1);
                            let step = HUNT_TRIP_LEG.min(len) / len;
                            let raw = [
                                feet[0] + dx * step,
                                actor.position[1],
                                feet[2] + dz * step,
                            ];
                            let fallback = health::relocation_standing_cell(
                                stream, collisions, raw,
                            )
                            .unwrap_or(raw);
                            self.hunt.approach_leg = Some((actor.runtime_id, fallback, now));
                            fallback
                        }
                    },
                }
            } else {
                self.hunt.approach_leg = None;
                actor.position
            };
            self.goal = Some(approach_goal);
            self.maybe_eat_mid_trip(active, stream, player, close_to_prey);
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

        if is_underground(home, feet) {
            return FoodChoiceStep::Failed(if hunt_mode {
                "no_target"
            } else {
                "no_food_source"
            });
        }

        if let Some((target, _, _)) = self.hunt.search_trip
            && horizontal(feet, target) <= 10.
        {
            self.rejected.push((
                target.map(|v| v.floor() as i32),
                now + Duration::from_secs(900),
            ));
            self.hunt.search_trip = None;
        }
        let destination = self
            .hunt
            .search_trip
            .as_ref()
            .filter(|(target, _, at)| {
                horizontal(feet, *target) > 10. && now.saturating_sub(*at) < SEARCH_TRIP_TIMEOUT
            })
            .map(|(target, _, _)| *target)
            .or_else(|| outward_search_goal(stream, collisions, self, feet, now))
            .or_else(|| self.sightings.nearest_sighting(stream, collisions, feet, now));

        let Some(goal) = destination else {
            self.hunt.search_trip = None;
            return FoodChoiceStep::Failed(if hunt_mode {
                "no_target"
            } else {
                "no_food_source"
            });
        };

        if self.home_adopted
            && !self.home_revoked
            && self.shelter.as_ref().is_some_and(|site| site.contains(feet))
            && let Some(exit) = self.home_exit(stream, collisions, feet)
            && horizontal(feet, exit) > 1.
        {
            self.hunt.search_trip = Some((exit, exit, now));
            self.goal = Some(exit);
            self.pursue(
                Objective::StockFood,
                "Brain choice: leave home to search for animals",
            );
            self.note("Hunting: leaving home to search open ground");
            return FoodChoiceStep::Active;
        }

        if route_blocked {
            let since = *self.hunt.route_blocked_since.get_or_insert(now);
            if now.saturating_sub(since) >= APPROACH_GIVEUP {
                self.rejected.push((
                    goal.map(|v| v.floor() as i32),
                    now + Duration::from_secs(120),
                ));
                self.hunt.search_trip = None;
                self.hunt.route_blocked_since = None;
                return FoodChoiceStep::Failed("no_route");
            }
        } else {
            self.hunt.route_blocked_since = None;
        }

        // A stale search leg can survive reset_for_decision and keep the
        // observer replanning blocked routes at 0 m for minutes. End the
        // choice with a logged reason when the trip has made no real
        // progress toward its goal, instead of hanging until the timeout.
        let started = self
            .hunt
            .search_trip
            .as_ref()
            .filter(|(target, _, _)| horizontal(*target, goal) <= 2.)
            .map(|(_, _, at)| *at)
            .unwrap_or(now);
        if now.saturating_sub(started) >= Duration::from_secs(15)
            && horizontal(feet, goal) >= horizontal(active.started_feet, goal) - 2.
        {
            self.hunt.search_trip = None;
            self.hunt.route_blocked_since = None;
            return FoodChoiceStep::Failed("no_route");
        }

        let held = self.hunt.search_trip.filter(|(target, leg, at)| {
            horizontal(*target, goal) <= 2.
                && now.saturating_sub(*at) < SEARCH_TRIP_TIMEOUT
                && horizontal(feet, *leg) > 2.5
                && horizontal(*leg, *target) + 8. <= horizontal(feet, *target)
        });
        let leg = match held {
            Some((_, leg, _)) => leg,
            None => match trip_leg(stream, collisions, feet, goal, &self.rejected, now) {
                Some(leg) => leg,
                None => {
                    // Only a verified standing cell may be walked: a raw
                    // step toward the goal is what the observer rejects.
                    let dx = goal[0] - feet[0];
                    let dz = goal[2] - feet[2];
                    let len = dx.hypot(dz).max(0.1);
                    let step = HUNT_TRIP_LEG.min(len) / len;
                    let raw = [feet[0] + dx * step, goal[1], feet[2] + dz * step];
                    let Some(leg) = health::relocation_standing_cell(stream, collisions, raw)
                    else {
                        self.hunt.search_trip = None;
                        return FoodChoiceStep::Failed("no_route");
                    };
                    leg
                }
            },
        };
        self.hunt.search_trip = Some((goal, leg, started));
        close(player);
        self.goal = Some(leg);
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
            "Hunting: searching open ground for sheep and food animals"
        } else {
            "Foraging: searching open ground for wild food"
        });
        FoodChoiceStep::Active
    }
}
