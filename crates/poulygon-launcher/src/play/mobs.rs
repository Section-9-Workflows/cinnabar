//! Native mob geometry uses the same prepared poses as the desktop renderer.
use anyhow::Result;
use chunk_pipeline::WorldStream;
use poulygon::geometry::{Frame, Quad};
use render_model::{ActorRigGeometry, RenderBoneTransform};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct Mobs {
    geometry: HashMap<(u32, Option<u32>), Option<ActorRigGeometry>>,
    seen: HashSet<u64>,
    quads: Vec<Quad>,
    drawn: usize,
    fallback: usize,
}

impl Mobs {
    pub fn draw(
        &mut self,
        frame: &mut Frame,
        stream: &WorldStream,
        eye: [f32; 3],
        view: [[f32; 4]; 4],
        light: f32,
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
            let mesh = rig.zip(catalog.as_ref()).and_then(|(rig, catalog)| {
                let geometry = rig.render.first().and_then(|layer| layer.geometry);
                self.geometry
                    .entry((rig.rig.0, geometry))
                    .or_insert_with(|| match geometry {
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
                    })
                    .as_ref()
            });
            self.quads.clear();
            if let Some((rig, mesh)) = rig.zip(mesh) {
                let Some(position) = actor.interpolated_position(1.) else {
                    continue;
                };
                let layer = rig.render.first();
                let pose = layer
                    .filter(|l| !l.pose.is_empty())
                    .map_or(rig.current, |l| l.pose.as_ref());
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
                let (sin, cos) = rig.body_yaw.to_radians().sin_cos();
                for tri in mesh.vertices.chunks_exact(3) {
                    let bone = tri[0].bone_index as usize;
                    if layer.is_some_and(|l| l.hidden_bones.contains(&(bone as u32))) {
                        continue;
                    }
                    let Some(Some(transform)) = bones.get(bone) else {
                        continue;
                    };
                    let points: [[f32; 3]; 3] = std::array::from_fn(|vertex| {
                        let v = &tri[vertex];
                        let p: [f32; 3] = std::array::from_fn(|i| {
                            (transform[i][0] * v.position[0]
                                + transform[i][1] * v.position[1]
                                + transform[i][2] * v.position[2]
                                + transform[i][3])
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
                    let part = rig.bone_names.get(bone).map_or("", |n| n.as_ref());
                    let mut color = color(identifier, part);
                    for c in &mut color[..3] {
                        *c = (f32::from(*c) * (0.35 + 0.65 * light)) as u8;
                    }
                    if let Ok(quad) = Quad::new([points[0], points[1], points[2], points[2]], color)
                    {
                        self.quads.push(quad);
                    }
                }
            }
            if self.quads.is_empty() {
                // Unknown pack appearances retain a visible silhouette until their materials are supported.
                if let Some((min, max)) = actor.bounding_box() {
                    box_faces(&mut self.quads, min, max, eye, color(identifier, ""))?;
                    self.fallback += 1;
                }
            }
            if self.seen.insert(actor.runtime_id) {
                tracing::info!(actor=actor.runtime_id, kind=%identifier, quads=self.quads.len(),
                    rig=rig.map(|r|r.rig.0), "Native mob visible");
            }
            if !self.quads.is_empty() {
                match frame.append(&self.quads, view) {
                    Ok(()) => self.drawn += 1,
                    Err(error) => {
                        tracing::warn!(actor=actor.runtime_id, %error, "Native mob exceeds frame capacity")
                    }
                }
            }
        }
        Ok(())
    }

    pub fn report(&self) {
        eprintln!("Mobs: drawn={} fallback={}", self.drawn, self.fallback);
    }
}

fn color(id: &str, part: &str) -> [u8; 4] {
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
