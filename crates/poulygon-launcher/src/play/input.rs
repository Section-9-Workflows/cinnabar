#[cfg(unix)]
use anyhow::ensure;
use anyhow::{Context, Result};
use poulygon::input::Device;
use semantic_input::{ActionPhase, MovementButtons};
use std::time::Duration;

pub struct Input {
    devices: Vec<Device>,
    previous: [bool; 3],
    pub jump: ActionPhase,
    pub attack: ActionPhase,
    pub interact: bool,
    pub sprint: ActionPhase,
    pub sneak: ActionPhase,
    pub buttons: MovementButtons,
    pub movement: [f32; 2],
    pub look: [f32; 2],
    pub quit: bool,
    pub escape_pressed: bool,
    pub hotbar: Option<u8>,
    pub scroll: i32,
}

impl Input {
    /// Device-less input for headless runs: autonomy writes movement, buttons
    /// and actions into this state exactly as it does for console input.
    pub fn headless() -> Self {
        Self {
            devices: Vec::new(),
            previous: [false; 3],
            jump: Default::default(),
            attack: Default::default(),
            interact: false,
            sprint: Default::default(),
            sneak: Default::default(),
            buttons: Default::default(),
            movement: [0.0; 2],
            look: [0.0; 2],
            quit: false,
            escape_pressed: false,
            hotbar: None,
            scroll: 0,
        }
    }

    pub fn open() -> Result<Self> {
        #[cfg(unix)]
        let devices = {
            let mut paths = std::collections::BTreeSet::new();
            for entry in
                std::fs::read_dir("/dev/input/by-path").context("Find console input devices")?
            {
                let entry = entry?;
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if name.ends_with("event-kbd") || name.ends_with("event-mouse") {
                    paths.insert(entry.path().canonicalize()?);
                }
            }
            ensure!(
                !paths.is_empty(),
                "No console keyboard or pointer was found"
            );
            let devices = paths.iter().map(|path| Device::open(path).with_context(|| format!("Open {}; grant the logged-in user device access, do not run the game as root", path.display()))).collect::<Result<Vec<_>>>()?;
            devices
        };
        #[cfg(windows)]
        let devices =
            vec![Device::open(std::path::Path::new("window")).context("Open window input")?];
        Ok(Self {
            devices,
            previous: [false; 3],
            jump: Default::default(),
            attack: Default::default(),
            interact: false,
            sprint: Default::default(),
            sneak: Default::default(),
            buttons: Default::default(),
            movement: [0.0; 2],
            look: [0.0; 2],
            quit: false,
            escape_pressed: false,
            hotbar: None,
            scroll: 0,
        })
    }

    pub fn poll(&mut self, delta: Duration, text_focused: bool) -> Result<()> {
        self.attack = ActionPhase::default();
        self.interact = false;
        self.look = [0.0; 2];
        self.hotbar = None;
        self.escape_pressed = false;
        self.scroll = 0;
        for device in &mut self.devices {
            while let Some(event) = device.read()? {
                if event.kind == 1 && event.value == 1 && event.code == 1 {
                    self.escape_pressed = true;
                }
                if event.kind == 1 && event.value == 1 && (2..=10).contains(&event.code) {
                    self.hotbar = Some((event.code - 2) as u8);
                }
                if event.kind == 1 && event.code == 272 {
                    self.attack.pressed |= event.value == 1;
                    self.attack.released |= event.value == 0;
                }
                if event.kind == 1 && event.code == 273 && event.value == 1 {
                    self.interact = true;
                }
                if event.kind == 2 {
                    match event.code {
                        0 => self.look[0] += event.value as f32 * 0.15,
                        1 => self.look[1] += event.value as f32 * 0.15,
                        8 => self.scroll -= event.value.signum(),
                        _ => {}
                    }
                }
            }
        }
        // Linux input-event-codes.h assigns these physical key codes as stable UAPI.
        let held = |key| self.devices.iter().any(|device| device.held(key));
        self.attack.held = held(272);
        self.quit = self.escape_pressed && !text_focused;
        self.buttons = MovementButtons {
            forward: held(17),
            backward: held(31),
            left: held(30),
            right: held(32),
        };
        self.movement = semantic_input::clamp_movement_vector([
            (self.buttons.right as u8 as f32) - (self.buttons.left as u8 as f32),
            (self.buttons.forward as u8 as f32) - (self.buttons.backward as u8 as f32),
        ]);
        self.look[0] +=
            ((held(106) as u8 as f32) - (held(105) as u8 as f32)) * 90.0 * delta.as_secs_f32();
        self.look[1] +=
            ((held(108) as u8 as f32) - (held(103) as u8 as f32)) * 90.0 * delta.as_secs_f32();
        let current = [held(57), held(29) || held(97), held(42) || held(54)];
        let phase = |i: usize| ActionPhase {
            pressed: current[i] && !self.previous[i],
            held: current[i],
            released: !current[i] && self.previous[i],
        };
        self.jump = phase(0);
        self.sprint = phase(1);
        self.sneak = phase(2);
        self.previous = current;
        if text_focused {
            self.buttons = Default::default();
            self.movement = [0.; 2];
            self.look = [0.; 2];
            self.attack = Default::default();
            self.interact = false;
            self.jump = Default::default();
            self.sprint = Default::default();
            self.sneak = Default::default();
            self.hotbar = None;
            self.scroll = 0;
        }
        Ok(())
    }
}
