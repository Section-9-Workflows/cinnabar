//! A small walled food plot uses nearby natural water; no water placement is assumed.
use super::*;
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Garden {
    pub origin: Option<[i32; 3]>,
    pub entrance: Option<[i32; 3]>,
    pub cells: Vec<[i32; 3]>,
}
impl Gear {
    pub(super) fn tend_garden(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        self.pursue(
            Objective::TendCrops,
            "Maintain a protected crop plot and replant after harvest",
        );
        if self.camp.garden.origin.is_none() {
            let Some(site) = &self.shelter else {
                return false;
            };
            let base = site.mouth;
            'site: for radius in 6i32..=16 {
                for x in -radius..=radius {
                    for z in [-radius, radius] {
                        let origin = [base[0] + x, base[1], base[2] + z];
                        let clear = (-2..=2).all(|dx| {
                            (-2..=2).all(|dz| {
                                matches!(
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [origin[0] + dx, origin[1] - 1, origin[2] + dz]
                                    ),
                                    Some("minecraft:dirt" | "minecraft:grass_block")
                                ) && (0..3).all(|h| {
                                    terrain::identifier(
                                        stream,
                                        collisions,
                                        [origin[0] + dx, origin[1] + h, origin[2] + dz],
                                    ) == Some("minecraft:air")
                                })
                            })
                        });
                        let water = (-4..=4).any(|dx| {
                            (-4..=4).any(|dz| {
                                terrain::identifier(
                                    stream,
                                    collisions,
                                    [origin[0] + dx, origin[1] - 1, origin[2] + dz],
                                ) == Some("minecraft:water")
                            })
                        });
                        if !clear || !water {
                            continue;
                        }
                        self.camp.garden.origin = Some(origin);
                        self.camp.garden.entrance = Some([origin[0], origin[1], origin[2] - 2]);
                        self.camp.garden.cells = (-1..=1)
                            .flat_map(|dx| {
                                (-1..=1)
                                    .map(move |dz| [origin[0] + dx, origin[1] - 1, origin[2] + dz])
                            })
                            .collect();
                        break 'site;
                    }
                }
            }
        }
        let Some(origin) = self.camp.garden.origin else {
            self.jobs.block(
                "No clear irrigated plot observed near home; food gathering remains available",
            );
            return false;
        };
        let entrance = self.camp.garden.entrance.unwrap();
        // A two-block boundary prevents walking mobs entering while crops are tended.
        for h in 0..2 {
            for x in -2i32..=2 {
                for z in -2i32..=2 {
                    if x.abs() != 2 && z.abs() != 2 {
                        continue;
                    }
                    let p = [origin[0] + x, origin[1] + h, origin[2] + z];
                    if p[0] == entrance[0] && p[2] == entrance[2] {
                        continue;
                    }
                    if self
                        .camp
                        .owned
                        .iter()
                        .any(|(q, id)| *q == p && id == "minecraft:cobblestone")
                        && terrain::identifier(stream, collisions, p)
                            == Some("minecraft:cobblestone")
                    {
                        continue;
                    }
                    if !self.ensure_supply(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "minecraft:cobblestone",
                        1,
                        &mut Vec::new(),
                    ) {
                        return true;
                    }
                    self.place_owned(
                        stream,
                        collisions,
                        player,
                        p,
                        feet,
                        "minecraft:cobblestone",
                        now,
                    );
                    return true;
                }
            }
        }
        let lamp = [origin[0] - 2, origin[1] + 2, origin[2] - 2];
        if terrain::identifier(stream, collisions, lamp) != Some("minecraft:torch") {
            if !self.ensure_supply(
                stream,
                collisions,
                player,
                feet,
                now,
                "minecraft:torch",
                1,
                &mut Vec::new(),
            ) {
                return true;
            }
            self.place_owned(
                stream,
                collisions,
                player,
                lamp,
                feet,
                "minecraft:torch",
                now,
            );
            return true;
        }
        if !terrain::identifier(stream, collisions, entrance).is_some_and(super::super::door) {
            let door = items(player)
                .find(|(_, id, _)| super::super::door(id))
                .map(|(_, id, _)| id.to_owned());
            let Some(door) = door else {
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
            self.place_owned(stream, collisions, player, entrance, feet, &door, now);
            return true;
        }
        let center = [
            origin[0] as f32 + 0.5,
            origin[1] as f32,
            origin[2] as f32 + 0.5,
        ];
        let inside = (feet[0] - center[0]).abs() < 1.5 && (feet[2] - center[2]).abs() < 1.5;
        if !inside {
            self.goal = Some(center);
            if super::super::shelter::open_bit(stream, collisions, entrance) == Some(false) {
                self.use_block = Some((entrance, false));
            }
            self.note("Entering the protected food plot");
            return true;
        }
        if super::super::shelter::open_bit(stream, collisions, entrance) == Some(true) {
            self.use_block = Some((entrance, false));
            self.note("Closing the food plot entrance");
            return true;
        }
        for ground in self.camp.garden.cells.clone() {
            let crop = [ground[0], ground[1] + 1, ground[2]];
            match terrain::identifier(stream, collisions, ground) {
                Some("minecraft:farmland") => {}
                Some("minecraft:dirt" | "minecraft:grass_block") => {
                    if !self.ensure_supply(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "minecraft:wooden_hoe",
                        1,
                        &mut Vec::new(),
                    ) {
                        return true;
                    }
                    select_tool(player, "_hoe");
                    self.goal = Some(ground.map(|v| v as f32 + 0.5));
                    self.use_block = Some((ground, true));
                    self.note("Preparing garden soil");
                    return true;
                }
                _ => {
                    self.jobs
                        .block("Garden soil changed; preserving unfamiliar blocks");
                    return false;
                }
            }
            match terrain::identifier(stream, collisions, crop) {
                Some("minecraft:air") => {
                    let seed = items(player)
                        .find(|(_, id, _)| *id == "minecraft:wheat_seeds")
                        .map(|(s, _, _)| s);
                    let Some(seed) = seed else {
                        self.ensure_supply(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "minecraft:wheat_seeds",
                            9,
                            &mut Vec::new(),
                        );
                        return true;
                    };
                    if equip(player, seed, stream.local_player_runtime_id()) {
                        self.goal = Some(ground.map(|v| v as f32 + 0.5));
                        self.use_block = Some((ground, true));
                        self.note("Replanting the food plot");
                    }
                    return true;
                }
                Some("minecraft:wheat") => {
                    // Bone meal from the bones skeletons drop speeds
                    // one crop instead of waiting out the growth.
                    let meal = items(player)
                        .find(|(_, id, _)| *id == "minecraft:bone_meal")
                        .map(|(s, _, _)| s);
                    if let Some(slot) = meal {
                        if equip(player, slot, stream.local_player_runtime_id()) {
                            self.goal = Some(crop.map(|v| v as f32 + 0.5));
                            self.use_block = Some((crop, true));
                            self.note("Feeding wheat with bone meal");
                        }
                        return true;
                    }
                    if super::super::count(player, |id| id == "minecraft:bone") > 0
                        && !self.ensure_supply(
                            stream,
                            collisions,
                            player,
                            feet,
                            now,
                            "minecraft:bone_meal",
                            1,
                            &mut Vec::new(),
                        )
                    {
                        return true;
                    }
                    let mature = terrain::runtime_id(stream, crop)
                        .and_then(|id| {
                            collisions.block_canonical_state(stream.network_id_mode(), id)
                        })
                        .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                        .is_some_and(|s| {
                            s["growth"].get("value").unwrap_or(&s["growth"]).as_i64() == Some(7)
                        });
                    if mature {
                        self.goal = Some(crop.map(|v| v as f32 + 0.5));
                        self.mine = Some(crop);
                        self.mine_exact = true;
                        self.note("Harvesting mature wheat; seeds reserved for replanting");
                        return true;
                    }
                }
                _ => {
                    self.jobs.block("Unrecognized crop; leaving it untouched");
                    return false;
                }
            }
        }
        false
    }
}
