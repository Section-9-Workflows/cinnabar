//! CPU-only "what the bot sees" keyframes for the headless client.
//!
//! Both views are built from the client's own published world state: no GPU,
//! no display and no server-side cooperation. `Keyframer` enforces the
//! contract's rate and serialized-size bounds and drops views before a frame
//! can exceed them. Nothing here runs unless `POULYGON_KEYFRAMES=1`.

use chunk_pipeline::WorldStream;
use client_world::ActorSnapshot;
use gameplay::movement::PhysicsCollisionRegistries;
use image::{ImageBuffer, Rgb};

/// Serialized message budget from the keyframe contract.
const MAX_BYTES: usize = 96 * 1024;
/// Minimum wall time between periodic frames and between any two frames.
const PERIODIC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);
const MIN_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Periodic,
    Death,
    Damage,
    Objective,
    Placed,
    Respawn,
    Manual,
}

impl Trigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Periodic => "periodic",
            Self::Death => "death",
            Self::Damage => "damage",
            Self::Objective => "objective",
            Self::Placed => "placed",
            Self::Respawn => "respawn",
            Self::Manual => "manual",
        }
    }

    /// Event triggers may pre-empt the periodic schedule; a periodic frame may not.
    fn is_event(self) -> bool {
        self != Self::Periodic
    }
}

/// Snapshot of the pose and presentation facts a keyframe draws.
pub struct ViewInput<'a> {
    pub stream: &'a WorldStream,
    pub collisions: &'a PhysicsCollisionRegistries,
    pub feet: [f32; 3],
    pub yaw_deg: f32,
    pub pitch_deg: f32,
    pub health: f32,
    pub objective: &'a str,
    pub goal: Option<[f32; 3]>,
    pub home: Option<[f32; 3]>,
    pub death: Option<[f32; 3]>,
    pub actors: Vec<&'a ActorSnapshot>,
}

/// Tracks capture timing so the client never emits more frames than allowed.
#[derive(Default)]
pub struct Keyframer {
    last_any: Option<web_time::Instant>,
    last_periodic: Option<web_time::Instant>,
    last_trigger: Option<Trigger>,
    last_damage: Option<u64>,
    last_objective: Option<String>,
}

impl Keyframer {
    /// Whether this process opted into keyframe capture.
    pub fn enabled() -> bool {
        std::env::var_os("POULYGON_KEYFRAMES").is_some_and(|v| v == "1")
    }

    /// Decides whether a frame should be captured now and which trigger to
    /// label it with, updating rate state. `now` comes from the game loop,
    /// never from a clock inside this module.
    ///
    /// The caller supplies a preferred event trigger plus the raw signals.
    /// An event fires when its signal is fresh; otherwise a periodic frame
    /// fires at most once a minute. No more than two frames per minute pass.
    pub fn should_capture(
        &mut self,
        now: web_time::Instant,
        preferred: Trigger,
        damage: Option<u64>,
        objective: &str,
    ) -> Option<Trigger> {
        if let Some(last) = self.last_any {
            if now.duration_since(last) < MIN_INTERVAL {
                return None;
            }
        }
        let objective_changed = self.last_objective.as_deref() != Some(objective);
        let damage_fresh = damage.is_some() && self.last_damage != damage;
        let trigger = if preferred != Trigger::Periodic
            && (preferred == Trigger::Damage && damage_fresh
                || preferred == Trigger::Objective && objective_changed
                || !matches!(preferred, Trigger::Damage | Trigger::Objective)
                    && self.last_trigger != Some(preferred))
        {
            Some(preferred)
        } else if damage_fresh {
            Some(Trigger::Damage)
        } else if objective_changed {
            Some(Trigger::Objective)
        } else if self
            .last_periodic
            .is_none_or(|last| now.duration_since(last) >= PERIODIC_INTERVAL)
        {
            Some(Trigger::Periodic)
        } else {
            None
        }?;
        self.last_any = Some(now);
        if trigger.is_event() {
            self.last_trigger = Some(trigger);
        } else {
            self.last_trigger = None;
            self.last_periodic = Some(now);
        }
        if trigger == Trigger::Damage || damage_fresh {
            self.last_damage = damage;
        }
        if objective_changed {
            self.last_objective = Some(objective.to_owned());
        }
        Some(trigger)
    }

    /// Builds a contract-shaped message. Event frames keep both views when
    /// they fit; an oversized frame drops `firstperson` before `topdown`.
    pub fn capture(
        &self,
        session: &str,
        seq: u64,
        epoch: &str,
        captured_at: f64,
        trigger: Trigger,
        input: &ViewInput<'_>,
    ) -> Option<serde_json::Value> {
        let topdown = topdown_svg(input);
        let mut firstperson = firstperson_png(input);
        let mut views = Vec::with_capacity(2);
        views.push(serde_json::json!({
            "name": "topdown",
            "mime": "image/svg+xml",
            "data": topdown,
        }));
        if let Some(png) = firstperson.take() {
            views.push(serde_json::json!({
                "name": "firstperson",
                "mime": "image/png",
                "encoding": "base64",
                "w": FP_W,
                "h": FP_H,
                "data": png,
            }));
        }
        let mut message = serde_json::json!({
            "kind": "keyframe",
            "v": 1,
            "session": session,
            "seq": seq,
            "epoch": epoch,
            "captured_at": captured_at,
            "trigger": trigger.as_str(),
            "position": [input.feet[0], input.feet[1], input.feet[2]],
            "yaw": input.yaw_deg,
            "pitch": input.pitch_deg,
            "health": input.health,
            "objective": input.objective,
            "views": views,
        });
        if serde_json::to_vec(&message).is_ok_and(|v| v.len() > MAX_BYTES) {
            // Drop the raycast first; the top-down map carries the scene.
            message["views"] = serde_json::json!([
                {"name": "topdown", "mime": "image/svg+xml", "data": topdown}
            ]);
            if serde_json::to_vec(&message).is_ok_and(|v| v.len() > MAX_BYTES) {
                // Last resort: a coarse top-down map still fits well below 96 KB.
                message["views"] = serde_json::json!([
                    {"name": "topdown", "mime": "image/svg+xml", "data": coarse_topdown_svg(input)}
                ]);
            }
        }
        serde_json::to_vec(&message)
            .ok()
            .filter(|v| v.len() <= MAX_BYTES)
            .map(|_| message)
    }
}

/// Number of blocks sampled in each direction around the player.
const RADIUS: i32 = 24;
/// Raycast frame size (small enough to stay well below the size budget).
const FP_W: u32 = 192;
const FP_H: u32 = 108;

fn block_id(stream: &WorldStream, p: [i32; 3]) -> Option<u32> {
    let section = stream
        .collision_store()
        .sub_chunk_ref(world::SubChunkKey::new(
            stream.current_dimension(),
            p[0] >> 4,
            p[1] >> 4,
            p[2] >> 4,
        ))?;
    section.runtime_id(
        0,
        (p[0] & 15) as u8,
        (p[1] & 15) as u8,
        (p[2] & 15) as u8,
    )
}

fn name<'a>(
    stream: &WorldStream,
    collisions: &'a PhysicsCollisionRegistries,
    p: [i32; 3],
) -> Option<&'a str> {
    let internal = block_id(stream, p)?;
    let sequential = match stream.network_id_mode() {
        assets::NetworkIdMode::Sequential => internal,
        assets::NetworkIdMode::Hashed => stream.runtime_assets().sequential_id_for_hash(internal)?,
    };
    collisions.block_identifier(assets::NetworkIdMode::Sequential, sequential)
}

fn is_air(id: &str) -> bool {
    id == "minecraft:air" || id == "minecraft:cave_air" || id == "minecraft:void_air"
}

/// Maps a block identifier onto a small stable palette. Height is applied as a
/// brightness multiplier when the SVG is assembled, so one colour serves both.
fn block_colour(id: &str) -> [u8; 3] {
    let id = id.strip_prefix("minecraft:").unwrap_or(id);
    if id.contains("water") || id.contains("sea_lantern") {
        return [58, 110, 196];
    }
    if id.contains("lava") || id.contains("fire") {
        return [232, 96, 32];
    }
    if id.contains("wood") || id.contains("log") || id.contains("planks") {
        return [150, 106, 62];
    }
    if id.contains("leaves") || id.contains("grass") || id.contains("vine") || id == "fern" {
        return [66, 140, 62];
    }
    if id.contains("sand") || id.contains("gravel") {
        return [206, 188, 132];
    }
    if id.contains("stone") || id.contains("cobble") || id.contains("deepslate") {
        return [112, 118, 126];
    }
    if id.contains("dirt") || id.contains("soil") || id.contains("mud") {
        return [116, 84, 58];
    }
    if id.contains("wool") || id.contains("bed") || id.contains("carpet") {
        return [196, 92, 108];
    }
    if id.contains("glass") || id.contains("ice") {
        return [166, 214, 232];
    }
    if id.contains("ore") || id.contains("diamond") || id.contains("gold") {
        return [214, 186, 76];
    }
    if id.contains("torch") || id.contains("lantern") || id.contains("glow") {
        return [244, 216, 96];
    }
    if id.contains("brick") || id.contains("terracotta") {
        return [172, 92, 72];
    }
    [146, 142, 138]
}

/// Highest non-air block at or below `from_y`, searching at most 64 cells.
fn top_block(
    stream: &WorldStream,
    collisions: &PhysicsCollisionRegistries,
    x: i32,
    z: i32,
    from_y: i32,
) -> Option<i32> {
    (0..64)
        .map(|depth| from_y - depth)
        .find(|&y| name(stream, collisions, [x, y, z]).is_some_and(|id| !is_air(id)))
}

fn colour_hex([r, g, b]: [u8; 3], shade: f32) -> String {
    let c = |v: u8| -> u8 { ((f32::from(v) * shade).clamp(0., 255.)) as u8 };
    format!("#{:02x}{:02x}{:02x}", c(r), c(g), c(b))
}

fn entity_markers(input: &ViewInput<'_>) -> String {
    let mut out = String::new();
    for actor in &input.actors {
        let dx = actor.position[0] - input.feet[0];
        let dz = actor.position[2] - input.feet[2];
        if dx.abs() > RADIUS as f32 || dz.abs() > RADIUS as f32 {
            continue;
        }
        let px = RADIUS as f32 + dx + 0.5;
        let py = RADIUS as f32 + dz + 0.5;
        let player = actor.runtime_id == input.stream.local_player_runtime_id();
        let colour = if player { "#ff4f6d" } else { "#ffd23f" };
        out.push_str(&format!(
            "<circle cx=\"{px:.1}\" cy=\"{py:.1}\" r=\"1.4\" fill=\"{colour}\" stroke=\"#101018\" stroke-width=\".3\"/>"
        ));
    }
    out
}

fn site_markers(out: &mut String, input: &ViewInput<'_>) {
    let project = |point: [f32; 3]| -> (f32, f32) {
        (
            RADIUS as f32 + point[0] - input.feet[0] + 0.5,
            RADIUS as f32 + point[2] - input.feet[2] + 0.5,
        )
    };
    if let Some(home) = input.home {
        let (x, y) = project(home);
        if (0. ..(2 * RADIUS) as f32).contains(&x) && (0. ..(2 * RADIUS) as f32).contains(&y) {
            out.push_str(&format!(
                "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"1.4\" height=\"1.4\" fill=\"none\" stroke=\"#64d2ff\" stroke-width=\".4\"><title>home</title></rect>"
            ));
        }
    }
    if let Some(death) = input.death {
        let (x, y) = project(death);
        if (0. ..(2 * RADIUS) as f32).contains(&x) && (0. ..(2 * RADIUS) as f32).contains(&y) {
            out.push_str(&format!(
                "<path d=\"M{x:.1} {y:.1} l1.2 1.2 m0 -1.2 l-1.2 1.2\" stroke=\"#ff5c5c\" stroke-width=\".5\"><title>death</title></path>"
            ));
        }
    }
    if let Some(goal) = input.goal {
        let (x, y) = project(goal);
        if (0. ..(2 * RADIUS) as f32).contains(&x) && (0. ..(2 * RADIUS) as f32).contains(&y) {
            out.push_str(&format!(
                "<circle cx=\"{x:.1}\" cy=\"{y:.1}\" r=\"1.1\" fill=\"none\" stroke=\"#ffe066\" stroke-width=\".4\"><title>goal</title></circle>"
            ));
        }
    }
}

fn topdown_svg(input: &ViewInput<'_>) -> String {
    let center_y = input.feet[1].floor() as i32;
    let base_x = input.feet[0].floor() as i32;
    let base_z = input.feet[2].floor() as i32;
    let mut out = String::with_capacity(16 * 1024);
    out.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 {s} {s}\" width=\"{s}\" height=\"{s}\" shape-rendering=\"crispEdges\">",
        s = 2 * RADIUS
    ));
    out.push_str("<rect width=\"48\" height=\"48\" fill=\"#161620\"/>");
    // Group horizontal runs by colour into one path per shade: 48x48 full
    // detail stays far below the 96 KB message budget so the PNG survives.
    let mut paths: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (zi, z) in (-RADIUS..RADIUS).enumerate() {
        let row: Vec<Option<String>> = (-RADIUS..RADIUS)
            .map(|x| {
                top_block(
                    input.stream,
                    input.collisions,
                    base_x + x,
                    base_z + z,
                    center_y + 4,
                )
                .and_then(|y| {
                    let shade = (1.0 + (y - center_y) as f32 * 0.06).clamp(0.55, 1.6);
                    name(input.stream, input.collisions, [base_x + x, y, base_z + z])
                        .map(|id| colour_hex(block_colour(id), shade))
                })
            })
            .collect();
        let mut xi = 0;
        while xi < row.len() {
            let cell = &row[xi];
            let mut run = 1;
            while xi + run < row.len() && &row[xi + run] == cell {
                run += 1;
            }
            if let Some(colour) = cell {
                paths
                    .entry(colour.clone())
                    .or_default()
                    .push_str(&format!("M{xi} {zi}h{run}v1h-{run}z"));
            }
            xi += run;
        }
    }
    for (colour, d) in paths {
        out.push_str(&format!("<path fill=\"{colour}\" d=\"{d}\"/>"));
    }
    site_markers(&mut out, input);
    out.push_str(&entity_markers(input));
    // Player triangle points along yaw; yaw 0 faces +Z in Bedrock.
    let cx = RADIUS as f32 + 0.5;
    let cy = RADIUS as f32 + 0.5;
    let (sin, cos) = input.yaw_deg.to_radians().sin_cos();
    let tip = (cx + sin, cy + cos);
    let left = (cx - cos * 0.8 - sin * 0.5, cy + sin * 0.8 - cos * 0.5);
    let right = (cx + cos * 0.8 - sin * 0.5, cy - sin * 0.8 - cos * 0.5);
    out.push_str(&format!(
        "<polygon points=\"{:.2},{:.2} {:.2},{:.2} {:.2},{:.2}\" fill=\"#ff4f6d\" stroke=\"#fff\" stroke-width=\".2\"><title>player</title></polygon>",
        tip.0, tip.1, left.0, left.1, right.0, right.1
    ));
    out.push_str("</svg>");
    out
}

fn coarse_topdown_svg(input: &ViewInput<'_>) -> String {
    // 2x2 block cells; same scene, a quarter of the rectangles.
    let center_y = input.feet[1].floor() as i32;
    let mut out = String::with_capacity(6 * 1024);
    out.push_str("<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 48 48\" width=\"48\" height=\"48\" shape-rendering=\"crispEdges\"><rect width=\"48\" height=\"48\" fill=\"#161620\"/>");
    for z in (-RADIUS..RADIUS).step_by(2) {
        for x in (-RADIUS..RADIUS).step_by(2) {
            let top = top_block(
                input.stream,
                input.collisions,
                input.feet[0].floor() as i32 + x,
                input.feet[2].floor() as i32 + z,
                center_y + 4,
            );
            let colour = top
                .and_then(|y| {
                    name(
                        input.stream,
                        input.collisions,
                        [
                            input.feet[0].floor() as i32 + x,
                            y,
                            input.feet[2].floor() as i32 + z,
                        ],
                    )
                    .map(block_colour)
                })
                .unwrap_or([22, 22, 32]);
            out.push_str(&format!(
                "<rect x=\"{}\" y=\"{}\" width=\"2\" height=\"2\" fill=\"{}\"/>",
                x + RADIUS,
                z + RADIUS,
                colour_hex(colour, 1.0)
            ));
        }
    }
    out.push_str(&format!(
        "<circle cx=\"24\" cy=\"24\" r=\"2\" fill=\"#ff4f6d\"/>"
    ));
    out.push_str("</svg>");
    out
}

/// Distance-fogged colour: nearer block faces keep their palette colour, far
/// faces fade to the sky tint.
fn fog(colour: [u8; 3], distance: f32, max: f32) -> [u8; 3] {
    let t = (distance / max).clamp(0., 1.).powi(2);
    let sky = [24., 30., 44.];
    std::array::from_fn(|i| {
        ((f32::from(colour[i]) * (1. - t) + sky[i] * t).clamp(0., 255.)) as u8
    })
}

fn firstperson_png(input: &ViewInput<'_>) -> Option<String> {
    let mut image = ImageBuffer::<Rgb<u8>, Vec<u8>>::new(FP_W, FP_H);
    let yaw = input.yaw_deg.to_radians();
    let pitch = input.pitch_deg.to_radians();
    let eye = [input.feet[0], input.feet[1] + 1.62, input.feet[2]];
    let forward = [
        -yaw.sin() * pitch.cos(),
        pitch.sin(),
        yaw.cos() * pitch.cos(),
    ];
    let right = [yaw.cos(), 0., yaw.sin()];
    let up = [
        forward[1] * right[2] - forward[2] * right[1],
        forward[2] * right[0] - forward[0] * right[2],
        forward[0] * right[1] - forward[1] * right[0],
    ];
    let fov = 1.15_f32;
    let max_distance = 48_f32;
    for py in 0..FP_H {
        let sy = ((py as f32 + 0.5) / FP_H as f32 * 2. - 1.) * fov;
        for px in 0..FP_W {
            let sx = ((px as f32 + 0.5) / FP_W as f32 * 2. - 1.) * fov * (FP_W as f32 / FP_H as f32);
            let dir = [
                forward[0] + right[0] * sx + up[0] * sy,
                forward[1] + right[1] * sx + up[1] * sy,
                forward[2] + right[2] * sx + up[2] * sy,
            ];
            // Amanatides-Woo traversal over the published block grid.
            let mut cell = eye.map(|v| v.floor() as i32);
            let step = dir.map(|d| if d > 0. { 1_i32 } else { -1_i32 });
            let inv = dir.map(|d| if d.abs() < 1e-6 { f32::INFINITY } else { 1. / d.abs() });
            let mut t_max: [f32; 3] = std::array::from_fn(|i| {
                if step[i] > 0 {
                    (cell[i] as f32 + 1. - eye[i]) * inv[i]
                } else {
                    (eye[i] - cell[i] as f32) * inv[i]
                }
            });
            let mut hit: Option<[u8; 3]> = None;
            let mut distance = 0.;
            for _ in 0..128 {
                if distance > max_distance {
                    break;
                }
                if let Some(id) = name(input.stream, input.collisions, cell) {
                    if !is_air(id) {
                        hit = Some(block_colour(id));
                        break;
                    }
                }
                let axis = if t_max[0] < t_max[1] && t_max[0] < t_max[2] {
                    0
                } else if t_max[1] < t_max[2] {
                    1
                } else {
                    2
                };
                distance = t_max[axis];
                cell[axis] += step[axis];
                t_max[axis] += inv[axis];
            }
            let colour = hit
                .map(|c| fog(c, distance, max_distance))
                .unwrap_or([24, 30, 44]);
            image.put_pixel(px, py, Rgb(colour));
        }
    }
    // Entity markers: nearest actors directly ahead, drawn as coloured dots.
    for actor in &input.actors {
        if actor.runtime_id == input.stream.local_player_runtime_id() {
            continue;
        }
        let dx = actor.position[0] - eye[0];
        let dy = actor.position[1] + 0.9 - eye[1];
        let dz = actor.position[2] - eye[2];
        let depth = dx * forward[0] + dy * forward[1] + dz * forward[2];
        if depth <= 0. || depth > max_distance {
            continue;
        }
        let sx = (dx * right[0] + dy * right[1] + dz * right[2]) / depth;
        let sy = (dx * up[0] + dy * up[1] + dz * up[2]) / depth;
        let px = ((sx / fov / (FP_W as f32 / FP_H as f32) + 1.) * 0.5 * FP_W as f32) as i32;
        let py = ((sy / fov + 1.) * 0.5 * FP_H as f32) as i32;
        let colour = if actor.entity_fact.native_class.identifier() == Some("minecraft:player") {
            [255, 79, 109]
        } else {
            [255, 210, 63]
        };
        if px >= 2 && py >= 2 && px + 2 < FP_W as i32 && py + 2 < FP_H as i32 {
            for oy in -2..=2 {
                for ox in -2..=2 {
                    if ox * ox + oy * oy <= 4 {
                        image.put_pixel((px + ox) as u32, (py + oy) as u32, Rgb(colour));
                    }
                }
            }
        }
    }
    let mut bytes = Vec::with_capacity(8 * 1024);
    use image::ImageEncoder;
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image.as_raw(),
            FP_W,
            FP_H,
            image::ExtendedColorType::Rgb8,
        )
        .ok()?;
    use base64::Engine as _;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}
