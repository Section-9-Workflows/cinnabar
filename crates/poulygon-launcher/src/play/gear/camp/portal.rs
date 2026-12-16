//! Procedural hillside landmark architecture for the sanctuary exterior.
//!
//! Each sanctuary derives a deterministic architectural motif from its mouth coordinates
//! and builds stepped stone-and-timber buttresses, entry courtyards, twin beacon spires,
//! and a hillside summit cairn using only mined/crafted survival materials.
//! Every tier is ordered bottom-up and terraced so lower tiers act as walkable scaffolding
//! for placing higher blocks, strictly into confirmed air cells with verified support.
use super::*;

#[derive(Clone, Copy)]
enum Material {
    Stone,
    Timber,
    Accent,
    Torch,
}

#[derive(Clone, Copy)]
enum Motif {
    TwinSpireZiggurat,
    WatchtowerArch,
    SteppedTemple,
    TimberKeep,
}

impl Motif {
    fn from_mouth(mouth: [i32; 3]) -> Self {
        let hash = (mouth[0].wrapping_mul(73856093))
            ^ (mouth[1].wrapping_mul(19349663))
            ^ (mouth[2].wrapping_mul(83492791));
        match hash.rem_euclid(4) {
            0 => Self::TwinSpireZiggurat,
            1 => Self::WatchtowerArch,
            2 => Self::SteppedTemple,
            _ => Self::TimberKeep,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::TwinSpireZiggurat => "twin-spire ziggurat facade",
            Self::WatchtowerArch => "cliffside watchtower & grand arch",
            Self::SteppedTemple => "stepped mountain temple facade",
            Self::TimberKeep => "timber-and-stone hillside keep",
        }
    }

    fn short_label(self) -> &'static str {
        match self {
            Self::TwinSpireZiggurat => "Ziggurat",
            Self::WatchtowerArch => "Watchtower",
            Self::SteppedTemple => "Temple",
            Self::TimberKeep => "Timber Keep",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(in super::super) struct PortalSummary {
    pub motif: &'static str,
    pub placed: usize,
    pub total: usize,
    pub can_place_more: bool,
}

fn find_hilltop_crest(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    site: &super::super::shelter::Shelter,
) -> Option<[i32; 3]> {
    // Anchor deterministically on the highest natural hillside surface block above the sanctuary
    // so placed cobblestone/timber/torch tiers never shift the summit cairn's base upward.
    for depth in 1..=4 {
        for across in [0, -1, 1] {
            let base = site.cell(depth, 0, across);
            let mut top_natural = None;
            for dy in 2..=9 {
                let p = [base[0], base[1] + dy, base[2]];
                if terrain::identifier(stream, collisions, p).is_some_and(terrain::natural_solid) {
                    top_natural = Some(dy);
                }
            }
            let Some(ground_dy) = top_natural else {
                continue;
            };
            let crest = [base[0], base[1] + ground_dy + 1, base[2]];
            let open_above = (0..=3).all(|h| {
                terrain::identifier(stream, collisions, [crest[0], crest[1] + h, crest[2]])
                    .is_some_and(|id| {
                        id == "minecraft:air"
                            || id == "minecraft:torch"
                            || id == "minecraft:cobblestone"
                            || super::super::planks(id)
                            || super::super::log(id)
                    })
            });
            if open_above {
                return Some(crest);
            }
        }
    }
    None
}

fn build_plan(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    site: &super::super::shelter::Shelter,
) -> (Motif, Vec<([i32; 3], Material)>) {
    let motif = Motif::from_mouth(site.mouth);
    // (depth, height, across, material) in strict bottom-up terraced order.
    let mut plan: Vec<([i32; 3], Material)> = Vec::with_capacity(48);
    let mut push_rel = |d: i32, h: i32, a: i32, mat: Material| {
        plan.push((site.cell(d, h, a), mat));
    };

    // Phase A: Core monumental doorway gateposts (always built first, visible immediately).
    for a in [-1, 1] {
        push_rel(-1, 0, a, Material::Stone);
        push_rel(-1, 1, a, Material::Timber);
    }

    // Phase B: Coordinate-seeded architectural signature around the entrance.
    match motif {
        Motif::TwinSpireZiggurat => {
            // Stepped outer buttresses act as climbable stairs up to the twin 4-block spires.
            for a in [-3, 3] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-2, 0, a, Material::Stone);
                push_rel(-2, 1, a, Material::Torch);
            }
            for a in [-2, 2] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-1, 1, a, Material::Stone);
                push_rel(-2, 0, a, Material::Timber);
            }
            // Climb the outer steps to raise the twin inner spires & crown torches.
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Accent);
                push_rel(-1, 3, a, Material::Stone);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-2, 2] {
                push_rel(-1, 2, a, Material::Timber);
                push_rel(-1, 3, a, Material::Torch);
            }
            // Forecourt flanking brazier piers.
            for a in [-2, 2] {
                push_rel(-4, 0, a, Material::Stone);
                push_rel(-4, 1, a, Material::Accent);
                push_rel(-4, 2, a, Material::Torch);
            }
        }
        Motif::WatchtowerArch => {
            // Right-side spiral-stepped lookout tower (climbable h=0 -> 1 -> 2 -> 3 -> 4).
            push_rel(-2, 0, 2, Material::Stone);
            push_rel(-2, 0, 3, Material::Stone);
            push_rel(-1, 0, 3, Material::Stone);
            push_rel(-1, 0, 2, Material::Stone);
            push_rel(-1, 1, 3, Material::Timber);
            push_rel(-1, 1, 2, Material::Stone);
            push_rel(-2, 1, 2, Material::Timber);
            push_rel(-1, 2, 2, Material::Accent);
            push_rel(-1, 2, 1, Material::Stone);
            push_rel(-1, 3, 2, Material::Stone);
            push_rel(-1, 3, 1, Material::Timber);
            push_rel(-1, 4, 2, Material::Torch);
            push_rel(-1, 4, 1, Material::Torch);
            // Left counter-buttress & entry sentinel pier.
            push_rel(-1, 0, -2, Material::Stone);
            push_rel(-1, 1, -2, Material::Timber);
            push_rel(-1, 2, -1, Material::Stone);
            push_rel(-1, 3, -1, Material::Torch);
            push_rel(-3, 0, -2, Material::Stone);
            push_rel(-3, 1, -2, Material::Torch);
            push_rel(-3, 0, 2, Material::Stone);
            push_rel(-3, 1, 2, Material::Torch);
        }
        Motif::SteppedTemple => {
            // Wide chevron-banded mountain temple facade tapering inward.
            for a in [-3, -2, 2, 3] {
                push_rel(-1, 0, a, Material::Stone);
            }
            for a in [-2, 2] {
                push_rel(-1, 1, a, Material::Timber);
            }
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Stone);
                push_rel(-1, 3, a, Material::Accent);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-3, 3] {
                push_rel(-1, 1, a, Material::Torch);
            }
            // Twin freestanding temple obelisks framing the approach promenade.
            for a in [-3, 3] {
                push_rel(-3, 0, a, Material::Stone);
                push_rel(-3, 1, a, Material::Timber);
                push_rel(-3, 2, a, Material::Stone);
                push_rel(-3, 3, a, Material::Torch);
            }
        }
        Motif::TimberKeep => {
            // Heavy stone foundation piers with rich timber superstructure & corner cairns.
            for a in [-2, 2] {
                push_rel(-1, 0, a, Material::Stone);
                push_rel(-2, 0, a, Material::Stone);
                push_rel(-1, 1, a, Material::Accent);
                push_rel(-2, 1, a, Material::Timber);
                push_rel(-2, 2, a, Material::Torch);
            }
            for a in [-1, 1] {
                push_rel(-1, 2, a, Material::Timber);
                push_rel(-1, 3, a, Material::Accent);
                push_rel(-1, 4, a, Material::Torch);
            }
            for a in [-3, 3] {
                push_rel(-3, 0, a, Material::Stone);
                push_rel(-3, 1, a, Material::Accent);
                push_rel(-3, 2, a, Material::Torch);
            }
        }
    }

    // Phase C: Summit Beacon Cairn crowning the hillside directly above the sanctuary.
    if let Some(crest) = find_hilltop_crest(stream, collisions, site) {
        for (dx, dz) in [(-1, 0), (1, 0), (0, -1), (0, 1)] {
            plan.push(([crest[0] + dx, crest[1], crest[2] + dz], Material::Stone));
        }
        plan.push((crest, Material::Stone));
        plan.push(([crest[0], crest[1] + 1, crest[2]], Material::Accent));
        plan.push(([crest[0], crest[1] + 2, crest[2]], Material::Stone));
        plan.push(([crest[0], crest[1] + 3, crest[2]], Material::Torch));
        for (dx, dz) in [(-1, 0), (1, 0)] {
            plan.push((
                [crest[0] + dx, crest[1] + 1, crest[2] + dz],
                Material::Torch,
            ));
        }
    }

    (motif, plan)
}

fn is_monument_block(id: &str, mat: Material) -> bool {
    match mat {
        Material::Torch => id == "minecraft:torch",
        Material::Stone | Material::Timber | Material::Accent => {
            id == "minecraft:cobblestone" || super::super::planks(id) || super::super::log(id)
        }
    }
}

impl Gear {
    /// Reports live monument motif and block completion derived from the same plan as `build_portal`.
    pub(in super::super) fn portal_summary(
        &self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
    ) -> Option<PortalSummary> {
        let site = self.shelter.as_ref()?;
        if site.dimension != stream.current_dimension() {
            return None;
        }
        let (motif, plan) = build_plan(stream, collisions, site);
        let entrance_loaded = terrain::identifier(stream, collisions, site.mouth).is_some();
        let center = site.center();
        let mut placed = 0usize;
        let mut total = 0usize;
        let mut can_place_more = false;
        for (p, mat) in plan {
            let owned = self.camp.owned.iter().any(|(q, _)| *q == p);
            match terrain::identifier(stream, collisions, p) {
                Some(id) if owned || is_monument_block(id, mat) => {
                    placed += 1;
                    total += 1;
                }
                Some("minecraft:air") => {
                    total += 1;
                    if !can_place_more {
                        let below = [p[0], p[1] - 1, p[2]];
                        let supported = terrain::identifier(stream, collisions, below)
                            .is_some_and(terrain::shelter_shell_solid);
                        if supported
                            && terrain::stand_beside(stream, collisions, p, center).is_some()
                        {
                            can_place_more = true;
                        }
                    }
                }
                None => {
                    total += 1;
                }
                _ => {
                    // Natural hillside block already occupies this cell; `build_portal` skips it.
                }
            }
        }
        if !entrance_loaded && placed < 4 {
            can_place_more = true;
        }
        Some(PortalSummary {
            motif: motif.short_label(),
            placed,
            total,
            can_place_more,
        })
    }

    /// Progressively builds a distinctive coordinate-seeded hillside monument around the
    /// sanctuary entrance and a glowing summit beacon above it. Skips any cell that cannot
    /// currently be placed cleanly so construction adapts organically to any hillside.
    pub(super) fn build_portal(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        player: &mut PlayerState,
        feet: [f32; 3],
        now: Duration,
    ) -> bool {
        let Some(site) = self.shelter.as_ref() else {
            return false;
        };
        let stone = super::super::items(player)
            .find(|(_, id, _)| *id == "minecraft:cobblestone")
            .or_else(|| super::super::items(player).find(|(_, id, _)| super::super::planks(id)))
            .map(|(_, id, _)| id.to_owned());
        let timber = super::super::items(player)
            .find(|(_, id, _)| super::super::planks(id))
            .or_else(|| {
                super::super::items(player).find(|(_, id, _)| *id == "minecraft:cobblestone")
            })
            .map(|(_, id, _)| id.to_owned());
        let accent = super::super::items(player)
            .find(|(_, id, _)| super::super::log(id))
            .map(|(_, id, _)| id.to_owned())
            .or_else(|| timber.clone())
            .or_else(|| stone.clone());
        let has_torch = super::super::count(player, |id| id == "minecraft:torch") > 0;
        if stone.is_none() && timber.is_none() && !has_torch {
            return false;
        }

        let (motif, plan) = build_plan(stream, collisions, site);

        for (p, mat) in plan {
            let item = match mat {
                Material::Stone => stone.as_deref(),
                Material::Timber => timber.as_deref(),
                Material::Accent => accent.as_deref(),
                Material::Torch => has_torch.then_some("minecraft:torch"),
            };
            let Some(item) = item else {
                continue;
            };
            if terrain::identifier(stream, collisions, p) != Some("minecraft:air") {
                continue;
            }
            let below = [p[0], p[1] - 1, p[2]];
            let supported = terrain::identifier(stream, collisions, below)
                .is_some_and(terrain::shelter_shell_solid);
            if !supported {
                continue;
            }
            if terrain::stand_beside(stream, collisions, p, feet).is_none() {
                continue;
            }
            let action = if matches!(mat, Material::Torch) {
                format!("Lighting the {}", motif.label())
            } else {
                format!("Building the {}", motif.label())
            };
            self.note(&action);
            self.place_owned(stream, collisions, player, p, feet, item, now);
            return true;
        }
        false
    }
}
