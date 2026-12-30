//! Console ownership for a real Bedrock session.
mod audio;
mod chat_reply;
mod environment;
mod gear;
mod held;
mod home_claim;
mod input;
mod keyframe;
mod life;
pub(super) mod map_memory;
mod manders;
mod mobs;
mod movement;
mod observer;
mod observer_world;
mod observer_audio;
mod overlay;
mod player_log;
mod players;
mod progress;
mod props;
mod resources;
mod stall;
mod ui;
mod voxel;
mod waypoint;
mod world;
mod world_view;

use anyhow::{Context, Result};
use client_session::{NetworkConfig, PreparedSession, SessionTrace};
use std::{
    fs::File,
    io::Write,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

struct Cancellation(Arc<AtomicBool>);
impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

pub use manders::DrainOutcome;

pub fn upload_spool_once(
    storage: &Arc<crate::storage::StorageManager>,
    max_duration: std::time::Duration,
) -> Result<DrainOutcome> {
    manders::upload_spool_once(storage, max_duration)
}

pub async fn run(
    core: crate::core::Core,
    state: PathBuf,
    lock: File,
    address: String,
    observe: bool,
    storage: Arc<crate::storage::StorageManager>,
) -> Result<()> {
    let cancel = Cancellation(Arc::new(AtomicBool::new(false)));
    let stopped = Arc::clone(&cancel.0);
    tokio::task::spawn_blocking(move || {
        // The account and socket directory remain owned until the game has stopped.
        let _lock = lock;
        play(core, state, address, stopped, observe, storage)
    })
    .await
    .context("Native game thread stopped")?
}

fn play(
    mut core: crate::core::Core,
    state: PathBuf,
    address: String,
    stopped: Arc<AtomicBool>,
    observe: bool,
    storage: Arc<crate::storage::StorageManager>,
) -> Result<()> {
    let log_sink = storage.spawn_log_sink("game_log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .with_writer(log_sink)
        .finish();
    let _tracing = tracing::subscriber::set_default(subscriber);
    let layout = crate::setup::layout(&state)?;
    writeln!(
        std::io::stderr(),
        "Loading verified world and physics assets..."
    )?;
    let mut resources = resources::Resources::load(&layout)?;
    resources.waypoint = waypoint::Waypoint::load(&state.join("waypoint.json"))?;
    if stopped.load(Ordering::Acquire) {
        return Ok(());
    }
    core.check_running()?;
    let memory = launcher_host::memory::physical_bytes();
    let mut network = client_session::spawn_network(
        NetworkConfig {
            session_generation: simulation_clock::identity::SessionGeneration::new(1),
            socket_dir: core.path().to_owned(),
            display_name: launcher::PRODUCT_NAME.to_owned(),
            client_random_id: launcher_host::client_random_id::load(&state)?,
            client_blob_cache: None,
            player_skin: resources.skin.clone(),
            login_settings: protocol::LoginSettings {
                server_address: address.clone(),
                memory_tier: protocol::login_memory_tier(memory),
                graphics_mode: 0,
                view_distance_chunks: 2,
                resource_pack_cache_dir: Some(layout.resource_pack_cache_dir()),
                ..Default::default()
            },
            packet_capture: None,
        },
        move |handoff, data, cancelled| {
            let packs = pack_runtime::prepare_session_packs(handoff, data, memory);
            if cancelled() {
                return None;
            }
            // shortcut: observers omit pack artwork until native pack presentation is available.
            packs.prepare_application(|_| Some(()), |_| {}).map(|admitted| {
                admitted.map_err(|error| error.to_string())?;
                if packs.has_packs() || !packs.inputs.blocks.blocks.is_empty() {
                    if !observe {
                        return Err("This native renderer cannot yet apply this server's resource packs or custom blocks; use observe for approximate visuals".into());
                    }
                    eprintln!(
                        "Observer: skipping resource-pack presentation; retaining {} custom block definitions. Custom objects may be missing or inaccurate.",
                        packs.inputs.blocks.blocks.len()
                    );
                }
                Ok(PreparedSession {
                    custom_blocks: packs.inputs.blocks.clone(),
                    packs_applied: false,
                    packs: (),
                })
            })
        },
        SessionTrace::default(),
        None,
    )?;
    writeln!(std::io::stderr(), "Connecting to the world...")?;
    let autonomous = observe && std::env::var_os("POULYGON_MANUAL").is_none();
    let progress = progress::Progress::open(&state, &address, Arc::clone(&storage))?;
    let result = world::run(
        &mut core,
        &mut network,
        resources,
        &stopped,
        autonomous,
        progress,
        Arc::clone(&storage),
    );
    if let Err(error) = &result {
        tracing::error!(%error, "Native session stopped");
    }
    // Exact producer-stop -> drain -> final-seal ordering:
    // 1. world::run already dropped Game (stopping MandersLink and Progress).
    // 2. Stop network worker.
    network.shutdown();
    // 3. Stop bedrock-core and join core-stderr-spool until stderr EOF.
    core.stop_and_drain();
    // 4. Drop tracing subscriber so no further game_log lines can be emitted.
    drop(_tracing);
    // 5. Perform the single final seal (emitting any durable drop-gap markers) after all producers stopped.
    let _ = storage.final_seal();
    result
}
