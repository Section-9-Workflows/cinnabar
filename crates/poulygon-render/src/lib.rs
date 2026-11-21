//! Abstract terrain presentation using Cinnabar meshes and Poulygon colored geometry.
mod liquids;
mod models;
mod palette;
mod scene;
mod surfaces;
mod terrain;

pub use palette::Palette;
pub use scene::TerrainScene;
pub use terrain::{TerrainMesh, UnsupportedGeometry};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("native terrain upload: {0}")]
    Upload(String),
    #[error("material {0} has no readable texture layer")]
    MissingMaterial(u32),
    #[error("cube geometry and lighting have different lengths")]
    LightingLength,
    #[error("invalid terrain geometry: {0}")]
    Geometry(&'static str),
}
