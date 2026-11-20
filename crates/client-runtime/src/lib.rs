//! Shared world ingress, with optional Bevy runtime ownership.

#[cfg(feature = "bevy-host")]
pub mod blob_cache;
#[cfg(any(target_arch = "wasm32", test))]
#[cfg(feature = "ui")]
pub mod browser_jobs;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "bevy-host")]
pub mod endpoint;
pub mod ingress;

#[cfg(feature = "ui")]
pub mod inventory;
#[cfg(feature = "ui")]
pub mod item_diagnostics;
#[cfg(feature = "bevy-host")]
pub mod network;
#[cfg(feature = "bevy-host")]
pub mod pack_admission;
#[cfg(feature = "bevy-host")]
pub mod pack_geometry;
#[cfg(feature = "bevy-host")]
pub mod publication;
#[cfg(feature = "ui")]
pub mod session;
#[cfg(not(target_arch = "wasm32"))]
#[cfg(feature = "bevy-host")]
pub mod shutdown;
#[cfg(feature = "bevy-host")]
pub mod world_service;

#[cfg(feature = "bevy-host")]
use bevy::prelude::{App, Plugin};
#[cfg(feature = "bevy-host")]
use std::marker::PhantomData;

/// Registers runtime schedules while keeping the prepared session payload caller-owned.
#[cfg(feature = "bevy-host")]
pub struct ClientRuntimePlugin<P: Send + Sync + 'static>(PhantomData<fn() -> P>);

#[cfg(feature = "bevy-host")]
impl<P: Send + Sync + 'static> Default for ClientRuntimePlugin<P> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

#[cfg(feature = "bevy-host")]
impl<P: Send + Sync + 'static> Plugin for ClientRuntimePlugin<P> {
    /// Preserves the frame flush, between-frame service and bounded shutdown boundaries.
    fn build(&self, app: &mut App) {
        network::configure_network_frame_flush::<P>(app);
        world_service::configure_world_service(app, network::NetworkFrameFlush);
        publication::configure_publication_frame(app);
        #[cfg(not(target_arch = "wasm32"))]
        shutdown::configure_shutdown(app);
    }

    fn finish(&self, app: &mut App) {
        network::trace_presented_frames(app);
    }
}
