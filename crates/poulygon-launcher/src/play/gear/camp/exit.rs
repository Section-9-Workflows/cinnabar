use super::*;
impl Gear {
    pub(super) fn secure_second_exit(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let site = self.shelter.as_mut().unwrap();
        if site.exit.is_none() {
            for across in 11..=22 {
                let outside = site.cell(6, 0, across);
                if terrain::identifier(stream, collisions, outside) != Some("minecraft:air")
                    || terrain::identifier(
                        stream,
                        collisions,
                        [outside[0], outside[1] + 1, outside[2]],
                    ) != Some("minecraft:air")
                    || !terrain::identifier(
                        stream,
                        collisions,
                        [outside[0], outside[1] - 1, outside[2]],
                    )
                    .is_some_and(terrain::natural_solid)
                {
                    continue;
                }
                let door = site.cell(6, 0, across - 1);
                let mut cavity = site.cavity.clone();
                for a in 10..across {
                    for h in 0..2 {
                        cavity.push(site.cell(6, h, a));
                    }
                }
                site.exit = Some((door, outside));
                if site.safe_cavity(stream, collisions, &cavity) {
                    site.cavity = cavity;
                    break;
                }
                site.exit = None;
            }
        }
        let Some((p, _)) = self.shelter.as_ref().unwrap().exit else {
            self.jobs
                .block("Second exit needs a verified dry opening; existing home retained");
            return false;
        };
        if self.excavate_room(stream, collisions, player) {
            return true;
        }
        if !terrain::identifier(stream, collisions, p).is_some_and(super::super::door) {
            let id = items(player)
                .find(|(_, id, _)| super::super::door(id))
                .map(|(_, id, _)| id.to_owned());
            let Some(id) = id else {
                self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "minecraft:oak_door",
                    1,
                    &mut Vec::new(),
                );
                return true;
            };
            self.place_owned(stream, collisions, player, p, feet, &id, now);
            return true;
        }
        if super::super::shelter::open_bit(stream, collisions, p) == Some(true) {
            self.goal = Some(p.map(|v| v as f32 + 0.5));
            self.use_block = Some((p, false));
            self.note("Securing the second exit");
            return true;
        }
        self.camp.second_exit_ready =
            super::super::shelter::open_bit(stream, collisions, p) == Some(false);
        false
    }
}
