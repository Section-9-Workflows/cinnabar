//! Native mob geometry uses prepared Bedrock poses and real entity textures on Poulygon polygons.
use anyhow::Result;
use assets::{ActorTexture, RuntimeActorCatalog};
use chunk_pipeline::WorldStream;
use poulygon::geometry::{DirectionalLight, Frame, Quad, Triangle};
use render_model::{ActorRigGeometry, ActorRigVertex, RenderBoneTransform};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

struct QuadPatch {
    points: [[f32; 3]; 4],
    bone: usize,
    color: [u8; 4],
}

struct TriPatch {
    points: [[f32; 3]; 3],
    bone: usize,
    color: [u8; 4],
}

#[derive(Default)]
struct CompiledLayer {
    quads: Vec<QuadPatch>,
    tris: Vec<TriPatch>,
}

type LayerKey = (u32, Option<u32>, u32, [u32; 4]);

pub struct Mobs {
    actors: Arc<RuntimeActorCatalog>,
    geometry: HashMap<(u32, Option<u32>), Option<ActorRigGeometry>>,
    compiled: HashMap<LayerKey, CompiledLayer>,
    seen: HashSet<u64>,
    quads: Vec<Quad>,
    tris: Vec<Triangle>,
    drawn: usize,
    fallback: usize,
}

impl Mobs {
    pub fn new(actors: Arc<RuntimeActorCatalog>) -> Self {
        Self {
            actors,
            geometry: HashMap::new(),
            compiled: HashMap::new(),
            seen: HashSet::new(),
            quads: Vec::new(),
            tris: Vec::new(),
            drawn: 0,
            fallback: 0,
        }
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        stream: &WorldStream,
        eye: [f32; 3],
        view: [[f32; 4]; 4],
        lighting: DirectionalLight,
    ) -> Result<()> {
        let authority = stream.authority();
        let catalog = authority.actor_animation_catalog();
        self.drawn = 0;
        self.fallback = 0;
        self.seen.retain(|id| authority.actor(*id).is_some());
        for actor in authority.remote_actors() {
            let protocol::ActorKind::Entity { identifier } = &actor.kind else {
                continue;
            };
            let fact = assets::facts::entity::EntityFacts::pinned().get(identifier);
            use assets::facts::entity::NativeEntityClass as Class;
            if actor.is_invisible()
                || actor.life().dead
                || fact.projectile
                || !matches!(
                    fact.native_class,
                    Class::Ordinary
                        | Class::Unresolved
                        | Class::Horse
                        | Class::Creeper
                        | Class::Wolf
                        | Class::Sheep
                        | Class::Tropicalfish
                        | Class::Shulker
                        | Class::EnderDragon
                )
            {
                continue;
            }
            let rig = authority.actor_rig(actor.runtime_id);
            if rig.is_some_and(|r| r.pose_evaluated && r.visibility.hides_body()) {
                continue;
            }
            let Some(position) = actor.interpolated_position(1.) else {
                continue;
            };
            let dist_sq = (position[0] - eye[0]).powi(2)
                + (position[1] - eye[1]).powi(2)
                + (position[2] - eye[2]).powi(2);
            let detailed = dist_sq <= 36.0 * 36.0;
            let mut total_quads = 0usize;
            if let Some((rig, catalog)) = rig.zip(catalog.as_ref()) {
                let (sin, cos) = rig.body_yaw.to_radians().sin_cos();
                let mut drew_any_layer = false;
                for layer in rig.render.iter() {
                    if layer.texture_slot != 0 {
                        continue;
                    }
                    let geom_key = (rig.rig.0, layer.geometry);
                    let mesh_opt =
                        self.geometry
                            .entry(geom_key)
                            .or_insert_with(|| match layer.geometry {
                                Some(index) => render_model::geometry_from_geometry_index(
                                    catalog.assets(),
                                    index as usize,
                                    render_model::EntityRigId(rig.rig.0),
                                )
                                .ok(),
                                None => render_model::geometry_from_runtime_assets(
                                    catalog.assets(),
                                    rig.rig.0 as usize,
                                )
                                .ok(),
                            });
                    let Some(mesh) = mesh_opt.as_ref() else {
                        continue;
                    };
                    let texture = if detailed && !layer.pack {
                        self.actors
                            .texture_of_source(layer.source)
                            .and_then(|idx| self.actors.textures().get(idx as usize))
                    } else {
                        None
                    };
                    let pose = if !layer.pose.is_empty() {
                        layer.pose.as_ref()
                    } else {
                        rig.current
                    };
                    let bones: Vec<_> = pose
                        .iter()
                        .zip(mesh.bone_pivots.iter())
                        .map(|(bone, pivot)| {
                            RenderBoneTransform::from_model_space_scaled(
                                bone.rotation,
                                bone.translation_scale,
                                bone.axis_scale,
                            )
                            .and_then(|bone| render_model::affine_matrix(bone, *pivot))
                        })
                        .collect();
                    let (scale, axis_scale) = match layer.sampled_scale {
                        Some([u, sx, sy, sz]) => (u * actor.render_scale(), [sx, sy, sz]),
                        None => (rig.scale * actor.render_scale(), rig.axis_scale),
                    };
                    let transform_point = |bone: &[[f32; 4]; 3], point: [f32; 3]| -> [f32; 3] {
                        let p: [f32; 3] = std::array::from_fn(|i| {
                            (bone[i][0] * point[0]
                                + bone[i][1] * point[1]
                                + bone[i][2] * point[2]
                                + bone[i][3])
                                * scale
                                * axis_scale[i]
                        });
                        [
                            position[0] - eye[0] - cos * p[0] + sin * p[2],
                            position[1] - eye[1] + p[1],
                            position[2] - eye[2] - sin * p[0] - cos * p[2],
                        ]
                    };
                    self.quads.clear();
                    self.tris.clear();
                    if let Some(texture) = texture {
                        let key: LayerKey = (
                            rig.rig.0,
                            layer.geometry,
                            layer.source,
                            layer.uv_anim.map(f32::to_bits),
                        );
                        let compiled = self
                            .compiled
                            .entry(key)
                            .or_insert_with(|| compile_textured_mesh(mesh, texture, layer.uv_anim));
                        for patch in &compiled.quads {
                            if layer.hidden_bones.contains(&(patch.bone as u32)) {
                                continue;
                            }
                            let Some(Some(bone)) = bones.get(patch.bone) else {
                                continue;
                            };
                            let color = apply_tint_overlay(
                                patch.color,
                                layer.color,
                                layer.overlay,
                                layer.light_color_multiplier,
                            );
                            let pts = patch.points.map(|p| transform_point(bone, p));
                            if let Ok(quad) = Quad::new(pts, color) {
                                self.quads.push(quad);
                            }
                        }
                        for patch in &compiled.tris {
                            if layer.hidden_bones.contains(&(patch.bone as u32)) {
                                continue;
                            }
                            let Some(Some(bone)) = bones.get(patch.bone) else {
                                continue;
                            };
                            let color = apply_tint_overlay(
                                patch.color,
                                layer.color,
                                layer.overlay,
                                layer.light_color_multiplier,
                            );
                            let pts = patch.points.map(|p| transform_point(bone, p));
                            if let Ok(tri) = Triangle::new(pts, color) {
                                self.tris.push(tri);
                            }
                        }
                    } else {
                        for tri in mesh.vertices.chunks_exact(3) {
                            let bone_idx = tri[0].bone_index as usize;
                            if layer.hidden_bones.contains(&(bone_idx as u32)) {
                                continue;
                            }
                            let Some(Some(bone)) = bones.get(bone_idx) else {
                                continue;
                            };
                            let part = rig.bone_names.get(bone_idx).map_or("", |n| n.as_ref());
                            let base = apply_tint_overlay(
                                fallback_color(identifier, part),
                                layer.color,
                                layer.overlay,
                                layer.light_color_multiplier,
                            );
                            let pts = [
                                transform_point(bone, tri[0].position),
                                transform_point(bone, tri[1].position),
                                transform_point(bone, tri[2].position),
                            ];
                            if let Ok(t) = Triangle::new(pts, base) {
                                self.tris.push(t);
                            }
                        }
                    }
                    let count = self.quads.len() + self.tris.len();
                    if count > 0 {
                        drew_any_layer = true;
                        total_quads += count;
                        let quad_res = if layer.ignore_lighting {
                            frame.append(&self.quads, view)
                        } else {
                            frame.append_lit(&self.quads, view, lighting)
                        };
                        if let Err(error) = quad_res {
                            tracing::debug!(actor = actor.runtime_id, %error, "Native mob quads exceed frame capacity");
                        }
                        if !self.tris.is_empty() {
                            let tri_light = (!layer.ignore_lighting).then_some(lighting);
                            if let Err(error) = frame.append_triangles(&self.tris, view, tri_light)
                            {
                                tracing::debug!(actor = actor.runtime_id, %error, "Native mob tris exceed frame capacity");
                            }
                        }
                    }
                }
                if !drew_any_layer {
                    // Render default rig geometry if render controllers produced no layers yet.
                    let geom_key = (rig.rig.0, None);
                    let mesh_opt = self.geometry.entry(geom_key).or_insert_with(|| {
                        render_model::geometry_from_runtime_assets(
                            catalog.assets(),
                            rig.rig.0 as usize,
                        )
                        .ok()
                    });
                    if let Some(mesh) = mesh_opt.as_ref() {
                        let bones: Vec<_> = rig
                            .current
                            .iter()
                            .zip(mesh.bone_pivots.iter())
                            .map(|(bone, pivot)| {
                                RenderBoneTransform::from_model_space_scaled(
                                    bone.rotation,
                                    bone.translation_scale,
                                    bone.axis_scale,
                                )
                                .and_then(|bone| render_model::affine_matrix(bone, *pivot))
                            })
                            .collect();
                        self.quads.clear();
                        self.tris.clear();
                        let default_tex = self
                            .actors
                            .binding(rig.rig.0)
                            .and_then(|b| self.actors.textures().get(b.texture as usize));
                        if let Some(texture) = default_tex {
                            let uv_anim = [0.0, 0.0, 1.0, 1.0];
                            let key: LayerKey =
                                (rig.rig.0, None, texture.source, uv_anim.map(f32::to_bits));
                            let compiled = self
                                .compiled
                                .entry(key)
                                .or_insert_with(|| compile_textured_mesh(mesh, texture, uv_anim));
                            for patch in &compiled.quads {
                                let Some(Some(bone)) = bones.get(patch.bone) else {
                                    continue;
                                };
                                let pts = patch.points.map(|point| {
                                    let p: [f32; 3] = std::array::from_fn(|i| {
                                        (bone[i][0] * point[0]
                                            + bone[i][1] * point[1]
                                            + bone[i][2] * point[2]
                                            + bone[i][3])
                                            * rig.scale
                                            * actor.render_scale()
                                            * rig.axis_scale[i]
                                    });
                                    [
                                        position[0] - eye[0] - cos * p[0] + sin * p[2],
                                        position[1] - eye[1] + p[1],
                                        position[2] - eye[2] - sin * p[0] - cos * p[2],
                                    ]
                                });
                                if let Ok(quad) = Quad::new(pts, patch.color) {
                                    self.quads.push(quad);
                                }
                            }
                            total_quads += self.quads.len();
                            let _ = frame.append_lit(&self.quads, view, lighting);
                        }
                    }
                }
            }
            if total_quads == 0 {
                // Unknown pack appearances retain a visible lit silhouette until supported.
                self.quads.clear();
                if let Some((min, max)) = actor.bounding_box() {
                    box_faces(
                        &mut self.quads,
                        min,
                        max,
                        eye,
                        fallback_color(identifier, ""),
                    )?;
                    self.fallback += 1;
                    total_quads = self.quads.len();
                    let _ = frame.append_lit(&self.quads, view, lighting);
                }
            }
            if total_quads > 0 {
                self.drawn += 1;
            }
            if self.seen.insert(actor.runtime_id) {
                tracing::info!(
                    actor = actor.runtime_id,
                    kind = %identifier,
                    patches = total_quads,
                    rig = rig.map(|r| r.rig.0),
                    "Native mob visible"
                );
            }
        }
        Ok(())
    }

    pub fn report(&self) {
        eprintln!("Mobs: drawn={} fallback={}", self.drawn, self.fallback);
    }
}

fn apply_tint_overlay(
    base: [u8; 4],
    tint: [f32; 4],
    overlay: [f32; 4],
    light_mult: f32,
) -> [u8; 4] {
    let mult = if light_mult.is_finite() && light_mult > 0.0 {
        light_mult
    } else {
        1.0
    };
    let alpha = if overlay[3].is_finite() {
        overlay[3].clamp(0.0, 1.0)
    } else {
        0.0
    };
    let mut out = [0u8; 4];
    for i in 0..3 {
        let t = if tint[i].is_finite() {
            tint[i].clamp(0.0, 2.0)
        } else {
            1.0
        };
        let o = if overlay[i].is_finite() {
            overlay[i].clamp(0.0, 1.0)
        } else {
            0.0
        };
        let c = (f32::from(base[i]) / 255.0) * t * mult;
        let blended = c * (1.0 - alpha) + o * alpha;
        out[i] = (blended.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    out[3] = 255;
    out
}

fn same_pos(a: [f32; 3], b: [f32; 3]) -> bool {
    (a[0] - b[0]).abs() < 1e-5 && (a[1] - b[1]).abs() < 1e-5 && (a[2] - b[2]).abs() < 1e-5
}

fn extract_quad_corners(v: &[ActorRigVertex]) -> Option<[&ActorRigVertex; 4]> {
    let bone = v[0].bone_index;
    if v.iter().any(|vert| vert.bone_index != bone) {
        return None;
    }
    // Non-mirrored cube order: [0, 3, 2, 0, 2, 1] -> perimeter [v0, v1, v2, v5]
    if same_pos(v[0].position, v[3].position) && same_pos(v[2].position, v[4].position) {
        return Some([&v[0], &v[1], &v[2], &v[5]]);
    }
    // Mirrored cube order: [0, 2, 3, 0, 1, 2] -> perimeter [v0, v4, v1, v2]
    if same_pos(v[0].position, v[3].position) && same_pos(v[1].position, v[5].position) {
        return Some([&v[0], &v[4], &v[1], &v[2]]);
    }
    None
}

fn sample_texel(texture: &ActorTexture, uv: [f32; 2], uv_anim: [f32; 4]) -> Option<[u8; 3]> {
    let w = usize::from(texture.width);
    let h = usize::from(texture.height);
    if w == 0 || h == 0 || w * h * 4 != texture.rgba8.len() {
        return None;
    }
    let u = uv_anim[0] + uv[0] * uv_anim[2];
    let v = uv_anim[1] + uv[1] * uv_anim[3];
    if !u.is_finite() || !v.is_finite() {
        return None;
    }
    let wrap = uv_anim[0] != 0.0 || uv_anim[1] != 0.0 || uv_anim[2] != 1.0 || uv_anim[3] != 1.0;
    let u = if wrap {
        u.rem_euclid(1.0)
    } else {
        u.clamp(0.0, 1.0)
    };
    let v = if wrap {
        v.rem_euclid(1.0)
    } else {
        v.clamp(0.0, 1.0)
    };
    let x = ((u * w as f32).floor() as usize).min(w - 1);
    let y = ((v * h as f32).floor() as usize).min(h - 1);
    let offset = (y * w + x) * 4;
    let rgba = &texture.rgba8[offset..offset + 4];
    (rgba[3] >= 128).then_some([rgba[0], rgba[1], rgba[2]])
}

fn bilerp3(c: [[f32; 3]; 4], s: f32, t: f32) -> [f32; 3] {
    let w0 = (1.0 - s) * (1.0 - t);
    let w1 = s * (1.0 - t);
    let w2 = s * t;
    let w3 = (1.0 - s) * t;
    std::array::from_fn(|a| w0 * c[0][a] + w1 * c[1][a] + w2 * c[2][a] + w3 * c[3][a])
}

fn bilerp2(c: [[f32; 2]; 4], s: f32, t: f32) -> [f32; 2] {
    let w0 = (1.0 - s) * (1.0 - t);
    let w1 = s * (1.0 - t);
    let w2 = s * t;
    let w3 = (1.0 - s) * t;
    std::array::from_fn(|a| w0 * c[0][a] + w1 * c[1][a] + w2 * c[2][a] + w3 * c[3][a])
}

/// Projects a Bedrock entity texture onto its 3D rig faces with greedy 2D texel-rect merging.
fn compile_textured_mesh(
    mesh: &ActorRigGeometry,
    texture: &ActorTexture,
    uv_anim: [f32; 4],
) -> CompiledLayer {
    let mut out = CompiledLayer::default();
    let tex_w = f32::from(texture.width);
    let tex_h = f32::from(texture.height);
    if tex_w <= 0.0 || tex_h <= 0.0 {
        return out;
    }
    let scale_u = uv_anim[2].abs().max(1e-4);
    let scale_v = uv_anim[3].abs().max(1e-4);
    let verts = &mesh.vertices;
    let mut i = 0;
    while i + 3 <= verts.len() {
        if i + 6 <= verts.len() {
            if let Some(c) = extract_quad_corners(&verts[i..i + 6]) {
                let bone = c[0].bone_index as usize;
                let pos = [c[0].position, c[1].position, c[2].position, c[3].position];
                let uvs = [c[0].uv, c[1].uv, c[2].uv, c[3].uv];
                let span_s = ((uvs[1][0] - uvs[0][0]) * scale_u * tex_w)
                    .abs()
                    .max(((uvs[1][1] - uvs[0][1]) * scale_v * tex_h).abs());
                let span_t = ((uvs[3][0] - uvs[0][0]) * scale_u * tex_w)
                    .abs()
                    .max(((uvs[3][1] - uvs[0][1]) * scale_v * tex_h).abs());
                let nx = (span_s.round() as usize).clamp(1, 24);
                let ny = (span_t.round() as usize).clamp(1, 24);
                let mut grid = vec![None; nx * ny];
                for t in 0..ny {
                    let tf = (t as f32 + 0.5) / ny as f32;
                    for s in 0..nx {
                        let sf = (s as f32 + 0.5) / nx as f32;
                        let uv = bilerp2(uvs, sf, tf);
                        grid[t * nx + s] = sample_texel(texture, uv, uv_anim);
                    }
                }
                let mut used = vec![false; nx * ny];
                for t0 in 0..ny {
                    for s0 in 0..nx {
                        let idx = t0 * nx + s0;
                        if used[idx] {
                            continue;
                        }
                        let Some(rgb) = grid[idx] else {
                            continue;
                        };
                        let mut w = 1;
                        while s0 + w < nx
                            && !used[t0 * nx + s0 + w]
                            && grid[t0 * nx + s0 + w] == Some(rgb)
                        {
                            w += 1;
                        }
                        let mut h = 1;
                        'grow_h: while t0 + h < ny {
                            for ds in 0..w {
                                let cell = (t0 + h) * nx + s0 + ds;
                                if used[cell] || grid[cell] != Some(rgb) {
                                    break 'grow_h;
                                }
                            }
                            h += 1;
                        }
                        for dt in 0..h {
                            for ds in 0..w {
                                used[(t0 + dt) * nx + s0 + ds] = true;
                            }
                        }
                        let u0 = s0 as f32 / nx as f32;
                        let u1 = (s0 + w) as f32 / nx as f32;
                        let v0 = t0 as f32 / ny as f32;
                        let v1 = (t0 + h) as f32 / ny as f32;
                        out.quads.push(QuadPatch {
                            points: [
                                bilerp3(pos, u0, v0),
                                bilerp3(pos, u1, v0),
                                bilerp3(pos, u1, v1),
                                bilerp3(pos, u0, v1),
                            ],
                            bone,
                            color: [rgb[0], rgb[1], rgb[2], 255],
                        });
                    }
                }
                i += 6;
                continue;
            }
        }
        // Arbitrary non-quad triangle fallback.
        let tri = &verts[i..i + 3];
        if tri.iter().all(|v| v.bone_index == tri[0].bone_index) {
            let uv = [
                (tri[0].uv[0] + tri[1].uv[0] + tri[2].uv[0]) / 3.0,
                (tri[0].uv[1] + tri[1].uv[1] + tri[2].uv[1]) / 3.0,
            ];
            if let Some(rgb) = sample_texel(texture, uv, uv_anim) {
                out.tris.push(TriPatch {
                    points: [tri[0].position, tri[1].position, tri[2].position],
                    bone: tri[0].bone_index as usize,
                    color: [rgb[0], rgb[1], rgb[2], 255],
                });
            }
        }
        i += 3;
    }
    out
}

fn fallback_color(id: &str, part: &str) -> [u8; 4] {
    let rgb = if id.contains("zombie") || id.ends_with(":husk") || id.ends_with(":drowned") {
        if part.contains("body") {
            [45, 145, 151]
        } else if part.contains("leg") {
            [70, 62, 125]
        } else {
            [92, 145, 66]
        }
    } else if id.contains("skeleton") || id.ends_with(":stray") || id.ends_with(":bogged") {
        [205, 201, 182]
    } else if id.ends_with(":creeper") {
        [88, 167, 57]
    } else if id.contains("spider") {
        [69, 45, 39]
    } else if id.contains("enderman") {
        [47, 32, 57]
    } else if id.contains("villager") {
        if part.contains("head") {
            [174, 132, 96]
        } else {
            [123, 83, 51]
        }
    } else if id.contains("pig") {
        [218, 151, 155]
    } else if id.contains("sheep") || id.contains("chicken") {
        [227, 221, 200]
    } else if id.contains("wolf") {
        [169, 164, 154]
    } else {
        [141, 111, 77]
    };
    [rgb[0], rgb[1], rgb[2], 255]
}

fn box_faces(
    out: &mut Vec<Quad>,
    min: [f32; 3],
    max: [f32; 3],
    eye: [f32; 3],
    color: [u8; 4],
) -> Result<()> {
    let [x, y, z] = std::array::from_fn(|i| min[i] - eye[i]);
    let [a, b, c] = std::array::from_fn(|i| max[i] - eye[i]);
    for p in [
        [[x, y, z], [a, y, z], [a, b, z], [x, b, z]],
        [[a, y, c], [x, y, c], [x, b, c], [a, b, c]],
        [[x, y, c], [x, y, z], [x, b, z], [x, b, c]],
        [[a, y, z], [a, y, c], [a, b, c], [a, b, z]],
        [[x, b, z], [a, b, z], [a, b, c], [x, b, c]],
        [[x, y, c], [a, y, c], [a, y, z], [x, y, z]],
    ] {
        out.push(Quad::new(p, color).map_err(anyhow::Error::msg)?);
    }
    Ok(())
}
