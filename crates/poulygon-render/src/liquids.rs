use crate::{Error, surfaces::Surfaces};
use meshing::{ChunkMesh, Face};
use poulygon::geometry::Quad;

pub(crate) fn append(
    source: &ChunkMesh,
    surfaces: &Surfaces<'_>,
    output: &mut Vec<Quad>,
) -> Result<(), Error> {
    for quad in source.liquid_quads() {
        let origin = quad.origin().map(f32::from);
        let heights = quad.heights().map(|h| f32::from(h) / 255.0);
        // Packed-liquid winding differs from the cube stream (render/liquid.wesl).
        let xz = match quad.face() {
            Face::NegativeX => [[0., 0.], [0., 0.], [0., 1.], [0., 1.]],
            Face::PositiveX => [[1., 1.], [1., 1.], [1., 0.], [1., 0.]],
            Face::NegativeY => [[0., 0.], [0., 1.], [1., 1.], [1., 0.]],
            Face::PositiveY => [[0., 0.], [1., 0.], [1., 1.], [0., 1.]],
            Face::NegativeZ => [[1., 0.], [1., 0.], [0., 0.], [0., 0.]],
            Face::PositiveZ => [[0., 1.], [0., 1.], [1., 1.], [1., 1.]],
        };
        let inset = meshing::liquid::LIQUID_FACE_INSET;
        let points = std::array::from_fn(|i| {
            let [mut x, mut z] = xz[i];
            let mut y = heights[i];
            if quad.has_top_height_inset()
                && quad.face() != Face::NegativeY
                && (quad.face() == Face::PositiveY || i == 1 || i == 2)
            {
                y -= inset;
            }
            match quad.face() {
                Face::NegativeX => x += inset,
                Face::PositiveX => x -= inset,
                Face::NegativeZ => z += inset,
                Face::PositiveZ => z -= inset,
                _ => {}
            }
            [origin[0] + x, origin[1] + y, origin[2] + z]
        });
        let light = source
            .liquid_lighting()
            .get(quad.lighting_index() as usize)
            .ok_or(Error::LightingLength)?;
        let shade = light
            .samples()
            .iter()
            .map(|s| 0.08 + 0.92 * f32::from((s & 15).max((s >> 4) & 15)) / 15.0)
            .sum::<f32>()
            * 0.25;
        surfaces.append(output, points, quad.material_id(), shade)?;
    }
    Ok(())
}
