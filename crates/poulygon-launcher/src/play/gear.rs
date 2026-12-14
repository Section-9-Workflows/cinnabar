//! Optional starter equipment through normal gathering, recipe and inventory actions.
mod camp;
pub(super) mod campaign;
mod crafting;
mod drive;
mod escape;
mod gather;
pub(super) mod health;
mod hotbar;
mod memory;
mod outfit;
use hotbar::{close, equip, select_tool, tool_tier};
mod salvage;
mod starter;
pub(super) mod strategy;
use strategy::Objective;
mod shelter;
pub(super) mod terrain;
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use std::time::Duration;

pub(super) const INTERACTION_DISTANCE: f32 = 3.4;

#[derive(Default)]
pub struct Gear {
    pub objective: Objective,
    pub campaign: campaign::CampaignPlan,
    pub jobs: strategy::Jobs,
    pub camp: camp::Camp,
    pub objective_reason: &'static str,
    salvage: salvage::Salvage,
    pub enabled: bool,
    pub health_recovery: bool,
    pub(super) health_fraction: Option<f32>,
    pub eating: bool,
    pub hunt_target: Option<u64>,
    food_animal: Option<u64>,
    food_target: Option<[i32; 3]>,
    food_search: Duration,
    pub status: String,
    shelter: Option<shelter::Shelter>,
    shelter_search: Duration,
    securing_refuge: bool,
    /// Latched refuge-return commitment: once the trip home starts it keeps
    /// priority until the bot is inside or the deadline passes, instead of
    /// dropping out whenever the distance or light gate flickers.
    refuge_return_until: Duration,
    pub(super) in_closed_refuge: bool,
    recovery: escape::Recovery,
    /// Emergency dig-in state: (started, floor elevation to reach,
    /// floor elevation where the hide began).
    hide: Option<(Duration, f32, f32)>,
    /// After a dig-in found no safe step, do not restart it at once:
    /// hundreds of start/end cycles stole ticks from the working
    /// staircase and filled the journal without digging anything.
    hide_retry_at: Duration,
    /// Stuck-pocket breakout memory: the cell it is trying to leave,
    /// the heading currently being attempted, headings that already
    /// failed from this cell, and when the current attempt began.
    pocket_cell: Option<[i32; 3]>,
    pocket_dir: Option<(i32, i32)>,
    pocket_tried: Vec<(i32, i32)>,
    pocket_attempt_at: Duration,
    /// Last tick a threat was present while hiding; the hide expires
    /// after a quiet interval so the bot climbs out instead of holding
    /// the shaft until something kills it there.
    hide_threat_at: Duration,
    /// Sideways floor cells tunnelled in this hide to bend the shaft
    /// out of a follower's line of sight; capped per hide.
    hide_bend_steps: u8,
    /// Cell the current bend step was issued from; leaving it counts
    /// the step, so repeated mining ticks do not burn the cap.
    hide_bend_from: Option<[i32; 3]>,
    /// Cell the bot vacated on its last hide step; once the shaft floor
    /// is reached, the seal plugs this corner behind the bot so nothing
    /// can chase it down the shaft.
    hide_last_cell: Option<[i32; 3]>,
    /// Corner cell chosen for the hide seal, retried until placed or
    /// abandoned so a blocked aim cannot stall the dig forever.
    hide_seal_target: Option<[i32; 3]>,
    hide_seal_tries: u8,
    hide_sealed: bool,
    /// Zero-movement tracker for the breakout tunnel: (feet, since).
    still: Option<([f32; 3], Duration)>,
    digging: bool,
    excavation_safe: bool,
    placing_table: bool,
    pub mine: Option<[i32; 3]>,
    pub mine_exact: bool,
    pub use_block: Option<([i32; 3], bool)>,
    pub goal: Option<[f32; 3]>,
    tree: Option<[i32; 3]>,
    /// Threat interruptions of the current tree trip; a guarded trunk is
    /// abandoned for another after repeated interruptions.
    tree_interruptions: u8,
    was_escaping: bool,
    /// Movement anchor for the committed tree trip: real travel during a
    /// detour counts as progress even when the direct distance is flat.
    tree_anchor: [f32; 3],
    tree_since: Duration,
    tree_swim_bounces: u8,
    was_in_water: bool,
    /// Swim mode holds through brief dry ticks: bobbing at a pond
    /// surface flipped in_water every tick, and each flip changed the
    /// objective and cleared the route, so the bot never swam out.
    water_until: Duration,
    wood_site: Option<(i32, [f32; 3])>,
    /// Surface ground this bot has actually reached by escaping the
    /// crater or a cave. Later escapes prefer this learned exit over
    /// an untested patch of rim, and deaths nearby invalidate it.
    safe_exit: Option<(i32, [f32; 3])>,
    rejected: Vec<([i32; 3], Duration)>,
    best_distance: f32,
    last_progress: Duration,
    table: Option<[i32; 3]>,
    table_dimension: Option<i32>,
    /// Consecutive failed workbench verifications; a flickering terrain
    /// read must not discard a table that the scan keeps confirming.
    table_misses: u8,
    table_use_attempts: u8,
    /// A freshly placed workbench keeps its candidacy this long while the
    /// server terrain update catches up; one stale read must not discard it.
    table_unverified_until: Duration,
    pickup: Option<([f32; 3], Duration)>,
    next_search: Duration,
    next_action: Duration,
    waiting_craft: Option<crafting::Craft>,
    craft_failure: Option<String>,
    pub events: Vec<serde_json::Value>,
    stock: [u32; 9],
}

pub(super) fn items(player: &PlayerState) -> impl Iterator<Item = (u8, &str, u32)> {
    let ledger = player.inventory.ledger();
    (0..protocol::PLAYER_INVENTORY_SLOTS).filter_map(move |slot| {
        let stack = ledger.backing_stack(slot)?;
        let entry = ledger.negotiated_item_entry(stack.network_id)?;
        Some((slot, entry.identifier.as_ref(), u32::from(stack.count)))
    })
}
fn count(player: &PlayerState, matches: impl Fn(&str) -> bool) -> u32 {
    items(player)
        .filter(|(_, id, _)| matches(id))
        .map(|(_, _, n)| n)
        .sum()
}
fn planks(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_planks")
}
fn log(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_log") && !id.contains("stripped")
}
pub(super) fn door(id: &str) -> bool {
    id.starts_with("minecraft:")
        && id.ends_with("_door")
        && !id.contains("iron")
        && !id.contains("copper")
}
fn sword(id: &str) -> bool {
    id.starts_with("minecraft:") && id.ends_with("_sword")
}

impl Gear {
    /// Whether the bot is currently holding in or tunnelling from a dug
    /// shaft. The survival assessor uses this to permit a desperate
    /// unarmed shove inside the shaft, where fleeing is not an option.
    pub(super) fn hidden(&self) -> bool {
        self.hide.is_some()
    }

    pub fn relocated(&mut self, player: &mut PlayerState) {
        let mut events = std::mem::take(&mut self.events);
        if self.waiting_craft.is_some() {
            events.push(serde_json::json!({"kind":"craft_interrupted","reason":"relocated or died; outcome unknown"}));
        }
        let mut shelter = self.shelter.take();
        if let Some(site) = &mut shelter {
            site.resume();
        }
        let table = self.table;
        let table_dimension = self.table_dimension;
        let mut salvage = std::mem::take(&mut self.salvage);
        salvage.reset_movement();
        let jobs = std::mem::take(&mut self.jobs);
        let camp = std::mem::take(&mut self.camp);
        *self = Self {
            jobs,
            camp,
            enabled: self.enabled,
            shelter,
            table,
            table_dimension,
            wood_site: self.wood_site,
            safe_exit: self.safe_exit,
            salvage,
            events,
            ..Default::default()
        };
        close(player);
    }

    pub fn toggle(&mut self, player: &mut PlayerState) {
        let events = std::mem::take(&mut self.events);
        let enabled = !self.enabled;
        let mut shelter = self.shelter.take();
        if let Some(site) = &mut shelter {
            site.resume();
        }
        let table = self.table;
        let table_dimension = self.table_dimension;
        let mut salvage = std::mem::take(&mut self.salvage);
        salvage.reset_movement();
        let jobs = std::mem::take(&mut self.jobs);
        let camp = std::mem::take(&mut self.camp);
        *self = Self {
            jobs,
            camp,
            enabled,
            shelter,
            table,
            table_dimension,
            wood_site: self.wood_site,
            safe_exit: self.safe_exit,
            salvage,
            events,
            ..Default::default()
        };
        if !enabled {
            close(player);
        }
        self.note(if enabled {
            "Gathering starter equipment"
        } else {
            "Equipment routine stopped"
        });
    }
    fn note(&mut self, message: &str) {
        if let Some(job) = &mut self.jobs.active {
            job.next_action = message.into();
            job.destination = self.goal;
        }
        if self.status != message {
            self.status = message.into();
            tracing::info!(status = message, "Equipment routine");
        }
    }
    fn stop(&mut self, player: &mut PlayerState, message: &str) {
        self.craft_failure = Some(message.into());
        self.goal = None;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        close(player);
        self.note(message);
    }
    pub fn update(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        in_water: bool,
        alive: bool,
        escaping: bool,
        excavation_safe: bool,
        retreat_goal: Option<[f32; 3]>,
        fighting: bool,
        route_blocked: bool,
        prefer_refuge: bool,
    ) {
        self.excavation_safe = excavation_safe;
        let travelling_to_work = self.goal.is_some() && !self.digging;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.placing_table = false;
        self.eating = false;
        self.hunt_target = None;
        self.goal = None;
        self.securing_refuge = false;
        self.in_closed_refuge = self
            .shelter
            .as_ref()
            .is_some_and(|s| s.closed_door(stream, collisions) && s.contains(feet));
        if !self.enabled {
            self.pursue(Objective::Manual, "Automatic equipment work is disabled");
            return;
        }
        if !alive {
            self.pursue(Objective::Respawn, "Waiting for server-confirmed recovery");
            self.tree = None;
            self.waiting_craft = None;
            self.note("Waiting for respawn before gathering");
            return;
        }
        // While hidden in a dug shaft or burrow, brief water contacts in
        // the tunnel must not hijack the tick: the old swim branch flipped
        // the objective every two seconds, cleared the route each time,
        // and left the bot waddling through puddles instead of digging.
        // The stuck-pocket and bend machinery still mine their way out of
        // a flooded cell, so the surface swim path is only for open water.
        if in_water && self.hide.is_none() {
            self.water_until = now + Duration::from_secs(2);
            if !self.was_in_water && self.tree.is_some() {
                self.tree_swim_bounces = self.tree_swim_bounces.saturating_add(1);
            }
            self.was_in_water = true;
            self.last_progress = now;
            self.recovery.note_water(feet);
            close(player);
            if self.break_out_of_water(stream, collisions, player, feet, now) {
                return;
            }
        }
        if self.hide.is_none() && (in_water || now < self.water_until) {
            close(player);
            self.pursue(Objective::Escape, "Reach dry ground before work");
            self.note("Swimming to shore before gathering");
            return;
        }
        self.was_in_water = false;
        let escaping_edge = escaping && !self.was_escaping;
        self.was_escaping = escaping;
        self.recovery.check_swim_escape(feet, now);
        if fighting {
            self.pursue(Objective::Defend, "An immediate attacker interrupts work");
            close(player);
            self.last_progress = now;
            self.note("Fighting before gathering");
            return;
        }
        // Reconcile completed crafts before a higher-priority job can keep bypassing them.
        let settling_craft = self.settle_craft(player, stream.local_player_runtime_id(), now);
        self.release_cramped_legacy_refuge(feet, now);
        let armed = count(player, sword) > 0;
        let can_heal = count(player, health::safe_food) > 0
            || player
                .facts
                .hunger()
                .is_some_and(|h| u32::from(h.current()) * 10 >= u32::from(h.maximum()).max(1) * 9);
        let rest_to_heal = self.health_recovery && can_heal;
        let has_wood = count(player, log) > 0
            || count(player, planks) > 0
            || count(player, |id| id == "minecraft:crafting_table") > 0;
        // Finish a close-by tree or ready weapon craft at dusk, but do not
        // cancel night shelter sprints for a far-away tree while unarmed.
        let near_tree = self.tree.is_some_and(|t| {
            (t[0] as f32 + 0.5 - feet[0]).hypot(t[2] as f32 + 0.5 - feet[2]) <= 12.0
        });
        let finishing_starter_wood = !escaping
            && !armed
            && (self.ready_to_craft_weapon(player)
                || player.inventory.ledger().window_kind()
                    == Some(protocol::WindowKind::Workbench)
                || near_tree);
        let unarmed_refuge_reachable = self.shelter.as_ref().is_some_and(|site| {
            let center = site.center();
            let max_dist = if has_wood { 48.0 } else { 20.0 };
            (feet[0] - center[0]).hypot(feet[2] - center[2]) <= max_dist
                && (feet[1] - center[1]).abs() <= 10.0
        });
        let night_shelter_sprint = !escaping
            && !armed
            && !finishing_starter_wood
            && prefer_refuge
            && unarmed_refuge_reachable;
        if (escaping || rest_to_heal || night_shelter_sprint)
            && (self.sheltered() || (!route_blocked && !self.recovery.leaving_site()))
            && (if night_shelter_sprint {
                true
            } else if escaping || !armed {
                self.refuge_immediate(feet)
            } else {
                self.refuge_near(feet)
            })
            && self.can_secure_refuge(stream, collisions, player)
        {
            // A pocketed bot "moving into shelter" for minutes is walking
            // nowhere; the breakout tunnel must preempt this branch too.
            if self.dig_in(stream, collisions, player, feet, now, escaping, false, escaping) {
                return;
            }
            if self.sheltered() && self.nourish(stream, player, now, false) {
                return;
            }
            self.pursue(
                Objective::SecureShelter,
                "Close the available refuge before further exposure",
            );
            self.securing_refuge = true;
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        // Allow eating carried food even while escaping threats so health regeneration & sprint stay online.
        if self.nourish(stream, player, now, escaping) {
            return;
        }
        // A nearby refuge is useful progress even when open ground is unreachable.
        if !escaping
            && !self.recovering()
            && count(player, sword) > 0
            && count(player, |id| id.ends_with("_pickaxe")) > 0
            && count(player, door) > 0
            && !self.refuge_ready(stream, collisions)
            && self.waiting_craft.is_none()
            && player.inventory.ledger().pending_request_count() == 0
        {
            self.pursue(
                Objective::SecureShelter,
                "Build a local refuge with the available supplies",
            );
            self.build_shelter(stream, collisions, player, feet, now);
            if self.shelter.is_some() {
                return;
            }
        }
        // Finish a committed exit before reconsidering the previous refuge;
        // only return to a closed refuge during darkness, storms or health recovery,
        // and never interrupt work already running safely inside the closed refuge.
        if self.in_closed_refuge || (!prefer_refuge && !rest_to_heal) {
            self.refuge_return_until = Duration::ZERO;
        }
        let returning_refuge = now < self.refuge_return_until;
        if !escaping
            && !finishing_starter_wood
            && !self.recovery.leaving_site()
            && self.refuge_ready(stream, collisions)
            && (prefer_refuge || rest_to_heal || returning_refuge)
            && (if returning_refuge {
                true
            } else if armed {
                self.refuge_near(feet) || count(player, |id| id.ends_with("_pickaxe")) > 0
            } else {
                unarmed_refuge_reachable
            })
            && !self.in_closed_refuge
        {
            self.refuge_return_until = now + Duration::from_secs(240);
            self.pursue(
                Objective::SecureShelter,
                "Return to the prepared refuge before further work",
            );
            self.securing_refuge = true;
            // The refuge centre is the fixed destination with or without a
            // pickaxe: recovery walks there, and only digs soft ground if
            // the walking route is truly blocked.
            let fixed_dest = self.entry_destination(stream, collisions, feet);
            let below_entrance = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.below_entrance(feet));
            if (route_blocked || below_entrance || self.recovering())
                && self.recover_ground(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked || below_entrance,
                    true,
                    None,
                    fixed_dest,
                    None,
                )
            {
                return;
            }
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        // Remembered-home return: a restored shelter may be too far
        // away for its terrain to be loaded, so the verified-refuge
        // branch above cannot see it. At dusk, in a storm, or at low
        // health, travel toward the remembered centre anyway and let
        // the shelter logic take over as its ground loads. Healthy
        // daylight expeditions are not recalled.
        let remembered_home = self.shelter.as_ref().and_then(|site| {
            let center = site.center();
            let distance = (feet[0] - center[0]).hypot(feet[2] - center[2]);
            (site.dimension == stream.current_dimension()
                && distance > 16.
                && distance <= 96.
                && (feet[1] - center[1]).abs() <= 20.)
                .then_some(center)
        });
        // An unarmed bot recalled across the forest in a storm died
        // twice on the walk home: past a short hop it must arm itself
        // or dig in first, not run home bare-handed.
        let unarmed_recall_ok = armed
            || self.health_fraction.is_some_and(|h| h <= 0.2)
            || remembered_home.is_some_and(|c| {
                (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 8.
            });
        let go_home = remembered_home.is_some()
            && !escaping
            && !finishing_starter_wood
            && !self.in_closed_refuge
            && unarmed_recall_ok
            && ((prefer_refuge
                && (!armed
                    || remembered_home.is_some_and(|c| {
                        (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 32.
                    })))
                || self.health_recovery
                || self.health_fraction.is_some_and(|h| h <= 0.35)
                // While home is unfinished, a long daylight expedition
                // with the whole tool kit is how the last two lives
                // ended: recall past a leash instead of ranging on.
                || (armed
                    && self.camp.rooms < 3
                    && remembered_home.is_some_and(|c| {
                        (feet[0] - c[0]).hypot(feet[2] - c[2]) > 64.
                    })));
        if go_home {
            self.refuge_return_until = now + Duration::from_secs(240);
            self.pursue(
                Objective::SecureShelter,
                "Return to the remembered refuge before further work",
            );
            self.securing_refuge = true;
            let below_entrance = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.below_entrance(feet));
            if (route_blocked || below_entrance || self.recovering())
                && self.recover_ground(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked || below_entrance,
                    true,
                    None,
                    self.entry_destination(stream, collisions, feet),
                    None,
                )
            {
                return;
            }
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        let travelling = travelling_to_work
            || self.tree.is_some()
            || escaping
            || self.status.starts_with("Looking for clear ground")
            || self.status.starts_with("Exploring");
        // Committed work goal for recovery steering: the selected tree, or
        // the remembered confirmed wood area when no tree is selected yet
        // (for example right after respawning in the spawn crater).
        let work_goal = self
            .tree
            .map(|t| [t[0] as f32 + 0.5, t[1] as f32 + 0.5, t[2] as f32 + 0.5])
            .or_else(|| {
                self.wood_site
                    .filter(|(dimension, _)| *dimension == stream.current_dimension())
                    .map(|(_, site)| site)
            });
        // Run-home outranks terrain recovery: while fleeing with a securable
        // refuge in range, recovery kept digging escape passages in bow
        // range for minutes because this check sat behind it.
        if escaping
            && self.run_home_under_fire(stream, collisions, player, feet, now, route_blocked)
        {
            return;
        }
        // Night with no sword and no refuge: waiting underground beats
        // walking to a tree in the dark, which is where most deaths in
        // the journal happen. Threatened counts as active all night so
        // the hide holds until dawn instead of ending on a quiet timer.
        // Armed but far from any refuge, darkness is still lethal on
        // the long forest routes: wait it out underground instead of
        // walking home through the mob spawn.
        let far_from_refuge = self.shelter.as_ref().is_none_or(|site| {
            let center = site.center();
            (feet[0] - center[0]).hypot(feet[2] - center[2]) > 32.
        });
        let night_exposed = prefer_refuge
            && !finishing_starter_wood
            && (!armed || far_from_refuge);
        if self.dig_in(
            stream,
            collisions,
            player,
            feet,
            now,
            escaping || night_exposed,
            night_exposed,
            escaping,
        ) {
            return;
        }
        // On open surface, a tree trip belongs to the walking navigator:
        // its chained partial routes detour around gullies and descend
        // ridges given time. Terrain recovery kept interrupting those trips
        // every few seconds and bouncing between plateau edge points, so it
        // may only preempt surface travel when no such tree is committed
        // (crater, cave and cliff traps still dig as before). The elevation
        // window covers ridge-to-valley selections, which tree search
        // deliberately allows from high ground.
        let surface_tree_trip = self
            .tree
            .is_some_and(|t| (t[1] as f32 - feet[1]).abs() <= 14.);
        if !surface_tree_trip
            && self.waiting_craft.is_none()
            && player.inventory.ledger().pending_request_count() == 0
            && player.inventory.ledger().window_kind().is_none()
            && self.recover_ground(
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                travelling,
                retreat_goal,
                None,
                work_goal,
            )
        {
            self.pursue(Objective::Escape, "The work route needs a terrain exit");
            close(player);
            return;
        }
        if escaping {
            // A mob camped beside the chosen trunk turns the trip into a
            // flee-return loop that never harvests. After two interrupted
            // approaches, reject that trunk and let the scan pick another.
            if escaping_edge && self.tree.is_some() {
                self.tree_interruptions = self.tree_interruptions.saturating_add(1);
                if self.tree_interruptions >= 2 {
                    if let Some(tree) = self.tree.take() {
                        tracing::info!(
                            ?tree,
                            "Gathering abandoned a threat-guarded tree after repeated interruptions"
                        );
                        self.rejected.push((tree, now + Duration::from_secs(180)));
                    }
                    self.tree_interruptions = 0;
                }
            }
            if self.dig_in(stream, collisions, player, feet, now, true, false, true) {
                return;
            }
            if self.run_home_under_fire(stream, collisions, player, feet, now, route_blocked) {
                return;
            }
            self.pursue(
                Objective::Escape,
                "Threat avoidance takes priority over supplies",
            );
            if let Some(site) = &mut self.shelter {
                site.resume();
            }
            self.last_progress = now;
            // Fleeing is a pause in the tree trip, not a failure of it:
            // refresh the trip timers so the approach window restarts
            // when the threat passes instead of expiring mid-flee.
            if self.tree.is_some() {
                self.tree_anchor = feet;
                self.tree_since = now;
            }
            close(player);
            self.note("Evading hostiles before gathering");
            return;
        }
        if player.inventory.ledger().pending_request_count() != 0 {
            self.note("Waiting for server inventory confirmation");
            return;
        }
        if settling_craft {
            return;
        }
        if !self.jobs.recovering_losses() && self.recover_supplies(stream, player, feet, now) {
            return;
        }
        let hold_for_craft = player.inventory.ledger().window_kind()
            == Some(protocol::WindowKind::Workbench)
            || self.ready_to_craft_weapon(player);
        if (!hold_for_craft || crafting::acutely_starving(player))
            && self.forage(stream, collisions, player, feet, now, false)
        {
            return;
        }
        if let Some(message) = self.craft_failure.clone() {
            if now >= self.next_action {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
                if player.inventory.ledger().screen_accepts_gestures()
                    && !player.inventory.ledger().resync_required()
                {
                    self.craft_failure = None;
                    self.note("Inventory recovered; selecting a craftable recipe again");
                    return;
                }
            }
            self.note(&format!("Exploring; equipment paused: {message}"));
            return;
        }
        if self
            .shelter
            .as_ref()
            .is_some_and(|s| s.dimension != stream.current_dimension())
        {
            self.shelter = None;
            self.table = None;
        }
        if self
            .table_dimension
            .is_some_and(|d| d != stream.current_dimension())
        {
            self.table = None;
            self.table_dimension = None;
        }
        if let Some(table) = self.table {
            if let Some(id) = terrain::identifier(stream, collisions, table) {
                if id != "minecraft:crafting_table"
                    && now >= self.next_action
                    && now >= self.table_unverified_until
                {
                    self.table = None;
                }
            }
        }
        self.local_table(stream, collisions, feet, now);
        let stock = [
            count(player, log),
            count(player, planks),
            count(player, |id| id == "minecraft:stick"),
            count(player, sword),
            count(player, |id| id.ends_with("_axe")),
            count(player, |id| id.ends_with("_shovel")),
            count(player, |id| id.ends_with("_pickaxe")),
            count(player, door),
            count(player, health::safe_food),
        ];
        if self.stock != stock {
            self.stock = stock;
            tracing::info!(
                logs = stock[0],
                planks = stock[1],
                sticks = stock[2],
                swords = stock[3],
                axes = stock[4],
                shovels = stock[5],
                picks = stock[6],
                doors = stock[7],
                food = stock[8],
                "Confirmed survival supplies"
            );
        }
        let backpack_tool = [
            items(player)
                .filter(|(_, id, _)| sword(id))
                .max_by_key(|(_, id, _)| tool_tier(id))
                .map(|(slot, _, _)| slot),
            items(player)
                .filter(|(_, id, _)| id.ends_with("_pickaxe"))
                .max_by_key(|(_, id, _)| tool_tier(id))
                .map(|(slot, _, _)| slot),
        ]
        .into_iter()
        .flatten()
        .find(|&slot| slot >= protocol::HOTBAR_SLOT_COUNT);
        if let Some(slot) = backpack_tool {
            equip(player, slot, stream.local_player_runtime_id());
            self.note("Keeping primary weapon and tools ready in the hotbar");
            return;
        }
        if self.equip_outfit(stream, player, now) {
            return;
        }
        let refuge = self.refuge_near(feet) && self.refuge_ready(stream, collisions);
        if refuge && (prefer_refuge || rest_to_heal) {
            if self.in_closed_refuge
                && !rest_to_heal
                && self.excavate_interior_while_sheltered(stream, collisions, player, now)
            {
                return;
            }
            // Travelling to the refuge is the same commitment as the
            // SecureShelter branch above; only resting inside it is Rest.
            // Splitting the trip across both objectives made the recorded
            // job flip between them whenever `refuge_near` toggled.
            if self.in_closed_refuge {
                self.pursue(
                    Objective::Rest,
                    "Use the existing refuge during darkness, storms or recovery",
                );
            } else {
                self.pursue(
                    Objective::SecureShelter,
                    "Use the existing refuge during darkness, storms or recovery",
                );
            }
            // Same perched-mouth problem as the run-home: shelter building
            // only walks, so a blocked route below the entrance needs the
            // fixed-destination dig up to the refuge centre.
            let fixed_dest = self.entry_destination(stream, collisions, feet);
            let below_entrance = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.below_entrance(feet));
            if (route_blocked || below_entrance || self.recovering())
                && self.recover_ground(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked || below_entrance,
                    true,
                    None,
                    fixed_dest,
                    None,
                )
            {
                return;
            }
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        let has_pickaxe = count(player, |id| id.ends_with("_pickaxe")) > 0;
        if refuge && has_pickaxe && self.camp_work(stream, collisions, player, feet, now) {
            return;
        }
        if refuge
            && ((armed && has_pickaxe)
                || (count(player, health::safe_food) == 0 && self.health_recovery))
            && self.forage(stream, collisions, player, feet, now, true)
        {
            return;
        }
        if !refuge && self.refuge_near(feet) && self.can_secure_refuge(stream, collisions, player) {
            self.pursue(
                Objective::SecureShelter,
                "Close the prepared refuge with the available door",
            );
            close(player);
            self.build_shelter(stream, collisions, player, feet, now);
            return;
        }
        if !refuge && self.gather_starter(stream, collisions, player, feet, now) {
            return;
        }
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let wanted = if count(player, sword) == 0 {
            self.pursue(
                Objective::EquipWeapon,
                "Keep a weapon before extending the camp",
            );
            if iron >= 2 {
                "minecraft:iron_sword"
            } else if cobble >= 2 {
                "minecraft:stone_sword"
            } else {
                "minecraft:wooden_sword"
            }
        } else if count(player, |id| id.ends_with("_pickaxe")) == 0 {
            self.pursue(
                Objective::ImproveTools,
                "Prepare a pickaxe before stone excavation",
            );
            if iron >= 3 {
                "minecraft:iron_pickaxe"
            } else if cobble >= 3 {
                "minecraft:stone_pickaxe"
            } else {
                "minecraft:wooden_pickaxe"
            }
        } else if count(player, door) == 0
            && !self
                .shelter
                .as_ref()
                .is_some_and(|s| s.has_door(stream, collisions))
        {
            self.pursue(Objective::SecureShelter, "A reusable refuge needs a door");
            "door"
        } else if (refuge
            || self.table.is_some()
            || count(player, |id| id == "minecraft:crafting_table") > 0)
            && self.next_outfit_craft(player).is_some()
        {
            self.outfit_objective();
            self.next_outfit_craft(player).unwrap()
        } else if refuge && count(player, |id| id.ends_with("_axe")) == 0 {
            self.pursue(
                Objective::ImproveTools,
                "Food and shelter are available; reduce gathering time",
            );
            if cobble >= 3 {
                "minecraft:stone_axe"
            } else {
                "minecraft:wooden_axe"
            }
        } else if refuge && count(player, |id| id.ends_with("_shovel")) == 0 {
            self.pursue(Objective::ImproveTools, "Keep a tool for soil excavation");
            if cobble >= 1 {
                "minecraft:stone_shovel"
            } else {
                "minecraft:wooden_shovel"
            }
        } else {
            if refuge {
                // Same trip as above: SecureShelter until inside, then Rest.
                if self.in_closed_refuge {
                    self.pursue(
                        Objective::Rest,
                        "Starter supplies are ready; return to the refuge",
                    );
                } else {
                    self.pursue(
                        Objective::SecureShelter,
                        "Starter supplies are ready; return to the refuge",
                    );
                }
            } else {
                self.pursue(
                    Objective::SecureShelter,
                    "Finish a refuge before making extra tools",
                );
            }
            if now >= self.next_action {
                close(player);
                self.build_shelter(stream, collisions, player, feet, now);
            }
            return;
        };
        let workbench_ready = self.table.is_some()
            && player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench)
            && player.inventory.ledger().screen_accepts_gestures();
        if now < self.next_action && !workbench_ready {
            if let Some(table) = self.table {
                self.goal = Some(table.map(|v| v as f32 + 0.5));
            }
            return;
        }
        let logs = count(player, log);
        // A door recipe needs six matching planks; mixed stacks cannot satisfy it.
        let boards = if wanted == "door" {
            items(player)
                .filter(|(_, id, _)| planks(id))
                .map(|(_, id, _)| count(player, |other| other == id))
                .max()
                .unwrap_or(0)
        } else {
            count(player, planks)
        };
        let sticks = count(player, |id| id == "minecraft:stick");
        let tables = count(player, |id| id == "minecraft:crafting_table");
        // Recipe settlement consumes the supplies reserved by the starter stage.
        let need_sticks = if wanted == "door" || outfit::is_wearable(wanted) {
            0
        } else if wanted.ends_with("_sword") {
            1
        } else {
            2
        };
        let table_boards = if tables == 0 && self.table.is_none() {
            4
        } else {
            0
        };
        let stick_boards = if sticks < need_sticks { 2 } else { 0 };
        let head_boards = if wanted == "door" || wanted == "minecraft:shield" {
            6
        } else if wanted == "minecraft:wooden_sword" {
            2
        } else if wanted.starts_with("minecraft:wooden_") {
            3
        } else {
            0
        };
        let need_boards = head_boards + stick_boards + table_boards;
        // Swords are three rows tall, so they never fit the personal 2x2
        // grid: a personal-grid attempt waits forever for a recipe the
        // book cannot offer there. That wait cost a full harvest at the
        // refuge door. Fall through to the workbench path below, which
        // crafts and places a table first.
        if logs == 0 && boards < need_boards {
            close(player);
            select_tool(player, "_axe");
            self.gather(stream, collisions, feet, now);
            return;
        }
        if boards < need_boards || sticks < need_sticks || (tables == 0 && self.table.is_none()) {
            player
                .inventory
                .ledger_mut()
                .request_personal_open(stream.local_player_runtime_id());
            if !player.inventory.ledger().screen_accepts_gestures() {
                self.note("Opening personal crafting grid");
                return;
            }
            let wanted = if boards < need_boards {
                "planks"
            } else if sticks < need_sticks {
                "minecraft:stick"
            } else {
                "minecraft:crafting_table"
            };
            self.craft(player, wanted, now);
            return;
        }
        if let Some(table) = self.table {
            player.inventory.ledger_mut().request_personal_close();
            if terrain::identifier(stream, collisions, table).is_none() {
                self.goal = Some(table.map(|v| v as f32 + 0.5));
                self.note("Returning to the remembered crafting table to check its state");
                return;
            }
            if terrain::identifier(stream, collisions, table) != Some("minecraft:crafting_table") {
                self.table = None;
                return;
            }
            if player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench) {
                self.table_use_attempts = 0;
                if player.inventory.ledger().screen_accepts_gestures() {
                    self.craft(player, wanted, now);
                } else {
                    self.note("Waiting for crafting-table contents");
                }
                return;
            }
            if self.table_use_attempts >= 10 {
                tracing::warn!(
                    ?table,
                    attempts = self.table_use_attempts,
                    "Crafting table failed to open; abandoning and relocating"
                );
                self.rejected.push((table, now + Duration::from_secs(300)));
                self.table = None;
                self.table_dimension = None;
                self.table_use_attempts = 0;
                return;
            }
            self.goal = Some(table.map(|v| v as f32 + 0.5));
            self.use_block = Some((table, false));
            self.note(&format!("Returning to crafting table for {wanted}"));
            return;
        }
        let slot = items(player)
            .find(|(_, id, _)| *id == "minecraft:crafting_table")
            .map(|(slot, _, _)| slot);
        let Some(slot) = slot else {
            return;
        };
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.next_action = now + Duration::from_millis(200);
            self.note("Moving crafting table into the hotbar");
            return;
        }
        if let Some((ground, destination)) = terrain::placement(stream, collisions, feet) {
            if terrain::identifier(stream, collisions, destination)
                == Some("minecraft:crafting_table")
            {
                self.table = Some(destination);
                self.table_dimension = Some(stream.current_dimension());
                return;
            }
            self.use_block = Some((ground, true));
            self.placing_table = true;
            self.note("Placing crafting table on nearby clear ground");
        } else {
            self.note("Looking for clear ground for the crafting table");
        }
    }
}

impl Gear {
    pub fn feedback(&self, navigation: &str, progress: Option<u8>) -> String {
        if let Some(percent) = progress {
            return format!(
                "Breaking block: {}% (awaiting server removal)",
                (percent / 10) * 10
            );
        }
        if self.mine.is_some() {
            return if self.digging {
                "Attempting to break block; no mining progress yet".into()
            } else {
                format!(
                    "{} | {}",
                    self.status,
                    navigation.split(" | ").next().unwrap_or(navigation)
                )
            };
        }
        self.status.clone()
    }
}
