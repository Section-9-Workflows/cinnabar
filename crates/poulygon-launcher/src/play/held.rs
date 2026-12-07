//! First-person hand and sword silhouettes driven by the shared swing clock.
use anyhow::Result;
use poulygon::geometry::{Frame, Quad};

pub fn draw(
    frame: &mut Frame,
    size: [u32; 2],
    bottom: f32,
    progress: f32,
    sword: bool,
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
    let quads = if sword {
        vec![
            quad(
                [[-9., 8.], [9., 8.], [9., 65.], [-9., 65.]],
                [66, 42, 36, 255],
            )?,
            quad(
                [[-13., 57.], [13., 57.], [13., 70.], [-13., 70.]],
                [233, 181, 73, 255],
            )?,
            quad(
                [[-16., -5.], [-16., -202.], [0., -225.], [0., -5.]],
                [210, 231, 244, 255],
            )?,
            quad(
                [[0., -5.], [0., -225.], [16., -202.], [16., -5.]],
                [111, 154, 180, 255],
            )?,
            quad(
                [[-35., -9.], [35., -9.], [35., 9.], [-35., 9.]],
                [233, 181, 73, 255],
            )?,
        ]
    } else {
        vec![
            quad(
                [[-26., -24.], [16., -24.], [16., 120.], [-26., 120.]],
                [35, 72, 90, 255],
            )?,
            quad(
                [[16., -24.], [32., -12.], [32., 120.], [16., 120.]],
                [18, 41, 57, 255],
            )?,
            quad(
                [[-26., -80.], [16., -80.], [16., -24.], [-26., -24.]],
                [206, 160, 115, 255],
            )?,
            quad(
                [[16., -80.], [32., -65.], [32., -12.], [16., -24.]],
                [143, 103, 77, 255],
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
