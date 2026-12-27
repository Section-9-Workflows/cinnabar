//! Server-observed world landmarks with position, time and confirmed absence.
//!
//! Sightings survive client restarts through the existing `progress.current.json`
//! volume. Nothing here overrides the neural decision-maker: the summary is an
//! additive observation input and remembered coordinates only become goals on
//! options the brain chooses from the normal behavior menu.

use super::gear;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

pub(super) const MAP_MEMORY_VERSION: u32 = 1;
const MAX_SIGHTINGS: usize = 360;
const SCAN_RADIUS: i32 = 12;
const ANIMAL_TTL_SECS: u64 = 900;
const DROP_TTL_SECS: u64 = 3600;
const STALE_RETAIN_SECS: u64 = 300;
const MAP_MEMORY_OBSERVE_INTERVAL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Sighting {
    pub kind: String,
    pub group: String,
    pub detail: String,
    pub dimension: i32,
    pub position: [f32; 3],
    pub at: u64,
    pub expires_at: Option<u64>,
    #[serde(default)]
    pub stale_at: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct MapMemory {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub sightings: Vec<Sighting>,
    #[serde(default)]
    pub stale_removals: u64,
    #[serde(skip)]
    last_observe_at: Option<Duration>,
    #[serde(skip)]
    last_observe_cell: Option<(i32, [i32; 3])>,
}

fn default_version() -> u32 {
    MAP_MEMORY_VERSION
}

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn finite(pos: [f32; 3]) -> bool {
    pos.iter().all(|v| v.is_finite() && v.abs() < 30_000_000.)
}

fn cell_center(cell: [i32; 3]) -> [f32; 3] {
    [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5]
}

fn block_group(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "minecraft:iron_ore" | "minecraft:deepslate_iron_ore" => Some(("iron_ore", "ore")),
        "minecraft:coal_ore" | "minecraft:deepslate_coal_ore" => Some(("coal_ore", "ore")),
        "minecraft:copper_ore" | "minecraft:deepslate_copper_ore" => Some(("copper_ore", "ore")),
        "minecraft:water" | "minecraft:flowing_water" => Some(("water", "water")),
        "minecraft:crafting_table" | "minecraft:furnace" | "minecraft:lit_furnace" => {
            Some(("crafting_station", "station"))
        }
        _ if id.contains("_log") || id.contains("_wood") => Some(("trees", "tree")),
        _ => None,
    }
}

fn ore_detail(id: &str) -> Option<&'static str> {
    match id {
        "minecraft:iron_ore" | "minecraft:deepslate_iron_ore" => Some("iron"),
        "minecraft:coal_ore" | "minecraft:deepslate_coal_ore" => Some("coal"),
        "minecraft:copper_ore" | "minecraft:deepslate_copper_ore" => Some("copper"),
        _ => None,
    }
}

pub(super) fn block_sighting(id: &str) -> Option<(String, &'static str, String)> {
    let (_, group) = block_group(id)?;
    match group {
        "ore" => {
            let ore = ore_detail(id).unwrap_or_else(|| {
                id.trim_start_matches("minecraft:")
                    .trim_end_matches("_ore")
                    .trim_start_matches("deepslate_")
            });
            Some((format!("{ore}_ore"), group, ore.to_owned()))
        }
        "trees" => {
            let species = id
                .trim_start_matches("minecraft:")
                .trim_end_matches("_log")
                .trim_end_matches("_wood");
            Some((format!("tree_{species}"), group, species.to_owned()))
        }
        "station" => Some((id.to_owned(), group, "self".to_owned())),
        "water" => Some(("water".to_owned(), group, id.to_owned())),
        _ => None,
    }
}

fn round1(value: f32) -> f64 {
    (f64::from(value) * 10.).round() / 10.
}

impl MapMemory {
    /// Restore a persisted snapshot, ignoring anything from another schema version.
    pub(super) fn restore(value: &Value) -> Self {
        if value["version"].as_u64() != Some(u64::from(MAP_MEMORY_VERSION)) {
            return Self {
                version: MAP_MEMORY_VERSION,
                ..Self::default()
            };
        }
        let mut restored: Self = serde_json::from_value(value.clone()).unwrap_or_default();
        restored.version = MAP_MEMORY_VERSION;
        restored
    }

    /// Compact durable snapshot for `progress.current.json`.
    pub(super) fn snapshot(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Record or refresh one sighting. Re-observation of the same kind and cell
    /// clears staleness and resets its age; a different kind at the same cell
    /// replaces the earlier sighting.
    pub(super) fn note(
        &mut self,
        kind: &str,
        group: &str,
        detail: &str,
        dimension: i32,
        position: [f32; 3],
        at: u64,
        expires_at: Option<u64>,
    ) {
        if !finite(position) || expires_at.is_some_and(|until| until <= at) {
            return;
        }
        if let Some(existing) = self.sightings.iter_mut().find(|s| {
            s.dimension == dimension
                && s.kind == kind
                && horizontal(s.position, position) <= 1.1
                && (s.position[1] - position[1]).abs() <= 2.0
        }) {
            existing.position = position;
            existing.at = at;
            existing.expires_at = expires_at;
            existing.stale_at = None;
            return;
        }
        self.sightings.retain(|s| {
            !(s.dimension == dimension
                && s.position.map(|v| v.floor() as i32) == position.map(|v| v.floor() as i32))
        });
        self.sightings.push(Sighting {
            kind: kind.to_owned(),
            group: group.to_owned(),
            detail: detail.to_owned(),
            dimension,
            position,
            at,
            expires_at,
            stale_at: None,
        });
    }

    /// Mark an existing sighting stale when a later observation shows it gone.
    pub(super) fn mark_stale(&mut self, dimension: i32, position: [f32; 3], at: u64) {
        for sighting in &mut self.sightings {
            if sighting.dimension == dimension
                && horizontal(sighting.position, position) <= 1.5
                && (sighting.position[1] - position[1]).abs() <= 2.5
                && sighting.stale_at.is_none()
            {
                sighting.stale_at = Some(at);
                self.stale_removals = self.stale_removals.saturating_add(1);
            }
        }
    }

    /// Drop expired sightings and cap the store by retiring the oldest entries.
    pub(super) fn prune(&mut self, at: u64) {
        self.sightings.retain(|s| {
            s.expires_at.is_none_or(|until| until > at)
                && s.stale_at.is_none_or(|stale| at.saturating_sub(stale) < STALE_RETAIN_SECS)
        });
        if self.sightings.len() > MAX_SIGHTINGS {
            let mut order: Vec<usize> = (0..self.sightings.len()).collect();
            order.sort_by_key(|&i| {
                let s = &self.sightings[i];
                let keep = matches!(
                    s.group.as_str(),
                    "ore" | "trees" | "home" | "refuge" | "death"
                );
                (u8::from(keep), s.at)
            });
            let drop = self.sightings.len() - MAX_SIGHTINGS;
            let mut victims: Vec<usize> = order.into_iter().take(drop).collect();
            victims.sort_unstable_by(|a, b| b.cmp(a));
            for index in victims {
                self.sightings.remove(index);
            }
        }
    }

    /// Nearest active sighting of a kind (optionally narrowed by detail) in `dimension`.
    pub(super) fn nearest(
        &self,
        dimension: i32,
        feet: [f32; 3],
        now: u64,
        group: &str,
        detail: Option<&str>,
    ) -> Option<(&Sighting, f32)> {
        self.sightings
            .iter()
            .filter(|s| {
                s.dimension == dimension
                    && s.stale_at.is_none()
                    && s.expires_at.is_none_or(|until| until > now)
                    && s.group == group
                    && detail.is_none_or(|d| s.detail == d || s.kind == d)
            })
            .map(|s| (s, horizontal(feet, s.position)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }

    /// Compact versioned summary for observations: nearest known per kind with
    /// position, distance, age, plus counts of active sightings per kind.
    pub(super) fn summary(&self, dimension: i32, feet: [f32; 3], now: u64) -> Value {
        let mut counts = BTreeMap::<String, u32>::new();
        let mut nearest = BTreeMap::<String, Value>::new();
        for sighting in &self.sightings {
            if sighting.dimension != dimension
                || sighting.stale_at.is_some()
                || sighting.expires_at.is_some_and(|until| until <= now)
            {
                continue;
            }
            *counts.entry(sighting.kind.clone()).or_default() += 1;
            let distance = horizontal(feet, sighting.position);
            let replace = nearest.get(&sighting.kind).and_then(|entry| {
                entry["distance"].as_f64().map(|best| distance < best as f32)
            });
            if replace.unwrap_or(true) {
                nearest.insert(
                    sighting.kind.clone(),
                    json!({
                        "position": sighting.position.map(round1),
                        "distance": round1(distance),
                        "age_seconds": now.saturating_sub(sighting.at),
                        "detail": sighting.detail,
                        "dimension": sighting.dimension,
                    }),
                );
            }
        }
        json!({
            "version": MAP_MEMORY_VERSION,
            "dimension": dimension,
            "counts": counts,
            "nearest": nearest,
            "stale_removals": self.stale_removals,
        })
    }
}

impl gear::Gear {
    /// Record server-observed landmarks and retire sightings contradicted by
    /// the current loaded terrain, actors, or camp state.
    pub(super) fn observe_map_memory(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        state: &super::gear::menu::MenuState,
        sites: &Value,
        now: u64,
        elapsed: Duration,
    ) {
        let dimension = stream.current_dimension();
        let feet_cell = feet.map(|v| v.floor() as i32);
        if self.map_memory.last_observe_cell == Some((dimension, feet_cell))
            && self
                .map_memory
                .last_observe_at
                .is_some_and(|at| elapsed.saturating_sub(at) < MAP_MEMORY_OBSERVE_INTERVAL)
        {
            return;
        }
        self.map_memory.last_observe_at = Some(elapsed);
        self.map_memory.last_observe_cell = Some((dimension, feet_cell));
        for (kind, group, detail, cell) in &state.block_sightings {
            self.map_memory.note(
                kind,
                group,
                detail,
                dimension,
                cell_center(*cell),
                now,
                None,
            );
        }
        for cell in self
            .camp
            .owned
            .iter()
            .filter(|(_, id)| matches!(id.as_str(), "minecraft:crafting_table" | "minecraft:furnace"))
            .map(|(cell, id)| (*cell, id.clone()))
        {
            if super::gear::terrain::identifier(stream, collisions, cell.0)
                .is_some_and(|id| id == cell.1)
            {
                self.map_memory.note(
                    &cell.1,
                    "station",
                    "self",
                    dimension,
                    cell_center(cell.0),
                    now,
                    None,
                );
            }
        }
        // Reconcile remembered block sightings in the scanned volume that were
        // not seen in this pass (for example a mined ore or chopped trunk).
        let mut stale_positions = Vec::new();
        for sighting in &self.map_memory.sightings {
            if sighting.dimension != dimension
                || sighting.stale_at.is_some()
                || !matches!(
                    sighting.group.as_str(),
                    "ore" | "trees" | "water" | "station"
                )
            {
                continue;
            }
            let dy = sighting.position[1] - feet[1];
            let near = horizontal(feet, sighting.position) <= SCAN_RADIUS as f32
                && (-3.0..=6.0).contains(&dy);
            if !near {
                continue;
            }
            let cell = sighting.position.map(|v| v.floor() as i32);
            let observed = if sighting.group == "water" {
                state.block_sightings.iter().any(|(_, group, _, seen)| {
                    group == "water"
                        && horizontal(cell_center(*seen), sighting.position) <= 4.
                })
            } else if sighting.group == "station" {
                super::gear::terrain::identifier(stream, collisions, cell)
                    .is_some_and(|id| id == sighting.kind)
            } else {
                super::gear::terrain::identifier(stream, collisions, cell)
                    .and_then(block_sighting)
                    .is_some_and(|(kind, group, _)| {
                        kind == sighting.kind && group == sighting.group
                    })
            };
            if !observed {
                stale_positions.push(sighting.position);
            }
        }
        for pos in stale_positions {
            self.map_memory.mark_stale(dimension, pos, now);
        }
        for animal in &state.animals {
            let Some(kind) = animal["kind"].as_str() else {
                continue;
            };
            let Some(pos) = parse_position(&animal["position"]) else {
                continue;
            };
            let species = kind.trim_start_matches("minecraft:").to_owned();
            self.map_memory.note(
                &format!("animal_{species}"),
                "animals",
                &species,
                dimension,
                pos,
                now,
                Some(now + ANIMAL_TTL_SECS),
            );
        }
        let animal_positions: Vec<[f32; 3]> = state
            .animals
            .iter()
            .filter_map(|a| parse_position(&a["position"]))
            .collect();
        let mut stale_animals = Vec::new();
        for sighting in &self.map_memory.sightings {
            if sighting.group != "animals"
                || sighting.dimension != dimension
                || sighting.stale_at.is_some()
                || horizontal(feet, sighting.position) > 32.
                || animal_positions
                    .iter()
                    .any(|p| horizontal(*p, sighting.position) <= 2.)
            {
                continue;
            }
            stale_animals.push(sighting.position);
        }
        for pos in stale_animals {
            self.map_memory.mark_stale(dimension, pos, now);
        }
        for cell in &state.drop_cells {
            self.map_memory.note(
                "drop",
                "drop",
                "dropped_items",
                dimension,
                cell_center(*cell),
                now,
                Some(now + DROP_TTL_SECS),
            );
        }
        if let Some(home) = state.home {
            self.map_memory
                .note("home", "home", "remembered_home", dimension, home, now, None);
        }
        if let Some(center) = self.refuge_center_in(dimension) {
            self.map_memory.note(
                "refuge",
                "refuge",
                "self_built_refuge",
                dimension,
                center,
                now,
                None,
            );
        }
        for (key, kind, group, detail) in [
            ("home_site", "home", "home", "remembered_home"),
            ("spawn_point", "spawn", "spawn", "spawn_point"),
        ] {
            if let Some(pos) = parse_position(&sites[key]) {
                self.map_memory
                    .note(kind, group, detail, dimension, pos, now, None);
            }
        }
        self.map_memory.prune(now);
    }

    /// Mark a remembered ore or tree target stale after a visit found no
    /// remaining resource at that spot.
    pub(super) fn mark_known_target_stale(
        &mut self,
        dimension: i32,
        position: [f32; 3],
        now: u64,
    ) {
        self.map_memory.mark_stale(dimension, position, now);
    }

    /// True when our own placed furnace is recorded at home.
    pub(super) fn own_furnace_placed(&self) -> bool {
        self.camp
            .owned
            .iter()
            .any(|(_, kind)| kind == "minecraft:furnace")
    }

    /// Compact observation summary, additive to existing fields.
    pub(super) fn map_memory_summary(&self, dimension: i32, feet: [f32; 3], now: u64) -> Value {
        self.map_memory.summary(dimension, feet, now)
    }

    /// Nearest remembered ore of a requested kind for a travel-before-mining trip.
    pub(super) fn remembered_ore(
        &self,
        dimension: i32,
        feet: [f32; 3],
        now: u64,
        ore: Option<&str>,
    ) -> Option<(&Sighting, f32)> {
        let ore_kind = ore.unwrap_or("iron");
        if ore_kind != "iron" && ore_kind != "coal" && ore_kind != "copper" {
            return None;
        }
        let kind = format!("{ore_kind}_ore");
        self.map_memory
            .nearest(dimension, feet, now, "ore", Some(&kind))
    }

    /// Nearest remembered tree stand of any recorded species.
    pub(super) fn remembered_tree(
        &self,
        dimension: i32,
        feet: [f32; 3],
        now: u64,
    ) -> Option<(&Sighting, f32)> {
        self.map_memory.nearest(dimension, feet, now, "trees", None)
    }
}

/// Group for a named landmark accepted by `follow_route`.
pub(super) fn landmark_group(name: &str) -> Option<&'static str> {
    match name {
        "iron_ore" | "coal_ore" | "copper_ore" => Some("ore"),
        "water" => Some("water"),
        "crafting_station" => Some("station"),
        "home" => Some("home"),
        "refuge" => Some("refuge"),
        "death" => Some("death"),
        "drop" => Some("drop"),
        "animals" => Some("animals"),
        "trees" => Some("trees"),
        _ if name.starts_with("tree_") => Some("trees"),
        _ if name.starts_with("animal_") => Some("animals"),
        _ => None,
    }
}

pub(super) fn parse_position(value: &Value) -> Option<[f32; 3]> {
    let arr = value.as_array()?;
    let pos = [
        arr.first()?.as_f64()? as f32,
        arr.get(1)?.as_f64()? as f32,
        arr.get(2)?.as_f64()? as f32,
    ];
    finite(pos).then_some(pos)
}

/// Remember a death spot discovered while `progress` updates danger memory.
pub(super) fn note_death(gear: &mut gear::Gear, dimension: i32, position: [f32; 3], now: u64) {
    gear.map_memory
        .note("death", "death", "death_spot", dimension, position, now, None);
}

