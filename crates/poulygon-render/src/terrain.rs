use meshing::{ChunkMesh, Face};
use poulygon::geometry::{Frame, Quad};

use crate::{Error, Palette};

/// Geometry the first opaque-cube adapter cannot yet represent.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnsupportedGeometry {
    pub material_faces: usize,
    pub model_references: usize,
    pub liquid_faces: usize,
    pub terrain_markers: usize,
}

impl UnsupportedGeometry {
    pub fn is_empty(self) -> bool {
        self.material_faces == 0
            && self.model_references == 0
            && self.liquid_faces == 0
            && self.terrain_markers == 0
    }
}

/// Retained CPU geometry for one sub-chunk, in sub-chunk-local coordinates.
/// Merged faces stay merged. Detailed faces use four patches per merged face.
pub struct TerrainMesh {
    quads: Vec<Quad>,
    unsupported: UnsupportedGeometry,
    cube_ranges: Vec<(std::ops::Range<usize>, Face, [f32; 3], bool)>,
}

impl TerrainMesh {
    /// Converts existing mesh publications, without decoding or changing world state.
    pub fn from_mesh(
        source: &ChunkMesh,
        palette: &Palette,
        patterned: bool,
        stream: &chunk_pipeline::WorldStream,
        key: world::SubChunkKey,
    ) -> Result<Self, Error> {
        if source.cube_quads().len() != source.cube_lighting().len() {
            return Err(Error::LightingLength);
        }
        let surfaces = crate::surfaces::Surfaces {
            palette,
            stream,
            key,
        };
        let mut result = Self {
            quads: Vec::with_capacity(source.cube_quads().len()),
            cube_ranges: Vec::with_capacity(source.cube_quads().len()),
            unsupported: UnsupportedGeometry {
                model_references: 0,
                liquid_faces: 0,
                terrain_markers: 0,
                ..UnsupportedGeometry::default()
            },
        };
        for (quad, light) in source.cube_quads().iter().zip(source.cube_lighting()) {
            let start = result.quads.len();
            let material = palette
                .materials
                .get(quad.material_id() as usize)
                .ok_or(Error::MissingMaterial(quad.material_id()))?;
            let scales = match quad.face() {
                Face::NegativeX | Face::PositiveX => {
                    [1.0, f32::from(quad.height()), f32::from(quad.width())]
                }
                Face::NegativeY | Face::PositiveY => {
                    [f32::from(quad.width()), 1.0, f32::from(quad.height())]
                }
                Face::NegativeZ | Face::PositiveZ => {
                    [f32::from(quad.width()), f32::from(quad.height()), 1.0]
                }
            };
            let origin = quad.origin().map(f32::from);
            let points = meshing::lighting::cube_face_positions(quad.face()).map(|p| {
                std::array::from_fn(|axis| origin[axis] + f32::from(p[axis]) * scales[axis] / 256.0)
            });
            // shortcut: approximate the light curve until we connect live time-of-day lighting.
            let shades = light.samples().map(|s| {
                let level = f32::from((s & 15).max((s >> 4) & 15)) / 15.0;
                (0.08 + 0.92 * level) * (1.0 - 0.15 * f32::from((s >> 8) & 7).min(4.0))
            });
            if !patterned
                || material
                    .patches
                    .iter()
                    .all(|color| *color == material.average)
            {
                surfaces.append(
                    &mut result.quads,
                    points,
                    quad.material_id(),
                    shades.iter().sum::<f32>() * 0.25,
                )?;
                result.cube_ranges.push((
                    start..result.quads.len(),
                    quad.face(),
                    points[0],
                    palette.assets.material(quad.material_id()).flags
                        & assets::MATERIAL_FLAG_TWO_SIDED
                        != 0,
                ));
                continue;
            }
            for (cell, [u, v]) in [[0.0, 0.0], [0.5, 0.0], [0.5, 0.5], [0.0, 0.5]]
                .into_iter()
                .enumerate()
            {
                let uv = [[u, v], [u + 0.5, v], [u + 0.5, v + 0.5], [u, v + 0.5]];
                let patch = uv.map(|[x, y]| {
                    std::array::from_fn(|axis| interpolate(points.map(|p| p[axis]), x, y))
                });
                surfaces.append_color(
                    &mut result.quads,
                    patch,
                    quad.material_id(),
                    material.patches[cell],
                    interpolate(shades, u + 0.25, v + 0.25),
                )?;
            }
            result.cube_ranges.push((
                start..result.quads.len(),
                quad.face(),
                points[0],
                palette.assets.material(quad.material_id()).flags & assets::MATERIAL_FLAG_TWO_SIDED
                    != 0,
            ));
        }
        result.unsupported.model_references =
            super::models::append(source, &surfaces, &mut result.quads)?;
        super::liquids::append(source, &surfaces, &mut result.quads)?;
        Ok(result)
    }

    pub fn unsupported(&self) -> UnsupportedGeometry {
        self.unsupported
    }

    /// Returns the triangle count before view rejection.
    pub fn triangle_count(&self) -> usize {
        self.quads.len() * 2
    }

    pub fn storage_bytes(&self) -> usize {
        self.quads.capacity() * std::mem::size_of::<Quad>()
            + self.cube_ranges.capacity()
                * std::mem::size_of::<(std::ops::Range<usize>, Face, [f32; 3], bool)>()
    }

    /// The caller supplies the sub-chunk origin in its local-to-clip matrix.
    /// Refuses meshes with unsupported surfaces.
    pub fn append(
        &self,
        frame: &mut Frame,
        matrix: [[f32; 4]; 4],
        camera: [f32; 3],
    ) -> Result<(), Error> {
        if !self.unsupported.is_empty() {
            return Err(Error::Geometry(
                "terrain includes unsupported material, model, liquid, or marker geometry",
            ));
        }
        let mut models_start = 0;
        for (range, face, point, two_sided) in &self.cube_ranges {
            models_start = range.end;
            let visible = match face {
                Face::NegativeX => camera[0] <= point[0],
                Face::PositiveX => camera[0] >= point[0],
                Face::NegativeY => camera[1] <= point[1],
                Face::PositiveY => camera[1] >= point[1],
                Face::NegativeZ => camera[2] <= point[2],
                Face::PositiveZ => camera[2] >= point[2],
            };
            if visible || *two_sided {
                frame
                    .append(&self.quads[range.clone()], matrix)
                    .map_err(Error::Geometry)?;
            }
        }
        frame
            .append(&self.quads[models_start..], matrix)
            .map_err(Error::Geometry)
    }
}

fn interpolate(values: [f32; 4], u: f32, v: f32) -> f32 {
    (values[0] * (1.0 - u) + values[1] * u) * (1.0 - v)
        + (values[3] * (1.0 - u) + values[2] * u) * v
}

pub(crate) fn shade(color: [u8; 4], light: f32) -> [u8; 4] {
    [0, 1, 2, 3].map(|c| {
        if c == 3 {
            255
        } else {
            (f32::from(color[c]) * light).round() as u8
        }
    })
}
