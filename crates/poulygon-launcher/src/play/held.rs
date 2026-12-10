//! First-person hand and sword silhouettes driven by the shared swing clock and player skin.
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
        // Classic right-arm front lies at u=44..48/64, v=20..32/64 (overlay at v=36..48/64).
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
    let sword_tier = held_item.filter(|name| name.ends_with(" sword"));
    let quads = if let Some(name) = sword_tier {
        let (blade_lit, blade_shade, guard) = if name.contains("diamond") {
            ([94, 240, 228, 255], [40, 172, 168, 255], [233, 181, 73, 255])
        } else if name.contains("netherite") {
            ([96, 86, 102, 255], [56, 48, 62, 255], [233, 181, 73, 255])
        } else if name.contains("iron") {
            ([224, 236, 246, 255], [140, 162, 182, 255], [233, 181, 73, 255])
        } else if name.contains("stone") {
            ([166, 170, 174, 255], [108, 112, 118, 255], [182, 146, 78, 255])
        } else {
            ([168, 128, 76, 255], [116, 84, 46, 255], [140, 102, 52, 255])
        };
        vec![
            quad([[-9., 8.], [9., 8.], [9., 65.], [-9., 65.]], [66, 42, 36, 255])?,
            quad([[-13., 57.], [13., 57.], [13., 70.], [-13., 70.]], guard)?,
            quad([[-16., -5.], [-16., -202.], [0., -225.], [0., -5.]], blade_lit)?,
            quad([[0., -5.], [0., -225.], [16., -202.], [16., -5.]], blade_shade)?,
            quad([[-35., -9.], [35., -9.], [35., 9.], [-35., 9.]], guard)?,
        ]
    } else {
        vec![
            quad([[-26., -10.], [16., -10.], [16., 120.], [-26., 120.]], palette.sleeve_lit)?,
            quad([[16., -10.], [32., 2.], [32., 120.], [16., 120.]], palette.sleeve_shade)?,
            quad([[-27., -26.], [17., -26.], [17., -10.], [-27., -10.]], palette.cuff)?,
            quad([[17., -26.], [33., -14.], [33., 2.], [17., -10.]], palette.cuff)?,
            quad([[-26., -80.], [16., -80.], [16., -26.], [-26., -26.]], palette.hand_lit)?,
            quad([[16., -80.], [32., -65.], [32., -14.], [16., -26.]], palette.hand_shade)?,
            quad([[-12., -64.], [2., -64.], [2., -38.], [-12., -38.]], palette.rune)?,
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
