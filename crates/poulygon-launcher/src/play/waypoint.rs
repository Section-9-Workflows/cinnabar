//! An optional local waypoint; the server still owns movement and spawn positions.
use anyhow::{Context, Result};
use poulygon::geometry::{Frame, Quad};

#[derive(Clone)]
pub struct Waypoint {
    position: [f32; 3],
    dimension: i32,
    label: String,
}

impl Waypoint {
    pub fn load(path: &std::path::Path) -> Result<Option<Self>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).context("Read waypoint"),
        };
        anyhow::ensure!(bytes.len() <= 4096, "Waypoint file is too large");
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let axes = value["position"]
            .as_array()
            .context("Waypoint needs position [x,y,z]")?;
        anyhow::ensure!(axes.len() == 3, "Waypoint needs three coordinates");
        let mut position = [0.; 3];
        for (axis, value) in position.iter_mut().zip(axes) {
            let number = value
                .as_f64()
                .context("Waypoint coordinates must be numbers")?;
            anyhow::ensure!(
                number.is_finite() && number.abs() <= 30_000_000.,
                "Waypoint coordinate out of range"
            );
            *axis = number as f32;
        }
        let dimension = i32::try_from(
            value["dimension"]
                .as_i64()
                .context("Waypoint needs dimension")?,
        )?;
        let label = value["label"].as_str().unwrap_or("Waypoint");
        anyhow::ensure!(
            label.chars().count() <= 32 && !label.chars().any(char::is_control),
            "Invalid waypoint label"
        );
        Ok(Some(Self {
            position,
            dimension,
            label: label.into(),
        }))
    }

    pub fn describe(&self, feet: [f32; 3], dimension: i32) -> String {
        if dimension != self.dimension {
            return format!("{}: other dimension", self.label);
        }
        let [dx, dy, dz] = std::array::from_fn(|i| self.position[i] - feet[i]);
        let ground = dx.hypot(dz);
        let distance = ground.hypot(dy);
        format!("{} {distance:.0}m {dy:+.0}y", self.label)
    }

    pub fn draw(
        &self,
        frame: &mut Frame,
        size: [u32; 2],
        feet: [f32; 3],
        yaw: f32,
        dimension: i32,
    ) -> Result<()> {
        if dimension != self.dimension {
            return Ok(());
        }
        let dx = self.position[0] - feet[0];
        let dz = self.position[2] - feet[2];
        let distance = dx.hypot(dz);
        if distance < 1. {
            return Ok(());
        }
        let (sin, cos) = yaw.to_radians().sin_cos();
        let direction = [
            (-cos * dx - sin * dz) / distance,
            -(-sin * dx + cos * dz) / distance,
        ];
        let center = [size[0] as f32 - 70., 70.];
        let point = |across: f32, along: f32| {
            [
                center[0] - direction[1] * across + direction[0] * along,
                center[1] + direction[0] * across + direction[1] * along,
                -0.999,
            ]
        };
        let quads = [
            Quad::new(
                [
                    point(-4., -22.),
                    point(4., -22.),
                    point(4., 6.),
                    point(-4., 6.),
                ],
                [255, 220, 70, 255],
            )
            .map_err(anyhow::Error::msg)?,
            Quad::new(
                [
                    point(-15., 4.),
                    point(0., 27.),
                    point(15., 4.),
                    point(15., 4.),
                ],
                [255, 220, 70, 255],
            )
            .map_err(anyhow::Error::msg)?,
        ];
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
}
