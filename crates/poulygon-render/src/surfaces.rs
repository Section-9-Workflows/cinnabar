use crate::{Error, Palette};
use assets::{
    MATERIAL_FLAG_ALPHA_BLEND, MATERIAL_FLAG_ALPHA_CUTOUT, MATERIAL_FLAG_FOLIAGE_TINT,
    MATERIAL_FLAG_GRASS_TINT, MATERIAL_FLAG_TINT_MASK, MATERIAL_FLAG_WATER_TINT,
};
use chunk_pipeline::WorldStream;
use poulygon::geometry::Quad;
use world::SubChunkKey;

pub(crate) struct Surfaces<'a> {
    pub palette: &'a Palette,
    pub stream: &'a WorldStream,
    pub key: SubChunkKey,
}

impl Surfaces<'_> {
    /// Uses open geometric patches for transparency; the opaque SGX route needs no textures.
    pub fn append(
        &self,
        out: &mut Vec<Quad>,
        points: [[f32; 3]; 4],
        id: u32,
        light: f32,
    ) -> Result<(), Error> {
        let material = self
            .palette
            .materials
            .get(id as usize)
            .ok_or(Error::MissingMaterial(id))?;
        self.append_color(out, points, id, material.average, light)
    }

    pub fn append_color(
        &self,
        out: &mut Vec<Quad>,
        points: [[f32; 3]; 4],
        id: u32,
        mut color: [u8; 4],
        light: f32,
    ) -> Result<(), Error> {
        let flags = self.palette.assets.material(id).flags;
        if flags & MATERIAL_FLAG_TINT_MASK != 0 {
            let origin = [self.key.x, self.key.y, self.key.z].map(|v| v as f32 * 16.0);
            let position = std::array::from_fn(|axis| {
                origin[axis] + points.iter().map(|p| p[axis]).sum::<f32>() * 0.25
            });
            let tints = self.stream.resolved_biome_tints_snapshot();
            let biome = self.stream.camera_biome_id(position);
            let index = biome.map_or(0, |id| tints.dense_index(id)) as usize;
            if let Some(tint) = tints.records.get(index) {
                let rgb = match flags & MATERIAL_FLAG_TINT_MASK {
                    MATERIAL_FLAG_GRASS_TINT => tint.grass,
                    MATERIAL_FLAG_FOLIAGE_TINT => {
                        match flags & assets::MATERIAL_FLAG_FOLIAGE_CLASS_MASK {
                            assets::MATERIAL_FLAG_BIRCH_FOLIAGE => tint.birch,
                            assets::MATERIAL_FLAG_EVERGREEN_FOLIAGE => tint.evergreen,
                            assets::MATERIAL_FLAG_DRY_FOLIAGE => tint.dry_foliage,
                            _ => tint.foliage,
                        }
                    }
                    MATERIAL_FLAG_WATER_TINT => tint.water,
                    _ => [1.0; 4],
                };
                for c in 0..3 {
                    let linear = rgb[c].clamp(0.0, 1.0);
                    let srgb = if linear <= 0.0031308 {
                        linear * 12.92
                    } else {
                        1.055 * linear.powf(1.0 / 2.4) - 0.055
                    };
                    color[c] = (f32::from(color[c]) * srgb).round() as u8;
                }
            }
        }
        let mut points = points;
        if flags & (MATERIAL_FLAG_ALPHA_BLEND | MATERIAL_FLAG_ALPHA_CUTOUT) != 0 {
            let coverage = f32::from(color[3]) / 255.0;
            if coverage == 0.0 {
                return Ok(());
            }
            let scale = coverage.sqrt();
            let center: [f32; 3] =
                std::array::from_fn(|axis| points.iter().map(|p| p[axis]).sum::<f32>() * 0.25);
            for p in &mut points {
                for axis in 0..3 {
                    p[axis] = center[axis] + (p[axis] - center[axis]) * scale;
                }
            }
        }
        out.push(Quad::new(points, crate::terrain::shade(color, light)).map_err(Error::Geometry)?);
        Ok(())
    }
}
