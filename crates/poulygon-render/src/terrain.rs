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
    bounds: Option<[[f32; 3]; 2]>,
    #[cfg(feature = "native")]
    pub(crate) gpu: Option<poulygon::platform::Mesh>,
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
            bounds: None,
            #[cfg(feature = "native")]
            gpu: None,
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
            // Only subdivide faces whose 2x2 texture quadrants have real visual contrast
            // (grass sides, crafting tables, furnaces, ores, logs, doors) to preserve VBO budget.
            let high_contrast = material.patches.iter().any(|patch| {
                (0..3).any(|c| patch[c].abs_diff(material.average[c]) >= 18)
            });
            if !patterned || !high_contrast {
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
        for point in result.quads.iter().flat_map(Quad::points) {
            let bounds = result.bounds.get_or_insert([*point; 2]);
            for axis in 0..3 {
                bounds[0][axis] = bounds[0][axis].min(point[axis]);
                bounds[1][axis] = bounds[1][axis].max(point[axis]);
            }
        }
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
        for range in self.visible_ranges(camera) {
            frame
                .append(&self.quads[range], matrix)
                .map_err(Error::Geometry)?;
        }
        Ok(())
    }

    /// Conservatively rejects the complete mesh, including model and liquid extents.
    pub fn in_view(&self, matrix: [[f32; 4]; 4]) -> bool {
        let Some([min, max]) = self.bounds else {
            return false;
        };
        let clip: [[f32; 4]; 8] = std::array::from_fn(|corner| {
            let p: [f32; 3] = std::array::from_fn(|axis| {
                if corner & (1 << axis) == 0 {
                    min[axis]
                } else {
                    max[axis]
                }
            });
            std::array::from_fn(|row| {
                matrix[0][row] * p[0]
                    + matrix[1][row] * p[1]
                    + matrix[2][row] * p[2]
                    + matrix[3][row]
            })
        });
        !(0..3)
            .any(|axis| clip.iter().all(|p| p[axis] < -p[3]) || clip.iter().all(|p| p[axis] > p[3]))
    }

    #[cfg(feature = "native")]
    pub fn append_gpu(
        &mut self,
        display: &mut poulygon::platform::Display,
        frame: &mut Frame,
        offset: [f32; 3],
        camera: [f32; 3],
    ) -> Result<(), Error> {
        if self.quads.is_empty() {
            return Ok(());
        }
        if self.gpu.is_none() {
            self.gpu = Some(display.mesh(&self.quads, offset).map_err(Error::Upload)?);
        }
        frame
            .mesh(self.gpu.as_ref().unwrap(), self.visible_ranges(camera))
            .map_err(Error::Geometry)
    }

    fn visible_ranges(
        &self,
        camera: [f32; 3],
    ) -> impl Iterator<Item = std::ops::Range<usize>> + '_ {
        let models_start = self.cube_ranges.last().map_or(0, |(range, ..)| range.end);
        self.cube_ranges
            .iter()
            .filter_map(move |(range, face, point, two_sided)| {
                let visible = match face {
                    Face::NegativeX => camera[0] <= point[0],
                    Face::PositiveX => camera[0] >= point[0],
                    Face::NegativeY => camera[1] <= point[1],
                    Face::PositiveY => camera[1] >= point[1],
                    Face::NegativeZ => camera[2] <= point[2],
                    Face::PositiveZ => camera[2] >= point[2],
                };
                (visible || *two_sided).then(|| range.clone())
            })
            .chain(std::iter::once(models_start..self.quads.len()))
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
