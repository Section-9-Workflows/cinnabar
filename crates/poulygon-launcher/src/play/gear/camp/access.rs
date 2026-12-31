//! Owned doors are shared by travel, construction and rest.
use super::*;
impl Gear {
    pub fn access_doors(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
        eye: [f32; 3],
        now: std::time::Duration,
    ) {
        if !self.enabled || self.eating || self.active_decision.as_ref().is_some_and(|active| {
            active.choice == "sleep_in_bed" || (active.choice == "place_bed" && self.in_closed_refuge)
        }) {
            return;
        }
        // A gather_wood trip owns the work goal; the doorstep substitution
        // below kept pulling it back to the house entrance on every tick and
        // cleared the observer's route before the trip could reach a tree.
        // Still open the door when physically inside our own shelter trying to leave.
        if self
            .active_decision
            .as_ref()
            .is_some_and(|active| active.choice == "gather_wood")
            && self.doorstep_exit(feet).is_none()
        {
            return;
        }
        let owned_job = self.mine.is_some()
            || self.use_block.is_some()
            || self.tunnel_out.is_some()
            || self.door_hands_off;
        self.door_close_wait.retain(|(_, until)| *until > now);
        let Some(mut goal) = self.goal else {
            return;
        };
        // The doorway owner is walking to its own closed door and opens it
        // once it is in view. Its planned steps go over or around that door,
        // so a horizontal crossing here is false. On R101 the overrides below
        // held the player above the door for 4 s. A player leaving from
        // inside keeps the shared handling.
        let approach_owned = self.door_approach_owned() && self.doorstep_exit(feet).is_none();
        if let Some(step) = self.doorstep_first(feet, goal) {
            goal = step;
            self.goal = Some(step);
        }
        let mut doors: Vec<_> = self
            .camp
            .owned
            .iter()
            .filter(|(_, id)| super::super::door(id))
            .map(|(p, _)| *p)
            .collect();
        if let Some(site) = &self.shelter {
            doors.push(site.mouth);
            // Doors the camp placed inside the entry neck are not in
            // the owned list yet, so nothing opened them: the route
            // to the room centre dead-ended at a closed inner door
            // the bot itself had hung.
            for depth in -1..=3 {
                let p = site.cell(depth, 0, 0);
                if super::super::terrain::identifier(stream, collisions, p)
                    .is_some_and(super::super::door)
                    && !doors.contains(&p)
                {
                    doors.push(p);
                }
            }
        }
        for p in doors {
            let site = self
                .shelter
                .as_ref()
                .filter(|site| (-1..=3).any(|depth| site.cell(depth, 0, 0) == p));
            let Some(open) = site.map_or_else(
                || super::super::shelter::open_bit(stream, collisions, p),
                |site| site.neck_door_open(stream, collisions, p),
            ) else {
                continue;
            };
            let center = [p[0] as f32 + 0.5, p[1] as f32, p[2] as f32 + 0.5];
            let dx = goal[0] - feet[0];
            let dz = goal[2] - feet[2];
            let len = dx * dx + dz * dz;
            let along = if len > 0.01 {
                ((center[0] - feet[0]) * dx + (center[2] - feet[2]) * dz) / len
            } else {
                -1.
            };
            let crosses = (0.0..=1.0).contains(&along)
                && (feet[0] + along * dx - center[0]).hypot(feet[2] + along * dz - center[2]) < 0.8;
            let distance = (feet[0] - center[0]).hypot(feet[2] - center[2]);
            let far = (feet[1] - center[1]).abs() > 2. || distance > 3.;
            if approach_owned
                && !open
                && crosses
                && distance <= 7.
                && self.shelter.as_ref().is_some_and(|home| {
                    let (depth, height, across) = home.local_coords(p);
                    home.dimension == stream.current_dimension()
                        && across == 0
                        && (-1..=3).contains(&depth)
                        && (0..=1).contains(&height)
                })
            {
                let reason = if far { "skipped_goal_rewrite" } else { "skipped_early_open" };
                self.note_door_approach_kept(reason, p, feet, now);
                continue;
            }
            if far {
                // Too far to toggle, but the goal lies through this
                // closed door and the walking route treats it as a
                // wall: walk up to the near side first, then the
                // toggle range below can open it.
                if !open && crosses && distance <= 7. {
                    let toward = [feet[0] - center[0], feet[2] - center[2]];
                    let len = (toward[0].powi(2) + toward[1].powi(2)).sqrt().max(0.001);
                    self.goal = Some([
                        center[0] + toward[0] / len * 1.2,
                        center[1],
                        center[2] + toward[1] / len * 1.2,
                    ]);
                    self.note("Approaching a closed door on the route");
                    return;
                }
                continue;
            }
            if open && !crosses && distance > 1.2 {
                // `tick_home_doorway_plug` keeps the shelter door open in clear
                // daylight; closing it here fights that owner for 3 s until
                // `door_close_given_up` fires.
                if self.securing_refuge
                    || self.recovering()
                    || owned_job
                    || (site.is_some() && !self.dark && !self.dusk_near && !self.after_dawn)
                {
                    continue;
                }
                if self.door_close_wait.iter().any(|(cell, until)| *cell == p && now < *until) {
                    continue;
                }
                let own_open = super::super::shelter::open_bit(stream, collisions, p);
                if own_open == Some(false) {
                    continue;
                }
                let world = sim::PaletteWorld::for_movement(
                    stream.collision_store(),
                    collisions.registry(stream.network_id_mode()),
                    stream.current_dimension(),
                );
                let aim = super::super::terrain::block_center(&world, p);
                let toward = std::array::from_fn::<_, 3, _>(|i| aim[i] - eye[i]);
                let distance = toward.iter().map(|v| v * v).sum::<f32>().sqrt();
                if distance > f64::from(super::super::INTERACTION_DISTANCE) as f32 {
                    continue;
                }
                let direction = toward.map(|v| v / distance.max(0.01));
                let ray = world
                    .block_interaction_ray_current(
                        sim::Vec3::new(eye[0].into(), eye[1].into(), eye[2].into()),
                        sim::Vec3::new(direction[0].into(), direction[1].into(), direction[2].into()),
                        f64::from(super::super::INTERACTION_DISTANCE),
                    )
                    .ok()
                    .flatten();
                let hit = ray.as_ref().filter(|hit| {
                    hit.block_pos == p
                        || (hit.block_pos == [p[0], p[1] + 1, p[2]]
                            && collisions
                                .block_identifier(stream.network_id_mode(), hit.runtime_id)
                                .is_some_and(super::super::door))
                });
                if hit.is_none() {
                    continue;
                }
                let began = self
                    .door_close_since
                    .filter(|(cell, _)| *cell == p)
                    .map(|(_, at)| at)
                    .unwrap_or(now);
                if now.saturating_sub(began) >= std::time::Duration::from_secs(3) {
                    self.door_close_wait.push((p, now + std::time::Duration::from_secs(30)));
                    self.door_close_since = None;
                    self.events.push(serde_json::json!({
                        "kind": "door_close_given_up", "door": p, "position": feet,
                        "ray_hit": true,
                        "hit": ray.map(|h| h.block_pos),
                    }));
                    continue;
                }
                self.door_close_since = Some((p, began));
                self.mine = None;
                self.use_block = Some((p, false));
                // Hold position inside while closing the shelter door so we
                // do not drift out through the open doorway.
                self.goal = None;
                if !self.recovering() {
                    self.note("Closing the entrance behind us");
                }
                return;
            }
            if !open {
                if self.door_close_since.is_some_and(|(cell, _)| cell == p) {
                    self.door_close_since = None;
                }
                self.door_close_wait.retain(|(cell, _)| *cell != p);
            }
            // During a refuge return the mouth door is handled by
            // the shelter logic, but doors further up the neck were
            // nobody's job and deadlocked the entry: opening on the
            // route stays allowed while securing, closing waits.
            if !open && crosses {
                self.mine = None;
                self.use_block = Some((p, false));
                if !self.recovering() {
                    self.note("Opening the owned entrance on the work route");
                }
                return;
            }
        }
    }
}
