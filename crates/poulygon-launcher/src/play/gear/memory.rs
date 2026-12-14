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
        if let Some(tree) = self.tree {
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
    }

    pub fn abandon_unproductive_site(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        now: Duration,
    ) {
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
