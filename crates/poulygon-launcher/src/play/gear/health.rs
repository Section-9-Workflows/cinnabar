//! Food and recovery priorities use authoritative health, hunger and inventory.
use super::{Gear, close, equip, items, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

/// Conservative automatic-food policy; unfamiliar foods and effects need explicit support.
pub(crate) fn safe_food(id: &str) -> bool {
    matches!(
        id,
        "minecraft:beef"
            | "minecraft:porkchop"
            | "minecraft:mutton"
            | "minecraft:apple"
            | "minecraft:bread"
            | "minecraft:carrot"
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
    )
}

/// Reserve targets exclude raw meat even when it is safe to eat in an emergency.
pub(crate) fn reserve_food(id: &str) -> bool {
    safe_food(id)
        && !matches!(
            id,
            "minecraft:beef" | "minecraft:porkchop" | "minecraft:mutton"
        )
}

/// Only unnamed adult food animals are eligible for automatic hunting.
pub(crate) fn prey(actor: &client_world::ActorSnapshot) -> bool {
    !actor.is_owned_or_tamed()
        && !actor.is_baby()
        && !actor.life().dead
        && !actor.is_named()
        && matches!(&actor.kind, protocol::ActorKind::Entity { identifier }
            if matches!(identifier.as_ref(), "minecraft:sheep" | "minecraft:cow" | "minecraft:pig"))
}

fn open_ground(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    position: [f32; 3],
) -> bool {
    let base = position.map(|v| v.floor() as i32);
    (-2..=2).all(|x| {
        (-2..=2).all(|z| {
            (0..=2).all(|y| {
                terrain::identifier(stream, collisions, [base[0] + x, base[1] + y, base[2] + z])
                    .is_some_and(|id| {
                        id.ends_with("_leaves")
                            || id.ends_with("_log")
                            || matches!(
                                id,
                                "minecraft:air"
                                    | "minecraft:dirt"
                                    | "minecraft:grass_block"
                                    | "minecraft:grass"
                                    | "minecraft:short_grass"
                                    | "minecraft:tallgrass"
                                    | "minecraft:tall_grass"
                                    | "minecraft:fern"
                                    | "minecraft:leaf_litter"
                                    | "minecraft:stone"
                            )
                    })
            })
        })
    })
}

fn source(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<bool> {
    match terrain::identifier(stream, collisions, p)? {
        "minecraft:oak_leaves" | "minecraft:dark_oak_leaves" => Some(false),
        "minecraft:sweet_berry_bush" => {
            let id = terrain::runtime_id(stream, p)?;
            let state: serde_json::Value = serde_json::from_str(
                collisions.block_canonical_state(stream.network_id_mode(), id)?,
            )
            .ok()?;
            let age = state.get("growth")?;
            (age.get("value").unwrap_or(age).as_i64()? >= 2).then_some(true)
        }
        _ => None,
    }
}

impl Gear {
    pub fn observe_health(&mut self, health: Option<f32>) {
        let Some(health) = health.filter(|v| v.is_finite()) else {
            return;
        };
        let previous = self.health_recovery;
        if health <= 0.5 && health > 0. {
            self.health_recovery = true;
        }
        if health >= 0.8 || health <= 0. {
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

    /// Eat before optional work and rest only when the food bar permits regeneration.
    pub(super) fn nourish(
        &mut self,
        stream: &WorldStream,
        player: &mut PlayerState,
        now: Duration,
    ) -> bool {
        let Some(hunger) = player.facts.hunger() else {
            return false;
        };
        let full = hunger.current() >= hunger.maximum();
        let regenerating = u32::from(hunger.current()) * 10 >= u32::from(hunger.maximum()) * 9;
        if !full {
            let food = items(player)
                .find(|(slot, id, _)| {
                    safe_food(id)
                        && player
                            .inventory
                            .ledger()
                            .backing_stack(*slot)
                            .is_some_and(|stack| {
                                let profile = stream.authority().item_use_profile(stack.network_id);
                                profile.consumption == assets::item_use::ItemConsumption::Eat
                                    && gameplay::item_use::classify(profile, false, 0).is_some()
                            })
                })
                .map(|(slot, id, _)| (slot, id.to_owned()));
            if let Some((slot, id)) = food {
                self.pursue(
                    super::Objective::RecoverHealth,
                    "Eat carried food before optional work",
                );
                close(player);
                if player.inventory.ledger().pending_request_count() != 0
                    || player.inventory.ledger().window_kind().is_some()
                {
                    self.note("Recovery: preparing food inventory");
                    return true;
                }
                if equip(player, slot) {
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
        }
        if self.health_recovery && regenerating {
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

    pub(super) fn forage(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        reserve: bool,
    ) -> bool {
        let hungry = player.facts.hunger().is_some_and(|h| {
            u32::from(h.current()) * 10
                < u32::from(h.maximum()) * if self.health_recovery { 9 } else { 7 }
        });
        let stored = self
            .camp
            .stored
            .iter()
            .filter(|(id, _)| reserve_food(id))
            .map(|(_, n)| *n)
            .sum::<u32>();
        let needs_reserve =
            reserve && super::count(player, safe_food) < 8 + 16u32.saturating_sub(stored);
        if !hungry && !needs_reserve {
            return false;
        }
        if hungry {
            self.pursue(
                super::Objective::RecoverHealth,
                "Food is needed before equipment work",
            );
        } else {
            self.pursue(
                super::Objective::StockFood,
                "Stock three safe food items near the established refuge",
            );
        }
        close(player);
        self.rejected.retain(|(_, until)| *until > now);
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
        if now >= self.food_search && self.food_target.is_none() {
            self.food_search = now + Duration::from_secs(2);
            let mut drops = Vec::new();
            stream.authority().dropped_items_into(0., &mut drops);
            if let Some(drop) = drops
                .iter()
                .filter(|d| {
                    d.item.identifier.as_deref().is_some_and(safe_food)
                        && (d.position[1] - feet[1]).abs() < 3.
                        && (d.position[0] - feet[0]).hypot(d.position[2] - feet[2]) < 12.
                })
                .min_by(|a, b| {
                    let distance = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                    distance(a.position).total_cmp(&distance(b.position))
                })
            {
                self.pickup = Some((drop.position, now + Duration::from_secs(4)));
            }
            if self.pickup.is_none() {
                let base = feet.map(|v| v.floor() as i32);
                let mut best = None;
                let mut score = i32::MAX;
                for x in -10i32..=10 {
                    for z in -10i32..=10 {
                        for y in -1i32..=3 {
                            let p = [base[0] + x, base[1] + y, base[2] + z];
                            let Some(berries) = source(stream, collisions, p) else {
                                continue;
                            };
                            let cost = x * x + z * z + 4 * y * y + if berries { 0 } else { 100 };
                            if cost >= score || self.rejected.iter().any(|(point, _)| *point == p) {
                                continue;
                            }
                            // Avoid harvesting beside buildings or unknown terrain.
                            let natural =
                                (-1..=1).all(|dx| {
                                    (-1..=1).all(|dz| {
                                        (0..=1).all(|dy| {
                                            terrain::identifier(
                                                stream,
                                                collisions,
                                                [p[0] + dx, p[1] + dy, p[2] + dz],
                                            )
                                            .is_some_and(|id| {
                                                id == "minecraft:air"
                                                    || id.ends_with("_leaves")
                                                    || id.ends_with("_log")
                                                    || matches!(
                                                        id,
                                                        "minecraft:dirt"
                                                            | "minecraft:grass_block"
                                                            | "minecraft:grass"
                                                            | "minecraft:short_grass"
                                                            | "minecraft:fern"
                                                            | "minecraft:leaf_litter"
                                                            | "minecraft:sweet_berry_bush"
                                                    )
                                            })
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
        }
        if let Some((point, until)) = self.pickup {
            if now < until {
                self.goal = Some(point);
                self.note("Recovery: collecting nearby food");
                return true;
            }
            self.pickup = None;
        }
        let distance = |a: &client_world::ActorSnapshot| {
            (a.position[0] - feet[0]).hypot(a.position[2] - feet[2])
        };
        let eligible = |a: &&client_world::ActorSnapshot| {
            prey(a)
                && a.position.iter().all(|v| v.is_finite())
                && distance(a) < 12.
                && (a.position[1] - feet[1]).abs() < 4.
                && open_ground(stream, collisions, a.position)
        };
        let animal = self
            .food_animal
            .and_then(|id| stream.authority().actor(id))
            .filter(eligible)
            .or_else(|| {
                stream
                    .authority()
                    .remote_actors()
                    .filter(|a| eligible(a))
                    .min_by(|a, b| distance(a).total_cmp(&distance(b)))
            });
        self.food_animal = animal.map(|a| a.runtime_id);
        if let Some(animal) = animal {
            self.hunt_target = Some(animal.runtime_id);
            self.food_target = None;
            self.goal = Some(animal.position);
            self.note("Recovery: hunting a food animal");
            return true;
        }
        if let Some(target) = self.food_target {
            self.goal = Some(target.map(|v| v as f32 + 0.5));
            if source(stream, collisions, target) == Some(true) {
                self.use_block = Some((target, false));
                self.note("Recovery: harvesting ripe berries");
            } else {
                // Bare hands preserve apple drops; shears and Silk Touch do not.
                if let Some(slot) = (0..protocol::HOTBAR_SLOT_COUNT)
                    .find(|slot| player.inventory.ledger().backing_stack(*slot).is_none())
                {
                    equip(player, slot);
                    self.mine = Some(target);
                    self.note("Recovery: searching oak leaves for apples");
                } else {
                    if let Some(empty) = (protocol::HOTBAR_SLOT_COUNT
                        ..protocol::PLAYER_INVENTORY_SLOTS)
                        .find(|slot| player.inventory.ledger().backing_stack(*slot).is_none())
                    {
                        if let Err(error) =
                            player.inventory_commands().begin_windowless_hotbar_swap(
                                inventory::inventory_ledger::InventoryTarget::Player(empty),
                                0,
                            )
                        {
                            tracing::warn!(?error, "Cannot reserve empty hand for foraging");
                        }
                        self.note("Recovery: moving a hotbar item into the backpack");
                    } else {
                        self.note("Recovery: inventory full; supplies must be deposited");
                    }
                }
            }
        } else {
            self.note("Exploring for safe food before gathering equipment");
        }
        true
    }
}
