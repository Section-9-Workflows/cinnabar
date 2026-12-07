//! Recover visible supplies near a recent death without returning blindly to danger.
use super::{Gear, Objective, close, count};
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};

#[derive(Default)]
pub(super) struct Salvage {
    loss: Value,
    target: Option<Target>,
    skipped: BTreeSet<u64>,
    search_at: Duration,
}

struct Target {
    runtime_id: u64,
    item: String,
    before: u32,
    distance: f32,
    advanced_at: Duration,
}

impl Salvage {
    pub fn reset_movement(&mut self) {
        self.target = None;
        self.search_at = Duration::ZERO;
    }
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

impl Gear {
    pub fn remember_loss(&mut self, loss: &Value) {
        self.salvage = Salvage {
            loss: loss.clone(),
            ..Default::default()
        };
    }

    pub fn loss_snapshot(&self) -> &Value {
        &self.salvage.loss
    }

    pub(super) fn recover_supplies(
        &mut self,
        stream: &WorldStream,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let epoch = super::super::progress::stamp();
        let loss = &self.salvage.loss;
        let Ok(position) = serde_json::from_value::<[f32; 3]>(loss["position"].clone()) else {
            return false;
        };
        if position.iter().any(|v| !v.is_finite())
            || loss["dimension"] != stream.current_dimension()
            || epoch.saturating_sub(loss["time"].as_u64().unwrap_or(0)) > 300
            || self.health_recovery
            || player.inventory.ledger().resync_required()
        {
            self.salvage.reset_movement();
            return false;
        }
        let dangerous = |p| {
            stream
                .authority()
                .remote_actors()
                .any(|a| super::super::observer::hostile(a) && distance(a.position, p) < 16.)
        };
        if dangerous(feet) {
            self.salvage.reset_movement();
            return false;
        }
        if let Some(target) = &self.salvage.target {
            let gained = count(player, |id| id == target.item).saturating_sub(target.before);
            if gained > 0 {
                self.events
                    .push(json!({"kind":"recovery_inventory_gain","item":target.item,
                    "increase":gained,"position":feet,
                    "note":"Inventory gain near a matching drop; item ownership is not known"}));
                let remaining = self.salvage.loss["items"][&target.item]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(u64::from(gained));
                self.salvage.loss["items"][&target.item] = json!(remaining);
                self.salvage.target = None;
            }
        }
        if self.salvage.target.is_none() && now < self.salvage.search_at {
            return false;
        }
        let mut drops = Vec::new();
        stream.authority().dropped_items_into(0., &mut drops);
        let candidate = drops
            .iter()
            .filter(|d| {
                let id = d.item.identifier.as_deref().unwrap_or("");
                self.salvage.loss["items"][id].as_u64().unwrap_or(0) > 0
                    && !self.salvage.skipped.contains(&d.runtime_id)
                    && distance(d.position, position) < 8.
                    && distance(d.position, feet) < 24.
                    && !dangerous(d.position)
                    && self
                        .salvage
                        .target
                        .as_ref()
                        .is_none_or(|t| t.runtime_id == d.runtime_id)
            })
            .min_by(|a, b| distance(a.position, feet).total_cmp(&distance(b.position, feet)));
        let Some(drop) = candidate else {
            self.salvage.target = None;
            self.salvage.search_at = now + Duration::from_secs(2);
            return false;
        };
        let gap = distance(drop.position, feet);
        let target = self.salvage.target.get_or_insert_with(|| {
            let item = drop.item.identifier.as_deref().unwrap_or("").to_owned();
            Target {
                runtime_id: drop.runtime_id,
                before: count(player, |id| id == item),
                item,
                distance: gap,
                advanced_at: now,
            }
        });
        if gap < target.distance - 0.3 {
            target.distance = gap;
            target.advanced_at = now;
        } else if now.saturating_sub(target.advanced_at) > Duration::from_secs(12) {
            self.salvage.skipped.insert(target.runtime_id);
            self.events
                .push(json!({"kind":"recovery_abandoned","item":target.item,
                "reason":"No approach or inventory progress","position":drop.position}));
            self.salvage.target = None;
            return false;
        }
        close(player);
        self.goal = Some(drop.position);
        self.pursue(
            Objective::RecoverItems,
            "Nearby lost supplies are visible and no hostile is observed nearby",
        );
        self.note("Recovering visible supplies near the last death");
        true
    }
}
