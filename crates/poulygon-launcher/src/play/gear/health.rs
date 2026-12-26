//! Food and recovery priorities use authoritative health, hunger and inventory.
use super::{Gear, RELOCATION_LEG, close, equip, items, select_tool, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::{collections::BTreeMap, time::Duration};

/// Conservative automatic-food policy; unfamiliar foods and harmful effects stay excluded.
pub(crate) fn safe_food(id: &str) -> bool {
    matches!(
        id,
        "minecraft:beef"
            | "minecraft:porkchop"
            | "minecraft:mutton"
            | "minecraft:rabbit"
            | "minecraft:cod"
            | "minecraft:salmon"
            | "minecraft:apple"
            | "minecraft:golden_apple"
            | "minecraft:enchanted_golden_apple"
            | "minecraft:bread"
            | "minecraft:carrot"
            | "minecraft:potato"
            | "minecraft:baked_potato"
            | "minecraft:beetroot"
            | "minecraft:melon_slice"
            | "minecraft:sweet_berries"
            | "minecraft:glow_berries"
            | "minecraft:dried_kelp"
            | "minecraft:cookie"
            | "minecraft:pumpkin_pie"
            | "minecraft:cooked_beef"
            | "minecraft:cooked_porkchop"
            | "minecraft:cooked_chicken"
            | "minecraft:cooked_mutton"
            | "minecraft:cooked_rabbit"
            | "minecraft:cooked_cod"
            | "minecraft:cooked_salmon"
            | "minecraft:golden_carrot"
            | "minecraft:mushroom_stew"
            | "minecraft:rabbit_stew"
            | "minecraft:beetroot_soup"
            | "minecraft:honey_bottle"
    )
}

/// Last-resort foods used only during acute starvation when no safe food is carried.
pub(crate) fn emergency_food(id: &str) -> bool {
    matches!(id, "minecraft:rotten_flesh" | "minecraft:chicken")
}

/// A sealed, critically hurt player's last resort. Poisonous, so it is never
/// a safe or emergency food and never part of the campaign food count.
pub(crate) fn last_resort_food(id: &str) -> bool {
    id == "minecraft:spider_eye"
}

/// Any food item that the eating controller is permitted to consume when requested.
pub(crate) fn edible_food(id: &str) -> bool {
    safe_food(id) || emergency_food(id) || last_resort_food(id)
}

/// Reserve targets exclude raw meat even when it is safe to eat in an emergency.
pub(crate) fn reserve_food(id: &str) -> bool {
    safe_food(id)
        && !matches!(
            id,
            "minecraft:beef"
                | "minecraft:porkchop"
                | "minecraft:mutton"
                | "minecraft:rabbit"
                | "minecraft:cod"
                | "minecraft:salmon"
        )
}

/// Approximate hunger restoration (half-shanks, 0..=20) for choosing the best item to eat.
pub(super) fn nutrition(id: &str) -> u32 {
    match id {
        "minecraft:rabbit_stew" => 10,
        "minecraft:cooked_beef" | "minecraft:cooked_porkchop" | "minecraft:pumpkin_pie" => 8,
        "minecraft:cooked_mutton"
        | "minecraft:cooked_salmon"
        | "minecraft:golden_carrot"
        | "minecraft:cooked_chicken"
        | "minecraft:mushroom_stew"
        | "minecraft:beetroot_soup"
        | "minecraft:honey_bottle" => 6,
        "minecraft:bread"
        | "minecraft:baked_potato"
        | "minecraft:cooked_cod"
        | "minecraft:cooked_rabbit" => 5,
        "minecraft:apple" | "minecraft:golden_apple" | "minecraft:enchanted_golden_apple" => 4,
        "minecraft:carrot"
        | "minecraft:beef"
        | "minecraft:porkchop"
        | "minecraft:rabbit"
        | "minecraft:rotten_flesh" => 3,
        "minecraft:mutton"
        | "minecraft:cod"
        | "minecraft:salmon"
        | "minecraft:melon_slice"
        | "minecraft:sweet_berries"
        | "minecraft:glow_berries"
        | "minecraft:cookie"
        | "minecraft:chicken" => 2,
        _ => 1,
    }
}

/// Only unnamed adult food animals are eligible for automatic hunting.
pub(crate) fn prey(actor: &client_world::ActorSnapshot) -> bool {
    !actor.is_owned_or_tamed()
        && !actor.is_baby()
        && !actor.life().dead
        && !actor.is_named()
        && matches!(
            &actor.kind,
            protocol::ActorKind::Entity { identifier }
                if matches!(
                    identifier.as_ref(),
                    "minecraft:sheep"
                        | "minecraft:cow"
                        | "minecraft:mooshroom"
                        | "minecraft:pig"
                        | "minecraft:chicken"
                        | "minecraft:rabbit"
                )
        )
}

fn prey_priority(actor: &client_world::ActorSnapshot) -> u8 {
    match &actor.kind {
        protocol::ActorKind::Entity { identifier } => match identifier.as_ref() {
            "minecraft:cow" | "minecraft:pig" | "minecraft:sheep" => 0,
            _ => 1,
        },
        _ => 2,
    }
}

/// Largest stack of one wool colour currently carried. The bed recipe
/// takes three of a single colour, not three mixed colours.
pub(crate) fn wool_of_one_colour(player: &PlayerState) -> u32 {
    let mut by_colour: BTreeMap<&str, u32> = BTreeMap::new();
    for (_, id, count) in items(player) {
        if id.ends_with("_wool") || id == "minecraft:wool" {
            *by_colour.entry(id).or_default() += count;
        }
    }
    by_colour.into_values().max().unwrap_or(0)
}

/// Ensure no player-built pen, fence, or structure surrounds the animal.
pub(super) fn open_ground(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    position: [f32; 3],
) -> bool {
    let base = position.map(|v| v.floor() as i32);
    (-1..=1).all(|x| {
        (-1..=1).all(|z| {
            (0..=1).all(|y| {
                terrain::identifier(stream, collisions, [base[0] + x, base[1] + y, base[2] + z])
                    .is_some_and(|id| !terrain::is_constructed(id))
            })
        })
    })
}

/// Ground a trip may stand on: natural earth underfoot and clear air at
/// standing height, with no player build in the surrounding cells. Shared by
/// the compass scan and the short exterior fallback so neither commits to a
/// placed or structure cell.
pub(super) fn natural_standing(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> bool {
    let [x, y, z] = cell;
    open_ground(stream, collisions, [x as f32, y as f32, z as f32])
        && terrain::identifier(stream, collisions, [x, y - 1, z])
            .is_some_and(terrain::natural_solid)
        && terrain::identifier(stream, collisions, cell).is_some_and(|id| id == "minecraft:air")
}

/// Snap a relocation waypoint onto natural standing ground. Straight-line
/// legs copy the far target's y and can land in water or inside a build,
/// where the navigator can never arrive; validate the cell before committing.
pub(super) fn relocation_standing_cell(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    point: [f32; 3],
) -> Option<[f32; 3]> {
    let base = point.map(|v| v.floor() as i32);
    for (dx, dz) in [(0, 0), (1, 0), (-1, 0), (0, 1), (0, -1)] {
        let (x, z) = (base[0] + dx, base[2] + dz);
        for y in (base[1] - 4..=base[1] + 4).rev() {
            let cell = [x, y, z];
            if natural_standing(stream, collisions, cell) {
                return Some([x as f32 + 0.5, y as f32, z as f32 + 0.5]);
            }
        }
    }
    None
}

/// Natural wild food blocks: returns `Some(use_right_click)` (true = right-click berries, false = mine melon).
pub(super) fn wild_food_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<bool> {
    source(stream, collisions, p)
}

/// Natural wild food blocks: returns `Some(use_right_click)` (true = right-click berries, false = mine melon).
fn source(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<bool> {
    match terrain::identifier(stream, collisions, p)? {
        "minecraft:sweet_berry_bush" => {
            let id = terrain::runtime_id(stream, p)?;
            let state: serde_json::Value = serde_json::from_str(
                collisions.block_canonical_state(stream.network_id_mode(), id)?,
            )
            .ok()?;
            let age = state.get("growth")?;
            (age.get("value").unwrap_or(age).as_i64()? >= 2).then_some(true)
        }
        "minecraft:melon_block" => Some(false),
        _ => None,
    }
}

/// Natural, unbuilt dry ground beyond the local food scan, reusing the sites
/// this player already learned. `open_ground` applies the same
/// non-constructed neighbour test as harvesting, so a food trip never cuts
/// into or forages beside another player's build.
pub(super) fn food_relocation_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    learned: [Option<[f32; 3]>; 2],
    rejected: &[([i32; 3], Duration)],
) -> Option<[f32; 3]> {
    let far = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]) > 24.;
    let standing = |x: i32, y: i32, z: i32| natural_standing(stream, collisions, [x, y, z]);
    let standing_at = |x: i32, z: i32, center_y: i32| {
        (center_y - 4..=center_y + 4).rev().find_map(|y| {
            (!rejected.iter().any(|(cell, _)| *cell == [x, y, z]) && standing(x, y, z))
                .then_some([x as f32 + 0.5, y as f32, z as f32 + 0.5])
        })
    };
    for site in learned.into_iter().flatten() {
        if far(site) {
            let cell = site.map(|v| v.floor() as i32);
            if let Some(goal) = standing_at(cell[0], cell[2], cell[1]) {
                return Some(goal);
            }
        }
    }
    let base = feet.map(|v| v.floor() as i32);
    for distance in [24, 32, 40, 48] {
        for (dx, dz) in [
            (1, 0),
            (-1, 0),
            (0, 1),
            (0, -1),
            (1, 1),
            (1, -1),
            (-1, 1),
            (-1, -1),
        ] {
            if let Some(goal) =
                standing_at(base[0] + dx * distance, base[2] + dz * distance, base[1])
            {
                return Some(goal);
            }
        }
    }
    None
}

/// Short exterior target for the bed search when the compass scan finds no
/// qualifying hillside ground. Walks out along the refuge's exit axis to the
/// farthest verified natural cell: past the search's eight-block arrival
/// radius, so the committed leg actually carries the player outside its own
/// door instead of being cleared as already reached.
fn exterior_bed_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    site: &super::shelter::Shelter,
    feet: [f32; 3],
    rejected: &[([i32; 3], Duration)],
) -> Option<[f32; 3]> {
    for depth in (-13..=-2).rev() {
        for across in [0, -1, 1] {
            let mouth = site.cell(depth, 0, across);
            for y in (mouth[1] - 4..=mouth[1] + 4).rev() {
                let cell = [mouth[0], y, mouth[2]];
                if rejected.iter().any(|(p, _)| *p == cell)
                    || !natural_standing(stream, collisions, cell)
                {
                    continue;
                }
                let goal = [cell[0] as f32 + 0.5, y as f32, cell[2] as f32 + 0.5];
                if (feet[0] - goal[0]).hypot(feet[2] - goal[2]) >= 9. {
                    return Some(goal);
                }
            }
        }
    }
    None
}

/// Hunger low enough that waiting for daybreak or a finished door is not viable.
pub(crate) fn critically_hungry(player: &PlayerState) -> bool {
    player
        .facts
        .hunger()
        .is_some_and(|h| u32::from(h.current()) * 10 <= u32::from(h.maximum()).max(1) * 3)
}

impl Gear {
    /// Drop the food trip and every piece of its arbitration state together,
    /// so a later tick cannot reconstruct a stale goal or threat timer.
    pub(super) fn clear_food_relocation(&mut self) {
        self.food_relocation = None;
        self.food_relocation_leg = None;
        self.food_relocation_at = None;
        self.food_threat_since = None;
        self.food_leg_start = None;
        self.food_relocation_suspended = false;
    }

    /// Clear a food trip that ended in failure and report why once. Clearing
    /// first makes the reason one-shot: a later tick cannot repeat it.
    pub(super) fn abandon_food_relocation(&mut self, reason: &str) {
        let had_trip = self.food_relocation.is_some();
        self.clear_food_relocation();
        if had_trip {
            self.events.push(serde_json::json!({
                "kind": "food_relocation_abandoned", "reason": reason,
            }));
        }
    }

    pub fn observe_health(&mut self, health: Option<f32>, now: Duration) {
        let Some(health) = health.filter(|v| v.is_finite()) else {
            return;
        };
        let poison_drop = self.last_resort_poison(now)
            && self
                .health_fraction
                .is_some_and(|previous| {
                    health >= 0.05 && health >= previous - 0.0501
                });
        if self
            .health_fraction
            .is_some_and(|previous| health < previous - 0.001)
            && !poison_drop
        {
            self.hurt_at = Some(now);
        }
        self.health_fraction = Some(health);
        self.pathfind.health_fraction = Some(health);
        let previous = self.health_recovery;
        if health <= 0.65 && health > 0. {
            self.health_recovery = true;
        }
        if health >= 0.9 || health <= 0. {
            self.health_recovery = false;
        }
        if previous != self.health_recovery {
            self.tree = None;
            self.food_target = None;
            tracing::info!(
                health_fraction = health,
                recovering = self.health_recovery,
                "Health recovery priority changed"
            );
        }
    }

    /// Picks the food item `nourish` would actually eat right now, honoring
    /// hunger fullness, urgency thresholds, emergency/last-resort guards, and
    /// Bedrock item-use profiles.
    fn nourish_food(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
    ) -> Option<(u8, String)> {
        let hunger = player.facts.hunger()?;
        if !player
            .facts
            .game_mode_capabilities()
            .is_some_and(|caps| caps.can_use_items)
        {
            return None;
        }
        let cur = u32::from(hunger.current());
        let max = u32::from(hunger.maximum()).max(1);
        let full = cur >= max;
        let regenerating = cur * 10 >= max * 9;
        let hp = self.health_fraction.unwrap_or(1.0);
        // Scale hunger deficit to standard 0..20 Bedrock food points.
        let deficit = ((max.saturating_sub(cur)) * 20) / max;
        let urgent_eat = hp <= 0.75 || cur * 10 <= max * 7;
        let wants_eat = !full
            && (if escaping {
                urgent_eat
            } else {
                urgent_eat
                    || (hp < 0.92 && !full)
                    || (deficit >= 2 && super::count(player, safe_food) >= 4)
            });
        if !wants_eat {
            return None;
        }
        // In sealed cover a wounded player with food can use the
        // last-resort items to restart regeneration instead of leaving
        // the shaft into the mobs waiting above it.
        let cover_recovery = self.covered() && self.health_recovery && !regenerating;
        let starving = cur * 10 <= max * 6 || (hp <= 0.5 && !regenerating) || cover_recovery;
        let pick = |predicate: fn(&str) -> bool| {
            items(player)
                .filter(|(slot, id, _)| {
                    predicate(id)
                        && player
                            .inventory
                            .ledger()
                            .backing_stack(*slot)
                            .is_some_and(|stack| {
                                let profile =
                                    stream.authority().item_use_profile(stack.network_id);
                                profile.consumption == assets::item_use::ItemConsumption::Eat
                                    && gameplay::item_use::classify(profile, false, 0).is_some()
                            })
                })
                .min_by_key(|(_, id, _)| {
                    let golden = matches!(
                        *id,
                        "minecraft:golden_apple" | "minecraft:enchanted_golden_apple"
                    );
                    if golden {
                        // Save golden apples for genuine danger (<= 40% HP).
                        return if hp <= 0.4 { (0, 0) } else { (4, 0) };
                    }
                    let val = nutrition(id);
                    let raw_penalty = u32::from(!reserve_food(id));
                    if deficit >= 6 {
                        // Hungry: prefer high-nutrition cooked food first.
                        (1 + raw_penalty, 20u32.saturating_sub(val))
                    } else {
                        // Topping off: prefer a food whose nutrition closely matches deficit without waste.
                        let waste = val.saturating_sub(deficit);
                        (1 + raw_penalty, waste * 2 + deficit.saturating_sub(val))
                    }
                })
                .map(|(slot, id, _)| (slot, id.to_owned()))
        };
        pick(safe_food).or_else(|| {
            // Never consume the last emergency ration when it can be cooked
            // into safe food at our own furnace: eating raw meat drops the
            // campaign food point and repeats the KIT flap.
            let cookable = starving
                && super::count(player, |id| reserve_food(id)) == 0
                && self
                    .next_smelt_step(stream, collisions, player, feet, false, now)
                    .is_some_and(|(out, _)| {
                        super::items(player).any(|(_, id, n)| {
                            n > 0 && super::crafting::smelt::matches_smelt_input(out, id)
                        })
                    });
            (!cookable).then(|| pick(emergency_food)).flatten()
        })
        .or_else(|| {
                let scaled = cur.saturating_mul(20) / max;
                let quiet = self
                    .hurt_at
                    .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(10));
                // Only a creeper's blast can reach through a sealed plug.
                let creeper_close = stream.authority().remote_actors().any(|a| {
                    !a.life().dead
                        && matches!(
                            &a.kind,
                            protocol::ActorKind::Entity { identifier }
                                if identifier.as_ref() == "minecraft:creeper"
                        )
                        && (a.position[0] - feet[0])
                            .hypot(a.position[1] - feet[1])
                            .hypot(a.position[2] - feet[2])
                            < 5.
                });
                let cell = feet.map(|v| v.floor() as i32);
                let sealed_cell = Gear::sides_closed(stream, collisions, cell)
                    && terrain::identifier(stream, collisions, [cell[0], cell[1] + 2, cell[2]])
                        .is_some_and(|id| id != "minecraft:air");
                let last_resort_ok = self.covered()
                    && !escaping
                    && self.health_recovery
                    && super::count(player, safe_food) == 0
                    && super::count(player, emergency_food) == 0
                    && hp > 0.
                    && hp <= 0.15
                    && (16..18).contains(&scaled)
                    && quiet
                    && !creeper_close
                    && sealed_cell;
                last_resort_ok
                    .then(|| pick(last_resort_food))
                    .flatten()
            })
    }

    /// Whether `nourish` currently has a real recovery action (a usable food
    /// item it will eat now, or resting while hunger permits regeneration).
    pub(super) fn can_nourish(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
    ) -> bool {
        let Some(hunger) = player.facts.hunger() else {
            return false;
        };
        if self
            .nourish_food(stream, collisions, player, feet, now, escaping)
            .is_some()
        {
            return true;
        }
        let cur = u32::from(hunger.current());
        let max = u32::from(hunger.maximum()).max(1);
        let regenerating = cur * 10 >= max * 9;
        !escaping && self.health_recovery && regenerating
    }

    /// Eat carried food proactively to stay above regeneration and sprint thresholds,
    /// including while retreating from threats.
    pub(super) fn nourish(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        escaping: bool,
    ) -> bool {
        // A last-resort bite is only confirmed when the server removes the
        // item. Then measure its real poison and healing over the next minute.
        if let Some((_, expected, requested)) = self.last_resort_request {
            let count = super::count(player, last_resort_food);
            if count < expected || now.saturating_sub(requested) >= Duration::from_secs(30) {
                if count < expected {
                    self.events.push(serde_json::json!({
                        "kind": "ate_last_resort", "item": "minecraft:spider_eye",
                        "health": self.health_fraction, "hunger": player.facts.hunger()
                            .map(|h| u32::from(h.current())),
                    }));
                    self.last_resort_poison_until = Some(now + Duration::from_secs(10));
                    self.last_resort_ate_at = Some(now);
                    self.last_resort_followup_sent = false;
                    self.last_resort_hp = self.health_fraction;
                    self.last_resort_hunger = player
                        .facts
                        .hunger()
                        .map(|h| u32::from(h.current()));
                }
                self.last_resort_request = None;
            }
        }
        if let Some(at) = self.last_resort_ate_at {
            if !self.last_resort_followup_sent
                && now.saturating_sub(at) >= Duration::from_secs(60)
            {
                self.events.push(serde_json::json!({
                    "kind": "ate_last_resort_followup", "item": "minecraft:spider_eye",
                    "health": self.health_fraction, "hunger": player.facts.hunger()
                        .map(|h| u32::from(h.current())),
                    "health_at_eating": self.last_resort_hp,
                    "hunger_at_eating": self.last_resort_hunger,
                }));
                self.last_resort_followup_sent = true;
            }
        }
        let Some(hunger) = player.facts.hunger() else {
            return false;
        };
        let cur = u32::from(hunger.current());
        let max = u32::from(hunger.maximum()).max(1);
        let regenerating = cur * 10 >= max * 9;
        if let Some((slot, id)) =
            self.nourish_food(stream, collisions, player, feet, now, escaping)
        {
            if last_resort_food(&id) && slot < protocol::HOTBAR_SLOT_COUNT {
                self.last_resort_request =
                    Some((slot, super::count(player, last_resort_food), now));
            }
            if !escaping {
                self.pursue(
                    super::Objective::RecoverHealth,
                    "Eat carried food to stay healthy and keep regeneration active",
                );
            }
            if slot >= protocol::HOTBAR_SLOT_COUNT {
                equip(player, slot, stream.local_player_runtime_id());
                self.note("Recovery: moving food into the hotbar");
                self.last_progress = now;
                return true;
            }
            close(player);
            if player.inventory.ledger().pending_request_count() != 0
                || player.inventory.ledger().window_kind().is_some()
            {
                self.note("Recovery: preparing food inventory");
                return true;
            }
            if equip(player, slot, stream.local_player_runtime_id()) {
                let mode = player.facts.player_game_mode();
                let usable = player
                    .inventory
                    .presented_hotbar_stack(slot, mode)
                    .map(|stack| stream.authority().item_use_profile(stack.network_id))
                    .is_some_and(|p| {
                        gameplay::item_use::classify(p, false, 0).is_some()
                            && matches!(p.consumption, assets::item_use::ItemConsumption::Eat)
                    });
                self.eating = usable;
                self.note(&format!(
                    "Recovery: {} {}",
                    if usable {
                        "eating"
                    } else {
                        "food use unavailable for"
                    },
                    id.trim_start_matches("minecraft:")
                ));
            } else {
                self.note("Recovery: moving food into the hotbar");
            }
            self.last_progress = now;
            return true;
        }
        if !escaping && self.health_recovery && regenerating {
            self.pursue(
                super::Objective::RecoverHealth,
                "Hunger permits health regeneration; avoid more exposure",
            );
            close(player);
            self.last_progress = now;
            self.note("Recovery: resting for health regeneration");
            return true;
        }
        false
    }

    /// Hungry with nothing to eat: reason enough to leave the refuge. Critical
    /// hunger is reason enough whatever the sky is doing.
    pub(super) fn must_eat_today(&self, player: &PlayerState) -> bool {
        (critically_hungry(player) || (!self.dark && !self.dusk_near && !self.after_dawn))
            && super::count(player, safe_food) == 0
            && player
                .facts
                .hunger()
                .is_some_and(|h| u32::from(h.current()) * 10 <= u32::from(h.maximum()).max(1) * 6)
    }

    /// One bounded daylight walk to natural open ground where a wild sheep
    /// may be. Short committed legs keep the goal inside the navigator's
    /// search radius; exhaustion defers bed work so chest and hearth work
    /// proceeds instead of parking the player in the field.
    pub(super) fn bed_search_leg(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let safe_daylight = !self.dark
            && !self.dusk_near
            && !critically_hungry(player)
            && self.health_fraction.is_none_or(|h| h >= 0.5)
            && self.seconds_until_dusk.is_some_and(|s| s >= 120.);
        let needs_wool = wool_of_one_colour(player) < 3
            && super::count(player, |id| id.ends_with("_bed") || id == "minecraft:bed") == 0;
        if !safe_daylight || !needs_wool {
            // Night cover, low health, critical hunger or gathered wool ends
            // this search; the next safe window gets a fresh budget.
            self.camp.bed_search_started_at = None;
            self.camp.bed_search_goal = None;
            self.camp.bed_search_leg = None;
            return false;
        }
        if self.camp.bed_search_defer_until.is_some_and(|until| now < until) {
            return false;
        }
        if self.camp.bed_search_defer_until.is_some() {
            self.camp.bed_search_defer_until = None;
            self.camp.bed_search_started_at = None;
            self.camp.bed_search_goal = None;
            self.camp.bed_search_leg = None;
        }
        let started = *self.camp.bed_search_started_at.get_or_insert(now);
        if now.saturating_sub(started) >= Duration::from_secs(180) {
            self.camp.bed_search_defer_until = Some(now + Duration::from_secs(180));
            self.camp.bed_search_started_at = None;
            self.camp.bed_search_goal = None;
            self.camp.bed_search_leg = None;
            self.events.push(serde_json::json!({
                "kind": "bed_search_deferred", "seconds": 180,
            }));
            return false;
        }
        if self.camp.bed_search_goal.is_none() {
            let mut goal =
                food_relocation_goal(stream, collisions, feet, [None, None], &self.rejected);
            if goal.is_none() {
                if let Some(site) = self.shelter.as_ref() {
                    goal = exterior_bed_goal(stream, collisions, site, feet, &self.rejected);
                }
            }
            self.camp.bed_search_goal = goal;
            if let Some(goal) = self.camp.bed_search_goal {
                self.camp.bed_search_leg = None;
                self.events.push(serde_json::json!({
                    "kind": "bed_search_selected", "goal": goal,
                }));
            }
        }
        let Some(target) = self.camp.bed_search_goal else {
            return false;
        };
        if (feet[0] - target[0]).hypot(feet[2] - target[2]) < 8. {
            self.camp.bed_search_goal = None;
            self.camp.bed_search_leg = None;
            return false;
        }
        let held = self.camp.bed_search_leg.filter(|leg| {
            let to_leg = (feet[0] - leg[0]).hypot(feet[2] - leg[2]);
            let to_target = (feet[0] - target[0]).hypot(feet[2] - target[2]);
            let leg_to_target = (leg[0] - target[0]).hypot(leg[2] - target[2]);
            to_leg > 6. && leg_to_target + 8. >= to_target
        });
        let leg = match held {
            Some(leg) => leg,
            None => {
                let dx = target[0] - feet[0];
                let dz = target[2] - feet[2];
                let distance = dx.hypot(dz).max(0.1);
                let step = (24.0_f32).min(distance) / distance;
                let next = [feet[0] + dx * step, target[1], feet[2] + dz * step];
                self.camp.bed_search_leg = Some(next);
                next
            }
        };
        close(player);
        self.goal = Some(leg);
        self.pursue(
            super::Objective::BuildHome,
            "Search open ground for a wild sheep for bed wool",
        );
        self.note("Forage: searching daylight open ground for bed wool");
        true
    }

    pub(super) fn forage(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        reserve: bool,
        escaping: bool,
        immediate_threat: bool,
        route_blocked: bool,
    ) -> bool {
        let hungry = player.facts.hunger().is_some_and(|h| {
            let cur = u32::from(h.current());
            let max = u32::from(h.maximum()).max(1);
            cur * 10 <= max * if self.health_recovery { 9 } else { 7 }
        });
        let carried_food = super::count(player, safe_food);
        let starving = player
            .facts
            .hunger()
            .is_some_and(|h| u32::from(h.current()) * 10 <= u32::from(h.maximum()).max(1) * 3);
        if !starving || carried_food > 0 || self.hunting_active() || self.wood_trip_active() {
            self.clear_food_relocation();
        }
        let shelter_center = self.shelter.as_ref().map(|s| s.center());
        let armed = super::count(player, super::sword) > 0;
        // Finish pickaxe + door / shelter kit at the crafting table before wandering off
        // for optional food buffer (acute hunger still triggers foraging immediately).
        let shelter_kit_ready = self.refuge_ready(stream, collisions)
            || (super::count(player, |id| id.ends_with("_pickaxe")) > 0
                && super::count(player, super::door) > 0);
        let low_buffer = armed && shelter_kit_ready && carried_food < 4;
        let stored = self
            .camp
            .stored
            .iter()
            .filter(|(id, _)| reserve_food(id))
            .map(|(_, n)| *n)
            .sum::<u32>();
        // A finished room without a bed is the other supply hunt:
        // every death resets the bot to the eastern spawn, so three
        // wool for a bed anchor outweighs food it does not yet need.
        // The bed logic used to wait for wool to arrive by accident.
        let bed_hunt = self.shelter.is_some()
            && self.camp.rooms >= 1
            && !self.camp.bed_registered
            && wool_of_one_colour(player) < 3;
        let needs_reserve = reserve && carried_food < 8 + 16u32.saturating_sub(stored);
        if !hungry && !low_buffer && !needs_reserve && !self.health_recovery && !bed_hunt {
            return false;
        }
        // Well fed, the starter kit comes first: a drop it could not reach held
        // an unarmed player still at full hunger.
        if !hungry && !self.health_recovery && !(armed && shelter_kit_ready) {
            return false;
        }
        let objective = if hungry {
            super::Objective::RecoverHealth
        } else {
            super::Objective::StockFood
        };
        self.rejected.retain(|(_, until)| *until > now);
        // Always scan dropped food items immediately so hunted meat and oak apples are never left behind.
        let mut drops = Vec::new();
        stream.authority().dropped_items_into(0., &mut drops);
        let want_leather = super::outfit::needs_leather(player);
        if let Some(drop) =
            drops
                .iter()
                .filter(|d| {
                    d.item.identifier.as_deref().is_some_and(|id| {
                        safe_food(id)
                            || (want_leather && id == "minecraft:leather")
                            || (bed_hunt
                                && (id.ends_with("_wool") || id == "minecraft:wool")
                                && open_ground(stream, collisions, d.position))
                    }) && (d.position[1] - feet[1]).abs() < 4.
                        && (d.position[0] - feet[0]).hypot(d.position[2] - feet[2]) < 16.
                        && !self.rejected.iter().any(|(point, _)| {
                            *point
                                == [
                                    d.position[0].floor() as i32,
                                    d.position[1].floor() as i32,
                                    d.position[2].floor() as i32,
                                ]
                        })
                })
                .min_by(|a, b| {
                    let distance = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                    distance(a.position).total_cmp(&distance(b.position))
                })
        {
            // Commit to the walk: five seconds expired mid-route, the
            // goal flipped back to work, and the same drop re-triggered
            // on the next scan, flipping every twenty seconds without
            // ever being collected. Keep an existing deadline for the
            // same drop instead of refreshing it forever.
            let same = self.pickup.is_some_and(|(point, _)| {
                (point[0] - drop.position[0]).hypot(point[2] - drop.position[2]) < 1.
            });
            if !same {
                self.pickup = Some((drop.position, now + Duration::from_secs(25)));
            }
        }
        if let Some(target) = self.food_target {
            if source(stream, collisions, target).is_none() {
                self.food_target = None;
            } else {
                let distance =
                    (feet[0] - target[0] as f32 - 0.5).hypot(feet[2] - target[2] as f32 - 0.5);
                if distance < self.best_distance - 0.3 {
                    self.best_distance = distance;
                    self.last_progress = now;
                } else if now.saturating_sub(self.last_progress) > Duration::from_secs(15) {
                    self.rejected.push((target, now + Duration::from_secs(120)));
                    self.food_target = None;
                    self.food_search = now + Duration::from_secs(5);
                }
            }
        }
        if now >= self.food_search && self.pickup.is_none() && self.food_target.is_none() {
            self.food_search = now + Duration::from_secs(4);
            let base = feet.map(|v| v.floor() as i32);
            let mut best = None;
            let mut score = i32::MAX;
            for x in -16i32..=16 {
                for z in -16i32..=16 {
                    for y in -2i32..=3 {
                        let p = [base[0] + x, base[1] + y, base[2] + z];
                        let Some(berries) = source(stream, collisions, p) else {
                            continue;
                        };
                        let cost = x * x + z * z + 4 * y * y + if berries { 0 } else { 16 };
                        if cost >= score || self.rejected.iter().any(|(point, _)| *point == p) {
                            continue;
                        }
                        // Avoid harvesting beside player-built structures or unknown terrain.
                        let natural = (-1..=1).all(|dx| {
                            (-1..=1).all(|dz| {
                                (0..=1).all(|dy| {
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [p[0] + dx, p[1] + dy, p[2] + dz],
                                    )
                                    .is_some_and(|id| !terrain::is_constructed(id))
                                })
                            })
                        });
                        if natural {
                            best = Some(p);
                            score = cost;
                        }
                    }
                }
            }
            self.food_target = best;
            self.best_distance = f32::INFINITY;
            self.last_progress = now;
        }
        if let Some((point, until)) = self.pickup {
            let still_there = drops
                .iter()
                .any(|d| (d.position[0] - point[0]).hypot(d.position[2] - point[2]) < 2.);
            if !still_there {
                // Collected (or despawned): stop walking to the point.
                self.pickup = None;
            } else if now < until {
                close(player);
                self.goal = Some(point);
                self.pursue(objective, "Collect an observed food drop");
                self.note("Recovery: collecting nearby food");
                return true;
            } else {
                // A full committed walk did not reach it: reject the
                // cell so the same unreachable drop cannot re-trigger.
                self.rejected.push((
                    point.map(|v| v.floor() as i32),
                    now + Duration::from_secs(120),
                ));
                self.pickup = None;
            }
        }
        let distance = |a: &client_world::ActorSnapshot| {
            (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])
        };
        // Armed, by day and getting hungry: food before more door wood. Waiting
        // until it starved meant nights spent hurt with no way to heal.
        let seek_food = hungry && armed && carried_food == 0 && !self.dark && !self.dusk_near;
        let (max_hunt_range, hunt_height) = if seek_food { (40., 10.) } else { (24., 6.) };
        let max_hunt_range = if hungry || reserve || carried_food == 0 {
            max_hunt_range
        } else {
            14.
        };
        // Home leash: never hunt an animal that would pull the bot
        // far from its shelter, and if emergency rations already
        // cover the starter step, stop ranging for a buffer from
        // out on the leash. A food hunt pulled the bot 95 blocks
        // back to the crater forest and cost every tool it owned.
        if let Some(center) = shelter_center {
            let home_distance = (feet[0] - center[0]).hypot(feet[2] - center[2]);
            // Past the leash, do not start new hunts at all unless
            // starving: chained animal chases walked the bot 44
            // blocks from its shelter into the night forest.
            if home_distance > 40. && !starving {
                self.food_animal = None;
                return false;
            }
        }
        let in_range = |a: &&client_world::ActorSnapshot| {
            prey(a)
                && a.position.iter().all(|v| v.is_finite())
                && distance(a) < max_hunt_range
                && (a.position[1] - feet[1]).abs() < hunt_height
                && self.sightings.allowed(a.runtime_id, now)
                && shelter_center
                    .is_none_or(|c| (a.position[0] - c[0]).hypot(a.position[2] - c[2]) <= 44.)
        };
        // Avoid chasing live animals bare-handed unless acutely starving; craft a sword first.
        // A hurt bot is the exception: at half health with no food it
        // cannot regenerate at all, and passive prey does not fight
        // back. It sat at 7.5 health through a whole storm because
        // this gate left it no route to food.
        let desperate_unarmed =
            self.health_recovery && self.health_fraction.is_some_and(|h| h <= 0.55);
        let animal = if !(armed || starving || desperate_unarmed || bed_hunt) {
            None
        } else {
            self.food_animal
                .and_then(|id| stream.authority().actor(id))
                .filter(|a| in_range(a) && open_ground(stream, collisions, a.position))
                .or_else(|| {
                    let mut candidates: Vec<_> = stream
                        .authority()
                        .remote_actors()
                        .filter(|a| in_range(a))
                        .collect();
                    candidates.sort_unstable_by(|a, b| {
                        let score = |x: &client_world::ActorSnapshot| {
                            let cow_bonus = if want_leather
                                && matches!(
                                    &x.kind,
                                    protocol::ActorKind::Entity { identifier }
                                        if identifier.as_ref() == "minecraft:cow"
                                ) {
                                -6.0
                            } else {
                                0.0
                            };
                            // For the bed anchor, sheep outrank food prey.
                            let sheep_bonus = if bed_hunt
                                && matches!(
                                    &x.kind,
                                    protocol::ActorKind::Entity { identifier }
                                        if identifier.as_ref() == "minecraft:sheep"
                                ) {
                                -12.0
                            } else {
                                0.0
                            };
                            distance(x)
                                + f32::from(prey_priority(x)) * 8.0
                                + cow_bonus
                                + sheep_bonus
                        };
                        score(a).total_cmp(&score(b))
                    });
                    candidates
                        .into_iter()
                        .find(|a| open_ground(stream, collisions, a.position))
                })
        };
        self.food_animal = animal.map(|a| a.runtime_id);
        // An animal across water or up a cliff must not hold the player.
        let animal = animal.filter(|a| self.sightings.gaining(a.runtime_id, distance(a), now));
        if let Some(animal) = animal {
            close(player);
            self.hunt_target = Some(animal.runtime_id);
            self.food_target = None;
            self.goal = Some(animal.position);
            if super::count(player, super::sword) > 0 {
                select_tool(player, "_sword");
            } else {
                select_tool(player, "_axe");
            }
            self.pursue(objective, "Hunt an accessible wild food animal");
            self.note("Recovery: hunting a food animal");
            return true;
        }
        if let Some(target) = self.food_target {
            if let Some(use_right_click) = source(stream, collisions, target) {
                close(player);
                self.goal = Some(target.map(|v| v as f32 + 0.5));
                if use_right_click {
                    self.use_block = Some((target, false));
                    self.pursue(objective, "Harvest observed ripe berries");
                    self.note("Recovery: harvesting ripe berries");
                } else {
                    select_tool(player, "_axe");
                    self.mine = Some(target);
                    self.mine_exact = true;
                    self.pursue(objective, "Harvest observed wild melon");
                    self.note("Recovery: harvesting wild melon");
                }
                return true;
            }
        }
        if seek_food && self.visit_prey(stream, collisions, player, feet, now) {
            return true;
        }
        if bed_hunt && self.bed_search_leg(stream, collisions, player, feet, now) {
            return true;
        }
        // No source in range: a starving, foodless player cannot wait in the
        // built pocket for berries that never grow there. Commit one fixed
        // trip to natural open ground, past the local scan, where food can
        // exist; the next scan there decides what to harvest or hunt.
        if starving && carried_food == 0 && !self.hunting_active() && !self.wood_trip_active() {
            // A snapped leg can sit across water or a wall the 16 m planner
            // cannot route around: a standing cell with no contiguous route.
            // The work-goal handoff clears the route on every target change,
            // so a fresh block while a leg is committed is that leg's failed
            // plan, not a stale one. Fleeing and suspension keep their ticks.
            if route_blocked
                && !escaping
                && !immediate_threat
                && !self.food_relocation_suspended
            {
                if let (Some(target), Some(leg)) = (self.food_relocation, self.food_relocation_leg) {
                    let until = now + Duration::from_secs(300);
                    self.rejected
                        .push((target.map(|v| v.floor() as i32), until));
                    self.rejected.push((leg.map(|v| v.floor() as i32), until));
                    self.abandon_food_relocation("no_route");
                    return false;
                }
            }
            // A stalled, rejected or expired point is replaced instead of
            // being re-committed every tick after the stall watchdog fires.
            if let (Some(goal), Some(at)) = (self.food_relocation, self.food_relocation_at) {
                let cell = goal.map(|v| v.floor() as i32);
                if now.saturating_sub(at) >= Duration::from_secs(300)
                    || self.rejected.iter().any(|(point, _)| *point == cell)
                {
                    let reason = if now.saturating_sub(at) >= Duration::from_secs(300) {
                        "expired"
                    } else {
                        "rejected"
                    };
                    self.abandon_food_relocation(reason);
                }
            }
            if self.food_relocation.is_none() {
                self.food_relocation = food_relocation_goal(
                    stream,
                    collisions,
                    feet,
                    [
                        self.safe_exit
                            .filter(|(d, _)| *d == stream.current_dimension())
                            .map(|(_, p)| p),
                        self.wood_site
                            .filter(|(d, _)| *d == stream.current_dimension())
                            .map(|(_, p)| p),
                    ],
                    &self.rejected,
                );
                if let Some(goal) = self.food_relocation {
                    self.food_relocation_leg = None;
                    self.food_leg_start = None;
                    self.food_relocation_at = Some(now);
                    self.events.push(serde_json::json!({
                        "kind": "food_relocation_selected", "goal": goal,
                    }));
                }
            }
            if let Some(target) = self.food_relocation {
                if (feet[0] - target[0]).hypot(feet[2] - target[2]) < 8. {
                    self.clear_food_relocation();
                } else {
                    // Commit one short leg, as the death-nest breakout does:
                    // a far point the navigator cannot search never completes.
                    let held = self.food_relocation_leg.filter(|leg| {
                        let to_leg = (feet[0] - leg[0]).hypot(feet[2] - leg[2]);
                        let to_target = (feet[0] - target[0]).hypot(feet[2] - target[2]);
                        let leg_to_target = (leg[0] - target[0]).hypot(leg[2] - target[2]);
                        to_leg > 6. && leg_to_target + 8. <= to_target
                    });
                    let leg = match held {
                        Some(leg) => leg,
                        None => {
                            let dx = target[0] - feet[0];
                            let dz = target[2] - feet[2];
                            let distance = dx.hypot(dz).max(0.1);
                            let step = RELOCATION_LEG.min(distance) / distance;
                            let raw = [feet[0] + dx * step, target[1], feet[2] + dz * step];
                            let Some(leg) = relocation_standing_cell(stream, collisions, raw)
                            else {
                                // No walkable leg to this far point: reject it
                                // once so the next window picks another heading
                                // instead of retrying the same unreachable cell.
                                self.rejected.push((
                                    target.map(|v| v.floor() as i32),
                                    now + Duration::from_secs(300),
                                ));
                                self.abandon_food_relocation("no_valid_leg");
                                return false;
                            };
                            self.food_relocation_leg = Some(leg);
                            self.food_leg_start =
                                Some((feet[0] - leg[0]).hypot(feet[2] - leg[2]));
                            leg
                        }
                    };
                    close(player);
                    self.goal = Some(leg);
                    self.pursue(objective, "Leave the built pocket to find natural food");
                    self.note("Recovery: leaving built ground to find food");
                    return true;
                }
            }
        }
        // No observed food source: continue useful work instead of stalling.
        false
    }

    /// Actively hunts nearby open-ground cows (and gathers dropped leather/beef)
    /// during Chapter 4 until a full wearable outfit is crafted.
    pub(super) fn hunt_cow_for_leather(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
    ) -> bool {
        let mut drops = Vec::new();
        stream.authority().dropped_items_into(0., &mut drops);
        if let Some(drop) = drops
            .iter()
            .filter(|d| {
                d.item
                    .identifier
                    .as_deref()
                    .is_some_and(|id| id == "minecraft:leather" || id == "minecraft:beef")
                    && (d.position[1] - feet[1]).abs() < 4.
                    && (d.position[0] - feet[0]).hypot(d.position[2] - feet[2]) < 16.
            })
            .min_by(|a, b| {
                let d = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                d(a.position).total_cmp(&d(b.position))
            })
        {
            close(player);
            self.goal = Some(drop.position);
            self.outfit_objective();
            self.note("Outfit: collecting dropped leather");
            return true;
        }
        let distance = |a: &client_world::ActorSnapshot| {
            (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])
        };
        let cow = stream
            .authority()
            .remote_actors()
            .filter(|a| {
                prey(a)
                    && matches!(
                        &a.kind,
                        protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref() == "minecraft:cow"
                    )
                    && a.position.iter().all(|v| v.is_finite())
                    && distance(a) < 28.
                    && (a.position[1] - feet[1]).abs() < 6.
                    && open_ground(stream, collisions, a.position)
            })
            .min_by(|a, b| distance(a).total_cmp(&distance(b)));
        let Some(cow) = cow else {
            return false;
        };
        close(player);
        select_tool(player, "_sword");
        self.hunt_target = Some(cow.runtime_id);
        self.goal = Some(cow.position);
        self.outfit_objective();
        self.note("Outfit: hunting cow for leather");
        true
    }
}
