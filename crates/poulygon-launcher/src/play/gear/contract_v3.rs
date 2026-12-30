//! Client-side Contract v3.0-draft helpers: observation enrichment, typed action
//! target parsing, episode boundaries, and confirmation frames.
//!
//! All observation fields and confirmation frames are additive so existing v2
//! brain builds continue working without modification.
use super::crafting::{is_log, matching_wool_count};
use super::menu::{ActiveDecision, MenuState};
use super::{Gear, count, planks};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// Tracks life-level episode boundaries and step indices for GRU state reset.
#[derive(Default)]
pub(in crate::play) struct EpisodeTracker {
    episode_index: u64,
    step_index: u64,
    started: bool,
    was_alive: bool,
}

impl EpisodeTracker {
    /// Advances the episode tracker for one emitted observation and returns
    /// `(episode_id, step_index, episode_boundary, gru_state_id)`.
    pub(in crate::play) fn next(
        &mut self,
        session: &str,
        alive: bool,
    ) -> (String, u64, bool, String) {
        let respawn_edge = !self.started || (alive && !self.was_alive);
        if respawn_edge {
            self.episode_index = self.episode_index.saturating_add(1);
            self.step_index = 0;
            self.started = true;
        }
        self.was_alive = alive;
        let step = self.step_index;
        self.step_index = self.step_index.saturating_add(1);
        let episode_id = format!("{session}:ep-{}", self.episode_index);
        let boundary = step == 0;
        let gru_state_id = episode_id.clone();
        (episode_id, step, boundary, gru_state_id)
    }
}

/// Parses a target recipe/item identifier from v3 (`params.recipe.output` or
/// `params.item.id`) or v2 (`params.item` string).
pub(super) fn param_recipe_or_item(params: &BTreeMap<String, Value>) -> Option<&str> {
    params
        .get("recipe")
        .and_then(|v| v.get("output"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            params
                .get("item")
                .and_then(|v| v.get("id").and_then(|s| s.as_str()).or_else(|| v.as_str()))
        })
}

/// Parses a block cell from v3 (`params.block.cell`) or v2 (`params.target`).
pub(super) fn param_block_cell(params: &BTreeMap<String, Value>) -> Option<[i32; 3]> {
    let arr = params
        .get("block")
        .and_then(|v| v.get("cell"))
        .and_then(|v| v.as_array())
        .or_else(|| params.get("target").and_then(|v| v.as_array()))?;
    Some([
        arr.first()?.as_i64()? as i32,
        arr.get(1)?.as_i64()? as i32,
        arr.get(2)?.as_i64()? as i32,
    ])
}

/// Parses a 3D position from v3 (`params.position`) or v2 (`params.goal`).
pub(super) fn param_position(params: &BTreeMap<String, Value>) -> Option<[f32; 3]> {
    let arr = params
        .get("position")
        .and_then(|v| v.as_array())
        .or_else(|| params.get("goal").and_then(|v| v.as_array()))?;
    Some([
        arr.first()?.as_f64()? as f32,
        arr.get(1)?.as_f64()? as f32,
        arr.get(2)?.as_f64()? as f32,
    ])
}

/// Resolves a v3 entity target (`params.entity.runtime_id` against live actors,
/// falling back to `params.entity.position`).
pub(super) fn param_entity_target(
    params: &BTreeMap<String, Value>,
    stream: &WorldStream,
) -> Option<[f32; 3]> {
    let entity = params.get("entity")?.as_object()?;
    if let Some(id) = entity.get("runtime_id").and_then(|v| v.as_u64())
        && let Some(actor) = stream.authority().actor(id)
        && !actor.life().dead
    {
        return Some(actor.position);
    }
    let arr = entity.get("position")?.as_array()?;
    Some([
        arr.first()?.as_f64()? as f32,
        arr.get(1)?.as_f64()? as f32,
        arr.get(2)?.as_f64()? as f32,
    ])
}

/// Converts a v3 compass `params.direction` into a target point `distance` blocks away.
pub(super) fn param_direction_goal(
    params: &BTreeMap<String, Value>,
    feet: [f32; 3],
    distance: f32,
) -> Option<[f32; 3]> {
    let dir = params.get("direction")?.as_str()?.to_ascii_lowercase();
    let (dx, dz): (f32, f32) = match dir.as_str() {
        "north" | "n" => (0., -1.),
        "south" | "s" => (0., 1.),
        "east" | "e" => (1., 0.),
        "west" | "w" => (-1., 0.),
        "ne" | "northeast" => (0.707, -0.707),
        "nw" | "northwest" => (-0.707, -0.707),
        "se" | "southeast" => (0.707, 0.707),
        "sw" | "southwest" => (-0.707, 0.707),
        _ => return None,
    };
    Some([feet[0] + dx * distance, feet[1], feet[2] + dz * distance])
}

/// Builds the explicit Contract v3 missing-data mask (0 = present, 1 = missing).
pub(in crate::play) fn missing_mask(observation: &Value) -> Value {
    let voxel_missing = observation
        .get("voxel")
        .is_none_or(|v| v.is_null() || !v.is_object());
    let item_counts_missing = observation.get("item_counts").is_none_or(Value::is_null)
        && observation.get("inventory").is_none_or(Value::is_null);
    let recipe_prereqs_missing = observation
        .get("recipe_prerequisites")
        .is_none_or(|v| !v.is_array());
    let goal_missing = observation.get("goal").is_none_or(Value::is_null);
    let task_missing = observation.get("task").is_none_or(Value::is_null);
    let episode_missing = observation
        .get("episode_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty);
    let last_damage_missing = observation.get("last_damage").is_none_or(Value::is_null);
    let threats_missing = observation.get("threats").is_none_or(|v| !v.is_array());
    let hunger_missing = observation.get("hunger").is_none_or(Value::is_null);
    let health_missing = observation.get("health").is_none_or(Value::is_null);
    let executed_action_missing = observation
        .get("executed_action")
        .is_none_or(Value::is_null)
        && observation.get("active_choice").is_none_or(Value::is_null);
    let confirmed_outcome_missing = true;
    let demo_fields_missing = observation.get("action_source").is_none_or(Value::is_null)
        || observation.get("demo_session_id").is_none_or(Value::is_null)
        || observation.get("controller_mode").is_none_or(Value::is_null)
        || observation.get("interruptions").is_none_or(|v| !v.is_array())
        || observation.get("stage").is_none_or(Value::is_null);
    json!({
        "voxel": u8::from(voxel_missing),
        "item_counts": u8::from(item_counts_missing),
        "recipe_prerequisites": u8::from(recipe_prereqs_missing),
        "goal": u8::from(goal_missing),
        "task": u8::from(task_missing),
        "episode_id": u8::from(episode_missing),
        "last_damage": u8::from(last_damage_missing),
        "threats": u8::from(threats_missing),
        "hunger": u8::from(hunger_missing),
        "health": u8::from(health_missing),
        "executed_action": u8::from(executed_action_missing),
        "confirmed_outcome": u8::from(confirmed_outcome_missing),
        "demo_fields": u8::from(demo_fields_missing),
    })
}

/// Reads server-confirmed held item identifier, selected hotbar slot (`0..9`),
/// and open inventory/container window kind.
pub(in crate::play) fn hand_and_window(
    player: &PlayerState,
) -> (Option<String>, Option<u8>, Option<String>) {
    let mode = player.facts.player_game_mode();
    let slot = player.inventory.selected_hotbar_slot(mode);
    let ledger = player.inventory.ledger();
    let held_item = slot
        .and_then(|s| ledger.backing_stack(s))
        .and_then(|stack| ledger.negotiated_item_entry(stack.network_id))
        .map(|entry| entry.identifier.to_string());
    let window_kind = ledger
        .window_kind()
        .map(|k| format!("{k:?}"))
        .or_else(|| ledger.screen_accepts_gestures().then(|| "Personal".to_owned()));
    (held_item, slot, window_kind)
}

/// Formats the latest server `ItemStackResponse` acknowledgement for crafting.
pub(in crate::play) fn craft_ack_json(
    ack: Option<&(i32, String, String, bool)>,
) -> Value {
    match ack {
        Some((request_id, output, status, accepted)) => json!({
            "request_id": request_id,
            "output": output,
            "status": status,
            "accepted": accepted,
        }),
        None => Value::Null,
    }
}

/// Builds a Contract v3 `skill_started` confirmation frame.
pub(in crate::play) fn skill_started_frame(
    active: &ActiveDecision,
    player: &PlayerState,
) -> Value {
    let (held_item, selected_hotbar_slot, window_kind) = hand_and_window(player);
    json!({
        "kind": "skill_started",
        "decision_id": active.decision_id,
        "skill": active.choice,
        "params": active.params,
        "held_item": held_item,
        "selected_hotbar_slot": selected_hotbar_slot,
        "window_kind": window_kind,
        "craft_ack": Value::Null,
        "at": active.started_epoch,
    })
}

/// Builds a Contract v3 `skill_completed` or `skill_blocked` frame from a
/// terminal decision `outcome` record.
pub(in crate::play) fn skill_terminal_frame(
    record: &Value,
    player: &PlayerState,
    placed_block: Option<([i32; 3], &'static str)>,
    craft_ack: Option<&(i32, String, String, bool)>,
    inventory_before_death: Option<&BTreeMap<String, u32>>,
) -> Value {
    let status = record["status"].as_str().unwrap_or("failed");
    let skill = record["choice"].as_str().unwrap_or("");
    let decision_id = &record["decision_id"];
    let at = record["ended_at"].as_f64().unwrap_or(0.);
    let (held_item, selected_hotbar_slot, window_kind) = hand_and_window(player);
    let ack = craft_ack_json(craft_ack);
    if status == "succeeded" {
        let params = &record["params"];
        let expected = params["recipe"]["output"].as_str().or_else(|| params["item"].as_str());
        if matches!(skill, "mine" | "equip" | "craft" | "hunt_animals" | "place_bed") {
            eprintln!(
                "Skill gain at={at} decision={decision_id} skill={skill} item={expected:?} ore={} inventory={} equipment={}",
                params["ore"], record["delta"]["inventory"], record["delta"]["equipment"],
            );
        }
        let best_gain = record["delta"]["inventory"]
            .as_object()
            .and_then(|m| {
                m.iter()
                    .filter_map(|(k, v)| {
                        let d = v.as_i64()?;
                        (d > 0).then_some((k.clone(), d))
                    })
                    .max_by_key(|(id, d)| {
                        let requested = match skill {
                            "mine" => match params["ore"].as_str() {
                                Some("minecraft:iron_ore") => id == "minecraft:raw_iron",
                                Some("minecraft:stone") => id == "minecraft:cobblestone",
                                _ => false,
                            },
                            "craft" => match expected {
                                Some("minecraft:bed") => super::crafting::is_bed(id),
                                Some("minecraft:planks") => planks(id),
                                _ => expected == Some(id.as_str()),
                            },
                            "hunt_animals" if params["kind"] == "bed_wool" => {
                                id.ends_with("_wool") || id == "minecraft:wool"
                            }
                            _ => false,
                        };
                        (requested, *d)
                    })
            });
        let (item, count) = match best_gain {
            Some((id, n)) => (json!(id), json!(n)),
            None => (Value::Null, Value::Null),
        };
        let placed = placed_block
            .filter(|_| matches!(skill, "craft" | "place_bed" | "build_shelter" | "hide"))
            .map(|(cell, id)| json!({ "cell": cell, "item": id }));
        json!({
            "kind": "skill_completed",
            "decision_id": decision_id,
            "skill": skill,
            "params": record["params"],
            "item": item,
            "count": count,
            "placed_block": placed,
            "hunger": record["after"]["hunger"],
            "health": record["after"]["health"],
            "held_item": held_item,
            "selected_hotbar_slot": selected_hotbar_slot,
            "window_kind": window_kind,
            "craft_ack": ack,
            "at": at,
        })
    } else {
        let reason = record["reason"].as_str().unwrap_or("failed");
        let mut frame = json!({
            "kind": "skill_blocked",
            "params": record["params"],
            "decision_id": decision_id,
            "skill": skill,
            "reason": reason,
            "held_item": held_item,
            "selected_hotbar_slot": selected_hotbar_slot,
            "window_kind": window_kind,
            "craft_ack": ack,
            "at": at,
        });
        if reason == "died"
            && let Some(pre_death) = inventory_before_death
        {
            frame["inventory_before_death"] = json!(pre_death);
            frame["after_inventory"] = record["after"]["inventory"].clone();
        }
        frame
    }
}

/// Builds a Contract v3 `intervention` frame following Section 4.3/4.4 without
/// colliding with the top-level `"kind": "intervention"` envelope.
pub(in crate::play) fn intervention_frame(
    active: Option<&ActiveDecision>,
    intervention_kind: &str,
    reason: &str,
    mut detail: Value,
) -> Value {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.);
    if let Some(obj) = detail.as_object_mut() {
        obj.insert("kind".to_owned(), json!(intervention_kind));
    }
    json!({
        "kind": "intervention",
        "action_source": "rule_intervention",
        "intervention_kind": intervention_kind,
        "decision_id": active.and_then(|a| a.decision_id.as_deref()),
        "skill": active.map(|a| a.choice.as_str()),
        "reason": reason,
        "detail": detail,
        "at": at,
    })
}

impl Gear {
    /// Evaluates core survival recipe prerequisites strictly from server-confirmed
    /// inventory counts and verified local crafting-table reachability.
    pub(in crate::play) fn recipe_prerequisites(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Vec<Value> {
        let logs = count(player, is_log);
        let boards = count(player, planks);
        let sticks = count(player, |id| id == "minecraft:stick");
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let diamonds = count(player, |id| id == "minecraft:diamond");
        let coal_or_charcoal =
            count(player, |id| matches!(id, "minecraft:coal" | "minecraft:charcoal"));
        let fuel = coal_or_charcoal + count(player, is_log) + count(player, planks);
        let leather = count(player, |id| id == "minecraft:leather");
        let wool = matching_wool_count(player);
        let table_in_reach = self
            .known_crafting_table(stream, collisions, feet, state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;

        let entry = |output: &str, ingredients: &[(&str, u32, u32)], needs_table: bool| {
            let have_all = ingredients.iter().all(|(_, req, avail)| avail >= req);
            let station = if needs_table {
                json!({ "item": "minecraft:crafting_table", "in_reach": table_in_reach })
            } else {
                Value::Null
            };
            let ing: Vec<Value> = ingredients
                .iter()
                .map(|(item, req, avail)| {
                    json!({ "item": item, "required": req, "available": avail })
                })
                .collect();
            let needed = super::outfit::needs_defense_piece(player, output);
            json!({
                "item": output,
                "ingredients": ing,
                "station": station,
                "ready": needed && have_all && (!needs_table || table_in_reach),
            })
        };

        let furnace = self.known_own_furnace(stream, collisions, feet, now);
        let pending = self.furnace_pending_output == Some("minecraft:iron_ingot");
        let lit = furnace.is_some_and(|cell| super::terrain::identifier(stream, collisions, cell)
            == Some("minecraft:lit_furnace"));
        let mut ingot = entry("minecraft:iron_ingot", &[
            ("minecraft:raw_iron", 1, count(player, |id| id == "minecraft:raw_iron")),
            ("fuel", u32::from(!lit), u32::from(super::crafting::smelt::find_fuel_slot_for(player, "minecraft:iron_ingot").is_some())),
        ], false);
        ingot["station"] = json!({"item":"minecraft:furnace","in_reach":furnace.is_some(),"pending":pending,"lit":lit});
        ingot["ready"] = json!(self.can_smelt_now(stream,collisions,player,feet,"minecraft:iron_ingot",now));
        let mut place = entry("place_furnace", &[("minecraft:furnace", 1, count(player, |id| id == "minecraft:furnace"))], false);
        if place["ready"] == true {
            place["ready"] = json!(furnace.is_none() && self.home_fixture_spots(stream, collisions, feet, now).beside_table.is_some());
        }
        vec![
            ingot, place,
            entry("minecraft:planks", &[("minecraft:log", 1, logs)], false),
            entry("minecraft:crafting_table", &[("minecraft:planks", 4, boards)], false),
            entry("minecraft:stick", &[("minecraft:planks", 2, boards)], false),
            entry(
                "minecraft:wooden_sword",
                &[("minecraft:planks", 2, boards), ("minecraft:stick", 1, sticks)],
                true,
            ),
            entry(
                "minecraft:wooden_pickaxe",
                &[("minecraft:planks", 3, boards), ("minecraft:stick", 2, sticks)],
                true,
            ),
            entry(
                "minecraft:stone_sword",
                &[("minecraft:cobblestone", 2, cobble), ("minecraft:stick", 1, sticks)],
                true,
            ),
            entry(
                "minecraft:stone_pickaxe",
                &[("minecraft:cobblestone", 3, cobble), ("minecraft:stick", 2, sticks)],
                true,
            ),
            entry(
                "minecraft:iron_sword",
                &[("minecraft:iron_ingot", 2, iron), ("minecraft:stick", 1, sticks)],
                true,
            ),
            entry(
                "minecraft:iron_pickaxe",
                &[("minecraft:iron_ingot", 3, iron), ("minecraft:stick", 2, sticks)],
                true,
            ),
            entry(
                "minecraft:bed",
                &[("minecraft:wool", 3, wool), ("minecraft:planks", 3, boards)],
                true,
            ),
            entry("minecraft:door", &[("minecraft:planks", 6, boards)], true),
            entry("minecraft:furnace", &[("minecraft:cobblestone", super::crafting::smelt::FURNACE_COBBLE, cobble)], true),
            entry(
                "minecraft:cooked_chicken",
                &[
                    ("minecraft:chicken", 1, count(player, |id| id == "minecraft:chicken")),
                    ("fuel", 1, fuel),
                ],
                false,
            ),
            entry(
                "minecraft:torch",
                &[
                    ("minecraft:charcoal", 1, coal_or_charcoal),
                    ("minecraft:stick", 1, sticks),
                ],
                false,
            ),
            entry(
                "minecraft:shield",
                &[("minecraft:iron_ingot", 1, iron), ("minecraft:planks", 6, boards)],
                true,
            ),
            entry(
                "minecraft:diamond_boots",
                &[("minecraft:diamond", 4, diamonds)],
                true,
            ),
            entry(
                "minecraft:diamond_helmet",
                &[("minecraft:diamond", 5, diamonds)],
                true,
            ),
            entry(
                "minecraft:diamond_leggings",
                &[("minecraft:diamond", 7, diamonds)],
                true,
            ),
            entry(
                "minecraft:diamond_chestplate",
                &[("minecraft:diamond", 8, diamonds)],
                true,
            ),
            entry("minecraft:iron_boots", &[("minecraft:iron_ingot", 4, iron)], true),
            entry("minecraft:iron_helmet", &[("minecraft:iron_ingot", 5, iron)], true),
            entry("minecraft:iron_leggings", &[("minecraft:iron_ingot", 7, iron)], true),
            entry("minecraft:iron_chestplate", &[("minecraft:iron_ingot", 8, iron)], true),
            entry("minecraft:leather_boots", &[("minecraft:leather", 4, leather)], true),
            entry("minecraft:leather_helmet", &[("minecraft:leather", 5, leather)], true),
            entry("minecraft:leather_leggings", &[("minecraft:leather", 7, leather)], true),
            entry("minecraft:leather_chestplate", &[("minecraft:leather", 8, leather)], true),
        ]
    }

    /// Builds Contract v3 `goal`, `task`, and `continue_semantics` observation fields.
    pub(in crate::play) fn v3_goal_and_task(
        &self,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> (Value, Value, &'static str) {
        if self.home_route_active || self.home_route_interrupted_at.is_some() {
            let state = match self.home_route_status {
                "arrived" => "completed",
                "failed" => "blocked",
                _ => "running",
            };
            let current_leg = self.home_route_goal.map(|goal| json!(goal));
            let distance = (feet[0] - self.home_center().unwrap_or(feet)[0])
                .hypot(feet[2] - self.home_center().unwrap_or(feet)[2]);
            let task = json!({
                "id": format!("home_route-{}", self.home_route_id),
                "task": "go_home",
                "kind": "home_route",
                "start": self.home_route_started_at.as_secs_f64(),
                "current_leg": current_leg,
                "status": self.home_route_status,
                "state": state,
                "step": "home_route_leg",
                "elapsed_seconds": now.saturating_sub(self.home_route_started_at).as_secs_f64(),
                "progress": {
                    "home_distance": distance,
                    "leg_index": self.home_route_leg_index,
                    "blocks_closer": self.get_safe.progress_blocks,
                    "server_acknowledged": player.inventory.ledger().pending_request_count() == 0
                        && self.waiting_craft.is_none(),
                },
                "blocked_reason": self.home_route_reason,
                "reason": self.home_route_reason,
            });
            return (Value::Null, task, "hold_running_skill");
        }
        let Some(active) = self.active_decision.as_ref() else {
            if self.teacher.active
                && let Some(action) = self.teacher.last_action.as_deref()
            {
                let elapsed = self
                    .teacher
                    .started_at
                    .map_or(0., |s| now.saturating_sub(s).as_secs_f64());
                let target = if !self.teacher.last_params.is_null() {
                    self.teacher.last_params.clone()
                } else if let Some(goal) = self.goal {
                    json!({ "position": goal })
                } else {
                    Value::Null
                };
                let goal = json!({
                    "behaviour": action,
                    "target": target,
                    "reason": self.objective_reason,
                });
                let task = json!({
                    "id": self.teacher.demo_session_id.as_deref().unwrap_or(action),
                    "state": "running",
                    "step": self.status,
                    "elapsed_seconds": elapsed,
                    "progress": {
                        "server_acknowledged": player.inventory.ledger().pending_request_count() == 0
                            && self.waiting_craft.is_none(),
                    },
                });
                return (goal, task, "none");
            }
            if self.get_safe.active {
                let task = json!({
                    "id": "get_safe",
                    "task": "get_safe",
                    "kind": "get_safe",
                    "start": self.get_safe.started_at.as_secs_f64(),
                    "status": self.get_safe.step,
                    "state": "running",
                    "step": self.get_safe.step,
                    "elapsed_seconds": now.saturating_sub(self.get_safe.started_at).as_secs_f64(),
                    "progress": { "blocks_closer": self.get_safe.progress_blocks },
                    "blocked_reason": self.get_safe.blocked_reason,
                    "reason": self.get_safe.blocked_reason,
                    "blocker_cell": self.get_safe.blocker_cell,
                });
                return (Value::Null, task, "none");
            }
            return (Value::Null, Value::Null, "none");
        };
        let elapsed = now.saturating_sub(active.started_at).as_secs_f64();
        let mut progress = active.progress(feet, player);
        let placed_blocks = self
            .last_placed_block
            .map(|(cell, item)| vec![json!({ "cell": cell, "item": item })])
            .unwrap_or_default();
        progress["placed_blocks"] = json!(placed_blocks);
        progress["server_acknowledged"] = json!(
            player.inventory.ledger().pending_request_count() == 0 && self.waiting_craft.is_none()
        );
        progress["blocked_reason"] = json!(active.failure_reason);
        let target = if !active.params.is_empty() {
            json!(active.params)
        } else if let Some(goal) = self.goal {
            json!({ "position": goal })
        } else {
            Value::Null
        };
        let goal = json!({
            "behaviour": active.choice,
            "target": target,
            "reason": self.objective_reason,
        });
        let mut task = json!({
            "id": active.decision_id.as_deref().unwrap_or(active.choice.as_str()),
            "task": active.choice.as_str(),
            "state": "running",
            "step": self.status,
            "elapsed_seconds": elapsed,
            "progress": progress,
            "blocked_reason": active.failure_reason,
        });
        if self.get_safe.active {
            task["task"] = json!("get_safe");
            task["step"] = json!(self.get_safe.step);
            task["elapsed_seconds"] =
                json!(now.saturating_sub(self.get_safe.started_at).as_secs_f64());
            task["progress"] = json!({
                "blocks_closer": self.get_safe.progress_blocks,
                "server_acknowledged": progress["server_acknowledged"],
            });
            task["blocked_reason"] = json!(self.get_safe.blocked_reason);
            if let Some(cell) = self.get_safe.blocker_cell {
                task["blocker_cell"] = json!(cell);
            }
        }
        (goal, task, "hold_running_skill")
    }
}

/// Offer exact craft targets to the planner alongside the menu's default recipe.
/// Movement and hunting inherit the menu's route, time and structure checks.
pub(in crate::play) fn skill_options(
    candidates: &[Value],
    recipes: &[Value],
    player: &PlayerState,
) -> Vec<Value> {
    let mut options = Vec::new();
    for offer in candidates {
        let id = offer["id"].as_str().unwrap_or_default();
        let params = &offer["params"];
        let chain = match id {
            "hunt_animals" if matches!(params["kind"].as_str(), Some("bed_wool" | "food")) => "bed",
            "place_bed" => "bed",
            "gather_wood" => "bed_iron",
            "mine" if params["ore"].is_string() => "iron",
            "equip" => "iron",
            "craft" => {
                for recipe in recipes {
                    let item = recipe["item"].as_str().unwrap_or_default();
                    let chain = match item {
                        "minecraft:planks" | "minecraft:crafting_table" => "bed_iron",
                        "minecraft:bed" => "bed",
                        "minecraft:stick" | "minecraft:wooden_pickaxe" | "minecraft:stone_pickaxe"
                        | "minecraft:furnace" | "place_furnace" | "minecraft:iron_ingot"
                        | "minecraft:shield" | "minecraft:iron_boots" | "minecraft:iron_helmet"
                        | "minecraft:iron_chestplate" | "minecraft:iron_leggings" => "iron",
                        _ => continue,
                    };
                    options.push(json!({
                        "chain":chain, "id":id, "params":{"item":item},
                        "ready": recipe["ready"] == true || params["item"] == item,
                        "prerequisite":item,
                    }));
                }
                if params["item"] != super::crafting::PLACE_TABLE_ITEM {
                    continue;
                }
                "bed_iron"
            }
            _ => continue,
        };
        options.push(json!({
            "chain":chain, "id":id, "params":params, "goal":offer["goal"], "ready":true,
            "matching_wool":matching_wool_count(player), "planks":count(player,planks),
            "stone_pick_or_better":count(player,super::crafting::is_stone_or_better_pickaxe)>0,
        }));
    }
    options
}

/// Preserve v2 item strings while exposing typed targets to newer planners.
pub(in crate::play) fn type_skill_targets(candidates: &mut [Value]) {
    for offer in candidates {
        match offer["id"].as_str() {
            Some("craft") => {
                if let Some(item) = offer["params"]["item"].as_str() {
                    let station = super::crafting::recipe_station(item);
                    let recipe = json!({"output":item,"station":station});
                    offer["params"]["recipe"] = recipe;
                }
            }
            Some("mine" | "hunt_animals" | "gather_wood" | "place_bed" | "follow_route")
                if offer["goal"].is_array() && offer["params"]["position"].is_null() =>
            {
                offer["params"]["position"] = offer["goal"].clone();
            }
            _ => {}
        }
    }
}
