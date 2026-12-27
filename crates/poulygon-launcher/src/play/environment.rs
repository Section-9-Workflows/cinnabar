//! Realm time and weather drive the native sky, light and precipitation.
use anyhow::Result;
use chunk_pipeline::WorldStream;
use client_world::environment::{self, WeatherState, WorldClock};
use poulygon::{
    geometry::{Frame, Quad},
    platform::Display,
};
use render_model::{celestial, weather};
use std::time::Duration;

/// Duration of one full day at the normal tick rate.
pub(super) const WORLD_DAY: Duration = Duration::from_secs(1200);

/// Share of the day gone when night begins for survival decisions.
const NIGHTFALL: f64 = 0.515;
/// Share of the day gone when it ends.
const DAYBREAK: f64 = 0.96;

pub struct Environment {
    clock: WorldClock,
    weather: WeatherState,
    pub rain: f32,
    thunder: f32,
    pub elapsed: f64,
    pub rain_ticks: Vec<f32>,
    tick_fraction: f64,
    particles: Vec<[f32; 4]>,
    quads: Vec<Quad>,
}

impl Environment {
    /// Night, or a thunderstorm. A thunderstorm needs rain: a thunder level
    /// with no rain brings no lightning, darkening or extra spawning, and
    /// counting it kept the player shut in its refuge all day.
    pub fn prefer_refuge(&self, dimension: i32) -> bool {
        self.is_night(dimension) || (dimension == 0 && self.thunder > 0.5 && self.rain > 0.0)
    }
    /// Overworld daylight without rain: the only time zombies and skeletons
    /// burn in the open. In rain the night's undead stay alive all day.
    pub fn undead_burn(&self, dimension: i32) -> bool {
        dimension == 0 && !self.prefer_refuge(dimension) && self.rain <= 0.0
    }
    /// The last two minutes of daylight: too short for a trip from cover.
    pub fn dusk_near(&self, dimension: i32) -> bool {
        dimension == 0 && (NIGHTFALL - 0.1..NIGHTFALL).contains(&self.phase())
    }
    /// Daylight remaining before dusk, wrapping across dawn. None at night
    /// and once dusk itself has begun.
    pub fn seconds_until_dusk(&self, dimension: i32) -> Option<f32> {
        if dimension != 0 {
            return None;
        }
        let phase = self.phase();
        let dusk = NIGHTFALL - 0.1;
        if (dusk..DAYBREAK).contains(&phase) {
            return None;
        }
        Some(((dusk - phase).rem_euclid(1.) * WORLD_DAY.as_secs_f64()) as f32)
    }

    /// The first three minutes of daylight, when the night's mobs are still
    /// about.
    pub fn after_dawn(&self, dimension: i32) -> bool {
        dimension == 0 && (self.phase() - DAYBREAK).rem_euclid(1.) < 0.15
    }
    fn phase(&self) -> f64 {
        environment::visual_world_time(self.clock, self.elapsed).rem_euclid(celestial::DAY_TICKS)
            / celestial::DAY_TICKS
    }
    /// World-day phase `0..=1` used by the behavior menu.
    pub fn time_of_day(&self, dimension: i32) -> Option<f32> {
        (dimension == 0).then(|| self.phase() as f32)
    }

    /// Night by the world clock alone, without the thunderstorm
    /// clause: a caller can tell clock darkness from storm darkness.
    pub fn is_night(&self, dimension: i32) -> bool {
        dimension == 0 && (NIGHTFALL..DAYBREAK).contains(&self.phase())
    }
    pub fn new(bootstrap: protocol::WorldEnvironmentBootstrap, elapsed: f64) -> Self {
        let mut clock = WorldClock::default();
        let mut weather = WeatherState::default();
        environment::replace_session(&mut clock, &mut weather, bootstrap, elapsed);
        Self {
            clock,
            rain: weather.rain_level(),
            thunder: weather.lightning_level(),
            weather,
            elapsed,
            tick_fraction: 0.,
            rain_ticks: Vec::new(),
            particles: weather::particle_mesh(0x7261696e),
            quads: Vec::new(),
        }
    }

    pub fn control(&mut self, control: client_world::CommittedControlEvent, elapsed: f64) {
        if environment::apply_environment_control(
            control,
            &mut self.clock,
            &mut self.weather,
            elapsed,
        ) {
            tracing::info!(
                ticks = self.clock.server_time(),
                rain = self.weather.rain_level(),
                thunder = self.weather.lightning_level(),
                "Realm environment updated"
            );
        }
    }

    pub fn advance(&mut self, delta: Duration, elapsed: f64) {
        self.elapsed = elapsed;
        self.rain_ticks.clear();
        self.tick_fraction += delta.as_secs_f64();
        let tick = simulation_clock::TICK_DURATION.as_secs_f64();
        while self.tick_fraction >= tick {
            self.tick_fraction -= tick;
            self.rain = weather::approach_level(
                self.rain,
                self.weather.rain_level(),
                weather::PRECIPITATION_LEVEL_PER_TICK,
            );
            self.thunder = weather::approach_level(
                self.thunder,
                self.weather.lightning_level(),
                weather::PRECIPITATION_LEVEL_PER_TICK,
            );
            self.rain_ticks.push(self.rain);
        }
    }

    fn angle(&self) -> f32 {
        celestial::celestial_angle(environment::visual_world_time(self.clock, self.elapsed))
    }

    pub fn light(&self, dimension: i32) -> f32 {
        if dimension != 0 {
            return 1.;
        }
        celestial::lightmap_sky_darken(self.angle(), self.rain, self.thunder)
    }

    pub fn directional_light(&self, dimension: i32) -> poulygon::geometry::DirectionalLight {
        let light = self.light(dimension);
        poulygon::geometry::DirectionalLight {
            ambient: [0.46, 0.50, 0.56].map(|v| v * light),
            diffuse: [0.68, 0.62, 0.52].map(|v| v * light),
            direction: celestial::sun_direction(self.angle()),
        }
    }

    pub fn lighting(&self, display: &mut Display, dimension: i32) {
        #[cfg(target_os = "windows")]
        {
            // shortcut: the flat terrain palette still combines skylight and block light.
            let light = self.light(dimension);
            let ambient = [0.32, 0.38, 0.48].map(|v| v * light);
            let diffuse = [0.80, 0.68, 0.50].map(|v| v * light);
            display.set_lighting(ambient, diffuse, celestial::sun_direction(self.angle()));
        }
        #[cfg(not(target_os = "windows"))]
        let _ = (display, dimension);
    }

    pub fn draw(
        &mut self,
        frame: &mut Frame,
        stream: &WorldStream,
        eye: [f32; 3],
        yaw: f32,
        view: [[f32; 4]; 4],
    ) -> Result<()> {
        let dimension = stream.current_dimension();
        let light = self.light(dimension);
        let rules = &stream.runtime_assets().biome_assets().rules;
        let temperature = stream
            .camera_biome_id(eye)
            .and_then(|id| rules.binary_search_by_key(&id, |r| r.id).ok())
            .map_or(0.8, |i| rules[i].temperature());
        let sky = if dimension == 0 {
            let brightness = 0.025 + 0.975 * celestial::day_plateau(self.angle());
            celestial::storm_tint(
                celestial::sky_colour_for_temperature(temperature),
                self.rain,
                self.thunder,
            )
            .map(|v| (v * brightness * 255.).clamp(0., 255.) as u8)
        } else if dimension == 1 {
            [45, 12, 10]
        } else {
            [15, 12, 24]
        };
        frame
            .append(
                &[Quad::new(
                    [
                        [-1., -1., 0.99999],
                        [1., -1., 0.99999],
                        [1., 1., 0.99999],
                        [-1., 1., 0.99999],
                    ],
                    [sky[0], sky[1], sky[2], 255],
                )
                .map_err(anyhow::Error::msg)?],
                [
                    [1., 0., 0., 0.],
                    [0., 1., 0., 0.],
                    [0., 0., 1., 0.],
                    [0., 0., 0., 1.],
                ],
            )
            .map_err(anyhow::Error::msg)?;
        self.quads.clear();
        if dimension != 0 || self.rain <= 0. {
            return Ok(());
        }
        let (sin, cos) = yaw.to_radians().sin_cos();
        // shortcut: sparse flat streaks use shared weather rates; textured precipitation remains future work.
        for p in self.particles.iter().take((700. * self.rain) as usize) {
            let x = (p[0] - eye[0]).rem_euclid(weather::PARTICLE_BOX) - weather::PARTICLE_BOX * 0.5;
            let z = (p[2] - eye[2]).rem_euclid(weather::PARTICLE_BOX) - weather::PARTICLE_BOX * 0.5;
            let cell = [(eye[0] + x).floor() as i32, (eye[2] + z).floor() as i32];
            let Some(top) = stream.top_non_air_block_y(cell[0], cell[1]) else {
                continue;
            };
            let Some(id) = stream.camera_biome_id([
                cell[0] as f32 + 0.5,
                top as f32 + 0.5,
                cell[1] as f32 + 0.5,
            ]) else {
                continue;
            };
            let Ok(i) = rules.binary_search_by_key(&id, |r| r.id) else {
                continue;
            };
            let kind = world::weather::classify_precipitation(
                rules[i].temperature(),
                rules[i].downfall(),
                top + 1,
            );
            let (params, color) = match kind {
                world::weather::Precipitation::Rain => (weather::RAIN_PARAMS, [135., 170., 215.]),
                world::weather::Precipitation::Snow => (weather::SNOW_PARAMS, [240., 245., 255.]),
                _ => continue,
            };
            let y = (p[1] - self.elapsed as f32 * params.fall_speed * 20. - eye[1])
                .rem_euclid(weather::PARTICLE_BOX)
                - weather::PARTICLE_BOX * 0.5;
            if eye[1] + y <= top as f32 + 1. {
                continue;
            }
            let width = if kind == world::weather::Precipitation::Rain {
                0.018
            } else {
                0.06
            };
            let length = params.length;
            let dx = cos * width;
            let dz = sin * width;
            let rgb = color.map(|v| (v * (0.4 + 0.6 * light)) as u8);
            self.quads.push(
                Quad::new(
                    [
                        [x - dx, y, z - dz],
                        [x + dx, y, z + dz],
                        [x + dx, y + length, z + dz],
                        [x - dx, y + length, z - dz],
                    ],
                    [rgb[0], rgb[1], rgb[2], 255],
                )
                .map_err(anyhow::Error::msg)?,
            );
        }
        frame.append(&self.quads, view).map_err(anyhow::Error::msg)
    }

    pub fn report(&self, dimension: i32) {
        eprintln!(
            "Environment: ticks={:.0} rain={:.2} thunder={:.2} light={:.2} precipitation_quads={}",
            environment::visual_world_time(self.clock, self.elapsed),
            self.rain,
            self.thunder,
            self.light(dimension),
            self.quads.len()
        );
    }
}
