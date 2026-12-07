//! Shared local attack and server actor-status sound presentation.
use super::{
    echo::{EchoOrigin, EchoSubject},
    engine::{AudioEngine, SoundRequest},
    systems::ACTOR_ECHO_SECONDS,
};
use client_world::ActorStatusNotice;
use protocol::{ActorKind, ActorStatusKind};
const PLAYER: &str = assets::facts::VanillaEntity::Player.identifier();
/// Height fraction used for an actor's head sound origin.
const HEAD_HEIGHT_FRACTION: f32 = 0.9;

/// The local player's attack sound, voiced on the frame the attack is sent. Servers send
/// it only to other players, so no server copy is expected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "ecs", derive(bevy::prelude::Message))]
pub struct LocalAttackCue {
    /// The player's level sound event, such as `attack.strong`.
    pub event: &'static str,
}

/// Voices admitted local attacks through the shared sound bank.
pub fn drive_attack_cues(
    cues: impl IntoIterator<Item = LocalAttackCue>,
    world: crate::observations::WorldObservation<'_>,
    position: [f32; 3],
    engine: &mut AudioEngine,
) {
    use actor_animation::AnimatedActor;
    let silent = world.stream.is_none_or(|stream| {
        stream
            .authority()
            .actor(stream.local_player_runtime_id())
            .is_some_and(|actor| actor.flag(protocol_ids::ActorFlag::Silent.wire_value()))
    });
    if silent {
        return;
    }
    for cue in cues {
        if let Some(request) = engine
            .bank()
            .and_then(|bank| attack_request(bank.tables(), cue, position))
        {
            engine.enqueue(request);
        }
    }
}

/// The player's sound for an attack cue at `position`.
pub(crate) fn attack_request(
    tables: &assets::SoundEventTables,
    cue: LocalAttackCue,
    position: [f32; 3],
) -> Option<SoundRequest> {
    let route = tables.entity(PLAYER, cue.event, None)?;
    Some(
        SoundRequest::new(route.sound)
            .with_ranges(route.volume, route.pitch)
            .at(position),
    )
}

/// Hurt or death sound of `identifier` for a status `notice`, from the actor's head.
pub(crate) fn status_request(
    tables: &assets::SoundEventTables,
    identifier: &str,
    class: assets::facts::entity::NativeEntityClass,
    notice: &ActorStatusNotice,
) -> Option<(&'static str, SoundRequest)> {
    let event = match notice.kind {
        ActorStatusKind::Hurt | ActorStatusKind::HurtWithoutDamage => "hurt",
        ActorStatusKind::Death
            if class == assets::facts::entity::NativeEntityClass::EnderDragon =>
        {
            return None;
        }
        ActorStatusKind::Death => "death",
        _ => return None,
    };
    let route = tables.entity(identifier, event, None)?;
    let mut head = notice.position;
    head[1] += notice.height.unwrap_or(0.0).max(0.0) * HEAD_HEIGHT_FRACTION;
    let request = SoundRequest::new(route.sound)
        .with_ranges(route.volume, route.pitch)
        .at(head);
    Some((event, request))
}

/// Splash a fishing hook plays from itself when a fish bites; a silent hook stays quiet.
pub(crate) fn fishing_bite_request(
    tables: &assets::SoundEventTables,
    notice: &ActorStatusNotice,
) -> Option<SoundRequest> {
    let hook = notice.fishing.as_ref()?;
    if notice.kind != ActorStatusKind::FishHookBite || hook.silent {
        return None;
    }
    let route = tables.entity(&hook.identifier, super::route::SPLASH_EVENT, None)?;
    Some(
        SoundRequest::new(route.sound)
            .with_ranges(route.volume, route.pitch)
            .at(notice.position),
    )
}

/// Voices every actor's hurt/death status and a fishing hook's bite.
pub fn drive_actor_audio(
    world: crate::observations::WorldObservation<'_>,
    notices: &[ActorStatusNotice],
    engine: &mut AudioEngine,
) {
    let Some(stream) = world.stream.as_ref() else {
        return;
    };
    if !engine.has_bank() {
        return;
    }
    let local = stream.local_player_runtime_id();
    for notice in notices {
        // Native plays the bite locally with no server copy to pair, so it bypasses the echo
        // ledger. The notice carries the hook's identifier, so a hook removed in the same batch
        // still splashes.
        if let Some(request) = engine
            .bank()
            .and_then(|bank| fishing_bite_request(bank.tables(), notice))
        {
            engine.enqueue(request);
            continue;
        }
        let (identifier, unique_id, class) = if notice.runtime_id == local {
            (
                PLAYER,
                stream.authority().local_player_unique_id(),
                assets::facts::entity::NativeEntityClass::Player,
            )
        } else {
            let Some(actor) = stream.authority().actor(notice.runtime_id) else {
                continue;
            };
            let identifier = match &actor.kind {
                ActorKind::Player { .. } => PLAYER,
                ActorKind::Entity { identifier } => identifier.as_ref(),
            };
            (identifier, actor.unique_id, actor.entity_fact.native_class)
        };
        let Some((event, request)) = engine
            .bank()
            .and_then(|bank| status_request(bank.tables(), identifier, class, notice))
        else {
            continue;
        };
        let subject = EchoSubject::Actor(unique_id);
        if engine.admit_echo(EchoOrigin::Client, event, subject, ACTOR_ECHO_SECONDS) {
            engine.enqueue(request);
        }
    }
}
