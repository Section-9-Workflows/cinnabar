//! Brain choices that run on the live-world pathfind engine.

use super::menu::MenuOutcome;
use super::Gear;
use crate::play::observer::pathfind::{scaffold_item, tool_suffix_for, SkillDrive, SkillOutcome};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use std::time::Duration;

impl Gear {
    pub(super) fn apply_pathfind_drive(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        drive: SkillDrive<'_>,
    ) {
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
            self.pathfind_close = true;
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
        self.note(drive.note);
    }

    /// Whether the brain's flee choice has a route under the feet. Without one
    /// the survival retreat keeps control.
    pub(in crate::play) fn flee_drives(&self) -> bool {
        self.pathfind_close
            && self
                .active_decision
                .as_ref()
                .is_some_and(|active| active.choice == "flee")
            && self.pathfind.fleeing_on_route()
    }

    pub(super) fn clear_pathfind_flags(&mut self) {
        self.pathfind.reset();
        self.pathfind_natural_cut = false;
        self.pathfind_placed_cut = false;
        self.pathfind_pillar = false;
        self.pathfind_close = false;
    }

    pub(super) fn pathfind_brain_choice(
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
        let (note, objective, reason) = match active.choice.as_str() {
            "gather_wood" => {
                self.pathfind
                    .start_collect_logs(1, player, now, active.decision_id.clone());
                (
                    "Pathfind: collecting a log",
                    super::Objective::EquipWeapon,
                    "Brain choice: gather wood",
                )
            }
            "go_home" => {
                let Some(home) = self.home_entrance().or_else(|| self.home_center()) else {
                    return MenuOutcome::None;
                };
                self.pathfind.start_go_home(home, now);
                (
                    "Pathfind: going home",
                    super::Objective::SecureShelter,
                    "Brain choice: go home to adopted house",
                )
            }
            // The route home is the same trip as go_home, on the same search.
            "follow_route"
                if active.params.get("site").and_then(|v| v.as_str()) == Some("home") =>
            {
                let Some(home) = self.home_entrance().or_else(|| self.home_center()) else {
                    return MenuOutcome::None;
                };
                self.pathfind.start_go_home(home, now);
                (
                    "Pathfind: following the route home",
                    super::Objective::Escape,
                    "Brain choice: follow route",
                )
            }
            "flee" => {
                self.pathfind.start_flee(now);
                (
                    "Pathfind: fleeing",
                    super::Objective::Escape,
                    "Brain choice: fleeing",
                )
            }
            "explore" => {
                self.pathfind.start_explore(now);
                (
                    "Pathfind: exploring",
                    super::Objective::EquipWeapon,
                    "Brain choice: explore",
                )
            }
            _ => return MenuOutcome::None,
        };
        let mut drive = SkillDrive {
            now,
            goal: None,
            mine: None,
            mine_exact: false,
            use_block: None,
            use_face: None,
            need_scaffold: false,
            note,
        };
        let outcome = self
            .pathfind
            .tick(stream, collisions, player, feet, now, &mut drive);
        self.pathfind_natural_cut = self.pathfind.natural_cut;
        self.pathfind_placed_cut = self.pathfind.placed_cut;
        self.pathfind_pillar = self.pathfind.pillar;
        if let Some(goal) = drive.goal {
            self.goal = Some(goal);
            self.pathfind_close = true;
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
        self.pursue(objective, reason);
        self.note(drive.note);
        match outcome {
            SkillOutcome::Active => MenuOutcome::Active,
            SkillOutcome::Succeeded { detail } => {
                tracing::info!(%detail, choice = %active.choice, position = ?feet, "Pathfind skill finished");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                self.pathfind_close = false;
                let mut done = active;
                done.succeeded = true;
                let record = self.decision_record(&done, "succeeded", None, player);
                self.active_decision = None;
                MenuOutcome::Finished(record)
            }
            SkillOutcome::Failed { reason } => {
                tracing::info!(%reason, choice = %active.choice, position = ?feet, "Pathfind skill failed");
                self.pathfind.reset();
                self.pathfind_natural_cut = false;
                self.pathfind_placed_cut = false;
                self.pathfind_pillar = false;
                self.pathfind_close = false;
                self.finish_decision(&reason, now, stream, player, feet)
            }
        }
    }
}
