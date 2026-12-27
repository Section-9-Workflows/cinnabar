//! One mining choice owns one resource. A stair cut only exposes more terrain.
use super::*;

pub(super) const IRON: &str = "minecraft:iron_ore";
pub(super) const STONE: &str = "minecraft:stone";
pub(super) const STAIR: &str = "iron_stair";

/// Count only the requested drop, even if another item arrived on the same tick.
pub(super) fn gained(active: &ActiveDecision, inv: &BTreeMap<String, u32>) -> bool {
    let id = match active.params.get("ore").and_then(Value::as_str) {
        Some(IRON | "iron" | "minecraft:deepslate_iron_ore") => "minecraft:raw_iron",
        Some(STONE) => "minecraft:cobblestone",
        Some(STAIR) => return false,
        _ => return mined_item_total(inv) > mined_item_total(&active.before_inventory),
    };
    inv.get(id).copied().unwrap_or_default()
        > active.before_inventory.get(id).copied().unwrap_or_default()
}

/// Follow the slope away from home for at most six levels below its floor.
/// Recompute the next cut from loaded terrain after every interruption.
pub(super) fn stair(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    feet: [f32; 3],
    state: &MenuState,
) -> Option<[i32; 3]> {
    let home = state.home?;
    if state.night || state.storm || !state.threats.is_empty()
        || !(10.0..=24.0).contains(&horizontal(feet, home))
        || !(home[1] - 5.5..=home[1] + 2.).contains(&feet[1])
        || !state.iron_ore_cells.is_empty()
    {
        return None;
    }
    let [x,y,z] = feet.map(|v| v.floor() as i32);
    let dx = feet[0] - home[0];
    let dz = feet[2] - home[2];
    let (x,z) = if dx.abs() >= dz.abs() {
        (x + dx.signum() as i32, z)
    } else {
        (x,z + dz.signum() as i32)
    };
    let at = |p| terrain::identifier(stream, collisions, p);
    let solid = |p| matches!(at(p), Some("minecraft:stone" | "minecraft:deepslate"
        | "minecraft:granite" | "minecraft:andesite" | "minecraft:diorite"
        | "minecraft:dirt" | "minecraft:grass_block" | "minecraft:tuff"));
    let clear = |p| matches!(at(p), Some("minecraft:air" | "minecraft:cave_air"));
    if !solid([x,y-2,z]) || terrain::constructed_near(stream,collisions,[x,y-1,z],4) {
        return None;
    }
    let mut cut = None;
    for h in (y-1..=y+1).rev() {
        let cell = [x,h,z];
        if clear(cell) {
            continue;
        }
        if !solid(cell) || terrain::threatens_structure(stream,collisions,cell,&[]) {
            return None;
        }
        for p in [[x-1,h,z],[x+1,h,z],[x,h,z-1],[x,h,z+1],[x,h+1,z]] {
            if !solid(p) && !clear(p) {
                return None;
            }
        }
        cut.get_or_insert(cell);
    }
    cut
}
