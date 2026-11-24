//! Death controls use server health and readiness, independent of observer movement.
use std::time::Duration;

#[derive(Default)]
pub struct Life {
    generation: Option<u64>,
    dead_since: Option<Duration>,
    retry_at: Duration,
    requested: bool,
    pub manual_respawn: bool,
}

impl Life {
    pub fn dead(&self) -> bool {
        self.dead_since.is_some()
    }

    /// Returns true when navigation must discard a route from the previous life.
    pub fn update(
        &mut self,
        ui: &client_ui::ui_runtime::UiRuntime,
        observer: bool,
        runtime_id: u64,
        network: &client_session::NetworkHandle<()>,
        now: Duration,
    ) -> anyhow::Result<bool> {
        let mut changed = false;
        let generation = ui.local_player_death_generation();
        if ui.local_player_alive() == Some(false) && self.generation != Some(generation) {
            self.generation = Some(generation);
            self.dead_since = Some(now);
            self.retry_at = now;
            self.requested = false;
            changed = true;
            tracing::warn!(
                generation,
                reason = ui.death_reason(),
                "Local player died; movement stopped"
            );
        }
        if self.dead() && (ui.local_player_respawn_ready() || ui.local_player_alive() == Some(true))
        {
            self.dead_since = None;
            self.manual_respawn = false;
            changed = true;
            tracing::info!(generation, "Server accepted player recovery");
        }
        if let Some(since) = self.dead_since {
            let controls_ready = now.saturating_sub(since).as_secs_f64()
                >= launcher::menu::death::STAGE_SECONDS * 2.0;
            if !ui.gameplay_hud().hardcore()
                && (ui.immediate_respawn()
                    || controls_ready && (observer || self.manual_respawn || self.requested))
                && now >= self.retry_at
            {
                match network.send_form_packet(1, protocol::respawn_request_packet(runtime_id)) {
                    Ok(()) => {
                        self.requested = true;
                        self.retry_at = now
                            + Duration::from_secs_f64(launcher::menu::death::RESPAWN_RETRY_SECONDS);
                        tracing::info!(generation, "Respawn request queued");
                    }
                    Err(client_session::PacketSendError::Full(_)) => {}
                    Err(error) => anyhow::bail!("Respawn request: {error:?}"),
                }
            }
        }
        Ok(changed)
    }

    pub fn status(&self, ui: &client_ui::ui_runtime::UiRuntime) -> String {
        let reason = if ui.death_reason().is_empty() {
            "You died"
        } else {
            ui.death_reason()
        };
        let action = if ui.gameplay_hud().hardcore() {
            "Hardcore: respawn unavailable"
        } else if self.requested {
            "Waiting for server respawn"
        } else {
            "R respawn | O automatic recovery"
        };
        format!("DEAD: {reason} | {action}")
    }
}
