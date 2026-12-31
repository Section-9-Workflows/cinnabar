//! Optional starter equipment through normal gathering, recipe and inventory actions.
mod bed;
mod camp;
mod collect2;
pub(super) mod campaign;
mod continuity;
pub(in crate::play) mod contract_v3;
mod crafting;
mod curfew;
mod drive;
mod escape;
mod gather;
pub(super) mod health;
mod home;
mod hotbar;
mod hunt;
mod memory;
pub(super) mod menu;
mod outfit;
mod pathfind;
pub(super) mod picker_capture;
mod prey;
mod repair;
use hotbar::{close, equip, select_tool, tool_tier};
pub(super) mod survival;
mod salvage;
mod starter;
pub(super) mod strategy;
use strategy::Objective;
mod shelter;
mod teacher;
pub(super) mod terrain;
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use std::time::Duration;

pub(super) const INTERACTION_DISTANCE: f32 = 3.4;

/// One relocation hop, inside the walking navigator's local search radius.
/// A longer commitment plans forever and never advances out of a pocket.
const RELOCATION_LEG: f32 = 14.;

pub(super) const PIT_SWIM: &str = "Swimming out of a pit";

/// How long a bed click waits for the server's sleeping flag before refusing.
const SLEEP_CONFIRM_WINDOW: Duration = Duration::from_secs(10);
/// Spacing between bounded bed-entry attempts in one night.
const SLEEP_RETRY_CADENCE: Duration = Duration::from_secs(15);
/// One click plus at most three retries per night before the closed-door
/// shelter takes over.
const SLEEP_MAX_ATTEMPTS: u8 = 4;

/// Transient bed-sleep lifecycle. The server's local sleeping flag is the
/// authority; a click is only a request and never proves entry by itself.
#[derive(Default)]
struct SleepState {
    /// The flag as last seen from the local actor, so entry and wake are edges.
    confirmed: bool,
    /// Bed cell whose click awaits confirmation, from our own registered bed.
    pending_bed: Option<[i32; 3]>,
    /// When that click was sent.
    requested_at: Option<Duration>,
    /// Entry attempts already spent this night.
    attempts: u8,
    /// Earliest time for another attempt after a refusal.
    retry_at: Option<Duration>,
    /// Give the rest of this night to the closed-door shelter.
    fallback: bool,
    /// When entry was confirmed, so damage during sleep can be told from dawn.
    started_at: Option<Duration>,
    /// Latest wake transition `(at, reason)` so an active `sleep_in_bed` choice
    /// finishes cleanly after waking instead of clicking the bed again at dawn.
    last_woke: Option<(Duration, &'static str)>,
}

/// The action the client actually carried out for a brain decision, recorded
/// where the gear executes it (not where the request was received) so the
/// observation stream can report requested-versus-executed action generically.
#[derive(Clone, Debug)]
pub struct BrainExecution {
    pub action: String,
    pub params: serde_json::Value,
    pub at: Duration,
    pub answered_observation_seq: Option<u64>,
    pub decision_id: Option<String>,
    pub tick: Option<u64>,
}

/// State for a full-daylight unarmed-siege breakout through our own room 0
/// back or side wall, away from a camping doorway hostile.
#[derive(Clone, Debug)]
pub(in crate::play) struct DoorwayBreakout {
    pub pre_break: Option<[i32; 3]>,
    pub stand_inside: [i32; 3],
    pub wall_lo: [i32; 3],
    pub wall_hi: [i32; 3],
    pub exit_outside: [f32; 3],
    pub started_at: Duration,
    pub break_sent_at: Duration,
    pub last_logged_cell: Option<[i32; 3]>,
    pub resealing: bool,
}

/// One owner for the night and respawn "get safe" job: reach cover, seal,
/// wait until daylight, then walk home.
#[derive(Default)]
pub(in crate::play) struct GetSafeTask {
    pub active: bool,
    pub started_at: Duration,
    pub step: &'static str,
    pub logged_step: &'static str,
    pub progress_blocks: f32,
    pub blocked_reason: Option<String>,
    pub blocker_cell: Option<[i32; 3]>,
    pub no_seal_until: Duration,
    pub repath_at: Duration,
    pub leg_key: String,
    pub leg_log_at: Duration,
    pub leg_goal: Option<[f32; 3]>,
    pub leg_index: u32,
    pub leg_started_at: Duration,
    pub leg_progress_at: Duration,
    pub leg_progress_blocks: f32,
    pub leg_last_feet: Option<[f32; 3]>,
    pub last_feet: Option<[f32; 3]>,
}

#[derive(Default)]
pub struct Gear {
    survival: survival::Survival,
    /// A death this session, kept outside Survival because death resets it.
    /// A respawn restore reads it once, then clears it.
    pub(super) expedition_death_seen: bool,
    pub objective: Objective,
    pub campaign: campaign::CampaignPlan,
    continuity: continuity::Continuity,
    /// Saved campaign counters seeded at startup, held until the world scan catches up.
    pub(super) campaign_seed: Option<(usize, usize, usize, usize, usize)>,
    pub(super) campaign_seed_since: Option<Duration>,
    pub jobs: strategy::Jobs,
    pub camp: camp::Camp,
    pub objective_reason: &'static str,
    salvage: salvage::Salvage,
    pub enabled: bool,
    pub health_recovery: bool,
    pub(super) health_fraction: Option<f32>,
    /// Decision id of the last held hunt whose carve-out dispatch was logged.
    last_hunt_dispatch_logged: Option<String>,
    /// Reason of the last storage yield to a threat, for one log per cause.
    last_stores_yield_reason: Option<String>,
    /// Latched close-creeper state for the enter-home gate: set at 6
    /// blocks, cleared only past 8, so a creeper hovering at the
    /// boundary cannot flip the home goal every tick.
    creeper_close_latched: bool,
    /// Decision id of the last hunt whose day-radius hold was logged.
    last_radius_hold_logged: Option<String>,
    /// Latest attributed damage mirrored from movement's retaliation record,
    /// so a salvage return can skip when a player (not a mob) killed us.
    pub(in crate::play) last_damage: Option<(Option<String>, Duration)>,
    pub eating: bool,
    /// Spider-eye last resort: the pending request, the poison window after
    /// it was really consumed, and the one-off measurement schedule.
    last_resort_request: Option<(u8, u32, Duration)>,
    last_resort_poison_until: Option<Duration>,
    last_resort_ate_at: Option<Duration>,
    last_resort_followup_sent: bool,
    last_resort_hp: Option<f32>,
    last_resort_hunger: Option<u32>,
    pub wading_shallow: bool,
    wade_wet_since: Option<Duration>,
    wade_dry_since: Option<Duration>,
    wade_spent: bool,
    wade_airborne: Duration,
    last_on_ground: Option<Duration>,
    wade_last_tick: Option<Duration>,
    wade_used: Duration,
    pub retreat_has_route: Option<bool>,
    pub hunt_target: Option<u64>,
    food_animal: Option<u64>,
    hunt: hunt::HuntState,
    sightings: prey::Sightings,
    food_target: Option<[i32; 3]>,
    food_search: Duration,
    /// Natural ground a critically hungry, foodless player is travelling to.
    /// One owner holds the objective until reached, abandoned or exposed.
    food_relocation: Option<[f32; 3]>,
    /// Current short leg toward `food_relocation`, so the goal stays inside
    /// the navigator's search radius instead of an unreachable far point.
    food_relocation_leg: Option<[f32; 3]>,
    /// Horizontal distance to the leg when it was committed, so the stall
    /// watchdog can tell a walked leg from one the player never approached.
    food_leg_start: Option<f32>,
    /// True while a sighted hostile has put the committed leg on hold.
    food_relocation_suspended: bool,
    /// When that trip was committed, for its maximum hold deadline.
    food_relocation_at: Option<Duration>,
    /// Start of continuous exposed-hostile line of sight to the food trip.
    food_threat_since: Option<Duration>,
    pub status: String,
    shelter: Option<shelter::Shelter>,
    shelter_search: Duration,
    /// Avoid retrying the same blocked approach until the player moves or the world changes.
    home_blocked: Option<([f32; 3], Duration, bool)>,
    securing_refuge: bool,
    /// Latched refuge-return commitment: once the trip home starts it keeps
    /// priority until the bot is inside or the deadline passes, instead of
    /// dropping out whenever the distance or light gate flickers.
    refuge_return_until: Duration,
    rest_cooldown_until: Duration,
    pub(super) in_closed_refuge: bool,
    /// True once our current shelter has been verified habitable (adopted house
    /// or a self-built hillside dugout with intact shell and cleared room),
    /// preserved while its chunks are unloaded so return/curfew still work.
    pub(super) shelter_habitable: bool,
    recovery: escape::Recovery,
    /// Emergency dig-in state: (started, floor elevation to reach,
    /// floor elevation where the hide began).
    hide: Option<(Duration, f32, f32)>,
    /// Where this hide began and the cells it cut itself, so a flight far
    /// from the shaft ends the hide without counting older cuts.
    hide_start_pos: Option<[f32; 3]>,
    hide_cuts: Vec<[i32; 3]>,
    /// Whether the current hide ever reached its shaft floor. A hide
    /// that is still descending must not cancel as "climbed out" when
    /// the slope walks it two blocks up: on the crater rim that ended
    /// hides within seconds, over and over, at the swarm's feet.
    hide_at_floor: bool,
    /// After a dig-in found no safe step, do not restart it at once:
    /// hundreds of start/end cycles stole ticks from the working
    /// staircase and filled the journal without digging anything.
    hide_retry_at: Duration,
    /// Wall block being mined to get out of water. Kept until it breaks.
    water_cell: Option<[i32; 3]>,
    /// When a dig-in shaft went under water, and when it last was.
    hide_flooded: Option<(Duration, Duration)>,
    /// Night or a storm, as of the last update.
    dark: bool,
    /// Daylight is about to end; set by the world loop before `update`.
    pub dusk_near: bool,
    /// Night ended minutes ago; set like `dusk_near`.
    pub after_dawn: bool,
    /// Bed-sleep lifecycle, confirmed only from the local actor's flag.
    sleep: SleepState,
    /// Transient bed placement, spawn registration, and sleep-click state.
    bed_state: bed::BedState,
    /// Latest server-confirmed block placement `(cell, item_id)` for Contract v3 confirmation frames.
    pub(in crate::play) last_placed_block: Option<([i32; 3], &'static str)>,
    /// Latest craft `ItemStackResponse` acknowledgement `(request_id, output, status, accepted)`.
    pub(in crate::play) last_craft_ack: Option<(i32, String, String, bool)>,
    /// Latest server bed HUD/chat notice `(fifo_sequence, text)`.
    last_bed_notice: Option<(u64, String)>,
    /// Wake request consumed by the movement layer's network path.
    pub(in crate::play) wake_intent: bool,
    /// Undead burn in the open (daylight, no rain); set like `dusk_near`.
    pub undead_burn: bool,
    /// Spots where an activity was given up, and until when to avoid them.
    given_up: Vec<([f32; 3], Duration)>,
    tunnel_out: Option<escape::TunnelOut>,
    /// Committed walk off a floating built ledge to a verified landing.
    ledge_exit: Option<escape::LedgeExit>,
    /// Both ledge landings tried; stop offering this exit until we leave.
    ledge_exit_exhausted: Option<f32>,
    /// Confinement clock for the built-ledge exit: anchor feet position and
    /// when it was set. Pacing inside the box does not reset it.
    ledge_confined: Option<([f32; 3], Duration, [f32; 4])>,
    /// Last ledge refusal reported for this stay and its count, so a reason
    /// change gets one new event and no tick produces one.
    ledge_refusal: Option<(String, u8)>,
    /// Last full landing search, so the stay search runs at most once a second.
    ledge_search_at: Option<Duration>,
    /// Platform walk state: chosen cell, landing, remaining checked steps and start.
    ledge_walk: Option<escape::LedgeWalk>,
    ledge_wide_search_at: Option<Duration>,
    ledge_walk_skipped: Vec<([i32; 3], Duration)>,
    ledge_walks: u8,
    /// Bound on the sealed-cover food/healing hold: when progress stalled
    /// and the last observed health/hunger, so an unusable food cannot hold
    /// the player underground forever. Reset for each hide.
    hide_heal_hold_at: Option<Duration>,
    hide_heal_hold_progress: Option<(f32, u32)>,
    trail: escape::Trail,
    /// Trail restored from progress but held aside until cover is resumed in
    /// the same dimension and at the same shaft, so `Trail::record` cannot
    /// clear it while terrain loads.
    pending_trail: Option<(i32, Vec<[i32; 3]>)>,
    /// Unarmed in the dark with no refuge to run to, as of the last update.
    bare_night: bool,
    /// Soft ground being walked to for a night dig-in, and since when.
    night_spot: Option<([f32; 3], Duration)>,
    night_search: Duration,
    pub(in super::super) night_hold: Option<([i32; 3], Duration, Duration)>,
    night_hold_until: Option<Duration>,
    night_hold_step: Option<([f32; 3], Duration)>,
    pub finished_search: Option<crate::play::observer::navigation::FinishedSearch>,
    pub night_hold_blocked: bool,
    pub(in super::super) holding_now: bool,
    pub(in super::super) door_hands_off: bool,
    fixed_goal_ignored_until: Option<Duration>,
    door_close_since: Option<([i32; 3], Duration)>,
    door_close_wait: Vec<([i32; 3], Duration)>,
    /// Unarmed by day, away from the refuge: wood for a weapon comes first.
    wood_first: bool,
    /// Where daylight dig-ins ended quietly, and when.
    quiet_hides: Vec<([f32; 3], Duration)>,
    /// Stuck-pocket breakout memory: the cell it is trying to leave,
    /// the heading currently being attempted, headings that already
    /// failed from this cell, and when the current attempt began.
    pocket_cell: Option<[i32; 3]>,
    pocket_dir: Option<(i32, i32)>,
    pocket_tried: Vec<(i32, i32)>,
    pocket_attempt_at: Duration,
    boxed_in_sent: bool,
    pit_swim: Option<([i32; 3], Duration)>,
    /// Pit cell excluded from the swim bank search, and its expiry.
    pub pit_swim_exclude: Option<([i32; 3], Duration)>,
    pit_swim_wet: bool,
    pit_swim_dry_since: Option<Duration>,
    pit_swim_blocked: Vec<([i32; 3], Duration)>,
    /// Last tick a threat was present while hiding; the hide expires
    /// after a quiet interval so the bot climbs out instead of holding
    /// the shaft until something kills it there.
    hide_threat_at: Duration,
    /// Why the last dig-in start was refused, for the night-cover journal.
    dig_refusal: Option<&'static str>,
    /// Counts from the night soft-ground search, for the refusal journal.
    night_ground_fail: [u32; 6],
    night_refusal_at: Option<Duration>,
    night_refusal_key: Option<String>,
    /// When a surface hostile first started holding this hide closed, and
    /// whether that hold was announced. Resets for each new hide, so the
    /// daylight bound measures cumulative holding across the whole hide.
    hide_surface_hold_at: Option<Duration>,
    hide_surface_hold_sent: bool,
    surface_ignored_sent: std::cell::Cell<bool>,
    /// One daylight anchor per hide, shared by the surface hold and way-out
    /// wait so their 240 s budget cannot be spent twice.
    hide_daylight_anchor: Option<Duration>,
    pub(in crate::play) seconds_until_dusk: Option<f32>,
    /// Point away from the mob when the way-out budget is spent; used as the
    /// dig fallback's work goal until the player leaves the cell or re-hides.
    fallback_away: Option<[f32; 3]>,
    dig_out_active: bool,
    dig_out_started_at: Option<Duration>,
    dig_out_no_dest_since: Option<Duration>,
    dig_out_refusals: std::cell::RefCell<Vec<(String, [i32; 3], Option<String>)>>,
    dig_out_refused_sent: std::cell::Cell<bool>,
    surface_hold_identifier: Option<String>,
    surface_hold_mob_position: Option<[f32; 3]>,
    surface_hold_mob_id: Option<u64>,
    daylight_budget_expired: std::cell::Cell<bool>,
    trapped_cut_event_cell: Option<[i32; 3]>,
    dig_out_relocated_to: Option<[i32; 3]>,
    dig_out_relocated_at: Option<Duration>,
    dig_out_no_safe_step: bool,
    dig_out_timed_out_cells: Vec<[i32; 3]>,
    dig_out_found_logged: bool,
    dig_out_relocation_given_up: bool,
    dig_out_relocation_cell: Option<[i32; 3]>,
    dig_out_blocked_mobs: Vec<u64>,
    dig_out_relocated_none_sent: bool,
    /// Whether the daylight surface-hold bound released the current hide.
    hide_surface_bound_expired: bool,
    /// Active covered tunnel away from a mob at the exit, and whether one was
    /// used in this hide (the latter survives the tunnel ending).
    burrow_away: Option<escape::BurrowAway>,
    burrow_away_used: bool,
    /// A tunnel that ended while a threat was still near must not hand the
    /// player back to it at low health; keep the cover sealed instead.
    burrow_camped: bool,
    burrow_camped_sent: bool,
    /// The camped hold ends for good at the next dark, once per hide.
    burrow_camped_expired: bool,
    burrow_clear_since: Option<Duration>,
    /// One event per changed daylight hold-reason set, at most every 10 s.
    hide_hold_reason_last: Option<(String, Duration)>,
    /// Player uuids remembered as attackers for this client session only.
    hostile_players: Vec<[u8; 16]>,
    decoy_last_at: Option<Duration>,
    decoy_active: bool,
    /// A decoy tunnel stopped with its attacker still close keeps the cover
    /// sealed until that player leaves or dark falls, whatever our health.
    decoy_camped: bool,
    /// Seconds allowed for the current surface hold: 60 for a creeper, 240 otherwise.
    surface_hold_limit_seconds: u64,
    /// When the surface last became clear of a tracked threat, so a quiet
    /// exit needs thirty continuous seconds after the last sighting.
    surface_clear_since: Option<Duration>,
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
    /// Committed descent heading: direction, the base cell it was chosen
    /// from, and when its notch first became enterable. Keeps the dig-in
    /// from flipping between two notches while standing in the same cell.
    hide_dig_heading: Option<(i32, i32, [i32; 3], Option<Duration>)>,
    /// Headings already tried from the committed base cell.
    hide_dig_tried: Vec<(i32, i32)>,
    /// Cell where a plug placement was sent, and when, so a late server
    /// confirmation is remembered even after the target changed.
    plug_pending: Vec<([i32; 3], i32, Duration)>,
    /// Corner cell chosen for the hide seal, retried until placed or
    /// abandoned so a blocked aim cannot stall the dig forever.
    hide_seal_target: Option<[i32; 3]>,
    /// Side cell the player walked through into the shaft. It is the way
    /// in even though this dig-in never cut it, so it may be plugged.
    hide_entry_cell: Option<[i32; 3]>,
    /// When the current attempt to plug the shaft began, and when to try next.
    hide_seal_since: Option<Duration>,
    hide_seal_retry: Duration,
    /// Cells this dig-in cut; only these may be filled again.
    hide_dug: Vec<[i32; 3]>,
    hide_sealed: bool,
    /// x/z column the current seal was made in. A player that leaves this
    /// column is no longer behind that plug, so the seal must be redone for
    /// the column it now stands in.
    hide_seal_column: Option<[i32; 2]>,
    /// Sideways shuffles this hide has spent walking to diggable
    /// soil after a no-step tick; capped so a hide ringed by water
    /// or caves still gives up instead of pacing in the open.
    hide_shuffles: u8,
    /// Last cell the structure guard vetoed, so the journal
    /// records each protected spot once instead of every tick.
    structure_veto_cell: Option<[i32; 3]>,
    /// The last placed block checked before a cut, the cell the player stood
    /// in, whether the cut was allowed, and when.
    placed_cut_check: Option<([i32; 3], [i32; 3], bool, std::time::Instant)>,
    /// Active repair of an excavation that broke beside
    /// another player's structure.
    pub(super) repair: Option<repair::Repair>,
    /// Repairs tried on the current refuge's shell since it was last
    /// intact, and the earliest time for the next one.
    shell_repairs: u8,
    /// Whether the latest shell repair actually sent a placement.
    pub(super) shell_repair_sent: bool,
    /// Consecutive shell-patch jobs that sent no placement, and a rising
    /// attempt number for the journal when a hole keeps being skipped.
    shell_skip_streak: u8,
    shell_attempt_seq: u32,
    shell_diag_attempt: u32,
    last_restore_skip_at: Option<Duration>,
    last_door_mission_at: Option<Duration>,
    last_hardened_at: Option<Duration>,
    last_torch_at: Option<Duration>,
    last_wood_mission_at: Option<Duration>,
    last_bed_mission_at: Option<Duration>,
    pub(super) last_chest_mission_at: Option<Duration>,
    bed_stash_until: Option<Duration>,
    last_bed_trip_log: Option<Duration>,
    fill_gather_until: Option<Duration>,
    awaiting_respawn_fill: bool,
    respawn_fill_until: Option<Duration>,
    respawn_fill_count: u32,
    last_respawn_fill_dig: Option<(Duration, [i32; 3])>,
    last_respawn_fill_start: Option<Duration>,
    last_fill_dig: Option<([i32; 3], Duration)>,
    last_stance_diag: Option<Duration>,
    /// Repair stances `(target_cell, stand_cell, until)` that timed out without
    /// landing a placement, excluded so retries pick a different side or face.
    repair_failed_stances: Vec<([i32; 3], [i32; 3], Duration)>,
    /// Last loaded check of the current home's shell, used when its terrain
    /// is not streamed in. Cleared for an intact or replaced shelter.
    home_last_holed: bool,
    shell_repair_after: Duration,
    /// Zero-movement tracker for the breakout tunnel: (feet, since).
    still: Option<([f32; 3], Duration)>,
    /// Flee displacement monitor: (decision start, start feet, last repath).
    flee_progress: Option<(Duration, [f32; 3], Duration)>,
    /// Whether the running flee is lifting straight out of a dark pocket.
    flee_shaft: bool,
    /// Repeated route timeouts on a stalled flee.
    flee_timeouts: u8,
    /// Mechanics drive: exit water to dry land, then head home.
    flee_escape_until: Option<Duration>,
    digging: bool,
    excavation_safe: bool,
    placing_table: bool,
    placing_bed: bool,
    /// Own fixture the player places at home this tick.
    placing_fixture: Option<&'static str>,
    using_bed: bool,
    pub mine: Option<[i32; 3]>,
    pub mine_exact: bool,
    pub use_block: Option<([i32; 3], bool)>,
    /// Side of `use_block` to place against; the top when unset.
    pub use_face: Option<u8>,
    /// Since when the open roof over a plugged shaft is being closed.
    hide_cap: Option<Duration>,
    /// Last plug-supply cell announced, so the mining event is emitted once
    /// per new cell instead of every pass over an unchanged target.
    hide_cap_mine_cell: Option<[i32; 3]>,
    /// Short wait for a hand-dropped plug to enter the pack after its cut.
    plug_drop_until: Option<Duration>,
    /// One-per-session cover resume after login: 0 pending, 1 waiting for
    /// terrain, 2 decided. `cover_resume_at` bounds the wait at ten seconds.
    cover_resume_state: u8,
    cover_resume_at: Option<Duration>,
    /// Whether the shallow-shaft event was emitted for this hide.
    hide_cap_shallow_sent: bool,
    /// A shallow roof is being closed by deepening: the floor this hide is
    /// waiting for. Until the player actually reaches it, the plug is not
    /// re-sealed and the dig-in keeps stepping down.
    hide_deepen_to: Option<f32>,
    /// Cell where a deepening found no legal step; do not deepen from it again.
    hide_deepen_blocked: Option<[i32; 3]>,
    /// The cell over the head of the player in its plugged shaft. The hide
    /// only holds still once this is closed.
    hide_roof: Option<[i32; 3]>,
    pub goal: Option<[f32; 3]>,
    tree: Option<[i32; 3]>,
    /// A gather_wood trip toward a scanned tree or natural ground: final
    /// destination, current short leg and start time.
    wood_trip: Option<([f32; 3], [f32; 3], Duration)>,
    /// The built structure we adopted as our home, and the session flag that
    /// a claim revoked it for good.
    home_adopted: bool,
    home_revoked: bool,
    home_entrance: Option<[f32; 3]>,
    home_blocks_broken: u32,
    /// When a natural staircase last reached open ground.
    surface_reached_at: Option<Duration>,
    /// When the shaft work last found the player already under open sky.
    open_sky_at: Option<Duration>,
    /// Observer's no-route state, mirrored for the menu offer each tick.
    pub route_blocked_hint: bool,
    /// Persisted open-ground exit from the progress sites, used for outward
    /// wood trips when danger memory has cleared the volatile safe_exit.
    pub recorded_exit: Option<[f32; 3]>,
    /// Threat interruptions of the current tree trip; a guarded trunk is
    /// abandoned for another after repeated interruptions.
    tree_interruptions: u8,
    was_escaping: bool,
    /// When the current escape began; an unarmed bot sprints first
    /// and only digs in once the run has not shaken the threat.
    escape_since: Option<Duration>,
    /// Last tick a mob was inside melee reach; contact flickers as the
    /// mob crosses the reach boundary, and each flicker flipped the
    /// objective between Defend and Escape (digging instead of hitting).
    last_melee: Duration,
    /// When health last dropped: a mob that just landed a hit is
    /// already in range, so a shaft started now is mined under fire.
    hurt_at: Option<Duration>,
    /// Movement anchor for the committed tree trip: real travel during a
    /// detour counts as progress even when the direct distance is flat.
    tree_anchor: [f32; 3],
    /// Distance walked on the current tree trip and the straight-line
    /// distance when it was chosen: a detour that walks several times
    /// the direct distance along a ravine is a failed approach, not
    /// progress, however long it keeps moving.
    tree_travel: f32,
    tree_start_distance: f32,
    tree_since: Duration,
    /// When the current tree first came within approach range; unlike the
    /// trip timer, drifting out and back does not reset it.
    tree_near_since: Option<Duration>,
    /// The current tree trip was interrupted by a threat or cover, so its
    /// eventual abandonment is not an approach failure.
    tree_threatened: bool,
    /// Last wide structure recheck for the selected tree, and whether the
    /// on-arrival recheck has already run.
    tree_wide_checked_at: Option<Duration>,
    tree_wide_arrival: bool,
    /// Failed approaches by trunk column (x, dimension, z), with counts.
    tree_failures: Vec<([i32; 3], u8)>,
    tree_swim_bounces: u8,
    was_in_water: bool,
    /// Swim mode holds through brief dry ticks: bobbing at a pond
    /// surface flipped in_water every tick, and each flip changed the
    /// objective and cleared the route, so the bot never swam out.
    water_until: Duration,
    /// Centre of a cluster of recent deaths: a mob nest the bot keeps
    /// respawning into. While the bot is inside it, local escapes and
    /// dig-ins only feed the swarm; it relocates to known safer ground
    /// instead. Derived from the persisted danger journal each cycle,
    /// so it survives the death resets that rebuild this state.
    death_nest: Option<[f32; 3]>,
    /// Whether the bot already reached safer ground for the marked
    /// nest: relocation must not re-engage (and re-report) every time
    /// the bot wanders back within range of its own doorstep.
    death_nest_reached: bool,
    /// A walk out of the nest has started. Arming by day waits until it
    /// ends: dropping it each time the mob went out of sight sent the
    /// player back to a tree inside the nest every few seconds.
    death_nest_leaving: bool,
    /// Current relocation leg: a fixed waypoint toward safer ground.
    /// Recomputing it from the bot's feet every tick kept it a full
    /// leg ahead forever, and each shift cleared the walking route.
    death_nest_goal: Option<[f32; 3]>,
    /// Latest drive-mode choice from the Manders brain: a candidate
    /// id plus the elapsed time it stops being valid. The brain only
    /// picks among candidates this gear offered; the deep executor carries
    /// the pick out. The seq and id identify the observation the decision
    /// answered.
    pub brain_choice: Option<(String, Duration, Option<u64>, Option<String>)>,
    /// An allowed decision handed to the deep executor this tick: choice id,
    /// optional travel goal, answered seq and decision id. Refreshed by the
    /// decision-intake step, so an early tick owner never executes a stale
    /// directive on a later tick.
    pub(super) brain_directive: Option<(String, Option<[f32; 3]>, Option<u64>, Option<String>)>,
    /// Last action actually carried out for a brain decision, with the
    /// execution time and the decision it answered. Kept on the gear so the
    /// observation stream can report it without changing existing fields.
    pub executed_brain: Option<BrainExecution>,
    pub(super) last_tick: Option<u64>,
    pub(super) menu_state: menu::MenuState,
    pub(super) active_decision: Option<menu::ActiveDecision>,
    /// Food hunt the expedition yielded to, run from the survival tick.
    pub(super) expedition_hunt: Option<menu::ActiveDecision>,
    /// Last time the expedition hunt held a live target or a kill site.
    pub(super) expedition_hunt_last_target: Option<Duration>,
    /// Tool craft the expedition yielded to, run from the survival tick.
    pub(super) expedition_tools: Option<menu::ActiveDecision>,
    /// Moving a tool from the backpack to the hotbar during a brain choice.
    hotbar_move: hotbar::HotbarMove,
    /// Equipping carried armor or offhand upgrades beneath the active choice.
    outfit_move: outfit::OutfitMove,
    /// Expected output currently smelting or waiting in our own furnace.
    pub(super) furnace_pending_output: Option<&'static str>,
    /// Cell just broken by `mine` while walking to collect its dropped item.
    pub(super) mine_drop_cell: Option<(Option<String>, [i32; 3], Duration)>,
    /// When a menu choice last failed with no reachable goal, no route,
    /// no progress, or a pathfind timeout. Explore stays on the menu
    /// for a short window after that so the brain can leave the pocket.
    pub(super) last_unreachable_failure_at: Option<Duration>,
    /// After a respawn without a bed at home, keep the first trip on the
    /// fastest route out of the mob cave and back to our own shelter.
    pub(super) respawn_cave_until: Option<Duration>,
    /// Centre of the dense underground death cluster near world spawn.
    pub(super) spawn_death_zone: Option<[f32; 3]>,
    /// Since when the night dig-in has been holding without a legal cut.
    pub(super) hide_hold_since: Option<Duration>,
    /// Last logged suppression of an outward door/bed mission at night or in danger.
    pub(super) night_trip_suppress_log: std::cell::Cell<Option<Duration>>,
    pub(in crate::play) get_safe: GetSafeTask,
    pub(in crate::play) get_safe_handoff_blocked_until: Duration,
    pub(in crate::play) go_home_no_route_since: Option<Duration>,
    pub(in crate::play) home_route_active: bool,
    pub(in crate::play) home_route_go_home: bool,
    pub(in crate::play) home_route_goal: Option<[f32; 3]>,
    pub(in crate::play) home_route_leg_started_at: Duration,
    pub(in crate::play) home_route_progress_at: Duration,
    pub(in crate::play) home_route_last_feet: Option<[f32; 3]>,
    pub(in crate::play) home_route_interrupted_at: Option<Duration>,
    /// Last tick a near-home critical-health preempt was held, for one
    /// log per episode.
    pub(in crate::play) go_home_preempt_held_at: Option<Duration>,
    /// When the current dusk-return direct-step episode began.
    pub(in crate::play) dusk_direct_step_since: Option<Duration>,
    pub(in crate::play) home_route_repath_at: Duration,
    pub(in crate::play) home_route_started_at: Duration,
    pub(in crate::play) home_route_id: u32,
    pub(in crate::play) home_route_status: &'static str,
    pub(in crate::play) home_route_reason: Option<String>,
    pub(in crate::play) home_route_leg_index: u32,
    pub(in crate::play) home_route_failed_cells: Vec<[i32; 3]>,
    pub(in crate::play) home_route_stall_streak: u32,
    pub(in crate::play) home_route_heading_offset: f32,
    pub(in crate::play) home_route_pillar_until: Duration,
    pub(in crate::play) home_route_unstuck_places: u32,
    pub(in crate::play) home_route_unstuck_active: bool,
    pub(in crate::play) home_route_unstuck_since: Duration,
    pub(in crate::play) home_route_unstuck_origin: Option<[f32; 3]>,
    pub(in crate::play) home_route_unstuck_target: Option<[i32; 3]>,
    pub(in crate::play) home_route_unstuck_sent_at: Duration,
    pub(in crate::play) home_route_unstuck_failures: u32,
    pub(in crate::play) home_route_unstuck_failed_cells: Vec<[i32; 3]>,
    pub(in crate::play) home_route_unstuck_cooldown: Duration,
    pub(in crate::play) home_route_tunnel_cell: Option<[i32; 3]>,
    pub(in crate::play) home_route_tunnel_tries: u32,
    pub(in crate::play) home_route_tunnel_failed_cells: Vec<[i32; 3]>,
    pub(in crate::play) home_route_tunnel_cooldown: Duration,
    pub(in crate::play) pocket_origin: Option<[f32; 3]>,
    pub(in crate::play) pocket_started_at: Duration,
    pub(in crate::play) pocket_state: &'static str,
    pub(in crate::play) pocket_relocations: u32,
    pub(in crate::play) pocket_rejected_fill_cells: Vec<([i32; 3], Duration)>,
    pub(in crate::play) dig_pocket_step: u8,
    pub(in crate::play) dig_pocket_target: Option<[i32; 3]>,
    pub(in crate::play) dig_pocket_goal: Option<[f32; 3]>,
    pub(in crate::play) doorway_plugs: Vec<[i32; 3]>,
    pub(in crate::play) combat_owner_kind: Option<&'static str>,
    pub(in crate::play) combat_owner_started_at: Duration,
    pub(in crate::play) combat_owner_last_preempt: Duration,
    pub(in crate::play) combat_owner_reason: Option<String>,
    pub(in crate::play) flee_owner_active: bool,
    pub(in crate::play) flee_owner_started_at: Duration,
    pub(in crate::play) flee_owner_last_feet: Option<[f32; 3]>,
    pub(in crate::play) flee_owner_progress_at: Duration,
    pub(in crate::play) flee_owner_goal: Option<([f32; 3], bool, Duration)>,
    pub(in crate::play) flee_owner_astar_since: Option<Duration>,
    pub(in crate::play) flee_owner_blocked: Option<String>,
    /// After a pocket preemption for a mob in the shaft, flee owns the
    /// tick until this instant and the dig may not restart.
    pub(in crate::play) pocket_preempt_flee_until: Option<Duration>,
    pub(in crate::play) idle_hold_log_at: Duration,
    pub(in crate::play) critical_health_log_at: Duration,
    pub(in crate::play) basin_escape_active: bool,
    pub(in crate::play) basin_escape_started_at: Duration,
    pub(in crate::play) basin_escape_breaks: Vec<[i32; 3]>,
    /// Placed (non-natural) blocks broken in the current stuck episode;
    /// hard-capped per episode and never reset by a retry round.
    pub(in crate::play) basin_escape_placed_breaks: usize,
    pub(in crate::play) basin_escape_origin: Option<[f32; 3]>,
    pub(in crate::play) basin_escape_target: Option<[i32; 3]>,
    /// Whether `basin_escape_target` is a placed (non-natural) block counted
    /// toward `basin_escape_placed_breaks` once the server confirms clearance.
    pub(in crate::play) basin_escape_target_placed: bool,
    pub(in crate::play) basin_stuck_feet: Option<[f32; 3]>,
    pub(in crate::play) basin_stuck_since: Duration,
    pub(in crate::play) basin_stuck_log_at: Duration,
    pub(in crate::play) doorway_plug_active: bool,
    pub(in crate::play) doorway_plug_started_at: Duration,
    /// Start of a continuous full-daylight doorway hostile hold inside closed
    /// room 0, used to bound shaded-doorstep holds for a healthy armed player.
    pub(in crate::play) doorway_hold_since: Option<Duration>,
    /// Active unarmed-siege breakout plan through our own back or side wall.
    pub(in crate::play) doorway_breakout: Option<DoorwayBreakout>,
    /// Last breakout cell logged as exempted by the structure guard in `drive.rs`.
    pub(in crate::play) breakout_exempt_cell: Option<[i32; 3]>,
    /// Armed only while holding inside our closed doored home during night or
    /// `after_dawn`, and cleared on death or once the server-confirmed daylight
    /// door-open/exit event fires (never reused across nights).
    pub(in crate::play) home_door_night_held: bool,
    /// Last blocked home-approach cell logged for breaking so repeated ticks
    /// emit one log line per cleared cell.
    pub(in crate::play) approach_clear_logged: Option<[i32; 3]>,
    pub(in crate::play) dig_pocket_started_at: Duration,
    pub(in crate::play) dig_pocket_sent_at: Duration,
    pub(in crate::play) pocket_log_at: Duration,
    /// Whether a near-home go_home is committed to the doorstep waypoint.
    pub(super) go_home_doorstep_committed: bool,
    /// Whether the distance-sized pre-dusk return window is open.
    pub(in crate::play) dusk_return_active: bool,
    /// Last logged go_home route source and time.
    pub(super) go_home_route_log: std::cell::RefCell<Option<(String, Duration)>>,
    /// Pending home-path bridge placement: (gap cell, face, sent at, material).
    pub(super) home_path_attempt: Option<([i32; 3], u8, Duration, String)>,
    /// Consecutive unlanded bridge attempts and per-cell retry cooldown.
    pub(super) home_path_misses: u8,
    pub(super) home_path_skip: Option<([i32; 3], Duration)>,
    pub(super) home_path_scan_log: std::cell::RefCell<Option<Duration>>,
    /// Last logged reason for skipping our own death-drop return trip.
    pub(super) drop_skip_log: std::cell::RefCell<Option<(String, Duration)>>,
    /// Cached verified-explore-goal check for the menu: (when, feet cell, goal).
    pub(super) explore_offer_cache:
        std::cell::Cell<Option<(Duration, [i32; 3], Option<[f32; 3]>)>>,
    pub(in crate::play) pathfind: crate::play::observer::pathfind::Runner,
    /// Plans a survival retreat that interrupts a trip, so the trip's own
    /// route in `pathfind` is only paused.
    reflex: crate::play::observer::pathfind::Runner,
    /// `reflex` set this tick's step.
    reflex_drives: bool,
    /// Ported movement-and-collect executor for brain `gather_wood`.
    collect2: collect2::Collector,
    /// Pathfind asked to mine a natural block, including next to a build.
    pub pathfind_natural_cut: bool,
    /// The defence is swinging at a mob in reach, so the hand keeps the weapon.
    pub(super) fighting_armed: bool,
    /// The walls the player builds around itself for a night at home.
    night_walls: Option<home::NightWalls>,
    /// Every side is closed, at home, at least partly with the player's own blocks.
    pub(super) walled_in: bool,
    /// The player is waiting inside the house for daylight.
    pub(super) staying_home: bool,
    /// Start of the choice and the time the indoor wait began.
    indoors_since: Option<(Duration, Duration)>,
    /// Pathfind asked to break a placed block as the last way out.
    pub pathfind_placed_cut: bool,
    /// Pathfind is pillaring: keep jump held while the scaffold is placed.
    pub pathfind_pillar: bool,
    /// Pathfind set a walk goal this tick. Drive the last 0.85 m, because
    /// the observer stops once a work goal is within 0.7 m.
    pub pathfind_close: bool,
    /// Durable server-observed landmarks, shared with observations and menu goals.
    pub(super) map_memory: super::map_memory::MapMemory,
    wood_site: Option<(i32, [f32; 3])>,
    /// Reachable wild tree stands seen during play: (dimension, stand, seen_at).
    pub(super) remembered_trees: Vec<(i32, [f32; 3], Duration)>,
    /// Remembered or scouted wood sites recently visited with no remaining trunk:
    /// (dimension, site, retry_after).
    pub(super) exhausted_wood_sites: Vec<(i32, [f32; 3], Duration)>,
    /// Surface ground this bot has actually reached by escaping the
    /// crater or a cave. Later escapes prefer this learned exit over
    /// an untested patch of rim, and deaths nearby invalidate it.
    safe_exit: Option<(i32, [f32; 3])>,
    /// Plugs and roof caps this player placed in its own dig-ins, with their
    /// dimension. They are its own construction, so the structure guard
    /// passes them as it does refuge cells; a pocket closed with one is
    /// otherwise walled in by its own block.
    own_plugs: Vec<(i32, [i32; 3])>,
    rejected: Vec<([i32; 3], Duration)>,
    /// Targets whose walking route failed, with an expiry. A movement choice
    /// moves on to the next reachable target instead of timing out on one tree.
    unreachable_targets: Vec<([i32; 3], Duration)>,
    /// Brain decision id whose failed wood selection has already been captured.
    picker_capture_key: Option<String>,
    best_distance: f32,
    last_progress: Duration,
    /// Anchor for real campaign/position progress; unlike `last_progress` this
    /// is never refreshed by transient interrupts (water, fighting, fleeing).
    real_progress_at: Duration,
    real_progress_anchor: [f32; 3],
    real_progress_counters: [u64; 5],
    /// Widen the brain's choices with executable food/relocation picks.
    brain_food_candidates: bool,
    /// Brain-facing food choices enabled for this tick.
    forage_candidate: bool,
    relocate_candidate_goal: Option<[f32; 3]>,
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
    craft_state: crafting::CraftState,
    /// Cooldown after a failed clutter-drop attempt before crafting tries to
    /// drop another slot for inventory room.
    craft_drop_blocked_until: Duration,
    craft_failure: Option<String>,
    pub events: Vec<serde_json::Value>,
    pub(in crate::play) home_bed_diagnostics: Vec<serde_json::Value>,
    pub(in crate::play) latest_bed_event: Option<serde_json::Value>,
    pub(super) menu_outcomes: Vec<serde_json::Value>,
    /// Contract v3 safety-rule intervention frames emitted by structure/home guards.
    pub(super) menu_interventions: Vec<serde_json::Value>,
    /// Runtime-controlled teacher demonstration capture (default OFF).
    pub(super) teacher: teacher::TeacherCapture,
    /// Ownership claims handed off to the home logic, with their trigger source.
    pub pending_home_claims: Vec<super::home_claim::HomeClaim>,
    stock: [u32; 9],
}

impl Gear {
    /// Takes the pending home claims for the home logic to act on.
    pub fn drain_home_claims(&mut self) -> Vec<super::home_claim::HomeClaim> {
        std::mem::take(&mut self.pending_home_claims)
    }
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
pub(crate) fn log(id: &str) -> bool {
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

/// Record a distinct structure-refusal pair for the current dig-out.
pub(in crate::play) fn record_structure_refusal(
    pairs: &std::cell::RefCell<Vec<(String, [i32; 3], Option<String>)>>,
    id: &str,
    cell: [i32; 3],
    reason: Option<String>,
) {
    let mut pairs = pairs.borrow_mut();
    let pair = (id.to_owned(), cell, reason);
    if !pairs.contains(&pair) && pairs.len() < 8 {
        pairs.push(pair);
    }
}

impl Gear {
    /// Whether the bot is currently holding in or tunnelling from a dug
    /// shaft. The survival assessor uses this to permit a desperate
    /// unarmed shove inside the shaft, where fleeing is not an option.
    pub(super) fn hidden(&self) -> bool {
        self.hide.is_some()
    }

    pub(in crate::play) fn sealed(&self) -> bool {
        self.hide.is_some() && self.hide_sealed
    }

    /// Whether the server currently reports this player asleep. The movement
    /// layer gates its melee and eating assists on this accessor.
    pub(in crate::play) fn sleeping(&self) -> bool {
        self.sleep.confirmed
    }

    /// Owns the tick while the local actor flag says we are in bed. Entry is
    /// confirmed from that flag, never from the click that requested it.
    /// Returns whether the player is asleep (or the local actor is missing
    /// mid-sleep), so no cover, recovery, defence or work can act.
    fn update_sleep(&mut self, stream: &WorldStream, feet: [f32; 3], now: Duration) -> bool {
        if !self.dark && !self.after_dawn && !self.sleep.confirmed {
            self.sleep.fallback = false;
            self.sleep.attempts = 0;
            self.sleep.pending_bed = None;
            self.sleep.requested_at = None;
            self.sleep.retry_at = None;
        }
        let authority = stream.authority();
        let Some(actor) = authority.local_actor() else {
            return self.sleep.confirmed;
        };
        if actor.is_sleeping() {
            if !self.sleep.confirmed {
                let bed = authority.local_sleeping_bed().map(|(cell, _)| cell);
                let expected = self.sleep.pending_bed.or_else(|| self.camp.bed_cell());
                if let Some(cell) = expected.or(bed) {
                    let old = serde_json::json!({"bed": self.camp.bed_cell, "registered": self.camp.bed_registered});
                    if self.camp.bed_cell.is_none() {
                        self.camp.bed_cell = Some(cell);
                    }
                    self.camp.bed_registered = true;
                    self.home_bed_diagnostic(
                        "bed_registered",
                        old,
                        serde_json::json!({"bed": cell, "registered": true}),
                        "sleep_flag_confirmed",
                        Some(feet),
                        now,
                    );
                }
                self.sleep.confirmed = true;
                self.sleep.started_at = Some(now);
                self.sleep.pending_bed = None;
                self.sleep.requested_at = None;
                self.sleep.retry_at = None;
                self.sleep.attempts = 0;
                self.sleep.fallback = false;
                self.wake_intent = false;
                self.events.push(serde_json::json!({
                    "kind": "sleeping", "position": feet, "bed": bed, "expected": expected,
                }));
                self.note("Sleeping in the registered home bed");
            }
            let hurt_in_bed = self
                .sleep
                .started_at
                .is_some_and(|start| self.hurt_at.is_some_and(|hurt| hurt > start));
            let daylight_stayed = !self.dark
                && self
                    .sleep
                    .started_at
                    .is_some_and(|start| now.saturating_sub(start) >= Duration::from_secs(3));
            if hurt_in_bed || daylight_stayed {
                self.wake_intent = true;
            }
            self.mine = None;
            self.mine_exact = false;
            self.use_block = None;
            self.use_face = None;
            self.eating = false;
            self.hunt_target = None;
            self.goal = None;
            self.pursue(Objective::Rest, "Sleeping in the registered home bed");
            return true;
        }
        if !self.sleep.confirmed {
            return false;
        }
        // A hit after entry is damage waking us; otherwise dawn or skipped night
        // ends sleep. Anything else is a server-side interruption we acknowledge
        // with our own stop-sleeping request for a clean exit.
        let reason = if self
            .sleep
            .started_at
            .is_some_and(|start| self.hurt_at.is_some_and(|hurt| hurt > start))
        {
            "damage"
        } else if self.after_dawn || !self.dark {
            "dawn"
        } else {
            "interrupted"
        };
        let seconds = self.sleep.started_at.map(|start| now.saturating_sub(start).as_secs_f32());
        self.events.push(serde_json::json!({
            "kind": "woke", "reason": reason, "position": feet, "seconds": seconds,
        }));
        self.sleep.confirmed = false;
        self.sleep.started_at = None;
        self.sleep.pending_bed = None;
        self.sleep.requested_at = None;
        self.sleep.attempts = 0;
        self.sleep.fallback = false;
        self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
        self.sleep.last_woke = Some((now, reason));
        self.wake_intent = true;
        tracing::info!(reason, "Local player woke from the home bed");
        false
    }

    /// Spend one bounded bed-entry attempt. Called after fighting and
    /// critical-food forage but before night cover, so the door is already
    /// closed and the ordinary shelter still owns every refused night.
    fn attempt_bed_entry(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        critically_hungry: bool,
        escaping: bool,
        now: Duration,
    ) -> bool {
        if !self.dark && !self.after_dawn {
            self.sleep.fallback = false;
            self.sleep.attempts = 0;
            self.sleep.pending_bed = None;
            self.sleep.requested_at = None;
            self.sleep.retry_at = None;
        }
        if !self.dark
            || self.after_dawn
            || escaping
            || critically_hungry
            || self.sleep.fallback
            || !self.in_closed_refuge
            || !self.camp.bed_registered
        {
            return false;
        }
        let Some(cell) = self.camp.bed_cell() else {
            return false;
        };
        let our_bed = self.shelter.as_ref().is_some_and(|site| site.cavity.contains(&cell))
            && terrain::identifier(stream, collisions, cell) == Some("minecraft:bed");
        if !our_bed {
            return false;
        }
        if let (Some(requested), Some(_)) = (self.sleep.requested_at, self.sleep.pending_bed)
            && now.saturating_sub(requested) >= SLEEP_CONFIRM_WINDOW
        {
            self.events.push(serde_json::json!({
                "kind": "sleep_refused", "reason": "no_sleep_flag",
                "attempts": self.sleep.attempts, "position": feet,
            }));
            self.sleep.pending_bed = None;
            self.sleep.requested_at = None;
            if self.sleep.attempts >= SLEEP_MAX_ATTEMPTS {
                self.sleep.fallback = true;
                self.events.push(serde_json::json!({
                    "kind": "sleep_fallback", "reason": "attempts_exhausted",
                    "attempts": self.sleep.attempts, "position": feet,
                }));
                return false;
            }
            self.sleep.retry_at = Some(now + SLEEP_RETRY_CADENCE);
            return false;
        }
        if self.sleep.requested_at.is_some() {
            return false;
        }
        if self.sleep.retry_at.is_some_and(|at| now < at) {
            return false;
        }
        self.sleep.retry_at = None;
        self.sleep.attempts = self.sleep.attempts.saturating_add(1);
        self.sleep.pending_bed = Some(cell);
        self.sleep.requested_at = Some(now);
        self.use_block = Some((cell, false));
        // Walk to a spot with a clear ray and aim there, as the registration
        // click did, so the vanilla non-placement click actually reaches the bed.
        self.goal = Some(cell.map(|v| v as f32 + 0.5));
        self.events.push(serde_json::json!({
            "kind": "bed_entered", "bed": cell,
            "attempts": self.sleep.attempts, "position": feet,
        }));
        self.pursue(Objective::Rest, "Entering the registered home bed for the night");
        self.note("Entering the registered home bed");
        true
    }

    /// Whether a small health drop is the spider eye's ordinary poison.
    pub(in super::super) fn dig_mob_sees(
        &self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        cell: [i32; 3],
    ) -> bool {
        self.surface_hold_mob_id
            .and_then(|id| stream.authority().actor(id))
            .is_some_and(|a| {
                escape::actor_sees_cells(stream, collisions, a, &[cell])
            })
    }

    /// The open cells of the tunnel this player cut and walked itself.
    pub(in crate::play) fn own_tunnel_cells(&self, dimension: i32) -> Vec<[i32; 3]> {
        let mut cells = self.own_structure_cells(dimension);
        cells.extend(self.hide_dug.iter().copied());
        cells.extend(self.trail.cells.iter().copied());
        cells.sort_unstable();
        cells.dedup();
        cells
    }

    /// A cell this player cut, plugged or walked as part of its own tunnel.
    pub(in crate::play) fn is_own_excavation_cell(
        &self,
        cell: [i32; 3],
        dimension: i32,
    ) -> bool {
        self.own_structure_cells(dimension).contains(&cell)
            || self.hide_dug.contains(&cell)
            || self.trail.cells.contains(&cell)
    }

    /// When every cut is refused by a placed structure, walk inside our own
    /// open tunnel to the cell farthest from those blocks before searching
    /// again, so the new cuts fall outside their protection window.
    pub(in crate::play) fn try_relocate_dig_out(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        if !self.dig_out_active
            || !self.dig_out_no_safe_step
            || self.dig_out_relocated_to.is_some()
        {
            return false;
        }
        let mut blockers: Vec<[i32; 3]> = self
            .dig_out_refusals
            .borrow()
            .iter()
            .map(|(_, cell, _)| *cell)
            .collect();
        blockers.sort_unstable();
        blockers.dedup();
        let current = feet.map(|v| v.floor() as i32);
        let nearby_mobs: Vec<u64> = stream
            .authority()
            .remote_actors()
            .filter(|a| {
                crate::play::observer::hostile(a)
                    && !a.life().dead
                    && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 16.
            })
            .map(|a| a.runtime_id)
            .collect();
        if self.dig_out_relocation_given_up {
            if self.dig_out_relocation_cell != Some(current)
                || self.dig_out_blocked_mobs != nearby_mobs
            {
                self.dig_out_relocation_given_up = false;
                self.dig_out_relocation_cell = None;
                self.dig_out_blocked_mobs.clear();
            } else {
                return false;
            }
        }
        let exit = self
            .safe_exit
            .filter(|(d, _)| *d == stream.current_dimension())
            .map(|(_, p)| p);
        // Only open cells this player dug and actually walked can be reached
        // inside the tunnel. A flood fill keeps the home shell and old remote
        // trail cells out of the candidate set.
        let open: std::collections::HashSet<[i32; 3]> = self
            .hide_dug
            .iter()
            .copied()
            .chain(self.trail.cells.iter().copied())
            .filter(|cell| terrain::identifier(stream, collisions, *cell) == Some("minecraft:air"))
            .collect();
        let mut reachable: std::collections::HashSet<[i32; 3]> = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        queue.push_back(current);
        reachable.insert(current);
        while let Some(cell) = queue.pop_front() {
            for d in [
                [1, 0, 0],
                [-1, 0, 0],
                [0, 1, 0],
                [0, -1, 0],
                [0, 0, 1],
                [0, 0, -1],
            ] {
                let next = [cell[0] + d[0], cell[1] + d[1], cell[2] + d[2]];
                if !open.contains(&next)
                    || !reachable.insert(next)
                    || (next[0] - current[0]).abs() > 12
                    || (next[2] - current[2]).abs() > 12
                {
                    continue;
                }
                queue.push_back(next);
            }
        }
        let mut best: Option<([i32; 3], f32)> = None;
        for cell in reachable {
            if cell == current
                || self.dig_out_timed_out_cells.contains(&cell)
                || exit.is_some_and(|p| (p[0] - cell[0] as f32).hypot(p[2] - cell[2] as f32) < 3.)
            {
                continue;
            }
            let position = [cell[0] as f32 + 0.5, cell[1] as f32, cell[2] as f32 + 0.5];
            if stream
                .solved_light_at([position[0], position[1] + 1., position[2]])
                .is_some_and(|(_, sky)| sky >= 12)
            {
                continue;
            }
            let gap = blockers
                .iter()
                .map(|b| {
                    (cell[0] as f32 - b[0] as f32).hypot(cell[2] as f32 - b[2] as f32)
                })
                .fold(f32::INFINITY, f32::min);
            if gap < 4.5 {
                continue;
            }
            let hostile_near = stream.authority().remote_actors().any(|a| {
                crate::play::observer::hostile(a)
                    && !a.life().dead
                    && ((a.position[0] - position[0]).hypot(a.position[2] - position[2]) < 3.
                        || escape::actor_sees_cells(stream, collisions, a, &[cell]))
            });
            if hostile_near {
                continue;
            }
            if best.is_none_or(|(_, score)| gap > score) {
                best = Some((cell, gap));
            }
        }
        let Some((to, _)) = best else {
            self.dig_out_relocation_given_up = true;
            self.dig_out_relocation_cell = Some(current);
            self.dig_out_blocked_mobs = nearby_mobs;
            if !self.dig_out_relocated_none_sent {
                self.dig_out_relocated_none_sent = true;
                self.events.push(serde_json::json!({
                    "kind": "dig_out_relocated_none", "position": feet,
                    "reason": "no reachable own tunnel cell clear of the blocking blocks and mob",
                }));
            }
            return false;
        };
        self.dig_out_relocated_to = Some(to);
        self.dig_out_relocated_at = Some(now);
        self.goal = Some([to[0] as f32 + 0.5, to[1] as f32, to[2] as f32 + 0.5]);
        self.pursue(Objective::Escape, "Moving inside the tunnel clear of placed blocks");
        self.note("Moving inside the tunnel clear of placed blocks");
        self.last_progress = now;
        self.events.push(serde_json::json!({
            "kind": "dig_out_relocated", "from": feet,
            "to": [to[0] as f32 + 0.5, to[1] as f32, to[2] as f32 + 0.5],
            "blocking_cells": blockers,
        }));
        true
    }

    /// Keep steering to the relocation cell until the player arrives or the
    /// 45 s budget expires, so recover_ground cannot overwrite the goal.
    pub(in crate::play) fn steer_dig_out_relocation(
        &mut self,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(to) = self.dig_out_relocated_to else {
            return false;
        };
        let position = [to[0] as f32 + 0.5, to[1] as f32, to[2] as f32 + 0.5];
        let arrived = (feet[0] - position[0]).hypot(feet[2] - position[2]) < 0.8
            && (feet[1] - position[1]).abs() < 1.;
        if arrived {
            self.dig_out_relocated_to = None;
            self.dig_out_relocated_at = None;
            self.dig_out_no_safe_step = false;
            self.events.push(serde_json::json!({
                "kind": "dig_out_relocated_arrived", "position": feet,
            }));
            return false;
        }
        if self
            .dig_out_relocated_at
            .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(45))
        {
            self.dig_out_timed_out_cells.push(to);
            self.dig_out_relocated_to = None;
            self.dig_out_relocated_at = None;
            self.dig_out_no_safe_step = false;
            self.events.push(serde_json::json!({
                "kind": "dig_out_relocated_timeout", "position": feet,
            }));
            return false;
        }
        self.goal = Some(position);
        self.pursue(Objective::Escape, "Walking inside the tunnel clear of placed blocks");
        self.note("Walking inside the tunnel clear of placed blocks");
        true
    }

    /// The centre of the constructed blocks that refused the dig-out cuts.
    pub(in crate::play) fn dig_out_block_centroid(&self) -> Option<[f32; 3]> {
        let pairs = self.dig_out_refusals.borrow();
        if pairs.is_empty() {
            return None;
        }
        let mut sum = [0f32; 3];
        for (_, cell, _) in pairs.iter() {
            for i in 0..3 {
                sum[i] += cell[i] as f32 + 0.5;
            }
        }
        let n = pairs.len() as f32;
        Some(sum.map(|v| v / n))
    }

    /// A hostile with a clear line to the dug trail or the player's own cells.
    /// The surface hold and the way-out wait use the same test as the
    /// `hide_surface_hold` event's `mob_sees_trail`; an unloaded cell counts
    /// as clear, so doubt keeps the cover closed.
    pub(in crate::play) fn sighted_surface_threat(
        &self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        let base = feet.map(|v| v.floor() as i32);
        let mut cells = self.trail.cells.clone();
        cells.extend([base, [base[0], base[1] + 1, base[2]]]);
        stream.authority().remote_actors().any(|a| {
            super::observer::hostile(a)
                && a.position.iter().all(|v| v.is_finite())
                && escape::actor_sees_cells(stream, collisions, a, &cells)
        })
    }

    /// A hostile with an unobstructed line to the player right now. Unlike
    /// the observer's `escaping` latch this never fires for a remembered mob
    /// or a clear-window hold, so a committed critical-hunger food goal can
    /// outlive a threat flip while real, exposed danger still owns the tick.
    pub(in crate::play) fn exposed_threat(
        &self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        stream.authority().remote_actors().any(|a| {
            super::observer::hostile(a)
                && a.position.iter().all(|v| v.is_finite())
                && (a.position[1] - feet[1]).abs() < 16.
                && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 20.
                && super::observer::exposed(&world, feet, a)
        })
    }

    /// One daylight budget per hide, shared by the surface hold and the
    /// way-out wait. Once spent it stays spent, so a later drop below the
    /// dusk threshold cannot restart a fresh 240 s hold. A hostile still
    /// seeing the trail keeps the full budget and never latches expiry: a
    /// timed release there opens the cover into the mob watching the way out.
    pub(in crate::play) fn daylight_budget_seconds(
        &self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) -> u64 {
        if !self.dark
            && !self.dusk_near
            && !self.after_dawn
            && self.sighted_surface_threat(stream, collisions, feet)
        {
            return 240;
        }
        if self.daylight_budget_expired.get() {
            return 60;
        }
        let cell = feet.map(|v| v.floor() as i32);
        let closed = Self::sides_closed(stream, collisions, cell)
            && terrain::identifier(stream, collisions, [cell[0], cell[1] + 2, cell[2]])
                .is_some_and(|id| id != "minecraft:air");
        let holding_mob = self
            .surface_hold_identifier
            .as_deref()
            .filter(|id| !id.is_empty());
        let short = holding_mob.is_some_and(|id| id == "minecraft:creeper")
            || (closed
                && holding_mob.is_some_and(|id| id != "minecraft:creeper")
                && self.seconds_until_dusk.is_some_and(|s| s >= 120.));
        let budget = if short { 60 } else { 240 };
        let anchor = self.hide_daylight_anchor.unwrap_or(now);
        if now.saturating_sub(anchor) >= Duration::from_secs(budget) {
            self.daylight_budget_expired.set(true);
        }
        budget
    }

    fn end_dig_out(&mut self, reason: &str, feet: [f32; 3], now: Duration) {
        if !self.dig_out_active {
            return;
        }
        self.dig_out_active = false;
        self.recovery.cancel_active();
        self.events.push(serde_json::json!({
            "kind": "dig_out_ended", "reason": reason, "position": feet,
            "seconds": self.dig_out_started_at.map_or(0, |at| now.saturating_sub(at).as_secs()),
        }));
        self.dig_out_started_at = None;
        self.dig_out_no_dest_since = None;
        self.trapped_cut_event_cell = None;
        self.dig_out_relocated_to = None;
        self.dig_out_relocated_at = None;
        self.dig_out_no_safe_step = false;
        self.dig_out_timed_out_cells.clear();
        self.dig_out_found_logged = false;
        self.dig_out_relocation_given_up = false;
        self.dig_out_relocation_cell = None;
        self.dig_out_blocked_mobs.clear();
        self.dig_out_relocated_none_sent = false;
    }

    /// Whether a small health drop is the spider eye's ordinary poison.
    pub(in crate::play) fn last_resort_poison(&self, now: Duration) -> bool {
        self.last_resort_poison_until.is_some_and(|until| now < until)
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
        let pending_trail = self.pending_trail.take();
        let plug_pending = std::mem::take(&mut self.plug_pending);
        let hunt = self.hunt.take_memory();
        let continuity = std::mem::take(&mut self.continuity);
        *self = Self {
            jobs,
            camp,
            continuity,
            enabled: self.enabled,
            shelter,
            shelter_habitable: self.shelter_habitable,
            home_adopted: self.home_adopted,
            home_revoked: self.home_revoked,
            home_entrance: self.home_entrance,
            table,
            table_dimension,
            wood_site: self.wood_site,
            remembered_trees: std::mem::take(&mut self.remembered_trees),
            exhausted_wood_sites: std::mem::take(&mut self.exhausted_wood_sites),
            safe_exit: self.safe_exit,
            own_plugs: self.own_plugs.clone(),
            pending_trail,
            plug_pending,
            salvage,
            hunt,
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
        let pending_trail = self.pending_trail.take();
        let plug_pending = std::mem::take(&mut self.plug_pending);
        let hunt = self.hunt.take_memory();
        *self = Self {
            jobs,
            camp,
            enabled,
            shelter,
            shelter_habitable: self.shelter_habitable,
            home_adopted: self.home_adopted,
            home_revoked: self.home_revoked,
            home_entrance: self.home_entrance,
            table,
            table_dimension,
            wood_site: self.wood_site,
            remembered_trees: std::mem::take(&mut self.remembered_trees),
            exhausted_wood_sites: std::mem::take(&mut self.exhausted_wood_sites),
            safe_exit: self.safe_exit,
            own_plugs: self.own_plugs.clone(),
            pending_trail,
            plug_pending,
            salvage,
            hunt,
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
    /// Emit one structured, low-volume diagnostic line for a home or bed state
    /// change. The same record reaches the client log, the event stream and the
    /// observation tail so the next occurrence is findable in minutes.
    pub(in crate::play) fn home_bed_diagnostic(
        &mut self,
        path: &str,
        old: serde_json::Value,
        new: serde_json::Value,
        reason: &str,
        feet: Option<[f32; 3]>,
        now: Duration,
    ) {
        let record = serde_json::json!({
            "kind": "home_bed_diagnostic",
            "path": path,
            "old": old,
            "new": new,
            "reason": reason,
            "position": feet,
            "objective": self.objective.id(),
            "last_decision": self.brain_choice.as_ref().map(|(_, _, _, id)| id.clone()),
            "t": now.as_secs_f64(),
            "time": super::progress::stamp(),
        });
        use std::io::Write;
        let _ = writeln!(
            std::io::stderr(),
            "Home/bed state change path={path} reason={reason} old={old} new={new} position={:?} objective={} last_decision={:?} t={:.3} time={}",
            feet,
            self.objective.id(),
            record["last_decision"],
            now.as_secs_f64(),
            record["time"],
        );
        tracing::info!(
            path,
            reason,
            old = %old,
            new = %new,
            position = ?feet,
            objective = self.objective.id(),
            last_decision = ?record["last_decision"],
            t = now.as_secs_f64(),
            "Home/bed state change"
        );
        if matches!(
            path,
            "bed_lost" | "bed_placed" | "bed_registered" | "bed_replacement_crafted"
        ) {
            self.latest_bed_event = Some(record.clone());
        }
        self.events.push(record.clone());
        self.home_bed_diagnostics.push(record);
        if self.home_bed_diagnostics.len() > 12 {
            let excess = self.home_bed_diagnostics.len() - 12;
            self.home_bed_diagnostics.drain(..excess);
        }
    }
    /// Record the action actually executed for the latest brain decision.
    /// Called from the branches that run a skill, so `continue` (no brain
    /// skill taken) is recorded only when a decision was active and fell
    /// through to local rules. One record per decision id/sequence.
    fn record_brain_execution(&mut self, action: &str, now: Duration, tick: Option<u64>) {
        let (seq, id) = self
            .brain_choice
            .as_ref()
            .map(|(_, _, seq, id)| (*seq, id.clone()))
            .unwrap_or((None, None));
        if self
            .executed_brain
            .as_ref()
            .is_some_and(|exec| exec.decision_id == id && exec.answered_observation_seq == seq)
        {
            return;
        }
        let params = self
            .active_decision
            .as_ref()
            .map(|active| serde_json::json!(active.params))
            .unwrap_or_else(|| serde_json::json!({}));
        self.executed_brain = Some(BrainExecution {
            action: action.to_string(),
            params,
            at: now,
            answered_observation_seq: seq,
            decision_id: id,
            tick,
        });
    }

    /// Keep go_home offered by day whenever home is known and we are away,
    /// unless a named safety preemption applies.
    pub(in crate::play) fn clear_stale_home_block(&mut self, feet: [f32; 3], now: Duration) {
        if self.dark || self.home_center().is_none() || self.home_blocked.is_none() {
            return;
        }
        if self
            .home_center()
            .is_some_and(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]) <= 16.)
        {
            return;
        }
        let safety = self.health_fraction.is_some_and(|h| h <= 0.25)
            || self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 5.
                    && t["kind"].as_str().unwrap_or_default().contains("creeper")
            });
        if safety {
            return;
        }
        self.home_blocked = None;
        self.events.push(serde_json::json!({
            "kind": "go_home_offer_restored", "reason": "home_known_and_away",
            "position": feet,
        }));
    }

    /// Intake a fresh drive decision once per tick, before any tick owner can
    /// return. The chosen action is recorded immediately so observations stay
    /// fresh even when the skill itself is never reached; every fresh,
    /// in-date choice while alive is handed to the executor below. No answer,
    /// a late answer and a dead player all leave the game's own plan in charge.
    fn take_brain_decision(
        &mut self,
        stream: &WorldStream,
        feet: [f32; 3],
        now: Duration,
        alive: bool,
        tick: Option<u64>,
    ) {
        self.brain_directive = None;
        let Some((id, until, seq, decision_id)) = self.brain_choice.clone() else {
            return;
        };
        if !alive || now > until {
            return;
        }
        let goal = self.brain_directive_goal(&id, stream, feet);
        self.enabled = true;
        self.brain_directive = Some((id.clone(), goal, seq, decision_id));
        self.record_brain_execution(&id, now, tick);
    }

    /// The travel goal for an allowed relocate, reconstructed from the same
    /// state that offered it. A death-nest relocate is left to the dedicated
    /// breakout below, so only its `brain_relocate` flag takes effect.
    fn brain_directive_goal(
        &self,
        id: &str,
        stream: &WorldStream,
        feet: [f32; 3],
    ) -> Option<[f32; 3]> {
        if id != "relocate" || (self.death_nest.is_some() && !self.death_nest_reached) {
            return None;
        }
        self.safe_exit
            .filter(|(dim, _)| *dim == stream.current_dimension())
            .map(|(_, goal)| goal)
            .filter(|goal| (feet[0] - goal[0]).hypot(feet[2] - goal[2]) > 3.)
            .or(self.relocate_candidate_goal)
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
    fn log_night_trip_suppression(
        &mut self,
        now: Duration,
        feet: [f32; 3],
        escaping: bool,
        hostile_close: bool,
    ) {
        if self
            .night_trip_suppress_log
            .get()
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(30))
        {
            return;
        }
        self.night_trip_suppress_log.set(Some(now));
        let reason = if escaping {
            "escaping"
        } else if hostile_close {
            "hostile_close"
        } else {
            "night"
        };
        self.events.push(serde_json::json!({
            "kind": "night_trip_suppressed",
            "reason": reason,
            "position": feet,
        }));
        tracing::info!(reason, position = ?feet, "Suppressing outward door and bed wood trips");
    }

    /// Decide once per tick whether shallow contact counts as walking. Both
    /// gear and the observer read `wading_shallow`, so neither can act a tick
    /// early. Wet ticks draw from a single 1 s budget; leaving the water keeps
    /// the budget and airborne allowance until two fully dry seconds pass.
    pub fn decide_wade(
        &mut self,
        stream: &chunk_pipeline::WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        eye: [f32; 3],
        in_water: bool,
        on_ground: bool,
        escaping: bool,
        engaging: bool,
        crossing_active: bool,
        pit_swim_active: bool,
        has_route: bool,
        now: Duration,
    ) {
        if on_ground {
            self.last_on_ground = Some(now);
        }
        let eye_cell = eye.map(|v| v.floor() as i32);
        let eye_water = terrain::identifier(stream, collisions, eye_cell)
            .is_some_and(|id| matches!(id, "minecraft:water" | "minecraft:flowing_water"));
        let first_wet = self.wade_wet_since.is_none();
        let recent_ground = self
            .last_on_ground
            .is_some_and(|at| now.saturating_sub(at) <= Duration::from_millis(600));
        let airborne_ok = on_ground
            || (self.wade_airborne < Duration::from_millis(400)
                && (!first_wet || recent_ground));
        let conditions_ok = !eye_water
            && !escaping
            && !engaging
            && !crossing_active
            && !pit_swim_active
            && self.tree.is_some()
            && self.goal.is_some()
            && has_route
            && !self.wade_spent;
        if in_water && airborne_ok && conditions_ok {
            self.wade_dry_since = None;
            let since = *self.wade_wet_since.get_or_insert(now);
            let elapsed = now.saturating_sub(self.wade_last_tick.unwrap_or(since));
            if !on_ground {
                self.wade_airborne += elapsed;
            }
            self.wade_last_tick = Some(now);
            self.wade_used += elapsed;
            self.wading_shallow = self.wade_used < Duration::from_secs(1);
            if !self.wading_shallow {
                self.wade_spent = true;
                self.events.push(serde_json::json!({
                    "kind": "shallow_wade", "position": feet,
                    "seconds": (now - since).as_secs_f32(), "ended": "swim",
                    "cause": "one_second",
                }));
                self.wade_wet_since = None;
            }
        } else {
            let cause = if !in_water {
                "dry"
            } else if !conditions_ok {
                "condition"
            } else {
                "airborne"
            };
            let wet = self.wade_wet_since.take();
            if let Some(at) = wet {
                self.events.push(serde_json::json!({
                    "kind": "shallow_wade", "position": feet,
                    "seconds": (now - at).as_secs_f32(),
                    "ended": if in_water { "swim" } else { "dry" },
                    "cause": cause,
                }));
                if in_water {
                    self.wade_spent = true;
                }
            }
            if in_water {
                self.wade_dry_since = None;
            } else {
                let dry = *self.wade_dry_since.get_or_insert(now);
                if now.saturating_sub(dry) >= Duration::from_secs(2) {
                    self.wade_spent = false;
                    self.wade_used = Duration::ZERO;
                    self.wade_airborne = Duration::ZERO;
                }
            }
            self.wading_shallow = false;
            self.wade_last_tick = None;
        }
    }

    /// Whether damage arrived within the last second.
    pub(in super::super) fn hurt_recently(&self, now: Duration) -> bool {
        self.hurt_at
            .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(1))
    }

    /// Whether the player sits in its own shaft behind a placed plug.
    pub(super) fn covered(&self) -> bool {
        self.hide.is_some() && self.hide_sealed
    }

    /// Nearest loaded animal distance when a held hunt may take the tick
    /// from the home route. The recorded safe windows had animals at
    /// 28 to 44 m and none within 24 m, so the bound is 48 m: it covers
    /// every recorded animal, stays inside the 64 m hunt scan radius, and
    /// keeps the walk to the animal near 12 s at the 4 m/s rate the trip
    /// timeouts use. Daylight must cover the walk out and back at the
    /// conservative 2 m/s rate the dusk return uses, plus 60 s to kill
    /// and collect. Returns None when any gate fails.
    fn held_hunt_animal_distance(&self, now: Duration) -> Option<f32> {
        if self.dark
            || self.dusk_near
            || !self.health_fraction.is_some_and(|h| h > 0.5)
            || self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.
            })
            || self.goal.is_some()
            || self.mine.is_some()
            || self.use_block.is_some()
        {
            return None;
        }
        let active = self.active_decision.as_ref()?;
        if !matches!(active.choice.as_str(), "hunt_animals" | "forage_food") {
            return None;
        }
        // A decision this carve-out already dispatched keeps the executor
        // until it ends, so a kill and its drop pickup can finish past the
        // 30 s hold. A new dispatch must start inside the hold.
        let already = active
            .decision_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .is_some_and(|id| self.last_hunt_dispatch_logged.as_deref() == Some(id));
        if !already && now.saturating_sub(active.started_at) >= Duration::from_secs(30) {
            return None;
        }
        let nearest = self
            .menu_state
            .animals
            .iter()
            .filter_map(|a| a["distance"].as_f64())
            .min_by(|a, b| a.total_cmp(b))
            .map(|d| d as f32);
        let animal = match nearest {
            Some(distance) if distance <= 48. => distance,
            // After a kill no live animal remains, but the drops still
            // need the executor. Only an already dispatched trip may
            // continue without one.
            _ if already => 0.,
            _ => return None,
        };
        let home = self.menu_state.home_distance.unwrap_or(0.);
        let needed = (animal + home) / 2. + 60.;
        self.seconds_until_dusk
            .is_some_and(|left| left >= needed)
            .then_some(animal)
    }

    /// Run the held hunt executor in place of the home route for one tick.
    /// The caller re-checks the gate each tick, so a hostile within 8 m,
    /// health at or below half, dusk or night stops the dispatch at once
    /// and the survival owners keep the tick. The home route stays active
    /// and resumes through its interrupted-route path after the hunt ends.
    fn dispatch_held_hunt_under_home_route(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
        animal_distance: f32,
    ) -> bool {
        let Some(active) = self.active_decision.clone() else {
            return false;
        };
        if self.home_route_interrupted_at.is_none() {
            self.home_route_interrupted_at = Some(now);
        }
        let dispatch_key = active.decision_id.clone().unwrap_or_default();
        if self.last_hunt_dispatch_logged.as_deref() != Some(dispatch_key.as_str()) {
            self.last_hunt_dispatch_logged = Some(dispatch_key);
            self.events.push(serde_json::json!({
                "kind": "hunt_trip_dispatched_under_home_route",
                "displaced": "home_route",
                "active_choice": active.choice.as_str(),
                "decision_id": active.decision_id.clone(),
                "health": self.health_fraction,
                "animal_distance": animal_distance,
                "home_distance": self.menu_state.home_distance,
                "seconds_until_dusk": self.seconds_until_dusk,
            }));
            tracing::info!(
                active_choice = active.choice.as_str(),
                animal_distance,
                "Dispatched a held hunt trip under the home route"
            );
        }
        match self.execute_food_choice(
            &active, stream, collisions, player, feet, now, route_blocked,
        ) {
            hunt::FoodChoiceStep::Succeeded => {
                self.active_decision = None;
                let mut done = active;
                done.succeeded = true;
                self.menu_outcomes
                    .push(self.decision_record(&done, "succeeded", None, player));
            }
            hunt::FoodChoiceStep::Failed(reason) => {
                if let menu::MenuOutcome::Finished(record) =
                    self.finish_decision(reason, now, stream, player, feet)
                {
                    self.menu_outcomes.push(record);
                }
            }
            hunt::FoodChoiceStep::Active => {}
        }
        true
    }

    /// Centre of an area of repeated deaths the player has not yet left.
    pub fn unsafe_area(&self) -> Option<[f32; 3]> {
        self.death_nest.filter(|_| !self.death_nest_reached)
    }

    /// Re-arm a marked nest's breakout after repeated deaths: a relocation
    /// marked reached must not keep suppressing it once the player dies back
    /// inside the cluster.
    pub(in crate::play) fn rearm_death_nest(&mut self) {
        self.death_nest_reached = false;
    }

    /// Final relocation goal for a marked nest: safer ground,
    /// left radially first, travelled in fixed reachable legs.
    fn nest_goal(
        &mut self,
        terrain: Option<(&WorldStream, &gameplay::movement::PhysicsCollisionRegistries)>,
        nest: [f32; 3],
        feet: [f32; 3],
        nest_distance: f32,
    ) -> [f32; 3] {
        let clear_of_nest = |p: [f32; 3]| (p[0] - nest[0]).hypot(p[2] - nest[2]) > 40.;
        // A leg must stand on real ground; keep the unvalidated point only when
        // there is no terrain to check against.
        let snap = |point: [f32; 3]| match terrain {
            Some((stream, collisions)) => {
                health::relocation_standing_cell(stream, collisions, point)
            }
            None => Some(point),
        };
        let goal = self
            .shelter
            .as_ref()
            .map(|site| site.center())
            .filter(|center| clear_of_nest(*center))
            .or_else(|| {
                self.safe_exit
                    .map(|(_, position)| position)
                    .filter(|position| clear_of_nest(*position))
            })
            .or_else(|| {
                self.wood_site
                    .map(|(_, position)| position)
                    .filter(|position| clear_of_nest(*position))
            })
            .unwrap_or_else(|| {
                // Snap the fallback heading to eight compass
                // points: recomputing it from the bot's exact
                // position every tick swung the goal (and
                // cleared the route) whenever it crossed the
                // nest centre.
                let away = [feet[0] - nest[0], feet[2] - nest[2]];
                let length = away[0].hypot(away[1]);
                let direction = if length > 1. {
                    let angle = (away[1]).atan2(away[0]);
                    let snapped =
                        (angle / (std::f32::consts::PI / 4.)).round() * (std::f32::consts::PI / 4.);
                    [snapped.cos(), snapped.sin()]
                } else {
                    [-0.7, 0.7]
                };
                let heading = [
                    nest[0] + direction[0] * 80.,
                    feet[1],
                    nest[2] + direction[1] * 80.,
                ];
                snap(heading).unwrap_or(feet)
            });
        // Leave radially first: from inside the nest, the
        // direct line to the shelter crosses the whole death
        // cluster, and the bot died crossing it. Head straight
        // away from the centre until clear of the cluster,
        // then turn toward the real goal.
        let goal = if nest_distance <= 30. {
            let away = [feet[0] - nest[0], feet[2] - nest[2]];
            let toward = [goal[0] - nest[0], goal[2] - nest[2]];
            let direction = nest_exit(away, toward);
            let heading = [
                nest[0] + direction[0] * 42.,
                goal[1],
                nest[2] + direction[1] * 42.,
            ];
            snap(heading).unwrap_or(goal)
        } else {
            goal
        };
        // Travel in reachable legs: the route search only
        // spans a small radius, so a goal eighty blocks out
        // never completes a search and the bot shuffles at
        // the rim on partial routes. A fixed waypoint a leg
        // away completes, then the next leg is chosen.
        // Hold it while it still leads outward: the outward heading flips
        // when the player crosses the centre, and turning back there ran
        // it through the same mobs again.
        let leg = self
            .death_nest_goal
            .filter(|waypoint| {
                let outward =
                    (waypoint[0] - nest[0]).hypot(waypoint[2] - nest[2]) > nest_distance;
                (feet[0] - waypoint[0]).hypot(feet[2] - waypoint[2]) > 6.
                    && (outward
                        || (waypoint[0] - goal[0]).hypot(waypoint[2] - goal[2])
                            < (feet[0] - goal[0]).hypot(feet[2] - goal[2]) + 8.)
            })
            .and_then(|waypoint| snap(waypoint));
        let goal = match leg {
            Some(waypoint) => {
                self.death_nest_goal = Some(waypoint);
                waypoint
            }
            None if (feet[0] - goal[0]).hypot(feet[2] - goal[2]) > RELOCATION_LEG => {
                let toward = [goal[0] - feet[0], goal[2] - feet[2]];
                let length = toward[0].hypot(toward[1]).max(0.1);
                let step = |distance: f32| {
                    [
                        feet[0] + toward[0] / length * distance,
                        goal[1],
                        feet[2] + toward[1] / length * distance,
                    ]
                };
                match snap(step(RELOCATION_LEG))
                    .or_else(|| snap(step(RELOCATION_LEG / 2.)))
                    .or_else(|| snap(feet))
                {
                    Some(waypoint) => {
                        self.death_nest_goal = Some(waypoint);
                        waypoint
                    }
                    None => {
                        self.death_nest_goal = None;
                        goal
                    }
                }
            }
            None => {
                self.death_nest_goal = None;
                goal
            }
        };
        goal
    }

    /// Seconds since the gear last recorded material progress.
    /// The brain keys its unproductive-wandering rule on this: the
    /// bot can move for minutes without gaining anything.
    pub fn progress_age(&self, now: Duration) -> u64 {
        now.saturating_sub(self.real_progress_at).as_secs()
    }

    /// Advance the real-progress clock only on actual campaign, inventory or
    /// position gain. Interrupts (water, fighting, fleeing, tunnel hops) must
    /// not reset it, and eating consumed food alone is not progress.
    fn observe_real_progress(&mut self, player: &PlayerState, feet: [f32; 3], now: Duration) {
        let counters = [
            self.campaign.done as u64,
            self.campaign.kit_done as u64,
            self.campaign.home_done as u64,
            self.campaign.monument_placed as u64,
            super::gear::menu::inventory_snapshot(player)
                .values()
                .map(|n| u64::from(*n))
                .sum(),
        ];
        let moved = (feet[0] - self.real_progress_anchor[0])
            .hypot(feet[2] - self.real_progress_anchor[2]);
        let gained = counters
            .iter()
            .zip(self.real_progress_counters)
            .any(|(a, b)| *a > b);
        if gained || moved >= 3.0 {
            self.real_progress_at = now;
            self.real_progress_anchor = feet;
            self.real_progress_counters = counters;
        }
    }

    /// Candidate options offered to the Manders brain this tick.
    /// `continue` always comes first and means the local rules keep
    /// their own choice; the rest are the flip-prone decisions the
    /// brain is learning to rank. Execution stays in this gear: the
    /// brain only names an option id from this list.
    /// Cells of the bot's own refuge (its door, fixtures and cavity)
    /// and the plugs it placed in `dimension`. They are placed blocks,
    /// but not another player's structure, so structure checks exempt
    /// them.
    pub(super) fn own_structure_cells(&self, dimension: i32) -> Vec<[i32; 3]> {
        let plugs = self
            .own_plugs
            .iter()
            .filter(|(d, _)| *d == dimension)
            .map(|(_, p)| *p);
        match &self.shelter {
            Some(site) => site
                .cavity
                .iter()
                .copied()
                .chain([
                    site.mouth,
                    [site.mouth[0], site.mouth[1] + 1, site.mouth[2]],
                ])
                .chain(self.camp.owned.iter().map(|(p, _)| *p))
                .chain(plugs)
                .collect(),
            None => plugs.collect(),
        }
    }

    /// A hostile stands in room 0's cavity or corridor, including the cell
    /// above its feet. The door mouth and its head are excluded: a mob pressed
    /// against the outside face of a shut door is not inside the room and must
    /// not suppress the in-refuge sword craft. Used to keep that craft from
    /// running while the room is actually breached.
    fn hostile_in_room(&self, site: &shelter::Shelter) -> bool {
        let mouth = site.mouth;
        let head = [mouth[0], mouth[1] + 1, mouth[2]];
        let mut room_cells: Vec<[i32; 3]> = site.cavity.to_vec();
        for d in 1..=shelter::ROOM_DEPTH {
            for h in 0..2 {
                room_cells.push(site.cell(d, h, 0));
            }
        }
        room_cells.retain(|cell| *cell != mouth && *cell != head);
        self.menu_state.threats.iter().any(|t| {
            let Some(pos) = t["position"].as_array() else {
                return false;
            };
            let (Some(mx), Some(my), Some(mz)) = (
                pos.first().and_then(|v| v.as_f64()),
                pos.get(1).and_then(|v| v.as_f64()),
                pos.get(2).and_then(|v| v.as_f64()),
            ) else {
                return false;
            };
            let cell = [mx.floor() as i32, my.floor() as i32, mz.floor() as i32];
            room_cells.contains(&cell)
                || room_cells.contains(&[cell[0], cell[1] + 1, cell[2]])
        })
    }

    /// A refuge is remembered and the home around it is not finished.
    fn home_unfinished(&self) -> bool {
        self.shelter.is_some() && self.campaign.home_done < 5
    }

    pub fn manders_candidates(&mut self, feet: [f32; 3]) -> Vec<serde_json::Value> {
        let mut out = vec![serde_json::json!({
            "id": "continue",
            "reason": self.objective_reason,
            "goal": self.goal,
        })];
        // Travel is not on offer to an unarmed player at night, nor a long
        // trip home by day before it has wood for a weapon.
        if let Some(site) = self
            .shelter
            .as_ref()
            .filter(|_| !self.bare_night && !self.wood_first)
        {
            if !self.in_closed_refuge && !site.contains(feet) {
                out.push(serde_json::json!({
                    "id": "return_home",
                    "reason": "Return to the remembered refuge",
                    "goal": site.center(),
                }));
            }
        }
        let mut relocate_offered = self.bare_night;
        if let Some(nest) = self.death_nest.filter(|_| !self.bare_night) {
            let nest_distance = (feet[0] - nest[0]).hypot(feet[2] - nest[2]);
            if !self.death_nest_reached && nest_distance <= 64. {
                let goal = self.nest_goal(None, nest, feet, nest_distance);
                out.push(serde_json::json!({
                    "id": "relocate",
                    "reason": "Leave the death nest for safer ground",
                    "goal": goal,
                }));
                relocate_offered = true;
            }
        }
        // The learned exit is the one gap in the built crater
        // ring a previous life actually walked out of. Offering
        // it as the relocate goal lets the brain break a stalled
        // home trip by leaving the crater first, instead of
        // pacing the shelter-side wall.
        if !relocate_offered && !self.home_unfinished() {
            if let Some((_, exit)) = self.safe_exit {
                if (feet[0] - exit[0]).hypot(feet[2] - exit[2]) > 12. {
                    out.push(serde_json::json!({
                        "id": "relocate",
                        "reason": "Head for the learned exit from the crater",
                        "goal": exit,
                    }));
                }
            }
        }
        if self.hide.is_none() {
            out.push(serde_json::json!({
                "id": "hide",
                "reason": "Dig in and seal against the swarm",
                "goal": null,
            }));
        }
        if self.brain_food_candidates {
            self.append_food_candidates(&mut out);
        }
        out
    }

    /// Food-oriented choices the brain can pick when hunger or health is low.
    /// Only the brain's accepted ids are offered: `continue` means forage,
    /// `relocate` leaves for ground with food, and `return_home` uses the
    /// home stash. Every choice is executed by the existing local skills.
    fn append_food_candidates(&mut self, out: &mut Vec<serde_json::Value>) {
        let low_health = self.health_fraction.is_some_and(|h| h < 1.0);
        let stash_food = self
            .camp
            .stored
            .iter()
            .any(|(id, n)| *n > 0 && health::reserve_food(id));
        if low_health || stash_food {
            self.forage_candidate = true;
            if let Some(first) = out.first_mut() {
                first["reason"] = serde_json::json!(
                    "Forage or harvest nearby natural food to restore hunger and health"
                );
            }
        } else {
            self.forage_candidate = false;
        }
        if !out
            .iter()
            .any(|c| c.get("id").and_then(|v| v.as_str()) == Some("relocate"))
        {
            let goal = self.food_relocation.or_else(|| {
                self.safe_exit
                    .filter(|(dim, _)| *dim == 0)
                    .map(|(_, p)| p)
            });
            out.push(serde_json::json!({
                "id": "relocate",
                "reason": "Leave this area for ground with food and a walkable route",
                "goal": goal,
            }));
            self.relocate_candidate_goal = goal;
        } else {
            self.relocate_candidate_goal = None;
        }
    }

    pub(super) fn selected_tree(&self) -> Option<[i32; 3]> {
        self.tree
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
        tree_route_block: Option<(u8, bool)>,
        prefer_refuge: bool,
        tick: Option<u64>,
        sites: &serde_json::Value,
    ) {
        self.excavation_safe = excavation_safe;
        self.spawn_death_zone = sites["deaths"].as_array().and_then(|arr| {
            let mut sx = 0f32;
            let mut sy = 0f32;
            let mut sz = 0f32;
            let mut total = 0u32;
            for entry in arr {
                let a = entry.as_array()?;
                let (Some(x), Some(y), Some(z), Some(count)) = (
                    a.first()?.as_f64(),
                    a.get(1)?.as_f64(),
                    a.get(2)?.as_f64(),
                    a.get(3)?.as_u64(),
                ) else {
                    continue;
                };
                if (-120.0..=-90.0).contains(&x) && (-30.0..=18.0).contains(&z) && y <= 58. && count >= 2 {
                    let w = count as f32;
                    sx += x as f32 * w;
                    sy += y as f32 * w;
                    sz += z as f32 * w;
                    total += count as u32;
                }
            }
            (total >= 6).then_some([sx / total as f32, sy / total as f32, sz / total as f32])
        });
        self.brain_food_candidates =
            std::env::var_os("POULYGON_BRAIN_FOOD").is_some_and(|v| v == "1");
        self.observe_real_progress(player, feet, now);
        self.holding_now = false;
        self.door_hands_off = false;
        let travelling_to_work = self.goal.is_some() && !self.digging;
        self.mine = None;
        self.mine_exact = false;
        self.use_block = None;
        self.use_face = None;
        self.pathfind_natural_cut = false;
        self.staying_home = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.pathfind_close = false;
        self.placing_table = false;
        self.placing_bed = false;
        self.placing_fixture = None;
        self.using_bed = false;
        self.eating = false;
        self.hunt_target = None;
        self.goal = None;
        if let Some(site) = self.shelter.as_mut()
            && !site.established
            && site.dimension == stream.current_dimension()
            && site.has_door(stream, collisions)
        {
            site.established = true;
        }
        if alive {
            self.refresh_bed(stream, collisions, feet, now);
        }
        self.relocate_distant_unexpanded_refuge(now);
        self.in_closed_refuge = self.shelter.as_ref().is_some_and(|s| {
            let feet_cell = feet.map(|v| v.floor() as i32);
            let inside = feet_cell != s.mouth
                && (s.contains(feet) || feet_cell == s.cell(1, 0, 0));
            inside
                && (s.closed_door(stream, collisions)
                    || (!self.home_adopted_now() && s.plugged_doorway(stream, collisions)))
        });
        match self.shelter.as_ref() {
            None => self.shelter_habitable = false,
            Some(_) if self.home_adopted_now() => self.shelter_habitable = true,
            Some(site)
                if site.dimension == stream.current_dimension()
                    && site.loaded(stream, collisions) =>
            {
                self.shelter_habitable = site.intact_shell(stream, collisions)
                    && (site.room_clear(stream, collisions) || self.walled_in);
            }
            Some(site) if site.dimension != stream.current_dimension() => {
                self.shelter_habitable = false;
            }
            Some(_) => {}
        }
        // The same rule as for local work below. With dusk left out here, the
        // menu offered a night stay at dusk that ended as soon as it began.
        // Hold sealed pockets through after_dawn too so the player waits for
        // full daylight instead of exiting at first light into unburned mobs.
        self.dark = prefer_refuge
            || self.dusk_near
            || (self.after_dawn
                && (self.in_closed_refuge || self.pocket_holding_sealed() || self.covered()));
        if alive {
            if self
                .respawn_cave_until
                .is_some_and(|until| now >= until || self.at_home(feet))
            {
                self.respawn_cave_until = None;
            }
            if !self.expedition_wants_tick()
                && self.restore_home_at_day(stream, collisions, player, feet, now)
            {
                return;
            }
            if self.dark || self.dusk_near {
                self.fill_gather_until = None;
            } else if self.fill_gather_until.is_none()
                && now >= self.shell_repair_after
                && self.at_home(feet)
                && repair::fill_material_shell(player).is_none()
                && self.repair.is_none()
                && self.shelter.as_ref().is_some_and(|s| {
                    s.dimension == stream.current_dimension()
                        && s.loaded(stream, collisions)
                        && !s.shell_holes(stream, collisions).is_empty()
                })
            {
                self.fill_gather_until = Some(now + Duration::from_secs(45));
            }
            let daylight_respawn_route = !self.dark
                && self.respawn_cave_until.is_some()
                && !self.menu_state.threats.iter().any(|t| {
                    t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
                });
            // A death-drop return or the committed walk into room 0 keeps the
            // tick over fill gathering: gathering fill beside home once stole
            // the whole walk home, so the drops despawned before the player
            // reached them. Fill gathering resumes once the return is done.
            let return_owns_tick = self.lost_drops_open(stream.current_dimension())
                || self.home_route_active
                || self.active_decision.as_ref().is_some_and(|a| a.choice == "go_home");
            if !daylight_respawn_route && !return_owns_tick && !self.expedition_wants_tick() {
                if !self.dark
                    && !self.dusk_near
                    && self.gather_fill_step(stream, collisions, player, feet, now)
                {
                    return;
                }
                self.respawn_fill_step(stream, collisions, player, feet, now);
            }
            if !self.dark && !self.dusk_near && !self.expedition_wants_tick() {
                if self.home_shell_repair_if_due(stream, collisions, player, feet, now) {
                    return;
                }
                if self.repair.is_none()
                    && self.at_home(feet)
                    && !self.active_decision.as_ref().is_some_and(|a| {
                        matches!(
                            a.choice.as_str(),
                            "sleep_in_bed" | "rest" | "fight" | "flee" | "place_bed"
                        )
                    })
                    && self.shell_repair_due(stream, collisions, player, feet, now)
                {
                    return;
                }
            }
            if self.at_home(feet)
                && !self.expedition_wants_tick()
                && (self.dusk_near
                    || self.dark
                    || now >= self.camp.store_due
                    || self.daytime_bed_stash_due(player))
                && !self.active_decision.as_ref().is_some_and(|a| {
                    matches!(a.choice.as_str(), "place_bed" | "sleep_in_bed")
                })
                && self.repair.is_none()
                && self.fill_gather_until.is_none()
            {
                // Storage never holds the tick against a threat. The
                // R100 attacker death ran 712 of 722 observations under
                // "Returning to home storage" while a remembered player
                // attacker beat the player beside room 0, because this
                // call had no threat check and returns before the flee,
                // combat, home-route and get-safe owners. Yield while a
                // hostile is within 16 blocks, a player attacker is
                // listed or remembered, or damage landed in the last
                // 5 seconds, and log the yield once per cause.
                let yield_reason = if self.menu_state.threats.iter().any(|t| {
                    t["kind"].as_str() == Some("player")
                }) || self.last_damage.as_ref().is_some_and(|(source, at)| {
                    source.as_deref().is_some_and(|name| !name.is_empty())
                        && now.saturating_sub(*at) <= Duration::from_secs(60)
                }) {
                    Some("player_attacker_close")
                } else if self.menu_state.threats.iter().any(|t| {
                    t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
                }) {
                    Some("hostile_close")
                } else if self.last_damage.as_ref().is_some_and(|(_, at)| {
                    now.saturating_sub(*at) <= Duration::from_secs(5)
                }) {
                    Some("recent_damage")
                } else if (self.dusk_near || self.dark)
                    && !self.in_closed_refuge
                    && self.shelter.is_some()
                    && self.home_center().is_some_and(|home| {
                        (feet[0] - home[0]).hypot(feet[2] - home[2]) <= 20.
                    })
                {
                    // Beside the room at dusk, storage and the dusk
                    // return share the at-home ring, and storage runs
                    // first (R102: "Returning to home storage" on all
                    // 458 dusk observations while the return never
                    // armed). Yield so the return takes the tick.
                    Some("dusk_return")
                } else {
                    None
                };
                if let Some(reason) = yield_reason {
                    if self.last_stores_yield_reason.as_deref() != Some(reason) {
                        self.last_stores_yield_reason = Some(reason.to_owned());
                        self.events.push(serde_json::json!({
                            "kind": "storage_yielded_to_threat",
                            "reason": reason,
                            "displaced": "manage_stores",
                            "position": feet,
                        }));
                        tracing::info!(
                            reason,
                            "Storage yielded the tick to a close threat"
                        );
                    }
                } else {
                    self.last_stores_yield_reason = None;
                    self.camp.deposit_done = false;
                    if self.manage_stores(stream, collisions, player, feet, now) {
                        return;
                    }
                }
            }
        }
        self.refresh_own_table(stream, collisions, feet, now);
        // Passive execution state upkeep (no choice override): keep stillness,
        // escape patience timestamps, flooded-shaft cleanup, and stock logs
        // accurate while neural choices execute.
        match self.still {
            Some((at, _))
                if (feet[0] - at[0]).hypot(feet[2] - at[2]) > 0.75
                    || (feet[1] - at[1]).abs() > 0.4 =>
            {
                self.still = Some((feet, now));
            }
            None => self.still = Some((feet, now)),
            _ => {}
        }
        let escaping_edge = escaping && !self.was_escaping;
        self.was_escaping = escaping;
        if escaping_edge {
            self.escape_since = Some(now);
        } else if !escaping {
            self.escape_since = None;
        }
        self.recovery.check_swim_escape(feet, now);
        self.leave_flooded_shaft(in_water, feet, now);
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
        // Sleep owns the tick before any plug, cover, recovery, defence,
        // brain or camp work can act on the player.
        if self.update_sleep(stream, feet, now) {
            return;
        }
        // One session check before any recovery, breakout, gathering or
        // brain choice may cut or move: a restart must not dig out of its
        // own closed shaft while the player is still inside it.
        self.check_pending_plug(stream, collisions, now);
        self.last_tick = tick;
        if alive {
            self.watch_prey(stream, collisions, player, feet, now);
            self.watch_lost_drops(stream, player, feet, now);
            self.end_distant_hide(feet, now);
        }
        self.take_brain_decision(stream, feet, now, alive, tick);
        if alive {
            self.clear_stale_home_block(feet, now);
        }
        if self.enabled
            && alive
            && self.tick_basin_escape(stream, collisions, player, feet, now, alive)
        {
            return;
        }
        let creeper_within = |limit: f64| {
            self.menu_state.threats.iter().any(|t| {
                t["kind"].as_str().is_some_and(|k| k.contains("creeper"))
                    && t["distance"].as_f64().unwrap_or(f64::MAX) <= limit
            })
        };
        if creeper_within(6.) {
            self.creeper_close_latched = true;
        } else if !creeper_within(8.) {
            self.creeper_close_latched = false;
        }
        let close_creeper = self.creeper_close_latched;
        // While the doorway owner is plugging, its own plug block can
        // make room_clear false for a tick; that must not end the
        // enter-home hold and hand the tick to flee mid-plug (R105:
        // flee took over 50 ms after the lower plug block and moved
        // the player toward the breach).
        let enter_home_now = (self.dark || self.dusk_near)
            && !close_creeper
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == stream.current_dimension()
                    && (site.room_clear(stream, collisions)
                        || self.doorway_approach_under_way(now))
                    && (feet[0] - (site.mouth[0] as f32 + 0.5))
                        .hypot(feet[2] - (site.mouth[2] as f32 + 0.5))
                        <= 12.
            });
        if self.enabled
            && alive
            && !enter_home_now
            && !self.in_closed_refuge
            && self.tick_flee_owner(stream, collisions, player, feet, now, alive)
        {
            return;
        }
        if self.enabled
            && self.tick_idle_hold(feet, now, alive)
        {
            return;
        }
        if self.enabled
            && alive
            && !self.in_closed_refuge
            && self.tick_combat_owner(stream, collisions, player, feet, now, alive)
            && !self.shelter.as_ref().is_some_and(|site| {
                (self.dark || self.dusk_near || self.in_closed_refuge)
                    && site.dimension == stream.current_dimension()
                    && (feet[0] - (site.mouth[0] as f32 + 0.5))
                        .hypot(feet[2] - (site.mouth[2] as f32 + 0.5))
                        <= 25.
            })
        {
            return;
        }
        // Near-home dusk return: within 20 blocks of home at dusk or in
        // the dark, the return takes the tick from gathering and work
        // trips and walks into room 0, instead of planning legs outside
        // until a hostile arrives. A close hostile keeps the tick with
        // the flee and combat owners above.
        if self.enabled
            && alive
            && (self.dusk_near || self.dark)
            && !self.in_closed_refuge
            && !self.landing_fill_under_way(now)
            && !self.doorway_approach_under_way(now)
            && !self.expedition_left_room0()
            && self.shelter.is_some()
            && self.home_center().is_some_and(|home| {
                (feet[0] - home[0]).hypot(feet[2] - home[2]) <= 20.
            })
            && !self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 8.
            })
        {
            // Route to the surface doorstep first. Legs aimed at the
            // room centre from beside or below the hill dig under the
            // floor and stall there, because the room cells refuse
            // digs; the doorstep outside the mouth is the known surface
            // entrance, and the route's own entry takes over from it.
            let doorstep = self.shelter.as_ref().map(|site| {
                let landing = site.cell(-2, 0, 0);
                [
                    landing[0] as f32 + 0.5,
                    landing[1] as f32,
                    landing[2] as f32 + 0.5,
                ]
            });
            if !self.home_route_active {
                self.events.push(serde_json::json!({
                    "kind": "dusk_return_near_home",
                    "position": feet,
                    "home_distance": self.menu_state.home_distance,
                    "seconds_until_dusk": self.seconds_until_dusk,
                    "doorstep": doorstep,
                }));
                tracing::info!(
                    position = ?feet,
                    "Dusk return within 20 blocks of home: entering room 0"
                );
            }
            self.home_route_active = true;
            if let Some(goal) = doorstep {
                let at_doorstep = (feet[0] - goal[0]).hypot(feet[2] - goal[2]) <= 2.5
                    && (feet[1] - goal[1]).abs() <= 2.5;
                if at_doorstep {
                    if self.home_route_goal == Some(goal) {
                        self.home_route_goal = None;
                    }
                } else {
                    self.home_route_goal = Some(goal);
                }
                // When the leg planner has failed the doorstep leg twice,
                // it has no route from the player's ground (the R99 legs
                // failed no_route three times from the east basin, then
                // leg_stalled with the doorstep waypoint rejected). Walk
                // the doorstep directly instead: the movement layer steps
                // and jumps single blocks, which is the ground the leg
                // searches kept rejecting.
                if !at_doorstep && self.home_route_stall_streak >= 2 {
                    // One direct-step episode gets 20 seconds. On R104
                    // night 2 this branch returned every tick for 95 s
                    // (2,203 events) while the player wandered under
                    // the landing, and the doorway owner's 45 s timer
                    // never ran because the route kept the tick. On
                    // timeout the legs and the doorway owner get the
                    // tick back.
                    let since = *self.dusk_direct_step_since.get_or_insert(now);
                    if now.saturating_sub(since) >= Duration::from_secs(20) {
                        self.events.push(serde_json::json!({
                            "kind": "dusk_return_direct_step_timeout",
                            "position": feet,
                            "doorstep": goal,
                            "seconds": now.saturating_sub(since).as_secs(),
                        }));
                        tracing::info!(
                            position = ?feet,
                            "Dusk return direct step timed out: legs and doorway owner resume"
                        );
                        self.dusk_direct_step_since = None;
                        self.home_route_stall_streak = 0;
                    } else {
                        if self.home_route_stall_streak == 2 && self.dusk_direct_step_since == Some(now) {
                            self.events.push(serde_json::json!({
                                "kind": "dusk_return_direct_step",
                                "position": feet,
                                "doorstep": goal,
                                "stall_streak": self.home_route_stall_streak,
                            }));
                            tracing::info!(
                                position = ?feet,
                                doorstep = ?goal,
                                "Dusk return walking the doorstep directly after leg failures"
                            );
                        }
                        self.goal = Some(goal);
                        return;
                    }
                } else {
                    self.dusk_direct_step_since = None;
                }
            }
            if self.tick_home_route(stream, collisions, player, feet, now, alive) {
                return;
            }
        }
        // A held hunt takes this tick from the home route only in safe
        // daylight with a loaded animal in reach of a return before dusk.
        // Flee and combat owners above keep the tick when a threat is
        // close, and the gate drops the dispatch on the tick any of its
        // conditions fail.
        if self.enabled
            && alive
            && self.home_route_active
            && let Some(animal_distance) = self.held_hunt_animal_distance(now)
            && self.dispatch_held_hunt_under_home_route(
                stream,
                collisions,
                player,
                feet,
                now,
                route_blocked,
                animal_distance,
            )
        {
            return;
        }
        if self.enabled
            && alive
            && self.tick_home_route(stream, collisions, player, feet, now, alive)
        {
            return;
        }
        if self.enabled
            && alive
            && self.tick_get_safe(stream, collisions, player, feet, now, alive)
        {
            // A served eat decision must still reach its executor while the
            // sealed pocket owns the tick. Otherwise every re-served eat
            // expires at its 60 s timeout with the food still carried. Only
            // dispatch once the hold is sealed and no dig, use or walk goal
            // is active, so equipping food cannot replace a dig tool mid-dig
            // or reset a walk_to_ground path.
            if (self.pocket_holding_sealed() || self.in_closed_refuge || self.covered())
                && self.goal.is_none()
                && self.mine.is_none()
                && self.use_block.is_none()
                && let Some(active) = self.active_decision.clone()
                && active.choice == "eat"
            {
                match self.execute_food_choice(
                    &active, stream, collisions, player, feet, now, route_blocked,
                ) {
                    hunt::FoodChoiceStep::Succeeded => {
                        self.active_decision = None;
                        let mut done = active;
                        done.succeeded = true;
                        self.menu_outcomes
                            .push(self.decision_record(&done, "succeeded", None, player));
                    }
                    hunt::FoodChoiceStep::Failed(reason) => {
                        if let menu::MenuOutcome::Finished(record) =
                            self.finish_decision(reason, now, stream, player, feet)
                        {
                            self.menu_outcomes.push(record);
                        }
                    }
                    hunt::FoodChoiceStep::Active => {}
                }
            }
            // A served craft decision must also reach its executor while the
            // closed home owns the tick, or the player stays unarmed behind a
            // shut door or dirt plug with the planks and home table needed for
            // a sword or breakout pickaxe. Only a wooden sword or wooden
            // pickaxe may be crafted here, and only inside a verified closed
            // refuge (shut door or dirt-plugged doorway) at an already
            // reachable indoor table: the craft never opens the door, never
            // stages a room entry and never sends a goal outside the room.
            let craft_table = (self.doorway_breakout.is_none()
                && !self.doorway_plug_active
                && self.in_closed_refuge)
                .then(|| self.shelter.as_ref())
                .flatten()
                .filter(|site| {
                    let plugged =
                        !self.home_adopted_now() && site.plugged_doorway(stream, collisions);
                    let closed_or_plugged = site.closed_door(stream, collisions) || plugged;
                    let sealed_habitable = self.shelter_habitable || plugged;
                    site.dimension == stream.current_dimension()
                        && closed_or_plugged
                        && sealed_habitable
                        && site.intact_shell(stream, collisions)
                })
                .and_then(|site| {
                    let table =
                        self.known_crafting_table(stream, collisions, feet, self.menu_state.home, now)?;
                    let reachable = site.contains([
                        table[0] as f32 + 0.5,
                        table[1] as f32,
                        table[2] as f32 + 0.5,
                    ]) && crafting::table::can_interact_block(stream, collisions, feet, table);
                    (reachable && !self.hostile_in_room(site)).then_some(table)
                });
            if craft_table.is_some()
                && self.goal.is_none()
                && self.mine.is_none()
                && self.use_block.is_none()
                && let Some(active) = self.active_decision.clone()
                && active.choice == "craft"
                && matches!(
                    active.params.get("item").and_then(|v| v.as_str()),
                    Some("minecraft:wooden_sword" | "minecraft:wooden_pickaxe")
                )
            {
                match self.execute_craft_choice(
                    stream, collisions, player, feet, &active, route_blocked, now,
                ) {
                    Ok(true) => {
                        self.active_decision = None;
                        let mut done = active;
                        done.succeeded = true;
                        self.menu_outcomes
                            .push(self.decision_record(&done, "succeeded", None, player));
                    }
                    Ok(false) => {}
                    Err(reason) => {
                        if let menu::MenuOutcome::Finished(record) =
                            self.finish_decision(reason, now, stream, player, feet)
                        {
                            self.menu_outcomes.push(record);
                        }
                    }
                }
            }
            return;
        }
        if !alive {
            self.expedition_death_seen = true;
            self.survival = Default::default();
        } else if self.run_survival(stream, collisions, player, feet, now, route_blocked) {
            return;
        }
        if alive
            && self.ready_outfit(stream, player, stream.local_player_runtime_id(), now, escaping)
        {
            return;
        }
        if alive
            && self.active_decision.is_some()
            && self.ready_hotbar(player, stream.local_player_runtime_id(), now, escaping)
        {
            self.note("Keeping primary weapon and tools ready in the hotbar");
            return;
        }
        if alive
            && self
                .active_decision
                .as_ref()
                .is_some_and(|active| self.trip_must_end(stream, collisions, active, feet))
        {
            self.clear_pathfind_flags();
            if let menu::MenuOutcome::Finished(record) =
                self.finish_decision("too_late_in_day", now, stream, player, feet)
            {
                self.menu_outcomes.push(record);
            }
            return;
        }
        if alive
            && self
                .active_decision
                .as_ref()
                .is_some_and(|active| {
                    matches!(
                        active.choice.as_str(),
                        "explore"
                            | "follow_route"
                            | "build_shelter"
                            | "gather_wood"
                            | "hunt_animals"
                            | "forage_food"
                            | "collect_drops"
                            | "mine"
                            | "work_on_monument"
                    )
                })
            && {
                let active = self.active_decision.as_ref();
                let choice = active.map(|a| a.choice.as_str()).unwrap_or_default();
                let goal = active.and_then(|active| {
                    let a = active.params.get("goal")?.as_array()?;
                    Some([
                        a.first()?.as_f64()? as f32,
                        a.get(1)?.as_f64()? as f32,
                        a.get(2)?.as_f64()? as f32,
                    ])
                });
                let food_need = self.menu_state.hunger.is_some_and(|h| h < 0.35)
                    && count(player, health::edible_food) == 0;
                let day_material = !self.dark
                    && !self.menu_state.threats.iter().any(|t| {
                        t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
                    })
                    && (choice == "gather_wood"
                        || (choice == "hunt_animals"
                            && active
                                .and_then(|a| a.params.get("kind"))
                                .and_then(serde_json::Value::as_str)
                                == Some("bed_wool"))
                        || (food_need
                            && (choice == "forage_food"
                                || (choice == "hunt_animals"
                                    && active
                                        .and_then(|a| a.params.get("kind"))
                                        .and_then(serde_json::Value::as_str)
                                        != Some("bed_wool")))));
                if self.daylight_wool_target(
                    &self.menu_state, choice,
                    active.and_then(|a| a.params.get("source")).and_then(serde_json::Value::as_str),
                    goal,
                ) {
                    false
                } else if day_material {
                    self.outside_material_radius(feet, goal)
                } else {
                    self.outside_day_home_radius(feet, goal)
                }
            }
        {
            // A hunt goal inside the material radius can fall outside the
            // 40-block day radius only because a hostile within 16 blocks
            // withdrew the material allowance. The offer used the material
            // radius, so failing the trip on that flicker teaches the brain
            // that a served hunt died at the door. Hold the trip instead:
            // the decision keeps its tick, the executor stays put while
            // the hostile is close, and the trip resumes or times out on
            // its own bound once the threat clears.
            let hunt_goal = self.active_decision.as_ref().and_then(|active| {
                let a = active.params.get("goal")?.as_array()?;
                Some([
                    a.first()?.as_f64()? as f32,
                    a.get(1)?.as_f64()? as f32,
                    a.get(2)?.as_f64()? as f32,
                ])
            });
            if self
                .active_decision
                .as_ref()
                .is_some_and(|active| {
                    matches!(active.choice.as_str(), "hunt_animals" | "forage_food")
                })
                && hunt_goal.is_some_and(|goal| self.within_material_radius(goal))
            {
                let decision_id = self
                    .active_decision
                    .as_ref()
                    .and_then(|active| active.decision_id.clone());
                if self.last_radius_hold_logged != decision_id {
                    self.last_radius_hold_logged = decision_id.clone();
                    self.events.push(serde_json::json!({
                        "kind": "hunt_trip_radius_hold",
                        "active_choice": self.active_decision.as_ref().map(|a| a.choice.clone()),
                        "decision_id": decision_id,
                        "goal": hunt_goal,
                        "home_distance": self.menu_state.home_distance,
                    }));
                    tracing::info!(
                        ?hunt_goal,
                        "Holding a hunt trip inside the material radius while a close hostile holds the day radius"
                    );
                }
                self.note("Holding a hunt trip until the close hostile clears");
                return;
            }
            self.clear_pathfind_flags();
            if let menu::MenuOutcome::Finished(record) =
                self.finish_decision("outside_day_radius", now, stream, player, feet)
            {
                self.menu_outcomes.push(record);
            }
            return;
        }
        if alive {
            let hostile_close = self.menu_state.threats.iter().any(|t| {
                t["distance"].as_f64().unwrap_or(f64::MAX) <= 16.
            });
            if self.dark || escaping || hostile_close {
                self.log_night_trip_suppression(now, feet, escaping, hostile_close);
            } else {
                self.auto_bed_wool_mission(stream, collisions, player, feet, now);
                self.auto_bed_mission(stream, collisions, player, feet, now);
                self.home_door_mission(stream, collisions, player, feet, now);
                self.home_chest_mission(stream, collisions, player, feet, now);
                self.home_wood_mission(stream, collisions, player, feet, now);
                if !self.camp.bed_registered
                    && count(player, crate::play::gear::crafting::is_bed) > 0
                {
                    self.log_bed_trip_priority(feet, now);
                }
            }
        }
        if alive
            && self.health_fraction.unwrap_or(1.) <= 0.3
            && self.active_decision.as_ref().is_some_and(|active| {
                matches!(
                    active.choice.as_str(),
                    "gather_wood" | "explore" | "mine" | "work_on_monument"
                )
            })
        {
            self.clear_pathfind_flags();
            if let menu::MenuOutcome::Finished(record) =
                self.finish_decision("critical_health", now, stream, player, feet)
            {
                self.menu_outcomes.push(record);
            }
        }
        if alive
            && self
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "gather_wood")
        {
            match self.collect2_choice(stream, collisions, player, feet, now) {
                menu::MenuOutcome::Finished(record) => {
                    self.menu_outcomes.push(record);
                    return;
                }
                menu::MenuOutcome::Active => return,
                menu::MenuOutcome::None => {}
            }
        }
        if alive
            && self.active_decision.as_ref().is_some_and(|active| {
                matches!(
                    active.choice.as_str(),
                    "gather_wood" | "go_home" | "place_bed" | "follow_route" | "flee" | "explore"
                )
            })
        {
            match self.pathfind_brain_choice(stream, collisions, player, feet, now) {
                menu::MenuOutcome::Finished(record) => {
                    self.menu_outcomes.push(record);
                    return;
                }
                menu::MenuOutcome::Active => return,
                menu::MenuOutcome::None => {}
            }
        }
        if alive && self.active_decision.is_some() {
            if let menu::MenuOutcome::Finished(record) = self.execute_brain_choice(
                stream,
                collisions,
                player,
                feet,
                now,
                escaping,
                retreat_goal,
                route_blocked,
                sites,
            ) {
                self.menu_outcomes.push(record);
            }
            return;
        }
        if self.enabled
            && alive
            && self.resume_sealed_cover(stream, collisions, player, feet, now)
        {
            return;
        }
        // A committed ledge exit owns the goal until the player lands;
        // ordinary recovery and gathering must not replace it mid-fall.
        self.advance_ledge_exit(stream, collisions, feet, now);
        let marked_walk = self.ledge_walk_while_escaping();
        let walk_interrupted = !alive
            || (escaping && !marked_walk)
            || self.dark
            || self.dusk_near
            || self.eating
            || self.waiting_in_cover()
            || self.in_closed_refuge;
        if walk_interrupted {
            self.end_ledge_walk_for(feet, now);
        } else if marked_walk
            && self
                .hurt_at
                .is_some_and(|at| at > self.ledge_walk.as_ref().map_or(now, |w| w.since))
        {
            self.end_ledge_walk_for(feet, now);
        } else {
            self.advance_ledge_walk(stream, collisions, feet, now);
        }
        if escaping
            && self.ledge_exit.is_some_and(|exit| {
                feet[1] > exit.from[1] - 0.5
                    && (!exit.while_escaping
                        || self
                            .hurt_at
                            .is_some_and(|at| at > exit.since))
            })
        {
            // A threat before the fall: the ordinary escaping branch below
            // owns the tick, so the exit must not keep the deep-hole guard
            // off while the flee route steers. Not an exhausted try.
            self.ledge_exit = None;
            self.events.push(serde_json::json!({
                "kind": "ledge_exit_ended", "reason": "fleeing", "position": feet,
            }));
        }
        self.note_ledge_confinement(
            stream,
            collisions,
            feet,
            now,
            alive,
            self.waiting_craft.is_some(),
            self.waiting_in_cover(),
            self.in_closed_refuge,
        );
        let escape_search = escaping
            && self.ledge_confinement(now) >= 30
            && !self.dark
            && !self.dusk_near
            && self
                .hurt_at
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(30));
        if self.ledge_exit.is_none()
            && self.ledge_walk.is_none()
            && (!escaping || escape_search)
            && self.ledge_confinement(now) >= 30
        {
            // Thirty seconds confined to a built ledge gets one verified
            // daylight exit; pacing across the ledge does not reset it.
            self.try_ledge_exit(stream, collisions, feet, now, escape_search);
        }
        if let Some(exit) = self.ledge_exit {
            self.goal = Some(exit.to);
            self.pursue(Objective::Escape, "Stepping off a built ledge");
            return;
        }
        if self.ledge_walk.is_some() {
            self.goal = self.ledge_walk_step();
            self.pursue(Objective::Escape, "Walking to a platform cell with a safe drop");
            return;
        }
        self.securing_refuge = false;
        self.in_closed_refuge = self.shelter.as_ref().is_some_and(|s| {
            let feet_cell = feet.map(|v| v.floor() as i32);
            let inside = feet_cell != s.mouth
                && (s.contains(feet) || feet_cell == s.cell(1, 0, 0));
            inside
                && (s.closed_door(stream, collisions)
                    || (!self.home_adopted_now() && s.plugged_doorway(stream, collisions)))
        });
        match self.shelter.as_ref() {
            None => self.shelter_habitable = false,
            Some(_) if self.home_adopted_now() => self.shelter_habitable = true,
            Some(site)
                if site.dimension == stream.current_dimension()
                    && site.loaded(stream, collisions) =>
            {
                self.shelter_habitable = site.intact_shell(stream, collisions)
                    && (site.room_clear(stream, collisions) || self.walled_in);
            }
            Some(site) if site.dimension != stream.current_dimension() => {
                self.shelter_habitable = false;
            }
            Some(_) => {}
        }
        // Shut in at dawn, stay in for the dawn hold as a dug-in player does:
        // leaving for tools the second night ended met the night's mobs at
        // the door and cost half the player's health.
        // The last minutes of daylight count as night: a player still out
        // patching or fighting at nightfall met the night's first horde in
        // the open five times in an hour.
        let prefer_refuge = prefer_refuge
            || self.dusk_near
            || (self.after_dawn
                && (self.in_closed_refuge || self.pocket_holding_sealed() || self.covered()));
        if !self.enabled {
            self.pursue(Objective::Manual, "Automatic equipment work is disabled");
            return;
        }
        if !alive {
            self.end_night_platform_hold(now, "death");
            self.home_door_night_held = false;
            self.doorway_breakout = None;
            self.breakout_exempt_cell = None;
            self.approach_clear_logged = None;
            self.pursue(Objective::Respawn, "Waiting for server-confirmed recovery");
            self.tree = None;
            self.waiting_craft = None;
            self.respawn_cave_until = Some(now + Duration::from_secs(180));
            self.awaiting_respawn_fill = true;
            self.note("Waiting for respawn before gathering");
            return;
        }
        if self.respawn_cave_until.is_some_and(|until| now >= until || self.at_home(feet)) {
            self.respawn_cave_until = None;
        }
        self.dark = prefer_refuge;
        if self.awaiting_respawn_fill && !self.dark {
            self.awaiting_respawn_fill = false;
        }
        let home_dist = self
            .home_center()
            .map(|home| (feet[0] - home[0]).hypot(feet[2] - home[2]))
            .unwrap_or(0.);
        if self.respawn_cave_until.is_none() {
            self.respawn_fill_until = None;
        }
        let gathering_trip = self.active_decision.as_ref().is_some_and(|a| {
            matches!(a.choice.as_str(), "gather_wood" | "hunt_animals")
        });
        if !self.dark
            && self.respawn_cave_until.is_some()
            && !gathering_trip
            && !self.at_home(feet)
            && home_dist > 30.
            && self.respawn_fill_until.is_none()
            && repair::placeable_count(player) < 8
            && self
                .last_respawn_fill_start
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(120))
        {
            self.last_respawn_fill_start = Some(now);
            self.respawn_fill_until = Some(now + Duration::from_secs(60));
            self.respawn_fill_count = 0;
            self.home_bed_diagnostic(
                "respawn_fill_gather",
                serde_json::Value::Null,
                serde_json::json!({
                    "carried": repair::placeable_count(player),
                    "cap": 24,
                    "window_secs": 60,
                }),
                "respawn_fill_start",
                Some(feet),
                now,
            );
        }
        let was_dusk_return = self.dusk_return_active;
        self.dusk_return_active = !self.dark
            && home_dist > 20.
            && !self.expedition_left_room0()
            && self.seconds_until_dusk.is_some_and(|left| left <= home_dist / 2. + 30.);
        if self.dusk_return_active && !was_dusk_return {
            self.events.push(serde_json::json!({
                "kind": "dusk_return_window",
                "home_distance": home_dist,
                "seconds_until_dusk": self.seconds_until_dusk,
                "position": feet,
            }));
        }
        // Give up a committed return walk before any safety branch can take the
        // tick, so the reason is still reported when cover owns this frame.
        if let Some(reason) = self.return_give_up(stream, feet) {
            self.abandon_return(reason, feet);
        }
        if (self.dusk_near || self.dark)
            && self.hide.is_none()
            && !self.in_closed_refuge
            && !self.in_own_refuge(stream, collisions, feet)
        {
            let cell = feet.map(|v| v.floor() as i32);
            let closed_cell = Self::sides_closed(stream, collisions, cell)
                && terrain::identifier(stream, collisions, [cell[0], cell[1] + 2, cell[2]])
                    .is_some_and(|id| id != "minecraft:air");
            if closed_cell
                && self.resume_sealed_cover_now(stream, collisions, player, feet, now, "dusk")
            {
                return;
            }
        }
        if let Some((cell, until)) = self.pit_swim_exclude {
            if in_water {
                self.pit_swim_wet = true;
                self.pit_swim_dry_since = None;
            } else if self.pit_swim_wet {
                let dry_since = *self.pit_swim_dry_since.get_or_insert(now);
                if now.saturating_sub(dry_since) >= Duration::from_secs(1) {
                    self.events.push(serde_json::json!({
                        "kind": "pit_swim_ended", "position": feet,
                        "seconds": now
                            .saturating_sub(until.saturating_sub(Duration::from_secs(30)))
                            .as_secs_f32(),
                        "back_in_pit": (feet[0].floor() as i32, feet[2].floor() as i32)
                            == (cell[0], cell[2]),
                    }));
                    self.pit_swim_exclude = None;
                }
            }
            if self.pit_swim_exclude.is_some_and(|(_, until)| {
                now >= until
                    || self
                        .hurt_at
                        .is_some_and(|at| at > until.saturating_sub(Duration::from_secs(30)))
            }) {
                self.events.push(serde_json::json!({
                    "kind": "pit_swim_ended", "position": feet,
                    "seconds": 30, "back_in_pit": (feet[0].floor() as i32, feet[2].floor() as i32)
                        == (cell[0], cell[2]),
                }));
                self.pit_swim_exclude = None;
            }
        }
        if self.cut_tunnel_out(stream, collisions, player, feet, now, in_water) {
            return;
        }
        // A critically hungry, foodless player must reach the forage attempt
        // before the water and walk-out branches can return: the pond shore
        // used to flip the objective every two seconds and starve food work.
        // A hostile with a clear line still owns the tick, so real danger is
        // unchanged; only remembered-only threat flips lose their veto.
        let critical_food =
            health::critically_hungry(player) && count(player, health::edible_food) == 0;
        let immediate_threat = critical_food && self.exposed_threat(stream, collisions, feet);
        if immediate_threat {
            // Line-of-sight flicker must not hand the objective to the nest or
            // terrain owners. Sustained exposure only suspends the committed
            // leg: the first clear tick re-commits the same leg from health.rs.
            // A fresh hit is a real reason to abandon outright.
            let since = *self.food_threat_since.get_or_insert(now);
            let hurt_now = self
                .hurt_at
                .is_some_and(|at| now.saturating_sub(at) < Duration::from_secs(2));
            if hurt_now {
                self.abandon_food_relocation("hit");
            } else if self.food_relocation.is_some()
                && now.saturating_sub(since) >= Duration::from_secs(4)
                && !self.food_relocation_suspended
            {
                self.food_relocation_suspended = true;
                self.events.push(serde_json::json!({
                    "kind": "food_relocation_suspended",
                }));
            }
        } else {
            if self.food_relocation_suspended {
                self.food_relocation_suspended = false;
                self.events.push(serde_json::json!({
                    "kind": "food_relocation_resumed",
                }));
            }
            self.food_threat_since = None;
        }
        // While hidden in a dug shaft or burrow, brief water contacts in
        // the tunnel must not hijack the tick: the old swim branch flipped
        // the objective every two seconds, cleared the route each time,
        // and left the bot waddling through puddles instead of digging.
        // A shaft that stays flooded is given up above.
        if in_water && self.hide.is_none() && !self.wading_shallow {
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
        } else if self.water_cell.is_some()
            && now < self.water_until
            && self.hide.is_none()
            && self.break_out_of_water(stream, collisions, player, feet, now)
        {
            // Bobbing clear of the surface for a moment is still the same cut.
            return;
        }
        // Inside a death nest the pond shore must not hijack the
        // escape: bobbing in and out of the crater pond flipped the
        // objective to dry ground every few seconds, and each flip
        // cleared the relocation route, so the bot shuffled at the
        // shore for an hour of daylight. The swim steering still
        // moves it; the relocation below keeps the goal.
        let in_death_nest = self.death_nest.is_some_and(|nest| {
            !self.death_nest_reached && (feet[0] - nest[0]).hypot(feet[2] - nest[2]) <= 48.
        });
        if self.hide.is_none()
            && !in_death_nest
            && !self.wading_shallow
            && !critical_food
            && (in_water || now < self.water_until)
        {
            close(player);
            self.pursue(Objective::Escape, "Reach dry ground before work");
            self.note("Swimming to shore before gathering");
            return;
        }
        self.was_in_water = false;
        if fighting {
            self.last_melee = now;
        }
        let fighting = fighting
            || (escaping
                && self.last_melee != Duration::ZERO
                && now.saturating_sub(self.last_melee) < Duration::from_secs(3));
        if fighting {
            self.pursue(Objective::Defend, "An immediate attacker interrupts work");
            close(player);
            self.last_progress = now;
            self.note("Fighting before gathering");
            return;
        }
        // Repairing an accidental structure encounter outranks
        // every ordinary choice: seal the breach first. A retreat
        // outranks the repair: patching the home's shell at night
        // held the bot at the doorstep while zombies and a creeper
        // closed in. The job waits, bounded by its own timeout, and
        // waits out the night too.
        if !escaping && !self.dark && self.repair_active(stream, collisions, player, feet, now) {
            self.door_hands_off = true;
            return;
        }
        let blocked = escaping || self.dark || in_water;
        if !(critical_food && !immediate_threat)
            && self.walk_out(stream, collisions, player, feet, now, blocked)
        {
            return;
        }
        if critical_food
            && !immediate_threat
            && self.forage(
                stream,
                collisions,
                player,
                feet,
                now,
                false,
                escaping,
                immediate_threat,
                route_blocked,
            )
        {
            return;
        }
        if self.attempt_bed_entry(
            stream,
            collisions,
            feet,
            health::critically_hungry(player),
            escaping,
            now,
        ) {
            return;
        }
        if self.take_night_cover(stream, collisions, player, feet, now, escaping) {
            return;
        }
        // A player sealed in a closed cell by day with no walkable route
        // must dig out, not walk toward a tree or home it cannot reach.
        let cell = feet.map(|v| v.floor() as i32);
        let closed_cell = Self::sides_closed(stream, collisions, cell)
            && terrain::identifier(stream, collisions, [cell[0], cell[1] + 2, cell[2]])
                .is_some_and(|id| id != "minecraft:air");
        if !self.dark && self.hide.is_none() && closed_cell && self.nourish(stream, collisions, player, feet, now, escaping) {
            return;
        }
        if !self.dig_out_refused_sent.get() && !self.dig_out_refusals.borrow().is_empty() {
            self.dig_out_refused_sent.set(true);
            self.events.push(serde_json::json!({
                "kind": "dig_out_refused", "position": feet,
                "blocks": self.dig_out_refusals.borrow().clone(),
            }));
        }
        if self.dig_out_active
            && (self.dark
                || self.dusk_near
                || self.hide.is_some()
                || self.in_closed_refuge
                || self.in_own_refuge(stream, collisions, feet)
                || !alive
                || !self.recovery.has_active())
        {
            self.end_dig_out("cover_or_done", feet, now);
        }
        if self.dig_out_active && self.steer_dig_out_relocation(feet, now) {
            return;
        }
        if self.dig_out_active
            && !escaping
            && !in_water
            && !self.dark
            && !self.dusk_near
            && self.try_relocate_dig_out(stream, collisions, feet, now)
        {
            return;
        }
        let dig_conditions = !self.dark
            && !self.dusk_near
            && !escaping
            && !in_water
            && self.hide.is_none()
            && !self.in_closed_refuge
            && !self.in_own_refuge(stream, collisions, feet)
            && closed_cell
            && (route_blocked || self.retreat_has_route == Some(false))
            && self.seconds_until_dusk.is_none_or(|s| s >= 60.);
        if !escaping && !in_water && (dig_conditions || self.dig_out_active) {
            if self.dig_out_no_dest_since.is_none() {
                self.dig_out_no_dest_since.get_or_insert(now);
            }
            let no_dest = self
                .dig_out_no_dest_since
                .is_some_and(|at| now.saturating_sub(at) >= Duration::from_secs(30));
            let hold_away = self.surface_hold_mob_position.map(|mob| [
                feet[0] - (mob[0] - feet[0]) * 14.,
                feet[1],
                feet[2] - (mob[2] - feet[2]) * 14.,
            ]);
            let work_goal = if no_dest {
                hold_away.or(self.fallback_away).or_else(|| {
                    self.tree
                        .map(|t| [t[0] as f32 + 0.5, t[1] as f32 + 0.5, t[2] as f32 + 0.5])
                })
            } else {
                hold_away.or(self.fallback_away)
            };
            let handled = self.recover_ground(
                stream,
                collisions,
                player,
                feet,
                now,
                true,
                true,
                None,
                None,
                work_goal,
            );
            if self.recovery.has_active() {
                if !self.dig_out_active {
                    self.dig_out_active = true;
                    self.dig_out_started_at = Some(now);
                    self.dig_out_no_dest_since = None;
                    self.dig_out_refusals.borrow_mut().clear();
                    self.trapped_cut_event_cell = None;
                    self.dig_out_relocated_to = None;
                    self.dig_out_relocated_at = None;
                    self.dig_out_no_safe_step = false;
                    self.dig_out_timed_out_cells.clear();
                    self.dig_out_found_logged = false;
                    self.dig_out_relocation_given_up = false;
                    self.dig_out_relocation_cell = None;
                    self.dig_out_blocked_mobs.clear();
                    self.dig_out_relocated_none_sent = false;
                    self.dig_out_refused_sent.set(false);
                    self.events.push(serde_json::json!({
                        "kind": "dig_out_started", "position": feet,
                        "seconds_until_dusk": self.seconds_until_dusk,
                    }));
                }
            } else {
                if self.dig_out_active {
                    self.end_dig_out("no_route", feet, now);
                }
                self.dig_out_no_dest_since.get_or_insert(now);
            }
            if handled {
                return;
            }
        }
        // Manders drive choice: intake has already recorded this decision and
        // handed every fresh pick here, so the directive is a pure executor of
        // the brain's choice. No further filter here may turn it into a
        // different plan.
        let brain = self.brain_directive.take();
        let brain_relocate = brain.as_ref().is_some_and(|(id, _, _, _)| id == "relocate");
        if let Some((id, goal, _, _)) = brain {
            match (id.as_str(), goal) {
                ("continue", _) if self.forage_candidate
                    && (self.health_fraction.is_some_and(|h| h < 1.0)
                        || self.hunt_target.is_some()
                        || self.food_animal.is_some()
                        || self.food_target.is_some()
                        || self.pickup.is_some()
                        || self.food_relocation.is_some()) =>
                {
                    if self.forage(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        false,
                        escaping,
                        false,
                        route_blocked,
                    ) {
                        return;
                    }
                    if self.nourish(stream, collisions, player, feet, now, escaping) {
                        return;
                    }
                }
                ("return_home", _) => {
                    if self.build_shelter(stream, collisions, player, feet, now) {
                        self.securing_refuge = true;
                        self.pursue(Objective::SecureShelter, "Brain choice: return home");
                        return;
                    }
                }
                ("hide", _) => {
                    if self.dig_in(stream, collisions, player, feet, now, true, false, true) {
                        return;
                    }
                }
                ("relocate", Some(goal)) => {
                    self.goal = Some(goal);
                    self.pursue(Objective::Escape, "Brain choice: head for the learned exit");
                    self.note("Brain choice: head for the learned exit");
                    return;
                }
                _ => {}
            }
        }
        // One return walk per death: committed in validated legs toward the
        // death spot, yielding to the immediate-danger branches above. While
        // it owns the tick the death-nest steering cannot redirect it; its own
        // give-up rules are the whole interaction with nest safety.
        if self.salvage_return(stream, collisions, feet, now) {
            return;
        }
        // Death-nest breakout: repeated deaths in one small area mean
        // the local swarm re-converges faster than any shaft or retreat
        // leg can break it, and every respawn lands back inside it.
        // A human leaves: one committed sprint to known safer ground
        // (the remembered refuge, a learned exit, the wood site), with
        // no gathering, digging in, or shelter work on the way. Critical
        // health still falls through to the cover logic below.
        if let Some(nest) = self.death_nest {
            let nest_distance = (feet[0] - nest[0]).hypot(feet[2] - nest[2]);
            // Yield when the route is getting nowhere: this block
            // returns every tick, so a waypoint the planner cannot
            // reach would starve the stuck-pocket breakout and the
            // dig-in forever, and the bot stood at a crater knob for
            // minutes doing nothing. Twenty still seconds hands the
            // tick back to the normal escape machinery.
            let relocation_stalled = self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) > Duration::from_secs(20));
            // Only a hostile actually in sight (or a genuinely stalled walk)
            // starts the next leg from wherever that ends. The observer's
            // `escaping` latch also fires for remembered mobs, and a flip on
            // every tick wiped the leg before the walker could commit.
            let sighted_hostile = self.sighted_surface_threat(stream, collisions, feet);
            if relocation_stalled || sighted_hostile {
                self.death_nest_goal = None;
            }
            // Arming inside a marked nest fed the same ranged watcher another
            // unarmed life: daylight burning does not stop a skeleton that
            // can shoot across the open crater. Relocate or dig in first.
            let inside_marked_nest = nest_distance <= 48.;
            let enough = if count(player, sword) == 0 { 0.35 } else { 0.8 };
            let arm_first = self.undead_burn
                && !prefer_refuge
                && !escaping
                && !self.death_nest_leaving
                && !inside_marked_nest
                && !sighted_hostile
                && self.health_fraction.is_none_or(|h| h > enough);
            if nest_distance <= 48.
                && (!arm_first || brain_relocate)
                && self.food_relocation.is_none()
                && !relocation_stalled
                && !self.death_nest_reached
                && !self.in_closed_refuge
                && self.hide.is_none()
                && !self.wood_trip_active()
                && self.health_fraction.is_none_or(|h| h > 0.25)
            {
                let goal = self.nest_goal(Some((stream, collisions)), nest, feet, nest_distance);
                if (feet[0] - goal[0]).hypot(feet[2] - goal[2]) > 10. {
                    // A mob within reach may bend the way out, but not turn
                    // it back: in a swarmed spawn some mob is always near,
                    // and following each short retreat step kept the
                    // player shuffling inside the nest until it was caught.
                    // Holding the sprint leg outruns zombies.
                    self.goal = retreat_goal
                        .filter(|r| keeps_heading(feet, *r, goal))
                        .or(Some(goal));
                    self.death_nest_leaving = true;
                    self.pursue(Objective::Escape, "Leaving the death nest for safer ground");
                    self.note("Leaving the death nest for safer ground");
                    return;
                }
                self.death_nest_reached = true;
                self.death_nest_leaving = false;
                self.death_nest_goal = None;
            }
            if relocation_stalled {
                self.death_nest_leaving = false;
            }
        }
        // Reconcile completed crafts before a higher-priority job can keep bypassing them.
        let settling_craft = self.settle_craft(player, stream.local_player_runtime_id(), now);
        self.release_cramped_legacy_refuge(feet, now);
        // Keep the best sword and pickaxe in the hotbar before any
        // threat branch can return: a sword crafted into the backpack
        // during an escape never reached the hotbar, so the survival
        // layer read the bot as unarmed and would not fight a zombie
        // standing on it.
        if let Some(slot) = hotbar::backpack_tool(player) {
            equip(player, slot, stream.local_player_runtime_id());
            self.note("Keeping primary weapon and tools ready in the hotbar");
            return;
        }
        let armed = count(player, sword) > 0;
        let can_heal = count(player, health::safe_food) > 0
            || player
                .facts
                .hunger()
                .is_some_and(|h| u32::from(h.current()) * 10 >= u32::from(h.maximum()).max(1) * 9);
        let rest_to_heal = self.health_recovery && can_heal;
        // Finish a close-by tree or ready weapon craft at dusk, but do not
        // cancel night shelter sprints for a far-away tree while unarmed.
        let near_tree = self.tree.is_some_and(|t| {
            (t[0] as f32 + 0.5 - feet[0]).hypot(t[2] as f32 + 0.5 - feet[2]) <= 12.0
        });
        // Never out of a dug shaft: leaving one at night to finish a craft, hurt
        // and unarmed, ended in a second shaft dug into water and a death.
        let finishing_starter_wood = !escaping
            && !armed
            && (self.hide.is_none() || !prefer_refuge)
            && (self.ready_to_craft_weapon(player)
                || player.inventory.ledger().window_kind()
                    == Some(protocol::WindowKind::Workbench)
                || near_tree);
        let has_wood = count(player, log) > 0
            || count(player, planks) > 0
            || count(player, |id| id == "minecraft:crafting_table") > 0;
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
            && self.hide.is_none()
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
            if self.dig_in(
                stream, collisions, player, feet, now, escaping, false, escaping,
            ) {
                // Only eat when no mine or placement is pending: a bite must
                // not swap the plug out of the player's hand mid-seal.
                if self.covered()
                    && self.mine.is_none()
                    && self.use_block.is_none()
                    && self.goal.is_none()
                {
                    self.nourish(stream, collisions, player, feet, now, escaping);
                }
                return;
            }
            // Eat before door work when hurt: gating this on
            // already being sheltered starved a wounded bot at its
            // own doorstep, beef in hand, while the entry sequence
            // looped. Nourish itself declines when fed and full.
            if self.nourish(stream, collisions, player, feet, now, false) {
                return;
            }
            self.pursue(
                Objective::SecureShelter,
                "Close the available refuge before further exposure",
            );
            self.securing_refuge = true;
            // Doorstep stall: the walking route to the mouth can churn
            // with no route front while a skeleton shoots from the
            // treeline, and the bot died standing five blocks from its
            // open door. If it has not moved in twelve seconds within
            // reach of the mouth, the recovery walker takes the fixed
            // entry route (approach landing, then the door sequence
            // above) instead of waiting on the planner.
            let entry_stalled = self.shelter.as_ref().is_some_and(|site| {
                let center = site.center();
                !site.contains(feet) && (feet[0] - center[0]).hypot(feet[2] - center[2]) <= 12.
            }) && self
                .still
                .is_some_and(|(_, since)| now.saturating_sub(since) > Duration::from_secs(12));
            if entry_stalled {
                let fixed_dest = self.entry_destination(stream, collisions, feet);
                if self.recover_ground(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    route_blocked,
                    true,
                    None,
                    fixed_dest,
                    None,
                ) {
                    return;
                }
            }
            if self.build_shelter(stream, collisions, player, feet, now) {
                return;
            }
        }
        // Allow eating carried food even while escaping threats so health regeneration & sprint stay online.
        if self.nourish(stream, collisions, player, feet, now, escaping) {
            return;
        }
        // A nearby refuge is useful progress even when open ground is unreachable.
        if !escaping
            && !self.recovering()
            && self.hide.is_none()
            && !self.home_patch_not_due(stream, collisions, now)
            && count(player, sword) > 0
            && count(player, |id| id.ends_with("_pickaxe")) > 0
            && count(player, door) > 0
            && !self.refuge_ready(stream, collisions)
            && self.waiting_craft.is_none()
            && player.inventory.ledger().pending_request_count() == 0
        {
            // With the door broken the refuge is not "ready", so the
            // ready-refuge entry recovery never runs and entry is a
            // walking route: from the back of the hill that route
            // plans forever through the shelter wall. If the bot is
            // outside its own site and has not moved for half a
            // minute, dig/walk the fixed entry route instead.
            let entry_stalled = self
                .shelter
                .as_ref()
                .is_some_and(|site| !site.contains(feet))
                && (route_blocked
                    || self.still.is_some_and(|(_, since)| {
                        now.saturating_sub(since) > Duration::from_secs(30)
                    }));
            if entry_stalled {
                let fixed_dest = self.entry_destination(stream, collisions, feet);
                let below_entrance = self
                    .shelter
                    .as_ref()
                    .is_some_and(|site| site.below_entrance(feet));
                if self.recover_ground(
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
                ) {
                    self.pursue(
                        Objective::SecureShelter,
                        "Build a local refuge with the available supplies",
                    );
                    return;
                }
            }
            // Claim the objective only once a site exists: claiming
            // it before the search, then falling through to forage,
            // emitted shelter and food objectives on alternating
            // lines of the same tick (hundreds of flips a minute)
            // while the bot stood at a berry bush in the open.
            if self.build_shelter(stream, collisions, player, feet, now)
                && self.shelter.is_some()
            {
                self.pursue(
                    Objective::SecureShelter,
                    "Build a local refuge with the available supplies",
                );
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
            && self.hide.is_none()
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
            if self.build_shelter(stream, collisions, player, feet, now) {
                return;
            }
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
        // or dig in first, not run home bare-handed. A hurt bot close
        // to home is the exception: at half health it flipped between
        // hunting in the open and running home on every animal
        // sighting, and made neither trip.
        let unarmed_recall_ok = armed
            || self.health_fraction.is_some_and(|h| h <= 0.2)
            || remembered_home.is_some_and(|c| {
                (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 8.
            })
            || (self.health_fraction.is_some_and(|h| h <= 0.5)
                && remembered_home.is_some_and(|c| {
                    (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 32.
                }))
            // The daylight leash below also recalls unarmed bots:
            // ranging far from an unfinished home in fair weather is
            // how recent lives drifted back into the spawn crater.
            || (!prefer_refuge
                && remembered_home.is_some_and(|c| {
                    (feet[0] - c[0]).hypot(feet[2] - c[2]) > 64.
                }));
        // At night a holed home is not worth the walk; dig in instead and
        // patch it by day.
        let home_holed = self.home_holed(stream, collisions);
        // A holed home gives neither cover nor healing: hurt and recovery
        // must reach forage instead of pulling the player back to the hole.
        let home_unfit = self.home_holed_or_last(stream, collisions);
        let go_home = remembered_home.is_some()
            && !(prefer_refuge && home_holed)
            && !(home_holed && now < self.shell_repair_after)
            && !escaping
            && !finishing_starter_wood
            && self.hide.is_none()
            && !self.in_closed_refuge
            && !self.expedition_left_room0()
            && unarmed_recall_ok
            // By day the weapon comes first. The leash below and the death
            // area otherwise passed an empty-handed player back and forth.
            && (armed
                || prefer_refuge
                || (!home_unfit && self.health_fraction.is_some_and(|h| h <= 0.35)))
            && ((prefer_refuge
                && (!armed
                    || remembered_home.is_some_and(|c| {
                        (feet[0] - c[0]).hypot(feet[2] - c[2]) <= 32.
                    })))
                || (!home_unfit && self.health_recovery)
                || (!home_unfit && self.health_fraction.is_some_and(|h| h <= 0.35))
                // While home is unfinished, a long daylight expedition
                // with the whole tool kit is how the last two lives
                // ended: recall past a leash instead of ranging on.
                // Unarmed daylight ranging ended the same way, so the
                // leash applies there too; storms and darkness keep
                // the stricter gates above.
                || (self.camp.rooms < 3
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
            if self.build_shelter(stream, collisions, player, feet, now) {
                return;
            }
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
            && !self.covered()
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
        // A home with a known hole in its shell is no cover for the night.
        let far_from_refuge = home_holed
            || self.shelter.as_ref().is_none_or(|site| {
                let center = site.center();
                (feet[0] - center[0]).hypot(feet[2] - center[2]) > 32.
            });
        let night_exposed = prefer_refuge && !finishing_starter_wood && (!armed || far_from_refuge);
        // The route to the selected tree was blocked. Digging a shaft
        // here is how an unarmed wood trip dies under the swarm, still
        // holding dirt. One blocked step while nothing is chasing is a
        // normal replan: stay on the trunk, but do not dig. Leave the
        // trunk when the replan finds no route, the same goal is
        // blocked again, or the swarm is already there. A surface trip
        // only: a cave or crater whose tree is far above the player
        // still uses terrain recovery below.
        let needs_weapon_wood = !armed && !self.ready_to_craft_weapon(player);
        let surface_tree = self
            .tree
            .is_some_and(|t| (t[1] as f32 - feet[1]).abs() <= 14.);
        if let Some((blocks, unreachable)) = tree_route_block {
            // Sealed cover stays sealed: only an unfinished dig-in ends.
            let sealed = self.hide.is_some() && self.hide_sealed;
            if needs_weapon_wood && surface_tree && !sealed {
                // Replanning while the trip still covers ground is a detour.
                // Dropping the trunk there sent the player to another one in
                // the opposite direction every twenty seconds.
                let covering_ground =
                    now.saturating_sub(self.last_progress) < Duration::from_secs(10);
                let leave =
                    unreachable || escaping || blocks >= if covering_ground { 5 } else { 2 };
                if self.hide.is_some() {
                    self.hide = None;
                    self.hide_at_floor = false;
                    self.events.push(
                        serde_json::json!({"kind":"hide_ended", "reason":"blocked_tree_route", "position":feet}),
                    );
                }
                // Every dig-in entry, including a brain "hide" choice,
                // waits on this. The lives that dug under the swarm
                // lasted about forty seconds after the route blocked.
                let quiet_for = if leave { 60 } else { 8 };
                if self.hide_retry_at < now + Duration::from_secs(quiet_for) {
                    self.hide_retry_at = now + Duration::from_secs(quiet_for);
                }
                if leave {
                    if let Some(tree) = self.tree.take() {
                        tracing::info!(
                            ?tree,
                            blocks,
                            unreachable,
                            "Gathering left a blocked tree route for another reachable trunk"
                        );
                        if unreachable && !escaping && !self.tree_threatened {
                            self.reject_tree_column(
                                tree,
                                stream.current_dimension(),
                                now,
                                180,
                                "unreachable",
                            );
                        } else {
                            self.rejected
                                .push((tree, now + Duration::from_secs(180)));
                        }
                    }
                    self.tree_interruptions = 0;
                    self.tree_swim_bounces = 0;
                    self.next_search = now;
                }
                close(player);
                self.gather(stream, collisions, player, feet, now);
                self.pursue(
                    Objective::EquipWeapon,
                    "Gather enough wood for a weapon before further exposure",
                );
                if leave {
                    self.note(if self.tree.is_some() {
                        "Leaving the mobs for another reachable tree"
                    } else {
                        "Leaving a blocked tree route to look for wood"
                    });
                }
                return;
            }
        }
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
        // A finished refuge is dark and dead-ended, so recovery read it as a
        // trap: a leftover escape request, or standing still while the door
        // was verified, cut through the shell seconds after the door went in.
        let in_own_refuge = self.in_own_refuge(stream, collisions, feet);
        if in_own_refuge {
            self.cancel_recovery(now);
        }
        if !in_own_refuge
            && !surface_tree_trip
            && self.food_relocation.is_none()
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
            if self.tree.is_some() {
                self.tree_threatened = true;
            }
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
            if !self.covered()
                && self.run_home_under_fire(stream, collisions, player, feet, now, route_blocked)
            {
                return;
            }
            // A remembered-only threat is not a reason to starve the starter
            // weapon. With no hostile holding a clear line right now, let the
            // wood trip own this quiet window; a currently exposed hostile
            // still flees or digs in above.
            if !self.exposed_threat(stream, collisions, feet)
                && !(self.refuge_near(feet) && self.refuge_ready(stream, collisions))
                && self.gather_starter(stream, collisions, player, feet, now)
            {
                return;
            }
            // A remembered-only threat must not flip a committed critical-food
            // leg off RecoverHealth. A hostile actually holding a clear line
            // already fled or dug in above, so this only guards quiet windows.
            if !(critical_food && !immediate_threat) {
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
                    self.tree_near_since = None;
                }
                close(player);
                self.note("Evading hostiles before gathering");
                return;
            }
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
        // No hunting from inside a closed refuge: at the door
        // threshold the closed-inside flag flickers, and the hunt
        // and the return-to-refuge branches claimed the objective
        // on alternate ticks (hundreds of flips a minute) while the
        // bot stood in its own doorway. Camp and bed work own any
        // deliberate exit through the door.
        if (!hold_for_craft || crafting::acutely_starving(player))
            && (!self.in_closed_refuge
                || self.must_eat_today(player)
                || health::critically_hungry(player))
            && self.forage(
                stream,
                collisions,
                player,
                feet,
                now,
                false,
                escaping,
                immediate_threat,
                route_blocked,
            )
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
        if self.equip_outfit(stream, player, now) {
            return;
        }
        let refuge = self.refuge_near(feet) && self.refuge_ready(stream, collisions);
        // Hurt beside a ready refuge goes inside to heal: food-first
        // arbitration left it hunting below its own door at half
        // health, in the open, while the closed room sat two blocks
        // above it.
        // Recovery alone does not hold an unarmed player above a third of
        // its health inside by day: it went in, shut the door, then left
        // for wood, and repeated that every few seconds at the door.
        let recover_inside = self.health_recovery
            && !self.in_closed_refuge
            && (count(player, sword) > 0 || self.health_fraction.is_some_and(|h| h <= 0.35));
        if refuge && (prefer_refuge || rest_to_heal || recover_inside) {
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
            // Already inside the cavity there is no ground to recover:
            // the closed door keeps the walking route "blocked", so
            // recovery was invoked every tick, arrived instantly at
            // the room centre, and flooded the journal with reached
            // events while the camp work below never got a tick.
            let inside = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.contains(feet));
            if !inside
                && (route_blocked || below_entrance || self.recovering())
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
            if self.build_shelter(stream, collisions, player, feet, now) {
                return;
            }
        }
        let patch_waiting = self.shelter.is_some()
            && !prefer_refuge
            && self.home_patch_not_due(stream, collisions, now);
        let has_pickaxe = count(player, |id| id.ends_with("_pickaxe")) > 0;
        if refuge && has_pickaxe && self.camp_work(stream, collisions, player, feet, now) {
            return;
        }
        if refuge
            && !self.in_closed_refuge
            && ((armed && has_pickaxe)
                || (count(player, health::safe_food) == 0 && self.health_recovery))
            && self.forage(
                stream,
                collisions,
                player,
                feet,
                now,
                true,
                escaping,
                immediate_threat,
                route_blocked,
            )
        {
            return;
        }
        if !refuge && self.refuge_near(feet) && self.can_secure_refuge(stream, collisions, player) {
            self.pursue(
                Objective::SecureShelter,
                "Close the prepared refuge with the available door",
            );
            close(player);
            if self.build_shelter(stream, collisions, player, feet, now) {
                return;
            }
        }
        if !refuge && self.gather_starter(stream, collisions, player, feet, now) {
            return;
        }
        // Stage 1 teacher window (`log_acquired_retained`, default OFF): gather
        // via the crater legal-tree route until a log is confirmed, then retain
        // the acquired log for the 5-minute checkpoint instead of crafting it
        // into planks/table/sword during Stage 1.
        if self.teacher_needs_log_for_stage1(player) {
            self.pursue(
                Objective::EquipWeapon,
                "Stage 1 teacher capture: gather a log",
            );
            close(player);
            select_tool(player, "_axe");
            self.gather(stream, collisions, player, feet, now);
            return;
        }
        if self.hold_log_for_stage1(player) {
            close(player);
            if self.in_closed_refuge {
                self.pursue(Objective::Rest, "Retaining acquired log inside refuge");
                self.note("Stage 1: holding acquired log inside refuge");
            } else {
                self.pursue(
                    Objective::SecureShelter,
                    "Returning to refuge to retain acquired log",
                );
                if now >= self.next_action {
                    self.build_shelter(stream, collisions, player, feet, now);
                }
            }
            return;
        }
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let tool = starter::starter_tool(
            player,
            count(player, sword) > 0 && count(player, |id| id.ends_with("_pickaxe")) == 0,
        );
        // A wooden axe takes three planks, and so does the bed.
        let saving_for_bed = self.home_adopted_now()
            && !self.camp.bed_registered
            && count(player, crafting::is_bed) == 0
            && count(player, planks) < 6;
        let wanted = if count(player, sword) == 0 {
            self.pursue(
                Objective::EquipWeapon,
                "Keep a weapon before extending the camp",
            );
            tool.0
        } else if count(player, |id| id.ends_with("_pickaxe")) == 0 {
            self.pursue(
                Objective::ImproveTools,
                "Prepare a pickaxe before stone excavation",
            );
            tool.0
        } else if count(player, door) == 0
            // The adopted house keeps its own openings, and a door would take
            // the planks its bed needs.
            && !self.home_adopted_now()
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
        } else if (refuge || patch_waiting)
            && !(saving_for_bed && cobble < 3)
            && count(player, |id| id.ends_with("_axe")) == 0
        {
            self.pursue(
                Objective::ImproveTools,
                "Food and shelter are available; reduce gathering time",
            );
            if cobble >= 3 {
                "minecraft:stone_axe"
            } else {
                "minecraft:wooden_axe"
            }
        } else if (refuge || patch_waiting) && count(player, |id| id.ends_with("_shovel")) == 0 {
            self.pursue(Objective::ImproveTools, "Keep a tool for soil excavation");
            if cobble >= 1 {
                "minecraft:stone_shovel"
            } else {
                "minecraft:wooden_shovel"
            }
        } else {
            if patch_waiting && count(player, log) < 16 {
                self.pursue(Objective::ImproveTools, "Gather wood while the refuge patch waits");
                close(player);
                self.gather(stream, collisions, player, feet, now);
                return;
            }
            if patch_waiting {
                self.note("Waiting for the refuge patch to come due");
                return;
            }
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
            self.gather(stream, collisions, player, feet, now);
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

/// Whether stepping from `feet` to `step` still heads broadly toward `goal`:
/// at most a little past square to the goal's heading, never back.
fn keeps_heading(feet: [f32; 3], step: [f32; 3], goal: [f32; 3]) -> bool {
    let a = [step[0] - feet[0], step[2] - feet[2]];
    let b = [goal[0] - feet[0], goal[2] - feet[2]];
    let (la, lb) = (a[0].hypot(a[1]), b[0].hypot(b[1]));
    la < 0.1 || lb < 0.1 || (a[0] * b[0] + a[1] * b[1]) / (la * lb) >= -0.3
}

/// Heading out of a death nest, given the player's offset `away` from its
/// centre and the goal's offset `toward`. Straight out radially when that
/// already faces the goal's side; otherwise out at a slant toward the goal,
/// so leaving does not head the wrong way and then cross the nest again.
fn nest_exit(away: [f32; 2], toward: [f32; 2]) -> [f32; 2] {
    let unit = |v: [f32; 2]| {
        let length = v[0].hypot(v[1]);
        (length > 0.1).then(|| [v[0] / length, v[1] / length])
    };
    let Some(toward) = unit(toward) else {
        return unit(away).unwrap_or([-0.7, 0.7]);
    };
    let Some(away) = unit(away).filter(|_| away[0].hypot(away[1]) > 1.) else {
        return toward;
    };
    if away[0] * toward[0] + away[1] * toward[1] >= 0. {
        return away;
    }
    // Round the nest on the player's side: a quarter turn from the goal
    // heading, then lean toward the goal.
    let side = if toward[0] * away[1] - toward[1] * away[0] >= 0. {
        [-toward[1], toward[0]]
    } else {
        [toward[1], -toward[0]]
    };
    unit([side[0] + toward[0], side[1] + toward[1]]).unwrap_or(toward)
}

#[cfg(test)]
mod nest_exit_tests {
    use super::nest_exit;

    #[test]
    fn east_of_spawn_with_home_west_never_heads_east() {
        // The live case: respawned east of the nest, home 100 blocks west.
        let d = nest_exit([5., -1.], [-97., 60.]);
        assert!(d[0] < 0., "{d:?}");
    }

    #[test]
    fn a_retreat_step_back_into_the_nest_is_not_followed() {
        use super::keeps_heading;
        let feet = [-100., 60., 0.];
        let leg = [-124., 60., 0.];
        assert!(!keeps_heading(feet, [-96., 60., 0.], leg));
        assert!(keeps_heading(feet, [-100., 60., 4.], leg));
        assert!(keeps_heading(feet, [-104., 60., 2.], leg));
    }

    #[test]
    fn already_on_the_goal_side_leaves_radially() {
        let d = nest_exit([-3., 4.], [-97., 60.]);
        assert!(
            (d[0] - -0.6).abs() < 1e-3 && (d[1] - 0.8).abs() < 1e-3,
            "{d:?}"
        );
    }
}
