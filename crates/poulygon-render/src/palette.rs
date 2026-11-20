use std::{collections::HashMap, sync::Arc};

use assets::RuntimeAssets;

use crate::Error;

#[derive(Clone, Copy, Default)]
pub(crate) struct MaterialColors {
    pub patches: [[u8; 4]; 4],
    pub average: [u8; 4],
}

/// Colors derived once from the active asset set; no texture is uploaded to the GPU.
/// Rebuild this palette and its terrain meshes when the asset set changes.
pub struct Palette {
    pub(crate) materials: Vec<MaterialColors>,
    pub(crate) assets: Arc<RuntimeAssets>,
}

impl Palette {
    pub fn from_assets(assets: Arc<RuntimeAssets>) -> Result<Self, Error> {
        let mut layers = HashMap::new();
        let mut colors = Vec::with_capacity(assets.materials().len());
        for (id, material) in assets.materials().iter().enumerate() {
            if id as u32 == assets::DIAGNOSTIC_MATERIAL {
                let color = [255, 0, 255, 255];
                colors.push(MaterialColors {
                    patches: [color; 4],
                    average: color,
                });
                continue;
            }
            let (patches, average) = if let Some(&colors) = layers.get(&material.texture.raw()) {
                colors
            } else {
                let ([width, height], pixels) = assets
                    .material_texels(id as u32)
                    .ok_or(Error::MissingMaterial(id as u32))?;
                let (width, height) = (width as usize, height as usize);
                let mut sums = [[0_u64; 4]; 4];
                let mut counts = [0_u64; 4];
                for (index, pixel) in pixels.chunks_exact(4).enumerate() {
                    let x = index % width;
                    let y = index / width;
                    let cell = usize::from(x >= width.div_ceil(2))
                        + 2 * usize::from(y >= height.div_ceil(2));
                    for channel in 0..4 {
                        sums[cell][channel] += u64::from(pixel[channel])
                            * if channel < 3 { u64::from(pixel[3]) } else { 1 };
                    }
                    counts[cell] += 1;
                }
                let total = counts.iter().sum::<u64>();
                let average = std::array::from_fn(|c| {
                    (sums.iter().map(|s| s[c]).sum::<u64>()
                        / if c < 3 {
                            sums.iter().map(|s| s[3]).sum::<u64>().max(1)
                        } else {
                            total
                        }) as u8
                });
                let patches = [0, 1, 3, 2].map(|cell| {
                    if counts[cell] == 0 {
                        average
                    } else {
                        std::array::from_fn(|c| {
                            (sums[cell][c]
                                / if c < 3 {
                                    sums[cell][3].max(1)
                                } else {
                                    counts[cell]
                                }) as u8
                        })
                    }
                });
                layers.insert(material.texture.raw(), (patches, average));
                (patches, average)
            };
            colors.push(MaterialColors { patches, average });
        }
        Ok(Self {
            materials: colors,
            assets,
        })
    }
}
