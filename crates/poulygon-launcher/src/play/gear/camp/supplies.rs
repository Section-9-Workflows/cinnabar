use super::*;
impl Gear {
    /// Follow negotiated recipe ingredients; never pretend a submitted craft produced an item.
    pub(super) fn ensure_supply(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
        wanted: &str,
        amount: u32,
        chain: &mut Vec<String>,
    ) -> bool {
        if super::super::count(player, |id| id == wanted) >= amount {
            if let Some(job) = &mut self.jobs.active {
                job.required_item = None;
                job.required_count = 0;
            }
            return true;
        }
        if chain.iter().any(|id| id == wanted) {
            self.jobs
                .block("Recipe dependency cycle; a raw resource is needed");
            return false;
        }
        chain.push(wanted.into());
        if let Some(job) = &mut self.jobs.active {
            job.required_item = Some(wanted.into());
            job.required_count = amount;
        }
        if player.inventory.ledger().pending_request_count() != 0 || self.waiting_craft.is_some() {
            return false;
        }
        if wanted.ends_with("_log") {
            close(player);
            select_tool(player, "_axe");
            self.gather(stream, collisions, player, feet, now);
            return false;
        }
        if wanted.ends_with("_wool") || wanted == "minecraft:wool" {
            let sheep = stream
                .authority()
                .remote_actors()
                .filter(|a| super::super::health::prey(a))
                .filter(|a| {
                    matches!(&a.kind, protocol::ActorKind::Entity { identifier }
                        if identifier.as_ref() == "minecraft:sheep")
                })
                .filter(|a| (a.position[0] - feet[0]).hypot(a.position[2] - feet[2]) < 32.)
                .filter(|a| super::super::health::open_ground(stream, collisions, a.position))
                .min_by(|a, b| {
                    ((a.position[0] - feet[0]).hypot(a.position[2] - feet[2]))
                        .total_cmp(&((b.position[0] - feet[0]).hypot(b.position[2] - feet[2])))
                });
            if let Some(a) = sheep {
                self.hunt_target = Some(a.runtime_id);
                self.goal = Some(a.position);
                if super::super::count(player, super::super::sword) > 0 {
                    select_tool(player, "_sword");
                }
                self.note("Gathering wool and food from an unowned sheep");
            }
            return false;
        }
        if wanted == "minecraft:wheat_seeds" {
            let base = feet.map(|v| v.floor() as i32);
            for radius in 1i32..=8 {
                for x in -radius..=radius {
                    for z in -radius..=radius {
                        let p = [base[0] + x, base[1], base[2] + z];
                        if terrain::identifier(stream, collisions, p).is_some_and(|id| {
                            matches!(
                                id,
                                "minecraft:short_grass"
                                    | "minecraft:tallgrass"
                                    | "minecraft:tall_grass"
                            )
                        }) && super::super::escape::safe_resource_cut(stream, collisions, p)
                        {
                            self.mine = Some(p);
                            self.mine_exact = true;
                            self.goal = Some(p.map(|v| v as f32 + 0.5));
                            self.note("Gathering grass seeds for the protected plot");
                            return false;
                        }
                    }
                }
            }
            self.jobs.block("No safe grass source for seeds observed");
            return false;
        }
        if wanted == "minecraft:torch"
            && super::super::count(player, |id| {
                id == "minecraft:coal" || id == "minecraft:charcoal"
            }) == 0
            && self
                .camp
                .owned
                .iter()
                .any(|(_, id)| id == "minecraft:furnace")
            && self.cook_food(stream, collisions, player, now)
        {
            // A torch recipe needs coal or charcoal; the owned furnace can make
            // charcoal from wood when no coal ore is nearby.
            return false;
        }
        // Open the full workbench catalog before deciding that an ingredient has no recipe.
        let raw = matches!(
            wanted,
            "minecraft:cobblestone" | "minecraft:coal" | "minecraft:dirt" | "minecraft:charcoal"
        );
        if !raw && player.inventory.ledger().window_kind() != Some(protocol::WindowKind::Workbench)
        {
            if let Some(table) = self.table {
                if terrain::identifier(stream, collisions, table)
                    == Some("minecraft:crafting_table")
                {
                    self.goal = Some(table.map(|v| v as f32 + 0.5));
                    self.use_block = Some((table, false));
                    self.note("Opening home workbench to prepare required supplies");
                    return false;
                }
            }
            player
                .inventory
                .ledger_mut()
                .request_personal_open(stream.local_player_runtime_id());
        }
        let recipes = if raw {
            Vec::new()
        } else {
            player.inventory.book_recipes(false, true, 0, usize::MAX)
        };
        let output_name = |entry: &inventory::BookRecipe| {
            player
                .inventory
                .ledger()
                .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                .map(|v| v.identifier.to_string())
        };
        let recipe = recipes
            .iter()
            .find(|r| output_name(r).as_deref() == Some(wanted));
        if let Some(recipe) = recipe {
            if recipe.craftable {
                self.craft(player, wanted, now);
                return false;
            }
            let mut needs: BTreeMap<String, u32> = BTreeMap::new();
            for ingredient in recipe.recipe.recipe().ingredients().iter().flatten() {
                let accepts = |id: &str| {
                    if ingredient.is_tag() {
                        protocol::vanilla_tag_contains(ingredient.name(), id) == Some(true)
                    } else {
                        id == ingredient.name()
                    }
                };
                let candidate = items(player)
                    .find(|(_, id, _)| accepts(id))
                    .map(|(_, id, _)| id.to_owned())
                    .or_else(|| {
                        recipes
                            .iter()
                            .filter_map(output_name)
                            .find(|id| accepts(id))
                    })
                    .or_else(|| (!ingredient.is_tag()).then(|| ingredient.name().to_owned()));
                let Some(id) = candidate else {
                    self.jobs.block(&format!(
                        "No supported resource for recipe tag {}",
                        ingredient.name()
                    ));
                    self.note("Recipe needs a resource that has not been identified");
                    return false;
                };
                *needs.entry(id).or_default() += u32::from(ingredient.count());
            }
            for (id, needed) in needs {
                if super::super::count(player, |name| name == id) < needed {
                    self.ensure_supply(stream, collisions, player, feet, now, &id, needed, chain);
                    return false;
                }
            }
            self.jobs
                .block("Ingredients present but server recipe is not currently craftable");
            return false;
        }
        close(player);
        if wanted.ends_with("_planks") {
            let log = items(player)
                .find(|(_, id, _)| super::super::log(id))
                .map(|(_, id, _)| id.to_owned());
            if log.is_some() {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
                self.craft(player, "planks", now);
            } else {
                self.gather(stream, collisions, player, feet, now);
            }
            return false;
        }
        if wanted == "minecraft:charcoal" {
            self.cook_food(stream, collisions, player, now);
            return false;
        }
        if matches!(
            wanted,
            "minecraft:cobblestone" | "minecraft:coal" | "minecraft:dirt"
        ) {
            if wanted != "minecraft:dirt"
                && !items(player).any(|(_, id, _)| id.ends_with("_pickaxe"))
            {
                self.ensure_supply(
                    stream,
                    collisions,
                    player,
                    feet,
                    now,
                    "minecraft:wooden_pickaxe",
                    1,
                    chain,
                );
                return false;
            }
            let base = feet.map(|v| v.floor() as i32);
            let mut best: Option<([i32; 3], i32)> = None;
            for x in -8..=8 {
                for z in -8..=8 {
                    for y in 0..=2 {
                        let p = [base[0] + x, base[1] + y, base[2] + z];
                        if self.shelter.as_ref().is_some_and(|s| s.near_shell(p)) {
                            continue;
                        }
                        let matches = terrain::identifier(stream, collisions, p).is_some_and(
                            |id| match wanted {
                                "minecraft:cobblestone" => id == "minecraft:stone",
                                "minecraft:coal" => id == "minecraft:coal_ore",
                                _ => matches!(id, "minecraft:dirt" | "minecraft:grass_block"),
                            },
                        );
                        if !matches
                            || !super::super::escape::safe_resource_cut(stream, collisions, p)
                        {
                            continue;
                        }
                        // A head-height block hides the one below it from the
                        // mining ray, so it takes that block's place and rank.
                        if y == 1
                            && let Some((chosen, _)) = &mut best
                            && *chosen == [p[0], base[1], p[2]]
                        {
                            *chosen = p;
                            continue;
                        }
                        let score = x * x + z * z + 4 * y * y;
                        if best.is_none_or(|(_, s)| score < s) {
                            best = Some((p, score));
                        }
                    }
                }
            }
            if let Some((p, _)) = best {
                select_tool(
                    player,
                    if wanted == "minecraft:dirt" {
                        "_shovel"
                    } else {
                        "_pickaxe"
                    },
                );
                self.mine = Some(p);
                self.mine_exact = true;
                self.goal = Some(p.map(|v| v as f32 + 0.5));
                self.note(&format!("Gathering {wanted} for the active home job"));
            } else {
                self.jobs
                    .block(&format!("No safe reachable source of {wanted} observed"));
                self.note("Resource job blocked; preserving home and supplies");
            }
            return false;
        }
        self.jobs
            .block(&format!("Required resource unavailable: {wanted}"));
        self.note(&format!("Waiting for a supported source of {wanted}"));
        false
    }
}
