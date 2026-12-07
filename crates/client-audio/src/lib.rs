//! Audio playback, local sound cues and session sound admission.
pub mod audio;
pub mod audio_ingress;
#[cfg(feature = "ecs")]
pub mod named_audio;
pub mod observations;
#[cfg(feature = "ecs")]
pub mod session_audio;

#[path = "named_audio/backend.rs"]
mod audio_output;
pub use audio_output::AudioDevice;

#[cfg(feature = "ecs")]
mod plugin;
#[cfg(feature = "ecs")]
pub use plugin::ClientAudioPlugin;

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: test_alloc::CountingAllocator = test_alloc::CountingAllocator;
