use std::collections::BTreeMap;

use chunk_pipeline::{WorldMeshChange, WorldStream};
use poulygon::geometry::Frame;
use render_api::PublicationPermit;
use web_time::Instant;
use world::SubChunkKey;

use crate::{Error, Palette, TerrainMesh};

struct Publication {
    generation: u64,
    dirty_since: Instant,
    _permit: Option<PublicationPermit>,
}

/// Keeps converted terrain until its source publishes a replacement or removal.
/// Create a new scene when the session, dimension, or active assets change.
pub struct TerrainScene {
    dimension: i32,
    #[cfg(feature = "native")]
    origin: Option<[f64; 3]>,
    visible_meshes: usize,
    meshes: BTreeMap<SubChunkKey, TerrainMesh>,
    pending: BTreeMap<SubChunkKey, Publication>,
    palette: Palette,
    patterned: bool,
    bytes: usize,
    capacity: usize,
    prepared: bool,
    cave_rebuild: chunk_pipeline::CaveVisibilityRebuild,
    cave_scratch: chunk_pipeline::CaveVisibilityScratch,
    visible: chunk_pipeline::CaveVisibleSet,
    next_visible: chunk_pipeline::CaveVisibleSet,
}

impl TerrainScene {
    pub fn new(dimension: i32, palette: Palette, patterned: bool, capacity_bytes: usize) -> Self {
        Self {
            dimension,
            #[cfg(feature = "native")]
            origin: None,
            visible_meshes: 0,
            meshes: BTreeMap::new(),
            pending: BTreeMap::new(),
            palette,
            patterned,
            bytes: 0,
            capacity: capacity_bytes,
            prepared: false,
            cave_rebuild: Default::default(),
            cave_scratch: Default::default(),
            visible: Default::default(),
            next_visible: Default::default(),
        }
    }

    /// Rejects a publication intact so its owner can retain or return it to the stream.
    /// An unsupported replacement leaves the previous geometry untouched.
    #[allow(clippy::result_large_err)]
    pub fn apply(
        &mut self,
        change: WorldMeshChange,
        stream: &WorldStream,
    ) -> Result<(), (Error, WorldMeshChange)> {
        let key = match &change {
            WorldMeshChange::Upsert { key, .. } | WorldMeshChange::Remove { key, .. } => *key,
        };
        if key.dimension != self.dimension {
            return Err((
                Error::Geometry("terrain belongs to another dimension"),
                change,
            ));
        }
        let mesh = if let WorldMeshChange::Upsert { mesh, .. } = &change {
            match TerrainMesh::from_mesh(mesh, &self.palette, self.patterned, stream, key) {
                Ok(mesh) if mesh.unsupported().is_empty() => Some(mesh),
                Ok(_) => {
                    return Err((
                        Error::Geometry("terrain contains unsupported surfaces"),
                        change,
                    ));
                }
                Err(error) => return Err((error, change)),
            }
        } else {
            None
        };
        let previous_bytes = self.meshes.get(&key).map_or(0, TerrainMesh::storage_bytes);
        let bytes = self.bytes - previous_bytes;
        let Some(bytes) = bytes
            .checked_add(mesh.as_ref().map_or(0, TerrainMesh::storage_bytes))
            .filter(|bytes| *bytes <= self.capacity)
        else {
            return Err((
                Error::Geometry("retained terrain exceeds its memory budget"),
                change,
            ));
        };
        let (generation, dirty_since, permit) = match change {
            WorldMeshChange::Upsert {
                generation,
                dirty_since,
                permit,
                ..
            }
            | WorldMeshChange::Remove {
                generation,
                dirty_since,
                permit,
                ..
            } => (generation, dirty_since, permit),
        };
        if let Some(mesh) = mesh {
            self.meshes.insert(key, mesh);
        } else {
            self.meshes.remove(&key);
        }
        self.bytes = bytes;
        self.prepared = false;
        self.pending.insert(
            key,
            Publication {
                generation,
                dirty_since,
                _permit: permit,
            },
        );
        Ok(())
    }

    /// Builds a complete terrain frame. Append the HUD after this succeeds.
    /// `matrix` contains rotation and projection; translation is relative to `camera`.
    pub fn prepare(
        &mut self,
        frame: &mut Frame,
        matrix: [[f32; 4]; 4],
        camera: [f64; 3],
        stream: &WorldStream,
    ) -> Result<(), Error> {
        frame.clear();
        self.visit_visible(matrix, camera, stream, |_, mesh, local, offset| {
            mesh.append(frame, local, offset.map(|v| -v))
        })
    }

    #[cfg(feature = "native")]
    pub fn prepare_gpu(
        &mut self,
        display: &mut poulygon::platform::Display,
        frame: &mut Frame,
        matrix: [[f32; 4]; 4],
        camera: [f64; 3],
        stream: &WorldStream,
    ) -> Result<[[f32; 4]; 4], Error> {
        frame.clear();
        if !camera.iter().all(|v| v.is_finite()) {
            return Err(Error::Geometry("non-finite camera"));
        }
        // Rebase before float precision affects block edges far from the spawn area.
        if self
            .origin
            .is_none_or(|origin| (0..3).any(|axis| (camera[axis] - origin[axis]).abs() > 4096.0))
        {
            for mesh in self.meshes.values_mut() {
                mesh.gpu = None;
            }
            self.origin = Some(camera.map(|v| (v / 16.0).floor() * 16.0));
        }
        let origin = self.origin.unwrap();
        self.visit_visible(matrix, camera, stream, |key, mesh, _, offset| {
            let chunk = [key.x, key.y, key.z];
            let position =
                std::array::from_fn(|axis| (f64::from(chunk[axis]) * 16.0 - origin[axis]) as f32);
            mesh.append_gpu(display, frame, position, offset.map(|v| -v))
        })?;
        let mut transform = matrix;
        transform[3] = std::array::from_fn(|row| {
            matrix[3][row]
                + (0..3)
                    .map(|axis| matrix[axis][row] * (origin[axis] - camera[axis]) as f32)
                    .sum::<f32>()
        });
        Ok(transform)
    }

    fn visit_visible(
        &mut self,
        matrix: [[f32; 4]; 4],
        camera: [f64; 3],
        stream: &WorldStream,
        mut append: impl FnMut(
            SubChunkKey,
            &mut TerrainMesh,
            [[f32; 4]; 4],
            [f32; 3],
        ) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.prepared = false;
        self.visible_meshes = 0;
        if !camera.iter().all(|value| value.is_finite())
            || !matrix.iter().flatten().all(|value| value.is_finite())
        {
            return Err(Error::Geometry("non-finite camera"));
        }
        let [x, y, z] = camera.map(|v| (v.floor() as i32).div_euclid(16));
        let camera_key = SubChunkKey {
            dimension: self.dimension,
            x,
            y,
            z,
        };
        if stream.update_cave_visible_sub_chunks(
            camera_key,
            &mut self.cave_rebuild,
            &mut self.cave_scratch,
            &mut self.visible,
            &mut self.next_visible,
        ) {
            std::mem::swap(&mut self.visible, &mut self.next_visible);
        }
        for (key, mesh) in &mut self.meshes {
            if stream.has_sub_chunk_connectivity(*key) && !self.visible.contains(key) {
                continue;
            }
            let offset = [key.x, key.y, key.z].map(f64::from);
            let offset: [f32; 3] =
                std::array::from_fn(|axis| (offset[axis] * 16.0 - camera[axis]) as f32);
            let mut local = matrix;
            local[3] = std::array::from_fn(|row| {
                matrix[3][row]
                    + matrix[0][row] * offset[0]
                    + matrix[1][row] * offset[1]
                    + matrix[2][row] * offset[2]
            });
            if !mesh.in_view(local) {
                continue;
            }
            append(*key, mesh, local, offset)?;
            self.visible_meshes += 1;
        }
        self.prepared = true;
        Ok(())
    }

    /// Acknowledge only after the native backend reports a successfully presented frame.
    pub fn presented(&mut self, stream: &mut WorldStream, at: Instant) -> Result<(), Error> {
        if !self.prepared || stream.current_dimension() != self.dimension {
            return Err(Error::Geometry("no complete frame for this world"));
        }
        for (key, publication) in std::mem::take(&mut self.pending) {
            stream.acknowledge_mesh_upload(
                key,
                publication.generation,
                publication.dirty_since,
                at,
            );
        }
        self.prepared = false;
        Ok(())
    }

    pub fn visible_meshes(&self) -> usize {
        self.visible_meshes
    }

    pub fn storage_bytes(&self) -> usize {
        self.bytes
    }
}
