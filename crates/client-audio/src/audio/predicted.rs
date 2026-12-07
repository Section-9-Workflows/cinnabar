//! Client-predicted sounds tied to local interaction: block hit/break, eating and drinking,
//! the player's own attacks, actor hurt/death status events, and dropped-item pickup.

use std::sync::Arc;

#[cfg(test)]
use super::block::{HIT_INTERVAL, center};
pub use super::block::{LocalBlockCue, MiningAudio};
use bevy::prelude::{Local, Message, MessageReader, MessageWriter, Res, ResMut, Time};
#[cfg(test)]
use client_world::ActorStatusNotice;
#[cfg(test)]
use protocol::ActorStatusKind;

use super::engine::{AudioEngine, SoundRequest};

const PLAYER: &str = assets::facts::VanillaEntity::Player.identifier();
/// Seconds between eating/drinking sounds while an item is in use; needs native measurement.
const CONSUME_INTERVAL: f32 = 0.25;
const SECONDS_PER_TICK: f32 = simulation_clock::TICK_DURATION.as_secs_f32();

/// One bite of the local player's food, in step with its eating sound; particles scatter the
/// item's crumbs from it.
#[derive(Debug, Clone, PartialEq, Eq, Message)]
pub struct LocalEatingCue {
    pub identifier: Arc<str>,
    pub metadata: u32,
}

pub use super::combat::LocalAttackCue;

/// Selects the sound event from the same admitted consumption fact as first-person animation.
pub fn consume_event(consumption: assets::item_use::ItemConsumption) -> Option<&'static str> {
    match consumption {
        assets::item_use::ItemConsumption::Eat => Some("eat"),
        assets::item_use::ItemConsumption::Drink => Some("drink"),
        assets::item_use::ItemConsumption::Honey => Some("drink.honey"),
        assets::item_use::ItemConsumption::Unresolved | assets::item_use::ItemConsumption::None => {
            None
        }
    }
}

/// Whether the admitted use scatters food crumbs through local eating cues.
pub fn predicts_bites(consumption: assets::item_use::ItemConsumption) -> bool {
    matches!(
        actor_animation::consumables::consume_animation(consumption),
        Some(actor_animation::consumables::ConsumeAnimation::Eat)
    )
}

/// Adapts ECS messages to the shared mining sound runtime.
#[allow(clippy::too_many_arguments)]
pub fn drive_block_cues(
    mut cues: MessageReader<LocalBlockCue>,
    time: Res<Time>,
    world: crate::observations::WorldObservation<'_>,
    collisions: Option<&dyn crate::observations::CollisionLookup>,
    survival: Option<&dyn crate::observations::MiningObservation>,
    mut engine: ResMut<AudioEngine>,
    mut mining: Local<MiningAudio>,
) {
    super::block::drive_block_cues(
        cues.read().copied(),
        time.delta_secs(),
        world,
        collisions,
        survival,
        &mut engine,
        &mut mining,
    );
    cues.clear();
}

#[derive(Debug, Default)]
pub struct ConsumeAudio {
    item: Option<Arc<str>>,
    elapsed: f32,
    timer: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsumeCue {
    /// The player sound event of one eating/drinking step.
    Step(&'static str),
    /// The use ran its full duration; food finishes with a burp.
    Finished,
}

impl ConsumeAudio {
    /// Emits crumbs only for an admitted food use with an eating step in this frame.
    fn eating_cue(
        &self,
        consumption: assets::item_use::ItemConsumption,
        metadata: u32,
        cues: &[ConsumeCue],
    ) -> Option<LocalEatingCue> {
        if !predicts_bites(consumption) || !cues.contains(&ConsumeCue::Step("eat")) {
            return None;
        }
        Some(LocalEatingCue {
            identifier: Arc::clone(self.item.as_ref()?),
            metadata,
        })
    }

    /// Advances by `dt` while `item` (identifier, sound event) is in admitted use, completing
    /// every `duration` seconds of continuous use.
    fn advance(
        &mut self,
        item: Option<(Arc<str>, &'static str)>,
        duration: Option<f32>,
        dt: f32,
    ) -> Vec<ConsumeCue> {
        let identifier = item.as_ref().map(|(identifier, _)| Arc::clone(identifier));
        if self.item != identifier {
            *self = Self {
                item: identifier,
                ..Self::default()
            };
        }
        let Some((_, event)) = item else {
            return Vec::new();
        };
        let mut cues = Vec::new();
        self.elapsed += dt;
        self.timer -= dt;
        if self.timer <= 0.0 {
            self.timer = CONSUME_INTERVAL;
            cues.push(ConsumeCue::Step(event));
        }
        if let Some(duration) = duration.filter(|duration| *duration > 0.0)
            // Tolerates frame-sum rounding at an exact tick boundary.
            && self.elapsed >= duration - 1.0e-4
        {
            self.elapsed = (self.elapsed - duration).max(0.0);
            if event == "eat" {
                cues.push(ConsumeCue::Finished);
            }
        }
        cues
    }
}

/// Voices eating and drinking while the server admits the held consumable in use, finishing
/// food with a burp once its pack use duration elapses; each bite of food is also an
/// `eating` cue.
#[allow(clippy::too_many_arguments)]
pub fn drive_consume_audio(
    player_runtime: &player_state::PlayerState,
    time: Res<Time>,
    ui: Option<&client_ui::ui_runtime::UiRuntime>,
    world: crate::observations::WorldObservation<'_>,
    eye: bevy::prelude::Vec3,
    mut engine: ResMut<AudioEngine>,
    mut state: Local<ConsumeAudio>,
    mut eating: MessageWriter<LocalEatingCue>,
) {
    let stream = world.stream.as_ref();
    let using = stream
        .and_then(|stream| stream.authority().actor(stream.local_player_runtime_id()))
        .is_some_and(|actor| actor.is_using_item());
    let admitted = stream.zip(ui).filter(|_| using).and_then(|(stream, _)| {
        let stack = player_runtime.selected_stack()?;
        let profile = stream.authority().item_use_profile(stack.network_id);
        let identifier = stream.authority().canonical_item_stack(stack)?.identifier?;
        Some((
            identifier,
            consume_event(profile.consumption)?,
            profile.ticks?,
            profile.consumption,
        ))
    });
    let duration = admitted
        .as_ref()
        .map(|(_, _, ticks, _)| *ticks as f32 * SECONDS_PER_TICK);
    let consumption = admitted
        .as_ref()
        .map_or_else(Default::default, |(_, _, _, consumption)| *consumption);
    let item = admitted.map(|(identifier, event, _, _)| (identifier, event));
    let cues = state.advance(item, duration, time.delta_secs());
    if cues.is_empty() {
        return;
    }
    if let Some(cue) = state.eating_cue(
        consumption,
        player_runtime
            .selected_stack()
            .map_or(0, |stack| stack.metadata),
        &cues,
    ) {
        eating.write(cue);
    }
    let requests: Vec<SoundRequest> = {
        let Some(bank) = engine.bank() else { return };
        let tables = bank.tables();
        cues.iter()
            .filter_map(|cue| match cue {
                ConsumeCue::Step(event) => tables.entity(PLAYER, event, None),
                ConsumeCue::Finished => tables.individual("burp").cloned(),
            })
            .map(|route| {
                SoundRequest::new(route.sound)
                    .with_ranges(route.volume, route.pitch)
                    .at([eye.x, eye.y, eye.z])
            })
            .collect()
    };
    for request in requests {
        engine.enqueue(request);
    }
}

/// Adapts attack messages to the shared combat sound runtime.
pub fn drive_attack_cues(
    mut cues: MessageReader<LocalAttackCue>,
    world: crate::observations::WorldObservation<'_>,
    position: bevy::prelude::Vec3,
    mut engine: ResMut<AudioEngine>,
) {
    super::combat::drive_attack_cues(cues.read().copied(), world, position.into(), &mut engine);
    cues.clear();
}

/// Adapts actor notices to the shared combat sound runtime.
pub fn drive_actor_audio(
    world: crate::observations::WorldObservation<'_>,
    inbox: Option<&mut dyn crate::observations::ParticleAudioObservation>,
    mut engine: ResMut<AudioEngine>,
) {
    let notices = inbox
        .map(|inbox| inbox.take_status_audio())
        .unwrap_or_default();
    super::combat::drive_actor_audio(world, &notices, &mut engine);
}

#[cfg(test)]
use super::combat::{attack_request, fishing_bite_request, status_request};

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolves an original compatibility fixture before checking its consumption sound.
    fn fixture_consume_event(identifier: &str) -> Option<&'static str> {
        let profile = assets::item_use::diagnostic_profile(identifier);
        consume_event(client_world::resolve_item_use(&profile, Some(32), None).consumption)
    }

    #[test]
    fn consumables_are_classified() {
        assert_eq!(fixture_consume_event("minecraft:bread"), Some("eat"));
        assert_eq!(fixture_consume_event("minecraft:potion"), Some("drink"));
        assert_eq!(
            fixture_consume_event("minecraft:honey_bottle"),
            Some("drink.honey")
        );
        assert_eq!(
            fixture_consume_event("minecraft:experience_bottle"),
            None,
            "thrown"
        );
        assert_eq!(fixture_consume_event("minecraft:stone"), None);
    }

    #[test]
    fn only_admitted_eating_uses_predict_local_bites() {
        use assets::item_use::ItemConsumption;
        assert!(predicts_bites(ItemConsumption::Eat));
        for consumption in [
            ItemConsumption::Drink,
            ItemConsumption::Honey,
            ItemConsumption::None,
            ItemConsumption::Unresolved,
        ] {
            assert!(!predicts_bites(consumption));
        }
    }

    #[test]
    fn vanilla_food_overridden_to_drink_emits_no_crumbs() {
        use assets::item_use::ItemConsumption;
        use chunk_pipeline::WorldStream;

        for server_override in [false, true] {
            let mut stream = WorldStream::new(protocol::WorldBootstrap {
                dimension: 0,
                local_player_runtime_id: 1,
                local_player_unique_id: 1,
                player_position: [0.0; 3],
                world_spawn_position: [0; 3],
                air_network_id: protocol_ids::SEQUENTIAL_AIR_NETWORK_ID,
                block_network_ids_are_hashes: false,
            });
            let identifier: Arc<str> = "minecraft:bread".into();
            let network_id = 15000;
            assert!(stream.seed_item_registry(protocol::ItemRegistryEvent {
                entries: Arc::from([protocol::ItemRegistryEntry {
                    identifier: Arc::clone(&identifier),
                    network_id,
                    component_based: true,
                    version: protocol::ItemRegistryVersion::DataDriven,
                    component_digest: [0; 32],
                    components: Some(Arc::new(protocol::ItemComponents {
                        use_duration_ticks: Some(32),
                        use_animation: server_override.then(|| "drink".into()),
                        ..Default::default()
                    })),
                    negotiated_max_stack_size: None,
                    canonical_empty_component_data: false,
                    item_tags: Arc::from([]),
                }]),
            }));
            let mut state = ConsumeAudio::default();
            if !server_override {
                let base = stream.authority().item_use_profile(network_id);
                assert_eq!(base.consumption, ItemConsumption::Eat);
                let cues = state.advance(
                    Some((
                        Arc::clone(&identifier),
                        consume_event(base.consumption).unwrap(),
                    )),
                    Some(base.ticks.unwrap() as f32 * SECONDS_PER_TICK),
                    0.05,
                );
                assert!(state.eating_cue(base.consumption, 0, &cues).is_some());
                stream.set_item_use_overlays(Arc::new(std::collections::BTreeMap::from([(
                    identifier.as_ref().into(),
                    assets::equipment::CompiledItemUseOverlay {
                        identifier: identifier.as_ref().into(),
                        consumption: Some(ItemConsumption::Drink),
                        ..Default::default()
                    },
                )])));
            }
            let effective = stream.authority().item_use_profile(network_id);
            assert_eq!(effective.consumption, ItemConsumption::Drink);
            let cues = state.advance(
                Some((
                    Arc::clone(&identifier),
                    consume_event(effective.consumption).unwrap(),
                )),
                Some(effective.ticks.unwrap() as f32 * SECONDS_PER_TICK),
                CONSUME_INTERVAL,
            );
            assert!(cues.contains(&ConsumeCue::Step("drink")));
            assert!(state.eating_cue(effective.consumption, 0, &cues).is_none());
        }
    }

    // Food only burped after releasing Use past a fixed 1.6 s, whatever the item's duration.
    #[test]
    fn food_finishes_at_its_own_duration_while_still_in_use() {
        let kelp = || Some((Arc::from("minecraft:dried_kelp"), "eat"));
        let mut state = ConsumeAudio::default();
        let mut finished_at = None;
        for frame in 1..=40 {
            let cues = state.advance(kelp(), Some(16.0 * SECONDS_PER_TICK), 0.05);
            if cues.contains(&ConsumeCue::Finished) {
                finished_at.get_or_insert(frame);
            }
        }
        assert_eq!(finished_at, Some(16));
        assert!(
            state.advance(None, None, 0.05).is_empty(),
            "no admitted use"
        );
        let honey = Some((Arc::from("minecraft:honey_bottle"), "drink.honey"));
        let cues = state.advance(honey, Some(0.05), 0.05);
        assert_eq!(cues, vec![ConsumeCue::Step("drink.honey")]);
    }

    // Only the local player's status was voiced; remote players and mobs stayed silent.
    #[test]
    fn remote_actor_status_voices_its_own_hurt_sound_from_the_head() {
        let tables = assets::SoundEventTables::from_json(
            &serde_json::json!({"entity_sounds": {
                "defaults": {"events": {"hurt": "game.hurt", "death": "game.death"}},
                "entities": {"zombie": {"events": {"hurt": "mob.zombie.hurt"}},
                    "armor_stand": {"events": {"hurt": ""}}}}}),
            &serde_json::json!({}),
        );
        let notice = |kind| ActorStatusNotice {
            runtime_id: 9,
            kind,
            data: 0,
            position: [1.0, 64.0, 1.0],
            height: Some(2.0),
            eating_position: [0.0; 3],
            fishing: None,
        };
        let (event, hurt) = status_request(
            &tables,
            "minecraft:zombie",
            assets::facts::entity::EntityFacts::pinned()
                .get("minecraft:zombie")
                .native_class,
            &notice(ActorStatusKind::Hurt),
        )
        .unwrap();
        assert_eq!((event, &*hurt.name), ("hurt", "mob.zombie.hurt"));
        assert_eq!(hurt.position, Some([1.0, 65.8, 1.0]));
        let (_, death) = status_request(
            &tables,
            "minecraft:zombie",
            assets::facts::entity::EntityFacts::pinned()
                .get("minecraft:zombie")
                .native_class,
            &notice(ActorStatusKind::Death),
        )
        .unwrap();
        assert_eq!(&*death.name, "game.death");
        let silent = status_request(
            &tables,
            "minecraft:armor_stand",
            assets::facts::entity::EntityFacts::pinned()
                .get("minecraft:armor_stand")
                .native_class,
            &notice(ActorStatusKind::Hurt),
        );
        assert!(silent.is_none());
    }

    #[test]
    fn a_fish_bite_splashes_from_the_hook_unless_it_is_silent() {
        let tables = assets::SoundEventTables::from_json(
            &serde_json::json!({"entity_sounds": {"entities": {"fishing_hook": {
                "volume": 0.25, "pitch": [0.6, 1.4], "events": {"splash": "random.splash"}
            }}}}),
            &serde_json::json!({}),
        );
        let hook = client_world::FishingHookPose {
            identifier: "minecraft:fishing_hook".into(),
            bottom: 62.75,
            width: 0.25,
            fish_offset: [0.0; 2],
            fish_angle: 0.0,
            silent: false,
        };
        let notice = ActorStatusNotice {
            runtime_id: 9,
            kind: ActorStatusKind::FishHookBite,
            data: 0,
            position: [4.25, 62.75, -3.5],
            height: Some(0.25),
            eating_position: [4.25, 62.75, -3.5],
            fishing: Some(hook.clone()),
        };
        // The notice alone routes the splash, so a hook removed in the same batch still sounds.
        let splash = fishing_bite_request(&tables, &notice).unwrap();
        assert_eq!(&*splash.name, "random.splash");
        assert_eq!(splash.position, Some([4.25, 62.75, -3.5]));
        assert_eq!((splash.volume.min, splash.volume.max), (0.25, 0.25));
        assert_eq!((splash.pitch.min, splash.pitch.max), (0.6, 1.4));
        for quiet in [
            ActorStatusNotice {
                fishing: Some(client_world::FishingHookPose {
                    silent: true,
                    ..hook.clone()
                }),
                ..notice.clone()
            },
            ActorStatusNotice {
                kind: ActorStatusKind::FishHookPosition,
                ..notice.clone()
            },
            ActorStatusNotice {
                fishing: None,
                ..notice.clone()
            },
        ] {
            assert!(fishing_bite_request(&tables, &quiet).is_none());
        }
    }

    #[test]
    fn dragon_death_audio_waits_for_the_server_sound_event() {
        let tables = assets::SoundEventTables::from_json(
            &serde_json::json!({"entity_sounds": {"entities": {
                "ender_dragon": {"volume": 80.0, "pitch": [0.8, 1.2], "events": {
                    "death": "mob.enderdragon.death", "hurt": "mob.enderdragon.hit"
                }}
            }}}),
            &serde_json::json!({}),
        );
        let notice = ActorStatusNotice {
            runtime_id: 9,
            kind: ActorStatusKind::Death,
            data: 0,
            position: [1.0, 64.0, 1.0],
            height: Some(4.0),
            eating_position: [0.0; 3],
            fishing: None,
        };
        assert!(
            status_request(
                &tables,
                "minecraft:ender_dragon",
                assets::facts::entity::EntityFacts::pinned()
                    .get("minecraft:ender_dragon")
                    .native_class,
                &notice
            )
            .is_none(),
            "the death status starts the visual sequence without an early voice"
        );
        let hurt = ActorStatusNotice {
            kind: ActorStatusKind::Hurt,
            ..notice
        };
        assert!(
            status_request(
                &tables,
                "minecraft:ender_dragon",
                assets::facts::entity::EntityFacts::pinned()
                    .get("minecraft:ender_dragon")
                    .native_class,
                &hurt
            )
            .is_some()
        );
        let event = protocol::LevelAudioEvent {
            sound_event: "death".into(),
            position: [1.0, 64.2, 1.0],
            data: -1,
            actor_identifier: "minecraft:ender_dragon".into(),
            is_baby: false,
            is_global: false,
            actor_unique_id: -1,
            fire_at_position: None,
        };
        let request = super::super::route::level_sound_request(&tables, &event, &|_| None)
            .expect("the explicit server event owns the death voice");
        assert_eq!(&*request.name, "mob.enderdragon.death");
        assert_eq!(request.position, Some(event.position));
        assert_eq!(
            request.volume,
            assets::FloatRange {
                min: 80.0,
                max: 80.0
            }
        );
        assert_eq!(request.pitch, assets::FloatRange { min: 0.8, max: 1.2 });
    }

    /// Vanilla spaces mining hit sounds 200 ms apart.
    #[test]
    fn mining_hits_follow_the_reference_interval() {
        assert_eq!(HIT_INTERVAL, 0.2);
    }

    #[test]
    fn cell_centers_offset_by_half_a_block() {
        assert_eq!(center([1, -2, 3]), [1.5, -1.5, 3.5]);
    }

    #[test]
    fn attack_cues_voice_the_player_attack_sound_at_the_player() {
        let tables = assets::SoundEventTables::from_json(
            &serde_json::json!({"entity_sounds": {"entities": {"player": {
                "volume": 1.0, "pitch": [0.8, 1.2], "events": {
                    "attack.critical": "game.player.attack.critical",
                    "attack.strong": "game.player.attack.strong"}}}}}),
            &serde_json::json!({}),
        );
        let request = attack_request(
            &tables,
            LocalAttackCue {
                event: "attack.critical",
            },
            [1.0, 65.62, 1.0],
        )
        .unwrap();
        assert_eq!(&*request.name, "game.player.attack.critical");
        assert_eq!(request.position, Some([1.0, 65.62, 1.0]));
        let missing = LocalAttackCue {
            event: "attack.nodamage",
        };
        assert!(attack_request(&tables, missing, [0.0; 3]).is_none());
    }
}
