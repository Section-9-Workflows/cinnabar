//! Long route searches on a worker thread, so they never hold a frame.

use super::search::plan_to_budget;
use super::world::LiveWorld;
use super::{Cell, Plan, Step};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// Worker time for one search. The frame searches stop after 80 ms.
const DEEP_BUDGET: Duration = Duration::from_secs(3);

/// Wait before another search toward a goal the last one did not reach.
const RETRY_AFTER: Duration = Duration::from_secs(8);

/// A found route is dropped after this long, because the world has changed.
const ROUTE_LIFE: Duration = Duration::from_secs(90);

/// A goal this close to the searched one is served by the same route.
const SAME_GOAL: f32 = 1.5;

/// One search at a time in the process. A dropped search still runs to its
/// budget, so this also bounds the threads a changing goal can start.
static SEARCHING: AtomicBool = AtomicBool::new(false);

struct Searching;

impl Drop for Searching {
    fn drop(&mut self) {
        SEARCHING.store(false, Ordering::Release);
    }
}

pub(super) struct Route {
    goal: [f32; 3],
    pub steps: Vec<Step>,
    pub reached: bool,
    found_at: Duration,
}

/// The running search and the last route it found.
#[derive(Default)]
pub(super) struct DeepSearch {
    running: Option<([f32; 3], JoinHandle<Plan>)>,
    route: Option<Route>,
    missed: Option<([f32; 3], Duration)>,
}

impl DeepSearch {
    /// Starts a search from `feet` unless one is running or this goal just
    /// failed. Reports whether an answer for `goal` is on its way.
    pub fn request(
        &mut self,
        world: &LiveWorld<'_>,
        feet: [f32; 3],
        goal: [f32; 3],
        reached: impl Fn([f32; 3]) -> bool + Send + 'static,
        scaffold: u32,
        pickaxe: bool,
        blocked: &[Cell],
        now: Duration,
    ) -> bool {
        if let Some((running, _)) = &self.running {
            return near(*running, goal);
        }
        if self
            .missed
            .is_some_and(|(missed, at)| near(missed, goal) && now.saturating_sub(at) < RETRY_AFTER)
            || SEARCHING.swap(true, Ordering::AcqRel)
        {
            return false;
        }
        let guard = Searching;
        let retained = world.retain();
        let blocked = blocked.to_vec();
        let spawned = std::thread::Builder::new()
            .name("pathfind-deep".into())
            .spawn(move || {
                let _guard = guard;
                let world = retained.open();
                plan_to_budget(
                    &world,
                    feet,
                    goal,
                    reached,
                    scaffold,
                    false,
                    pickaxe,
                    &blocked,
                    DEEP_BUDGET,
                )
            });
        match spawned {
            Ok(handle) => {
                self.running = Some((goal, handle));
                true
            }
            Err(error) => {
                tracing::warn!(%error, "Pathfind could not start a deep search thread");
                false
            }
        }
    }

    pub fn searching(&self, goal: [f32; 3]) -> bool {
        self.running
            .as_ref()
            .is_some_and(|(running, _)| near(*running, goal))
    }

    /// Takes in a finished search. Reports whether a new route arrived.
    pub fn poll(&mut self, now: Duration) -> bool {
        if !self
            .running
            .as_ref()
            .is_some_and(|(_, handle)| handle.is_finished())
        {
            return false;
        }
        let Some((goal, handle)) = self.running.take() else {
            return false;
        };
        let Ok(plan) = handle.join() else {
            tracing::warn!("Pathfind deep search thread panicked");
            self.missed = Some((goal, now));
            return false;
        };
        tracing::info!(
            expanded = plan.expanded,
            reached = plan.reached,
            legs = plan.steps.len(),
            digs = plan.digs,
            places = plan.places,
            goal = ?goal,
            end = ?plan.steps.last().map(|step| step.to),
            "Pathfind deep search finished"
        );
        self.missed = (!plan.reached).then_some((goal, now));
        if plan.steps.is_empty() {
            return false;
        }
        self.route = Some(Route {
            goal,
            steps: plan.steps,
            reached: plan.reached,
            found_at: now,
        });
        true
    }

    /// The found route, while it still leads to `goal` and avoids every step
    /// the feet could not take.
    pub fn route(&mut self, goal: [f32; 3], blocked: &[Cell], now: Duration) -> Option<&Route> {
        let usable = self.route.as_ref().is_some_and(|route| {
            near(route.goal, goal)
                && now.saturating_sub(route.found_at) < ROUTE_LIFE
                && !route
                    .steps
                    .iter()
                    .any(|step| blocked.contains(&step.to.map(|v| v.floor() as i32)))
        });
        if !usable {
            self.route = None;
        }
        self.route.as_ref()
    }

    pub fn forget_route(&mut self) {
        self.route = None;
    }
}

fn near(a: [f32; 3], b: [f32; 3]) -> bool {
    (a[0] - b[0]).hypot(a[2] - b[2]) <= SAME_GOAL && (a[1] - b[1]).abs() <= SAME_GOAL
}

impl Route {
    /// Index of the step nearest to `feet`, and its distance.
    pub fn nearest(&self, feet: [f32; 3]) -> Option<(usize, f32)> {
        self.steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let flat = (step.to[0] - feet[0]).hypot(step.to[2] - feet[2]);
                (index, flat + (step.to[1] - feet[1]).abs() * 1.5)
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
    }
}
