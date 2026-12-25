//! Runtime-controlled Stage 1 teacher demonstration capture (default OFF).
//!
//! Activated only when the brain sends a decision with `mode == "shadow"` and a
//! non-empty `teacher_stage` field; deactivated immediately when a decision
//! returns to `mode == "drive"` or drops `teacher_stage`, requiring no client
//! restart or Realm reconnect.
//!
//! Records Gap (b) legacy-tick `executed_action` + typed Contract v3 `params`
//! when `active_decision` is `None`, emits `interruptions` and Contract v3
//! `intervention` frames when a legacy reflex pre-empts the active stage, and
//! emits Stage 1 (`log_acquired_retained`) server-confirmed checkpoints.
use super::contract_v3::{hand_and_window, intervention_frame};
use super::starter;
use super::{BrainExecution, Gear, Objective, PIT_SWIM, count, items, log};
use crate::play::manders::{BrainTeacherDirective, TeacherProvenance};
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

const MAX_INTERRUPTIONS: usize = 64;
const LOG_RETAIN_SECS: u64 = 300;
const STAGE_TIMEOUT_SECS: u64 = 2700;

fn now_epoch_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.)
}

/// Normalizes brain `teacher_stage` strings onto the Contract v3 Section 2.7
/// `stage` enum.
pub(super) fn normalize_stage(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "log" | "stage1" | "stage_1" | "log_acquired_retained" | "gather_wood" => {
            "log_acquired_retained"
        }
        "craft" | "stage2" | "stage_2" | "table_tool_crafting" => "table_tool_crafting",
        "food" | "stage3" | "stage_3" | "food_acquired_eaten" => "food_acquired_eaten",
        "shelter" | "stage4" | "stage_4" | "retreat_closed_shelter" => "retreat_closed_shelter",
        _ => "other",
    }
}

#[derive(Default)]
pub(super) struct TeacherCapture {
    pub(super) active: bool,
    window_seq: u64,
    pub(super) demo_session_id: Option<String>,
    pub(super) stage: Option<&'static str>,
    pub(super) started_at: Option<Duration>,
    stage_start_logs: u32,
    log_acquired_emitted: bool,
    log_acquired_at: Option<Duration>,
    log_retained_5m_emitted: bool,
    timeout_emitted: bool,
    was_alive: bool,
    pub(super) last_action: Option<String>,
    pub(super) last_params: Value,
    pub(super) interruptions: Vec<Value>,
}

impl TeacherCapture {
    pub(super) fn provenance(&self) -> Option<TeacherProvenance> {
        if !self.active {
            return None;
        }
        Some(TeacherProvenance {
            action_source: "teacher".to_owned(),
            demo_session_id: self.demo_session_id.clone()?,
            controller_mode: "teacher".to_owned(),
            stage: self.stage?.to_owned(),
        })
    }

    fn checkpoint_frame(
        &self,
        checkpoint: &str,
        status: &str,
        extra: Value,
    ) -> Value {
        let mut frame = json!({
            "kind": "stage_checkpoint",
            "action_source": "teacher",
            "demo_session_id": self.demo_session_id,
            "controller_mode": "teacher",
            "stage": self.stage,
            "checkpoint": checkpoint,
            "status": status,
            "at": now_epoch_secs(),
        });
        if let (Some(dst), Some(src)) = (frame.as_object_mut(), extra.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        frame
    }
}

impl Gear {
    /// Current runtime teacher provenance for `MandersLink` frame stamping.
    pub(in crate::play) fn teacher_provenance(&self) -> Option<TeacherProvenance> {
        self.teacher.provenance()
    }

    /// Active teacher demonstration fields to stamp on emitted observations.
    /// Returns `None` when teacher capture is off so normal neural play keeps
    /// `missing_mask.demo_fields = 1`.
    pub(in crate::play) fn teacher_observation_fields(&self) -> Option<Value> {
        if !self.teacher.active {
            return None;
        }
        Some(json!({
            "action_source": "teacher",
            "demo_session_id": self.teacher.demo_session_id,
            "controller_mode": "teacher",
            "stage": self.teacher.stage,
            "interruptions": self.teacher.interruptions,
        }))
    }

    /// During Stage 1 (`log_acquired_retained`), keep gathering until a new log
    /// is confirmed even when standing beside the adopted refuge. Always `false`
    /// when teacher capture is off.
    pub(super) fn teacher_needs_log_for_stage1(&self, player: &PlayerState) -> bool {
        self.teacher.active
            && self.teacher.stage == Some("log_acquired_retained")
            && !self.teacher.log_acquired_emitted
            && count(player, log) <= self.teacher.stage_start_logs
    }

    /// During Stage 1 (`log_acquired_retained`), keep at least one acquired log
    /// uncrafted so the 5-minute retention checkpoint can be verified live
    /// without spilling into Stage 2 crafting. Always `false` when teacher
    /// capture is off.
    pub(super) fn hold_log_for_stage1(&self, player: &PlayerState) -> bool {
        self.teacher.active
            && self.teacher.stage == Some("log_acquired_retained")
            && count(player, log) > 0
    }

    /// Synchronizes runtime teacher capture with the brain's latest decision.
    /// Returns `true` if teacher capture just activated on this tick.
    pub(in crate::play) fn sync_teacher_mode(
        &mut self,
        directive: BrainTeacherDirective,
        session: &str,
        player: &PlayerState,
        now: Duration,
    ) -> bool {
        match directive {
            BrainTeacherDirective::None => false,
            BrainTeacherDirective::Off => {
                if self.teacher.active {
                    if self.teacher.stage == Some("log_acquired_retained")
                        && !self.teacher.log_retained_5m_emitted
                    {
                        let elapsed = self
                            .teacher
                            .started_at
                            .map_or(0., |s| now.saturating_sub(s).as_secs_f64());
                        let frame = self.teacher.checkpoint_frame(
                            "window_ended",
                            "failed",
                            json!({
                                "reason": "superseded",
                                "log_acquired": self.teacher.log_acquired_emitted,
                                "total_logs": count(player, log),
                                "elapsed_seconds": elapsed,
                            }),
                        );
                        self.menu_interventions.push(frame);
                    }
                    tracing::info!(
                        demo_session_id = ?self.teacher.demo_session_id,
                        stage = ?self.teacher.stage,
                        "Runtime teacher capture deactivated; neural drive restored"
                    );
                    self.teacher.active = false;
                    self.teacher.demo_session_id = None;
                    self.teacher.stage = None;
                    self.teacher.started_at = None;
                    self.teacher.log_acquired_emitted = false;
                    self.teacher.log_acquired_at = None;
                    self.teacher.log_retained_5m_emitted = false;
                    self.teacher.timeout_emitted = false;
                    self.teacher.last_action = None;
                    self.teacher.last_params = Value::Null;
                    self.teacher.interruptions.clear();
                }
                false
            }
            BrainTeacherDirective::Active {
                stage,
                demo_session_id,
            } => {
                let norm = normalize_stage(&stage);
                let session_changed = demo_session_id.is_some()
                    && self.teacher.demo_session_id != demo_session_id;
                let entering = !self.teacher.active
                    || self.teacher.stage != Some(norm)
                    || session_changed;
                if entering {
                    if self.teacher.active
                        && self.teacher.stage == Some("log_acquired_retained")
                        && !self.teacher.log_retained_5m_emitted
                    {
                        let frame = self.teacher.checkpoint_frame(
                            "window_ended",
                            "failed",
                            json!({
                                "reason": "superseded",
                                "log_acquired": self.teacher.log_acquired_emitted,
                                "total_logs": count(player, log),
                            }),
                        );
                        self.menu_interventions.push(frame);
                    }
                    self.teacher.window_seq = self.teacher.window_seq.saturating_add(1);
                    let id = demo_session_id
                        .unwrap_or_else(|| format!("{session}:demo-{}", self.teacher.window_seq));
                    let initial_logs = count(player, log);
                    self.teacher.active = true;
                    self.teacher.demo_session_id = Some(id.clone());
                    self.teacher.stage = Some(norm);
                    self.teacher.started_at = Some(now);
                    self.teacher.stage_start_logs = initial_logs;
                    self.teacher.log_acquired_emitted = false;
                    self.teacher.log_acquired_at = None;
                    self.teacher.log_retained_5m_emitted = false;
                    self.teacher.timeout_emitted = false;
                    self.teacher.was_alive = true;
                    self.teacher.last_action = None;
                    self.teacher.last_params = Value::Null;
                    self.teacher.interruptions.clear();
                    let frame = self.teacher.checkpoint_frame(
                        "stage_started",
                        "started",
                        json!({ "initial_logs": initial_logs }),
                    );
                    self.menu_interventions.push(frame);
                    tracing::info!(
                        demo_session_id = %id,
                        stage = norm,
                        initial_logs,
                        "Runtime teacher capture activated"
                    );
                }
                entering
            }
        }
    }

    /// Derives canonical Contract v3 `(behaviour_id, typed_params)` for a tick
    /// executed by the legacy gear path (`active_decision.is_none()`).
    fn derive_legacy_action(
        &self,
        stream: &WorldStream,
        player: &PlayerState,
    ) -> (&'static str, Value) {
        let mut params = serde_json::Map::new();
        if let Some(goal) = self.goal {
            params.insert("position".to_owned(), json!(goal));
        }
        if let Some(cell) = self.mine.or(self.use_block.map(|(p, _)| p)) {
            params.insert("block".to_owned(), json!({ "cell": cell, "item": Value::Null }));
        }
        let action = if self.sleeping() {
            if let Some(bed) = self.camp.bed_cell() {
                params.insert(
                    "block".to_owned(),
                    json!({ "cell": bed, "item": "minecraft:bed" }),
                );
            }
            "sleep_in_bed"
        } else if self.eating {
            let (held, _, _) = hand_and_window(player);
            if let Some(item) = held {
                params.insert("item".to_owned(), json!({ "id": item, "count": 1 }));
            }
            "eat"
        } else if self.hide.is_some() {
            "hide"
        } else if self.tunnel_out.is_some() || self.dig_out_active || self.recovering() {
            "dig_out"
        } else if self.status == PIT_SWIM {
            "water_breakout"
        } else if self.placing_bed || self.using_bed {
            "place_bed"
        } else if self.waiting_craft.is_some()
            || self.placing_table
            || self.placing_fixture.is_some()
        {
            if let Some(craft) = self.waiting_craft.as_ref() {
                let station = self.table.map(|_| "minecraft:crafting_table");
                params.insert(
                    "recipe".to_owned(),
                    json!({ "output": craft.output(), "station": station }),
                );
            } else if let Some(block) = self.placing_fixture {
                params.insert(
                    "recipe".to_owned(),
                    json!({ "output": block, "station": Value::Null }),
                );
            } else if self.placing_table {
                params.insert(
                    "recipe".to_owned(),
                    json!({ "output": "minecraft:crafting_table", "station": Value::Null }),
                );
            }
            "craft"
        } else if self.pickup.is_some() {
            "collect_drops"
        } else if self.tree.is_some()
            || self.wood_trip.is_some()
            || (self.objective == Objective::EquipWeapon
                && (self.mine.is_some() || self.jobs.starter == starter::Stage::Gather))
        {
            "gather_wood"
        } else if self.objective == Objective::Defend {
            "fight"
        } else if self.objective == Objective::Escape {
            "flee"
        } else if self.objective == Objective::StockFood {
            if let Some(id) = self.hunt_target {
                if let Some(actor) = stream.authority().actor(id) {
                    let kind = match &actor.kind {
                        protocol::ActorKind::Entity { identifier } => identifier.as_ref(),
                        protocol::ActorKind::Player { .. } => "minecraft:player",
                    };
                    params.insert(
                        "entity".to_owned(),
                        json!({
                            "runtime_id": id,
                            "kind": kind,
                            "position": actor.position,
                        }),
                    );
                }
                "hunt_animals"
            } else {
                "forage_food"
            }
        } else if self.objective == Objective::SecureShelter || self.securing_refuge {
            if self.home_adopted {
                "go_home"
            } else {
                "build_shelter"
            }
        } else if self.objective == Objective::Rest {
            "rest"
        } else {
            "explore"
        };
        (action, Value::Object(params))
    }

    /// Maps a legacy reflex action during Stage 1 to its Contract v3
    /// `intervention_kind`, returning `None` for the stage's own primary skills.
    fn teacher_reflex_kind(&self, action: &str) -> Option<&'static str> {
        let stage1 = self.teacher.stage == Some("log_acquired_retained");
        match action {
            "eat" => Some("starvation"),
            "flee" | "fight" | "hide" | "dig_out" | "water_breakout" => Some("survival"),
            "sleep_in_bed" => Some("safety_return"),
            "go_home" | "build_shelter" | "rest"
                if stage1 && !self.teacher.log_acquired_emitted =>
            {
                Some("safety_return")
            }
            _ => None,
        }
    }

    /// Gap (b) + Stage 1 teacher instrumentation. Runs right after `Gear::update`
    /// whenever `active_decision` is `None`.
    pub(in crate::play) fn observe_legacy_tick(
        &mut self,
        stream: &WorldStream,
        player: &PlayerState,
        alive: bool,
        now: Duration,
        tick: Option<u64>,
        last_alive_inventory: &BTreeMap<String, u32>,
    ) {
        if self.active_decision.is_some() {
            return;
        }
        if !alive {
            if self.teacher.active && self.teacher.was_alive {
                self.teacher.was_alive = false;
                let (held_item, selected_hotbar_slot, window_kind) = hand_and_window(player);
                let prev_skill = self
                    .teacher
                    .last_action
                    .as_deref()
                    .unwrap_or("gather_wood");
                self.menu_interventions.push(json!({
                    "kind": "skill_blocked",
                    "action_source": "teacher",
                    "demo_session_id": self.teacher.demo_session_id,
                    "controller_mode": "teacher",
                    "stage": self.teacher.stage,
                    "decision_id": Value::Null,
                    "skill": prev_skill,
                    "reason": "died",
                    "held_item": held_item,
                    "selected_hotbar_slot": selected_hotbar_slot,
                    "window_kind": window_kind,
                    "craft_ack": Value::Null,
                    "inventory_before_death": last_alive_inventory,
                    "at": now_epoch_secs(),
                }));
                let cp = self.teacher.checkpoint_frame(
                    "died",
                    "failed",
                    json!({
                        "reason": "died",
                        "log_acquired": self.teacher.log_acquired_emitted,
                        "inventory_before_death": last_alive_inventory,
                    }),
                );
                self.menu_interventions.push(cp);
                if !self.teacher.log_retained_5m_emitted {
                    self.teacher.log_acquired_at = None;
                }
            }
            return;
        }

        let (action, params) = self.derive_legacy_action(stream, player);
        self.executed_brain = Some(BrainExecution {
            action: action.to_owned(),
            params: params.clone(),
            at: now,
            answered_observation_seq: None,
            decision_id: None,
            tick,
        });

        if !self.teacher.active {
            return;
        }
        if !self.teacher.was_alive {
            self.teacher.was_alive = true;
        }
        let epoch = now_epoch_secs();
        let (held_item, selected_hotbar_slot, window_kind) = hand_and_window(player);
        if self.teacher.last_action.as_deref() != Some(action) {
            let prev = self
                .teacher
                .last_action
                .replace(action.to_owned())
                .unwrap_or_else(|| self.teacher.stage.unwrap_or("other").to_owned());
            self.menu_interventions.push(json!({
                "kind": "skill_started",
                "action_source": "teacher",
                "demo_session_id": self.teacher.demo_session_id,
                "controller_mode": "teacher",
                "stage": self.teacher.stage,
                "decision_id": Value::Null,
                "skill": action,
                "params": params,
                "held_item": held_item,
                "selected_hotbar_slot": selected_hotbar_slot,
                "window_kind": window_kind,
                "craft_ack": Value::Null,
                "at": epoch,
            }));
            if let Some(kind) = self.teacher_reflex_kind(action) {
                let entry = json!({
                    "at": epoch,
                    "kind": kind,
                    "reason": self.objective_reason,
                    "from": prev,
                    "to": action,
                });
                if self.teacher.interruptions.len() >= MAX_INTERRUPTIONS {
                    self.teacher.interruptions.remove(0);
                }
                self.teacher.interruptions.push(entry);
                let mut frame = intervention_frame(
                    None,
                    kind,
                    self.objective_reason,
                    json!({
                        "from": prev,
                        "to": action,
                        "demo_session_id": self.teacher.demo_session_id,
                        "controller_mode": "teacher",
                        "stage": self.teacher.stage,
                    }),
                );
                frame["skill"] = json!(action);
                frame["demo_session_id"] = json!(self.teacher.demo_session_id);
                frame["controller_mode"] = json!("teacher");
                frame["stage"] = json!(self.teacher.stage);
                self.menu_interventions.push(frame);
            }
        }
        self.teacher.last_params = params;

        if self.teacher.stage != Some("log_acquired_retained") {
            return;
        }
        let current_logs = count(player, log);
        let log_item = items(player)
            .find(|(_, id, _)| log(id))
            .map(|(_, id, _)| id.to_owned());
        if !self.teacher.log_acquired_emitted && current_logs > self.teacher.stage_start_logs {
            self.teacher.log_acquired_emitted = true;
            self.teacher.log_acquired_at = Some(now);
            let gained = current_logs.saturating_sub(self.teacher.stage_start_logs);
            let hunger = player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.));
            self.menu_interventions.push(self.teacher.checkpoint_frame(
                "log_acquired",
                "succeeded",
                json!({
                    "item": log_item,
                    "count": gained,
                    "total_logs": current_logs,
                    "held_item": held_item,
                    "selected_hotbar_slot": selected_hotbar_slot,
                    "window_kind": window_kind,
                }),
            ));
            self.menu_interventions.push(json!({
                "kind": "skill_completed",
                "action_source": "teacher",
                "demo_session_id": self.teacher.demo_session_id,
                "controller_mode": "teacher",
                "stage": self.teacher.stage,
                "decision_id": Value::Null,
                "skill": "gather_wood",
                "params": self.teacher.last_params,
                "item": log_item,
                "count": gained,
                "placed_block": Value::Null,
                "hunger": hunger,
                "health": self.health_fraction,
                "held_item": held_item,
                "selected_hotbar_slot": selected_hotbar_slot,
                "window_kind": window_kind,
                "craft_ack": Value::Null,
                "at": epoch,
            }));
        } else if let Some(t0) = self.teacher.log_acquired_at
            && !self.teacher.log_retained_5m_emitted
            && current_logs == 0
        {
            self.teacher.log_acquired_at = None;
            self.menu_interventions.push(self.teacher.checkpoint_frame(
                "log_lost",
                "failed",
                json!({
                    "reason": "log_lost",
                    "retained_seconds": now.saturating_sub(t0).as_secs_f64(),
                    "total_logs": 0,
                }),
            ));
        } else if self.teacher.log_acquired_emitted
            && self.teacher.log_acquired_at.is_none()
            && !self.teacher.log_retained_5m_emitted
            && current_logs > 0
        {
            self.teacher.log_acquired_at = Some(now);
            self.menu_interventions.push(self.teacher.checkpoint_frame(
                "log_reacquired",
                "succeeded",
                json!({
                    "item": log_item,
                    "total_logs": current_logs,
                }),
            ));
        }

        if let Some(t0) = self.teacher.log_acquired_at
            && !self.teacher.log_retained_5m_emitted
            && current_logs > 0
            && now.saturating_sub(t0) >= Duration::from_secs(LOG_RETAIN_SECS)
        {
            self.teacher.log_retained_5m_emitted = true;
            self.menu_interventions.push(self.teacher.checkpoint_frame(
                "log_retained_5m",
                "succeeded",
                json!({
                    "item": log_item,
                    "total_logs": current_logs,
                    "retained_seconds": now.saturating_sub(t0).as_secs_f64(),
                    "held_item": held_item,
                    "selected_hotbar_slot": selected_hotbar_slot,
                    "window_kind": window_kind,
                }),
            ));
        }

        if !self.teacher.log_retained_5m_emitted
            && !self.teacher.timeout_emitted
            && self
                .teacher
                .started_at
                .is_some_and(|s| now.saturating_sub(s) >= Duration::from_secs(STAGE_TIMEOUT_SECS))
        {
            self.teacher.timeout_emitted = true;
            self.menu_interventions.push(self.teacher.checkpoint_frame(
                "timeout",
                "failed",
                json!({
                    "reason": "timeout",
                    "log_acquired": self.teacher.log_acquired_emitted,
                    "total_logs": current_logs,
                    "elapsed_seconds": STAGE_TIMEOUT_SECS as f64,
                }),
            ));
        }
    }
}
