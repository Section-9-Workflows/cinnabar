//! Manders brain link: durable spool-first capture plus outbound WebSocket
//! decision and segment-upload session.
//!
//! Every observation, outcome, sites snapshot, and received decision is written
//! to the bounded local spool FIRST; live WebSocket sends for decisions stay
//! best-effort so a dead or slow link never stalls the game loop. Sealed 512 KiB
//! segments are uploaded separately via `spool-v1` and deleted locally ONLY after
//! the brain confirms durable cloud archive acknowledgement with matching SHA-256.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use tungstenite::client::IntoClientRequest;
use tungstenite::client_tls_with_config;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Connector, Message, WebSocket};

use crate::storage::StorageManager;

const PROTOCOL_VERSION: u32 = 1;
const SITES_CHECKPOINT_INTERVAL: u32 = 300;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IO_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_OBSERVATION_INTERVAL_MS: u64 = 250;
const LEGACY_OBSERVATION_INTERVAL_MS: u64 = 1000;
const MIN_OBSERVATION_INTERVAL_MS: u64 = 100;
const MAX_OBSERVATION_INTERVAL_MS: u64 = 1000;
const SHARP_EVENT_MIN_INTERVAL: Duration = Duration::from_millis(50);
const CLOSE_HOSTILE_ENTER_DISTANCE: f64 = 6.0;
const CLOSE_HOSTILE_EXIT_DISTANCE: f64 = 7.0;
const MAX_TRACKED_OBSERVATIONS: usize = 64;
const MAX_TRACKED_TIMINGS: usize = 16;
const STALE_IN_FLIGHT_OBS_MS: f64 = 15_000.0;
#[cfg(unix)]
const LINK_POLL_TIMEOUT_MS: i32 = 250;

#[cfg(unix)]
mod wake {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    pub struct WakeSender(Option<OwnedFd>);
    pub struct WakeReceiver(Option<OwnedFd>);

    pub fn noop() -> WakeSender {
        WakeSender(None)
    }

    pub fn pair() -> (WakeSender, WakeReceiver) {
        let mut fds = [-1 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return (WakeSender(None), WakeReceiver(None));
        }
        // SAFETY: `pipe` succeeded, returning two valid owned descriptors.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [&read_fd, &write_fd] {
            let raw = fd.as_raw_fd();
            // SAFETY: setting O_NONBLOCK and FD_CLOEXEC on our owned pipe fds.
            unsafe {
                let flags = libc::fcntl(raw, libc::F_GETFL);
                if flags >= 0 {
                    libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK);
                }
                let fd_flags = libc::fcntl(raw, libc::F_GETFD);
                if fd_flags >= 0 {
                    libc::fcntl(raw, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
                }
            }
        }
        (WakeSender(Some(write_fd)), WakeReceiver(Some(read_fd)))
    }

    impl WakeSender {
        pub fn notify(&self) {
            let Some(fd) = &self.0 else {
                return;
            };
            let byte: u8 = 1;
            // SAFETY: non-blocking 1-byte write to our valid wake pipe.
            let _ = unsafe { libc::write(fd.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        }
    }

    impl WakeReceiver {
        pub fn drain(&self) {
            let Some(fd) = &self.0 else {
                return;
            };
            let mut buf = [0u8; 64];
            loop {
                // SAFETY: non-blocking read into our stack buffer from our valid pipe.
                let n = unsafe { libc::read(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
        }

        pub fn wait_readable(&self, socket: &std::net::TcpStream, timeout_ms: i32) {
            let sock_fd = socket.as_raw_fd();
            match &self.0 {
                Some(wake_fd) => {
                    let mut fds = [
                        libc::pollfd {
                            fd: sock_fd,
                            events: libc::POLLIN,
                            revents: 0,
                        },
                        libc::pollfd {
                            fd: wake_fd.as_raw_fd(),
                            events: libc::POLLIN,
                            revents: 0,
                        },
                    ];
                    // SAFETY: `fds` points to 2 valid `pollfd` structs.
                    let _ = unsafe {
                        libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms)
                    };
                }
                None => {
                    let mut fd = libc::pollfd {
                        fd: sock_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `fd` points to 1 valid `pollfd` struct.
                    let _ = unsafe { libc::poll(&mut fd, 1, timeout_ms.min(5)) };
                }
            }
        }
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
mod wake {
    pub struct WakeSender;
    pub struct WakeReceiver;

    pub fn noop() -> WakeSender {
        WakeSender
    }

    pub fn pair() -> (WakeSender, WakeReceiver) {
        (WakeSender, WakeReceiver)
    }

    impl WakeSender {
        pub fn notify(&self) {}
    }

    impl WakeReceiver {
        pub fn drain(&self) {}

        pub fn wait_readable(&self, _socket: &std::net::TcpStream, _timeout_ms: i32) {}
    }
}

/// Enable sharp-event observations ahead of the periodic timer.
fn state_change_observations() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var_os("POULYGON_STATE_OBSERVATIONS").is_some_and(|v| v == "1")
            || std::env::var_os("POULYGON_HEADLESS").is_some_and(|v| v == "1")
    })
}

/// Base interval between periodic observations.
///
/// Reads `POULYGON_OBSERVATION_INTERVAL_MS` when set (clamped to
/// 100..=1000 ms). Otherwise defaults to 250 ms whenever
/// `POULYGON_STATE_OBSERVATIONS=1` or `POULYGON_HEADLESS=1`, and keeps 1000 ms
/// for desktop runs without either flag.
fn observation_interval() -> Duration {
    use std::sync::OnceLock;
    static INTERVAL: OnceLock<Duration> = OnceLock::new();
    *INTERVAL.get_or_init(|| {
        if let Ok(raw) = std::env::var("POULYGON_OBSERVATION_INTERVAL_MS") {
            if let Ok(ms) = raw.trim().parse::<u64>() {
                return Duration::from_millis(
                    ms.clamp(MIN_OBSERVATION_INTERVAL_MS, MAX_OBSERVATION_INTERVAL_MS),
                );
            }
        }
        if state_change_observations() {
            Duration::from_millis(DEFAULT_OBSERVATION_INTERVAL_MS)
        } else {
            Duration::from_millis(LEGACY_OBSERVATION_INTERVAL_MS)
        }
    })
}

/// Last sent sharp-event state used to trigger immediate extra observations
/// on damage, close hostiles, death or respawn, and skill endings.
#[derive(Default)]
struct SharpEventState {
    initialized: bool,
    alive: Option<bool>,
    server_alive: Option<bool>,
    health: Option<f64>,
    last_damage_age: Option<f64>,
    /// Runtime IDs of hostiles currently tracked as close (with hysteresis).
    close_hostile_ids: Vec<u64>,
    /// Fallback close-hostile count when runtime IDs are absent.
    close_hostile_count: usize,
    active_choice_id: Option<String>,
    last_skill_ended_at: Option<f64>,
}

impl SharpEventState {
    /// Inspect `observation` against the last sent state and return a sharp
    /// event label when an immediate observation is warranted, plus the next
    /// state snapshot to store once the observation is sent.
    fn evaluate(&self, observation: &serde_json::Value) -> (Option<&'static str>, Self) {
        let raw_alive = observation.get("alive").and_then(|v| v.as_bool());
        let raw_server_alive = observation.get("server_alive").and_then(|v| v.as_bool());
        let health = observation.get("health").and_then(|v| v.as_f64());
        let last_damage_age = observation
            .get("last_damage")
            .and_then(|v| v.get("age_seconds"))
            .and_then(|v| v.as_f64());

        let mut close_hostile_ids = Vec::new();
        let mut new_close_hostile = false;
        let mut close_hostile_count = 0usize;
        let mut any_runtime_id = false;
        if let Some(threats) = observation.get("threats").and_then(|v| v.as_array()) {
            for threat in threats {
                let Some(dist) = threat.get("distance").and_then(|v| v.as_f64()) else {
                    continue;
                };
                if dist <= CLOSE_HOSTILE_ENTER_DISTANCE {
                    close_hostile_count += 1;
                }
                if let Some(rid) = threat.get("runtime_id").and_then(|v| v.as_u64()) {
                    any_runtime_id = true;
                    let was_close = self.close_hostile_ids.contains(&rid);
                    if dist <= CLOSE_HOSTILE_ENTER_DISTANCE
                        || (was_close && dist <= CLOSE_HOSTILE_EXIT_DISTANCE)
                    {
                        if !close_hostile_ids.contains(&rid) {
                            close_hostile_ids.push(rid);
                        }
                        if !was_close && dist <= CLOSE_HOSTILE_ENTER_DISTANCE {
                            new_close_hostile = true;
                        }
                    }
                }
            }
        }
        if !any_runtime_id && close_hostile_count > self.close_hostile_count {
            new_close_hostile = true;
        }

        let active_choice_id = observation.get("active_choice").and_then(|v| {
            if v.is_null() {
                return None;
            }
            v.get("decision_id")
                .and_then(|id| id.as_str())
                .or_else(|| v.get("choice").and_then(|c| c.as_str()))
                .map(str::to_owned)
        });
        let last_skill_ended_at = observation
            .get("last_skill_outcome")
            .and_then(|v| v.get("ended_at"))
            .and_then(|v| v.as_f64());

        let next = Self {
            initialized: true,
            alive: raw_alive.or(self.alive),
            server_alive: raw_server_alive.or(self.server_alive),
            health: health.or(self.health),
            last_damage_age,
            close_hostile_ids,
            close_hostile_count,
            active_choice_id: active_choice_id.clone(),
            last_skill_ended_at,
        };

        if !self.initialized {
            return (None, next);
        }

        let died = (self.server_alive == Some(true) && raw_server_alive == Some(false))
            || (self.alive == Some(true) && raw_alive == Some(false));
        if died {
            return (Some("death"), next);
        }

        let respawned = (self.server_alive == Some(false) || self.alive == Some(false))
            && raw_alive == Some(true);
        if respawned {
            return (Some("respawn"), next);
        }

        let health_dropped = matches!(
            (self.health, health),
            (Some(prev_h), Some(cur_h)) if cur_h + 0.001 < prev_h
        );
        let fresh_damage = last_damage_age.is_some_and(|age| {
            age < 0.5
                && self
                    .last_damage_age
                    .is_none_or(|prev_age| age + 0.05 < prev_age)
        });
        if health_dropped || fresh_damage {
            return (Some("damage"), next);
        }

        if new_close_hostile {
            return (Some("close_hostile"), next);
        }

        let skill_ended = (self.active_choice_id.is_some() && active_choice_id.is_none())
            || (last_skill_ended_at.is_some() && last_skill_ended_at != self.last_skill_ended_at);
        if skill_ended {
            return (Some("skill_ended"), next);
        }

        (None, next)
    }
}

fn now_epoch_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.)
}

/// Monotonic clock origin shared with all timing records in this process.
fn monotonic_origin() -> Instant {
    use std::sync::OnceLock;
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    *ORIGIN.get_or_init(Instant::now)
}

fn now_monotonic_ms() -> f64 {
    monotonic_origin().elapsed().as_secs_f64() * 1000.
}

#[derive(Clone, Debug, Default)]
pub struct ObservationStateStamp {
    pub seq: u64,
    pub state_at: f64,
    pub state_monotonic_ms: f64,
    pub state_tick: Option<u64>,
    pub queued_at: f64,
    pub queued_monotonic_ms: f64,
    pub sent_at: f64,
    pub sent_monotonic_ms: f64,
    pub sent_tick: Option<u64>,
}

struct OutboundFrame {
    payload: String,
    obs_stamp: Option<(ObservationStateStamp, bool)>,
}

#[derive(Clone, Debug, Default)]
pub struct DecisionTiming {
    pub decision_id: String,
    pub answered_observation_seq: Option<u64>,
    pub answered_observation_match: Option<&'static str>,
    pub answered_state_at: f64,
    pub answered_state_monotonic_ms: f64,
    pub answered_state_tick: Option<u64>,
    pub answered_queued_at: f64,
    pub answered_queued_monotonic_ms: f64,
    pub answered_sent_at: f64,
    pub answered_sent_monotonic_ms: f64,
    pub answered_sent_tick: Option<u64>,
    pub brain_received_at: Option<f64>,
    pub brain_answered_at: Option<f64>,
    pub state_at: f64,
    pub state_monotonic_ms: f64,
    pub state_tick: Option<u64>,
    pub sent_at: f64,
    pub sent_monotonic_ms: f64,
    pub sent_tick: Option<u64>,
    pub received_at: f64,
    pub received_monotonic_ms: f64,
    pub received_tick: Option<u64>,
    pub applied_at: Option<f64>,
    pub applied_monotonic_ms: Option<f64>,
    pub applied_tick: Option<u64>,
}

#[derive(Default)]
struct TimingStore {
    connection: u64,
    served_version: Option<String>,
    latest: DecisionTiming,
    by_id: VecDeque<DecisionTiming>,
}

impl TimingStore {
    fn record_received(&mut self, entry: DecisionTiming) {
        if let Some(existing) = self
            .by_id
            .iter_mut()
            .rev()
            .find(|t| t.decision_id == entry.decision_id)
        {
            if existing.received_at == 0. {
                existing.received_at = entry.received_at;
                existing.received_monotonic_ms = entry.received_monotonic_ms;
                existing.brain_received_at = entry.brain_received_at;
                existing.brain_answered_at = entry.brain_answered_at;
                if self.latest.decision_id == entry.decision_id {
                    self.latest = existing.clone();
                }
            }
            return;
        }
        if self.by_id.len() >= MAX_TRACKED_TIMINGS {
            self.by_id.pop_front();
        }
        self.latest = entry.clone();
        self.by_id.push_back(entry);
    }

    fn mark_consumed(&mut self, decision_id: &str, tick: Option<u64>) -> Option<u64> {
        let mut answered_seq = None;
        if let Some(entry) = self
            .by_id
            .iter_mut()
            .rev()
            .find(|t| t.decision_id == decision_id)
        {
            if entry.received_tick.is_none() {
                if entry.received_at == 0. {
                    entry.received_at = now_epoch_secs();
                    entry.received_monotonic_ms = now_monotonic_ms();
                }
                entry.received_tick = tick;
            }
            answered_seq = entry.answered_observation_seq;
            if self.latest.decision_id == decision_id {
                self.latest = entry.clone();
            }
        }
        answered_seq
    }

    fn take_unapplied(
        &mut self,
        decision_id: &str,
        applied_at: f64,
        applied_monotonic_ms: f64,
        tick: Option<u64>,
    ) -> Option<DecisionTiming> {
        let entry = self
            .by_id
            .iter_mut()
            .rev()
            .find(|t| t.decision_id == decision_id)?;
        if entry.applied_at.is_some()
            || entry.answered_state_monotonic_ms == 0.
            || entry.received_monotonic_ms == 0.
        {
            return None;
        }
        entry.applied_at = Some(applied_at);
        entry.applied_monotonic_ms = Some(applied_monotonic_ms);
        entry.applied_tick = tick;
        let out = entry.clone();
        if self.latest.decision_id == decision_id {
            self.latest = out.clone();
        }
        Some(out)
    }

    fn is_pending(&self, decision_id: &str) -> bool {
        self.latest.decision_id == decision_id && self.latest.received_tick.is_none()
    }

    fn clear_latest(&mut self) {
        self.latest = DecisionTiming::default();
    }
}

/// Previous observation, kept so the link can label outcomes
/// (deaths, gains, shelter transitions) without the game loop
/// having to know the brain exists.
#[derive(Default)]
struct PrevObs {
    alive: Option<bool>,
    server_alive: Option<bool>,
    awaiting_respawn: bool,
    inventory: std::collections::BTreeMap<String, u64>,
    campaign_summary: String,
    monument_placed: u64,
    shelter_closed: bool,
}

/// Runtime teacher-capture directive parsed from the brain's latest decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BrainTeacherDirective {
    /// No decision frame currently held (startup or cleared while dead).
    None,
    /// Brain sent a decision without teacher capture (normal `drive` or plain `shadow`).
    Off,
    /// Brain sent `mode == "shadow"` with a non-empty `teacher_stage`.
    Active {
        stage: String,
        demo_session_id: Option<String>,
    },
}

/// Active demonstration provenance stamped on observations and frames while
/// runtime teacher capture is active (default OFF).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TeacherProvenance {
    pub action_source: String,
    pub demo_session_id: String,
    pub controller_mode: String,
    pub stage: String,
}

pub struct MandersLink {
    out: Option<SyncSender<OutboundFrame>>,
    wake: wake::WakeSender,
    storage: Arc<StorageManager>,
    shutdown: Arc<AtomicBool>,
    done_rx: Option<Receiver<()>>,
    /// Last decision text from the brain, for status reporting.
    pub last_decision: Arc<Mutex<Option<String>>>,
    last_sent: Option<Instant>,
    /// Observation sequence the most recently spooled observation carries.
    /// A brain decision answers the observation that was live when it arrived.
    last_obs_seq: AtomicU64,
    /// Per-decision timing state keyed by `decision_id`, guarded by `timing`.
    timing: Arc<Mutex<TimingStore>>,
    session: String,
    prev: Option<PrevObs>,
    last_sites_sha: Option<String>,
    last_sites_id: Option<String>,
    sites_seq: u64,
    obs_since_sites_snap: u32,
    /// Last sent sharp-event state for immediate extra observations.
    sharp_state: SharpEventState,
    /// Contract v3 life-episode boundary tracker (steps advance 1 per emitted observation).
    episode: super::gear::contract_v3::EpisodeTracker,
    /// Last server-confirmed inventory observed while alive, attached to death outcomes.
    last_alive_inventory: BTreeMap<String, u64>,
    /// Active runtime teacher-capture provenance override (default `None`).
    teacher_provenance: Option<TeacherProvenance>,
}

fn load_config() -> Option<(String, String)> {
    if let Ok(url) = std::env::var("MANDERS_URL") {
        if !url.trim().is_empty() {
            return Some((url, std::env::var("MANDERS_TOKEN").unwrap_or_default()));
        }
    }
    let exe = std::env::current_exe().ok()?;
    let text = std::fs::read_to_string(exe.parent()?.join("manders.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some((
        value.get("url")?.as_str()?.to_string(),
        value
            .get("token")
            .and_then(|t| t.as_str())
            .unwrap_or_default()
            .to_string(),
    ))
}

pub(super) fn client_build_id() -> &'static str {
    option_env!("POULYGON_BUILD_TAG").unwrap_or(env!("CARGO_PKG_VERSION"))
}

const CONTRACT_VERSION: &str = "3.0-draft";
const ACTION_SOURCE_NEURAL: &str = "neural";

impl MandersLink {
    pub fn from_env(storage: Arc<StorageManager>) -> Self {
        let session = format!(
            "client-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        );
        let shutdown = Arc::new(AtomicBool::new(false));
        let Some((url, token)) = load_config() else {
            return Self {
                out: None,
                wake: wake::noop(),
                storage,
                shutdown,
                done_rx: None,
                last_decision: Arc::new(Mutex::new(None)),
                last_sent: None,
                last_obs_seq: AtomicU64::new(0),
                timing: Arc::new(Mutex::new(TimingStore::default())),
                session,
                prev: None,
                last_sites_sha: None,
                last_sites_id: None,
                sites_seq: 0,
                obs_since_sites_snap: 0,
                sharp_state: SharpEventState::default(),
                episode: Default::default(),
                last_alive_inventory: BTreeMap::new(),
                teacher_provenance: None,
            };
        };
        let (sender, receiver) = sync_channel::<OutboundFrame>(64);
        let (wake_tx, wake_rx) = wake::pair();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let decisions = Arc::new(Mutex::new(None));
        let timing = Arc::new(Mutex::new(TimingStore::default()));
        let thread_decisions = Arc::clone(&decisions);
        let thread_timing = Arc::clone(&timing);
        let thread_session = session.clone();
        let thread_storage = Arc::clone(&storage);
        let thread_shutdown = Arc::clone(&shutdown);
        let spawned = std::thread::Builder::new()
            .name("manders-link".into())
            .spawn(move || {
                struct DoneSignal(mpsc::Sender<()>);
                impl Drop for DoneSignal {
                    fn drop(&mut self) {
                        let _ = self.0.send(());
                    }
                }
                let _signal = DoneSignal(done_tx);
                run_link(
                    url,
                    token,
                    thread_session,
                    receiver,
                    wake_rx,
                    thread_decisions,
                    thread_timing,
                    thread_storage,
                    thread_shutdown,
                );
            })
            .is_ok();
        Self {
            out: Some(sender),
            wake: wake_tx,
            storage,
            shutdown,
            done_rx: spawned.then_some(done_rx),
            last_decision: decisions,
            last_sent: None,
            last_obs_seq: AtomicU64::new(0),
            timing,
            session,
            prev: None,
            last_sites_sha: None,
            last_sites_id: None,
            sites_seq: 0,
            obs_since_sites_snap: 0,
            sharp_state: SharpEventState::default(),
            episode: Default::default(),
            last_alive_inventory: BTreeMap::new(),
            teacher_provenance: None,
        }
    }

    pub fn enabled(&self) -> bool {
        self.out.is_some()
    }

    /// Updates runtime teacher-capture provenance stamped on outgoing frames.
    pub fn set_teacher_provenance(&mut self, provenance: Option<TeacherProvenance>) {
        self.teacher_provenance = provenance;
    }

    /// Inspects the latest brain decision for a runtime teacher-capture window
    /// (`mode == "shadow"` plus a non-empty `teacher_stage`).
    pub fn teacher_directive(&self) -> BrainTeacherDirective {
        let Ok(guard) = self.last_decision.lock() else {
            return BrainTeacherDirective::None;
        };
        let Some(text) = guard.as_deref() else {
            return BrainTeacherDirective::None;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return BrainTeacherDirective::None;
        };
        let mode = value.get("mode").and_then(|m| m.as_str()).unwrap_or("shadow");
        let stage = value
            .get("teacher_stage")
            .and_then(|v| v.as_str())
            .or_else(|| {
                value
                    .get("params")
                    .and_then(|p| p.get("teacher_stage"))
                    .and_then(|v| v.as_str())
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if mode == "shadow"
            && let Some(stage) = stage
        {
            let demo_session_id = value
                .get("demo_session_id")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    value
                        .get("params")
                        .and_then(|p| p.get("demo_session_id"))
                        .and_then(|v| v.as_str())
                })
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            BrainTeacherDirective::Active {
                stage: stage.to_owned(),
                demo_session_id,
            }
        } else {
            BrainTeacherDirective::Off
        }
    }

    fn stamp(&self, message: &mut serde_json::Value) {
        if let Some(prov) = self.teacher_provenance.as_ref() {
            if message.get("action_source").is_none_or(serde_json::Value::is_null) {
                message["action_source"] = serde_json::json!(prov.action_source);
            }
            if message
                .get("demo_session_id")
                .is_none_or(serde_json::Value::is_null)
            {
                message["demo_session_id"] = serde_json::json!(prov.demo_session_id);
            }
            if message
                .get("controller_mode")
                .is_none_or(serde_json::Value::is_null)
            {
                message["controller_mode"] = serde_json::json!(prov.controller_mode);
            }
            if message.get("stage").is_none_or(serde_json::Value::is_null) {
                message["stage"] = serde_json::json!(prov.stage);
            }
        } else if message.get("action_source").is_none_or(serde_json::Value::is_null) {
            message["action_source"] = serde_json::json!(ACTION_SOURCE_NEURAL);
        }
        message["client_build"] = serde_json::json!(client_build_id());
        message["contract_version"] = serde_json::json!(CONTRACT_VERSION);
    }

    /// Session label and latest observation sequence for keyframe attribution.
    pub fn identity(&self) -> (String, u64, String) {
        (
            self.session.clone(),
            self.last_obs_seq.load(Ordering::Acquire),
            self.storage.epoch(),
        )
    }

    fn send_live_best_effort(&self, message: &serde_json::Value) {
        if let Some(out) = &self.out {
            if out
                .try_send(OutboundFrame {
                    payload: message.to_string(),
                    obs_stamp: None,
                })
                .is_ok()
            {
                self.wake.notify();
            }
        }
    }

    fn record_and_send(&self, mut message: serde_json::Value) -> bool {
        let is_observation = message.get("kind").and_then(|k| k.as_str()) == Some("observation");
        let (queued_at, queued_monotonic_ms) = if is_observation {
            let at = now_epoch_secs();
            let mono = now_monotonic_ms();
            if let Some(obj) = message.as_object_mut() {
                obj.insert("observation_sent_at".into(), serde_json::json!(at));
                obj.insert(
                    "observation_sent_monotonic_ms".into(),
                    serde_json::json!(mono),
                );
            }
            (at, mono)
        } else {
            (0., 0.)
        };
        match self.storage.append_json("observations", message.clone()) {
            Ok(seq) => {
                self.last_obs_seq.store(seq, Ordering::Release);
                if let Some(obj) = message.as_object_mut() {
                    obj.insert("seq".into(), serde_json::json!(seq));
                    obj.insert(
                        "install_id".into(),
                        serde_json::json!(self.storage.install_id()),
                    );
                    obj.insert("epoch".into(), serde_json::json!(self.storage.epoch()));
                }
                let obs_stamp = if is_observation {
                    let state_tick = message
                        .get("observation_state_tick")
                        .and_then(|v| v.as_u64());
                    let sent_tick = message
                        .get("observation_sent_tick")
                        .and_then(|v| v.as_u64())
                        .or(state_tick);
                    let expects_decision = message
                        .get("candidates")
                        .and_then(|c| c.as_array())
                        .is_some_and(|arr| !arr.is_empty());
                    Some((
                        ObservationStateStamp {
                            seq,
                            state_at: message
                                .get("observation_state_at")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.),
                            state_monotonic_ms: message
                                .get("observation_state_monotonic_ms")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.),
                            state_tick,
                            queued_at,
                            queued_monotonic_ms,
                            sent_at: queued_at,
                            sent_monotonic_ms: queued_monotonic_ms,
                            sent_tick,
                        },
                        expects_decision,
                    ))
                } else {
                    None
                };
                if let Some(out) = &self.out {
                    if out
                        .try_send(OutboundFrame {
                            payload: message.to_string(),
                            obs_stamp,
                        })
                        .is_ok()
                    {
                        self.wake.notify();
                    }
                }
                true
            }
            Err(err) => {
                self.storage
                    .trigger_stop(&format!("observation spool failed: {err}"));
                false
            }
        }
    }

    /// Spools and best-effort live-sends one keyframe. Kept behind the
    /// `POULYGON_KEYFRAMES=1` gate by the caller so an unknowing brain is
    /// unaffected: a `kind:keyframe` frame is additive on both paths.
    pub fn keyframe(&self, message: serde_json::Value) {
        if self.storage.append_json("keyframes", message.clone()).is_ok() {
            self.send_live_best_effort(&message);
        }
    }

    pub fn observer_scene(&self, dimension: i32) -> String { format!("{}:{dimension}", self.session) }

    fn outcome(&self, t: f64, label: &str, detail: serde_json::Value) -> bool {
        let mut msg = serde_json::json!({
            "v": PROTOCOL_VERSION,
            "kind": "outcome",
            "session": self.session,
            "t": t,
            "detail": {"label": label, "data": detail},
        });
        self.stamp(&mut msg);
        self.record_and_send(msg)
    }

    /// Spool and best-effort live-send a behavior-menu outcome record.
    pub fn outcome_message(&self, mut message: serde_json::Value) {
        super::gear::survival::receipt(&mut message);
        message["v"] = serde_json::json!(PROTOCOL_VERSION);
        message["kind"] = serde_json::json!("outcome");
        if message["skill"].is_null() && message["choice"].is_string() {
            message["skill"] = message["choice"].clone();
        }
        message["session"] = serde_json::json!(self.session);
        self.stamp(&mut message);
        self.send_live_best_effort(&message);
        if let Err(err) = self.storage.append_json("observations", message) {
            self.storage
                .trigger_stop(&format!("outcome spool failed: {err}"));
        }
    }

    /// Spool and best-effort live-send a Contract v3 telemetry frame
    /// (`skill_started`, `skill_completed`, `skill_blocked`, `intervention`),
    /// preserving its `kind`.
    pub fn telemetry_frame(&self, mut message: serde_json::Value) {
        super::gear::survival::receipt(&mut message);
        message["v"] = serde_json::json!(PROTOCOL_VERSION);
        message["session"] = serde_json::json!(self.session);
        self.stamp(&mut message);
        self.send_live_best_effort(&message);
        if let Err(err) = self.storage.append_json("observations", message) {
            self.storage
                .trigger_stop(&format!("telemetry frame spool failed: {err}"));
        }
    }

    /// True while `observe()` is guaranteed to return immediately because the
    /// minimum sharp-event send interval has not elapsed since the last send.
    pub fn in_observation_cooldown(&self) -> bool {
        if self.out.is_none() {
            return true;
        }
        let interval = observation_interval();
        let min_interval = if state_change_observations() {
            SHARP_EVENT_MIN_INTERVAL.min(interval)
        } else {
            interval
        };
        self.last_sent
            .is_some_and(|at| at.elapsed() < min_interval)
    }

    /// Capture observation + derived outcomes durably into local spool FIRST,
    /// then emit best-effort live WebSocket messages. Compacts repeated `sites`
    /// map bulk with lossless `sites_snapshot` change/checkpoint events.
    pub fn observe(&mut self, mut observation: serde_json::Value) {
        if self.out.is_none() {
            return;
        }
        let now = Instant::now();
        let elapsed = self.last_sent.map_or(Duration::MAX, |at| now.duration_since(at));
        let interval = observation_interval();
        let sharp_enabled = state_change_observations();
        let min_interval = if sharp_enabled {
            SHARP_EVENT_MIN_INTERVAL.min(interval)
        } else {
            interval
        };
        if elapsed < min_interval {
            return;
        }
        let (sharp_event, next_sharp) = if sharp_enabled {
            self.sharp_state.evaluate(&observation)
        } else {
            (None, SharpEventState::default())
        };
        let periodic_due = elapsed >= interval;
        let sharp_triggered = sharp_event.is_some();
        if !periodic_due && !sharp_triggered {
            return;
        }
        self.last_sent = Some(now);
        if sharp_enabled {
            self.sharp_state = next_sharp;
        }
        let t = observation.get("t").and_then(|v| v.as_f64()).unwrap_or(0.);
        observation["state_change_triggered"] = serde_json::json!(sharp_triggered);
        observation["observation_trigger"] = serde_json::json!(sharp_event.unwrap_or("periodic"));
        let obs_alive = observation
            .get("alive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let (episode_id, step_index, episode_boundary, gru_state_id) =
            self.episode.next(&self.session, obs_alive);
        observation["episode_id"] = serde_json::json!(episode_id);
        observation["step_index"] = serde_json::json!(step_index);
        observation["episode_boundary"] = serde_json::json!(episode_boundary);
        observation["gru_state_id"] = serde_json::json!(gru_state_id);
        self.stamp(&mut observation);
        observation["missing_mask"] =
            super::gear::contract_v3::missing_mask(&observation);

        // Lossless sites change-event + periodic checkpoint compaction.
        // Brain recomputes authoritative sites_sha256; client links via monotonic sites_id.
        if let Some(sites) = observation.get("sites").cloned() {
            if sites.is_object() {
                let canonical = serde_json::to_vec(&sites).unwrap_or_default();
                let mut h = Sha256::new();
                h.update(&canonical);
                let sha = format!("{:x}", h.finalize());
                self.obs_since_sites_snap = self.obs_since_sites_snap.saturating_add(1);
                let need_snap = self.last_sites_sha.as_deref() != Some(sha.as_str())
                    || self.obs_since_sites_snap >= SITES_CHECKPOINT_INTERVAL
                    || self.last_sites_id.is_none();
                if need_snap {
                    self.sites_seq = self.sites_seq.saturating_add(1);
                    let sites_id = format!("{}:s{}", self.storage.epoch(), self.sites_seq);
                    let snap_msg = serde_json::json!({
                        "v": PROTOCOL_VERSION,
                        "kind": "sites_snapshot",
                        "session": self.session,
                        "t": t,
                        "sites_id": sites_id,
                        "sites": sites,
                    });
                    if !self.record_and_send(snap_msg) {
                        return;
                    }
                    self.last_sites_sha = Some(sha);
                    self.last_sites_id = Some(sites_id);
                    self.obs_since_sites_snap = 0;
                }
                let compact_sites = serde_json::json!({
                    "spawn": sites.get("spawn").cloned().unwrap_or(serde_json::Value::Null),
                    "home": sites.get("home").cloned().unwrap_or(serde_json::Value::Null),
                    "exit": sites.get("exit").cloned().unwrap_or(serde_json::Value::Null),
                    "_sites_id": self.last_sites_id,
                });
                observation["sites"] = compact_sites;
            }
        }

        let raw_alive = observation.get("alive").and_then(|v| v.as_bool());
        let raw_server_alive = observation.get("server_alive").and_then(|v| v.as_bool());
        // Preserve compatibility with trainers that treat `alive: null` as
        // `false` (death): after a known value has been observed, retain the
        // last known `alive` on transient unknown-health frames while
        // `server_alive: null`, `life_state: "unknown"`, `autonomy_active: false`,
        // and `candidates: []` explicitly record the uncertainty.
        if raw_alive.is_none()
            && let Some(last_known) = self.prev.as_ref().and_then(|prev| prev.alive)
        {
            observation["alive"] = serde_json::json!(last_known);
        }
        let prev_awaiting_respawn = self.prev.as_ref().is_some_and(|prev| prev.awaiting_respawn);
        let died_now = !prev_awaiting_respawn
            && self
                .prev
                .as_ref()
                .is_some_and(|prev| prev.server_alive == Some(true))
            && raw_server_alive == Some(false);
        let respawned_now = prev_awaiting_respawn && raw_alive == Some(true);
        let mut current = PrevObs {
            alive: raw_alive,
            server_alive: raw_server_alive,
            awaiting_respawn: (prev_awaiting_respawn || died_now) && !respawned_now,
            inventory: observation
                .get("inventory")
                .and_then(|v| v.as_object())
                .map(|items| {
                    items
                        .iter()
                        .map(|(id, n)| (id.clone(), n.as_u64().unwrap_or(0)))
                        .collect()
                })
                .unwrap_or_default(),
            campaign_summary: observation
                .get("campaign")
                .and_then(|c| c.get("summary"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            monument_placed: observation
                .get("campaign")
                .and_then(|c| c.get("monument_placed"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            shelter_closed: observation
                .get("shelter_closed")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        };
        if raw_alive == Some(true) && raw_server_alive == Some(true) {
            self.last_alive_inventory = current.inventory.clone();
        }
        if let Some(prev) = &self.prev {
            if died_now {
                let pre_death = if !self.last_alive_inventory.is_empty() {
                    &self.last_alive_inventory
                } else {
                    &prev.inventory
                };
                let mut death_msg = serde_json::json!({
                    "v": PROTOCOL_VERSION,
                    "kind": "outcome",
                    "session": self.session,
                    "t": t,
                    "detail": {
                        "label": "death",
                        "data": { "inventory_before_death": pre_death },
                    },
                    "before": { "inventory": pre_death },
                    "after": { "inventory": current.inventory },
                    "inventory_before_death": pre_death,
                });
                self.stamp(&mut death_msg);
                if !self.record_and_send(death_msg) {
                    return;
                }
            }
            if respawned_now && !self.outcome(t, "respawned", serde_json::json!({})) {
                return;
            }
            if prev.alive == Some(true) && raw_alive == Some(true) {
                let gained: Vec<(&String, u64)> = current
                    .inventory
                    .iter()
                    .filter_map(|(id, n)| {
                        let was = prev.inventory.get(id).copied().unwrap_or(0);
                        (*n > was).then_some((id, n - was))
                    })
                    .collect();
                if !gained.is_empty() {
                    let items: serde_json::Map<String, serde_json::Value> = gained
                        .iter()
                        .map(|(id, n)| (id.to_string(), serde_json::json!(n)))
                        .collect();
                    if !self.outcome(t, "items_gained", serde_json::Value::Object(items)) {
                        return;
                    }
                    if gained.iter().any(|(id, _)| id.ends_with("_sword"))
                        && !self.outcome(t, "weapon_gained", serde_json::json!({}))
                    {
                        return;
                    }
                    if gained.iter().any(|(id, _)| id.ends_with("_pickaxe"))
                        && !self.outcome(t, "tool_gained", serde_json::json!({}))
                    {
                        return;
                    }
                }
            }
            if !prev.shelter_closed
                && current.shelter_closed
                && !self.outcome(t, "shelter_closed", serde_json::json!({}))
            {
                return;
            }
            if prev.shelter_closed
                && !current.shelter_closed
                && !self.outcome(t, "shelter_left", serde_json::json!({}))
            {
                return;
            }
            if current.campaign_summary != prev.campaign_summary
                && !current.campaign_summary.is_empty()
                && !self.outcome(
                    t,
                    "campaign_changed",
                    serde_json::json!({"summary": current.campaign_summary}),
                )
            {
                return;
            }
            if current.monument_placed > prev.monument_placed
                && !self.outcome(
                    t,
                    "monument_placed",
                    serde_json::json!({"placed": current.monument_placed}),
                )
            {
                return;
            }
        }
        let mut message = observation;
        message["v"] = serde_json::json!(PROTOCOL_VERSION);
        message["kind"] = serde_json::json!("observation");
        message["session"] = serde_json::json!(self.session);
        // Update `prev` ONLY after durable spool capture succeeds so transitions
        // are never lost if a write fails. Carry forward the last known life
        // flags across transient unknown (`None`) readings so `true -> None -> false`
        // still records `death` and `None -> true` never records a bogus `respawned`.
        if self.record_and_send(message) {
            if current.alive.is_none() {
                current.alive = self.prev.as_ref().and_then(|prev| prev.alive);
            }
            if current.server_alive.is_none() {
                current.server_alive = self.prev.as_ref().and_then(|prev| prev.server_alive);
            }
            self.prev = Some(current);
        }
    }

    /// Monotonic milliseconds since this process's timing origin.
    pub fn monotonic_now_ms(&self) -> f64 {
        now_monotonic_ms()
    }

    /// Whether the current brain decision has already been consumed by a tick.
    pub fn decision_pending(&self) -> bool {
        let Ok(Some(text)) = self.last_decision.lock().map(|guard| guard.clone()) else {
            return false;
        };
        let Some(id) = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| value.get("decision_id").and_then(|v| v.as_str()).map(str::to_string))
        else {
            return false;
        };
        let Ok(timing) = self.timing.lock() else {
            return false;
        };
        timing.is_pending(&id)
    }

    pub(super) fn campaign_generation(&self) -> u64 {
        self.timing.lock().map_or(0, |store| store.connection)
    }

    /// Snapshot of the current state-to-action timing for observation records.
    pub fn timing_snapshot(&self) -> DecisionTiming {
        self.timing
            .lock()
            .map(|t| t.latest.clone())
            .unwrap_or_default()
    }

    /// Latest brain decision as (candidate, mode, expires_in_ms,
    /// answered_observation_seq, decision_id), parsed fresh each call. The
    /// caller applies drive-mode decisions only to candidates it offered.
    /// `answered_observation_seq` is the observation that the decision answered
    /// (falling back to the latest spooled sequence if unavailable);
    /// `decision_id` is the raw id from the brain frame.
    pub fn decision(
        &self,
        tick: Option<u64>,
    ) -> Option<(String, String, u64, Option<u64>, Option<String>)> {
        let text = self.last_decision.lock().ok()?.clone()?;
        let value: serde_json::Value = serde_json::from_str(&text).ok()?;
        let fallback_seq = self.last_obs_seq.load(Ordering::Acquire);
        let decision_id = value
            .get("decision_id")
            .and_then(|id| id.as_str())
            .map(str::to_string);
        let answered_seq = decision_id
            .as_deref()
            .and_then(|id| self.timing.lock().ok()?.mark_consumed(id, tick))
            .or_else(|| value.get("obs_seq").and_then(|v| v.as_u64()))
            .or((fallback_seq != 0).then_some(fallback_seq));
        Some((
            value.get("candidate")?.as_str()?.to_string(),
            value
                .get("mode")
                .and_then(|m| m.as_str())
                .unwrap_or("shadow")
                .to_string(),
            value
                .get("expires_in_ms")
                .and_then(|e| e.as_u64())
                .unwrap_or(1500),
            answered_seq,
            decision_id,
        ))
    }

    /// Parameters carried by the most recent brain decision frame.
    pub fn decision_params(&self) -> std::collections::BTreeMap<String, serde_json::Value> {
        let Ok(Some(text)) = self.last_decision.lock().map(|d| d.clone()) else {
            return std::collections::BTreeMap::new();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            return std::collections::BTreeMap::new();
        };
        match value.get("params") {
            Some(serde_json::Value::Object(map)) => map
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            _ => std::collections::BTreeMap::new(),
        }
    }

    /// Mark the decision that was actually applied at gear execution time and
    /// spool the complete state-to-action timing record in the client archive. The
    /// brain gets the same record as a live frame.
    pub fn record_applied(&self, decision_id: &str, tick: Option<u64>) {
        let applied_at = now_epoch_secs();
        let applied_monotonic_ms = now_monotonic_ms();
        let Some(timing) = self
            .timing
            .lock()
            .ok()
            .and_then(|mut store| store.take_unapplied(decision_id, applied_at, applied_monotonic_ms, tick))
        else {
            return;
        };
        let brain_decide_ms = match (timing.brain_received_at, timing.brain_answered_at) {
            (Some(rx), Some(ans)) => Some((ans - rx) * 1000.0),
            _ => None,
        };
        let build_delay_ms =
            timing.answered_queued_monotonic_ms - timing.answered_state_monotonic_ms;
        let queue_delay_ms =
            timing.answered_sent_monotonic_ms - timing.answered_queued_monotonic_ms;
        let send_delay_ms =
            timing.answered_sent_monotonic_ms - timing.answered_state_monotonic_ms;
        let roundtrip_ms = timing.received_monotonic_ms - timing.answered_sent_monotonic_ms;
        let apply_delay_ms = applied_monotonic_ms - timing.received_monotonic_ms;
        let state_to_decision_ms =
            timing.received_monotonic_ms - timing.answered_state_monotonic_ms;
        let sent_to_applied_ms = applied_monotonic_ms - timing.answered_sent_monotonic_ms;
        let latency_ms = applied_monotonic_ms - timing.answered_state_monotonic_ms;
        let record = serde_json::json!({
            "v": PROTOCOL_VERSION,
            "kind": "decision_timing",
            "session": self.session,
            "client_build": client_build_id(),
            "decision_id": timing.decision_id,
            "answered_observation_seq": timing.answered_observation_seq,
            "answered_observation_match": timing.answered_observation_match,
            "answered_state_at": timing.answered_state_at,
            "answered_state_monotonic_ms": timing.answered_state_monotonic_ms,
            "answered_state_tick": timing.answered_state_tick,
            "answered_queued_at": timing.answered_queued_at,
            "answered_queued_monotonic_ms": timing.answered_queued_monotonic_ms,
            "answered_sent_at": timing.answered_sent_at,
            "answered_sent_monotonic_ms": timing.answered_sent_monotonic_ms,
            "answered_sent_tick": timing.answered_sent_tick,
            "brain_received_at": timing.brain_received_at,
            "brain_answered_at": timing.brain_answered_at,
            "brain_decide_ms": brain_decide_ms,
            "state_at": timing.answered_state_at,
            "state_monotonic_ms": timing.answered_state_monotonic_ms,
            "state_tick": timing.answered_state_tick,
            "sent_at": timing.answered_sent_at,
            "sent_monotonic_ms": timing.answered_sent_monotonic_ms,
            "sent_tick": timing.answered_sent_tick,
            "decision_received_at": timing.received_at,
            "decision_received_monotonic_ms": timing.received_monotonic_ms,
            "decision_received_tick": timing.received_tick,
            "action_applied_at": applied_at,
            "action_applied_monotonic_ms": applied_monotonic_ms,
            "action_applied_tick": timing.applied_tick,
            "build_delay_ms": build_delay_ms,
            "queue_delay_ms": queue_delay_ms,
            "state_to_decision_ms": state_to_decision_ms,
            "sent_to_applied_ms": sent_to_applied_ms,
            "latency_ms": latency_ms,
            "send_delay_ms": send_delay_ms,
            "roundtrip_ms": roundtrip_ms,
            "apply_delay_ms": apply_delay_ms,
        });
        self.send_live_best_effort(&record);
        let _ = self.storage.append_json("observations", record);
    }

    /// Clears any retained brain decision so a pre-death or pre-hold choice
    /// cannot apply while the player is dead, held, or awaiting recovery.
    pub fn clear_decision(&self) {
        if let Ok(mut guard) = self.last_decision.lock() {
            *guard = None;
        }
        if let Ok(mut timing) = self.timing.lock() {
            timing.clear_latest();
        }
    }
}

/// Remote object acknowledgement from a `segment_ack`, when complete.
/// `generation` may arrive as a JSON string or number.
fn remote_ack_of(value: &serde_json::Value) -> Option<crate::storage::RemoteObjectAck> {
    let text = |key: &str| match value.get(key) {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let ack = crate::storage::RemoteObjectAck {
        bucket: text("bucket"),
        object: text("object"),
        generation: text("generation"),
    };
    ack.is_complete().then_some(ack)
}

/// Accepted archive status: `archived`, with `duplicate: true` on a
/// repeat (there is no `duplicate` status). Only this, with a matching
/// SHA, is proof; `conflict`/`retry_later` are not.
fn ack_is_archived(_value: &serde_json::Value, status: &str) -> bool {
    status == "archived"
}

fn log_link_event(storage: &StorageManager, last_msg: &mut Option<(String, u64)>, message: &str) {
    if let Some((prev, count)) = last_msg {
        if prev == message {
            *count += 1;
            if *count % 20 != 0 {
                return;
            }
            let _ = storage.append_log_line(
                "link_log",
                &format!("{message} (repeated {} times)", *count),
            );
            return;
        }
    }
    *last_msg = Some((message.to_owned(), 1));
    let _ = storage.append_log_line("link_log", message);
}

fn encode_segment_message(
    session: &str,
    seg: &crate::storage::ReadySegment,
) -> Result<String, String> {
    let raw =
        std::fs::read(&seg.path).map_err(|e| format!("read segment {}: {e}", seg.segment_id))?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&raw)
        .map_err(|e| format!("gzip segment {}: {e}", seg.segment_id))?;
    let gz = encoder
        .finish()
        .map_err(|e| format!("finish gzip {}: {e}", seg.segment_id))?;
    let data_b64 = base64::engine::general_purpose::STANDARD.encode(&gz);
    Ok(serde_json::json!({
        "v": PROTOCOL_VERSION,
        "kind": "segment",
        "session": session,
        "segment_id": seg.segment_id,
        "install_id": seg.install_id,
        "epoch": seg.epoch,
        "stream": seg.stream,
        "first_seq": seg.first_seq,
        "last_seq": seg.last_seq,
        "record_count": seg.record_count,
        "raw_sha256": seg.raw_sha256,
        "encoding": "gzip+base64",
        "data": data_b64,
    })
    .to_string())
}

impl Drop for MandersLink {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        drop(self.out.take());
        self.wake.notify();
        // Review 10 #1 + Review 11 #1/#2: bound link shutdown wait inside the shared 15 s
        // shutdown deadline (capped at 3 s) and record incomplete producer status on timeout.
        if let Some(rx) = self.done_rx.take() {
            let wait = self
                .storage
                .shutdown_remaining_capped(Duration::from_secs(3));
            if matches!(rx.recv_timeout(wait), Err(mpsc::RecvTimeoutError::Timeout)) {
                self.storage
                    .record_producer_incomplete("manders_link_timeout");
            }
        }
    }
}

fn run_link(
    url: String,
    token: String,
    session: String,
    receiver: Receiver<OutboundFrame>,
    wake_rx: wake::WakeReceiver,
    decisions: Arc<Mutex<Option<String>>>,
    timing: Arc<Mutex<TimingStore>>,
    storage: Arc<StorageManager>,
    shutdown: Arc<AtomicBool>,
) {
    let mut last_log = None;
    while !shutdown.load(Ordering::Acquire) {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            session_loop(
                &url,
                &token,
                &session,
                &receiver,
                &wake_rx,
                &decisions,
                &timing,
                &storage,
                &shutdown,
                &mut last_log,
            )
        }));
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match result {
            Ok(Ok(())) => break,
            Ok(Err(error)) => {
                log_link_event(&storage, &mut last_log, &format!("session ended: {error}"));
            }
            Err(_) => {
                log_link_event(&storage, &mut last_log, "link panicked");
            }
        }
        storage.seal_due_nonblocking();
        for _ in 0..25 {
            if shutdown.load(Ordering::Acquire) {
                return;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

fn connect(url: &str) -> Result<WebSocket<MaybeTlsStream<TcpStream>>, String> {
    let request = url
        .into_client_request()
        .map_err(|e| format!("bad MANDERS_URL: {e}"))?;
    let uri = request.uri().clone();
    let host = uri.host().ok_or("MANDERS_URL has no host")?.to_string();
    let secure = uri.scheme_str() == Some("wss");
    let port = uri.port_u16().unwrap_or(if secure { 443 } else { 80 });
    let addr = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}:{port}: {e}"))?
        .next()
        .ok_or_else(|| format!("no address for {host}:{port}"))?;
    let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)
        .map_err(|e| format!("connect {host}:{port}: {e}"))?;
    let _ = stream.set_nodelay(true);
    // S5: use generous timeout during TLS + WebSocket handshake; tighten only afterwards.
    stream
        .set_read_timeout(Some(CONNECT_TIMEOUT))
        .map_err(|e| format!("set handshake read timeout: {e}"))?;
    stream
        .set_write_timeout(Some(IO_WRITE_TIMEOUT))
        .map_err(|e| format!("set write timeout: {e}"))?;
    let connector = if secure {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol versions: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        Some(Connector::Rustls(Arc::new(config)))
    } else {
        None
    };
    let (mut socket, _response) =
        client_tls_with_config(request, stream, Some(WebSocketConfig::default()), connector)
            .map_err(|e| format!("websocket handshake: {e}"))?;
    #[cfg(unix)]
    let post_handshake_read_timeout = Duration::from_millis(250);
    #[cfg(not(unix))]
    let post_handshake_read_timeout = Duration::from_millis(5);
    match socket.get_mut() {
        MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(post_handshake_read_timeout));
        }
        MaybeTlsStream::Rustls(s) => {
            let _ = s
                .get_mut()
                .set_read_timeout(Some(post_handshake_read_timeout));
        }
        _ => {}
    }
    Ok(socket)
}

#[cfg(unix)]
fn tcp_stream(socket: &WebSocket<MaybeTlsStream<TcpStream>>) -> Option<&TcpStream> {
    match socket.get_ref() {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::Rustls(s) => Some(s.get_ref()),
        _ => None,
    }
}

fn send_outbound_frame(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    frame: OutboundFrame,
    sent_obs_history: &mut VecDeque<ObservationStateStamp>,
    in_flight_obs: &mut VecDeque<ObservationStateStamp>,
) -> Result<(), String> {
    let wire_stamp = frame.obs_stamp.map(|(mut stamp, expects_decision)| {
        stamp.sent_at = now_epoch_secs();
        stamp.sent_monotonic_ms = now_monotonic_ms();
        (stamp, expects_decision)
    });
    socket
        .send(Message::text(frame.payload))
        .map_err(|e| format!("send live: {e}"))?;
    if let Some((stamp, expects_decision)) = wire_stamp {
        if sent_obs_history.len() >= MAX_TRACKED_OBSERVATIONS {
            sent_obs_history.pop_front();
        }
        sent_obs_history.push_back(stamp.clone());
        if expects_decision {
            if in_flight_obs.len() >= MAX_TRACKED_OBSERVATIONS {
                in_flight_obs.pop_front();
            }
            in_flight_obs.push_back(stamp);
        }
    }
    Ok(())
}

fn send_hello(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    token: &str,
    session: &str,
) -> Result<(), String> {
    let hello = serde_json::json!({
        "v": PROTOCOL_VERSION,
        "kind": "hello",
        "session": session,
        "token": token,
        "client_build": client_build_id(),
        "rule_version": "static-v1",
        "model_hint": null,
        "capabilities": ["arm_first", "relocate", "return_home", "enter_shelter",
            "hide", "hunt", "eat", "fight", "flee", "wait", "work", "spool-v1"],
    });
    socket
        .send(Message::text(hello.to_string()))
        .map_err(|e| format!("send hello: {e}"))?;
    Ok(())
}

fn session_loop(
    url: &str,
    token: &str,
    session: &str,
    receiver: &Receiver<OutboundFrame>,
    wake_rx: &wake::WakeReceiver,
    decisions: &Arc<Mutex<Option<String>>>,
    timing: &Arc<Mutex<TimingStore>>,
    storage: &Arc<StorageManager>,
    shutdown: &Arc<AtomicBool>,
    last_log: &mut Option<(String, u64)>,
) -> Result<(), String> {
    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut socket = connect(url)?;
    // Review 10 #1: recheck shutdown immediately after connect() so a late-returning
    // DNS/TCP/TLS attempt writes nothing after the main thread has moved on to final seal.
    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    send_hello(&mut socket, token, session)?;
    if shutdown.load(Ordering::Acquire) {
        return Ok(());
    }
    log_link_event(storage, last_log, &format!("connected to {url}"));

    let mut last_heartbeat = Instant::now();
    let mut last_seal_check = Instant::now();
    let mut spool_v1 = false;
    let mut in_flight_seg: Option<(String, Instant)> = None;
    let mut upload_backoff_until = Instant::now();
    let mut upload_backoff_secs = 2u64;
    let mut sent_obs_history: VecDeque<ObservationStateStamp> =
        VecDeque::with_capacity(MAX_TRACKED_OBSERVATIONS);
    let mut in_flight_obs: VecDeque<ObservationStateStamp> =
        VecDeque::with_capacity(MAX_TRACKED_OBSERVATIONS);
    #[cfg(unix)]
    let mut pending_frame: Option<OutboundFrame> = None;
    #[cfg(not(unix))]
    let _ = wake_rx;

    while !shutdown.load(Ordering::Acquire) {
        #[cfg(unix)]
        if let Some(frame) = pending_frame.take() {
            send_outbound_frame(&mut socket, frame, &mut sent_obs_history, &mut in_flight_obs)?;
        }
        loop {
            match receiver.try_recv() {
                Ok(frame) => {
                    send_outbound_frame(
                        &mut socket,
                        frame,
                        &mut sent_obs_history,
                        &mut in_flight_obs,
                    )?;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ok(()),
            }
        }
        if last_seal_check.elapsed() >= Duration::from_secs(5) {
            last_seal_check = Instant::now();
            storage.seal_due_nonblocking();
            // Continuous console/supervisor capture on the existing 5 s tick
            // (no new scheduler): tail active logs and import rotated logs
            // into launch_logs; sealed segments upload below as usual.
            if spool_v1 {
                if let Err(err) =
                    storage.poll_launch_log_tails(crate::storage::TAIL_POLL_MAX_BYTES, false)
                {
                    log_link_event(storage, last_log, &format!("launch log tail failed: {err}"));
                }
                if let Err(err) = import_survival_logs(storage, 1) {
                    log_link_event(
                        storage,
                        last_log,
                        &format!("launch log import failed: {err}"),
                    );
                }
                let _ = storage.reap_acknowledged_launch_logs();
            }
        }
        // Upload one sealed segment at a time when server supports spool-v1.
        if spool_v1 && in_flight_seg.is_none() && Instant::now() >= upload_backoff_until {
            if let Some(seg) = storage.list_ready_segments().into_iter().next() {
                let payload = encode_segment_message(session, &seg)?;
                socket
                    .send(Message::text(payload))
                    .map_err(|e| format!("send segment {}: {e}", seg.segment_id))?;
                in_flight_seg = Some((seg.segment_id, Instant::now()));
            }
        }
        if let Some((ref sid, sent_at)) = in_flight_seg {
            if sent_at.elapsed() >= Duration::from_secs(45) {
                return Err(format!("segment ack timeout for {sid}"));
            }
        }
        if last_heartbeat.elapsed() >= Duration::from_secs(20) {
            last_heartbeat = Instant::now();
            let heartbeat = serde_json::json!({
                "v": PROTOCOL_VERSION, "kind": "heartbeat", "session": session,
            });
            socket
                .send(Message::text(heartbeat.to_string()))
                .map_err(|e| format!("send heartbeat: {e}"))?;
        }
        #[cfg(unix)]
        let nonblocking_reads = tcp_stream(&socket)
            .and_then(|s| s.set_nonblocking(true).ok())
            .is_some();
        #[cfg(not(unix))]
        let nonblocking_reads = false;

        let read_result: Result<(), String> = loop {
            match socket.read() {
                Ok(Message::Text(text)) => {
                    let text: &str = &text;
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                        match value.get("kind").and_then(|k| k.as_str()) {
                            Some("welcome") => {
                                if let Ok(mut store) = timing.lock() {
                                    store.connection = store.connection.saturating_add(1);
                                    store.served_version = None;
                                }
                                spool_v1 = value
                                    .get("capabilities")
                                    .and_then(|c| c.as_array())
                                    .is_some_and(|arr| {
                                        arr.iter().any(|v| v.as_str() == Some("spool-v1"))
                                    });
                            }
                            Some("home_claim") => {
                                super::home_claim::push_link_claim(&value);
                            }
                            Some("chat_reply") => {
                                super::chat_reply::push_link_reply(&value);
                            }
                            Some("decision") => {
                                if shutdown.load(Ordering::Acquire) {
                                    break Ok(());
                                }
                                let received_at = now_epoch_secs();
                                let received_monotonic_ms = now_monotonic_ms();
                                let _ = storage.append_json("decisions", value.clone());
                                let id = value
                                    .get("decision_id")
                                    .and_then(|id| id.as_str())
                                    .unwrap_or_default()
                                    .to_string();
                                let wire_obs_seq =
                                    value.get("obs_seq").and_then(|v| v.as_u64());
                                let brain_received_at =
                                    value.get("obs_received_at").and_then(|v| v.as_f64());
                                let brain_answered_at =
                                    value.get("answered_at").and_then(|v| v.as_f64());
                                let (matched_stamp, match_kind) =
                                    if let Some(obs_seq) = wire_obs_seq {
                                        while in_flight_obs
                                            .front()
                                            .is_some_and(|s| s.seq <= obs_seq)
                                        {
                                            in_flight_obs.pop_front();
                                        }
                                        let found = sent_obs_history
                                            .iter()
                                            .rev()
                                            .find(|s| s.seq == obs_seq)
                                            .cloned();
                                        (found, Some("obs_seq"))
                                    } else {
                                        while in_flight_obs.len() > 1
                                            && in_flight_obs.front().is_some_and(|s| {
                                                received_monotonic_ms - s.sent_monotonic_ms
                                                    > STALE_IN_FLIGHT_OBS_MS
                                            })
                                        {
                                            in_flight_obs.pop_front();
                                        }
                                        (in_flight_obs.pop_front(), Some("wire_fifo"))
                                    };
                                let stamp = matched_stamp.unwrap_or_default();
                                let answered_seq =
                                    wire_obs_seq.or((stamp.seq != 0).then_some(stamp.seq));
                                let entry = DecisionTiming {
                                    decision_id: id,
                                    answered_observation_seq: answered_seq,
                                    answered_observation_match: (stamp.seq != 0)
                                        .then_some(match_kind)
                                        .flatten(),
                                    answered_state_at: stamp.state_at,
                                    answered_state_monotonic_ms: stamp.state_monotonic_ms,
                                    answered_state_tick: stamp.state_tick,
                                    answered_queued_at: stamp.queued_at,
                                    answered_queued_monotonic_ms: stamp.queued_monotonic_ms,
                                    answered_sent_at: stamp.sent_at,
                                    answered_sent_monotonic_ms: stamp.sent_monotonic_ms,
                                    answered_sent_tick: stamp.sent_tick,
                                    brain_received_at,
                                    brain_answered_at,
                                    state_at: stamp.state_at,
                                    state_monotonic_ms: stamp.state_monotonic_ms,
                                    state_tick: stamp.state_tick,
                                    sent_at: stamp.sent_at,
                                    sent_monotonic_ms: stamp.sent_monotonic_ms,
                                    sent_tick: stamp.sent_tick,
                                    received_at,
                                    received_monotonic_ms,
                                    received_tick: None,
                                    ..DecisionTiming::default()
                                };
                                if let Ok(mut store) = timing.lock() {
                                    if let Some(version) = value.get("model_version").and_then(|v| v.as_str()) {
                                        if store.served_version.as_deref().is_some_and(|old| old != version) {
                                            store.connection = store.connection.saturating_add(1);
                                        }
                                        if store.served_version.as_deref() != Some(version) {
                                            store.served_version = Some(version.to_owned());
                                        }
                                    }
                                    store.record_received(entry);
                                }
                                if let Ok(mut slot) = decisions.lock() {
                                    *slot = Some(text.to_string());
                                }
                            }
                            Some("segment_ack") => {
                                let sid = value
                                    .get("segment_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                let status = value
                                    .get("status")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                let ack_sha = value
                                    .get("sha256")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or_default();
                                if in_flight_seg.as_ref().is_some_and(|(cur, _)| cur == sid) {
                                    in_flight_seg = None;
                                }
                                if ack_is_archived(&value, status) {
                                    let remote_ack = remote_ack_of(&value);
                                    match storage.acknowledge_segment_with_ack(
                                        sid,
                                        ack_sha,
                                        remote_ack.as_ref(),
                                    ) {
                                        Ok(true) => {
                                            upload_backoff_secs = 2;
                                        }
                                        Ok(false) => {
                                            log_link_event(
                                                storage,
                                                last_log,
                                                &format!("ack hash mismatch ignored for {sid}"),
                                            );
                                            upload_backoff_until = Instant::now()
                                                + Duration::from_secs(upload_backoff_secs);
                                            upload_backoff_secs = (upload_backoff_secs * 2).min(60);
                                        }
                                        Err(err) => {
                                            log_link_event(
                                                storage,
                                                last_log,
                                                &format!("ack delete failed for {sid}: {err}"),
                                            );
                                            upload_backoff_until = Instant::now()
                                                + Duration::from_secs(upload_backoff_secs);
                                            upload_backoff_secs = (upload_backoff_secs * 2).min(60);
                                        }
                                    }
                                } else if status == "rejected" || status == "conflict" {
                                    let reason = value
                                        .get("reason")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(status);
                                    let _ = storage.quarantine_segment(sid, reason);
                                    log_link_event(
                                        storage,
                                        last_log,
                                        &format!("segment {sid} quarantined ({status}: {reason})"),
                                    );
                                    upload_backoff_secs = 2;
                                } else {
                                    log_link_event(
                                        storage,
                                        last_log,
                                        &format!(
                                            "segment {sid} not archived ({status}); retrying"
                                        ),
                                    );
                                    upload_backoff_until = Instant::now()
                                        + Duration::from_secs(upload_backoff_secs);
                                    upload_backoff_secs = (upload_backoff_secs * 2).min(60);
                                }
                            }
                            _ => {}
                        }
                    }
                    if !nonblocking_reads {
                        break Ok(());
                    }
                }
                Ok(Message::Close(_)) => break Err("brain closed the session".into()),
                Ok(_) => {
                    if !nonblocking_reads {
                        break Ok(());
                    }
                }
                Err(tungstenite::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::Interrupted =>
                {
                    continue;
                }
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    break Ok(());
                }
                Err(error) => break Err(format!("read: {error}")),
            }
        };
        #[cfg(unix)]
        if nonblocking_reads {
            if let Some(s) = tcp_stream(&socket) {
                let _ = s.set_nonblocking(false);
            }
        }
        read_result?;
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        let _ = socket.flush();

        #[cfg(unix)]
        {
            wake_rx.drain();
            match receiver.try_recv() {
                Ok(frame) => {
                    pending_frame = Some(frame);
                    continue;
                }
                Err(TryRecvError::Disconnected) => return Ok(()),
                Err(TryRecvError::Empty) => {}
            }
            if shutdown.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(s) = tcp_stream(&socket) {
                wake_rx.wait_readable(s, LINK_POLL_TIMEOUT_MS);
            }
        }
    }
    Ok(())
}

/// Outcome of one segment upload attempt. `Skipped` means the brain did not
/// archive this segment this time; the caller skips its stream for the rest
/// of the attempt and carries on with the others.
enum SegmentUpload {
    Archived,
    Quarantined,
    Skipped,
}

fn upload_one_segment(
    socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    session: &str,
    storage: &Arc<StorageManager>,
    seg: &crate::storage::ReadySegment,
) -> anyhow::Result<SegmentUpload> {
    // A local read failure (for example a locked file) skips this stream for
    // the rest of the attempt; the segment stays ready on disk.
    let payload = match encode_segment_message(session, seg) {
        Ok(payload) => payload,
        Err(_) => return Ok(SegmentUpload::Skipped),
    };
    socket
        .send(Message::text(payload))
        .map_err(|e| anyhow::anyhow!("send segment {}: {e}", seg.segment_id))?;
    let _ = socket.flush();
    let ack_deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < ack_deadline {
        match socket.read() {
            Ok(Message::Text(text)) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    if value.get("kind").and_then(|k| k.as_str()) == Some("segment_ack")
                        && value.get("segment_id").and_then(|v| v.as_str())
                            == Some(seg.segment_id.as_str())
                    {
                        let status = value
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let sha = value
                            .get("sha256")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        if ack_is_archived(&value, status) {
                            // A failed delete after acknowledgement (for
                            // example a locked file) skips this stream; the
                            // segment stays ready and the drain is incomplete.
                            let remote_ack = remote_ack_of(&value);
                            match storage.acknowledge_segment_with_ack(
                                &seg.segment_id,
                                sha,
                                remote_ack.as_ref(),
                            ) {
                                Ok(true) => return Ok(SegmentUpload::Archived),
                                Ok(false) => {}
                                Err(_) => return Ok(SegmentUpload::Skipped),
                            }
                        }
                        if status == "rejected" || status == "conflict" {
                            let reason = value
                                .get("reason")
                                .and_then(|v| v.as_str())
                                .unwrap_or(status);
                            let _ = storage.quarantine_segment(&seg.segment_id, reason);
                            return Ok(SegmentUpload::Quarantined);
                        }
                        // Any other status means this segment was not archived
                        // this time. It stays ready on disk; the caller skips
                        // its stream and continues with the other streams.
                        return Ok(SegmentUpload::Skipped);
                    }
                }
            }
            Ok(Message::Close(_)) => anyhow::bail!("Brain closed during segment upload"),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => anyhow::bail!("Read ack failed: {e}"),
        }
    }
    // No acknowledgement arrived in time. The segment stays ready on disk and
    // its stream is skipped for the rest of this attempt.
    Ok(SegmentUpload::Skipped)
}

fn note_link_segment(
    rec: &mut crate::storage::LaunchLogImportRecord,
    sealed: &[crate::storage::SealedSegment],
) {
    rec.segments
        .extend(sealed.iter().map(|s| s.segment_id.clone()));
    if let Some(first) = sealed.first() {
        rec.link_segment_id = first.segment_id.clone();
        rec.link_segment_sha256 = first.segment_sha256.clone();
    }
}

/// Import up to `max_files` rotated `survival-logs` files into the spool,
/// skipping any prefix already sealed by active-log tailing. Persists the
/// import manifest; never deletes a source (deletion needs brain acks).
/// Returns how many files were newly imported (link-only retries of an
/// already-imported file do not count). A record whose link is missing or
/// fails keeps its raw evidence (sha256, length, mtime) in the manifest
/// with `link_state: "unresolved"` and does not consume the per-pass
/// limit, so later files still import in the same pass. At the end of
/// the pass, at most one due remote proof is emitted for a `collecting`
/// record whose ranges and link are completely acknowledged, so a proof
/// that failed once is retried on this existing tick.
fn import_survival_logs(storage: &Arc<StorageManager>, max_files: usize) -> anyhow::Result<usize> {
    // Missing starts empty and corrupt is moved aside by the loader, so
    // capture can always proceed; unreadable skips this pass unchanged.
    let mut imports = storage.load_launch_log_imports_checked()?;
    let mut done = 0usize;
    let mut imported = 0usize;
    for path in storage.list_survival_logs() {
        if done >= max_files {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        // Cheap skip: same name, length and mtime already imported.
        let Some((file_len, mtime)) = crate::storage::StorageManager::launch_log_file_stat(&path)
        else {
            continue;
        };
        if let Some(rec) = imports.get(&name).cloned() {
            if rec.file_len == file_len
                && rec.file_len > 0
                && (rec.file_mtime_secs - mtime).abs() < 0.001
            {
                if rec.link_emitted {
                    continue;
                }
                // Only the link record is missing: retry it alone from the
                // stored hash, without re-importing the file's lines. A
                // legacy record may carry no source_id: compute it from
                // the file instead of leaving the link permanently stuck.
                let mut rec = rec;
                if rec.source_id.is_empty() {
                    rec.source_id = storage.launch_log_source_id(&path, &name);
                }
                let linked = if rec.source_id.is_empty() {
                    false
                } else {
                    match storage.import_source_link(
                        &rec.source_id,
                        &name,
                        rec.file_len,
                        &rec.sha256,
                    ) {
                        Ok(link_segs) => {
                            note_link_segment(&mut rec, &link_segs);
                            rec.link_emitted = true;
                            rec.link_state = "emitted".to_owned();
                            true
                        }
                        Err(err) => {
                            rec.link_state = "unresolved".to_owned();
                            let _ = storage.append_log_line(
                                "link_log",
                                &format!("launch log source link retry failed for {name}: {err}"),
                            );
                            false
                        }
                    }
                };
                if !linked && rec.link_state.is_empty() {
                    rec.link_state = "unresolved".to_owned();
                }
                imports.insert(name, rec);
                storage.save_launch_log_imports(&imports)?;
                // A failed or uncomputable link is retained above as raw
                // evidence with an explicit unresolved state, but it must
                // not consume this pass's limit: later files still import.
                if linked {
                    done += 1;
                }
                continue;
            }
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let mut h = Sha256::new();
        h.update(&bytes);
        let file_sha = format!("{:x}", h.finalize());
        if let Some(rec) = imports.get(&name).cloned() {
            if rec.sha256 == file_sha {
                if rec.link_emitted {
                    continue;
                }
                // Same content under a new mtime: refresh the stat fields
                // and retry the missing link alone.
                let mut rec = rec;
                rec.file_len = bytes.len() as u64;
                rec.file_mtime_secs = mtime;
                if rec.source_id.is_empty() {
                    rec.source_id = storage.launch_log_source_id(&path, &name);
                }
                let linked = if rec.source_id.is_empty() {
                    false
                } else {
                    match storage.import_source_link(
                        &rec.source_id,
                        &name,
                        rec.file_len,
                        &rec.sha256,
                    ) {
                        Ok(link_segs) => {
                            note_link_segment(&mut rec, &link_segs);
                            rec.link_emitted = true;
                            rec.link_state = "emitted".to_owned();
                            true
                        }
                        Err(err) => {
                            rec.link_state = "unresolved".to_owned();
                            let _ = storage.append_log_line(
                                "link_log",
                                &format!("launch log source link retry failed for {name}: {err}"),
                            );
                            false
                        }
                    }
                };
                if !linked && rec.link_state.is_empty() {
                    rec.link_state = "unresolved".to_owned();
                }
                imports.insert(name, rec);
                storage.save_launch_log_imports(&imports)?;
                if linked {
                    done += 1;
                }
                continue;
            }
        }
        let (volume_serial, file_index) =
            crate::storage::launch_log_file_identity(&path).unwrap_or((0, 0));
        let rec = if let Some((
            covered_end,
            prior_segs,
            prior_archived,
            prior_source,
            prior_ranges,
            prior_unprovable,
            prior_generation,
        )) = storage.tail_coverage_for_rotated(&path)
        {
            let source_id = if prior_source.is_empty() {
                storage.launch_log_source_id(&path, &name)
            } else {
                prior_source
            };
            let (range_segs, mut ranges, end) = storage.import_launch_log_range(
                &path,
                &name,
                &source_id,
                covered_end,
                prior_generation,
            )?;
            if end != bytes.len() as u64 {
                anyhow::bail!(
                    "rotated log {name} coverage ends at {end}, file is {}",
                    bytes.len()
                );
            }
            let mut segs = prior_segs;
            segs.extend(range_segs);
            // Carry tail proof across rotation, then add the remainder.
            let mut all_ranges = prior_ranges;
            all_ranges.append(&mut ranges);
            let unprovable = prior_unprovable
                || all_ranges.len() > crate::storage::MAX_RANGES_PER_FILE
                || all_ranges.iter().any(|r| !r.utf8_valid);
            if unprovable {
                all_ranges.clear();
            }
            crate::storage::LaunchLogImportRecord {
                sha256: file_sha,
                segments: segs,
                archived_segments: prior_archived,
                source_id,
                file_len: bytes.len() as u64,
                file_mtime_secs: mtime,
                link_emitted: false,
                link_state: "unresolved".to_owned(),
                proof_state: if unprovable {
                    "unprovable".to_owned()
                } else {
                    "collecting".to_owned()
                },
                ranges: all_ranges,
                volume_serial,
                file_index,
                ..Default::default()
            }
        } else {
            let (sha, segs, ranges) = storage.import_one_launch_log(&path)?;
            let unprovable = ranges.len() > crate::storage::MAX_RANGES_PER_FILE
                || ranges.iter().any(|r| !r.utf8_valid);
            crate::storage::LaunchLogImportRecord {
                source_id: storage.launch_log_source_id(&path, &name),
                sha256: sha,
                segments: segs,
                archived_segments: std::collections::BTreeSet::new(),
                file_len: bytes.len() as u64,
                file_mtime_secs: mtime,
                link_emitted: false,
                link_state: "unresolved".to_owned(),
                proof_state: if unprovable {
                    "unprovable".to_owned()
                } else {
                    "collecting".to_owned()
                },
                ranges: if unprovable { Vec::new() } else { ranges },
                volume_serial,
                file_index,
                ..Default::default()
            }
        };
        // Link the rotated filename to its generation before any future
        // cleanup could run; v6 itself never deletes the source. A failed
        // link stays `unresolved` with the evidence above; the file itself
        // was imported, so it counts, and its link is retried on a later
        // pass without consuming that pass's limit.
        let mut rec = rec;
        if rec.source_id.is_empty() {
            rec.source_id = storage.launch_log_source_id(&path, &name);
        }
        if !rec.source_id.is_empty() {
            match storage.import_source_link(&rec.source_id, &name, rec.file_len, &rec.sha256) {
                Ok(link_segs) => {
                    note_link_segment(&mut rec, &link_segs);
                    rec.link_emitted = true;
                    rec.link_state = "emitted".to_owned();
                }
                Err(err) => {
                    rec.link_state = "unresolved".to_owned();
                    let _ = storage.append_log_line(
                        "link_log",
                        &format!("launch log source link failed for {name}: {err}"),
                    );
                }
            }
        }
        imports.insert(name, rec);
        storage.save_launch_log_imports(&imports)?;
        done += 1;
        imported += 1;
    }
    // One due proof per pass, retried here instead of on the ACK path.
    storage.emit_one_due_proof();
    Ok(imported)
}

/// Result of one `upload-spool` drain attempt. `complete` is true only when
/// the attempt did not hit the deadline, no segment was skipped, no tail or
/// rotated-log import failed, no source link is left unresolved, and no ready
/// segment remains. Quarantined segments are kept on disk and reported, but
/// they do not block completeness.
pub struct DrainOutcome {
    pub archived: usize,
    pub complete: bool,
    pub quarantined: usize,
}

struct DrainProgress {
    archived: usize,
    quarantined: usize,
    skipped_streams: std::collections::HashSet<String>,
    skipped_any: bool,
    deadline_hit: bool,
}

impl DrainProgress {
    fn upload_ready(
        &mut self,
        socket: &mut WebSocket<MaybeTlsStream<TcpStream>>,
        session: &str,
        storage: &Arc<StorageManager>,
        deadline: Instant,
    ) -> anyhow::Result<()> {
        for seg in storage.list_ready_segments() {
            if Instant::now() >= deadline {
                self.deadline_hit = true;
                return Ok(());
            }
            if self.skipped_streams.contains(&seg.stream) {
                continue;
            }
            match upload_one_segment(socket, session, storage, &seg)? {
                SegmentUpload::Archived => self.archived += 1,
                SegmentUpload::Quarantined => self.quarantined += 1,
                SegmentUpload::Skipped => {
                    self.skipped_any = true;
                    self.skipped_streams.insert(seg.stream.clone());
                }
            }
        }
        Ok(())
    }
}

/// Standalone upload-only drain used by `poulygon-realms upload-spool` during
/// storage hold. Connects FIRST before importing any `survival-logs` file (C2),
/// drains existing ready segments, then imports and uploads survival logs one
/// file at a time with persistent import-manifest deduplication (C1/C2).
pub fn upload_spool_once(
    storage: &Arc<StorageManager>,
    max_duration: Duration,
) -> anyhow::Result<DrainOutcome> {
    let (url, token) =
        load_config().ok_or_else(|| anyhow::anyhow!("Manders URL/token not configured"))?;
    storage.seal_for_drain()?;

    // C2: Connect and verify spool-v1 BEFORE importing any survival-logs file.
    let session = format!("spool-drain-{}", storage.epoch());
    let mut socket = connect(&url).map_err(anyhow::Error::msg)?;
    send_hello(&mut socket, &token, &session).map_err(anyhow::Error::msg)?;

    let deadline = Instant::now() + max_duration;
    let mut spool_v1 = false;
    while Instant::now() < deadline {
        match socket.read() {
            Ok(Message::Text(text)) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                    if value.get("kind").and_then(|k| k.as_str()) == Some("welcome") {
                        spool_v1 = value
                            .get("capabilities")
                            .and_then(|c| c.as_array())
                            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some("spool-v1")));
                        break;
                    }
                }
            }
            Ok(Message::Close(_)) => anyhow::bail!("Brain closed connection before welcome"),
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => anyhow::bail!("Read welcome failed: {e}"),
        }
    }
    if !spool_v1 {
        anyhow::bail!("Brain does not advertise spool-v1; keeping local segments intact");
    }
    // Drain first: upload durable spool segments already on disk before
    // importing anything new, so a cap/reserve hold can still make progress.
    // A failed import afterwards must not stop the drain.
    let mut progress = DrainProgress {
        archived: 0,
        quarantined: 0,
        skipped_streams: std::collections::HashSet::new(),
        skipped_any: false,
        deadline_hit: false,
    };
    let mut import_failed = false;
    progress.upload_ready(&mut socket, &session, storage, deadline)?;
    // `upload-spool` never runs `play()`, so no tracing subscriber exists
    // here: drain failures go to the spool's own link_log stream instead.
    if let Err(err) = storage.poll_launch_log_tails(4 * 1024 * 1024, true) {
        import_failed = true;
        let _ = storage.append_log_line(
            "link_log",
            &format!("launch log tail during drain failed: {err}"),
        );
    }
    if let Err(err) = import_survival_logs(storage, 4) {
        import_failed = true;
        let _ = storage.append_log_line(
            "link_log",
            &format!("launch log import during drain failed: {err}"),
        );
    }
    progress.upload_ready(&mut socket, &session, storage, deadline)?;

    // Import any remaining rotated logs through the manifest-deduped
    // importer until none are left or the deadline passes, draining after
    // each batch. A pass that imports no new file can still have written
    // link records, so upload after it too before stopping. There is no
    // second whole-file import path: it ignored tail coverage, used a
    // different source_id, wrote no link record and stopped the drain on
    // error. Sources are never deleted here; v6+ retention is bounded by
    // the aggregate cap/hold, not silent cleanup.
    loop {
        if Instant::now() >= deadline {
            progress.deadline_hit = true;
            break;
        }
        match import_survival_logs(storage, 4) {
            Ok(0) => {
                progress.upload_ready(&mut socket, &session, storage, deadline)?;
                break;
            }
            Ok(_) => {
                progress.upload_ready(&mut socket, &session, storage, deadline)?;
            }
            Err(err) => {
                import_failed = true;
                let _ = storage.append_log_line(
                    "link_log",
                    &format!("launch log import during drain failed: {err}"),
                );
                break;
            }
        }
    }
    let link_unresolved = match storage.load_launch_log_imports_checked() {
        Ok(map) => map.values().any(|rec| !rec.link_emitted),
        Err(_) => true,
    };
    let complete = !progress.deadline_hit
        && !progress.skipped_any
        && !import_failed
        && !link_unresolved
        && storage.list_ready_segments().is_empty();
    Ok(DrainOutcome {
        archived: progress.archived,
        complete,
        quarantined: progress.quarantined,
    })
}
