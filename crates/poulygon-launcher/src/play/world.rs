mod input;
mod timing;
use super::resources::Resources;
use anyhow::{Context, Result, bail};
use chunk_pipeline::WorldStream;
use client_session::{NetworkControlEvent, NetworkHandle, WorldIngress};
use client_ui::ui_runtime::UiRuntime;
use player_state::PlayerState;
use poulygon::{geometry::Frame, platform::Display};
use poulygon_render::{Palette, TerrainScene};
use render_api::{PublicationAllowance, PublicationServiceConfig};
use std::{
    collections::VecDeque,
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use web_time::Instant;

pub fn run(
    core: &mut crate::core::Core,
    network: &mut NetworkHandle<()>,
    mut resources: Resources,
    stopped: &AtomicBool,
    observe: bool,
    progress: super::progress::Progress,
    storage: Arc<crate::storage::StorageManager>,
) -> Result<()> {
    // Headless runs (cluster) have no display, input devices or audio output;
    // presentation is skipped and the same session, physics and decision code
    // runs without it. Desktop and irix behaviour is unchanged without the flag.
    let headless = std::env::var_os("POULYGON_HEADLESS").is_some_and(|value| value == "1");
    let mut audio = if headless {
        if std::env::var_os("POULYGON_OBSERVER_AUDIO_PATH").is_some() {
            match super::audio::Audio::open(&resources) {
                Ok(audio) => Some(audio),
                Err(error) => { eprintln!("Observer effects unavailable: {error}"); None }
            }
        } else { None }
    } else {
        Some(super::audio::Audio::open(&resources)?)
    };
    let mut skin_report = None;
    let mut timings = timing::Timings::new();
    let language = Arc::new(resources.carriers.language);
    let actors = Arc::new(resources.carriers.actors);
    let started = Instant::now();
    let mut game: Option<Game> = None;
    let mut progress = Some(progress);
    let mut pending = VecDeque::new();
    let mut sequence = 0;
    let mut previous = started;
    let mut report = started;
    let mut omitted_effects = [0_u64; 4];
    while !stopped.load(Ordering::Acquire) && !storage.stop_requested() {
        timings.begin();
        core.check_running()?;
        let now = Instant::now();
        let delta = now.duration_since(previous);
        previous = now;
        for control in client_runtime::ingress::drain_network_controls(
            network.control_events_mut(),
            client_runtime::ingress::NETWORK_CONTROL_BUDGET_PER_FRAME,
        ) {
            match control {
                NetworkControlEvent::Bootstrap {
                    world,
                    custom_blocks,
                    player_rotation,
                    environment,
                    rewind_history_size,
                    base_game_version,
                    inventory,
                    item_registry,
                    player_game_mode,
                    world_default_game_mode,
                    player_game_mode_uses_world_default,
                    server_authoritative_block_breaking,
                    overworld_range,
                    hardcore,
                    hud_rules,
                    death_rules,
                    crafting_rules,
                    level_name,
                    identity,
                    ..
                } => {
                    if game.is_some() {
                        bail!("A second bootstrap arrived in the same session");
                    }
                    let registration = resources
                        .collisions
                        .begin_session_blocks(&custom_blocks, world.block_network_ids_are_hashes);
                    anyhow::ensure!(
                        registration.supported,
                        "The server's block palette is unsupported"
                    );
                    let mut stream = WorldStream::new_with_asset_sets(
                        world,
                        Arc::clone(&resources.carriers.world),
                        Arc::new(resources.carriers.entities.clone()),
                        world.player_position,
                        None,
                    );
                    stream.set_start_game_overworld_range(overworld_range);
                    stream.set_world_default_game_mode(world_default_game_mode);
                    stream.set_local_game_mode_follows_default(player_game_mode_uses_world_default);
                    stream.set_sequential_id_remap(registration.remap);
                    if let Some(ids) = registration.custom_ids {
                        stream.set_custom_block_ids(ids);
                    }
                    stream.set_startup_priority(true);
                    stream.set_display_interval(Duration::from_millis(33));
                    let allowance = PublicationAllowance::new(PublicationServiceConfig::DEFAULT);
                    stream.set_publication_allowance(allowance.clone());
                    let mut player = PlayerState::new(1);
                    let mut ui = UiRuntime::new(1);
                    ui.publish_local_runtime_id(&mut player, 1, world.local_player_runtime_id)
                        .map_err(|e| anyhow::anyhow!("Local inventory identity: {e:?}"))?;
                    ui.set_chat_identity(identity.display_name.into(), identity.xuid.into());
                    ui.set_lang_catalog(Arc::clone(&language));
                    ui.set_hardcore(hardcore);
                    ui.apply_hud_rules(hud_rules);
                    ui.apply_death_rules(death_rules);
                    player.facts.publish_bootstrap_game_modes(
                        player_game_mode,
                        world_default_game_mode
                            .hud_mode()
                            .unwrap_or(protocol::PlayerGameMode::Unknown),
                        player_game_mode_uses_world_default,
                    );
                    player.facts.install_block_breaking_mode(
                        1,
                        server_authoritative_block_breaking,
                        true,
                    );
                    player.facts.bind_local_abilities(
                        1,
                        stream.biome_tint_identity().stream(),
                        world.local_player_unique_id,
                        true,
                    );
                    anyhow::ensure!(
                        client_runtime::inventory::publish_bootstrap_inventory(
                            &mut player,
                            &mut ui,
                            item_registry.clone(),
                            inventory
                        ),
                        "Invalid inventory bootstrap"
                    );
                    if let Some(items) = item_registry {
                        anyhow::ensure!(stream.seed_item_registry(items), "Invalid item registry");
                    }
                    player
                        .inventory
                        .publish_crafting_rules_bootstrap(crafting_rules);
                    let scene = TerrainScene::new(
                        world.dimension,
                        Palette::from_assets(Arc::clone(&resources.carriers.world))?,
                        true,
                        192 * 1024 * 1024,
                    );
                    writeln!(
                        std::io::stderr(),
                        "World login accepted: {}. Loading terrain...",
                        crate::app::terminal(&level_name)
                    )?;
                    let mut gear = super::gear::Gear::default();
                    if observe && std::env::var("POULYGON_SURVIVAL").as_deref() == Ok("1") {
                        gear.toggle(&mut player);
                    }
                    let progress = progress
                        .take()
                        .context("Progress already assigned to a world")?;
                    progress.restore(&mut gear);
                    let mut observer = super::observer::Observer::new(observe);
                    progress.restore_routes(&mut observer);
                    game = Some(Game {
                        resume_survival: gear.enabled,
                        progress,
                        stream,
                        allowance,
                        player,
                        ui,
                        scene,
                        environment: super::environment::Environment::new(
                            environment,
                            started.elapsed().as_secs_f64(),
                        ),
                        position: world.player_position,
                        waypoint: resources.waypoint.take(),
                        rotation: player_rotation,
                        display: None,
                        frame: None,
                        input: if headless {
                            Some(super::input::Input::headless())
                        } else {
                            None
                        },
                        headless,
                        observer,
                        gear,
                        manders: super::manders::MandersLink::from_env(Arc::clone(&storage)),
                        last_alive_inventory: std::collections::BTreeMap::new(),
                        last_skill_outcome: None,
                        keyframer: super::keyframe::Keyframer::default(),
                        voxel_view: Default::default(),
                        observer_world: Default::default(),
                        storage: Arc::clone(&storage),
                        keep_inventory_settled: false,
                        players: super::players::Players::new(Arc::clone(&actors)),
                        player_log: Default::default(),
                        chat: super::home_claim::ChatCapture::default(),
                        last_attack_damage: None,
                        reflex_receipt: None,
                        survival_offers: Default::default(),
                        props: Default::default(),
                        hand_palette: super::held::HandPalette::from_skin(&resources.skin),
                        life: Default::default(),
                        playing: false,
                        frames_presented: 0,
                        reported_frames: 0,
                        last_render: None,
                        overlay: super::overlay::Overlay::new(
                            resources
                                .carriers
                                .font
                                .clone()
                                .context("The native HUD needs the installed font carrier")?,
                        )?,
                        text_bytes: Vec::new(),
                        escape_sequence: 0,
                        text_error: String::new(),
                        movement: super::movement::Movement::new(
                            network,
                            world.player_position,
                            rewind_history_size,
                            base_game_version,
                            resources.collisions.is_complete(),
                            world.dimension,
                        )?,
                    });
                }
                NetworkControlEvent::SubChunkRequestSent { receipt, sent_at } => {
                    if let Some(game) = &mut game {
                        game.stream
                            .acknowledge_sub_chunk_request_sent(&receipt, sent_at);
                    }
                }
                NetworkControlEvent::Failed { message, .. } => {
                    bail!("Game connection failed: {}", crate::app::terminal(&message))
                }
                NetworkControlEvent::Transferred { target, .. } => bail!(
                    "The server transferred this session to {}:{}; reconnect there",
                    crate::app::terminal(&target.host),
                    target.port
                ),
                NetworkControlEvent::Stopped { .. } => bail!("The game connection closed"),
                NetworkControlEvent::BlobCacheTelemetry { .. } => {}
                NetworkControlEvent::PhysicsPacketSent { identity } => {
                    if let Some(game) = &mut game {
                        game.movement.ticker.acknowledge_physics_send(identity);
                    }
                }
                NetworkControlEvent::PhysicsPacketCancelled {
                    identity,
                    definitely_unsent,
                } => {
                    if let Some(game) = &mut game {
                        game.movement
                            .ticker
                            .resolve_cancelled_physics_send(identity, definitely_unsent);
                    }
                }
                NetworkControlEvent::ChatPacketSent { session, sequence } => {
                    if let Some(game) = &mut game {
                        game.ui.acknowledge_chat_send(session, sequence);
                    }
                }
                NetworkControlEvent::ChatPacketSendFailed {
                    session,
                    sequence,
                    message,
                } => {
                    if let Some(game) = &mut game {
                        game.ui.fail_chat_send(session, sequence);
                    }
                    tracing::warn!(%message, "Chat was not delivered");
                }
            }
        }
        if let Some(game) = &mut game {
            sequence += 1;
            game.stream.begin_frame_work();
            game.allowance.begin_frame(sequence, 8, 1024 * 1024, 32, 16);
            let mut ingress = client_runtime::ingress::WorldIngressDrain::new(
                now + client_runtime::ingress::WORLD_INGRESS_DRAIN_BUDGET,
            );
            while let Some(event) = ingress.next(
                network.world_events_mut(),
                &mut pending,
                Some(&mut game.stream),
                Instant::now,
            )? {
                game.ingress(network, event)?;
            }
            timings.mark("ingress");
            game.stream.poll(game.position, 2);
            game.stream.service_urgent_work();
            if let Some(error) = game.stream.take_fatal_error() {
                return Err(error.into());
            }
            super::ui::apply(
                &mut game.stream,
                &mut game.player,
                &mut game.ui,
                started.elapsed().as_millis() as u64,
            )
            .map_err(|e| anyhow::anyhow!("UI admission: {e:?}"))?;
            let chat_epoch = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.);
            let chat_feet = game.movement.feet().unwrap_or(game.position);
            let chat_sites = game.progress.map_sites();
            let chat_home = game.gear.home_center().or_else(|| {
                let pos = chat_sites["home"]["position"].as_array()?;
                Some([
                    pos.first()?.as_f64()? as f32,
                    pos.get(1)?.as_f64()? as f32,
                    pos.get(2)?.as_f64()? as f32,
                ])
            });
            let chat_speakers: Vec<(String, [f32; 3])> = game
                .stream
                .authority()
                .remote_actors()
                .filter_map(|actor| match &actor.kind {
                    protocol::ActorKind::Player { username, .. } => {
                        Some((username.to_string(), actor.position))
                    }
                    _ => None,
                })
                .collect();
            let chat_known: Vec<String> = game
                .stream
                .authority()
                .player_list_usernames()
                .into_iter()
                .map(|name| name.to_string())
                .collect();
            let context = super::home_claim::SpeakerContext {
                local_name: game.ui.chat_source_name(),
                feet: chat_feet,
                home: chat_home,
                at_home: game.gear.at_home(chat_feet),
                speakers: &chat_speakers,
                known_names: &chat_known,
            };
            let new_chat = game.chat.capture(
                &game.ui,
                &context,
                started.elapsed(),
                chat_epoch,
            );
            if !new_chat.is_empty() {
                game.gear.events.extend(new_chat.clone());
            }
            // The brain owns the live-reply switch and its rate limits. Only
            // an accepted chat_reply frame may queue a public chat line.
            for (reply_id, text) in super::chat_reply::drain_link_replies() {
                if let Err(err) =
                    game.ui.queue_chat_message(&text, started.elapsed().as_millis() as u64)
                {
                    tracing::warn!(%reply_id, ?err, "Owner-gated chat reply not queued");
                    continue;
                }
                game.gear.events.push(serde_json::json!({
                    "kind": "chat_sent",
                    "reply_id": reply_id,
                    "text": text,
                    "at": super::chat_reply::utc_seconds(),
                }));
            }
            // Ownership claims from chat and from a player attack share one
            // give-up-home path. Persist the revocation before adopting again.
            if let Some(damage) = game.movement.retaliation.last_damage() {
                let stamp = damage.at.as_secs();
                if game.last_attack_damage != Some(stamp) {
                    game.last_attack_damage = Some(stamp);
                    if let Some(name) = damage.source.clone() {
                        let player = !name.starts_with("minecraft:")
                            && game.stream.authority().player_list_usernames().iter().any(|n| n.as_ref() == name.as_str());
                        if player && game.gear.at_home(game.movement.feet().unwrap_or(game.position)) {
                            game.gear.pending_home_claims.push(super::home_claim::HomeClaim {
                                sender: name,
                                at: chat_epoch,
                                source: super::home_claim::HomeClaimSource::Attack,
                                text: String::new(),
                                claim_id: String::new(),
                            });
                        }
                    }
                }
            }
            game.gear
                .pending_home_claims
                .extend(super::home_claim::drain_link_claims());
            let mut claims = game.chat.drain_home_claims();
            claims.extend(game.gear.drain_home_claims());
            if game.gear.home_revoked_now() {
                claims.clear();
            }
            for claim in &claims {
                let feet = game.movement.feet().unwrap_or(game.position);
                let record = game.gear.home_revoked(
                    claim,
                    &game.stream,
                    &resources.collisions,
                    feet,
                    started.elapsed(),
                );
                let revoked = record["kind"] == "home_revoked";
                if revoked {
                    game.progress.mark_home_not_ours(
                        &record,
                        &mut game.gear,
                        feet,
                        started.elapsed(),
                    );
                }
                game.manders.outcome_message(serde_json::json!({
                    "kind": "outcome",
                    "detail": {"label": record["kind"].as_str().unwrap_or("home_revoked"), "data": record},
                }));
            }
            if claims.is_empty() && !game.progress.home_not_ours() {
                game.gear.adopt_home(
                    &game.stream,
                    &resources.collisions,
                    game.movement.feet().unwrap_or(game.position),
                    started.elapsed(),
                );
            }
            if let Some(input) = &mut game.input {
                input.poll(delta, game.ui.chat_focused())?;
                if input.quit {
                    return Ok(());
                }
            }
            game.console_input(network, started.elapsed().as_millis() as u64)?;
            timings.mark("input_and_stream");
            let player_alive = game.ui.local_player_alive().unwrap_or(!game.life.dead());
            let player_health = game
                .ui
                .hud()
                .health()
                .map(|h| f32::from(h.current()) / f32::from(h.scale()));
            let player_retaliation = if player_alive {
                game.movement.retaliation.active_target(started.elapsed())
            } else {
                None
            };
            let player_objective = game.gear.objective.id();
            let player_hidden = game.gear.hidden();
            let player_sealed = game.gear.sealed();
            game.player_log.update(
                &game.stream,
                &mut game.gear.events,
                game.movement.feet().unwrap_or(game.position),
                started.elapsed(),
                player_health,
                player_objective,
                player_hidden,
                player_sealed,
                player_retaliation,
                game.ui.death_reason(),
            );
            game.progress.update(
                &game.stream,
                &resources.collisions,
                &game.player,
                &mut game.gear,
                &mut game.observer,
                game.movement.feet().unwrap_or(game.position),
                game.ui.local_player_alive().unwrap_or(!game.life.dead()),
                game.ui.death_reason(),
                game.ui
                    .hud()
                    .health()
                    .map(|h| f32::from(h.current()) / f32::from(h.scale())),
                started.elapsed(),
            );
            timings.mark("progress");
            let autonomy_started = Instant::now();
            let mut survival_ms = 0.0;
            let mut gear_ms = 0.0;
            let mut observation_ms = 0.0;
            let mut observe_state_ms = 0.0;
            let mut offer_ms = 0.0;
            let mut voxel_ms = 0.0;
            let mut send_ms = 0.0;
            let mut observer_ms = 0.0;
            let mut drive_ms = 0.0;
            if game.life.update(
                &game.ui,
                game.stream.local_player_runtime_id(),
                network,
                started.elapsed(),
            )? {
                game.observer = super::observer::Observer::new(game.observer.enabled);
                game.progress.restore_routes(&mut game.observer);
                game.gear.relocated(&mut game.player);
                game.abort_menu_decision("died", game.movement.feet().unwrap_or(game.position));
                game.manders.clear_decision();
            }
            let life_snap = super::life::LocalLifeSnapshot::from_state(
                &game.ui,
                &game.life,
                game.movement.respawn_phase(),
            );
            let alive = life_snap.is_alive_playable();
            if game.playing && !game.ui.chat_focused() {
                if alive {
                    game.gear.observe_health(
                        game.ui
                            .hud()
                            .health()
                            .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.)),
                        started.elapsed(),
                    );
                }
                let retaliation_target = if alive {
                    game.movement
                        .retaliation
                        .active_target(started.elapsed())
                        .or_else(|| {
                            game.movement
                                .retaliation
                                .active_player_attacker(started.elapsed())
                                .map(|(id, _)| id)
                        })
                } else {
                    None
                };
                game.gear.remember_attackers(
                    &game.stream,
                    retaliation_target,
                    game.ui.death_reason(),
                );
                if game.observer.enabled && alive {
                    let survival_started = Instant::now();
                    game.observer.assess_survival(
                        &game.stream,
                        &resources.collisions,
                        game.position,
                        game.movement.feet(),
                        started.elapsed(),
                        game.ui
                            .hud()
                            .health()
                            .map(|h| f32::from(h.current()) / f32::from(h.scale())),
                        game.movement.retaliation.enabled
                            && super::movement::Movement::weapon_slot(&game.stream, &game.player)
                                .is_some(),
                        game.environment
                            .prefer_refuge(game.stream.current_dimension()),
                        game.player.facts.game_mode_capabilities().map_or(
                            client_world::game_mode_capabilities::SURVIVAL_ATTACK_REACH,
                            |caps| caps.attack_reach,
                        ) as f32,
                        retaliation_target,
                        game.gear.hidden(),
                        game.gear.unsafe_area(),
                        game.gear.covered() || game.gear.staying_home || game.gear.walled_in,
                    );
                    survival_ms = survival_started.elapsed().as_secs_f64() * 1000.;
                }
                game.gear.seconds_until_dusk = game
                    .environment
                    .seconds_until_dusk(game.stream.current_dimension());
                game.gear.dusk_near = game.environment.dusk_near(game.stream.current_dimension());
                game.gear.after_dawn = game.environment.after_dawn(game.stream.current_dimension());
                game.gear.undead_burn = game
                    .environment
                    .undead_burn(game.stream.current_dimension());
                // DamageRecord lives in movement's private retaliation module;
                // mirror its attribution here so a salvage return can skip a
                // death caused by a player who may still be waiting at the spot.
                game.gear.last_damage = game
                    .movement
                    .retaliation
                    .last_damage()
                    .map(|damage| (damage.source.clone(), damage.at));
                game.gear.retreat_has_route = Some(!game.observer.navigation_route_empty());
                game.gear.pathfind.yielded = ((game.observer.escaping
                    && !game.gear.brain_flee_drives())
                    || game.observer.engaging)
                    && !game.gear.emergency_work();
                game.observer.pit_swim_exclude = game.gear.pit_swim_exclude;
                game.gear.finished_search = game.observer.navigation.finished().copied();
                game.gear.night_hold_blocked = game.observer.night_hold_blocked();
                game.gear.decide_wade(
                    &game.stream,
                    &resources.collisions,
                    game.movement.feet().unwrap_or(game.position),
                    game.position,
                    game.movement.in_water(),
                    game.movement.on_ground(),
                    game.observer.escaping,
                    game.observer.engaging,
                    game.observer.crossing.is_some(),
                    game.gear.pit_swim_exclude.is_some(),
                    !game.observer.navigation_route_empty(),
                    started.elapsed(),
                );
                game.observer.wading_shallow = game.gear.wading_shallow;
                if game.manders.enabled() {
                    let directive = game.manders.teacher_directive();
                    let (session, _, _) = game.manders.identity();
                    let feet = game.movement.feet().unwrap_or(game.position);
                    let entering_teacher = game.gear.sync_teacher_mode(
                        directive,
                        &session,
                        &game.player,
                        started.elapsed(),
                    );
                    if entering_teacher && game.gear.active_decision.is_some() {
                        game.abort_menu_decision("superseded", feet);
                        game.gear.brain_choice = None;
                        game.gear.brain_directive = None;
                    }
                    for frame in std::mem::take(&mut game.gear.menu_interventions) {
                        game.manders.telemetry_frame(frame);
                    }
                    game.manders
                        .set_teacher_provenance(game.gear.teacher_provenance());
                }
                let gear_started = Instant::now();
                let shell = game.gear.refuge_shell(game.stream.current_dimension());
                game.gear.sync_pathfind_refuge_shell(shell);
                game.gear.fighting_armed = game.movement.fighting_armed;
                game.gear.update(
                    &game.stream,
                    &resources.collisions,
                    &mut game.player,
                    game.movement.feet().unwrap_or(game.position),
                    started.elapsed(),
                    game.movement.in_water(),
                    alive,
                    game.observer.escaping,
                    game.observer.excavation_safe,
                    game.observer.retreat_goal,
                    // Defend only when the survival layer actually
                    // chose to fight: mere reach contact while it is
                    // retreating flipped the objective between Defend
                    // and dig-in on every zombie step, and the bot
                    // died doing neither.
                    game.observer.in_melee && game.observer.engaging,
                    game.observer.route_blocked(),
                    game.observer
                        .tree_route_block(started.elapsed(), game.gear.selected_tree()),
                    game.environment
                        .prefer_refuge(game.stream.current_dimension()),
                    Some(sequence),
                    &game.progress.map_sites(),
                );
                game.gear.reflex_flight(
                    &game.stream,
                    &resources.collisions,
                    &mut game.player,
                    game.movement.feet().unwrap_or(game.position),
                    started.elapsed(),
                    alive
                        && game.observer.escaping
                        && game.observer.retreat_goal.is_some()
                        && !game.observer.engaging,
                );
                gear_ms = gear_started.elapsed().as_secs_f64() * 1000.;
                if alive {
                    game.last_alive_inventory =
                        super::gear::menu::inventory_snapshot(&game.player);
                }
                if game.gear.active_decision.is_none() {
                    game.gear.observe_legacy_tick(
                        &game.stream,
                        &game.player,
                        alive,
                        started.elapsed(),
                        Some(sequence),
                        &game.last_alive_inventory,
                    );
                }
                for frame in std::mem::take(&mut game.gear.menu_interventions) {
                    game.manders.telemetry_frame(frame);
                }
                for mut outcome in std::mem::take(&mut game.gear.menu_outcomes) {
                    game.record_terminal_outcome(&outcome);
                    let mut v3_frame = super::gear::contract_v3::skill_terminal_frame(
                        &outcome,
                        &game.player,
                        game.gear.last_placed_block,
                        game.gear.last_craft_ack.as_ref(),
                        None,
                    );
                    if let Some(delta) = outcome.get("world_delta") {
                        v3_frame["world_delta"] = delta.clone();
                    }
                    if v3_frame["placed_block"].is_object() {
                        outcome["delta"]["world"] = v3_frame["placed_block"].clone();
                    }
                    game.manders.telemetry_frame(v3_frame);
                    game.manders.outcome_message(outcome);
                }
                game.gear.refresh_campaign(
                    &game.stream,
                    &resources.collisions,
                    &game.player,
                    game.movement.feet().unwrap_or(game.position),
                    started.elapsed(),
                );
                let observation_started = Instant::now();
                if game.manders.enabled() {
                    if let Some(exec) = game.gear.executed_brain.as_ref() {
                        if let Some(id) = exec.decision_id.as_deref() {
                            game.manders.record_applied(id, exec.tick);
                        }
                    }
                    let state_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.);
                    let state_monotonic_ms = game.manders.monotonic_now_ms();
                    let objective = game.gear.objective.id();
                    let autonomy_active = alive && game.gear.enabled;
                    let feet = game.movement.feet().unwrap_or(game.position);
                    let health = game.ui.hud().health().map(|h| {
                        f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
                    });
                    let hunger = game.player.facts.hunger().map(|h| {
                        f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
                    });
                    let dimension = game.stream.current_dimension();
                    let time_of_day = game.environment.time_of_day(dimension);
                    let observe_state_started = Instant::now();
                    let mut state = super::gear::menu::observe_state(
                        &game.stream,
                        &resources.collisions,
                        &game.player,
                        feet,
                        health,
                        hunger,
                        game.environment.is_night(dimension),
                        game.environment.prefer_refuge(dimension)
                            && !game.environment.is_night(dimension),
                        game.environment.dusk_near(dimension),
                        game.environment.after_dawn(dimension),
                        game.environment.seconds_until_dusk(dimension),
                        time_of_day,
                        game.observer.in_melee,
                        game.gear.in_closed_refuge,
                        game.movement
                            .retaliation
                            .active_player_attacker(started.elapsed())
                            .map(|(_, name)| name)
                            .or_else(|| {
                                game.movement
                                    .retaliation
                                    .last_damage()
                                    .filter(|damage| {
                                        started.elapsed().saturating_sub(damage.at)
                                            <= Duration::from_secs(15)
                                    })
                                    .and_then(|damage| damage.source.as_deref())
                            }),
                    );
                    observe_state_ms = observe_state_started.elapsed().as_secs_f64() * 1000.;
                    state.home = game
                        .gear
                        .home_center()
                        .or_else(|| game.gear.living_area_pos(dimension));
                    state.home_distance = state.home.map(|h| horizontal(feet, h));
                    state.bed = game.gear.camp.bed_cell();
                    state.bed_distance = state.bed.map(|b| {
                        horizontal(feet, [b[0] as f32 + 0.5, b[1] as f32, b[2] as f32 + 0.5])
                    });
                    game.gear.set_menu_state(state.clone());
                    let sites = game.progress.map_sites();
                    game.gear.observe_map_memory(
                        &game.stream,
                        &resources.collisions,
                        feet,
                        &state,
                        &sites,
                        super::progress::stamp(),
                        started.elapsed(),
                    );
                    if let Some(&tree_stand) = state.nearest.get("trees") {
                        game.gear
                            .note_tree_sighting(dimension, tree_stand, started.elapsed());
                    }
                    game.gear.observe_bed_notice(&game.ui);
                    game.gear.check_bed_offer_refusals(
                        &game.stream,
                        &resources.collisions,
                        &game.player,
                        feet,
                        &state,
                        started.elapsed(),
                    );
                    game.gear.route_blocked_hint = game.observer.route_blocked();
                    game.gear.recorded_exit = sites["exit"].as_array().and_then(|a| {
                        Some([
                            a.first()?.as_f64()? as f32,
                            a.get(1)?.as_f64()? as f32,
                            a.get(2)?.as_f64()? as f32,
                        ])
                    });
                    let decision_pending = alive && game.manders.decision_pending();
                    let can_send_obs = !game.manders.in_observation_cooldown();
                    let offer_started = Instant::now();
                    let mut candidates = if alive && (can_send_obs || decision_pending) {
                        super::gear::menu::offer(
                            &game.stream,
                            &resources.collisions,
                            &game.player,
                            &game.gear,
                            feet,
                            &state,
                            started.elapsed(),
                        )
                    } else {
                        Vec::new()
                    };
                    if !candidates.is_empty() {
                        game.gear.offer_survival(
                            &game.stream, &resources.collisions, &game.player, feet,
                            &state, started.elapsed(), &mut candidates,
                        );
                    }
                    super::gear::survival::score_survival(&mut candidates);
                    super::gear::contract_v3::type_skill_targets(&mut candidates);
                    offer_ms = offer_started.elapsed().as_secs_f64() * 1000.;
                    if can_send_obs {
                        let ledger = game.player.inventory.ledger();
                        let mut inventory = std::collections::BTreeMap::<String, u32>::new();
                        for slot in 0..protocol::PLAYER_INVENTORY_SLOTS {
                            if let Some(stack) = ledger.backing_stack(slot) {
                                let id = ledger
                                    .negotiated_item_entry(stack.network_id)
                                    .map(|entry| entry.identifier.to_string())
                                    .unwrap_or_else(|| format!("network_id:{}", stack.network_id));
                                *inventory.entry(id).or_default() += u32::from(stack.count);
                            }
                        }
                        let worn_outfit = game.gear.worn_outfit(&game.player);
                        let storage_snap = game.storage.snapshot();
                        let mut observation = serde_json::json!({
                            "frame": sequence,
                            "t": started.elapsed().as_secs_f64(),
                            "position": game.movement.feet().unwrap_or(game.position),
                            "alive": life_snap.observed_alive(),
                            "server_alive": life_snap.server_alive,
                            "life_state": life_snap.life_state.as_str(),
                            "respawn_state": life_snap.respawn_state.as_str(),
                            "autonomy_active": autonomy_active,
                            "health": game.ui.hud().health()
                                .map(|h| f32::from(h.current()) / f32::from(h.maximum())),
                            "hunger": game.player.facts.hunger()
                                .map(|h| f32::from(h.current()) / f32::from(h.maximum())),
                            "saturation": game.ui.gameplay_hud().saturation(),
                            "last_damage": game.movement.retaliation.last_damage().map(|damage| {
                                serde_json::json!({
                                    "kind": damage.source.clone()
                                        .unwrap_or_else(|| "unknown".to_owned()),
                                    "amount": damage.amount,
                                    "age_seconds": started.elapsed()
                                        .saturating_sub(damage.at).as_secs_f64(),
                                })
                            }),
                            "night": game.environment
                                .is_night(game.stream.current_dimension()),
                            "storm": game.environment
                                .prefer_refuge(game.stream.current_dimension())
                                && !game.environment
                                    .is_night(game.stream.current_dimension()),
                            "objective": objective,
                            "objective_reason": game.gear.objective_reason,
                            "progress_age_seconds": game.gear.progress_age(started.elapsed()),
                            "equipment": game.gear.status,
                            "navigation": game.observer.status,
                            "inventory": inventory,
                            "players_online": game.stream.authority().player_list_usernames(),
                            "shelter_closed": game.gear.in_closed_refuge,
                            "campaign": serde_json::to_value(&game.gear.campaign)
                                .unwrap_or(serde_json::Value::Null),
                            "candidates": candidates,
                            "active_choice": game.gear.active_decision.as_ref().map(|active| {
                                let mut seen = active.observation(
                                    started.elapsed().saturating_sub(active.started_at),
                                    feet,
                                    &game.player,
                                );
                                if let Some(head) = active.params.get("survival_head") {
                                    seen["id"] = head.clone();
                                }
                                if let Some(waited) = game.gear.seconds_indoors(started.elapsed()) {
                                    seen["progress"]["seconds_indoors"] = waited.into();
                                }
                                seen
                            }),
                            "last_skill_outcome": game.last_skill_outcome.clone(),
                            // Raw executed-action telemetry: the action the gear
                            // actually carried out for the latest brain decision,
                            // with its execution time and the decision it answers.
                            // Additive fields; existing trainer/dashboard fields
                            // above are unchanged.
                            "executed_action": game
                                .gear
                                .executed_brain
                                .as_ref()
                                .map(|exec| exec.action.clone()),
                            "executed_params": game
                                .gear
                                .executed_brain
                                .as_ref()
                                .map(|exec| exec.params.clone()),
                            "executed_at": game
                                .gear
                                .executed_brain
                                .as_ref()
                                .map(|exec| exec.at.as_secs_f64()),
                            "answered_observation_seq": game
                                .gear
                                .executed_brain
                                .as_ref()
                                .and_then(|exec| exec.answered_observation_seq),
                            "answered_decision_id": game
                                .gear
                                .executed_brain
                                .as_ref()
                                .and_then(|exec| exec.decision_id.clone()),
                            "sites": sites,
                            "chat": new_chat,
                            "storage": {
                                "pressure": storage_snap.pressure.as_str(),
                                "used_bytes": storage_snap.used_bytes,
                                "cap_bytes": storage_snap.cap_bytes,
                                "avail_bytes": storage_snap.avail_bytes,
                                "reserve_bytes": storage_snap.reserve_bytes,
                                "ready_segments": storage_snap.ready_segments,
                                "quarantined_segments": storage_snap.quarantined_segments,
                            },
                        });
                        for (key, value) in [
                            ("menu_version", serde_json::json!(super::gear::menu::MENU_VERSION)),
                            ("time_of_day", serde_json::json!(state.time_of_day)),
                            ("dusk_near", serde_json::json!(state.dusk_near)),
                            ("after_dawn", serde_json::json!(state.after_dawn)),
                            ("seconds_until_dusk", serde_json::json!(state.seconds_until_dusk)),
                            ("dimension", serde_json::json!(state.dimension)),
                            ("threats", serde_json::json!(state.threats)),
                            ("threat_count", serde_json::json!(state.threats.len())),
                            ("nearby_animals", serde_json::json!(state.animals)),
                            ("in_combat", serde_json::json!(state.in_combat)),
                            ("nearby_players", serde_json::json!(state.nearby_players)),
                            ("nearby_resources", serde_json::json!(state.resources)),
                            ("nearest_resources", serde_json::json!(state.nearest)),
                            ("home", serde_json::json!(state.home)),
                            ("home_distance", serde_json::json!(state.home_distance)),
                            ("bed", serde_json::json!(state.bed)),
                            ("bed_distance", serde_json::json!(state.bed_distance)),
                            ("sleeping", serde_json::json!(game.gear.sleeping())),
                            ("worn_outfit", serde_json::json!(worn_outfit)),
                            (
                                "worn_armor_durability",
                                serde_json::json!(game.gear.worn_armor_durability(&game.stream, &game.player)),
                            ),
                            ("map_memory", game.gear.map_memory_summary(
                                dimension,
                                feet,
                                super::progress::stamp(),
                            )),
                            ("own_furnace_placed", serde_json::json!(game.gear.own_furnace_placed())),
                        ] {
                            observation[key] = value;
                        }
                        observation["campaign"]["receipt"] = game.gear.campaign_receipt(
                            &game.stream, &resources.collisions, &game.player,
                            life_snap.server_alive, &inventory, game.manders.campaign_generation(),
                        );
                        observation["home_terms"] = game.gear.campaign.home_terms.clone();
                        let mut diagnostics = game.gear.home_bed_diagnostics.clone();
                        if let Some(event) = game.gear.latest_bed_event.as_ref()
                            && !diagnostics.iter().any(|item| item == event)
                        {
                            diagnostics.push(event.clone());
                        }
                        observation["home_bed_diagnostics"] = serde_json::json!(diagnostics);
                        let timing = game.manders.timing_snapshot();
                        let executed = game.gear.executed_brain.as_ref();
                        observation["observation_state_tick"] = serde_json::json!(Some(sequence));
                        observation["observation_state_at"] = serde_json::json!(state_at);
                        observation["observation_state_monotonic_ms"] =
                            serde_json::json!(state_monotonic_ms);
                        observation["observation_sent_tick"] = serde_json::json!(Some(sequence));
                        observation["decision_received_tick"] =
                            serde_json::json!(timing.received_tick);
                        observation["decision_received_at"] = serde_json::json!(timing.received_at);
                        observation["decision_received_monotonic_ms"] =
                            serde_json::json!(timing.received_monotonic_ms);
                        observation["action_applied_tick"] =
                            serde_json::json!(executed.and_then(|e| e.tick));
                        observation["action_applied_at"] =
                            serde_json::json!(executed.and_then(|_| timing.applied_at));
                        observation["action_applied_monotonic_ms"] =
                            serde_json::json!(executed.and_then(|_| timing.applied_monotonic_ms));
                        let self_action = match game.movement.mining_progress() {
                            Some(percent) => {
                                Some(("mine", f32::from(percent.min(100)) / 100.0))
                            }
                            None => game
                                .movement
                                .use_progress()
                                .map(|progress| ("use", progress))
                                .or_else(|| {
                                    game.movement
                                        .place_progress()
                                        .map(|progress| ("place", progress))
                                })
                                .or_else(|| {
                                    game.movement
                                        .attack_progress()
                                        .map(|progress| ("attack", progress))
                                }),
                        };
                        game.observer_world.capture(&game.stream, &resources.collisions, feet,
                            game.manders.observer_scene(dimension),
                            game.environment.time_of_day(dimension), game.environment.rain,
                            &game.player, self_action);
                        let voxel_started = std::time::Instant::now();
                        let (voxel, voxel_bytes) = game.voxel_view.build(
                            &game.stream,
                            &resources.collisions,
                            feet,
                            game.rotation[1],
                            game.rotation[0],
                        );
                        voxel_ms = voxel_started.elapsed().as_secs_f64() * 1000.;
                        observation["voxel"] = voxel;
                        observation["voxel_build_ms"] = serde_json::json!(voxel_ms);
                        observation["voxel_bytes"] = serde_json::json!(voxel_bytes);
                        let recipe_prereqs = game.gear.recipe_prerequisites(
                            &game.stream,
                            &resources.collisions,
                            &game.player,
                            feet,
                            &state,
                            started.elapsed(),
                        );
                        let (v3_goal, v3_task, continue_semantics) =
                            game.gear.v3_goal_and_task(&game.player, feet, started.elapsed());
                        observation["item_counts"] = observation["inventory"].clone();
                        observation["teacher_proposals"] =
                            serde_json::json!(game.gear.survival_proposals(&candidates));
                        observation["skill_options"] = serde_json::json!(
                            super::gear::contract_v3::skill_options(&candidates, &recipe_prereqs, &game.player)
                        );
                        observation["recipe_prerequisites"] = serde_json::json!(recipe_prereqs);
                        observation["goal"] = v3_goal;
                        observation["task"] = v3_task;
                        observation["continue_semantics"] = serde_json::json!(continue_semantics);
                        if let Some(demo) = game.gear.teacher_observation_fields()
                            && let (Some(dst), Some(src)) =
                                (observation.as_object_mut(), demo.as_object())
                        {
                            for (k, v) in src {
                                dst.insert(k.clone(), v.clone());
                            }
                        }
                        let send_started = Instant::now();
                        let before = game.manders.identity().1;
                        game.manders.observe(observation);
                        let sent = game.manders.identity().1;
                        if before != sent {
                            game.survival_offers.remember(sent, &candidates);
                        }
                        send_ms = send_started.elapsed().as_secs_f64() * 1000.;
                    }
                    game.maybe_keyframe(&resources.collisions, &life_snap, objective);
                    game.gear.settle_fixture_placement(
                        &game.stream,
                        &resources.collisions,
                        &mut game.player,
                        started.elapsed(),
                    );
                    game.emit_menu_outcomes(started.elapsed(), feet, alive);
                    // Drive-mode brain decisions apply from the next tick, only
                    // while alive and to a candidate the menu just offered.
                    // A `continue` decision keeps the running choice; it never
                    // supersedes or restarts it, and never falls through to
                    // local rules while a choice is active.
                    if decision_pending {
                        let decision = game.manders.decision(Some(sequence));
                        match decision {
                            Some((candidate, mode, expires_ms, answered_seq, decision_id))
                                if mode == "drive"
                                    && game.survival_offers.matches(answered_seq, &candidate, &candidates) =>
                            {
                                let mut params = game.manders.decision_params();
                                let offered = candidates
                                    .iter()
                                    .find(|c| c["id"] == candidate);
                                // The brain's drive params omit `kind` for
                                // `collect_drops` and `hunt_animals`; carry the
                                // chosen death-drop recovery offer's params so
                                // the trip runs as recovery, not a generic walk.
                                if matches!(candidate.as_str(), "collect_drops" | "hunt_animals")
                                    && offered
                                        .and_then(|c| c["params"]["kind"].as_str())
                                        == Some("recover_drops")
                                    && let Some(offered) =
                                        offered.and_then(|c| c.get("params")).and_then(|p| p.as_object())
                                {
                                    for (key, value) in offered {
                                        params.entry(key.clone()).or_insert_with(|| value.clone());
                                    }
                                }
                                // Menu v2 omits text ore identifiers and equipment targets.
                                if matches!(candidate.as_str(), "mine" | "equip" | "hunt_animals" | "gather_wood" | "place_bed" | "craft")
                                    && let Some(fields) = offered.and_then(|c| c["params"].as_object())
                                {
                                    for (key, value) in fields {
                                        if candidate == "craft" && params.get("item").is_some_and(|item| Some(item) != fields.get("item")) {
                                            continue;
                                        }
                                        params.entry(key.clone()).or_insert_with(|| value.clone());
                                    }
                                }
                                if !params.contains_key("goal") {
                                    if let Some(goal) = offered.and_then(|c| c.get("goal")) {
                                        params.insert("goal".to_owned(), goal.clone());
                                    }
                                }
                                let candidate = game.survival_offers.resolve(answered_seq, &candidate, &mut params);
                                game.start_menu_decision(
                                    &candidate,
                                    params,
                                    decision_id.clone(),
                                    answered_seq,
                                    expires_ms,
                                    started.elapsed(),
                                    feet,
                                );
                                game.gear.brain_choice = Some((
                                    candidate.clone(),
                                    started.elapsed()
                                        + std::time::Duration::from_millis(expires_ms),
                                    answered_seq,
                                    decision_id,
                                ));
                                if candidate == "continue" && game.gear.active_decision.is_none() {
                                    game.gear.brain_directive = None;
                                    game.emit_local_rules_outcome(started.elapsed());
                                }
                            }
                            Some((candidate, mode, _, _, _)) if mode == "drive" => {
                                game.emit_fallback_outcome(
                                    &format!("unusable:{}", candidate),
                                    "brain_unusable",
                                    started.elapsed(),
                                );
                            }
                            _ => {}
                        }
                    } else if !alive {
                        game.abort_menu_decision("died", feet);
                        game.gear.brain_choice = None;
                        game.gear.brain_directive = None;
                        game.gear.executed_brain = None;
                        game.manders.clear_decision();
                    } else if game.gear.active_decision.is_none() {
                        game.gear.brain_directive = None;
                    }
                }
                observation_ms = observation_started.elapsed().as_secs_f64() * 1000.;
                // Personality (deferred): chapter announcements go through
                // the normal player chat path, but chat stays OFF until the
                // bot has actually built its monument. Announcements queued
                // before that point are dropped, not sent; later lines should
                // be generated from live context, not these static strings.
                let monument_built = game.gear.campaign.monument_total > 0
                    && game.gear.campaign.monument_placed >= game.gear.campaign.monument_total;
                if game.observer.enabled
                    && game.gear.enabled
                    && let Some(text) = game.gear.campaign.announcement.take()
                    && monument_built
                {
                    game.ui.open_chat(&mut game.player);
                    if game.ui.insert_chat_text(&text).is_ok()
                        && game
                            .ui
                            .queue_chat_send(started.elapsed().as_millis() as u64)
                            .is_ok()
                    {
                        tracing::info!(%text, "Campaign chapter announced in realm chat");
                    }
                    game.ui.close_chat();
                }
                // Keep-inventory detection only. The automatic
                // `/gamerule keepInventory true` request is disabled:
                // this account holds no operator permission on the
                // Realm, so every session just logged an unconfirmed
                // request. If the Realm host enables the rule server-
                // side, it is still detected and recorded here.
                if game.observer.enabled && game.gear.enabled && game.playing && alive {
                    if game.ui.keep_inventory() {
                        if !game.keep_inventory_settled {
                            game.keep_inventory_settled = true;
                            game.gear
                                .events
                                .push(serde_json::json!({"kind": "keep_inventory_confirmed"}));
                            tracing::info!("Server keeps inventory on death");
                        }
                    }
                }
                if alive {
                    game.gear.tend_night_walls(
                        &game.stream,
                        &resources.collisions,
                        game.movement.feet().unwrap_or(game.position),
                    );
                    game.gear.access_doors(
                        &game.stream,
                        &resources.collisions,
                        game.movement.feet().unwrap_or(game.position),
                        game.position,
                        started.elapsed(),
                    );
                }
                let shell = game.gear.refuge_shell(game.stream.current_dimension());
                game.gear.sync_pathfind_refuge_shell(shell.clone());
                game.observer.protect_refuge(shell);
                game.observer.ledge_step = game.gear.ledge_step();
                game.observer.ledge_exit_marked = game.gear.ledge_exit_while_escaping();
                game.observer.ledge_walk_marked = game.gear.ledge_walk_while_escaping();
                game.observer.ledge_walk_step = game.gear.ledge_walk_step();
                game.observer.wood_trip = game.gear.wood_trip_active()
                    || game.gear.active_decision.as_ref().is_some_and(|active| {
                        matches!(
                            active.choice.as_str(),
                            "gather_wood"
                                | "go_home"
                                | "follow_route"
                                | "build_shelter"
                                | "flee"
                                | "explore"
                                | "hunt_animals"
                                | "forage_food"
                        )
                    });
                game.observer.hunt_trip = game.gear.hunting_active();
                game.observer.flee_drives = game.gear.flee_drives();
                game.observer.brain_flee = game.gear.brain_flee();
                game.observer.walking_trip = game.gear.trip_walking();
                game.observer.set_work_goal(
                    game.gear.enabled,
                    game.gear.goal,
                    game.gear.mine.or(game.gear.use_block.map(|(p, _)| p)),
                    game.gear.recovering(),
                    game.gear.descending(),
                    game.gear.emergency_work(),
                    game.observer.wood_trip
                        || game.ui.hud().health().is_some_and(|h| {
                            f32::from(h.current()) / f32::from(h.maximum()).max(1.) >= 0.8
                        }),
                );
                game.observer.hide_active = game.gear.hidden();
                game.observer.breakout_active = game.gear.doorway_breakout.is_some();
                game.observer.holding_cover = game.gear.holding_cover(
                    &game.stream,
                    &resources.collisions,
                    game.movement.feet().unwrap_or(game.position),
                    started.elapsed(),
                );
            }

            if game.observer.enabled && game.playing && alive && !game.ui.chat_focused() {
                if let Some(input) = &mut game.input {
                    let observer_started = Instant::now();
                    game.observer.update(
                        &game.stream,
                        &resources.collisions,
                        input,
                        game.position,
                        game.movement.feet(),
                        game.rotation,
                        started.elapsed(),
                        delta,
                        game.movement.in_water(),
                    );
                    observer_ms = observer_started.elapsed().as_secs_f64() * 1000.;
                }
            }
            let dig_pending = game.gear.adopt_dig_request(game.observer.dig_request);
            if game.playing
                && alive
                && !game.ui.chat_focused()
                && (!game.observer.escaping
                    || game.observer.flee_drives
                    || game.gear.emergency_work()
                    || game.gear.crafting_use_active()
                    || game.gear.bed_use_active()
                    || dig_pending)
                && (!game.observer.engaging || game.gear.emergency_work())
                && let Some(input) = &mut game.input
            {
                let drive_started = Instant::now();
                game.gear.drive(
                    &game.stream,
                    &resources.collisions,
                    input,
                    game.position,
                    game.rotation,
                    delta,
                    game.movement.in_water(),
                    game.observer.waving(),
                    game.observer.dig_request,
                    !game.observer.navigation_route_empty() || game.observer.navigation.planning(),
                    &game.player,
                );
                drive_ms = drive_started.elapsed().as_secs_f64() * 1000.;
            }
            if game.observer.enabled && game.playing && alive && !game.ui.chat_focused()
                && let Some(input) = &mut game.input
                && let Some(feet) = game.movement.feet()
            {
                let retreat_path = game.observer.escaping
                    && !game.observer.engaging
                    && !game.observer.navigation_route_empty();
                game.gear.survival_input(
                    &game.stream,
                    &resources.collisions,
                    &game.player,
                    feet,
                    game.rotation,
                    game.movement.on_ground(),
                    game.movement.attack_after,
                    started.elapsed(),
                    retreat_path,
                    input,
                );
            }
            game.receipt_for_reflex(started.elapsed(), alive);
            if game.playing && !game.ui.chat_focused() {
                let mode = game.player.facts.player_game_mode();
                let current = game
                    .player
                    .inventory
                    .selected_hotbar_slot(mode)
                    .unwrap_or(0);
                let selection = game.input.as_ref().and_then(|input| {
                    input.hotbar.or_else(|| {
                        (input.scroll != 0).then_some(
                            (i32::from(current) + input.scroll)
                                .rem_euclid(i32::from(protocol::HOTBAR_SLOT_COUNT))
                                as u8,
                        )
                    })
                });
                if let Some(slot) = selection {
                    game.player
                        .inventory
                        .queue_local_hotbar_selection(slot, mode);
                }
            }
            let autonomy_ms = autonomy_started.elapsed().as_secs_f64() * 1000.;
            if autonomy_ms >= 40. {
                tracing::info!(
                    autonomy_ms,
                    survival_ms,
                    observation_ms,
                    observe_state_ms,
                    offer_ms,
                    voxel_ms,
                    send_ms,
                    gear_ms,
                    observer_ms,
                    drive_ms,
                    "Autonomy frame stages"
                );
            }
            timings.mark("autonomy");
            let previous_tick = game.movement.ticker.completed_tick();
            game.progress.watch_mining(
                &game.stream,
                &resources.collisions,
                game.movement.mining_target().map(|(p, _)| p),
                &game.gear.status,
            );
            game.position = game.movement.advance(
                &mut game.stream,
                &resources.collisions,
                &mut game.player,
                network,
                (alive && !game.ui.chat_focused())
                    .then_some(game.input.as_ref())
                    .flatten(),
                &mut game.rotation,
                delta,
                started.elapsed(),
                game.playing && alive,
                !game.observer.enabled || game.gear.enabled,
                game.observer.enabled && game.observer.escaping && !game.observer.engaging,
                game.ui
                    .hud()
                    .health()
                    .map(|h| f32::from(h.current()) / f32::from(h.scale())),
                &mut game.gear,
                &mut game.environment,
            )?;
            if game.movement.relocated {
                game.observer = super::observer::Observer::new(game.observer.enabled);
                game.progress.restore_routes(&mut game.observer);
            }
            match client_ui::ui_runtime::flush_inventory_send(
                &mut game.player,
                &mut game.ui,
                started.elapsed().as_millis() as u64,
                |packet| network.send_inventory_packets(vec![packet]),
            ) {
                Ok(_) | Err(protocol::BatchSendError::Full) => {}
                Err(error) => anyhow::bail!("Inventory transport: {error:?}"),
            }
            let ticks = game
                .movement
                .ticker
                .completed_tick()
                .saturating_sub(previous_tick);
            game.stream
                .advance_actor_interpolation_frame(ticks.try_into().unwrap_or(u32::MAX));
            // Unsupported presentation events still own admission credit until consumed.
            game.environment
                .advance(delta, started.elapsed().as_secs_f64());
            timings.mark("movement");
            if let Some(audio) = &mut audio {
                audio.frame(
                    &mut game.stream,
                    &resources.collisions,
                    &mut game.movement,
                    game.position,
                    game.rotation[1],
                    delta.as_secs_f32(),
                    &game.environment.rain_ticks,
                    &game.player,
                );
            } else {
                // Headless runs skip audio output; drain committed audio and
                // local audio cues so retained_commit_count never hits the
                // 64-event admission cap and stalls WorldStream packet ingress.
                omitted_effects[0] += game.stream.take_committed_audio().len() as u64;
                let _ = game.stream.take_actor_status_notices();
                game.movement.attack_sounds.clear();
                let _ = game.movement.take_break_cues();
            }
            timings.mark("audio");
            omitted_effects[1] += game.stream.take_committed_particles().len() as u64;
            omitted_effects[2] += game.stream.take_committed_camera().len() as u64;
            while game.stream.pop_primitive_shapes().is_some() {
                omitted_effects[3] += 1;
            }
            game.requests(network)?;
            if now.duration_since(report) >= Duration::from_secs(5) {
                if let Some(audio) = &mut audio {
                    audio.report();
                }
                super::resources::report_skin(&game.stream, &resources.skin, &mut skin_report);
                game.environment.report(game.stream.current_dimension());
                game.players.report(&game.stream);
                let fps = (game.frames_presented - game.reported_frames) as f64
                    / now.duration_since(report).as_secs_f64();
                game.reported_frames = game.frames_presented;
                report = now;
                let stats = game.stream.stats();
                let head = pending.front().map(|event| match event {
                    WorldIngress::Event(event) => event.sequence.get(),
                    WorldIngress::LevelChunk { sequence, .. }
                    | WorldIngress::FastTransferBarrier { sequence, .. } => sequence.get(),
                });
                let report_life = super::life::LocalLifeSnapshot::from_state(
                    &game.ui,
                    &game.life,
                    game.movement.respawn_phase(),
                );
                tracing::info!(
                    committed = game.stream.committed_sequence(),
                    received = network.world_events_mut().len(),
                    retained = pending.len(),
                    ?head,
                    footprint = ?head.map(|sequence| game.stream.retained_ingress_footprint(sequence)),
                    admission = game.stream.remaining_admission_capacity(),
                    light_admission = game.stream.light_admission_capacity(),
                    radius = ?stats.received_radius_chunks,
                    publisher_radius = ?stats.publisher_radius_chunks,
                    retained_commits = game.stream.authority().retained_commit_count(),
                    omitted_audio = omitted_effects[0],
                    omitted_particles = omitted_effects[1],
                    omitted_camera = omitted_effects[2],
                    omitted_shapes = omitted_effects[3],
                    stages = ?stats.publication_stages,
                    hunger = ?game.ui.hud().hunger().map(|h| (f32::from(h.current()) / f32::from(h.scale()), f32::from(h.maximum()) / f32::from(h.scale()))),
                    saturation = ?game.ui.gameplay_hud().saturation(),
                    health = ?game.ui.hud().health().map(|h| (f32::from(h.current()) / f32::from(h.scale()), f32::from(h.maximum()) / f32::from(h.scale()))),
                    alive = ?report_life.server_alive,
                    playable_alive = ?report_life.observed_alive(),
                    life_state = report_life.life_state.as_str(),
                    respawn_state = report_life.respawn_state.as_str(),
                    respawn_ready = report_life.respawn_ready,
                    autonomy_active = game.playing && report_life.is_alive_playable() && game.gear.enabled,
                    "Terrain streaming progress"
                );
                writeln!(
                    std::io::stderr(),
                    "World: committed {}, terrain publications {}, requests {}, presented frames {}, {fps:.1} FPS, terrain {:.1} MiB, columns {}",
                    game.stream.committed_sequence(),
                    game.stream.pending_mesh_change_count(),
                    game.stream.outstanding_sub_chunk_count(),
                    game.frames_presented,
                    game.scene.storage_bytes() as f64 / (1024. * 1024.),
                    game.stream.loaded_column_count(),
                )?;
                if game.headless && !game.playing {
                    writeln!(
                        std::io::stderr(),
                        "Headless gate: position {:?}, {}",
                        game.position,
                        game.stream.headless_presentation_gate(game.position),
                    )?;
                }
                if let Some((vertices, prepare_ms, timing)) = game.last_render {
                    writeln!(
                        std::io::stderr(),
                        "Last frame: indices {vertices}, prepare {prepare_ms:.1} ms, construct {:.1} ms, submit {:.1} ms, GPU {:.1} ms, present {:.1} ms, index upload {} bytes; tick {}, position {:?}, rotation {:?}, mining {:?}",
                        timing.construct_ms,
                        timing.submit_ms,
                        timing.completion_ms,
                        timing.present_ms,
                        timing.index_upload_bytes,
                        game.movement.ticker.completed_tick(),
                        game.position,
                        game.rotation,
                        game.movement.mining_progress(),
                    )?;
                }
                if game.observer.enabled {
                    writeln!(std::io::stderr(), "{}", game.observer.status)?;
                }
            }
            while let Some(change) = game.stream.pop_mesh_change() {
                if game.headless {
                    game.stream.acknowledge_mesh_change(&change, Instant::now());
                    drop(change);
                } else {
                    game.scene
                        .apply(change, &game.stream)
                        .map_err(|(error, _)| error)?;
                }
            }
            timings.mark("mesh_and_reports");
            if !game.draw(&resources.collisions, started.elapsed())? {
                break;
            }
            timings.mark("draw");
            if !game.playing
                && (game.headless || game.display.is_some())
                && game.stream.dimension_transfer_presentable(game.position)
                && network.finish_loading()
            {
                game.playing = true;
                game.stream.finish_startup_priority();
                tracing::info!(position = ?game.position, "Native world is presented; player controls enabled");
            }
        }
        network.advance_simulation(delta);
        network.flush_frame();
        timings.mark("network_flush");
        timings.report();
        std::thread::sleep(Duration::from_millis(8));
    }
    if let Some(ref mut game) = game {
        let _ = game.progress.flush_final();
    }
    // Drop Game (and pre-bootstrap Progress) before returning so Progress saver and
    // MandersLink stop under the shared 15 s shutdown deadline before play.rs runs final_seal.
    drop(game);
    drop(progress);
    if storage.stop_requested() {
        let snap = storage.snapshot();
        let reason = snap
            .stop_reason
            .unwrap_or_else(|| "storage cap or free-space reserve reached".into());
        return Err(crate::storage::StorageHoldError { reason }.into());
    }
    Ok(())
}

struct Game {
    resume_survival: bool,
    progress: super::progress::Progress,
    stream: WorldStream,
    allowance: PublicationAllowance,
    player: PlayerState,
    ui: UiRuntime,
    scene: TerrainScene,
    environment: super::environment::Environment,
    players: super::players::Players,
    player_log: super::player_log::PlayerLog,
    chat: super::home_claim::ChatCapture,
    last_attack_damage: Option<u64>,
    survival_offers: super::gear::survival::Offers,
    reflex_receipt: Option<(super::gear::menu::ActiveDecision, serde_json::Value)>,
    props: super::props::Props,
    hand_palette: super::held::HandPalette,
    position: [f32; 3],
    waypoint: Option<super::waypoint::Waypoint>,
    rotation: [f32; 2],
    display: Option<Display>,
    frame: Option<Frame>,
    input: Option<super::input::Input>,
    /// Headless runs never open a display; autonomy starts on load completion.
    headless: bool,
    observer: super::observer::Observer,
    gear: super::gear::Gear,
    /// Remote Manders brain link; inert unless MANDERS_URL is set.
    manders: super::manders::MandersLink,
    /// Last server-confirmed inventory while alive, attached to death outcomes.
    last_alive_inventory: std::collections::BTreeMap<String, u32>,
    /// Compact terminal result of the last movement skill, carried in the
    /// observation so the brain sees the same confirmed items or failure
    /// reason that the outcome record reports.
    last_skill_outcome: Option<serde_json::Value>,
    /// CPU-only, flag-gated keyframe capture of the client's own world state.
    keyframer: super::keyframe::Keyframer,
    voxel_view: super::voxel::VoxelView,
    observer_world: super::observer_world::ObserverWorld,
    storage: Arc<crate::storage::StorageManager>,
    /// One keep-inventory command attempt per session, and whether the
    /// server's answer (rule broadcast or silence) has been journaled.
    keep_inventory_settled: bool,
    movement: super::movement::Movement,
    life: super::life::Life,
    playing: bool,
    frames_presented: u64,
    reported_frames: u64,
    last_render: Option<(usize, f64, poulygon::platform::Metrics)>,
    overlay: super::overlay::Overlay,
    text_bytes: Vec<u8>,
    escape_sequence: u8,
    text_error: String,
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

impl Game {
    /// Attribute emergency input to the reflex under the interrupted decision ID.
    fn receipt_for_reflex(&mut self, now: Duration, alive: bool) {
        use super::gear::{contract_v3, menu};
        use serde_json::json;
        let reason = self.gear.reflex_reason().filter(|_| alive && self.observer.enabled && self.playing);
        if let Some((mut previous, proposal)) = self.reflex_receipt.take() {
            if reason.is_some() && previous.params["hazard"] == json!(reason)
                && self.gear.active_decision.is_none() {
                self.reflex_receipt = Some((previous, proposal));
                return;
            }
            previous.succeeded = reason.is_none() && alive && self.playing && self.observer.enabled;
            let status = if previous.succeeded { "succeeded" } else { "failed" };
            let blocker = (!previous.succeeded).then(|| if alive {"interrupted".to_owned()} else {"death".to_owned()});
            let mut outcome = self.gear.decision_record(&previous, status, blocker, &self.player);
            outcome["model_proposal"] = proposal;
            outcome["execution_source"] = json!("survival_reflex");
            outcome["executed_params"] = json!(previous.params);
            let mut frame = contract_v3::skill_terminal_frame(&outcome,&self.player,None,None,None);
            frame["execution_source"] = json!("survival_reflex");
            self.manders.telemetry_frame(frame);
            self.manders.outcome_message(outcome);
        }
        let Some(reason) = reason else { return };
        let original = self.gear.active_decision.take();
        if original.as_ref().is_some_and(|a| {
            matches!(a.choice.as_str(), "hunt_animals" | "forage_food")
        }) {
            self.gear.release_hunt_owner("superseded_by_survival_reflex", now);
        }
        let proposal = original.as_ref().map(|a| json!({"choice":a.choice,"params":a.params,
            "decision_id":a.decision_id,"answered_observation_seq":a.answered_observation_seq}));
        let epoch = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_or(0.,|d| d.as_secs_f64());
        let active = menu::ActiveDecision {
            choice: if reason=="creeper_fuse" {"flee"} else {"self_preservation"}.to_owned(),
            params: [("hazard".to_owned(),json!(reason)), ("survival_head".to_owned(),json!("flee")),
                ("survival_skill".to_owned(),json!(if reason=="creeper_fuse" {"flee"} else {"self_preservation"}))].into_iter().collect(),
            decision_id: original.as_ref().and_then(|a| a.decision_id.clone())
                .or_else(|| Some(format!("reflex-{}",now.as_nanos()))),
            answered_observation_seq: original.as_ref().and_then(|a| a.answered_observation_seq),
            started_epoch: epoch, started_at: now, timeout: Duration::MAX,
            started_feet: self.movement.feet().unwrap_or(self.position),
            before_health: self.gear.health_fraction,
            before_hunger: self.gear.menu_state.hunger,
            before_inventory: menu::inventory_snapshot(&self.player),
            before_monument_placed: self.gear.campaign.monument_placed,
            pinned_target: None, started_emitted: true, succeeded: false, failure_reason: None,
        };
        let mut frame = contract_v3::skill_started_frame(&active, &self.player);
        frame["execution_source"] = json!("survival_reflex");
        frame["executed_skill"] = json!(active.choice);
        frame["executed_params"] = json!(active.params);
        frame["model_proposal"] = json!(proposal);
        self.manders.telemetry_frame(frame);
        self.reflex_receipt = Some((active,json!(proposal)));
    }

    /// Begin a menu decision. A `continue` keeps the running choice, and
    /// re-picking the active choice never restarts it. An explicit different
    /// pick supersedes the previous choice with a `failed:superseded` record,
    /// then emits `started` once for the new choice.
    fn start_menu_decision(
        &mut self,
        choice: &str,
        params: std::collections::BTreeMap<String, serde_json::Value>,
        decision_id: Option<String>,
        answered_observation_seq: Option<u64>,
        expires_ms: u64,
        now: Duration,
        feet: [f32; 3],
    ) {
        if choice == "continue" {
            return;
        }
        // One hunt owner holds the tick from the entity-id target lock until
        // the server-confirmed drops are picked up. Emergency choices and the
        // dusk return still take the tick; the hunt owner logs the hold.
        if self.gear.hunt_owner_holds_tick(now)
            && !(choice == "go_home" && self.gear.go_home_is_urgent(now))
            && !matches!(
                choice,
                "flee"
                    | "fight"
                    | "hide"
                    | "heal"
                    | "eat"
                    | "rest"
                    | "sleep_in_bed"
                    | "self_preservation"
                    | "unstuck"
                    | "place_bed"
                    | "dig_out"
            )
        {
            self.gear.events.push(serde_json::json!({
                "kind": "hunt_owner_hold",
                "next_choice": choice,
            }));
            tracing::info!(next_choice = choice, "Holding hunt owner through a brain pick");
            return;
        }
        // A served hunt or forage trip keeps the tick until its executor
        // finishes (kill, pickup, lost or unreachable target) or its timeout.
        // The brain re-serves go_home or craft within seconds, so without this
        // hold every started hunt_animals decision dies as superseded, whether
        // it is a food hunt or a bed-wool hunt. Emergencies and the dusk return
        // still take the tick, and that preemption is logged with what it
        // displaced; the hold itself logs the choice it held back.
        let held = self.gear.active_decision.as_ref().filter(|active| {
            matches!(active.choice.as_str(), "hunt_animals" | "forage_food")
                && now.saturating_sub(active.started_at) < Duration::from_secs(30)
        });
        if let Some(active) = held {
            // A routine `go_home` in safe daylight no longer ends a held
            // hunt by name. It takes the tick at once only when a return
            // is urgent (night or dusk, the dusk return, low health, a
            // hostile in reach, or a player attacker); otherwise the hold
            // keeps the hunt and logs the pick it held back, and the
            // served `go_home` runs when the hunt ends or its bound ends.
            let emergency = matches!(
                choice,
                "flee"
                    | "fight"
                    | "hide"
                    | "heal"
                    | "eat"
                    | "rest"
                    | "sleep_in_bed"
                    | "self_preservation"
                    | "unstuck"
                    | "place_bed"
                    | "dig_out"
            ) || (choice == "go_home" && self.gear.go_home_is_urgent(now));
            if emergency {
                self.gear.events.push(serde_json::json!({
                    "kind": "hunt_trip_hold_released",
                    "reason": "emergency_choice",
                    "next_choice": choice,
                    "active_choice": active.choice,
                    "decision_id": active.decision_id,
                }));
                tracing::info!(
                    next_choice = choice,
                    active_choice = active.choice.as_str(),
                    "Recorded emergency preemption of a hunt trip hold"
                );
            } else {
                self.gear.events.push(serde_json::json!({
                    "kind": "food_trip_hold",
                    "next_choice": choice,
                    "active_choice": active.choice,
                    "decision_id": active.decision_id,
                }));
                tracing::info!(next_choice = choice, "Holding a served food trip through a brain pick");
                return;
            }
        }
        if let Some(active) = self.gear.active_decision.as_ref()
            && active.choice == "go_home"
            && self.gear.dusk_return_active
            && matches!(
                choice,
                "hunt_animals"
                    | "forage_food"
                    | "collect_drops"
                    | "gather_wood"
                    | "explore"
                    | "follow_route"
                    | "build_shelter"
                    | "mine"
                    | "work_on_monument"
                    | "craft"
            )
        {
            self.gear.events.push(serde_json::json!({
                "kind": "dusk_go_home_hold",
                "next_choice": choice,
                "decision_id": active.decision_id,
            }));
            tracing::info!(next_choice = choice, "Holding go_home through the pre-dusk return window");
            return;
        }
        if let Some(active) = self.gear.active_decision.as_ref()
            && active.choice == "gather_wood"
            && now.saturating_sub(active.started_at) < Duration::from_secs(90)
            && !matches!(
                choice,
                "flee"
                    | "fight"
                    | "hide"
                    | "heal"
                    | "eat"
                    | "rest"
                    | "sleep_in_bed"
                    | "self_preservation"
                    | "unstuck"
                    | "place_bed"
                    | "dig_out"
            )
            && !(choice == "go_home"
                && (self.gear.menu_state.night || self.gear.menu_state.storm))
            // A bed-wool hunt is the other half of the same bed the wood
            // trip feeds: without wool the gathered planks cannot become
            // a bed, so a served wool hunt may take over a fresh wood trip.
            // A live food target does the same for a starving player.
            && !(choice == "hunt_animals"
                && matches!(
                    params.get("kind").and_then(|v| v.as_str()),
                    Some("bed_wool" | "food")
                ))
        {
            return;
        }
        // A re-serve of the material trip already running is not a new
        // trip: adopting it as a fresh decision reset the hunt and gather
        // run state every few seconds, so wool hunts ended within seconds
        // without ever reaching a sheep. Keep the running decision; the
        // model stays the decision-maker because it asked for this trip.
        // This sits above the generic same-choice return so the keep is
        // logged. A different choice (night holds such as hide, rest and
        // go_home, or emergency flee, fight and self_preservation) is not
        // the same string, so it still falls through and supersedes.
        if matches!(choice, "hunt_animals" | "gather_wood")
            && self
                .gear
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == choice)
        {
            tracing::info!(
                choice,
                position = ?feet,
                "Material trip re-serve kept, running trip continues"
            );
            return;
        }
        if self
            .gear
            .active_decision
            .as_ref()
            .is_some_and(|active| active.choice == choice)
        {
            return;
        }
        if choice == "hunt_animals"
            && self
                .gear
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "gather_wood")
        {
            tracing::info!(
                position = ?feet,
                wool_held = super::gear::health::wool_of_one_colour(&self.player),
                "Bed wool hunt supersedes a wood trip"
            );
        }
        if let Some(prev) = self.gear.active_decision.take()
            && prev.decision_id != decision_id
        {
            if matches!(prev.choice.as_str(), "hunt_animals" | "forage_food") {
                self.gear.release_hunt_owner(&format!("superseded_by_{choice}"), now);
            }
            if prev.choice == "explore" {
                // The brain record for a superseded explore has no end
                // position or view; log both here so the run is readable.
                tracing::info!(
                    feet = ?feet,
                    started_feet = ?prev.started_feet,
                    moved = horizontal(prev.started_feet, feet),
                    tree_cells = self.gear.menu_state.tree_cells.len(),
                    animals = self.gear.menu_state.animals.len(),
                    next_choice = choice,
                    "Pathfind explore superseded"
                );
            }
            let record =
                self.gear
                    .decision_record(&prev, "failed", Some("superseded".to_owned()), &self.player);
            if prev.choice == "craft" && self.gear.fixture_placement_pending() {
                // Hold this record until the placement it sent settles.
                // Settlement pushes it into menu_outcomes for the normal
                // terminal reporting path.
                self.gear.hold_fixture_outcome(record);
            } else {
                self.manders.telemetry_frame(
                    super::gear::contract_v3::skill_terminal_frame(
                        &record,
                        &self.player,
                        None,
                        self.gear.last_craft_ack.as_ref(),
                        None,
                    ),
                );
                self.manders.outcome_message(record);
            }
        }
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.);
        let timeout = super::gear::menu::timeout_for(
            choice,
            &params,
            &self.gear.menu_state,
            feet,
            &self.player,
        );
        let active = super::gear::menu::ActiveDecision {
            choice: choice.to_owned(),
            params,
            decision_id: decision_id.clone(),
            answered_observation_seq,
            started_epoch: epoch,
            started_at: now,
            timeout,
            started_feet: feet,
            before_health: self.gear.health_fraction,
            before_hunger: self.player.facts.hunger().map(|h| {
                f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
            }),
            before_inventory: super::gear::menu::inventory_snapshot(&self.player),
            before_monument_placed: self.gear.campaign.monument_placed,
            pinned_target: None,
            started_emitted: true,
            succeeded: false,
            failure_reason: None,
        };
        self.gear.last_placed_block = None;
        self.gear.last_craft_ack = None;
        let mut started = self.gear.decision_record(&active, "started", None, &self.player);
        started["expires_in_ms"] = serde_json::json!(expires_ms);
        self.manders.telemetry_frame(
            super::gear::contract_v3::skill_started_frame(&active, &self.player),
        );
        self.manders.outcome_message(started);
        self.gear.active_decision = Some(active);
    }

    /// Log and remember the terminal result of one brain choice before
    /// sending its outcome record to the brain.
    fn record_terminal_outcome(&mut self, outcome: &serde_json::Value) {
        let choice = outcome["choice"].as_str().unwrap_or("unknown");
        let status = outcome["status"].as_str().unwrap_or("failed");
        let reason = outcome["reason"].as_str();
        let confirmed = &outcome["server_confirmed_items"];
        let summary = serde_json::json!({
            "choice": choice,
            "status": status,
            "reason": reason,
            "server_confirmed_items": confirmed,
            "decision_id": outcome["decision_id"],
            "ended_at": outcome["ended_at"],
        });
        tracing::info!(
            %choice, %status, reason = reason.unwrap_or("none"),
            items = %confirmed, "Skill outcome recorded"
        );
        if matches!(choice, "fight" | "flee" | "hide" | "unstuck" | "torch_placing" | "self_preservation") {
            eprintln!("Survival outcome choice={choice} status={status} reason={}", reason.unwrap_or("none"));
        }
        self.last_skill_outcome = Some(summary);
    }

    /// Emit terminal outcome records for failed or expired decisions. Running
    /// choices are given a bounded lifetime; exhausting it fails with timeout.
    fn emit_menu_outcomes(&mut self, now: Duration, feet: [f32; 3], alive: bool) {
        if !alive {
            self.abort_menu_decision("died", feet);
            return;
        }
        let expired = !self.gear.sleeping()
            && self
                .gear
                .active_decision
                .as_ref()
                .is_some_and(|active| now.saturating_sub(active.started_at) > active.timeout);
        // A craft that sent a fixture placement reports no outcome until
        // that placement settles from terrain (settle runs each frame
        // before this call and clears the pending record when it does).
        if expired && self.gear.fixture_placement_pending() {
            return;
        }
        if expired {
            let Some(active) = self.gear.active_decision.take() else {
                return;
            };
            let mut failed = active.clone();
            failed.succeeded = false;
            failed.failure_reason = Some("timeout".to_owned());
            let record = self
                .gear
                .decision_record(&failed, "failed", Some("timeout".to_owned()), &self.player);
            self.record_terminal_outcome(&record);
            self.manders.telemetry_frame(
                super::gear::contract_v3::skill_terminal_frame(
                    &record,
                    &self.player,
                    None,
                    self.gear.last_craft_ack.as_ref(),
                    None,
                ),
            );
            self.manders.outcome_message(record);
        }
    }

    fn abort_menu_decision(&mut self, reason: &str, _feet: [f32; 3]) {
        if let Some(active) = self.gear.active_decision.take() {
            let mut failed = active.clone();
            failed.succeeded = false;
            failed.failure_reason = Some(reason.to_owned());
            let mut record = self.gear.decision_record(
                &failed,
                "failed",
                Some(reason.to_owned()),
                &self.player,
            );
            self.record_terminal_outcome(&record);
            let pre_death = (reason == "died").then_some(&self.last_alive_inventory);
            if let Some(inv) = pre_death {
                record["inventory_before_death"] = serde_json::json!(inv);
                if let Some(before) = record.get_mut("before").and_then(|v| v.as_object_mut()) {
                    before.insert("inventory".to_owned(), serde_json::json!(inv));
                }
            }
            self.manders.telemetry_frame(
                super::gear::contract_v3::skill_terminal_frame(
                    &record,
                    &self.player,
                    None,
                    self.gear.last_craft_ack.as_ref(),
                    pre_death,
                ),
            );
            self.manders.outcome_message(record);
        }
    }

    /// `continue` with no active choice hands control to the local rules,
    /// reported as a fallback decision rather than a brain choice.
    fn emit_local_rules_outcome(&self, _now: Duration) {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.);
        let inv = super::gear::menu::inventory_snapshot(&self.player);
        let health = self.gear.health_fraction;
        let hunger = self
            .player
            .facts
            .hunger()
            .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.0));
        self.manders.outcome_message(serde_json::json!({
            "kind": "outcome",
            "choice": "continue",
            "params": {},
            "status": "fallback",
            "reason": "local_rules",
            "started_at": epoch,
            "ended_at": epoch,
            "duration_seconds": 0.,
            "before": {"health": health, "hunger": hunger, "inventory": inv},
            "after": {"health": health, "hunger": hunger, "inventory": inv},
            "delta": {"health": 0, "hunger": 0, "inventory": {}},
        }));
    }

    /// Emit a mechanical-fallback outcome when no usable brain decision exists.
    fn emit_fallback_outcome(&self, choice: &str, reason: &str, now: Duration) {
        let epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.);
        let inv = super::gear::menu::inventory_snapshot(&self.player);
        let health = self
            .gear
            .health_fraction;
        let hunger = self.player.facts.hunger().map(|h| {
            f32::from(h.current()) / f32::from(h.maximum()).max(1.0)
        });
        self.manders.outcome_message(serde_json::json!({
            "kind": "outcome",
            "choice": choice,
            "params": {},
            "status": "fallback",
            "reason": reason,
            "started_at": epoch,
            "ended_at": epoch,
            "duration_seconds": 0.,
            "before": {"health": health, "hunger": hunger, "inventory": inv},
            "after": {"health": health, "hunger": hunger, "inventory": inv},
            "delta": {"health": 0, "hunger": 0, "inventory": {}},
        }));
        let _ = now;
    }

    /// Emits one bounded keyframe from the client's own published world state.
    /// Everything is gated by `POULYGON_KEYFRAMES=1`; without it this is a no-op.
    fn maybe_keyframe(
        &mut self,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        life: &super::life::LocalLifeSnapshot,
        objective: &str,
    ) {
        use super::keyframe::{Trigger, ViewInput};
        if !super::keyframe::Keyframer::enabled()
            || !self.manders.enabled()
            || self.display.is_some()
        {
            return;
        }
        let damage = self.movement.retaliation.last_damage().map(|d| d.at.as_secs());
        let preferred = match life.life_state {
            super::life::LifeState::Dead => Trigger::Death,
            super::life::LifeState::RespawnSearch | super::life::LifeState::RespawnCompleting => {
                Trigger::Respawn
            }
            _ if self.gear.campaign.monument_placed > 0 => Trigger::Placed,
            _ => Trigger::Periodic,
        };
        let now = web_time::Instant::now();
        let Some(trigger) = self
            .keyframer
            .should_capture(now, preferred, damage, objective)
        else {
            return;
        };
        let sites = self.progress.map_sites();
        let point = |v: &serde_json::Value| -> Option<[f32; 3]> {
            let a = v.as_array()?;
            if a.len() < 3 {
                return None;
            }
            Some(std::array::from_fn(|i| a[i].as_f64().unwrap_or(0.) as f32))
        };
        let home = point(&sites["home"]).or_else(|| point(&sites["spawn"]));
        let death = sites["deaths"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(point);
        let goal = self
            .observer
            .work_goal
            .or(self.observer.retreat_goal);
        let feet = self.movement.feet().unwrap_or(self.position);
        let actors: Vec<_> = self.stream.authority().remote_actors().collect();
        let input = ViewInput {
            stream: &self.stream,
            collisions,
            feet,
            yaw_deg: self.rotation[1],
            pitch_deg: self.rotation[0],
            health: self
                .ui
                .hud()
                .health()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.))
                .unwrap_or(0.),
            objective,
            goal,
            home,
            death,
            actors,
        };
        let (session, seq, epoch) = self.manders.identity();
        let captured_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.);
        if let Some(frame) = self.keyframer.capture(
            &session,
            seq,
            &epoch,
            captured_at,
            trigger,
            &input,
        ) {
            self.manders.keyframe(frame);
        }
    }

    fn ingress(&mut self, network: &NetworkHandle<()>, ingress: WorldIngress) -> Result<()> {
        anyhow::ensure!(
            ingress.identity().0 == 1,
            "Ingress belongs to another session"
        );
        match ingress {
            WorldIngress::Event(event) => {
                network.record_readiness_event_consumed(&event.event);
                let sequence = event.sequence.get();
                match &event.event {
                    protocol::WorldEvent::Inventory(inventory) => {
                        self.gear.inventory_reply(inventory);
                        client_runtime::inventory::route_inventory_ingress(
                            &mut self.player,
                            &mut self.ui,
                            event,
                        )
                        .map_err(|e| anyhow::anyhow!("Inventory admission: {e:?}"))?;
                        self.stream.commit(sequence)?;
                    }
                    _ => {
                        if matches!(
                            event.event,
                            protocol::WorldEvent::ItemActor(protocol::ItemActorEvent::Registry(_))
                        ) {
                            client_runtime::inventory::route_item_registry_ingress(
                                &mut self.player,
                                &mut self.ui,
                                &event,
                            )
                            .map_err(|e| anyhow::anyhow!("Inventory admission: {e:?}"))?;
                        }
                        if matches!(event.event, protocol::WorldEvent::GameRules(_)) {
                            client_runtime::inventory::route_crafting_rules_ingress(
                                &mut self.player,
                                &mut self.ui,
                                &event,
                            )
                            .map_err(|e| anyhow::anyhow!("Inventory admission: {e:?}"))?;
                        }
                        self.stream.submit(sequence, event.event)?;
                    }
                }
            }
            WorldIngress::LevelChunk {
                sequence,
                event,
                payload,
                ..
            } => {
                network.record_level_chunk_consumed();
                self.stream
                    .submit_level_chunk_bytes(sequence.get(), event, payload)?;
            }
            WorldIngress::FastTransferBarrier { .. } => {
                bail!("A world transfer requires a new native session")
            }
        }
        Ok(())
    }

    fn requests(&mut self, network: &NetworkHandle<()>) -> Result<()> {
        let center = [
            (self.position[0].floor() as i32).div_euclid(16),
            0,
            (self.position[2].floor() as i32).div_euclid(16),
        ];
        if let Some(batch) = self.stream.prepare_sub_chunk_request(
            center,
            client_runtime::ingress::OUTBOUND_SEND_BUDGET_PER_FRAME,
        ) {
            let packet = protocol::request_sub_chunks(
                batch.receipt.dimension,
                batch.center,
                batch.receipt.members.iter().map(|member| member.position),
            )?;
            match network.send_sub_chunk_request(batch.receipt.clone(), packet) {
                Ok(()) => self
                    .stream
                    .record_sub_chunk_request_transport_pending(&batch),
                Err(error) => {
                    let closed = error.is_closed();
                    self.stream
                        .retry_sub_chunk_request_front(batch)
                        .map_err(|_| {
                            anyhow::anyhow!("Could not retain the unsent terrain request")
                        })?;
                    anyhow::ensure!(!closed, "The terrain request channel closed");
                }
            }
        }
        Ok(())
    }

    fn draw(
        &mut self,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        elapsed: Duration,
    ) -> Result<bool> {
        if self.headless {
            return Ok(true);
        }
        if self.scene.storage_bytes() == 0 {
            return Ok(true);
        }
        if self.display.is_none() {
            let display = Display::open().map_err(anyhow::Error::msg)?;
            self.frame = Some(Frame::new(display.indexed_capacity()));
            self.input = Some(super::input::Input::open()?);
            self.display = Some(display);
        }
        let display = self.display.as_mut().context("Missing display")?;
        let frame = self.frame.as_mut().context("Missing frame")?;
        let prepare_started = Instant::now();
        let aspect = display.width as f32 / display.height as f32;
        let view = camera(self.rotation, aspect);
        let lighting = self
            .environment
            .directional_light(self.stream.current_dimension());
        let terrain_matrix = self.scene.prepare_gpu(
            display,
            frame,
            view,
            self.position.map(f64::from),
            &self.stream,
        )?;
        self.players
            .draw(frame, &self.stream, self.position, view, lighting)?;
        let mining = self.movement.mining_target();
        self.props.draw(
            frame,
            &self.stream,
            collisions,
            self.position,
            view,
            lighting,
            elapsed,
            mining,
            self.movement.mining_progress().is_some(),
        )?;
        if let Some((cell, face)) = mining {
            super::held::target(frame, cell, face, self.position, view)?;
        }
        self.environment
            .lighting(display, self.stream.current_dimension());
        self.environment.draw(
            frame,
            &self.stream,
            self.position,
            self.rotation[1],
            camera(self.rotation, display.width as f32 / display.height as f32),
        )?;
        let held_name = |slot: u8| {
            self.player
                .presented_hotbar_stack(slot)
                .and_then(|stack| self.stream.authority().canonical_item_stack(stack))
                .and_then(|item| item.identifier)
                .map(|id| {
                    id.strip_prefix("minecraft:")
                        .unwrap_or(&id)
                        .replace('_', " ")
                })
                .unwrap_or_default()
        };
        let selected = self
            .player
            .inventory
            .selected_hotbar_slot(self.player.facts.player_game_mode());
        let hud_life = super::life::LocalLifeSnapshot::from_state(
            &self.ui,
            &self.life,
            self.movement.respawn_phase(),
        );
        let mut status: String = if !self.text_error.is_empty() {
            self.text_error.clone()
        } else if let Some(life_status) = hud_life.status_banner(&self.ui, &self.life) {
            life_status
        } else if self
            .movement
            .defense_label(&self.stream)
            .starts_with("Defending")
        {
            self.movement.defense_label(&self.stream)
        } else if self.gear.enabled {
            self.gear
                .feedback(&self.observer.status, self.movement.mining_progress())
        } else if self.observer.enabled {
            self.observer
                .status
                .split(" | ")
                .next()
                .unwrap_or_default()
                .into()
        } else {
            String::new()
        };
        if self.storage.pressure() == crate::storage::Pressure::Warn {
            status = if status.is_empty() {
                "Storage warn".into()
            } else {
                format!("Storage warn | {status}")
            };
        }
        let (goal_header, goal_step, goal_summary, goal_paused) =
            if self.gear.enabled && self.text_error.is_empty() {
                let (step, paused) = self.gear.campaign.hud_step(&status);
                (
                    self.gear.campaign.hud_header(),
                    step,
                    self.gear.campaign.hud_summary(),
                    paused,
                )
            } else {
                (String::new(), String::new(), String::new(), false)
            };
        let mut hud = super::overlay::Hud {
            health: self
                .ui
                .hud()
                .health()
                .map(|v| f32::from(v.current()) / f32::from(v.maximum()).max(1.)),
            hunger: self
                .ui
                .hud()
                .hunger()
                .map(|v| f32::from(v.current()) / f32::from(v.maximum()).max(1.)),
            selected,
            slots: std::array::from_fn(|slot| super::overlay::Slot {
                name: held_name(slot as u8),
                count: self
                    .player
                    .presented_hotbar_stack(slot as u8)
                    .map_or(0, |stack| u32::from(stack.count)),
            }),
            defense: self.movement.retaliation.enabled,
            automatic: self.observer.enabled,
            gathering: self.gear.enabled,
            mining: self.movement.mining_progress(),
            status,
            goal_header,
            goal_step,
            goal_summary,
            goal_paused,
            outfit: self.gear.outfit_badges(&self.player),
            waypoint: self
                .waypoint
                .as_ref()
                .map(|waypoint| {
                    waypoint.describe(
                        self.movement.feet().unwrap_or(self.position),
                        self.stream.current_dimension(),
                    )
                })
                .unwrap_or_default(),
            chat: self
                .ui
                .chat_focused()
                .then(|| self.ui.chat_editor().as_str().to_owned()),
            ..Default::default()
        };
        for message in self
            .ui
            .chat()
            .messages()
            .iter()
            .rev()
            .take(if self.ui.chat_focused() { 3 } else { 1 })
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
        {
            hud.messages.push(format!(
                "{}{}{}",
                message.source.as_deref().unwrap_or(""),
                if message.source.is_some() { ": " } else { "" },
                message.message
            ));
        }
        if hud_life.is_alive_playable() && !self.ui.chat_focused() {
            let held_label = selected.map(&held_name);
            super::held::draw(
                frame,
                [display.width, display.height],
                display.height as f32 - 20.,
                self.movement.swing_progress(),
                held_label.as_deref(),
                self.hand_palette,
            )?;
        }
        self.overlay.prepare(display.width, display.height, &hud)?;
        tracing::debug!(
            terrain_vertices = frame.index_count(),
            visible_chunks = self.scene.visible_meshes(),
            "Native terrain frame prepared"
        );
        self.overlay
            .append(frame, display.width, display.height)
            .context("Native text frame capacity")?;
        if let Some(waypoint) = &self.waypoint {
            waypoint.draw(
                frame,
                [display.width, display.height],
                self.movement.feet().unwrap_or(self.position),
                self.rotation[1],
                self.stream.current_dimension(),
            )?;
        }
        let prepare_ms = prepare_started.elapsed().as_secs_f64() * 1000.0;
        let (status, timing) = display
            .scene(frame, terrain_matrix)
            .map_err(anyhow::Error::msg)?;
        if status == 0 {
            return Ok(false);
        }
        anyhow::ensure!(status == 1, "Native presentation stopped ({status})");
        self.scene.presented(&mut self.stream, Instant::now())?;
        self.frames_presented += 1;
        self.last_render = Some((frame.index_count(), prepare_ms, timing));
        Ok(true)
    }
}

fn camera([pitch, yaw]: [f32; 2], aspect: f32) -> [[f32; 4]; 4] {
    let (sy, cy) = yaw.to_radians().sin_cos();
    let (sp, cp) = pitch.to_radians().sin_cos();
    let scale = 1.0 / (70_f32.to_radians() * 0.5).tan();
    let near = 0.05;
    let far = 256.0;
    let depth = (far + near) / (far - near);
    let forward = [-sy * cp, -sp, cy * cp];
    let right = [-cy, 0.0, -sy];
    let up = [-sy * sp, cp, cy * sp];
    let mut matrix = [[0.0; 4]; 4];
    for i in 0..3 {
        matrix[i] = [
            right[i] * scale / aspect,
            up[i] * scale,
            forward[i] * depth,
            forward[i],
        ];
    }
    matrix[3][2] = -2.0 * far * near / (far - near);
    matrix
}
