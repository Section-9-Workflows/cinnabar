//! Read-only record of other players for the existing events stream. All
//! state here is journal state; no decision, movement or combat code reads it.
use chunk_pipeline::WorldStream;
use protocol::ActorKind;
use serde_json::json;
use std::{collections::HashMap, time::Duration};

const NEAR: f32 = 24.;
const FAR: f32 = 32.;
const SAMPLE_EVERY: Duration = Duration::from_secs(5);
const SAMPLE_CAP: usize = 8;
const LOGIN_DEBOUNCE: Duration = Duration::from_secs(3);

struct Tracked {
    username: String,
    runtime: u64,
    first: Duration,
    closest: f32,
    near: bool,
    last_sample: Option<Duration>,
    position: [f32; 3],
}

#[derive(Default)]
pub(in super::super) struct PlayerLog {
    tracked: HashMap<[u8; 16], Tracked>,
    known: HashMap<[u8; 16], String>,
    roster: Vec<[u8; 16]>,
    empty_since: Option<Duration>,
    started: bool,
    last_health: Option<f32>,
    last_death_reason: Option<String>,
}

impl PlayerLog {
    fn emit(events: &mut Vec<serde_json::Value>, event: serde_json::Value) {
        events.push(event);
    }

    fn uuid_hex(uuid: &[u8; 16]) -> String {
        uuid.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn player(actor: &client_world::ActorSnapshot) -> Option<([u8; 16], String)> {
        match &actor.kind {
            ActorKind::Player { uuid, username } if !uuid.iter().all(|b| *b == 0) => {
                Some((*uuid, username.to_string()))
            }
            _ => None,
        }
    }

    /// Sample every tick. `events` is the gear stream drained into progress.
    pub(in super::super) fn update(
        &mut self,
        stream: &WorldStream,
        events: &mut Vec<serde_json::Value>,
        feet: [f32; 3],
        now: Duration,
        health: Option<f32>,
        objective: &str,
        hidden: bool,
        sealed: bool,
        retaliation_target: Option<u64>,
        death_reason: &str,
    ) {
        let authority = stream.authority();
        let present: Vec<_> = authority
            .remote_actors()
            .filter_map(|a| Self::player(a).map(|(uuid, name)| (uuid, name, a)))
            .collect();
        for (uuid, name, _) in &present {
            self.known.insert(*uuid, name.clone());
        }

        // The server player list, not who happens to be in view, decides
        // online/offline. The local player's own entry is never logged.
        let local_name = authority.local_player_list_profile().map(|p| p.username.clone());
        let listed: Vec<([u8; 16], String)> = authority
            .player_list_roster()
            .into_iter()
            .filter(|(name, _, uuid)| {
                !uuid.iter().all(|b| *b == 0) && local_name.as_ref() != Some(name)
            })
            .map(|(name, _, uuid)| (uuid, name.to_string()))
            .collect();
        for (uuid, name) in &listed {
            self.known.insert(*uuid, name.clone());
        }
        let roster: Vec<[u8; 16]> = listed.iter().map(|(uuid, _)| *uuid).collect();
        let roster = if roster.is_empty() && self.started {
            // Debounce only the roster around login and restart; sightings,
            // health and death reasons must still be sampled every tick.
            self.empty_since.get_or_insert(now);
            if now.saturating_sub(self.empty_since.unwrap()) < LOGIN_DEBOUNCE {
                None
            } else {
                self.empty_since = None;
                Some(roster)
            }
        } else {
            self.empty_since = None;
            Some(roster)
        };
        if let Some(roster) = roster {
            if !self.started {
                self.started = true;
                self.roster = roster.clone();
                for uuid in &roster {
                    if let Some(name) = self.known.get(uuid) {
                        Self::emit(events, json!({
                            "kind": "player_online", "uuid": Self::uuid_hex(uuid),
                            "username": name, "at_login": true,
                        }));
                    }
                }
            } else if roster != self.roster {
                for uuid in &self.roster {
                    if !roster.contains(uuid) {
                        if let Some(name) = self.known.get(uuid) {
                            Self::emit(events, json!({
                                "kind": "player_offline", "uuid": Self::uuid_hex(uuid),
                                "username": name,
                            }));
                        }
                    }
                }
                for uuid in &roster {
                    if !self.roster.contains(uuid) {
                        if let Some(name) = self.known.get(uuid) {
                            Self::emit(events, json!({
                                "kind": "player_online", "uuid": Self::uuid_hex(uuid),
                                "username": name,
                            }));
                        }
                    }
                }
                self.roster = roster;
            }
        }

        let mut near_samples: Vec<([u8; 16], f32)> = Vec::new();
        for (uuid, name, actor) in &present {
            self.known.insert(*uuid, name.clone());
            let position = actor.position;
            let horizontal = (position[0] - feet[0]).hypot(position[2] - feet[2]);
            let vertical = (position[1] - feet[1]).abs();
            let is_new = !self.tracked.contains_key(uuid);
            let tracked = self.tracked.entry(*uuid).or_insert_with(|| Tracked {
                username: name.clone(),
                runtime: actor.runtime_id,
                first: now,
                closest: horizontal,
                near: false,
                last_sample: None,
                position,
            });
            let was_near = tracked.near;
            tracked.username = name.clone();
            tracked.runtime = actor.runtime_id;
            tracked.position = position;
            tracked.closest = tracked.closest.min(horizontal);
            if is_new {
                Self::emit(events, json!({
                    "kind": "player_seen", "uuid": Self::uuid_hex(uuid), "username": name,
                    "position": position, "our_position": feet,
                    "horizontal_distance": horizontal, "vertical_distance": vertical,
                }));
            }
            if !was_near && horizontal <= NEAR {
                tracked.near = true;
                Self::emit(events, json!({
                    "kind": "player_near", "uuid": Self::uuid_hex(uuid), "username": name,
                    "position": position, "our_position": feet, "distance": horizontal,
                }));
            } else if was_near && horizontal > FAR {
                tracked.near = false;
                Self::emit(events, json!({
                    "kind": "player_far", "uuid": Self::uuid_hex(uuid), "username": name,
                    "position": position, "our_position": feet, "distance": horizontal,
                }));
            }
            if tracked.near {
                near_samples.push((*uuid, horizontal));
            }
        }

        let present_uuids: Vec<[u8; 16]> = present.iter().map(|(uuid, _, _)| *uuid).collect();
        let gone: Vec<([u8; 16], Tracked)> = self
            .tracked
            .iter()
            .filter(|(uuid, _)| !present_uuids.contains(uuid))
            .map(|(uuid, t)| (*uuid, Tracked {
                username: t.username.clone(),
                runtime: t.runtime,
                first: t.first,
                closest: t.closest,
                near: t.near,
                last_sample: t.last_sample,
                position: t.position,
            }))
            .collect();
        for (uuid, tracked) in gone {
            let position = tracked.position;
            let horizontal = (position[0] - feet[0]).hypot(position[2] - feet[2]);
            let vertical = (position[1] - feet[1]).abs();
            Self::emit(events, json!({
                "kind": "player_gone", "uuid": Self::uuid_hex(&uuid), "username": tracked.username,
                "position": position, "our_position": feet,
                "horizontal_distance": horizontal, "vertical_distance": vertical,
                "seconds_tracked": now.saturating_sub(tracked.first).as_secs(),
                "closest_distance": tracked.closest,
            }));
            self.tracked.remove(&uuid);
        }

        near_samples.sort_by(|(_, a), (_, b)| a.total_cmp(b));
        for (uuid, distance) in near_samples.into_iter().take(SAMPLE_CAP) {
            let tracked = self.tracked.get_mut(&uuid).expect("sampled player tracked");
            if tracked
                .last_sample
                .is_some_and(|at| now.saturating_sub(at) < SAMPLE_EVERY)
            {
                continue;
            }
            tracked.last_sample = Some(now);
            let position = tracked.position;
            Self::emit(events, json!({
                "kind": "player_near_sample", "uuid": Self::uuid_hex(&uuid), "username": tracked.username,
                "position": position, "our_position": feet, "distance": distance,
                "health": health, "objective": objective,
                "hide_active": hidden, "hide_sealed": sealed,
            }));
        }

        if let Some(target) = retaliation_target {
            if let Some((uuid, name, actor)) =
                present.iter().find(|(_, _, a)| a.runtime_id == target)
            {
                let before = self.last_health.unwrap_or(health.unwrap_or(0.));
                let after = health.unwrap_or(before);
                if after < before {
                    let position = actor.position;
                    let distance = (position[0] - feet[0]).hypot(position[2] - feet[2]);
                    Self::emit(events, json!({
                        "kind": "player_attack", "uuid": Self::uuid_hex(uuid), "username": name,
                        "health_before": before, "health_after": after,
                        "distance": distance, "attribution": "approximate",
                    }));
                }
            }
        }
        self.last_health = health;

        if !death_reason.is_empty() && self.last_death_reason.as_deref() != Some(death_reason) {
            self.last_death_reason = Some(death_reason.to_owned());
            for (uuid, name) in &self.known {
                if death_reason
                    .strip_suffix(name)
                    .is_some_and(|prefix| prefix.ends_with(" by "))
                {
                    let position = self.tracked.get(uuid).map(|t| t.position);
                    let mut event = json!({
                        "kind": "player_killed_us", "uuid": Self::uuid_hex(uuid), "username": name,
                        "our_position": feet, "death_reason": death_reason,
                    });
                    if let Some(position) = position {
                        event["position"] = json!(position);
                    }
                    Self::emit(events, event);
                }
            }
        }
        if death_reason.is_empty() {
            self.last_death_reason = None;
        }
    }
}
