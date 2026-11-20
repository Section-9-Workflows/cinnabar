//! Applies the committed UI lane before reading player controls.
use chunk_pipeline::WorldStream;
use client_ui::ui_runtime::UiRuntimeError;
use client_ui::ui_runtime::{SequencedLocalAttributes, SequencedUiEvent, UiRuntime};
use client_world::CommittedUiEvent;
use player_state::PlayerState;

pub fn apply(
    stream: &mut WorldStream,
    player: &mut PlayerState,
    ui: &mut UiRuntime,
    millis: u64,
) -> Result<(), UiRuntimeError> {
    let session = ui.session_id();
    let epoch = stream.form_dimension_epoch();
    player
        .facts
        .synchronize_local_abilities(session, Some(stream.biome_tint_identity().stream()));
    ui.synchronize_crafting_frontier(
        player,
        session,
        Some((
            stream.biome_tint_identity().stream(),
            epoch,
            stream.inventory_committed_through(),
        )),
    );
    ui.note_stream_dimension(stream.current_dimension());
    ui.server_forms_mut().synchronize_epoch(session, epoch);
    ui.command_block_mut().synchronize_epoch(epoch);
    ui.session.experiences.epoch = epoch;
    ui.refresh_raw_text_identities(
        |id| stream.authority().actor_display_name(id),
        stream.authority().player_list_usernames(),
    );
    ui.session
        .player_roster
        .set_entries(stream.authority().player_list_roster());
    for committed in stream.take_committed_ui() {
        match committed {
            CommittedUiEvent::LocalAbilities {
                sequence,
                stream_identity,
                event,
            } => {
                player
                    .facts
                    .apply_local_abilities(session, stream_identity, sequence, event);
            }
            CommittedUiEvent::Experience { event, .. } => {
                ui.session.experiences.receive(event, millis);
            }
            CommittedUiEvent::Form {
                sequence,
                dimension_epoch,
                event,
            } => {
                if dimension_epoch != epoch {
                    continue;
                }
                let actor = if let protocol::ServerFormModel::NpcDialogue(npc) = &event.model {
                    stream
                        .authority()
                        .actor_by_unique_id(npc.npc_unique_id)
                        .and_then(|a| stream.authority().actor_lifetime(a.runtime_id))
                        .filter(|a| a.spawn_revision <= sequence)
                } else {
                    None
                };
                ui.apply(
                    player,
                    SequencedUiEvent {
                        session_id: session,
                        fifo_sequence: sequence,
                        local_millis: millis,
                        server_tick: None,
                        event: protocol::UiEvent::Form(event),
                    },
                )?;
                if let Some(actor) = actor {
                    let store = ui.server_forms_mut();
                    if let Some(entry) = store.active().filter(|e| e.fifo_sequence() == sequence) {
                        let id = entry.identity;
                        store.bind_npc_actor(id, actor);
                    }
                }
            }
            CommittedUiEvent::OpenCommandBlock {
                dimension_epoch,
                position,
            } => {
                if dimension_epoch == epoch {
                    ui.command_block_mut().request(position);
                }
            }
            CommittedUiEvent::Ui {
                event: protocol::UiEvent::Form(_),
                ..
            } => {}
            CommittedUiEvent::Ui { sequence, event } => {
                if let protocol::UiEvent::Boss(boss) = &event {
                    if stream
                        .authority()
                        .actor_by_unique_id(boss.target_entity_id)
                        .is_none()
                    {
                        continue;
                    }
                }
                ui.apply(
                    player,
                    SequencedUiEvent {
                        session_id: session,
                        fifo_sequence: sequence,
                        local_millis: millis,
                        server_tick: None,
                        event,
                    },
                )?;
            }
            CommittedUiEvent::LocalAttributes {
                sequence,
                server_tick,
                attributes,
            } => {
                ui.apply_local_attributes(
                    player,
                    SequencedLocalAttributes {
                        session_id: session,
                        fifo_sequence: sequence,
                        local_millis: millis,
                        server_tick,
                        attributes,
                    },
                )?;
            }
            CommittedUiEvent::LocalSpawn {
                sequence,
                health,
                ridden_unique_id,
            } => {
                ui.apply_local_spawn(
                    player,
                    SequencedLocalAttributes {
                        session_id: session,
                        fifo_sequence: sequence,
                        local_millis: millis,
                        server_tick: 0,
                        attributes: health,
                    },
                    ridden_unique_id,
                )?;
            }
            CommittedUiEvent::LocalMetadata {
                sequence, metadata, ..
            } => ui.apply_local_metadata(session, sequence, &metadata)?,
            CommittedUiEvent::LocalEffect { sequence, event } => {
                ui.apply_local_effect(session, sequence, event, millis)?
            }
            CommittedUiEvent::LocalMount {
                sequence,
                ridden_unique_id,
            } => ui.apply_local_mount(player, session, sequence, ridden_unique_id)?,
            CommittedUiEvent::LocalTotemActivation { sequence } => {
                ui.activate_totem(player, session, sequence, millis)?
            }
            CommittedUiEvent::LocalRespawnReady { sequence } => {
                ui.apply_respawn_ready(session, sequence, millis)?
            }
            CommittedUiEvent::BlockCrack {
                sequence,
                dimension,
                event,
            } => client_ui::block_cracks::consume_committed_block_crack(
                ui, session, sequence, dimension, event,
            )?,
        }
    }
    ui.drain_pending_inventory(player);
    ui.retain_boss_actors(|id| stream.authority().actor_by_unique_id(id).is_some());
    Ok(())
}
