use super::{Gear, count, crafting, health, outfit, sword};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Diagnostic state for the campaign receipt. It records what the server
/// confirmed and never gates a choice, a mission or campaign advance.
#[derive(Default)]
pub(super) struct Continuity {
    last: u64,
    generation: u64,
    deaths: u32,
    dead: bool,
    last_kit: Option<bool>,
    losses: u32,
    returns: u32,
    outside: bool,
    binding_seen: Option<Option<bool>>,
    start: Option<Value>,
    hour: Option<Value>,
    pub(super) chest: Option<[i32; 3]>,
    pub(super) deposit: Option<u64>,
    pub(super) withdrawal: Option<u64>,
    pub(super) pending: Option<([i32; 3], String, u32, u32, bool)>,
}

impl Gear {
    pub(in crate::play) fn campaign_receipt(
        &mut self, stream: &WorldStream, blocks: &PhysicsCollisionRegistries,
        player: &PlayerState, alive: Option<bool>,
        inventory: &BTreeMap<String, u32>, generation: u64,
    ) -> Value {
        let now = crate::play::progress::stamp();
        if generation == 0 {
            return json!({"status": "unknown"});
        }
        let ledger = player.inventory.ledger();
        let settled = !ledger.resync_required() && ledger.pending_request_count() == 0;
        let mut feet = stream.resolved_server_position().position;
        feet[1] -= protocol::PLAYER_NETWORK_OFFSET;
        let site = self.shelter.as_ref().filter(|s| s.dimension == stream.current_dimension());
        let inside = site.is_some_and(|s| s.contains(feet) && s.loaded(stream, blocks));
        let outside = site.is_some_and(|s| !s.contains(feet)
            && (feet[0] - s.mouth[0] as f32 - 0.5).hypot(feet[2] - s.mouth[2] as f32 - 0.5) > 3.);
        let kit = count(player, sword) > 0 && count(player, |i| i.ends_with("_pickaxe")) > 0
            && count(player, health::safe_food) > 0;
        let binding = self.live_bed_binding(stream, blocks);
        if self.continuity.binding_seen != Some(binding) {
            let first = self.continuity.binding_seen.is_none();
            self.continuity.binding_seen = Some(binding);
            if !first {
                self.events.push(json!({"kind": "bed_binding_observed", "bound": binding,
                    "bed": self.camp.bed_cell(), "spawn": stream.authority().personal_spawn()}));
            }
        }
        let c = &mut self.continuity;
        if generation != c.generation {
            *c = Continuity { generation, ..Default::default() };
        }
        if alive != Some(true) || stream.current_dimension() != 0 || now < c.last
            || now.saturating_sub(c.last) > 10
        {
            if alive == Some(false) && !c.dead {
                c.deaths += 1;
                c.dead = true;
            }
            if now < c.last || now.saturating_sub(c.last) > 10 || alive.is_none() {
                c.start = None;
                c.hour = None;
                c.last_kit = None;
            }
            c.last = now;
            if alive != Some(true) || stream.current_dimension() != 0 {
                return json!({"status": "unknown", "alive": alive});
            }
        }
        c.last = now;
        c.dead = false;
        if settled {
            if c.last_kit == Some(true) && !kit {
                c.losses += 1;
            }
            c.last_kit = Some(kit);
        }
        if outside {
            c.outside = true;
        }
        if inside && c.outside {
            c.returns += 1;
            c.outside = false;
        }
        if settled && c.start.as_ref().is_none_or(|base| {
            now.saturating_sub(base["at"].as_u64().unwrap_or(0)) >= 3600
        }) {
            let placed = self.campaign.monument_placements.iter().map(|p| p.position)
                .collect::<std::collections::BTreeSet<_>>().len();
            let worn = outfit::worn_outfit_map(player);
            let snap = json!({"at": now, "inventory": inventory,
                "food": count(player, health::safe_food),
                "wood": count(player, crafting::is_log),
                "tools": count(player, |id| sword(id)
                    || id.ends_with("_pickaxe") || id.ends_with("_axe") || id.ends_with("_shovel")),
                "armor": worn,
                "armor_count": worn.keys().filter(|k| **k != "offhand").count(),
                "returns": c.returns, "deaths": c.deaths, "kit_losses": c.losses, "kit": kit,
                "home": self.campaign.home_terms,
                "binding": binding, "deposit": c.deposit, "retrieval": c.withdrawal,
                "chapter": self.campaign.chapter_index, "monument": placed});
            let base = c.start.get_or_insert_with(|| snap.clone());
            if now.saturating_sub(base["at"].as_u64().unwrap_or(now)) >= 3600 {
                let mut delta = BTreeMap::new();
                for key in ["food", "wood", "tools", "chapter", "monument", "armor_count",
                    "returns", "deaths", "kit_losses"] {
                    if let (Some(a), Some(b)) = (base[key].as_i64(), snap[key].as_i64()) {
                        delta.insert(key, b - a);
                    }
                }
                let mut retained = BTreeMap::new();
                let mut changes = BTreeMap::new();
                if let Some(old) = base["inventory"].as_object() {
                    for id in old.keys().chain(inventory.keys()) {
                        let before = base["inventory"][id].as_i64().unwrap_or(0);
                        let after = snap["inventory"][id].as_i64().unwrap_or(0);
                        if before != after {
                            changes.insert(id, after - before);
                        }
                        if before.min(after) > 0 {
                            retained.insert(id, before.min(after));
                        }
                    }
                }
                c.hour = Some(json!({"before": base, "after": snap, "delta": delta,
                    "inventory_delta": changes, "retained_at_endpoints": retained}));
                *base = snap;
            }
        }
        json!({"at": now, "client": crate::play::manders::client_build_id(),
            "generation": generation, "binding": binding,
            "home_loaded": site.is_some_and(|s| s.loaded(stream, blocks)),
            "status": if settled { "current" } else { "unknown" },
            "kit": c.last_kit, "kit_losses": c.losses, "deaths": c.deaths, "returns": c.returns,
            "server_feet": feet, "settled": settled,
            "deposit": c.deposit, "retrieval": c.withdrawal, "hour": c.hour})
    }
}
