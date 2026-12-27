//! Going back for the items a death dropped: what lies there, how long it may
//! still lie there, and which hostiles were last seen beside it.
use super::super::{Gear, Objective, close, menu};
use super::scan::{actor_kind_str, distance3, horizontal};
use super::{FoodChoiceStep, HuntPath, is_wool};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};

/// `params.kind` of a `hunt_animals` offer that means "fetch what I dropped".
const RECOVER_DROPS: &str = "recover_drops";
/// Dropped items despawn after five minutes in loaded ground; allow for the
/// seconds between the death and the next look.
const DESPAWN_SECONDS: f32 = 285.;
/// Items only age while a player keeps their ground loaded. This far from the
/// spot the player is counted as keeping it loaded.
const LOADED_DISTANCE: f32 = 96.;
/// Stop offering the trip this long after the death, whatever was loaded. Other
/// players can keep the ground loaded too, which the player cannot see.
const WINDOW_SECONDS: u64 = 3600;
/// Hostiles this close to the dropped items are counted in the offer.
const HOSTILE_RADIUS: f32 = 16.;
/// From here the client sees the hostiles beside the items for itself.
const SPOT_IN_VIEW: f32 = 32.;
/// Items can drift or roll this far from the place of death.
const DRIFT: f32 = 16.;
/// After finding no way to the items, wait this long before offering them again.
const NO_WAY_WAIT: Duration = Duration::from_secs(45);
/// Forget the items after this many trips that found no way.
const NO_WAY_TRIES: u32 = 4;
/// How long to stand at the spot, or at an item, before giving it up.
const ARRIVED_WAIT: Duration = Duration::from_secs(3);
/// Items not worth a trip by themselves. The trip takes the place of a hunt on
/// the menu, so a piece of rotten flesh would hide the sheep.
const FILLER: [&str; 16] = [
    "minecraft:dirt",
    "minecraft:gravel",
    "minecraft:sand",
    "minecraft:cobblestone",
    "minecraft:cobbled_deepslate",
    "minecraft:andesite",
    "minecraft:diorite",
    "minecraft:granite",
    "minecraft:tuff",
    "minecraft:netherrack",
    "minecraft:stick",
    "minecraft:rotten_flesh",
    "minecraft:spider_eye",
    "minecraft:bone",
    "minecraft:flint",
    "minecraft:wheat_seeds",
];

/// Items a death dropped, kept across lives and client restarts.
#[derive(Clone, Serialize, Deserialize)]
pub(in super::super) struct LostDrops {
    dimension: i32,
    position: [f32; 3],
    /// Epoch second of the death.
    time: u64,
    items: BTreeMap<String, u32>,
    /// Seconds the ground was loaded since the death.
    loaded: f32,
    /// Hostiles last seen within `HOSTILE_RADIUS`: type and distance.
    hostiles: Vec<(String, f32)>,
}

impl LostDrops {
    /// The loss as recorded at the death. Nothing when it held only filler.
    fn from_loss(loss: &Value) -> Option<Self> {
        let items: BTreeMap<String, u32> = serde_json::from_value(loss["items"].clone()).ok()?;
        items
            .iter()
            .any(|(id, n)| *n > 0 && !FILLER.contains(&id.as_str()))
            .then_some(())?;
        Some(Self {
            dimension: loss["dimension"].as_i64()? as i32,
            position: serde_json::from_value(loss["position"].clone()).ok()?,
            time: loss["time"].as_u64()?,
            items,
            loaded: 0.,
            hostiles: Vec::new(),
        })
    }

    /// Whether the loss holds a bed or wool for one.
    fn has_bed_goods(&self) -> bool {
        self.items
            .keys()
            .any(|id| is_wool(id) || super::super::crafting::is_bed(id))
    }

    fn seconds_left(&self) -> u64 {
        let wall = crate::play::progress::stamp().saturating_sub(self.time);
        let left = (DESPAWN_SECONDS - self.loaded).max(0.) as u64;
        left.min(WINDOW_SECONDS.saturating_sub(wall))
    }

    fn open(&self, dimension: i32) -> bool {
        self.dimension == dimension && self.seconds_left() > 0
    }
}

/// Once-a-second bookkeeping behind the offer.
#[derive(Default)]
pub(super) struct RecoverWatch {
    looked_at: Option<Duration>,
    /// Hostiles around the player at the last look: type and place.
    near: Vec<(String, [f32; 3])>,
    /// What the player carried at the last look, to notice items picked up.
    carried: BTreeMap<String, u32>,
    /// Since when the player has stood at the current goal of the trip.
    waiting_since: Option<Duration>,
    /// Trips to this loss that found no way there, and when to offer the next.
    no_way: u32,
    retry_at: Option<Duration>,
}

impl Gear {
    /// Remember a death's dropped items. A later loss without a bed or wool
    /// does not replace one that may still lie somewhere.
    pub(in super::super) fn note_lost_drops(&mut self, loss: &Value) {
        let Some(mut lost) = LostDrops::from_loss(loss) else {
            return;
        };
        if let Some(held) = &self.hunt.lost
            && held.open(lost.dimension)
            && held.has_bed_goods()
            && !lost.has_bed_goods()
        {
            return;
        }
        lost.hostiles = beside(&self.hunt.recover.near, lost.position);
        self.hunt.recover.waiting_since = None;
        self.hunt.recover.no_way = 0;
        self.hunt.recover.retry_at = None;
        self.hunt.lost = Some(lost);
    }

    pub(super) fn lost_drops_memory(&self) -> Value {
        json!(self.hunt.lost)
    }

    /// Whether the last death's drops may still lie there in `dimension`.
    pub(in crate::play::gear) fn lost_drops_open(&self, dimension: i32) -> bool {
        self.hunt.lost.as_ref().is_some_and(|lost| lost.open(dimension))
    }

    /// Restore the saved record, including "nothing left to fetch". A save
    /// from an older client has no record and keeps what the loss itself says.
    pub(super) fn restore_lost_drops(&mut self, saved: &Value) {
        if let Some(value) = saved.get("lost_drops") {
            self.hunt.lost = serde_json::from_value(value.clone()).unwrap_or_default();
        }
    }

    /// Keep the despawn clock, the hostiles beside the items and the list of
    /// what still lies there up to date. Call on every update while alive.
    pub(in super::super) fn watch_lost_drops(
        &mut self,
        stream: &WorldStream,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        let watch = &mut self.hunt.recover;
        let since = watch.looked_at.map(|at| now.saturating_sub(at));
        if since.is_some_and(|gap| gap < Duration::from_secs(1)) {
            return;
        }
        watch.looked_at = Some(now);
        watch.near = stream
            .authority()
            .remote_actors()
            .filter(|a| crate::play::observer::hostile(a))
            .filter(|a| distance3(a.position, feet) <= SPOT_IN_VIEW + HOSTILE_RADIUS)
            .map(|a| (actor_kind_str(a).to_owned(), a.position))
            .collect();
        let carried = menu::inventory_snapshot(player);
        let before = std::mem::replace(&mut watch.carried, carried);
        let Some(lost) = &mut self.hunt.lost else {
            return;
        };
        if lost.dimension != stream.current_dimension() {
            return;
        }
        let away = horizontal(feet, lost.position);
        if away <= LOADED_DISTANCE {
            lost.loaded += since.map_or(0., |gap| gap.as_secs_f32().min(5.));
        }
        if away <= SPOT_IN_VIEW {
            lost.hostiles = beside(&watch.near, lost.position);
        }
        if away <= DRIFT + 4. {
            for (id, count) in &watch.carried {
                let gained = count.saturating_sub(before.get(id).copied().unwrap_or(0));
                if gained > 0
                    && let Some(left) = lost.items.get_mut(id)
                {
                    *left = left.saturating_sub(gained);
                }
            }
            lost.items.retain(|_, n| *n > 0);
        }
        if lost.items.keys().all(|id| FILLER.contains(&id.as_str())) {
            tracing::info!(position = ?lost.position, "Dropped items recovered");
            self.hunt.lost = None;
        }
    }

    /// Goal, reason and params of the return trip while the items may still lie there.
    pub(super) fn recover_drops_offer(
        &self,
        dimension: i32,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<([f32; 3], &'static str, Value)> {
        if self.hunt.recover.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        let lost = self.hunt.lost.as_ref().filter(|l| l.open(dimension))?;
        let nearest = lost.hostiles.iter().min_by(|a, b| a.1.total_cmp(&b.1));
        let distance = f64::from((distance3(feet, lost.position) * 10.).round()) / 10.;
        Some((
            lost.position,
            "Return for the items dropped at the last death",
            json!({
                "kind": RECOVER_DROPS,
                "items": lost.items,
                "seconds_left": lost.seconds_left(),
                "distance": distance,
                "hostiles_near_drop": {
                    "count": lost.hostiles.len(),
                    "nearest_type": nearest.map(|(kind, _)| kind),
                },
            }),
        ))
    }

    /// One tick of the return trip, which succeeds once the items are carried
    /// again. `None` when this choice never had anything to fetch.
    pub(in super::super) fn recover_drops(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<FoodChoiceStep> {
        if !self.hunt.recovering && self.hunt.recover.retry_at.is_some_and(|at| now < at) {
            return None;
        }
        let Some(lost) = self
            .hunt
            .lost
            .as_ref()
            .filter(|l| l.open(stream.current_dimension()))
        else {
            return self.hunt.recovering.then_some(FoodChoiceStep::Succeeded);
        };
        let spot = lost.position;
        let mut drops = Vec::new();
        stream.authority().dropped_items_into(0., &mut drops);
        // These lie where the player died and match what it lost, so they are
        // its own even beside a build.
        let next = drops
            .iter()
            .filter(|d| {
                d.item
                    .identifier
                    .as_deref()
                    .is_some_and(|id| lost.items.contains_key(id))
                    && horizontal(d.position, spot) <= DRIFT
                    && (d.position[1] - spot[1]).abs() <= DRIFT
                    && !self.rejected.iter().any(|(cell, until)| {
                        *until > now && *cell == d.position.map(|v| v.floor() as i32)
                    })
            })
            .map(|d| d.position)
            .min_by(|a, b| distance3(feet, *a).total_cmp(&distance3(feet, *b)));
        let (goal, radius) = next.map_or((spot, 3.), |p| (p, 1.2));
        close(player);
        let path = self.go_to_with_pathfind(
            stream,
            collisions,
            player,
            feet,
            now,
            goal,
            radius,
            "Hunt pathfind: returning for dropped items",
        );
        match path {
            HuntPath::Failed(reason) if next.is_some() => {
                tracing::info!(?goal, reason, "Hunt could not reach a dropped item");
                self.rejected
                    .push((goal.map(|v| v.floor() as i32), now + Duration::from_secs(60)));
            }
            HuntPath::Failed(reason) => {
                // One failed search often says more about where the player
                // stands than about the items, so keep them for another try.
                let watch = &mut self.hunt.recover;
                watch.no_way += 1;
                watch.retry_at = Some(now + NO_WAY_WAIT);
                let forget = watch.no_way >= NO_WAY_TRIES;
                tracing::info!(?spot, reason, forget, "Hunt found no way to the dropped items");
                if forget {
                    self.hunt.lost = None;
                }
                return Some(FoodChoiceStep::Failed("drops_unreachable"));
            }
            HuntPath::Arrived => {
                self.goal = Some(goal);
                let since = *self.hunt.recover.waiting_since.get_or_insert(now);
                if now.saturating_sub(since) >= ARRIVED_WAIT {
                    self.hunt.recover.waiting_since = None;
                    if next.is_none() {
                        tracing::info!(?spot, "Hunt found no more dropped items at the last death");
                        self.hunt.lost = None;
                        return Some(FoodChoiceStep::Failed("drops_gone"));
                    }
                    self.rejected
                        .push((goal.map(|v| v.floor() as i32), now + Duration::from_secs(60)));
                }
            }
            HuntPath::Active => self.hunt.recover.waiting_since = None,
        }
        self.hunt.recovering = true;
        self.pursue(
            Objective::RecoverItems,
            "Brain choice: return for dropped items",
        );
        self.note("Hunting: returning for dropped items");
        Some(FoodChoiceStep::Active)
    }
}

/// The hostiles near `spot`, as type and distance from it.
fn beside(near: &[(String, [f32; 3])], spot: [f32; 3]) -> Vec<(String, f32)> {
    near.iter()
        .map(|(kind, at)| (kind.clone(), distance3(*at, spot)))
        .filter(|(_, away)| *away <= HOSTILE_RADIUS)
        .collect()
}
