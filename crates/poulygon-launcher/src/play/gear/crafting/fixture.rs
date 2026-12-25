//! Placement of the player's own fixtures in the adopted house.
//!
//! The spot comes from `home_fixture_spots`. The player walks there, places the
//! block, and counts it as its own only once the server's terrain shows it.
use super::super::drive::{STEP_RADIUS, one_step_away};
use super::super::home::FixtureSpot;
use super::super::{Gear, close, equip, items, terrain};
use super::table::overlaps_player;
use super::{
    CraftState, MAX_TABLE_PLACE_ATTEMPTS, TABLE_AIM_TIMEOUT, TABLE_PLACE_CONFIRM_TIMEOUT,
};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

const CHEST: &str = "minecraft:chest";
const FURNACE: &str = "minecraft:furnace";
/// The block still stands this long after the click, so it is not only expected.
const SETTLED: Duration = Duration::from_secs(1);
/// Longest walk to one spot before another one is tried.
const WALK_LIMIT: Duration = Duration::from_secs(20);

impl Gear {
    /// Whether the player still needs a storage chest of its own at home.
    pub(super) fn needs_home_chest(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.home_adopted_now()
            && self.camp.bed_registered
            && !self.camp.owned.iter().any(|(cell, kind)| {
                kind == CHEST
                    && terrain::identifier(stream, collisions, *cell).is_none_or(|id| id == CHEST)
            })
    }

    /// Whether the player still needs a furnace of its own at home.
    pub(super) fn needs_home_furnace(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> bool {
        self.home_adopted_now()
            && self.camp.bed_registered
            && !self.camp.owned.iter().any(|(cell, kind)| {
                kind == FURNACE
                    && terrain::identifier(stream, collisions, *cell)
                        .is_none_or(super::smelt::is_furnace_block)
            })
    }

    /// Places a carried `block` at home, against a wall or beside the crafting
    /// table. `Ok(true)` once the server's terrain shows it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn execute_place_fixture(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        block: &'static str,
        beside_table: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if let Some(sent_at) = self.craft_state.place_sent_at
            && let Some((cell, _, _)) = self.craft_state.place_target
        {
            let waited = now.saturating_sub(sent_at);
            let standing = terrain::identifier(stream, collisions, cell) == Some(block);
            if standing && waited >= SETTLED {
                self.record_placed_fixture(cell, block, stream.current_dimension());
                close(player);
                self.craft_state = CraftState::default();
                self.note("Fixture placed at home");
                return Ok(true);
            }
            if standing || waited < TABLE_PLACE_CONFIRM_TIMEOUT {
                self.goal = None;
                self.note("Waiting for server confirmation of the fixture");
                return Ok(false);
            }
            return self.next_fixture_spot(player, cell, now);
        }
        // Our own night walls come out before a walk through the house.
        if self.clearing_own_walls(stream, collisions, player, feet) {
            return Ok(false);
        }
        let Some(slot) = items(player)
            .find(|(_, id, _)| *id == block)
            .map(|(slot, _, _)| slot)
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("missing_fixture");
        };
        let target = self
            .craft_state
            .place_target
            .filter(|(cell, _, _)| self.fixture_fits(stream, collisions, *cell, now))
            .map(|(cell, ground, stand)| FixtureSpot { cell, ground, stand })
            .or_else(|| {
                let spots = self.home_fixture_spots(stream, collisions, feet, now);
                let spot = if beside_table {
                    spots.beside_table
                } else {
                    spots.against_wall
                };
                tracing::info!(block, ?spot, ?feet, "Home fixture spot chosen");
                spot
            });
        let Some(FixtureSpot { cell, ground, stand }) = target else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("no_fixture_spot");
        };
        self.craft_state.place_target = Some((cell, ground, stand));

        let in_position =
            !overlaps_player(feet, cell) && Self::sees_top(stream, collisions, ground, feet).0;
        if !in_position {
            self.craft_state.aim_wait_since = None;
            let since = *self.craft_state.position_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= WALK_LIMIT {
                return self.next_fixture_spot(player, cell, now);
            }
            close(player);
            if one_step_away(feet, stand) {
                self.clear_pathfind_flags();
                self.goal = Some(stand);
                self.craft_state.stepping_to_stand = true;
            } else if !self.bed_walk_with_pathfind(
                stream,
                collisions,
                player,
                feet,
                stand,
                STEP_RADIUS,
                now,
                "Pathfind: walking to the fixture spot",
            ) {
                self.goal = Some(stand);
            }
            self.note("Walking to a free spot at home for our fixture");
            return Ok(false);
        }

        self.clear_pathfind_flags();
        self.craft_state.position_wait_since = None;
        self.goal = None;
        if !equip(player, slot, stream.local_player_runtime_id()) {
            self.craft_state.aim_wait_since = None;
            self.note("Moving the fixture into the hotbar");
            return Ok(false);
        }
        if now >= self.next_action {
            let since = *self.craft_state.aim_wait_since.get_or_insert(now);
            if now.saturating_sub(since) >= TABLE_AIM_TIMEOUT {
                return self.next_fixture_spot(player, cell, now);
            }
            self.use_block = Some((ground, true));
            self.use_face = Some(1);
            self.placing_fixture = Some(block);
            self.note("Placing our own fixture at home");
        }
        Ok(false)
    }

    /// Sets `cell` aside and tries another spot, or fails after a few of them.
    fn next_fixture_spot(
        &mut self,
        player: &mut PlayerState,
        cell: [i32; 3],
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.rejected.push((cell, now + Duration::from_secs(60)));
        self.clear_pathfind_flags();
        self.craft_state.place_target = None;
        self.craft_state.place_sent_at = None;
        self.craft_state.aim_wait_since = None;
        self.craft_state.position_wait_since = None;
        self.craft_state.place_attempts = self.craft_state.place_attempts.saturating_add(1);
        if self.craft_state.place_attempts < MAX_TABLE_PLACE_ATTEMPTS {
            return Ok(false);
        }
        close(player);
        self.craft_state = CraftState::default();
        Err("fixture_placement_failed")
    }

    /// The movement layer sent the click that places the fixture.
    pub(super) fn fixture_used(&mut self, block: &str, now: Duration) {
        self.craft_state.place_sent_at = Some(now);
        self.events.push(json!({
            "kind": "fixture_place_requested",
            "block": block,
            "position": self.craft_state.place_target.map(|(cell, _, _)| cell),
        }));
    }

    fn record_placed_fixture(&mut self, cell: [i32; 3], block: &'static str, dimension: i32) {
        self.camp.owned.retain(|(at, kind)| {
            *at != cell
                && !(kind == CHEST && block == CHEST)
                && !(kind == FURNACE && block == FURNACE)
        });
        self.camp.owned.push((cell, block.to_owned()));
        self.last_placed_block = Some((cell, block));
        self.events.push(json!({
            "kind": "fixture_placed",
            "block": block,
            "position": cell,
            "dimension": dimension,
        }));
    }
}
