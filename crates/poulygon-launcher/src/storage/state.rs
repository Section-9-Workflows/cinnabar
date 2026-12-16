//! Persisted gap accounting, startup-event persistence, and epoch lifecycle state
//! (`pending_gaps.json`, `pending_startup_events.json`, `epoch_state.json`) under `spool/`.

use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

use super::{
    STOP_CAP_PCT, STOP_FREE_MARGIN_BYTES, WARN_CAP_PCT, WARN_FREE_MARGIN_BYTES,
    disk::{alloc_round, dir_allocated_bytes, disk_space, scan_bot_usage, sync_dir},
};

#[derive(Debug)]
pub struct StorageHoldError {
    pub reason: String,
}

impl std::fmt::Display for StorageHoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Storage hold active: {}", self.reason)
    }
}

impl std::error::Error for StorageHoldError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Pressure {
    Normal = 0,
    Warn = 1,
    Stop = 2,
}

impl Pressure {
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Normal,
            1 => Self::Warn,
            _ => Self::Stop,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Warn => "warn",
            Self::Stop => "stop",
        }
    }
}

#[derive(Clone, Debug)]
pub struct StorageSnapshot {
    pub pressure: Pressure,
    pub used_bytes: u64,
    pub cap_bytes: u64,
    pub avail_bytes: u64,
    pub reserve_bytes: u64,
    pub ready_segments: usize,
    pub quarantined_segments: usize,
    pub stop_reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ReadySegment {
    pub segment_id: String,
    pub path: PathBuf,
    pub install_id: String,
    pub epoch: String,
    pub stream: String,
    pub first_seq: u64,
    pub last_seq: u64,
    pub record_count: u64,
    pub raw_sha256: String,
}

pub(super) fn compute_pressure(used: u64, cap: u64, avail: u64, reserve: u64) -> Pressure {
    let stop_cap = cap.saturating_mul(STOP_CAP_PCT) / 100;
    let warn_cap = cap.saturating_mul(WARN_CAP_PCT) / 100;
    if used >= stop_cap || avail <= reserve.saturating_add(STOP_FREE_MARGIN_BYTES) {
        Pressure::Stop
    } else if used >= warn_cap || avail <= reserve.saturating_add(WARN_FREE_MARGIN_BYTES) {
        Pressure::Warn
    } else {
        Pressure::Normal
    }
}

pub(super) const AVAILABILITY_UNAVAILABLE: &str = "unavailable";
pub(super) const AVAILABILITY_UNCONFIRMED: &str = "unconfirmed_written_to_open";

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(super) struct GapWindow {
    pub affected_epoch: String,
    pub affected_stream: String,
    #[serde(default = "default_availability")]
    pub availability: String,
    pub first_missing_seq: u64,
    pub last_missing_seq: u64,
    pub dropped_count: u64,
    pub reason: String,
}

fn default_availability() -> String {
    AVAILABILITY_UNAVAILABLE.to_owned()
}

#[derive(Default)]
pub(super) struct GapState {
    pub pending: BTreeMap<(String, String, String), GapWindow>,
    pub in_flight: Vec<GapWindow>,
}

impl GapState {
    pub(super) fn record(&mut self, epoch: &str, stream: &str, seq: u64, availability: &str, reason: &str) {
        let key = (epoch.to_owned(), stream.to_owned(), availability.to_owned());
        self.pending
            .entry(key)
            .and_modify(|g| {
                g.first_missing_seq = g.first_missing_seq.min(seq);
                g.last_missing_seq = g.last_missing_seq.max(seq);
                g.dropped_count = g.dropped_count.saturating_add(1);
                g.reason = reason.to_owned();
            })
            .or_insert_with(|| GapWindow {
                affected_epoch: epoch.to_owned(),
                affected_stream: stream.to_owned(),
                availability: availability.to_owned(),
                first_missing_seq: seq,
                last_missing_seq: seq,
                dropped_count: 1,
                reason: reason.to_owned(),
            });
    }

    pub(super) fn merge_back(&mut self, gaps: Vec<GapWindow>) {
        for g in gaps {
            let key = (
                g.affected_epoch.clone(),
                g.affected_stream.clone(),
                g.availability.clone(),
            );
            self.pending
                .entry(key)
                .and_modify(|cur| {
                    cur.first_missing_seq = cur.first_missing_seq.min(g.first_missing_seq);
                    cur.last_missing_seq = cur.last_missing_seq.max(g.last_missing_seq);
                    cur.dropped_count = cur.dropped_count.saturating_add(g.dropped_count);
                    cur.reason = g.reason.clone();
                })
                .or_insert(g);
        }
    }

    /// Move `pending` into `in_flight` WITHOUT losing them from snapshots/persistence
    /// until their seal is confirmed (Review 10 #3).
    pub(super) fn begin_emit(&mut self) -> Vec<GapWindow> {
        let mut batch: Vec<GapWindow> = std::mem::take(&mut self.pending).into_values().collect();
        self.in_flight.append(&mut batch);
        self.in_flight.clone()
    }

    pub(super) fn finish_emit(&mut self, failed: Vec<GapWindow>) {
        self.in_flight.clear();
        if !failed.is_empty() {
            self.merge_back(failed);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_empty()
    }

    pub(super) fn all_combined(&self) -> Vec<GapWindow> {
        let mut combined: BTreeMap<(String, String, String), GapWindow> = self.pending.clone();
        for g in &self.in_flight {
            let key = (
                g.affected_epoch.clone(),
                g.affected_stream.clone(),
                g.availability.clone(),
            );
            combined
                .entry(key)
                .and_modify(|cur| {
                    cur.first_missing_seq = cur.first_missing_seq.min(g.first_missing_seq);
                    cur.last_missing_seq = cur.last_missing_seq.max(g.last_missing_seq);
                    cur.dropped_count = cur.dropped_count.saturating_add(g.dropped_count);
                    cur.reason = g.reason.clone();
                })
                .or_insert_with(|| g.clone());
        }
        combined.into_values().collect()
    }
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub(super) struct EpochState {
    pub epoch: String,
    pub clean_close: bool,
    #[serde(default)]
    pub unclean_reasons: Vec<String>,
    pub stream_last_seq: BTreeMap<String, u64>,
    pub updated_at: f64,
}

#[derive(Default)]
pub(super) struct StartupEventState {
    pub pending: Vec<serde_json::Value>,
    pub in_flight: Vec<serde_json::Value>,
}

impl StartupEventState {
    pub(super) fn begin_emit(&mut self) -> Vec<serde_json::Value> {
        let mut batch = std::mem::take(&mut self.pending);
        self.in_flight.append(&mut batch);
        self.in_flight.clone()
    }

    pub(super) fn finish_emit(&mut self, failed: Vec<serde_json::Value>) {
        self.in_flight.clear();
        if !failed.is_empty() {
            let mut merged = failed;
            merged.append(&mut self.pending);
            self.pending = merged;
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty() && self.in_flight.is_empty()
    }

    pub(super) fn all_combined(&self) -> Vec<serde_json::Value> {
        let mut out = self.in_flight.clone();
        out.extend(self.pending.iter().cloned());
        out
    }
}

pub(super) fn load_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
}

/// Atomically write or remove a small metadata file under `spool/` ONLY within
/// the hard `cap_bytes` and `reserve_bytes` budget. Returns `Some((old_alloc, new_alloc, avail))`
/// when disk state changed (or `Ok(true)` semantics via `Option`).
pub(super) fn write_spool_meta_within_budget(
    state_dir: &Path,
    spool_dir: &Path,
    filename: &str,
    payload: Option<&[u8]>,
    cap_bytes: u64,
    reserve_bytes: u64,
) -> Option<(u64, u64, u64)> {
    let path = spool_dir.join(filename);
    let old_alloc = dir_allocated_bytes(&path);
    match payload {
        None => {
            if std::fs::remove_file(&path).is_ok() {
                sync_dir(spool_dir);
                let avail = disk_space(state_dir).map(|(_, a)| a).unwrap_or(0);
                Some((old_alloc, 0, avail))
            } else if !path.exists() {
                Some((0, 0, disk_space(state_dir).map(|(_, a)| a).unwrap_or(0)))
            } else {
                None
            }
        }
        Some(bytes) => {
            let Ok((_, avail)) = disk_space(state_dir) else {
                return None;
            };
            let used_now = scan_bot_usage(state_dir);
            let need = alloc_round(bytes.len() as u64).saturating_mul(2);
            if used_now.saturating_add(need) > cap_bytes
                || avail.saturating_sub(need) < reserve_bytes
            {
                return None;
            }
            let mut tmp = tempfile::NamedTempFile::new_in(spool_dir).ok()?;
            tmp.write_all(bytes).ok()?;
            tmp.flush().ok()?;
            tmp.as_file().sync_all().ok()?;
            tmp.persist(&path).ok()?;
            sync_dir(spool_dir);
            Some((old_alloc, alloc_round(bytes.len() as u64), avail))
        }
    }
}
