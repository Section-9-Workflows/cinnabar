//! First-person hand, tools, weapons, torches, food, and blocks driven by the swing clock and player skin.
use anyhow::Result;
use poulygon::geometry::{Frame, Quad};

#[derive(Clone, Copy)]
pub struct HandPalette {
    pub sleeve_lit: [u8; 4],
    pub sleeve_shade: [u8; 4],
    pub cuff: [u8; 4],
    pub hand_lit: [u8; 4],
    pub hand_shade: [u8; 4],
    pub rune: [u8; 4],
}

impl HandPalette {
    /// Samples the player's right-arm UV region so the first-person arm matches their custom skin.
    pub fn from_skin(skin: &protocol::ClientSkin) -> Self {
        let w = skin.width as usize;
        let h = skin.height as usize;
        if w == 0 || h == 0 || w * h * 4 != skin.rgba8.len() {
            return Self::default();
        }
        let sample = |u: f32, v: f32| -> [u8; 4] {
            let x = ((u * w as f32) as usize).min(w - 1);
            let y = ((v * h as f32) as usize).min(h - 1);
            let i = (y * w + x) * 4;
            [skin.rgba8[i], skin.rgba8[i + 1], skin.rgba8[i + 2], 255]
        };
        let darken = |c: [u8; 4], f: f32| -> [u8; 4] {
            [
                (f32::from(c[0]) * f) as u8,
                (f32::from(c[1]) * f) as u8,
                (f32::from(c[2]) * f) as u8,
                255,
            ]
        };
        let sleeve = sample(46.0 / 64.0, 21.5 / 64.0);
        let cuff = sample(46.0 / 64.0, 27.5 / 64.0);
        let hand = sample(45.0 / 64.0, 30.0 / 64.0);
        let rune = sample(46.0 / 64.0, 30.0 / 64.0);
        Self {
            sleeve_lit: sleeve,
            sleeve_shade: darken(sleeve, 0.65),
            cuff,
            hand_lit: hand,
            hand_shade: darken(hand, 0.72),
            rune,
        }
    }
}

impl Default for HandPalette {
    fn default() -> Self {
        Self {
            sleeve_lit: [42, 98, 48, 255],
            sleeve_shade: [24, 62, 34, 255],
            cuff: [212, 162, 58, 255],
            hand_lit: [58, 42, 31, 255],
            hand_shade: [38, 28, 22, 255],
            rune: [112, 255, 212, 255],
        }
    }
}

fn tier_colors(name: &str) -> ([u8; 4], [u8; 4], [u8; 4]) {
    if name.contains("diamond") {
        (
            [94, 240, 228, 255],
            [40, 172, 168, 255],
            [233, 181, 73, 255],
        )
    } else if name.contains("netherite") {
        ([96, 86, 102, 255], [56, 48, 62, 255], [233, 181, 73, 255])
    } else if name.contains("iron") {
        (
            [224, 236, 246, 255],
            [140, 162, 182, 255],
            [233, 181, 73, 255],
        )
    } else if name.contains("stone") {
        (
            [166, 170, 174, 255],
            [108, 112, 118, 255],
            [182, 146, 78, 255],
        )
    } else {
        ([168, 128, 76, 255], [116, 84, 46, 255], [140, 102, 52, 255])
    }
}

pub fn draw(
    frame: &mut Frame,
    size: [u32; 2],
    bottom: f32,
    progress: f32,
    held_item: Option<&str>,
    palette: HandPalette,
) -> Result<()> {
    let stroke = (progress.clamp(0., 1.) * std::f32::consts::PI).sin();
    let scale = (size[1] as f32 / 768.).clamp(0.5, 2.);
    let center = [
        size[0] as f32 * 0.79 - stroke * 125. * scale,
        bottom - (70. + stroke * 25.) * scale,
    ];
    let (sin, cos) = (-0.42 - stroke * 1.25).sin_cos();
    let point = |x: f32, y: f32| {
        [
            center[0] + (x * cos - y * sin) * scale,
            center[1] + (x * sin + y * cos) * scale,
            -0.997,
        ]
    };
    let quad = |points: [[f32; 2]; 4], color| {
        Quad::new(points.map(|[x, y]| point(x, y)), color).map_err(anyhow::Error::msg)
    };
    let name = held_item.unwrap_or("");
    let handle = [98, 66, 36, 255];
    let quads = if name.ends_with(" sword") {
        let (lit, shade, guard) = tier_colors(name);
        vec![
            quad([[-9., 8.], [9., 8.], [9., 65.], [-9., 65.]], handle)?,
            quad([[-13., 57.], [13., 57.], [13., 70.], [-13., 70.]], guard)?,
            quad([[-16., -5.], [-16., -202.], [0., -225.], [0., -5.]], lit)?,
            quad([[0., -5.], [0., -225.], [16., -202.], [16., -5.]], shade)?,
            quad([[-35., -9.], [35., -9.], [35., 9.], [-35., 9.]], guard)?,
        ]
    } else if name.ends_with(" pickaxe") {
        let (lit, shade, _) = tier_colors(name);
        vec![
            quad([[-8., -138.], [8., -138.], [8., 68.], [-8., 68.]], handle)?,
            quad(
                [[-88., -136.], [-42., -164.], [42., -164.], [88., -136.]],
                lit,
            )?,
            quad(
                [[-88., -136.], [-68., -108.], [-36., -138.], [-42., -164.]],
                shade,
            )?,
            quad(
                [[88., -136.], [42., -164.], [36., -138.], [68., -108.]],
                shade,
            )?,
            quad(
                [[-20., -168.], [20., -168.], [20., -132.], [-20., -132.]],
                lit,
            )?,
        ]
    } else if name.ends_with(" axe") {
        let (lit, shade, _) = tier_colors(name);
        vec![
            quad([[-8., -152.], [8., -152.], [8., 68.], [-8., 68.]], handle)?,
            quad(
                [[-68., -158.], [16., -162.], [16., -82.], [-56., -92.]],
                lit,
            )?,
            quad(
                [[-68., -158.], [-56., -92.], [-34., -102.], [-42., -154.]],
                shade,
            )?,
        ]
    } else if name.ends_with(" shovel") {
        let (lit, shade, _) = tier_colors(name);
        vec![
            quad([[-7., -118.], [7., -118.], [7., 68.], [-7., 68.]], handle)?,
            quad(
                [[-34., -186.], [0., -202.], [0., -114.], [-30., -124.]],
                lit,
            )?,
            quad(
                [[0., -202.], [34., -186.], [30., -124.], [0., -114.]],
                shade,
            )?,
        ]
    } else if name.contains("torch") {
        vec![
            quad(
                [[-10., -108.], [10., -108.], [10., 68.], [-10., 68.]],
                handle,
            )?,
            quad(
                [[-16., -142.], [16., -142.], [16., -106.], [-16., -106.]],
                [255, 148, 36, 255],
            )?,
            quad(
                [[-10., -160.], [10., -160.], [12., -120.], [-12., -120.]],
                [255, 224, 92, 255],
            )?,
        ]
    } else if name.contains("door") {
        vec![
            quad(
                [[-48., -148.], [48., -148.], [48., 46.], [-48., 46.]],
                [156, 114, 62, 255],
            )?,
            quad(
                [[-36., -134.], [36., -134.], [36., -64.], [-36., -64.]],
                [78, 56, 32, 255],
            )?,
            quad(
                [[24., -42.], [36., -42.], [36., -18.], [24., -18.]],
                [210, 214, 218, 255],
            )?,
        ]
    } else if name.contains("beef")
        || name.contains("pork")
        || name.contains("mutton")
        || name.contains("chicken")
        || name.contains("bread")
        || name.contains("apple")
        || name.contains("flesh")
    {
        let (outer, inner) = if name.contains("bread") {
            ([212, 162, 74, 255], [242, 206, 124, 255])
        } else if name.contains("apple") {
            ([214, 46, 46, 255], [244, 108, 92, 255])
        } else if name.contains("cooked") {
            ([132, 72, 42, 255], [176, 106, 66, 255])
        } else if name.contains("flesh") {
            ([122, 142, 62, 255], [166, 98, 68, 255])
        } else {
            ([196, 62, 62, 255], [236, 134, 126, 255])
        };
        vec![
            quad(
                [[-56., -92.], [52., -112.], [64., -22.], [-44., -6.]],
                outer,
            )?,
            quad(
                [[-36., -78.], [34., -90.], [42., -34.], [-28., -24.]],
                inner,
            )?,
        ]
    } else if !name.is_empty() {
        // Render held blocks/items (crafting table, chest, furnace, planks, cobblestone, logs, dirt) as a 3D isometric cube!
        let (top, left, right) = if name.contains("crafting") {
            ([166, 120, 68, 255], [134, 92, 48, 255], [96, 64, 34, 255])
        } else if name.contains("chest") {
            ([172, 124, 58, 255], [142, 98, 42, 255], [112, 76, 32, 255])
        } else if name.contains("furnace") || name.contains("cobble") || name.contains("stone") {
            (
                [152, 156, 160, 255],
                [118, 122, 128, 255],
                [88, 92, 98, 255],
            )
        } else if name.contains("log") || name.contains("plank") {
            ([184, 144, 86, 255], [150, 114, 64, 255], [114, 84, 46, 255])
        } else if name.contains("dirt") || name.contains("grass") {
            ([96, 154, 64, 255], [136, 94, 58, 255], [102, 70, 42, 255])
        } else {
            (
                [176, 152, 112, 255],
                [138, 118, 86, 255],
                [106, 90, 64, 255],
            )
        };
        vec![
            quad([[0., -136.], [68., -102.], [0., -68.], [-68., -102.]], top)?,
            quad([[-68., -102.], [0., -68.], [0., 16.], [-68., -18.]], left)?,
            quad([[0., -68.], [68., -102.], [68., -18.], [0., 16.]], right)?,
        ]
    } else {
        vec![
            quad(
                [[-26., -10.], [16., -10.], [16., 120.], [-26., 120.]],
                palette.sleeve_lit,
            )?,
            quad(
                [[16., -10.], [32., 2.], [32., 120.], [16., 120.]],
                palette.sleeve_shade,
            )?,
            quad(
                [[-27., -26.], [17., -26.], [17., -10.], [-27., -10.]],
                palette.cuff,
            )?,
            quad(
                [[17., -26.], [33., -14.], [33., 2.], [17., -10.]],
                palette.cuff,
            )?,
            quad(
                [[-26., -80.], [16., -80.], [16., -26.], [-26., -26.]],
                palette.hand_lit,
            )?,
            quad(
                [[16., -80.], [32., -65.], [32., -14.], [16., -26.]],
                palette.hand_shade,
            )?,
            quad(
                [[-12., -64.], [2., -64.], [2., -38.], [-12., -38.]],
                palette.rune,
            )?,
        ]
    };
    frame
        .append(
            &quads,
            [
                [2. / size[0] as f32, 0., 0., 0.],
                [0., -2. / size[1] as f32, 0., 0.],
                [0., 0., 1., 0.],
                [-1., 1., 0., 1.],
            ],
        )
        .map_err(anyhow::Error::msg)
}

/// Outlines only the face currently admitted for mining, with world depth intact.
pub fn target(
    frame: &mut Frame,
    cell: [i32; 3],
    face: u8,
    eye: [f32; 3],
    view: [[f32; 4]; 4],
) -> Result<()> {
    let (axis, u, v, high) = match face {
        0 => (1, 0, 2, false),
        1 => (1, 0, 2, true),
        2 => (2, 0, 1, false),
        3 => (2, 0, 1, true),
        4 => (0, 2, 1, false),
        5 => (0, 2, 1, true),
        _ => return Ok(()),
    };
    let point = |x: f32, y: f32| {
        let mut p = std::array::from_fn(|i| cell[i] as f32 - eye[i]);
        p[axis] += if high { 1.003 } else { -0.003 };
        p[u] += x;
        p[v] += y;
        p
    };
    let strips = [
        [0., 0., 1., 0.025],
        [0., 0.975, 1., 1.],
        [0., 0.025, 0.025, 0.975],
        [0.975, 0.025, 1., 0.975],
    ];
    for [x0, y0, x1, y1] in strips {
        let quad = Quad::new(
            [point(x0, y0), point(x1, y0), point(x1, y1), point(x0, y1)],
            [255, 211, 76, 255],
        )
        .map_err(anyhow::Error::msg)?;
        frame.append(&[quad], view).map_err(anyhow::Error::msg)?;
    }
    Ok(())
}
