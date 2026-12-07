//! Shared material-aware mining sounds for native and ECS hosts.
use super::{
    echo::{EchoOrigin, EchoSubject},
    engine::{AudioEngine, SoundRequest},
    systems::{BLOCK_ECHO_SECONDS, block_lookup, identifier_ref},
};
use sim::PaletteWorld;
/// Seconds between block hit sounds while mining.
pub(super) const HIT_INTERVAL: f32 = 0.2;
/// A local block interaction the audio runtime should voice before the server confirms it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "ecs", derive(bevy::prelude::Message))]
pub enum LocalBlockCue {
    /// A locally completed destroy; preserve its id before prediction replaces it with air.
    Break {
        position: [i32; 3],
        block_runtime_id: i32,
    },
}

#[derive(Debug, Default)]
pub struct MiningAudio {
    target: Option<([i32; 3], Option<String>, Option<String>)>,
    hit_timer: f32,
}

/// A predicted block sound with the material captured before the world changes.
struct BlockSoundCue {
    event: &'static str,
    identifier: Option<String>,
    component_material: Option<String>,
    cell: [i32; 3],
}

pub(super) fn center(cell: [i32; 3]) -> [f32; 3] {
    cell.map(|axis| axis as f32 + 0.5)
}

/// Voices admitted mining hits and break cues, suppressing server break echoes.
pub fn drive_block_cues(
    cues: impl IntoIterator<Item = LocalBlockCue>,
    dt: f32,
    world: crate::observations::WorldObservation<'_>,
    collisions: Option<&dyn crate::observations::CollisionLookup>,
    survival: Option<&dyn crate::observations::MiningObservation>,
    engine: &mut AudioEngine,
    mining: &mut MiningAudio,
) {
    let (Some(stream), Some(collisions)) = (world.stream.as_ref(), collisions) else {
        *mining = MiningAudio::default();
        return;
    };
    if !engine.has_bank() {
        return;
    }
    let mode = stream.network_id_mode();
    let lookup = block_lookup(Some(collisions), mode);
    let palette = PaletteWorld::new(
        stream.collision_store(),
        collisions.registry(mode),
        stream.current_dimension(),
        Default::default(),
    );
    let mut requests = Vec::new();
    for cue in cues {
        let LocalBlockCue::Break {
            position,
            block_runtime_id,
        } = cue;
        let event = "break";
        let runtime_id = block_runtime_id as u32;
        requests.push(BlockSoundCue {
            event,
            identifier: lookup(runtime_id),
            component_material: collisions
                .block_sound_material(mode, runtime_id)
                .map(str::to_owned),
            cell: position,
        });
    }
    let target = survival
        .and_then(|survival| survival.destroying_target())
        .map(|(cell, _face)| cell);
    let previous = mining.target.as_ref().map(|(cell, _, _)| *cell);
    if target != previous {
        mining.hit_timer = 0.0;
        mining.target = target.map(|cell| {
            let runtime_id = palette.primary_runtime_id(cell).ok();
            let identifier = identifier_ref(&palette, collisions, mode, cell).map(str::to_owned);
            let component_material = runtime_id
                .and_then(|runtime_id| collisions.block_sound_material(mode, runtime_id))
                .map(str::to_owned);
            (cell, identifier, component_material)
        });
    }
    if let Some(cell) = mining.target.as_ref().map(|(cell, _, _)| *cell) {
        mining.hit_timer -= dt;
        if mining.hit_timer <= 0.0 {
            mining.hit_timer = HIT_INTERVAL;
            let (identifier, component_material) = mining
                .target
                .as_ref()
                .map(|(_, identifier, component_material)| {
                    (identifier.clone(), component_material.clone())
                })
                .unwrap_or_default();
            requests.push(BlockSoundCue {
                event: "hit",
                identifier,
                component_material,
                cell,
            });
        }
    }
    let built: Vec<(&'static str, [i32; 3], SoundRequest)> = {
        let Some(bank) = engine.bank() else { return };
        let tables = bank.tables();
        requests
            .into_iter()
            .filter_map(
                |BlockSoundCue {
                     event,
                     identifier,
                     component_material,
                     cell,
                 }| {
                    let identifier = identifier?;
                    let material = tables
                        .material_of_with_component(&identifier, component_material.as_deref());
                    let route = tables.block(material, event)?;
                    let request = SoundRequest::new(route.sound)
                        .with_ranges(route.volume, route.pitch)
                        .at(center(cell));
                    Some((event, cell, request))
                },
            )
            .collect()
    };
    for (event, cell, request) in built {
        if event == "hit"
            || engine.admit_echo(
                EchoOrigin::Client,
                event,
                EchoSubject::Cell(cell),
                BLOCK_ECHO_SECONDS,
            )
        {
            engine.enqueue(request);
        }
    }
}
