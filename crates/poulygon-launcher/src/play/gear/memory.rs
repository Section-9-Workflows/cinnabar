use super::Gear;
use serde_json::Value;
use std::time::Duration;

/// Wild tree stands observed in recorded Overworld play. Used as fallback
/// wood-trip targets when no wild trunk sits inside the local scan, and
/// skipped for 30 minutes if visited with no remaining trunk.
const SCOUTED_OVERWORLD_TREES: &[[f32; 3]] = &[
    [-84.5, 62.0, 11.5],
    [-100.5, 62.0, -22.5],
    [-143.5, 71.0, -41.5],
    [-148.5, 71.0, -39.5],
    [-77.5, 87.0, -58.5],
    [-55.8, 89.0, -85.5],
    [-189.5, 86.0, -73.5],
    [-187.5, 92.0, -57.5],
    [-190.5, 89.0, -62.5],
    [-193.5, 83.0, -68.5],
    [-194.5, 82.0, -74.5],
    [-197.5, 83.0, -78.5],
    [-194.5, 91.0, -55.5],
];

const WOOD_SITE_EXHAUST_TTL: Duration = Duration::from_secs(1800);
const MAX_REMEMBERED_TREES: usize = 24;

fn horizontal(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[2] - b[2])
}

impl Gear {
    /// Record a reachable wild tree stand seen during live play so later
    /// wood offers can route back to it once outside the 12-block menu scan.
    pub(in crate::play) fn note_tree_sighting(
        &mut self,
        dimension: i32,
        stand: [f32; 3],
        now: Duration,
    ) {
        if !stand.iter().all(|v| v.is_finite() && v.abs() < 30_000_000.) {
            return;
        }
        self.exhausted_wood_sites.retain(|(dim, pos, until)| {
            *until > now && !(*dim == dimension && horizontal(*pos, stand) <= 14.)
        });
        if let Some(entry) = self
            .remembered_trees
            .iter_mut()
            .find(|(dim, pos, _)| *dim == dimension && horizontal(*pos, stand) <= 10.)
        {
            entry.1 = stand;
            entry.2 = now;
            return;
        }
        if self.remembered_trees.len() >= MAX_REMEMBERED_TREES {
            if let Some((oldest, _)) = self
                .remembered_trees
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, _, at))| *at)
            {
                self.remembered_trees.remove(oldest);
            }
        }
        self.remembered_trees.push((dimension, stand, now));
    }

    /// Mark a visited area as having no remaining wild trunk for 30 minutes
    /// so neither menu offers nor wood trips loop back to a cleared stump.
    pub(super) fn mark_wood_site_exhausted(
        &mut self,
        dimension: i32,
        pos: [f32; 3],
        now: Duration,
    ) {
        self.exhausted_wood_sites.retain(|(_, _, until)| *until > now);
        self.remembered_trees
            .retain(|(dim, p, _)| !(*dim == dimension && horizontal(*p, pos) <= 14.));
        let epoch = super::super::progress::stamp();
        self.map_memory.mark_stale(dimension, pos, epoch);
        if let Some(entry) = self
            .exhausted_wood_sites
            .iter_mut()
            .find(|(dim, p, _)| *dim == dimension && horizontal(*p, pos) <= 12.)
        {
            entry.1 = pos;
            entry.2 = now + WOOD_SITE_EXHAUST_TTL;
            return;
        }
        if self.exhausted_wood_sites.len() >= 32 {
            self.exhausted_wood_sites.remove(0);
        }
        self.exhausted_wood_sites
            .push((dimension, pos, now + WOOD_SITE_EXHAUST_TTL));
    }

    pub(super) fn is_wood_site_exhausted(
        &self,
        dimension: i32,
        pos: [f32; 3],
        now: Duration,
    ) -> bool {
        self.exhausted_wood_sites.iter().any(|(dim, p, until)| {
            *dim == dimension && *until > now && horizontal(*p, pos) <= 16.
        })
    }

    /// Nearest remembered, saved, or scouted wild tree site in `dimension`
    /// at least `min_dist` away that is not exhausted and still leaves time
    /// to return to bed before dusk.
    pub(super) fn best_far_wood_site(
        &self,
        dimension: i32,
        feet: [f32; 3],
        min_dist: f32,
        now: Duration,
        guarded: impl Fn([f32; 3]) -> bool,
    ) -> Option<[f32; 3]> {
        let mut best: Option<(f32, [f32; 3])> = None;
        let mut consider = |pos: [f32; 3]| {
            let dist = horizontal(feet, pos);
            if dist < min_dist
                || self.is_wood_site_exhausted(dimension, pos, now)
                || !self.home_by_dark_with_margin(feet, pos, 24.)
                || guarded(pos)
            {
                return;
            }
            if best.is_none_or(|(old, _)| dist < old) {
                best = Some((dist, pos));
            }
        };
        for &(dim, pos, _) in &self.remembered_trees {
            if dim == dimension {
                consider(pos);
            }
        }
        for sighting in &self.map_memory.sightings {
            if sighting.dimension == dimension
                && sighting.group == "trees"
                && sighting.stale_at.is_none()
            {
                consider(sighting.position);
            }
        }
        if let Some((dim, pos)) = self.wood_site {
            if dim == dimension {
                consider(pos);
            }
        }
        if dimension == 0 {
            for &pos in SCOUTED_OVERWORLD_TREES {
                consider(pos);
            }
        }
        best.map(|(_, pos)| pos)
    }

    pub fn remember_wood(&mut self, value: &Value) {
        if let (Some(dimension), Ok(position)) = (
            value["dimension"].as_i64(),
            serde_json::from_value::<[f32; 3]>(value["position"].clone()),
        ) {
            if let Ok(dimension) = i32::try_from(dimension) {
                if position
                    .iter()
                    .all(|v| v.is_finite() && v.abs() < 30_000_000.)
                {
                    self.wood_site = Some((dimension, position));
                }
            }
        }
    }

    pub fn remember_safe_exit(&mut self, value: &Value) {
        if let (Some(dimension), Ok(position)) = (
            value["dimension"].as_i64(),
            serde_json::from_value::<[f32; 3]>(value["position"].clone()),
        ) {
            if let Ok(dimension) = i32::try_from(dimension) {
                if position
                    .iter()
                    .all(|v| v.is_finite() && v.abs() < 30_000_000.)
                {
                    self.safe_exit = Some((dimension, position));
                }
            }
        }
    }

    pub fn safe_exit_snapshot(&self) -> Value {
        self.safe_exit
            .map(|(dimension, position)| {
                serde_json::json!({"dimension": dimension, "position": position})
            })
            .unwrap_or(Value::Null)
    }

    pub fn restore_table(&mut self, value: &Value) {
        // Only the matching dimension may reuse this coordinate.
        if let (Ok(position), Some(dimension)) = (
            serde_json::from_value::<[i32; 3]>(value["position"].clone()),
            value["dimension"]
                .as_i64()
                .and_then(|d| i32::try_from(d).ok()),
        ) {
            if position.iter().all(|v| v.unsigned_abs() < 30_000_000) {
                self.table = Some(position);
                self.table_dimension = Some(dimension);
            }
        }
    }

    pub fn table_snapshot(
        &self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
    ) -> Value {
        let dimension = stream.current_dimension();
        self.table.map(|position| serde_json::json!({"position":position,
            "dimension":self.table_dimension.unwrap_or(dimension),
            "observed":self.table_dimension.unwrap_or(dimension)==dimension &&
                super::terrain::identifier(stream,collisions,position)==Some("minecraft:crafting_table")})).unwrap_or(Value::Null)
    }

    pub fn waiting_inventory(&self) -> bool {
        self.waiting_craft.is_some() || self.craft_failure.is_some()
    }

    /// A selected tree is a committed trip: gathering abandons it itself
    /// after seconds without approach progress, so the slower stall
    /// watchdog must not cancel trips that legitimately take minutes.
    pub fn gathering_committed(&self) -> bool {
        self.tree.is_some()
    }

    /// A brain-owned gather_wood choice is running, or its trip is still
    /// committed. The trip owns movement: local death-nest and work-site
    /// relocations must not redirect it. The trip flag survives the tick in
    /// which a decision is being applied, so both are checked.
    pub fn wood_trip_active(&self) -> bool {
        let choice = self.active_decision.as_ref().map(|active| active.choice.as_str());
        choice == Some("gather_wood")
            || (self.wood_trip.is_some()
                && !matches!(
                    choice,
                    Some("hunt_animals" | "forage_food" | "go_home" | "rest" | "flee" | "explore")
                ))
    }

    pub fn shelter_work(&self) -> bool {
        self.status.to_ascii_lowercase().contains("shelter")
    }

    pub fn sheltered(&self) -> bool {
        self.in_closed_refuge || self.status.starts_with("Sheltered behind a closed door")
    }

    pub fn avoid_danger(&mut self, danger: &[([f32; 3], u32)], now: Duration) {
        // A learned exit stops being trusted when a recent death lands
        // beside it; the next successful escape records a new one.
        if let Some((_, exit)) = self.safe_exit {
            if danger.iter().any(|(p, _)| {
                (p[0] - exit[0]).hypot(p[2] - exit[2]) < 8. && (p[1] - exit[1]).abs() < 8.
            }) {
                self.safe_exit = None;
            }
        }
        let gathering = self
            .active_decision
            .as_ref()
            .is_some_and(|active| active.choice == "gather_wood");
        if let Some(tree) = self.tree.filter(|_| !gathering) {
            if danger.iter().any(|(p, _)| {
                (p[0] - tree[0] as f32).hypot(p[2] - tree[2] as f32) < 8.
                    && (p[1] - tree[1] as f32).abs() < 8.
            }) {
                self.rejected.push((tree, now + Duration::from_secs(120)));
                self.tree = None;
                self.goal = None;
                self.mine = None;
                self.next_search = now + Duration::from_secs(20);
                self.note("Leaving a gathering site near a recent death");
            }
        }
        // Two recent deaths in one small area are already a nest, not
        // bad luck: respawns land back inside the same swarm, so mark its
        // centre on the second death and let the update loop relocate out.
        let mut nest: Option<[f32; 3]> = None;
        let mut nest_deaths = 1_u32;
        for (center, _) in danger {
            let mut deaths = 0_u32;
            let mut weighted = [0_f32; 3];
            for (position, count) in danger {
                if (position[0] - center[0]).hypot(position[2] - center[2]) < 28.
                    && (position[1] - center[1]).abs() < 12.
                {
                    deaths += count;
                    for axis in 0..3 {
                        weighted[axis] += position[axis] * (*count as f32);
                    }
                }
            }
            if deaths > nest_deaths {
                nest_deaths = deaths;
                if deaths > 0 {
                    nest = Some(weighted.map(|value| value / deaths as f32));
                }
            }
        }
        // Stickiness: with two lethal areas on the map (the spawn
        // crater and a doorstep the bot kept dying on), the "biggest
        // cluster" title swapped every cycle and the objective flipped
        // between relocating and running home. A marked nest keeps
        // its title until its deaths age out or another cluster
        // clearly outgrows it.
        if nest.is_some() {
            if let Some(old) = self.death_nest {
                let old_deaths = danger
                    .iter()
                    .filter(|(position, _)| {
                        (position[0] - old[0]).hypot(position[2] - old[2]) < 28.
                            && (position[1] - old[1]).abs() < 12.
                    })
                    .map(|(_, count)| count)
                    .sum::<u32>();
                if old_deaths >= 4 && nest_deaths < old_deaths + 2 {
                    nest = Some(old);
                    nest_deaths = old_deaths;
                }
            }
        }
        if let Some(center) = nest {
            let moved = self
                .death_nest
                .is_none_or(|old| (old[0] - center[0]).hypot(old[2] - center[2]) > 4.);
            if moved {
                self.events.push(serde_json::json!({
                    "kind": "death_nest_detected",
                    "position": center,
                    "deaths": nest_deaths,
                }));
                // A genuinely new nest re-arms the breakout; the same
                // centre re-derived each cycle must not.
                self.death_nest_reached = false;
                self.death_nest_leaving = false;
                self.death_nest_goal = None;
            }
            self.death_nest = Some(center);
        } else {
            // The cluster aged out of the danger journal: the area is
            // no longer marked, so normal work may use it again.
            self.death_nest = None;
            self.death_nest_reached = false;
            self.death_nest_leaving = false;
            self.death_nest_goal = None;
        }
    }

    pub fn abandon_unproductive_site(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        now: Duration,
    ) {
        if self.wood_trip_active() {
            return;
        }
        self.reconsider_unfinished_refuge(stream, collisions, now);
        self.wood_site = None;
        if let Some(tree) = self.tree.take() {
            self.rejected.push((tree, now + Duration::from_secs(300)));
        }
        // Preserve the base; only discard the unsuccessful local approach.
        self.recovery.reconsider(now);
        if self.status.starts_with("Returning to") && self.status.contains("crafting table") {
            self.table = None;
            self.table_dimension = None;
        }
        self.goal = None;
        self.mine = None;
        self.use_block = None;
        self.next_search = now + Duration::from_secs(20);
        self.note("No material progress; leaving this work site for another route");
    }

    pub fn restore_site(&mut self, value: &Value) {
        self.restore_shelter(value);
    }
}
