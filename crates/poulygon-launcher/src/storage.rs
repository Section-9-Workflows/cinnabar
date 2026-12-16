//! Unified disk budget, free-space guard, and sealed spool segments.
//!
//! One `StorageManager` owns every bot-controlled byte on disk. All segment
//! writes, `sync_all()` calls, seals, and metadata persistence run on a single
//! dedicated background `spool-writer` thread behind a bounded queue so the
//! game/render thread never blocks on disk I/O or directory listings.

mod disk;
mod launch_logs;
mod log_sink;
mod state;
mod writer;
pub use launch_logs::{
    CompactProof, LaunchLogImportRecord, LaunchLogRange, MAX_PROOF_BYTES, MAX_RANGES_PER_FILE,
    RemoteObjectAck, TAIL_POLL_MAX_BYTES, file_identity as launch_log_file_identity,
};
pub use log_sink::SpoolLogSink;
pub use state::{Pressure, ReadySegment, StorageHoldError, StorageSnapshot};

use anyhow::{Context, Result, bail};
use disk::{
    alloc_round, count_dir_matching, dir_allocated_bytes, disk_space, load_or_create_install_id,
    make_random_hex, now_secs, parse_ready_filename, recover_open_segments, scan_bot_usage,
    sync_dir,
};
use state::{
    AVAILABILITY_UNAVAILABLE, EpochState, GapState, GapWindow, StartupEventState, compute_pressure,
    load_json_file, write_spool_meta_within_budget,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};
pub use writer::SealedSegment;
use writer::{SpoolWriterLoop, WriterCmd};

/// Dedicated process exit code telling the survival supervisor to enter hold
/// mode (drain spool via `upload-spool`) instead of relaunching or stopping forever.
pub const STORAGE_HOLD_EXIT_CODE: u8 = 75;

/// Total cap for bot-managed bytes on disk.
pub const DEFAULT_CAP_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// Minimum free-space reserve on the host filesystem: max(10 GiB, 10% of volume).
pub const MIN_RESERVE_BYTES: u64 = 10 * 1024 * 1024 * 1024;
pub const WARN_FREE_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;
pub const STOP_FREE_MARGIN_BYTES: u64 = 256 * 1024 * 1024;
pub const RESUME_FREE_MARGIN_BYTES: u64 = 1024 * 1024 * 1024;

pub const WARN_CAP_PCT: u64 = 70;
pub const STOP_CAP_PCT: u64 = 90;
pub const RESUME_CAP_PCT: u64 = 50;

pub const SEGMENT_MAX_BYTES: usize = 512 * 1024;
pub const SEGMENT_MAX_AGE: Duration = Duration::from_secs(60);
pub(super) const SYNC_INTERVAL: Duration = Duration::from_secs(1);
/// Single total wall-clock budget for all shutdown steps combined (well inside
/// the survival supervisor's 20 s kill limit).
pub const SHUTDOWN_TOTAL_BUDGET: Duration = Duration::from_secs(15);
const SHUTDOWN_RESERVE_BYTES: u64 = 4 * 1024 * 1024;
const WRITER_QUEUE_CAPACITY: usize = 4096;

pub(super) struct BudgetState {
    pub(super) state_dir: PathBuf,
    pub(super) spool_dir: PathBuf,
    pub(super) cap_bytes: u64,
    pub(super) reserve_bytes: u64,
    pub(super) used_bytes: u64,
    pub(super) in_flight_bytes: u64,
    pub(super) last_avail_bytes: u64,
    pub(super) last_space_check: Instant,
    pub(super) stop_reason: Option<String>,
    pub(super) shutdown_reserve_path: PathBuf,
}

pub(super) struct SharedState {
    pub(super) install_id: String,
    pub(super) epoch: String,
    pub(super) cap_bytes: u64,
    pub(super) reserve_bytes: u64,
    pub(super) budget: Mutex<BudgetState>,
    seq_counters: Mutex<BTreeMap<String, u64>>,
    gap_state: Mutex<GapState>,
    pub(super) gaps_dirty: AtomicBool,
    startup_events: Mutex<StartupEventState>,
    pub(super) track_lifecycle: bool,
    final_seal_attempted: AtomicBool,
    closed_for_appends: AtomicBool,
    pub(super) post_close_rejected_appends: AtomicU64,
    shutdown_deadline: Mutex<Option<Instant>>,
    producer_incomplete_reasons: Mutex<Vec<String>>,
    // Lock-free cached telemetry for zero-I/O game-thread reads.
    pub(super) used_atomic: AtomicU64,
    avail_atomic: AtomicU64,
    pub(super) ready_atomic: AtomicUsize,
    quarantined_atomic: AtomicUsize,
    pressure_atomic: AtomicU8,
    stop_flag: AtomicBool,
}

pub struct StorageManager {
    shared: Arc<SharedState>,
    writer_tx: SyncSender<WriterCmd>,
    /// Launch-log files already given a proof attempt in this run. A
    /// name is recorded before its attempt, so one bad file or a failed
    /// manifest save cannot reseal on every import pass; the next
    /// launcher run retries.
    proof_attempted: Mutex<BTreeSet<String>>,
}

impl SharedState {
    pub(super) fn publish_metrics(&self, b: &BudgetState, p: Pressure) {
        self.used_atomic.store(b.used_bytes, Ordering::Relaxed);
        self.avail_atomic
            .store(b.last_avail_bytes, Ordering::Relaxed);
        self.pressure_atomic.store(p as u8, Ordering::Relaxed);
        if p == Pressure::Stop {
            self.stop_flag.store(true, Ordering::Release);
        }
    }

    pub(super) fn trigger_stop(&self, reason: &str) {
        if let Ok(mut b) = self.budget.lock() {
            if b.stop_reason.is_none() {
                b.stop_reason = Some(reason.to_owned());
            }
            self.publish_metrics(&b, Pressure::Stop);
        } else {
            self.pressure_atomic
                .store(Pressure::Stop as u8, Ordering::Relaxed);
            self.stop_flag.store(true, Ordering::Release);
        }
    }

    pub(super) fn next_seq(&self, stream: &str) -> u64 {
        let mut map = self.seq_counters.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(stream.to_owned()).or_insert(0);
        *entry += 1;
        *entry
    }

    pub(super) fn rollback_seq_if_last(&self, stream: &str, seq: u64) {
        let mut map = self.seq_counters.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(stream) {
            if *entry == seq {
                *entry = seq.saturating_sub(1);
            }
        }
    }

    pub(super) fn stream_seq_snapshot(&self) -> BTreeMap<String, u64> {
        self.seq_counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn begin_shutdown(&self) -> Instant {
        let mut slot = self
            .shutdown_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *slot.get_or_insert_with(|| Instant::now() + SHUTDOWN_TOTAL_BUDGET)
    }

    pub(super) fn shutdown_remaining(&self) -> Duration {
        self.begin_shutdown()
            .saturating_duration_since(Instant::now())
    }

    pub(super) fn record_producer_incomplete(&self, reason: &str) {
        let mut reasons = self
            .producer_incomplete_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !reasons.iter().any(|r| r == reason) {
            reasons.push(reason.to_owned());
        }
    }

    pub(super) fn producer_incomplete_reasons(&self) -> Vec<String> {
        self.producer_incomplete_reasons
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn has_pending_gaps(&self) -> bool {
        !self
            .gap_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub(super) fn has_pending_startup_events(&self) -> bool {
        !self
            .startup_events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    pub(super) fn record_drop_gap(&self, stream: &str, seq: u64, availability: &str, reason: &str) {
        let mut state = self.gap_state.lock().unwrap_or_else(|e| e.into_inner());
        state.record(&self.epoch, stream, seq, availability, reason);
        self.gaps_dirty.store(true, Ordering::Release);
    }

    fn begin_emit_gaps(&self) -> Vec<GapWindow> {
        let mut state = self.gap_state.lock().unwrap_or_else(|e| e.into_inner());
        state.begin_emit()
    }

    fn finish_emit_gaps(&self, failed: Vec<GapWindow>) {
        let mut state = self.gap_state.lock().unwrap_or_else(|e| e.into_inner());
        state.finish_emit(failed);
        self.gaps_dirty.store(true, Ordering::Release);
    }

    fn apply_meta_delta(&self, delta: Option<(u64, u64, u64)>) -> bool {
        let Some((old_alloc, new_alloc, avail)) = delta else {
            return false;
        };
        if let Ok(mut b) = self.budget.lock() {
            b.used_bytes = b
                .used_bytes
                .saturating_sub(old_alloc)
                .saturating_add(new_alloc);
            if avail > 0 {
                b.last_avail_bytes = avail;
            }
            let p = compute_pressure(
                b.used_bytes,
                b.cap_bytes,
                b.last_avail_bytes,
                b.reserve_bytes,
            );
            self.publish_metrics(&b, p);
        }
        true
    }

    /// Persist `in_flight ∪ pending` gap windows atomically within budget (Review 10 #2/#3,
    /// Review 11 #5). Clears `gaps_dirty` under `gap_state` lock BEFORE snapshotting so a
    /// concurrent producer drop is never marked saved, restoring `gaps_dirty=true` on failure.
    pub(super) fn persist_pending_gaps_within_budget(&self) -> bool {
        let combined = {
            let state = self.gap_state.lock().unwrap_or_else(|e| e.into_inner());
            self.gaps_dirty.store(false, Ordering::Release);
            state.all_combined()
        };
        let (state_dir, spool_dir) = match self.budget.lock() {
            Ok(b) => (b.state_dir.clone(), b.spool_dir.clone()),
            Err(_) => {
                self.gaps_dirty.store(true, Ordering::Release);
                return false;
            }
        };
        let encoded = if combined.is_empty() {
            None
        } else {
            let Ok(bytes) = serde_json::to_vec(&combined) else {
                self.gaps_dirty.store(true, Ordering::Release);
                return false;
            };
            Some(bytes)
        };
        let ok = self.apply_meta_delta(write_spool_meta_within_budget(
            &state_dir,
            &spool_dir,
            "pending_gaps.json",
            encoded.as_deref(),
        ));
        if !ok {
            self.gaps_dirty.store(true, Ordering::Release);
        }
        ok
    }

    pub(super) fn persist_pending_gaps_if_dirty(&self) {
        if self.gaps_dirty.load(Ordering::Acquire) {
            let _ = self.persist_pending_gaps_within_budget();
        }
    }

    pub(super) fn begin_emit_startup_events(&self) -> Vec<serde_json::Value> {
        let mut st = self
            .startup_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.begin_emit()
    }

    pub(super) fn finish_emit_startup_events(&self, failed: Vec<serde_json::Value>) {
        let mut st = self
            .startup_events
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.finish_emit(failed);
    }

    pub(super) fn persist_startup_events_within_budget(&self) -> bool {
        let combined = {
            let st = self
                .startup_events
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.all_combined()
        };
        let (state_dir, spool_dir) = match self.budget.lock() {
            Ok(b) => (b.state_dir.clone(), b.spool_dir.clone()),
            Err(_) => return false,
        };
        let encoded = if combined.is_empty() {
            None
        } else {
            let Ok(bytes) = serde_json::to_vec(&combined) else {
                return false;
            };
            Some(bytes)
        };
        self.apply_meta_delta(write_spool_meta_within_budget(
            &state_dir,
            &spool_dir,
            "pending_startup_events.json",
            encoded.as_deref(),
        ))
    }

    pub(super) fn write_epoch_state_within_budget(
        &self,
        clean_close: bool,
        unclean_reasons: &[String],
    ) -> bool {
        let (state_dir, spool_dir) = match self.budget.lock() {
            Ok(b) => (b.state_dir.clone(), b.spool_dir.clone()),
            Err(_) => return false,
        };
        let state = EpochState {
            epoch: self.epoch.clone(),
            clean_close,
            unclean_reasons: unclean_reasons.to_vec(),
            stream_last_seq: self.stream_seq_snapshot(),
            updated_at: now_secs(),
        };
        let Ok(bytes) = serde_json::to_vec(&state) else {
            return false;
        };
        self.apply_meta_delta(write_spool_meta_within_budget(
            &state_dir,
            &spool_dir,
            "epoch_state.json",
            Some(&bytes),
        ))
    }

    pub(super) fn reserve_bytes(&self, worst_case: u64) -> Result<()> {
        let mut b = self
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage budget lock poisoned"))?;
        if b.last_space_check.elapsed() >= Duration::from_secs(2)
            || b.last_avail_bytes <= b.reserve_bytes.saturating_add(WARN_FREE_MARGIN_BYTES)
        {
            match disk_space(&b.state_dir) {
                Ok((_, avail)) => {
                    b.last_avail_bytes = avail;
                    b.last_space_check = Instant::now();
                }
                Err(err) => {
                    b.stop_reason = Some(err.to_string());
                    self.publish_metrics(&b, Pressure::Stop);
                    return Err(err);
                }
            }
        }
        let projected_used = b
            .used_bytes
            .saturating_add(b.in_flight_bytes)
            .saturating_add(worst_case);
        let projected_avail = b
            .last_avail_bytes
            .saturating_sub(b.in_flight_bytes)
            .saturating_sub(worst_case);
        let p = compute_pressure(
            projected_used,
            b.cap_bytes,
            projected_avail,
            b.reserve_bytes,
        );
        let cap_mib = b.cap_bytes / 1_048_576;
        let reserve_mib = b.reserve_bytes / 1_048_576;
        if p == Pressure::Stop {
            b.stop_reason.get_or_insert_with(|| {
                format!(
                    "budget exceeded: projected_used={}MiB/{}MiB projected_avail={}MiB reserve={}MiB",
                    projected_used / 1_048_576,
                    cap_mib,
                    projected_avail / 1_048_576,
                    reserve_mib
                )
            });
        }
        self.publish_metrics(&b, p);
        if projected_used > b.cap_bytes || projected_avail < b.reserve_bytes {
            bail!("Storage cap/reserve hard limit reached");
        }
        b.in_flight_bytes = b.in_flight_bytes.saturating_add(worst_case);
        Ok(())
    }

    pub(super) fn commit_bytes(
        &self,
        worst_case: u64,
        actual_delta: u64,
        failed_err: Option<&str>,
    ) {
        if let Ok(mut b) = self.budget.lock() {
            b.in_flight_bytes = b.in_flight_bytes.saturating_sub(worst_case);
            if let Some(reason) = failed_err {
                b.stop_reason.get_or_insert_with(|| reason.to_owned());
                self.publish_metrics(&b, Pressure::Stop);
            } else {
                b.used_bytes = b.used_bytes.saturating_add(actual_delta);
                let p = compute_pressure(
                    b.used_bytes,
                    b.cap_bytes,
                    b.last_avail_bytes,
                    b.reserve_bytes,
                );
                self.publish_metrics(&b, p);
            }
        }
    }
}

impl StorageManager {
    pub fn open(state_dir: &Path) -> Result<Arc<Self>> {
        Self::open_inner(state_dir, true)
    }

    /// Open storage strictly for `upload-spool` drain without disturbing gameplay `epoch_state.json`.
    pub fn open_for_drain(state_dir: &Path) -> Result<Arc<Self>> {
        Self::open_inner(state_dir, false)
    }

    fn open_inner(state_dir: &Path, track_lifecycle: bool) -> Result<Arc<Self>> {
        let (total, avail) = disk_space(state_dir).context("Cannot verify host free disk space")?;
        let reserve = MIN_RESERVE_BYTES.max(total / 10);
        let cap = std::env::var("MANDERS_SPOOL_CAP_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v >= 64 * 1024 * 1024)
            .unwrap_or(DEFAULT_CAP_BYTES);

        let spool_dir = state_dir.join("spool");
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&spool_dir)?;
        }
        #[cfg(windows)]
        launcher::accounts::private_directory(&spool_dir)?;

        let install_id = load_or_create_install_id(&spool_dir)?;
        let epoch = format!("run-{}-{}", now_secs() as u64, make_random_hex(4));
        let prior_epoch_state: Option<EpochState> = if track_lifecycle {
            load_json_file(&spool_dir.join("epoch_state.json"), &epoch)?
        } else {
            None
        };
        // Load the remaining saved state before recovery changes any file, so
        // a later load failure cannot strand truncation events in memory.
        let loaded_gaps =
            load_json_file::<Vec<GapWindow>>(&spool_dir.join("pending_gaps.json"), &epoch)?;
        let loaded_startup_events: Vec<serde_json::Value> =
            load_json_file(&spool_dir.join("pending_startup_events.json"), &epoch)?
                .unwrap_or_default();
        let recovery = recover_open_segments(&spool_dir, &install_id, &epoch)?;

        let shutdown_reserve_path = spool_dir.join(".shutdown_reserve");
        let used = scan_bot_usage(state_dir);
        let pressure = compute_pressure(used, cap, avail, reserve);

        if pressure != Pressure::Stop && !shutdown_reserve_path.exists() {
            if let Ok(f) = OpenOptions::new()
                .create(true)
                .write(true)
                .open(&shutdown_reserve_path)
            {
                let _ = f.set_len(SHUTDOWN_RESERVE_BYTES);
                let _ = f.sync_all();
            }
        }
        let used_after = scan_bot_usage(state_dir);
        let final_pressure = compute_pressure(used_after, cap, avail, reserve);
        let stop_reason = (final_pressure == Pressure::Stop).then(|| {
            format!(
                "used={}MiB/{}MiB avail={}MiB reserve={}MiB",
                used_after / 1_048_576,
                cap / 1_048_576,
                avail / 1_048_576,
                reserve / 1_048_576
            )
        });

        let ready_count = count_dir_matching(&spool_dir, Some(".ready"));
        let quarantined_count = count_dir_matching(&spool_dir.join("quarantine"), Some(".ready"));

        let mut initial_gap_state = GapState::default();
        if let Some(loaded) = loaded_gaps {
            initial_gap_state.merge_back(loaded);
        }

        let initial_startup = {
            let mut list = loaded_startup_events;
            let truncation_count = recovery.truncation_events.len();
            list.extend(recovery.truncation_events);
            if track_lifecycle {
                list.push(serde_json::json!({
                    "kind": "spool_epoch_open",
                    "opened_epoch": epoch,
                    "prior_epoch": prior_epoch_state.as_ref().map(|s| s.epoch.as_str()),
                    "prior_clean_close": prior_epoch_state.as_ref().map(|s| s.clean_close),
                    "prior_unclean_reasons": prior_epoch_state.as_ref().map(|s| &s.unclean_reasons),
                    "prior_stream_last_seq": prior_epoch_state.as_ref().map(|s| &s.stream_last_seq),
                    "recovered_open_segments": recovery.recovered_segments,
                    "recovered_truncation_events": truncation_count,
                    "unobservable_loss_windows": [
                        "records_in_writer_queue_at_hard_kill",
                        "records_written_to_open_after_last_sync_at_power_loss",
                    ],
                    "opened_at": now_secs(),
                }));
            }
            list
        };

        let shared = Arc::new(SharedState {
            install_id,
            epoch,
            cap_bytes: cap,
            reserve_bytes: reserve,
            budget: Mutex::new(BudgetState {
                state_dir: state_dir.to_path_buf(),
                spool_dir: spool_dir.clone(),
                cap_bytes: cap,
                reserve_bytes: reserve,
                used_bytes: used_after,
                in_flight_bytes: 0,
                last_avail_bytes: avail,
                last_space_check: Instant::now(),
                stop_reason,
                shutdown_reserve_path,
            }),
            seq_counters: Mutex::new(BTreeMap::new()),
            gap_state: Mutex::new(initial_gap_state),
            gaps_dirty: AtomicBool::new(false),
            startup_events: Mutex::new(StartupEventState {
                pending: initial_startup,
                in_flight: Vec::new(),
            }),
            track_lifecycle,
            final_seal_attempted: AtomicBool::new(false),
            closed_for_appends: AtomicBool::new(false),
            post_close_rejected_appends: AtomicU64::new(0),
            shutdown_deadline: Mutex::new(None),
            producer_incomplete_reasons: Mutex::new(Vec::new()),
            used_atomic: AtomicU64::new(used_after),
            avail_atomic: AtomicU64::new(avail),
            ready_atomic: AtomicUsize::new(ready_count),
            quarantined_atomic: AtomicUsize::new(quarantined_count),
            pressure_atomic: AtomicU8::new(final_pressure as u8),
            stop_flag: AtomicBool::new(final_pressure == Pressure::Stop),
        });

        // Save startup events before use in both modes. In game mode this also
        // runs BEFORE overwriting epoch_state.json so an unclean prior run is
        // never hidden by a second crash during a storage hold; drain mode
        // never touches epoch_state.json.
        if shared.persist_startup_events_within_budget() && track_lifecycle {
            let _ = shared.write_epoch_state_within_budget(false, &[]);
        }

        let (tx, rx) = mpsc::sync_channel::<WriterCmd>(WRITER_QUEUE_CAPACITY);
        let writer_loop = SpoolWriterLoop {
            shared: Arc::clone(&shared),
            spool_dir,
            open: BTreeMap::new(),
            abandoned_segments: 0,
            epoch_finalized: false,
            final_unclean_reasons: Vec::new(),
        };
        std::thread::Builder::new()
            .name("spool-writer".into())
            .spawn(move || writer_loop.run(rx))
            .context("Spawn spool writer thread")?;

        let mgr = Arc::new(Self {
            shared,
            writer_tx: tx,
            proof_attempted: Mutex::new(BTreeSet::new()),
        });
        let _ = mgr.writer_tx.try_send(WriterCmd::FlushPendingState);
        Ok(mgr)
    }

    pub fn can_resume(&self) -> Result<bool> {
        let mut b = self
            .shared
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?;
        let (_, avail) = disk_space(&b.state_dir)?;
        b.last_avail_bytes = avail;
        b.last_space_check = Instant::now();
        b.used_bytes = scan_bot_usage(&b.state_dir);
        let resume_cap = b.cap_bytes.saturating_mul(RESUME_CAP_PCT) / 100;
        let ok = b.used_bytes < resume_cap
            && avail >= b.reserve_bytes.saturating_add(RESUME_FREE_MARGIN_BYTES);
        let p = compute_pressure(b.used_bytes, b.cap_bytes, avail, b.reserve_bytes);
        if ok {
            b.stop_reason = None;
            self.shared.stop_flag.store(false, Ordering::Release);
        }
        self.shared.publish_metrics(&b, p);
        Ok(ok)
    }

    /// Measure current pressure from a fresh disk scan.
    pub fn fresh_pressure(&self) -> Result<Pressure> {
        let mut b = self
            .shared
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?;
        let (_, avail) = disk_space(&b.state_dir)?;
        b.last_avail_bytes = avail;
        b.last_space_check = Instant::now();
        b.used_bytes = scan_bot_usage(&b.state_dir);
        let p = compute_pressure(b.used_bytes, b.cap_bytes, avail, b.reserve_bytes);
        self.shared.publish_metrics(&b, p);
        Ok(p)
    }

    pub fn install_id(&self) -> String {
        self.shared.install_id.clone()
    }

    pub fn epoch(&self) -> String {
        self.shared.epoch.clone()
    }

    pub fn stop_requested(&self) -> bool {
        self.shared.stop_flag.load(Ordering::Acquire)
    }

    pub fn pressure(&self) -> Pressure {
        Pressure::from_u8(self.shared.pressure_atomic.load(Ordering::Relaxed))
    }

    pub fn trigger_stop(&self, reason: &str) {
        self.shared.trigger_stop(reason);
    }

    pub fn begin_shutdown(&self) -> Instant {
        self.shared.begin_shutdown()
    }

    pub fn shutdown_remaining_capped(&self, cap: Duration) -> Duration {
        self.shared.shutdown_remaining().min(cap)
    }

    pub fn record_producer_incomplete(&self, reason: &str) {
        self.shared.record_producer_incomplete(reason);
    }

    pub fn is_closing(&self) -> bool {
        self.shared.closed_for_appends.load(Ordering::Acquire)
    }

    /// Lock-free / zero-disk-I/O telemetry snapshot safe for the game loop.
    pub fn snapshot(&self) -> StorageSnapshot {
        let stop_reason = self
            .shared
            .budget
            .try_lock()
            .ok()
            .and_then(|b| b.stop_reason.clone());
        StorageSnapshot {
            pressure: self.pressure(),
            used_bytes: self.shared.used_atomic.load(Ordering::Relaxed),
            cap_bytes: self.shared.cap_bytes,
            avail_bytes: self.shared.avail_atomic.load(Ordering::Relaxed),
            reserve_bytes: self.shared.reserve_bytes,
            ready_segments: self.shared.ready_atomic.load(Ordering::Relaxed),
            quarantined_segments: self.shared.quarantined_atomic.load(Ordering::Relaxed),
            stop_reason,
        }
    }

    /// Non-blocking enqueue to the single spool writer thread (game-thread safe).
    /// Full queue or stopped writer records the exact unavailable sequence in shared
    /// `gap_state` (persisted promptly by the writer thread) and triggers storage stop.
    pub fn append_json(&self, stream: &str, value: serde_json::Value) -> Result<u64> {
        self.append_json_inner(stream, value, None)
    }

    fn append_json_inner(
        &self,
        stream: &str,
        mut value: serde_json::Value,
        max_backpressure: Option<Duration>,
    ) -> Result<u64> {
        if self.shared.closed_for_appends.load(Ordering::Acquire) {
            self.shared
                .post_close_rejected_appends
                .fetch_add(1, Ordering::Relaxed);
            bail!("spool closed for shutdown");
        }
        let seq = self.shared.next_seq(stream);
        if let Some(obj) = value.as_object_mut() {
            obj.remove("token");
            obj.insert(
                "install_id".into(),
                serde_json::json!(self.shared.install_id),
            );
            obj.insert("epoch".into(), serde_json::json!(self.shared.epoch));
            obj.insert("stream".into(), serde_json::json!(stream));
            obj.insert("seq".into(), serde_json::json!(seq));
            obj.entry("captured_at")
                .or_insert_with(|| serde_json::json!(now_secs()));
        }
        let mut line = serde_json::to_vec(&value)?;
        line.push(b'\n');
        let deadline = max_backpressure.map(|d| Instant::now() + d);
        let mut cmd = WriterCmd::Append {
            stream: stream.to_owned(),
            seq,
            line,
        };
        loop {
            match self.writer_tx.try_send(cmd) {
                Ok(()) => return Ok(seq),
                Err(mpsc::TrySendError::Full(returned)) => {
                    if let Some(until) = deadline {
                        if Instant::now() < until && !self.stop_requested() && !self.is_closing() {
                            cmd = returned;
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                    }
                    let reason = format!("spool queue full for {stream}");
                    self.shared
                        .record_drop_gap(stream, seq, AVAILABILITY_UNAVAILABLE, &reason);
                    self.shared.trigger_stop(&reason);
                    bail!("{reason}");
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    let reason = format!("spool writer closed for {stream}");
                    self.shared
                        .record_drop_gap(stream, seq, AVAILABILITY_UNAVAILABLE, &reason);
                    self.shared.trigger_stop(&reason);
                    bail!("{reason}");
                }
            }
        }
    }

    pub fn append_log_line(&self, stream: &str, line: &str) -> Result<u64> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(0);
        }
        self.append_json(
            stream,
            serde_json::json!({
                "kind": stream,
                "line": trimmed,
            }),
        )
    }

    /// Background-producer log append with bounded backpressure before declaring drop/stop.
    pub fn append_log_line_backpressured(
        &self,
        stream: &str,
        line: &str,
        max_wait: Duration,
    ) -> Result<u64> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(0);
        }
        self.append_json_inner(
            stream,
            serde_json::json!({
                "kind": stream,
                "line": trimmed,
            }),
            Some(max_wait),
        )
    }

    /// Ask the writer thread to seal any open segments past `SEGMENT_MAX_AGE` (non-blocking).
    pub fn seal_due_nonblocking(&self) {
        let _ = self.writer_tx.try_send(WriterCmd::SealDue {
            force: false,
            reply: None,
        });
    }

    /// Synchronously seal all open segments for `upload-spool` without closing the spool
    /// for subsequent `import_one_launch_log` writes or touching gameplay `epoch_state.json`.
    pub fn seal_for_drain(&self) -> Result<()> {
        let (tx, rx) = mpsc::channel();
        let send_deadline = Instant::now() + Duration::from_secs(2);
        let mut cmd = WriterCmd::SealDue {
            force: true,
            reply: Some(tx),
        };
        loop {
            match self.writer_tx.try_send(cmd) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    if Instant::now() >= send_deadline {
                        bail!("timed out enqueueing drain seal");
                    }
                    cmd = returned;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    bail!("spool writer thread exited");
                }
            }
        }
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(res) => res,
            Err(_) => bail!("timed out sealing drain spool segments"),
        }
    }

    /// Perform the single final shutdown seal under the shared 15 s shutdown deadline
    /// (Review 11 #1/#2). Subsequent calls (e.g. from `StorageSealGuard`) are instant no-ops.
    pub fn final_seal(&self) -> Result<()> {
        if self
            .shared
            .final_seal_attempted
            .swap(true, Ordering::AcqRel)
        {
            return Ok(());
        }
        let deadline = self.shared.begin_shutdown();
        self.shared
            .closed_for_appends
            .store(true, Ordering::Release);
        let (tx, rx) = mpsc::channel();
        let send_deadline = (Instant::now() + Duration::from_secs(2)).min(deadline);
        let mut cmd = WriterCmd::FinalSeal { reply: tx };
        loop {
            match self.writer_tx.try_send(cmd) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(returned)) => {
                    if Instant::now() >= send_deadline {
                        bail!("timed out enqueueing final seal within shutdown deadline");
                    }
                    cmd = returned;
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    bail!("spool writer thread exited before final seal");
                }
            }
        }
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait) {
            Ok(res) => res,
            Err(_) => bail!("timed out waiting for final seal within shutdown deadline"),
        }
    }

    pub fn list_ready_segments(&self) -> Vec<ReadySegment> {
        let spool_dir = match self.shared.budget.lock() {
            Ok(b) => b.spool_dir.clone(),
            Err(_) => return Vec::new(),
        };
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(&spool_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((epoch, stream, first_seq, last_seq, record_count, raw_sha256)) =
                parse_ready_filename(name)
            else {
                continue;
            };
            out.push(ReadySegment {
                segment_id: name.to_owned(),
                path,
                install_id: self.shared.install_id.clone(),
                epoch,
                stream,
                first_seq,
                last_seq,
                record_count,
                raw_sha256,
            });
        }
        out.sort_by(|a, b| a.segment_id.cmp(&b.segment_id));
        self.shared.ready_atomic.store(out.len(), Ordering::Relaxed);
        out
    }

    /// For `launch_logs`, save the hash-matched remote object
    /// acknowledgement durably before removing the local `.ready` file.
    /// If that evidence cannot be saved, or its fields are missing, the
    /// segment is still removed once the brain archived it with a
    /// matching SHA: the data is already in GCS, and keeping the segment
    /// would block every later stream. The range then stays
    /// unacknowledged, so its file stays unproven and its local source
    /// is retained. The failure is logged once to `link_log`.
    pub fn acknowledge_segment_with_ack(
        &self,
        segment_id: &str,
        ack_sha256: &str,
        ack: Option<&launch_logs::RemoteObjectAck>,
    ) -> Result<bool> {
        let Some((_, stream, _, _, _, expected_sha)) = parse_ready_filename(segment_id) else {
            return Ok(false);
        };
        if !expected_sha.eq_ignore_ascii_case(ack_sha256) {
            return Ok(false);
        }
        if stream == "launch_logs" {
            match ack.filter(|a| a.is_complete()) {
                Some(ack) => {
                    if let Err(err) = self.record_archived_launch_log_segment(segment_id, ack) {
                        let _ = self.append_log_line(
                            "link_log",
                            &format!(
                                "launch log ack evidence for {segment_id} could not be saved ({err}); segment removed as archived, range stays unacknowledged and source retained"
                            ),
                        );
                    }
                }
                None => {
                    let _ = self.append_log_line(
                        "link_log",
                        &format!(
                            "launch log ack for {segment_id} is missing bucket/object/generation; segment removed as archived, range stays unacknowledged and source retained"
                        ),
                    );
                }
            }
        }
        let removed = {
            let mut b = self
                .shared
                .budget
                .lock()
                .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?;
            let path = b.spool_dir.join(segment_id);
            let alloc = dir_allocated_bytes(&path);
            match std::fs::remove_file(&path) {
                Ok(()) => {
                    b.used_bytes = b.used_bytes.saturating_sub(alloc);
                    sync_dir(&b.spool_dir);
                    let p = compute_pressure(
                        b.used_bytes,
                        b.cap_bytes,
                        b.last_avail_bytes,
                        b.reserve_bytes,
                    );
                    self.shared.publish_metrics(&b, p);
                    let prev = self.shared.ready_atomic.load(Ordering::Relaxed);
                    self.shared
                        .ready_atomic
                        .store(prev.saturating_sub(1), Ordering::Relaxed);
                    true
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            }
        };
        Ok(removed)
    }

    /// Move a permanently rejected or conflicting segment into `spool/quarantine/`
    /// so it remains preserved and counted against the budget without blocking later segments.
    pub fn quarantine_segment(&self, segment_id: &str, reason: &str) -> Result<bool> {
        let b = self
            .shared
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?;
        let src = b.spool_dir.join(segment_id);
        if !src.exists() {
            return Ok(false);
        }
        let qdir = b.spool_dir.join("quarantine");
        std::fs::create_dir_all(&qdir)?;
        std::fs::rename(&src, qdir.join(segment_id))?;
        sync_dir(&b.spool_dir);
        sync_dir(&qdir);
        let _ = std::fs::write(
            qdir.join(format!("{segment_id}.reason.txt")),
            format!("{reason}\n"),
        );
        let prev = self.shared.ready_atomic.load(Ordering::Relaxed);
        self.shared
            .ready_atomic
            .store(prev.saturating_sub(1), Ordering::Relaxed);
        self.shared
            .quarantined_atomic
            .fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Atomically replace a state file (`current.json`) with budget check and `sync_all`.
    pub fn write_state_file_atomic(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let parent = path
            .parent()
            .context("State file has no parent directory")?;
        let worst = alloc_round(bytes.len() as u64).saturating_mul(2);
        self.shared.reserve_bytes(worst)?;
        let old_alloc = dir_allocated_bytes(path);
        let res = (|| -> Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            tmp.write_all(bytes)?;
            tmp.flush()?;
            tmp.as_file().sync_all()?;
            // On Windows a reader can briefly block replacement (errors 5 and
            // 32). Retry only `persist`, keeping the same temporary file, for
            // 50, 100 and then 200 ms (350 ms total). The budget lock is not
            // held here and the reservation stays until the cleanup below.
            let mut delays_ms = [50_u64, 100, 200].into_iter();
            loop {
                match tmp.persist(path) {
                    Ok(_) => break,
                    Err(err) => {
                        let persist_err = err.error;
                        tmp = err.file;
                        let retryable =
                            cfg!(windows) && matches!(persist_err.raw_os_error(), Some(5 | 32));
                        match (retryable, delays_ms.next()) {
                            (true, Some(delay)) => {
                                std::thread::sleep(Duration::from_millis(delay));
                            }
                            _ => return Err(persist_err.into()),
                        }
                    }
                }
            }
            sync_dir(parent);
            Ok(())
        })();
        if let Ok(mut b) = self.shared.budget.lock() {
            b.in_flight_bytes = b.in_flight_bytes.saturating_sub(worst);
            if res.is_ok() {
                let new_alloc = alloc_round(bytes.len() as u64);
                b.used_bytes = b
                    .used_bytes
                    .saturating_sub(old_alloc)
                    .saturating_add(new_alloc);
                let p = compute_pressure(
                    b.used_bytes,
                    b.cap_bytes,
                    b.last_avail_bytes,
                    b.reserve_bytes,
                );
                self.shared.publish_metrics(&b, p);
            } else if let Err(ref err) = res {
                b.stop_reason
                    .get_or_insert_with(|| format!("state save failed: {err}"));
                self.shared.publish_metrics(&b, Pressure::Stop);
            }
        }
        res
    }

    /// Return a lightweight cloneable log sink feeding the shared single spool writer.
    pub fn spawn_log_sink(self: &Arc<Self>, stream: &'static str) -> SpoolLogSink {
        SpoolLogSink {
            storage: Arc::clone(self),
            stream,
        }
    }
}
