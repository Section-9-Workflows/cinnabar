//! Skin-coloured geometry for the native flat-colour renderer.
use anyhow::Result;
use assets::RuntimeActorCatalog;
use chunk_pipeline::WorldStream;
use poulygon::geometry::{DirectionalLight, Frame, Quad, Triangle};
use render_model::{ActorRigGeometry, RenderBoneTransform};
use std::{collections::HashMap, sync::Arc};

struct Patch {
    points: [[f32; 3]; 3],
    bone: usize,
    color: [u8; 4],
}

struct Model {
    geometry: u64,
    skin: u64,
    size: [u32; 2],
    patches: Vec<Patch>,
}

pub struct Players {
    mobs: super::mobs::Mobs,
    models: HashMap<u64, Model>,
    tris: Vec<Triangle>,
}

impl Players {
    pub fn new(actors: Arc<RuntimeActorCatalog>) -> Self {
        Self {
            mobs: super::mobs::Mobs::new(actors),
            models: HashMap::new(),
            tris: Vec::new(),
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
        self.models.retain(|id, _| authority.actor(*id).is_some());
        for actor in authority.present_remote_players() {
            let prepared = authority.actor_rig(actor.runtime_id).and_then(|rig| {
                let mesh = rig.skin_mesh?;
                let profile = authority.actor_player_profile(actor.runtime_id)?;
                let protocol::PlayerSkin::Standard(skin) = &profile.skin else {
                    return None;
                };
                Some((rig, mesh, skin, mesh.vertex_fingerprint()?))
            });
            let Some((rig, mesh, skin, fingerprint)) = prepared else {
                fallback(frame, actor, eye, view)?;
                continue;
            };
            if rig.visibility.hides_body() {
                continue;
            }
            let size = [skin.width, skin.height];
            let stale = self.models.get(&actor.runtime_id).is_none_or(|cached| {
                cached.geometry != fingerprint
                    || cached.skin != skin.rgba8.content_hash()
                    || cached.size != size
            });
            if stale {
                let patches = compile(mesh, skin);
                tracing::info!(
                    actor = actor.runtime_id,
                    patches = patches.len(),
                    bones = rig.current.len(),
                    width = skin.width,
                    height = skin.height,
                    "Native player skin prepared"
                );
                self.models.insert(
                    actor.runtime_id,
                    Model {
                        geometry: fingerprint,
                        skin: skin.rgba8.content_hash(),
                        size,
                        patches,
                    },
                );
            }
            let model = &self.models[&actor.runtime_id];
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
            let Some(position) = actor.interpolated_position(1.) else {
                continue;
            };
            let origin: [f32; 3] = std::array::from_fn(|i| position[i] - eye[i]);
            let (sin, cos) = rig.body_yaw.to_radians().sin_cos();
            self.tris.clear();
            for patch in &model.patches {
                let Some(Some(bone)) = bones.get(patch.bone) else {
                    continue;
                };
                if rig.render.iter().any(|layer| {
                    layer.runtime_skin && layer.hidden_bones.contains(&(patch.bone as u32))
                }) {
                    continue;
                }
                let points = patch.points.map(|point| {
                    let p: [f32; 3] = std::array::from_fn(|axis| {
                        (bone[axis][0] * point[0]
                            + bone[axis][1] * point[1]
                            + bone[axis][2] * point[2]
                            + bone[axis][3])
                            * rig.scale
                            * actor.render_scale()
                            * rig.axis_scale[axis]
                    });
                    [
                        origin[0] - cos * p[0] + sin * p[2],
                        origin[1] + p[1],
                        origin[2] - sin * p[0] - cos * p[2],
                    ]
                });
                if let Ok(tri) = Triangle::new(points, patch.color) {
                    self.tris.push(tri);
                }
            }
            // Capacity failure drops this avatar, rather than taking down the world renderer.
            if let Err(error) = frame.append_triangles(&self.tris, view, Some(lighting)) {
                tracing::debug!(actor = actor.runtime_id, %error, "Native player exceeds frame capacity");
            }
        }
        self.mobs.draw(frame, stream, eye, view, lighting)?;
        Ok(())
    }

    pub fn report(&self, _stream: &WorldStream) {
        self.mobs.report();
    }
}

fn compile(mesh: &ActorRigGeometry, skin: &render_api::StandardSkin) -> Vec<Patch> {
    let mut patches = Vec::new();
    if skin.width == 0
        || skin.height == 0
        || skin.width as usize * skin.height as usize * 4 != skin.rgba8.len()
    {
        return patches;
    }
    // shortcut: raster cells approximate textures until the native renderer has samplers.
    // Keep subdivision proportional to the model so custom skins cannot explode frame work.
    let budget = (16384 / (mesh.vertices.len() / 3).max(1)).max(1);
    let limit = (budget as f32).sqrt().floor().clamp(1., 16.) as usize;
    for triangle in mesh.vertices.chunks_exact(3) {
        if triangle
            .iter()
            .any(|v| v.bone_index != triangle[0].bone_index)
        {
            continue;
        }
        let extent = (0..2)
            .map(|axis| {
                let low = triangle
                    .iter()
                    .map(|v| v.uv[axis])
                    .fold(f32::INFINITY, f32::min);
                let high = triangle
                    .iter()
                    .map(|v| v.uv[axis])
                    .fold(f32::NEG_INFINITY, f32::max);
                (high - low) * [skin.width, skin.height][axis] as f32
            })
            .fold(1_f32, f32::max);
        let n = (extent.ceil() as usize).clamp(1, limit);
        let sample = |i: usize, j: usize| [i as f32 / n as f32, j as f32 / n as f32];
        let mut emit = |weights: [[f32; 2]; 3]| {
            let interpolate = |w: [f32; 2], values: [f32; 3]| {
                values[0] * (1. - w[0] - w[1]) + values[1] * w[0] + values[2] * w[1]
            };
            let center = [
                (weights[0][0] + weights[1][0] + weights[2][0]) / 3.,
                (weights[0][1] + weights[1][1] + weights[2][1]) / 3.,
            ];
            let uv: [f32; 2] = std::array::from_fn(|a| {
                interpolate(
                    center,
                    [triangle[0].uv[a], triangle[1].uv[a], triangle[2].uv[a]],
                )
            });
            if uv.iter().any(|v| !v.is_finite()) {
                return;
            }
            let x = (uv[0].clamp(0., 1.) * skin.width as f32) as usize;
            let y = (uv[1].clamp(0., 1.) * skin.height as f32) as usize;
            let offset = (y.min(skin.height as usize - 1) * skin.width as usize
                + x.min(skin.width as usize - 1))
                * 4;
            let rgba = &skin.rgba8[offset..offset + 4];
            if rgba[3] < 128 {
                return;
            }
            let points = weights.map(|w| {
                std::array::from_fn(|a| {
                    interpolate(
                        w,
                        [
                            triangle[0].position[a],
                            triangle[1].position[a],
                            triangle[2].position[a],
                        ],
                    )
                })
            });
            patches.push(Patch {
                points,
                bone: triangle[0].bone_index as usize,
                color: [rgba[0], rgba[1], rgba[2], 255],
            });
        };
        for i in 0..n {
            for j in 0..n - i {
                emit([sample(i, j), sample(i + 1, j), sample(i, j + 1)]);
                if i + j + 1 < n {
                    emit([sample(i + 1, j), sample(i + 1, j + 1), sample(i, j + 1)]);
                }
            }
        }
    }
    patches
}

fn fallback(
    frame: &mut Frame,
    actor: &client_world::ActorSnapshot,
    eye: [f32; 3],
    view: [[f32; 4]; 4],
) -> Result<()> {
    let Some((min, max)) = actor.bounding_box() else {
        return Ok(());
    };
    let height = max[1] - min[1];
    let center = [(min[0] + max[0]) * 0.5, min[1], (min[2] + max[2]) * 0.5];
    let (sin, cos) = actor.body_yaw.to_radians().sin_cos();
    let mut quads = Vec::new();
    for (min, max, color) in [
        (
            [-0.25, 0.75, -0.125],
            [0.25, 1.5, 0.125],
            [60, 150, 170, 255],
        ),
        ([-0.25, 1.5, -0.25], [0.25, 2., 0.25], [200, 160, 120, 255]),
        (
            [-0.5, 0.75, -0.125],
            [-0.25, 1.5, 0.125],
            [200, 160, 120, 255],
        ),
        (
            [0.25, 0.75, -0.125],
            [0.5, 1.5, 0.125],
            [200, 160, 120, 255],
        ),
        ([-0.25, 0., -0.125], [0., 0.75, 0.125], [55, 65, 105, 255]),
        ([0., 0., -0.125], [0.25, 0.75, 0.125], [55, 65, 105, 255]),
    ] {
        let [x, y, z] = min;
        let [a, b, c] = max;
        for points in [
            [[x, y, z], [a, y, z], [a, b, z], [x, b, z]],
            [[a, y, c], [x, y, c], [x, b, c], [a, b, c]],
            [[x, y, c], [x, y, z], [x, b, z], [x, b, c]],
            [[a, y, z], [a, y, c], [a, b, c], [a, b, z]],
            [[x, b, z], [a, b, z], [a, b, c], [x, b, c]],
            [[x, y, c], [a, y, c], [a, y, z], [x, y, z]],
        ] {
            let points = points.map(|p| {
                [
                    center[0] - eye[0] + (cos * p[0] - sin * p[2]) * height / 2.,
                    center[1] - eye[1] + p[1] * height / 2.,
                    center[2] - eye[2] + (sin * p[0] + cos * p[2]) * height / 2.,
                ]
            });
            quads.push(Quad::new(points, color).map_err(anyhow::Error::msg)?);
        }
    }
    let _ = frame.append(&quads, view);
    Ok(())
}
