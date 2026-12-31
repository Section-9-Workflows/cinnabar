use super::*;
use inventory::inventory_ledger::InventoryTarget;

impl Gear {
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
        wool_counts.values().copied().sum::<u32>() > 0 || planks >= 6 || doors > 2 || logs > 32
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
        let reserve = |id: &str| -> u32 {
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
                        serde_json::json!({"kind":"storage_transfer_requested","request":request}),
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
