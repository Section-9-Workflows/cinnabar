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
    fs::{File, OpenOptions},
    io::{BufWriter, Write},
    path::Path,
    sync::mpsc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_EXCAVATIONS: usize = 512;

pub struct Progress {
    journal: BufWriter<File>,
    saver: mpsc::SyncSender<Vec<u8>>,
    data: Value,
    pending: BTreeMap<(i32, [i32; 3]), (String, String)>,
    next_sample: Duration,
    next_save: Duration,
    dirty_save: bool,
    last_sample: Duration,
    last_gain: Duration,
    next_reconsider: Duration,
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
    pub fn open(root: &Path, target: &str) -> Result<Self> {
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
        let journal = BufWriter::new(
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("events.jsonl"))?,
        );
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
        let (saver, rx) = mpsc::sync_channel::<Vec<u8>>(1);
        let save_dir = directory;
        std::thread::Builder::new()
            .name("poulygon-progress-save".into())
            .spawn(move || {
                while let Ok(bytes) = rx.recv() {
                    if let Ok(mut file) = tempfile::NamedTempFile::new_in(&save_dir) {
                        if file.write_all(&bytes).is_ok() {
                            let _ = file.persist(save_dir.join("current.json"));
                        }
                    }
                }
            })?;
        let mut result = Self {
            journal,
            saver,
            data,
            pending: BTreeMap::new(),
            next_sample: Duration::ZERO,
            next_save: Duration::ZERO,
            dirty_save: true,
            last_sample: Duration::ZERO,
            last_gain: Duration::ZERO,
            next_reconsider: Duration::ZERO,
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
        serde_json::to_writer(&mut self.journal, &event)?;
        self.journal.write_all(b"\n")?;
        self.journal.flush()?;
        Ok(())
    }

    pub fn restore(&self, gear: &mut gear::Gear) {
        if let Ok(jobs) = serde_json::from_value(self.data["jobs"].clone()) {
            gear.jobs = jobs;
        }
        if let Ok(camp) = serde_json::from_value(self.data["camp"].clone()) {
            gear.camp = camp;
        }
        // A shelter the bot has actually closed itself inside is its
        // learned home; planned candidates in the shelters map are not.
        if self.data["home_site"].is_object() {
            gear.restore_site(&self.data["home_site"]);
        } else if self.data["site"].is_object() {
            gear.restore_site(&self.data["site"]);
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
                s["door_present"] == true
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
                        serde_json::from_value::<[f32; 3]>(
                            self.data[*key]["position"].clone(),
                        )
                        .ok()
                    })
                    .unwrap_or([0., 0., 0.])
                    .map(|v| v as i64);
                let dist = (s["mouth"][0].as_i64().unwrap_or(0) - anchor[0]).abs()
                    + (s["mouth"][2].as_i64().unwrap_or(0) - anchor[2]).abs();
                (rooms, cavity, clear, std::cmp::Reverse(dist))
            })
        {
            gear.restore_site(best_shelter);
        }
        gear.restore_table(&self.data["crafting_table"]);
        gear.remember_loss(&self.data["last_loss"]);
        if self.data["safe_exit"].is_object() {
            gear.remember_safe_exit(&self.data["safe_exit"]);
        }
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
        health: Option<f32>,
        now: Duration,
    ) {
        let result = self.sample(
            stream, collisions, player, gear, observer, feet, alive, health, now,
        );
        if let Err(error) = result {
            let text = error.to_string();
            if self.last_error.as_ref() != Some(&text) {
                tracing::error!(%error, "Survival progress could not be saved");
                self.last_error = Some(text);
            }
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
                    recent.retain(|t| now.saturating_sub(*t) <= 600);
                    recent.push(now);
                    if recent.len() >= 2 {
                        gear.jobs.loss_recovery_until = now + 600;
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
                gear.remember_loss(&json!({"dimension":dimension,"position":feet,
                    "time":stamp(),"items":self.data["inventory"]}));
                self.event(json!({"kind":"death","dimension":dimension,"position":feet,
                    "inventory_before":self.data["inventory"]}))?;
            } else {
                self.event(json!({"kind":"alive","dimension":dimension,"position":feet}))?;
                // Give this life a fresh work attempt without crediting respawn as progress.
                self.next_reconsider = now + Duration::from_secs(180);
            }
            self.alive = Some(alive);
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
        for ((d, p), (block, purpose)) in cleared {
            let event = json!({"kind":"clearance_observed","dimension":d,"position":p,
                "previous_block":block,"purpose":purpose,"time":stamp()});
            self.event(event.clone())?;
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
            self.dirty_save = true;
            self.event(json!({"kind":"shelter","site":site}))?;
            self.data["site"] = site.clone();
            if let Some(key) = site["key"].as_str() {
                self.data["shelters"][key] = site.clone();
            }
        }
        // Record home only from lived evidence: the bot stood inside
        // with the door closed, or the site verified complete.
        if site.is_object()
            && (site["complete"] == true || gear.in_closed_refuge)
            && self.data["home_site"] != site
        {
            self.dirty_save = true;
            self.data["home_site"] = site.clone();
            self.event(json!({"kind":"home_site_learned","mouth":site["mouth"]}))?;
        }
        let danger = self.data["danger"]
            .as_object()
            .into_iter()
            .flat_map(|v| v.values())
            .filter(|v| {
                v["dimension"] == dimension
                    && stamp().saturating_sub(v["time"].as_u64().unwrap_or(0)) < 900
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
            && !gear.gathering_committed();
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
        self.data["last_loss"] = gear.loss_snapshot().clone();
        self.data["safe_exit"] = gear.safe_exit_snapshot();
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

    fn save(&self) -> Result<()> {
        // Compact JSON + non-blocking background writer eliminates 100+ ms render-thread disk stalls.
        let bytes = serde_json::to_vec(&self.data)?;
        let _ = self.saver.try_send(bytes);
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
