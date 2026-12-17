//! Owned doors are shared by travel, construction and rest.
use super::*;
impl Gear {
    pub fn access_doors(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) {
        if !self.enabled || self.eating {
            return;
        }
        let Some(mut goal) = self.goal else {
            return;
        };
        if self.mine.is_none() && self.use_block.is_none() {
            if let Some(step) = self.doorstep_first(feet, goal) {
                goal = step;
                self.goal = Some(step);
            }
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
            if (feet[1] - center[1]).abs() > 2. || distance > 3. {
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
            // During a refuge return the mouth door is handled by
            // the shelter logic, but doors further up the neck were
            // nobody's job and deadlocked the entry: opening on the
            // route stays allowed while securing, closing waits.
            if (!open && crosses)
                || (!self.securing_refuge
                    && !self.recovering()
                    && open
                    && !crosses
                    && distance > 1.2)
            {
                self.mine = None;
                self.use_block = Some((p, false));
                if open {
                    // Hold position inside while closing the shelter door so we
                    // do not drift out through the open doorway.
                    self.goal = None;
                }
                if !self.recovering() {
                    self.note(if open {
                        "Closing the entrance behind us"
                    } else {
                        "Opening the owned entrance on the work route"
                    });
                }
                return;
            }
        }
    }
}
