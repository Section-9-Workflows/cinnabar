//! Read-only observer terrain, separate from the brain and its telemetry archive.
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::json;
use base64::Engine as _;
use std::{collections::HashMap, sync::mpsc::{sync_channel, SyncSender}, time::{Instant, SystemTime, UNIX_EPOCH}};
const DIMS: [usize; 3] = [65, 25, 65];
const CELLS: usize = 65 * 25 * 65;

#[derive(Default)]
pub struct ObserverWorld {
    initialized: bool,
    sender: Option<SyncSender<serde_json::Value>>,
    classes: Vec<u8>,
    ids: HashMap<u32, u8>,
    origin: [i32; 3],
    scene: String,
    cursor: usize,
    started: f64,
}
fn stamp() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() }

/// One equipped slot for `self`: the item ID when a stack is present,
/// null when the slot is known empty, and no field when the slot has
/// not been observed or its item cannot be named.
fn gear_field(
    ledger: &inventory::PlayerInventoryLedger,
    state: Option<inventory::PlayerInventorySlot<'_>>,
) -> Option<serde_json::Value> {
    use inventory::PlayerInventorySlot;
    match state {
        Some(PlayerInventorySlot::Present(stack)) => ledger
            .negotiated_item_entry(stack.network_id)
            .map(|entry| serde_json::Value::String(entry.identifier.to_ascii_lowercase())),
        Some(PlayerInventorySlot::Empty) => Some(serde_json::Value::Null),
        Some(PlayerInventorySlot::Unknown) | None => None,
    }
}

/// The local player's own snapshot for the Dreamglass reader. Only
/// server-observed inventory and equipment states are reported; a
/// slot the client has not observed is omitted, never guessed. No
/// distinct local body yaw is tracked (the physics sample derives
/// head yaw from the same camera yaw), so `body_yaw` is omitted
/// rather than relabelled. The action carries only progress the
/// client measures: destroy percent for mining, the swing curve
/// over its real swing ticks for an attack, elapsed ticks over the
/// accepted tick budget for item use, and elapsed ticks over the
/// build swing duration from the real placement packet time.
fn self_snapshot(
    player: &player_state::PlayerState,
    feet: [f32; 3],
    action: Option<(&'static str, f32)>,
) -> serde_json::Value {
    use inventory::inventory_ledger::InventoryTarget;
    let ledger = player.inventory.ledger();
    let mut object = serde_json::Map::new();
    object.insert("v".into(), json!(1));
    object.insert("position".into(), json!(feet));
    if let Some(value) = gear_field(
        ledger,
        player.selected_stack_snapshot().map(|snapshot| snapshot.state),
    ) {
        object.insert("main_hand".into(), value);
    }
    for (field, target) in [
        ("off_hand", InventoryTarget::Offhand),
        ("chest", InventoryTarget::Armor(1)),
        ("legs", InventoryTarget::Armor(2)),
        ("feet", InventoryTarget::Armor(3)),
    ] {
        if let Some(value) = gear_field(ledger, ledger.gear_slot_state(target)) {
            object.insert(field.into(), value);
        }
    }
    let action = match action {
        Some((kind, progress)) => json!({
            "hand": "main",
            "kind": kind,
            "progress": progress.clamp(0., 1.),
        }),
        None => serde_json::Value::Null,
    };
    object.insert("action".into(), action);
    serde_json::Value::Object(object)
}

impl ObserverWorld {
    pub fn capture(&mut self, stream: &WorldStream, collisions: &PhysicsCollisionRegistries,
                   feet: [f32; 3], scene: String, day: Option<f32>, rain: f32,
                   player: &player_state::PlayerState,
                   action: Option<(&'static str, f32)>) {
        if !self.initialized {
            self.initialized = true;
            let Some(path) = std::env::var_os("POULYGON_OBSERVER_WORLD_PATH") else { return; };
            let path = std::path::PathBuf::from(path);
            let (tx, rx) = sync_channel::<serde_json::Value>(1);
            if std::thread::Builder::new().name("observer-world".into()).spawn(move || {
                for value in rx {
                    let tmp = path.with_extension("next");
                    let result = serde_json::to_vec(&value).map_err(std::io::Error::other)
                        .and_then(|bytes| std::fs::write(&tmp, bytes))
                        .and_then(|_| std::fs::rename(&tmp, &path));
                    if let Err(error) = result { eprintln!("observer world export: {error}"); }
                }
            }).is_ok() { self.sender = Some(tx); }
        }
        let Some(sender) = &self.sender else { return; };
        if feet.iter().any(|v| !v.is_finite()) { return; }
        if self.scene != scene {
            self.scene = scene;
            self.cursor = 0;
            self.ids.clear();
        }
        if self.cursor == 0 {
            self.origin = [feet[0].floor() as i32 - 32, feet[1].floor() as i32 - 8, feet[2].floor() as i32 - 32];
            self.classes.resize(CELLS, 1);
            self.classes.fill(1);
            self.started = stamp();
        }
        let budget = Instant::now();
        let end = (self.cursor + 8192).min(CELLS);
        let mode = stream.network_id_mode();
        while self.cursor < end {
            let i = self.cursor;
            let x = i % DIMS[0];
            let z = (i / DIMS[0]) % DIMS[2];
            let y = i / (DIMS[0] * DIMS[2]);
            let cell = [self.origin[0]+x as i32, self.origin[1]+y as i32, self.origin[2]+z as i32];
            if let Some(id) = super::gear::terrain::runtime_id(stream, cell) {
                let class = self.ids.entry(id).or_insert_with(|| collisions.block_identifier(mode, id)
                    .map(|name| {
                        let base = super::voxel::class_of(name);
                        // Keep decorative plants in observer data without changing brain classes.
                        if base != 0 || name == "minecraft:air" { base }
                        else if name == "minecraft:snow_layer" { 21 }
                        else if name.contains("flower") || name.ends_with("poppy") || name.ends_with("dandelion") || name.ends_with("petals") { 20 }
                        else { 19 }
                    }).unwrap_or(1));
                self.classes[i] = *class;
            }
            self.cursor += 1;
            // Observer work yields to gameplay even when loaded chunks are expensive.
            if self.cursor % 256 == 0 && budget.elapsed().as_millis() >= 2 { break; }
        }
        if self.cursor == CELLS {
            let mut actors: Vec<_> = stream.authority().remote_actors()
                .filter(|a| a.position.iter().all(|v| v.is_finite()))
                .filter(|a| (a.position[0]-feet[0]).abs() <= 40. && (a.position[2]-feet[2]).abs() <= 40.)
                .collect();
            actors.sort_by(|a,b| {
                let distance = |p: [f32;3]| p.iter().zip(feet).map(|(a,b)| (a-b)*(a-b)).sum::<f32>();
                distance(a.position).total_cmp(&distance(b.position))
            });
            let entities: Vec<_> = actors.into_iter().take(32).map(|a| json!({
                "runtime_id":a.runtime_id, "position":a.position, "yaw":a.yaw,
                "kind":match &a.kind {
                    protocol::ActorKind::Entity { identifier } => identifier.as_ref(),
                    _ => a.entity_fact.native_class.identifier().unwrap_or("unknown"),
                }
            })).collect();
            let _ = sender.try_send(json!({"v":1, "scene":self.scene, "started_at":self.started,
                "captured_at":stamp(), "entities":entities,
                "self":self_snapshot(player, feet, action),
                "environment":{"day":day, "rain":rain, "dimension":stream.current_dimension()}, "dims":DIMS, "origin":self.origin,
                "classes":base64::engine::general_purpose::STANDARD.encode(&self.classes)}));
            self.cursor = 0;
        }
    }
}
