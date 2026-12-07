//! World-clock and weather state, fog sampling, and atmosphere frame derivation.

use bevy::prelude::Resource;

pub mod atmosphere;
pub mod fog;
mod numeric;
mod profile_lookup;
pub mod renderer_clock;
pub mod weather;
mod weather_fog;

/// Camera and registry observations used to derive the current atmosphere frame.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct EnvironmentContext {
    pub dimension: i32,
    pub camera_biome_identifier: Option<std::sync::Arc<str>>,
    pub camera_biome_temperature: Option<f32>,
    /// Atmosphere registry identity that owns all sampled profile indices and routes.
    pub fog_registry_generation: Option<[u8; 32]>,
    pub fog_biomes:
        Option<[Option<fog::FogProfileIndex>; render_model::PRECIPITATION_SAMPLE_OFFSETS.len()]>,
    pub camera_fog: Option<fog::FogProfileIndex>,
    pub camera_profile: Option<fog::BiomeProfileIndex>,
    pub profile_route: Option<std::sync::Arc<EnvironmentProfileRoute>>,
    pub default_fog: Option<fog::FogProfileIndex>,
    /// Known precipitation-admitting cells in the native weather/fog lattice.
    pub precipitation_sample_count: Option<usize>,
    pub render_distance_blocks: Option<f32>,
}

/// Active client profile identifiers. Lighting remains routed through the
/// current provisional scalar shader until native RGB calibration is available.
#[derive(Resource, Debug, Clone, Default, Eq, PartialEq)]
pub struct EnvironmentProfileRoute {
    pub biome_identifier: Option<std::sync::Arc<str>>,
    pub fog_identifier: Option<std::sync::Arc<str>>,
    pub atmosphere_identifier: Option<std::sync::Arc<str>>,
    pub provisional_lighting_identifier: Option<std::sync::Arc<str>>,
}

pub use client_world::environment::{
    WeatherState, WorldClock, apply_environment_control, bind_session_generation, replace_session,
    visual_world_time,
};

#[cfg(test)]
mod tests;
