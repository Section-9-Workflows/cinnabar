//! Durable observations and outcome-based supervision for unattended survival.
use super::{gear, observer::Observer};
use anyhow::{Context, Result};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_EXCAVATIONS: usize = 512;

pub struct Progress {
    storage: Arc<crate::storage::StorageManager>,
    saver: Option<mpsc::SyncSender<Vec<u8>>>,
    saver_done_rx: Option<mpsc::Receiver<()>>,
    data: Value,
    pending: BTreeMap<(i32, [i32; 3]), (String, String)>,
    next_sample: Duration,
    next_save: Duration,
    dirty_save: bool,
    last_sample: Duration,
    last_gain: Duration,
    next_reconsider: Duration,
    stall: super::stall::Stall,
    alive: Option<bool>,
    stock: Option<Value>,
    phase: String,
    last_error: Option<String>,
}

pub(super) fn stamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn add(value: &mut Value, amount: f64) {
    *value = json!(value.as_f64().unwrap_or(0.) + amount);
}

pub fn location(dimension: i32, p: [i32; 3]) -> String {
    format!("{dimension}:{},{},{}", p[0], p[1], p[2])
}

impl Progress {
    pub fn open(
        root: &Path,
        target: &str,
        storage: Arc<crate::storage::StorageManager>,
    ) -> Result<Self> {
        let key = format!("{:x}", Sha256::digest(target.as_bytes()));
        let directory = root.join("progress").join(&key);
        std::fs::create_dir_all(&directory)?;
        let path = directory.join("current.json");
        let mut data = match std::fs::read(&path) {
            Ok(bytes) => {
                let value: Value = serde_json::from_slice(&bytes)
                    .context("Read survival history; original file retained")?;
                anyhow::ensure!(
                    (value["schema"] == 1 || value["schema"] == 2) && value["world_key"] == key,
                    "Unrecognized survival history; original file retained"
                );
                value
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({
                "schema":1, "world_key":key, "started_at":stamp(), "deaths":0,
                "crafted":{}, "strategies":{}, "danger":{}, "excavations":{}, "shelters":{}
            }),
            Err(e) => return Err(e.into()),
        };
        if data["schema"] == 1 {
            let backup = directory.join("current.schema1.backup.json");
            if path.exists() && !backup.exists() {
                std::fs::copy(&path, backup)?;
            }
            data["schema"] = json!(2);
        }
        // Retire earlier automatic-stop state; failure now changes strategy and keeps running.
        if let Some(record) = data.as_object_mut() {
            record.remove("safety_hold");
        }
        if let Some(jobs) = data["jobs"].as_object_mut() {
            jobs.remove("hold");
        }
        if data["accounting_revision"] != 2 {
            data["previous_strategy_accounting"] = data["strategies"].take();
            data["strategies"] = json!({});
            data["accounting_revision"] = json!(2);
        }
        // Trim any legacy unbounded excavations/routes before starting.
        let prev_total = data["total_clearances"].as_u64().unwrap_or(0);
        let mut new_total = None;
        if let Some(excavations) = data["excavations"].as_object_mut() {
            if excavations.len() > MAX_EXCAVATIONS {
                new_total = Some(prev_total.max(excavations.len() as u64));
                let mut entries: Vec<(String, u64)> = excavations
                    .iter()
                    .map(|(k, v)| (k.clone(), v["time"].as_u64().unwrap_or(0)))
                    .collect();
                entries.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                for (old_key, _) in entries.into_iter().skip(MAX_EXCAVATIONS) {
                    excavations.remove(&old_key);
                }
            }
        }
        if let Some(total) = new_total {
            data["total_clearances"] = json!(total);
        }
        let (saver, rx) = mpsc::sync_channel::<Vec<u8>>(2);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let save_path = directory.join("current.json");
        let saver_storage = Arc::clone(&storage);
        std::thread::Builder::new()
            .name("poulygon-progress-save".into())
            .spawn(move || {
                struct DoneSignal(mpsc::Sender<()>);
                impl Drop for DoneSignal {
                    fn drop(&mut self) {
                        let _ = self.0.send(());
                    }
                }
                let _signal = DoneSignal(done_tx);
                while let Ok(bytes) = rx.recv() {
                    if let Err(err) = saver_storage.write_state_file_atomic(&save_path, &bytes) {
                        saver_storage.trigger_stop(&format!("current.json save failed: {err}"));
                    }
                }
            })?;
        let mut result = Self {
            storage,
            saver: Some(saver),
            saver_done_rx: Some(done_rx),
            data,
            pending: BTreeMap::new(),
            next_sample: Duration::ZERO,
            next_save: Duration::ZERO,
            dirty_save: true,
            last_sample: Duration::ZERO,
            last_gain: Duration::ZERO,
            next_reconsider: Duration::ZERO,
            stall: Default::default(),
            alive: None,
            stock: None,
            phase: String::new(),
            last_error: None,
        };
        result.event(json!({"kind":"session_started"}))?;
        Ok(result)
    }

    fn event(&mut self, mut event: Value) -> Result<()> {
        event["time"] = json!(stamp());
        self.storage.append_json("events", event)?;
        Ok(())
    }

    pub fn restore(&self, gear: &mut gear::Gear) {
        if let Ok(jobs) = serde_json::from_value(self.data["jobs"].clone()) {
            gear.jobs = jobs;
        }
        if let Ok(camp) = serde_json::from_value(self.data["camp"].clone()) {
            gear.camp = camp;
        }
        if self.data["latest_bed_event"].is_object() {
            gear.latest_bed_event = Some(self.data["latest_bed_event"].clone());
        } else if !gear.camp.bed_registered && gear.camp.bed_cell().is_none() {
            gear.home_bed_diagnostic(
                "bed_lost",
                serde_json::json!({"registered": false}),
                serde_json::json!({"bed": null, "reason": "restored_unregistered"}),
                "restore_bed_missing",
                None,
                Duration::ZERO,
            );
        }
        if self.data["campaign"].is_object() {
            let num = |key: &str| self.data["campaign"][key].as_u64().unwrap_or(0) as usize;
            gear.seed_campaign(
                num("kit"),
                num("home"),
                num("outfit"),
                num("placed"),
                num("total"),
            );
        }
        let home_not_ours = self.home_not_ours();
        if home_not_ours {
            gear.set_home_revoked();
        }
        // A shelter the bot has actually closed itself inside is its
        // learned home; planned candidates in the shelters map are not.
        // Guard against a corrupted non-cavity dirt site stored in home_site
        // by preferring a valid adopted shelter with a real interior cavity.
        // When `home_not_ours` is set, never restore any adopted site, while
        // still restoring self-built shelters and non-home world knowledge.
        let far_unexpanded = |s: &serde_json::Value| -> bool {
            if s["established"] == true || s["door_present"] == true || s["complete"] == true {
                return false;
            }
            let Some(dim) = s["dimension"]
                .as_i64()
                .and_then(|d| i32::try_from(d).ok())
            else {
                return false;
            };
            let Ok(mouth) = serde_json::from_value::<[i32; 3]>(s["mouth"].clone()) else {
                return false;
            };
            gear.is_far_unexpanded_refuge(dim, mouth, s["adopted"] == true)
        };
        let usable_home = |s: &serde_json::Value| {
            if (home_not_ours && s["adopted"] == true) || far_unexpanded(s) {
                return false;
            }
            s["complete"] == true
                || (s["adopted"] != true && s["established"] == true)
                || (s["adopted"] != true
                    && s["door_present"] == true
                    && s["shell_verified"] == true
                    && s["required_cells"]
                        .as_u64()
                        .is_some_and(|req| req > 0 && s["clear_cells"].as_u64() == Some(req)))
                || (s["adopted"] == true
                    && s["cavity"]
                        .as_array()
                        .is_some_and(|cells| !cells.is_empty()))
        };
        let best_adopted = || {
            if home_not_ours {
                return None;
            }
            self.data["shelters"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
                .filter(|s| {
                    s["adopted"] == true
                        && s["cavity"]
                            .as_array()
                            .is_some_and(|cells| !cells.is_empty())
                })
                .max_by_key(|s| {
                    let rooms = s["rooms_planned"].as_u64().unwrap_or(0);
                    let cavity = s["cavity"].as_array().map_or(0, Vec::len) as u64;
                    let clear = s["clear_cells"].as_u64().unwrap_or(0);
                    (rooms, cavity, clear)
                })
        };
        let restored: Option<(&'static str, &Value)> =
            if self.data["home_site"].is_object() && usable_home(&self.data["home_site"]) {
                Some(("restore_home_site", &self.data["home_site"]))
            } else if let Some(adopted) = best_adopted() {
                Some(("restore_best_adopted", adopted))
            } else if self.data["site"].is_object() && usable_home(&self.data["site"]) {
                Some(("restore_last_site", &self.data["site"]))
            } else {
                None
            };
        if let Some((path, value)) = restored {
            gear.restore_site(value);
            gear.home_bed_diagnostic(
                path,
                Value::Null,
                value.clone(),
                path,
                None,
                Duration::ZERO,
            );
        } else if let Some(best_shelter) = self.data["shelters"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            // `complete` also requires the door to have been closed at
            // the exact snapshot tick, which made a real doored home
            // unrestorable after most restarts. A cleared room with a
            // door on the surface is a home worth returning to; prefer
            // the developed one nearest the learned work area.
            .filter(|s| {
                (!home_not_ours || s["adopted"] != true)
                    && !far_unexpanded(s)
                    && s["door_present"] == true
                    && s["mouth"][1].as_i64().is_some_and(|y| y >= 60)
                    && s["known_cells"].as_u64().unwrap_or(0)
                        == s["required_cells"].as_u64().unwrap_or(0)
                    && s["clear_cells"].as_u64().unwrap_or(0)
                        == s["required_cells"].as_u64().unwrap_or(0)
            })
            .max_by_key(|s| {
                let rooms = s["rooms_planned"].as_u64().unwrap_or(0);
                let cavity = s["cavity"].as_array().map_or(0, Vec::len) as u64;
                let clear = s["clear_cells"].as_u64().unwrap_or(0);
                let anchor = ["safe_exit", "wood_site"]
                    .iter()
                    .find_map(|key| {
                        serde_json::from_value::<[f32; 3]>(self.data[*key]["position"].clone()).ok()
                    })
                    .unwrap_or([0., 0., 0.])
                    .map(|v| v as i64);
                let dist = (s["mouth"][0].as_i64().unwrap_or(0) - anchor[0]).abs()
                    + (s["mouth"][2].as_i64().unwrap_or(0) - anchor[2]).abs();
                (rooms, cavity, clear, std::cmp::Reverse(dist))
            })
        {
            gear.restore_site(best_shelter);
            gear.home_bed_diagnostic(
                "restore_developed_shelter",
                Value::Null,
                best_shelter.clone(),
                "restore_developed_shelter",
                None,
                Duration::ZERO,
            );
        }
        gear.restore_table(&self.data["crafting_table"]);
        gear.map_memory = super::map_memory::MapMemory::restore(&self.data["map_memory"]);
        gear.remember_loss(&self.data["last_loss"]);
        gear.restore_hunt_memory(&self.data["hunt_memory"]);
        if self.data["safe_exit"].is_object() {
            gear.remember_safe_exit(&self.data["safe_exit"]);
        }
        gear.restore_plugs(&self.data["own_plugs"]);
        gear.restore_trail(&self.data["trail"]);
        if self.data["wood_site"].is_object() {
            gear.remember_wood(&self.data["wood_site"]);
        } else if let Some(site) = self.data["excavations"]
            .as_object()
            .into_iter()
            .flat_map(|v| v.values())
            .filter(|v| {
                v["previous_block"]
                    .as_str()
                    .is_some_and(|id| id.ends_with("_log"))
            })
            .max_by_key(|v| v["time"].as_u64())
        {
            gear.remember_wood(site);
        }
    }

    /// Whether a revoked home claim marked the built structure as not ours.
    pub fn home_not_ours(&self) -> bool {
        self.data["home_not_ours"] == true
    }

    /// Persist that the adopted home was given up, so later sessions do not
    /// restore it from the learned home site.
    pub fn mark_home_not_ours(
        &mut self,
        claim: &serde_json::Value,
        gear: &mut gear::Gear,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.home_not_ours() {
            return;
        }
        let old_home = self.data["home_site"].clone();
        self.data["home_not_ours"] = json!(true);
        self.data["home_site"] = serde_json::Value::Null;
        self.dirty_save = true;
        let mut event = claim.clone();
        event["kind"] = json!("home_revoked");
        let _ = self.event(event);
        gear.home_bed_diagnostic(
            "home_revoked",
            old_home,
            Value::Null,
            claim["source"].as_str().unwrap_or("house_rule"),
            Some(feet),
            now,
        );
    }

    /// Compact world knowledge for the Manders dashboard map:
    /// learned shelters, the wood site, the crater exit, death
    /// cells, protected-structure vetoes and a sample of the
    /// bot's own excavation cells.
    pub fn map_sites(&self) -> serde_json::Value {
        let position_of = |v: &serde_json::Value| {
            v.get("position")
                .or_else(|| v.get("mouth"))
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        };
        let shelters: Vec<serde_json::Value> = self
            .data["shelters"]
            .as_object()
            .map(|entries| {
                entries
                    .values()
                    .filter_map(|s| {
                        s.get("mouth")
                            .or_else(|| s.get("position"))
                            .cloned()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut deaths: Vec<serde_json::Value> = self
            .data["danger"]
            .as_object()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|(key, v)| {
                        let count = v["deaths"].as_u64()?;
                        if count == 0 {
                            return None;
                        }
                        let mut parts = key.splitn(2, ':');
                        let _dimension = parts.next()?;
                        let nums: Vec<i64> = parts
                            .next()?
                            .split(',')
                            .filter_map(|n| n.parse().ok())
                            .collect();
                        (nums.len() == 3).then(|| json!([nums[0], nums[1], nums[2], count]))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // A thousand-plus historical death cells would bury the
        // map; keep the worst repeat offenders.
        deaths.sort_by_key(|v| std::cmp::Reverse(v[3].as_u64().unwrap_or(0)));
        deaths.truncate(120);
        let mut digs: Vec<(u64, serde_json::Value)> = self
            .data["excavations"]
            .as_object()
            .map(|entries| {
                entries
                    .values()
                    .filter_map(|e| {
                        Some((
                            e["time"].as_u64().unwrap_or(0),
                            e["position"].clone(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        digs.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        let digs: Vec<serde_json::Value> =
            digs.into_iter().take(250).map(|(_, p)| p).collect();
        json!({
            "shelters": shelters,
            "wood": position_of(&self.data["wood_site"]),
            "exit": position_of(&self.data["safe_exit"]),
            "home": position_of(&self.data["home_site"]),
            "spawn": self.data["spawn_point"],
            "deaths": deaths,
            "vetoes": self.data["guard_vetoes"],
            "repairs": self.data["repairs"],
            "digs": digs,
        })
    }

    pub fn restore_routes(&self, observer: &mut Observer) {
        if let Ok(routes) = serde_json::from_value(self.data["routes"].clone()) {
            observer.navigation.routes_memory = routes;
            observer.navigation.routes_memory.prune();
        }
    }

    pub fn watch_mining(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        target: Option<[i32; 3]>,
        purpose: &str,
    ) {
        if let Some(p) = target {
            if let Some(id) =
                gear::terrain::identifier(stream, collisions, p).filter(|id| *id != "minecraft:air")
            {
                self.pending
                    .entry((stream.current_dimension(), p))
                    .or_insert_with(|| (id.into(), purpose.into()));
            }
        }
    }

    pub fn update(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        gear: &mut gear::Gear,
        observer: &mut Observer,
        feet: [f32; 3],
        alive: bool,
        death_reason: &str,
        health: Option<f32>,
        now: Duration,
    ) {
        let result = self.sample(
            stream, collisions, player, gear, observer, feet, alive, death_reason, health, now,
        );
        if let Err(error) = result {
            let text = error.to_string();
            if self.last_error.as_ref() != Some(&text) {
                tracing::error!(%error, "Survival progress could not be saved");
                self.last_error = Some(text);
            }
            self.storage
                .trigger_stop(&format!("progress sample failed: {error}"));
        } else {
            self.last_error = None;
        }
    }

    fn sample(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        gear: &mut gear::Gear,
        observer: &mut Observer,
        feet: [f32; 3],
        alive: bool,
        death_reason: &str,
        health: Option<f32>,
        now: Duration,
    ) -> Result<()> {
        let dimension = stream.current_dimension();
        for event in std::mem::take(&mut gear.events) {
            if matches!(
                event["kind"].as_str(),
                Some("construction_confirmed" | "stored_supplies_observed")
            ) {
                self.gain(now);
            }
            if event["kind"] == "structure_guard_veto" {
                let mut vetoes: Vec<serde_json::Value> =
                    serde_json::from_value(self.data["guard_vetoes"].clone())
                        .unwrap_or_default();
                vetoes.push(json!({"position": event["position"], "time": stamp()}));
                let total = vetoes.len();
                self.data["guard_vetoes"] =
                    json!(vetoes[total.saturating_sub(100)..].to_vec());
            }
            if event["kind"] == "structure_encountered"
                || event["kind"] == "structure_repaired"
            {
                let mut repairs: Vec<serde_json::Value> =
                    serde_json::from_value(self.data["repairs"].clone())
                        .unwrap_or_default();
                repairs.push(json!({
                    "position": event["position"],
                    "kind": event["kind"],
                    "reason": event["reason"],
                    "time": stamp(),
                }));
                let total = repairs.len();
                self.data["repairs"] = json!(repairs[total.saturating_sub(50)..].to_vec());
            }
            if event["kind"] == "recovery_destination_reached" {
                self.data["last_escape_success"] = json!(stamp());
            }
            if event["kind"] == "craft_output_observed" {
                let output = event["output"].as_str().unwrap_or("unknown").to_owned();
                add(
                    &mut self.data["crafted"][&output],
                    event["increase"].as_f64().unwrap_or(0.),
                );
                self.gain(now);
                if !self.data["strategies"]["craft"].is_object() {
                    self.data["strategies"]["craft"] = json!({});
                }
                add(&mut self.data["strategies"]["craft"]["craft_outputs"], 1.);
            }
            self.event(event)?;
        }
        if gear.campaign.chapter_total > 0 {
            let saved = json!({
                "kit": gear.campaign.kit_done,
                "home": gear.campaign.home_done,
                "outfit": gear.campaign.outfit_worn,
                "placed": gear.campaign.monument_placed,
                "total": gear.campaign.monument_total,
            });
            if self.data["campaign"] != saved {
                self.data["campaign"] = saved;
                self.dirty_save = true;
            }
        }
        if let Some(event) = gear.latest_bed_event.as_ref()
            && self.data.get("latest_bed_event") != Some(event)
        {
            self.data["latest_bed_event"] = event.clone();
            self.dirty_save = true;
        }
        if self.alive != Some(alive) {
            if !alive {
                self.dirty_save = true;
                add(&mut self.data["deaths"], 1.);
                self.credit("deaths", 1.);
                if observer.enabled && gear.enabled {
                    let now = stamp();
                    let mut recent: Vec<u64> =
                        serde_json::from_value(self.data["recent_deaths"].clone())
                            .unwrap_or_default();
                    recent.retain(|t| now.saturating_sub(*t) <= 1800);
                    recent.push(now);
                    if recent.len() >= 2 {
                        gear.jobs.loss_recovery_until = now + 600;
                        gear.rearm_death_nest();
                        observer.replan();
                        self.event(json!({"kind":"strategy_changed","reason":"Repeated deaths; avoid recovery trips and prioritize refuge and safer supplies"}))?;
                    }
                    self.data["recent_deaths"] = json!(recent);
                }
                let p = feet.map(|n| n.floor() as i32);
                let key = location(dimension, p);
                let danger = &mut self.data["danger"][&key];
                let deaths = danger["deaths"].as_u64().unwrap_or(0) + 1;
                *danger =
                    json!({"dimension":dimension,"position":p,"deaths":deaths,"time":stamp()});
                super::map_memory::note_death(
                    gear,
                    dimension,
                    p.map(|v| v as f32 + 0.5),
                    stamp(),
                );
                gear.remember_loss(&json!({"dimension":dimension,"position":feet,
                    "time":stamp(),"items":self.data["inventory"]}));
                let reason = if death_reason.is_empty() { "unknown" } else { death_reason };
                let damage = gear.last_damage.as_ref().map(|(source, at)| {
                    json!({"kind":source, "age_seconds":now.saturating_sub(*at).as_secs_f64()})
                });
                eprintln!("Local player died position={feet:?} cause={reason:?} last_damage={damage:?}");
                self.event(json!({"kind":"death","dimension":dimension,"position":feet,
                    "cause":reason,"last_damage":damage,
                    "inventory_before":self.data["inventory"]}))?;
            } else {
                self.event(json!({"kind":"alive","dimension":dimension,"position":feet}))?;
                // Where this life began is the working spawn
                // point for the dashboard map until a bed spawn
                // is registered (handled below).
                self.data["spawn_point"] = json!(feet.map(|n| n.floor() as i32));
                // Give this life a fresh work attempt without crediting respawn as progress.
                self.next_reconsider = now + Duration::from_secs(180);
            }
            self.alive = Some(alive);
        }
        if let Some((spawn_dimension, spawn_cell)) = stream.authority().personal_spawn() {
            if spawn_dimension == dimension {
                self.data["spawn_point"] = json!(spawn_cell);
            }
        }
        if now < self.next_sample {
            return Ok(());
        }
        let elapsed = now.saturating_sub(self.last_sample).as_secs_f64().min(10.);
        self.next_sample = now + Duration::from_secs(2);
        self.last_sample = now;
        let phase = if !alive {
            "dead"
        } else if !observer.enabled {
            "manual"
        } else if observer.escaping {
            "evade"
        } else if observer.in_melee {
            "fight"
        } else if gear.health_recovery {
            "recover_health"
        } else if gear.recovering() {
            "escape_terrain"
        } else if gear.shelter_work() {
            "shelter"
        } else if gear.waiting_inventory() {
            "craft"
        } else if gear.mine.is_some() {
            "gather"
        } else {
            "travel"
        };
        self.credit("seconds", elapsed);
        self.phase = phase.into();

        let ledger = player.inventory.ledger();
        let settled = ledger.pending_request_count() == 0
            && !ledger.resync_required()
            && (0..protocol::PLAYER_INVENTORY_SLOTS)
                .all(|s| ledger.authoritative_slot_revision(s).is_some());
        let mut worked = false;
        if settled {
            let mut counts = BTreeMap::<String, u32>::new();
            let slots: Vec<_> = (0..protocol::PLAYER_INVENTORY_SLOTS).map(|slot| {
                ledger.backing_stack(slot).map(|stack| {
                    let id = ledger.negotiated_item_entry(stack.network_id)
                        .map(|entry| entry.identifier.to_string()).unwrap_or_else(|| format!("network_id:{}",stack.network_id));
                    *counts.entry(id.clone()).or_default() += u32::from(stack.count);
                    json!({"slot":slot,"item":id,"count":stack.count,"metadata":stack.metadata})
                }).unwrap_or(json!({"slot":slot,"count":0}))
            }).collect();
            let stock = json!(counts);
            if self.stock.as_ref() != Some(&stock) {
                worked = true;
                if let Some(previous) = &self.stock {
                    let gained: u32 = counts
                        .iter()
                        .map(|(id, n)| n.saturating_sub(previous[id].as_u64().unwrap_or(0) as u32))
                        .sum();
                    if counts.iter().any(|(id, n)| {
                        id.ends_with("_log") && u64::from(*n) > previous[id].as_u64().unwrap_or(0)
                    }) {
                        self.data["wood_site"] =
                            json!({"dimension":dimension,"position":feet,"time":stamp()});
                        gear.remember_wood(&self.data["wood_site"]);
                    }
                    if counts.iter().any(|(id, n)| {
                        n > &previous[id]
                            .as_u64()
                            .unwrap_or(0)
                            .try_into()
                            .unwrap_or(u32::MAX)
                            && (gear::health::safe_food(id)
                                || id.ends_with("_log")
                                || id.ends_with("_sword")
                                || id.ends_with("_pickaxe")
                                || gear::door(id))
                    }) {
                        self.gain(now);
                    }
                    self.credit("items_gained", f64::from(gained));
                }
                self.event(json!({"kind":"inventory","dimension":dimension,"position":feet,"items":stock,"slots":slots}))?;
                self.stock = Some(stock.clone());
                self.data["inventory"] = stock;
            }
            self.data["inventory_slots"] = json!(slots);
        }
        let cleared: Vec<_> = self
            .pending
            .iter()
            .filter(|((d, p), _)| {
                *d == dimension
                    && gear::terrain::identifier(stream, collisions, *p) == Some("minecraft:air")
            })
            .map(|(key, value)| (*key, value.clone()))
            .collect();
        worked |= !cleared.is_empty();
        for ((d, p), (block, purpose)) in cleared {
            let event = json!({"kind":"clearance_observed","dimension":d,"position":p,
                "previous_block":block,"purpose":purpose,"time":stamp()});
            self.event(event.clone())?;
            gear.remember_cut(p);
            if gear::log(&block) {
                gear.clear_tree_failure(p, d);
            }
            let loc = location(d, p);
            let is_new = !self.data["excavations"][&loc].is_object();
            self.data["excavations"][loc] = event;
            if is_new {
                let prev = self.data["total_clearances"].as_u64().unwrap_or_else(|| {
                    self.data["excavations"]
                        .as_object()
                        .map_or(0, |v| v.len() as u64)
                        .saturating_sub(1)
                });
                self.data["total_clearances"] = json!(prev + 1);
            }
            if let Some(excavations) = self.data["excavations"].as_object_mut() {
                if excavations.len() > MAX_EXCAVATIONS + 64 {
                    let mut entries: Vec<(String, u64)> = excavations
                        .iter()
                        .map(|(k, v)| (k.clone(), v["time"].as_u64().unwrap_or(0)))
                        .collect();
                    entries.sort_unstable_by(|a, b| b.1.cmp(&a.1));
                    for (old_key, _) in entries.into_iter().skip(MAX_EXCAVATIONS) {
                        excavations.remove(&old_key);
                    }
                }
            }
            self.pending.remove(&(d, p));
            observer.navigation.routes_memory.terrain_changed(p);
            // Encounter check: the block just cleared may have
            // been the last dirt between the bot's dig and
            // another player's build (a base walled in natural-
            // looking material slips past every pre-cut scan).
            // If constructed blocks sit beside the new opening,
            // hand the gear the local pocket of cleared cells
            // and let it seal the breach and back out.
            {
                let own = gear.own_structure_cells(stream.current_dimension());
                // Reopening one of our own cut, plugged or walked cells is
                // not an accidental break into another player's build.
                if gear.is_own_excavation_cell(p, dimension) {
                    self.pending.remove(&(d, p));
                    continue;
                }
                let mut anchor: Option<[i32; 3]> = None;
                'scan: for dx in -2..=2 {
                    for dy in -2..=2 {
                        for dz in -2..=2 {
                            let cell = [p[0] + dx, p[1] + dy, p[2] + dz];
                            if !own.contains(&cell)
                                && gear::terrain::identifier(stream, collisions, cell)
                                    .is_some_and(gear::terrain::is_constructed)
                            {
                                anchor = Some(cell);
                                break 'scan;
                            }
                        }
                    }
                }
                if let Some(anchor) = anchor {
                    let mut cells: Vec<[i32; 3]> = self
                        .data["excavations"]
                        .as_object()
                        .map(|entries| {
                            entries
                                .values()
                                .filter(|e| e["dimension"].as_i64() == Some(i64::from(d)))
                                .filter_map(|e| {
                                    let pos = e["position"].as_array()?;
                                    let q = [
                                        pos.first()?.as_i64()? as i32,
                                        pos.get(1)?.as_i64()? as i32,
                                        pos.get(2)?.as_i64()? as i32,
                                    ];
                                    ((q[0] - p[0]).abs() <= 4
                                        && (q[1] - p[1]).abs() <= 4
                                        && (q[2] - p[2]).abs() <= 4
                                        && !gear.is_own_excavation_cell(q, dimension))
                                        .then_some(q)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    cells.push(p);
                    cells.sort_unstable();
                    cells.dedup();
                    gear.begin_repair(cells, anchor, now);
                }
            }
            // Escape digging is not material progress: counting each cleared
            // passage block as a gain kept the stall watchdog at zero while
            // the bot dug in place with no retained supplies. Only shelter
            // excavation (and crafts, inventory and construction above)
            // resets it; escape success is recorded separately.
            if purpose.starts_with("Excavating shelter;")
                || purpose.starts_with("Excavating planned home room;")
            {
                self.gain(now);
            }
            self.credit("clearances", 1.);
        }
        self.data["routes"] = serde_json::to_value(&observer.navigation.routes_memory)?;
        let site = gear.site_snapshot(stream, collisions);
        self.data["crafting_table"] = gear.table_snapshot(stream, collisions);
        if site != self.data["site"] {
            worked = true;
            self.dirty_save = true;
            self.event(json!({"kind":"shelter","site":site}))?;
            self.data["site"] = site.clone();
            if let Some(key) = site["key"].as_str() {
                self.data["shelters"][key] = site.clone();
            }
        }
        // Record home from lived evidence, or from an owner-adopted built
        // structure whose site has a real interior cavity. sites.home must
        // agree with the home_center the observation reports for that refuge.
        let adopted_with_cavity = gear.home_adopted_now()
            && site["cavity"]
                .as_array()
                .is_some_and(|cells| !cells.is_empty());
        let own_doored_shelter = site["adopted"] != true
            && site["door_present"] == true
            && site["shell_verified"] == true
            && site["required_cells"]
                .as_u64()
                .is_some_and(|req| req > 0 && site["clear_cells"].as_u64() == Some(req));
        if site.is_object()
            && (site["complete"] == true
                || gear.in_closed_refuge
                || adopted_with_cavity
                || own_doored_shelter)
            && self.data["home_site"] != site
        {
            let reason = if site["complete"] == true {
                "site_complete"
            } else if gear.in_closed_refuge {
                "closed_refuge"
            } else if adopted_with_cavity {
                "adopted_cavity"
            } else {
                "own_doored_shelter"
            };
            let old = self.data["home_site"].clone();
            self.dirty_save = true;
            self.data["home_site"] = site.clone();
            self.event(json!({"kind":"home_site_learned","mouth":site["mouth"]}))?;
            gear.home_bed_diagnostic(
                "home_site_learned",
                old,
                site.clone(),
                reason,
                Some(feet),
                now,
            );
        } else if !self.data["home_site"].is_object() {
            // House-rule revocation clears `home_site` permanently. Re-anchor
            // it from real observations once a bed or refuge is established
            // again, so home routing and the map recover without restoring the
            // given-up adopted house.
            let bed = gear.camp.bed_cell().filter(|_| gear.camp.bed_registered);
            let bed_near_mouth = bed.is_some_and(|cell| {
                serde_json::from_value::<[i32; 3]>(site["mouth"].clone()).is_ok_and(|mouth| {
                    let dx = cell[0] - mouth[0];
                    let dy = cell[1] - mouth[1];
                    let dz = cell[2] - mouth[2];
                    (dx as f32).hypot(dz as f32) <= 48. && dy.abs() <= 12
                })
            });
            let anchor = if bed_near_mouth {
                Some(site.clone())
            } else {
                bed.map(|cell| {
                    json!({"position": [cell[0], cell[1], cell[2]], "source": "registered_bed"})
                })
                .or_else(|| {
                    gear.living_area_pos(dimension)
                        .map(|pos| json!({"position": pos, "source": "living_area"}))
                })
                .or_else(|| {
                    let spawn = self.data["spawn_point"].as_array()?;
                    (spawn.len() == 3).then(|| json!({"position": spawn, "source": "spawn"}))
                })
            };
            if let Some(anchor) = anchor {
                let reason = anchor
                    .get("source")
                    .and_then(|v| v.as_str())
                    .unwrap_or("shelter_mouth");
                self.dirty_save = true;
                self.event(json!({
                    "kind": "home_site_learned",
                    "mouth": anchor.get("mouth").or_else(|| anchor.get("position")),
                    "source": reason,
                }))?;
                gear.home_bed_diagnostic(
                    "home_reanchored",
                    self.data["home_site"].clone(),
                    anchor.clone(),
                    reason,
                    Some(feet),
                    now,
                );
                self.data["home_site"] = anchor;
            }
        } else if site.is_null() && self.data["home_site"].is_object() {
            let home = &self.data["home_site"];
            let clear_far_home = home["established"] != true
                && home["door_present"] != true
                && home["complete"] != true
                && home["dimension"]
                .as_i64()
                .and_then(|d| i32::try_from(d).ok())
                .zip(
                    serde_json::from_value::<[i32; 3]>(self.data["home_site"]["mouth"].clone())
                        .ok(),
                )
                .is_some_and(|(dim, mouth)| {
                    gear.is_far_unexpanded_refuge(
                        dim,
                        mouth,
                        self.data["home_site"]["adopted"] == true,
                    )
                });
            if clear_far_home {
                let old = self.data["home_site"].clone();
                self.dirty_save = true;
                self.data["home_site"] = Value::Null;
                gear.home_bed_diagnostic(
                    "home_cleared_far_unexpanded",
                    old,
                    Value::Null,
                    "far_unexpanded_refuge",
                    Some(feet),
                    now,
                );
            }
        }
        // An hour of danger memory: a good long life must not erase
        // the spawn-crater nest, or the next respawn walks back into
        // it with no record that it is a death trap.
        let danger = self.data["danger"]
            .as_object()
            .into_iter()
            .flat_map(|v| v.values())
            .filter(|v| {
                v["dimension"] == dimension
                    && stamp().saturating_sub(v["time"].as_u64().unwrap_or(0)) < 3600
            })
            .filter_map(|v| {
                Some((
                    serde_json::from_value::<[i32; 3]>(v["position"].clone())
                        .ok()?
                        .map(|v| v as f32),
                    v["deaths"].as_u64().unwrap_or(1).min(5) as u32,
                ))
            })
            .collect::<Vec<_>>();
        observer.set_danger(danger.clone());
        gear.avoid_danger(&danger, now);
        if let Some(job) = &mut gear.jobs.active {
            let complete = match job.objective.as_str() {
                "equip_weapon" => gear::items(player).any(|(_, id, _)| id.ends_with("_sword")),
                "secure_shelter" => site["complete"] == true,
                "build_home" => {
                    gear.camp.rooms >= 3 && gear.camp.bed_registered && gear.camp.second_exit_ready
                }
                _ => false,
            };
            if complete {
                job.state = "complete".into();
            }
        }
        self.data["jobs"] = serde_json::to_value(&gear.jobs)?;
        self.data["camp"] = serde_json::to_value(&gear.camp)?;
        self.data["campaign"] = serde_json::to_value(&gear.campaign)?;
        // Whatever the activity calls itself, this one only believes outcomes.
        let waiting = !alive
            || !observer.enabled
            || !gear.enabled
            || observer.holding_cover
            || gear.waiting_in_cover()
            || gear.way_out_waiting()
            || gear.wood_trip_active();
        if let Some(held) = self.stall.observe(feet, health, worked, waiting, now) {
            gear.give_up_activity(stream, collisions, feet, held.seconds, held.again, now);
            observer.replan();
            self.credit("activities_abandoned", 1.);
        }
        // Survival work is slow by design: a staircase climb, a hide,
        // or eating back to health can run minutes without a retained
        // item. Reconsidering then threw away the home site, the wood
        // site, and the escape destination the bot was committed to.
        let stalled = alive
            && now.saturating_sub(self.last_gain) >= Duration::from_secs(180)
            && !observer.escaping
            && !observer.in_melee
            && !gear.sheltered()
            && !gear.recovering()
            && !gear.health_recovery
            && !gear.status.starts_with("Hiding")
            && !gear.status.starts_with("Digging in")
            && !gear.gathering_committed()
            && !gear.wood_trip_active();
        if stalled
            && now >= self.next_reconsider
            && observer.enabled
            && gear.enabled
            && !gear.waiting_inventory()
        {
            gear.jobs
                .block("No useful outcome for three minutes; approach needs review");
            // Retain recorded construction while reconsidering an unsuccessful approach.
            gear.abandon_unproductive_site(stream, collisions, now);
            observer.replan();
            self.event(json!({"kind":"strategy_changed","reason":"no retained inventory, craft or construction outcome for 180 seconds",
                "previous_phase":phase,"position":feet,"dimension":dimension}))?;
            self.credit("unproductive_attempts", 1.);
            self.next_reconsider = now + Duration::from_secs(180);
        }
        self.data["map_memory"] = gear.map_memory.snapshot();
        self.data["last_loss"] = gear.loss_snapshot().clone();
        self.data["hunt_memory"] = gear.hunt_memory();
        self.data["safe_exit"] = gear.safe_exit_snapshot();
        self.data["own_plugs"] = gear.plugs_snapshot();
        self.data["trail"] = gear.trail_snapshot(dimension);
        self.data["current"] = json!({"time":stamp(),"position":feet,"dimension":dimension,
            "alive":alive,"health":health,"hunger":player.facts.hunger().map(|h| (h.current(),h.maximum())),"phase":phase,"equipment":gear.status,
            "observer_enabled":observer.enabled,"equipment_enabled":gear.enabled,
            "navigation":observer.status,"inventory_settled":settled,
            "objective":gear.objective.id(),"objective_reason":gear.objective_reason,
            "seconds_without_gain":stamp().saturating_sub(self.data["last_material_progress"].as_u64()
                .unwrap_or_else(|| self.data["started_at"].as_u64().unwrap_or(stamp())))});
        let items = self.data["inventory"].as_object();
        let count = |accept: &dyn Fn(&str) -> bool| -> u64 {
            items
                .into_iter()
                .flat_map(|v| v.iter())
                .filter(|(id, _)| accept(id))
                .map(|(_, v)| v.as_u64().unwrap_or(0))
                .sum()
        };
        let weapon = count(&|id| id.ends_with("_sword") || id.ends_with("_axe")) > 0;
        let door = count(&gear::door) > 0 || site["door_present"] == true;
        let food = count(&gear::health::safe_food).min(5);
        let table = count(&|id| id == "minecraft:crafting_table") > 0
            || self.data["crafting_table"]["observed"] == true;
        let clear = if site["shell_verified"] == true {
            site["clear_cells"].as_u64().unwrap_or(0)
        } else {
            0
        };
        let score = if !alive || !settled {
            None
        } else {
            Some(
                20 * u64::from(weapon)
                    + 10 * u64::from(door)
                    + 10 * u64::from(table)
                    + 2 * food
                    + 30 * clear.min(site["required_cells"].as_u64().unwrap_or(0))
                        / site["required_cells"].as_u64().unwrap_or(1).max(1)
                    + 20 * u64::from(site["complete"] == true),
            )
        };
        let unique_clearances = self.data["total_clearances"].as_u64().unwrap_or_else(|| {
            self.data["excavations"]
                .as_object()
                .map_or(0, |v| v.len() as u64)
        });
        self.data["success"] = json!({"shelter_complete":site["complete"], "readiness_score":score,
            "score_maximum":100,"score_basis":"weapon 20, door 10, table 10, safe food up to 10, intact shelter cells up to 30, closed refuge 20",
            "retained_items":self.data["inventory"],"deaths":self.data["deaths"],
            "unique_clearances":unique_clearances,
            "note":"Activity totals do not imply retained progress. Strategy rates are observations, not causal comparisons."});
        if self.dirty_save || now >= self.next_save {
            self.dirty_save = false;
            self.next_save = now + Duration::from_secs(15);
            self.save()?;
        }
        Ok(())
    }

    /// Flush final `current.json` and wait for the saver thread to exit strictly within
    /// the shared shutdown deadline (capped at 3 s, Review 11 #1/#2). Idempotent.
    pub fn flush_final(&mut self) -> Result<()> {
        let Some(saver) = self.saver.take() else {
            return Ok(());
        };
        let global_deadline = self.storage.begin_shutdown();
        let step_deadline = (Instant::now() + Duration::from_secs(3)).min(global_deadline);
        let mut incomplete = false;
        if let Ok(mut msg) = serde_json::to_vec(&self.data) {
            loop {
                match saver.try_send(msg) {
                    Ok(()) => break,
                    Err(mpsc::TrySendError::Full(returned)) => {
                        if Instant::now() >= step_deadline {
                            incomplete = true;
                            break;
                        }
                        msg = returned;
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        incomplete = true;
                        break;
                    }
                }
            }
        }
        // Dropping `saver` lets the background saver thread exit after completing queued work.
        drop(saver);
        if let Some(done_rx) = self.saver_done_rx.take() {
            let wait = step_deadline.saturating_duration_since(Instant::now());
            if matches!(done_rx.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Timeout)) {
                incomplete = true;
            }
        }
        if incomplete {
            self.storage
                .record_producer_incomplete("progress_saver_timeout");
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        // Compact JSON + non-blocking background writer eliminates 100+ ms render-thread disk stalls.
        if let Some(ref saver) = self.saver {
            let bytes = serde_json::to_vec(&self.data)?;
            let _ = saver.try_send(bytes);
        }
        Ok(())
    }

    fn credit(&mut self, name: &str, amount: f64) {
        if self.phase.is_empty() {
            return;
        }
        if !self.data["strategies"][&self.phase].is_object() {
            self.data["strategies"][&self.phase] = json!({});
        }
        add(&mut self.data["strategies"][&self.phase][name], amount);
    }

    fn gain(&mut self, now: Duration) {
        self.last_gain = now;
        self.data["last_material_progress"] = json!(stamp());
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let _ = self.flush_final();
    }
}
