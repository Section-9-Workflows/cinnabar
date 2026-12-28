mod defense;
mod eating;
mod mining;
mod retaliation;
mod steps;
mod use_block;
use anyhow::{Result, ensure};
use chunk_pipeline::WorldStream;
use client_session::NetworkHandle;
use client_world::CommittedControlEvent;
use gameplay::movement::*;
use std::time::Duration;

/// Local movement spawn/respawn lifecycle phase owned by [`Movement`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RespawnPhase {
    None,
    Searching,
    JoinCompleting,
    RespawnCompleting,
}

pub struct Movement {
    pub ticker: MovementTicker,
    pub(super) physics: LocalPhysicsController,
    effects: LocalMovementEffectTimeline,
    speed: LocalMovementSpeedAuthority,
    locomotion: LocomotionState,
    equipment: held_equipment::HeldEquipmentSchedule,
    melee: gameplay::melee::MeleeRuntime,
    item_use: gameplay::item_use::ItemUseRuntime,
    eat_held: bool,
    eat_tick: Option<u64>,
    swings: gameplay::melee::SwingTracker,
    mining: gameplay::survival_mining::SurvivalMiningRuntime,
    pub(super) attack_after: Duration,
    /// Next time a held-back automatic swing may be logged.
    attack_block_logged: Duration,
    pub(super) attack_sounds: Vec<gameplay::melee::AttackSound>,
    assisted_target: Option<u64>,
    /// The defence has a mob in reach and a weapon for it.
    pub(super) fighting_armed: bool,
    hunt_target: Option<u64>,
    pub(super) retaliation: retaliation::Retaliation,
    respawn_search: bool,
    respawn_completion: bool,
    /// Whether the active respawn completion flow followed a local death rather
    /// than an ordinary living join handshake.
    respawn_from_death: bool,
    pub relocated: bool,
    pulse: steps::Pulse,
}

impl Movement {
    /// Current movement-layer spawn/respawn phase, distinguishing ordinary
    /// joins from respawns after a death.
    pub fn respawn_phase(&self) -> RespawnPhase {
        if self.respawn_search {
            RespawnPhase::Searching
        } else if self.respawn_completion {
            if self.respawn_from_death {
                RespawnPhase::RespawnCompleting
            } else {
                RespawnPhase::JoinCompleting
            }
        } else {
            RespawnPhase::None
        }
    }

    pub fn in_water(&self) -> bool {
        self.physics.in_water()
    }

    pub fn on_ground(&self) -> bool {
        self.physics.state().is_some_and(|s| s.on_ground)
    }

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
            item_use: Default::default(),
            eat_held: false,
            eat_tick: None,
            swings: Default::default(),
            mining: Default::default(),
            attack_after: Duration::ZERO,
            attack_block_logged: Duration::ZERO,
            attack_sounds: Vec::new(),
            assisted_target: None,
            fighting_armed: false,
            hunt_target: None,
            retaliation: Default::default(),
            respawn_search: false,
            respawn_completion: false,
            respawn_from_death: false,
            relocated: false,
            pulse: Default::default(),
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
        manual: bool,
        fleeing: bool,
        health: Option<f32>,
        gear: &mut super::gear::Gear,
        environment: &mut super::environment::Environment,
    ) -> Result<[f32; 3]> {
        self.relocated = false;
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
            environment.control(control.clone(), elapsed.as_secs_f64());
            let previous_position = self.physics.network_position();
            let teleport = matches!(control, CommittedControlEvent::MovePlayer { movement, .. } if movement.teleported)
                || matches!(control, CommittedControlEvent::LocalActorMove { movement, .. } if movement.teleported);
            match control {
                CommittedControlEvent::LocalDeath { .. } => {
                    self.respawn_from_death = true;
                    if !self.respawn_search {
                        self.ticker.begin_respawn_search(&mut self.physics);
                        self.locomotion.reset();
                    }
                    self.retaliation.clear();
                    self.item_use.cancel_for_respawn();
                    self.eat_held = false;
                    self.eat_tick = None;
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
                    let position = self.physics.network_position();
                    let displaced = previous_position.zip(position).is_some_and(|(a, b)| {
                        (0..3).map(|i| (a[i] - b[i]).powi(2)).sum::<f32>() > 64.
                    });
                    if teleport || displaced {
                        self.relocated = true;
                        self.retaliation.clear();
                        self.assisted_target = None;
                        gear.relocated(player);
                        tracing::info!(
                            ?previous_position,
                            ?position,
                            teleport,
                            "Automatic control reset after server relocation"
                        );
                    }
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
                    self.respawn_from_death = false;
                    tracing::info!("Respawn completion queued before movement");
                }
                Err(client_session::PacketSendError::Full(_)) => {}
                Err(error) => anyhow::bail!("Respawn completion: {error:?}"),
            }
        }
        let playing = playing && !self.respawn_search && !self.respawn_completion;
        let input = input.filter(|_| playing && !self.relocated);
        if let Some(input) = input {
            rotation[0] = (rotation[0] + input.look[1]).clamp(-90.0, 90.0);
            rotation[1] = wire_yaw(rotation[1] + input.look[0]);
        }
        let travel_yaw = rotation[1];
        let automatic = !manual || gear.enabled;
        self.retaliation.update(
            stream,
            &world,
            self.physics.render_eye_position().unwrap_or([0.; 3]),
            health,
            elapsed,
            playing,
            gear.last_resort_poison(elapsed),
        );
        self.hunt_target = (automatic
            && playing
            && (!fleeing || gear.hunting_active())
            && gear.enabled)
            .then_some(gear.hunt_target)
            .flatten();
        let weapon = Self::weapon_slot(stream, player);
        let defending = automatic && gear.active_decision.as_ref().is_some_and(|a| a.choice == "fight");
        let assist = ((self.retaliation.enabled || defending) && playing && input.is_some() && !gear.sleeping())
            .then(|| self.nearby_threat(stream, &world, player, elapsed, defending))
            .flatten()
            .filter(|(id, _)| {
                if Some(*id) == self.hunt_target || !(automatic && fleeing) || weapon.is_some() {
                    return true;
                }
                // Even when unarmed and fleeing, shove back a non-creeper attacker blocking us up close.
                stream.authority().actor(*id).is_some_and(|actor| {
                    let creeper = matches!(
                        &actor.kind,
                        protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref() == "minecraft:creeper"
                    );
                    let eye = self.physics.render_eye_position().unwrap_or([0.; 3]);
                    let dist = (actor.position[0] - eye[0])
                        .hypot(actor.position[2] - eye[2])
                        .hypot(actor.position[1] - eye[1]);
                    !creeper && dist <= 2.6
                })
            });
        self.fighting_armed = assist.is_some() && weapon.is_some();
        if self.assisted_target != assist.map(|(id, _)| id) {
            self.assisted_target = assist.map(|(id, _)| id);
            tracing::info!(target = ?self.assisted_target, "Automatic melee defense target");
        }
        if let Some((_, aim)) = assist {
            // A recent attacker takes aim priority; movement stays under the player's control.
            let retaliating = self
                .assisted_target
                .and_then(|id| stream.authority().actor(id))
                .is_some_and(|a| self.retaliation.permits(a, elapsed));
            if retaliating || automatic || input.is_some_and(|input| input.look == [0.; 2]) {
                let turn = (if retaliating {
                    720.
                } else if automatic {
                    540.
                } else {
                    180.
                }) * delta.as_secs_f32().min(0.15);
                rotation[0] += (aim[0] - rotation[0]).clamp(-turn, turn);
                rotation[1] = wire_yaw(
                    rotation[1]
                        + ((aim[1] - rotation[1] + 180.).rem_euclid(360.) - 180.)
                            .clamp(-turn, turn),
                );
            }
            let mode = player.facts.player_game_mode();
            if let Some(slot) = weapon
                && player.inventory.selected_hotbar_slot(mode) != Some(slot)
            {
                player.inventory.queue_local_hotbar_selection(slot, mode);
            }
        }
        let manual_press = input
            .filter(|_| manual)
            .filter(|_| assist.is_none())
            .map(|input| input.attack);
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
            let mut movement = input.map_or([0.0; 2], |i| i.movement);
            let mut buttons = input.map_or(Default::default(), |i| i.buttons);
            if automatic && assist.is_some() {
                // Keep the escape route when defense turns the camera toward an attacker.
                let (sin, cos) = (travel_yaw - yaw).to_radians().sin_cos();
                movement = [
                    movement[0] * cos + movement[1] * sin,
                    -movement[0] * sin + movement[1] * cos,
                ];
                buttons = semantic_input::MovementButtons {
                    right: movement[0] > 0.1,
                    left: movement[0] < -0.1,
                    forward: movement[1] > 0.1,
                    backward: movement[1] < -0.1,
                };
            }
            if automatic && input.is_some() {
                movement = self.pulse.press(movement, self.ticker.completed_tick());
                let turned = (yaw + movement[0].atan2(movement[1]).to_degrees()).to_radians();
                if movement != [0.; 2]
                    && !input.is_some_and(|i| i.jump.held)
                    && !input.is_some_and(|i| i.sneak.held)
                    && !gear.stepping_off()
                    && self.feet().is_some_and(|feet| {
                        let heading = [-turned.sin(), turned.cos()];
                        steps::hole_ahead(&world, stream, collisions, feet, heading)
                    })
                {
                    movement = [0.; 2];
                }
                if movement == [0.; 2] {
                    buttons = Default::default();
                }
            }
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
                    movement_buttons: buttons,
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
                    item_use_modifier: self.item_use.movement_modifier(),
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
        self.melee_frame(
            stream,
            &world,
            collisions,
            player,
            network,
            assist.map(|(id, _)| id),
            manual_press,
            (gear.enabled && gear.mine_exact)
                .then_some(gear.mine)
                .flatten(),
            elapsed,
        );
        self.eat_frame(
            stream,
            player,
            network,
            playing
                && input.is_some()
                && assist.is_none()
                && gear.enabled
                && !gear.sleeping()
                && gear.eating,
            elapsed,
        );
        if gear.wake_intent {
            match network.send_inventory_packets(vec![protocol::stop_sleeping_packet(
                stream.local_player_runtime_id(),
            )]) {
                Ok(()) => gear.wake_intent = false,
                Err(protocol::BatchSendError::Full) => {}
                Err(error) => anyhow::bail!("Stop-sleeping request: {error:?}"),
            }
        }
        if playing
            && assist.is_none()
            && !self.item_use.is_using()
            && let Some((target, placement)) = gear.use_block
        {
            if placement
                && gear.repair.as_ref().is_some_and(|job| job.shell)
                && !self
                    .feet()
                    .is_some_and(|feet| gear.shell_click_ray_ok(stream, collisions, feet))
            {
                gear.use_block = None;
                gear.use_face = None;
                gear.log_shell_cell_result(
                    target,
                    "ray_blocked",
                    serde_json::json!({"send_check": true}),
                    self.feet().unwrap_or_default(),
                    elapsed,
                );
            } else if self.gear_use(
                stream,
                &world,
                player,
                collisions,
                network,
                Some(target),
                placement,
                gear.use_face.unwrap_or(1),
            )? {
                gear.used(target, placement, stream.current_dimension(), elapsed);
                if placement {
                    let shell = gear.repair.as_ref().is_some_and(|job| job.shell);
                    if let Some(job) = gear.repair.as_mut() {
                        job.placement_sent = true;
                    }
                    if shell {
                        gear.shell_repair_sent = true;
                    }
                }
            }
        }
        if playing && manual && assist.is_none() && input.is_some_and(|i| i.interact) {
            self.gear_use(stream, &world, player, collisions, network, None, false, 1)?;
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
