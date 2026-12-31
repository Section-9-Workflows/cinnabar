//! Native survival food uses the shared held-item state machine and tick admission.
use gameplay::item_use::{UseFrame, admit_on_tick, classify};
use std::time::Duration;

impl super::Movement {
    /// Elapsed share of an accepted item use, from the use runtime's
    /// own started tick and tick budget. None when no use is running.
    pub fn use_progress(&self) -> Option<f32> {
        let (started, max) = self.item_use.active_timing()?;
        if max == 0 {
            return None;
        }
        let elapsed = self
            .ticker
            .completed_tick()
            .saturating_sub(started)
            .saturating_add(1);
        Some((elapsed as f32 / max as f32).clamp(0., 1.))
    }

    pub(super) fn eat_frame(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        player: &player_state::PlayerState,
        network: &client_session::NetworkHandle<()>,
        requested: bool,
        now: Duration,
    ) {
        self.item_use
            .synchronize(stream.authority().actor_session_id());
        self.item_use
            .adopt_server_using_item(self.physics.take_server_using_item());
        let Some(sample) = self.ticker.unsent_sample_at(self.ticker.completed_tick()) else {
            return;
        };
        if self.eat_tick == Some(sample.tick) {
            return;
        }
        self.eat_tick = Some(sample.tick);
        let selection = gameplay::mining::hand_interaction_selection(player);
        let profile = selection
            .as_ref()
            .map(|s| stream.authority().item_use_profile(s.item.network_id()));
        let safe = selection
            .as_ref()
            .and_then(|s| {
                player
                    .inventory
                    .ledger()
                    .negotiated_item_entry(s.item.network_id())
            })
            .is_some_and(|entry| {
                super::super::gear::health::edible_food(&entry.identifier)
                    || super::super::gear::health::last_resort_food(&entry.identifier)
            });
        let held = requested
            && player
                .facts
                .game_mode_capabilities()
                .is_some_and(|caps| caps.can_use_items)
            && safe
            && profile.is_some_and(|p| {
                p.consumption == assets::item_use::ItemConsumption::Eat
                    && classify(p, false, 0).is_some()
            });
        self.item_use.observe_press(held && !self.eat_held);
        self.eat_held = held;
        if !held {
            self.item_use.cancel_pending_input();
        }
        let ready = player
            .facts
            .hunger()
            .is_some_and(|h| h.current() < h.maximum());
        let revision = selection.as_ref().and_then(|s| {
            player
                .inventory
                .ledger()
                .authoritative_slot_revision(s.slot)
        });
        let frame = UseFrame {
            riptide: None,
            riptide_facing: Default::default(),
            tick: sample.tick,
            now_millis: now.as_millis() as u64,
            position: sample.position,
            held,
            selection,
            air_use: profile.and_then(|p| classify(p, false, 0)),
            ready,
            creative: false,
            inventory_revision: revision,
            charge_projectile: None,
            press_consumed: false,
        };
        let was_using = self.item_use.is_using();
        let duration = gameplay::melee::swing_duration(
            self.effects
                .mining_tick(sample.tick, self.ticker.completed_tick())
                .0,
        );
        admit_on_tick(
            &mut self.item_use,
            &mut self.swings,
            &mut self.ticker,
            &frame,
            stream.local_player_runtime_id(),
            duration,
            |packets| network.send_inventory_packets(packets),
        );
        if !was_using && self.item_use.is_using() {
            tracing::info!(slot = ?frame.selection.as_ref().map(|s| s.slot), "Survival food use admitted");
        }
        if let Some(flag) = self.item_use.take_local_using_item() {
            self.physics.write_local_using_item(flag);
        }
        if let Err(error) = self.item_use.send_progress_tick(
            sample.tick,
            stream.local_player_runtime_id(),
            frame.selection.as_ref(),
            profile.and_then(|p| p.animation.fact()),
            |packet| network.send_inventory_packets(vec![packet]),
        ) {
            tracing::debug!(?error, "Food progress awaiting transport admission");
        }
    }
}
