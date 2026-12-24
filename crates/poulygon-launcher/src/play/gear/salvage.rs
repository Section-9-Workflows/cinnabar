//! Recover visible supplies near a recent death without returning blindly to danger.
use super::{Gear, Objective, RELOCATION_LEG, close, count};
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::{collections::BTreeSet, time::Duration};

/// A trip this close to the death spot is "short" and may run at night: it is
/// within the 24-block window `recover_supplies` itself uses to collect drops.
const RETURN_SHORT: f32 = 24.;
/// Arrival hands over to pickup this close to the death spot. Drops lie within
/// 8 blocks of it, so every qualifying drop stays inside the 24-block window.
const RETURN_ARRIVAL: f32 = 8.;
/// A player attribution older than this is stale, not the killer of this loss.
const KILLER_RECENCY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Salvage {
    loss: Value,
    target: Option<Target>,
    skipped: BTreeSet<u64>,
    search_at: Duration,
    /// One committed return walk per remembered death.
    return_state: ReturnState,
}

#[derive(Default)]
enum ReturnState {
    #[default]
    Idle,
    Travelling(ReturnTrip),
    Spent,
}

struct ReturnTrip {
    /// Session time the trip was committed, for the hurt-on-the-way check.
    started_at: Duration,
    /// Current validated leg, held until it is walked or stops leading in.
    leg: Option<[f32; 3]>,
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

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

fn hostile_near(stream: &WorldStream, p: [f32; 3]) -> bool {
    stream
        .authority()
        .remote_actors()
        .any(|a| super::super::observer::hostile(a) && distance(a.position, p) < 16.)
}

/// The damage record has no dedicated player flag: a mob source is a
/// namespaced identifier such as `minecraft:zombie`, while a player source is
/// a bare username. That is the narrowest honest test available; an
/// unattributed or stale record is never treated as a player killer.
fn player_killer(last: Option<&(Option<String>, Duration)>, now: Duration) -> bool {
    last.and_then(|(source, at)| {
        let source = source.as_deref()?;
        (!source.is_empty() && !source.contains(':')).then_some(*at)
    })
    .is_some_and(|at| now.saturating_sub(at) <= KILLER_RECENCY)
}

impl Gear {
    pub fn remember_loss(&mut self, loss: &Value) {
        self.note_lost_drops(loss);
        self.salvage = Salvage {
            loss: loss.clone(),
            ..Default::default()
        };
    }

    pub fn loss_snapshot(&self) -> &Value {
        &self.salvage.loss
    }

    fn lost_item_count(&self) -> u64 {
        self.salvage.loss["items"]
            .as_object()
            .map(|entries| entries.values().filter_map(Value::as_u64).sum::<u64>())
            .unwrap_or(0)
    }

    /// Whether a committed return walk must now be given up. Called before the
    /// safety branches (so a reason is reported even when cover owns the tick)
    /// and again when the walk itself is evaluated.
    pub(super) fn return_give_up(
        &self,
        stream: &WorldStream,
        feet: [f32; 3],
    ) -> Option<&'static str> {
        let ReturnState::Travelling(trip) = &self.salvage.return_state else {
            return None;
        };
        let epoch = super::super::progress::stamp();
        let Ok(position) =
            serde_json::from_value::<[f32; 3]>(self.salvage.loss["position"].clone())
        else {
            return None;
        };
        if position.iter().any(|v| !v.is_finite()) {
            return None;
        }
        if epoch.saturating_sub(self.salvage.loss["time"].as_u64().unwrap_or(0)) > 300
            || self.salvage.loss["dimension"] != stream.current_dimension()
        {
            Some("expired")
        } else if self.hurt_at.is_some_and(|at| at > trip.started_at) {
            Some("hurt")
        } else if hostile_near(stream, position) {
            Some("hostile")
        } else if (self.dark || self.dusk_near) && horizontal(feet, position) > RETURN_SHORT {
            Some("night")
        } else {
            None
        }
    }

    pub(super) fn abandon_return(&mut self, reason: &'static str, feet: [f32; 3]) {
        let position = serde_json::from_value::<[f32; 3]>(self.salvage.loss["position"].clone())
            .unwrap_or(feet);
        let items = self.lost_item_count();
        self.salvage.return_state = ReturnState::Spent;
        self.salvage.reset_movement();
        self.events.push(json!({
            "kind": "salvage_return_abandoned", "reason": reason,
            "position": position, "distance": horizontal(feet, position),
            "items": items, "at": feet,
        }));
    }

    /// One return walk per death: commit in validated legs toward the death
    /// spot, then hand the actual collection to `recover_supplies`. Returns
    /// true when this tick's goal is committed.
    pub(super) fn salvage_return(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Ok(position) =
            serde_json::from_value::<[f32; 3]>(self.salvage.loss["position"].clone())
        else {
            return false;
        };
        if position.iter().any(|v| !v.is_finite()) {
            return false;
        }
        let items = self.lost_item_count();

        if matches!(self.salvage.return_state, ReturnState::Spent) {
            return false;
        }
        if matches!(self.salvage.return_state, ReturnState::Idle) {
            let epoch = super::super::progress::stamp();
            let expired =
                epoch.saturating_sub(self.salvage.loss["time"].as_u64().unwrap_or(0)) > 300;
            let healthy = !self.health_recovery && self.health_fraction.is_none_or(|h| h >= 0.9);
            let start_distance = horizontal(feet, position);
            let reason = if items == 0 {
                Some("no_items")
            } else if self.salvage.loss["dimension"] != stream.current_dimension() {
                Some("wrong_dimension")
            } else if expired {
                Some("expired")
            } else if !healthy {
                Some("hurt")
            } else if player_killer(self.last_damage.as_ref(), now) {
                Some("killer_player")
            } else if hostile_near(stream, position) {
                Some("hostile")
            } else if (self.dark || self.dusk_near) && start_distance > RETURN_SHORT {
                Some("night")
            } else {
                None
            };
            if let Some(reason) = reason {
                self.abandon_return(reason, feet);
                return false;
            }
            self.salvage.return_state = ReturnState::Travelling(ReturnTrip {
                started_at: now,
                leg: None,
            });
            self.events.push(json!({
                "kind": "salvage_return_started", "position": position,
                "distance": start_distance, "items": items,
            }));
        }

        if let Some(reason) = self.return_give_up(stream, feet) {
            self.abandon_return(reason, feet);
            return false;
        }
        let (started_at, held_leg) = match &self.salvage.return_state {
            ReturnState::Travelling(trip) => (trip.started_at, trip.leg),
            _ => return false,
        };
        let remaining = horizontal(feet, position);
        if remaining <= RETURN_ARRIVAL {
            self.salvage.return_state = ReturnState::Spent;
            return false;
        }
        let leg = held_leg
            .filter(|waypoint| {
                horizontal(feet, *waypoint) > 6. && horizontal(*waypoint, position) < remaining
            })
            .unwrap_or_else(|| {
                let toward = [position[0] - feet[0], position[2] - feet[2]];
                let length = toward[0].hypot(toward[1]).max(0.1);
                let step = RELOCATION_LEG.min(remaining);
                let raw = [
                    feet[0] + toward[0] / length * step,
                    feet[1],
                    feet[2] + toward[1] / length * step,
                ];
                super::health::relocation_standing_cell(stream, collisions, raw)
                    .or_else(|| super::health::relocation_standing_cell(stream, collisions, feet))
                    .unwrap_or(feet)
            });
        self.salvage.return_state = ReturnState::Travelling(ReturnTrip {
            started_at,
            leg: Some(leg),
        });
        self.goal = Some(leg);
        self.pursue(
            Objective::RecoverItems,
            "Returning to recently dropped gear",
        );
        self.note("Returning to recently dropped gear");
        true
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
        if hostile_near(stream, feet) {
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
                    && !hostile_near(stream, d.position)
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
