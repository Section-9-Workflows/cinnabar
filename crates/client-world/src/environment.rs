//! Shared server clock and weather snapshots for presentation hosts.
use crate::CommittedControlEvent;
use protocol::{WeatherChannel, WorldEnvironmentBootstrap};
mod numeric;
mod world_clocks;
pub use numeric::finite_nonnegative;

/// Server-authored world-clock snapshot for the active StartGame session.
///
/// This stores the latest server-authored or runtime-transition time anchor and
/// advances it only while the daylight cycle is enabled and its named clock is
/// not paused.
#[cfg_attr(feature = "ecs", derive(bevy_ecs::prelude::Resource))]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WorldClock {
    pub session_generation: u64,
    pub server_time: Option<f64>,
    pub server_time_anchor_seconds: Option<f64>,
    pub daylight_cycle_enabled: bool,
    /// Independent pause state from SyncWorldClocks, not doDaylightCycle.
    pub paused: bool,
    /// Native built-in hashed clock ID, pre-registered with the client level.
    pub overworld_clock_id: Option<u64>,
    pub ignored_clock_records: u64,
    pub last_diagnostic_seconds: Option<f64>,
    pub last_update_sequence: Option<u64>,
}

impl WorldClock {
    /// Returns a frozen rendering copy without changing the server clock or session identity.
    #[must_use]
    pub fn with_visual_time(self, ticks: u32) -> Self {
        Self {
            server_time: Some(f64::from(ticks)),
            server_time_anchor_seconds: Some(0.0),
            daylight_cycle_enabled: false,
            ..self
        }
    }

    /// Returns the transport session identity bound to this snapshot.
    #[must_use]
    pub const fn session_generation(self) -> u64 {
        self.session_generation
    }

    /// Returns the day of the server-authored clock, leaving missing or overflowed clocks unknown.
    #[must_use]
    pub fn world_day(self, elapsed_seconds: f64) -> Option<u64> {
        self.server_time?;
        self.server_time_anchor_seconds?;
        let days =
            (visual_world_time(self, elapsed_seconds) / f64::from(world::TICKS_PER_DAY)).floor();
        (days.is_finite() && days >= 0. && days < u64::MAX as f64).then_some(days as u64)
    }

    /// Returns the latest time anchor, before local clock advancement.
    #[must_use]
    pub const fn server_time(self) -> Option<f64> {
        self.server_time
    }

    /// Reports whether the global daylight rule permits clock advancement.
    #[must_use]
    pub const fn daylight_cycle_enabled(self) -> bool {
        self.daylight_cycle_enabled
    }

    /// Returns the FIFO sequence of the latest accepted update.
    #[must_use]
    pub const fn last_update_sequence(self) -> Option<u64> {
        self.last_update_sequence
    }
}

/// Server-authored weather targets for the active StartGame session.
///
/// The protocol layer already bounds both channels to `0.0..=1.0`; this
/// resource deliberately retains those targets without interpolation.
#[cfg_attr(feature = "ecs", derive(bevy_ecs::prelude::Resource))]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct WeatherState {
    pub session_generation: u64,
    pub rain_level: f32,
    pub lightning_level: f32,
    pub weather_cycle_enabled: bool,
    pub last_update_sequence: Option<u64>,
}

impl WeatherState {
    /// Copies bounded visual targets while retaining server identity and update metadata.
    pub fn with_visual_weather(mut self, levels: [f32; 2]) -> Self {
        self.rain_level = levels[0].clamp(0., 1.);
        self.lightning_level = levels[1].clamp(0., 1.);
        self
    }

    /// Returns the transport session identity bound to this snapshot.
    #[must_use]
    pub const fn session_generation(self) -> u64 {
        self.session_generation
    }

    /// Returns the server rain target without presentation interpolation.
    #[must_use]
    pub const fn rain_level(self) -> f32 {
        self.rain_level
    }

    /// Returns the server thunder target without presentation interpolation.
    #[must_use]
    pub const fn lightning_level(self) -> f32 {
        self.lightning_level
    }

    /// Returns the FIFO sequence of the latest accepted update.
    #[must_use]
    pub const fn last_update_sequence(self) -> Option<u64> {
        self.last_update_sequence
    }
}

/// Replaces the environment snapshot when a new StartGame begins a session.
pub fn replace_session(
    clock: &mut WorldClock,
    weather: &mut WeatherState,
    bootstrap: WorldEnvironmentBootstrap,
    elapsed_seconds: f64,
) {
    let session_generation = clock
        .session_generation
        .max(weather.session_generation)
        .saturating_add(1);
    *clock = WorldClock {
        session_generation,
        server_time: Some(if bootstrap.daylight_cycle_enabled {
            // Vanilla initializes the daylight clock to zero. StartGame's current
            // tick instead initializes the level's elapsed tick counter. SetTime
            // buffered during loading is applied once the player is ready.
            0.0
        } else {
            f64::from(bootstrap.day_cycle_lock_time)
        }),
        server_time_anchor_seconds: Some(finite_nonnegative(elapsed_seconds)),
        daylight_cycle_enabled: bootstrap.daylight_cycle_enabled,
        paused: false,
        overworld_clock_id: Some(protocol::OVERWORLD_CLOCK_ID),
        ignored_clock_records: 0,
        last_diagnostic_seconds: None,
        last_update_sequence: None,
    };
    *weather = WeatherState {
        session_generation,
        rain_level: bootstrap.rain_level,
        lightning_level: bootstrap.lightning_level,
        weather_cycle_enabled: bootstrap.weather_cycle_enabled,
        last_update_sequence: None,
    };
}

/// Rebinds an accepted StartGame snapshot to its transport session identity.
pub fn bind_session_generation(
    clock: &mut WorldClock,
    weather: &mut WeatherState,
    generation: u64,
) {
    clock.session_generation = generation;
    weather.session_generation = generation;
}

/// Applies one FIFO-committed environment control.
///
/// Returns `true` when the control was environment-only. Spatial controls,
/// including dimension changes, leave the session snapshot untouched.
pub fn apply_environment_control(
    control: CommittedControlEvent,
    clock: &mut WorldClock,
    weather: &mut WeatherState,
    elapsed_seconds: f64,
) -> bool {
    match control {
        CommittedControlEvent::SetTime { sequence, update } => {
            world_clocks::apply_legacy_time(clock, update.time, elapsed_seconds);
            clock.last_update_sequence = Some(sequence);
            world_clocks::trace_clock(clock, "SetTime", elapsed_seconds);
            true
        }
        CommittedControlEvent::WorldClocks { sequence, update } => {
            world_clocks::apply_clock_update(clock, update, sequence, elapsed_seconds);
            world_clocks::trace_clock(clock, "SyncWorldClocks", elapsed_seconds);
            true
        }
        CommittedControlEvent::DaylightCycle { sequence, update } => {
            let elapsed_seconds = finite_nonnegative(elapsed_seconds);
            let current_time = visual_world_time(*clock, elapsed_seconds);
            clock.server_time = Some(current_time);
            clock.server_time_anchor_seconds = Some(elapsed_seconds);
            clock.daylight_cycle_enabled = update.enabled;
            clock.last_update_sequence = Some(sequence);
            world_clocks::trace_clock(clock, "GameRulesChanged", elapsed_seconds);
            true
        }
        CommittedControlEvent::Weather { sequence, update } => {
            match update.channel {
                WeatherChannel::Rain => weather.rain_level = update.level,
                WeatherChannel::Lightning => weather.lightning_level = update.level,
            }
            weather.last_update_sequence = Some(sequence);
            true
        }
        CommittedControlEvent::WeatherCycle { sequence, enabled } => {
            weather.weather_cycle_enabled = enabled;
            weather.last_update_sequence = Some(sequence);
            true
        }
        CommittedControlEvent::MovePlayer { .. }
        | CommittedControlEvent::LocalActorMove { .. }
        | CommittedControlEvent::PlayerMovementCorrection { .. }
        | CommittedControlEvent::VehicleMovementCorrection { .. }
        | CommittedControlEvent::ChangeDimension { .. }
        | CommittedControlEvent::DimensionChangeAck { .. }
        | CommittedControlEvent::Respawn { .. }
        | CommittedControlEvent::LocalMovementEffect { .. }
        | CommittedControlEvent::LocalMovementSpeed { .. }
        | CommittedControlEvent::LocalMovementFlags { .. }
        | CommittedControlEvent::LocalGameMode { .. }
        | CommittedControlEvent::NetworkStackLatency { .. }
        | CommittedControlEvent::LocalActorMotion { .. }
        | CommittedControlEvent::LocalMovementBoost { .. }
        | CommittedControlEvent::LocalDeath { .. }
        | CommittedControlEvent::LocalHurt { .. }
        | CommittedControlEvent::PlayerListChanged { .. }
        | CommittedControlEvent::ClientInputLocks { .. } => false,
    }
}

/// Returns the absolute Bedrock tick used for this rendered frame.
///
/// A disabled daylight cycle freezes the current anchor, initially
/// StartGame's explicit lock tick. Named clock initialization, SetTime, and
/// runtime daylight-cycle transitions re-anchor this value; StartGame elapsed
/// world ticks do not. Enabled, unpaused clocks advance at Bedrock's tick rate.
#[must_use]
pub fn visual_world_time(clock: WorldClock, elapsed_seconds: f64) -> f64 {
    let Some((server_time, anchor)) = clock.server_time.zip(clock.server_time_anchor_seconds)
    else {
        return 0.0;
    };
    let elapsed_seconds = finite_nonnegative(elapsed_seconds);
    if clock.daylight_cycle_enabled && !clock.paused {
        server_time
            + (elapsed_seconds - anchor).max(0.0) * f64::from(simulation_clock::TICKS_PER_SECOND)
    } else {
        server_time
    }
}
