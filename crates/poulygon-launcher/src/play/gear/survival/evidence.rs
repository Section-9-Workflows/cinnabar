//! Distinguish a local escape from one confirmed by the server.
use super::{Blocks, Value, WorldStream, distance, hazard, json, terrain};
use protocol_ids::{ActorDataKey, ActorFlag};

pub(super) struct Exposure {
    dimension: i32,
    feet: [f32; 3],
    edge: Option<[f32; 3]>,
    hazard: Option<&'static str>,
    server_feet: [f32; 3],
    burning: Option<bool>,
    breathing: Option<bool>,
    loaded: bool,
}

impl Exposure {
    /// Sample the feet, eyes and raw server flags at the same execution boundary.
    pub(super) fn read(
        stream: &WorldStream,
        blocks: &Blocks,
        feet: [f32; 3],
        edge: Option<[f32; 3]>,
    ) -> Self {
        let flag = |bit: ActorFlag| {
            let actor = stream.authority().actor(stream.local_player_runtime_id())?;
            match actor.metadata.get(&ActorDataKey::Flags.wire_value())? {
                protocol::ActorMetadataValue::Flags(raw)
                | protocol::ActorMetadataValue::FlagsExtended(raw) => {
                    Some(raw & (1_u64 << bit.wire_value()) != 0)
                }
                _ => None,
            }
        };
        let mut server_feet = stream.resolved_server_position().position;
        server_feet[1] -= protocol::PLAYER_NETWORK_OFFSET;
        let loaded = [0.05, protocol::PLAYER_NETWORK_OFFSET]
            .into_iter()
            .all(|dy| {
                terrain::identifier(
                    stream,
                    blocks,
                    [feet[0], feet[1] + dy, feet[2]].map(|v| v.floor() as i32),
                )
                .is_some()
            });
        Self {
            dimension: stream.current_dimension(),
            feet,
            edge,
            server_feet,
            loaded,
            hazard: hazard(stream, blocks, feet).or(edge
                .filter(|p| distance(*p, feet) < 1.45)
                .map(|_| "drop_over_three")),
            burning: flag(ActorFlag::OnFire),
            breathing: flag(ActorFlag::Breathing),
        }
    }

    /// A retained server position alone can be stale for the whole walk.
    fn aligned(&self) -> bool {
        distance(self.feet, self.server_feet) < 0.15
            && (self.feet[1] - self.server_feet[1]).abs() < 0.15
    }

    /// Only a fresh server transition can confirm a measured change in exposure.
    pub(super) fn delta(&self, stream: &WorldStream, blocks: &Blocks, feet: [f32; 3]) -> Value {
        let after = Self::read(stream, blocks, feet, self.edge);
        let clear = self.loaded
            && after.loaded
            && self.dimension == after.dimension
            && self.hazard.is_some()
            && after.hazard.is_none();
        let source = if !clear {
            None
        } else if self.hazard == Some("fire")
            && self.burning == Some(true)
            && after.burning == Some(false)
        {
            Some("server_fire_flag")
        } else if self.hazard == Some("submerged")
            && self.breathing == Some(false)
            && after.breathing == Some(true)
        {
            Some("server_breathing_flag")
        } else if self.aligned()
            && after.aligned()
            && self.server_feet != after.server_feet
            && hazard(stream, blocks, after.server_feet).is_none()
            && self
                .edge
                .is_none_or(|p| distance(p, after.server_feet) >= 1.45)
        {
            Some("server_position")
        } else {
            None
        };
        json!({
            "server_acknowledged":source.is_some(),"ack_source":source,
            "hazard_before":self.hazard,"hazard_after":after.hazard,
            "terrain_loaded_before":self.loaded,"terrain_loaded_after":after.loaded,
            "feet_before":self.feet,"feet_after":after.feet,"drop_cell":self.edge,
            "server_feet_before":self.server_feet,"server_feet_after":after.server_feet,
            "on_fire_before":self.burning,"on_fire_after":after.burning,
            "breathing_before":self.breathing,"breathing_after":after.breathing,
        })
    }
}
