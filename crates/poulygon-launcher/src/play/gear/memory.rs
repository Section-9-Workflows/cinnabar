use super::Gear;
use serde_json::Value;
use std::time::Duration;

impl Gear {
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
