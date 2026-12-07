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

impl Gear {
    pub fn inventory_reply(&mut self, event: &protocol::InventoryEvent) {
        let protocol::InventoryEvent::Response(event) = event else {
            return;
        };
        let Some(craft) = &mut self.waiting_craft else {
            return;
        };
        for reply in event
            .responses
            .iter()
            .filter(|r| r.request_id == craft.request)
        {
            craft.accepted = Some(reply.status == protocol::StackResponseStatus::Accepted);
            self.events
                .push(json!({"kind":"craft_response", "request":craft.request,
                "output":craft.output, "status":format!("{:?}", reply.status)}));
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
