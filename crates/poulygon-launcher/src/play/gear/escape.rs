//! Recover toward verified open ground; excavation alone does not complete recovery.
mod cuts;
mod destination;
mod hide;
mod night;
mod seal;
mod stall;
mod way_out;
pub(super) use hide::HIDING;
pub(super) use seal::{SEALING, is_own_plug_block};
pub(super) use hide::BurrowAway;
pub(super) use stall::{LedgeExit, LedgeWalk, TunnelOut};
pub(super) use way_out::Trail;

use super::{Gear, PIT_SWIM, select_tool, terrain};
use chunk_pipeline::WorldStream;
pub(super) use cuts::safe_resource_cut;
pub(super) use cuts::own_plug_reopen;
pub(super) use cuts::trapped_cut_verdict;
pub(in crate::play) use way_out::{actor_sees_cells, actor_sees_cell};
use cuts::{
    clearable, cut_blocker, dry_cut, falling_above, CutBlock, natural_surroundings_exempt, soft_clearable,
    tree_support,
};
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use sim::CollisionWorld;
use std::{collections::HashSet, time::Duration};

#[derive(Default)]
pub(super) struct Recovery {
    position: Option<[f32; 3]>,
    pub(super) requested: bool,
    moved_at: Duration,
    step: Option<([i32; 3], Duration, [i32; 3])>,
    retry_at: Duration,
    rejection: Option<String>,
    visited: HashSet<[i32; 3]>,
    new_ground_at: Duration,
    active: Option<Escape>,
    failed_steps: Vec<([i32; 3], Duration)>,
    clearing: bool,
    search: destination::Search,
    rejected_destinations: Vec<([f32; 3], Duration)>,
    water_entry: Option<[f32; 3]>,
    trapped_stalled: bool,
}

impl Recovery {
    pub(super) fn has_active(&self) -> bool {
        self.active.is_some()
    }

    pub(super) fn cancel_active(&mut self) {
        self.active = None;
        self.step = None;
    }

    pub(super) fn leaving_site(&self) -> bool {
        self.requested || self.active.as_ref().is_some_and(|escape| !escape.fixed)
    }

    pub(super) fn note_water(&mut self, feet: [f32; 3]) {
        self.water_entry.get_or_insert(feet);
    }

    pub(super) fn check_swim_escape(&mut self, feet: [f32; 3], now: Duration) {
        let Some(entry) = self.water_entry.take() else {
            return;
        };
        if (feet[0] - entry[0]).hypot(feet[2] - entry[2]) >= 6.5 {
            if self.active.as_ref().is_some_and(|e| !e.fixed) {
                tracing::info!(
                    ?feet,
                    ?entry,
                    "Swim reached a new shore; clearing terrain recovery"
                );
                self.active = None;
                self.step = None;
                self.clearing = false;
                self.rejection = None;
                self.visited.clear();
                self.new_ground_at = now;
                self.moved_at = now;
                self.position = Some(feet);
            }
        }
    }

    /// Whether the active escape climbed or cut a step recently, so a
    /// dig-in must not interrupt a working staircase: shaft hides
    /// started mid-climb in the crater wall are where the bot died,
    /// while uninterrupted climbs topped out.
    pub(super) fn climbing_recently(&self, now: Duration) -> bool {
        self.active.as_ref().is_some_and(|e| {
            now.saturating_sub(e.climbed_at) < Duration::from_secs(45)
                || (self.step.is_some()
                    && now.saturating_sub(e.progress_at) < Duration::from_secs(45))
        })
    }

    pub(super) fn reconsider(&mut self, now: Duration) {
        // Never abort an actively climbing or cutting escape during the 3-minute no-gain check.
        if self.active.as_ref().is_some_and(|e| {
            now.saturating_sub(e.climbed_at) < Duration::from_secs(60)
                || (self.step.is_some()
                    && now.saturating_sub(e.progress_at) < Duration::from_secs(45))
        }) {
            return;
        }
        if let Some(goal) = self
            .active
            .take()
            .and_then(|e| if e.fixed { None } else { e.destination })
        {
            self.rejected_destinations
                .push((goal, now + Duration::from_secs(600)));
        }
        if let Some((step, _, _)) = self.step.take() {
            self.failed_steps
                .push((step, now + Duration::from_secs(120)));
        }
        self.search = Default::default();
        self.clearing = false;
        self.requested = true;
    }

    /// Drop the current escape even if it looks active, and ask for another.
    fn abandon(&mut self, now: Duration) {
        let destination = self.active.take().filter(|e| !e.fixed);
        if let Some(goal) = destination.as_ref().and_then(|e| e.destination) {
            self.rejected_destinations
                .push((goal, now + Duration::from_secs(600)));
        }
        self.reconsider(now);
        // A slow natural staircase shows no inventory or block gain for
        // minutes, so the stall checker drops it. Keep the climb's origin and
        // heading: resetting the origin to the sealed ledge loses the
        // below-surface guards and starts the same climb over every time.
        // Only the plan and the in-flight step are discarded.
        if let Some(mut escape) = destination.filter(|e| e.staircasing || e.origin[1] < 60.0) {
            escape.destination = None;
            escape.progress_at = now;
            escape.climbed_at = now;
            self.requested = false;
            self.active = Some(escape);
        }
    }
}

struct Escape {
    origin: [f32; 3],
    origin_sky: u8,
    destination: Option<[f32; 3]>,
    fixed: bool,
    best: f32,
    progress_at: Duration,
    canopy: bool,
    staircasing: bool,
    stair_dir: Option<(i32, i32)>,
    level_run: u8,
    level_rejections: Vec<([i32; 3], String)>,
    best_y: f32,
    climbed_at: Duration,
}

/// Whether the bot can walk off its stance onto ground that offers a real
/// exit, rather than the sealed top of its own stairway. A lit ledge at the
/// surface satisfies `standing`, but is still inside the pit when the exit
/// cut was never cleared. Follow reversible level, one-block-up and
/// one-block-down steps for a short distance and accept only a stance
/// `destination::usable` confirms has its own walking exits; never drop back
/// into the stairway below the stance.
fn walks_to_open_ground(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    world: &sim::PaletteWorld<'_>,
    feet: [f32; 3],
) -> bool {
    let Some(start) = crate::play::observer::navigation::standing(world, feet[0], feet[2], feet[1])
        .filter(|s| (s[1] - feet[1]).abs() < 0.15)
    else {
        return false;
    };
    let floor = feet[1] - 1.05;
    let mut visited = HashSet::new();
    visited.insert(start.map(|v| v.floor() as i32));
    let mut queue = std::collections::VecDeque::from([start]);
    while let Some(point) = queue.pop_front() {
        if visited.len() > 24 {
            return false;
        }
        if (point[0] - feet[0]).hypot(point[2] - feet[2]) > 7. {
            continue;
        }
        if destination::usable(stream, collisions, point) {
            return true;
        }
        for (dx, dz) in [(1., 0.), (-1., 0.), (0., 1.), (0., -1.)] {
            let Some(next) = crate::play::observer::navigation::standing(
                world,
                point[0] + dx,
                point[2] + dz,
                point[1],
            ) else {
                continue;
            };
            if next[1] > point[1] + 1.05 || point[1] - next[1] > 1.05 || next[1] < floor {
                continue;
            }
            if crate::play::observer::navigation::passage(world, point, next).is_none()
                || crate::play::observer::navigation::passage(world, next, point).is_none()
            {
                continue;
            }
            if visited.insert(next.map(|v| v.floor() as i32)) {
                queue.push_back(next);
            }
        }
    }
    false
}

impl Gear {
    /// Forget an escape in progress or requested: the bot is where it
    /// should be, and the next trip starts its own.
    pub(super) fn cancel_recovery(&mut self, now: Duration) {
        self.recovery.active = None;
        self.recovery.step = None;
        self.recovery.clearing = false;
        self.recovery.requested = false;
        self.recovery.moved_at = now;
        self.recovery.new_ground_at = now;
    }

    pub fn recovering(&self) -> bool {
        self.recovery.active.is_some()
    }

    /// Whether the active escape is a genuinely trapped pit or roofed
    /// staircase whose bot still has no real walk to usable open ground.
    /// Cut planning and the final swing guard call this same predicate, so a
    /// cut the trapped verdict allows is never vetoed at the point of digging.
    pub(in crate::play) fn trapped_climb(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) -> bool {
        let Some(escape) = self.recovery.active.as_ref() else {
            return false;
        };
        if escape.fixed
            || !(escape.origin[1] < 60.0
                || (escape.origin_sky < 10 && escape.staircasing))
        {
            return false;
        }
        let sky = stream
            .solved_light_at([feet[0], feet[1] + 1.0, feet[2]])
            .map_or(15, |(_, s)| s);
        if feet[1] < 60.0 || sky < 12 {
            return true;
        }
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        !walks_to_open_ground(stream, collisions, &world, feet)
    }

    pub fn emergency_work(&self) -> bool {
        // Any escape digging counts, including the dig-in and stuck-pocket
        // breakout: the world gate otherwise skipped the whole drive
        // while the observer reported a threat, so a bot on a ledge with
        // mobs below stood frozen, mining nothing, for minutes.
        // Stepping into the finished hole is the same work: without it a
        // visible mob kept the bot on the rim of its own cover.
        self.securing_refuge
            || self.stepping_into_cover()
            || self.status == SEALING
            || self.status == super::shelter::ENTERING
            || (self.food_relocation.is_some()
                && matches!(
                    self.objective,
                    super::strategy::Objective::RecoverHealth
                        | super::strategy::Objective::StockFood
                ))
            || self.basin_escape_active
            || self.doorway_plug_active
            || self.dig_pocket_step > 0
            || self.dig_pocket_goal.is_some()
            || self.in_closed_refuge
            || (self.home_route_active && self.home_route_interrupted_at.is_none())
            || self.flee_owner_active
            || (self.mine.is_some() && matches!(self.objective, super::strategy::Objective::Escape))
            // A committed starter wood trip must keep driving while a
            // remembered-only threat keeps the observer in escape mode:
            // otherwise the tree goal is set but the observer route wins.
            || (self.tree.is_some()
                && matches!(self.objective, super::strategy::Objective::EquipWeapon))
            || (self.goal.is_some()
                && self.hunting_active()
                && matches!(
                    self.objective,
                    super::strategy::Objective::StockFood
                        | super::strategy::Objective::RecoverHealth
                        | super::strategy::Objective::RecoverItems
                ))
            || (self.status == PIT_SWIM
                && self.retreat_has_route.is_none_or(|has| !has))
            || ((self.excavation_safe || self.recovery.trapped_stalled)
                && self.recovery.active.is_some()
                && (self.mine.is_some() || self.recovery.step.is_some()))
    }

    pub fn descending(&self) -> bool {
        false
    }

    pub(super) fn recover_ground(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        route_blocked: bool,
        travelling: bool,
        retreat_goal: Option<[f32; 3]>,
        fixed_destination: Option<[f32; 3]>,
        work_goal: Option<[f32; 3]>,
    ) -> bool {
        let evading = retreat_goal.is_some();
        let fixed_ignored = self
            .fixed_goal_ignored_until
            .is_some_and(|until| now < until);
        let reach_ground = self.shelter.as_ref().is_some_and(|site| {
            !site.contains(feet) && !site.below_entrance(feet)
        });
        if fixed_ignored && reach_ground {
            self.fixed_goal_ignored_until = None;
        }
        let mut fixed_destination = fixed_destination;
        if self
            .fixed_goal_ignored_until
            .is_some_and(|until| now < until)
        {
            fixed_destination = None;
        }
        // A fixed shelter destination is only meaningful while its refuge is
        // still ready; evaluate before borrowing `self.recovery` mutably.
        let fixed_refuge_ready = if fixed_destination.is_some()
            || self.recovery.active.as_ref().is_some_and(|e| e.fixed)
        {
            self.refuge_ready(stream, collisions)
        } else {
            false
        };
        // Cells of the bot's own refuge: its door and fixtures are
        // placed blocks, but they are not another player's structure,
        // so cuts beside them may proceed (the cuts themselves still
        // only ever remove natural blocks).
        let own_cells = self.own_structure_cells(stream.current_dimension());
        let surroundings_ok =
            |target: [i32; 3]| natural_surroundings_exempt(stream, collisions, target, &own_cells);
        let shell: Vec<[i32; 3]> = self
            .shelter
            .as_ref()
            .filter(|site| site.dimension == stream.current_dimension())
            .filter(|site| !site.contains(feet))
            .filter(|site| site.has_door(stream, collisions))
            .map(|site| {
                let mut cells = site.shell_cells();
                cells.sort_unstable();
                cells.dedup();
                cells
            })
            .unwrap_or_default();
        let in_shell = |cell: [i32; 3]| shell.binary_search(&cell).is_ok();
        let base = feet.map(|v| v.floor() as i32);
        let floor = terrain::identifier(stream, collisions, [base[0], base[1] - 1, base[2]]);
        let on_tree = floor.is_some_and(tree_support);
        let canopy = on_tree || self.recovery.active.as_ref().is_some_and(|e| e.canopy);
        let support = |id: &str| terrain::natural_solid(id) || (canopy && tree_support(id));
        // A trapped player can clear soft cover, must not mine slowly under fire,
        // and only breaks hard stone bare-handed when genuinely stone-locked (small ledge/pit
        // or after a prior escape attempt failed without a soft/water exit).
        let excavation_safe = self.excavation_safe;
        let has_pickaxe = super::count(player, |id| id.ends_with("_pickaxe")) > 0;
        let sky = stream
            .solved_light_at([feet[0], feet[1] + 1.0, feet[2]])
            .map_or(15, |(_, s)| s);
        let underground = !self.in_closed_refuge && (feet[1] < 57.0 || sky < 10);
        // Only auto-commit cave escape when genuinely deep or under a dark cave roof (sky < 4),
        // never when briefly passing under a shaded surface tree or hillside overhang (sky = 8..9).
        let in_ravine = !self.in_closed_refuge
            && ((feet[1] < 60.0 && sky < 12) || feet[1] < 57.0 || sky < 4)
            && self.shelter.as_ref().is_none_or(|s| {
                (s.mouth[1] as f32) < 58.0
                    || (feet[0] - s.mouth[0] as f32).hypot(feet[2] - s.mouth[2] as f32) > 8.0
            });
        let cornered_stalled = self.recovery.clearing
            || self.recovery.step.is_some()
            || (route_blocked
                && now.saturating_sub(self.recovery.moved_at)
                    >= Duration::from_secs(if evading { 3 } else { 8 }));
        self.recovery.trapped_stalled = cornered_stalled;
        let active_staircasing = self.recovery.active.as_ref().is_some_and(|e| e.staircasing);
        let stone_locked = (self.recovery.visited.len() <= 16 && route_blocked)
            || !self.recovery.rejected_destinations.is_empty()
            || cornered_stalled
            || (in_ravine && excavation_safe)
            || (active_staircasing && excavation_safe);
        if in_ravine && self.recovery.active.is_none() && !evading {
            self.recovery.requested = true;
        }
        let diggable = |id: &str| {
            let material_ok = if has_pickaxe || stone_locked {
                clearable(id) || (canopy && tree_support(id))
            } else {
                soft_clearable(id) || (canopy && tree_support(id))
            };
            material_ok && (!evading || cornered_stalled || (excavation_safe && soft_clearable(id)))
        };
        let mob_actor = if self.dig_out_active {
            self.surface_hold_mob_id
                .and_then(|id| stream.authority().actor(id))
        } else {
            None
        };
        let blocking = if self.dig_out_active {
            self.dig_out_block_centroid()
        } else {
            None
        };
        let trapped_climb = self.trapped_climb(stream, collisions, feet);
        let recovery = &mut self.recovery;
        if !travelling && recovery.active.is_none() {
            recovery.visited.clear();
            recovery.position = None;
            recovery.new_ground_at = now;
            return false;
        }
        // A route that just reached a new cell is making progress: do not
        // let recovery take the tick back and start an escape dig.
        if recovery.active.is_none()
            && now.saturating_sub(recovery.new_ground_at) < Duration::from_secs(5)
        {
            return false;
        }
        let cell = feet.map(|v| v.floor() as i32);
        if recovery.visited.insert(cell) {
            recovery.new_ground_at = now;
            if recovery.visited.len() > 8192 {
                recovery.visited.clear();
                recovery.visited.insert(cell);
            }
        }
        if recovery.position.is_none_or(|p| {
            (p[0] - feet[0]).hypot(p[2] - feet[2]) > 0.8 || (p[1] - feet[1]).abs() > 0.4
        }) {
            recovery.position = Some(feet);
            recovery.moved_at = now;
        }
        // Expedition patience: on a long committed trip to a far work goal
        // (for example crossing a ridge to the remembered forest), give the
        // walking navigator much longer to replan around cliffs before
        // digging. Digging is the resilient fallback, not the first resort;
        // short stalls on local work keep the responsive thresholds.
        let expedition =
            !evading && work_goal.is_some_and(|g| destination::distance(feet, g) > 24.);
        let circling = now.saturating_sub(recovery.new_ground_at)
            >= Duration::from_secs(if evading {
                20
            } else if expedition {
                90
            } else {
                30
            });
        let stalled = now.saturating_sub(recovery.moved_at)
            >= Duration::from_secs(if evading {
                4
            } else if expedition {
                30
            } else {
                12
            });
        let stationary = stalled && (route_blocked || evading);
        // A fixed refuge destination with a blocked walking route commits
        // immediately: wandering the hillside kept visiting new cells, so
        // the circling and stall gates never fired and the bot paced below
        // its own door until something killed it.
        let fixed_blocked = fixed_destination.is_some() && route_blocked;
        if recovery.active.is_none()
            && (circling || stationary || recovery.requested || fixed_blocked)
        {
            recovery.requested = false;
            let fixed = fixed_destination.is_some();
            recovery.active = Some(Escape {
                origin: feet,
                origin_sky: sky,
                destination: fixed_destination,
                fixed,
                best: 0.,
                progress_at: now,
                canopy,
                staircasing: false,
                stair_dir: None,
                level_run: 0,
                level_rejections: Vec::new(),
                best_y: feet[1],
                climbed_at: now,
            });
            // Keep the current tree as the committed work goal: recovery is
            // now steered toward it (see `work_goal` below), so discarding it
            // here only made the bot pick another unreachable tree afterwards.
            // A genuinely unreachable tree is still abandoned by the gather
            // approach timeout once recovery has had its chance.
            self.pickup = None;
            tracing::info!(
                ?feet,
                circling,
                evading,
                visited = recovery.visited.len(),
                "Terrain escape committed; gathering paused until outside trapped area"
            );
        }
        let Some(escape) = &mut recovery.active else {
            return false;
        };
        // Only a refuge that stopped being ready cancels a fixed
        // climb. Other gear branches call recovery without a fixed
        // destination on alternating ticks (route_blocked flickers),
        // and treating that as abandonment cleared the climb step
        // every two seconds so it was re-chosen forever.
        if escape.fixed && !fixed_refuge_ready {
            recovery.active = None;
            recovery.step = None;
            recovery.clearing = false;
            return false;
        }
        if on_tree && !escape.canopy {
            escape.canopy = true;
            tracing::info!(
                ?feet,
                "Terrain escape reached canopy; seeking a supported descent"
            );
        }
        recovery
            .rejected_destinations
            .retain(|(_, until)| *until > now);
        let stale_pit_goal =
            (escape.staircasing || escape.origin[1] < 60.0 || escape.origin_sky < 10)
                && escape
                    .destination
                    .is_some_and(|goal| goal[1] < 61.0 && feet[1] > goal[1] + 1.0);
        let saved_in_shell = self
            .shelter
            .as_ref()
            .filter(|site| site.dimension == stream.current_dimension())
            .filter(|site| !site.contains(feet))
            .is_some_and(|site| {
                let cell = escape
                    .destination
                    .map(|goal| goal.map(|v| v.floor() as i32));
                cell.is_some_and(|c| site.shell_cells().binary_search(&c).is_ok())
            });
        if !escape.fixed
            && (stale_pit_goal
                || saved_in_shell
                || escape
                    .destination
                    .is_some_and(|goal| !destination::usable(stream, collisions, goal)))
        {
            escape.destination = None;
            recovery.step = None;
        }
        // Threats that keep sending the bot back into a hide must not
        // count against the approach window: the clock only runs while
        // the bot is actually free to walk toward the destination.
        // While a threat is present, or the last hide ended inside the
        // quiet window, refresh the window instead of expiring the
        // goal, so a nine-minute dig-in no longer rejects the next
        // escape destination the instant the bot surfaces.
        let threat_holds =
            evading || now.saturating_sub(self.hide_threat_at) < Duration::from_secs(45);
        if threat_holds {
            escape.progress_at = now;
        }
        let fixed_standstill = escape.fixed
            && self.shelter.as_ref().is_some_and(|site| {
                site.dimension == stream.current_dimension() && !site.contains(feet)
            })
            && recovery.step.is_none()
            && !threat_holds
            && now.saturating_sub(escape.progress_at) > Duration::from_secs(45);
        if fixed_standstill {
            let goal = escape.destination;
            let seconds = (now - escape.progress_at).as_secs_f32();
            self.events.push(serde_json::json!({
                "kind": "recovery_fixed_goal_released",
                "position": feet, "goal": goal, "seconds": seconds,
            }));
            self.fixed_goal_ignored_until = Some(now + Duration::from_secs(120));
            recovery.reconsider(now);
            recovery.active = None;
            recovery.step = None;
            return true;
        }
        // A barehanded stone staircase cuts one block every several
        // seconds and pauses while the bot evades, so the surface
        // twelve-second patience rejected rim destinations faster
        // than any climb could register progress and the escape
        // churned between headings without accumulating steps.
        // Rim destinations sit above the crater floor, so their
        // approaches are mined climbs too even when the escape did
        // not start underground: they get the same patience before
        // the destination is churned for the next rim point.
        let uphill = escape
            .destination
            .is_some_and(|goal| goal[1] > feet[1] + 1.0);
        let patience = if escape.staircasing || escape.origin[1] < 60.0 || uphill {
            Duration::from_secs(45)
        } else {
            Duration::from_secs(12)
        };
        if !escape.fixed
            && escape.destination.is_some()
            && recovery.step.is_none()
            && !threat_holds
            && now.saturating_sub(escape.progress_at) > patience
        {
            let goal = escape.destination.take().unwrap();
            recovery
                .rejected_destinations
                .push((goal, now + Duration::from_secs(600)));
            recovery.step = None;
            self.events.push(serde_json::json!({"kind":"recovery_destination_rejected","destination":goal,"reason":"No approach progress; selecting different open ground"}));
        }
        if escape.destination.is_none() {
            // One committed plan: a threat heading wins, otherwise recovery
            // exits toward the current work goal (tree or confirmed wood
            // area) instead of the nearest arbitrary open ground, which
            // used to strand the bot away from the forest it needed.
            // From underground, a previously successful exit outranks
            // the work goal as the search heading: reaching known
            // survivable ground comes before resuming the expedition.
            // The spawn crater is ringed with built stone brick,
            // so tunnelling out is vetoed and the only way out is
            // the opening a previous life walked through. That
            // learned exit only outranked the work goal from
            // underground; at the surface the walker kept picking
            // rim points on the work-goal side and churning them.
            // Once destinations here start being rejected, the
            // exit that worked before wins at the surface too.
            let learned_exit = if feet[1] < 62.0 || sky < 12
                || !recovery.rejected_destinations.is_empty()
            {
                self.safe_exit
                    .filter(|(d, _)| *d == stream.current_dimension())
                    .map(|(_, position)| position)
            } else {
                None
            };
            let shell: Vec<[i32; 3]> = if self
                .shelter
                .as_ref()
                .is_some_and(|site| site.dimension == stream.current_dimension())
                && self.shelter.as_ref().is_some_and(|site| !site.contains(feet))
            {
                let mut cells = self.shelter.as_ref().unwrap().shell_cells();
                cells.sort_unstable();
                cells.dedup();
                cells
            } else {
                Vec::new()
            };
            let away_goal = blocking.map(|block| {
                let dx = feet[0] - block[0];
                let dz = feet[2] - block[2];
                let len = dx.hypot(dz).max(0.01);
                [feet[0] + dx / len * 40., feet[1], feet[2] + dz / len * 40.]
            });
            escape.destination = recovery.search.poll(
                stream,
                collisions,
                feet,
                away_goal.or(retreat_goal).or(learned_exit).or(work_goal),
                &recovery.rejected_destinations,
                &recovery.visited,
                &shell,
                blocking,
                now,
            );
            let Some(goal) = escape.destination else {
                self.goal = retreat_goal;
                self.note("Looking for verified open ground before choosing an escape route");
                return true;
            };
            escape.best = destination::distance(feet, goal);
            escape.progress_at = now;
            let mut selected = serde_json::json!({"kind":"recovery_destination_selected","origin":feet,"destination":goal});
            if self.dig_out_active {
                let cells: Vec<serde_json::Value> = self
                    .dig_out_refusals
                    .borrow()
                    .iter()
                    .map(|(id, cell, _)| serde_json::json!({"identifier": id, "cell": cell}))
                    .collect();
                if !cells.is_empty() {
                    selected["blocking_cells"] = serde_json::json!(cells);
                }
            }
            self.events.push(selected);
            tracing::info!(?feet, destination=?goal, "Recovery selected verified open ground");
        }
        let goal = escape.destination.unwrap();
        let gap = destination::distance(feet, goal);
        let recently_rejected = recovery
            .rejected_destinations
            .iter()
            .any(|(q, _)| destination::distance(*q, feet) < 5.0);
        let escaped_origin = !escape.fixed
            && !on_tree
            && !recently_rejected
            && (escape.origin[1] >= 62.0 || feet[1] >= 62.0 || (feet[1] >= 60.0 && sky == 15))
            && (feet[0] - escape.origin[0]).hypot(feet[2] - escape.origin[2]) >= 8.0
            && gap <= destination::distance(escape.origin, goal) + 1.0
            && destination::usable(stream, collisions, feet);
        let emerged_from_roof = escape.origin_sky < 10 && sky >= 12 && feet[1] >= 60.0;
        let climbed_out_of_pit = escape.origin[1] < 60.0 && feet[1] >= 62.0 && sky >= 12;
        // The two surface-arrival arms are keyed to where the climb began:
        // `emerged_from_roof` is a dark-roof origin (origin_sky < 10) now
        // under open sky at y >= 60, and `climbed_out_of_pit` is an origin
        // below surface elevation (y < 60) now at y >= 62 under sky. A sealed
        // stairway ledge satisfies both, so neither may finish on standing
        // ground alone: require a real connected walk to a stance
        // `destination::usable` confirms has its own two walking exits. A
        // genuine roof emergence onto walkable open ground passes that same
        // walk and still ends the climb.
        let world = sim::PaletteWorld::for_movement(
            stream.collision_store(),
            collisions.registry(stream.network_id_mode()),
            stream.current_dimension(),
        );
        // The same walk decides arrival and keeps a pit climb out of its old
        // shaft below. Evaluate it only at surface elevation or on a lit
        // ledge of a below-surface climb, never every tick underground.
        let can_walk_out = !escape.fixed
            && !on_tree
            && (emerged_from_roof
                || climbed_out_of_pit
                || (escape.origin[1] < 60.0 && !underground))
            && walks_to_open_ground(stream, collisions, &world, feet);
        let standing_here =
            crate::play::observer::navigation::standing(&world, feet[0], feet[2], feet[1])
                .is_some_and(|s| (s[1] - feet[1]).abs() < 0.15);
        let popped_to_surface = !escape.fixed
            && !on_tree
            && (emerged_from_roof || climbed_out_of_pit)
            && standing_here
            && can_walk_out;
        let arrived = if escape.fixed {
            (feet[0] - goal[0]).hypot(feet[2] - goal[2]) < 0.65 && (feet[1] - goal[1]).abs() < 0.3
        } else {
            escaped_origin
                || popped_to_surface
                || ((feet[0] - goal[0]).hypot(feet[2] - goal[2]) < 1.2
                    && (feet[1] - goal[1]).abs() < 0.2
                    && destination::usable(stream, collisions, feet))
        };
        if arrived {
            // Learn the exit that actually worked: a climb out of the
            // crater or cave onto lit standing ground becomes the
            // preferred heading for later escapes, across deaths and
            // sessions, until a death nearby invalidates it.
            if !escape.fixed
                && (escape.origin[1] < 62.0 || escape.origin_sky < 10)
                && feet[1] >= 62.0
                && sky >= 12
            {
                let dimension = stream.current_dimension();
                let changed = self.safe_exit.is_none_or(|(d, p)| {
                    d != dimension
                        || (p[0] - feet[0]).hypot(p[2] - feet[2]) > 8.
                        || (p[1] - feet[1]).abs() > 4.
                });
                self.safe_exit = Some((dimension, feet));
                if changed {
                    self.events.push(serde_json::json!({
                        "kind": "safe_exit_learned",
                        "dimension": dimension,
                        "position": feet,
                    }));
                }
            }
            self.events.push(serde_json::json!({"kind":"recovery_destination_reached","destination":goal,"position":feet,"escaped_origin":escaped_origin}));
            if escape.fixed {
                tracing::info!(?feet, destination=?goal, "Recovery reached the fixed destination");
            } else {
                tracing::info!(?feet, destination=?goal, escaped_origin, "Recovery reached verified open ground");
                // Do not accept the same patch of ground as the next escape.
                recovery
                    .rejected_destinations
                    .push((feet, now + Duration::from_secs(600)));
            }
            recovery.active = None;
            recovery.step = None;
            recovery.clearing = false;
            recovery.rejection = None;
            recovery.retry_at = now;
            recovery.new_ground_at = now;
            recovery.moved_at = now;
            recovery.position = Some(feet);
            self.next_search = now;
            // Recovery may have taken minutes; give the kept work goal a
            // fresh approach window instead of an instant timeout abandon.
            self.last_progress = now;
            return false;
        }
        if gap + 0.5 < escape.best {
            escape.best = gap;
            escape.progress_at = now;
        }
        if feet[1] >= escape.best_y + 0.8 {
            escape.best_y = feet[1];
            escape.climbed_at = now;
            escape.progress_at = now;
        }
        if in_ravine
            && !escape.fixed
            && !evading
            && now.saturating_sub(escape.climbed_at) >= Duration::from_secs(6)
        {
            escape.staircasing = true;
        }
        // A pit climb is not finished at the first lit ledge: this pocket
        // sits at y 62 with its destination still upslope, and stepping back
        // into the old shaft is what loops forever. Keep staircase mode and
        // the no-deeper-dig guard until the bot can actually walk onto usable
        // open ground.
        let below_surface = (sky < 12 && feet[1] < 72.0)
            || (escape.origin[1] < 60.0 && !can_walk_out);
        let continue_staircase = escape.staircasing && !escape.fixed && below_surface && !evading;
        self.goal = if continue_staircase {
            Some(feet)
        } else {
            Some(goal)
        };
        let direction = [goal[0] - feet[0], goal[2] - feet[2]];
        let mut cleared = false;
        if let Some((step, until, approach)) = recovery.step {
            let reached = (feet[0] - (step[0] as f32 + 0.5))
                .hypot(feet[2] - (step[2] as f32 + 0.5))
                < crate::play::observer::ARRIVAL_DISTANCE
                && (feet[1] - (step[1] as f32 + 1.)).abs() < 0.1;
            let unreachable = route_blocked && stalled && !self.digging && !recovery.clearing;
            if now > until || reached || unreachable {
                let climbed_uphill = reached && step[1] >= approach[1];
                let stayed_level = reached && step[1] + 1 >= approach[1];
                if reached && climbed_uphill {
                    escape.level_run = 0;
                    escape.level_rejections.clear();
                } else if reached && stayed_level {
                    escape.level_run = escape.level_run.saturating_add(1);
                    if escape.level_run == 4 {
                        tracing::info!(
                            cells = ?escape.level_rejections,
                            "Four level staircase steps in a row; uphill steps were refused"
                        );
                        escape.level_rejections.clear();
                    }
                }
                if !reached {
                    recovery
                        .failed_steps
                        .push((step, now + Duration::from_secs(120)));
                    tracing::info!(
                        ?step,
                        unreachable,
                        "Terrain escape step failed; choosing another route"
                    );
                } else if climbed_uphill && below_surface {
                    escape.staircasing = true;
                    escape.stair_dir = Some((step[0] - approach[0], step[2] - approach[2]));
                    escape.best_y = escape.best_y.max(feet[1]);
                    escape.climbed_at = now;
                    escape.progress_at = now;
                }
                recovery.step = None;
                recovery.clearing = false;
                recovery.moved_at = now;
                if stayed_level && escape.staircasing && !evading {
                    // Chain straight into the next staircase step so navigation never walks back down.
                    recovery.retry_at = now;
                } else {
                    recovery.retry_at = now + Duration::from_secs(1);
                    cleared = true;
                }
            }
        }
        recovery.failed_steps.retain(|(_, until)| *until > now);
        let continue_staircase = escape.staircasing && !escape.fixed && below_surface && !evading;
        if continue_staircase {
            self.goal = Some(feet);
        }
        if recovery.step.is_none()
            && !cleared
            && (route_blocked || circling || stalled || continue_staircase)
            && now >= recovery.retry_at
        {
            recovery.retry_at = now + Duration::from_millis(if evading { 500 } else { 2000 });
            let base = feet.map(|v| v.floor() as i32);
            if (feet[1] - base[1] as f32).abs() > 0.05 {
                self.note("Escaping repeated routes; seeking a safe exit");
                return true;
            }
            let mut directions = [(0, 1), (1, 0), (0, -1), (-1, 0)];
            directions.sort_by(|&(ax, az), &(bx, bz)| {
                let score = |x: i32, z: i32| x as f32 * direction[0] + z as f32 * direction[1];
                score(bx, bz).total_cmp(&score(ax, az))
            });
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let careful_descent = self.health_recovery;
            let mut candidates: Vec<_> = [-1, 0, -2, -3]
                .into_iter()
                // When health is low, avoid two-block drops while still
                // allowing level and one-block descents.
                .filter(|rise| !careful_descent || *rise >= -2)
                .flat_map(|rise| directions.into_iter().map(move |(x, z)| (rise, x, z)))
                .collect();
            // On a spire or cliff edge every shallow landing is open air,
            // so the bot stood until it fell or died. Only when no shallow
            // support exists in any direction, offer deeper checked drops
            // onto verified natural support (never while health is low).
            let shallow_supported = (-3..=0).any(|rise| {
                directions.iter().any(|(x, z)| {
                    terrain::identifier(
                        stream,
                        collisions,
                        [base[0] + x, base[1] + rise, base[2] + z],
                    )
                    .is_some_and(support)
                })
            });
            if !shallow_supported && !careful_descent {
                candidates.extend(
                    [-4, -5, -6, -7, -8]
                        .into_iter()
                        .flat_map(|rise| directions.into_iter().map(move |(x, z)| (rise, x, z))),
                );
            }
            if canopy {
                candidates.extend([(-2, 0, 0), (-3, 0, 0)]);
                if !careful_descent {
                    candidates.extend([(-4, 0, 0), (-5, 0, 0)]);
                    for (x, z) in directions {
                        candidates.push((-4, x, z));
                        candidates.push((-5, x, z));
                    }
                }
            }
            candidates.sort_by(|&(ar, ax, az), &(br, bx, bz)| {
                let score = |rise: i32, x: i32, z: i32| {
                    let p = [base[0] + x, base[1] + rise + 1, base[2] + z];
                    let stair_bonus = if continue_staircase {
                        let up = if rise == 0 {
                            -30.
                        } else if rise == -1
                            && [(1, 0), (-1, 0), (0, 1), (0, -1)]
                                .into_iter()
                                .any(|(nx, nz)| {
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [p[0] + nx, p[1], p[2] + nz],
                                    )
                                    .is_some_and(support)
                                })
                        {
                            // If stepping horizontally in a cave, move toward a climbable wall.
                            -6.
                        } else {
                            0.
                        };
                        let straight = if escape.stair_dir == Some((x, z))
                            && (rise != -1 || escape.level_run < 4)
                        {
                            -8.
                        } else {
                            0.
                        };
                        up + straight
                    } else {
                        0.
                    };
                    destination::distance([p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5], goal)
                        + stair_bonus
                        + if recovery.visited.contains(&p) {
                            3.
                        } else {
                            0.
                        }
                };
                score(ar, ax, az).total_cmp(&score(br, bx, bz))
            });
            let mut rejections: Vec<(i32, i32, i32, String)> = Vec::new();
            let mut clear_level_fallback: Option<[i32; 3]> = None;
            // On a ledge the level and uphill steps all lack a supporting
            // block; a checked downward step is then the only way off.
            let flat_supported = candidates.iter().any(|&(rise, x, z)| {
                rise >= -1
                    && terrain::identifier(
                        stream,
                        collisions,
                        [base[0] + x, base[1] + rise, base[2] + z],
                    )
                    .is_some_and(support)
            });
            for (rise, x, z) in candidates {
                let landing = [
                    (base[0] + x) as f32 + 0.5,
                    (base[1] + rise + 1) as f32,
                    (base[2] + z) as f32 + 0.5,
                ];
                // Never excavate deeper into a cave while underground or climbing out of a pit,
                // and keep straight uphill staircases climbing toward daylight.
                let climbing_out = underground
                    || (escape.staircasing && below_surface)
                    || (escape.origin[1] < 60.0 && !can_walk_out);
                let digs_deeper = (climbing_out || goal[1] > feet[1] + 0.5) && landing[1] < feet[1];
                let not_closer = !(continue_staircase && rise >= -1)
                    && destination::distance(landing, goal) > gap + 3.5;
                let ledge_descent = !climbing_out
                    && (!flat_supported || (feet[1] >= 60.0 && (stalled || circling)))
                    && rise < -1;
                if !ledge_descent && (digs_deeper || not_closer) {
                    rejections.push((rise, x, z, "not closer or would dig deeper".to_owned()));
                    continue;
                }
                // Store the supporting block; the landing is always one block above it.
                let step = [base[0] + x, base[1] + rise, base[2] + z];
                // A fixed shelter destination must not be reached by mining
                // through the refuge shell. Steps outside the mouth plane
                // (negative depth) are the hillside approach, though: the
                // blanket shell radius also covered them, so the climb
                // stopped two blocks below the door and never finished.
                if escape.fixed
                    && self
                        .shelter
                        .as_ref()
                        .is_some_and(|site| site.near_shell(step) && site.local_coords(step).0 >= 0)
                {
                    rejections.push((rise, x, z, "near refuge shell".to_owned()));
                    continue;
                }
                if recovery
                    .failed_steps
                    .iter()
                    .any(|(failed, _)| *failed == step)
                {
                    rejections.push((rise, x, z, "previously failed".to_owned()));
                    continue;
                }
                if !terrain::identifier(stream, collisions, step).is_some_and(support) {
                    rejections.push((rise, x, z, "no supported block".to_owned()));
                    continue;
                }
                let top = if rise < -1 { base[1] + 1 } else { step[1] + 2 };
                let passage: Vec<_> = (step[1] + 1..=top)
                    .map(|y| terrain::identifier(stream, collisions, [step[0], y, step[2]]))
                    .collect();
                if !passage
                    .iter()
                    .all(|id| id.is_some_and(|id| diggable(id) || id == "minecraft:air"))
                {
                    rejections.push((rise, x, z, "passage not clearable".to_owned()));
                    continue;
                }
                if rise == -1 && !passage.iter().any(|id| id.is_some_and(diggable)) {
                    if clear_level_fallback.is_none()
                        && (step[1]..=base[1] + 1).all(|y| {
                            world
                                .block_physics([step[0], y, step[2]])
                                .is_ok_and(|sample| {
                                    sample.layers.iter().all(|layer| {
                                        layer.fluid_height_blocks <= 0.
                                            && !layer.flags.contains(sim::BlockPhysicsFlags::LAVA)
                                    })
                                })
                        })
                    {
                        clear_level_fallback = Some(step);
                    }
                    rejections.push((rise, x, z, "level step has no diggable block".to_owned()));
                    continue;
                }
                // Nearby water does not block every exit; check what each cut would expose.
                let cuts = (step[1] + 1..=top)
                    .map(|y| [step[0], y, step[2]])
                    .chain((rise == 0).then_some([base[0], base[1] + 2, base[2]]));
                let mut blocked = None;
                for p in cuts.filter(|p| {
                    terrain::identifier(stream, collisions, *p) != Some("minecraft:air")
                }) {
                    if mob_actor.is_some_and(|a| actor_sees_cell(stream, collisions, a, p)) {
                        blocked = Some("mob sees this cut".to_owned());
                        break;
                    }
                    let allow_trapped = self.dig_out_active || trapped_climb;
                    if let Some(reason) = cut_blocker(
                        stream, collisions, &world, p, &shell, &own_cells, true, &self.own_plugs, stream.current_dimension(), allow_trapped,
                    ) {
                        let verdict = if allow_trapped {
                            Some(trapped_cut_verdict(stream, collisions, p, &own_cells, true))
                        } else {
                            None
                        };
                        let verdict_reason = verdict
                            .as_ref()
                            .and_then(|v| v.reason.clone())
                            .filter(|_| matches!(reason, CutBlock::Structure(_, _)));
                        if !self.dig_out_found_logged {
                            if let Some(found) = verdict
                                .as_ref()
                                .map(|v| v.found.clone())
                                .filter(|v| !v.is_empty())
                            {
                                self.dig_out_found_logged = true;
                                self.events.push(serde_json::json!({
                                    "kind": "dig_out_structure_window", "position": p,
                                    "constructed_cells": found,
                                }));
                            }
                        }
                        if let CutBlock::Structure(id, cell) = &reason {
                            super::record_structure_refusal(
                                &self.dig_out_refusals,
                                id,
                                *cell,
                                verdict_reason.clone(),
                            );
                        }
                        let label = if verdict_reason.is_some() {
                            format!("{}: {}", reason.label(), verdict_reason.as_deref().unwrap_or(""))
                        } else if verdict.as_ref().is_some_and(|v| v.allowed) {
                            format!("trapped ok but {}", reason.label())
                        } else {
                            reason.label()
                        };
                        blocked = Some(label);
                        break;
                    }
                    if falling_above(stream, collisions, p, feet) {
                        blocked = Some("falling block above the player".to_owned());
                        break;
                    }
                }
                if let Some(reason) = blocked {
                    rejections.push((rise, x, z, reason));
                    continue;
                }
                if !(step[1]..=base[1] + 1).all(|y| {
                    world
                        .block_physics([step[0], y, step[2]])
                        .is_ok_and(|sample| {
                            sample.layers.iter().all(|layer| {
                                layer.fluid_height_blocks <= 0.
                                    && !layer.flags.contains(sim::BlockPhysicsFlags::LAVA)
                            })
                        })
                }) {
                    rejections.push((rise, x, z, "support has fluid".to_owned()));
                    continue;
                }
                if rise == 0
                    && !terrain::identifier(stream, collisions, [base[0], base[1] + 2, base[2]])
                        .is_some_and(|id| diggable(id) || id == "minecraft:air")
                {
                    rejections.push((rise, x, z, "uphill headroom not clearable".to_owned()));
                    continue;
                }
                if rise == -1 {
                    escape.level_rejections = rejections
                        .iter()
                        .filter(|(level, _, _, _)| *level == 0)
                        .map(|(_, x, z, reason)| {
                            ([base[0] + x, base[1], base[2] + z], reason.clone())
                        })
                        .collect();
                }
                recovery.step = Some((step, now + Duration::from_secs(45), base));
                recovery.moved_at = now;
                escape.progress_at = now;
                tracing::info!(
                    ?step,
                    evading,
                    circling,
                    stalled,
                    uphill = rise == 0,
                    descent = (-rise - 1).max(0),
                    canopy,
                    "Cutting escape passage through natural terrain"
                );
                break;
            }
            if recovery.step.is_none() {
                if let Some(step) = clear_level_fallback {
                    // Remember our current cell briefly so wall-edge unblocking
                    // cannot ping-pong between two open cells indefinitely.
                    recovery.failed_steps.push((
                        [base[0], base[1] - 1, base[2]],
                        now + Duration::from_secs(20),
                    ));
                    recovery.step = Some((step, now + Duration::from_secs(12), base));
                    recovery.moved_at = now;
                    tracing::info!(
                        ?step,
                        "Stepping into adjacent open cell to unblock wall-edge stance"
                    );
                }
            }
            if recovery.step.is_none() {
                let states: Vec<_> = [(0, 1), (1, 0), (0, -1), (-1, 0), (0, 0)]
                    .into_iter()
                    .map(|(x, z)| {
                        (
                            x,
                            z,
                            (0..=3)
                                .map(|y| {
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [base[0] + x, base[1] + y, base[2] + z],
                                    )
                                })
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect();
                let reason = format!("{base:?} {states:?} {rejections:?}");
                if recovery.rejection.as_ref() != Some(&reason) {
                    tracing::info!(%reason, "Escape excavation has no safe step");
                    if self.dig_out_active && reason.contains("structure") {
                        self.dig_out_no_safe_step = true;
                    }
                    recovery.rejection = Some(reason);
                }
            }
        }
        if recovery.step.is_none() && on_tree {
            let under = [base[0], base[1] - 1, base[2]];
            let leaf_under = terrain::identifier(stream, collisions, under)
                .is_some_and(|id| id.ends_with("_leaves"));
            if leaf_under && !in_shell(under) {
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let safe_floor_below = (2..=6).any(|dy| {
                    let p = [base[0], base[1] - dy, base[2]];
                    terrain::identifier(stream, collisions, p).is_some_and(terrain::natural_solid)
                        && dry_cut(&world, [p[0], p[1] + 1, p[2]])
                });
                if safe_floor_below && dry_cut(&world, under) {
                    select_tool(player, "_axe");
                    self.mine = Some(under);
                    self.mine_exact = true;
                    self.goal = Some(feet);
                    recovery.clearing = true;
                    escape.progress_at = now;
                    self.note("Clearing canopy leaves underfoot to descend safely");
                    return true;
                }
            }
        }
        let Some((step, _, approach)) = recovery.step else {
            self.note(if continue_staircase {
                "Climbing staircase out of cave"
            } else {
                "Escaping repeated routes; seeking a safe exit"
            });
            return true;
        };
        if !terrain::identifier(stream, collisions, step).is_some_and(support) {
            recovery
                .failed_steps
                .push((step, now + Duration::from_secs(20)));
            recovery.step = None;
            self.note("Escape terrain changed; choosing another route");
            return true;
        }
        let uphill = step[1] >= approach[1];
        let descending = step[1] + 1 < approach[1];
        // Clear from the top down and retain the verified landing block.
        let top = if descending {
            approach[1] + 1
        } else {
            step[1] + 2
        };
        let headroom = [uphill.then_some([approach[0], approach[1] + 2, approach[2]])];
        // Clear eye-level blocks first so overhead uphill blocks are never occluded by the block below them.
        let mut column: Vec<[i32; 3]> =
            (step[1] + 1..=top).map(|y| [step[0], y, step[2]]).collect();
        if uphill {
            column.sort_by_key(|p| (p[1] - (approach[1] + 1)).abs());
        } else {
            column.reverse();
        }
        for target in headroom.into_iter().flatten().chain(column) {
            let id = terrain::identifier(stream, collisions, target);
            if id == Some("minecraft:air") {
                continue;
            }
            if !id.is_some_and(diggable) {
                // Remember the rejection: selection re-offered the
                // same step every two seconds forever when execution
                // dropped it without a ban.
                recovery
                    .failed_steps
                    .push((step, now + Duration::from_secs(120)));
                recovery.step = None;
                self.note("Escaping repeated routes; seeking a safe exit");
                return true;
            }
            let world = sim::PaletteWorld::for_movement(
                stream.collision_store(),
                collisions.registry(stream.network_id_mode()),
                stream.current_dimension(),
            );
            let allow_trapped = self.dig_out_active || trapped_climb;
            let blocker = cut_blocker(
                stream, collisions, &world, target, &shell, &own_cells, true, &self.own_plugs, stream.current_dimension(), allow_trapped,
            )
            .map(|reason| {
                let verdict = if allow_trapped {
                    Some(trapped_cut_verdict(stream, collisions, target, &own_cells, true))
                } else {
                    None
                };
                let verdict_reason = verdict
                    .as_ref()
                    .and_then(|v| v.reason.clone())
                    .filter(|_| matches!(reason, CutBlock::Structure(_, _)));
                if let CutBlock::Structure(id, cell) = &reason {
                    super::record_structure_refusal(
                        &self.dig_out_refusals,
                        id,
                        *cell,
                        verdict_reason.clone(),
                    );
                }
                if let Some(detail) = verdict_reason {
                    format!("{}: {}", reason.label(), detail)
                } else if verdict.as_ref().is_some_and(|v| v.allowed) {
                    format!("trapped ok but {}", reason.label())
                } else {
                    reason.label()
                }
            })
            .or_else(|| {
                falling_above(stream, collisions, target, feet)
                    .then(|| "falling block above the player".to_owned())
            });
            if let Some(reason) = blocker {
                recovery
                    .failed_steps
                    .push((step, now + Duration::from_secs(120)));
                recovery.step = None;
                tracing::info!(%reason, "Escape cut refused; choosing another route");
                self.note("Escape cut refused; choosing another route");
                return true;
            }
            select_tool(
                player,
                if id.is_some_and(|id| id.contains("dirt") || id.contains("grass")) {
                    "_shovel"
                } else if id.is_some_and(|id| tree_support(id) || id == "minecraft:leaf_litter") {
                    "_axe"
                } else {
                    "_pickaxe"
                },
            );
            self.mine = Some(target);
            recovery.clearing = true;
            escape.progress_at = now;
            self.mine_exact = true;
            self.goal = Some(target.map(|v| v as f32 + 0.5));
            self.note(if descending {
                "Clearing a short descent to verified support"
            } else if evading {
                "Digging an escape passage from hostiles; keeping the floor"
            } else {
                "Clearing an escape passage; keeping the floor"
            });
            return true;
        }
        if recovery.clearing {
            recovery.clearing = false;
            recovery.moved_at = now;
            escape.progress_at = now;
            if let Some((_, until, _)) = &mut recovery.step {
                *until = (*until).max(now + Duration::from_secs(12));
            }
            tracing::info!(
                ?step,
                "Escape excavation finished; allowing time to walk the cleared passage"
            );
        }
        self.goal = Some([
            step[0] as f32 + 0.5,
            step[1] as f32 + 1.,
            step[2] as f32 + 0.5,
        ]);
        self.note(if descending {
            "Descending onto the checked landing"
        } else if uphill {
            "Climbing the cleared escape step"
        } else {
            "Moving through the cleared escape passage"
        });
        true
    }
}
