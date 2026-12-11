//! A finished inventory request is not necessarily a successful craft.
use super::{Gear, close, count};
use player_state::PlayerState;
use serde_json::json;
use std::time::Duration;

pub(super) struct Craft {
    request: i32,
    output: String,
    before: u32,
    accepted: Option<bool>,
}

impl Craft {
    pub fn new(request: i32, output: String, before: u32) -> Self {
        Self {
            request,
            output,
            before,
            accepted: None,
        }
    }
}

pub(super) fn acutely_starving(player: &PlayerState) -> bool {
    player
        .facts
        .hunger()
        .is_some_and(|h| u32::from(h.current()) * 10 <= u32::from(h.maximum()).max(1) * 3)
}

impl Gear {
    /// True when unarmed and already carrying enough materials to craft a sword immediately.
    pub(super) fn ready_to_craft_weapon(&self, player: &PlayerState) -> bool {
        if count(player, super::sword) > 0 {
            return false;
        }
        let planks_eq = count(player, super::planks) + count(player, super::log) * 4;
        let sticks = count(player, |id| id == "minecraft:stick");
        let has_table =
            self.table.is_some() || count(player, |id| id == "minecraft:crafting_table") > 0;
        let stick_boards = if sticks >= 1 { 0 } else { 2 };
        let table_boards = if has_table { 0 } else { 4 };
        let head_boards = if count(player, |id| id == "minecraft:iron_ingot") >= 2
            || count(player, |id| id == "minecraft:cobblestone") >= 2
        {
            0
        } else {
            2
        };
        planks_eq >= head_boards + stick_boards + table_boards
    }

    pub fn inventory_reply(&mut self, event: &protocol::InventoryEvent) {
        match event {
            protocol::InventoryEvent::Open(open) => {
                tracing::info!(
                    window_type = open.window_type,
                    position = ?open.position,
                    "Inventory container opened"
                );
                return;
            }
            protocol::InventoryEvent::Close(closed) => {
                tracing::info!(
                    window_type = closed.window_type,
                    server_initiated = closed.server_initiated,
                    "Inventory container closed"
                );
                return;
            }
            protocol::InventoryEvent::Response(event) => {
                let Some(craft) = &mut self.waiting_craft else {
                    return;
                };
                for reply in event
                    .responses
                    .iter()
                    .filter(|r| r.request_id == craft.request)
                {
                    craft.accepted = Some(reply.status == protocol::StackResponseStatus::Accepted);
                    self.events.push(json!({"kind":"craft_response", "request":craft.request,
                        "output":craft.output, "status":format!("{:?}", reply.status)}));
                }
            }
            _ => {}
        }
    }

    /// A rejected request can be replanned; an unanswered request must not be replayed.
    pub(super) fn settle_craft(
        &mut self,
        player: &mut PlayerState,
        runtime: u64,
        now: Duration,
    ) -> bool {
        let Some(craft) = &self.waiting_craft else {
            return false;
        };
        let after = count(player, |name| name == craft.output);
        if craft.accepted == Some(false) {
            self.events.push(
                json!({"kind":"craft_rejected", "request":craft.request, "output":craft.output}),
            );
            self.waiting_craft = None;
            close(player);
            self.next_action = now + Duration::from_secs(5);
            self.note("Server rejected craft; reopening inventory before replanning");
            return true;
        }
        if after > craft.before && !player.inventory.ledger().resync_required() {
            self.events.push(
                json!({"kind":"craft_output_observed", "request":craft.request,
                "output":craft.output, "increase":after-craft.before,
                "accepted":craft.accepted}),
            );
            self.waiting_craft = None;
            return false;
        }
        if now >= self.next_action {
            player.inventory.ledger_mut().request_personal_open(runtime);
            self.next_action = now + Duration::from_secs(5);
        }
        self.note("Waiting for authoritative craft output; request will not be duplicated");
        true
    }
}
