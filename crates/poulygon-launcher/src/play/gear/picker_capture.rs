//! Captured real neighbourhood for offline replay of the wood picker.
//!
//! Written once per `gather_wood` decision whose selection found no stand cell
//! with line of sight to a log. The block grid is real world state read from
//! the live collision store, compressed as a palette plus run-length encoded
//! indices; nothing here invents terrain.
use base64::Engine as _;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write, time::Duration};

/// Half-width of the captured horizontal neighbourhood, in blocks.
const RADIUS: i32 = 12;
/// Vertical extent relative to the player's feet: below and above.
const BELOW: i32 = 6;
const ABOVE: i32 = 8;
/// Cap on recorded stand-cell rejection reasons per capture.
const MAX_REJECTIONS: usize = 600;

#[derive(Clone, Copy, Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(in crate::play) enum LosReason {
    Exact,
    Leaf,
    TooFar,
    RayFailed,
    HitOther,
}

/// A stand cell and target log rejected for a named reason.
#[derive(Clone, Debug, serde::Serialize)]
pub(in crate::play) struct StandRejection {
    pub trunk: [i32; 3],
    pub stand: [f32; 3],
    pub log: [i32; 3],
    pub reason: LosReason,
    pub hit: Option<[i32; 3]>,
}

/// Collects the facts of one failed selection without changing picker policy.
#[derive(Default)]
pub(in crate::play) struct Capture {
    pub trunks: Vec<[i32; 3]>,
    pub guard_skips: Vec<([i32; 3], &'static str)>,
    pub no_logs: Vec<[i32; 3]>,
    pub rejections: Vec<StandRejection>,
    pub truncated: bool,
}

impl Capture {
    pub fn reject(&mut self, rejection: StandRejection) {
        if self.rejections.len() < MAX_REJECTIONS {
            self.rejections.push(rejection);
        } else {
            self.truncated = true;
        }
    }
}

/// Compressed real block ids in the fixed box around `feet`.
fn neighbourhood(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
) -> Value {
    let base = feet.map(|v| v.floor() as i32);
    let dims = [2 * RADIUS + 1, BELOW + ABOVE + 1, 2 * RADIUS + 1];
    let mut palette_index = BTreeMap::<String, u16>::new();
    let mut palette = Vec::<String>::new();
    let mut runs: Vec<u8> = Vec::new();
    let mut run: Option<(u16, u16)> = None;
    let mut push_run = |r: (u16, u16), runs: &mut Vec<u8>| {
        runs.extend_from_slice(&r.0.to_le_bytes());
        runs.extend_from_slice(&r.1.to_le_bytes());
    };
    for dy in -BELOW..=ABOVE {
        for dx in -RADIUS..=RADIUS {
            for dz in -RADIUS..=RADIUS {
                let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                let id = super::terrain::identifier(stream, collisions, cell)
                    .unwrap_or("minecraft:unknown")
                    .to_owned();
                let idx = match palette_index.get(&id) {
                    Some(&i) => i,
                    None => {
                        let i = palette.len() as u16;
                        palette_index.insert(id.clone(), i);
                        palette.push(id);
                        i
                    }
                };
                match run {
                    Some((prev, count)) if prev == idx && count < u16::MAX => {
                        run = Some((prev, count + 1));
                    }
                    Some(r) => {
                        push_run(r, &mut runs);
                        run = Some((idx, 1));
                    }
                    None => run = Some((idx, 1)),
                }
            }
        }
    }
    if let Some(r) = run {
        push_run(r, &mut runs);
    }
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let data = encoder
        .write_all(&runs)
        .ok()
        .and_then(|_| encoder.finish().ok())
        .map(|gz| base64::engine::general_purpose::STANDARD.encode(gz))
        .unwrap_or_default();
    json!({
        "origin": base,
        "dims": dims,
        "palette": palette,
        "encoding": "rle-u16le+gzip+base64",
        "data": data,
    })
}

/// Emit one capture line for a failed selection. `key` is the brain decision
/// id; the caller guarantees one call per failed decision.
pub(in crate::play) fn emit(
    key: &str,
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    position: [f32; 3],
    now: Duration,
    route_costs: usize,
    standing_count: usize,
    capture: &Capture,
) {
    let record = json!({
        "tag": "picker_capture",
        "v": 1,
        "attempt": key,
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.),
        "elapsed_seconds": now.as_secs_f64(),
        "feet": feet,
        "position": position,
        "dimension": stream.current_dimension(),
        "route_costs": route_costs,
        "standing_count": standing_count,
        "trunks": capture.trunks,
        "guard_skips": capture.guard_skips,
        "no_logs": capture.no_logs,
        "rejections": capture.rejections,
        "truncated": capture.truncated,
        "neighbourhood": neighbourhood(stream, collisions, feet),
    });
    tracing::info!(target: "poulygon_realms::play::gear::picker_capture", "{}", record);
}
