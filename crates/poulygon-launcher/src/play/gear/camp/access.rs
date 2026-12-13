//! Owned doors are shared by travel, construction and rest.
use super::*;
impl Gear {
    pub fn access_doors(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        feet: [f32; 3],
    ) {
        if !self.enabled || self.eating || self.securing_refuge {
            return;
        }
        let Some(goal) = self.goal else {
            return;
        };
        let mut doors: Vec<_> = self
            .camp
            .owned
            .iter()
            .filter(|(_, id)| super::super::door(id))
            .map(|(p, _)| *p)
            .collect();
        if let Some(site) = &self.shelter {
            doors.push(site.mouth);
        }
        for p in doors {
            let Some(open) = super::super::shelter::open_bit(stream, collisions, p) else {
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
                continue;
            }
            if (!open && crosses) || (!self.recovering() && open && !crosses && distance > 1.2) {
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
