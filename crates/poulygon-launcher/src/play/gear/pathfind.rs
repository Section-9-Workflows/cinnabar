//! Small hook: a brain gather_wood choice runs collect(log) on the pathfind engine.

use super::menu::MenuOutcome;
use super::Gear;
use crate::play::observer::pathfind::{scaffold_item, tool_suffix_for, SkillDrive, SkillOutcome};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

impl Gear {
    pub(super) fn pathfind_gather_wood(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> MenuOutcome {
        let Some(active) = self.active_decision.clone() else {
            return MenuOutcome::None;
        };
        if active.choice != "gather_wood" {
            return MenuOutcome::None;
        }
        self.pathfind.start_collect_logs(1, player, now);
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note: "Pathfind: collecting a log",
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
        }
        if let Some(mine) = drive.mine {
            self.mine = Some(mine);
            self.mine_exact = drive.mine_exact;
            if let Some(id) = super::terrain::identifier(stream, collisions, mine) {
                if let Some(suffix) = tool_suffix_for(id) {
                    super::select_tool(player, suffix);
                }
            }
        }
        if drive.need_scaffold {
            let slot = super::items(player)
                .find(|(_, id, n)| *n > 0 && scaffold_item(id))
                .map(|(slot, _, _)| slot);
            if let Some(slot) = slot {
                super::equip(player, slot, stream.local_player_runtime_id());
            }
        }
        if let Some(use_block) = drive.use_block {
            self.use_block = Some(use_block);
            self.use_face = drive.use_face;
        }
        self.pursue(super::Objective::EquipWeapon, "Brain choice: gather wood");
        self.note(drive.note);
        match outcome {
            SkillOutcome::Active => MenuOutcome::Active,
            SkillOutcome::Succeeded { detail } => {
                tracing::info!(%detail, position = ?feet, "Pathfind collect finished");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                let mut done = active;
                done.succeeded = true;
                let record = self.decision_record(&done, "succeeded", None, player);
                self.active_decision = None;
                MenuOutcome::Finished(record)
            }
            SkillOutcome::Failed { reason } => {
                tracing::info!(%reason, position = ?feet, "Pathfind collect failed");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                self.finish_decision(&reason, now, stream, player, feet)
            }
        }
    }
}
