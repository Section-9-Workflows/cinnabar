//! Filesystem free-space probing, allocated-byte scans, and crash recovery.

#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

const ALLOC_UNIT: u64 = 4096;

pub(super) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(super) fn alloc_round(len: u64) -> u64 {
    if len == 0 {
        0
    } else {
        len.div_ceil(ALLOC_UNIT) * ALLOC_UNIT
    }
}

/// Query filesystem `(total_bytes, available_bytes)`. Fails closed on error.
pub fn disk_space(path: &Path) -> Result<(u64, u64)> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                lpDirectoryName: *const u16,
                lpFreeBytesAvailableToCaller: *mut u64,
                lpTotalNumberOfBytes: *mut u64,
                lpTotalNumberOfFreeBytes: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let mut avail = 0u64;
        let mut total = 0u64;
        let mut free = 0u64;
        let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
        if ok == 0 {
            bail!(
                "GetDiskFreeSpaceExW failed for {}: {}",
                path.display(),
                io::Error::last_os_error()
            );
        }
        return Ok((total, avail));
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let cpath = CString::new(path.as_os_str().as_bytes())
            .context("Invalid state path for statvfs")?;
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(cpath.as_ptr(), &mut stat) };
        if rc != 0 {
            bail!(
                "statvfs failed for {}: {}",
                path.display(),
                io::Error::last_os_error()
            );
        }
        let frag = stat.f_frsize as u64;
        Ok((stat.f_blocks as u64 * frag, stat.f_bavail as u64 * frag))
    }
}

pub(super) fn count_dir_matching(dir: &Path, suffix: Option<&str>) -> usize {
    std::fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| match suffix {
            Some(suf) => e.file_name().to_str().is_some_and(|n| n.ends_with(suf)),
            None => e.file_name().to_str().is_some_and(|n| n.ends_with(".ready")),
        })
        .count()
}

pub(super) fn dir_allocated_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return alloc_round(meta.len());
    }
    if meta.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                total = total.saturating_add(dir_allocated_bytes(&entry.path()));
            }
        }
    }
    total
}

pub(super) fn scan_bot_usage(state_dir: &Path) -> u64 {
    let mut total = 0u64;
    for rel in [
        "spool",
        "progress",
        "game.log",
        "game.log.prev",
        "core.log",
    ] {
        total = total.saturating_add(dir_allocated_bytes(&state_dir.join(rel)));
    }
    // Count leftover poulygon-XXXXXX temporary socket directories from killed runs.
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("poulygon-"))
            {
                total = total.saturating_add(dir_allocated_bytes(&entry.path()));
            }
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            for rel in [
                "manders-link.log",
                "survival-supervisor.log",
                "survival-supervisor.log.previous",
                "game-launch.stdout.log",
                "game-launch.stderr.log",
                "upload-spool.last.log",
                "survival-logs",
            ] {
                total = total.saturating_add(dir_allocated_bytes(&parent.join(rel)));
            }
        }
    }
    total
}

pub(super) fn make_random_hex(len_bytes: usize) -> String {
    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let stack_addr = (&hasher as *const _) as usize;
    hasher.update(stack_addr.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(len_bytes * 2);
    for b in digest.iter().take(len_bytes) {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

pub(super) fn load_or_create_install_id(spool_dir: &Path) -> Result<String> {
    let path = spool_dir.join("install_id.txt");
    if let Ok(text) = std::fs::read_to_string(&path) {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 32
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Ok(trimmed.to_owned());
        }
    }
    let id = format!("install-{}", make_random_hex(6));
    let mut tmp = tempfile::NamedTempFile::new_in(spool_dir)?;
    tmp.write_all(id.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| e.error)?;
    Ok(id)
}

pub(super) fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(f) = File::open(dir) {
        let _ = f.sync_all();
    }
    #[cfg(windows)]
    let _ = dir;
}

pub(super) fn parse_ready_filename(name: &str) -> Option<(String, String, u64, u64, u64, String)> {
    let stem = name.strip_suffix(".ready")?;
    let parts: Vec<&str> = stem.split("__").collect();
    if parts.len() != 6 {
        return None;
    }
    let epoch = parts[0].to_owned();
    let stream = parts[1].to_owned();
    let first_seq = parts[2].parse().ok()?;
    let last_seq = parts[3].parse().ok()?;
    let record_count = parts[4].parse().ok()?;
    let sha = parts[5].to_owned();
    if sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some((epoch, stream, first_seq, last_seq, record_count, sha))
}

pub(super) struct RecoverySummary {
    pub recovered_segments: usize,
    pub truncation_events: Vec<serde_json::Value>,
}

pub(super) fn recover_open_segments(
    spool_dir: &Path,
    install_id: &str,
    current_epoch: &str,
) -> Result<RecoverySummary> {
    let mut recovered_segments = 0usize;
    let mut truncation_events = Vec::new();
    let entries = std::fs::read_dir(spool_dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".open") else {
            continue;
        };
        let parts: Vec<&str> = stem.split("__").collect();
        if parts.len() != 3 {
            continue;
        }
        let epoch = parts[0];
        let stream = parts[1];
        let first_seq: u64 = parts[2].parse().unwrap_or(0);

        let mut raw = Vec::new();
        {
            let mut f = File::open(&path)?;
            f.read_to_end(&mut raw)?;
        }
        let original_len = raw.len();
        if original_len == 0 {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        // Keep only complete newline-terminated lines; trim any torn tail.
        let keep_len = raw.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let truncated = original_len - keep_len;
        if keep_len == 0 {
            let _ = std::fs::remove_file(&path);
            truncation_events.push(serde_json::json!({
                "kind": "spool_recovery_gap",
                "install_id": install_id,
                "recovered_epoch": epoch,
                "recovered_stream": stream,
                "detected_by_epoch": current_epoch,
                "detected_at": now_secs(),
                "truncated_bytes": truncated,
                "kept_bytes": 0,
            }));
            continue;
        }
        raw.truncate(keep_len);
        let mut count = 0u64;
        let mut last_seq = first_seq;
        for line in raw.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            count += 1;
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(line) {
                if let Some(s) = val.get("seq").and_then(|v| v.as_u64()) {
                    last_seq = last_seq.max(s);
                }
            }
        }
        let mut hasher = Sha256::new();
        hasher.update(&raw);
        let sha = format!("{:x}", hasher.finalize());

        if truncated > 0 {
            // Shorten in place without truncating first, so a second failure
            // during recovery cannot empty a file that still holds good records.
            let f = OpenOptions::new().write(true).open(&path)?;
            f.set_len(keep_len as u64)?;
            f.sync_all()?;
        }
        let ready_name =
            format!("{epoch}__{stream}__{first_seq:012}__{last_seq:012}__{count}__{sha}.ready");
        std::fs::rename(&path, spool_dir.join(ready_name))?;
        sync_dir(spool_dir);
        recovered_segments += 1;
        if truncated > 0 {
            truncation_events.push(serde_json::json!({
                "kind": "spool_recovery_gap",
                "install_id": install_id,
                "recovered_epoch": epoch,
                "recovered_stream": stream,
                "detected_by_epoch": current_epoch,
                "detected_at": now_secs(),
                "truncated_bytes": truncated,
                "kept_bytes": keep_len,
                "kept_records": count,
            }));
        }
    }
    Ok(RecoverySummary {
        recovered_segments,
        truncation_events,
    })
}
