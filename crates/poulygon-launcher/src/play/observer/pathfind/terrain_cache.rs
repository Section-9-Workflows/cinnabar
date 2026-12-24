//! Collision answers reused within one path search.

use sim::{
    Aabb, BlockPhysicsFacts, BlockPhysicsSample, CollisionQuery, CollisionRegistryIdentity,
    CollisionWorld, PaletteWorld, Vec3, WorldQueryError,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Height of one cached column. A standing check spans one or two of them.
const COLUMN_HEIGHT: i32 = 8;

/// Longest query side answered from columns. Larger ones go to the live world,
/// which also rejects bounds that are not finite.
const MAX_CACHED_SIDE: f64 = 32.;

/// Shapes that reach into one column, or `None` when only the live world can
/// answer for it.
type Column = Option<Rc<[Aabb]>>;

/// Wraps the live world for the many overlapping box queries of a search. Each
/// answer holds the same shapes as the live world, but a neutral identity, so
/// callers that keep an identity must query the live world instead.
pub(in crate::play) struct TerrainCache<'a> {
    inner: PaletteWorld<'a>,
    columns: RefCell<HashMap<[i32; 3], Column>>,
    layers: RefCell<HashMap<[i32; 3], Rc<[BlockPhysicsFacts]>>>,
}

impl<'a> TerrainCache<'a> {
    pub fn new(inner: PaletteWorld<'a>) -> Self {
        Self {
            inner,
            columns: RefCell::default(),
            layers: RefCell::default(),
        }
    }

    pub fn live(&self) -> &PaletteWorld<'a> {
        &self.inner
    }

    /// Material facts of every layer in `block`.
    pub fn layers(&self, block: [i32; 3]) -> Result<Rc<[BlockPhysicsFacts]>, WorldQueryError> {
        if let Some(known) = self.layers.borrow().get(&block) {
            return Ok(known.clone());
        }
        let found: Rc<[BlockPhysicsFacts]> = self.inner.block_physics(block)?.layers.into();
        self.layers.borrow_mut().insert(block, found.clone());
        Ok(found)
    }

    fn column(&self, key: [i32; 3]) -> Column {
        if let Some(known) = self.columns.borrow().get(&key) {
            return known.clone();
        }
        let min = Vec3::new(
            f64::from(key[0]),
            f64::from(key[1]) * f64::from(COLUMN_HEIGHT),
            f64::from(key[2]),
        );
        let bounds = Aabb::new(min, min + Vec3::new(1., f64::from(COLUMN_HEIGHT), 1.));
        // A shape without a source block can depend on the query box itself.
        let found: Column = self
            .inner
            .collision_boxes_with_provenance(bounds)
            .ok()
            .filter(|found| found.value.iter().all(|shape| shape.block.is_some()))
            .map(|found| found.value.iter().map(|shape| shape.aabb).collect());
        self.columns.borrow_mut().insert(key, found.clone());
        found
    }

    /// Shapes that meet `query`, or `None` when a column has no cached answer.
    fn gather(&self, query: Aabb) -> Option<Vec<Aabb>> {
        let size = query.max - query.min;
        if ![size.x, size.y, size.z]
            .iter()
            .all(|side| (0. ..=MAX_CACHED_SIDE).contains(side))
        {
            return None;
        }
        let mut shapes: Vec<Aabb> = Vec::new();
        for x in query.min.x.floor() as i32..=query.max.x.floor() as i32 {
            for z in query.min.z.floor() as i32..=query.max.z.floor() as i32 {
                for y in (query.min.y.floor() as i32).div_euclid(COLUMN_HEIGHT)
                    ..=(query.max.y.floor() as i32).div_euclid(COLUMN_HEIGHT)
                {
                    for shape in self.column([x, y, z])?.iter() {
                        // A shape that crosses a column edge is in both columns.
                        if shape.intersects(query) && !shapes.contains(shape) {
                            shapes.push(*shape);
                        }
                    }
                }
            }
        }
        Some(shapes)
    }
}

impl CollisionWorld for TerrainCache<'_> {
    fn ensure_movement_origin(&self, feet: Vec3) -> Result<(), WorldQueryError> {
        self.inner.ensure_movement_origin(feet)
    }

    fn registry_identity(&self) -> CollisionRegistryIdentity {
        self.inner.registry_identity()
    }

    fn primary_is_air(
        &self,
        block: [i32; 3],
    ) -> Result<Option<CollisionQuery<bool>>, WorldQueryError> {
        self.inner.primary_is_air(block)
    }

    fn hazard_at(&self, block: [i32; 3]) -> Result<Option<CollisionQuery<bool>>, WorldQueryError> {
        self.inner.hazard_at(block)
    }

    fn collision_boxes(&self, query: Aabb) -> Result<CollisionQuery<Vec<Aabb>>, WorldQueryError> {
        match self.gather(query) {
            Some(shapes) => Ok(CollisionQuery::synthetic(shapes)),
            None => self.inner.collision_boxes(query),
        }
    }

    fn block_physics(&self, block: [i32; 3]) -> Result<BlockPhysicsSample, WorldQueryError> {
        Ok(BlockPhysicsSample {
            layers: self.layers(block)?.to_vec().into_boxed_slice(),
            identity: CollisionQuery::synthetic(()).identity,
        })
    }
}
