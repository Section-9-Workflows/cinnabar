//! Ray-checked worksite interactions and manual door use.
impl super::Movement {
    /// Swing progress of the last placement packet this client sent,
    /// over the same swing duration a build swing uses at that tick.
    pub fn place_progress(&self) -> Option<f32> {
        let (tick, duration) = self.last_place?;
        if duration <= 0 {
            return None;
        }
        let elapsed = self.ticker.completed_tick().saturating_sub(tick);
        (elapsed < duration as u64).then(|| elapsed as f32 / duration as f32)
    }

    pub(super) fn gear_use(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        player: &player_state::PlayerState,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        network: &client_session::NetworkHandle<()>,
        expected: Option<[i32; 3]>,
        placement: bool,
        face: u8,
    ) -> anyhow::Result<bool> {
        let Some(caps) = player.facts.game_mode_capabilities() else {
            return Ok(false);
        };
        if (placement && !caps.can_build) || (!placement && !caps.can_open_containers) {
            return Ok(false);
        }
        let Some(selection) = gameplay::mining::hand_interaction_selection(player) else {
            return Ok(false);
        };
        let Some(sample) = self.ticker.unsent_sample_at(self.ticker.completed_tick()) else {
            return Ok(false);
        };
        let Some((_, eye, direction)) = self
            .physics
            .aim_poses_after(None, self.ticker.completed_tick())
            .next()
        else {
            return Ok(false);
        };
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        let reach = gameplay::mining::survival_reach(protocol::PlayerInputMode::Mouse);
        let Some(hit) = world
            .block_interaction_ray_current(vector(eye), vector(direction), reach)
            .ok()
            .flatten()
        else {
            return Ok(false);
        };
        let hit_id = collisions.block_identifier(stream.network_id_mode(), hit.runtime_id);
        let hit_is_door = hit_id.is_some_and(super::super::gear::door);
        let hit_is_bed = hit_id.is_some_and(|id| {
            id == "minecraft:bed" || (id.starts_with("minecraft:") && id.ends_with("_bed"))
        });
        let matches_expected = expected.is_none_or(|p| {
            hit.block_pos == p
                || (!placement && hit_is_door && hit.block_pos == [p[0], p[1] + 1, p[2]])
                || (!placement
                    && hit_is_bed
                    && hit.block_pos[1] == p[1]
                    && (hit.block_pos[0] - p[0]).abs() + (hit.block_pos[2] - p[2]).abs() == 1
                    && super::super::gear::terrain::identifier(stream, collisions, p).is_some_and(
                        |id| {
                            id == "minecraft:bed"
                                || (id.starts_with("minecraft:") && id.ends_with("_bed"))
                        },
                    ))
        });
        if !matches_expected || (placement && hit.face != face) {
            return Ok(false);
        }
        if expected.is_none() && !hit_is_door {
            return Ok(false);
        }
        let Some(wire) = stream.block_network_id(hit.runtime_id) else {
            return Ok(false);
        };
        let request = protocol::BlockUseRequest {
            hand: protocol::ItemUseHand::Mainhand,
            block_position: hit.block_pos,
            face: hit.face,
            selected_slot: selection.slot,
            selected_item: selection.item,
            player_position: sample.position,
            relative_hit: [
                hit.hit_local.x as f32,
                hit.hit_local.y as f32,
                hit.hit_local.z as f32,
            ],
            block_runtime_id: u64::from(wire),
        };
        // Leave block and stack changes to server updates; send the vanilla Bedrock
        // start + swing + predicted-success click transaction sequence so containers open.
        let runtime_id = stream.local_player_runtime_id();
        let destination = gameplay::block_use::placement_cell(hit.block_pos, hit.face);
        let swing = if placement {
            protocol::SwingSource::Build
        } else {
            protocol::SwingSource::Interact
        };
        let packets = vec![
            protocol::start_item_use_on_packet(runtime_id, hit.block_pos, destination, hit.face),
            protocol::swing_arm_packet(runtime_id, swing),
            protocol::click_block_transaction_packet(
                request,
                protocol::ItemUseTrigger::PlayerInput,
                true,
                None,
            )?,
        ];
        match network.send_inventory_packets(packets) {
            Ok(()) => {
                if placement {
                    let tick = self.ticker.completed_tick();
                    let duration = gameplay::melee::swing_duration(
                        self.effects.mining_tick(tick, tick).0,
                    );
                    self.last_place = Some((tick, duration));
                }
                tracing::info!(
                    ?expected,
                    hit = ?hit.block_pos,
                    face = hit.face,
                    slot = selection.slot,
                    placement,
                    "Equipment block use sent"
                );
                Ok(true)
            }
            Err(protocol::BatchSendError::Full) => Ok(false),
            Err(error) => Err(anyhow::anyhow!("Equipment block use: {error:?}")),
        }
    }
}
