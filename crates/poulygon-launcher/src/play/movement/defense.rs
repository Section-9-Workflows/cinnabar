//! Observer attacks use the same inventory, hit picking and FIFO admission as manual melee.
use gameplay::melee::*;
use std::time::Duration;

impl super::Movement {
    pub(super) fn defend(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        player: &player_state::PlayerState,
        network: &client_session::NetworkHandle<()>,
        target: Option<u64>,
        now: Duration,
    ) {
        self.melee
            .synchronize(self.ticker.interaction_authority_identity());
        let Some(target) = target else {
            self.melee.cancel();
            return;
        };
        if now < self.attack_after
            || press_admission(
                true,
                player.facts.player_game_mode(),
                self.physics.live_using_item(),
            )
            .is_err()
        {
            return;
        }
        let Some(actor) = stream.authority().actor(target) else {
            return;
        };
        if !super::super::observer::hostile(actor) {
            return;
        }
        let Some(selection) = gameplay::mining::hand_interaction_selection(player) else {
            return;
        };
        let Some((_, origin, direction)) = self
            .physics
            .aim_poses_after(None, self.ticker.completed_tick())
            .next()
        else {
            return;
        };
        let reach = player.facts.game_mode_capabilities().map_or(
            client_world::game_mode_capabilities::SURVIVAL_ATTACK_REACH,
            |caps| caps.attack_reach,
        );
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        let Ok(block) =
            world.block_interaction_ray_current(vector(origin), vector(direction), reach)
        else {
            return;
        };
        let authority = stream.authority();
        let hit = pick_actor_by(
            authority.remote_actors(),
            |a| authority.pick_hit_boxes(a),
            Some(authority.local_player_unique_id()),
            origin,
            direction,
            reach,
        );
        let crosshair = classify_block_hit(hit, origin, block.as_ref(), reach);
        let Crosshair::Actor(hit) = crosshair else {
            return;
        };
        if hit.runtime_id != target {
            return;
        }
        let timing = player
            .selected_backing_stack()
            .and_then(|stack| authority.canonical_item_stack(stack))
            .and_then(|item| {
                item.identifier
                    .and_then(|id| authority.item_attack_timing(&id))
            });
        self.swings.sync_ticks_for_item(
            self.ticker.interaction_authority_identity(),
            self.ticker.completed_tick(),
            &self.effects,
            timing.and_then(|t| t.swing_duration_ticks),
        );
        if !self.melee.press_pending() {
            self.melee.observe_input(true, false);
        }
        let millis = now.as_millis() as u64;
        let Some(sample) = self.melee.between_ticks_press(&self.ticker).or_else(|| {
            self.melee.press_sample(
                crosshair,
                &self.ticker,
                self.effects.recent_tick_count(),
                millis,
            )
        }) else {
            return;
        };
        let completed = self.ticker.completed_tick();
        let effects = &self.effects;
        let duration = |tick| {
            timing.and_then(|t| t.swing_duration_ticks).map_or_else(
                || swing_duration(effects.mining_tick(tick, completed).0),
                |ticks| ticks.min(i32::MAX as u32).max(1) as i32,
            )
        };
        let press = PressContext {
            tick: sample.tick,
            player_position: sample.position,
            input_mode: protocol::PlayerInputMode::Mouse,
            local_runtime_id: stream.local_player_runtime_id(),
            selection: Some(selection),
            swing_duration: duration(sample.tick),
            now_millis: millis,
            item_attack: timing
                .filter(|t| t.piercing_weapon)
                .map(|t| ItemAttackPress {
                    direction,
                    cooldown: t.attack_cooldown.clone(),
                }),
            refused_destroy: None,
            actor_life: Some(actor.life().life),
        };
        let admitted = admit_attack_frame(
            &mut self.melee,
            &mut self.mining,
            &mut self.swings,
            &mut self.ticker,
            AttackFrame {
                attack: Some((crosshair, press)),
                mining_target: None,
                attack_held: false,
                allow_mining_start: false,
                authority: gameplay::survival_mining::BlockBreakingAuthority::Server,
                now_millis: millis,
                local_runtime_id: stream.local_player_runtime_id(),
            },
            AttackEffects {
                send: |packets| network.send_inventory_packets(packets),
                swing_duration: duration,
                // This path admits only an actor hit; it never starts block destruction.
                request_id: |_, _| None,
                predict_break: |_| {},
            },
        );
        if let Some(tick) = admitted.rotation_tick {
            let pitch = (-direction[1])
                .atan2(direction[0].hypot(direction[2]))
                .to_degrees();
            let yaw = (-direction[0]).atan2(direction[2]).to_degrees();
            self.ticker.override_action_rotation(tick, pitch, yaw);
        }
        if admitted.admitted.is_some() {
            self.attack_after = now + Duration::from_millis(600);
            tracing::info!(
                target,
                distance = hit.distance,
                tick = sample.tick,
                "Defensive melee admitted; damage remains server-authoritative"
            );
        }
    }
}
