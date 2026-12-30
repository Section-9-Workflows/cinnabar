//! Native hosts share packet routing, motion cues, decoding and output with the desktop client.
use super::{movement::Movement, resources::Resources};
use client_audio::{
    AudioDevice,
    audio::{
        AudioEngine, AudioSettings, SoundBank, block, engine::Listener, local::LocalMotion, systems,
    },
    audio_ingress::{SequencedAudioEvent, drain_committed_audio},
    observations::{CollisionLookup, PhysicsObservation, WorldObservation},
};

pub struct Audio {
    _capture: Option<super::observer_audio::Capture>,
    engine: AudioEngine,
    device: AudioDevice,
    settings: AudioSettings,
    ingress: systems::IngestState,
    motion: LocalMotion,
    ambience: systems::ambience::AmbientState,
    last_tick: Option<u64>,
    mining: block::MiningAudio,
    rain: (
        Option<u64>,
        client_audio::audio::weather::RainSoundScheduler,
    ),
    events: Vec<SequencedAudioEvent>,
    attacks: u64,
    statuses: u64,
    motion_cues: u64,
    motion_routed: u64,
}

impl Audio {
    pub fn open(resources: &Resources) -> anyhow::Result<Self> {
        let mut bank = SoundBank::open(&resources.audio_path, resources.carriers.audio.clone())
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Sound bank missing at {}; run setup to restore game audio",
                    resources.audio_path.display()
                )
            })?;
        bank.prewarm_common();
        eprintln!("Audio: loaded {} sound files", bank.file_count());
        let remote = std::env::var_os("POULYGON_OBSERVER_AUDIO_PATH").is_some();
        let mut device = if remote { AudioDevice::disabled() } else { AudioDevice::open_default_once() };
        let capture = if remote { Some(super::observer_audio::Capture::open(&mut device)?) } else { None };
        let mut settings = AudioSettings::default();
        if remote {
            settings.set(assets::audio_category::AudioCategory::Music, 0.);
            settings.set(assets::audio_category::AudioCategory::Records, 0.);
        }
        Ok(Self {
            _capture: capture,
            engine: AudioEngine::new(Some(bank)),
            device,
            settings,
            ingress: Default::default(),
            motion: Default::default(),
            ambience: Default::default(),
            last_tick: None,
            mining: Default::default(),
            rain: Default::default(),
            events: Vec::new(),
            attacks: 0,
            statuses: 0,
            motion_cues: 0,
            motion_routed: 0,
        })
    }

    pub fn frame(
        &mut self,
        stream: &mut chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        movement: &mut Movement,
        position: [f32; 3],
        yaw: f32,
        dt: f32,
        rain_ticks: &[f32],
        player: &player_state::PlayerState,
    ) {
        let collisions = CollisionAudio(collisions);
        self.events.clear();
        drain_committed_audio(stream, |event| self.events.push(event));
        systems::ingest_stream_audio(
            &self.events,
            stream,
            Some(&collisions),
            &mut self.engine,
            &mut self.ingress,
        );
        self.attacks += movement.attack_sounds.len() as u64;
        client_audio::audio::combat::drive_attack_cues(
            movement
                .attack_sounds
                .drain(..)
                .map(|cue| client_audio::audio::combat::LocalAttackCue { event: cue.event() }),
            WorldObservation {
                stream: Some(stream),
            },
            position,
            &mut self.engine,
        );
        let notices = stream.take_actor_status_notices();
        self.statuses += notices.len() as u64;
        client_audio::audio::combat::drive_actor_audio(
            WorldObservation {
                stream: Some(stream),
            },
            &notices,
            &mut self.engine,
        );
        let motion_report = systems::drive_motion(
            WorldObservation {
                stream: Some(stream),
            },
            Some(&collisions),
            movement,
            &mut self.engine,
            &mut self.motion,
            &mut self.last_tick,
        );
        self.motion_cues += motion_report.cues;
        self.motion_routed += motion_report.routed;
        let cues = movement.take_break_cues().into_iter().map(|cue| {
            let gameplay::survival_mining::BlockBreakCue::Break {
                position,
                block_runtime_id,
            } = cue;
            block::LocalBlockCue::Break {
                position,
                block_runtime_id,
            }
        });
        block::drive_block_cues(
            cues,
            dt,
            WorldObservation {
                stream: Some(stream),
            },
            Some(&collisions),
            Some(movement),
            &mut self.engine,
            &mut self.mining,
        );
        client_audio::audio::weather::drive_rain_audio(
            stream.biome_tint_identity().stream(),
            Some(stream),
            stream.runtime_assets(),
            rain_ticks.iter().copied(),
            position,
            true,
            &mut self.engine,
            &mut self.rain,
        );
        systems::ambience::drive_environment(
            dt,
            WorldObservation {
                stream: Some(stream),
            },
            Some(&collisions),
            position,
            matches!(
                player.facts.player_game_mode(),
                Some(protocol::PlayerGameMode::Creative)
            ),
            false,
            &mut self.engine,
            &mut self.ambience,
        );
        let (sin, cos) = yaw.to_radians().sin_cos();
        self.engine.output_frame(
            Listener {
                position,
                right: [-cos, 0., -sin],
            },
            dt,
            &self.settings,
            Some(&mut self.device),
        );
    }

    pub fn report(&mut self) {
        eprintln!(
            "Audio: output={} started={} unavailable={} unresolved={} out_of_range={} backend_failed={} attacks={} actor_statuses={} motion_cues={} motion_routed={} music={}",
            self.device.available(),
            self.engine.stats.started,
            self.engine.stats.no_pcm,
            self.engine.stats.unrouted + self.engine.stats.no_definition,
            self.engine.stats.out_of_range,
            self.engine.stats.backend_failed,
            self.attacks,
            self.statuses,
            self.motion_cues,
            self.motion_routed,
            self.engine
                .is_category_active(assets::audio_category::AudioCategory::Music),
        );
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.engine.stop_all();
    }
}

struct CollisionAudio<'a>(&'a gameplay::movement::PhysicsCollisionRegistries);

impl CollisionLookup for CollisionAudio<'_> {
    fn registry(&self, mode: assets::NetworkIdMode) -> &sim::CollisionRegistry {
        self.0.registry(mode)
    }
    fn block_identifier(&self, mode: assets::NetworkIdMode, id: u32) -> Option<&str> {
        self.0.block_identifier(mode, id)
    }
    fn block_sound_material(&self, mode: assets::NetworkIdMode, id: u32) -> Option<&str> {
        self.0.block_sound_material(mode, id)
    }
}

impl PhysicsObservation for Movement {
    fn state(&self) -> Option<&sim::PlayerState> {
        self.physics.state()
    }
    fn visit_motion_ticks(
        &self,
        after: Option<u64>,
        visit: &mut dyn FnMut(u64, client_audio::audio::local::MotionSample),
    ) {
        self.physics
            .visit_completed_ticks(after, &mut |sample, environment, entry_velocity| {
                visit(
                    sample.tick,
                    client_audio::audio::local::MotionSample {
                        position: [
                            f64::from(sample.position[0]),
                            f64::from(sample.position[1] - protocol::PLAYER_NETWORK_OFFSET),
                            f64::from(sample.position[2]),
                        ],
                        velocity_y: f64::from(sample.velocity[1]),
                        entry_velocity,
                        movement: sample.movement,
                        on_ground: sample.grounded_after_tick,
                        sneaking: sample.sneaking,
                        in_water: environment.in_water,
                    },
                );
            });
    }
}

impl client_audio::observations::MiningObservation for Movement {
    fn destroying_target(&self) -> Option<([i32; 3], u8)> {
        self.mining_target()
    }
}
