//! Neighbour moves over the live world: walk, jump, swim, fall, dig, place.

use super::world::{natural_breakable, replaceable_for_place, tool_suffix_for, LiveWorld};
use super::{standing_or_swim, walk_ok, Cell, Step, StepKind, PATHFIND_DROP};
use crate::play::observer::navigation::diagonal_pit_in;

const DIRS: [(i32, i32); 8] = [
    (1, 0),
    (-1, 0),
    (0, 1),
    (0, -1),
    (1, 1),
    (1, -1),
    (-1, 1),
    (-1, -1),
];

pub(super) struct Expand<'a> {
    pub world: &'a LiveWorld<'a>,
    pub from: [f32; 3],
    pub swimming: bool,
    pub scaffold_left: u16,
    pub placed_support: Option<Cell>,
    pub allow_dig: bool,
    pub allow_placed_break: bool,
    pub has_pickaxe: bool,
    pub max_dry_drop: f32,
}

pub(super) fn neighbors(ctx: &Expand<'_>, out: &mut Vec<(Step, u32)>) {
    for (dx, dz) in DIRS {
        walk_or_swim(ctx, dx, dz, out);
        if dx == 0 || dz == 0 {
            try_enter_ladder(ctx, dx, dz, out);
            jump_gap(ctx, dx, dz, out);
            if ctx.allow_dig {
                try_dig(ctx, dx, dz, out);
            }
            if ctx.scaffold_left > 0 {
                try_bridge(ctx, dx, dz, out);
            }
            if ctx.allow_placed_break {
                try_break_placed(ctx, dx, dz, out);
            }
        }
    }
    try_fall_column(ctx, out);
    if ctx.allow_dig {
        try_dig_down_leaves(ctx, out);
    }
    try_ladder(ctx, out);
    if ctx.scaffold_left > 0 {
        try_pillar(ctx, out);
    }
}

fn cost_of(world: &LiveWorld<'_>, to: [f32; 3], base: u32) -> u32 {
    base + world.cave_penalty(to)
        + world.mob_penalty(to)
        + world.hurt_penalty(to)
        + world.ledge_penalty(to)
}

/// Extra cost of a drop into water. It does no damage, but the player then has
/// to climb back out: from the house these dives ended among the mobs of the pit
/// below, so a longer walk around is the better route.
fn dive_cost(drop: f32) -> u32 {
    ((drop - 3.).max(0.) * 5.) as u32
}

fn walk_or_swim(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    let nx = ctx.from[0].floor() as i32 + dx;
    let nz = ctx.from[2].floor() as i32 + dz;
    let Some((next, swim)) = standing_or_swim(
        ctx.world,
        nx as f32 + 0.5,
        nz as f32 + 0.5,
        ctx.from[1] + 0.35,
    ) else {
        return;
    };
    let rise = next[1] - ctx.from[1];
    let drop = ctx.from[1] - next[1];
    if !drop_ok(ctx.max_dry_drop, ctx.from, next, swim && soft_landing(ctx, next)) {
        return;
    }
    if rise > 1.25 && !swim {
        return;
    }
    if dx != 0 && dz != 0 && diagonal_corner_blocked(ctx.world, ctx.from, dx, dz) {
        // A diagonal drop can be open in the destination column while both
        // side cells stay solid. The player hitbox then catches on that
        // corner and the Fall step never starts.
        return;
    }
    if dx != 0
        && dz != 0
        && diagonal_pit_in(
            ctx.world.terrain(),
            |cell| ctx.world.identifier(cell),
            [
                ctx.from[0].floor() as i32,
                ctx.from[1].floor() as i32,
                ctx.from[2].floor() as i32,
            ],
            dx,
            dz,
            ctx.from[1].min(next[1]),
        )
    {
        return;
    }
    if swim || ctx.swimming {
        if ctx.world.lava_or_hazard([nx, next[1].floor() as i32, nz]) {
            return;
        }
        // A swimming node used to step onto any neighbour stand or water
        // cell with no body sweep. The house pool then planned a walk
        // through the worked-stone wall, reported reached, and never
        // opened a placed break.
        if swim {
            if !swim_open(ctx, nx, nz, next, dx, dz) {
                return;
            }
        } else if walk_ok(ctx.world, ctx.from, next).is_none()
            && !(drop > 0.6 && can_step_off(ctx.world, ctx.from, next))
            && !((dx == 0 || dz == 0)
                && rise >= -0.6
                && rise <= 1.25
                && swim_exit_open(ctx, nx, nz, next))
        {
            return;
        }
        let kind = if swim {
            StepKind::Swim
        } else if drop > 0.6 {
            // Leaving the house pool onto a stand far below used to be a
            // Walk. The player then swam on the surface above that stand
            // and never dropped.
            StepKind::Fall
        } else {
            StepKind::Walk
        };
        out.push((
            Step {
                kind,
                to: next,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, next, if swim { 5 + dive_cost(drop) } else { 2 }),
        ));
        return;
    }
    let jump = match walk_ok(ctx.world, ctx.from, next) {
        Some(jump) => jump,
        // passage_with_drop sweeps the body at the upper ledge height.
        // The sweep hits the platform lip, so a real drop off the house
        // shelf never becomes a Fall step.
        None if drop > 0.6 && can_step_off(ctx.world, ctx.from, next) => false,
        None => return,
    };
    let kind = if drop > 0.6 {
        StepKind::Fall
    } else if jump || rise > 0.55 {
        StepKind::Jump
    } else {
        StepKind::Walk
    };
    let mut base = match kind {
        StepKind::Walk => 1,
        StepKind::Jump => 3,
        StepKind::Fall => {
            let damage_penalty = if !swim && drop > 3.05 {
                ((drop - 3.0) * 40.0) as u32
            } else {
                0
            };
            2 + (drop.max(0.) * drop.max(0.)) as u32 + damage_penalty
        }
        _ => 2,
    };
    if dx != 0 && dz != 0 {
        base += 1;
    }
    out.push((
        Step {
            kind,
            to: next,
            dig: Vec::new(),
            place_against: None,
            place_at: None,
        },
        cost_of(ctx.world, next, base),
    ));
}

fn body_open(world: &LiveWorld<'_>, cell: [i32; 3]) -> bool {
    if !world.loaded(cell) || world.lava_or_hazard(cell) {
        return false;
    }
    // A door cell is walkable exactly when the door itself is open; treating
    // every door as a wall left no route through a verified home door, so
    // entry searches fell back to digging beside it.
    if let Some(id) = world.identifier(cell)
        && id.ends_with("_door")
        && !id.ends_with("_trapdoor")
    {
        return world.door_open(cell).unwrap_or(false);
    }
    match world.identifier(cell) {
        Some("minecraft:air" | "minecraft:water" | "minecraft:flowing_water") => true,
        Some(
            "minecraft:short_grass"
            | "minecraft:tall_grass"
            | "minecraft:tallgrass"
            | "minecraft:fern"
            | "minecraft:large_fern"
            | "minecraft:snow_layer"
            | "minecraft:ladder"
            | "minecraft:vine",
        ) => true,
        _ => false,
    }
}

fn diagonal_corner_blocked(world: &LiveWorld<'_>, from: [f32; 3], dx: i32, dz: i32) -> bool {
    let fx = from[0].floor() as i32;
    let fy = from[1].floor() as i32;
    let fz = from[2].floor() as i32;
    for (cx, cz) in [(fx + dx, fz), (fx, fz + dz)] {
        for y in [fy, fy + 1] {
            if !body_open(world, [cx, y, cz]) {
                return true;
            }
        }
    }
    false
}

fn can_step_off(world: &LiveWorld<'_>, from: [f32; 3], to: [f32; 3]) -> bool {
    let nx = to[0].floor() as i32;
    let nz = to[2].floor() as i32;
    let feet_y = from[1].floor() as i32;
    for y in [feet_y, feet_y + 1] {
        if !body_open(world, [nx, y, nz]) {
            return false;
        }
    }
    true
}

fn jump_gap(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming {
        return;
    }
    let nx = ctx.from[0].floor() as i32 + dx * 2;
    let nz = ctx.from[2].floor() as i32 + dz * 2;
    let mid_x = ctx.from[0].floor() as i32 + dx;
    let mid_z = ctx.from[2].floor() as i32 + dz;
    if ctx.world.stand(
        mid_x as f32 + 0.5,
        mid_z as f32 + 0.5,
        ctx.from[1],
        1.2,
    )
    .is_some()
    {
        return;
    }
    // Live 26fa433d explore stood in a pit at [-118.5, 56.0, 8.3].
    // jump_gap planned Jump to [-118.5, 57.0, 6.5] through stone at
    // [-119, 56, 7] and [-119, 57, 7]. The old check only looked at
    // the mid head cell two blocks up, so a two-block wall still
    // produced a Jump. verify_move then rejected that Jump every
    // frame and the player jumped in place for about 70 s.
    let feet_y = ctx.from[1].floor() as i32;
    // Live 0362664b jumped uphill from [-107.45, 63.5, -6.5] toward
    // [-107.5, 64.0, -8.5] across a 13-block drop at z=-7.5, taking 11
    // half-hearts of fall damage. Refuse gap jumps over drops deeper than
    // a safe fall unless water sits directly below, and refuse uphill gap
    // jumps that need a sprinting start.
    let safe_mid = ctx.world.stand(
        mid_x as f32 + 0.5,
        mid_z as f32 + 0.5,
        ctx.from[1],
        3.05,
    )
    .is_some();
    let mid_water = (1..=8).any(|d| ctx.world.water_at([mid_x, feet_y - d, mid_z]));
    if !safe_mid && !mid_water {
        return;
    }
    if !body_open(ctx.world, [mid_x, feet_y, mid_z])
        || !body_open(ctx.world, [mid_x, feet_y + 1, mid_z])
    {
        return;
    }
    let Some(next) = ctx.world.stand(
        nx as f32 + 0.5,
        nz as f32 + 0.5,
        ctx.from[1] + 0.2,
        PATHFIND_DROP,
    ) else {
        return;
    };
    if next[1] > ctx.from[1] + 0.15 || ctx.from[1] - next[1] > 1.1 {
        return;
    }
    let head = [
        mid_x,
        feet_y + 2,
        mid_z,
    ];
    if ctx.world.identifier(head).is_some_and(|id| id != "minecraft:air")
        && !ctx.world.water_at(head)
    {
        return;
    }
    out.push((
        Step {
            kind: StepKind::Jump,
            to: next,
            dig: Vec::new(),
            place_against: None,
            place_at: None,
        },
        cost_of(ctx.world, next, 8),
    ));
}

fn try_dig(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    let fx = ctx.from[0].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let nx = fx + dx;
    let nz = fz + dz;
    // Climb first. A same-height dig used to return before the +1 step,
    // so a natural staircase never appeared beside a flat tunnel.
    for feet_y in [ctx.from[1] + 1., ctx.from[1], ctx.from[1] - 1.] {
        let support_y = (feet_y - 0.05).floor() as i32;
        let stand_y = (support_y + 1) as f32;
        if stand_y - ctx.from[1] > 1.25 {
            continue;
        }
        let support = [nx, support_y, nz];
        if !ctx.world.loaded(support) {
            continue;
        }
        let support_id = ctx.world.identifier(support);
        let support_ok = support_id.is_some_and(|id| {
            id != "minecraft:air"
                && id != "minecraft:water"
                && id != "minecraft:flowing_water"
                && id != "minecraft:lava"
        });
        if !support_ok {
            continue;
        }
        if ctx.swimming {
            let sy = support_y + 1;
            if !swim_cell_open(ctx.world, [fx, sy, fz])
                || !swim_cell_open(ctx.world, [fx, sy + 1, fz])
            {
                continue;
            }
        }
        let mut breaks = Vec::new();
        let mut blocked = false;
        let head_clear = if stand_y < ctx.from[1] - 0.4 {
            // Stepping down into a canopy needs the cell beside the starting
            // head clear as well, or overhanging leaves catch the player.
            vec![support_y + 1, support_y + 2, support_y + 3]
        } else {
            vec![support_y + 1, support_y + 2]
        };
        let mut cells: Vec<Cell> = head_clear.into_iter().map(|cy| [nx, cy, nz]).collect();
        if stand_y > ctx.from[1] + 0.4 && !ctx.swimming {
            // The jump up needs room over the head of the starting cell too.
            // Inside a hill that block stayed, and the player hit it and never
            // reached the cleared step.
            cells.insert(0, [fx, support_y + 2, fz]);
        }
        for cell in cells {
            if ctx.world.lava_or_hazard(cell) || ctx.world.water_at(cell) {
                blocked = true;
                break;
            }
            match ctx.world.identifier(cell) {
                Some("minecraft:air") | None => {}
                Some(id) if natural_breakable(id) => {
                    if ctx.world.constructed(cell)
                        || ctx.world.is_refuge_shell(cell)
                        || guarded_leaf(ctx.world, cell)
                        || guarded_log(ctx.world, cell)
                    {
                        blocked = true;
                        break;
                    }
                    breaks.push(cell);
                }
                Some(_) => {
                    blocked = true;
                    break;
                }
            }
        }
        if blocked || breaks.is_empty() {
            continue;
        }
        let to = [nx as f32 + 0.5, stand_y, nz as f32 + 0.5];
        // Live 38adaaa2 walked to y 62 under spruce [-121, 71, -3] and
        // the 800 ms search returned 0 digs. Keep a climb dig cheaper
        // than a long walk around the cliff so the staircase appears
        // before the budget ends.
        let extra = if stand_y > ctx.from[1] + 0.4 {
            2 + breaks.len() as u32 * 2
        } else {
            4 + breaks.len() as u32 * 5
        };
        // Live c1b5783d hunt started by hand-mining stone at [-121, 63, -10]
        // with an empty inventory. Keep dirt cheap and make stone expensive
        // until a pickaxe is in the pack.
        let extra = if !ctx.has_pickaxe
            && breaks.iter().any(|cell| {
                ctx.world
                    .identifier(*cell)
                    .is_some_and(|id| tool_suffix_for(id) == Some("_pickaxe"))
            }) {
            extra.saturating_mul(10).saturating_add(40)
        } else {
            extra
        };
        out.push((
            Step {
                kind: StepKind::Dig,
                to,
                dig: breaks,
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, to, extra),
        ));
    }
}

fn try_bridge(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming || ctx.scaffold_left == 0 {
        return;
    }
    if (ctx.from[1] - ctx.from[1].round()).abs() > 0.15 {
        return;
    }
    let fx = ctx.from[0].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let feet_y = ctx.from[1].round() as i32;
    let support_y = feet_y - 1;
    let nx = fx + dx;
    let nz = fz + dz;
    // Skip columns that already have a dry walk/drop landing within 1.5 blocks.
    // Bridge across water, ponds, and drops deeper than 1.5 blocks.
    if let Some(stand) = ctx.world.stand(
        nx as f32 + 0.5,
        nz as f32 + 0.5,
        ctx.from[1] + 0.35,
        1.5,
    ) {
        if !ctx.world.water_at([nx, stand[1].floor() as i32, nz]) {
            return;
        }
    }
    let dest = [nx, support_y, nz];
    if !ctx.world.loaded(dest)
        || ctx.world.lava_or_hazard(dest)
        || ctx.world.is_refuge_shell(dest)
    {
        return;
    }
    if !ctx.world.identifier(dest).is_some_and(replaceable_for_place) {
        return;
    }
    if !body_open(ctx.world, [nx, feet_y, nz])
        || !body_open(ctx.world, [nx, feet_y + 1, nz])
        || ctx.world.water_at([nx, feet_y, nz])
    {
        return;
    }
    let below_dest = [nx, support_y - 1, nz];
    let against_under = [fx, support_y, fz];
    let (place_against, base_cost) = if solid_placement_face(ctx.world, below_dest) {
        // Shallow water or a 1-block trench: click the solid floor below `dest`.
        ((below_dest, 1), 8)
    } else if ctx.placed_support == Some(against_under)
        || solid_placement_face(ctx.world, against_under)
    {
        // Deep water or ravine: sneak-bridge against the side face underfoot.
        ((against_under, face_toward(dx, dz)), 10)
    } else {
        return;
    };
    let to = [nx as f32 + 0.5, feet_y as f32, nz as f32 + 0.5];
    out.push((
        Step {
            kind: StepKind::Bridge,
            to,
            dig: Vec::new(),
            place_against: Some(place_against),
            place_at: Some(dest),
        },
        cost_of(ctx.world, to, base_cost),
    ));
}

fn try_pillar(ctx: &Expand<'_>, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming || ctx.scaffold_left == 0 {
        return;
    }
    if (ctx.from[1] - ctx.from[1].round()).abs() > 0.15 {
        return;
    }
    let x = ctx.from[0].floor() as i32;
    let z = ctx.from[2].floor() as i32;
    let feet_y = ctx.from[1].round() as i32;
    let feet_cell = [x, feet_y, z];
    let above = [x, feet_y + 2, z];
    if !ctx.world.loaded(above)
        || ctx.world.lava_or_hazard(above)
        || ctx.world.is_refuge_shell(feet_cell)
        || !body_open(ctx.world, above)
        || ctx.world.water_at(above)
    {
        return;
    }
    if !ctx
        .world
        .identifier(feet_cell)
        .is_some_and(replaceable_for_place)
    {
        return;
    }
    let support = [x, feet_y - 1, z];
    if ctx.placed_support != Some(support) && !solid_placement_face(ctx.world, support) {
        return;
    }
    let to = [x as f32 + 0.5, (feet_y + 1) as f32, z as f32 + 0.5];
    out.push((
        Step {
            kind: StepKind::Pillar,
            to,
            dig: Vec::new(),
            place_against: Some((support, 1)),
            place_at: Some(feet_cell),
        },
        cost_of(ctx.world, to, 8),
    ));
}

fn solid_placement_face(world: &LiveWorld<'_>, cell: Cell) -> bool {
    if !world.loaded(cell) || world.lava_or_hazard(cell) {
        return false;
    }
    let Some(id) = world.identifier(cell) else {
        return false;
    };
    if replaceable_for_place(id) || is_interactive_block(id) {
        return false;
    }
    !(id.ends_with("_slab")
        || id.ends_with("_stairs")
        || id.ends_with("_fence")
        || id.ends_with("_wall")
        || id.ends_with("_carpet")
        || id.ends_with("_pane")
        || id.ends_with("_sign")
        || id.ends_with("_torch")
        || matches!(
            id,
            "minecraft:ladder"
                | "minecraft:vine"
                | "minecraft:iron_bars"
                | "minecraft:glass_pane"
                | "minecraft:torch"
                | "minecraft:lantern"
                | "minecraft:soul_lantern"
        ))
}

fn is_interactive_block(id: &str) -> bool {
    is_container(Some(id))
        || id.ends_with("_door")
        || id.ends_with("_trapdoor")
        || id.ends_with("_fence_gate")
        || id.ends_with("_bed")
        || id.ends_with("_button")
        || matches!(
            id,
            "minecraft:bed"
                | "minecraft:crafting_table"
                | "minecraft:furnace"
                | "minecraft:lit_furnace"
                | "minecraft:blast_furnace"
                | "minecraft:smoker"
                | "minecraft:anvil"
                | "minecraft:enchanting_table"
                | "minecraft:brewing_stand"
                | "minecraft:lever"
                | "minecraft:wooden_door"
                | "minecraft:iron_door"
                | "minecraft:trapdoor"
                | "minecraft:fence_gate"
        )
}

fn climbable(id: Option<&str>) -> bool {
    matches!(id, Some("minecraft:ladder" | "minecraft:vine"))
}

fn on_ladder(world: &LiveWorld<'_>, feet: [f32; 3]) -> bool {
    let cell = [
        feet[0].floor() as i32,
        feet[1].floor() as i32,
        feet[2].floor() as i32,
    ];
    climbable(world.identifier(cell)) || climbable(world.identifier([cell[0], cell[1] - 1, cell[2]]))
}

fn ladder_body_clear(world: &LiveWorld<'_>, cell: Cell) -> bool {
    if !world.loaded(cell) || world.lava_or_hazard(cell) {
        return false;
    }
    match world.identifier(cell) {
        Some("minecraft:air" | "minecraft:ladder" | "minecraft:vine") => true,
        Some(id) if id.ends_with("_leaves") => true,
        _ => false,
    }
}

fn try_enter_ladder(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming {
        return;
    }
    let fx = ctx.from[0].floor() as i32;
    let fy = ctx.from[1].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let nx = fx + dx;
    let nz = fz + dz;
    // Step into the open top of a ladder shaft from an adjacent floor or roof.
    if climbable(ctx.world.identifier([nx, fy - 1, nz]))
        && ladder_body_clear(ctx.world, [nx, fy - 1, nz])
        && ladder_body_clear(ctx.world, [nx, fy, nz])
        && ladder_body_clear(ctx.world, [nx, fy + 1, nz])
    {
        let to = [nx as f32 + 0.5, (fy - 1) as f32, nz as f32 + 0.5];
        out.push((
            Step {
                kind: StepKind::Climb,
                to,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, to, 2),
        ));
    }
    // Step horizontally onto a ladder at the current height. Higher cost than
    // walking so weighted A* does not climb dead-end house tower ladders as a
    // partial-path shortcut to higher outdoor goals.
    if climbable(ctx.world.identifier([nx, fy, nz]))
        && ladder_body_clear(ctx.world, [nx, fy, nz])
        && ladder_body_clear(ctx.world, [nx, fy + 1, nz])
    {
        let to = [nx as f32 + 0.5, fy as f32, nz as f32 + 0.5];
        out.push((
            Step {
                kind: StepKind::Climb,
                to,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, to, 10),
        ));
    }
}

fn try_ladder(ctx: &Expand<'_>, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming || !on_ladder(ctx.world, ctx.from) {
        return;
    }
    let x = ctx.from[0].floor() as i32;
    let z = ctx.from[2].floor() as i32;
    let y = ctx.from[1];
    let feet_cell = [x, y.floor() as i32, z];
    let up_feet = [x, feet_cell[1] + 1, z];
    let up_head = [x, feet_cell[1] + 2, z];
    if (climbable(ctx.world.identifier(feet_cell)) || climbable(ctx.world.identifier(up_feet)))
        && ladder_body_clear(ctx.world, up_feet)
        && ladder_body_clear(ctx.world, up_head)
    {
        let to = [x as f32 + 0.5, y + 1.0, z as f32 + 0.5];
        out.push((
            Step {
                kind: StepKind::Climb,
                to,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, to, 5),
        ));
    }
    let down_y = y - 1.0;
    let down_feet = [x, down_y.floor() as i32, z];
    if down_y > -60.
        && (climbable(ctx.world.identifier(feet_cell))
            || climbable(ctx.world.identifier(down_feet)))
        && ladder_body_clear(ctx.world, down_feet)
    {
        let mut to = [x as f32 + 0.5, down_y, z as f32 + 0.5];
        if let Some((stand, _)) =
            super::standing_or_swim(ctx.world, to[0], to[2], down_y + 0.35)
        {
            if (stand[1] - down_y).abs() <= 1.1 {
                to = stand;
            }
        }
        out.push((
            Step {
                kind: StepKind::Climb,
                to,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, to, 2),
        ));
    }
    for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
        let nx = x + dx;
        let nz = z + dz;
        let Some((stand, swim)) =
            super::standing_or_swim(ctx.world, nx as f32 + 0.5, nz as f32 + 0.5, y + 0.35)
        else {
            continue;
        };
        if swim {
            continue;
        }
        let rise = stand[1] - y;
        let drop = y - stand[1];
        if rise > 1.25 || !drop_ok(ctx.max_dry_drop, ctx.from, stand, false) {
            continue;
        }
        if drop > 0.6 && !can_step_off(ctx.world, ctx.from, stand) {
            continue;
        }
        out.push((
            Step {
                kind: if drop > 0.6 {
                    StepKind::Fall
                } else {
                    StepKind::Climb
                },
                to: stand,
                dig: Vec::new(),
                place_against: None,
                place_at: None,
            },
            cost_of(ctx.world, stand, 3),
        ));
    }
}

fn try_fall_column(ctx: &Expand<'_>, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming {
        return;
    }
    let x = ctx.from[0];
    let z = ctx.from[2];
    let Some(landing) = ctx.world.stand(
        x,
        z,
        ctx.from[1] - 0.2,
        PATHFIND_DROP,
    ) else {
        return;
    };
    let drop = ctx.from[1] - landing[1];
    let swim = ctx.world.water_at([
        landing[0].floor() as i32,
        landing[1].floor() as i32,
        landing[2].floor() as i32,
    ]);
    if drop < 1.2 || !drop_ok(ctx.max_dry_drop, ctx.from, landing, swim && soft_landing(ctx, landing)) {
        return;
    }
    let damage_penalty = if !swim && drop > 3.05 {
        ((drop - 3.0) * 40.0) as u32
    } else {
        0
    };
    out.push((
        Step {
            kind: StepKind::Fall,
            to: landing,
            dig: Vec::new(),
            place_against: None,
            place_at: None,
        },
        cost_of(ctx.world, landing, 2 + (drop * drop) as u32 + damage_penalty),
    ));
}

/// Dig straight down through a leaf block underfoot to descend from a tree
/// canopy. Leaves belonging to oaks planted on a house (guarded) are never dug
/// on a normal search; they may only be broken on the last-resort unstuck pass
/// as a logged `BreakPlaced` step with high cost so the fewest are touched.
fn try_dig_down_leaves(ctx: &Expand<'_>, out: &mut Vec<(Step, u32)>) {
    if ctx.swimming {
        return;
    }
    let fx = ctx.from[0].floor() as i32;
    let fy = ctx.from[1].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let under = [fx, fy - 1, fz];
    if !ctx.world.loaded(under) || ctx.world.constructed(under) {
        return;
    }
    if !ctx
        .world
        .identifier(under)
        .is_some_and(|id| id.ends_with("_leaves"))
    {
        return;
    }
    let is_guarded = ctx.world.guarded(under);
    if is_guarded && !ctx.allow_placed_break {
        return;
    }
    let kind = if is_guarded {
        StepKind::BreakPlaced
    } else {
        StepKind::Dig
    };
    let guard_cost = if is_guarded { 60 } else { 0 };
    let max_scan = PATHFIND_DROP as i32 + 1;
    for depth in 2..=max_scan {
        let cell = [fx, fy - depth, fz];
        if !ctx.world.loaded(cell) || ctx.world.lava_or_hazard(cell) {
            return;
        }
        if ctx.world.water_at(cell) {
            let landing = [fx as f32 + 0.5, cell[1] as f32 + 0.4, fz as f32 + 0.5];
            if !drop_ok(ctx.max_dry_drop, ctx.from, landing, true) {
                return;
            }
            out.push((
                Step {
                    kind,
                    to: landing,
                    dig: vec![under],
                    place_against: None,
                    place_at: None,
                },
                cost_of(ctx.world, landing, 4 + guard_cost),
            ));
            return;
        }
        if body_open(ctx.world, cell) {
            continue;
        }
        let stand_y = (cell[1] + 1) as f32;
        let landing = [fx as f32 + 0.5, stand_y, fz as f32 + 0.5];
        let drop = ctx.from[1] - landing[1];
        if !drop_ok(ctx.max_dry_drop, ctx.from, landing, false) {
            return;
        }
        let damage_penalty = if drop > 3.05 {
            ((drop - 3.0) * 40.0) as u32
        } else {
            0
        };
        out.push((
            Step {
                kind,
                to: landing,
                dig: vec![under],
                place_against: None,
                place_at: None,
            },
            cost_of(
                ctx.world,
                landing,
                4 + guard_cost + (drop.max(0.) * drop.max(0.)) as u32 + damage_penalty,
            ),
        ));
        return;
    }
}

/// A log beside placed blocks may be part of a house frame.
fn guarded_log(world: &LiveWorld<'_>, cell: Cell) -> bool {
    world.identifier(cell).is_some_and(crate::play::gear::log) && world.guarded(cell)
}

fn guarded_leaf(world: &LiveWorld<'_>, cell: Cell) -> bool {
    world
        .identifier(cell)
        .is_some_and(|id| id.ends_with("_leaves"))
        && world.guarded(cell)
}

fn try_break_placed(ctx: &Expand<'_>, dx: i32, dz: i32, out: &mut Vec<(Step, u32)>) {
    let nx = ctx.from[0].floor() as i32 + dx;
    let nz = ctx.from[2].floor() as i32 + dz;
    let fy = ctx.from[1].floor() as i32;
    let mut breaks = Vec::new();
    for cy in [fy, fy + 1] {
        let cell = [nx, cy, nz];
        if (ctx.world.constructed(cell) || guarded_leaf(ctx.world, cell))
            && !ctx.world.is_refuge_shell(cell)
            && !never_broken(ctx.world.identifier(cell))
        {
            breaks.push(cell);
        }
    }
    if breaks.is_empty() {
        return;
    }
    // The house wall is worked stone. The far side often drops several
    // blocks, so a same-height floor is not required. Land on the first
    // solid cell under the opening, and break any extra placed blocks
    // the body would hit on the way down.
    let Some(to) = landing_after_break(ctx.world, ctx.from, nx, nz, &mut breaks) else {
        return;
    };
    out.push((
        Step {
            kind: StepKind::BreakPlaced,
            to,
            dig: breaks.clone(),
            place_against: None,
            place_at: None,
        },
        // This move is already the last resort. A cost of 80 kept the
        // break off the open set until after the 800 ms budget, so the
        // search returned a walk that stayed inside the house.
        cost_of(ctx.world, to, 12 + breaks.len() as u32 * 4),
    ));
}

fn landing_after_break(
    world: &LiveWorld<'_>,
    from: [f32; 3],
    nx: i32,
    nz: i32,
    breaks: &mut Vec<Cell>,
) -> Option<[f32; 3]> {
    let from_y = from[1];
    let fy = from_y.floor() as i32;
    let mut y = fy - 1;
    let min_y = fy - PATHFIND_DROP as i32 - 1;
    while y >= min_y {
        let cell = [nx, y, nz];
        if !world.loaded(cell) || world.lava_or_hazard(cell) {
            return None;
        }
        if open_cell(world, cell) {
            y -= 1;
            continue;
        }
        if never_broken(world.identifier(cell)) {
            return None;
        }
        // First solid cell is the floor. Stand on it. The west lip sits
        // over air, and the outer wall starts at y 63, so the landing is
        // often several blocks below the opening.
        let stand_y = y + 1;
        for cy in stand_y..=(fy + 1) {
            let body = [nx, cy, nz];
            if breaks.contains(&body) {
                continue;
            }
            if open_cell(world, body) {
                continue;
            }
            if (world.constructed(body) || guarded_leaf(world, body))
                && !world.is_refuge_shell(body)
                && !never_broken(world.identifier(body))
            {
                breaks.push(body);
                continue;
            }
            return None;
        }
        let to = [nx as f32 + 0.5, stand_y as f32, nz as f32 + 0.5];
        let swim = world.water_at([nx, stand_y, nz]);
        if !drop_ok(3.05, from, to, swim) {
            return None;
        }
        return Some(to);
    }
    None
}

/// Normal search caps dry falls at 3 blocks (zero fall damage). When the
/// player is stranded on a small isolated ledge or roof, a retry may raise
/// `max_dry_drop` to a survivable drop so the player can leave the roof.
/// A drop into water may be longer, up to PATHFIND_DROP.
fn drop_ok(max_dry_drop: f32, from: [f32; 3], landing: [f32; 3], swim: bool) -> bool {
    let drop = from[1] - landing[1];
    if drop <= max_dry_drop {
        return true;
    }
    swim && drop <= PATHFIND_DROP
}

/// True when a drop onto this water can miss its centre and still land wet: a
/// pool, not a stream one block wide or a single cell. Those two cost 0.3 and
/// 0.4 health on drops of 8 and 12 blocks.
fn soft_landing(ctx: &Expand<'_>, landing: [f32; 3]) -> bool {
    if ctx.from[1] - landing[1] <= 3.05 {
        return true;
    }
    let [x, y, z] = landing.map(|v| v.floor() as i32);
    [(1, 0), (-1, 0), (0, 1), (0, -1)]
        .into_iter()
        .filter(|(dx, dz)| ctx.world.water_at([x + dx, y, z + dz]))
        .count()
        >= 3
}

pub(super) fn verify_planned_move(world: &LiveWorld<'_>, from: [f32; 3], to: [f32; 3], jump: bool) -> bool {
    let mut start = sim::PlayerState::new(sim::Vec3::new(
        f64::from(from[0]),
        f64::from(from[1]),
        f64::from(from[2]),
    ));
    start.on_ground = true;
    let verdict = sim::verify_move(
        world.collision(),
        &start,
        sim::Vec3::new(f64::from(to[0]), f64::from(to[1]), f64::from(to[2])),
        sim::VerifyOptions {
            max_ticks: if from[1] - to[1] > 3.05 { 65 } else { 40 },
            jump,
            reach_xz: 0.85,
        },
    );
    match verdict.outcome {
        sim::MoveOutcome::Reached => true,
        sim::MoveOutcome::LandedShort => {
            let dx = verdict.final_position.x as f32 - to[0];
            let dz = verdict.final_position.z as f32 - to[2];
            let dy = (verdict.final_position.y as f32 - to[1]).abs();
            dx.hypot(dz) <= 1.2 && dy <= 1.1
        }
        sim::MoveOutcome::Airborne | sim::MoveOutcome::WorldError => false,
    }
}

fn swim_open(
    ctx: &Expand<'_>,
    nx: i32,
    nz: i32,
    next: [f32; 3],
    dx: i32,
    dz: i32,
) -> bool {
    let fx = ctx.from[0].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let dest_y = next[1].floor() as i32;
    let from_y = ctx.from[1].floor() as i32;
    for y in [dest_y, dest_y + 1] {
        if !swim_cell_open(ctx.world, [nx, y, nz]) {
            return false;
        }
    }
    if dest_y > from_y {
        // Swimming up a waterfall into a higher stream rises in the current
        // column before entering (nx, dest_y, nz); (nx, from_y, nz) is the
        // solid floor under the higher stream.
        for y in [dest_y, dest_y + 1] {
            if !swim_cell_open(ctx.world, [fx, y, fz]) {
                return false;
            }
        }
    } else {
        for y in [from_y, from_y + 1] {
            if !swim_cell_open(ctx.world, [nx, y, nz]) {
                return false;
            }
        }
    }
    if dx != 0 && dz != 0 {
        let check_y = from_y.max(dest_y);
        for (sx, sz) in [(dx, 0), (0, dz)] {
            let cx = fx + sx;
            let cz = fz + sz;
            for y in [check_y, check_y + 1] {
                if !swim_cell_open(ctx.world, [cx, y, cz]) {
                    return false;
                }
            }
        }
    }
    true
}

fn swim_exit_open(ctx: &Expand<'_>, nx: i32, nz: i32, next: [f32; 3]) -> bool {
    let fx = ctx.from[0].floor() as i32;
    let fz = ctx.from[2].floor() as i32;
    let dest_y = next[1].floor() as i32;
    for y in [dest_y, dest_y + 1] {
        if !swim_cell_open(ctx.world, [fx, y, fz]) || !body_open(ctx.world, [nx, y, nz]) {
            return false;
        }
    }
    true
}

fn swim_cell_open(world: &LiveWorld<'_>, cell: Cell) -> bool {
    world.loaded(cell)
        && !world.lava_or_hazard(cell)
        && (open_cell(world, cell) || world.water_at(cell))
}

fn open_cell(world: &LiveWorld<'_>, cell: Cell) -> bool {
    world.identifier(cell).is_none_or(|id| {
        id == "minecraft:air"
            || id == "minecraft:water"
            || id == "minecraft:flowing_water"
            || id.ends_with("_leaves")
            || matches!(
                id,
                "minecraft:short_grass"
                    | "minecraft:tall_grass"
                    | "minecraft:fern"
                    | "minecraft:snow_layer"
                    | "minecraft:red_mushroom"
                    | "minecraft:brown_mushroom"
                    | "minecraft:ladder"
                    | "minecraft:vine"
            )
    })
}

/// A block that no route breaks, even to get the player unstuck. The bed is
/// where the player sleeps, and a container holds somebody's items.
fn never_broken(id: Option<&str>) -> bool {
    is_container(id) || id.is_some_and(|id| id == "minecraft:bed" || id.ends_with("_bed"))
}

fn is_container(id: Option<&str>) -> bool {
    matches!(
        id,
        Some(
            "minecraft:chest"
                | "minecraft:trapped_chest"
                | "minecraft:ender_chest"
                | "minecraft:barrel"
                | "minecraft:hopper"
                | "minecraft:dispenser"
                | "minecraft:dropper"
                | "minecraft:shulker_box"
        )
    )
}

fn face_toward(dx: i32, dz: i32) -> u8 {
    match (dx, dz) {
        (0, -1) => 2,
        (0, 1) => 3,
        (-1, 0) => 4,
        (1, 0) => 5,
        _ => 1,
    }
}
