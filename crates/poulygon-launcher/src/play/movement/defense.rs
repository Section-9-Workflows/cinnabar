//! Manual and observer melee share the authoritative inventory and hit admission.
use gameplay::melee::*;
use std::time::Duration;


fn log_fill_stage(
    stream: &chunk_pipeline::WorldStream,
    collisions: &gameplay::movement::PhysicsCollisionRegistries,
    cell: [i32; 3],
    stage: &str,
    reason: &str,
) {
    let block = crate::play::gear::terrain::identifier(stream, collisions, cell)
        .unwrap_or("unknown");
    let constructed = crate::play::gear::terrain::is_constructed(block);
    tracing::info!(
        cell = ?cell, block, constructed, stage, reason,
        "Pocket fill break stage"
    );
}

impl super::Movement {
    pub fn weapon_slot(
        stream: &chunk_pipeline::WorldStream,
        player: &player_state::PlayerState,
    ) -> Option<u8> {
        let mode = player.facts.player_game_mode();
        let selected = player.inventory.selected_hotbar_slot(mode);
        (0..protocol::HOTBAR_SLOT_COUNT)
            .filter_map(|slot| {
                let name = player
                    .inventory
                    .presented_hotbar_stack(slot, mode)
                    .and_then(|stack| stream.authority().canonical_item_stack(stack))?
                    .identifier?;
                if !name.starts_with("minecraft:") {
                    return None;
                }
                let material = if name.starts_with("minecraft:netherite_") {
                    0
                } else if name.starts_with("minecraft:diamond_") {
                    1
                } else if name.starts_with("minecraft:iron_") {
                    2
                } else if name.starts_with("minecraft:stone_") {
                    3
                } else {
                    4
                };
                let rank = if name.ends_with("_sword") {
                    material
                } else if name.ends_with("_axe") {
                    1 + material
                } else {
                    return None;
                };
                Some(((rank, selected != Some(slot)), slot))
            })
            .min_by_key(|(rank, _)| *rank)
            .map(|(_, slot)| slot)
    }

    pub fn defense_label(&self, stream: &chunk_pipeline::WorldStream) -> String {
        self.assisted_target
            .and_then(|id| stream.authority().actor(id))
            .map(|a| {
                let name = match &a.kind {
                    protocol::ActorKind::Player { username, .. } => username.as_ref(),
                    protocol::ActorKind::Entity { identifier } => {
                        identifier.strip_prefix("minecraft:").unwrap_or(identifier)
                    }
                };
                format!(
                    "{} {}",
                    if self.hunt_target == Some(a.runtime_id) {
                        "Hunting"
                    } else {
                        "Defending against"
                    },
                    crate::app::terminal(name)
                )
            })
            .unwrap_or_else(|| "Watching for attacks".into())
    }

    pub fn swing_progress(&mut self) -> f32 {
        self.swings
            .published_progress(self.ticker.completed_tick())
            .bedrock_progress(1.)
    }

    /// Bedrock swing progress while a swing is running on its real
    /// swing ticks, for the observer feed. Idle reads as no action.
    pub fn attack_progress(&mut self) -> Option<f32> {
        let progress = self.swing_progress();
        self.swings
            .swinging()
            .then(|| progress.clamp(0., 1.))
    }

    pub(super) fn melee_frame(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut player_state::PlayerState,
        network: &client_session::NetworkHandle<()>,
        target: Option<u64>,
        manual: Option<semantic_input::ActionPhase>,
        exact_block: Option<[i32; 3]>,
        now: Duration,
    ) {
        use gameplay::survival_mining::{BlockBreakingAuthority, DestroyInput};
        let identity = self.ticker.interaction_authority_identity();
        self.melee.synchronize(identity);
        self.mining.synchronize(identity);
        self.melee.defer(now.as_millis() as u64);
        if let Some(input) = manual {
            self.melee.observe_input(input.pressed, input.held);
        }
        let context = self.attack_context(stream, world, player, target, manual, now);
        if let Some(cell) = exact_block {
            match &context {
                Ok(_) => log_fill_stage(stream, collisions, cell, "attack_context", "accepted"),
                Err(reason) => log_fill_stage(stream, collisions, cell, "attack_context", reason),
            }
        }
        if manual.is_none()
            && let Some(target) = target
            && now >= self.attack_after
            && now >= self.attack_block_logged
            && let Err(reason) = &context
        {
            self.attack_block_logged = now + Duration::from_secs(1);
            let mode = player.facts.player_game_mode();
            tracing::info!(
                target,
                reason,
                selected = ?player.inventory.selected_hotbar_slot(mode),
                pending = ?player.inventory.pending_hotbar_selection(),
                weapon = ?Self::weapon_slot(stream, player),
                "Automatic swing held back"
            );
        }
        let Ok((crosshair, origin, direction, selection, timing)) = context else {
            self.melee.cancel();
            self.mining
                .step_ticks(
                    &mut self.ticker,
                    DestroyInput::Released,
                    BlockBreakingAuthority::from_negotiation(
                        player
                            .facts
                            .server_authoritative_block_breaking()
                            .unwrap_or(true),
                    ),
                    |_| {},
                    |_, _| None,
                    |_| {},
                )
                .settle_inventory(player.inventory.ledger_mut());
            return;
        };
        let completed = self.ticker.completed_tick();
        self.swings.sync_ticks_for_item(
            identity,
            completed,
            &self.effects,
            timing.as_ref().and_then(|t| t.swing_duration_ticks),
        );
        if manual.is_none() && !self.melee.press_pending() {
            self.melee.observe_input(true, false);
        }
        let millis = now.as_millis() as u64;
        let sample = self.melee.between_ticks_press(&self.ticker).or_else(|| {
            self.melee.press_sample(
                crosshair,
                &self.ticker,
                self.effects.recent_tick_count(),
                millis,
            )
        });
        let effects = &self.effects;
        let duration = |tick| {
            timing
                .as_ref()
                .and_then(|t| t.swing_duration_ticks)
                .map_or_else(
                    || swing_duration(effects.mining_tick(tick, completed).0),
                    |ticks| ticks.min(i32::MAX as u32).max(1) as i32,
                )
        };
        let actor = match crosshair {
            Crosshair::Actor(hit) => stream.authority().actor(hit.runtime_id),
            _ => None,
        };
        let mining_target = if manual.is_some() && matches!(crosshair, Crosshair::Block) {
            let destroyed = self.destroy_target(stream, world, player, origin, direction, selection.clone());
            if let Some(cell) = exact_block {
                match destroyed.as_ref() {
                    Some(t) if t.position == cell => {
                        log_fill_stage(stream, collisions, cell, "destroy_target", "matches_chosen_cell");
                    }
                    Some(t) => {
                        let actual_block = crate::play::gear::terrain::identifier(stream, collisions, t.position)
                            .unwrap_or("unknown");
                        let natural_fill = matches!(
                            actual_block,
                            "minecraft:dirt"
                                | "minecraft:grass_block"
                                | "minecraft:stone"
                                | "minecraft:cobblestone"
                                | "minecraft:gravel"
                                | "minecraft:sand"
                        );
                        if natural_fill {
                            log_fill_stage(stream, collisions, t.position, "destroy_target", "retargeted_to_aim_cell");
                            tracing::info!(chosen = ?cell, actual = ?t.position, block = actual_block, "Pocket fill break retargeted to the aim cell");
                        } else {
                            log_fill_stage(stream, collisions, cell, "destroy_target", "aim_hits_other_cell");
                            tracing::info!(chosen = ?cell, actual = ?t.position, "Pocket fill aim hit another cell");
                        }
                    }
                    None => log_fill_stage(stream, collisions, cell, "destroy_target", "none"),
                }
            }
            destroyed.filter(|target| {
                exact_block.is_none_or(|position| {
                    target.position == position
                        || matches!(
                            crate::play::gear::terrain::identifier(stream, collisions, target.position),
                            Some(
                                "minecraft:dirt"
                                    | "minecraft:grass_block"
                                    | "minecraft:stone"
                                    | "minecraft:cobblestone"
                                    | "minecraft:gravel"
                                    | "minecraft:sand"
                            )
                        )
                })
            })
        } else {
            if let Some(cell) = exact_block {
                log_fill_stage(stream, collisions, cell, "crosshair", "not_block");
            }
            None
        };
        if manual.is_some_and(|input| input.pressed) {
            tracing::info!(?crosshair, block = ?mining_target.as_ref().map(|t| (t.position, t.runtime_id)),
                name = ?mining_target.as_ref().and_then(|t| collisions.block_identifier(stream.network_id_mode(), t.runtime_id)),
                authority = ?player.facts.server_authoritative_block_breaking(), "Attack input");
        }
        let sampled = sample.is_some();
        let attack = sample.map(|sample| {
            (
                crosshair,
                PressContext {
                    tick: sample.tick,
                    player_position: sample.position,
                    input_mode: protocol::PlayerInputMode::Mouse,
                    local_runtime_id: stream.local_player_runtime_id(),
                    selection: Some(selection),
                    swing_duration: duration(sample.tick),
                    now_millis: millis,
                    item_attack: timing.as_ref().filter(|t| t.piercing_weapon).map(|t| {
                        ItemAttackPress {
                            direction,
                            cooldown: t.attack_cooldown.clone(),
                        }
                    }),
                    refused_destroy: None,
                    actor_life: actor.map(|a| a.life().life),
                },
            )
        });
        let admitted = admit_attack_frame(
            &mut self.melee,
            &mut self.mining,
            &mut self.swings,
            &mut self.ticker,
            AttackFrame {
                attack,
                mining_target: mining_target.as_ref(),
                attack_held: manual.is_some_and(|input| input.held),
                allow_mining_start: mining_target.is_some(),
                authority: BlockBreakingAuthority::from_negotiation(
                    player
                        .facts
                        .server_authoritative_block_breaking()
                        .unwrap_or(true),
                ),
                now_millis: millis,
                local_runtime_id: stream.local_player_runtime_id(),
            },
            AttackEffects {
                send: |packets| network.send_inventory_packets(packets),
                swing_duration: duration,
                request_id: |slot, damage| {
                    player
                        .inventory
                        .ledger_mut()
                        .begin_mining_request(slot, damage)
                },
                // Keep collision and rendering authoritative until the server publishes the break.
                predict_break: |position| {
                    let block =
                        crate::play::gear::terrain::identifier(stream, collisions, position)
                            .unwrap_or("unknown");
                    let placed = crate::play::gear::terrain::is_constructed(block);
                    tracing::info!(
                        ?position,
                        block,
                        placed,
                        "Block break sent; awaiting server terrain"
                    )
                },
            },
        );
        if let Some(cell) = exact_block {
            log_fill_stage(stream, collisions, cell, "dig_packet", "admitted_frame");
        }
        admitted
            .mining
            .settle_inventory(player.inventory.ledger_mut());
        if manual.is_none() && admitted.actor_attack.is_none() && now >= self.attack_block_logged {
            self.attack_block_logged = now + Duration::from_secs(1);
            tracing::info!(
                ?target,
                ?crosshair,
                sampled,
                press_pending = self.melee.press_pending(),
                pending_ticks = self.ticker.pending_count(),
                "Automatic swing not admitted"
            );
        }
        if let Some(tick) = admitted.rotation_tick {
            let pitch = (-direction[1])
                .atan2(direction[0].hypot(direction[2]))
                .to_degrees();
            let yaw = (-direction[0]).atan2(direction[2]).to_degrees();
            self.ticker.override_action_rotation(tick, pitch, yaw);
        }
        if admitted.actor_attack.is_some() {
            let state = self.physics.state();
            let attacker = AttackerState {
                effects: self.effects.melee_effects(),
                fall_distance: state.map_or(0., |state| state.fall_distance()),
                on_ground: state.is_none_or(|state| state.on_ground),
                on_climbable: state.is_some_and(|state| state.on_climbable_block()),
                in_water: self.physics.in_water(),
                riding: self.physics.mode() == sim::MovementMode::Riding,
            };
            let target_is_mob = actor.is_none_or(|a| match a.kind {
                protocol::ActorKind::Player { .. } => true,
                protocol::ActorKind::Entity { .. } => is_mob(&a.entity_fact),
            });
            self.attack_sounds
                .push(attack_sound(attacker, target_is_mob));
            self.attack_after = now + Duration::from_millis(450);
            tracing::info!(target = ?actor.map(|a| a.runtime_id), manual = manual.is_some(),
                "Melee admitted; damage remains server-authoritative");
        }
    }

    fn attack_context(
        &self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        player: &player_state::PlayerState,
        target: Option<u64>,
        manual: Option<semantic_input::ActionPhase>,
        now: Duration,
    ) -> Result<
        (
            Crosshair,
            [f32; 3],
            [f32; 3],
            gameplay::mining::FrozenMiningSelection,
            Option<protocol::ItemAttackTiming>,
        ),
        &'static str,
    > {
        if manual.is_none() && (target.is_none() || now < self.attack_after) {
            return Err("no_target_or_cooldown");
        }
        press_admission(
            true,
            player.facts.player_game_mode(),
            self.physics.live_using_item(),
        )?;
        let selection = gameplay::mining::hand_interaction_selection(player)
            .ok_or("hotbar_selection_pending")?;
        let (_, origin, direction) = self
            .physics
            .aim_poses_after(None, self.ticker.completed_tick())
            .next()
            .ok_or("no_aim_pose")?;
        let caps = player
            .facts
            .game_mode_capabilities()
            .ok_or("no_game_mode")?;
        let reach = gameplay::mining::survival_reach(protocol::PlayerInputMode::Mouse);
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        let block = world
            .block_interaction_ray_current(vector(origin), vector(direction), reach)
            .map_err(|_| "ray_failed")?;
        let authority = stream.authority();
        let hit = pick_actor_by(
            authority.remote_actors(),
            |a| authority.pick_hit_boxes(a),
            Some(authority.local_player_unique_id()),
            origin,
            direction,
            caps.attack_reach,
        );
        let crosshair = classify_block_hit(hit, origin, block.as_ref(), reach);
        let actor = match crosshair {
            Crosshair::Actor(hit) => authority.actor(hit.runtime_id),
            _ => None,
        };
        if manual.is_none() && actor.is_some_and(crate::play::gear::survival::ignited) {
            return Err("creeper_fuse");
        }
        if actor.is_some_and(|a| {
            (a.is_owned_or_tamed() || matches!(a.kind, protocol::ActorKind::Player { .. }))
                && !self.retaliation.permits(a, now)
        }) {
            return Err("protected_actor");
        }
        if manual.is_none()
            && !actor.is_some_and(|a| {
                Some(a.runtime_id) == target
                    && (super::super::observer::hostile(a)
                        || self.retaliation.permits(a, now)
                        || (self.hunt_target == Some(a.runtime_id)
                            && super::super::gear::health::prey(a)))
            })
        {
            return Err(match crosshair {
                Crosshair::Actor(_) => "crosshair_on_other_actor",
                Crosshair::Block => "crosshair_on_block",
                _ => "crosshair_misses",
            });
        }
        let timing = player
            .selected_backing_stack()
            .and_then(|stack| authority.canonical_item_stack(stack))
            .and_then(|item| {
                item.identifier
                    .and_then(|id| authority.item_attack_timing(&id).cloned())
            });
        Ok((crosshair, origin, direction, selection, timing))
    }
}

impl super::Movement {
    pub(super) fn nearby_threat(
        &self,
        stream: &chunk_pipeline::WorldStream,
        world: &sim::PaletteWorld<'_>,
        player: &player_state::PlayerState,
        now: Duration,
        defending: bool,
    ) -> Option<(u64, [f32; 2])> {
        let (_, origin, _) = self
            .physics
            .aim_poses_after(None, self.ticker.completed_tick())
            .next()?;
        let authority = stream.authority();
        let reach = player.facts.game_mode_capabilities().map_or(
            client_world::game_mode_capabilities::SURVIVAL_ATTACK_REACH,
            |caps| caps.attack_reach,
        );
        let vector = |p: [f32; 3]| sim::Vec3::new(p[0].into(), p[1].into(), p[2].into());
        authority
            .remote_actors()
            .filter(|actor| {
                !crate::play::gear::survival::ignited(actor)
                    && !matches!(
                        &actor.kind, protocol::ActorKind::Entity { identifier }
                            if identifier.as_ref() == "minecraft:creeper"
                    )
            })
            .filter(|actor| {
                super::super::observer::hostile(actor)
                    || self.retaliation.permits(actor, now)
                    || (self.hunt_target == Some(actor.runtime_id)
                        && super::super::gear::health::prey(actor))
            })
            .filter_map(|actor| {
                let (min, max) = actor.bounding_box()?;
                let aim: [f32; 3] = std::array::from_fn(|i| (min[i] + max[i]) * 0.5 - origin[i]);
                let distance = aim.iter().map(|v| v * v).sum::<f32>().sqrt();
                if !distance.is_finite() || distance <= 0.01 || f64::from(distance) > reach {
                    return None;
                }
                let direction = aim.map(|v| v / distance);
                let block = world
                    .block_interaction_ray_current(vector(origin), vector(direction), reach)
                    .ok()?;
                let hit = pick_actor_by(
                    authority.remote_actors(),
                    |a| authority.pick_hit_boxes(a),
                    Some(authority.local_player_unique_id()),
                    origin,
                    direction,
                    reach,
                );
                let Crosshair::Actor(hit) = classify_block_hit(hit, origin, block.as_ref(), reach)
                else {
                    return None;
                };
                if hit.runtime_id != actor.runtime_id {
                    return None;
                }
                Some((
                    distance,
                    actor.runtime_id,
                    [
                        (-direction[1])
                            .atan2(direction[0].hypot(direction[2]))
                            .to_degrees(),
                        (-direction[0]).atan2(direction[2]).to_degrees(),
                    ],
                ))
            })
            .min_by(|a, b| {
                if defending {
                    return a.0.total_cmp(&b.0);
                }
                let priority = |id| {
                    authority
                        .actor(id)
                        .is_some_and(|a| self.retaliation.permits(a, now))
                };
                priority(b.1)
                    .cmp(&priority(a.1))
                    .then((self.hunt_target == Some(a.1)).cmp(&(self.hunt_target == Some(b.1))))
                    .then(
                        (self.assisted_target == Some(b.1))
                            .cmp(&(self.assisted_target == Some(a.1))),
                    )
                    .then(a.0.total_cmp(&b.0))
            })
            .map(|(_, id, aim)| (id, aim))
    }
}
