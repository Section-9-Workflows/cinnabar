//! Trips that would keep the player from being in its bed at night.
use super::Gear;
use chunk_pipeline::WorldStream;
use serde_json::Value;

/// Choices that take the player away from the house.
fn is_trip(choice: &str) -> bool {
    matches!(
        choice,
        "gather_wood"
            | "hunt_animals"
            | "forage_food"
            | "explore"
            | "mine"
            | "collect_drops"
            | "work_on_monument"
    )
}

/// The position in a menu or state value.
pub(super) fn position(value: &Value) -> Option<[f32; 3]> {
    let cell = value.as_array()?;
    Some([
        cell.first()?.as_f64()? as f32,
        cell.get(1)?.as_f64()? as f32,
        cell.get(2)?.as_f64()? as f32,
    ])
}

impl Gear {
    /// Whether a running trip has to end so that the player is home by dusk.
    /// Never without a registered bed, nor when the menu may lack the way home.
    pub(super) fn trip_must_end(
        &self,
        stream: &WorldStream,
        choice: &str,
        feet: [f32; 3],
    ) -> bool {
        is_trip(choice)
            && self.home_adopted_now()
            && !self.home_by_dark(feet, feet)
            && (!self.at_home(feet)
                || self.dark
                    && (self.flee_refuge(stream, feet).is_some() || !self.home_trip_done(feet)))
            && !(choice == "collect_drops" && self.at_home(feet))
    }

    /// Takes trips off the menu that leave no time to be home by dusk. The menu
    /// stays as it is when it offers neither the way home nor the bed.
    pub(super) fn drop_late_trips(&self, menu: &mut Vec<Value>, feet: [f32; 3]) {
        let way_home = menu
            .iter()
            .any(|offer| matches!(offer["id"].as_str(), Some("go_home" | "sleep_in_bed")));
        if !way_home {
            return;
        }
        menu.retain(|offer| {
            let choice = offer["id"].as_str().unwrap_or_default();
            let goal = position(&offer["goal"]).unwrap_or(feet);
            !is_trip(choice)
                || self.home_by_dark(feet, goal)
                || (choice == "collect_drops" && self.at_home(goal))
        });
    }
}
