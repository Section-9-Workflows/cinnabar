//! Authoritative 6-chapter survival campaign planner with interrupt-and-resume telemetry.
//!
//! Every chapter milestone is derived directly from live observed inventory, armor/offhand
//! state, sanctuary status, camp fixtures, and monument block placement. Survival reflexes
//! (combat, eating, evasion, cave escape, night shelter) pause the active chapter with an
//! explicit reason without discarding which long-term goal will resume next.

use super::{Gear, Objective, count, door, health, outfit, sword, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde::Serialize;
use std::time::Duration;

const CHAPTER_TOTAL: usize = 6;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Chapter {
    #[default]
    StarterKit,
    SanctuaryAnchor,
    ToolsAndHearth,
    CraftOutfit,
    BuildMonument,
    ExpandSanctuary,
}

impl Chapter {
    pub fn index(self) -> usize {
        match self {
            Self::StarterKit => 1,
            Self::SanctuaryAnchor => 2,
            Self::ToolsAndHearth => 3,
            Self::CraftOutfit => 4,
            Self::BuildMonument => 5,
            Self::ExpandSanctuary => 6,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::StarterKit => "STARTER KIT",
            Self::SanctuaryAnchor => "SANCTUARY & BED",
            Self::ToolsAndHearth => "TOOLS & HEARTH",
            Self::CraftOutfit => "SIGNATURE OUTFIT",
            Self::BuildMonument => "HILLSIDE MONUMENT",
            Self::ExpandSanctuary => "EXPAND SANCTUARY",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CampaignPlan {
    pub chapter: Chapter,
    pub chapter_index: usize,
    pub chapter_total: usize,
    pub title: &'static str,
    pub done: usize,
    pub total: usize,
    pub step: String,
    pub paused_by: Option<String>,
    pub summary: String,
    pub kit_done: usize,
    pub home_done: usize,
    pub hearth_done: usize,
    pub outfit_worn: usize,
    pub monument_motif: Option<&'static str>,
    pub monument_placed: usize,
    pub monument_total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monument_anchor: Option<[i32; 3]>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub monument_placements: Vec<super::camp::MonumentPlacement>,
    /// One-shot realm-chat line set when the campaign advances a chapter.
    /// Consumed by the play loop, which sends it through the normal player
    /// chat path; never persisted, so restarts do not repeat it.
    #[serde(skip)]
    pub announcement: Option<String>,
    #[serde(skip)]
    next_refresh: Duration,
    #[serde(skip)]
    last_objective: Option<Objective>,
    #[serde(skip)]
    next_portal_scan: Duration,
    #[serde(skip)]
    cached_portal: Option<(&'static str, usize, usize, bool)>,
    #[serde(skip)]
    cached_owned_len: usize,
    #[serde(skip)]
    cached_mouth: Option<[i32; 3]>,
    #[serde(skip)]
    home_refuge_verified: Option<(bool, Duration, u64)>,
    #[serde(skip)]
    home_refuge_detail: serde_json::Value,
    #[serde(skip)]
    pub home_terms: serde_json::Value,
}

impl CampaignPlan {
    pub fn hud_header(&self) -> String {
        if self.chapter_total == 0 {
            return String::new();
        }
        if self.chapter == Chapter::BuildMonument
            && let Some(motif) = self.monument_motif
        {
            return format!(
                "GOAL [{}/{}]: {} ({}/{})",
                self.chapter_index,
                self.chapter_total,
                motif.to_ascii_uppercase(),
                self.done,
                self.total
            );
        }
        format!(
            "GOAL [{}/{}]: {} ({}/{})",
            self.chapter_index, self.chapter_total, self.title, self.done, self.total
        )
    }

    pub fn hud_step(&self, live_status: &str) -> (String, bool) {
        if live_status.starts_with("Defending") {
            return (format!("PAUSED: {live_status}"), true);
        }
        if let Some(reason) = &self.paused_by {
            return (format!("PAUSED: {reason}"), true);
        }
        if !live_status.is_empty() {
            return (format!("STEP: {live_status}"), false);
        }
        (format!("STEP: {}", self.step), false)
    }

    pub fn hud_summary(&self) -> String {
        self.summary.clone()
    }
}

fn upgraded_sword(id: &str) -> bool {
    matches!(
        id,
        "minecraft:stone_sword"
            | "minecraft:iron_sword"
            | "minecraft:diamond_sword"
            | "minecraft:netherite_sword"
    )
}

fn upgraded_pickaxe(id: &str) -> bool {
    matches!(
        id,
        "minecraft:stone_pickaxe"
            | "minecraft:iron_pickaxe"
            | "minecraft:diamond_pickaxe"
            | "minecraft:netherite_pickaxe"
    )
}

fn animal_near(stream: &WorldStream, feet: [f32; 3], kind_id: &str, radius: f32) -> bool {
    stream.authority().remote_actors().any(|a| {
        health::prey(a)
            && matches!(
                &a.kind,
                protocol::ActorKind::Entity { identifier } if identifier.as_ref() == kind_id
            )
            && (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < radius
            && (a.position[1] - feet[1]).abs() < 8.
    })
}

fn compact_pause(status: &str, fallback: &str) -> String {
    let trimmed = status.trim();
    if trimmed.is_empty() {
        fallback.into()
    } else {
        trimmed.into()
    }
}

impl Gear {
    pub(in crate::play::gear) fn home_refuge_state(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        now: Duration,
    ) -> (bool, bool) {
        let loaded = self.shelter.as_ref().is_some_and(|site| {
            site.dimension == stream.current_dimension()
                && terrain::identifier(stream, collisions, site.mouth).is_some()
                && (0..super::shelter::ROOM_DEPTH).all(|depth| {
                    terrain::identifier(stream, collisions, site.cell(depth, 0, 0)).is_some()
                })
        });
        if loaded {
            let (intact_shell, holes) = self
                .shelter
                .as_ref()
                .map(|site| site.shell_status(stream, collisions))
                .unwrap_or((false, Vec::new()));
            let room_clear = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.room_clear(stream, collisions));
            let has_door = self
                .shelter
                .as_ref()
                .is_some_and(|site| site.has_door(stream, collisions));
            let ok = self.refuge_ready(stream, collisions)
                || self.adopted_home_verified(stream, collisions);
            let detail = serde_json::json!({
                "intact_shell": {
                    "ok": intact_shell,
                    "missing_count": holes.len(),
                    "missing_cells": holes.iter().take(12).collect::<Vec<_>>(),
                },
                "room_clear": {"ok": room_clear},
                "has_door": {"ok": has_door},
            });
            if self
                .campaign
                .home_refuge_verified
                .is_none_or(|(prev, _, _)| prev != ok)
                || self.campaign.home_refuge_detail != detail
            {
                self.home_bed_diagnostic(
                    "home_refuge_verified",
                    serde_json::Value::Null,
                    serde_json::json!({"ok": ok, "at": now.as_secs_f64(), "detail": detail}),
                    "home_cells_loaded",
                    None,
                    now,
                );
            }
            self.campaign.home_refuge_verified = Some((ok, now, crate::play::progress::stamp()));
            self.campaign.home_refuge_detail = detail;
            (ok, true)
        } else {
            (
                self.campaign
                    .home_refuge_verified
                    .is_some_and(|(ok, _, _)| ok),
                false,
            )
        }
    }

    fn update_home_terms(
        &mut self,
        home_refuge_ok: bool,
        home_loaded: bool,
        room0_ready: bool,
        has_table: bool,
        bed_bound: bool,
        has_chest: bool,
    ) {
        let now = crate::play::progress::stamp();
        let reason_refuge = if !home_loaded {
            if self.campaign.home_refuge_verified.is_some() {
                "home not loaded, last verified".to_owned()
            } else {
                "home not verified yet".to_owned()
            }
        } else if home_refuge_ok {
            "refuge verified".to_owned()
        } else {
            let detail = &self.campaign.home_refuge_detail;
            let hole = detail["intact_shell"]["missing_cells"][0].as_array();
            if let Some(pos) = hole {
                format!(
                    "wall hole at [{}, {}, {}]",
                    pos[0].as_i64().unwrap_or(0),
                    pos[1].as_i64().unwrap_or(0),
                    pos[2].as_i64().unwrap_or(0)
                )
            } else if detail["has_door"]["ok"] == serde_json::json!(false) {
                "door missing".to_owned()
            } else if detail["room_clear"]["ok"] == serde_json::json!(false) {
                "room not clear".to_owned()
            } else {
                "refuge shell unverified".to_owned()
            }
        };
        let bed_lost = self
            .latest_bed_event
            .as_ref()
            .is_some_and(|event| event["path"] == "bed_lost");
        let reasons = [
            reason_refuge,
            if room0_ready {
                "room 0 ready".to_owned()
            } else {
                "room 0 missing".to_owned()
            },
            if has_table {
                "owned crafting table".to_owned()
            } else {
                "no owned table".to_owned()
            },
            if bed_bound {
                "bed registered".to_owned()
            } else if bed_lost {
                "bed missing since bed_lost".to_owned()
            } else {
                "bed not registered".to_owned()
            },
            if has_chest {
                "owned chest".to_owned()
            } else {
                "no owned chest".to_owned()
            },
        ];
        let values = [
            home_refuge_ok,
            room0_ready,
            has_table,
            bed_bound,
            has_chest,
        ];
        let keys = [
            "home_refuge_ok",
            "room0_ready",
            "has_table",
            "bed_bound",
            "has_chest",
        ];
        let mut terms = serde_json::Map::new();
        for ((key, ok), reason) in keys.iter().zip(values).zip(reasons) {
            let prev_time = self.campaign.home_terms[key]["last_verified_unix"]
                .as_u64()
                .unwrap_or(now);
            let prev_ok = self.campaign.home_terms[key]["ok"].as_bool();
            let last_verified_unix = if prev_ok == Some(ok) {
                prev_time
            } else {
                now
            };
            terms.insert(
                (*key).to_owned(),
                serde_json::json!({
                    "ok": ok,
                    "last_verified_unix": last_verified_unix,
                    "reason": reason,
                }),
            );
        }
        if let Some(refuge) = terms.get_mut("home_refuge_ok")
            && let Some(obj) = refuge.as_object_mut()
            && let Some(detail) = self.campaign.home_refuge_detail.as_object()
        {
            for (key, value) in detail {
                obj.insert(key.clone(), value.clone());
            }
        }
        self.campaign.home_terms = serde_json::Value::Object(terms);
    }
    /// Seeds the campaign counters from the saved state at startup.
    ///
    /// After a restart the world, inventory and monument scan take a
    /// while to stream back in, and the first recomputes read as zeroes.
    /// The seed keeps the saved counters on the summary until the first
    /// refresh that can see the monument portal, or two minutes pass.
    pub fn seed_campaign(
        &mut self,
        kit: usize,
        home: usize,
        outfit: usize,
        placed: usize,
        total: usize,
    ) {
        let tag = |done: usize, full: usize| {
            if done >= full {
                "OK".into()
            } else {
                format!("{done}/{full}")
            }
        };
        let landmark = if total > 0 {
            format!("{placed}/{total}")
        } else {
            "0/0".into()
        };
        self.campaign_seed = Some((kit, home, outfit, placed, total));
        self.campaign_seed_since = None;
        self.campaign = CampaignPlan {
            summary: format!(
                "KIT:{}  HOME:{}  OUTFIT:{}  MONUMENT:{}",
                tag(kit, 4),
                tag(home, 5),
                tag(outfit, 5),
                landmark
            ),
            kit_done: kit,
            home_done: home,
            outfit_worn: outfit,
            monument_placed: placed,
            monument_total: total,
            // Provisional top chapter so the first real refresh does not
            // announce a chapter advance for a restart.
            chapter: Chapter::ExpandSanctuary,
            chapter_index: Chapter::ExpandSanctuary.index(),
            chapter_total: CHAPTER_TOTAL,
            ..CampaignPlan::default()
        };
    }

    /// Recomputes the authoritative 6-chapter campaign state from observed world,
    /// inventory, outfit, sanctuary, and monument progress (throttled to 4 Hz with
    /// a 2-second monument scan cache to avoid per-frame terrain queries).
    pub fn refresh_campaign(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        if self.campaign.chapter_total > 0
            && now < self.campaign.next_refresh
            && self.campaign.last_objective == Some(self.objective)
        {
            return;
        }
        let next_refresh = now + Duration::from_millis(250);
        let current_mouth = self.shelter.as_ref().map(|s| s.mouth);
        let owned_len = self.camp.owned.len();
        if now >= self.campaign.next_portal_scan
            || self.campaign.cached_owned_len != owned_len
            || self.campaign.cached_mouth != current_mouth
        {
            self.ensure_monument_anchor(stream, collisions, feet, now);
        }
        let anchor_origin = self.camp.monument_anchor.map(|a| a.origin).or(current_mouth);
        let (cached_portal, next_portal_scan) = if now >= self.campaign.next_portal_scan
            || self.campaign.cached_owned_len != owned_len
            || self.campaign.cached_mouth != anchor_origin
        {
            let fresh = self
                .portal_summary(stream, collisions)
                .map(|p| (p.motif, p.placed, p.total, p.can_place_more));
            (fresh, now + Duration::from_secs(2))
        } else {
            (self.campaign.cached_portal, self.campaign.next_portal_scan)
        };
        let has_sword = count(player, sword) > 0;
        let has_pick = count(player, |id| id.ends_with("_pickaxe")) > 0;
        let (home_refuge_ok, home_loaded) = self.home_refuge_state(stream, collisions, now);
        let adopted_home = self.adopted_home_verified(stream, collisions);
        let shelter_has_door = self
            .shelter
            .as_ref()
            .is_some_and(|s| s.has_door(stream, collisions));
        let has_door_or_refuge = count(player, door) > 0 || home_refuge_ok || shelter_has_door;
        let carried_food = count(player, health::safe_food);
        // Two emergency rations end the starter food step: insisting
        // on safe food sent the bot on a 95-block hunt that cost it
        // every tool it owned. Reserves still want real food later.
        let food_ok =
            carried_food > 0 || count(player, health::emergency_food) >= 2 || home_refuge_ok;

        // Chapter 1: Starter Kit (4 milestones).
        let kit_done = usize::from(has_sword)
            + usize::from(has_pick)
            + usize::from(has_door_or_refuge)
            + usize::from(food_ok);

        // Chapter 2: Sanctuary & Bed Anchor (5 milestones).
        let room0_ready = (self.camp.rooms >= 1 || adopted_home)
            && self.shelter.as_ref().is_some_and(|s| !s.cavity.is_empty());
        let owned_block_present = |expected: &str| {
            self.camp.owned.iter().any(|(cell, id)| {
                id == expected
                    && super::terrain::identifier(stream, collisions, *cell)
                        .is_none_or(|actual| actual == expected)
            })
        };
        let has_table = owned_block_present("minecraft:crafting_table");
        let has_chest = owned_block_present("minecraft:chest");
        let bed_bound = self.camp.bed_registered;
        let home_done = usize::from(home_refuge_ok)
            + usize::from(room0_ready)
            + usize::from(has_table)
            + usize::from(bed_bound)
            + usize::from(has_chest);
        self.update_home_terms(
            home_refuge_ok,
            home_loaded,
            room0_ready,
            has_table,
            bed_bound,
            has_chest,
        );
        let has_bed_item = count(player, |id| id.ends_with("_bed") || id == "minecraft:bed") > 0;
        let has_wool = health::wool_of_one_colour(player) >= 3;
        let sheep_near = animal_near(stream, feet, "minecraft:sheep", 32.);
        let can_bind_bed = !bed_bound && (has_bed_item || has_wool || sheep_near);

        // Chapter 3: Tools & Hearth (5 milestones).
        let good_sword = count(player, upgraded_sword) > 0;
        let good_pick = count(player, upgraded_pickaxe) > 0;
        let has_furnace = self
            .camp
            .owned
            .iter()
            .any(|(_, id)| id == "minecraft:furnace");
        let has_torches = self
            .camp
            .owned
            .iter()
            .filter(|(_, id)| id == "minecraft:torch")
            .count()
            >= 2;
        let stored_food: u32 = self
            .camp
            .stored
            .iter()
            .filter(|(id, _)| health::reserve_food(id))
            .map(|(_, n)| *n)
            .sum();
        let hearth_food_ok = carried_food >= 4 || stored_food >= 8;
        let hearth_done = usize::from(good_sword)
            + usize::from(good_pick)
            + usize::from(has_furnace)
            + usize::from(has_torches)
            + usize::from(hearth_food_ok);

        // Chapter 4: Signature Outfit (4 armor slots + offhand shield = 5).
        let armor_worn = outfit::worn_armor_count(player);
        let offhand_worn = outfit::worn_offhand(player);
        let outfit_worn = armor_worn + usize::from(offhand_worn);
        let has_iron_for_shield = count(player, |id| {
            id == "minecraft:iron_ingot" || id == "minecraft:raw_iron"
        }) > 0;
        let cow_near = animal_near(stream, feet, "minecraft:cow", 28.);
        let can_advance_outfit = self.next_outfit_craft(player).is_some()
            || outfit::has_unequipped_upgrade(player)
            || (!offhand_worn && has_iron_for_shield)
            || (armor_worn < 4 && cow_near);

        // Chapter 5: Hillside Monument (cached placed / total from portal.rs).
        let portal = cached_portal;
        // Hold the seeded counters until this refresh can see the portal
        // (world streamed in) or the seed ages out; see `seed_campaign`.
        let (kit_done, home_done, outfit_worn) = if let Some(seed) = self.campaign_seed {
            let since = *self.campaign_seed_since.get_or_insert(now);
            if portal.is_none() && now.saturating_sub(since) < Duration::from_secs(120) {
                (
                    kit_done.max(seed.0),
                    home_done.max(seed.1),
                    outfit_worn.max(seed.2),
                )
            } else {
                self.campaign_seed = None;
                (kit_done, home_done, outfit_worn)
            }
        } else {
            (kit_done, home_done, outfit_worn)
        };
        let monument_pending = portal.is_some_and(|(_, placed, total, can_place_more)| {
            can_place_more && (total == 0 || placed < total)
        });

        // Chapter 6: Expand & Thrive (4 milestones).
        let expand_done = usize::from(self.camp.rooms >= 2)
            + usize::from(self.camp.rooms >= 3)
            + usize::from(self.camp.second_exit_ready)
            + usize::from(stored_food >= 16);

        // Pick the highest-priority incomplete chapter that can make progress right now.
        let (chapter, done, total, step) = if kit_done < 4 {
            let step = if !has_sword {
                "Craft a sword for defense".into()
            } else if !has_pick {
                "Craft a pickaxe for hillside shelter".into()
            } else if !has_door_or_refuge {
                "Craft a wooden door for sanctuary".into()
            } else {
                "Gather initial food supplies".into()
            };
            (Chapter::StarterKit, kit_done, 4, step)
        } else if !home_refuge_ok || !room0_ready || !has_table || !has_chest || can_bind_bed {
            let step = if !home_refuge_ok {
                "Carve and close sunlit hillside sanctuary".into()
            } else if !room0_ready {
                "Excavate sanctuary Room 0".into()
            } else if !has_table {
                "Place indoor crafting table".into()
            } else if !bed_bound && has_bed_item {
                "Place and bind sanctuary bed".into()
            } else if !bed_bound && has_wool {
                "Craft sanctuary bed at workbench".into()
            } else if can_bind_bed {
                let wool = health::wool_of_one_colour(player);
                format!("Hunt sheep for bed wool ({wool}/3)")
            } else {
                "Place indoor storage chest".into()
            };
            (Chapter::SanctuaryAnchor, home_done, 5, step)
        } else if hearth_done < 5 {
            let step = if !good_sword {
                "Forge stone or iron sword".into()
            } else if !good_pick {
                "Forge stone or iron pickaxe".into()
            } else if !has_furnace {
                "Build and place sanctuary furnace".into()
            } else if !has_torches {
                "Craft and light sanctuary torches".into()
            } else {
                format!("Stock cooked food ({carried_food}/4)")
            };
            (Chapter::ToolsAndHearth, hearth_done, 5, step)
        } else if can_advance_outfit {
            let step = if outfit::has_unequipped_upgrade(player) {
                "Equip crafted outfit piece".into()
            } else if let Some(piece) = self.next_outfit_craft(player) {
                format!("Craft {}", piece.trim_start_matches("minecraft:"))
            } else if !offhand_worn && has_iron_for_shield {
                "Smelt iron and craft offhand shield".into()
            } else {
                let leather = count(player, |id| id == "minecraft:leather");
                let need = outfit::next_leather_needed(player);
                format!("Hunt cows for leather outfit ({leather}/{need})")
            };
            (Chapter::CraftOutfit, outfit_worn, 5, step)
        } else if monument_pending {
            let (motif, placed, total, _) = portal.unwrap();
            let step = format!("Build {motif} ({placed}/{total})");
            (Chapter::BuildMonument, placed, total.max(1), step)
        } else if armor_worn < 4 {
            let leather = count(player, |id| id == "minecraft:leather");
            let need = outfit::next_leather_needed(player);
            (
                Chapter::CraftOutfit,
                outfit_worn,
                5,
                format!("Seek cows or ore for outfit ({leather}/{need})"),
            )
        } else {
            let step = if self.camp.rooms < 2 {
                "Carve vaulted sanctuary wing 1".into()
            } else if self.camp.rooms < 3 {
                "Carve vaulted sanctuary wing 2".into()
            } else if !self.camp.second_exit_ready {
                "Tunnel second hillside exit".into()
            } else if stored_food < 16 {
                format!("Expand garden & food stores ({stored_food}/16)")
            } else {
                "Sanctuary thriving; patrolling & upgrading".into()
            };
            (Chapter::ExpandSanctuary, expand_done, 4, step)
        };

        let paused_by = match self.objective {
            Objective::Manual => Some("Automatic mode off (press G)".into()),
            Objective::Respawn => Some("Waiting for respawn".into()),
            Objective::Defend => Some(compact_pause(&self.status, "Defending against attacker")),
            Objective::Escape => Some(compact_pause(&self.status, "Evading threat / terrain exit")),
            Objective::RecoverHealth => {
                Some(compact_pause(&self.status, "Eating / recovering health"))
            }
            Objective::RecoverItems => Some("Recovering dropped gear".into()),
            Objective::Rest if chapter != Chapter::ExpandSanctuary => {
                Some("Sheltering for night or healing".into())
            }
            Objective::SecureShelter
                if self.securing_refuge && chapter != Chapter::SanctuaryAnchor =>
            {
                Some("Returning to sanctuary".into())
            }
            _ => None,
        };

        let kit_tag = if kit_done >= 4 {
            "OK".into()
        } else {
            format!("{kit_done}/4")
        };
        let home_tag = if home_done >= 5 {
            "OK".into()
        } else {
            format!("{home_done}/5")
        };
        let outfit_tag = if outfit_worn >= 5 {
            "OK".into()
        } else {
            format!("{outfit_worn}/5")
        };
        let monument_seed = if portal.is_none() {
            self.campaign_seed.map(|seed| (seed.3, seed.4))
        } else {
            None
        };
        let landmark_tag = match portal {
            Some((_, placed, total, _)) if total > 0 => format!("{placed}/{total}"),
            _ => match monument_seed {
                Some((placed, total)) if total > 0 => format!("{placed}/{total}"),
                _ => "0/0".into(),
            },
        };
        let summary =
            format!("KIT:{kit_tag}  HOME:{home_tag}  OUTFIT:{outfit_tag}  MONUMENT:{landmark_tag}");

        // Announce chapter advances in realm chat (once per advance, via
        // the play loop). The first computed chapter after a restart is
        // not an advance, so reconnects stay quiet.
        let announcement =
            if self.campaign.chapter_total > 0 && chapter.index() > self.campaign.chapter_index {
                Some(
                match chapter {
                    Chapter::StarterKit => "Back at it: gathering my starter kit.",
                    Chapter::SanctuaryAnchor => {
                        "Starter kit complete! Now carving a hillside sanctuary and placing a bed."
                    }
                    Chapter::ToolsAndHearth => {
                        "Sanctuary anchored. Forging stone tools and stocking the hearth."
                    }
                    Chapter::CraftOutfit => {
                        "Tools ready. Crafting my signature outfit, piece by piece."
                    }
                    Chapter::BuildMonument => {
                        "Outfit complete! Building the hillside monument next."
                    }
                    Chapter::ExpandSanctuary => {
                        "Monument standing. Expanding the sanctuary into a real home."
                    }
                }
                .to_string(),
            )
            } else {
                self.campaign.announcement.clone()
            };
        self.campaign = CampaignPlan {
            announcement,
            chapter,
            chapter_index: chapter.index(),
            chapter_total: CHAPTER_TOTAL,
            title: chapter.title(),
            done,
            total,
            step,
            paused_by,
            summary,
            kit_done,
            home_done,
            hearth_done,
            outfit_worn,
            monument_motif: portal.map(|(motif, _, _, _)| motif),
            monument_placed: portal.map_or(monument_seed.map_or(0, |(placed, _)| placed), |(_, placed, _, _)| placed),
            monument_total: portal.map_or(monument_seed.map_or(0, |(_, total)| total), |(_, _, total, _)| total),
            monument_anchor: self
                .camp
                .monument_anchor
                .filter(|a| a.dimension == stream.current_dimension())
                .map(|a| a.origin),
            monument_placements: self.camp.monument_placements.clone(),
            next_refresh,
            last_objective: Some(self.objective),
            next_portal_scan,
            cached_portal,
            cached_owned_len: owned_len,
            cached_mouth: anchor_origin,
            home_refuge_verified: self.campaign.home_refuge_verified,
            home_refuge_detail: self.campaign.home_refuge_detail.clone(),
            home_terms: self.campaign.home_terms.clone(),
        };
    }

    /// Forces an immediate campaign and monument scan refresh, used right after
    /// server confirmation of a newly placed monument block.
    pub(super) fn refresh_campaign_now(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) {
        self.campaign.next_refresh = Duration::ZERO;
        self.campaign.next_portal_scan = Duration::ZERO;
        self.refresh_campaign(stream, collisions, player, feet, now);
    }
}
