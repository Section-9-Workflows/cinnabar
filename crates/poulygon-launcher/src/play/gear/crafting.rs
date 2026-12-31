//! Authoritative crafting chain, recipe requests, and crafting-table placement.
//!
//! A finished inventory request is not necessarily a successful craft: every
//! submitted recipe waits for server confirmation or rejection before reporting
//! success or failure.
pub(super) mod fixture;
pub(super) mod smelt;
pub(super) mod table;
use super::menu::{ActiveDecision, MenuState};
use super::{Gear, Objective, close, count, door, equip, items, log, planks, sword, terrain};
use chunk_pipeline::WorldStream;
use gameplay::movement::PhysicsCollisionRegistries;
use inventory::inventory_ledger::{DropSource, InventoryTarget};
use player_state::PlayerState;
use serde_json::json;
use smelt::{FURNACE_COBBLE, FURNACE_ITEM, PLACE_FURNACE_ITEM, smelt_output_static};
use std::{collections::BTreeMap, time::Duration};
use table::{can_interact_block, cell_center, horizontal_dist, stand_near_table};

const CRAFT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(8);
const CRAFT_EQUIP_TIMEOUT: Duration = Duration::from_secs(6);
const WINDOW_OPEN_TIMEOUT: Duration = Duration::from_secs(8);
const RECIPE_MISSING_TIMEOUT: Duration = Duration::from_secs(2);
const TABLE_PLACE_CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const TABLE_AIM_TIMEOUT: Duration = Duration::from_secs(4);
const POSITION_STALL_TIMEOUT: Duration = Duration::from_secs(8);
const ROUTE_BLOCKED_TIMEOUT: Duration = Duration::from_secs(20);
const STALE_WAITING_CRAFT_TIMEOUT: Duration = Duration::from_secs(12);
const CRAFT_DROP_RETRY_COOLDOWN: Duration = Duration::from_secs(30);
const MAX_TABLE_OPEN_ATTEMPTS: u8 = 8;
const MAX_TABLE_PLACE_ATTEMPTS: u8 = 3;
const HOME_TABLE_APPROACH_DIST: f32 = 14.;
const HOME_TABLE_APPROACH_DY: f32 = 6.;
const LOCAL_TABLE_MAX_DIST: f32 = 14.;
const LOCAL_TABLE_MAX_DY: f32 = 6.;

pub(super) const PLACE_TABLE_ITEM: &str = "place_crafting_table";
const PLACE_CHEST_ITEM: &str = "place_chest";
const PLACE_TORCH_ITEM: &str = "place_torch";
/// Planks for one storage chest.
const CHEST_BOARDS: u32 = 8;

pub(super) struct Craft {
    request: i32,
    output: String,
    before: u32,
    accepted: Option<bool>,
    submitted_at: Duration,
}

impl Craft {
    pub(super) fn output(&self) -> &str {
        &self.output
    }

    pub fn new(request: i32, output: String, before: u32, submitted_at: Duration) -> Self {
        Self {
            request,
            output,
            before,
            accepted: None,
            submitted_at,
        }
    }
}

/// Per-decision state for the menu-driven crafting chain, reset whenever a new
/// brain decision starts or finishes.
#[derive(Default)]
pub(super) struct CraftState {
    decision_id: Option<String>,
    /// Resolved step item pinned on the first tick of a decision so a stale
    /// item param from the previous observation advances cleanly without
    /// drifting mid-craft.
    resolved_item: Option<String>,
    /// This step only prepares the target item (bed or replacement stone pickaxe) the choice is for.
    for_prep: bool,
    phase_started: Option<Duration>,
    window_open_since: Option<Duration>,
    recipe_missing_since: Option<Duration>,
    route_blocked_since: Option<Duration>,
    position_wait_since: Option<Duration>,
    aim_wait_since: Option<Duration>,
    /// Newly crafted tool or weapon being moved into the hotbar and selected.
    equip_output: Option<(String, Duration)>,
    /// True while closing the last 0.85 m onto a table stand or placement cell
    /// inside the observer's 0.7 m arrival radius.
    stepping_to_stand: bool,
    /// Planned `(destination, ground, stand)` for crafting-table or fixture placement.
    place_target: Option<([i32; 3], [i32; 3], [f32; 3])>,
    place_sent_at: Option<Duration>,
    place_attempts: u8,
    /// Authoritative output count before a smelt choice began.
    smelt_before: Option<u32>,
    /// When the furnace began waiting for the current smelt output.
    smelt_wait_since: Option<Duration>,
    /// When fuel was last transferred into the furnace fuel slot.
    fuel_loaded_at: Option<Duration>,
    furnace_use_attempts: u8,
    /// True once this decision already dropped one clutter stack to make room
    /// for a full-inventory craft output.
    dropped_for_room: bool,
    /// A sent fixture placement that must settle from server terrain even
    /// after the craft decision that sent it ends.
    pub(super) fixture_pending: Option<FixturePending>,
    /// Terminal craft record held while `fixture_pending` settles.
    pub(super) held_fixture_outcome: Option<serde_json::Value>,
    /// The one-time read of the chest target recorded on Dec 30 is done.
    pub(super) lost_chest_checked: bool,
}

/// One fixture click sent to the server, kept until terrain settles it.
#[derive(Clone)]
pub(super) struct FixturePending {
    pub(super) block: String,
    pub(super) cell: [i32; 3],
    pub(super) ground: [i32; 3],
    pub(super) face: u8,
    pub(super) sent_at: Duration,
    pub(super) decision_id: Option<String>,
}

/// One honest, currently executable crafting menu offer.
pub(super) struct CraftOffer {
    pub item: String,
    pub reason: &'static str,
    pub goal: Option<[f32; 3]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CraftStep<'a> {
    Planks,
    Sticks,
    CraftingTable,
    PlaceCraftingTable,
    Bed,
    Chest,
    PlaceChest,
    Furnace,
    PlaceFurnace,
    Torch,
    PlaceTorch,
    Smelt(&'static str),
    Door,
    Tool(&'static str),
    Armor(&'static str),
    Custom(&'a str),
}

impl<'a> CraftStep<'a> {
    fn from_item(item: &'a str) -> Self {
        match item {
            "planks" | "minecraft:planks" => Self::Planks,
            "minecraft:stick" => Self::Sticks,
            "minecraft:crafting_table" => Self::CraftingTable,
            PLACE_TABLE_ITEM => Self::PlaceCraftingTable,
            "bed" | "minecraft:bed" => Self::Bed,
            "minecraft:chest" => Self::Chest,
            PLACE_CHEST_ITEM => Self::PlaceChest,
            FURNACE_ITEM => Self::Furnace,
            PLACE_FURNACE_ITEM => Self::PlaceFurnace,
            "minecraft:torch" => Self::Torch,
            PLACE_TORCH_ITEM => Self::PlaceTorch,
            "door" | "minecraft:door" | "minecraft:wooden_door" => Self::Door,
            "minecraft:wooden_pickaxe" => Self::Tool("minecraft:wooden_pickaxe"),
            "minecraft:wooden_sword" => Self::Tool("minecraft:wooden_sword"),
            "minecraft:wooden_axe" => Self::Tool("minecraft:wooden_axe"),
            "minecraft:stone_pickaxe" => Self::Tool("minecraft:stone_pickaxe"),
            "minecraft:stone_sword" => Self::Tool("minecraft:stone_sword"),
            "minecraft:stone_axe" => Self::Tool("minecraft:stone_axe"),
            "minecraft:iron_axe" => Self::Tool("minecraft:iron_axe"),
            "minecraft:iron_pickaxe" => Self::Tool("minecraft:iron_pickaxe"),
            "minecraft:iron_sword" => Self::Tool("minecraft:iron_sword"),
            "minecraft:shield" => Self::Armor("minecraft:shield"),
            "minecraft:diamond_helmet" => Self::Armor("minecraft:diamond_helmet"),
            "minecraft:diamond_chestplate" => Self::Armor("minecraft:diamond_chestplate"),
            "minecraft:diamond_leggings" => Self::Armor("minecraft:diamond_leggings"),
            "minecraft:diamond_boots" => Self::Armor("minecraft:diamond_boots"),
            "minecraft:iron_helmet" => Self::Armor("minecraft:iron_helmet"),
            "minecraft:iron_chestplate" => Self::Armor("minecraft:iron_chestplate"),
            "minecraft:iron_leggings" => Self::Armor("minecraft:iron_leggings"),
            "minecraft:iron_boots" => Self::Armor("minecraft:iron_boots"),
            "minecraft:leather_helmet" => Self::Armor("minecraft:leather_helmet"),
            "minecraft:leather_chestplate" => Self::Armor("minecraft:leather_chestplate"),
            "minecraft:leather_leggings" => Self::Armor("minecraft:leather_leggings"),
            "minecraft:leather_boots" => Self::Armor("minecraft:leather_boots"),
            other => smelt_output_static(other).map_or(Self::Custom(other), Self::Smelt),
        }
    }

    fn item_id(self) -> &'a str {
        match self {
            Self::Planks => "minecraft:planks",
            Self::Sticks => "minecraft:stick",
            Self::CraftingTable => "minecraft:crafting_table",
            Self::PlaceCraftingTable => PLACE_TABLE_ITEM,
            Self::Bed => "minecraft:bed",
            Self::Chest => "minecraft:chest",
            Self::PlaceChest => PLACE_CHEST_ITEM,
            Self::Furnace => FURNACE_ITEM,
            Self::PlaceFurnace => PLACE_FURNACE_ITEM,
            Self::Torch => "minecraft:torch",
            Self::PlaceTorch => PLACE_TORCH_ITEM,
            Self::Smelt(id) => id,
            Self::Door => "minecraft:door",
            Self::Tool(id) | Self::Armor(id) => id,
            Self::Custom(other) => other,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Planks => "Craft planks from carried logs",
            Self::Sticks => "Craft sticks from carried planks",
            Self::CraftingTable => "Craft a crafting table from carried planks",
            Self::PlaceCraftingTable => "Place crafting table on clear ground",
            Self::Bed => "Craft a bed from matching wool and planks at the crafting table",
            Self::Chest => "Craft our own storage chest at the crafting table",
            Self::PlaceChest => "Place our own storage chest inside the adopted house",
            Self::Furnace => "Craft our own furnace from cobblestone at the crafting table",
            Self::PlaceFurnace => "Place our own furnace beside the crafting table at home",
            Self::Torch => "Craft torches from coal or charcoal and sticks",
            Self::PlaceTorch => "Place a sanctuary torch inside our house",
            Self::Smelt("minecraft:iron_ingot") => "Smelt raw iron into iron ingots in our furnace",
            Self::Smelt("minecraft:charcoal") => "Smelt a log into charcoal in our furnace for torches",
            Self::Smelt(_) => "Cook raw meat in our furnace",
            Self::Door => "Craft a wooden door at the crafting table",
            Self::Tool("minecraft:wooden_pickaxe") => "Craft a wooden pickaxe at the crafting table",
            Self::Tool("minecraft:wooden_sword") => "Craft a wooden sword at the crafting table",
            Self::Tool("minecraft:wooden_axe") => "Craft a wooden axe at the crafting table",
            Self::Tool("minecraft:stone_pickaxe") => "Craft a stone pickaxe from cobblestone at the crafting table",
            Self::Tool("minecraft:stone_sword") => "Craft a stone sword from cobblestone at the crafting table",
            Self::Tool("minecraft:stone_axe") => "Craft a stone axe from cobblestone at the crafting table",
            Self::Tool("minecraft:iron_axe") => "Craft an iron axe at the crafting table",
            Self::Tool("minecraft:iron_pickaxe") => "Craft an iron pickaxe at the crafting table",
            Self::Tool("minecraft:iron_sword") => "Craft an iron sword at the crafting table",
            Self::Armor("minecraft:shield") => "Craft a shield from iron ingot and planks at the crafting table",
            Self::Armor("minecraft:diamond_helmet") => "Craft a diamond helmet from diamonds at the crafting table",
            Self::Armor("minecraft:diamond_chestplate") => "Craft a diamond chestplate from diamonds at the crafting table",
            Self::Armor("minecraft:diamond_leggings") => "Craft diamond leggings from diamonds at the crafting table",
            Self::Armor("minecraft:diamond_boots") => "Craft diamond boots from diamonds at the crafting table",
            Self::Armor("minecraft:iron_helmet") => "Craft an iron helmet from iron ingots at the crafting table",
            Self::Armor("minecraft:iron_chestplate") => "Craft an iron chestplate from iron ingots at the crafting table",
            Self::Armor("minecraft:iron_leggings") => "Craft iron leggings from iron ingots at the crafting table",
            Self::Armor("minecraft:iron_boots") => "Craft iron boots from iron ingots at the crafting table",
            Self::Armor("minecraft:leather_helmet") => "Craft a leather cap from leather at the crafting table",
            Self::Armor("minecraft:leather_chestplate") => "Craft a leather tunic from leather at the crafting table",
            Self::Armor("minecraft:leather_leggings") => "Craft leather pants from leather at the crafting table",
            Self::Armor("minecraft:leather_boots") => "Craft leather boots from leather at the crafting table",
            Self::Armor(_) => "Craft armor at the crafting table",
            Self::Tool(_) | Self::Custom(_) => "Craft requested item from carried materials",
        }
    }

    fn needs_workbench(self) -> bool {
        matches!(
            self,
            Self::Bed | Self::Chest | Self::Furnace | Self::Door | Self::Tool(_) | Self::Armor(_)
        )
    }
}

pub(super) fn acutely_starving(player: &PlayerState) -> bool {
    super::health::critically_hungry(player)
}

pub(super) fn is_log(id: &str) -> bool {
    log(id) || matches!(id, "minecraft:log" | "minecraft:log2")
}

pub(super) fn is_bed(id: &str) -> bool {
    id == "minecraft:bed" || (id.starts_with("minecraft:") && id.ends_with("_bed"))
}

pub(super) fn is_stone_or_better_pickaxe(id: &str) -> bool {
    matches!(id, "minecraft:stone_pickaxe" | "minecraft:iron_pickaxe" | "minecraft:diamond_pickaxe" | "minecraft:netherite_pickaxe")
}

fn is_stone_or_better_sword(id: &str) -> bool {
    matches!(id, "minecraft:stone_sword" | "minecraft:iron_sword" | "minecraft:diamond_sword" | "minecraft:netherite_sword")
}

/// Axe the starter chain should craft from carried materials, with the
/// number of planks its wooden head needs.
fn starter_axe(player: &PlayerState) -> (&'static str, u32) {
    let cobble = count(player, |id| id == "minecraft:cobblestone");
    let iron = count(player, |id| id == "minecraft:iron_ingot");
    if iron >= 3 {
        ("minecraft:iron_axe", 0)
    } else if cobble >= 3 {
        ("minecraft:stone_axe", 0)
    } else {
        ("minecraft:wooden_axe", 3)
    }
}

fn should_equip_crafted(id: &str) -> bool {
    id.ends_with("_sword") || id.ends_with("_pickaxe") || id.ends_with("_axe")
}

/// Largest count of one wool colour currently carried, distinguishing both
/// flattened (`*_wool`) and metadata-keyed (`minecraft:wool`) stacks.
pub(super) fn matching_wool_count(player: &PlayerState) -> u32 {
    let ledger = player.inventory.ledger();
    let mut by_colour: BTreeMap<(&str, u32), u32> = BTreeMap::new();
    for slot in 0..protocol::PLAYER_INVENTORY_SLOTS {
        let Some(stack) = ledger.backing_stack(slot) else {
            continue;
        };
        let Some(entry) = ledger.negotiated_item_entry(stack.network_id) else {
            continue;
        };
        let id = entry.identifier.as_ref();
        if id.ends_with("_wool") || id == "minecraft:wool" {
            *by_colour.entry((id, stack.metadata)).or_default() += u32::from(stack.count);
        }
    }
    by_colour.into_values().max().unwrap_or(0)
}

fn matches_wanted(identifier: &str, wanted: &str) -> bool {
    match wanted {
        "planks" | "minecraft:planks" => planks(identifier),
        "door" | "minecraft:door" => door(identifier),
        "bed" | "minecraft:bed" => is_bed(identifier),
        _ => identifier == wanted,
    }
}

/// Priority tier for dropping one non-essential clutter stack when all 36
/// inventory slots are occupied and a craft output cannot fit.
///
/// Tier 0 drops biome and mob litter first; tier 1 drops excess bulk terrain
/// blocks only while more than one full stack is carried; tier 2 drops
/// emergency-only poison food last. Crafting materials, tools, armor, normal
/// food, wool, wood, cobblestone, ores, ingots, and fixtures are never dropped.
fn clutter_drop_tier(player: &PlayerState, id: &str) -> Option<u8> {
    if matches!(
        id,
        "minecraft:leaf_litter"
            | "minecraft:wildflowers"
            | "minecraft:pink_petals"
            | "minecraft:deadbush"
            | "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:dandelion"
            | "minecraft:poppy"
            | "minecraft:oxeye_daisy"
            | "minecraft:cornflower"
            | "minecraft:lily_of_the_valley"
            | "minecraft:azure_bluet"
            | "minecraft:allium"
            | "minecraft:blue_orchid"
            | "minecraft:sunflower"
            | "minecraft:lilac"
            | "minecraft:rose_bush"
            | "minecraft:peony"
            | "minecraft:seagrass"
            | "minecraft:kelp"
            | "minecraft:brown_mushroom"
            | "minecraft:red_mushroom"
            | "minecraft:poisonous_potato"
            | "minecraft:feather"
            | "minecraft:egg"
            | "minecraft:snowball"
            | "minecraft:ink_sac"
            | "minecraft:wheat_seeds"
            | "minecraft:pumpkin_seeds"
            | "minecraft:melon_seeds"
            | "minecraft:beetroot_seeds"
            | "minecraft:flint"
            | "minecraft:clay_ball"
    ) || id.ends_with("_tulip")
        || id.ends_with("_sapling")
    {
        return Some(0);
    }
    if matches!(
        id,
        "minecraft:dirt"
            | "minecraft:coarse_dirt"
            | "minecraft:podzol"
            | "minecraft:mud"
            | "minecraft:gravel"
            | "minecraft:sand"
            | "minecraft:red_sand"
            | "minecraft:andesite"
            | "minecraft:diorite"
            | "minecraft:granite"
            | "minecraft:tuff"
            | "minecraft:deepslate"
            | "minecraft:cobbled_deepslate"
            | "minecraft:netherrack"
    ) && count(player, |other| other == id) > 64
    {
        return Some(1);
    }
    if matches!(id, "minecraft:rotten_flesh" | "minecraft:spider_eye") {
        return Some(2);
    }
    None
}

/// Selects one settled, disposable inventory slot to drop when all 36 slots
/// are full so a craft output can fit. Prefers lower-value clutter and main
/// inventory slots (`9..36`) over hotbar slots (`0..9`).
fn disposable_clutter_slot(player: &PlayerState) -> Option<(u8, String, u32)> {
    let ledger = player.inventory.ledger();
    items(player)
        .filter(|(slot, _, qty)| *qty > 0 && !ledger.slot_pending(*slot))
        .filter_map(|(slot, id, qty)| {
            let tier = clutter_drop_tier(player, id)?;
            let in_hotbar = u8::from(slot < 9);
            Some(((tier, in_hotbar, qty, slot), (slot, id.to_owned(), qty)))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, entry)| entry)
}

fn find_craftable_recipe(
    player: &PlayerState,
    wanted: &str,
    allow_clutter_drop: bool,
) -> Option<inventory::BookRecipe> {
    let ledger = player.inventory.ledger();
    let can_drop = allow_clutter_drop && disposable_clutter_slot(player).is_some();
    player
        .inventory
        .book_recipes(false, false, 0, usize::MAX)
        .into_iter()
        .filter(|entry| {
            entry.craftable
                && player.inventory.book_recipe_selectable(&entry.recipe)
                && (ledger.can_submit_auto_craft(&entry.recipe)
                    || (can_drop && ledger.can_auto_craft(&entry.recipe)))
                && ledger
                    .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                    .is_some_and(|item| matches_wanted(&item.identifier, wanted))
        })
        .max_by_key(|entry| {
            let fits_now = ledger.can_submit_auto_craft(&entry.recipe);
            let carried_matching = if !matches!(wanted, "planks" | "minecraft:planks") {
                0
            } else {
                ledger
                    .negotiated_item_entry(entry.recipe.recipe().output().network_id)
                    .map_or(0, |item| count(player, |id| id == item.identifier.as_ref()))
            };
            (fits_now, carried_matching)
        })
}

/// True when at least one unlocked catalog recipe producing `wanted` can be
/// submitted directly or after dropping one disposable clutter stack.
/// Evaluates against the full crafting catalog even when the workbench window
/// is closed so `craft_offer` never advertises a recipe that cannot fit.
fn has_submittable_workbench_recipe(
    player: &PlayerState,
    wanted: &str,
    allow_clutter_drop: bool,
) -> bool {
    let ledger = player.inventory.ledger();
    let Some(catalog) = player.inventory.screen_catalog() else {
        return false;
    };
    let can_drop = allow_clutter_drop && disposable_clutter_slot(player).is_some();
    catalog.crafting_recipes().any(|recipe| {
        ledger
            .negotiated_item_entry(recipe.recipe().output().network_id)
            .is_some_and(|item| matches_wanted(&item.identifier, wanted))
            && player.inventory.book_recipe_selectable(recipe)
            && (ledger.can_submit_auto_craft(recipe)
                || (can_drop && ledger.can_auto_craft(recipe)))
    })
}

/// True when `step` can be submitted against the current inventory (either
/// directly or after dropping one disposable clutter stack if allowed).
fn step_recipe_ready(player: &PlayerState, step: CraftStep<'_>, allow_clutter_drop: bool) -> bool {
    match step {
        CraftStep::PlaceCraftingTable
        | CraftStep::PlaceChest
        | CraftStep::PlaceFurnace
        | CraftStep::PlaceTorch
        | CraftStep::Smelt(_) => true,
        _ if step.needs_workbench() => {
            if player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench) {
                find_craftable_recipe(player, step.item_id(), allow_clutter_drop).is_some()
            } else {
                has_submittable_workbench_recipe(player, step.item_id(), allow_clutter_drop)
            }
        }
        CraftStep::Custom(wanted) => {
            find_craftable_recipe(player, wanted, allow_clutter_drop).is_some()
                || has_submittable_workbench_recipe(player, wanted, allow_clutter_drop)
        }
        _ => find_craftable_recipe(player, step.item_id(), allow_clutter_drop).is_some(),
    }
}

fn has_materials(player: &PlayerState, step: CraftStep<'_>) -> bool {
    let sticks = |n| count(player, |id| id == "minecraft:stick") >= n;
    match step {
        CraftStep::Planks => count(player, is_log) >= 1,
        CraftStep::Sticks => count(player, planks) >= 2,
        CraftStep::CraftingTable => count(player, planks) >= 4,
        CraftStep::PlaceCraftingTable => count(player, |id| id == "minecraft:crafting_table") >= 1,
        CraftStep::Bed => matching_wool_count(player) >= 3 && count(player, planks) >= 3,
        CraftStep::Chest => count(player, planks) >= CHEST_BOARDS,
        CraftStep::PlaceChest => count(player, |id| id == "minecraft:chest") >= 1,
        CraftStep::Furnace => count(player, |id| id == "minecraft:cobblestone") >= FURNACE_COBBLE,
        CraftStep::PlaceFurnace => count(player, |id| id == FURNACE_ITEM) >= 1,
        CraftStep::Torch => {
            count(player, |id| matches!(id, "minecraft:coal" | "minecraft:charcoal")) >= 1
                && sticks(1)
        }
        CraftStep::PlaceTorch => count(player, |id| id == "minecraft:torch") >= 1,
        CraftStep::Smelt(output_id) => count(player, |id| smelt::matches_smelt_input(output_id, id)) >= 1,
        CraftStep::Door => count(player, planks) >= 6,
        CraftStep::Tool("minecraft:wooden_pickaxe") => count(player, planks) >= 3 && sticks(2),
        CraftStep::Tool("minecraft:wooden_sword") => count(player, planks) >= 2 && sticks(1),
        CraftStep::Tool("minecraft:wooden_axe") => count(player, planks) >= 3 && sticks(2),
        CraftStep::Tool("minecraft:stone_pickaxe") => count(player, |id| id == "minecraft:cobblestone") >= 3 && sticks(2),
        CraftStep::Tool("minecraft:stone_sword") => count(player, |id| id == "minecraft:cobblestone") >= 2 && sticks(1),
        CraftStep::Tool("minecraft:stone_axe") => count(player, |id| id == "minecraft:cobblestone") >= 3 && sticks(2),
        CraftStep::Tool("minecraft:iron_pickaxe") => count(player, |id| id == "minecraft:iron_ingot") >= 3 && sticks(2),
        CraftStep::Tool("minecraft:iron_sword") => count(player, |id| id == "minecraft:iron_ingot") >= 2 && sticks(1),
        CraftStep::Tool("minecraft:iron_axe") => count(player, |id| id == "minecraft:iron_ingot") >= 3 && sticks(2),
        CraftStep::Armor("minecraft:shield") => {
            count(player, |id| id == "minecraft:iron_ingot") >= 1 && count(player, planks) >= 6
        }
        CraftStep::Armor("minecraft:diamond_boots") => count(player, |id| id == "minecraft:diamond") >= 4,
        CraftStep::Armor("minecraft:diamond_helmet") => count(player, |id| id == "minecraft:diamond") >= 5,
        CraftStep::Armor("minecraft:diamond_leggings") => count(player, |id| id == "minecraft:diamond") >= 7,
        CraftStep::Armor("minecraft:diamond_chestplate") => count(player, |id| id == "minecraft:diamond") >= 8,
        CraftStep::Armor("minecraft:iron_boots") => count(player, |id| id == "minecraft:iron_ingot") >= 4,
        CraftStep::Armor("minecraft:iron_helmet") => count(player, |id| id == "minecraft:iron_ingot") >= 5,
        CraftStep::Armor("minecraft:iron_leggings") => count(player, |id| id == "minecraft:iron_ingot") >= 7,
        CraftStep::Armor("minecraft:iron_chestplate") => count(player, |id| id == "minecraft:iron_ingot") >= 8,
        CraftStep::Armor("minecraft:leather_boots") => count(player, |id| id == "minecraft:leather") >= 4,
        CraftStep::Armor("minecraft:leather_helmet") => count(player, |id| id == "minecraft:leather") >= 5,
        CraftStep::Armor("minecraft:leather_leggings") => count(player, |id| id == "minecraft:leather") >= 7,
        CraftStep::Armor("minecraft:leather_chestplate") => count(player, |id| id == "minecraft:leather") >= 8,
        CraftStep::Tool(_) | CraftStep::Armor(_) | CraftStep::Custom(_) => true,
    }
}

impl Gear {
    /// True while a brain `craft` decision needs `Gear::drive` to aim a
    /// block click or finish a sub-0.85 m step onto a crafting stand, even
    /// if a distant or remembered hostile has `observer.escaping` latched.
    pub fn crafting_use_active(&self) -> bool {
        self.active_decision
            .as_ref()
            .is_some_and(|active| active.choice == "craft")
            && (self.use_block.is_some() || self.craft_state.stepping_to_stand)
    }

    pub(super) fn craft_stepping(&self) -> bool {
        self.craft_state.stepping_to_stand
    }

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

    /// Selects the next step in the crafting progression whose preconditions are
    /// honestly satisfied right now.
    fn next_craft_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        menu_home: Option<[f32; 3]>,
        now: Duration,
    ) -> Option<(CraftStep<'static>, Option<[f32; 3]>)> {
        let logs = count(player, is_log);
        let boards = count(player, planks);
        let sticks = count(player, |id| id == "minecraft:stick");
        let cobble = count(player, |id| id == "minecraft:cobblestone");
        let iron = count(player, |id| id == "minecraft:iron_ingot");
        let tables_carried = count(player, |id| id == "minecraft:crafting_table");
        let wool = matching_wool_count(player);
        let has_bed =
            count(player, is_bed) > 0 || self.camp.bed_registered || self.camp.bed_cell().is_some();
        let has_any_pick = count(player, |id| id.ends_with("_pickaxe")) > 0;
        let has_any_sword = count(player, sword) > 0;
        let has_iron_or_better_pick = count(player, |id| {
            matches!(id, "minecraft:iron_pickaxe" | "minecraft:diamond_pickaxe" | "minecraft:netherite_pickaxe")
        }) > 0;
        let has_iron_or_better_sword = count(player, |id| {
            matches!(id, "minecraft:iron_sword" | "minecraft:diamond_sword" | "minecraft:netherite_sword")
        }) > 0;
        let has_stone_or_better_pick = count(player, is_stone_or_better_pickaxe) > 0;
        let has_stone_or_better_sword = count(player, is_stone_or_better_sword) > 0;
        let has_door_or_refuge = count(player, door) > 0
            || self.refuge_ready(stream, collisions)
            || self.adopted_home_verified(stream, collisions)
            || self.shelter.as_ref().is_some_and(|s| s.has_door(stream, collisions));
        // Hold wood for the bed and door until both are built. A spare table
        // or wooden tool burns the planks those need and restarts the wood
        // chain after every death.
        let saving_home_wood = !has_bed || !has_door_or_refuge;
        let placed_table = self.known_crafting_table(stream, collisions, feet, menu_home, now);
        let owns_home_table = self
            .camp
            .owned
            .iter()
            .any(|(_, kind)| kind == "minecraft:crafting_table");

        let need_bed = !has_bed && wool >= 3;
        // Planks for the bed do not go into a second table while ours stands at home.
        let bed_table_at_home = need_bed
            && self.craft_home_anchor(menu_home).is_some_and(|home| {
                self.camp.owned.iter().any(|(cell, kind)| {
                    kind == "minecraft:crafting_table"
                        && horizontal_dist(home, cell_center(*cell)) <= HOME_TABLE_APPROACH_DIST
                })
            });
        let (sword_id, sword_boards) = super::starter::starter_tool(player, false);
        let (pick_id, pick_boards) = super::starter::starter_tool(player, true);
        let (axe_id, axe_boards) = starter_axe(player);
        let has_any_axe = count(player, |id| id.ends_with("_axe")) > 0;
        let has_stone_or_better_axe = count(player, |id| {
            matches!(id, "minecraft:stone_axe" | "minecraft:iron_axe" | "minecraft:diamond_axe" | "minecraft:netherite_axe")
        }) > 0;
        // Leave enough ingots for the next piece between furnace batches.
        // The planner can still request either tool by recipe.
        let saving_iron = ["minecraft:iron_boots", "minecraft:iron_helmet",
            "minecraft:iron_leggings", "minecraft:iron_chestplate", "minecraft:shield"]
            .iter().any(|item| super::outfit::needs_defense_piece(player, item));
        let need_iron_sword = !saving_iron && !has_iron_or_better_sword && iron >= 2;
        let need_stone_sword = !has_stone_or_better_sword && !need_iron_sword && cobble >= 2;
        // A wooden sword is worth its boards even while saving wood for the
        // bed: it costs two planks and one stick, and the bed still needs only
        // three planks. Without a sword the sealed player cannot take the
        // armed daylight sortie, so hold back exactly the bed's planks and no more.
        // The stick is not required here: need_sticks_now crafts one from the
        // reserved planks, and step 3a waits for it before offering the sword.
        // When the sword recipe itself is ready (two planks and one stick),
        // offer it even if the bed's three planks cannot also be held back:
        // the bed needs another harvest either way, and the armed sortie must
        // not wait for a reserve that is already spent.
        let sword_while_saving = !has_any_sword
            && sword_id == "minecraft:wooden_sword"
            && boards >= sword_boards
            && (boards >= sword_boards + 3 || sticks >= 1);
        let need_wooden_sword =
            !has_any_sword && sword_boards > 0 && (!saving_home_wood || sword_while_saving);
        let need_axe = !need_wooden_sword
            && !(saving_iron && axe_id == "minecraft:iron_axe")
            && !has_stone_or_better_axe
            && !saving_home_wood
            && (has_any_pick || !has_any_axe)
            && (axe_boards == 0 || boards >= axe_boards);
        let need_iron_pick = !saving_iron && !has_iron_or_better_pick && iron >= 3;
        let need_stone_pick = !has_stone_or_better_pick && !need_iron_pick && cobble >= 3;
        // The sword's two planks and one stick come before a chest or another
        // wooden tool. Otherwise an unarmed player spends the whole harvest on
        // those and never becomes armed enough for the daylight sortie.
        let need_wooden_pick =
            !need_wooden_sword && !has_any_pick && pick_boards > 0 && !saving_home_wood;
        let need_door = !has_door_or_refuge
            && ((self.shelter.is_some() && !self.home_adopted_now())
                || (has_any_sword && has_any_pick));

        let need_own_chest = self.needs_home_chest(stream, collisions);
        let chests_carried = count(player, |id| id == "minecraft:chest");
        // The chest ranks beside the door. Wood for a missing door and for a
        // bed whose wool is carried stays back, nothing else does.
        let chest_held_back = u32::from(need_door) * 6 + u32::from(need_bed) * 3;
        let need_chest = need_own_chest
            && !need_wooden_sword
            && chests_carried == 0
            && boards + logs * 4 >= CHEST_BOARDS + chest_held_back;

        let raw_iron = count(player, |id| id == "minecraft:raw_iron") > 0;
        let need_own_furnace = self.needs_home_furnace(stream, collisions)
            || (raw_iron && (self.missing_furnace(stream, collisions, player)
                || count(player, |id| id == FURNACE_ITEM) > 0));
        let furnaces_carried = count(player, |id| id == FURNACE_ITEM);
        let raw_meat_carried =
            count(player, |id| smelt::SMELT_PAIRS.iter().skip(1).any(|&(inp, _)| inp == id)) > 0;
        let need_furnace =
            (need_own_furnace || raw_meat_carried) && furnaces_carried == 0 && cobble >= FURNACE_COBBLE;
        let torches_missing = self.home_torches_missing(stream, collisions);
        let torches_carried = count(player, |id| id == "minecraft:torch");
        let need_torches = torches_missing > 0;
        let has_coal_or_charcoal =
            count(player, |id| matches!(id, "minecraft:coal" | "minecraft:charcoal")) > 0;
        let need_torch_craft = need_torches && torches_carried < torches_missing;
        let need_charcoal_smelt = need_torch_craft && !has_coal_or_charcoal;
        let need_torch_sticks = need_torch_craft && has_coal_or_charcoal && sticks < 1;
        let need_shield_planks = super::outfit::needs_shield_planks(player);
        let iron_outfit = super::outfit::next_iron_outfit_craft(player);
        let leather_armor = super::outfit::next_leather_craft(player);

        let need_pick = need_iron_pick || need_stone_pick || need_wooden_pick;
        let need_sword = need_iron_sword || need_stone_sword || need_wooden_sword;
        let need_workbench_item = need_bed
            || need_pick
            || need_sword
            || need_axe
            || need_door
            || need_chest
            || need_furnace
            || iron_outfit.is_some()
            || leather_armor.is_some();
        // Do not craft or place a spare table away from home while our own
        // table stands at home and no urgent tool or bed needs one here.
        let suppress_spare_table =
            (owns_home_table || saving_home_wood) && !need_bed;
        let need_table =
            placed_table.is_none() && tables_carried == 0 && need_workbench_item && !suppress_spare_table;
        // The suppression above saves wood by not crafting a spare table.
        // Placing an already-crafted table costs no wood, so it must not be
        // suppressed while home has none: that blocked the door and bed
        // crafts that need a table at home.
        let need_place_table = placed_table.is_none()
            && tables_carried > 0
            && need_workbench_item
            && !owns_home_table;
        let total_sticks_needed = u32::from(need_pick) * 2
            + u32::from(need_sword)
            + u32::from(need_axe) * 2
            + u32::from(need_torch_sticks);
        let stick_crafts_needed = total_sticks_needed.saturating_sub(sticks).div_ceil(4);
        let need_sticks_now = (need_pick && sticks < 2)
            || (need_sword && sticks < 1)
            || (need_axe && sticks < 2)
            || need_torch_sticks;

        let planks_needed = u32::from(need_table) * 4
            + stick_crafts_needed * 2
            + u32::from(need_bed) * 3
            + if need_wooden_pick { pick_boards } else { 0 }
            + if need_wooden_sword { sword_boards } else { 0 }
            + if need_axe { axe_boards } else { 0 }
            + u32::from(need_door) * 6;

        let place_goal = self.craft_home_anchor(menu_home).filter(|home| {
            horizontal_dist(feet, *home) <= HOME_TABLE_APPROACH_DIST
                && (feet[1] - home[1]).abs() <= HOME_TABLE_APPROACH_DY
        });
        let table_goal = placed_table.map(cell_center);
        let allow_drop = now >= self.craft_drop_blocked_until;

        // 0. Everything for a bed is carried, table included: one choice does it all.
        if need_bed
            && boards + logs * 4 >= 3 + u32::from(need_table) * 4
            && step_recipe_ready(
                player,
                self.next_bed_step(stream, collisions, player, feet, now),
                allow_drop,
            )
        {
            return Some((CraftStep::Bed, table_goal.or(place_goal)));
        }
        // An interrupted transfer can leave all the iron in our furnace.
        if let Some(("minecraft:iron_ingot", goal)) =
            self.next_smelt_step(stream, collisions, player, feet, false, now)
        {
            return Some((CraftStep::Smelt("minecraft:iron_ingot"), Some(goal)));
        }
        if raw_iron && need_own_furnace {
            if furnaces_carried > 0
                && let Some(spot) = self.home_fixture_spots(stream, collisions, feet, now).beside_table
            {
                return Some((CraftStep::PlaceFurnace, Some(spot.stand)));
            }
            if need_furnace && table_goal.is_some()
                && step_recipe_ready(player, CraftStep::Furnace, allow_drop)
            {
                return Some((CraftStep::Furnace, table_goal));
            }
        }
        if let Some(id) = iron_outfit && table_goal.is_some()
            && step_recipe_ready(player, CraftStep::Armor(id), allow_drop)
        {
            return Some((CraftStep::Armor(id), table_goal));
        }
        let needs_fuel = raw_iron && smelt::find_fuel_slot_for(player, "minecraft:iron_ingot").is_none();
        if logs > 0 && (needs_fuel || (super::outfit::needs_shield_planks(player) && boards < 6))
            && step_recipe_ready(player, CraftStep::Planks, allow_drop)
        {
            return Some((CraftStep::Planks, None));
        }
        if table_goal.is_some() && !has_stone_or_better_pick && sticks >= 2 {
            let pick = if cobble >= 3 { "minecraft:stone_pickaxe" } else { "minecraft:wooden_pickaxe" };
            let step = CraftStep::Tool(pick);
            if (cobble >= 3 || !has_any_pick) && has_materials(player, step)
                && step_recipe_ready(player, step, allow_drop)
            {
                return Some((step, table_goal));
            }
        }
        // 0b. Replacement stone pickaxe when no pickaxe is carried and cobblestone
        // plus wood for any missing sticks or table are carried: one choice does
        // it all instead of getting stalled behind optional chest/door planks.
        let pick_prep_boards = u32::from(need_table) * 4 + u32::from(sticks < 2) * 2;
        if !has_any_pick
            && cobble >= 3
            && boards + logs * 4 >= pick_prep_boards
            && step_recipe_ready(
                player,
                self.next_stone_pick_step(stream, collisions, player, feet, now),
                allow_drop,
            )
        {
            return Some((
                CraftStep::Tool("minecraft:stone_pickaxe"),
                table_goal.or(place_goal),
            ));
        }
        // 1. Logs -> planks as soon as logs arrive and any chain step needs planks.
        if logs > 0
            && boards < planks_needed
            && find_craftable_recipe(player, "minecraft:planks", allow_drop).is_some()
        {
            return Some((CraftStep::Planks, None));
        }
        // 2. Planks -> crafting table before sticks so even a single log builds a table.
        if need_table
            && !bed_table_at_home
            && boards >= 4
            && find_craftable_recipe(player, "minecraft:crafting_table", allow_drop).is_some()
        {
            return Some((CraftStep::CraftingTable, None));
        }
        // 3. Planks -> sticks for wooden / stone / iron tools once the table is covered,
        // keeping 3 planks reserved when 3 matching wool are ready for a bed.
        let planks_for_sticks = if need_bed { 5 } else { 2 };
        if need_sticks_now
            && boards >= planks_for_sticks
            && find_craftable_recipe(player, "minecraft:stick", allow_drop).is_some()
        {
            return Some((CraftStep::Sticks, None));
        }
        // 3a. Arm first: offer the wooden sword as soon as its two planks and
        // one stick and a usable table are available, before any chest or
        // spare-tool step can spend the same boards.
        if need_wooden_sword
            && sticks >= 1
            && (sword_boards == 0 || boards >= sword_boards)
            && placed_table.is_some()
            && step_recipe_ready(player, CraftStep::Tool("minecraft:wooden_sword"), allow_drop)
        {
            return Some((CraftStep::Tool("minecraft:wooden_sword"), table_goal));
        }
        // 3b. Boards for the home chest once no tool is missing. They need no table,
        // so neither a spare table nor the furnace may hide them.
        if need_chest
            && !(need_pick || need_sword)
            && logs > 0
            && boards < CHEST_BOARDS + chest_held_back
            && find_craftable_recipe(player, "minecraft:planks", allow_drop).is_some()
        {
            return Some((CraftStep::Planks, None));
        }
        // 4. Place carried crafting table inside the adopted house when nearby,
        // or on clear local ground when away across the crater.
        if need_place_table {
            return Some((CraftStep::PlaceCraftingTable, place_goal));
        }
        if need_own_chest
            && !need_wooden_sword
            && chests_carried > 0
            && let Some(spot) =
                self.home_fixture_spots(stream, collisions, feet, now).against_wall
        {
            return Some((CraftStep::PlaceChest, Some(spot.stand)));
        }
        if (need_own_furnace || raw_meat_carried)
            && furnaces_carried > 0
            && let Some(spot) =
                self.home_fixture_spots(stream, collisions, feet, now).beside_table
        {
            return Some((CraftStep::PlaceFurnace, Some(spot.stand)));
        }
        if need_torches
            && torches_carried > 0
            && let Some(spot) = self.home_torch_spot(stream, collisions, feet, now)
        {
            return Some((CraftStep::PlaceTorch, Some(spot.stand)));
        }
        if need_torch_craft
            && has_coal_or_charcoal
            && sticks >= 1
            && find_craftable_recipe(player, "minecraft:torch", allow_drop).is_some()
        {
            return Some((CraftStep::Torch, None));
        }
        let need_base_sword = need_stone_sword || need_wooden_sword;
        let need_base_pick = need_stone_pick || need_wooden_pick;
        // When no sword is carried, prefer the wooden sword the campaign asks
        // for if its real recipe is already craftable, instead of insisting on
        // a stone sword that spends cobblestone and a longer table trip.
        let wooden_sword_ready = !has_any_sword
            && step_recipe_ready(player, CraftStep::Tool("minecraft:wooden_sword"), allow_drop);
        let base_sword_id = if wooden_sword_ready {
            "minecraft:wooden_sword"
        } else if need_stone_sword {
            "minecraft:stone_sword"
        } else {
            sword_id
        };
        let base_pick_id = if need_stone_pick {
            "minecraft:stone_pickaxe"
        } else {
            pick_id
        };
        // Cook raw meat before eating the last emergency ration so the
        // campaign food point does not flap when heal runs at low health.
        if super::count(player, super::health::safe_food) == 0
            && super::count(player, |id| {
                smelt::SMELT_PAIRS.iter().skip(1).any(|&(inp, _)| inp == id)
            }) > 0
            && let Some((output_id, furnace_goal)) =
                self.next_smelt_step(stream, collisions, player, feet, need_charcoal_smelt, now)
            && super::health::safe_food(output_id)
        {
            return Some((CraftStep::Smelt(output_id), Some(furnace_goal)));
        }
        // A carried or locally craftable table unlocks a defensive armor or shield
        // craft in one choice, with the table prepared first.
        if let Some(item) = iron_outfit
            && let Some((_, prep_goal)) = self.defense_craft_prep(
                stream,
                collisions,
                player,
                feet,
                now,
                CraftStep::Armor(item),
            )
            && has_materials(player, CraftStep::Armor(item))
            && step_recipe_ready(player, CraftStep::Armor(item), allow_drop)
        {
            return Some((CraftStep::Armor(item), prep_goal));
        }
        // 5-13. Bed, essential/stone tools, door, chest, furnace, shield/armor, then iron tool upgrades.
        let food_furnace = need_furnace
            && raw_meat_carried
            && count(player, |id| {
                matches!(id, "minecraft:coal" | "minecraft:charcoal") || is_log(id) || planks(id)
            }) > 0;
        for (ready, step) in [
            (need_bed && boards >= 3, CraftStep::Bed),
            (
                need_base_sword && sticks >= 1 && (sword_boards == 0 || boards >= sword_boards),
                CraftStep::Tool(base_sword_id),
            ),
            (
                need_base_pick && sticks >= 2 && (pick_boards == 0 || boards >= pick_boards),
                CraftStep::Tool(base_pick_id),
            ),
            (need_door && boards >= 6, CraftStep::Door),
            (need_chest && boards >= CHEST_BOARDS + chest_held_back, CraftStep::Chest),
            (
                need_axe && sticks >= 2 && (axe_boards == 0 || boards >= axe_boards),
                CraftStep::Tool(axe_id),
            ),
            (need_furnace && (food_furnace || need_own_furnace), CraftStep::Furnace),
            (
                iron_outfit.is_some(),
                CraftStep::Armor(iron_outfit.unwrap_or("minecraft:shield")),
            ),
            (
                leather_armor.is_some(),
                CraftStep::Armor(leather_armor.unwrap_or("minecraft:leather_boots")),
            ),
            (need_iron_sword && sticks >= 1, CraftStep::Tool("minecraft:iron_sword")),
            (need_iron_pick && sticks >= 2, CraftStep::Tool("minecraft:iron_pickaxe")),
        ] {
            if ready && placed_table.is_some() && step_recipe_ready(player, step, allow_drop) {
                return Some((step, table_goal));
            }
        }
        // 14. Smelt carried raw iron, charcoal for torches, or raw meat in our own placed furnace.
        if let Some((output_id, furnace_goal)) =
            self.next_smelt_step(stream, collisions, player, feet, need_charcoal_smelt, now)
        {
            return Some((CraftStep::Smelt(output_id), Some(furnace_goal)));
        }
        // 15. Boards for the shield or storage chest come after every ready tool,
        // furnace, outfit piece, and smelt step so they never hide ready crafts.
        let deferred_boards = if need_shield_planks {
            6
        } else if need_chest {
            CHEST_BOARDS
        } else {
            0
        };
        if deferred_boards > 0
            && logs > 0
            && boards < deferred_boards
            && find_craftable_recipe(player, "minecraft:planks", allow_drop).is_some()
        {
            return Some((CraftStep::Planks, None));
        }
        None
    }

    /// The next step towards a replacement stone pickaxe: planks, a table,
    /// sticks, placing the table, then the stone pickaxe.
    fn next_stone_pick_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> CraftStep<'static> {
        let boards = count(player, planks);
        let sticks = count(player, |id| id == "minecraft:stick");
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some();
        let has_table_item = count(player, |id| id == "minecraft:crafting_table") > 0;
        let need_table = !table && !has_table_item;
        let need_sticks = sticks < 2;
        if need_table && boards < 4 {
            CraftStep::Planks
        } else if need_table {
            CraftStep::CraftingTable
        } else if need_sticks && boards < 2 {
            CraftStep::Planks
        } else if need_sticks {
            CraftStep::Sticks
        } else if !table && has_table_item {
            CraftStep::PlaceCraftingTable
        } else {
            CraftStep::Tool("minecraft:stone_pickaxe")
        }
    }

    /// The next step towards a bed: planks, a table, placing it, then the bed.
    fn next_bed_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> CraftStep<'static> {
        let boards = count(player, planks);
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some();
        if !table && count(player, |id| id == "minecraft:crafting_table") > 0 {
            CraftStep::PlaceCraftingTable
        } else if boards < if table { 3 } else { 4 } {
            CraftStep::Planks
        } else if table {
            CraftStep::Bed
        } else {
            CraftStep::CraftingTable
        }
    }

    /// The next step towards a home door: planks, a table, placing it, then the door.
    fn next_door_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> CraftStep<'static> {
        let boards = count(player, planks);
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some();
        if !table && count(player, |id| id == "minecraft:crafting_table") > 0 {
            CraftStep::PlaceCraftingTable
        } else if boards < if table { 6 } else { 4 } {
            CraftStep::Planks
        } else if table {
            CraftStep::Door
        } else {
            CraftStep::CraftingTable
        }
    }

    /// The next step towards a home chest: planks, a table, placing it, then the chest.
    fn next_chest_step(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> CraftStep<'static> {
        if count(player, |id| id == "minecraft:chest") > 0 {
            return CraftStep::PlaceChest;
        }
        let boards = count(player, planks);
        let table = self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some();
        if !table && count(player, |id| id == "minecraft:crafting_table") > 0 {
            CraftStep::PlaceCraftingTable
        } else if boards < if table { CHEST_BOARDS } else { 4 } {
            CraftStep::Planks
        } else if table {
            CraftStep::Chest
        } else {
            CraftStep::CraftingTable
        }
    }

    /// Preparation step needed before a defensive armor or shield recipe can run
    /// when no crafting table is already in reach, using a carried or newly made table.
    fn defense_craft_prep(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        now: Duration,
        step: CraftStep<'_>,
    ) -> Option<(CraftStep<'static>, Option<[f32; 3]>)> {
        let CraftStep::Armor(item) = step else {
            return None;
        };
        if self
            .known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            .is_some()
        {
            return None;
        }
        let allow_drop = now >= self.craft_drop_blocked_until;
        let boards = count(player, planks);
        let table_carried = count(player, |id| id == "minecraft:crafting_table") > 0;
        let reserved = if item == "minecraft:shield" {
            6
        } else {
            0
        };
        if table_carried && (reserved == 0 || boards >= reserved) {
            let place_goal = self.craft_home_anchor(self.menu_state.home).filter(|home| {
                horizontal_dist(feet, *home) <= HOME_TABLE_APPROACH_DIST
                    && (feet[1] - home[1]).abs() <= HOME_TABLE_APPROACH_DY
            });
            return Some((CraftStep::PlaceCraftingTable, place_goal));
        }
        if boards >= 4 + reserved
            && has_submittable_workbench_recipe(player, "minecraft:crafting_table", allow_drop)
        {
            return Some((CraftStep::CraftingTable, None));
        }
        let needed_boards = 4 + reserved + u32::from(boards < 4 + reserved) * 4;
        if count(player, is_log) > 0
            && boards < needed_boards
            && find_craftable_recipe(player, "minecraft:planks", allow_drop).is_some()
        {
            return Some((CraftStep::Planks, None));
        }
        None
    }

    /// Honest precondition check for offering `"craft"` in the behavior menu.
    pub(super) fn craft_offer(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &PlayerState,
        feet: [f32; 3],
        state: &MenuState,
        now: Duration,
    ) -> Option<CraftOffer> {
        if let Some(active) = self.active_decision.as_ref()
            && active.choice == "craft"
        {
            let item = active
                .params
                .get("item")
                .and_then(|v| v.as_str())
                .unwrap_or("minecraft:planks")
                .to_owned();
            let goal = active
                .params
                .get("goal")
                .and_then(|v| v.as_array())
                .and_then(|a| {
                    Some([
                        a.first()?.as_f64()? as f32,
                        a.get(1)?.as_f64()? as f32,
                        a.get(2)?.as_f64()? as f32,
                    ])
                });
            let step = CraftStep::from_item(&item);
            return Some(CraftOffer {
                reason: step.reason(),
                item,
                goal,
            });
        }
        if let Some(craft) = &self.waiting_craft
            && now.saturating_sub(craft.submitted_at) < STALE_WAITING_CRAFT_TIMEOUT
        {
            return None;
        }
        let (step, goal) =
            self.next_craft_step(stream, collisions, player, feet, state.home, now)?;
        Some(CraftOffer {
            item: step.item_id().to_owned(),
            reason: step.reason(),
            goal,
        })
    }

    /// Executes one tick of a brain `"craft"` decision.
    ///
    /// Returns `Ok(true)` once server confirmation proves the crafted item or
    /// placed table exists, `Ok(false)` while still working, or `Err(reason)`
    /// on an honest failure so the trainer receives the failure reason.
    pub(super) fn execute_craft_choice(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        active: &ActiveDecision,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        self.craft_state.stepping_to_stand = false;
        if self.craft_state.decision_id != active.decision_id
            || self.craft_state.phase_started.is_none()
        {
            // A sent placement outlives this reset. Its record stays until
            // terrain settles it, so a timed-out craft cannot lose a block
            // the server already took.
            let fixture_pending = self.craft_state.fixture_pending.take();
            let held_fixture_outcome = self.craft_state.held_fixture_outcome.take();
            let lost_chest_checked = self.craft_state.lost_chest_checked;
            let place_target = self.craft_state.place_target;
            let place_sent_at = self.craft_state.place_sent_at;
            let place_attempts = self.craft_state.place_attempts;
            self.craft_state = CraftState {
                decision_id: active.decision_id.clone(),
                phase_started: Some(now),
                fixture_pending,
                held_fixture_outcome,
                lost_chest_checked,
                place_target,
                place_sent_at,
                place_attempts,
                ..Default::default()
            };
            if let Some(craft) = &self.waiting_craft
                && now.saturating_sub(craft.submitted_at) >= STALE_WAITING_CRAFT_TIMEOUT
            {
                self.waiting_craft = None;
            }
        }
        if self.craft_state.resolved_item.is_none() {
            let requested = super::contract_v3::param_recipe_or_item(&active.params);
            let allow_drop = now >= self.craft_drop_blocked_until;
            let requested_ready = requested.is_some_and(|item| {
                let step = CraftStep::from_item(item);
                match step {
                    CraftStep::Smelt(output_id) => {
                        self.can_smelt_now(stream, collisions, player, feet, output_id, now)
                    }
                    CraftStep::PlaceFurnace => {
                        has_materials(player, step)
                            && self
                                .home_fixture_spots(stream, collisions, feet, now)
                                .beside_table
                                .is_some()
                    }
                    CraftStep::PlaceChest => {
                        has_materials(player, step)
                            && self
                                .home_fixture_spots(stream, collisions, feet, now)
                                .against_wall
                                .is_some()
                    }
                    CraftStep::PlaceTorch => {
                        has_materials(player, step)
                            && self
                                .home_torch_spot(stream, collisions, feet, now)
                                .is_some()
                    }
                    CraftStep::Bed => {
                        let next = self.next_bed_step(stream, collisions, player, feet, now);
                        matching_wool_count(player) >= 3
                            && has_materials(player, next)
                            && (!next.needs_workbench()
                                || self
                                    .known_crafting_table(
                                        stream,
                                        collisions,
                                        feet,
                                        self.menu_state.home,
                                        now,
                                    )
                                    .is_some())
                            && step_recipe_ready(player, next, allow_drop)
                    }
                    CraftStep::Door => {
                        let next = self.next_door_step(stream, collisions, player, feet, now);
                        has_materials(player, next)
                            && (!next.needs_workbench()
                                || self
                                    .known_crafting_table(
                                        stream,
                                        collisions,
                                        feet,
                                        self.menu_state.home,
                                        now,
                                    )
                                    .is_some())
                            && step_recipe_ready(player, next, allow_drop)
                    }
                    CraftStep::Chest => {
                        let next = self.next_chest_step(stream, collisions, player, feet, now);
                        has_materials(player, next)
                            && (!next.needs_workbench()
                                || self
                                    .known_crafting_table(
                                        stream,
                                        collisions,
                                        feet,
                                        self.menu_state.home,
                                        now,
                                    )
                                    .is_some())
                            && step_recipe_ready(player, next, allow_drop)
                    }
                    CraftStep::Armor(_) => {
                        has_materials(player, step)
                            && step_recipe_ready(player, step, allow_drop)
                            && (self
                                .known_crafting_table(
                                    stream,
                                    collisions,
                                    feet,
                                    self.menu_state.home,
                                    now,
                                )
                                .is_some()
                                || self
                                    .defense_craft_prep(
                                        stream,
                                        collisions,
                                        player,
                                        feet,
                                        now,
                                        step,
                                    )
                                    .is_some())
                    }
                    CraftStep::Tool("minecraft:stone_pickaxe")
                        if count(player, |id| id.ends_with("_pickaxe")) == 0
                            && count(player, |id| id == "minecraft:cobblestone") >= 3 =>
                    {
                        let table = self
                            .known_crafting_table(
                                stream,
                                collisions,
                                feet,
                                self.menu_state.home,
                                now,
                            )
                            .is_some();
                        let need_table = !table
                            && count(player, |id| id == "minecraft:crafting_table") == 0;
                        let need_sticks = count(player, |id| id == "minecraft:stick") < 2;
                        let prep = u32::from(need_table) * 4 + u32::from(need_sticks) * 2;
                        let next =
                            self.next_stone_pick_step(stream, collisions, player, feet, now);
                        count(player, planks) + count(player, is_log) * 4 >= prep
                            && step_recipe_ready(player, next, allow_drop)
                    }
                    _ => {
                        has_materials(player, step)
                            && (!step.needs_workbench()
                                || self
                                    .known_crafting_table(
                                        stream,
                                        collisions,
                                        feet,
                                        self.menu_state.home,
                                        now,
                                    )
                                    .is_some())
                            && step_recipe_ready(player, step, allow_drop)
                    }
                }
            });
            if !requested_ready && requested.is_some_and(|item| matches!(
                CraftStep::from_item(item), CraftStep::Bed | CraftStep::Furnace
                    | CraftStep::PlaceFurnace | CraftStep::Smelt("minecraft:iron_ingot")
                    | CraftStep::Armor(_) | CraftStep::Tool("minecraft:wooden_pickaxe" | "minecraft:stone_pickaxe")
            )) {
                close(player);
                self.craft_state = CraftState::default();
                return Err("craft_prerequisites_changed");
            }
            let resolved = if requested_ready {
                requested.map(str::to_owned)
            } else {
                self.next_craft_step(
                    stream,
                    collisions,
                    player,
                    feet,
                    self.menu_state.home,
                    now,
                )
                .map(|(step, _)| step.item_id().to_owned())
                .or_else(|| requested.map(str::to_owned))
            };
            let Some(item) = resolved else {
                close(player);
                self.craft_state = CraftState::default();
                return Err("no_craftable_step");
            };
            let item = match CraftStep::from_item(&item) {
                CraftStep::Bed => {
                    let step = self.next_bed_step(stream, collisions, player, feet, now);
                    self.craft_state.for_prep = step != CraftStep::Bed;
                    step.item_id().to_owned()
                }
                CraftStep::Door => {
                    let step = self.next_door_step(stream, collisions, player, feet, now);
                    self.craft_state.for_prep = step != CraftStep::Door;
                    step.item_id().to_owned()
                }
                CraftStep::Chest => {
                    let step = self.next_chest_step(stream, collisions, player, feet, now);
                    self.craft_state.for_prep = step != CraftStep::Chest;
                    step.item_id().to_owned()
                }
                CraftStep::Tool("minecraft:stone_pickaxe")
                    if count(player, |id| id.ends_with("_pickaxe")) == 0
                        && count(player, |id| id == "minecraft:cobblestone") >= 3 =>
                {
                    let step = self.next_stone_pick_step(stream, collisions, player, feet, now);
                    self.craft_state.for_prep = step != CraftStep::Tool("minecraft:stone_pickaxe");
                    step.item_id().to_owned()
                }
                CraftStep::Armor(_) => {
                    if let Some((prep, _)) = self.defense_craft_prep(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        CraftStep::from_item(&item),
                    ) {
                        self.craft_state.for_prep = true;
                        prep.item_id().to_owned()
                    } else {
                        item
                    }
                }
                _ => item,
            };
            self.craft_state.resolved_item = Some(item);
        }
        let for_prep = self.craft_state.for_prep;
        let item_owned = self
            .craft_state
            .resolved_item
            .clone()
            .unwrap_or_default();
        let step = CraftStep::from_item(&item_owned);
        self.pursue(Objective::ImproveTools, step.reason());
        let done = match step {
            CraftStep::PlaceCraftingTable => {
                self.execute_place_table(stream, collisions, player, feet, route_blocked, now)
            }
            CraftStep::PlaceChest => self.execute_place_fixture(
                stream,
                collisions,
                player,
                feet,
                "minecraft:chest",
                false,
                now,
            ),
            CraftStep::PlaceFurnace => self.execute_place_fixture(
                stream,
                collisions,
                player,
                feet,
                FURNACE_ITEM,
                true,
                now,
            ),
            CraftStep::PlaceTorch => {
                self.execute_place_torch(stream, collisions, player, feet, now)
            }
            CraftStep::Smelt(output_id) => {
                self.execute_smelt(stream, collisions, player, feet, output_id, route_blocked, now)
            }
            _ => self.execute_recipe_craft(
                stream,
                collisions,
                player,
                feet,
                step,
                route_blocked,
                now,
            ),
        }?;
        // A prep step on the way to the target item does not finish the choice.
        Ok(done && !for_prep)
    }

    fn execute_recipe_craft(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        step: CraftStep<'_>,
        route_blocked: bool,
        now: Duration,
    ) -> Result<bool, &'static str> {
        if let Some((item_id, started)) = self.craft_state.equip_output.clone() {
            let slot = items(player)
                .find(|(_, id, _)| *id == item_id)
                .map(|(s, _, _)| s);
            if let Some(slot) = slot
                && equip(player, slot, stream.local_player_runtime_id())
            {
                self.events.push(json!({
                    "kind": "craft_equipped",
                    "item": item_id,
                    "slot": slot,
                }));
                self.craft_state = CraftState::default();
                self.note("Equipped newly crafted tool");
                return Ok(true);
            }
            if slot.is_none() || now.saturating_sub(started) >= CRAFT_EQUIP_TIMEOUT {
                close(player);
                self.craft_state = CraftState::default();
                return Ok(true);
            }
            self.goal = None;
            self.note("Equipping newly crafted tool");
            return Ok(false);
        }

        if let Some(craft) = &self.waiting_craft {
            let after = count(player, |name| name == craft.output);
            if craft.accepted == Some(false) {
                self.events.push(json!({
                    "kind": "craft_rejected",
                    "request": craft.request,
                    "output": craft.output,
                }));
                self.waiting_craft = None;
                close(player);
                self.next_action = now + Duration::from_secs(2);
                self.craft_state = CraftState::default();
                self.note("Server rejected craft");
                return Err("craft_rejected");
            }
            if after > craft.before && !player.inventory.ledger().resync_required() {
                let output = craft.output.clone();
                let before = craft.before;
                let increase = after - before;
                let bed_crafted = is_bed(&output);
                self.events.push(json!({
                    "kind": "craft_output_observed",
                    "request": craft.request,
                    "output": output,
                    "increase": increase,
                    "accepted": craft.accepted,
                }));
                self.waiting_craft = None;
                close(player);
                if bed_crafted {
                    self.home_bed_diagnostic(
                        "bed_replacement_crafted",
                        serde_json::Value::Null,
                        json!({"item": output, "increase": increase}),
                        "craft_output_observed",
                        Some(feet),
                        now,
                    );
                }
                if should_equip_crafted(&output) {
                    self.craft_state.equip_output = Some((output, now));
                    self.goal = None;
                    self.note("Equipping newly crafted tool");
                    return Ok(false);
                }
                self.craft_state = CraftState::default();
                self.note("Craft confirmed by server inventory");
                return Ok(true);
            }
            if now.saturating_sub(craft.submitted_at) >= CRAFT_CONFIRM_TIMEOUT {
                self.events.push(json!({
                    "kind": "craft_unconfirmed",
                    "request": craft.request,
                    "output": craft.output,
                }));
                self.waiting_craft = None;
                close(player);
                self.craft_state = CraftState::default();
                self.note("Craft timed out waiting for server confirmation");
                return Err("craft_unconfirmed");
            }
            self.goal = None;
            self.note("Waiting for authoritative craft output");
            return Ok(false);
        }

        if player.inventory.ledger().pending_request_count() != 0
            || player.inventory.ledger().resync_required()
        {
            if self
                .craft_state
                .phase_started
                .is_some_and(|at| now.saturating_sub(at) >= WINDOW_OPEN_TIMEOUT)
            {
                close(player);
                self.craft_state = CraftState::default();
                return Err("inventory_busy");
            }
            self.goal = None;
            self.note("Waiting for server inventory confirmation");
            return Ok(false);
        }

        if !has_materials(player, step) {
            close(player);
            self.craft_state = CraftState::default();
            return Err("missing_materials");
        }

        let wanted = step.item_id();
        let allow_drop =
            !self.craft_state.dropped_for_room && now >= self.craft_drop_blocked_until;
        let needs_workbench = step.needs_workbench()
            || (matches!(step, CraftStep::Custom(_))
                && find_craftable_recipe(player, wanted, allow_drop).is_none());

        if needs_workbench {
            let Some(table) =
                self.known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
            else {
                close(player);
                self.craft_state = CraftState::default();
                return Err("no_crafting_table");
            };
            self.table = Some(table);
            self.table_dimension = Some(stream.current_dimension());
            if player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench) {
                self.table_use_attempts = 0;
                self.craft_state.route_blocked_since = None;
                self.craft_state.position_wait_since = None;
                self.craft_state.aim_wait_since = None;
                if !player.inventory.ledger().screen_accepts_gestures() {
                    let opened = *self.craft_state.window_open_since.get_or_insert(now);
                    if now.saturating_sub(opened) >= WINDOW_OPEN_TIMEOUT {
                        close(player);
                        self.craft_state = CraftState::default();
                        return Err("workbench_not_ready");
                    }
                    self.goal = None;
                    self.note("Waiting for crafting-table contents");
                    return Ok(false);
                }
            } else {
                let closing_other = player.inventory.ledger().personal_inventory_desired_open()
                    || player.inventory.ledger().window_kind().is_some();
                close(player);
                if closing_other {
                    // Let ContainerClose flush before clicking the workbench on the next tick.
                    self.goal = None;
                    self.note("Closing inventory before opening crafting table");
                    return Ok(false);
                }
                if let Some(id) = terrain::identifier(stream, collisions, table)
                    && id != "minecraft:crafting_table"
                    && now >= self.table_unverified_until
                {
                    self.table = None;
                    self.table_dimension = None;
                    self.camp.owned.retain(|(cell, kind)| {
                        !(*cell == table && kind == "minecraft:crafting_table")
                    });
                    self.craft_state = CraftState::default();
                    return Err("crafting_table_missing");
                }
                if self.table_use_attempts >= MAX_TABLE_OPEN_ATTEMPTS {
                    self.rejected.push((table, now + Duration::from_secs(180)));
                    if self.table == Some(table) {
                        self.table = None;
                        self.table_dimension = None;
                    }
                    self.table_use_attempts = 0;
                    self.craft_state = CraftState::default();
                    return Err("workbench_open_failed");
                }
                if can_interact_block(stream, collisions, feet, table) {
                    self.craft_state.route_blocked_since = None;
                    self.craft_state.position_wait_since = None;
                    self.goal = None;
                    if now >= self.next_action {
                        let aim_since = *self.craft_state.aim_wait_since.get_or_insert(now);
                        if now.saturating_sub(aim_since) >= TABLE_AIM_TIMEOUT {
                            self.craft_state.aim_wait_since = None;
                            self.table_use_attempts = self.table_use_attempts.saturating_add(1);
                            return Ok(false);
                        }
                        self.use_block = Some((table, false));
                        self.note("Opening crafting table");
                    }
                    return Ok(false);
                }
                self.craft_state.aim_wait_since = None;
                if self.cell_inside_home(table, stream.current_dimension())
                    && self.stage_room0_entry(
                        stream,
                        collisions,
                        player,
                        feet,
                        now,
                        "Staging at home door to reach indoor crafting table",
                    )
                {
                    self.craft_state.route_blocked_since = None;
                    return Ok(false);
                }
                let stand = stand_near_table(stream, collisions, table, feet)
                    .unwrap_or_else(|| cell_center(table));
                let close_to_stand = horizontal_dist(feet, stand) <= 0.85
                    && (feet[1] - stand[1]).abs() <= 0.6;
                if route_blocked || close_to_stand {
                    let blocked_at = *self.craft_state.route_blocked_since.get_or_insert(now);
                    let limit = if close_to_stand && !route_blocked {
                        POSITION_STALL_TIMEOUT
                    } else {
                        ROUTE_BLOCKED_TIMEOUT
                    };
                    if now.saturating_sub(blocked_at) >= limit {
                        self.rejected.push((table, now + Duration::from_secs(180)));
                        if self.table == Some(table) {
                            self.table = None;
                            self.table_dimension = None;
                        }
                        self.craft_state = CraftState::default();
                        return Err("table_unreachable");
                    }
                } else {
                    self.craft_state.route_blocked_since = None;
                }
                self.goal = Some(stand);
                self.craft_state.stepping_to_stand = close_to_stand;
                if !close_to_stand
                    && now >= self.next_action
                    && horizontal_dist(feet, cell_center(table)) <= 3.5
                {
                    self.use_block = Some((table, false));
                }
                self.note("Walking to crafting table");
                return Ok(false);
            }
        } else {
            if let Some(kind) = player.inventory.ledger().window_kind()
                && kind != protocol::WindowKind::Workbench
            {
                player.inventory.ledger_mut().request_storage_close();
                self.goal = None;
                return Ok(false);
            }
            if player.inventory.ledger().window_kind().is_none() {
                player
                    .inventory
                    .ledger_mut()
                    .request_personal_open(stream.local_player_runtime_id());
            }
            if !player.inventory.ledger().screen_accepts_gestures() {
                let opened = *self.craft_state.window_open_since.get_or_insert(now);
                if now.saturating_sub(opened) >= WINDOW_OPEN_TIMEOUT {
                    close(player);
                    self.craft_state = CraftState::default();
                    return Err("inventory_open_timeout");
                }
                self.goal = None;
                self.note("Opening personal crafting grid");
                return Ok(false);
            }
        }

        let Some(recipe) = find_craftable_recipe(
            player,
            wanted,
            allow_drop || self.craft_state.dropped_for_room,
        ) else {
            let missing_at = *self.craft_state.recipe_missing_since.get_or_insert(now);
            if now.saturating_sub(missing_at) >= RECIPE_MISSING_TIMEOUT {
                close(player);
                self.craft_state = CraftState::default();
                return Err("recipe_unavailable");
            }
            self.goal = None;
            self.note(&format!("Waiting for an available {wanted} recipe"));
            return Ok(false);
        };
        if !player
            .inventory
            .ledger()
            .can_submit_auto_craft(&recipe.recipe)
        {
            if allow_drop
                && let Some((slot, item_id, qty)) = disposable_clutter_slot(player)
            {
                match player
                    .inventory
                    .ledger_mut()
                    .begin_drop(DropSource::Target(InventoryTarget::Player(slot)), None)
                {
                    Ok(request) => {
                        self.craft_state.dropped_for_room = true;
                        self.events.push(json!({
                            "kind": "craft_cleared_slot",
                            "request": request,
                            "slot": slot,
                            "item": item_id,
                            "count": qty,
                            "for_output": wanted,
                        }));
                        self.goal = None;
                        self.note(&format!("Freeing inventory slot ({item_id}) to craft {wanted}"));
                        return Ok(false);
                    }
                    Err(error) => {
                        self.craft_drop_blocked_until = now + CRAFT_DROP_RETRY_COOLDOWN;
                        self.events.push(json!({
                            "kind": "craft_slot_clear_failed",
                            "slot": slot,
                            "item": item_id,
                            "error": format!("{error:?}"),
                            "for_output": wanted,
                        }));
                    }
                }
            } else if self.craft_state.dropped_for_room {
                self.craft_drop_blocked_until = now + CRAFT_DROP_RETRY_COOLDOWN;
            }
            close(player);
            self.next_action = now + Duration::from_secs(2);
            self.craft_state = CraftState::default();
            self.note(&format!("Inventory full; cannot fit {wanted}"));
            return Err("inventory_full");
        }
        let Some(output_id) = player
            .inventory
            .ledger()
            .negotiated_item_entry(recipe.recipe.recipe().output().network_id)
            .map(|entry| entry.identifier.to_string())
        else {
            close(player);
            self.craft_state = CraftState::default();
            return Err("recipe_output_unknown");
        };
        let before = count(player, |name| name == output_id);
        match player.inventory.begin_book_craft(&recipe.recipe, false) {
            Ok(request) => {
                tracing::info!(request, output = %output_id, "Craft requested from server recipe");
                self.events.push(json!({
                    "kind": "craft_requested",
                    "request": request,
                    "output": output_id,
                }));
                self.waiting_craft = Some(Craft::new(request, output_id, before, now));
                self.next_action = now + Duration::from_millis(500);
                self.goal = None;
                self.note(&format!("Crafting {wanted}"));
                Ok(false)
            }
            Err(error) => {
                self.events.push(json!({
                    "kind": "craft_not_submitted",
                    "output": output_id,
                    "error": format!("{error:?}"),
                }));
                close(player);
                self.next_action = now + Duration::from_secs(2);
                self.craft_state = CraftState::default();
                self.note(&format!("Craft unavailable: {error:?}"));
                Err("craft_not_submitted")
            }
        }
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
                    let accepted = reply.status == protocol::StackResponseStatus::Accepted;
                    let status_text = format!("{:?}", reply.status);
                    craft.accepted = Some(accepted);
                    self.last_craft_ack =
                        Some((craft.request, craft.output.clone(), status_text.clone(), accepted));
                    self.events.push(json!({
                        "kind": "craft_response",
                        "request": craft.request,
                        "output": craft.output,
                        "status": status_text,
                    }));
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
            self.events.push(json!({
                "kind": "craft_rejected",
                "request": craft.request,
                "output": craft.output,
            }));
            self.waiting_craft = None;
            close(player);
            self.next_action = now + Duration::from_secs(5);
            self.note("Server rejected craft; reopening inventory before replanning");
            return true;
        }
        if after > craft.before && !player.inventory.ledger().resync_required() {
            self.events.push(json!({
                "kind": "craft_output_observed",
                "request": craft.request,
                "output": craft.output,
                "increase": after - craft.before,
                "accepted": craft.accepted,
            }));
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

    pub(super) fn craft(&mut self, player: &mut PlayerState, wanted: &str, now: Duration) {
        let Some(recipe) = find_craftable_recipe(player, wanted, false) else {
            self.note(&format!("Waiting for an available {wanted} recipe"));
            return;
        };
        let id = player
            .inventory
            .ledger()
            .negotiated_item_entry(recipe.recipe.recipe().output().network_id)
            .unwrap()
            .identifier
            .to_string();
        let before = count(player, |name| name == id);
        match player.inventory.begin_book_craft(&recipe.recipe, false) {
            Ok(request) => {
                tracing::info!(request, output = %id, "Craft requested from server recipe");
                self.events.push(json!({
                    "kind": "craft_requested",
                    "request": request,
                    "output": id,
                }));
                self.waiting_craft = Some(Craft::new(request, id, before, now));
                self.next_action = now + Duration::from_millis(500);
                self.note(&format!("Crafting {wanted}"));
            }
            Err(error) => {
                self.next_action = now + Duration::from_secs(5);
                self.events.push(json!({
                    "kind": "craft_not_submitted",
                    "error": format!("{error:?}"),
                }));
                self.stop(
                    player,
                    &format!("Craft unavailable: {error:?}; recovering inventory"),
                );
            }
        }
    }

    pub fn used(&mut self, target: [i32; 3], placement: bool, dimension: i32, now: Duration) {
        self.next_action = now + Duration::from_secs(1);
        self.craft_state.aim_wait_since = None;
        if placement && self.placing_table {
            self.table = Some([target[0], target[1] + 1, target[2]]);
            self.table_dimension = Some(dimension);
            self.table_use_attempts = 0;
            self.table_unverified_until = now + Duration::from_secs(10);
            self.craft_state.place_sent_at = Some(now);
            self.craft_state.place_attempts = self.craft_state.place_attempts.saturating_add(1);
        } else if placement && let Some(block) = self.placing_fixture {
            self.fixture_used(block, now);
        } else if !placement && self.table == Some(target) {
            self.table_use_attempts = self.table_use_attempts.saturating_add(1);
        } else if !placement && self.known_own_furnace_at(target) {
            self.craft_state.furnace_use_attempts =
                self.craft_state.furnace_use_attempts.saturating_add(1);
        } else {
            self.bed_used(target, placement, dimension, now);
        }
    }
}

/// The station used by the actual executor for a selected recipe.
pub(super) fn recipe_station(item: &str) -> Option<&'static str> {
    match CraftStep::from_item(item) {
        CraftStep::Smelt(_) => Some(FURNACE_ITEM),
        step if step.needs_workbench() => Some("minecraft:crafting_table"),
        _ => None,
    }
}

/// Whether carried items cover `item` and the recipe can be submitted.
pub(super) fn sealed_craft_ready(player: &PlayerState, item: &str) -> bool {
    let step = CraftStep::from_item(item);
    // A free slot keeps the executor from dropping clutter in the room.
    has_materials(player, step)
        && (0..protocol::PLAYER_INVENTORY_SLOTS)
            .any(|s| player.inventory.ledger().backing_stack(s).is_none())
        && step_recipe_ready(player, step, false)
}

pub(super) fn sealed_craft_needs_table(item: &str) -> bool {
    CraftStep::from_item(item).needs_workbench()
}

impl Gear {
    fn reset_sealed_craft(&mut self, phase_started: Option<Duration>) {
        self.craft_state = CraftState {
            decision_id: Some("sealed_work".to_owned()),
            phase_started,
            fixture_pending: self.craft_state.fixture_pending.take(),
            held_fixture_outcome: self.craft_state.held_fixture_outcome.take(),
            lost_chest_checked: self.craft_state.lost_chest_checked,
            place_target: self.craft_state.place_target,
            place_sent_at: self.craft_state.place_sent_at,
            place_attempts: self.craft_state.place_attempts,
            ..Default::default()
        };
    }

    pub(super) fn begin_sealed_recipe(&mut self, now: Duration) {
        self.reset_sealed_craft(Some(now));
        self.table_use_attempts = 0;
    }

    /// One tick of a recipe from where the player stands. Workbench recipes
    /// run only at `table` while it is in reach, so this never walks off.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn sealed_recipe_step(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        item: &str,
        table: Option<[i32; 3]>,
        now: Duration,
    ) -> Result<bool, &'static str> {
        let step = CraftStep::from_item(item);
        if step.needs_workbench() {
            let Some(table) = table else {
                return Err("no_crafting_table");
            };
            if terrain::identifier(stream, collisions, table) != Some("minecraft:crafting_table") {
                return Err("crafting_table_missing");
            }
            self.table = Some(table);
            self.table_dimension = Some(stream.current_dimension());
            let settled = self.waiting_craft.is_some()
                || self.craft_state.equip_output.is_some()
                || player.inventory.ledger().window_kind() == Some(protocol::WindowKind::Workbench);
            if !settled
                && (self.known_crafting_table(stream, collisions, feet, self.menu_state.home, now)
                    != Some(table)
                    || !can_interact_block(stream, collisions, feet, table))
            {
                return Err("table_unreachable");
            }
        }
        let result = self.execute_recipe_craft(stream, collisions, player, feet, step, false, now);
        self.goal = None;
        self.craft_state.stepping_to_stand = false;
        result
    }

    pub(super) fn end_sealed_recipe(&mut self, player: &mut PlayerState) {
        self.waiting_craft = None;
        self.reset_sealed_craft(None);
        close(player);
    }
}
