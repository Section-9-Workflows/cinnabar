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
        let mut bed = 0;
        for (_, id, count) in items(player) {
            if id.ends_with("_wool") || id == "minecraft:wool" {
                *wool_counts.entry(id.to_owned()).or_default() += count;
            } else if super::super::planks(id) {
                planks += count;
            } else if super::super::crafting::is_log(id) {
                logs += count;
            } else if super::super::door(id) {
                doors += count;
            } else if id == "minecraft:bed" {
                bed += count;
            }
        }
        let main_wool = wool_counts.values().copied().max().unwrap_or(0);
        let total_wool: u32 = wool_counts.values().copied().sum();
        (main_wool >= 3 && total_wool > 3)
            || bed > 0
            || doors > 2
            || planks > 32
            || logs > 32
    }

    pub(in crate::play::gear) fn manage_stores(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        _feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(p) = self
            .camp
            .owned
            .iter()
            .find(|(_, id)| id == "minecraft:chest")
            .map(|(p, _)| *p)
        else {
            return false;
        };
        if terrain::identifier(stream, collisions, p) != Some("minecraft:chest") {
            self.camp.stored.clear();
            self.camp.storage_verified = None;
            return false;
        }
        if self.camp.deposit_done && now < self.camp.store_due {
            return false;
        }
        let stash_for_night = self.dark || self.dusk_near;
        let bed_stuff_day = !stash_for_night && self.daytime_bed_stash_due(player);
        let stash_bed_parts = stash_for_night || bed_stuff_day;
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
        for slot in 0..n {
            if let Some(stack) = ledger.storage_stack(slot as u16) {
                if let Some(item) = ledger.negotiated_item_entry(stack.network_id) {
                    *stored.entry(item.identifier.to_string()).or_insert(0) +=
                        u32::from(stack.count);
                    stacks.push((slot as u16, item.identifier.to_string(), stack.count));
                }
            }
        }
        if self.camp.stored != stored {
            self.events.push(
                serde_json::json!({"kind":"stored_supplies_observed","position":p,"items":stored}),
            );
            self.jobs.confirmed();
            self.camp.stored = stored;
        }
        self.camp.storage_verified = Some(super::super::super::progress::stamp());
        let mut wool_counts: std::collections::BTreeMap<String, u32> = std::collections::BTreeMap::new();
        for (_, id, n) in items(player) {
            if id.ends_with("_wool") || id == "minecraft:wool" {
                *wool_counts.entry(id.to_owned()).or_default() += n;
            }
        }
        let main_wool = wool_counts.values().copied().max().unwrap_or(0);
        let reserve = |id: &str| -> u32 {
            if stash_for_night
                && (super::super::planks(id)
                    || super::super::log(id)
                    || super::super::door(id)
                    || id.ends_with("_wool")
                    || id == "minecraft:bed")
            {
                0
            } else if stash_bed_parts && id == "minecraft:bed" {
                0
            } else if id.ends_with("_wool") {
                if wool_counts.get(id).copied().unwrap_or(0) >= main_wool {
                    3
                } else {
                    0
                }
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
        for (slot, id, n) in stacks {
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
        match player
            .inventory_commands()
            .begin_transfer_count(from, to, count)
        {
            Ok(request) => {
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
