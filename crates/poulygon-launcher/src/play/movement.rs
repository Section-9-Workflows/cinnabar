mod defense;
use anyhow::{Result, ensure};
use chunk_pipeline::WorldStream;
use client_session::NetworkHandle;
use client_world::CommittedControlEvent;
use gameplay::movement::*;
use std::time::Duration;

pub struct Movement {
    pub ticker: MovementTicker,
    physics: LocalPhysicsController,
    effects: LocalMovementEffectTimeline,
    speed: LocalMovementSpeedAuthority,
    locomotion: LocomotionState,
    equipment: held_equipment::HeldEquipmentSchedule,
    melee: gameplay::melee::MeleeRuntime,
    swings: gameplay::melee::SwingTracker,
    mining: gameplay::survival_mining::SurvivalMiningRuntime,
    attack_after: Duration,
    respawn_search: bool,
    respawn_completion: bool,
}

impl Movement {
    pub fn feet(&self) -> Option<[f32; 3]> {
        let position = self.physics.state()?.position;
        Some([position.x as f32, position.y as f32, position.z as f32])
    }

    pub fn new(
        network: &NetworkHandle<()>,
        position: [f32; 3],
        rewind: i32,
        version: protocol::BaseGameVersion,
        complete: bool,
        dimension: i32,
    ) -> Result<Self> {
        let mut ticker = MovementTicker::with_epoch_publisher(network.physics_epoch_publisher());
        let mut physics = LocalPhysicsController::default();
        bootstrap::StartGamePhysics {
            session_generation: 1,
            position,
            rewind_history_size: rewind,
            base_game_version: version,
            auto_fly: false,
            collision_registry_complete: complete,
        }
        .apply(
            PhysicsAuthorityGate::ProductionEnabled,
            &mut ticker,
            &mut physics,
        )
        .map_err(|e| anyhow::anyhow!("Player physics: {e:?}"))?;
        let mut effects = LocalMovementEffectTimeline::default();
        effects.begin_session(1);
        let mut speed = LocalMovementSpeedAuthority::default();
        speed.begin_session(1, dimension);
        Ok(Self {
            ticker,
            physics,
            effects,
            speed,
            locomotion: Default::default(),
            equipment: Default::default(),
            melee: Default::default(),
            swings: Default::default(),
            mining: Default::default(),
            attack_after: Duration::ZERO,
            respawn_search: false,
            respawn_completion: false,
        })
    }

    pub fn advance(
        &mut self,
        stream: &mut WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut player_state::PlayerState,
        network: &NetworkHandle<()>,
        input: Option<&super::input::Input>,
        rotation: &mut [f32; 2],
        delta: Duration,
        elapsed: Duration,
        playing: bool,
        defense_target: Option<u64>,
    ) -> Result<[f32; 3]> {
        let controls = stream.take_committed_controls();
        let registry = collisions.registry(stream.network_id_mode());
        let bounds: Vec<_> = stream
            .authority()
            .movement_actor_colliders()
            .iter()
            .map(|&(min, max)| {
                let vector = |v: [f32; 3]| sim::Vec3::new(v[0].into(), v[1].into(), v[2].into());
                sim::Aabb::new(vector(min), vector(max))
            })
            .collect();
        let mut world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            registry,
            stream.current_dimension(),
        )
        .with_actor_colliders(bounds);
        if let Some(range) = stream.dimension_range(stream.current_dimension()) {
            world = world.with_dimension_floor(range.base_sub_chunk_y.saturating_mul(16));
        }
        for control in controls {
            match control {
                CommittedControlEvent::LocalDeath { .. } => {
                    if !self.respawn_search {
                        self.ticker.begin_respawn_search(&mut self.physics);
                        self.locomotion.reset();
                    }
                    self.respawn_search = true;
                    self.respawn_completion = false;
                    continue;
                }
                CommittedControlEvent::Respawn { respawn, .. } => {
                    if respawn.searching_for_spawn() {
                        if !self.respawn_search {
                            self.ticker.begin_respawn_search(&mut self.physics);
                            self.locomotion.reset();
                        }
                        self.respawn_search = true;
                        self.respawn_completion = false;
                        continue;
                    }
                    if respawn.ready_to_spawn() {
                        self.respawn_search = false;
                        self.respawn_completion = true;
                    }
                }
                CommittedControlEvent::NetworkStackLatency { creation_time, .. } => {
                    network
                        .send_latency_reply(creation_time)
                        .map_err(|e| anyhow::anyhow!("Latency reply: {e:?}"))?;
                    continue;
                }
                CommittedControlEvent::ClientInputLocks { locks, .. } => {
                    player.facts.apply_input_locks(1, locks);
                    self.locomotion.revoke_input_requests(locks);
                }
                CommittedControlEvent::LocalMovementFlags {
                    flags, replacement, ..
                } => {
                    if replacement {
                        player.facts.clear_actor_movement_authority(1);
                    }
                    player.facts.apply_local_movement_flags(1, flags);
                }
                CommittedControlEvent::LocalMovementSpeed {
                    air_drag_modifier: Some(drag),
                    ..
                } => {
                    player.facts.apply_air_drag_modifier(1, drag);
                }
                CommittedControlEvent::ChangeDimension { .. } => anyhow::bail!(
                    "Native dimension transition is not ready; the session was closed safely"
                ),
                _ => {}
            }
            let disposition = gameplay::committed_control::CommittedGameplayState {
                movement: &mut self.ticker,
                physics: &mut self.physics,
                effects: &mut self.effects,
                speed: &mut self.speed,
                session_generation: 1,
                dimension: stream.current_dimension(),
                dimension_transfer_active: false,
            }
            .apply(control, &world, |_| {});
            use gameplay::committed_control::ControlDisposition;
            match disposition {
                ControlDisposition::Spatial(_) => {
                    self.locomotion.reset();
                    if let CommittedControlEvent::MovePlayer { movement, .. } = control {
                        if movement.yaw.is_finite() && movement.pitch.is_finite() {
                            *rotation = [movement.pitch, wire_yaw(movement.yaw)];
                        }
                    }
                }
                ControlDisposition::Aim => {
                    if let CommittedControlEvent::MovePlayer { movement, .. } = control {
                        self.physics
                            .set_server_movement_lerp_rotation([movement.yaw, movement.pitch]);
                    }
                }
                _ => {}
            }
        }
        if self.respawn_completion {
            match network.send_movement_packet(protocol::respawn_ready_packet(
                stream.local_player_runtime_id(),
            )) {
                Ok(()) => {
                    self.respawn_completion = false;
                    tracing::info!("Respawn completion queued before movement");
                }
                Err(client_session::PacketSendError::Full(_)) => {}
                Err(error) => anyhow::bail!("Respawn completion: {error:?}"),
            }
        }
        let playing = playing && !self.respawn_search && !self.respawn_completion;
        self.defend(
            stream,
            &world,
            player,
            network,
            defense_target.filter(|_| playing),
            elapsed,
        );
        let input = input.filter(|_| playing);
        if let Some(input) = input {
            rotation[0] = (rotation[0] + input.look[1]).clamp(-90.0, 90.0);
            rotation[1] = wire_yaw(rotation[1] + input.look[0]);
        }
        let [pitch, yaw] = *rotation;
        let (sy, cy) = yaw.to_radians().sin_cos();
        let (sp, cp) = pitch.to_radians().sin_cos();
        let facts = local_facts::read(
            Some(player),
            &super::world_view::GameplayWorldView(stream),
            false,
        );
        self.locomotion.decide_frame_ticks(&self.ticker);
        if self.ticker.can_advance_physics_frame() && !self.locomotion.holds_ticks() {
            let movement = input.map_or([0.0; 2], |i| i.movement);
            self.locomotion.advance(
                PhysicsFrameInput {
                    delta,
                    now: elapsed,
                    active: playing && input.is_some(),
                    input_authority_released: !playing,
                    resolved_movement: false,
                    movement_override: false,
                    movement,
                    raw_movement: movement,
                    analogue_movement: [0.0; 2],
                    movement_buttons: input.map_or(Default::default(), |i| i.buttons),
                    yaw,
                    pitch,
                    camera_orientation: [-sy * cp, -sp, cy * cp],
                    input_mode: protocol::PlayerInputMode::Mouse,
                    jump: input.map_or(Default::default(), |i| i.jump),
                    sprint: input.map_or(Default::default(), |i| i.sprint),
                    sneak: input.map_or(Default::default(), |i| i.sneak),
                    toggle_sprint: false,
                    always_sprint: false,
                    toggle_sneak: false,
                    facts,
                    item_use_modifier: None,
                    hold: (!playing).then_some(PhysicsFrameHold {
                        registry: registry.identity(),
                        withhold_input: true,
                    }),
                },
                &mut self.physics,
                &mut self.ticker,
                &mut self.effects,
                &mut self.speed,
                &world,
            );
        }
        if let Some([yaw, pitch]) = self.physics.take_eased_rotation() {
            *rotation = [pitch, wire_yaw(yaw)];
        }
        let using_item = self.physics.live_using_item();
        send_movement_prediction_sync(
            &mut self.physics,
            &super::world_view::GameplayWorldView(stream),
            player.facts.air_drag_modifier(),
            self.speed.reported_current(),
            Some(using_item),
            |packet| network.send_movement_packet(packet).is_ok(),
        );
        let mut equipment = player
            .inventory
            .changed_held_equipment_packet(player.facts.player_game_mode())?;
        let mut offhand = player.inventory.changed_offhand_equipment_packet()?;
        self.equipment.observe(
            &self.ticker,
            self.effects.recent_tick_count(),
            equipment.is_some(),
            offhand.is_some(),
        );
        let context = PhysicsTickEvidenceContext {
            fifo_sequence: stream.committed_sequence(),
            pose_generation: self.ticker.interaction_authority_identity().1.get(),
            dimension: stream.current_dimension(),
            perspective: semantic_input::PerspectiveMode::FirstPerson,
            camera_blocked: false,
            camera_fallback: false,
            local_avatar_visible: false,
            look_delta: input.map_or([0.0; 2], |i| i.look),
            outbound_authorized: self.ticker.physics_is_authorized(),
            outbox_depth: self.ticker.pending_count(),
            outbox_drops: self.ticker.dropped_tick_count(),
            free_camera_packet_count: self.ticker.sent_free_camera_packet_count(),
        };
        if !network.closed_command_has_pending_control() {
            let result = flush_player_auth_inputs_guarded(
                &mut self.ticker,
                client_runtime::ingress::OUTBOUND_SEND_BUDGET_PER_FRAME,
                Some(context),
                |id, packet, guard, _| {
                    if self.equipment.mainhand_due(id.tick.get())
                        && let Some((slot, packet)) = equipment.as_ref()
                    {
                        network.send_hotbar_packet(packet.clone())?;
                        player.inventory.clear_pending_hotbar_selection(*slot);
                        equipment = None;
                        self.equipment.mainhand_admitted();
                    }
                    if self.equipment.offhand_due(id.tick.get())
                        && let Some(packet) = offhand.as_ref()
                    {
                        network.send_hotbar_packet(packet.clone())?;
                        player.inventory.acknowledge_offhand_equipment();
                        offhand = None;
                        self.equipment.offhand_admitted();
                    }
                    network.send_physics_packet(id, packet, guard)
                },
            );
            match result {
                Ok(_) => {}
                Err(MovementSendError::Transport(client_session::PacketSendError::Full(_))) => {
                    self.ticker.note_full_restore();
                }
                Err(MovementSendError::Transport(client_session::PacketSendError::Closed(_)))
                    if network.closed_command_has_pending_control() => {}
                Err(error) => anyhow::bail!("Movement send: {error:?}"),
            }
        }
        for tick in self.ticker.take_tick_evidence() {
            tracing::debug!(tick = tick.tick, position = ?tick.network_position, "player tick submitted");
        }
        ensure!(
            self.ticker.pending_authority_fault().is_none(),
            "Player prediction stopped: {:?}",
            self.ticker.pending_authority_fault()
        );
        if self.ticker.physics_is_authorized()
            && let Some(position) = self.feet()
        {
            let authority = stream.authority();
            stream.retain_for_local_player(
                authority.actor_session_id(),
                authority.current_dimension(),
                authority.form_dimension_epoch(),
                position,
            );
        }
        self.physics
            .render_eye_position()
            .ok_or_else(|| anyhow::anyhow!("No authoritative player position"))
    }
}
