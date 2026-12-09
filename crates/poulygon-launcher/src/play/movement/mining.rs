//! Native mining uses the same destroy timings and tick carriers as the desktop client.
use gameplay::survival_mining::*;

impl super::Movement {
    pub fn mining_target(&self) -> Option<([i32; 3], u8)> {
        self.mining.destroying_target()
    }

    pub fn take_break_cues(&mut self) -> Vec<BlockBreakCue> {
        self.mining.take_break_cues()
    }

    pub fn mining_progress(&self) -> Option<u8> {
        self.mining.progress_percent()
    }

    pub(super) fn destroy_target(
        &self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        player: &player_state::PlayerState,
        origin: [f32; 3],
        direction: [f32; 3],
        selection: gameplay::mining::FrozenMiningSelection,
    ) -> Option<DestroyTarget> {
        let caps = player.facts.game_mode_capabilities()?;
        player.facts.server_authoritative_block_breaking()?;
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        let reach = gameplay::mining::survival_reach(protocol::PlayerInputMode::Mouse);
        let hit = world
            .block_interaction_ray_current(vector(origin), vector(direction), reach)
            .ok()??;
        if !caps.can_mine
            || !caps.permits_edit(stream.authority().held_edit_item(
                &selection.item,
                protocol::ItemBlockList::CanDestroy,
                hit.runtime_id,
            ))
        {
            return None;
        }
        let block = sim::BlockDestroyInfo::from_facts(
            stream
                .runtime_assets()
                .resolve(stream.network_id_mode(), hit.runtime_id)
                .destroy(),
        )?;
        let ledger = player.inventory.ledger();
        let item = &selection.item;
        let fact = ledger.item_facts().get(item.network_id());
        // Custom component tools need their conditional digger adapter before local prediction.
        if ledger
            .negotiated_item_entry(item.network_id())
            .is_some_and(|e| e.components.as_ref().is_some_and(|c| c.digger.is_some()))
        {
            return None;
        }
        if caps.instant_break && !destroys_in_creative(fact) {
            return None;
        }
        let tool = sim::HeldTool::from_facts(fact);
        let effects = self.effects.mining_effects();
        let unbreaking = protocol::item_enchantment_level(item.extra_data(), 17).unwrap_or(0);
        let wear = tool.filter(|_| !caps.instant_break).map(|tool| ToolWear {
            current_damage: ledger
                .predicted_slot_damage(selection.slot)
                .or_else(|| {
                    protocol::item_extra_damage(item.extra_data())
                        .and_then(|v| i32::try_from(v).ok())
                })
                .unwrap_or(0),
            break_damage: if protocol::item_extra_unbreakable(item.extra_data())
                || !unbreaking_keeps_damage(unbreaking, percent_roll())
            {
                0
            } else {
                tool_break_damage(tool.kind)
            },
            maximum: fact
                .durability
                .maximum()
                .and_then(|v| i32::try_from(v).ok()),
        });
        Some(DestroyTarget {
            local_runtime_id: stream.local_player_runtime_id(),
            position: hit.block_pos,
            face: hit.face,
            runtime_id: hit.runtime_id,
            wire_runtime_id: stream.block_network_id(hit.runtime_id)?,
            relative_hit: [
                hit.hit_local.x as f32,
                hit.hit_local.y as f32,
                hit.hit_local.z as f32,
            ],
            block: Some(block),
            conditions: sim::DestroyConditions {
                tool,
                component_digger: None,
                efficiency_level: protocol::item_enchantment_level(item.extra_data(), 15)
                    .unwrap_or(0),
                haste_amplifier: effects.haste,
                conduit_power_amplifier: effects.conduit_power,
                mining_fatigue_amplifier: effects.mining_fatigue,
                on_ground: self.physics.state().is_some_and(|s| s.on_ground),
                flying: exempt_from_airborne_penalty(Some(self.physics.mode())),
                riding: player.facts.mount_unique_id().is_some(),
                eyes_in_water: eyes_in_water(world, origin),
                aqua_affinity: protocol::item_enchantment_level(
                    &player.inventory.local_armor()[0].extra_data,
                    8,
                )
                .is_some_and(|level| level > 0),
            },
            selection,
            wear,
            instant: caps.instant_break,
        })
    }
}
