//! Pure-Poulygon world details: dropped items, XP orbs, arrows, vehicles, chests, beds,
//! crafting-table accents, living torch flames, and mining sparks.
use anyhow::Result;
use assets::facts::entity::NativeEntityClass as Class;
use chunk_pipeline::WorldStream;
use client_world::{BlockEntityKind, DroppedItemView};
use gameplay::movement::PhysicsCollisionRegistries;
use poulygon::geometry::{DirectionalLight, Frame, Quad};
use std::time::Duration;

#[derive(Clone, Copy)]
enum LocalDetail {
    Chest([i32; 3]),
    Bed([i32; 3]),
    CraftingTable([i32; 3]),
    Torch([i32; 3]),
}

#[derive(Default)]
pub struct Props {
    drops: Vec<DroppedItemView>,
    lit_quads: Vec<Quad>,
    glow_quads: Vec<Quad>,
    local_details: Vec<LocalDetail>,
    last_scan_center: Option<[i32; 3]>,
    next_scan: Duration,
}

impl Props {
    pub fn draw(
        &mut self,
        frame: &mut Frame,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        eye: [f32; 3],
        view: [[f32; 4]; 4],
        lighting: DirectionalLight,
        elapsed: Duration,
        mining: Option<([i32; 3], u8)>,
        digging: bool,
    ) -> Result<()> {
        let time = elapsed.as_secs_f32();
        self.lit_quads.clear();
        self.glow_quads.clear();

        self.refresh_local_details(stream, collisions, eye, elapsed);
        self.draw_dropped_items(stream, eye, time);
        self.draw_misc_entities(stream, eye, time);
        self.draw_block_entities(stream, eye);
        self.draw_local_details(eye, time);
        if digging {
            if let Some((cell, face)) = mining {
                self.draw_mining_sparks(cell, face, eye, time);
            }
        }

        if !self.lit_quads.is_empty() {
            let _ = frame.append_lit(&self.lit_quads, view, lighting);
        }
        if !self.glow_quads.is_empty() {
            let _ = frame.append(&self.glow_quads, view);
        }
        Ok(())
    }

    fn refresh_local_details(
        &mut self,
        stream: &WorldStream,
        collisions: &PhysicsCollisionRegistries,
        eye: [f32; 3],
        now: Duration,
    ) {
        let center = eye.map(|v| v.floor() as i32);
        let moved = self.last_scan_center.is_none_or(|c| {
            (c[0] - center[0]).abs() + (c[1] - center[1]).abs() + (c[2] - center[2]).abs() >= 3
        });
        if !moved && now < self.next_scan {
            return;
        }
        self.last_scan_center = Some(center);
        self.next_scan = now + Duration::from_millis(600);
        self.local_details.clear();
        let radius = 14_i32;
        let y_range = 6_i32;
        for dy in -y_range..=y_range {
            let y = center[1] + dy;
            for dz in -radius..=radius {
                let z = center[2] + dz;
                for dx in -radius..=radius {
                    let x = center[0] + dx;
                    let p = [x, y, z];
                    let Some(id) = super::gear::terrain::identifier(stream, collisions, p) else {
                        continue;
                    };
                    match id {
                        "minecraft:chest" | "minecraft:trapped_chest" | "minecraft:ender_chest" => {
                            self.local_details.push(LocalDetail::Chest(p));
                        }
                        "minecraft:bed" => self.local_details.push(LocalDetail::Bed(p)),
                        "minecraft:crafting_table" => {
                            self.local_details.push(LocalDetail::CraftingTable(p));
                        }
                        "minecraft:torch"
                        | "minecraft:wall_torch"
                        | "minecraft:soul_torch"
                        | "minecraft:campfire" => {
                            self.local_details.push(LocalDetail::Torch(p));
                        }
                        _ => {}
                    }
                    if self.local_details.len() >= 128 {
                        return;
                    }
                }
            }
        }
    }

    fn draw_dropped_items(&mut self, stream: &WorldStream, eye: [f32; 3], time: f32) {
        stream.authority().dropped_items_into(1.0, &mut self.drops);
        for drop in &self.drops {
            let dx = drop.position[0] - eye[0];
            let dy = drop.position[1] - eye[1];
            let dz = drop.position[2] - eye[2];
            if dx * dx + dy * dy + dz * dz > 36.0 * 36.0 {
                continue;
            }
            let id = drop.item.identifier.as_deref().unwrap_or("");
            let (color, glowing) = item_color(id);
            let bob = (time * 3.0 + drop.bob_phase).sin() * 0.08 * drop.bob_multiplier;
            let yaw = time * 1.8 + drop.bob_phase;
            let (sin, cos) = yaw.sin_cos();
            let scale = (0.16 * drop.render_scale).clamp(0.10, 0.24);
            let copies = usize::from(drop.copy_count.clamp(1, 3));
            for idx in 0..copies {
                let off = if idx == 0 {
                    [0.0, 0.0, 0.0]
                } else {
                    drop.copy_offsets[idx]
                };
                let cx = dx + cos * off[0] - sin * off[2];
                let cy = dy + 0.18 + bob + off[1];
                let cz = dz + sin * off[0] + cos * off[2];
                let target = if glowing {
                    &mut self.glow_quads
                } else {
                    &mut self.lit_quads
                };
                push_rotated_box(target, [cx, cy, cz], [scale, scale, scale], sin, cos, color);
            }
        }
    }

    fn draw_misc_entities(&mut self, stream: &WorldStream, eye: [f32; 3], time: f32) {
        let authority = stream.authority();
        for actor in authority.remote_actors() {
            let protocol::ActorKind::Entity { identifier } = &actor.kind else {
                continue;
            };
            if actor.is_invisible() || actor.life().dead {
                continue;
            }
            let Some(pos) = actor.interpolated_position(1.0) else {
                continue;
            };
            let rel = [pos[0] - eye[0], pos[1] - eye[1], pos[2] - eye[2]];
            if rel[0] * rel[0] + rel[1] * rel[1] + rel[2] * rel[2] > 48.0 * 48.0 {
                continue;
            }
            let fact = assets::facts::entity::EntityFacts::pinned().get(identifier);
            match fact.native_class {
                Class::XpOrb => {
                    let pulse = (time * 6.0 + actor.runtime_id as f32).sin() * 0.5 + 0.5;
                    let color = [
                        (110.0 + 110.0 * pulse) as u8,
                        (235.0 + 20.0 * pulse) as u8,
                        (40.0 + 40.0 * (1.0 - pulse)) as u8,
                        255,
                    ];
                    let bob = (time * 4.5 + actor.runtime_id as f32).sin() * 0.06;
                    let (s, c) = (time * 3.0).sin_cos();
                    push_rotated_box(
                        &mut self.glow_quads,
                        [rel[0], rel[1] + 0.16 + bob, rel[2]],
                        [0.10, 0.10, 0.10],
                        s,
                        c,
                        color,
                    );
                }
                Class::Arrow | Class::ThrownTrident => {
                    let (s, c) = actor.body_yaw.to_radians().sin_cos();
                    let shaft = if fact.native_class == Class::ThrownTrident {
                        [76, 198, 186, 255]
                    } else {
                        [146, 108, 66, 255]
                    };
                    push_rotated_box(
                        &mut self.lit_quads,
                        [rel[0], rel[1] + 0.1, rel[2]],
                        [0.04, 0.04, 0.38],
                        s,
                        c,
                        shaft,
                    );
                    push_rotated_box(
                        &mut self.glow_quads,
                        [rel[0] - s * 0.30, rel[1] + 0.1, rel[2] - c * 0.30],
                        [0.08, 0.08, 0.08],
                        s,
                        c,
                        [240, 240, 240, 255],
                    );
                }
                Class::SplashPotion | Class::LingeringPotion | Class::DragonFireball => {
                    let color = if fact.native_class == Class::DragonFireball {
                        [210, 72, 245, 255]
                    } else {
                        [96, 175, 255, 255]
                    };
                    push_box(
                        &mut self.glow_quads,
                        [rel[0] - 0.14, rel[1] - 0.04, rel[2] - 0.14],
                        [rel[0] + 0.14, rel[1] + 0.24, rel[2] + 0.14],
                        color,
                    );
                }
                Class::Boat => {
                    let (s, c) = actor.body_yaw.to_radians().sin_cos();
                    push_rotated_box(
                        &mut self.lit_quads,
                        [rel[0], rel[1] + 0.22, rel[2]],
                        [0.65, 0.20, 0.85],
                        s,
                        c,
                        [148, 108, 62, 255],
                    );
                    push_rotated_box(
                        &mut self.lit_quads,
                        [rel[0], rel[1] + 0.36, rel[2]],
                        [0.52, 0.08, 0.68],
                        s,
                        c,
                        [102, 72, 42, 255],
                    );
                }
                Class::Minecart => {
                    let (s, c) = actor.body_yaw.to_radians().sin_cos();
                    push_rotated_box(
                        &mut self.lit_quads,
                        [rel[0], rel[1] + 0.34, rel[2]],
                        [0.44, 0.32, 0.54],
                        s,
                        c,
                        [118, 124, 132, 255],
                    );
                }
                Class::EnderCrystal => {
                    let (s, c) = (time * 2.4).sin_cos();
                    let bob = (time * 3.0).sin() * 0.2;
                    push_rotated_box(
                        &mut self.glow_quads,
                        [rel[0], rel[1] + 1.0 + bob, rel[2]],
                        [0.35, 0.45, 0.35],
                        s,
                        c,
                        [224, 92, 245, 255],
                    );
                }
                _ => {}
            }
        }
    }

    fn draw_block_entities(&mut self, stream: &WorldStream, eye: [f32; 3]) {
        for view in stream.authority().block_entities(1.0) {
            let rel = [
                view.center[0] - eye[0],
                view.center[1] - eye[1],
                view.center[2] - eye[2],
            ];
            if rel[0] * rel[0] + rel[1] * rel[1] + rel[2] * rel[2] > 48.0 * 48.0 {
                continue;
            }
            let half = 0.5 * view.scale.clamp(0.5, 1.5);
            match view.kind {
                BlockEntityKind::PrimedTnt { .. } => {
                    if view.flash {
                        push_box(
                            &mut self.glow_quads,
                            [rel[0] - half, rel[1] - half, rel[2] - half],
                            [rel[0] + half, rel[1] + half, rel[2] + half],
                            [250, 250, 245, 255],
                        );
                    } else {
                        push_box(
                            &mut self.lit_quads,
                            [rel[0] - half, rel[1] - half, rel[2] - half],
                            [rel[0] + half, rel[1] + half, rel[2] + half],
                            [212, 48, 40, 255],
                        );
                        push_box(
                            &mut self.lit_quads,
                            [
                                rel[0] - half - 0.01,
                                rel[1] - half * 0.3,
                                rel[2] - half - 0.01,
                            ],
                            [
                                rel[0] + half + 0.01,
                                rel[1] + half * 0.3,
                                rel[2] + half + 0.01,
                            ],
                            [236, 232, 224, 255],
                        );
                    }
                }
                BlockEntityKind::Falling { .. } => {
                    push_box(
                        &mut self.lit_quads,
                        [rel[0] - half, rel[1] - half, rel[2] - half],
                        [rel[0] + half, rel[1] + half, rel[2] + half],
                        [214, 200, 152, 255],
                    );
                }
            }
        }
    }

    fn draw_local_details(&mut self, eye: [f32; 3], time: f32) {
        for detail in &self.local_details {
            match *detail {
                LocalDetail::Chest(p) => {
                    let [x, y, z] = [
                        p[0] as f32 - eye[0],
                        p[1] as f32 - eye[1],
                        p[2] as f32 - eye[2],
                    ];
                    // Warm oak chest body (0.875 wide) + dark lid seam + golden front latch!
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.06, y, z + 0.06],
                        [x + 0.94, y + 0.88, z + 0.94],
                        [156, 108, 48, 255],
                    );
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.05, y + 0.56, z + 0.05],
                        [x + 0.95, y + 0.62, z + 0.95],
                        [58, 38, 18, 255],
                    );
                    push_box(
                        &mut self.glow_quads,
                        [x + 0.43, y + 0.46, z + 0.03],
                        [x + 0.57, y + 0.68, z + 0.97],
                        [244, 206, 84, 255],
                    );
                    push_box(
                        &mut self.glow_quads,
                        [x + 0.03, y + 0.46, z + 0.43],
                        [x + 0.97, y + 0.68, z + 0.57],
                        [244, 206, 84, 255],
                    );
                }
                LocalDetail::Bed(p) => {
                    let [x, y, z] = [
                        p[0] as f32 - eye[0],
                        p[1] as f32 - eye[1],
                        p[2] as f32 - eye[2],
                    ];
                    // Wooden bedframe + bright crimson quilt + crisp white pillow top accent!
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.02, y, z + 0.02],
                        [x + 0.98, y + 0.22, z + 0.98],
                        [134, 96, 54, 255],
                    );
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.02, y + 0.22, z + 0.02],
                        [x + 0.98, y + 0.56, z + 0.98],
                        [192, 42, 42, 255],
                    );
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.12, y + 0.56, z + 0.12],
                        [x + 0.88, y + 0.62, z + 0.46],
                        [242, 240, 234, 255],
                    );
                }
                LocalDetail::CraftingTable(p) => {
                    let [x, y, z] = [
                        p[0] as f32 - eye[0],
                        p[1] as f32 - eye[1],
                        p[2] as f32 - eye[2],
                    ];
                    // Crisp dark 3x3 crafting grid lines on top + metallic tool silhouettes on sides!
                    let y_top = y + 1.006;
                    let grid_col = [68, 42, 22, 255];
                    for offset in [0.32, 0.64] {
                        let _ = push_quad(
                            &mut self.lit_quads,
                            [
                                [x + 0.08, y_top, z + offset],
                                [x + 0.92, y_top, z + offset],
                                [x + 0.92, y_top, z + offset + 0.05],
                                [x + 0.08, y_top, z + offset + 0.05],
                            ],
                            grid_col,
                        );
                        let _ = push_quad(
                            &mut self.lit_quads,
                            [
                                [x + offset, y_top, z + 0.08],
                                [x + offset + 0.05, y_top, z + 0.08],
                                [x + offset + 0.05, y_top, z + 0.92],
                                [x + offset, y_top, z + 0.92],
                            ],
                            grid_col,
                        );
                    }
                    // Bright metallic saw/tool emblem strip wrapping upper side band
                    push_box(
                        &mut self.lit_quads,
                        [x - 0.006, y + 0.62, z + 0.18],
                        [x + 1.006, y + 0.84, z + 0.36],
                        [190, 198, 208, 255],
                    );
                    push_box(
                        &mut self.lit_quads,
                        [x + 0.18, y + 0.62, z - 0.006],
                        [x + 0.36, y + 0.84, z + 1.006],
                        [190, 198, 208, 255],
                    );
                }
                LocalDetail::Torch(p) => {
                    let [x, y, z] = [
                        p[0] as f32 + 0.5 - eye[0],
                        p[1] as f32 + 0.66 - eye[1],
                        p[2] as f32 + 0.5 - eye[2],
                    ];
                    let phase = time * 8.0 + (p[0] * 7 + p[2] * 13) as f32;
                    let flicker = phase.sin() * 0.025;
                    let ember_h = ((time * 1.4 + (p[0] ^ p[2]) as f32).fract()) * 0.28;
                    let (s, c) = (time * 3.0 + p[0] as f32).sin_cos();
                    // Glowing golden-orange flame + rising spark ember!
                    push_rotated_box(
                        &mut self.glow_quads,
                        [x, y + flicker, z],
                        [0.08, 0.11 + flicker.abs(), 0.08],
                        s,
                        c,
                        [255, 198, 64, 255],
                    );
                    push_rotated_box(
                        &mut self.glow_quads,
                        [
                            x + phase.cos() * 0.04,
                            y + 0.14 + ember_h,
                            z + phase.sin() * 0.04,
                        ],
                        [0.035, 0.035, 0.035],
                        c,
                        s,
                        [255, 128, 36, 255],
                    );
                }
            }
        }
    }

    fn draw_mining_sparks(&mut self, cell: [i32; 3], face: u8, eye: [f32; 3], time: f32) {
        let mut center = [
            cell[0] as f32 + 0.5 - eye[0],
            cell[1] as f32 + 0.5 - eye[1],
            cell[2] as f32 + 0.5 - eye[2],
        ];
        match face {
            0 => center[1] -= 0.54,
            1 => center[1] += 0.54,
            2 => center[2] -= 0.54,
            3 => center[2] += 0.54,
            4 => center[0] -= 0.54,
            _ => center[0] += 0.54,
        }
        for i in 0..5 {
            let phase = (time * 5.0 + i as f32 * 0.37).fract();
            let angle = i as f32 * 1.256 + time * 4.0;
            let spread = phase * 0.36;
            let px = center[0] + angle.cos() * spread;
            let py = center[1] + (0.18 - phase * 0.35);
            let pz = center[2] + angle.sin() * spread;
            let sz = (1.0 - phase) * 0.055 + 0.015;
            push_box(
                &mut self.glow_quads,
                [px - sz, py - sz, pz - sz],
                [px + sz, py + sz, pz + sz],
                [255, 224, 118, 255],
            );
        }
    }
}

fn item_color(id: &str) -> ([u8; 4], bool) {
    if id.contains("diamond") {
        ([74, 236, 226, 255], true)
    } else if id.contains("emerald") {
        ([48, 232, 112, 255], true)
    } else if id.contains("gold") || id.contains("torch") || id.contains("glow") {
        ([252, 206, 68, 255], true)
    } else if id.contains("iron") {
        ([216, 224, 234, 255], false)
    } else if id.contains("beef")
        || id.contains("pork")
        || id.contains("mutton")
        || id.contains("apple")
    {
        ([206, 72, 64, 255], false)
    } else if id.contains("bread") || id.contains("wheat") {
        ([222, 178, 84, 255], false)
    } else if id.contains("log")
        || id.contains("plank")
        || id.contains("stick")
        || id.contains("door")
        || id.contains("crafting")
        || id.contains("chest")
        || id.contains("wooden_")
    {
        ([178, 134, 78, 255], false)
    } else if id.contains("cobble")
        || id.contains("stone")
        || id.contains("diorite")
        || id.contains("granite")
        || id.contains("andesite")
        || id.contains("furnace")
    {
        ([150, 154, 158, 255], false)
    } else if id.contains("coal") || id.contains("charcoal") {
        ([46, 46, 52, 255], false)
    } else if id.contains("wool")
        || id.contains("bone")
        || id.contains("feather")
        || id.contains("string")
    {
        ([236, 234, 224, 255], false)
    } else if id.contains("leather") || id.contains("dirt") {
        ([146, 92, 54, 255], false)
    } else if id.contains("sapling")
        || id.contains("seed")
        || id.contains("leaf")
        || id.contains("rotten")
    {
        ([92, 156, 66, 255], false)
    } else {
        ([218, 198, 146, 255], false)
    }
}

fn push_quad(out: &mut Vec<Quad>, pts: [[f32; 3]; 4], color: [u8; 4]) -> Result<(), &'static str> {
    out.push(Quad::new(pts, color)?);
    Ok(())
}

fn push_box(out: &mut Vec<Quad>, min: [f32; 3], max: [f32; 3], color: [u8; 4]) {
    let [x, y, z] = min;
    let [a, b, c] = max;
    for pts in [
        [[x, y, z], [a, y, z], [a, b, z], [x, b, z]],
        [[a, y, c], [x, y, c], [x, b, c], [a, b, c]],
        [[x, y, c], [x, y, z], [x, b, z], [x, b, c]],
        [[a, y, z], [a, y, c], [a, b, c], [a, b, z]],
        [[x, b, z], [a, b, z], [a, b, c], [x, b, c]],
        [[x, y, c], [a, y, c], [a, y, z], [x, y, z]],
    ] {
        let _ = push_quad(out, pts, color);
    }
}

fn push_rotated_box(
    out: &mut Vec<Quad>,
    center: [f32; 3],
    half: [f32; 3],
    sin: f32,
    cos: f32,
    color: [u8; 4],
) {
    let [hx, hy, hz] = half;
    let rot = |lx: f32, ly: f32, lz: f32| -> [f32; 3] {
        [
            center[0] + cos * lx - sin * lz,
            center[1] + ly,
            center[2] + sin * lx + cos * lz,
        ]
    };
    let faces = [
        [
            rot(-hx, -hy, -hz),
            rot(hx, -hy, -hz),
            rot(hx, hy, -hz),
            rot(-hx, hy, -hz),
        ],
        [
            rot(hx, -hy, hz),
            rot(-hx, -hy, hz),
            rot(-hx, hy, hz),
            rot(hx, hy, hz),
        ],
        [
            rot(-hx, -hy, hz),
            rot(-hx, -hy, -hz),
            rot(-hx, hy, -hz),
            rot(-hx, hy, hz),
        ],
        [
            rot(hx, -hy, -hz),
            rot(hx, -hy, hz),
            rot(hx, hy, hz),
            rot(hx, hy, -hz),
        ],
        [
            rot(-hx, hy, -hz),
            rot(hx, hy, -hz),
            rot(hx, hy, hz),
            rot(-hx, hy, hz),
        ],
        [
            rot(-hx, -hy, hz),
            rot(hx, -hy, hz),
            rot(hx, -hy, -hz),
            rot(-hx, -hy, -hz),
        ],
    ];
    for pts in faces {
        let _ = push_quad(out, pts, color);
    }
}
