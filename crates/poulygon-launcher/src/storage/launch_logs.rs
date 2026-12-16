//! Atomic single-file `survival-logs` import, acknowledged-deletion helpers,
//! and continuous rotation-safe tailing of the active console/supervisor logs
//! into the same `launch_logs` spool stream.
//!
//! Coverage rule: a source byte range is marked covered only after every line
//! in it was appended and sealed by the spool writer. Source files are deleted
//! only after the brain archived every covering segment. Active files are
//! never deleted or truncated by the client; the supervisor owns rotation.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use super::{compute_pressure, disk::dir_allocated_bytes, writer::WriterCmd, StorageManager};

/// Bytes of file head hashed to recognise a file generation across rotation.
const HEAD_BYTES: u64 = 8192;
/// Maximum new source bytes tailed per poll across all active sources.
pub const TAIL_POLL_MAX_BYTES: u64 = 256 * 1024;
/// Import a tail batch once this many uncovered bytes have accumulated.
pub const TAIL_BATCH_BYTES: u64 = 64 * 1024;
/// Or once this many seconds elapsed since the last tail flush.
pub const TAIL_BATCH_SECS: f64 = 60.0;

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct LaunchLogImportRecord {
    pub sha256: String,
    pub segments: Vec<String>,
    /// S1: explicit set of segment IDs confirmed `archived` by the brain.
    #[serde(default)]
    pub archived_segments: BTreeSet<String>,
    /// Stable source generation ID carried in every cloud record.
    #[serde(default)]
    pub source_id: String,
    #[serde(default)]
    pub file_len: u64,
    #[serde(default)]
    pub file_mtime_secs: f64,
    /// True once a `launch_log_source_link` record was sealed for this file.
    #[serde(default)]
    pub link_emitted: bool,
    /// Explicit link state: `emitted`, `unresolved`, or empty for legacy
    /// records. `unresolved` retains the raw evidence in this record
    /// (name-keyed manifest entry with sha256/length/mtime) while the link
    /// is retried without blocking later files.
    #[serde(default)]
    pub link_state: String,
}

/// Durable tail coverage for one logical active log (e.g. `game-launch.stderr.log`).
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
pub struct LaunchTailRecord {
    pub generation: u64,
    /// Stable source generation ID carried in every cloud record.
    #[serde(default)]
    pub source_id: String,
    /// File creation time (seconds since epoch) when first seen, if known.
    /// Legacy: kept so v6 state files still load; never used for identity
    /// or rotation detection (Windows recycles creation times, see below).
    #[serde(default)]
    pub file_created_secs: f64,
    /// Launch identity that first saw this generation: the spool epoch
    /// (client run ID) for active files.
    #[serde(default)]
    pub launch_id: String,
    /// File mtime (seconds since epoch) when last polled. Kept for
    /// migration; comparisons use `file_mtime_nanos` so a JSON round-trip
    /// of this float never decides identity or rotation.
    #[serde(default)]
    pub file_mtime_secs: f64,
    /// File mtime in integer nanoseconds since epoch when last polled.
    #[serde(default)]
    pub file_mtime_nanos: u64,
    /// Logical log this generation belongs to (active-map key). Empty in
    /// legacy records; then it is recovered from `source_id` if possible.
    #[serde(default)]
    pub logical: String,
    /// Rotated filename that claimed this generation for tail coverage.
    /// A generation is claimed by at most one rotated filename, so
    /// identical contents from separate launches cannot share a source ID.
    #[serde(default)]
    pub claimed_by: String,
    /// SHA-256 of the first `head_len` bytes when first seen this generation.
    pub head_sha256: String,
    pub head_len: u64,
    /// Bytes [0, covered_end) are sealed in spool segments.
    pub covered_end: u64,
    /// Bytes [0, archived_through) are brain-archived; advances only when
    /// every pending segment is acknowledged, then the list is cleared.
    #[serde(default)]
    pub archived_through: u64,
    #[serde(default)]
    pub last_flush_secs: f64,
    #[serde(default)]
    pub pending_segments: Vec<String>,
    /// Legacy v5 fields, kept so a v5 state file still loads; no longer grown.
    #[serde(default)]
    pub segments: Vec<String>,
    #[serde(default)]
    pub archived_segments: BTreeSet<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
pub struct LaunchTailState {
    #[serde(default)]
    pub active: BTreeMap<String, LaunchTailRecord>,
    /// Retired generations kept so a rotated file can prove prefix coverage.
    #[serde(default)]
    pub retired: Vec<LaunchTailRecord>,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

/// Split raw bytes into complete newline-terminated lines with exact ranges.
/// Returns (lines, consumed_end); a trailing partial line is not consumed.
fn split_complete_lines(bytes: &[u8], base: u64) -> (Vec<(String, (u64, u64))>, u64) {
    let mut out = Vec::new();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let mut text = &bytes[start..i];
            if text.last() == Some(&b'\r') {
                text = &text[..text.len() - 1];
            }
            out.push((
                String::from_utf8_lossy(text).into_owned(),
                (base + start as u64, base + (i + 1) as u64),
            ));
            start = i + 1;
        }
    }
    (out, base + start as u64)
}

/// Like `split_complete_lines`, but a trailing partial line is also returned
/// covering the remaining bytes. Used for rotated (finished) files only.
fn split_lines_allow_partial(bytes: &[u8], base: u64) -> Vec<(String, (u64, u64))> {
    let (mut lines, consumed_end) = split_complete_lines(bytes, base);
    if (consumed_end as usize) < base as usize + bytes.len() {
        let rest = &bytes[(consumed_end - base) as usize..];
        if !rest.is_empty() {
            lines.push((
                String::from_utf8_lossy(rest).into_owned(),
                (consumed_end, base + bytes.len() as u64),
            ));
        }
    }
    lines
}

fn file_created_secs(path: &Path) -> f64 {
    std::fs::metadata(path)
        .and_then(|m| m.created())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn file_mtime_secs(path: &Path) -> f64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn mtime_nanos_of(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn file_mtime_nanos(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|m| mtime_nanos_of(&m))
        .unwrap_or(0)
}

/// Integer mtime for a record, deriving it from the legacy float when the
/// record predates the nanos field.
fn record_mtime_nanos(rec: &LaunchTailRecord) -> u64 {
    if rec.file_mtime_nanos > 0 {
        rec.file_mtime_nanos
    } else if rec.file_mtime_secs > 0.0 {
        (rec.file_mtime_secs * 1_000_000_000.0) as u64
    } else {
        0
    }
}

const LOGICAL_LOGS: [&str; 3] = [
    "game-launch.stdout.log",
    "game-launch.stderr.log",
    "survival-supervisor.log",
];

/// Logical log for a tail record: its stored field, the active-map key for
/// the current generation, or a name recovered from its `source_id`.
fn record_logical<'a>(
    rec: &'a LaunchTailRecord,
    active_logical: Option<&'a str>,
) -> Option<&'a str> {
    if !rec.logical.is_empty() {
        return Some(rec.logical.as_str());
    }
    if let Some(l) = active_logical {
        return Some(l);
    }
    LOGICAL_LOGS
        .iter()
        .copied()
        .find(|l| rec.source_id.contains(&format!("-{l}-g")))
}

/// Stable per-generation source ID: install + logical name + generation +
/// head hash + launch identity. The launch identity is the spool epoch
/// (client run ID) for active files and the rotated filename stamp for
/// finished files. File creation time is never part of the ID: on irix
/// every console file reports the same creation time because Windows
/// gives a recreated file its predecessor's creation time after the
/// supervisor's rename-and-relaunch, so identical contents from a later
/// launch would collapse into one ID.
fn make_source_id(
    install_id: &str,
    logical: &str,
    generation: u64,
    head_sha256: &str,
    launch_id: &str,
) -> String {
    format!(
        "{}-{}-g{}-{}-{}",
        install_id,
        logical,
        generation,
        &head_sha256[..head_sha256.len().min(16)],
        launch_id
    )
}

/// Rotation stamp of a rotated log filename: the prefix the supervisor
/// writes before `-<logical name>` at rotation. Falls back to the full
/// filename when it carries no stamp; either way it names one rotation.
fn rotated_stamp(file_name: &str) -> String {
    for logical in [
        "game-launch.stdout.log",
        "game-launch.stderr.log",
        "survival-supervisor.log",
    ] {
        if let Some(stamp) = file_name
            .strip_suffix(logical)
            .and_then(|p| p.strip_suffix('-'))
        {
            if !stamp.is_empty() {
                return stamp.to_owned();
            }
        }
    }
    file_name.to_owned()
}

fn install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|p| p.to_path_buf())
}

impl StorageManager {
    pub(super) fn record_archived_launch_log_segment(&self, segment_id: &str) {
        let mut imports = self.load_launch_log_imports();
        let mut changed = false;
        for rec in imports.values_mut() {
            if rec.segments.iter().any(|s| s == segment_id)
                && rec.archived_segments.insert(segment_id.to_owned())
            {
                changed = true;
            }
        }
        if changed {
            let _ = self.save_launch_log_imports(&imports);
        }
        let mut tails = self.load_launch_tail_state();
        let mut tail_changed = false;
        for rec in tails.active.values_mut().chain(tails.retired.iter_mut()) {
            if rec.pending_segments.iter().any(|s| s == segment_id) {
                rec.pending_segments.retain(|s| s != segment_id);
                // Also drop any legacy v5 segment references for this ID.
                rec.segments.retain(|s| s != segment_id);
                if rec.pending_segments.is_empty() && rec.segments.is_empty() {
                    rec.archived_through = rec.covered_end;
                }
                tail_changed = true;
            } else if rec.segments.iter().any(|s| s == segment_id) {
                rec.segments.retain(|s| s != segment_id);
                if rec.pending_segments.is_empty() && rec.segments.is_empty() {
                    rec.archived_through = rec.covered_end;
                }
                tail_changed = true;
            }
        }
        if tail_changed {
            let _ = self.save_launch_tail_state(&tails);
        }
    }

    pub fn load_launch_log_imports(&self) -> BTreeMap<String, LaunchLogImportRecord> {
        let Ok(b) = self.shared.budget.lock() else {
            return BTreeMap::new();
        };
        let path = b.spool_dir.join("launch_log_imports.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_launch_log_imports(
        &self,
        map: &BTreeMap<String, LaunchLogImportRecord>,
    ) -> Result<()> {
        let path = self
            .shared
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?
            .spool_dir
            .join("launch_log_imports.json");
        let bytes = serde_json::to_vec(map)?;
        self.write_state_file_atomic(&path, &bytes)
    }

    pub fn load_launch_tail_state(&self) -> LaunchTailState {
        let Ok(b) = self.shared.budget.lock() else {
            return LaunchTailState::default();
        };
        let path = b.spool_dir.join("launch_tail_state.json");
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save_launch_tail_state(&self, state: &LaunchTailState) -> Result<()> {
        let path = self
            .shared
            .budget
            .lock()
            .map_err(|_| anyhow::anyhow!("storage lock poisoned"))?
            .spool_dir
            .join("launch_tail_state.json");
        let bytes = serde_json::to_vec(state)?;
        self.write_state_file_atomic(&path, &bytes)
    }

    pub fn list_survival_logs(&self) -> Vec<PathBuf> {
        let Some(parent) = install_dir() else {
            return Vec::new();
        };
        let Ok(entries) = std::fs::read_dir(parent.join("survival-logs")) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("log"))
            .collect();
        files.sort();
        files
    }

    /// Send pre-split lines to the spool writer; Ok only if all sealed (C1/C2).
    fn import_lines(
        &self,
        file_name: String,
        source_id: String,
        lines: Vec<(String, (u64, u64))>,
    ) -> Result<Vec<String>> {
        if lines.is_empty() {
            return Ok(Vec::new());
        }
        let byte_ranges: Vec<(u64, u64)> = lines.iter().map(|(_, r)| *r).collect();
        let texts: Vec<String> = lines.into_iter().map(|(t, _)| t).collect();
        let (tx, rx) = mpsc::channel();
        self.writer_tx
            .send(WriterCmd::ImportFile {
                file_name,
                source_id,
                lines: texts,
                byte_ranges,
                reply: tx,
            })
            .map_err(|_| anyhow::anyhow!("spool writer thread exited"))?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out importing launch log"))?
    }

    /// Stable source ID for a finished (rotated) file at `path`. The
    /// launch identity is the rotated filename stamp, so identical
    /// contents from separate rotations keep separate IDs.
    pub fn launch_log_source_id(&self, path: &Path, logical: &str) -> String {
        let head = std::fs::read(path)
            .map(|b| sha256_hex(&b[..(b.len() as u64).min(HEAD_BYTES) as usize]))
            .unwrap_or_default();
        make_source_id(
            &self.shared.install_id,
            logical,
            0,
            &head,
            &rotated_stamp(logical),
        )
    }

    /// (len, mtime_secs) for cheap already-imported checks.
    pub fn launch_log_file_stat(path: &Path) -> Option<(u64, f64)> {
        let m = std::fs::metadata(path).ok()?;
        Some((m.len(), file_mtime_secs(path)))
    }

    /// Seal one `launch_log_source_link` record tying a rotated filename to
    /// its source generation, final length and full-file hash.
    pub fn import_source_link(
        &self,
        source_id: &str,
        file_name: &str,
        file_len: u64,
        file_sha256: &str,
    ) -> Result<Vec<String>> {
        let (tx, rx) = mpsc::channel();
        self.writer_tx
            .send(WriterCmd::ImportLink {
                source_id: source_id.to_owned(),
                file_name: file_name.to_owned(),
                launch_id: rotated_stamp(file_name),
                file_len,
                file_sha256: file_sha256.to_owned(),
                reply: tx,
            })
            .map_err(|_| anyhow::anyhow!("spool writer thread exited"))?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out importing source link"))?
    }

    /// Import ONE `survival-logs` file atomically: returns `Ok((sha256, segment_ids))`
    /// ONLY if EVERY line was appended and sealed cleanly (C1/C2).
    pub fn import_one_launch_log(&self, path: &Path) -> Result<(String, Vec<String>)> {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .context("Invalid launch log filename")?
            .to_owned();
        let bytes = std::fs::read(path)?;
        let file_sha = sha256_hex(&bytes);
        // Rotated files are finished: keep the final partial line too.
        let lines = split_lines_allow_partial(&bytes, 0);
        if lines.is_empty() {
            return Ok((file_sha, Vec::new()));
        }
        let head_len = (bytes.len() as u64).min(HEAD_BYTES) as usize;
        let source_id = make_source_id(
            &self.shared.install_id,
            &name,
            0,
            &sha256_hex(&bytes[..head_len]),
            &rotated_stamp(&name),
        );
        let segs = self.import_lines(name, source_id, lines)?;
        Ok((file_sha, segs))
    }

    /// Import the byte range [start, len) of a rotated file, including a
    /// final partial line. Returns (segment ids, end byte covered).
    pub fn import_launch_log_range(
        &self,
        path: &Path,
        display_name: &str,
        source_id: &str,
        start: u64,
    ) -> Result<(Vec<String>, u64)> {
        let bytes = std::fs::read(path)?;
        if start as usize >= bytes.len() {
            return Ok((Vec::new(), bytes.len() as u64));
        }
        let lines = split_lines_allow_partial(&bytes[start as usize..], start);
        if lines.is_empty() {
            return Ok((Vec::new(), start));
        }
        let end = bytes.len() as u64;
        let segs = self.import_lines(display_name.to_owned(), source_id.to_owned(), lines)?;
        Ok((segs, end))
    }

    /// Tail coverage already sealed for a rotated file, if its head hash
    /// matches a known generation of the same logical log. Creation time
    /// is not compared: it is identical across launches on irix. Returns
    /// (covered_end, covering segment ids, archived ids, source_id).
    ///
    /// A generation is claimed by at most one rotated filename, persisted
    /// in `claimed_by`; identical contents from separate launches therefore
    /// cannot all link to the first matching generation. Modification time
    /// must also match: equal (integer nanoseconds, which a rename
    /// preserves) when the file is fully covered, and not earlier than the
    /// generation's last poll when the file has grown past the coverage.
    pub fn tail_coverage_for_rotated(
        &self,
        path: &Path,
    ) -> Option<(u64, Vec<String>, std::collections::BTreeSet<String>, String)> {
        let name = path.file_name()?.to_str()?;
        let logical = LOGICAL_LOGS
            .iter()
            .copied()
            .find(|l| name == *l || name.ends_with(&format!("-{l}")))?;
        let bytes = std::fs::read(path).ok()?;
        let file_nanos = file_mtime_nanos(path);
        let file_len = bytes.len() as u64;
        let mut state = self.load_launch_tail_state();
        // Candidate order: retired generations (oldest first), then active.
        let mut order: Vec<(bool, usize)> = (0..state.retired.len()).map(|i| (false, i)).collect();
        if state.active.contains_key(logical) {
            order.push((true, 0));
        }
        for (is_active, idx) in order {
            let (covered_end, segs, archived, source_id, claim) = {
                let rec = if is_active {
                    &state.active[logical]
                } else {
                    &state.retired[idx]
                };
                if record_logical(rec, if is_active { Some(logical) } else { None })
                    != Some(logical)
                {
                    continue;
                }
                if rec.covered_end == 0 || rec.covered_end > file_len {
                    continue;
                }
                if !rec.claimed_by.is_empty() && rec.claimed_by != name {
                    continue;
                }
                let rec_nanos = record_mtime_nanos(rec);
                if rec_nanos > 0 && file_nanos > 0 {
                    if rec.covered_end == file_len && file_nanos != rec_nanos {
                        continue;
                    }
                    if rec.covered_end < file_len && file_nanos < rec_nanos {
                        continue;
                    }
                }
                let head_len = rec.head_len.min(file_len) as usize;
                if head_len == 0 || sha256_hex(&bytes[..head_len]) != rec.head_sha256 {
                    continue;
                }
                let mut segs = rec.pending_segments.clone();
                segs.extend(rec.segments.iter().cloned());
                (
                    rec.covered_end,
                    segs,
                    rec.archived_segments.clone(),
                    rec.source_id.clone(),
                    rec.claimed_by.is_empty(),
                )
            };
            if claim {
                let rec = if is_active {
                    state.active.get_mut(logical)
                } else {
                    state.retired.get_mut(idx)
                };
                if let Some(rec) = rec {
                    rec.claimed_by = name.to_owned();
                    if rec.logical.is_empty() {
                        rec.logical = logical.to_owned();
                    }
                }
                let _ = self.save_launch_tail_state(&state);
            }
            return Some((covered_end, segs, archived, source_id));
        }
        None
    }

    /// Poll the active console/supervisor logs once, importing at most
    /// `max_bytes` of new complete lines into `launch_logs`. Coverage is
    /// persisted only after sealing; unreadable files are skipped quietly so
    /// polling never feeds its own log stream. Returns bytes imported.
    pub fn poll_launch_log_tails(&self, max_bytes: u64, flush: bool) -> Result<u64> {
        use std::io::{Read, Seek, SeekFrom};
        let Some(dir) = install_dir() else {
            return Ok(0);
        };
        let now = super::disk::now_secs();
        let mut budget_left = max_bytes;
        let mut imported_total = 0u64;
        for logical in LOGICAL_LOGS {
            if budget_left == 0 {
                break;
            }
            let path = dir.join(logical);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            let len = meta.len();
            // Read only the head (generation check) plus the uncovered tail,
            // never the whole active file on every poll.
            let head_len_now = len.min(HEAD_BYTES);
            let mut head = vec![0u8; head_len_now as usize];
            let Ok(mut fh) = std::fs::File::open(&path) else {
                continue;
            };
            if fh.read_exact(&mut head).is_err() {
                continue;
            }
            let mut state = self.load_launch_tail_state();
            let mut rec = state.active.get(logical).cloned().unwrap_or_default();
            let created = file_created_secs(&path);
            let mtime = file_mtime_secs(&path);
            let mtime_nanos = mtime_nanos_of(&meta);
            let rec_nanos = record_mtime_nanos(&rec);
            // Rotation: the file shrank below coverage, its head changed,
            // its mtime moved backwards, or it was rewritten at exactly
            // the covered length (a recreated file with identical
            // contents, e.g. the usual 67-byte stdout). Creation time is
            // not a signal: Windows recycles it across relaunches. Mtime
            // comparisons use integer nanoseconds, never the JSON float.
            let rotated = rec.covered_end > len
                || (rec.head_len > 0
                    && sha256_hex(&head[..(rec.head_len.min(len) as usize)]) != rec.head_sha256)
                || (rec_nanos > 0 && mtime_nanos > 0 && mtime_nanos < rec_nanos)
                || (len > 0
                    && len == rec.covered_end
                    && rec_nanos > 0
                    && mtime_nanos > 0
                    && mtime_nanos != rec_nanos);
            if rotated {
                if rec.covered_end > 0 || rec.generation > 0 {
                    state.retired.push(rec.clone());
                    if state.retired.len() > 4 {
                        state.retired.remove(0);
                    }
                }
                let head_sha = sha256_hex(&head);
                rec = LaunchTailRecord {
                    generation: rec.generation + 1,
                    source_id: make_source_id(
                        &self.shared.install_id,
                        logical,
                        rec.generation + 1,
                        &head_sha,
                        &self.shared.epoch,
                    ),
                    file_created_secs: created,
                    launch_id: self.shared.epoch.clone(),
                    file_mtime_secs: mtime,
                    file_mtime_nanos: mtime_nanos,
                    logical: logical.to_owned(),
                    claimed_by: String::new(),
                    head_sha256: head_sha,
                    head_len: head_len_now,
                    covered_end: 0,
                    archived_through: 0,
                    last_flush_secs: now,
                    pending_segments: Vec::new(),
                    segments: Vec::new(),
                    archived_segments: BTreeSet::new(),
                };
                state.active.insert(logical.to_owned(), rec.clone());
                self.save_launch_tail_state(&state)?;
            } else if rec.head_len < head_len_now {
                rec.head_sha256 = sha256_hex(&head);
                rec.head_len = head_len_now;
                if rec.last_flush_secs == 0.0 {
                    rec.last_flush_secs = now;
                }
                if rec.source_id.is_empty() {
                    rec.source_id = make_source_id(
                        &self.shared.install_id,
                        logical,
                        rec.generation,
                        &rec.head_sha256,
                        &self.shared.epoch,
                    );
                    rec.file_created_secs = created;
                    rec.launch_id = self.shared.epoch.clone();
                }
                rec.file_mtime_secs = mtime;
                rec.file_mtime_nanos = mtime_nanos;
                if rec.logical.is_empty() {
                    rec.logical = logical.to_owned();
                }
                state.active.insert(logical.to_owned(), rec.clone());
                self.save_launch_tail_state(&state)?;
            }
            if len <= rec.covered_end {
                continue;
            }
            // Batch: import only on flush, enough bytes, or enough time.
            let pending_bytes = len - rec.covered_end;
            let due = flush
                || pending_bytes >= TAIL_BATCH_BYTES
                || (rec.last_flush_secs > 0.0 && now - rec.last_flush_secs >= TAIL_BATCH_SECS);
            if !due {
                continue;
            }
            let want_end = len.min(rec.covered_end.saturating_add(budget_left));
            let mut slice = vec![0u8; (want_end - rec.covered_end) as usize];
            if fh.seek(SeekFrom::Start(rec.covered_end)).is_err()
                || fh.read_exact(&mut slice).is_err()
            {
                continue;
            }
            let (lines, consumed_end) = split_complete_lines(&slice, rec.covered_end);
            if lines.is_empty() {
                continue;
            }
            let consumed = consumed_end - rec.covered_end;
            let source_id = if rec.source_id.is_empty() {
                make_source_id(
                    &self.shared.install_id,
                    logical,
                    rec.generation,
                    &rec.head_sha256,
                    &self.shared.epoch,
                )
            } else {
                rec.source_id.clone()
            };
            let segs = self.import_lines(logical.to_owned(), source_id, lines)?;
            let mut state = self.load_launch_tail_state();
            let entry = state.active.entry(logical.to_owned()).or_default();
            entry.covered_end = consumed_end;
            entry.pending_segments.extend(segs);
            entry.last_flush_secs = now;
            entry.file_mtime_secs = mtime;
            entry.file_mtime_nanos = mtime_nanos;
            if entry.logical.is_empty() {
                entry.logical = logical.to_owned();
            }
            if entry.launch_id.is_empty() {
                entry.launch_id = self.shared.epoch.clone();
            }
            self.save_launch_tail_state(&state)?;
            budget_left = budget_left.saturating_sub(consumed);
            imported_total += consumed;
        }
        Ok(imported_total)
    }

    /// v6: automatic deletion of original console/supervisor/rotated source
    /// files is disabled. Sources are preserved on disk; the existing
    /// aggregate cap/hold still bounds total bot-managed bytes, so retained
    /// logs eventually force a hold instead of being silently cleaned up.
    /// Spool segments themselves keep the existing acked-cleanup semantics.
    pub fn reap_acknowledged_launch_logs(&self) -> Result<()> {
        Ok(())
    }

    /// Remove a `survival-logs` file ONLY after all of its segments were archived.
    pub fn remove_acknowledged_launch_log(&self, path: &Path) -> Result<()> {
        let alloc = dir_allocated_bytes(path);
        match std::fs::remove_file(path) {
            Ok(()) => {
                if let Ok(mut b) = self.shared.budget.lock() {
                    b.used_bytes = b.used_bytes.saturating_sub(alloc);
                    let p = compute_pressure(
                        b.used_bytes,
                        b.cap_bytes,
                        b.last_avail_bytes,
                        b.reserve_bytes,
                    );
                    self.shared.publish_metrics(&b, p);
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
