//! Death controls use server health and readiness, independent of observer movement.
use super::movement::RespawnPhase;
use std::time::Duration;

/// Combined local-player life and spawn-hold state across server health,
/// death controls, and movement hold phases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifeState {
    Alive,
    JoinHold,
    JoinCompleting,
    Dead,
    RespawnSearch,
    RespawnHold,
    RespawnCompleting,
    Unknown,
}

impl LifeState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::JoinHold => "join_hold",
            Self::JoinCompleting => "join_completing",
            Self::Dead => "dead",
            Self::RespawnSearch => "respawn_search",
            Self::RespawnHold => "respawn_hold",
            Self::RespawnCompleting => "respawn_completing",
            Self::Unknown => "unknown",
        }
    }
}

/// Explicit local spawn/respawn pipeline phase, separate from server health.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RespawnState {
    None,
    Requested,
    Searching,
    JoinHolding,
    JoinCompleting,
    Holding,
    Completing,
}

impl RespawnState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Requested => "requested",
            Self::Searching => "searching",
            Self::JoinHolding => "join_holding",
            Self::JoinCompleting => "join_completing",
            Self::Holding => "holding",
            Self::Completing => "completing",
        }
    }
}

/// Point-in-time local life and spawn/respawn state derived from authoritative
/// UI health/readiness, death-request state, and movement hold phases.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalLifeSnapshot {
    pub server_alive: Option<bool>,
    pub respawn_ready: bool,
    pub life_state: LifeState,
    pub respawn_state: RespawnState,
}

impl LocalLifeSnapshot {
    /// Derives combined life and hold state while keeping ordinary living join
    /// holds distinct from post-death respawn holds.
    pub fn from_state(
        ui: &client_ui::ui_runtime::UiRuntime,
        life: &Life,
        movement_respawn: RespawnPhase,
    ) -> Self {
        let server_alive = ui.local_player_alive();
        let respawn_ready = ui.local_player_respawn_ready();
        let (life_state, respawn_state) = match movement_respawn {
            RespawnPhase::RespawnHolding => (LifeState::RespawnHold, RespawnState::Holding),
            RespawnPhase::RespawnCompleting => {
                (LifeState::RespawnCompleting, RespawnState::Completing)
            }
            _ if life.dead() => {
                let respawn_state = if life.respawn_requested() {
                    RespawnState::Requested
                } else {
                    RespawnState::None
                };
                (LifeState::Dead, respawn_state)
            }
            RespawnPhase::Searching => (LifeState::RespawnSearch, RespawnState::Searching),
            RespawnPhase::JoinHolding => {
                if server_alive == Some(false) {
                    (LifeState::RespawnHold, RespawnState::Holding)
                } else {
                    (LifeState::JoinHold, RespawnState::JoinHolding)
                }
            }
            RespawnPhase::JoinCompleting => {
                if server_alive == Some(false) {
                    (LifeState::RespawnCompleting, RespawnState::Completing)
                } else {
                    (LifeState::JoinCompleting, RespawnState::JoinCompleting)
                }
            }
            RespawnPhase::None => {
                if server_alive == Some(false) {
                    if respawn_ready {
                        (LifeState::RespawnCompleting, RespawnState::Completing)
                    } else {
                        (LifeState::Dead, RespawnState::None)
                    }
                } else if server_alive == Some(true) {
                    (LifeState::Alive, RespawnState::None)
                } else {
                    (LifeState::Unknown, RespawnState::None)
                }
            }
        };
        Self {
            server_alive,
            respawn_ready,
            life_state,
            respawn_state,
        }
    }

    /// True only when server health is known positive and no local death,
    /// join hold, or respawn phase prevents action.
    pub const fn is_alive_playable(self) -> bool {
        matches!(self.life_state, LifeState::Alive)
    }

    /// Actionable observation `alive` value: `Some(true)` while playable,
    /// `Some(false)` while dead or held (cannot act), and `None` when health
    /// is unknown and no hold is active.
    pub const fn observed_alive(self) -> Option<bool> {
        match self.life_state {
            LifeState::Alive => Some(true),
            LifeState::Unknown => None,
            LifeState::JoinHold
            | LifeState::JoinCompleting
            | LifeState::Dead
            | LifeState::RespawnSearch
            | LifeState::RespawnHold
            | LifeState::RespawnCompleting => Some(false),
        }
    }

    /// HUD banner for non-playable states, keeping living join holds separate
    /// from death messages.
    pub fn status_banner(
        self,
        ui: &client_ui::ui_runtime::UiRuntime,
        life: &Life,
    ) -> Option<String> {
        match self.life_state {
            LifeState::Alive | LifeState::Unknown => None,
            LifeState::JoinHold => Some("SPAWN HOLD: Waiting for safe spawn".into()),
            LifeState::JoinCompleting => Some("SPAWN HOLD: Completing server spawn".into()),
            LifeState::Dead
            | LifeState::RespawnSearch
            | LifeState::RespawnHold
            | LifeState::RespawnCompleting => Some(life.status(ui, self.respawn_state)),
        }
    }
}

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

    pub fn respawn_requested(&self) -> bool {
        self.requested
    }

    /// Returns true when navigation must discard a route from the previous life.
    pub fn update(
        &mut self,
        ui: &client_ui::ui_runtime::UiRuntime,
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
                && (ui.immediate_respawn() || controls_ready || self.manual_respawn)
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

    pub fn status(
        &self,
        ui: &client_ui::ui_runtime::UiRuntime,
        respawn_state: RespawnState,
    ) -> String {
        let reason = if ui.death_reason().is_empty() {
            "You died"
        } else {
            ui.death_reason()
        };
        let action = if ui.gameplay_hud().hardcore() {
            "Hardcore: respawn unavailable"
        } else {
            match respawn_state {
                RespawnState::Holding => "Holding respawn until safe",
                RespawnState::Completing => "Completing server respawn",
                RespawnState::Searching => "Searching for spawn point",
                RespawnState::Requested => "Waiting for server respawn",
                RespawnState::None | RespawnState::JoinHolding | RespawnState::JoinCompleting => {
                    "Respawning automatically | R respawn now"
                }
            }
        };
        format!("DEAD: {reason} | {action}")
    }
}
