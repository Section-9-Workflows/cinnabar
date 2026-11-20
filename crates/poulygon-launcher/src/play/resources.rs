use anyhow::{Context, Result};
use assets::carriers::startup::delivery::{DeliveryManifest, MemoryCarriers, StartupCarriers};
use launcher::install_layout::InstallLayout;

pub struct Resources {
    pub carriers: StartupCarriers,
    pub collisions: gameplay::movement::PhysicsCollisionRegistries,
    pub skin: protocol::ClientSkin,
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
        let model = if skin.slim {
            launcher::dressing_room::SkinModel::Slim
        } else {
            launcher::dressing_room::SkinModel::Classic
        };
        let skin = protocol::ClientSkin {
            id: protocol::builtin_skin_id(&skin.name),
            rgba8: skin.rgba8.to_vec(),
            width: assets::starter_skins::STARTER_SKIN_SIDE,
            height: assets::starter_skins::STARTER_SKIN_SIDE,
            arm_size: model.arm_size().into(),
            cape: None,
            geometry: Some(protocol::ClientSkinGeometry {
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
        })
    }
}
