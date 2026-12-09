//! Commit to a local material batch before spending it on starter equipment.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    #[default]
    Gather,
    Craft,
    CloseRefuge,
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
        let pick = !weapon && count(player, |id| id.ends_with("_pickaxe")) == 0;
        let door = !weapon
            && count(player, door) == 0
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
        let sticks = u32::from(weapon) + 2 * u32::from(pick);
        let stick_boards = if count(player, |id| id == "minecraft:stick") < sticks {
            2
        } else {
            0
        };
        let boards_needed = 2 * u32::from(weapon)
            + 3 * u32::from(pick)
            + 6 * u32::from(door)
            + 4 * u32::from(table)
            + stick_boards;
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
            } else {
                "Gather a local batch for pickaxe and refuge door"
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
                <= 20.
                && (table[1] as f32 - feet[1]).abs() <= 8.;
            // A newly placed table still needs its server terrain update.
            if nearby && now < self.next_action {
                return;
            }
            if self.table_dimension != Some(stream.current_dimension())
                || !nearby
                || terrain::identifier(stream, collisions, table)
                    != Some("minecraft:crafting_table")
            {
                self.events.push(
                    serde_json::json!({"kind":"workbench_reconsidered", "position":table,
                    "reason":"Workbench is not verified within the local work area"}),
                );
                self.table = None;
                self.table_dimension = None;
            }
        }
    }
}
