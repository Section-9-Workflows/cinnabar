//! Wood gathering with same-shore bounce rejection, detour-tolerant timeouts,
//! and crater legal-tree routing shared with the behavior menu.
use super::{Gear, log, menu, select_tool, terrain};
use chunk_pipeline::WorldStream;
use player_state::PlayerState;
use std::time::Duration;

impl Gear {
    /// Column key for a failed approach, independent of the trunk's height.
    fn tree_column(tree: [i32; 3], dimension: i32) -> [i32; 3] {
        [tree[0], dimension, tree[2]]
    }

    /// A log was actually cut in this column: it is not a hopeless tree.
    pub(crate) fn clear_tree_failure(&mut self, cell: [i32; 3], dimension: i32) {
        let column = Self::tree_column(cell, dimension);
        self.tree_failures.retain(|(c, _)| *c != column);
    }

    /// Reject a tree for a duration, remembering repeated failed approaches
    /// by column so a hopeless spot is not retried every three minutes.
    pub(super) fn reject_tree_column(
        &mut self,
        tree: [i32; 3],
        dimension: i32,
        now: Duration,
        seconds: u64,
        reason: &str,
    ) {
        self.rejected.push((tree, now + Duration::from_secs(seconds)));
        let column = Self::tree_column(tree, dimension);
        let count = self
            .tree_failures
            .iter()
            .find(|(c, _)| *c == column)
            .map_or(1, |(_, n)| n + 1);
        self.tree_failures.retain(|(c, _)| *c != column);
        if self.tree_failures.len() >= 64 {
            self.tree_failures.remove(0);
        }
        self.tree_failures.push((column, count));
        if count >= 2 {
            self.rejected
                .push((tree, now + Duration::from_secs(1800)));
            self.events.push(serde_json::json!({
                "kind": "tree_column_rejected", "column": column,
                "reason": reason, "failures": count,
            }));
        }
    }

    pub(super) fn gather(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.rejected.retain(|(_, until)| *until > now);
        if let Some(tree) = self.tree {
            // Cheap veto every tick; the wide guard reads hundreds of cells,
            // so repeat it at most once a second and once on arrival.
            let distance_now = ((tree[0] as f32 + 0.5 - feet[0]).powi(2)
                + (tree[2] as f32 + 0.5 - feet[2]).powi(2))
            .sqrt();
            let arrived = distance_now < 7.;
            let due = self
                .tree_wide_checked_at
                .is_none_or(|at| now.saturating_sub(at) >= Duration::from_secs(1))
                || (arrived && !self.tree_wide_arrival);
            if due {
                self.tree_wide_checked_at = Some(now);
                self.tree_wide_arrival |= arrived;
            }
            if terrain::constructed_near(stream, collisions, tree, 3)
                || (due
                    && terrain::threatens_structure(
                        stream,
                        collisions,
                        tree,
                        &self.own_structure_cells(stream.current_dimension()),
                    ))
            {
                tracing::info!(
                    ?tree,
                    "Gathering left a tree beside built structures untouched"
                );
                self.rejected
                    .push((tree, now + Duration::from_secs(3600)));
                self.tree = None;
                self.tree_swim_bounces = 0;
                self.next_search = now + Duration::from_secs(5);
            }
        }
        if let Some(tree) = self.tree {
            if !terrain::identifier(stream, collisions, tree).is_some_and(log) {
                self.tree = None;
                self.tree_swim_bounces = 0;
                self.pickup = Some((
                    [tree[0] as f32 + 0.5, feet[1], tree[2] as f32 + 0.5],
                    now + Duration::from_secs(20),
                ));
            } else {
                let distance = ((tree[0] as f32 + 0.5 - feet[0]).powi(2)
                    + (tree[1] as f32 + 0.5 - (feet[1] + 1.62)).powi(2)
                    + (tree[2] as f32 + 0.5 - feet[2]).powi(2))
                .sqrt();
                let timeout = if distance > 16. {
                    120
                } else if distance > 10. {
                    60
                } else {
                    30
                };
                if distance < self.best_distance - 0.5 {
                    self.tree_travel +=
                        (feet[0] - self.tree_anchor[0]).hypot(feet[2] - self.tree_anchor[2]);
                    self.best_distance = distance;
                    self.last_progress = now;
                    self.tree_anchor = feet;
                    self.tree_swim_bounces = 0;
                }
                // Real travel counts as progress even when the direct
                // distance is flat: a ravine detour can walk forty
                // blocks toward the far side without closing on the
                // trunk, and abandoning the trip there throws away
                // the chained routes that got it around.
                let anchor_travel =
                    (feet[0] - self.tree_anchor[0]).hypot(feet[2] - self.tree_anchor[2]);
                if anchor_travel > 4. {
                    self.tree_travel += anchor_travel;
                    self.last_progress = now;
                    self.tree_anchor = feet;
                }
                let trip_expired = now.saturating_sub(self.tree_since) > Duration::from_secs(300);
                // Orbiting a trunk at a few blocks' distance kept
                // refreshing the travel credit above, so the trip
                // never expired and no log was ever cut: close to
                // the tree for a full minute without reaching it is
                // an approach failure, not a detour.
                if distance < 7. && self.tree_near_since.is_none() {
                    self.tree_near_since = Some(now);
                }
                let stalled_near = self
                    .tree_near_since
                    .is_some_and(|at| now.saturating_sub(at) > Duration::from_secs(60));
                // Walking three times the direct distance plus a
                // margin without arriving means the terrain between
                // here and the trunk is not passable on foot: pick a
                // different tree instead of walking the ravine out.
                let walked_out = distance > 7.
                    && self.tree_start_distance > 0.
                    && self.tree_travel > self.tree_start_distance * 3. + 30.;
                if self.tree_swim_bounces >= 2
                    || trip_expired
                    || stalled_near
                    || walked_out
                    || now.saturating_sub(self.last_progress) > Duration::from_secs(timeout)
                {
                    let reason = if self.tree_swim_bounces >= 2 {
                        "swim_bounces"
                    } else if trip_expired {
                        "trip_expired"
                    } else if stalled_near {
                        "stalled_near"
                    } else if walked_out {
                        "walked_out"
                    } else {
                        "no_progress"
                    };
                    tracing::info!(
                        ?tree,
                        distance,
                        swim_bounces = self.tree_swim_bounces,
                        "Gathering abandoned tree after no approach or harvest progress"
                    );
                    if self.tree_threatened {
                        // A trip cut short by danger or cover is not a failed
                        // approach: keep today's short rejection and event.
                        self.rejected
                            .push((tree, now + Duration::from_secs(180)));
                    } else {
                        self.reject_tree_column(
                            tree,
                            stream.current_dimension(),
                            now,
                            180,
                            reason,
                        );
                    }
                    self.tree = None;
                    self.tree_swim_bounces = 0;
                    let p = feet.map(|v| v.floor() as i32);
                    if terrain::identifier(stream, collisions, [p[0], p[1] - 1, p[2]])
                        .is_some_and(|id| id.ends_with("_leaves") || log(id))
                    {
                        self.recovery.requested = true;
                    }
                    // Move beyond this bank or cliff before choosing another nearby trunk.
                    self.next_search = now + Duration::from_secs(5);
                }
            }
        }
        if let Some((point, until)) = self.pickup {
            if now < until {
                let mut drops = Vec::new();
                stream.authority().dropped_items_into(0., &mut drops);
                if let Some(drop) = drops
                    .iter()
                    .filter(|d| {
                        d.item.identifier.as_deref().is_some_and(log)
                            && (d.position[0] - point[0]).hypot(d.position[2] - point[2]) < 6.
                            && (d.position[1] - point[1]).abs() < 16.
                    })
                    .min_by(|a, b| {
                        let gap = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                        gap(a.position).total_cmp(&gap(b.position))
                    })
                {
                    self.goal = Some(drop.position);
                    self.note("Collecting observed wood drops before harvesting again");
                    return;
                }
                // Give the server time to announce the drop after removing its block.
                if until.saturating_sub(now) > Duration::from_secs(15) {
                    self.goal = Some(point);
                    self.note("Waiting for the harvested wood drop");
                    return;
                }
            }
            self.pickup = None;
        }
        // Collect any dropped log already lying nearby before cutting more
        // trunk blocks so the first harvested log is secured immediately.
        {
            let mut drops = Vec::new();
            stream.authority().dropped_items_into(0., &mut drops);
            if let Some(drop) = drops
                .iter()
                .filter(|d| {
                    d.item.identifier.as_deref().is_some_and(log)
                        && (d.position[0] - feet[0]).hypot(d.position[2] - feet[2]) < 6.
                        && (d.position[1] - feet[1]).abs() < 4.
                })
                .min_by(|a, b| {
                    let gap = |p: [f32; 3]| (p[0] - feet[0]).hypot(p[2] - feet[2]);
                    gap(a.position).total_cmp(&gap(b.position))
                })
            {
                self.goal = Some(drop.position);
                self.note("Collecting observed wood drops before harvesting again");
                return;
            }
        }
        // Route through the verified KNOWN_LEGAL_TREES crater path and
        // structure-guarded LOS picker before falling back to local scanning.
        {
            let state = self.menu_state.clone();
            let own = self.own_structure_cells(stream.current_dimension());
            let step = self.gather_wood_step(
                stream,
                collisions,
                player,
                feet,
                now,
                self.route_blocked_hint,
                &state,
                &own,
            );
            if !matches!(step, menu::GatherStep::Blocked) {
                if matches!(step, menu::GatherStep::Ready) {
                    select_tool(player, "_axe");
                }
                return;
            }
        }
        if self.tree.is_none() && now >= self.next_search {
            self.next_search = now + Duration::from_secs(2);
            let own = self.own_structure_cells(stream.current_dimension());
            self.tree = terrain::tree(stream, collisions, feet, &self.rejected, &own);
            self.tree_interruptions = 0;
            self.tree_threatened = false;
            self.tree_near_since = None;
            self.tree_wide_checked_at = None;
            self.tree_wide_arrival = false;
            self.best_distance = f32::INFINITY;
            self.last_progress = now;
            self.tree_anchor = feet;
            self.tree_since = now;
            self.tree_travel = 0.;
            self.tree_start_distance = self.tree.map_or(0., |tree| {
                (tree[0] as f32 + 0.5 - feet[0]).hypot(tree[2] as f32 + 0.5 - feet[2])
            });
            self.tree_swim_bounces = 0;
            if let Some(tree) = self.tree {
                tracing::info!(?tree, ?feet, "Gathering selected tree");
            }
        }
        if let Some(tree) = self.tree {
            let obstruction = terrain::tree_obstruction(stream, collisions, feet, tree);
            let target = obstruction.unwrap_or(tree);
            // Keep walking goal anchored on the trunk so transient foliage hits
            // do not thrash the navigator's route while breaking leaves in reach.
            self.goal = Some(tree.map(|v| v as f32 + 0.5));
            self.mine = Some(target);
            self.mine_exact = obstruction.is_some();
            self.note(if obstruction.is_some() {
                "Clearing reachable foliage on the wood-gathering route"
            } else {
                "Approaching a nearby tree"
            });
        } else {
            if let Some((dimension, site)) = self.wood_site {
                if dimension == stream.current_dimension()
                    && (site[0] - feet[0]).hypot(site[2] - feet[2]) > 6.
                {
                    self.goal = Some(site);
                    self.note("Travelling toward a confirmed wood collection area");
                    return;
                }
                self.wood_site = None;
            }
            self.note("Exploring for a reachable tree");
        }
    }
}
