//! Giving up an activity that holds the player in place, and tunnelling out.
use super::super::{Gear, close, equip, items, select_tool, strategy::Objective, terrain};
use super::cuts::{clearable, natural_surroundings, soft_clearable};
use super::hide::beside_fluid;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

const COOLDOWN: Duration = Duration::from_secs(300);
const HEADINGS: [(i32, i32); 4] = [(1, 0), (0, 1), (-1, 0), (0, -1)];

/// A staircase cut up and away from a spot that held the player twice.
pub(in super::super) struct TunnelOut {
    from: [f32; 3],
    until: Duration,
    heading: usize,
    cell: [i32; 3],
    cell_at: Duration,
}

/// One-block climb out of an open-topped pocket: place a carried block into
/// `cell` from above so it becomes a normal step.
pub(in super::super) struct PocketClimb {
    pub cell: [i32; 3],
    pub support: [i32; 3],
    pub block: String,
    pub slot: u8,
    pub started: Duration,
    pub aimed: bool,
}

/// Why this ledge stay could not supply an exit. Reported once per reason.
pub(in super::super) enum LedgeRefusal {
    Dark,
    Health,
    NoLanding,
    Passage,
    Hostile { identifier: String, distance: f32 },
}

/// Ranked failure from one landing search: check stage, tie-break (nearest
/// hostile for the hostile stage), and the reason to report.
type RefusalRecord = (u8, f32, LedgeRefusal);

fn record_refusal(slot: &mut Option<RefusalRecord>, stage: u8, tie: f32, reason: LedgeRefusal) {
    let better = slot.as_ref().is_none_or(|(best_stage, best_tie, _)| {
        stage > *best_stage || (stage == *best_stage && tie < *best_tie)
    });
    if better {
        *slot = Some((stage, tie, reason));
    }
}

impl LedgeRefusal {
    pub(in super::super) fn label(&self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Health => "health",
            Self::NoLanding => "no_landing",
            Self::Passage => "passage",
            Self::Hostile { .. } => "hostile",
        }
    }

    fn stage(&self) -> u8 {
        match self {
            Self::Dark | Self::Health => 0,
            Self::NoLanding => 1,
            Self::Passage => 2,
            Self::Hostile { .. } => 3,
        }
    }

    fn tie(&self) -> f32 {
        match self {
            Self::Hostile { distance, .. } => *distance,
            _ => 0.,
        }
    }

    /// Identity for change detection, without the mob's distance.
    pub(in super::super) fn key(&self) -> String {
        match self {
            Self::Hostile { identifier, .. } => format!("hostile:{identifier}"),
            other => other.label().to_owned(),
        }
    }
}

/// A committed walk off a floating built ledge. `step` is a checked point
/// on the ledge edge; the observer walks to it and gravity does the fall.
#[derive(Clone, Copy)]
pub(crate) struct LedgeExit {
    pub(in super::super) from: [f32; 3],
    pub(in super::super) to: [f32; 3],
    pub(in super::super) step: [f32; 3],
    pub(in super::super) since: Duration,
    pub(in super::super) retries: u8,
}

impl Gear {
    /// Whether staying put is the plan: dug in or behind the refuge door
    /// through a night or storm, and dry.
    pub fn waiting_in_cover(&self) -> bool {
        (self.dark || self.after_dawn)
            && self.hide_flooded.is_none()
            && (self.sheltered()
                || self
                    .hide
                    // Halfway down the planned three blocks is already cover;
                    // standing at the top of an unstarted shaft is not.
                    .is_some_and(|(_, _, floor)| {
                        self.still.is_some_and(|(at, _)| at[1] <= floor + 1.5)
                    }))
    }

    /// Whether a dig-in may start here, away from spots just given up.
    pub(super) fn may_dig_in_at(&self, feet: [f32; 3], now: Duration) -> bool {
        !self.given_up.iter().any(|(p, until)| {
            *until > now
                && (p[0] - feet[0]).hypot(p[2] - feet[2]) <= 4.
                && (p[1] - feet[1]).abs() <= 6.
        })
    }

    pub(super) fn avoid_spot(&mut self, feet: [f32; 3], now: Duration) {
        self.given_up.retain(|(_, until)| *until > now);
        self.given_up.push((feet, now + COOLDOWN));
    }

    /// Drop the current activity, its target and its spot. The remembered
    /// refuge stays. A repeat nearby also cuts a way up and out.
    pub fn give_up_activity(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        seconds: u64,
        again: bool,
        now: Duration,
    ) {
        self.events.push(serde_json::json!({
            "kind": "activity_abandoned",
            "activity": self.status,
            "objective_reason": self.objective_reason,
            "position": feet,
            "seconds": seconds,
            "again": again,
        }));
        self.avoid_spot(feet, now);
        let until = now + COOLDOWN;
        let goal = self.goal.take().map(|g| g.map(|v| v.floor() as i32));
        for target in [
            self.tree.take(),
            self.water_cell.take(),
            self.mine.take(),
            goal,
        ]
        .into_iter()
        .flatten()
        {
            self.rejected.push((target, until));
        }
        if let Some(heading) = self.pocket_dir.take() {
            self.pocket_tried.push(heading);
        }
        if self.status.starts_with("Returning to") && self.status.contains("crafting table") {
            self.table = None;
            self.table_dimension = None;
        }
        self.hide = None;
        self.hide_at_floor = false;
        self.hide_flooded = None;
        self.mine_exact = false;
        self.use_block = None;
        self.hunt_target = None;
        self.wood_site = None;
        self.next_search = now;
        self.recovery.abandon(now);
        if self.in_closed_refuge {
            self.cancel_recovery(now);
        } else if !self.commit_ledge_exit(stream, collisions, feet, now, 0, &mut None) && again {
            self.tunnel_out = Some(TunnelOut {
                from: feet,
                until: now + Duration::from_secs(60),
                heading: 0,
                cell: feet.map(|v| v.floor() as i32),
                cell_at: now,
            });
        }
        self.note("No progress here; trying something else");
    }

    /// Cut and climb a staircase until clear of the spot. Other players'
    /// structures, the refuge shell and blocks holding back fluid stay.
    /// Try a one-block climb out of an open pocket. The climb cuts nothing
    /// and never touches another build: only an empty cell with a solid
    /// support and clear jump headroom is a candidate.
    pub(in super::super) fn pocket_climb(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        dark: bool,
    ) -> bool {
        if self.hide.is_some()
            || self.hide_sealed
            || self.pending_trail.is_some()
            || self.in_closed_refuge
            || now < self.pocket_climb_wait_until
            || self.pocket_climb_tries >= 3
        {
            return false;
        }
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        if let Some(climb) = self.pocket_climb.take() {
            let floor = (climb.support[1] + 1) as f32;
            let body_clear = (feet[0] - climb.cell[0] as f32).abs() >= 0.6
                || (feet[2] - climb.cell[2] as f32).abs() >= 0.6;
            if now.saturating_sub(climb.started) > Duration::from_secs(8)
                || id(climb.cell) != Some("minecraft:air")
                || !body_clear
            {
                self.end_climb(climb.cell, "not_confirmed");
                return false;
            }
            // Hold the aim first so the turn finishes before the jump.
            self.goal = Some([
                climb.support[0] as f32 + 0.5,
                feet[1],
                climb.support[2] as f32 + 0.5,
            ]);
            if climb.aimed && feet[1] >= floor + 1.0 {
                self.use_block = Some((climb.support, true));
                self.use_face = Some(1);
                let found = items(player)
                    .find(|(slot, _, _)| *slot == climb.slot)
                    .map(|(slot, _, _)| slot);
                if let Some(slot) = found {
                    equip(player, slot, stream.local_player_runtime_id());
                }
                close(player);
                self.pocket_climb_sends += 1;
                if self.pocket_climb_sends >= 3 {
                    self.pocket_climb_wait_until = now + Duration::from_secs(30);
                    self.pocket_climb_sends = 0;
                    self.end_climb(climb.cell, "sends_exhausted");
                    return false;
                }
            } else {
                self.pocket_climb = Some(PocketClimb { aimed: true, ..climb });
            }
            return true;
        }
        let base = feet.map(|v| v.floor() as i32);
        let hurt = self.health_fraction.is_some_and(|h| h < 1.);
        if dark && !hurt {
            return false;
        }
        if !hurt
            && stream.authority().remote_actors().any(|a| {
                crate::play::observer::hostile(a)
                    && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 8.
                    && (a.position[1] - feet[1]).abs() < 6.
            })
        {
            return false;
        }
        let plugs = ["minecraft:dirt", "minecraft:cobblestone"];
        let Some((slot, block)) = items(player)
            .filter(|(_, id, n)| {
                *n > 0
                    && (terrain::natural_solid(id) || plugs.contains(&id))
            })
            .min_by_key(|(_, id, _)| if *id == "minecraft:cobblestone" { 1 } else { 0 })
            .map(|(slot, id, _)| (slot, id.to_owned()))
        else {
            return false;
        };
        for (dx, dz) in HEADINGS {
            let cell = [base[0] + dx, base[1] + 1, base[2] + dz];
            let support = [cell[0], cell[1] - 1, cell[2]];
            if id(cell) != Some("minecraft:air")
                || !id(support).is_some_and(|b| terrain::natural_solid(b) || plugs.contains(&b))
            {
                continue;
            }
            let body_clear = (0..=3).all(|dy| {
                matches!(
                    id([cell[0], cell[1] + dy, cell[2]]),
                    Some("minecraft:air")
                )
            }) && matches!(id([base[0], base[1] + 2, base[2]]), Some("minecraft:air"))
                && matches!(id([base[0], base[1] + 3, base[2]]), Some("minecraft:air"));
            if !body_clear || beside_fluid(stream, collisions, cell, true) {
                continue;
            }
            if self
                .refuge_shell(stream.current_dimension())
                .binary_search(&cell)
                .is_ok()
            {
                continue;
            }
            if block == "minecraft:cobblestone" {
                self.add_pending_plug(stream, collisions, cell, now);
            }
            self.pocket_climb = Some(PocketClimb {
                cell,
                support,
                block: block.clone(),
                slot,
                started: now,
                aimed: false,
            });
            self.pocket_climb_sends = 0;
            self.events.push(serde_json::json!({
                "kind": "pocket_climb_started", "cell": cell, "block": block,
            }));
            return true;
        }
        false
    }

    fn end_climb(&mut self, cell: [i32; 3], result: &str) {
        self.pocket_climb = None;
        self.pocket_climb_tries = self.pocket_climb_tries.saturating_add(1);
        self.events.push(serde_json::json!({
            "kind": "pocket_climb_ended", "cell": cell, "result": result,
        }));
    }

    pub(in super::super) fn cut_tunnel_out(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        in_water: bool,
    ) -> bool {
        let Some(mut out) = self.tunnel_out.take() else {
            return false;
        };
        let clear = (feet[0] - out.from[0])
            .hypot(feet[1] - out.from[1])
            .hypot(feet[2] - out.from[2])
            > 6.;
        if clear || now >= out.until {
            return false;
        }
        let base = feet.map(|v| v.floor() as i32);
        if out.cell != base {
            out.cell = base;
            out.cell_at = now;
        } else if now.saturating_sub(out.cell_at) > Duration::from_secs(12) {
            out.heading += 1;
            out.cell_at = now;
        }
        let shell = self.refuge_shell(stream.current_dimension());
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        let open = |p: [i32; 3]| {
            matches!(
                id(p),
                Some(
                    "minecraft:air"
                        | "minecraft:water"
                        | "minecraft:flowing_water"
                        | "minecraft:short_grass"
                        | "minecraft:tallgrass"
                        | "minecraft:fern"
                )
            )
        };
        let legal = |p: [i32; 3]| {
            id(p).is_some_and(|id| clearable(id) || soft_clearable(id))
                && shell.binary_search(&p).is_err()
                && !beside_fluid(stream, collisions, p, !in_water)
                && natural_surroundings(stream, collisions, p)
        };
        // Climb out before the cut and ledge loops: in a walled pocket with
        // an owner-placed plug nearby every cut is refused, so those loops
        // would otherwise spin forever.
        if self.pocket_climb(stream, collisions, player, feet, now, self.dark) {
            return true;
        }
        // A floating built ledge has no cuttable step: every side is open
        // air and walking sideways just paces the same cells. Try a verified
        // drop to known ground before the ordinary staircase search.
        if self.commit_ledge_exit(stream, collisions, feet, now, 0, &mut None) {
            return true;
        }
        for turn in 0..HEADINGS.len() {
            let heading = out.heading + turn;
            let (dx, dz) = HEADINGS[heading % HEADINGS.len()];
            let ahead = |dy: i32| [base[0] + dx, base[1] + dy, base[2] + dz];
            let step_up = !open(ahead(0));
            let cuts = if step_up {
                vec![[base[0], base[1] + 2, base[2]], ahead(2), ahead(1)]
            } else {
                vec![ahead(1)]
            };
            if !cuts.iter().all(|&p| open(p) || legal(p)) {
                continue;
            }
            out.heading = heading;
            close(player);
            if let Some(cell) = cuts.into_iter().find(|&p| !open(p)) {
                let soft = id(cell).is_some_and(soft_clearable);
                select_tool(player, if soft { "_shovel" } else { "_pickaxe" });
                self.mine = Some(cell);
                self.mine_exact = true;
            }
            let [x, y, z] = ahead(i32::from(step_up)).map(|v| v as f32);
            self.goal = Some([x + 0.5, y, z + 0.5]);
            self.tunnel_out = Some(out);
            self.pursue(Objective::Escape, "Tunnelling out after no progress");
            self.note("Tunnelling out after no progress");
            return true;
        }
        false
    }

    /// Whether the player stands on a built block with open air below it.
    /// Cheap geometry check used by the confinement clock; the full landing
    /// search runs only once the clock has elapsed.
    pub(in super::super) fn on_floating_ledge(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        id([base[0], base[1] - 1, base[2]]).is_some_and(terrain::is_constructed)
            && matches!(id([base[0], base[1] - 2, base[2]]), Some("minecraft:air"))
    }

    /// Advance the ledge-specific confinement clock. The ledge geometry only
    /// decides when a clock may start; once anchored, pacing and jumps inside
    /// the box keep it running. Crafting, cover, refuge, pending respawn,
    /// dark and dusk near suspend it, as does leaving the box.
    pub(in super::super) fn note_ledge_confinement(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
        waiting_craft: bool,
        in_cover: bool,
        in_refuge: bool,
    ) {
        if !alive
            || waiting_craft
            || in_cover
            || in_refuge
            || self.dark
            || self.dusk_near
        {
            self.ledge_confined = None;
            self.ledge_refusal = None;
            self.ledge_search_at = None;
            return;
        }
        let Some((anchor, since, bounds)) = self.ledge_confined else {
            // Only a grounded built ledge starts the clock.
            if self.on_floating_ledge(stream, collisions, feet) {
                self.ledge_confined = Some((
                    feet,
                    now,
                    [feet[0], feet[0], feet[2], feet[2]],
                ));
                self.ledge_refusal = None;
                self.ledge_search_at = None;
            }
            return;
        };
        if feet[1] - anchor[1] > 2.75 || anchor[1] - feet[1] > 1.5 {
            self.ledge_confined = Some((
                feet,
                now,
                [feet[0], feet[0], feet[2], feet[2]],
            ));
            self.ledge_refusal = None;
            self.ledge_search_at = None;
            return;
        }
        // Pacing between opposite ends of a ledge must not reset the clock.
        // Track the running x and z extent instead of distance from the
        // anchor; a stay is confined while each span is at most seven blocks.
        let min_x = bounds[0].min(feet[0]);
        let max_x = bounds[1].max(feet[0]);
        let min_z = bounds[2].min(feet[2]);
        let max_z = bounds[3].max(feet[2]);
        if max_x - min_x > 7. || max_z - min_z > 7. {
            self.ledge_confined = Some((
                feet,
                now,
                [feet[0], feet[0], feet[2], feet[2]],
            ));
            self.ledge_refusal = None;
            self.ledge_search_at = None;
        } else {
            self.ledge_confined = Some((anchor, since, [min_x, max_x, min_z, max_z]));
        }
    }

    /// Seconds confined to the current built ledge box.
    pub(in super::super) fn ledge_confinement(&self, now: Duration) -> u64 {
        self.ledge_confined
            .map_or(0, |(_, since, _)| now.saturating_sub(since).as_secs())
    }

    /// Look for a verified landing below a floating built ledge. The ledge
    /// itself is never cut or filled; the navigation standing search rejects
    /// fluid, lava and blocked bodies. Returns the landing and the point on
    /// the edge to walk toward.
    fn ledge_landing(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        dark: bool,
        dusk_near: bool,
        refusal: &mut Option<RefusalRecord>,
    ) -> Result<([f32; 3], [f32; 3]), LedgeRefusal> {
        if dark || dusk_near {
            return Err(LedgeRefusal::Dark);
        }
        let base = feet.map(|v| v.floor() as i32);
        let id = |p: [i32; 3]| terrain::identifier(stream, collisions, p);
        // Natural ground is a normal walk, not a ledge escape.
        if !id([base[0], base[1] - 1, base[2]]).is_some_and(terrain::is_constructed)
            || !matches!(id([base[0], base[1] - 2, base[2]]), Some("minecraft:air"))
        {
            return Err(LedgeRefusal::NoLanding);
        }
        let health = self.health_fraction.unwrap_or(1.);
        if health < 0.8 {
            return Err(LedgeRefusal::Health);
        }
        // Falls cost one heart per block beyond the first three. Keep at
        // least six hearts after landing; never plan more than eight blocks.
        let max_drop = (20. * health - 12.).clamp(0., 8.);
        if max_drop < 4. {
            return Err(LedgeRefusal::Health);
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        for distance in 1..=3_i32 {
            for (dx, dz) in HEADINGS {
                let x = (base[0] + dx * distance) as f32 + 0.5;
                let z = (base[2] + dz * distance) as f32 + 0.5;
                let Some(landing) =
                    crate::play::observer::navigation::standing_with_drop(&world, x, z, feet[1], max_drop)
                else {
                    record_refusal(refusal, 1, 0., LedgeRefusal::NoLanding);
                    continue;
                };
                if feet[1] - landing[1] < 4. {
                    continue;
                }
                if crate::play::observer::navigation::passage_with_drop(
                    &world,
                    feet,
                    landing,
                    max_drop,
                ) != Some(true)
                {
                    record_refusal(refusal, 2, 0., LedgeRefusal::Passage);
                    continue;
                }
                // A hostile at the landing would meet a wounded player on
                // arrival; this exit is only a calm daylight fallback.
                let [lx, ly, lz] = landing;
                let near = stream.authority().remote_actors().find(|a| {
                    crate::play::observer::hostile(a)
                        && (a.position[0] - lx).hypot(a.position[2] - lz) < 12.
                        && (a.position[1] - ly).abs() < 6.
                });
                if let Some(a) = near {
                    let identifier = match &a.kind {
                        protocol::ActorKind::Entity { identifier } => identifier.to_string(),
                        _ => String::new(),
                    };
                    let distance = (a.position[0] - lx).hypot(a.position[2] - lz);
                    record_refusal(
                        refusal,
                        3,
                        distance,
                        LedgeRefusal::Hostile {
                            identifier,
                            distance,
                        },
                    );
                    continue;
                }
                // Walk to the landing's own column at the current height:
                // stopping 1.6 blocks out could leave the player on the
                // ledge when the landing is two or three cells away. Its
                // x/z path is already swept by passage_with_drop above.
                let edge = [landing[0], feet[1], landing[2]];
                return Ok((landing, edge));
            }
        }
        Err(refusal
            .take()
            .map_or(LedgeRefusal::NoLanding, |(_, _, reason)| reason))
    }

    /// Commit to a ledge exit once. Emits exactly one event per committed
    /// exit, including a retry after the bound expires.
    pub(in super::super) fn commit_ledge_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
        retries: u8,
        refusal: &mut Option<RefusalRecord>,
    ) -> bool {
        if self.ledge_exit.is_some() || self.ledge_exit_exhausted.is_some() {
            return false;
        }
        let (landing, edge) = match self.ledge_landing(
            stream,
            collisions,
            feet,
            self.dark,
            self.dusk_near,
            refusal,
        ) {
            Ok(found) => found,
            Err(reason) => {
                record_refusal(refusal, reason.stage(), reason.tie(), reason);
                return false;
            }
        };
        let drop = feet[1] - landing[1];
        self.ledge_exit = Some(LedgeExit {
            from: feet,
            to: landing,
            step: edge,
            since: now,
            retries,
        });
        self.tunnel_out = None;
        self.mine = None;
        self.use_block = None;
        self.goal = Some(landing);
        self.pursue(Objective::Escape, "Stepping off a built ledge");
        self.note("Stepping off a built ledge");
        self.events.push(serde_json::json!({
            "kind": "ledge_exit", "from": feet, "to": landing, "drop": drop,
        }));
        true
    }

    /// Try the ledge exit after the confinement clock elapsed. The full
    /// landing search runs at most once a second; a refusal is reported once
    /// per reason, at most three per stay, and a mid-jump tick (no ledge
    /// geometry) is not a refusal.
    pub(in super::super) fn try_ledge_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.ledge_exit.is_some()
            || self.ledge_exit_exhausted.is_some()
            || self.ledge_search_at.is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(1))
        {
            return;
        }
        self.ledge_search_at = Some(now);
        // No ledge geometry mid-jump: wait for a grounded tick.
        if !self.on_floating_ledge(stream, collisions, feet) {
            return;
        }
        let mut refusal = None;
        if self.commit_ledge_exit(stream, collisions, feet, now, 0, &mut refusal) {
            return;
        }
        let reason = refusal
            .take()
            .map_or(LedgeRefusal::NoLanding, |(_, _, reason)| reason);
        let key = reason.key();
        let label = reason.label();
        if self
            .ledge_refusal
            .as_ref()
            .is_none_or(|(last, count)| last != &key && *count < 3)
        {
            let count = self.ledge_refusal.as_ref().map_or(1, |(_, n)| n + 1);
            self.ledge_refusal = Some((key, count));
            let mut event = serde_json::json!({
                "kind": "ledge_exit_refused", "reason": label, "position": feet,
            });
            if let LedgeRefusal::Hostile { identifier, distance } = reason {
                event["identifier"] = serde_json::json!(identifier);
                event["distance"] = serde_json::json!(distance);
            }
            self.events.push(event);
        }
    }

    /// Keep a committed ledge exit alive across ticks. The goal is restored
    /// after `gear.update` clears it so gather and recovery cannot replace
    /// it. Once landed, or after ten seconds, the commitment ends; one
    /// other landing may be tried, then the fallback stops.
    pub(in super::super) fn advance_ledge_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        let Some(exit) = self.ledge_exit else {
            if self
                .ledge_exit_exhausted
                .is_some_and(|ledge_y| feet[1] < ledge_y - 2.)
            {
                self.ledge_exit_exhausted = None;
            }
            return;
        };
        let landed = feet[1] <= exit.to[1] + 0.25
            && (feet[0] - exit.to[0]).hypot(feet[2] - exit.to[2]) <= 3.;
        if landed {
            self.ledge_exit = None;
            return;
        }
        if now.saturating_sub(exit.since) >= Duration::from_secs(10) {
            let retries = exit.retries;
            self.ledge_exit = None;
            if retries == 0 {
                let mut refusal = None;
                self.commit_ledge_exit(stream, collisions, feet, now, 1, &mut refusal);
            } else {
                self.ledge_exit_exhausted = Some(feet[1]);
            }
        }
    }

    /// Step the observer drives directly while a ledge exit is committed.
    pub(crate) fn ledge_step(&self) -> Option<[f32; 3]> {
        self.ledge_exit.map(|exit| exit.step)
    }
}
