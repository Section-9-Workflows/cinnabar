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
        self.gather(stream, collisions, player, feet, now);
        true
    }

    /// A remembered workbench is useful only while its local approach remains practical.
    /// Never adopts another player's crafting table: refreshes only our own placed tables.
    pub(super) fn local_table(
        &mut self,
        stream: &WorldStream,
        collisions: &gameplay::movement::PhysicsCollisionRegistries,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.refresh_own_table(stream, collisions, feet, now);
    }
}
