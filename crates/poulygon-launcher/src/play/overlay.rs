//! Small native status and chat overlay built from the verified font carrier.
mod hud;
use anyhow::{Context, Result};
use assets::RuntimeFontCatalog;
pub use hud::{Hud, OutfitSlot, Slot};
use poulygon::geometry::{Frame, Quad};
use std::{collections::HashMap, sync::Arc};

struct Glyph {
    runs: Vec<[f32; 4]>,
    advance: f32,
}

pub struct Overlay {
    font: Arc<RuntimeFontCatalog>,
    glyphs: HashMap<char, Glyph>,
    quads: Vec<Quad>,
    previous: Option<([u32; 2], Hud)>,
}

impl Overlay {
    pub fn new(fallback: Arc<RuntimeFontCatalog>) -> Result<Self> {
        // Rasterize the original 8-pixel grid once; the HUD doubles each pixel.
        let font = assets::rasterize_outline_font(
            include_bytes!("../../../../assets/fonts/PressStart2P-Regular.ttf"),
            8.,
            1,
            512,
        )
        .map_err(anyhow::Error::msg)?
        .with_line_metrics(assets::FontLineMetrics {
            em_64: 8 * 64,
            ascent_64: 8 * 64,
            descent_64: 0,
        })?
        .with_last_fallback(&|_| Some(Arc::clone(&fallback)));
        Ok(Self {
            font: Arc::new(font),
            glyphs: HashMap::new(),
            quads: Vec::new(),
            previous: None,
        })
    }

    fn glyph(&mut self, ch: char) -> Result<&Glyph> {
        if !self.glyphs.contains_key(&ch) {
            let (font, glyph) = self
                .font
                .glyph_source(ch)
                .or_else(|| self.font.glyph_source('\u{fffd}'))
                .context("Font has no replacement glyph")?;
            let page = &font.pages()[usize::from(glyph.page)];
            let [left, top, right, bottom] = glyph.uv.map(u32::from);
            let size = font
                .draw_size_64(glyph.codepoint)
                .map(|v| v.map(|v| v as f32 / 64.))
                .unwrap_or([(right - left) as f32, (bottom - top) as f32]);
            let em = font
                .line_metrics()
                .map_or(assets::FONT_RASTER_EM_PIXELS as f32, |m| {
                    m.em_64 as f32 / 64.
                });
            let scale = 8. / em;
            let mut runs: Vec<[f32; 4]> = Vec::new();
            if right > left && bottom > top {
                let w = (size[0] * scale).ceil().max(1.) as u32;
                let h = (size[1] * scale).ceil().max(1.) as u32;
                for y in 0..h {
                    let covered = |x: u32| {
                        let x0 = left + x * (right - left) / w;
                        let x1 = (left + (x + 1) * (right - left) / w).max(x0 + 1).min(right);
                        let y0 = top + y * (bottom - top) / h;
                        let y1 = (top + (y + 1) * (bottom - top) / h).max(y0 + 1).min(bottom);
                        let mut sum = 0_u64;
                        for sy in y0..y1 {
                            for sx in x0..x1 {
                                sum += u64::from(
                                    page.pixels
                                        .texel((sy * page.width + sx) as usize)
                                        .map_or(0, |p| p[3]),
                                );
                            }
                        }
                        sum >= u64::from((x1 - x0) * (y1 - y0)) * 96
                    };
                    let mut x = 0;
                    while x < w {
                        if !covered(x) {
                            x += 1;
                            continue;
                        }
                        let start = x;
                        while x < w && covered(x) {
                            x += 1;
                        }
                        let [gx, gy, gw] = [start as f32, y as f32, (x - start) as f32];
                        if let Some(previous) = runs
                            .iter_mut()
                            .rev()
                            .find(|r| r[0] == gx && r[2] == gw && r[1] + r[3] == gy)
                        {
                            previous[3] += 1.;
                        } else {
                            runs.push([gx, gy, gw, 1.]);
                        }
                    }
                }
                for run in &mut runs {
                    run[0] = (run[0] + f32::from(glyph.bearing[0]) * scale) * 2.;
                    run[1] = (run[1] + f32::from(glyph.bearing[1]) * scale) * 2.;
                    run[2] *= 2.;
                    run[3] *= 2.;
                }
            }
            self.glyphs.insert(
                ch,
                Glyph {
                    runs,
                    advance: f32::from(glyph.advance_64) / 64. * scale * 2.,
                },
            );
        }
        Ok(&self.glyphs[&ch])
    }

    pub fn append(&self, frame: &mut Frame, width: u32, height: u32) -> Result<()> {
        frame
            .append(
                &self.quads,
                [
                    [2. / width as f32, 0., 0., 0.],
                    [0., -2. / height as f32, 0., 0.],
                    [0., 0., 1., 0.],
                    [-1., 1., 0., 1.],
                ],
            )
            .map_err(anyhow::Error::msg)
    }
}

fn rect(x: f32, y: f32, w: f32, h: f32, color: [u8; 4]) -> Result<Quad> {
    Quad::new(
        [
            [x, y, -0.999],
            [x + w, y, -0.999],
            [x + w, y + h, -0.999],
            [x, y + h, -0.999],
        ],
        color,
    )
    .map_err(anyhow::Error::msg)
}
