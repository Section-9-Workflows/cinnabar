//! Scanning, guarded-build checks, and target selection for wild animals, drops,
//! wild berries/melons, and edible inventory food.
use super::super::{Gear, health, items, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// Maximum horizontal distance to scan loaded wild food and wool animals.
pub(super) const HUNT_SCAN_RADIUS: f32 = 64.;
/// Bedrock sheep colour index 0 is white through 15 black.
const WOOL_BY_SHEEP_COLOUR: [&str; 16] = [
    "minecraft:white_wool",
    "minecraft:orange_wool",
    "minecraft:magenta_wool",
    "minecraft:light_blue_wool",
    "minecraft:yellow_wool",
    "minecraft:lime_wool",
    "minecraft:pink_wool",
    "minecraft:gray_wool",
    "minecraft:light_gray_wool",
    "minecraft:cyan_wool",
    "minecraft:purple_wool",
    "minecraft:blue_wool",
    "minecraft:brown_wool",
    "minecraft:green_wool",
    "minecraft:red_wool",
    "minecraft:black_wool",
];
/// ActorDataKey::ColorIndex.
const SHEEP_COLOUR_KEY: u32 = 3;
/// Length of one committed travel leg toward a far animal or search goal,
/// kept comfortably inside the 16-block route planner radius for hillside detours.
pub(super) const HUNT_TRIP_LEG: f32 = 10.;
/// Radius for checking whether cardinal directions are walled by a pen.
const PEN_RAY_RADIUS: i32 = 8;

pub(super) fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

pub(super) fn distance3(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

/// True when at least three cardinal directions around `cell` hit a constructed
/// block (fences, walls, planks, doors, etc.) within `PEN_RAY_RADIUS`, which
/// catches larger fenced animal pens where the animal stands near the middle.
fn enclosed_by_constructed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> bool {
    let mut walled = 0u8;
    for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let mut hit_wall = false;
        for step in 1..=PEN_RAY_RADIUS {
            for dy in 0..=1 {
                let probe = [cell[0] + dx * step, cell[1] + dy, cell[2] + dz * step];
                if terrain::identifier(stream, collisions, probe)
                    .is_some_and(terrain::is_constructed)
                {
                    hit_wall = true;
                    break;
                }
            }
            if hit_wall {
                break;
            }
        }
        if hit_wall {
            walled += 1;
        }
    }
    walled >= 3
}

/// True when `actor` is an eligible wild adult food or wool animal outside any
/// player build, guarded cell, or fenced pen. Players, babies, named, and tamed
/// actors are always rejected.
pub(in super::super) fn wild_animal_allowed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    actor: &client_world::ActorSnapshot,
) -> bool {
    if !health::prey(actor) || !actor.position.iter().all(|v| v.is_finite()) {
        return false;
    }
    if !health::open_ground(stream, collisions, actor.position) {
        return false;
    }
    let cell = actor.position.map(|v| v.floor() as i32);
    if terrain::constructed_near(stream, collisions, cell, 3)
        || terrain::threatens_structure(stream, collisions, cell, &[])
        || enclosed_by_constructed(stream, collisions, cell)
    {
        return false;
    }
    true
}

/// True for an animal hunt already saw roaming wild that is still not fenced
/// in. Walking past a placed block does not make it someone's animal.
pub(super) fn still_roaming(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    actor: &client_world::ActorSnapshot,
) -> bool {
    health::prey(actor)
        && actor.position.iter().all(|v| v.is_finite())
        && !enclosed_by_constructed(
            stream,
            collisions,
            actor.position.map(|v| v.floor() as i32),
        )
}

/// True when a dropped item lies on natural unguarded ground outside player builds.
pub(super) fn wild_drop_allowed(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    pos: [f32; 3],
) -> bool {
    if !pos.iter().all(|v| v.is_finite()) {
        return false;
    }
    let cell = pos.map(|v| v.floor() as i32);
    health::open_ground(stream, collisions, pos)
        && !terrain::constructed_near(stream, collisions, cell, 2)
}

pub(super) fn actor_kind_str(actor: &client_world::ActorSnapshot) -> &str {
    match &actor.kind {
        protocol::ActorKind::Entity { identifier } => identifier.as_ref(),
        protocol::ActorKind::Player { .. } => "minecraft:player",
    }
}

fn actor_health(actor: &client_world::ActorSnapshot) -> Option<f32> {
    actor
        .attributes
        .iter()
        .find(|(k, _)| k.as_ref().contains("health"))
        .map(|(_, v)| f32::from(v.current))
}

pub(super) fn needs_bed_wool(player: &PlayerState, bed_registered: bool) -> bool {
    !bed_registered
        && health::wool_of_one_colour(player) < 3
        && super::super::count(player, |id| id.ends_with("_bed") || id == "minecraft:bed") == 0
}

/// Wool item id of the colour currently held in the largest stack, if any.
pub(super) fn held_wool_id(player: &PlayerState) -> Option<(String, u32)> {
    let mut counts: BTreeMap<String, u32> = BTreeMap::new();
    for (_, id, count) in items(player) {
        if (id.ends_with("_wool") || id == "minecraft:wool") && count > 0 {
            *counts.entry(id.to_owned()).or_default() += count;
        }
    }
    counts.into_iter().max_by_key(|(_, n)| *n)
}

/// Wool item a sheep drops, from its colour metadata. Missing colour is white.
pub(super) fn sheep_wool_id(actor: &client_world::ActorSnapshot) -> &'static str {
    let index = match actor.metadata.get(&SHEEP_COLOUR_KEY) {
        Some(protocol::ActorMetadataValue::Byte(v)) => (*v as u8) & 0x0f,
        Some(protocol::ActorMetadataValue::Int(v)) => (*v as u8) & 0x0f,
        _ => 0,
    };
    WOOL_BY_SHEEP_COLOUR[usize::from(index)]
}

pub(super) fn sheep_matches_held_wool(player: &PlayerState, actor: &client_world::ActorSnapshot) -> bool {
    let Some((best_id, best_count)) = held_wool_id(player) else {
        return true;
    };
    if best_id == "minecraft:wool" {
        return true;
    }
    let sheep_id = sheep_wool_id(actor);
    // One wool is too little to be choosy: a sheep in view beats a long search.
    // `sheep_colour_rank` still puts the likely colours first.
    best_count < 2 || sheep_id == best_id
}

/// Prefer the colour closest to three. Break ties in favour of white.
fn sheep_colour_rank(player: &PlayerState, actor: &client_world::ActorSnapshot) -> u8 {
    let wool = sheep_wool_id(actor);
    let held = super::super::count(player, |id| id == wool).min(3) as u8;
    (3 - held) * 2 + u8::from(wool != "minecraft:white_wool")
}

pub(super) fn is_underground(home: Option<[f32; 3]>, feet: [f32; 3]) -> bool {
    home.is_some_and(|h| feet[1] < h[1] - 4.)
}

pub(super) fn animal_vertical_limit(home: Option<[f32; 3]>, feet: [f32; 3]) -> f32 {
    if is_underground(home, feet) {
        6.
    } else {
        20.
    }
}

/// Scan loaded wild food and wool animals for `MenuState`, populating
/// `nearby_animals`, `resources["food_animals"]`, and `nearest["food_animals"]`.
pub(in super::super) fn observe_animals(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    player: &PlayerState,
    feet: [f32; 3],
    resources: &mut BTreeMap<String, u32>,
    nearest: &mut BTreeMap<String, [f32; 3]>,
) -> Vec<Value> {
    let mut entries: Vec<(f32, bool, [f32; 3], Value)> = Vec::new();
    for actor in stream.authority().remote_actors() {
        if !wild_animal_allowed(stream, collisions, actor) {
            continue;
        }
        let hdist = horizontal(feet, actor.position);
        if hdist > HUNT_SCAN_RADIUS {
            continue;
        }
        let dist = distance3(feet, actor.position);
        let kind = actor_kind_str(actor);
        let is_sheep = kind == "minecraft:sheep";
        entries.push((
            dist,
            is_sheep,
            actor.position,
            json!({
                "kind": kind,
                "distance": dist,
                "position": actor.position,
                "health_fraction": actor_health(actor),
                "runtime_id": actor.runtime_id,
                "wool_source": is_sheep,
            }),
        ));
    }
    entries.sort_by(|a, b| a.0.total_cmp(&b.0));
    if !entries.is_empty() {
        *resources.entry("food_animals".to_owned()).or_default() = entries.len() as u32;
        let want_wool = health::wool_of_one_colour(player) < 3
            && super::super::count(player, |id| id.ends_with("_bed") || id == "minecraft:bed") == 0;
        let best_pos = if want_wool {
            entries
                .iter()
                .find(|(_, sheep, _, _)| *sheep)
                .or_else(|| entries.first())
                .map(|(_, _, pos, _)| *pos)
        } else {
            entries.first().map(|(_, _, pos, _)| *pos)
        };
        if let Some(pos) = best_pos {
            nearest.insert("food_animals".to_owned(), pos);
        }
    }
    entries.into_iter().take(16).map(|(_, _, _, v)| v).collect()
}

/// Find the best edible food item in inventory that the Bedrock item-use
/// profile actually accepts for eating right now.
pub(super) fn best_edible_food(
    stream: &WorldStream,
    player: &PlayerState,
    hunger: Option<f32>,
    health_fraction: Option<f32>,
    preferred_item: Option<&str>,
) -> Option<(u8, String)> {
    let h = hunger.unwrap_or(1.0);
    let hp = health_fraction.unwrap_or(1.0);
    let deficit = (((1.0 - h).clamp(0.0, 1.0)) * 20.0).round() as u32;
    let usable_profile = |slot: u8| {
        player
            .inventory
            .ledger()
            .backing_stack(slot)
            .is_some_and(|stack| {
                let profile = stream.authority().item_use_profile(stack.network_id);
                profile.consumption == assets::item_use::ItemConsumption::Eat
                    && gameplay::item_use::classify(profile, false, 0).is_some()
            })
    };
    if let Some(wanted) = preferred_item {
        // At starvation hunger the emergency item the brain named is eaten
        // even when its item-use profile does not classify as Eat: rotten
        // flesh carried at hunger 0.20 was served eat repeatedly and never
        // eaten because the profile check filtered it out.
        let emergency_named = h <= 0.6 && health::emergency_food(wanted);
        if (health::safe_food(wanted) || health::emergency_food(wanted))
            && let Some((slot, id, _)) = items(player).find(|(slot, id, _)| {
                *id == wanted && (usable_profile(*slot) || emergency_named)
            })
        {
            return Some((slot, id.to_owned()));
        }
    }
    let pick = |predicate: fn(&str) -> bool| {
        items(player)
            .filter(|(slot, id, _)| predicate(id) && usable_profile(*slot))
            .min_by_key(|(_, id, _)| {
                let golden = matches!(
                    *id,
                    "minecraft:golden_apple" | "minecraft:enchanted_golden_apple"
                );
                if golden {
                    return if hp <= 0.4 { (0, 0) } else { (4, 0) };
                }
                let val = health::nutrition(id);
                let raw_penalty = u32::from(!health::reserve_food(id));
                if deficit >= 6 {
                    (1 + raw_penalty, 20u32.saturating_sub(val))
                } else {
                    let waste = val.saturating_sub(deficit);
                    (1 + raw_penalty, waste * 2 + deficit.saturating_sub(val))
                }
            })
            .map(|(slot, id, _)| (slot, id.to_owned()))
    };
    pick(health::safe_food).or_else(|| {
        (h <= 0.6 || hp <= 0.5)
            .then(|| {
                pick(health::emergency_food).or_else(|| {
                    // Same starvation bypass as the named-item path: at
                    // hunger 0.6 or below, carried emergency food is eaten
                    // even if its profile does not classify as Eat.
                    (h <= 0.6)
                        .then(|| {
                            items(player)
                                .find(|(_, id, _)| health::emergency_food(id))
                                .map(|(slot, id, _)| (slot, id.to_owned()))
                        })
                        .flatten()
                })
            })
            .flatten()
    })
}

/// Snaps one short travel leg toward `goal` onto a verified standing cell
/// within the route planner's 16-block radius, fanning heading angles around
/// ponds or walls and scanning up to the target's hillside elevation.
pub(super) fn trip_leg(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    goal: [f32; 3],
    rejected: &[([i32; 3], Duration)],
    now: Duration,
) -> Option<[f32; 3]> {
    use super::super::super::observer::navigation as nav;
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let dx = goal[0] - feet[0];
    let dz = goal[2] - feet[2];
    let dist = dx.hypot(dz).max(0.1);
    let base_angle = dz.atan2(dx);
    let feet_y = feet[1].floor() as i32;
    let goal_y = goal[1].floor() as i32;
    let y_min = feet_y.min(goal_y).saturating_sub(3).max(feet_y - 6);
    let y_max = feet_y.max(goal_y).saturating_add(4).min(feet_y + 10);
    let mut fallback: Option<[f32; 3]> = None;
    for angle_deg in [0.0_f32, 25.0, -25.0, 50.0, -50.0, 75.0, -75.0] {
        let angle = base_angle + angle_deg.to_radians();
        let (sin_a, cos_a) = angle.sin_cos();
        for fraction in [1.0_f32, 0.8, 0.6, 0.45] {
            let len = HUNT_TRIP_LEG.min(dist) * fraction;
            if len < 3.0 && dist >= 4.0 {
                continue;
            }
            let rx = feet[0] + cos_a * len;
            let rz = feet[2] + sin_a * len;
            let ix = rx.floor() as i32;
            let iz = rz.floor() as i32;
            for y in (y_min..=y_max).rev() {
                if rejected
                    .iter()
                    .any(|(p, until)| *p == [ix, y, iz] && *until > now)
                {
                    continue;
                }
                let Some(pos) =
                    nav::standing(&world, ix as f32 + 0.5, iz as f32 + 0.5, y as f32 + 0.35)
                else {
                    continue;
                };
                if (pos[1] - y as f32).abs() >= 1.5 || horizontal(feet, pos) < 3.0 {
                    continue;
                }
                let snapped = [ix as f32 + 0.5, pos[1], iz as f32 + 0.5];
                if !terrain::constructed_near(stream, collisions, [ix, y, iz], 1) {
                    return Some(snapped);
                }
                fallback.get_or_insert(snapped);
            }
        }
    }
    if fallback.is_some() {
        return fallback;
    }
    let step = HUNT_TRIP_LEG.min(dist) / dist;
    let raw = [feet[0] + dx * step, goal[1], feet[2] + dz * step];
    health::relocation_standing_cell(stream, collisions, raw)
}

/// How far around the player to look for open grass, and the sample spacing.
const GRASS_SCAN_RADIUS: i32 = 56;
const GRASS_SCAN_STEP: i32 = 8;
/// Ground this close to a searched place is not worth another trip yet. Fresh
/// ground beyond the first distance comes before ground beyond the second.
const SEARCHED_RADII: [f32; 2] = [36., 20.];

/// Standing height on a grass block that is open to the sky for 16 blocks.
/// Trees, water and unloaded columns give none.
fn open_grass_at(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    x: i32,
    z: i32,
    near_y: i32,
) -> Option<i32> {
    for y in (near_y - 16..=near_y + 16).rev() {
        match terrain::identifier(stream, collisions, [x, y, z])? {
            "minecraft:grass_block" => return Some(y + 1),
            "minecraft:air"
            | "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern" => {}
            _ => return None,
        }
    }
    None
}

/// Nearest loaded grassland that the search has not visited lately. Sheep live
/// on grass, so at least five of the eight samples around a place must be grass.
fn open_grass_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    feet: [f32; 3],
    now: Duration,
) -> Option<[f32; 3]> {
    let base = feet.map(|v| v.floor() as i32);
    if let Some((at, cell, found)) = gear.hunt.grass_scan.get()
        && now.saturating_sub(at) < Duration::from_secs(3)
        && (cell[0] - base[0]).abs() + (cell[2] - base[2]).abs() <= 12
    {
        return found;
    }
    let steps = GRASS_SCAN_RADIUS / GRASS_SCAN_STEP;
    let time = crate::play::progress::stamp();
    let searched = |x: i32, z: i32, radius: f32| {
        let place = [x as f32 + 0.5, feet[1], z as f32 + 0.5];
        gear.hunt
            .searched
            .iter()
            .any(|(done, until)| *until > time && horizontal(*done, place) < radius)
    };
    let mut places: Vec<(f32, i32, i32)> = (-steps..=steps)
        .flat_map(|dx| (-steps..=steps).map(move |dz| (dx * GRASS_SCAN_STEP, dz * GRASS_SCAN_STEP)))
        .map(|(dx, dz)| ((dx as f32).hypot(dz as f32), base[0] + dx, base[2] + dz))
        .filter(|(distance, x, z)| {
            *distance >= 16.
                && *distance <= GRASS_SCAN_RADIUS as f32
                && !searched(*x, *z, SEARCHED_RADII[1])
        })
        .collect();
    places.sort_by(|a, b| {
        searched(a.1, a.2, SEARCHED_RADII[0])
            .cmp(&searched(b.1, b.2, SEARCHED_RADII[0]))
            .then(a.0.total_cmp(&b.0))
    });
    let found = places.into_iter().find_map(|(_, x, z)| {
        let y = open_grass_at(stream, collisions, x, z, base[1])?;
        let grass = [(4, 0), (-4, 0), (0, 4), (0, -4), (3, 3), (3, -3), (-3, 3), (-3, -3)]
            .into_iter()
            .filter(|(dx, dz)| {
                open_grass_at(stream, collisions, x + dx, z + dz, y)
                    .is_some_and(|side| (side - y).abs() <= 3)
            })
            .count();
        (grass >= 5).then_some([x as f32 + 0.5, y as f32, z as f32 + 0.5])
    });
    gear.hunt.grass_scan.set(Some((now, base, found)));
    found
}

/// Loaded natural ground farthest from every place already searched. Without
/// it, a search with no fresh grass in view walked back to the known wood site
/// again and again.
fn fresh_ground_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    feet: [f32; 3],
    now: Duration,
    local: bool,
) -> Option<[f32; 3]> {
    let time = crate::play::progress::stamp();
    let searched: Vec<[f32; 3]> = gear
        .hunt
        .searched
        .iter()
        .filter(|(_, until)| *until > time)
        .map(|(place, _)| *place)
        .collect();
    let mut places: Vec<(f32, [f32; 3])> = [56_f32, 48., 40., 32.]
        .into_iter()
        .flat_map(|distance| {
            (0..16_u8).map(move |turn| {
                let angle = f32::from(turn) * std::f32::consts::TAU / 16.;
                [
                    (feet[0] + distance * angle.cos()).floor() + 0.5,
                    feet[1],
                    (feet[2] + distance * angle.sin()).floor() + 0.5,
                ]
            })
        })
        .map(|place| {
            let clear = searched
                .iter()
                .map(|done| horizontal(*done, place))
                .fold(96., f32::min);
            (clear, place)
        })
        .filter(|(clear, place)| *clear >= 10. && (!local || gear.within_material_radius(*place)))
        .collect();
    places.sort_by(|a, b| b.0.total_cmp(&a.0));
    let base_y = feet[1].floor() as i32;
    let found = places.into_iter().find_map(|(clear, place)| {
        let (x, z) = (place[0].floor() as i32, place[2].floor() as i32);
        (base_y - 20..=base_y + 20).rev().find_map(|y| {
            let cell = [x, y, z];
            // Cheap test first: the full check also looks for builds nearby.
            (terrain::identifier(stream, collisions, cell) == Some("minecraft:air")
                && terrain::identifier(stream, collisions, [x, y - 1, z])
                    .is_some_and(terrain::natural_solid)
                && health::natural_standing(stream, collisions, cell)
                && !gear
                    .rejected
                    .iter()
                    .any(|(done, until)| *until > now && *done == cell))
            .then_some((clear, [place[0], y as f32, place[2]]))
        })
    });
    let (clear, goal) = found?;
    tracing::debug!(clear, ?goal, "Hunt picked fresh ground");
    Some(goal)
}

/// Natural open-ground destination for roaming outward to locate wild sheep
/// or wild food when none is currently loaded near the player: the nearest
/// grassland not searched lately, then the freshest other ground, or else
/// ground learned earlier.
pub(super) fn outward_search_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    feet: [f32; 3],
    now: std::time::Duration,
) -> Option<[f32; 3]> {
    let dim = stream.current_dimension();
    if let Some(goal) = open_grass_goal(stream, collisions, gear, feet, now) {
        return Some(goal);
    }
    if let Some(goal) = fresh_ground_goal(stream, collisions, gear, feet, now, false) {
        return Some(goal);
    }
    let safe_exit = gear
        .safe_exit
        .filter(|(d, _)| *d == dim)
        .map(|(_, p)| p)
        .filter(|p| horizontal(feet, *p) > 16.);
    let wood_site = gear
        .wood_site
        .filter(|(d, _)| *d == dim)
        .map(|(_, p)| p)
        .filter(|p| horizontal(feet, *p) > 16.);
    health::food_relocation_goal(stream, collisions, feet, [safe_exit, wood_site], &gear.rejected)
}

/// True when a loaded wild sheep of the needed wool colour is inside hunt range.
pub(super) fn loaded_sheep_present(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    player: &PlayerState,
    feet: [f32; 3],
    home: Option<[f32; 3]>,
) -> bool {
    let dy_limit = animal_vertical_limit(home, feet);
    stream.authority().remote_actors().any(|actor| {
        wild_animal_allowed(stream, collisions, actor)
            && actor_kind_str(actor) == "minecraft:sheep"
            && sheep_matches_held_wool(player, actor)
            && horizontal(feet, actor.position) <= HUNT_SCAN_RADIUS
            && (actor.position[1] - feet[1]).abs() <= dy_limit
    })
}

/// Walk goal when wool is needed and no matching sheep is loaded: the last
/// sheep sighting, then open-grass sweep waypoints.
pub(super) fn wool_travel_goal(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    feet: [f32; 3],
    now: Duration,
) -> Option<[f32; 3]> {
    if let Some(ground) = gear.hunt.sheep_ground(gear, now)
        && (ground[1] - feet[1]).abs() <= 12.
        && horizontal(feet, ground) > 8.
    {
        return Some(ground);
    }
    let base = feet.map(|v| v.floor() as i32);
    if let Some((at, cell, found)) = gear.hunt.wool_scan.get()
        && now.saturating_sub(at) < Duration::from_secs(3)
        && (cell[0] - base[0]).abs() + (cell[2] - base[2]).abs() <= 12
        && found.is_none_or(|goal| gear.within_material_radius(goal))
    {
        return found;
    }
    // Bed wool is a material trip (the brain boosts it like gather_wood),
    // so the grass sweep uses the material radius, not the 40-block day
    // radius: sheep ground beyond 40 blocks from home was never searched.
    let found = open_grass_goal(stream, collisions, gear, feet, now)
        .filter(|goal| gear.within_material_radius(*goal))
        .or_else(|| fresh_ground_goal(stream, collisions, gear, feet, now, true));
    gear.hunt.wool_scan.set(Some((now, base, found)));
    found
}

/// Select the best wild animal currently loaded and eligible for hunting.
#[allow(clippy::too_many_arguments)]
pub(super) fn pick_live_animal<'a>(
    stream: &'a WorldStream,
    collisions: &PhysicsCollisionRegistries,
    gear: &Gear,
    player: &PlayerState,
    feet: [f32; 3],
    home: Option<[f32; 3]>,
    now: Duration,
    want_wool: bool,
) -> Option<&'a client_world::ActorSnapshot> {
    let dy_limit = animal_vertical_limit(home, feet);
    let want_leather = super::super::outfit::needs_leather(player);
    let starving = health::critically_hungry(player);
    // A sheep above the respawn cave can still be the closest one to home.
    // Rank by colour before distance so a matching sheep wins over a nearer one.
    let mut best: Option<(u8, u8, f32, f32, &'a client_world::ActorSnapshot)> = None;
    for actor in stream.authority().remote_actors() {
        let roaming =
            gear.hunt.seen_wild(actor.runtime_id) && still_roaming(stream, collisions, actor);
        if !roaming && !wild_animal_allowed(stream, collisions, actor) {
            continue;
        }
        if gear.food_animal_avoided(actor.runtime_id, now) {
            continue;
        }
        let hdist = horizontal(feet, actor.position);
        let dy = (actor.position[1] - feet[1]).abs();
        if !want_wool && (hdist > HUNT_SCAN_RADIUS || dy > dy_limit) {
            continue;
        }
        let kind = actor_kind_str(actor);
        if want_wool && (kind != "minecraft:sheep"
            || !gear.wool_in_range(actor.position)) {
            continue;
        }
        let sheep_rank = if want_wool {
            sheep_colour_rank(player, actor)
        } else if want_leather && !starving {
            u8::from(kind != "minecraft:cow")
        } else {
            // For food alone the nearest animal is the best one.
            0
        };
        let stand_rank = u8::from(
            health::relocation_standing_cell(stream, collisions, actor.position).is_none(),
        );
        let cow_bonus = if want_leather && !starving && kind == "minecraft:cow" {
            -6.0
        } else {
            0.0
        };
        let species_cost = match kind {
            "minecraft:sheep" | "minecraft:cow" | "minecraft:mooshroom" | "minecraft:pig" => 0.0,
            "minecraft:chicken" | "minecraft:rabbit" => 6.0,
            _ => 12.0,
        };
        let score = hdist + dy * 4.0 + species_cost + cow_bonus;
        if best.is_none_or(|(sheep, stand, height, b, _)| {
            (sheep_rank, stand_rank, dy, score) < (sheep, stand, height, b)
        }) {
            best = Some((sheep_rank, stand_rank, dy, score, actor));
        }
    }
    best.map(|(_, _, _, _, a)| a)
}

/// True when a loaded wild food animal is still inside hunt scan range.
pub(super) fn loaded_food_animal_present(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    home: Option<[f32; 3]>,
) -> bool {
    let dy_limit = animal_vertical_limit(home, feet);
    stream.authority().remote_actors().any(|actor| {
        wild_animal_allowed(stream, collisions, actor)
            && horizontal(feet, actor.position) <= HUNT_SCAN_RADIUS
            && (actor.position[1] - feet[1]).abs() <= dy_limit
    })
}

/// Standing cell beside a live animal, or the animal position if no stand is loaded.
pub(super) fn animal_stand(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    pos: [f32; 3],
) -> [f32; 3] {
    health::relocation_standing_cell(stream, collisions, pos).unwrap_or(pos)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn nearest_wild_drop(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    center: [f32; 3],
    radius: f32,
    rejected: &[([i32; 3], Duration)],
    now: Duration,
    predicate: fn(&str) -> bool,
) -> Option<[f32; 3]> {
    let mut drops = Vec::new();
    stream.authority().dropped_items_into(0., &mut drops);
    drops
        .iter()
        .filter(|d| {
            d.item.identifier.as_deref().is_some_and(predicate)
                && (d.position[1] - feet[1]).abs() < 6.
                && horizontal(center, d.position) <= radius
                && wild_drop_allowed(stream, collisions, d.position)
                && !rejected.iter().any(|(pt, until)| {
                    *until > now && *pt == d.position.map(|v| v.floor() as i32)
                })
        })
        .min_by(|a, b| horizontal(feet, a.position).total_cmp(&horizontal(feet, b.position)))
        .map(|d| d.position)
}

/// Find the closest harvestable ripe wild sweet berry bush or melon block
/// outside guarded builds.
pub(super) fn nearest_wild_food_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    rejected: &[([i32; 3], Duration)],
    now: Duration,
) -> Option<([i32; 3], bool)> {
    let base = feet.map(|v| v.floor() as i32);
    let mut best: Option<(i32, [i32; 3], bool)> = None;
    for x in -16i32..=16 {
        for z in -16i32..=16 {
            for y in -2i32..=3 {
                let p = [base[0] + x, base[1] + y, base[2] + z];
                let Some(berries) = health::wild_food_block(stream, collisions, p) else {
                    continue;
                };
                if rejected.iter().any(|(pt, until)| *until > now && *pt == p) {
                    continue;
                }
                if terrain::constructed_near(stream, collisions, p, 3)
                    || terrain::threatens_structure(stream, collisions, p, &[])
                {
                    continue;
                }
                let cost = x * x + z * z + 4 * y * y + if berries { 0 } else { 16 };
                if best.is_none_or(|(b, _, _)| cost < b) {
                    best = Some((cost, p, berries));
                }
            }
        }
    }
    best.map(|(_, p, b)| (p, b))
}

/// Standing position beside a sweet berry bush so harvesting does not step into
/// the thorns when an adjacent dry cell is available.
pub(super) fn berry_stand_position(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    target: [i32; 3],
    feet: [f32; 3],
) -> [f32; 3] {
    let world = sim::PaletteWorld::for_movement(
        stream.collision_store(),
        collisions.registry(stream.network_id_mode()),
        stream.current_dimension(),
    );
    let mut best: Option<(f32, [f32; 3])> = None;
    for dx in -2i32..=2 {
        for dz in -2i32..=2 {
            if dx == 0 && dz == 0 {
                continue;
            }
            let cx = target[0] as f32 + dx as f32 + 0.5;
            let cz = target[2] as f32 + dz as f32 + 0.5;
            let Some(stand) = super::super::super::observer::navigation::standing(
                &world,
                cx,
                cz,
                target[1] as f32 + 0.35,
            ) else {
                continue;
            };
            if (stand[1] - target[1] as f32).abs() > 1.2 {
                continue;
            }
            let gap = (stand[0] - (target[0] as f32 + 0.5))
                .hypot(stand[2] - (target[2] as f32 + 0.5));
            if !(1.1..=2.8).contains(&gap) {
                continue;
            }
            let cost = horizontal(feet, stand);
            if best.is_none_or(|(b, _)| cost < b) {
                best = Some((cost, stand));
            }
        }
    }
    best.map(|(_, p)| p)
        .unwrap_or([target[0] as f32 + 0.5, target[1] as f32, target[2] as f32 + 0.5])
}
