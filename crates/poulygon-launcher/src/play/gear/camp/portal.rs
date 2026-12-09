//! Distinctive timber-and-stone entrance portal framing for the sanctuary mouth.
//! Places only into confirmed air cells with solid footing beneath, preserving
//! existing terrain and any unfamiliar nearby blocks.
use super::*;

impl Gear {
    /// Frame the exterior doorway with cobblestone/plank jambs, an overhead lintel,
    /// and a welcoming entry torch so the shelter is both well-lit and visually unique.
    pub(super) fn build_portal(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let jamb_material = super::super::items(player)
            .find(|(_, id, _)| *id == "minecraft:cobblestone")
            .or_else(|| super::super::items(player).find(|(_, id, _)| super::super::planks(id)))
            .map(|(_, id, _)| id.to_owned());
        let has_torch = super::super::count(player, |id| id == "minecraft:torch") > 0;

        // Flanking stone/plank gateposts at depth -1, across -1 and +1 (bottom then upper),
        // crowned with entry torches so the sanctuary entrance is lit and recognizable.
        let targets: [([i32; 3], Option<&str>, bool); 6] = [
            (site.cell(-1, 0, -1), jamb_material.as_deref(), false),
            (site.cell(-1, 0, 1), jamb_material.as_deref(), false),
            (site.cell(-1, 1, -1), jamb_material.as_deref(), false),
            (site.cell(-1, 1, 1), jamb_material.as_deref(), false),
            (
                site.cell(-1, 2, -1),
                has_torch.then_some("minecraft:torch"),
                true,
            ),
            (
                site.cell(-1, 2, 1),
                has_torch.then_some("minecraft:torch"),
                true,
            ),
        ];
        for (p, item, is_torch) in targets {
            let Some(item) = item else {
                continue;
            };
            if terrain::identifier(stream, collisions, p) != Some("minecraft:air") {
                continue;
            }
            let below = [p[0], p[1] - 1, p[2]];
            let supported = terrain::identifier(stream, collisions, below)
                .is_some_and(terrain::shelter_shell_solid);
            if !supported {
                continue;
            }
            if terrain::stand_beside(stream, collisions, p, feet).is_none() {
                continue;
            }
            if is_torch {
                self.note("Lighting the sanctuary entrance portal");
            } else {
                self.note("Framing the sanctuary entrance portal");
            }
            self.place_owned(stream, collisions, player, p, feet, item, now);
            return true;
        }
        false
    }
}
