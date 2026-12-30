//! Trips that would keep the player from being in its bed at night.
use super::Gear;
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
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

fn position(value: &Value) -> Option<[f32; 3]> {
    let cell = value.as_array()?;
    Some([
        cell.first()?.as_f64()? as f32,
        cell.get(1)?.as_f64()? as f32,
        cell.get(2)?.as_f64()? as f32,
    ])
}

/// Whether a choice id and `params.kind` mean the return trip for our own death drops.
fn is_recover_drops(choice: &str, kind: Option<&str>) -> bool {
    matches!(choice, "collect_drops" | "hunt_animals")
        && kind == Some("recover_drops")
}

impl Gear {
    /// A workbench outside the room requires a trip even on home grounds.
    /// Inventory crafting has no destination and can run behind a closed door.
    fn outside_workbench(&self, choice: &str, goal: Option<[f32; 3]>) -> bool {
        choice == "craft" && goal.is_some_and(|target| {
            self.shelter.as_ref().is_some_and(|site| !site.contains(target))
        })
    }

    /// Whether a running trip has to end so that the player is home by dusk.
    /// Never without a registered bed or habitable shelter, nor when the menu
    /// may lack the way home.
    pub(super) fn trip_must_end(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        active: &super::menu::ActiveDecision,
        feet: [f32; 3],
    ) -> bool {
        if self.shelter.is_none() {
            return false;
        }
        let choice = active.choice.as_str();
        if self.daylight_wool_target(
            &self.menu_state, choice, active.params.get("source").and_then(Value::as_str),
            active.params.get("goal").and_then(position),
        ) {
            return false;
        }
        // Storm starvation hunt, admitted by the menu at hunger 0.3 or
        // below with nothing edible carried: do not end it as a late trip.
        if self.menu_state.storm
            && choice == "hunt_animals"
            && self.menu_state.hunger.is_some_and(|h| h <= 0.3)
        {
            return false;
        }
        // Death drops despawn within about five minutes. Keep the return trip
        // running through dusk and night while those items still lie there;
        // player safety is not a gate on fetching our own gear.
        if is_recover_drops(
            choice,
            active.params.get("kind").and_then(Value::as_str),
        ) && self.lost_drops_open(stream.current_dimension())
        {
            return false;
        }
        if self.outside_workbench(choice, active.params.get("goal").and_then(position)) {
            return self.dark || !self.home_by_dark(feet, feet);
        }
        is_trip(choice)
            && !self.home_by_dark(feet, feet)
            && (!self.at_home(feet)
                || self.dark
                    && (self.flee_refuge(stream, collisions, feet).is_some()
                        || !self.home_trip_done(feet)))
            && !(choice == "collect_drops" && !self.dark && self.at_home(feet))
    }

    /// Takes trips off the menu that leave no time to be home by dusk. The menu
    /// stays as it is when it offers neither the way home nor the bed, unless
    /// the player is already on home grounds.
    pub(super) fn drop_late_trips(
        &self,
        menu: &mut Vec<Value>,
        feet: [f32; 3],
        state: &super::menu::MenuState,
        no_edible_carried: bool,
    ) {
        let way_home = menu
            .iter()
            .any(|offer| matches!(offer["id"].as_str(), Some("go_home" | "sleep_in_bed")))
            || (self.home_ready_for_return() && self.at_home(feet));
        if !way_home {
            return;
        }
        // A player with no food and almost no health cannot wait out the
        // curfew at home: without regeneration the hold is fatal. Keep food
        // trips offered so the brain can choose to get food; never force it.
        let starving = state.health.is_some_and(|h| h < 0.3)
            || state.hunger.is_some_and(|h| h < 0.35);
        menu.retain(|offer| {
            let choice = offer["id"].as_str().unwrap_or_default();
            let explicit_goal = position(&offer["goal"]);
            if self.daylight_wool_target(
                state, choice, offer["params"]["source"].as_str(), explicit_goal,
            ) {
                return true;
            }
            // Work stays within reach of our own home at all hours. By day
            // with no close hostile, material trips for wood or bed wool may
            // reach the nearest known source up to the wider material radius.
            let food_need = state.hunger.is_some_and(|h| h < 0.35)
                && no_edible_carried;
            let day_material = !self.dark
                && !state.threats.iter().any(|t| {
                    t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
                })
                && (choice == "gather_wood"
                    || (choice == "hunt_animals"
                        && offer["params"]["kind"] == "bed_wool")
                    || (food_need
                        && (choice == "forage_food"
                            || (choice == "hunt_animals"
                                && offer["params"]["kind"] != "bed_wool"))));
            if (is_trip(choice) || choice == "follow_route")
                && (if day_material {
                    self.outside_material_radius(feet, explicit_goal)
                } else {
                    self.outside_day_home_radius(feet, explicit_goal)
                } || explicit_goal.is_some_and(|goal| {
                    if day_material {
                        !self.within_material_radius(goal)
                    } else {
                        !self.within_day_home_radius(goal)
                    }
                }))
            {
                return false;
            }
            // A death-drop return trip is only offered while the drops remain,
            // and must survive dusk and night inside that short window.
            if is_recover_drops(choice, offer["params"]["kind"].as_str()) {
                return true;
            }
            // The clock allows trips before the overnight mobs have cleared.
            if self.after_dawn && self.in_closed_refuge && offer["params"]["kind"] == "bed_wool" {
                return false;
            }
            if starving
                && !self.dark
                && matches!(choice, "hunt_animals" | "forage_food" | "collect_drops")
            {
                return true;
            }
            // Storm starvation: a storm counts as dark for trips, so a
            // food hunt stayed off the menu through whole storms while
            // hunger fell. At this hunger, with nothing edible carried,
            // admit the food hunt the same way the daylight critical-food
            // exception admits it by day.
            if state.storm
                && choice == "hunt_animals"
                && no_edible_carried
                && state.hunger.is_some_and(|h| h <= 0.3)
            {
                return true;
            }
            let goal = explicit_goal.unwrap_or(feet);
            if self.outside_workbench(choice, explicit_goal) {
                return !self.dark && self.home_by_dark_with_margin(feet, goal, 24.)
                    && explicit_goal.is_none_or(|goal| self.within_day_home_radius(goal));
            }
            // Newly offered trips require a margin over the running-trip
            // cutoff so rough terrain or a step away from home does not trip
            // `too_late_in_day` right after the brain picks the choice.
            let extra_blocks = match (choice, explicit_goal) {
                ("explore", None) => 48.,
                _ => 24.,
            };
            !is_trip(choice)
                || self.home_by_dark_with_margin(feet, goal, extra_blocks)
                || (choice == "collect_drops" && !self.dark && self.at_home(feet) && self.at_home(goal))
        });
    }
}
