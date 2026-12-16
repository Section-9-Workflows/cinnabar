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
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

static MISSING_IMPORT_MANIFEST_LOGGED: AtomicBool = AtomicBool::new(false);
static MISSING_TAIL_STATE_LOGGED: AtomicBool = AtomicBool::new(false);

use super::{
    StorageManager, compute_pressure,
    disk::dir_allocated_bytes,
    writer::{SealedSegment, WriterCmd},
};

/// Maximum range entries kept per file before it is marked `unprovable`.
pub const MAX_RANGES_PER_FILE: usize = 1024;
/// Maximum serialized bytes of one `launch_log_proof` record. A proof
/// larger than this is never sealed; the file stays `unprovable` and its
/// source is retained.
pub const MAX_PROOF_BYTES: usize = 1024 * 1024;

/// Hash-matched remote object acknowledgement retained as durable proof.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RemoteObjectAck {
    pub bucket: String,
    pub object: String,
    pub generation: String,
}

impl RemoteObjectAck {
    /// Complete only when every field the brain returned is present.
    pub fn is_complete(&self) -> bool {
        !self.bucket.is_empty() && !self.object.is_empty() && !self.generation.is_empty()
    }
}

/// Exact raw byte-range evidence for one sealed segment, recorded before
/// that segment can be sent. `line_ending` is `crlf`, `lf` or `none` for
/// the final line in the range; each spool record keeps its own range.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct LaunchLogRange {
    pub source_id: String,
    #[serde(default)]
    pub generation: u64,
    pub start: u64,
    pub end: u64,
    /// SHA-256 of the raw source bytes `[start, end)`.
    pub sha256: String,
    pub segment_id: String,
    pub segment_sha256: String,
    #[serde(default)]
    pub line_ending: String,
    #[serde(default)]
    pub utf8_valid: bool,
    #[serde(default)]
    pub ack: Option<RemoteObjectAck>,
}

/// Fixed-size replacement for a proven file's range list, kept only after
/// the remote proof manifest record is itself acknowledged.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct CompactProof {
    pub file_name: String,
    pub source_id: String,
    pub volume_serial: u64,
    pub file_index: u64,
    pub file_len: u64,
    pub sha256: String,
    pub proof_segment_id: String,
    pub proof_segment_sha256: String,
    pub proof_ack: RemoteObjectAck,
}

/// Bytes of file head hashed to recognise a file generation across rotation.
const HEAD_BYTES: u64 = 8192;
/// Maximum new source bytes tailed per poll across all active sources.
pub const TAIL_POLL_MAX_BYTES: u64 = 256 * 1024;
/// Import a tail batch once this many uncovered bytes have accumulated.
pub const TAIL_BATCH_BYTES: u64 = 64 * 1024;
/// Or once this many seconds elapsed since the last tail flush.
pub const TAIL_BATCH_SECS: f64 = 60.0;

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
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
    /// Part A range evidence. Empty for legacy records, which stay
    /// `unknown` and are never treated as proven.
    #[serde(default)]
    pub ranges: Vec<LaunchLogRange>,
    /// `unknown`, `collecting`, `proof_emitted`, `compacted` or
    /// `unprovable`. Empty means a legacy `unknown` record.
    #[serde(default)]
    pub proof_state: String,
    #[serde(default)]
    pub link_segment_id: String,
    #[serde(default)]
    pub link_segment_sha256: String,
    #[serde(default)]
    pub link_ack: Option<RemoteObjectAck>,
    #[serde(default)]
    pub volume_serial: u64,
    #[serde(default)]
    pub file_index: u64,
    #[serde(default)]
    pub proof_segment_id: String,
    #[serde(default)]
    pub proof_segment_sha256: String,
    #[serde(default)]
    pub compact: Option<CompactProof>,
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
    /// Part A range evidence sealed for this generation, carried into the
    /// rotated file's import record at rotation.
    #[serde(default)]
    pub ranges: Vec<LaunchLogRange>,
    /// Set when range evidence exceeded the bound or was otherwise
    /// unusable; the source file is kept and uploading continues.
    #[serde(default)]
    pub proof_unprovable: bool,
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

fn line_ending_of(raw: &[u8]) -> &'static str {
    if raw.ends_with(b"\r\n") {
        "crlf"
    } else if raw.ends_with(b"\n") {
        "lf"
    } else {
        "none"
    }
}

/// Build one range entry per sealed segment from the exact raw bytes.
fn build_ranges(
    raw: &[u8],
    raw_base: u64,
    sealed: &[SealedSegment],
    source_id: &str,
    generation: u64,
) -> Vec<LaunchLogRange> {
    sealed
        .iter()
        .filter(|s| s.end > s.start)
        .map(|s| {
            let lo = s.start.saturating_sub(raw_base) as usize;
            let hi = s.end.saturating_sub(raw_base) as usize;
            let slice = raw.get(lo..hi).unwrap_or(&[]);
            LaunchLogRange {
                source_id: source_id.to_owned(),
                generation,
                start: s.start,
                end: s.end,
                sha256: sha256_hex(slice),
                segment_id: s.segment_id.clone(),
                segment_sha256: s.segment_sha256.clone(),
                line_ending: line_ending_of(slice).to_owned(),
                utf8_valid: std::str::from_utf8(slice).is_ok(),
                ack: None,
            }
        })
        .collect()
}

/// Volume serial and file index for a source file, when the platform
/// exposes them. Unix uses device and inode as the equivalent pair.
pub fn file_identity(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        return Some((meta.dev(), meta.ino()));
    }
    #[cfg(windows)]
    {
        // `volume_serial_number()`/`file_index()` are unstable in the
        // pinned toolchain, so declare the Win32 call directly, as
        // `storage/disk.rs` does for `GetDiskFreeSpaceExW`.
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        #[allow(non_snake_case)]
        struct FileTime {
            dwLowDateTime: u32,
            dwHighDateTime: u32,
        }
        #[repr(C)]
        #[allow(non_snake_case, dead_code)]
        struct ByHandleFileInformation {
            dwFileAttributes: u32,
            ftCreationTime: FileTime,
            ftLastAccessTime: FileTime,
            ftLastWriteTime: FileTime,
            dwVolumeSerialNumber: u32,
            nFileSizeHigh: u32,
            nFileSizeLow: u32,
            nNumberOfLinks: u32,
            nFileIndexHigh: u32,
            nFileIndexLow: u32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(
                hFile: *mut std::ffi::c_void,
                lpFileInformation: *mut ByHandleFileInformation,
            ) -> i32;
        }
        let _ = meta;
        let file = std::fs::File::open(path).ok()?;
        let mut info: ByHandleFileInformation = unsafe { std::mem::zeroed() };
        let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
        if ok == 0 {
            return None;
        }
        let file_index =
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        return Some((u64::from(info.dwVolumeSerialNumber), file_index));
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = meta;
        None
    }
}

/// Sorted, de-duplicated ranges, or `None` on any gap, overlap, mixed
/// source, invalid UTF-8, unknown ending or missing acknowledgement.
fn proven_ranges(rec: &LaunchLogImportRecord) -> Option<Vec<LaunchLogRange>> {
    if rec.ranges.is_empty() || rec.ranges.len() > MAX_RANGES_PER_FILE {
        return None;
    }
    let mut ranges = rec.ranges.clone();
    ranges.sort_by_key(|r| (r.start, r.end));
    ranges.dedup_by(|a, b| {
        a.start == b.start && a.end == b.end && a.sha256 == b.sha256 && a.source_id == b.source_id
    });
    let mut expect = 0u64;
    for r in &ranges {
        if r.start != expect || r.end <= r.start || r.source_id != rec.source_id {
            return None;
        }
        if !r.utf8_valid || !matches!(r.line_ending.as_str(), "crlf" | "lf" | "none") {
            return None;
        }
        match &r.ack {
            Some(ack)
                if ack.is_complete()
                    && !r.segment_id.is_empty()
                    && !r.segment_sha256.is_empty() => {}
            _ => return None,
        }
        expect = r.end;
    }
    if expect != rec.file_len {
        return None;
    }
    Some(ranges)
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
/// finished files. File creation time is never part of the ID, because
/// Windows can give a new file the creation time of a deleted file
/// with the same name. Two launches can then share a creation time,
/// so that value cannot keep their IDs apart.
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

/// Outcome of one proof attempt: whether a proof was sealed, and
/// if so whether its manifest record was saved.
enum ProofAttempt {
    BeforeSeal,
    Sealed(bool),
}

fn install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|p| p.to_path_buf())
}

impl StorageManager {
    fn spool_path(&self, name: &str) -> Option<PathBuf> {
        self.shared
            .budget
            .lock()
            .ok()
            .map(|b| b.spool_dir.join(name))
    }

    /// Non-deadlocking state load shared by the import manifest and the
    /// tail state. Missing starts empty (proof is never inferred from
    /// absence; files are re-imported in full with new evidence). Corrupt
    /// is renamed to a unique sibling, kept, and starts empty; if the
    /// rename fails this pass is skipped. Unreadable skips this pass and
    /// changes nothing.
    fn load_state_file_checked<T>(
        &self,
        file_name: &str,
        label: &str,
        missing_logged: &'static AtomicBool,
    ) -> Result<T>
    where
        T: serde::de::DeserializeOwned + Default,
    {
        let path = self
            .spool_path(file_name)
            .context("storage lock poisoned")?;
        match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(value) => Ok(value),
                Err(err) => {
                    let stamp = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0);
                    let corrupt_name =
                        format!("{file_name}.corrupt-{stamp}-{}", std::process::id());
                    let corrupt_path = path.with_file_name(&corrupt_name);
                    std::fs::rename(&path, &corrupt_path).map_err(|rename_err| {
                        anyhow::anyhow!(
                            "{label} is corrupt ({err}) and could not be moved aside ({rename_err}); skipping this pass and changing nothing"
                        )
                    })?;
                    let _ = self.append_log_line(
                        "link_log",
                        &format!(
                            "{label} was corrupt ({err}); kept as {corrupt_name} and restarted empty, so sources will be re-imported in full"
                        ),
                    );
                    Ok(T::default())
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if !missing_logged.swap(true, Ordering::AcqRel) {
                    let _ = self.append_log_line(
                        "link_log",
                        &format!(
                            "{label} is missing; starting empty, so sources will be re-imported in full"
                        ),
                    );
                }
                Ok(T::default())
            }
            Err(e) => Err(anyhow::anyhow!(
                "{label} is unreadable: {e}; skipping this pass and changing nothing"
            )),
        }
    }

    pub fn load_launch_log_imports_checked(
        &self,
    ) -> Result<BTreeMap<String, LaunchLogImportRecord>> {
        self.load_state_file_checked(
            "launch_log_imports.json",
            "launch log import manifest",
            &MISSING_IMPORT_MANIFEST_LOGGED,
        )
    }

    /// Tail-state load with the same rule as the import manifest.
    pub fn load_launch_tail_state_checked(&self) -> Result<LaunchTailState> {
        self.load_state_file_checked(
            "launch_tail_state.json",
            "launch tail state",
            &MISSING_TAIL_STATE_LOGGED,
        )
    }

    /// Record a hash-matched remote acknowledgement durably. The caller
    /// saves this evidence before removing the `.ready` segment; on any
    /// error here the caller still removes that segment (the data is in
    /// GCS) but the range stays unacknowledged, so its file stays
    /// unproven and its local source is retained.
    pub(super) fn record_archived_launch_log_segment(
        &self,
        segment_id: &str,
        ack: &RemoteObjectAck,
    ) -> Result<()> {
        let mut imports = self.load_launch_log_imports_checked()?;
        let mut changed = false;
        for (_name, rec) in imports.iter_mut() {
            let mut touched = false;
            if rec.segments.iter().any(|s| s == segment_id)
                && rec.archived_segments.insert(segment_id.to_owned())
            {
                touched = true;
            }
            for range in rec.ranges.iter_mut() {
                if range.segment_id == segment_id {
                    range.ack = Some(ack.clone());
                    touched = true;
                }
            }
            if rec.link_segment_id == segment_id && !rec.link_segment_id.is_empty() {
                rec.link_ack = Some(ack.clone());
                touched = true;
            }
            // The proof manifest record itself was acknowledged: compact.
            if rec.proof_segment_id == segment_id
                && !rec.proof_segment_id.is_empty()
                && rec.proof_state == "proof_emitted"
            {
                if let Some(compact) = rec.compact.take() {
                    let mut compact = compact;
                    compact.proof_ack = ack.clone();
                    rec.compact = Some(compact);
                    rec.ranges.clear();
                    rec.segments.clear();
                    rec.archived_segments.clear();
                    rec.proof_state = "compacted".to_owned();
                    touched = true;
                }
            }
            if touched {
                changed = true;
            }
        }
        if changed {
            self.save_launch_log_imports(&imports)?;
        }
        let mut tails = self.load_launch_tail_state_checked()?;
        let mut tail_changed = false;
        for rec in tails.active.values_mut().chain(tails.retired.iter_mut()) {
            for range in rec.ranges.iter_mut() {
                if range.segment_id == segment_id {
                    range.ack = Some(ack.clone());
                    tail_changed = true;
                }
            }
            if rec.pending_segments.iter().any(|s| s == segment_id) {
                rec.pending_segments.retain(|s| s != segment_id);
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
            self.save_launch_tail_state(&tails)?;
        }
        Ok(())
    }

    /// Whether a sealed segment is still in the spool. A segment in
    /// quarantine or already removed after an archived ACK is no
    /// longer in the spool; on an unreadable budget lock the segment
    /// is treated as present so no duplicate proof is sealed.
    fn proof_segment_in_spool(&self, segment_id: &str) -> bool {
        if segment_id.is_empty() {
            return false;
        }
        let Ok(b) = self.shared.budget.lock() else {
            return true;
        };
        b.spool_dir.join(segment_id).exists()
    }

    /// Verify one file end to end and, when proven, seal its remote
    /// proof manifest into the existing `launch_logs` stream. Any gap,
    /// corrupt evidence or invalid UTF-8 keeps the file unproven. A
    /// `proof_emitted` record is accepted only when its earlier proof
    /// segment is gone from the spool, so a lost or incomplete proof
    /// ACK is re-emitted rather than treated as proven; compaction
    /// still requires the new proof's own complete ACK.
    fn try_emit_proof(&self, name: &str) -> ProofAttempt {
        let Ok(mut imports) = self.load_launch_log_imports_checked() else {
            return ProofAttempt::BeforeSeal;
        };
        let Some(rec) = imports.get(name).cloned() else {
            return ProofAttempt::BeforeSeal;
        };
        if rec.proof_state != "collecting"
            && !(rec.proof_state == "proof_emitted"
                && !self.proof_segment_in_spool(&rec.proof_segment_id))
        {
            return ProofAttempt::BeforeSeal;
        }
        let Some(ranges) = proven_ranges(&rec) else {
            return ProofAttempt::BeforeSeal;
        };
        let Some(link_ack) = rec.link_ack.clone() else {
            return ProofAttempt::BeforeSeal;
        };
        if rec.link_segment_id.is_empty() || rec.link_segment_sha256.is_empty() {
            return ProofAttempt::BeforeSeal;
        }
        // Read the file once and reproduce every range hash plus the
        // full-file hash through that single read.
        let Some(dir) = install_dir() else {
            return ProofAttempt::BeforeSeal;
        };
        let path = dir.join("survival-logs").join(name);
        let Ok(bytes) = std::fs::read(&path) else {
            return ProofAttempt::BeforeSeal;
        };
        if bytes.len() as u64 != rec.file_len || sha256_hex(&bytes) != rec.sha256 {
            return ProofAttempt::BeforeSeal;
        }
        for r in &ranges {
            let slice = bytes.get(r.start as usize..r.end as usize).unwrap_or(&[]);
            if slice.len() as u64 != r.end - r.start || sha256_hex(slice) != r.sha256 {
                return ProofAttempt::BeforeSeal;
            }
        }
        let (volume_serial, file_index) = match file_identity(&path) {
            Some(id) => id,
            None => return ProofAttempt::BeforeSeal,
        };
        if rec.volume_serial != 0
            && (rec.volume_serial != volume_serial || rec.file_index != file_index)
        {
            return ProofAttempt::BeforeSeal;
        }
        let value = serde_json::json!({
            "file": name,
            "source_id": rec.source_id,
            "volume_serial": volume_serial,
            "file_index": file_index,
            "file_len": rec.file_len,
            "file_sha256": rec.sha256,
            "ranges": ranges.iter().map(|r| serde_json::json!({
                "source_id": r.source_id, "generation": r.generation,
                "start": r.start, "end": r.end, "sha256": r.sha256,
                "segment_id": r.segment_id, "segment_sha256": r.segment_sha256,
                "line_ending": r.line_ending, "utf8_valid": r.utf8_valid,
                "ack": r.ack,
            })).collect::<Vec<_>>(),
            "link": {"segment_id": rec.link_segment_id, "segment_sha256": rec.link_segment_sha256, "ack": link_ack},
        });
        // Refuse to seal a proof the brain would reject for size. It can
        // never shrink, so the file stays unprovable and retained.
        let proof_len = serde_json::to_vec(&value).map(|b| b.len()).unwrap_or(usize::MAX);
        if proof_len > MAX_PROOF_BYTES {
            if let Some(entry) = imports.get_mut(name) {
                entry.proof_state = "unprovable".to_owned();
                entry.ranges.clear();
                let _ = self.save_launch_log_imports(&imports);
            }
            let _ = self.append_log_line(
                "link_log",
                &format!(
                    "launch log proof for {name} is {proof_len} bytes over the {MAX_PROOF_BYTES} limit; not sealed and source retained unprovable"
                ),
            );
            return ProofAttempt::BeforeSeal;
        }
        let Ok(sealed) = self.import_proof(value) else {
            return ProofAttempt::BeforeSeal;
        };
        let Some(proof) = sealed.into_iter().next() else {
            return ProofAttempt::BeforeSeal;
        };
        if let Some(entry) = imports.get_mut(name) {
            entry.volume_serial = volume_serial;
            entry.file_index = file_index;
            entry.proof_segment_id = proof.segment_id.clone();
            entry.proof_segment_sha256 = proof.segment_sha256.clone();
            entry.proof_state = "proof_emitted".to_owned();
            // Stage the compact entry now; it replaces the range list
            // only when the proof segment itself is acknowledged.
            entry.compact = Some(CompactProof {
                file_name: name.to_owned(),
                source_id: entry.source_id.clone(),
                volume_serial,
                file_index,
                file_len: entry.file_len,
                sha256: entry.sha256.clone(),
                proof_segment_id: proof.segment_id,
                proof_segment_sha256: proof.segment_sha256,
                proof_ack: RemoteObjectAck {
                    bucket: String::new(),
                    object: String::new(),
                    generation: String::new(),
                },
            });
            // The proof is sealed from here, even if this save fails.
            // A failed save leaves the on-disk record unchanged; the
            // caller has already recorded this file as attempted for
            // this run, so it is retried only by the next launcher run
            // (a duplicate seal in GCS is harmless).
            return ProofAttempt::Sealed(self.save_launch_log_imports(&imports).is_ok());
        }
        ProofAttempt::Sealed(false)
    }

    /// Emit at most one due proof per pass. Due records are a
    /// `collecting` record whose ranges and link are completely
    /// acknowledged, and a `proof_emitted` record whose proof segment
    /// is no longer in the spool (its ACK was lost, incomplete or
    /// the segment was quarantined, so it stays unproven until a new
    /// proof's own ACK compacts it). Each file name is recorded in
    /// `proof_attempted` before its attempt and is never tried again
    /// in this run; a failure before sealing continues to the next
    /// due file, so one bad file cannot starve later files. Called
    /// on the existing import pass tick, without any new scheduler
    /// and never from the ACK path itself.
    pub fn emit_one_due_proof(&self) -> bool {
        let Ok(imports) = self.load_launch_log_imports_checked() else {
            return false;
        };
        for (name, rec) in &imports {
            let due = match rec.proof_state.as_str() {
                "collecting" => rec.link_ack.is_some() && proven_ranges(rec).is_some(),
                "proof_emitted" => {
                    !rec.proof_segment_id.is_empty()
                        && rec.link_ack.is_some()
                        && proven_ranges(rec).is_some()
                        && !self.proof_segment_in_spool(&rec.proof_segment_id)
                }
                _ => false,
            };
            if !due {
                continue;
            }
            {
                let Ok(mut attempted) = self.proof_attempted.lock() else {
                    return false;
                };
                if !attempted.insert(name.clone()) {
                    continue;
                }
            }
            match self.try_emit_proof(name) {
                ProofAttempt::Sealed(saved) => return saved,
                ProofAttempt::BeforeSeal => continue,
            }
        }
        false
    }

    /// Seal one remote proof manifest record in the `launch_logs` stream.
    pub fn import_proof(&self, value: serde_json::Value) -> Result<Vec<SealedSegment>> {
        let (tx, rx) = mpsc::channel();
        self.writer_tx
            .send(WriterCmd::ImportProof { value, reply: tx })
            .map_err(|_| anyhow::anyhow!("spool writer thread exited"))?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out importing launch log proof"))?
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
    /// Range evidence is built from `raw` (the exact bytes at `raw_base`)
    /// before the returned segments can be sent anywhere.
    fn import_lines(
        &self,
        file_name: String,
        source_id: String,
        lines: Vec<(String, (u64, u64))>,
        raw: &[u8],
        raw_base: u64,
        generation: u64,
    ) -> Result<(Vec<String>, Vec<LaunchLogRange>)> {
        if lines.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let byte_ranges: Vec<(u64, u64)> = lines.iter().map(|(_, r)| *r).collect();
        let texts: Vec<String> = lines.into_iter().map(|(t, _)| t).collect();
        let (tx, rx) = mpsc::channel();
        self.writer_tx
            .send(WriterCmd::ImportFile {
                file_name,
                source_id: source_id.clone(),
                lines: texts,
                byte_ranges,
                reply: tx,
            })
            .map_err(|_| anyhow::anyhow!("spool writer thread exited"))?;
        let sealed = rx
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out importing launch log"))??;
        let ids = sealed.iter().map(|s| s.segment_id.clone()).collect();
        let ranges = build_ranges(raw, raw_base, &sealed, &source_id, generation);
        Ok((ids, ranges))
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
    ) -> Result<Vec<SealedSegment>> {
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
    pub fn import_one_launch_log(
        &self,
        path: &Path,
    ) -> Result<(String, Vec<String>, Vec<LaunchLogRange>)> {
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
            return Ok((file_sha, Vec::new(), Vec::new()));
        }
        let head_len = (bytes.len() as u64).min(HEAD_BYTES) as usize;
        let source_id = make_source_id(
            &self.shared.install_id,
            &name,
            0,
            &sha256_hex(&bytes[..head_len]),
            &rotated_stamp(&name),
        );
        let (segs, ranges) = self.import_lines(name, source_id, lines, &bytes, 0, 0)?;
        Ok((file_sha, segs, ranges))
    }

    /// Import the byte range [start, len) of a rotated file, including a
    /// final partial line. Returns (segment ids, end byte covered).
    pub fn import_launch_log_range(
        &self,
        path: &Path,
        display_name: &str,
        source_id: &str,
        start: u64,
        generation: u64,
    ) -> Result<(Vec<String>, Vec<LaunchLogRange>, u64)> {
        let bytes = std::fs::read(path)?;
        if start as usize >= bytes.len() {
            return Ok((Vec::new(), Vec::new(), bytes.len() as u64));
        }
        let lines = split_lines_allow_partial(&bytes[start as usize..], start);
        if lines.is_empty() {
            return Ok((Vec::new(), Vec::new(), start));
        }
        let end = bytes.len() as u64;
        let raw = bytes[start as usize..].to_vec();
        let (segs, ranges) = self.import_lines(
            display_name.to_owned(),
            source_id.to_owned(),
            lines,
            &raw,
            start,
            generation,
        )?;
        Ok((segs, ranges, end))
    }

    /// Tail coverage already sealed for a rotated file, if its head hash
    /// matches a known generation of the same logical log. The code does
    /// not compare creation time, because Windows can reuse that time
    /// across launches. Returns
    /// (covered_end, covering segment ids, archived ids, source_id).
    ///
    /// A generation is claimed by at most one rotated filename, persisted
    /// in `claimed_by`; identical contents from separate launches therefore
    /// cannot all link to the first matching generation. Modification time
    /// must also match: equal (integer nanoseconds, which a rename
    /// preserves) when the file is fully covered, and not earlier than the
    /// generation's last poll when the file has grown past the coverage.
    #[allow(clippy::type_complexity)]
    pub fn tail_coverage_for_rotated(
        &self,
        path: &Path,
    ) -> Option<(
        u64,
        Vec<String>,
        std::collections::BTreeSet<String>,
        String,
        Vec<LaunchLogRange>,
        bool,
        u64,
    )> {
        let name = path.file_name()?.to_str()?;
        let logical = LOGICAL_LOGS
            .iter()
            .copied()
            .find(|l| name == *l || name.ends_with(&format!("-{l}")))?;
        let bytes = std::fs::read(path).ok()?;
        let file_nanos = file_mtime_nanos(path);
        let file_len = bytes.len() as u64;
        let mut state = self.load_launch_tail_state_checked().ok()?;
        // Candidate order: retired generations (oldest first), then active.
        let mut order: Vec<(bool, usize)> = (0..state.retired.len()).map(|i| (false, i)).collect();
        if state.active.contains_key(logical) {
            order.push((true, 0));
        }
        for (is_active, idx) in order {
            let (covered_end, segs, archived, source_id, claim, ranges, unprovable, generation) = {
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
                    rec.ranges.clone(),
                    rec.proof_unprovable,
                    rec.generation,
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
            return Some((
                covered_end,
                segs,
                archived,
                source_id,
                ranges,
                unprovable,
                generation,
            ));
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
            let mut state = self.load_launch_tail_state_checked()?;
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
                    ranges: Vec::new(),
                    proof_unprovable: false,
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
            let generation = rec.generation;
            let (segs, new_ranges) = self.import_lines(
                logical.to_owned(),
                source_id,
                lines,
                &slice,
                rec.covered_end,
                generation,
            )?;
            let mut state = self.load_launch_tail_state_checked()?;
            let entry = state.active.entry(logical.to_owned()).or_default();
            entry.covered_end = consumed_end;
            entry.pending_segments.extend(segs);
            if !entry.proof_unprovable {
                entry.ranges.extend(new_ranges);
                // Bounded proof evidence: past the cap the file stays
                // retained and unprovable while uploading continues.
                let invalid = entry.ranges.iter().any(|r| !r.utf8_valid);
                if entry.ranges.len() > MAX_RANGES_PER_FILE || invalid {
                    entry.ranges.clear();
                    entry.proof_unprovable = true;
                }
            }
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
