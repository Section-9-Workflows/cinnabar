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
impl ObserverWorld {
    pub fn capture(&mut self, stream: &WorldStream, collisions: &PhysicsCollisionRegistries,
                   feet: [f32; 3], scene: String, day: Option<f32>, rain: f32) {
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
                "environment":{"day":day, "rain":rain, "dimension":stream.current_dimension()}, "dims":DIMS, "origin":self.origin,
                "classes":base64::engine::general_purpose::STANDARD.encode(&self.classes)}));
            self.cursor = 0;
        }
    }
}
