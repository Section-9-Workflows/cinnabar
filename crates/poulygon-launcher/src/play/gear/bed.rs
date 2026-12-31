//! Bed placement inside our home, respawn registration, and nightly sleep.
//!
//! Placement picks a clear two-block floor footprint inside our home
//! after any planned excavation, keeping openings and containers clear.
//! Respawn registration confirms only from authoritative `SetSpawnPosition`,
//! and sleeping confirms only from the local actor's sleeping flag.
mod place;
use super::crafting::is_bed;
use super::crafting::table::{
    can_interact_block, cell_center, horizontal_dist, stand_near_block,
};
use super::menu::{ActiveDecision, MenuState};
use super::{
    Gear, Objective, SLEEP_CONFIRM_WINDOW, SLEEP_MAX_ATTEMPTS, SLEEP_RETRY_CADENCE, close, count,
    terrain,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::{Value, json};
use std::time::Duration;

const BED_AIM_TIMEOUT: Duration = Duration::from_secs(4);
const BED_POSITION_STALL_TIMEOUT: Duration = Duration::from_secs(8);
const BED_APPROACH_STALL_TIMEOUT: Duration = Duration::from_secs(16);
/// Share of the day at which the server first allows sleep: tick 12542 of 24000.
/// Our night begins a few seconds earlier, and a click then was refused.
const SLEEP_OPENS: f32 = 12_542. / 24_000.;
/// The wake-up after a slept night arrived up to 0.8 s before the clock showed day.
const WAKE_CLOCK_GRACE: Duration = Duration::from_secs(3);
const BED_OFFER_REFUSAL_LOG_CADENCE: Duration = Duration::from_secs(30);
const HOME_BED_DIST: f32 = 12.5;
const HOME_BED_DY: f32 = 4.0;
const BED_SLEEP_MAX_DIST: f32 = 48.0;
/// Blocks along each axis from both bed halves to a stand for sleeping, and
/// to the feet at the click, which may be a little off the stand.
const SLEEP_STAND_REACH: f32 = 2.05;
const SLEEP_CLICK_REACH: f32 = 2.3;
/// Bedrock's monster-refusal box around the bed is 8 blocks horizontally and 5 vertically.
const MONSTER_REFUSAL_HORIZ: f32 = 8.5;
const MONSTER_REFUSAL_VERT: f32 = 5.5;

/// Cardinal horizontal directions matching Bedrock's bed placement facing order
/// (south +Z, west -X, north -Z, east +X).
const CARDINAL_DIRS: [[i32; 2]; 4] = [[0, 1], [-1, 0], [0, -1], [1, 0]];

/// Per-decision transient state for bed placement, respawn registration, and sleep clicks.
#[derive(Default)]
pub(super) struct BedState {
    decision_id: Option<String>,
    /// Planned `(foot, head, foot_ground, stand)` for two-block bed placement.
    place_target: Option<([i32; 3], [i32; 3], [i32; 3], [f32; 3])>,
    place_sent_at: Option<Duration>,
    place_attempts: u8,
    register_sent_at: Option<Duration>,
    register_attempts: u8,
    aim_wait_since: Option<Duration>,
    position_wait_since: Option<Duration>,
    best_approach_dist: Option<f32>,
    route_blocked_since: Option<Duration>,
    stepping_to_stand: bool,
    /// UI FIFO sequence at the latest bed click so only fresh server refusals match.
    notice_seq_at_click: u64,
    /// Rate limit for withholding/refusal diagnostics so logs stay readable.
    pub(super) last_refusal_log: Option<(&'static str, Duration)>,
    /// Bed-checkpoint craft decision running ahead of the expedition leg.
    checkpoint_craft: Option<ActiveDecision>,
    /// Bed-checkpoint placement decision inside a sealed night pocket.
    checkpoint_place: Option<ActiveDecision>,
    /// Annex cell beside the pocket shaft mined out to fit a bed.
    checkpoint_annex: Option<[i32; 3]>,
    checkpoint_kit_logged: bool,
    checkpoint_done_logged: bool,
}

/// Whether `at` is near enough to both halves for the server to allow sleep.
/// A click from 3.2 blocks off the head half was refused as too far.
fn beside_bed(at: [f32; 3], halves: &[[i32; 3]], reach: f32) -> bool {
    halves.iter().all(|&cell| {
        let center = cell_center(cell);
        (at[0] - center[0]).abs() <= reach && (at[2] - center[2]).abs() <= reach
    })
}

impl BedState {
    /// Neither the walk to the bed nor the aim has begun while our night walls stand.
    pub(super) fn wait_for_walls(&mut self) {
        self.position_wait_since = None;
        self.route_blocked_since = None;
        self.aim_wait_since = None;
    }
}

/// Honest, currently executable menu offer for `place_bed` or `sleep_in_bed`.
pub(super) struct BedOffer {
    pub reason: &'static str,
    pub goal: Option<[f32; 3]>,
}

fn is_bed_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    cell: [i32; 3],
) -> Option<bool> {
    terrain::identifier(stream, collisions, cell).map(is_bed)
}

fn is_sleep_blocking_hostile(actor: &client_world::ActorSnapshot) -> bool {
    if actor.life().dead {
        return false;
    }
    matches!(
        &actor.kind,
        protocol::ActorKind::Entity { identifier }
            if matches!(
                identifier.as_ref(),
                "minecraft:zombie"
                    | "minecraft:husk"
                    | "minecraft:drowned"
                    | "minecraft:skeleton"
                    | "minecraft:stray"
                    | "minecraft:bogged"
                    | "minecraft:creeper"
                    | "minecraft:spider"
                    | "minecraft:cave_spider"
                    | "minecraft:enderman"
                    | "minecraft:witch"
                    | "minecraft:slime"
                    | "minecraft:magma_cube"
                    | "minecraft:blaze"
                    | "minecraft:pillager"
                    | "minecraft:vindicator"
                    | "minecraft:ravager"
                    | "minecraft:evoker"
                    | "minecraft:phantom"
                    | "minecraft:zoglin"
                    | "minecraft:piglin_brute"
                    | "minecraft:warden"
            )
    )
}

/// The nearest hostile that would make the server refuse sleep in this bed. A
/// mob near a player still on the way is left to the survival rules.
fn hostile_near_bed(
    stream: &WorldStream,
    halves: &[[i32; 3]],
    feet: [f32; 3],
) -> Option<(String, f32)> {
    let mut nearest: Option<(String, f32)> = None;
    for actor in stream.authority().remote_actors() {
        if !is_sleep_blocking_hostile(actor) {
            continue;
        }
        let blocks_bed = halves.iter().any(|cell| {
            let cx = cell[0] as f32 + 0.5;
            let cy = cell[1] as f32;
            let cz = cell[2] as f32 + 0.5;
            (actor.position[0] - cx).abs() <= MONSTER_REFUSAL_HORIZ
                && (actor.position[2] - cz).abs() <= MONSTER_REFUSAL_HORIZ
                && (actor.position[1] - cy).abs() <= MONSTER_REFUSAL_VERT
        });
        if !blocks_bed {
            continue;
        }
        let dist = horizontal_dist(feet, actor.position);
        let name = match &actor.kind {
            protocol::ActorKind::Entity { identifier } => identifier.to_string(),
            protocol::ActorKind::Player { .. } => "minecraft:player".to_owned(),
        };
        if nearest.as_ref().is_none_or(|(_, d)| dist < *d) {
            nearest = Some((name, dist));
        }
    }
    nearest
}

/// Checks whether a server HUD popup/tip/chat line is a Bedrock bed status or refusal.
fn is_bed_notice_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("tile.bed.")
        || lower.contains("monsters nearby")
        || lower.contains("only sleep at night")
        || lower.contains("bed is obstructed")
        || lower.contains("bed is occupied")
        || lower.contains("bed is too far")
        || lower.contains("respawn point set")
        || lower.contains("home bed")
}

/// Maps a server bed refusal text onto a stable refusal reason.
fn classify_bed_refusal(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("tile.bed.notsafe") || lower.contains("monsters nearby") {
        Some("monsters_nearby")
    } else if lower.contains("tile.bed.nosleep") || lower.contains("only sleep at night") {
        Some("not_night")
    } else if lower.contains("tile.bed.obstructed")
        || lower.contains("tile.bed.notvalid")
        || lower.contains("obstructed")
        || lower.contains("missing or obstructed")
    {
        Some("bed_obstructed")
    } else if lower.contains("tile.bed.occupied") || lower.contains("occupied") {
        Some("bed_occupied")
    } else if lower.contains("tile.bed.toofar") || lower.contains("too far") {
        Some("bed_too_far")
    } else {
        None
    }
}

impl Gear {
    /// Captures the latest bed-related server HUD popup, tip, actionbar, or chat
    /// message so sleep/registration refusals log the exact server reason.
    pub(in crate::play) fn observe_bed_notice(&mut self, ui: &client_ui::ui_runtime::UiRuntime) {
        let mut best: Option<(u64, String)> = None;
        let mut consider = |seq: u64, text: &str| {
            if seq == 0 || !is_bed_notice_text(text) {
                return;
            }
            if best.as_ref().is_none_or(|(b, _)| seq > *b) {
                best = Some((seq, text.to_owned()));
            }
        };
        let hud = ui.hud();
        if let Some(t) = hud.jukebox_popup() {
            consider(t.fifo_sequence, t.text.as_ref());
        }
        if let Some(t) = hud.popup() {
            consider(t.fifo_sequence, t.text.as_ref());
        }
        if let Some(t) = hud.tip() {
            consider(t.fifo_sequence, t.text.as_ref());
        }
        if let Some(t) = hud.actionbar_request() {
            consider(t.fifo_sequence, t.text.as_ref());
        }
        for (_, row) in ui.chat().observed_rows().rev().take(6) {
            consider(row.fifo_sequence, row.message.as_ref());
        }
        if let Some((seq, text)) = best
            && self
                .last_bed_notice
                .as_ref()
                .is_none_or(|(prev, _)| seq > *prev)
        {
            self.last_bed_notice = Some((seq, text));
        }
    }

    /// True while a bed placement or bed click owns aim/movement so a distant mob
    /// outside the house walls does not mask `gear.drive()`.
    pub(in crate::play) fn bed_use_active(&self) -> bool {
        self.placing_bed
            || self.using_bed
            || self.bed_state.stepping_to_stand
            || self.bed_state.place_sent_at.is_some()
            || self.bed_state.register_sent_at.is_some()
    }

    /// True while closing the last 0.85 m onto a bed placement or interaction stand.
    pub(super) fn bed_stepping(&self) -> bool {
        self.bed_state.stepping_to_stand
    }

    /// Called from `Gear::used` when the movement layer actually transmitted a
    /// block-use packet for bed placement, spawn registration, or sleep entry.
    pub(super) fn bed_used(
        &mut self,
        target: [i32; 3],
        placement: bool,
        dimension: i32,
        now: Duration,
    ) {
        let notice_seq = self.last_bed_notice.as_ref().map_or(0, |(s, _)| *s);
        if placement && self.placing_bed {
            self.bed_state.place_sent_at = Some(now);
            self.bed_state.place_attempts = self.bed_state.place_attempts.saturating_add(1);
            self.bed_state.aim_wait_since = None;
            self.bed_state.notice_seq_at_click = notice_seq;
            self.events.push(json!({
                "kind": "bed_place_requested",
                "ground": target,
                "dimension": dimension,
                "attempts": self.bed_state.place_attempts,
            }));
        } else if !placement && self.using_bed {
            self.bed_state.aim_wait_since = None;
            self.bed_state.notice_seq_at_click = notice_seq;
            if self
                .active_decision
                .as_ref()
                .is_some_and(|a| a.choice == "sleep_in_bed")
            {
                self.sleep.attempts = self.sleep.attempts.saturating_add(1);
                self.sleep.pending_bed = Some(target);
                self.sleep.requested_at = Some(now);
                self.events.push(json!({
                    "kind": "bed_entered",
                    "bed": target,
                    "attempts": self.sleep.attempts,
                }));
            } else {
                self.bed_state.register_sent_at = Some(now);
                self.bed_state.register_attempts =
                    self.bed_state.register_attempts.saturating_add(1);
                self.events.push(json!({
                    "kind": "bed_register_requested",
                    "bed": target,
                    "attempts": self.bed_state.register_attempts,
                }));
            }
        }
    }

    /// Returns both cells of our own bed when loaded (foot + companion head),
    /// or `[bed]` when only one cell is known/loaded.
    pub(super) fn owned_bed_halves(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        bed: [i32; 3],
    ) -> Vec<[i32; 3]> {
        let mut halves = vec![bed];
        for [dx, dz] in CARDINAL_DIRS {
            let nb = [bed[0] + dx, bed[1], bed[2] + dz];
            if is_bed_block(stream, collisions, nb) == Some(true)
                || self
                    .camp
                    .owned
                    .iter()
                    .any(|(c, kind)| *c == nb && is_bed(kind))
            {
                halves.push(nb);
            }
        }
        halves
    }

    /// Respawn binding from server evidence only. A matching personal spawn
    /// at our owned bed proves it. A remembered bed or a sleep event does not.
    pub(super) fn live_bed_binding(&self, stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries) -> Option<bool> {
        let bed = self.camp.bed_cell()?;
        if !self.home_bed_cell(bed) || stream.current_dimension() != 0 {
            return None;
        }
        if !is_bed_block(stream, collisions, bed)? {
            return Some(false);
        }
        stream.authority().personal_spawn()?;
        Some(place::spawn_matches_bed(stream, &self.owned_bed_halves(stream, collisions, bed)).is_some())
    }

    /// A remembered bed used to suppress the wool hunt even after its blocks
    /// disappeared. Only a loaded Overworld cell can disprove the placement.
    pub(super) fn refresh_bed(&mut self, stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries, feet: [f32; 3], now: Duration) {
        if stream.current_dimension() == 0 && !self.sleep.confirmed
            && let Some(bed) = self.camp.bed_cell()
            && is_bed_block(stream, collisions, bed) == Some(false)
        {
            self.clear_missing_bed(stream, collisions, bed, feet, now);
        }
    }

    /// Checkpoint spawn validity from server evidence only: the bed
    /// blocks stand and the server personal spawn matches an owned
    /// half. Unlike `live_bed_binding` this is not gated on a home
    /// cell, so a sealed pocket bed anywhere counts.
    pub(super) fn checkpoint_spawn_valid(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        let Some(bed) = self.camp.bed_cell() else {
            return false;
        };
        if stream.current_dimension() != 0
            || is_bed_block(stream, collisions, bed) != Some(true)
        {
            return false;
        }
        stream.authority().personal_spawn().is_some()
            && place::spawn_matches_bed(
                stream,
                &self.owned_bed_halves(stream, collisions, bed),
            )
            .is_some()
    }

    fn wool_by_colour(&self, player: &PlayerState) -> Value {
        let mut colours = serde_json::Map::new();
        for colour in [
            "white", "black", "gray", "light_gray", "brown", "red", "orange", "yellow",
            "lime", "green", "cyan", "light_blue", "blue", "purple", "magenta", "pink",
        ] {
            let want = format!("minecraft:{colour}_wool");
            let n = count(player, |id| id == want.as_str());
            if n > 0 {
                colours.insert(colour.to_owned(), json!(n));
            }
        }
        Value::Object(colours)
    }

    /// The next bed-kit craft item, mirroring `auto_bed_mission`:
    /// planks from a log first, then the bed itself. Mixed wool never
    /// crafts, so the count is one colour only.
    fn bed_kit_craft_item(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> Option<&'static str> {
        if super::health::wool_of_one_colour(player) < 3 {
            return None;
        }
        let planks = count(player, super::planks);
        let boards = planks + count(player, super::crafting::is_log) * 4;
        let has_table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        let needed = if has_table { 3 } else { 7 };
        if planks >= needed {
            Some("minecraft:bed")
        } else if boards >= needed {
            Some("minecraft:planks")
        } else {
            None
        }
    }

    fn start_bed_kit_craft(&mut self, item: &'static str, player: &PlayerState, feet: [f32; 3], now: Duration) {
        let mut params = std::collections::BTreeMap::new();
        params.insert("item".to_owned(), json!(item));
        self.bed_state.checkpoint_craft = Some(ActiveDecision {
            choice: "craft".to_owned(),
            params,
            decision_id: Some(format!("bed_checkpoint:{item}")),
            answered_observation_seq: None,
            started_epoch: 0.,
            started_at: now,
            timeout: Duration::from_secs(300),
            started_feet: feet,
            before_health: self.health_fraction,
            before_hunger: player
                .facts
                .hunger()
                .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.)),
            before_inventory: super::menu::inventory_snapshot(player),
            before_monument_placed: 0,
            pinned_target: None,
            started_emitted: true,
            succeeded: false,
            failure_reason: None,
        });
        self.events.push(json!({
            "kind": "bed_checkpoint",
            "phase": "craft_started",
            "item": item,
            "wool_by_colour": self.wool_by_colour(player),
            "position": feet,
        }));
        tracing::info!(item, position = ?feet, "Bed checkpoint kit craft started");
    }

    /// Bed-first checkpoint owner for the expedition. With no valid
    /// bed spawn this is the top non-emergency priority: gather the
    /// same-colour wool kit, craft the bed, and place it in the next
    /// sealed night pocket. Emergencies still run first in
    /// `Gear::update`; this runs inside `tick_get_safe` ahead of the
    /// expedition hunt and leg.
    pub(super) fn tick_bed_checkpoint(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.survival.expedition.under_way() {
            return false;
        }
        let has_bed = count(player, is_bed) > 0;
        if has_bed && self.pocket_holding_sealed() {
            return self.tick_checkpoint_place(stream, collisions, player, feet, now);
        }
        if self.checkpoint_spawn_valid(stream, collisions) {
            // Spawn set: collect the next kit along the way. Craft as
            // soon as a kit completes so the next night can checkpoint.
            if !has_bed && self.bed_state.checkpoint_craft.is_none() {
                if let Some(item) = self.bed_kit_craft_item(stream, collisions, player, feet, now) {
                    self.start_bed_kit_craft(item, player, feet, now);
                }
            }
            return self.tick_bed_kit_craft(stream, collisions, player, feet, now);
        }
        self.bed_state.checkpoint_done_logged = false;
        if has_bed {
            if !self.bed_state.checkpoint_kit_logged {
                self.bed_state.checkpoint_kit_logged = true;
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "bed_ready",
                    "position": feet,
                }));
                tracing::info!(position = ?feet, "Bed carried; checkpoint at the next sealed pocket");
            }
            return false;
        }
        if self.tick_bed_kit_craft(stream, collisions, player, feet, now) {
            return true;
        }
        if self.bed_state.checkpoint_craft.is_none() {
            if let Some(item) = self.bed_kit_craft_item(stream, collisions, player, feet, now) {
                self.start_bed_kit_craft(item, player, feet, now);
                return true;
            }
        }
        // Wool: hunt sheep by live entity inside the same gates as the
        // expedition food hunt (daylight, the 130 s dusk gate sized
        // from the hunt bound plus dig-and-seal, hostiles within
        // 16 m). The live actor carries no wool colour, so the hunt
        // takes sheep and the kit counts colour from the drops; the
        // colour held most is the target colour in the log.
        if self.expedition_hunt.is_some() {
            return false;
        }
        let sheep_near = stream.authority().remote_actors().any(|actor| {
            matches!(&actor.kind, protocol::ActorKind::Entity { identifier } if identifier.as_ref() == "minecraft:sheep")
                && (feet[0] - actor.position[0]).hypot(feet[2] - actor.position[2]) <= 30.
        });
        if !self.dark
            && !self.dusk_near
            && !self
                .seconds_until_dusk
                .is_some_and(|left| left <= 130.)
            && sheep_near
            && !self.hunt_hostile_close()
            && !self.expedition_hunt_backed_off(now)
        {
            let mut params = std::collections::BTreeMap::new();
            params.insert("kind".to_owned(), json!("bed_wool"));
            self.expedition_hunt = Some(ActiveDecision {
                choice: "hunt_animals".to_owned(),
                params,
                decision_id: Some("expedition_bed_wool".to_owned()),
                answered_observation_seq: None,
                started_epoch: 0.,
                started_at: now,
                timeout: Duration::from_secs(300),
                started_feet: feet,
                before_health: self.health_fraction,
                before_hunger: player
                    .facts
                    .hunger()
                    .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.)),
                before_inventory: super::menu::inventory_snapshot(player),
                before_monument_placed: 0,
                pinned_target: None,
                started_emitted: true,
                succeeded: false,
                failure_reason: None,
            });
            self.expedition_hunt_last_target = Some(now);
            self.events.push(json!({
                "kind": "bed_checkpoint",
                "phase": "wool_hunt_started",
                "wool_by_colour": self.wool_by_colour(player),
                "position": feet,
            }));
            tracing::info!(position = ?feet, "Bed checkpoint yielded the leg to a wool hunt");
            return true;
        }
        if !self.bed_state.checkpoint_kit_logged {
            self.bed_state.checkpoint_kit_logged = true;
            self.events.push(json!({
                "kind": "bed_checkpoint",
                "phase": "kit_needed",
                "wool_by_colour": self.wool_by_colour(player),
                "logs": count(player, super::crafting::is_log),
                "position": feet,
            }));
            tracing::info!(position = ?feet, "Bed checkpoint kit needed: same-colour wool and a log");
        }
        false
    }

    fn tick_bed_kit_craft(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(active) = self.bed_state.checkpoint_craft.clone() else {
            return false;
        };
        match self.execute_craft_choice(stream, collisions, player, feet, &active, false, now) {
            Ok(true) => {
                self.bed_state.checkpoint_craft = None;
                self.bed_state.checkpoint_kit_logged = false;
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "craft_done",
                    "item": active.params.get("item").cloned().unwrap_or(Value::Null),
                    "wool_by_colour": self.wool_by_colour(player),
                    "position": feet,
                }));
                tracing::info!(position = ?feet, "Bed checkpoint craft step done");
                true
            }
            Ok(false) => true,
            Err(reason) => {
                self.bed_state.checkpoint_craft = None;
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "craft_failed",
                    "reason": reason,
                    "position": feet,
                }));
                tracing::info!(reason, position = ?feet, "Bed checkpoint craft failed; resuming the leg");
                false
            }
        }
    }

    /// Place and tap the carried bed inside the sealed pocket. The
    /// pocket shaft is one cell wide, so a one-cell annex is mined
    /// beside it at floor height; the bed fits there, enclosed on all
    /// sides by the pocket walls and the ground above. The bed is
    /// never mined back out: at dawn the pocket exit leaves it in
    /// place, and the next checkpoint uses a new bed.
    fn tick_checkpoint_place(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.checkpoint_spawn_valid(stream, collisions) {
            if !self.bed_state.checkpoint_done_logged {
                self.bed_state.checkpoint_done_logged = true;
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "spawn_confirmed",
                    "bed": self.camp.bed_cell(),
                    "sealed": true,
                    "position": feet,
                }));
                tracing::info!(bed = ?self.camp.bed_cell(), position = ?feet, "Bed checkpoint spawn confirmed by the server; pocket sealed with the bed inside");
            }
            self.bed_state.checkpoint_place = None;
            self.bed_state.checkpoint_annex = None;
            return true;
        }
        let base = feet.map(|v| v.floor() as i32);
        let annex = match self.bed_state.checkpoint_annex {
            Some(cell) => cell,
            None => {
                let Some(dir) = CARDINAL_DIRS.iter().find(|[dx, dz]| {
                    let lower = [base[0] + dx, base[1], base[2] + dz];
                    let upper = [lower[0], lower[1] + 1, lower[2]];
                    terrain::identifier(stream, collisions, lower).is_some_and(|id| id != "minecraft:air")
                        && terrain::identifier(stream, collisions, upper).is_some_and(|id| id != "minecraft:air")
                }) else {
                    self.events.push(json!({
                        "kind": "bed_checkpoint",
                        "phase": "no_annex_wall",
                        "position": feet,
                    }));
                    return false;
                };
                let cell = [base[0] + dir[0], base[1], base[2] + dir[1]];
                self.bed_state.checkpoint_annex = Some(cell);
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "annex_started",
                    "annex": cell,
                    "position": feet,
                }));
                cell
            }
        };
        // The bed needs two cells in a line: the annex cell and the
        // one beyond it, with the player standing in the shaft.
        let dir = [annex[0] - base[0], annex[2] - base[2]];
        let beyond = [annex[0] + dir[0], annex[1], annex[2] + dir[1]];
        for cell in [
            [beyond[0], beyond[1] + 1, beyond[2]],
            beyond,
            [annex[0], annex[1] + 1, annex[2]],
            annex,
        ] {
            if terrain::identifier(stream, collisions, cell).is_some_and(|id| id != "minecraft:air") {
                self.goal = None;
                self.mine = Some(cell);
                self.mine_exact = true;
                self.pursue(Objective::Escape, "Digging a bed annex inside the sealed pocket");
                return true;
            }
        }
        if self.bed_state.checkpoint_place.is_none() {
            self.bed_state.checkpoint_place = Some(ActiveDecision {
                choice: "place_bed".to_owned(),
                params: std::collections::BTreeMap::new(),
                decision_id: Some("bed_checkpoint_place".to_owned()),
                answered_observation_seq: None,
                started_epoch: 0.,
                started_at: now,
                timeout: Duration::from_secs(180),
                started_feet: feet,
                before_health: self.health_fraction,
                before_hunger: player
                    .facts
                    .hunger()
                    .map(|h| f32::from(h.current()) / f32::from(h.maximum()).max(1.)),
                before_inventory: super::menu::inventory_snapshot(player),
                before_monument_placed: 0,
                pinned_target: None,
                started_emitted: true,
                succeeded: false,
                failure_reason: None,
            });
            self.events.push(json!({
                "kind": "bed_checkpoint",
                "phase": "place_started",
                "annex": annex,
                "position": feet,
            }));
        }
        let active = self.bed_state.checkpoint_place.clone().unwrap();
        match self.execute_place_bed(stream, collisions, player, feet, &active, false, now) {
            Ok(_) => true,
            Err(reason) => {
                self.events.push(json!({
                    "kind": "bed_checkpoint",
                    "phase": "place_failed",
                    "reason": reason,
                    "position": feet,
                }));
                tracing::info!(reason, position = ?feet, "Bed checkpoint placement failed; the pocket holds without a bed");
                self.bed_state.checkpoint_place = None;
                self.bed_state.checkpoint_annex = None;
                false
            }
        }
    }

    /// Keep both halves and the walking stance inside our hillside room.
    fn home_bed_cell(&self, cell: [i32; 3]) -> bool {
        self.home_adopted_now() || self.shelter.as_ref().is_some_and(|site| {
            cell[1] == site.mouth[1] && site.cavity.contains(&cell)
        })
    }

    /// Sleep never owns a trip through the entrance.
    fn bed_accessible_inside(&self, bed: [i32; 3]) -> bool {
        self.home_adopted_now() || (self.in_closed_refuge && self.home_bed_cell(bed))
    }

    fn clear_missing_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        bed: [i32; 3],
        feet: [f32; 3],
        now: Duration,
    ) {
        let old = json!({"bed": bed, "registered": self.camp.bed_registered});
        self.camp.bed_registered = false;
        self.camp.bed_cell = None;
        self.camp.owned.retain(|(cell, kind)| {
            !(is_bed(kind)
                && (cell[0] - bed[0]).abs() <= 1
                && cell[1] == bed[1]
                && (cell[2] - bed[2]).abs() <= 1)
        });
        let observed = terrain::identifier(stream, collisions, bed);
        let threat = self.menu_state.threats.first().and_then(|t| {
            Some((
                t["kind"].as_str().unwrap_or("unknown"),
                t["distance"].as_f64().unwrap_or(0.),
            ))
        });
        let last_damage = self.last_damage.as_ref().map(|(kind, at)| {
            json!({"kind": kind, "age": now.saturating_sub(*at).as_secs_f64()})
        });
        self.events.push(json!({
            "kind": "bed_missing",
            "bed": bed,
            "position": feet,
            "observed_block": observed,
            "nearest_threat": threat,
            "last_damage": last_damage,
        }));
        self.home_bed_diagnostic(
            "bed_lost",
            old,
            json!({
                "bed": bed,
                "observed_block": observed,
                "nearest_threat": threat,
                "last_damage": last_damage,
            }),
            "bed_missing",
            Some(feet),
            now,
        );
    }

    fn log_bed_refusal_throttled(
        &mut self,
        kind: &'static str,
        reason: &'static str,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.bed_state.last_refusal_log.is_some_and(|(r, at)| {
            r == reason && now.saturating_sub(at) < BED_OFFER_REFUSAL_LOG_CADENCE
        }) {
            return;
        }
        self.bed_state.last_refusal_log = Some((reason, now));
        self.events.push(json!({
            "kind": kind,
            "reason": reason,
            "position": feet,
        }));
    }

    /// Emits a rate-limited diagnostic when a player has a bed or registered bed
    /// at nightfall but `place_bed` or `sleep_in_bed` is withheld from the menu.
    pub(in crate::play) fn check_bed_offer_refusals(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) {
        let dark = state.night || state.storm;
        if dark && !state.after_dawn && self.camp.bed_registered && !self.sleep.confirmed {
            if let Some(reason) =
                self.sleep_offer_refusal_reason(stream, collisions, feet, state, now)
            {
                self.log_bed_refusal_throttled("sleep_offer_withheld", reason, feet, now);
            }
        }
        let has_bed_item = count(player, is_bed) > 0;
        let has_unregistered_bed = !self.camp.bed_registered && self.camp.bed_cell().is_some();
        if !self.camp.bed_registered && (has_bed_item || has_unregistered_bed) {
            if let Some(reason) =
                self.place_bed_refusal_reason(stream, collisions, player, feet, state, now)
            {
                self.log_bed_refusal_throttled("place_bed_offer_withheld", reason, feet, now);
            }
        }
    }

    fn sleep_offer_refusal_reason(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<&'static str> {
        let dark = state.night || state.storm;
        if stream.current_dimension() != 0 {
            return Some("wrong_dimension");
        }
        let too_early = state.time_of_day.is_some_and(|time| time < SLEEP_OPENS);
        if !dark || state.after_dawn || (too_early && !state.storm) {
            return Some("not_night");
        }
        if !self.camp.bed_registered {
            return Some("bed_unregistered");
        }
        let Some(bed) = self.camp.bed_cell() else {
            return Some("bed_unavailable");
        };
        if !self.bed_accessible_inside(bed) {
            return Some("bed_outside_closed_refuge");
        }
        if state.bed_distance.is_none_or(|d| d >= BED_SLEEP_MAX_DIST) {
            return Some("bed_too_far");
        }
        if is_bed_block(stream, collisions, bed) == Some(false) {
            return Some("bed_missing");
        }
        if self.sleep.fallback {
            return Some("sleep_fallback");
        }
        if self.sleep.retry_at.is_some_and(|at| now < at) {
            return Some("retry_cooldown");
        }
        let halves = self.owned_bed_halves(stream, collisions, bed);
        if hostile_near_bed(stream, &halves, feet).is_some() {
            return Some("monsters_nearby");
        }
        None
    }

    /// Honest precondition check for offering `"sleep_in_bed"` in the behavior menu.
    pub(super) fn sleep_in_bed_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<BedOffer> {
        if self.sleep.confirmed
            || self
                .active_decision
                .as_ref()
                .is_some_and(|a| a.choice == "sleep_in_bed")
        {
            let goal = self.camp.bed_cell().map(cell_center);
            return Some(BedOffer {
                reason: "Sleep in our registered bed until morning",
                goal,
            });
        }
        if self
            .sleep_offer_refusal_reason(stream, collisions, feet, state, now)
            .is_some()
        {
            return None;
        }
        let bed = self.camp.bed_cell()?;
        Some(BedOffer {
            reason: "Night or storm with registered bed nearby and no hostiles near bed",
            goal: Some(cell_center(bed)),
        })
    }

    fn sync_bed_decision(&mut self, active: &ActiveDecision) {
        if self.bed_state.decision_id != active.decision_id {
            let last_refusal_log = self.bed_state.last_refusal_log;
            self.clear_pathfind_flags();
            self.bed_state = BedState {
                decision_id: active.decision_id.clone(),
                last_refusal_log,
                ..Default::default()
            };
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn bed_walk_with_pathfind(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        goal: [f32; 3],
        radius: f32,
        now: Duration,
        note: &'static str,
    ) -> bool {
        if self.in_closed_refuge && self.active_decision.as_ref().is_some_and(|a| {
            matches!(a.choice.as_str(), "sleep_in_bed" | "place_bed")
        }) {
            self.clear_pathfind_flags();
            self.goal = Some(goal);
            self.door_hands_off = true;
            self.note(note);
            return true;
        }
        if let Some(step) = self.doorstep_first(feet, goal) {
            self.clear_pathfind_flags();
            self.goal = Some(step);
            self.note("Exiting sanctuary doorway");
            return true;
        }
        self.pathfind.start_go_to(goal, radius, now);
        let mut drive = crate::play::observer::pathfind::SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note,
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        self.apply_pathfind_drive(stream, collisions, player, drive);
        match outcome {
            crate::play::observer::pathfind::SkillOutcome::Failed { .. } => {
                self.clear_pathfind_flags();
                false
            }
            crate::play::observer::pathfind::SkillOutcome::Succeeded { .. } => {
                // It moves the player no further. The caller steers the rest.
                self.clear_pathfind_flags();
                false
            }
            crate::play::observer::pathfind::SkillOutcome::Active => true,
        }
    }

    /// Executes one tick of a brain `"sleep_in_bed"` decision: walks to our
    /// registered bed, clicks it when no hostile is near, logs and falls back to
    /// our home on refusal, and completes cleanly after waking at dawn.
    pub(super) fn execute_sleep_in_bed(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &ActiveDecision,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.sync_bed_decision(active);
        self.bed_state.stepping_to_stand = false;
        self.pursue(Objective::Rest, "Brain choice: sleep in registered bed");

        let dark = self.menu_state.night || self.menu_state.storm;
        if let Some((woke_at, reason)) = self.sleep.last_woke
            && woke_at >= active.started_at
        {
            return match reason {
                "dawn" => Ok(true),
                "damage" => Err("woken_by_damage"),
                _ if !dark || self.after_dawn => Ok(true),
                _ if now.saturating_sub(woke_at) < WAKE_CLOCK_GRACE => {
                    self.goal = None;
                    self.note("Awake; waiting for the server clock");
                    Ok(false)
                }
                _ => Err("sleep_interrupted"),
            };
        }
        if self.sleep.confirmed {
            self.goal = None;
            return Ok(false);
        }

        let home_fallback = self.craft_home_anchor(self.menu_state.home);
        if stream.current_dimension() != 0 {
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "wrong_dimension",
                "dimension": stream.current_dimension(),
                "position": feet,
            }));
            return Err("wrong_dimension");
        }
        if !dark || self.after_dawn {
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "not_night",
                "position": feet,
            }));
            return Err("not_night");
        }
        let Some(bed) = self.camp.bed_cell().filter(|_| self.camp.bed_registered) else {
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "bed_unavailable",
                "position": feet,
            }));
            return Err("bed_unavailable");
        };
        if !self.bed_accessible_inside(bed) {
            return Err("bed_outside_closed_refuge");
        }
        self.door_hands_off = true;
        if is_bed_block(stream, collisions, bed) == Some(false) {
            self.clear_missing_bed(stream, collisions, bed, feet, now);
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "bed_missing",
                "bed": bed,
                "position": feet,
            }));
            self.goal = home_fallback;
            return Err("bed_missing");
        }

        let halves = self.owned_bed_halves(stream, collisions, bed);
        if let Some((mob, dist)) = hostile_near_bed(stream, &halves, feet) {
            self.sleep.pending_bed = None;
            self.sleep.requested_at = None;
            // The server refused nothing, so this uses up no attempt.
            self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "monsters_nearby",
                "mob": mob,
                "distance": dist,
                "bed": bed,
                "attempts": self.sleep.attempts,
                "position": feet,
            }));
            self.goal = home_fallback;
            self.note("Hostile too close to bed; falling back to our home");
            return Err("monsters_nearby");
        }

        if let Some(requested) = self.sleep.requested_at {
            let fresh_notice = self
                .last_bed_notice
                .as_ref()
                .filter(|(seq, _)| *seq > self.bed_state.notice_seq_at_click)
                .map(|(_, msg)| msg.clone());
            if let Some(msg) = fresh_notice.as_deref()
                && let Some(reason) = classify_bed_refusal(msg)
            {
                self.sleep.pending_bed = None;
                self.sleep.requested_at = None;
                self.events.push(json!({
                    "kind": "sleep_refused",
                    "reason": reason,
                    "server_message": msg,
                    "bed": bed,
                    "attempts": self.sleep.attempts,
                    "position": feet,
                }));
                match reason {
                    "not_night" => {
                        self.sleep.retry_at = Some(now + Duration::from_secs(10));
                        self.sleep.attempts = self.sleep.attempts.saturating_sub(1);
                    }
                    "bed_obstructed" | "bed_occupied" => {
                        self.sleep.fallback = true;
                        self.events.push(json!({
                            "kind": "sleep_fallback",
                            "reason": reason,
                            "attempts": self.sleep.attempts,
                            "position": feet,
                        }));
                    }
                    _ => {
                        self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
                        if self.sleep.attempts >= SLEEP_MAX_ATTEMPTS {
                            self.sleep.fallback = true;
                            self.events.push(json!({
                                "kind": "sleep_fallback",
                                "reason": reason,
                                "attempts": self.sleep.attempts,
                                "position": feet,
                            }));
                        }
                    }
                }
                self.goal = home_fallback;
                self.note("Server refused sleep; falling back to our home");
                return Err(reason);
            }
            if now.saturating_sub(requested) >= SLEEP_CONFIRM_WINDOW {
                self.sleep.pending_bed = None;
                self.sleep.requested_at = None;
                self.events.push(json!({
                    "kind": "sleep_refused",
                    "reason": "no_sleep_flag",
                    "server_message": fresh_notice,
                    "bed": bed,
                    "attempts": self.sleep.attempts,
                    "position": feet,
                }));
                if self.sleep.attempts >= SLEEP_MAX_ATTEMPTS {
                    self.sleep.fallback = true;
                    self.events.push(json!({
                        "kind": "sleep_fallback",
                        "reason": "attempts_exhausted",
                        "attempts": self.sleep.attempts,
                        "position": feet,
                    }));
                } else {
                    self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
                }
                self.goal = home_fallback;
                self.note("Bed click unconfirmed; falling back to our home");
                return Err("no_sleep_flag");
            }
            self.goal = None;
            self.note("Waiting for server sleep confirmation");
            return Ok(false);
        }

        if self.home_adopted_now() && self.clearing_own_walls(stream, collisions, player, feet) {
            return Ok(false);
        }
        if let Some(target) = halves
            .iter()
            .copied()
            .find(|&cell| can_interact_block(stream, collisions, feet, cell))
            .filter(|_| beside_bed(feet, &halves, SLEEP_CLICK_REACH))
        {
            close(player);
            self.clear_pathfind_flags();
            self.bed_state.route_blocked_since = None;
            self.bed_state.position_wait_since = None;
            self.bed_state.best_approach_dist = None;
            self.goal = None;
            if now >= self.next_action {
                let aim_since = *self.bed_state.aim_wait_since.get_or_insert(now);
                if now.saturating_sub(aim_since) >= BED_AIM_TIMEOUT {
                    self.bed_state.aim_wait_since = None;
                    self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
                    self.events.push(json!({
                        "kind": "sleep_refused",
                        "reason": "bed_aim_timeout",
                        "bed": bed,
                        "position": feet,
                    }));
                    self.goal = home_fallback;
                    return Err("bed_aim_timeout");
                }
                self.use_block = Some((target, false));
                self.use_face = None;
                self.using_bed = true;
                self.note("Using registered bed to sleep through the night");
            }
            return Ok(false);
        }

        self.bed_state.aim_wait_since = None;
        let stand = halves
            .iter()
            .filter_map(|&cell| {
                stand_near_block(stream, collisions, cell, feet, |stand| {
                    self.home_bed_cell(stand.map(|v| v.floor() as i32))
                        && beside_bed(stand, &halves, SLEEP_STAND_REACH)
                })
            })
            .min_by(|a, b| horizontal_dist(feet, *a).total_cmp(&horizontal_dist(feet, *b)))
            .unwrap_or_else(|| cell_center(bed));
        let close_to_stand = super::drive::one_step_away(feet, stand);
        let dist = horizontal_dist(feet, stand) + (feet[1] - stand[1]).abs();
        if self
            .bed_state
            .best_approach_dist
            .is_none_or(|best| dist + 0.5 < best)
        {
            self.bed_state.best_approach_dist = Some(dist);
            self.bed_state.position_wait_since = Some(now);
            self.bed_state.route_blocked_since = None;
        }
        let stall_since = *self.bed_state.position_wait_since.get_or_insert(now);
        let timed_out = if route_blocked && close_to_stand {
            let blocked_at = *self.bed_state.route_blocked_since.get_or_insert(now);
            now.saturating_sub(blocked_at) >= BED_POSITION_STALL_TIMEOUT
        } else {
            now.saturating_sub(stall_since) >= BED_APPROACH_STALL_TIMEOUT
        };
        if timed_out {
            self.clear_pathfind_flags();
            self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
            self.events.push(json!({
                "kind": "sleep_refused",
                "reason": "bed_unreachable",
                "stand": stand,
                "bed": bed,
                "position": feet,
            }));
            self.goal = home_fallback;
            return Err("bed_unreachable");
        }
        close(player);
        if close_to_stand {
            self.clear_pathfind_flags();
            self.goal = Some(stand);
            self.bed_state.stepping_to_stand = true;
        } else if !self.bed_walk_with_pathfind(
            stream,
            collisions,
            player,
            feet,
            stand,
            super::drive::STEP_RADIUS,
            now,
            "Pathfind: walking to registered bed for sleep",
        ) {
            self.goal = Some(stand);
        }
        self.note("Walking to registered bed for sleep");
        Ok(false)
    }
}
