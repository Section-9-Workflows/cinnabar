use assets::{MODEL_POSITION_SCALE, MODEL_TEMPLATE_FLAG_BAMBOO, MODEL_TEMPLATE_FLAG_LILY_PAD};
use meshing::{ChunkMesh, MODEL_REF_FLAG_RANDOM_OFFSET, PackedQuadLighting};
use poulygon::geometry::Quad;

use crate::Error;

/// Reuses the mesher's visible faces and authored positions for opaque block models.
pub(crate) fn append(
    source: &ChunkMesh,
    surfaces: &crate::surfaces::Surfaces<'_>,
    output: &mut Vec<Quad>,
) -> Result<usize, Error> {
    let palette = surfaces.palette;

    for draw in source
        .model_draw_refs()
        .iter()
        .chain(source.transparent_model_draw_refs())
    {
        let [reference, encoded_quad] = draw.words();
        let reference = reference as usize;
        let model = source
            .model_refs()
            .get(reference)
            .ok_or(Error::Geometry("model reference out of range"))?;
        let [transform, template_id, lighting, mask] = model.words();
        let template = palette
            .assets
            .model_templates()
            .get(template_id as usize)
            .ok_or(Error::Geometry("model template out of range"))?;
        let index = draw.quad_index();
        if index >= template.quad_count || index >= 32 || mask & (1 << index) == 0 {
            return Err(Error::Geometry("model draw references a missing face"));
        }
        let quad_index = template
            .quad_start
            .checked_add(index)
            .ok_or(Error::Geometry("model quad overflow"))?;
        let quad = palette
            .assets
            .model_quads()
            .get(quad_index as usize)
            .ok_or(Error::Geometry("model quad out of range"))?;
        let light_index = lighting.checked_add(index).ok_or(Error::LightingLength)?;
        let light = source
            .model_lighting()
            .get(light_index as usize)
            .ok_or(Error::LightingLength)?;
        let offset = if transform & MODEL_REF_FLAG_RANDOM_OFFSET != 0 {
            let start = lighting.checked_sub(2).ok_or(Error::LightingLength)? as usize;
            let prefix = source
                .model_lighting()
                .get(start..start + 2)
                .ok_or(Error::LightingLength)?;
            PackedQuadLighting::offset_from_prefix([prefix[0], prefix[1]])
        } else {
            [0.0; 3]
        };
        let origin =
            [transform & 15, (transform >> 4) & 15, (transform >> 8) & 15].map(|v| v as f32);
        let bamboo = template.flags & MODEL_TEMPLATE_FLAG_BAMBOO != 0;
        let mut turn =
            (transform >> 12) & (meshing::MODEL_TURN_X_MASK | meshing::MODEL_TURN_Y_MASK);
        let mut placement = offset;
        if bamboo {
            turn = 0;
            if transform & MODEL_REF_FLAG_RANDOM_OFFSET == 0 {
                placement = assets::bamboo::quad_offset(transform >> 12, index);
            } else if index == assets::bamboo::POSITIVE_X_LEAF_QUAD {
                placement[2] += assets::bamboo::LEAF_PLANE_INSET;
            } else if index == assets::bamboo::POSITIVE_Z_LEAF_QUAD {
                placement[0] += assets::bamboo::LEAF_PLANE_INSET;
            }
        }
        if template.flags & MODEL_TEMPLATE_FLAG_LILY_PAD != 0 {
            // Same unsigned placement hash as render/model.wesl.
            let [x, y, z] = std::array::from_fn(|axis| {
                ([surfaces.key.x, surfaces.key.y, surfaces.key.z][axis] * 16 + origin[axis] as i32)
                    as u32
            });
            let h = z.wrapping_mul(0x6ebfff5) ^ x.wrapping_mul(0x2fc20f) ^ y;
            turn = (h.wrapping_mul(0x285b825).wrapping_add(11).wrapping_mul(h) >> 16) & 3;
        }
        let mut points = quad
            .positions
            .map(|p| p.map(|v| f32::from(v) / f32::from(MODEL_POSITION_SCALE)));
        if encoded_quad != index {
            let tile = (encoded_quad >> meshing::surface::TILE_SHIFT) & meshing::surface::TILE_MASK;
            if tile >= meshing::surface::TILE_COUNT {
                return Err(Error::Geometry("model partition out of range"));
            }
            let border = (encoded_quad >> meshing::surface::BORDER_SHIFT) as f32 / 256.0;
            let edges = [0., border, 1. - border, 1.];
            let axes = match quad.flags & assets::MODEL_QUAD_FLAG_FACE_MASK {
                1 | 2 => [0, 2],
                3 | 4 => [2, 1],
                5 | 6 => [0, 1],
                _ => return Err(Error::Geometry("model partition has no face")),
            };
            let original = points;
            points = original.map(|corner| {
                let cells = [(tile % 3) as usize, (tile / 3) as usize];
                let uv: [f32; 2] = std::array::from_fn(|i| {
                    edges[cells[i]] + corner[axes[i]] * (edges[cells[i] + 1] - edges[cells[i]])
                });
                std::array::from_fn(|axis| {
                    original
                        .iter()
                        .map(|p| {
                            p[axis]
                                * (if p[axes[0]] == 0. { 1. - uv[0] } else { uv[0] })
                                * (if p[axes[1]] == 0. { 1. - uv[1] } else { uv[1] })
                        })
                        .sum()
                })
            });
        }
        for point in &mut points {
            for _ in 0..((turn >> 2) & 3) {
                *point = [point[0], 1. - point[2], point[1]];
            }
            for _ in 0..(turn & 3) {
                *point = [1. - point[2], point[1], point[0]];
            }
            for axis in 0..3 {
                point[axis] += origin[axis] + placement[axis];
            }
        }
        let shade = light
            .samples()
            .iter()
            .map(|sample| {
                let level = f32::from((sample & 15).max((sample >> 4) & 15)) / 15.0;
                (0.08 + 0.92 * level) * (1.0 - 0.15 * f32::from((sample >> 8) & 7).min(4.0))
            })
            .sum::<f32>()
            * 0.25;
        surfaces.append(output, points, quad.material, shade)?;
    }
    Ok(0)
}
