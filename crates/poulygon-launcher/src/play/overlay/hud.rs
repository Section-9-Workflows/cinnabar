//! Compact pixel symbols and item slots around the view's edges.
use super::{Overlay, rect};
use anyhow::Result;

#[derive(Clone, Default, PartialEq)]
pub struct Slot {
    pub name: String,
    pub count: u32,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct OutfitSlot {
    pub label: char,
    pub color: [u8; 4],
    pub worn: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct Hud {
    pub health: Option<f32>,
    pub hunger: Option<f32>,
    pub slots: [Slot; 9],
    pub selected: Option<u8>,
    pub defense: bool,
    pub automatic: bool,
    pub gathering: bool,
    pub status: String,
    pub goal_header: String,
    pub goal_step: String,
    pub goal_summary: String,
    pub goal_paused: bool,
    pub outfit: [OutfitSlot; 5],
    pub waypoint: String,
    pub mining: Option<u8>,
    pub messages: Vec<String>,
    pub chat: Option<String>,
}

const WHITE: [u8; 4] = [242, 242, 232, 255];
const DARK: [u8; 4] = [20, 24, 32, 255];
const PANEL: [u8; 4] = [16, 20, 28, 255];
const DIM: [u8; 4] = [69, 77, 89, 255];
const GOLD: [u8; 4] = [255, 211, 76, 255];
const AMBER: [u8; 4] = [245, 168, 72, 255];
const MINT: [u8; 4] = [132, 224, 186, 255];
const HEART: [u8; 8] = [0x66, 0xff, 0xff, 0xff, 0x7e, 0x3c, 0x18, 0];
const FOOD: [u8; 8] = [0x38, 0x7c, 0x7c, 0x38, 0x18, 0x0c, 0x1e, 0x0c];
const SHIELD: [u8; 8] = [0x7e, 0xff, 0xdb, 0xdb, 0x7e, 0x3c, 0x18, 0];
const COMPASS: [u8; 8] = [0x3c, 0x42, 0x89, 0x99, 0xb1, 0xa1, 0x42, 0x3c];
const PICK: [u8; 8] = [0x7c, 0x0e, 0x1b, 0x30, 0x60, 0xc0, 0x80, 0];
const SWORD: [u8; 8] = [0x03, 0x07, 0x0e, 0x5c, 0x78, 0x30, 0x68, 0xc0];
const LEAF: [u8; 8] = [0x0f, 0x3f, 0x7b, 0x77, 0x6e, 0x5c, 0x38, 0x60];
const BLOCK: [u8; 8] = [0x3c, 0x7e, 0xff, 0xdb, 0xdb, 0xdb, 0x7e, 0x3c];

impl Overlay {
    fn text(
        &mut self,
        text: &str,
        x: f32,
        y: f32,
        limit: f32,
        scale: f32,
        color: [u8; 4],
        shadow: bool,
    ) -> Result<()> {
        let mut cursor = x;
        for ch in text.chars().filter(|c| !c.is_control()) {
            let glyph = self.glyph(ch)?;
            let advance = glyph.advance * scale;
            let runs = glyph.runs.clone();
            if cursor + advance > limit {
                break;
            }
            for [gx, gy, w, h] in runs {
                if shadow {
                    self.quads.push(rect(
                        cursor + gx * scale + 1.,
                        y + gy * scale + 1.,
                        w * scale,
                        h * scale,
                        DARK,
                    )?);
                }
                self.quads.push(rect(
                    cursor + gx * scale,
                    y + gy * scale,
                    w * scale,
                    h * scale,
                    color,
                )?);
            }
            cursor += advance;
        }
        Ok(())
    }

    fn symbol(&mut self, rows: [u8; 8], x: f32, y: f32, color: [u8; 4], fill: f32) -> Result<()> {
        for (row, bits) in rows.into_iter().enumerate() {
            let mut col = 0;
            while col < 8 {
                if bits & (0x80 >> col) == 0 {
                    col += 1;
                    continue;
                }
                let lit = (col as f32) < fill * 8.;
                let start = col;
                col += 1;
                while col < 8 && bits & (0x80 >> col) != 0 && ((col as f32) < fill * 8.) == lit {
                    col += 1;
                }
                self.quads.push(rect(
                    x + start as f32 * 2.,
                    y + row as f32 * 2.,
                    (col - start) as f32 * 2.,
                    2.,
                    if lit { color } else { DIM },
                )?);
            }
        }
        Ok(())
    }

    pub fn prepare(&mut self, width: u32, height: u32, hud: &Hud) -> Result<()> {
        if self
            .previous
            .as_ref()
            .is_some_and(|(size, old)| *size == [width, height] && old == hud)
        {
            return Ok(());
        }
        self.quads.clear();
        let (w, h) = (width as f32, height as f32);
        for (value, shape, y, color) in [
            (hud.health, HEART, 16., [245, 75, 91, 255]),
            (hud.hunger, FOOD, 40., [219, 158, 79, 255]),
        ] {
            self.quads.push(rect(12., y - 4., 188., 23., DARK)?);
            if let Some(value) = value {
                for i in 0..10 {
                    self.symbol(
                        shape,
                        16. + i as f32 * 18.,
                        y,
                        color,
                        (value * 10. - i as f32).clamp(0., 1.),
                    )?;
                }
            } else {
                self.text("?", 18., y, 190., 1., WHITE, false)?;
            }
        }
        for (i, (shape, on, key)) in [
            (SHIELD, hud.defense, "B"),
            (COMPASS, hud.automatic, "O"),
            (PICK, hud.gathering, "G"),
        ]
        .into_iter()
        .enumerate()
        {
            let x = 18. + i as f32 * 38.;
            self.quads.push(rect(x - 5., h - 55., 30., 43., DARK)?);
            self.symbol(
                shape,
                x + 2.,
                h - 51.,
                if on { [104, 231, 195, 255] } else { DIM },
                1.,
            )?;
            self.text(
                key,
                x + 3.,
                h - 28.,
                x + 24.,
                0.75,
                if on { WHITE } else { DIM },
                false,
            )?;
        }
        let bar_width = 9. * 36.;
        let left = (w - bar_width) * 0.5;
        let top = h - 50.;
        for (i, slot) in hud.slots.iter().enumerate() {
            let x = left + i as f32 * 36.;
            self.quads.push(rect(
                x,
                top,
                34.,
                36.,
                if hud.selected == Some(i as u8) {
                    GOLD
                } else {
                    DIM
                },
            )?);
            self.quads.push(rect(x + 2., top + 2., 30., 32., DARK)?);
            if !slot.name.is_empty() {
                let (shape, color) = if slot.name.ends_with("sword") {
                    (SWORD, [220, 214, 177, 255])
                } else if slot.name.contains("leav") || slot.name.contains("leaf") {
                    (LEAF, [104, 189, 84, 255])
                } else if slot.name.contains("log")
                    || slot.name.contains("plank")
                    || slot.name.contains("table")
                {
                    (BLOCK, [185, 140, 81, 255])
                } else {
                    (BLOCK, [164, 156, 136, 255])
                };
                self.symbol(shape, x + 8., top + 6., color, 1.)?;
                if slot.count > 1 {
                    self.text(
                        &slot.count.to_string(),
                        x + 12.,
                        top + 23.,
                        x + 33.,
                        0.5,
                        WHITE,
                        false,
                    )?;
                }
            }
        }
        if let Some(slot) = hud.selected.and_then(|s| hud.slots.get(s as usize)) {
            let label = if slot.name.is_empty() {
                "Empty hand"
            } else {
                &slot.name
            };
            let length = (label.chars().count() as f32 * 12.).min(w - 32.);
            self.text(
                label,
                (w - length) * 0.5,
                h - 73.,
                w - 16.,
                0.75,
                WHITE,
                true,
            )?;
        }
        for (i, badge) in hud.outfit.iter().enumerate() {
            if badge.label == '\0' {
                continue;
            }
            let x = 206. + i as f32 * 23.;
            let y = 12.;
            let border = if badge.worn { badge.color } else { DIM };
            self.quads.push(rect(x, y, 20., 23., border)?);
            self.quads.push(rect(x + 2., y + 2., 16., 19., DARK)?);
            if badge.worn {
                self.quads
                    .push(rect(x + 2., y + 18., 16., 3., badge.color)?);
            }
            let mut buf = [0u8; 4];
            let label = badge.label.encode_utf8(&mut buf);
            self.text(
                label,
                x + 6.,
                y + 6.,
                x + 19.,
                0.5,
                if badge.worn { WHITE } else { DIM },
                false,
            )?;
        }
        if !hud.goal_header.is_empty() {
            let header_w = hud.goal_header.chars().count() as f32 * 12. + 20.;
            let step_w = hud.goal_step.chars().count() as f32 * 10. + 20.;
            let summary_w = hud.goal_summary.chars().count() as f32 * 8. + 20.;
            let max_w = (w - 180.).max(260.);
            let panel_w = header_w.max(step_w).max(summary_w).clamp(260., max_w);
            let limit = 12. + panel_w - 6.;
            self.quads.push(rect(12., 65., panel_w, 59., PANEL)?);
            self.quads.push(rect(
                12.,
                65.,
                3.,
                59.,
                if hud.goal_paused { AMBER } else { GOLD },
            )?);
            self.text(&hud.goal_header, 20., 70., limit, 0.75, GOLD, false)?;
            self.text(
                &hud.goal_step,
                20.,
                89.,
                limit,
                0.625,
                if hud.goal_paused { AMBER } else { WHITE },
                false,
            )?;
            self.text(&hud.goal_summary, 20., 107., limit, 0.5, MINT, false)?;
        } else {
            self.text(&hud.status, 16., 76., w - 170., 0.75, WHITE, true)?;
        }
        let label_width = hud.waypoint.chars().count() as f32 * 12.;
        self.text(
            &hud.waypoint,
            (w - label_width - 16.).max(w * 0.5),
            110.,
            w - 16.,
            0.75,
            GOLD,
            true,
        )?;
        let center = [w * 0.5, h * 0.5];
        self.quads
            .push(rect(center[0] - 5., center[1] - 1., 10., 2., WHITE)?);
        self.quads
            .push(rect(center[0] - 1., center[1] - 5., 2., 10., WHITE)?);
        if let Some(progress) = hud.mining {
            self.quads
                .push(rect(center[0] - 30., center[1] + 14., 60., 5., DARK)?);
            if progress > 0 {
                self.quads.push(rect(
                    center[0] - 30.,
                    center[1] + 14.,
                    60. * f32::from(progress.min(100)) / 100.,
                    5.,
                    GOLD,
                )?);
            }
        }
        let mut messages = hud.messages.clone();
        if let Some(chat) = &hud.chat {
            messages.push(format!("> {chat}_"));
        }
        let mut y = h - 102. - messages.len() as f32 * 20.;
        for message in messages {
            let width = (message.chars().count() as f32 * 12. + 12.).min(w - 32.);
            self.quads.push(rect(12., y - 3., width, 19., DARK)?);
            self.text(&message, 16., y, w - 20., 0.75, WHITE, false)?;
            y += 20.;
        }
        self.previous = Some(([width, height], hud.clone()));
        Ok(())
    }
}
