use super::*;
use inventory::inventory_ledger::InventoryTarget;

/// Cobblestone carried on a trip, enough for a furnace or a few tools.
const TRIP_COBBLE: u32 = 8;
/// Cobblestone taken back out at home for building.
const HOME_COBBLE: u32 = 64;
const BANK_LIMIT: Duration = Duration::from_secs(30);

/// When the chest is visited and why.
#[derive(Default)]
pub(super) struct Bank {
    /// The risky trip whose kit was already banked.
    trip: Option<Duration>,
    /// Start of the current visit and its last tick.
    visit: Option<(Duration, Duration)>,
    blocked_until: Duration,
    /// Kit went into the chest for a trip and hasn't come back out.
    banked: bool,
}

fn tool_kind(id: &str) -> Option<&'static str> {
    ["_sword", "_pickaxe", "_axe", "_shovel", "_hoe"]
        .into_iter()
        .find(|k| id.ends_with(k))
}

fn is_wool(id: &str) -> bool {
    id.ends_with("_wool") || id == "minecraft:wool"
}

fn is_cobble(id: &str) -> bool {
    matches!(id, "minecraft:cobblestone" | "minecraft:cobbled_deepslate")
}

fn is_valuable(id: &str) -> bool {
    matches!(
        id,
        "minecraft:iron_ingot"
            | "minecraft:gold_ingot"
            | "minecraft:copper_ingot"
            | "minecraft:raw_iron"
            | "minecraft:raw_gold"
            | "minecraft:raw_copper"
            | "minecraft:diamond"
            | "minecraft:emerald"
            | "minecraft:lapis_lazuli"
            | "minecraft:redstone"
    )
}

fn risky_trip(choice: &str) -> bool {
    matches!(
        choice,
        "hunt_animals" | "forage_food" | "explore" | "mine" | "gather_wood" | "collect_drops" | "follow_route"
    )
}

/// The best tier of each tool kind among `ids`.
fn best_tools<'a>(ids: impl Iterator<Item = &'a str>) -> BTreeMap<&'static str, u8> {
    let mut best = BTreeMap::new();
    for id in ids {
        if let Some(kind) = tool_kind(id) {
            let t = best.entry(kind).or_insert(0u8);
            *t = (*t).max(super::super::tool_tier(id));
        }
    }
    best
}

/// Whether `id` is a tool worth carrying, given the best of its kind.
fn tool_in_use(id: &str, best: &BTreeMap<&'static str, u8>) -> bool {
    tool_kind(id).is_some_and(|k| best.get(k).is_none_or(|&t| super::super::tool_tier(id) >= t))
}

fn free_slot(player: &PlayerState) -> Option<u8> {
    (0..protocol::PLAYER_INVENTORY_SLOTS).find(|s| player.inventory.ledger().backing_stack(*s).is_none())
}

/// Whether something carried is worth banking before a trip.
fn spare_kit(player: &PlayerState) -> bool {
    let best = best_tools(items(player).map(|(_, id, _)| id));
    let mut kinds = Vec::new();
    items(player).any(|(_, id, _)| {
        if let Some(kind) = tool_kind(id) {
            if !tool_in_use(id, &best) || kinds.contains(&kind) {
                return true;
            }
            kinds.push(kind);
        }
        is_wool(id) || is_valuable(id)
    }) || super::super::count(player, is_cobble) > TRIP_COBBLE
}

impl Gear {
    fn bank_trip(&self) -> Option<Duration> {
        self.active_decision
            .as_ref()
            .filter(|a| risky_trip(&a.choice))
            .map(|a| a.started_at)
    }

    fn open_owned(&mut self, player: &mut PlayerState, p: [i32; 3], message: &str) -> bool {
        if player.inventory.ledger().window_position() == Some(p)
            && player.inventory.ledger().screen_accepts_gestures()
        {
            return true;
        }
        if player.inventory.ledger().window_kind().is_some() {
            close(player);
        }
        self.goal = Some(p.map(|v| v as f32 + 0.5));
        self.use_block = Some((p, false));
        self.note(message);
        false
    }
    pub(in crate::play::gear) fn daytime_bed_stash_due(&self, player: &PlayerState) -> bool {
        let mut wool_counts: std::collections::BTreeMap<String, u32> =
            std::collections::BTreeMap::new();
        let mut planks = 0;
        let mut logs = 0;
        let mut doors = 0;
        for (_, id, count) in items(player) {
            if id.ends_with("_wool") || id == "minecraft:wool" {
                *wool_counts.entry(id.to_owned()).or_default() += count;
            } else if super::super::planks(id) {
                planks += count;
            } else if super::super::crafting::is_log(id) {
                logs += count;
            } else if super::super::door(id) {
                doors += count;
            }
        }
        let bank = &self.camp.bank;
        let trip = self.bank_trip();
        let fresh_trip = trip.is_some_and(|t| bank.trip != Some(t));
        (fresh_trip && spare_kit(player))
            // Finish a visit that this check began, and take the kit back
            // as soon as the trip is over.
            || (bank.visit.is_some() && (fresh_trip || bank.banked))
            || (bank.banked && trip.is_none() && self.active_decision.as_ref().is_none_or(|a| a.choice != "go_home"))
            || (wool_counts.values().copied().sum::<u32>() > 0
                && (self.camp.bed_registered || wool_counts.values().all(|&n| n < 3)))
            || planks >= 6
            || doors > 2
            || logs > 32
    }

    pub(in crate::play::gear) fn manage_stores(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(p) = self
            .camp
            .owned
            .iter()
            .filter(|(p, id)| {
                id == "minecraft:chest"
                    && (p[0] as f32 + 0.5 - feet[0]).hypot(p[2] as f32 + 0.5 - feet[2]) <= 20.
                    && (p[1] as f32 - feet[1]).abs() <= 8.
            })
            .min_by(|(a, _), (b, _)| {
                let da = (a[0] as f32 + 0.5 - feet[0]).hypot(a[2] as f32 + 0.5 - feet[2]);
                let db = (b[0] as f32 + 0.5 - feet[0]).hypot(b[2] as f32 + 0.5 - feet[2]);
                da.total_cmp(&db)
            })
            .map(|(p, _)| *p)
        else {
            return false;
        };
        let verified = terrain::identifier(stream, collisions, p) == Some("minecraft:chest");
        if self.continuity.chest != Some(p) || !verified {
            self.continuity.chest = verified.then_some(p);
            self.continuity.deposit = None;
            self.continuity.withdrawal = None;
            self.continuity.pending = None;
        }
        if !verified {
            self.camp.stored.clear();
            self.camp.storage_verified = None;
            return false;
        }
        if self.camp.deposit_done && now < self.camp.store_due {
            return false;
        }
        // Sealed work looks after the chest while it owns a hold.
        if self.sealed_work_owns_stores(now) || now < self.camp.bank.blocked_until {
            return false;
        }
        let trip = self.bank_trip();
        // At low health a hunt or home return must not wait behind a
        // chest visit: banking is for leaving with margin, and the
        // hunt rules already send this player home.
        if trip.is_some()
            && self.health_fraction.is_some_and(|h| h <= 0.35)
            && self.camp.bank.visit.is_none()
        {
            return false;
        }
        let began = match self.camp.bank.visit {
            Some((began, last)) if now.saturating_sub(last) < Duration::from_secs(5) => began,
            _ => now,
        };
        if now.saturating_sub(began) > BANK_LIMIT {
            self.camp.bank = Bank { trip, visit: None, blocked_until: now + Duration::from_secs(60), banked: false };
            self.events.push(json!({"kind": "kit_bank_given_up", "position": p}));
            close(player);
            return false;
        }
        self.camp.bank.visit = Some((began, now));
        let stash_for_night = self.dark || self.dusk_near;
        // Room 0 without its door changes what storage may stash: the
        // one carried door is the room's only way to close for the
        // night (R102 deposited it at 7:17:12 PM EST, one second into
        // dusk_near, and the player died outside the open room).
        let home_doorless = self
            .shelter
            .as_ref()
            .is_some_and(|site| !site.has_door(stream, collisions));
        self.pursue(
            Objective::StoreSupplies,
            "Verify and deposit supplies in the owned chest",
        );
        if !self.open_owned(player, p, "Returning to home storage") {
            return true;
        }
        let ledger = player.inventory.ledger();
        if ledger.pending_request_count() != 0 || ledger.resync_required() {
            return true;
        }
        let Some(n) = ledger.storage_slot_count() else {
            return true;
        };
        let mut stored = BTreeMap::new();
        let mut stacks = Vec::new();
        let mut stored_wool: BTreeMap<(String, u32), u32> = BTreeMap::new();
        let mut stored_planks = 0;
        for slot in 0..n {
            if let Some(stack) = ledger.storage_stack(slot as u16) {
                if let Some(item) = ledger.negotiated_item_entry(stack.network_id) {
                    let id = item.identifier.to_string();
                    *stored.entry(id.clone()).or_insert(0) += u32::from(stack.count);
                    if id.ends_with("_wool") || id == "minecraft:wool" {
                        *stored_wool.entry((id.clone(), stack.metadata)).or_default() +=
                            u32::from(stack.count);
                    } else if super::super::planks(&id) {
                        stored_planks += u32::from(stack.count);
                    }
                    stacks.push((slot as u16, id, stack.count, stack.metadata as u32));
                }
            }
        }
        if let Some((chest, item, before, carried, deposit)) = self.continuity.pending.take()
            && chest == p
        {
            let after = stored.get(&item).copied().unwrap_or(0);
            let have = super::super::count(player, |id| id == item);
            if after != before && (after > before) == deposit
                && i64::from(after) - i64::from(before) == i64::from(carried) - i64::from(have)
            {
                let at = crate::play::progress::stamp();
                if deposit {
                    self.continuity.deposit = Some(at);
                } else {
                    self.continuity.withdrawal = Some(at);
                }
                self.events.push(serde_json::json!({"kind": "storage_transfer_confirmed",
                    "position": p, "item": item, "deposit": deposit, "before": before, "after": after, "at": at}));
            }
        }
        if self.camp.stored != stored {
            self.events.push(
                serde_json::json!({"kind":"stored_supplies_observed","position":p,"items":stored}),
            );
            self.jobs.confirmed();
            self.camp.stored = stored.clone();
        }
        if let Some((started, distance, wool)) = self.hunt.wool_bank.take() {
            self.home_bed_diagnostic(
                "wool_bank_trip",
                serde_json::Value::Null,
                serde_json::json!({
                    "distance": distance,
                    "wool": wool,
                    "result": "arrived",
                    "elapsed": now.saturating_sub(started).as_secs_f64(),
                }),
                "arrived",
                Some(feet),
                now,
            );
        }
        self.camp.storage_verified = Some(super::super::super::progress::stamp());
        let mut wool_counts: std::collections::BTreeMap<(String, u32), u32> =
            std::collections::BTreeMap::new();
        for (slot, id, count) in items(player) {
            if id.ends_with("_wool") || id == "minecraft:wool" {
                let meta = player
                    .inventory
                    .ledger()
                    .backing_stack(slot)
                    .map(|s| s.metadata as u32)
                    .unwrap_or(0);
                *wool_counts.entry((id.to_owned(), meta)).or_default() += count;
            }
        }
        let combined_wool = |key: &(String, u32)| {
            wool_counts.get(key).copied().unwrap_or(0)
                + stored_wool.get(key).copied().unwrap_or(0)
        };
        let bed_wool_key = wool_counts
            .keys()
            .chain(stored_wool.keys())
            .find(|key| combined_wool(key) >= 3)
            .cloned();
        let has_table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
            || super::super::count(player, |id| id == "minecraft:crafting_table") > 0;
        let bed_planks_needed = if has_table { 3 } else { 7 };
        let day_craft_ready = !stash_for_night
            && bed_wool_key.is_some()
            && (super::super::count(player, super::super::planks) + stored_planks)
                >= bed_planks_needed;
        if day_craft_ready
            && self.at_home(feet)
            && !self.camp.bed_registered
            && self.repair.is_none()
        {
            if let Some(key) = &bed_wool_key {
                let have_wool = wool_counts.get(key).copied().unwrap_or(0);
                if have_wool < 3
                    && let Some((slot, _, count, meta)) =
                        stacks
                            .iter()
                            .find(|(_, id, _, meta)| *meta == key.1 && id == &key.0)
                            .cloned()
                {
                    let amount = (3 - have_wool).min(u32::from(count)) as u16;
                    if let Some(dest) = (0..protocol::PLAYER_INVENTORY_SLOTS)
                        .find(|s| player.inventory.ledger().backing_stack(*s).is_none())
                    {
                        self.transfer(
                            player,
                            InventoryTarget::Storage(slot),
                            InventoryTarget::Player(dest),
                            amount,
                            now,
                        );
                        return true;
                    }
                }
            }
            if super::super::count(player, super::super::planks) < bed_planks_needed {
                if let Some((slot, id, count, _)) =
                    stacks
                        .iter()
                        .find(|(_, id, _, _)| super::super::planks(id))
                        .cloned()
                {
                    let have = super::super::count(player, super::super::planks);
                    let amount = (bed_planks_needed - have).min(u32::from(count)) as u16;
                    if let Some(dest) = (0..protocol::PLAYER_INVENTORY_SLOTS)
                        .find(|s| player.inventory.ledger().backing_stack(*s).is_none())
                    {
                        self.transfer(
                            player,
                            InventoryTarget::Storage(slot),
                            InventoryTarget::Player(dest),
                            amount,
                            now,
                        );
                        return true;
                    }
                }
            }
            let safety = self.active_decision.as_ref().is_some_and(|active| {
                matches!(
                    active.choice.as_str(),
                    "sleep_in_bed" | "rest" | "flee" | "fight" | "place_bed"
                )
            });
            if safety {
                self.home_bed_diagnostic(
                    "bed_craft_blocked",
                    serde_json::Value::Null,
                    serde_json::json!({"reason": "active_safety_decision"}),
                    "active_safety_decision",
                    Some(feet),
                    now,
                );
            } else {
                let preempted = self
                    .active_decision
                    .as_ref()
                    .map(|active| active.choice.clone());
                self.active_decision = None;
                self.auto_bed_mission(stream, collisions, player, feet, now);
                if let Some(preempted) = preempted {
                    self.home_bed_diagnostic(
                        "bed_craft_preempt",
                        serde_json::Value::Null,
                        serde_json::json!({"from": preempted, "wool": bed_wool_key}),
                        "bed_materials_ready",
                        Some(feet),
                        now,
                    );
                }
                if self
                    .active_decision
                    .as_ref()
                    .is_some_and(|a| a.choice == "craft")
                {
                    return true;
                }
            }
        } else if !self.dark && !self.camp.bed_registered {
            let reason = if bed_wool_key.is_none() {
                "need_three_wool_of_one_colour"
            } else if super::super::count(player, super::super::planks) + stored_planks < 3 {
                "need_three_planks"
            } else if self.active_decision.is_some() {
                "active_decision"
            } else if self.repair.is_some() {
                "repair_in_progress"
            } else {
                "waiting_for_daylight_craft"
            };
            if self
                .bed_state
                .last_refusal_log
                .as_ref()
                .is_none_or(|(last, at)| *last != reason || now.saturating_sub(*at) >= Duration::from_secs(60))
            {
                self.bed_state.last_refusal_log = Some((reason, now));
                self.home_bed_diagnostic(
                    "bed_craft_blocked",
                    serde_json::Value::Null,
                    serde_json::json!({"reason": reason, "stored_planks": stored_planks}),
                    reason,
                    Some(feet),
                    now,
                );
            }
        }
        if !self.dark
            && self.at_home(feet)
            && super::super::count(player, super::super::door) == 0
            && self
                .shelter
                .as_ref()
                .is_some_and(|site| !site.has_door(stream, collisions))
        {
            // A stored door goes back into inventory before any plank
            // withdrawal: crafting a second door while one sits in the
            // chest leaves the room open tonight.
            if let Some((slot, _, _, _)) = stacks
                .iter()
                .find(|(_, stack_id, _, _)| super::super::door(stack_id))
                .cloned()
            {
                if let Some(dest) = (0..protocol::PLAYER_INVENTORY_SLOTS)
                    .find(|s| player.inventory.ledger().backing_stack(*s).is_none())
                {
                    tracing::info!(
                        "Storage took a door from the chest because home has none"
                    );
                    self.transfer(
                        player,
                        InventoryTarget::Storage(slot),
                        InventoryTarget::Player(dest),
                        1,
                        now,
                    );
                    return true;
                }
            }
            let mut carried_boards: std::collections::BTreeMap<String, u32> =
                std::collections::BTreeMap::new();
            for (_, id, n) in items(player) {
                if super::super::planks(id) {
                    *carried_boards.entry(id.to_owned()).or_default() += n;
                }
            }
            let door_plank = carried_boards
                .keys()
                .chain(stored.keys())
                .find(|id| {
                    super::super::planks(id)
                        && carried_boards.get(*id).copied().unwrap_or(0)
                            + stored.get(*id).copied().unwrap_or(0)
                            >= 6
                })
                .cloned();
            if let Some(id) = door_plank {
                let have = carried_boards.get(&id).copied().unwrap_or(0);
                if have < 6
                    && let Some((slot, _, count, _)) =
                        stacks.iter().find(|(_, stack_id, _, _)| stack_id == &id).cloned()
                {
                    let amount = (6 - have).min(u32::from(count)) as u16;
                    if let Some(dest) = (0..protocol::PLAYER_INVENTORY_SLOTS)
                        .find(|s| player.inventory.ledger().backing_stack(*s).is_none())
                    {
                        self.transfer(
                            player,
                            InventoryTarget::Storage(slot),
                            InventoryTarget::Player(dest),
                            amount,
                            now,
                        );
                        return true;
                    }
                }
                self.home_door_mission(stream, collisions, player, feet, now);
                if self
                    .active_decision
                    .as_ref()
                    .is_some_and(|a| a.choice == "craft")
                {
                    return true;
                }
            }
        }
        let main_wool = wool_counts.values().copied().max().unwrap_or(0);
        // The hunt and the menu only see carried wool, so a full bed set
        // stays in hand until the bed exists.
        let full_set = bed_wool_key.clone().filter(|_| {
            !self.camp.bed_registered
                && super::super::count(player, super::super::crafting::is_bed) == 0
        });
        if !stash_for_night
            && let Some(key) = &full_set
        {
            let have_wool = wool_counts.get(key).copied().unwrap_or(0);
            if have_wool < 3
                && let Some((slot, _, count, _)) = stacks
                    .iter()
                    .find(|(_, id, _, meta)| *meta == key.1 && id == &key.0)
                    .cloned()
                && let Some(dest) = free_slot(player)
            {
                let amount = (3 - have_wool).min(u32::from(count)) as u16;
                self.transfer(player, InventoryTarget::Storage(slot), InventoryTarget::Player(dest), amount, now);
                return true;
            }
        }
        let before_trip = trip.is_some() && !stash_for_night;
        // On the way back the kit stays put until the player is home.
        let returning = !before_trip
            && !stash_for_night
            && self.camp.bank.banked
            && self.active_decision.as_ref().is_some_and(|a| a.choice == "go_home");
        let best = best_tools(
            items(player).map(|(_, id, _)| id).chain(stored.keys().map(String::as_str)),
        );
        let reserve = |id: &str| -> u32 {
            if tool_kind(id).is_some() {
                return u32::from(tool_in_use(id, &best));
            }
            if is_wool(id) && !stash_for_night {
                return if full_set.as_ref().is_some_and(|(k, _)| k == id) { 3 } else { 0 };
            }
            if is_cobble(id) {
                return if before_trip || returning { TRIP_COBBLE } else { HOME_COBBLE };
            }
            if is_valuable(id) {
                return if before_trip || returning { 0 } else { 24 };
            }
            if before_trip && matches!(id, "minecraft:coal" | "minecraft:charcoal") {
                return 4;
            }
            if stash_for_night && home_doorless && super::super::door(id) {
                // Keep one door carried while home cannot close.
                1
            } else if stash_for_night && home_doorless && super::super::planks(id) {
                // And the six planks a replacement door needs.
                6
            } else if stash_for_night
                && (super::super::planks(id)
                    || super::super::log(id)
                    || super::super::door(id)
                    || id.ends_with("_wool")
                    || id == "minecraft:bed")
            {
                0
            } else if !stash_for_night && (id.ends_with("_wool") || id == "minecraft:wool") {
                if day_craft_ready
                    && bed_wool_key.as_ref().is_some_and(|(key_id, _)| key_id == id)
                    && main_wool >= 3
                {
                    3
                } else {
                    0
                }
            } else if !stash_for_night && super::super::planks(id) {
                8
            } else if id.ends_with("_wool") {
                0
            } else if id == "minecraft:bed" {
                if self.bed_stash_until.is_some_and(|until| now < until) {
                    0
                } else {
                    1
                }
            } else if super::super::health::reserve_food(id) {
                8
            } else if id.ends_with("_sword")
                || id.ends_with("_pickaxe")
                || id.ends_with("_axe")
                || id.ends_with("_shovel")
            {
                1
            } else if matches!(
                id,
                "minecraft:beef"
                    | "minecraft:porkchop"
                    | "minecraft:mutton"
                    | "minecraft:chicken"
                    | "minecraft:cod"
                    | "minecraft:salmon"
            ) {
                24
            } else if id == "minecraft:wheat" {
                24
            } else if id == "minecraft:wheat_seeds" {
                9
            } else if super::super::door(id) {
                2
            } else if super::super::planks(id)
                || super::super::log(id)
                || matches!(id, "minecraft:cobblestone" | "minecraft:dirt")
            {
                32
            } else if matches!(
                id,
                "minecraft:stick" | "minecraft:coal" | "minecraft:charcoal"
            ) {
                8
            } else if matches!(
                id,
                "minecraft:leather"
                    | "minecraft:iron_ingot"
                    | "minecraft:gold_ingot"
                    | "minecraft:raw_iron"
                    | "minecraft:raw_gold"
                    | "minecraft:diamond"
            ) {
                24
            } else if super::super::outfit::is_wearable(id) {
                1
            } else {
                0
            }
        };
        let carried: Vec<_> = items(player)
            .map(|(s, id, n)| (s, id.to_owned(), n))
            .collect();
        // Withdraw essential supplies before starting another excursion.
        for (slot, id, n, _) in stacks {
            let have = super::super::count(player, |name| name == id);
            let want = reserve(&id);
            if have >= want {
                continue;
            }
            if let Some(dest) = (0..protocol::PLAYER_INVENTORY_SLOTS)
                .find(|s| player.inventory.ledger().backing_stack(*s).is_none())
            {
                let amount = (want - have).min(u32::from(n)) as u16;
                self.transfer(
                    player,
                    InventoryTarget::Storage(slot),
                    InventoryTarget::Player(dest),
                    amount,
                    now,
                );
                return true;
            }
        }
        for (slot, id, n) in carried {
            let have = super::super::count(player, |name| name == id);
            let mut keep = reserve(&id);
            if let Some(job) = &self.jobs.active {
                if job.required_item.as_deref() == Some(&id) {
                    keep = keep.max(job.required_count);
                }
            }
            // What the trip itself gathers stays carried until it ends.
            if (before_trip || returning) && (is_cobble(&id) || is_valuable(&id)) {
                if returning || self.camp.bank.trip == trip {
                    keep = keep.max(have.min(if is_cobble(&id) { HOME_COBBLE } else { 24 }));
                } else if let Some(a) = self.active_decision.as_ref() {
                    keep = keep.max(have.saturating_sub(a.before_inventory.get(&id).copied().unwrap_or(0)));
                }
            }
            if have <= keep {
                continue;
            }
            match player
                .inventory_commands()
                .begin_deposit_count(InventoryTarget::Player(slot), n.min(have - keep) as u16)
            {
                Ok(request) => {
                    self.continuity.pending = Some((p, id.clone(), stored.get(&id).copied().unwrap_or(0), have, true));
                    self.events.push(
                        serde_json::json!({"kind":"storage_transfer_requested","request":request,
                            "item": id, "before_trip": before_trip}),
                    );
                    self.note("Waiting for server-confirmed storage deposit");
                    self.camp.next_action = now + Duration::from_millis(500);
                    return true;
                }
                Err(error) => self
                    .jobs
                    .block(&format!("Storage deposit unavailable: {error:?}")),
            }
        }
        close(player);
        self.camp.deposit_done = true;
        self.camp.store_due = now + Duration::from_secs(30);
        self.camp.bank.visit = None;
        if trip.is_some() {
            self.camp.bank.trip = trip;
        }
        if before_trip {
            self.camp.bank.banked = stored.iter().any(|(id, &n)| {
                (is_valuable(id) && n > 0) || (is_cobble(id) && super::super::count(player, |o| o == id) < HOME_COBBLE)
            });
        } else if !returning {
            self.camp.bank.banked = false;
        }
        false
    }

    /// One tick at our chest `p` during sealed work. `take` brings out what
    /// the work can use. Otherwise spares go in and `keep_cobble` stays out.
    /// True while a transfer is under way.
    pub(in crate::play::gear) fn sealed_bank_step(
        &mut self,
        player: &mut PlayerState,
        p: [i32; 3],
        take: bool,
        keep_cobble: u32,
        now: Duration,
    ) -> bool {
        let ledger = player.inventory.ledger();
        if ledger.window_position() != Some(p)
            || !ledger.screen_accepts_gestures()
            || ledger.pending_request_count() != 0
            || ledger.resync_required()
            || now < self.camp.next_action
        {
            return true;
        }
        let Some(n) = ledger.storage_slot_count() else {
            return true;
        };
        let mut stored: BTreeMap<String, u32> = BTreeMap::new();
        let mut stacks: Vec<(u16, String, u32)> = Vec::new();
        for slot in 0..n {
            if let Some(stack) = ledger.storage_stack(slot as u16)
                && let Some(item) = ledger.negotiated_item_entry(stack.network_id)
            {
                let id = item.identifier.to_string();
                *stored.entry(id.clone()).or_insert(0) += u32::from(stack.count);
                stacks.push((slot as u16, id, u32::from(stack.count)));
            }
        }
        if self.continuity.chest != Some(p) {
            self.continuity.chest = Some(p);
            self.continuity.deposit = None;
            self.continuity.withdrawal = None;
            self.continuity.pending = None;
        }
        let at = crate::play::progress::stamp();
        if let Some((chest, item, before, carried, deposit)) = self.continuity.pending.take()
            && chest == p
        {
            let after = stored.get(&item).copied().unwrap_or(0);
            let have = super::super::count(player, |id| id == item);
            if after != before && (after > before) == deposit
                && i64::from(after) - i64::from(before) == i64::from(carried) - i64::from(have)
            {
                if deposit {
                    self.continuity.deposit = Some(at);
                } else {
                    self.continuity.withdrawal = Some(at);
                }
                self.events.push(json!({"kind": "storage_transfer_confirmed", "owner": "sealed_work",
                    "position": p, "item": item, "deposit": deposit, "before": before, "after": after, "at": at}));
            }
        }
        if self.camp.stored != stored {
            self.events.push(json!({"kind": "stored_supplies_observed", "position": p, "items": stored}));
            self.camp.stored = stored.clone();
        }
        self.camp.storage_verified = Some(at);
        self.camp.bank.banked = false;
        let best = best_tools(items(player).map(|(_, id, _)| id).chain(stored.keys().map(String::as_str)));
        let wool_total = |id: &str| {
            super::super::count(player, |o| o == id) + stored.get(id).copied().unwrap_or(0)
        };
        let bed_open = !self.camp.bed_registered
            && super::super::count(player, super::super::crafting::is_bed) == 0;
        let want = |id: &str| -> Option<u32> {
            if tool_kind(id).is_some() {
                Some(u32::from(tool_in_use(id, &best)))
            } else if is_wool(id) {
                Some(if bed_open && wool_total(id) >= 3 { 3 } else { 0 })
            } else if is_cobble(id) {
                Some(if take { HOME_COBBLE } else { keep_cobble })
            } else if is_valuable(id) {
                Some(if take { 24 } else { 0 })
            } else if !take {
                None
            } else if super::super::planks(id) || super::super::crafting::is_log(id) {
                Some(16)
            } else if matches!(id, "minecraft:stick" | "minecraft:coal" | "minecraft:charcoal") {
                Some(8)
            } else if super::super::door(id) {
                Some(2)
            } else {
                None
            }
        };
        if take {
            let Some(dest) = free_slot(player) else {
                return false;
            };
            let pick = stacks.iter().find_map(|(slot, id, n)| {
                let have = super::super::count(player, |o| o == id);
                let w = want(id)?;
                (have < w).then(|| (*slot, (w - have).min(*n) as u16))
            });
            let Some((slot, amount)) = pick else {
                return false;
            };
            self.transfer(player, InventoryTarget::Storage(slot), InventoryTarget::Player(dest), amount, now);
            return true;
        }
        let moves: Vec<(u8, String, u32, u32)> = items(player)
            .filter_map(|(slot, id, n)| {
                let have = super::super::count(player, |o| o == id);
                let w = want(id)?;
                (have > w).then(|| (slot, id.to_owned(), n.min(have - w), have))
            })
            .collect();
        for (slot, id, amount, have) in moves {
            if let Ok(request) = player
                .inventory_commands()
                .begin_deposit_count(InventoryTarget::Player(slot), amount as u16)
            {
                self.continuity.pending = Some((p, id.clone(), stored.get(&id).copied().unwrap_or(0), have, true));
                self.events.push(json!({"kind": "storage_transfer_requested", "request": request,
                    "item": id, "owner": "sealed_work"}));
                self.camp.next_action = now + Duration::from_millis(500);
                return true;
            }
        }
        false
    }
    fn transfer(
        &mut self,
        player: &mut PlayerState,
        from: InventoryTarget,
        to: InventoryTarget,
        count: u16,
        now: Duration,
    ) {
        let ledger = player.inventory.ledger();
        let withdrawal = if let InventoryTarget::Storage(slot) = from
            && let Some(p) = ledger.window_position()
            && let Some(stack) = ledger.storage_stack(slot)
            && let Some(entry) = ledger.negotiated_item_entry(stack.network_id)
        {
            let id = entry.identifier.to_string();
            let have = super::super::count(player, |name| name == id);
            Some((p, id.clone(), self.camp.stored.get(&id).copied().unwrap_or(0), have, false))
        } else {
            None
        };
        match player
            .inventory_commands()
            .begin_transfer_count(from, to, count)
        {
            Ok(request) => {
                self.continuity.pending = withdrawal;
                self.events.push(serde_json::json!({"kind":"storage_transfer_requested","request":request,"count":count}));
                self.note("Waiting for server-confirmed storage transfer");
            }
            Err(error) => {
                self.jobs
                    .block(&format!("Storage transfer unavailable: {error:?}"));
                self.note("Storage transfer blocked; inventory preserved");
            }
        }
        self.camp.next_action = now + Duration::from_millis(500);
    }
    pub(super) fn cook_food(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        now: Duration,
    ) -> bool {
        let Some(p) = self
            .camp
            .owned
            .iter()
            .find(|(_, id)| id == "minecraft:furnace")
            .map(|(p, _)| *p)
        else {
            return false;
        };
        if !terrain::identifier(stream, collisions, p)
            .is_some_and(|id| matches!(id, "minecraft:furnace" | "minecraft:lit_furnace"))
        {
            return false;
        }
        self.pursue(
            Objective::CookFood,
            "Cook carried ingredients using the owned furnace",
        );
        if !self.open_owned(player, p, "Returning to the home furnace") {
            return true;
        }
        if player.inventory.ledger().pending_request_count() != 0 {
            return true;
        }
        if player.inventory.ledger().storage_stack(2).is_some() {
            match player
                .inventory_commands()
                .begin_quick_move(InventoryTarget::Storage(2))
            {
                Ok(_) => self.note("Collecting confirmed furnace output"),
                Err(e) => self
                    .jobs
                    .block(&format!("Cannot collect furnace output: {e:?}")),
            }
            self.camp.next_action = now + Duration::from_millis(500);
            return true;
        }
        if player.inventory.ledger().storage_stack(0).is_none() {
            let recipe = player
                .inventory
                .furnace_recipes(true)
                .iter()
                .find(|r| {
                    r.output.as_ref().is_some_and(|stack| {
                        player
                            .inventory
                            .ledger()
                            .negotiated_item_entry(stack.network_id)
                            .is_some_and(|i| {
                                super::super::health::safe_food(&i.identifier)
                                    || i.identifier.as_ref() == "minecraft:charcoal"
                                    || i.identifier.as_ref() == "minecraft:iron_ingot"
                                    || i.identifier.as_ref() == "minecraft:gold_ingot"
                            })
                    })
                })
                .cloned();
            if let Some(recipe) = recipe {
                match player.inventory_commands().begin_furnace_recipe(&recipe) {
                    Ok(_) => self.note("Loading furnace ingredients"),
                    Err(e) => self.jobs.block(&format!("Cannot load furnace: {e:?}")),
                }
                self.camp.next_action = now + Duration::from_millis(500);
                return true;
            }
            close(player);
            return false;
        }
        if player.inventory.ledger().storage_stack(1).is_none() {
            let fuel = items(player)
                .find(|(_, id, _)| {
                    matches!(*id, "minecraft:coal" | "minecraft:charcoal")
                        || super::super::planks(id)
                })
                .map(|(s, _, _)| s);
            if let Some(slot) = fuel {
                self.transfer(
                    player,
                    InventoryTarget::Player(slot),
                    InventoryTarget::Storage(1),
                    1,
                    now,
                );
                return true;
            }
            self.jobs.block("Furnace needs fuel; ingredients retained");
            self.note("Furnace needs fuel");
            return false;
        }
        self.note("Cooking at home; waiting for furnace output");
        true
    }
}
