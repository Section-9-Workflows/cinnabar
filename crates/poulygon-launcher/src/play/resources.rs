use anyhow::{Context, Result};
use assets::carriers::startup::delivery::{DeliveryManifest, MemoryCarriers, StartupCarriers};
use launcher::install_layout::InstallLayout;
use sha2::{Digest, Sha256};

pub struct Resources {
    pub carriers: StartupCarriers,
    pub collisions: gameplay::movement::PhysicsCollisionRegistries,
    pub skin: protocol::ClientSkin,
    pub waypoint: Option<super::waypoint::Waypoint>,
    pub audio_path: std::path::PathBuf,
}

impl Resources {
    pub fn load(layout: &InstallLayout) -> Result<Self> {
        let manifest = DeliveryManifest::from_directory(&layout.compiled_assets)?;
        let carriers: Vec<_> = manifest.carriers().collect();
        let mut memory = MemoryCarriers::new(manifest)?;
        for carrier in carriers {
            memory.insert(
                carrier.name,
                std::fs::read(layout.compiled_assets.join(carrier.output))?,
            )?;
        }
        let carriers = memory.decode_startup()?;
        drop(memory);
        let records = assets::read_registry_for_protocol(
            assets::pinned_block_registry_bytes(),
            assets::active_content_registry_protocol(),
        )?;
        let collisions = gameplay::movement::PhysicsCollisionRegistries::from_decoded(
            &records,
            &carriers.physics,
        )?;
        let skins = assets::starter_skins::decode_starter_skins(&std::fs::read(
            layout.starter_skins_asset(),
        )?)?;
        let skin = skins
            .skins
            .first()
            .context("The starter skin carrier is empty")?;
        let custom_path = layout.dressing_room_dir().join("player.png");
        let custom = match std::fs::File::open(&custom_path) {
            Ok(file) => {
                let mut reader = image::ImageReader::with_format(
                    std::io::BufReader::new(file),
                    image::ImageFormat::Png,
                );
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(render_api::MAX_CLASSIC_SKIN_SIDE as u32);
                limits.max_image_height = Some(render_api::MAX_CLASSIC_SKIN_SIDE as u32);
                reader.limits(limits);
                let pixels = reader
                    .decode()
                    .context("Decode custom player skin PNG")?
                    .into_rgba8();
                let (width, height) = pixels.dimensions();
                anyhow::ensure!(
                    (width == render_api::CLASSIC_SKIN_SIDE as u32
                        || width == render_api::MAX_CLASSIC_SKIN_SIDE as u32)
                        && (height == width || height == width / 2),
                    "Custom skin must use the classic 64x32, 64x64, 128x64 or 128x128 layout"
                );
                let rgba = if height == width {
                    pixels.into_raw()
                } else {
                    render_api::expand_legacy_skin_rgba8(pixels.as_raw(), width as usize)
                };
                let id = protocol::custom_skin_id(&format!("{:x}", Sha256::digest(&rgba)));
                eprintln!("Custom classic skin loaded: {width}x{width}");
                Some((id, rgba, width))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("Read custom player skin"),
        };
        let model = if custom.is_none() && skin.slim {
            launcher::dressing_room::SkinModel::Slim
        } else {
            launcher::dressing_room::SkinModel::Classic
        };
        let has_custom = custom.is_some();
        let (id, rgba8, width) = custom.unwrap_or_else(|| {
            (
                protocol::builtin_skin_id(&skin.name),
                skin.rgba8.to_vec(),
                assets::starter_skins::STARTER_SKIN_SIDE,
            )
        });
        let skin = protocol::ClientSkin {
            id,
            rgba8,
            width,
            height: width,
            arm_size: model.arm_size().into(),
            cape: None,
            // Classic custom PNG skins use vanilla's built-in humanoid geometry (`null\n` data)
            // so 128x128 textures are never paired with a mismatched 64x64 starter geometry JSON.
            geometry: (!has_custom).then(|| protocol::ClientSkinGeometry {
                resource_patch: serde_json::json!({"geometry": {"default": model.geometry()}})
                    .to_string(),
                geometry_data: skins.geometry.into_string(),
                engine_version: render_api::DEFAULT_SKIN_GEOMETRY_ENGINE_VERSION.into(),
            }),
        };
        Ok(Self {
            carriers,
            collisions,
            skin,
            waypoint: None,
            audio_path: layout
                .compiled_assets
                .join(assets::carriers::AUDIO_BANK.output),
        })
    }
}

/// Compares server-returned pixels with the selected image without altering the roster.
pub fn report_skin(
    stream: &chunk_pipeline::WorldStream,
    selected: &protocol::ClientSkin,
    last: &mut Option<String>,
) {
    let Some(profile) = stream.authority().local_player_list_profile() else {
        return;
    };
    let report = match &profile.skin {
        protocol::PlayerSkin::Standard(skin) => {
            let digest = format!("{:x}", Sha256::digest(skin.rgba8.as_ref()));
            let selected_digest = format!("{:x}", Sha256::digest(&selected.rgba8));
            format!(
                "{}x{} pixels_match={} sha256={digest}",
                skin.width,
                skin.height,
                digest == selected_digest
                    && skin.width == selected.width
                    && skin.height == selected.height
            )
        }
        _ => "server returned an unsupported skin".into(),
    };
    if last.as_ref() != Some(&report) {
        tracing::info!(%report, "Local skin returned by server");
        eprintln!("Skin: {report}");
        *last = Some(report);
    }
}
