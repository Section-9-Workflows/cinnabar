//! Plugging the dug step behind a player in its own shaft.
use super::super::{Gear, close, equip, items, strategy::Objective, terrain};
use super::HIDING;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

/// Status while placing the plug.
pub(in super::super) const SEALING: &str = "Plugging the shaft behind";
/// Turning around in a shaft takes about two seconds, and the plug may first
/// have to come out of the backpack.
const ATTEMPT: Duration = Duration::from_secs(8);
const RETRY: Duration = Duration::from_secs(10);
/// Longest a shaft waits for a plug to be cut from its own wall. A cell that
/// will not break must not hold the player swinging in a sealed shaft for
/// the whole night: give up and move rather than grind one block forever.
const MINE_ATTEMPT: Duration = Duration::from_secs(12);
/// Half a player plus half a block: closer than this the plug cannot fit.
const CLEARANCE: f32 = 0.82;
pub(in super::super) fn is_own_plug_block(id: &str) -> bool {
    PLUGS.contains(&id)
}

const PLUGS: [&str; 6] = [
    "minecraft:dirt",
    "minecraft:cobblestone",
    "minecraft:cobbled_deepslate",
    "minecraft:granite",
    "minecraft:diorite",
    "minecraft:andesite",
];

/// Whether the pack already holds a block usable as a shaft plug.
pub(super) fn carries_plug(player: &PlayerState) -> bool {
    super::super::items(player).any(|(_, id, _)| PLUGS.contains(&id))
}

/// Whether breaking this block by hand drops a usable plug. Stone plugs
/// need a pickaxe; grass and dirt drop dirt bare-handed, sand and leaves
/// do not drop a plug at all.
pub(super) fn hand_plug(id: &str, pickaxe: bool) -> bool {
    matches!(id, "minecraft:dirt" | "minecraft:grass_block")
        || (pickaxe && PLUGS.contains(&id))
}

/// How many of the player's own cuts to remember for plugging.
const CUT_MEMORY: usize = 64;
/// How many placed plugs to remember as the player's own.
const PLUG_MEMORY: usize = 512;

impl Gear {
    /// Record a plug this player placed in `dimension`, so the structure guard
    /// treats it as its own block.
    pub(in super::super) fn remember_plug(&mut self, dimension: i32, cell: [i32; 3]) {
        self.own_plugs.retain(|(_, p)| *p != cell);
        if self.own_plugs.len() >= PLUG_MEMORY {
            self.own_plugs.remove(0);
        }
        self.own_plugs.push((dimension, cell));
    }

    /// Restore remembered plugs from a progress snapshot; malformed entries
    /// are skipped.
    pub fn restore_plugs(&mut self, value: &serde_json::Value) {
        let Some(list) = value.as_array() else {
            return;
        };
        for entry in list.iter().rev().take(PLUG_MEMORY).rev() {
            if let (Some(dimension), Ok(cell)) = (
                entry["dimension"]
                    .as_i64()
                    .and_then(|d| i32::try_from(d).ok()),
                serde_json::from_value::<[i32; 3]>(entry["cell"].clone()),
            ) {
                self.remember_plug(dimension, cell);
            }
        }
    }

    /// Remembered plugs for the progress snapshot.
    pub fn plugs_snapshot(&self) -> serde_json::Value {
        self.own_plugs
            .iter()
            .map(|(dimension, cell)| serde_json::json!({"dimension": dimension, "cell": cell}))
            .collect()
    }

    /// Record a block this player cut. Only such cells may be plugged.
    pub fn remember_cut(&mut self, cell: [i32; 3]) {
        self.own_plugs.retain(|(_, p)| *p != cell);
        // Keep this hide's own cuts separately: `hide_dug` is capped and
        // deduplicated, so an index into it cannot identify one hide's work.
        if self.hide.is_some() && !self.hide_cuts.contains(&cell) {
            if self.hide_cuts.len() >= CUT_MEMORY {
                self.hide_cuts.remove(0);
            }
            self.hide_cuts.push(cell);
        }
        if self.hide_dug.contains(&cell) {
            return;
        }
        if self.hide_dug.len() >= CUT_MEMORY {
            self.hide_dug.remove(0);
        }
        self.hide_dug.push(cell);
    }

    /// An open cell beside the player's feet that it cut itself and can plug.
    fn cut_beside(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
    ) -> Option<[i32; 3]> {
        [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .map(|(dx, dz)| [base[0] + dx, base[1], base[2] + dz])
            .find(|cell| {
                self.hide_dug.contains(cell)
                    && terrain::identifier(stream, collisions, *cell) == Some("minecraft:air")
                    && terrain::identifier(stream, collisions, [cell[0], cell[1] - 1, cell[2]])
                        .is_some_and(terrain::natural_solid)
            })
    }

    /// Whether all four sides are closed at both feet and head height.
    /// Used before every seal and while holding cover: a plug in one corner
    /// is not cover if another side stayed open.
    pub(in crate::play) fn sides_closed(
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
    ) -> bool {
        let closed = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p).is_some_and(|id| {
                terrain::natural_solid(id)
                    || PLUGS.contains(&id)
                    || (id != "minecraft:air"
                        && !matches!(
                            id,
                            "minecraft:short_grass"
                                | "minecraft:tallgrass"
                                | "minecraft:fern"
                                | "minecraft:snow_layer"
                        ))
            })
        };
        [(1, 0), (-1, 0), (0, 1), (0, -1)].into_iter().all(|(dx, dz)| {
            closed([base[0] + dx, base[1], base[2] + dz])
                && closed([base[0] + dx, base[1] + 1, base[2] + dz])
        })
    }

    /// An open side this dig-in may plug: feet height before head height,
    /// and only cells it cut or the side it entered through. Structure and
    /// fluid vetoes decide whether a plug may go there.
    fn open_side(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
    ) -> Option<[i32; 3]> {
        let own = self.own_structure_cells(stream.current_dimension());
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let supported = |p: [i32; 3]| {
            id([p[0], p[1] - 1, p[2]])
                .is_some_and(|b| terrain::natural_solid(b) || PLUGS.contains(&b))
        };
        let eligible = |p: [i32; 3]| {
            id(p) == Some("minecraft:air")
                && (self.hide_dug.contains(&p)
                    || self.hide_entry_cell == Some(p)
                    || self.hide_seal_target == Some(p))
                && !terrain::constructed_near_exempt(stream, collisions, p, 2, &own)
                && !terrain::threatens_structure(stream, collisions, p, &own)
        };
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let feet = [base[0] + dx, base[1], base[2] + dz];
            let head = [feet[0], feet[1] + 1, feet[2]];
            // Feet first: a plug there also supports a head-height plug.
            if eligible(feet) && supported(feet) {
                return Some(feet);
            }
            if eligible(head) && supported(head) {
                return Some(head);
            }
        }
        None
    }

    /// Once per session after login, resume a sealed hide if the player is
    /// still inside its own plug-closed shaft. Returns true when the tick
    /// must be spent holding still (terrain pending or cover resumed).
    pub(in super::super) fn resume_sealed_cover(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if self.cover_resume_state == 2 {
            return false;
        }
        if self.cover_resume_state == 0 {
            self.cover_resume_state = 1;
            self.cover_resume_at = Some(now);
        }
        self.resume_sealed_cover_now(stream, collisions, player, feet, now, "login")
    }

    /// Resume a sealed cover now, without the once-per-login state gate.
    /// Dusk needs this because a login attempt earlier in the session has
    /// already consumed that state.
    pub(in super::super) fn resume_sealed_cover_now(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        reason: &str,
    ) -> bool {
        if self.hide.is_some() {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        // Unknown terrain is not a verdict: hold still briefly for streaming.
        let cells: Vec<[i32; 3]> = [(1, 0), (-1, 0), (0, 1), (0, -1)]
            .into_iter()
            .flat_map(|(dx, dz)| {
                [
                    [base[0] + dx, base[1], base[2] + dz],
                    [base[0] + dx, base[1] + 1, base[2] + dz],
                ]
            })
            .chain([[base[0], base[1] + 2, base[2]]])
            .collect();
        if cells.iter().any(|cell| id(*cell).is_none()) {
            if self
                .cover_resume_at
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(10))
            {
                self.cover_resume_state = 2;
            }
            return true;
        }
        self.cover_resume_state = 2;
        let roof = [base[0], base[1] + 2, base[2]];
        let own_plug = |p: [i32; 3]| {
            self.own_plugs
                .iter()
                .any(|(dimension, cell)| *dimension == stream.current_dimension() && *cell == p)
        };
        if !Self::sides_closed(stream, collisions, base)
            || id(roof).is_none_or(|b| b == "minecraft:air")
            || !cells.iter().chain(std::iter::once(&roof)).any(|cell| own_plug(*cell))
        {
            return false;
        }
        let target = cells
            .iter()
            .copied()
            .find(|cell| own_plug(*cell) && cell[1] <= base[1] + 1)
            .unwrap_or(roof);
        self.hide = Some((now, feet[1], feet[1]));
        self.adopt_pending_trail(stream.current_dimension(), feet);
        if self.tree.is_some() {
            self.tree_threatened = true;
        }
        self.hide_sealed = true;
        self.hide_seal_target = Some(target);
        self.hide_roof = Some(roof);
        self.hide_seal_column = Some([base[0], base[2]]);
        self.hide_at_floor = true;
        self.hide_threat_at = now;
        self.hide_retry_at = now;
        self.hide_surface_hold_at = None;
        self.hide_surface_hold_sent = false;
        self.hide_surface_bound_expired = false;
        self.surface_hold_limit_seconds = 240;
        self.surface_clear_since = None;
        self.hide_heal_hold_at = None;
        self.hide_heal_hold_progress = None;
        self.hide_start_pos = Some(feet);
        self.hide_cuts.clear();
        self.goal = None;
        self.mine = None;
        self.use_block = None;
        self.pursue(Objective::Escape, "Resuming sealed cover");
        self.note("Resuming sealed cover");
        self.events.push(serde_json::json!({
            "kind": "hide_resumed", "reason": reason, "position": feet,
        }));
        true
    }

    /// Retarget to an open side that may be plugged. Returns true when the
    /// tick is spent on that plug instead of sealing.
    fn plug_open_side(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        now: Duration,
    ) -> bool {
        let Some(cell) = self.open_side(stream, collisions, base) else {
            return false;
        };
        if self.hide_seal_target == Some(cell) {
            // Already the target: leave the timers alone so the placement
            // code below can spend this tick on the attempt.
            return false;
        }
        self.hide_seal_target = Some(cell);
        self.hide_seal_since = None;
        self.hide_seal_retry = now;
        tracing::info!(cell = ?cell, reason = "open_side", "Pocket seal target");
        true
    }

    /// Choose an open face around the feet or head cells that is backed by
    /// existing solid ground or roof, so a pocket always has placement faces
    /// even when dig_in carved no recorded side step.
    fn direct_seal_face(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
    ) -> Option<[i32; 3]> {
        let own = self.own_structure_cells(stream.current_dimension());
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let solid = |p: [i32; 3]| id(p).is_some_and(terrain::natural_solid);
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            for dy in [0, 1] {
                let cell = [base[0] + dx, base[1] + dy, base[2] + dz];
                if id(cell) != Some("minecraft:air")
                    || !solid([cell[0], cell[1] - 1, cell[2]])
                    || !(solid([cell[0] - dx, cell[1], cell[2] - dz])
                        || id([cell[0], cell[1] + 1, cell[2]])
                            .is_some_and(terrain::natural_solid))
                    || terrain::constructed_near_exempt(stream, collisions, cell, 2, &own)
                    || terrain::threatens_structure(stream, collisions, cell, &own)
                {
                    continue;
                }
                tracing::info!(cell = ?cell, reason = "open_face_direct", "Pocket seal target");
                return Some(cell);
            }
        }
        None
    }

    /// Record a plug placement that was really sent into an empty cell.
    /// Only the landing cell is recorded: a support block that already holds
    /// a plug belongs to whoever put it there, not to this player.
    pub(in crate::play::gear) fn add_pending_plug(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        cell: [i32; 3],
        now: Duration,
    ) {
        let id = terrain::identifier(stream, collisions, cell);
        let empty = matches!(
            id,
            Some(
                "minecraft:air"
                    | "minecraft:short_grass"
                    | "minecraft:tallgrass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
                    | "minecraft:vine"
                    | "minecraft:leaf_litter"
            )
        );
        if !empty {
            return;
        }
        let dimension = stream.current_dimension();
        if let Some(entry) = self
            .plug_pending
            .iter_mut()
            .find(|(c, d, _)| *c == cell && *d == dimension)
        {
            entry.2 = now;
            return;
        }
        if self.plug_pending.len() >= 4 {
            self.plug_pending.remove(0);
        }
        self.plug_pending.push((cell, dimension, now));
    }

    /// Remember sent plugs once the server shows them, even if the target
    /// changed or the hide ended. Called once per tick from gear update and
    /// kept as an early check in both seal paths.
    pub(in super::super) fn check_pending_plug(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        now: Duration,
    ) {
        let mut confirmed = Vec::new();
        self.plug_pending.retain(|(cell, dimension, sent_at)| {
            if stream.current_dimension() != *dimension
                || now.saturating_sub(*sent_at) > Duration::from_secs(5)
            {
                return false;
            }
            if terrain::identifier(stream, collisions, *cell)
                .is_some_and(|id| PLUGS.contains(&id))
            {
                confirmed.push((*dimension, *cell));
                return false;
            }
            true
        });
        for (dimension, cell) in confirmed {
            self.remember_plug(dimension, cell);
        }
    }

    /// A dig-in that starts inside an older roofed pocket closes the way in
    /// first. Digging deeper by hand with it open took a minute in stone and
    /// let a mob walk in. Call once the new dig-in is set up.
    pub(super) fn reuse_pocket(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        let base = feet.map(|v| v.floor() as i32);
        let roofed = (2..=3).any(|dy| {
            terrain::identifier(stream, collisions, [base[0], base[1] + dy, base[2]])
                .is_some_and(terrain::natural_solid)
        });
        if !roofed || !items(player).any(|(_, id, _)| PLUGS.contains(&id)) {
            return;
        }
        if let Some(cell) = self.cut_beside(stream, collisions, base) {
            self.hide = Some((now, feet[1], feet[1]));
            self.hide_seal_target = Some(cell);
            self.hide_roof = None;
            self.hide_cap = None;
        }
    }

    /// Dig a plug block out of the shaft wall or floor when the player
    /// reached cover with no plug in its pack. A fresh respawn holds only
    /// food, so the shaft used to be abandoned here and the player walked
    /// back into the swarm. Only natural plug material next to the shaft is
    /// cut: cells that would threaten another player's build are left
    /// alone. The mined block drops into the pack, then `cap_shaft` places
    /// it over the head. Returns true while a plug still has to be cut or
    /// picked up.
    fn mine_plug(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        base: [i32; 3],
        now: Duration,
        pickaxe: bool,
    ) -> bool {
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let roof = [base[0], base[1] + 2, base[2]];
        let since = *self.hide_cap.get_or_insert(now);
        if now.saturating_sub(since) > MINE_ATTEMPT {
            return false;
        }
        // Keep swinging at a plug cell already chosen until it breaks and the
        // drop is picked up. An air cell means the cut finished: wait for the
        // drop instead of stripping the whole wall for more plugs.
        if let Some(cell) = self.mine {
            if cell != roof && cell != self.hide_seal_target.unwrap_or([i32::MAX; 3]) {
                if id(cell) == Some("minecraft:air") && self.plug_drop_until.is_none() {
                    // The chosen plug cell just broke: give the hand drop a
                    // few ticks to reach the pack before giving the shaft up.
                    self.plug_drop_until = Some(now + Duration::from_secs(3));
                }
                self.note(SEALING);
                return true;
            }
        }
        if self.plug_drop_until.is_none()
            && self
                .hide_cap_mine_cell
                .is_some_and(|cell| id(cell) == Some("minecraft:air"))
        {
            self.plug_drop_until = Some(now + Duration::from_secs(3));
        }
        if self.plug_drop_until.is_some_and(|until| now < until) {
            return true;
        }
        let own = self.own_structure_cells(stream.current_dimension());
        let wet = |cell: [i32; 3]| {
            [
                [1, 0, 0],
                [-1, 0, 0],
                [0, 1, 0],
                [0, -1, 0],
                [0, 0, 1],
                [0, 0, -1],
            ]
            .iter()
            .any(|d| {
                matches!(
                    id([cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]]),
                    Some("minecraft:water" | "minecraft:flowing_water" | "minecraft:lava" | "minecraft:flowing_lava")
                )
            })
        };
        // Floor first: cutting a side wall opens another side that has to be
        // plugged again. A floor cut leaves the sides as they were.
        let source = [
            [base[0], base[1] - 1, base[2]],
            [base[0] + 1, base[1], base[2]],
            [base[0] - 1, base[1], base[2]],
            [base[0], base[1], base[2] + 1],
            [base[0], base[1], base[2] - 1],
        ]
        .into_iter()
        .find(|cell| {
            *cell != roof
                && self.hide_seal_target != Some(*cell)
                && id(*cell).is_some_and(|b| hand_plug(b, pickaxe))
                && !wet(*cell)
                // The floor cell is safe only with natural solid beneath it;
                // otherwise mining it drops the player into a cave.
                && (*cell != [base[0], base[1] - 1, base[2]]
                    || id([base[0], base[1] - 2, base[2]]).is_some_and(terrain::natural_solid))
                && !terrain::threatens_structure(stream, collisions, *cell, &own)
        });
        if let Some(cell) = source {
            // Only the plug supply is reserved here; the normal dig driver
            // aims and swings, subject to its own structure guard at the
            // block face.
            self.mine = Some(cell);
            self.use_block = None;
            self.goal = Some([base[0] as f32 + 0.5, base[1] as f32, base[2] as f32 + 0.5]);
            self.pursue(Objective::Escape, SEALING);
            self.note(SEALING);
            if self.hide_cap_mine_cell != Some(cell) {
                self.hide_cap_mine_cell = Some(cell);
                self.events.push(serde_json::json!({
                    "kind": "hide_cap_mine", "cell": cell, "position": [
                        base[0] as f32 + 0.5, base[1] as f32, base[2] as f32 + 0.5
                    ],
                }));
            }
            return true;
        }
        // Nothing that drops a plug by hand. Holding under cover waiting for
        // a drop that can never arrive left bare-handed stone shafts open
        // for the whole attempt window before giving up anyway.
        false
    }

    /// Close the cell over the player's head against a solid block beside or
    /// above it. The plug alone leaves a gap that arrows, spiders and a line of
    /// sight fit through: a skeleton shot the player in a plugged shaft 17 s
    /// after it was sealed. With no plug in the pack, cut one from the shaft
    /// instead of giving up. When the roof truly has no support the shaft is
    /// given up, so the player moves instead of waiting under the open column.
    /// Returns true while placing needs the tick.
    fn cap_shaft(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        base: [i32; 3],
        now: Duration,
    ) -> bool {
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let roof = [base[0], base[1] + 2, base[2]];
        self.hide_roof = Some(roof);
        if id(roof) != Some("minecraft:air") {
            if self.hide_cap.is_some() && id(roof).is_some_and(|b| PLUGS.contains(&b)) {
                self.remember_plug(stream.current_dimension(), roof);
            }
            self.hide_cap = None;
            return false;
        }
        // Each neighbour, with its side that looks into the shaft, then the
        // block above with its underside. A plug counts as solid.
        let wall = [
            (1, 0, 0, 4),
            (-1, 0, 0, 5),
            (0, 0, 1, 2),
            (0, 0, -1, 3),
            (0, 1, 0, 0),
        ]
        .into_iter()
        .map(|(dx, dy, dz, face)| ([roof[0] + dx, roof[1] + dy, roof[2] + dz], face))
        .find(|(p, _)| id(*p).is_some_and(|b| terrain::natural_solid(b) || PLUGS.contains(&b)));
        let plug = items(player)
            .filter(|(_, id, _)| PLUGS.contains(id))
            .map(|(slot, _, _)| slot)
            .min();
        let Some((wall, face)) = wall else {
            // A two-block-deep dig-in leaves its roof cell open to the sky,
            // with no wall to cap against. The side plug alone is not a roof:
            // arrows and mobs reach down the open column and killed the
            // player while it sat "holding still in sealed cover". Deepen
            // the shaft one block instead, so the head-height cell becomes
            // the roof and has walls cap_shaft can use.
            return self.deepen_for_roof(base, now);
        };
        let Some(slot) = plug else {
            // No carried plug: cut one from the shaft wall or floor and
            // keep the hide until it is placed, instead of surfacing into
            // the night swarm. Only a timeout with no safe cut gives up.
            let pickaxe = super::super::items(player).any(|(_, id, _)| id.ends_with("_pickaxe"));
            if self.mine_plug(stream, collisions, base, now, pickaxe) {
                return true;
            }
            return self.give_up_open_shaft(base, now, "roof_no_plug");
        };
        // A plug arrived: stop aiming at the old supply cell and place it.
        // Mining shared hide_cap as its timer, so restart the placement clock.
        self.plug_drop_until = None;
        let was_mining = self.mine.is_some();
        self.mine = None;
        let first = was_mining || self.hide_cap.is_none();
        if was_mining {
            self.hide_cap = None;
        }
        let since = *self.hide_cap.get_or_insert(now);
        if first {
            self.events
                .push(serde_json::json!({"kind": "hide_cap_attempt", "cell": roof}));
        }
        if now.saturating_sub(since) > ATTEMPT {
            self.hide_cap = None;
            return self.give_up_open_shaft(base, now, "roof_not_placed");
        }
        self.pursue(Objective::Escape, SEALING);
        self.note(SEALING);
        if equip(player, slot, stream.local_player_runtime_id()) {
            close(player);
            self.use_block = Some((wall, true));
            self.use_face = Some(face);
            self.add_pending_plug(stream, collisions, roof, now);
        }
        true
    }

    /// Deepen the current hide one block toward the bounded floor so the
    /// next landing has earth on its sides and a wall to cap against. The
    /// shallow notice is emitted once per hide; repeated deepening ticks do
    /// not restart it. At the bound the hide ends through the existing
    /// roof_no_support reason.
    fn deepen_for_roof(&mut self, base: [i32; 3], now: Duration) -> bool {
        if self.hide_deepen_blocked == Some(base) {
            return self.give_up_open_shaft(base, now, "roof_no_support");
        }
        if !self.hide_cap_shallow_sent {
            self.hide_cap_shallow_sent = true;
            self.events.push(serde_json::json!({
                "kind": "hide_cap_shallow", "cell": self.hide_seal_target,
            }));
        }
        if let Some((started, floor, start_floor)) = self.hide {
            let lowest = (start_floor - 6.).max(44.);
            if floor > lowest {
                let next = (floor - 1.).max(lowest);
                // Keep this target until the player is actually a block
                // lower. Until then `seal_shaft` must not re-affirm the old
                // plug: it is still solid and adjacent at this y, so
                // re-sealing here looped forever without digging.
                self.hide_deepen_to = Some(next);
                self.hide = Some((started, next, start_floor));
                self.hide_at_floor = false;
                self.hide_sealed = false;
                self.hide_seal_column = None;
                self.hide_cap = None;
                self.goal = None;
                self.pursue(Objective::Escape, HIDING);
                self.note(HIDING);
                return false;
            }
        }
        self.give_up_open_shaft(base, now, "roof_no_support")
    }

    /// Record a completed seal once: freeze the hide floor, remember the
    /// column it covers, and announce it. Moving between columns clears the
    /// state first, so each new seal emits exactly one event.
    fn mark_sealed(
        &mut self,
        started: Duration,
        start_floor: f32,
        feet: [f32; 3],
        base: [i32; 3],
        cell: [i32; 3],
    ) {
        if self.hide_sealed {
            return;
        }
        self.hide_sealed = true;
        self.hide_seal_column = Some([base[0], base[2]]);
        self.hide_seal_target = Some(cell);
        self.hide_seal_since = None;
        self.hide_at_floor = true;
        // Side-plug mining used hide_cap as its clock. Start the roof clock
        // fresh so that time spent mining the side does not expire it.
        self.hide_cap = None;
        self.hide_roof = None;
        self.hide = Some((started, feet[1], start_floor));
        self.events.push(serde_json::json!({
            "kind": "hide_sealed", "cell": cell, "position": feet,
        }));
    }

    /// End a hide whose roof stays open, and avoid the spot for the next
    /// dig-in. Returns true so the caller spends the tick.
    fn give_up_open_shaft(&mut self, base: [i32; 3], now: Duration, reason: &str) -> bool {
        let feet = [base[0] as f32 + 0.5, base[1] as f32, base[2] as f32 + 0.5];
        self.hide = None;
        self.hide_sealed = false;
        self.hide_seal_column = None;
        self.hide_cap = None;
        self.plug_drop_until = None;
        self.avoid_spot(feet, now);
        self.hide_retry_at = now + Duration::from_secs(1);
        self.events.push(serde_json::json!({
            "kind": "hide_ended", "reason": reason, "position": feet,
        }));
        true
    }

    /// Seal the step just left. Only cells this dig-in cut are filled, and the
    /// shaft goes no deeper once the plug is in. Returns true while sealing
    /// needs the tick.
    pub(in crate::play::gear) fn seal_shaft(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        vacated: Option<[i32; 3]>,
        now: Duration,
        burrow_digging: bool,
    ) -> bool {
        self.check_pending_plug(stream, collisions, now);
        let Some((started, _, start_floor)) = self.hide else {
            return false;
        };
        let base = feet.map(|v| v.floor() as i32);
        // Remember a plug confirmed in the target cell before any early
        // return can drop the proof of placing.
        if self.hide_seal_since.is_some()
            && let Some(cell) = self.hide_seal_target
            && terrain::identifier(stream, collisions, cell).is_some_and(|b| PLUGS.contains(&b))
        {
            self.remember_plug(stream.current_dimension(), cell);
            self.events.push(serde_json::json!({
                "kind": "hide_seal_placed",
                "reason": "landed",
                "cell": cell,
                "position": feet,
            }));
            tracing::info!(cell = ?cell, position = ?feet, "Night hide seal landed");
            self.hide_seal_since = None;
        }
        // A cobblestone plug is as good as the stone around it.
        let solid = |p: [i32; 3]| {
            terrain::identifier(stream, collisions, p)
                .is_some_and(|id| terrain::natural_solid(id) || PLUGS.contains(&id))
        };
        // Follow the player down: the gap to close is the last step it left. A
        // straight drop leaves the cell overhead, which is not the way in, so
        // the step beside the shaft stays the target. Record it even while a
        // shallow shaft is deepening: the step left on the way down is the gap
        // that has to be plugged once the player lands. This only updates the
        // target, so it never re-affirms the old plug or cancels the descent.
        if let Some(cell) = vacated.filter(|cell| {
            cell[1] >= base[1] && (cell[0], cell[2]) != (base[0], base[2])
        }) {
            // The side walked through is the way in even if this dig-in
            // never cut it, so remember it as a plug candidate.
            self.hide_entry_cell = Some(cell);
            if self.hide_dug.contains(&cell) && !solid(cell) {
                self.hide_seal_target = Some(cell);
                self.hide_seal_since = None;
                self.hide_seal_retry = now;
            }
        }
        // A shallow shaft is being deepened to gain a capwall. The old plug
        // is still solid, but re-sealing it here would cancel the descent:
        // hold off until the player stands on the lower floor, then let the
        // normal seal pick the new corner behind it.
        if let Some(target) = self.hide_deepen_to {
            if feet[1] <= target + 0.1 {
                self.hide_deepen_to = None;
            } else {
                return false;
            }
        }
        let landed = feet[1]
            <= self.hide.map_or(f32::INFINITY, |(_, floor, _)| floor) + 0.1;
        if self.hide_sealed {
            if self
                .hide_seal_column
                .is_some_and(|column| column != [base[0], base[2]])
            {
                // The plug seals the column it was placed in, not the one the
                // player now stands in. Make it cover the new cell instead of
                // capping whichever column the player drifted into.
                self.hide_sealed = false;
                self.hide_seal_column = None;
                self.hide_roof = None;
                self.hide_cap = None;
                self.hide_seal_since = None;
                self.hide_seal_retry = now;
            } else if self.hide_seal_target.is_some_and(solid)
                && (burrow_digging || Self::sides_closed(stream, collisions, base))
            {
                return self.cap_shaft(stream, collisions, player, base, now);
            } else {
                // The plug or another side opened again (a dug block, an
                // explosion): re-plug through the same path instead of
                // holding cover with a hole in it.
                self.hide_sealed = false;
                self.hide_seal_column = None;
                self.hide_seal_retry = now;
            }
        }
        // Any open side at feet or head height is the way in and must be
        // plugged before the shaft counts as sealed. Feet height first.
        if landed && !burrow_digging && self.plug_open_side(stream, collisions, base, now) {
            return true;
        }
        if landed
            && !burrow_digging
            && !Self::sides_closed(stream, collisions, base)
            && self.open_side(stream, collisions, base).is_none()
        {
            // Open natural side with no pluggable cell: bounded deepening.
            return self.deepen_for_roof(base, now);
        }
        let Some(cell) = self.hide_seal_target else {
            if landed && !burrow_digging {
                if let Some(face) = self.direct_seal_face(stream, collisions, base) {
                    self.hide_seal_target = Some(face);
                    self.hide_seal_since = None;
                    self.hide_seal_retry = now;
                    return true;
                }
                if !Self::sides_closed(stream, collisions, base) {
                    return self.deepen_for_roof(base, now);
                }
            }
            return false;
        };
        let adjacent = (cell[0] - base[0]).abs() + (cell[2] - base[2]).abs() == 1
            && (0..=1).contains(&(cell[1] - base[1]));
        // After a deepening the remembered step can be two blocks above the
        // new floor: it is solid and the player cannot reach it. Plug an open
        // cell it cut beside the landing at feet or head height instead, so
        // the side gap closes and `cap_shaft` can then roof the shaft.
        let cell = if adjacent {
            cell
        } else {
            let reachable = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .flat_map(|(dx, dz)| {
                    [
                        [base[0] + dx, base[1], base[2] + dz],
                        [base[0] + dx, base[1] + 1, base[2] + dz],
                    ]
                })
                .find(|p| {
                    self.hide_dug.contains(p)
                        && terrain::identifier(stream, collisions, *p) == Some("minecraft:air")
                        && solid([p[0], p[1] - 1, p[2]])
                });
            match reachable {
                Some(near) => {
                    self.hide_seal_target = Some(near);
                    self.hide_seal_since = None;
                    self.hide_seal_retry = now;
                    near
                }
                None if !landed => {
                    // Still descending: the old target is out of reach and no
                    // side cell is open yet. Keep digging, as before.
                    return false;
                }
                None => {
                    // Only seal without a side plug if all four sides at feet
                    // and head height really are closed. A natural opening
                    // here is not cover: covered() would ignore a mob beyond
                    // the plug's reach while the shaft is open on that side.
                    // Never fill an opening the player did not cut.
                    let sides_closed = Self::sides_closed(stream, collisions, base);
                    let roof = [base[0], base[1] + 2, base[2]];
                    let wall = [(1, 0, 0), (-1, 0, 0), (0, 0, 1), (0, 0, -1), (0, 1, 0)]
                        .into_iter()
                        .map(|(dx, dy, dz)| [roof[0] + dx, roof[1] + dy, roof[2] + dz])
                        .find(|p| solid(*p));
                    if let Some(wall) = wall.filter(|_| sides_closed || burrow_digging) {
                        self.mark_sealed(started, start_floor, feet, base, wall);
                        return false;
                    }
                    if burrow_digging {
                        return false;
                    }
                    // An open natural side or no roof wall deepens through
                    // the bounded path; never mark sealed with a hole.
                    return self.deepen_for_roof(base, now);
                }
            }
        };
        if solid(cell) && adjacent {
            if !burrow_digging && !Self::sides_closed(stream, collisions, base) {
                return self.deepen_for_roof(base, now);
            }
            if let Some(next) = self.cut_beside(stream, collisions, base) {
                // A pocket can be open on more than one side.
                self.hide_seal_target = Some(next);
                self.hide_seal_since = None;
                self.hide_seal_retry = now;
                return true;
            }
            if self.hide_seal_since.is_some()
                && terrain::identifier(stream, collisions, cell).is_some_and(|b| PLUGS.contains(&b))
            {
                self.remember_plug(stream.current_dimension(), cell);
            }
            self.mark_sealed(started, start_floor, feet, base, cell);
            return false;
        }
        if feet[1] > start_floor + 1.1 || now < self.hide_seal_retry {
            return false;
        }
        let support = [cell[0], cell[1] - 1, cell[2]];
        let occupied = stream
            .authority()
            .remote_actors()
            .filter_map(|a| a.bounding_box())
            .any(|(min, max)| {
                (0..3).all(|i| max[i] > cell[i] as f32 && min[i] < cell[i] as f32 + 1.)
            });
        let plug = items(player)
            .filter(|(_, id, _)| PLUGS.contains(id))
            .map(|(slot, _, _)| slot)
            .min();
        if !adjacent || !solid(support) || occupied {
            self.hide_seal_since = None;
            self.hide_seal_retry = now + Duration::from_secs(1);
            return false;
        }
        if plug.is_none() {
            // A fresh respawn holds no plug: cut one from the shaft wall
            // instead of retrying the same blocked placement every second
            // while the explorer digs out through the open step.
            let pickaxe = super::super::items(player).any(|(_, id, _)| id.ends_with("_pickaxe"));
            if self.mine_plug(stream, collisions, base, now, pickaxe) {
                return true;
            }
            let own = self.own_structure_cells(stream.current_dimension());
            let below = [base[0], base[1] - 2, base[2]];
            let sides = [(1, 0), (-1, 0), (0, 1), (0, -1)]
                .into_iter()
                .map(|(dx, dz)| [base[0] + dx, base[1], base[2] + dz]);
            let dig = std::iter::once(below).chain(sides).find(|p| {
                terrain::identifier(stream, collisions, *p)
                    .is_some_and(|b| terrain::natural_solid(b) && !terrain::is_constructed(b))
                    && terrain::first_constructed(stream, collisions, *p, &own).is_none()
            });
            if let Some(cell) = dig {
                self.mine = Some(cell);
                self.mine_exact = true;
                self.events.push(serde_json::json!({
                    "kind": "hide_seal_dig", "cell": cell, "position": feet,
                }));
                self.pursue(Objective::Escape, "Digging natural ground to seal the night hide");
                return true;
            }
            return self.give_up_open_shaft(base, now, "no_plug_to_seal");
        }
        let first = self.hide_seal_since.is_none();
        let since = *self.hide_seal_since.get_or_insert(now);
        if first {
            self.events.push(serde_json::json!({
                "kind": "hide_seal_attempt", "cell": cell, "position": feet,
            }));
        }
        if now.saturating_sub(since) > ATTEMPT {
            self.hide_seal_since = None;
            self.hide_seal_retry = now + RETRY;
            self.events.push(serde_json::json!({
                "kind": "hide_seal_miss", "cell": cell, "position": feet,
                "reason": "server_refused",
            }));
            tracing::info!(cell = ?cell, position = ?feet, reason = "server_refused", "Night hide seal missed");
            self.events.push(serde_json::json!({
                "kind": "hide_seal_gave_up", "cell": cell, "position": feet,
                "reason": "No plug appeared in the gap; trying again shortly",
            }));
            return false;
        }
        self.pursue(Objective::Escape, SEALING);
        self.note(SEALING);
        let inside = (feet[0] - (cell[0] as f32 + 0.5)).abs() < CLEARANCE
            && (feet[2] - (cell[2] as f32 + 0.5)).abs() < CLEARANCE;
        if inside || feet[1] - base[1] as f32 > 0.1 {
            // Still dropping in, or standing half in the gap: step clear first.
            self.goal = Some([base[0] as f32 + 0.5, feet[1], base[2] as f32 + 0.5]);
        } else if let Some(slot) = plug {
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let aim = terrain::face_center(support, 1);
            let eye = sim::Vec3::new(f64::from(feet[0]), f64::from(feet[1]) + 1.62, f64::from(feet[2]));
            let aim_vec = sim::Vec3::new(aim[0].into(), aim[1].into(), aim[2].into());
            let delta = aim_vec - eye;
            let dist = delta.length_squared().sqrt();
            let visible = dist > 0.01
                && dist <= f64::from(super::super::INTERACTION_DISTANCE)
                && world
                    .block_interaction_ray_current(eye, delta * (1. / dist), dist + 0.01)
                    .ok()
                    .flatten()
                    .is_some_and(|hit| hit.block_pos == support && hit.face == 1);
            if !visible {
                let reason = if dist > f64::from(super::super::INTERACTION_DISTANCE) {
                    "out_of_reach"
                } else {
                    "no_reference_face"
                };
                self.hide_seal_retry = now + RETRY;
                self.events.push(serde_json::json!({
                    "kind": "hide_seal_miss", "cell": cell, "position": feet,
                    "reason": reason,
                }));
                tracing::info!(cell = ?cell, position = ?feet, reason, "Night hide seal has no visible placement face");
                return false;
            }
            if equip(player, slot, stream.local_player_runtime_id()) {
                close(player);
                self.use_block = Some((support, true));
                self.use_face = Some(1);
                self.add_pending_plug(stream, collisions, cell, now);
            } else {
                self.events.push(serde_json::json!({
                    "kind": "hide_seal_miss", "cell": cell, "position": feet,
                    "reason": "wrong_held_item",
                }));
            }
        }
        true
    }
}
