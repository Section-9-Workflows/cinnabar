//! Weapon first, then a pickaxe, then the refuge door.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Gather,
    Craft,
    CloseRefuge,
}

/// The tool gear.rs will craft from carried materials, and the number
/// of planks its head needs when it must be wooden. Shared so the starter
/// wood budget and the recipe agree without repeating item ids or limits.
pub(super) fn starter_tool(player: &player_state::PlayerState, pickaxe: bool) -> (&'static str, u32) {
    let cobble = count(player, |id| id == "minecraft:cobblestone");
    let iron = count(player, |id| id == "minecraft:iron_ingot");
    if pickaxe {
        if iron >= 3 {
            ("minecraft:iron_pickaxe", 0)
        } else if cobble >= 3 {
            ("minecraft:stone_pickaxe", 0)
        } else {
            ("minecraft:wooden_pickaxe", 3)
        }
    } else if iron >= 2 {
        ("minecraft:iron_sword", 0)
    } else if cobble >= 2 {
        ("minecraft:stone_sword", 0)
    } else {
        ("minecraft:wooden_sword", 2)
    }
}

impl Gear {
    fn starter_stage(&mut self, stage: Stage) {
        if self.jobs.starter != stage {
            self.events
                .push(serde_json::json!({"kind":"starter_stage_changed",
                "from":self.jobs.starter,"stage":stage}));
            self.jobs.starter = stage;
        }
    }

    /// Preserve the starter batch across interruptions and recalculate only missing supplies.
    pub(super) fn gather_starter(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let weapon = count(player, sword) == 0;
        let pick = count(player, |id| id.ends_with("_pickaxe")) == 0;
        let door = count(player, door) == 0
            && !self
                .shelter
                .as_ref()
                .is_some_and(|s| s.has_door(stream, collisions));
        if !weapon && !pick && !door {
            self.starter_stage(Stage::CloseRefuge);
            return false;
        }
        let table =
            self.table.is_none() && count(player, |id| id == "minecraft:crafting_table") == 0;
        let table_boards = if table { 4 } else { 0 };
        // Arm first: two logs make a table, sticks and a wooden sword.
        // Waiting for pickaxe and door wood as one batch repeatedly
        // lost the whole harvest to a death before anything was craft.
        let for_pickaxe = !weapon && pick;
        let head_boards = starter_tool(player, for_pickaxe).1;
        let boards_needed = if weapon || pick {
            head_boards
                + table_boards
                // Batching the door with it left a bot holding three logs,
                // enough for a pickaxe and its table, still gathering at nightfall.
                + if count(player, |id| id == "minecraft:stick")
                    < if for_pickaxe { 2 } else { 1 }
                {
                    2
                } else {
                    0
                }
        } else {
            6 + table_boards
        };
        let boards = count(player, planks);
        let logs = count(player, log);
        if self.jobs.starter == Stage::CloseRefuge || boards + logs * 4 < boards_needed {
            self.starter_stage(Stage::Gather);
        }
        if self.jobs.starter == Stage::Gather && boards + logs * 4 >= boards_needed {
            self.starter_stage(Stage::Craft);
        }
        if self.jobs.starter != Stage::Gather {
            return false;
        }
        self.pursue(
            Objective::EquipWeapon,
            if weapon {
                "Gather enough wood for a weapon before further exposure"
            } else if pick {
                "Gather enough wood for a pickaxe"
            } else {
                "Gather enough wood for a refuge door"
            },
        );
        if let Some(job) = &mut self.jobs.active {
            job.required_item = Some("wood_plank_equivalent".into());
            job.required_count = boards_needed;
        }
        close(player);
        select_tool(player, "_axe");
        self.gather(stream, collisions, feet, now);
        true
    }

    /// A remembered workbench is useful only while its local approach remains practical.
    pub(super) fn local_table(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        if let Some(table) = self.table {
            let nearby = (table[0] as f32 + 0.5 - feet[0]).hypot(table[2] as f32 + 0.5 - feet[2])
                <= 28.
                && (table[1] as f32 - feet[1]).abs() <= 10.;
            // A newly placed table still needs its server terrain update;
            // keep the candidate through the whole unverified window so a
            // single stale read cannot discard a workbench that is really
            // standing there (the bot then crafted a second one and died
            // travelling between them).
            if nearby && now < self.table_unverified_until {
                return;
            }
            let verified = self.table_dimension == Some(stream.current_dimension())
                && nearby
                && terrain::identifier(stream, collisions, table)
                    == Some("minecraft:crafting_table");
            if verified {
                self.table_misses = 0;
            } else {
                self.table_misses = self.table_misses.saturating_add(1);
            }
            if !verified && self.table_misses >= 10 {
                self.events.push(
                    serde_json::json!({"kind":"workbench_reconsidered", "position":table,
                    "reason":"Workbench is not verified within the local work area",
                    "dimension_ok":self.table_dimension == Some(stream.current_dimension()),
                    "nearby":nearby,
                    "identifier":terrain::identifier(stream, collisions, table)}),
                );
                self.table = None;
                self.table_dimension = None;
                self.table_misses = 0;
                // Do not rescan on the next tick: a table just outside the
                // retention range was rediscovered and discarded every tick.
                self.next_search = now + Duration::from_secs(5);
            }
        }
        // Rediscover a verified workbench in the local work area. Placed
        // tables used to be lost forever after one stale read; the nearest
        // confirmed table within walking range is adopted instead.
        if self.table.is_none() && now >= self.next_search {
            let base = feet.map(|v| v.floor() as i32);
            let mut best: Option<([i32; 3], f32)> = None;
            for x in base[0] - 16..=base[0] + 16 {
                for y in base[1] - 4..=base[1] + 4 {
                    for z in base[2] - 16..=base[2] + 16 {
                        let p = [x, y, z];
                        if terrain::identifier(stream, collisions, p)
                            == Some("minecraft:crafting_table")
                        {
                            let d = (x as f32 + 0.5 - feet[0]).hypot(z as f32 + 0.5 - feet[2]);
                            // Adopt only inside the retention range above,
                            // or the table is discarded again next tick.
                            if d <= 20.
                                && (y as f32 - feet[1]).abs() <= 8.
                                && best.is_none_or(|(_, bd)| d < bd)
                            {
                                best = Some((p, d));
                            }
                        }
                    }
                }
            }
            if let Some((table, _)) = best {
                tracing::info!(?table, "Rediscovered verified crafting table nearby");
                self.table = Some(table);
                self.table_dimension = Some(stream.current_dimension());
                self.table_misses = 0;
                self.table_use_attempts = 0;
                self.events
                    .push(serde_json::json!({"kind":"workbench_rediscovered", "position":table}));
            }
        }
    }
}
