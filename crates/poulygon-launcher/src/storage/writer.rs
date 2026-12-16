//! Dedicated background spool writer thread owning all segment file handles,
//! periodic `sync_all()` calls, sealing, lifecycle records, and durable gap markers.

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{Arc, atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use super::{
    Pressure, SEGMENT_MAX_AGE, SEGMENT_MAX_BYTES, SYNC_INTERVAL, SharedState, compute_pressure,
    disk::{alloc_round, dir_allocated_bytes, disk_space, now_secs, parse_ready_filename, sync_dir},
    state::{AVAILABILITY_UNAVAILABLE, AVAILABILITY_UNCONFIRMED, GapWindow},
};

pub(super) struct OpenSegment {
    path: PathBuf,
    file: File,
    first_seq: u64,
    last_seq: u64,
    record_count: u64,
    bytes: usize,
    hasher: Sha256,
    opened_at: Instant,
    last_sync: Instant,
}

/// One sealed spool segment plus the exact source byte range it covers.
/// `start..end` is empty for link/proof records, which cover no source bytes.
#[derive(Clone, Debug)]
pub struct SealedSegment {
    pub segment_id: String,
    pub segment_sha256: String,
    pub start: u64,
    pub end: u64,
}

pub fn sealed_sha(segment_id: &str) -> String {
    segment_id
        .strip_suffix(".ready")
        .and_then(|s| s.rsplit("__").next())
        .unwrap_or_default()
        .to_owned()
}

pub(super) enum WriterCmd {
    Append {
        stream: String,
        seq: u64,
        line: Vec<u8>,
    },
    SealDue {
        force: bool,
        reply: Option<mpsc::Sender<Result<()>>>,
    },
    FinalSeal {
        reply: mpsc::Sender<Result<()>>,
    },
    FlushPendingState,
    /// Synchronously append all lines for one launch-log file and seal.
    /// Fails closed (returns Err) if ANY line fails so caller never deletes
    /// an unarchived source log. `byte_ranges` is parallel to `lines` and
    /// records each line's exact source byte range for coverage auditing.
    ImportFile {
        file_name: String,
        source_id: String,
        lines: Vec<String>,
        byte_ranges: Vec<(u64, u64)>,
        reply: mpsc::Sender<Result<Vec<SealedSegment>>>,
    },
    /// Seal one `launch_log_source_link` record for a rotated file.
    ImportLink {
        source_id: String,
        file_name: String,
        /// Rotated filename stamp: the launch/rotation identity.
        launch_id: String,
        file_len: u64,
        file_sha256: String,
        reply: mpsc::Sender<Result<Vec<SealedSegment>>>,
    },
    /// Seal one `launch_log_proof` record in the same `launch_logs` stream.
    ImportProof {
        value: serde_json::Value,
        reply: mpsc::Sender<Result<Vec<SealedSegment>>>,
    },
}

enum WriteFailure {
    /// Record was never written to `.open` (budget check, open, or cleanly truncated/removed write).
    Unavailable(anyhow::Error),
    /// Record WAS (or may still be) in `.open`; sequence MUST NOT be rolled back (Review 11 #3).
    Unconfirmed(anyhow::Error),
}

impl WriteFailure {
    fn availability(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => AVAILABILITY_UNAVAILABLE,
            Self::Unconfirmed(_) => AVAILABILITY_UNCONFIRMED,
        }
    }

    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Unavailable(e) | Self::Unconfirmed(e) => e,
        }
    }
}

pub(super) struct SpoolWriterLoop {
    pub(super) shared: Arc<SharedState>,
    pub(super) spool_dir: PathBuf,
    pub(super) open: BTreeMap<String, OpenSegment>,
    pub(super) abandoned_segments: u64,
    pub(super) epoch_finalized: bool,
    pub(super) final_unclean_reasons: Vec<String>,
}

impl SpoolWriterLoop {
    fn write_event_record(
        &mut self,
        seq: u64,
        val: &serde_json::Value,
    ) -> std::result::Result<(), WriteFailure> {
        let mut raw = serde_json::to_vec(val).map_err(|e| WriteFailure::Unavailable(e.into()))?;
        raw.push(b'\n');
        self.write_line("events", seq, &raw).map(|_| ())
    }

    /// Emit persisted startup lifecycle/recovery events into `events` and seal before
    /// removing `pending_startup_events.json`. Preserves original `opened_epoch`,
    /// `recovered_epoch`, and `detected_by_epoch` fields untouched (Review 11 #4).
    /// Returns `true` only when every startup event was sealed and metadata persisted.
    fn emit_pending_startup_events(&mut self) -> bool {
        let batch = self.shared.begin_emit_startup_events();
        if batch.is_empty() {
            return self.shared.persist_startup_events_within_budget();
        }
        let mut failed = Vec::new();
        let mut written = Vec::new();
        for mut ev in batch {
            let seq = self.shared.next_seq("events");
            if let Some(obj) = ev.as_object_mut() {
                // Transport envelope for the carrying `events` segment; never overwrite
                // `opened_epoch`, `recovered_epoch`, `detected_by_epoch`, or `prior_epoch`.
                obj.insert(
                    "install_id".into(),
                    serde_json::json!(self.shared.install_id),
                );
                obj.insert("epoch".into(), serde_json::json!(self.shared.epoch));
                obj.insert("stream".into(), serde_json::json!("events"));
                obj.insert("seq".into(), serde_json::json!(seq));
                obj.entry("captured_at")
                    .or_insert_with(|| serde_json::json!(now_secs()));
            }
            match self.write_event_record(seq, &ev) {
                Ok(()) => written.push(ev),
                Err(WriteFailure::Unavailable(_)) => {
                    self.shared.rollback_seq_if_last("events", seq);
                    failed.push(ev);
                }
                Err(WriteFailure::Unconfirmed(_)) => {
                    // Review 11 #3: bytes are already in `.open`; never roll back seq.
                    failed.push(ev);
                }
            }
        }
        if !written.is_empty() && self.seal_stream("events").is_err() {
            let mut all_failed = written;
            all_failed.extend(failed);
            self.shared.finish_emit_startup_events(all_failed);
            let _ = self.shared.persist_startup_events_within_budget();
            return false;
        }
        let all_ok = failed.is_empty();
        self.shared.finish_emit_startup_events(failed);
        let persisted = self.shared.persist_startup_events_within_budget();
        all_ok && persisted
    }

    /// Emit explicit `spool_write_gap` records into `events`, keeping gaps in `in_flight`
    /// until sealed (Review 10 #3/#4, Review 11 #3). Returns `true` only when every gap
    /// was sealed and metadata persisted.
    fn emit_pending_gaps(&mut self) -> bool {
        let batch = self.shared.begin_emit_gaps();
        if batch.is_empty() {
            return self.shared.persist_pending_gaps_within_budget();
        }
        let mut failed: Vec<GapWindow> = Vec::new();
        let mut written: Vec<GapWindow> = Vec::new();
        for gap in batch {
            let seq = self.shared.next_seq("events");
            let unavailable = gap.availability == AVAILABILITY_UNAVAILABLE;
            let val = serde_json::json!({
                "kind": "spool_write_gap",
                "install_id": self.shared.install_id,
                "epoch": self.shared.epoch,
                "stream": "events",
                "seq": seq,
                "captured_at": now_secs(),
                "affected_epoch": gap.affected_epoch,
                "affected_stream": gap.affected_stream,
                "first_missing_seq": gap.first_missing_seq,
                "last_missing_seq": gap.last_missing_seq,
                "dropped_count": gap.dropped_count,
                "reason": gap.reason,
                "availability": gap.availability,
                "data_unavailable": unavailable,
            });
            match self.write_event_record(seq, &val) {
                Ok(()) => written.push(gap),
                Err(WriteFailure::Unavailable(_)) => {
                    self.shared.rollback_seq_if_last("events", seq);
                    failed.push(gap);
                }
                Err(WriteFailure::Unconfirmed(_)) => {
                    // Review 11 #3: bytes are already in `.open`; never roll back seq.
                    failed.push(gap);
                }
            }
        }
        if !written.is_empty() && self.seal_stream("events").is_err() {
            let mut all_failed = written;
            all_failed.extend(failed);
            self.shared.finish_emit_gaps(all_failed);
            let _ = self.shared.persist_pending_gaps_within_budget();
            return false;
        }
        let all_ok = failed.is_empty();
        self.shared.finish_emit_gaps(failed);
        let persisted = self.shared.persist_pending_gaps_within_budget();
        all_ok && persisted
    }

    fn seal_stream(&mut self, stream: &str) -> Result<Option<String>> {
        let Some(mut seg) = self.open.remove(stream) else {
            return Ok(None);
        };
        if seg.record_count == 0 {
            let path = seg.path.clone();
            drop(seg);
            let _ = std::fs::remove_file(&path);
            return Ok(None);
        }
        if let Err(err) = seg.file.flush().and_then(|()| seg.file.sync_all()) {
            self.abandoned_segments = self.abandoned_segments.saturating_add(1);
            return Err(err.into());
        }
        drop(seg.file);
        let sha = format!("{:x}", seg.hasher.finalize());
        let ready_name = format!(
            "{}__{}__{:012}__{:012}__{}__{}.ready",
            self.shared.epoch, stream, seg.first_seq, seg.last_seq, seg.record_count, sha
        );
        if let Err(err) = std::fs::rename(&seg.path, self.spool_dir.join(&ready_name)) {
            self.abandoned_segments = self.abandoned_segments.saturating_add(1);
            return Err(err.into());
        }
        sync_dir(&self.spool_dir);
        self.shared.ready_atomic.fetch_add(1, Ordering::Relaxed);
        Ok(Some(ready_name))
    }

    fn write_line(
        &mut self,
        stream: &str,
        seq: u64,
        line: &[u8],
    ) -> std::result::Result<Option<String>, WriteFailure> {
        let worst = alloc_round(line.len() as u64);
        self.shared
            .reserve_bytes(worst)
            .map_err(WriteFailure::Unavailable)?;

        let mut sealed_name = None;
        let res = (|| -> std::result::Result<u64, WriteFailure> {
            let should_seal_existing = self.open.get(stream).is_some_and(|seg| {
                seg.bytes + line.len() > SEGMENT_MAX_BYTES
                    || seg.opened_at.elapsed() >= SEGMENT_MAX_AGE
            });
            if should_seal_existing {
                sealed_name = self
                    .seal_stream(stream)
                    .map_err(WriteFailure::Unavailable)?;
            }
            let seg = match self.open.entry(stream.to_owned()) {
                std::collections::btree_map::Entry::Occupied(o) => o.into_mut(),
                std::collections::btree_map::Entry::Vacant(v) => {
                    let path = self.spool_dir.join(format!(
                        "{}__{}__{:012}.open",
                        self.shared.epoch, stream, seq
                    ));
                    // S2 + Review 11 #3: open with create_new(true) + read/write (NOT append)
                    // so Windows set_len() works AND we can never reopen an existing `.open`
                    // file with a zeroed hasher/record_count.
                    let mut opts = OpenOptions::new();
                    opts.create_new(true).read(true).write(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.mode(0o600);
                    }
                    let file = opts
                        .open(&path)
                        .map_err(|e| WriteFailure::Unavailable(e.into()))?;
                    let now = Instant::now();
                    v.insert(OpenSegment {
                        path,
                        file,
                        first_seq: seq,
                        last_seq: seq,
                        record_count: 0,
                        bytes: 0,
                        hasher: Sha256::new(),
                        opened_at: now,
                        last_sync: now,
                    })
                }
            };
            let prev_len = seg.bytes as u64;
            let prev_alloc = alloc_round(prev_len);
            if let Err(err) = seg.file.write_all(line) {
                // S2/C4 + Review 11 #3: truncate partial/unhashed bytes back to last good length
                // and drop from `open`. Only report Unavailable when we proved no bytes from `seq`
                // remain on disk (and for an empty new file, the file itself was removed).
                let trunc_ok = seg.file.set_len(prev_len).is_ok();
                let _ = seg.file.sync_all();
                let removed = self.open.remove(stream);
                if prev_len == 0 {
                    let path = removed.as_ref().map(|s| s.path.clone());
                    drop(removed);
                    let cleaned = path.is_some_and(|p| match std::fs::remove_file(&p) {
                        Ok(()) => true,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                        Err(_) => false,
                    });
                    if cleaned {
                        return Err(WriteFailure::Unavailable(err.into()));
                    }
                    self.abandoned_segments = self.abandoned_segments.saturating_add(1);
                    return Err(WriteFailure::Unconfirmed(err.into()));
                }
                self.abandoned_segments = self.abandoned_segments.saturating_add(1);
                if trunc_ok {
                    return Err(WriteFailure::Unavailable(err.into()));
                }
                return Err(WriteFailure::Unconfirmed(err.into()));
            }
            // From this point on, the complete line IS in `.open` and normally recoverable on restart.
            seg.hasher.update(line);
            seg.bytes += line.len();
            seg.last_seq = seq;
            seg.record_count += 1;
            if seg.last_sync.elapsed() >= SYNC_INTERVAL {
                if let Err(err) = seg.file.flush().and_then(|()| seg.file.sync_all()) {
                    let _ = self.open.remove(stream);
                    self.abandoned_segments = self.abandoned_segments.saturating_add(1);
                    return Err(WriteFailure::Unconfirmed(err.into()));
                }
                seg.last_sync = Instant::now();
            }
            let new_alloc = alloc_round(seg.bytes as u64);
            if seg.bytes >= SEGMENT_MAX_BYTES {
                sealed_name = self
                    .seal_stream(stream)
                    .map_err(WriteFailure::Unconfirmed)?;
            }
            Ok(new_alloc.saturating_sub(prev_alloc))
        })();

        match res {
            Ok(delta) => {
                self.shared.commit_bytes(worst, delta, None);
                Ok(sealed_name)
            }
            Err(err) => {
                let msg = match &err {
                    WriteFailure::Unavailable(e) => format!("spool write error: {e}"),
                    WriteFailure::Unconfirmed(e) => format!("spool sync/seal error: {e}"),
                };
                self.shared.commit_bytes(worst, 0, Some(&msg));
                Err(err)
            }
        }
    }

    fn release_shutdown_reserve(&self) {
        if let Ok(mut b) = self.shared.budget.lock() {
            if b.shutdown_reserve_path.exists() {
                let sz = dir_allocated_bytes(&b.shutdown_reserve_path);
                if std::fs::remove_file(&b.shutdown_reserve_path).is_ok() {
                    b.used_bytes = b.used_bytes.saturating_sub(sz);
                    self.shared
                        .used_atomic
                        .store(b.used_bytes, Ordering::Relaxed);
                }
            }
        }
    }

    /// Periodic age-based seal (`force=false`) or `upload-spool` drain seal (`force=true`,
    /// where `track_lifecycle == false`). Does NOT finalize gameplay lifecycle state.
    fn seal_due(&mut self, force: bool) -> Result<()> {
        if force {
            self.release_shutdown_reserve();
            let _ = self.emit_pending_startup_events();
            let _ = self.emit_pending_gaps();
        }
        let due: Vec<String> = self
            .open
            .iter()
            .filter(|(_, seg)| force || seg.opened_at.elapsed() >= SEGMENT_MAX_AGE)
            .map(|(k, _)| k.clone())
            .collect();
        let mut first_err: Option<anyhow::Error> = None;
        for stream in due {
            if let Err(err) = self.seal_stream(&stream) {
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }

    /// Single authoritative final shutdown seal (Review 11 #2):
    /// 1. Emit pending startup events and gap markers.
    /// 2. Seal ALL open data streams FIRST.
    /// 3. Verify every clean-close invariant (all seals OK, zero abandoned segments,
    ///    nothing pending, all producer threads finished, zero post-close appends).
    /// 4. Write AND seal `spool_epoch_close` as the final record of `events`.
    /// 5. Write `epoch_state.json` with `clean_close: true` ONLY if steps 1..4 all succeeded.
    fn final_seal(&mut self) -> Result<()> {
        if self.epoch_finalized {
            return Ok(());
        }
        self.release_shutdown_reserve();
        let mut unclean_reasons = self.shared.producer_incomplete_reasons();

        let startup_ok = self.emit_pending_startup_events();
        if !startup_ok || self.shared.has_pending_startup_events() {
            unclean_reasons.push("pending_startup_events".into());
        }
        let gaps_ok = self.emit_pending_gaps();
        if !gaps_ok || self.shared.has_pending_gaps() {
            unclean_reasons.push("pending_gaps".into());
        }

        // Seal EVERY open data stream before writing the close record.
        let open_streams: Vec<String> = self.open.keys().cloned().collect();
        for stream in open_streams {
            if let Err(err) = self.seal_stream(&stream) {
                unclean_reasons.push(format!("stream_seal_failed:{stream}: {err}"));
            }
        }
        if !self.open.is_empty() {
            unclean_reasons.push("open_streams_remaining".into());
        }
        if self.abandoned_segments > 0 {
            unclean_reasons.push(format!("abandoned_segments:{}", self.abandoned_segments));
        }
        let post_close_rejected = self
            .shared
            .post_close_rejected_appends
            .load(Ordering::Acquire);
        if post_close_rejected > 0 {
            unclean_reasons.push(format!("post_close_appends:{post_close_rejected}"));
        }
        for reason in self.shared.producer_incomplete_reasons() {
            if !unclean_reasons.iter().any(|r| r == &reason) {
                unclean_reasons.push(reason);
            }
        }

        if self.shared.track_lifecycle {
            let clean_before_close = unclean_reasons.is_empty();
            let seq = self.shared.next_seq("events");
            let val = serde_json::json!({
                "kind": "spool_epoch_close",
                "install_id": self.shared.install_id,
                "closed_epoch": self.shared.epoch,
                "epoch": self.shared.epoch,
                "stream": "events",
                "seq": seq,
                "captured_at": now_secs(),
                "clean_close": clean_before_close,
                "unclean_reasons": &unclean_reasons,
                "abandoned_segments": self.abandoned_segments,
                "post_close_rejected_appends": post_close_rejected,
                "stream_last_seq": self.shared.stream_seq_snapshot(),
            });
            match self.write_event_record(seq, &val) {
                Ok(()) => {
                    if let Err(err) = self.seal_stream("events") {
                        unclean_reasons.push(format!("close_record_seal_failed: {err}"));
                    }
                }
                Err(WriteFailure::Unavailable(err)) => {
                    self.shared.rollback_seq_if_last("events", seq);
                    unclean_reasons.push(format!("close_record_write_failed: {err}"));
                }
                Err(WriteFailure::Unconfirmed(err)) => {
                    // Review 11 #3: do not roll back seq if bytes reached `.open`.
                    unclean_reasons.push(format!("close_record_sync_failed: {err}"));
                }
            }
            self.epoch_finalized = true;
            self.final_unclean_reasons = unclean_reasons.clone();
            let final_clean = unclean_reasons.is_empty();
            let _ = self
                .shared
                .write_epoch_state_within_budget(final_clean, &unclean_reasons);
        } else {
            self.epoch_finalized = true;
            self.final_unclean_reasons = unclean_reasons.clone();
        }

        if unclean_reasons.is_empty() {
            Ok(())
        } else {
            bail!("unclean final seal: {}", unclean_reasons.join("; "))
        }
    }

    fn run_periodic_maintenance(
        &mut self,
        last_gap_persist: &mut Instant,
        last_periodic: &mut Instant,
    ) {
        if self.epoch_finalized {
            return;
        }
        // Review 11 #5: timer-driven gap persistence checked after EVERY command, not only on idle.
        if self.shared.gaps_dirty.load(Ordering::Acquire)
            && last_gap_persist.elapsed() >= Duration::from_secs(1)
        {
            self.shared.persist_pending_gaps_if_dirty();
            *last_gap_persist = Instant::now();
        }
        if last_periodic.elapsed() >= Duration::from_secs(2) {
            *last_periodic = Instant::now();
            let _ = self.seal_due(false);
            if let Ok(mut b) = self.shared.budget.lock() {
                if let Ok((_, avail)) = disk_space(&b.state_dir) {
                    b.last_avail_bytes = avail;
                    b.last_space_check = Instant::now();
                    let p = compute_pressure(b.used_bytes, b.cap_bytes, avail, b.reserve_bytes);
                    if p == Pressure::Stop {
                        let used_mib = b.used_bytes / 1_048_576;
                        let cap_mib = b.cap_bytes / 1_048_576;
                        let res_mib = b.reserve_bytes / 1_048_576;
                        b.stop_reason.get_or_insert_with(|| {
                            format!(
                                "used={}MiB/{}MiB avail={}MiB reserve={}MiB",
                                used_mib,
                                cap_mib,
                                avail / 1_048_576,
                                res_mib
                            )
                        });
                    }
                    self.shared.publish_metrics(&b, p);
                }
            }
        }
    }

    pub(super) fn run(mut self, rx: mpsc::Receiver<WriterCmd>) {
        // Initialize last_gap_persist in the past so the first queue-full drop saves immediately.
        let mut last_gap_persist = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        let mut last_periodic = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(WriterCmd::Append { stream, seq, line }) => {
                    if self.epoch_finalized {
                        self.shared
                            .post_close_rejected_appends
                            .fetch_add(1, Ordering::Relaxed);
                        self.shared.record_drop_gap(
                            &stream,
                            seq,
                            AVAILABILITY_UNAVAILABLE,
                            "append arrived after final seal",
                        );
                        self.shared.persist_pending_gaps_if_dirty();
                        if self.shared.track_lifecycle {
                            if !self
                                .final_unclean_reasons
                                .iter()
                                .any(|r| r == "post_close_append_after_final_seal")
                            {
                                self.final_unclean_reasons
                                    .push("post_close_append_after_final_seal".to_owned());
                            }
                            let _ = self.shared.write_epoch_state_within_budget(
                                false,
                                &self.final_unclean_reasons,
                            );
                        }
                        continue;
                    }
                    if let Err(err) = self.write_line(&stream, seq, &line) {
                        let avail = err.availability();
                        let e = err.into_error();
                        self.shared
                            .record_drop_gap(&stream, seq, avail, &e.to_string());
                        self.shared.persist_pending_gaps_if_dirty();
                        last_gap_persist = Instant::now();
                    }
                }
                Ok(WriterCmd::FlushPendingState) => {
                    if !self.epoch_finalized {
                        let _ = self.emit_pending_startup_events();
                        let _ = self.emit_pending_gaps();
                    }
                }
                Ok(WriterCmd::SealDue { force, reply }) => {
                    let res = if self.epoch_finalized {
                        Ok(())
                    } else {
                        self.seal_due(force)
                    };
                    if let Some(tx) = reply {
                        let _ = tx.send(res);
                    }
                }
                Ok(WriterCmd::FinalSeal { reply }) => {
                    let res = self.final_seal();
                    let _ = reply.send(res);
                }
                Ok(WriterCmd::ImportLink {
                    source_id,
                    file_name,
                    launch_id,
                    file_len,
                    file_sha256,
                    reply,
                }) => {
                    if self.epoch_finalized {
                        let _ = reply.send(Err(anyhow::anyhow!("spool closed for shutdown")));
                        continue;
                    }
                    let res = (|| -> Result<Vec<SealedSegment>> {
                        let _ = self.seal_stream("launch_logs")?;
                        let seq = self.shared.next_seq("launch_logs");
                        let val = serde_json::json!({
                            "kind": "launch_log_source_link",
                            "file": file_name,
                            "source_id": source_id,
                            "launch_id": launch_id,
                            "file_len": file_len,
                            "file_sha256": file_sha256,
                            "install_id": self.shared.install_id,
                            "epoch": self.shared.epoch,
                            "stream": "launch_logs",
                            "seq": seq,
                            "captured_at": now_secs(),
                        });
                        let mut raw = serde_json::to_vec(&val)?;
                        raw.push(b'\n');
                        let mut seg_ids: Vec<SealedSegment> = Vec::new();
                        let push_sealed = |sealed: String, seg_ids: &mut Vec<SealedSegment>| {
                            let sha = sealed_sha(&sealed);
                            seg_ids.push(SealedSegment {
                                segment_id: sealed,
                                segment_sha256: sha,
                                start: 0,
                                end: 0,
                            });
                        };
                        match self.write_line("launch_logs", seq, &raw) {
                            Ok(Some(sealed)) => push_sealed(sealed, &mut seg_ids),
                            Ok(None) => {}
                            Err(failure) => {
                                let availability = failure.availability();
                                let err = failure.into_error();
                                self.shared.record_drop_gap(
                                    "launch_logs",
                                    seq,
                                    availability,
                                    &format!(
                                        "launch log link write failed: {err}; source file is kept and will be retried"
                                    ),
                                );
                                self.shared.persist_pending_gaps_if_dirty();
                                return Err(err);
                            }
                        }
                        if let Some(sealed) = self.seal_stream("launch_logs")? {
                            push_sealed(sealed, &mut seg_ids);
                        }
                        Ok(seg_ids)
                    })();
                    let _ = reply.send(res);
                }
                Ok(WriterCmd::ImportProof { value, reply }) => {
                    if self.epoch_finalized {
                        let _ = reply.send(Err(anyhow::anyhow!("spool closed for shutdown")));
                        continue;
                    }
                    let res = (|| -> Result<Vec<SealedSegment>> {
                        let _ = self.seal_stream("launch_logs")?;
                        let seq = self.shared.next_seq("launch_logs");
                        let mut val = value;
                        if let Some(obj) = val.as_object_mut() {
                            obj.insert("kind".into(), serde_json::json!("launch_log_proof"));
                            obj.insert(
                                "install_id".into(),
                                serde_json::json!(self.shared.install_id),
                            );
                            obj.insert("epoch".into(), serde_json::json!(self.shared.epoch));
                            obj.insert("stream".into(), serde_json::json!("launch_logs"));
                            obj.insert("seq".into(), serde_json::json!(seq));
                            obj.insert("captured_at".into(), serde_json::json!(now_secs()));
                        }
                        let mut raw = serde_json::to_vec(&val)?;
                        raw.push(b'\n');
                        let mut out: Vec<SealedSegment> = Vec::new();
                        match self.write_line("launch_logs", seq, &raw) {
                            Ok(Some(sealed)) => {
                                let sha = sealed_sha(&sealed);
                                out.push(SealedSegment {
                                    segment_id: sealed,
                                    segment_sha256: sha,
                                    start: 0,
                                    end: 0,
                                });
                            }
                            Ok(None) => {}
                            Err(failure) => {
                                let availability = failure.availability();
                                let err = failure.into_error();
                                self.shared.record_drop_gap(
                                    "launch_logs",
                                    seq,
                                    availability,
                                    &format!(
                                        "launch log proof write failed: {err}; source file is kept"
                                    ),
                                );
                                self.shared.persist_pending_gaps_if_dirty();
                                return Err(err);
                            }
                        }
                        if let Some(sealed) = self.seal_stream("launch_logs")? {
                            let sha = sealed_sha(&sealed);
                            out.push(SealedSegment {
                                segment_id: sealed,
                                segment_sha256: sha,
                                start: 0,
                                end: 0,
                            });
                        }
                        Ok(out)
                    })();
                    let _ = reply.send(res);
                }
                Ok(WriterCmd::ImportFile {
                    file_name,
                    source_id,
                    lines,
                    byte_ranges,
                    reply,
                }) => {
                    if self.epoch_finalized {
                        let _ = reply.send(Err(anyhow::anyhow!("spool closed for shutdown")));
                        continue;
                    }
                    let res = (|| -> Result<Vec<SealedSegment>> {
                        // Seal any prior open launch_logs segment so this file owns clean segments.
                        let _ = self.seal_stream("launch_logs")?;
                        let mut seg_ids: Vec<SealedSegment> = Vec::new();
                        // Lines not yet assigned to a sealed segment, each
                        // with its spool sequence number. A seal returned
                        // by `write_line` may cover only earlier lines
                        // (sealed before the current line was written), so
                        // assignment is by sequence: the sealed name's
                        // `last_seq` decides which lines it covers.
                        let mut unassigned: Vec<(u64, u64, u64)> = Vec::new();
                        let assign_sealed = |sealed: String,
                                                 unassigned: &mut Vec<(u64, u64, u64)>,
                                                 seg_ids: &mut Vec<SealedSegment>|
                         -> Result<()> {
                            let last_seq = parse_ready_filename(&sealed)
                                .map(|(_, _, _, last, _, _)| last)
                                .ok_or_else(|| {
                                    anyhow::anyhow!("unparsable sealed segment name: {sealed}")
                                })?;
                            let split = unassigned
                                .iter()
                                .position(|(seq, _, _)| *seq > last_seq)
                                .unwrap_or(unassigned.len());
                            let covered: Vec<(u64, u64, u64)> =
                                unassigned.drain(..split).collect();
                            if covered.is_empty() {
                                bail!("sealed segment {sealed} covers no imported line");
                            }
                            let start = covered.first().map(|r| r.1).unwrap_or(0);
                            let end = covered.last().map(|r| r.2).unwrap_or(0);
                            let sha = sealed_sha(&sealed);
                            seg_ids.push(SealedSegment {
                                segment_id: sealed,
                                segment_sha256: sha,
                                start,
                                end,
                            });
                            Ok(())
                        };
                        for (idx, text) in lines.iter().enumerate() {
                            let seq = self.shared.next_seq("launch_logs");
                            let (byte_start, byte_end) =
                                byte_ranges.get(idx).copied().unwrap_or((0, 0));
                            let val = serde_json::json!({
                                "kind": "launch_log",
                                "file": file_name,
                                "source_id": source_id,
                                "line": text,
                                "byte_start": byte_start,
                                "byte_end": byte_end,
                                "install_id": self.shared.install_id,
                                "epoch": self.shared.epoch,
                                "stream": "launch_logs",
                                "seq": seq,
                                "captured_at": now_secs(),
                            });
                            let mut raw = serde_json::to_vec(&val)?;
                            raw.push(b'\n');
                            unassigned.push((seq, byte_start, byte_end));
                            match self.write_line("launch_logs", seq, &raw) {
                                Ok(Some(sealed)) => {
                                    assign_sealed(sealed, &mut unassigned, &mut seg_ids)?;
                                }
                                Ok(None) => {}
                                Err(failure) => {
                                    let availability = failure.availability();
                                    let err = failure.into_error();
                                    self.shared.record_drop_gap(
                                        "launch_logs",
                                        seq,
                                        availability,
                                        &format!(
                                            "launch log import write failed: {err}; source file is kept and will be retried"
                                        ),
                                    );
                                    self.shared.persist_pending_gaps_if_dirty();
                                    return Err(err);
                                }
                            }
                        }
                        if let Some(sealed) = self.seal_stream("launch_logs")? {
                            assign_sealed(sealed, &mut unassigned, &mut seg_ids)?;
                        }
                        if !unassigned.is_empty() {
                            bail!(
                                "launch log import left {} line(s) without a sealed segment; source file is kept",
                                unassigned.len()
                            );
                        }
                        Ok(seg_ids)
                    })();
                    let _ = reply.send(res);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    if !self.epoch_finalized {
                        if self.shared.track_lifecycle {
                            let _ = self.final_seal();
                        } else {
                            let _ = self.seal_due(true);
                        }
                    }
                    break;
                }
            }
            self.run_periodic_maintenance(&mut last_gap_persist, &mut last_periodic);
        }
    }
}
