//! The recorder's writer thread: owns the record files, writes the records
//! in arrival order, rotates and prunes the segments, enforces the size cap
//! and follows the incident rule (see the [`super::incident`] module) by
//! moving the rolling history into incident directories.
//!
//! The driver-side front-end is [`super::writer::FileRecorder`]; the two
//! sides only share the [`Shared`] counters and the [`Job`] channel.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use std::collections::VecDeque;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;

use super::format::{wall_now_rfc3339, Header, Record, RecordBody, RecorderEvent};
use super::incident::{Change, IncidentTracker};
use super::retention::{list_segments, plan_cap_pruning, plan_healthy_pruning};
use super::segment::OpenSegment;

/// The name of the rolling-history directory inside the record directory.
pub(super) const ROLLING_DIR: &str = "rolling";

/// The message reported when the size cap cannot be satisfied and recording
/// stops.
const STOP_MSG: &str = "recording stopped: size cap reached";

/// The recorder's tunable limits: segment rotation, the retention window,
/// the incident quiet period and the error retry interval.
///
/// The clock is injected so the tests drive rotation, retention and retry
/// deterministically; the default is the real epoch-millisecond clock.
pub(super) struct Limits {
    /// Rotate the open segment once it reaches this size.
    pub segment_bytes: u64,
    /// Rotate the open segment once it is older than this.
    pub segment_age_ms: u64,
    /// Keep the rolling history covering at least this long.
    pub keep_ms: u64,
    /// End an incident once every map has been healthy for this long.
    pub quiet_ms: u64,
    /// Wait this long before retrying a failed segment open or write.
    pub retry_after_ms: u64,
    /// The writer's clock (epoch milliseconds).
    pub clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            segment_bytes: 8 * 1024 * 1024,
            segment_age_ms: 60 * 60 * 1000,
            keep_ms: 30 * 60 * 1000,
            quiet_ms: 10 * 60 * 1000,
            retry_after_ms: 60 * 1000,
            clock: Arc::new(real_clock_ms),
        }
    }
}

/// The real clock: epoch milliseconds.
fn real_clock_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// One message from the driver side to the writer thread.
pub(super) enum Job {
    /// Append one ready record.
    Record(Record),
    /// Flush the open segment to disk and acknowledge; the driver asks for
    /// this before a SysRq escalation so the recorded decisions reach the
    /// page cache.
    Sync {
        /// The reply channel the writer acknowledges on.
        reply: SyncSender<bool>,
    },
}

/// State shared between the driver side and the writer thread.
pub(super) struct Shared {
    /// The `seq` of the next record. Every record attempt consumes its
    /// number here, so a dropped record leaves a gap in the file's `seq`
    /// sequence instead of silently renumbering.
    pub(super) next_seq: AtomicU64,
    /// Records the driver side could not queue because the writer could not
    /// keep up; the writer reports the running delta in `recorder` records.
    pub(super) dropped_records: AtomicU64,
}

/// The writer thread: writes the records in arrival order, flushes the
/// pending metadata events and acknowledges the sync requests.
pub(super) fn writer_main(mut state: WriterState, rx: Receiver<Job>, shared: Arc<Shared>) {
    loop {
        let job = match rx.recv() {
            Ok(job) => job,
            // All senders are gone and the backlog is drained: the last
            // chance to report the records the driver counted as dropped.
            Err(mpsc::RecvError) => {
                state.finish(&shared);
                break;
            }
        };
        match job {
            Job::Record(record) => state.write_data(&record),
            Job::Sync { reply } => {
                let ok = state.flush_open();
                let _ = reply.send(ok);
            }
        }
    }
}

/// The writer thread's state: the open segment, the incident bookkeeping,
/// the pending metadata events and the error backoff.
pub(super) struct WriterState {
    /// The record directory.
    record_dir: PathBuf,
    /// The rolling-history directory (the default target).
    rolling_dir: PathBuf,
    /// The directory new segments are opened in: the rolling history, or
    /// the rolling history of the running incident.
    target: PathBuf,
    /// The total size cap; `u64::MAX` disables it.
    max_bytes: u64,
    /// The header record every segment opens with.
    header: Header,
    /// The tunable limits (rotation, retention, quiet, retry, clock).
    limits: Limits,
    /// The error reporter (`None`: the errors are only counted).
    reporter: Option<Arc<dyn Fn(Option<String>) + Send + Sync>>,
    /// The shared seq and drop counters.
    shared: Arc<Shared>,
    /// The currently open segment.
    open: Option<OpenSegment>,
    /// The metadata events waiting for the next data record.
    pending: VecDeque<RecorderEvent>,
    /// The incident state machine.
    incident: IncidentTracker,
    /// True while the size cap has stopped recording.
    stopped: bool,
    /// True while a write error has been reported (the recovery reports
    /// `None`).
    error_reported: bool,
    /// The earliest clock value at which a failed open or write is retried.
    backoff_until_ms: u64,
}

impl WriterState {
    pub(super) fn new(
        record_dir: PathBuf,
        rolling_dir: PathBuf,
        max_bytes: u64,
        header: Header,
        limits: Limits,
        reporter: Option<Arc<dyn Fn(Option<String>) + Send + Sync>>,
        shared: Arc<Shared>,
    ) -> Self {
        let target = rolling_dir.clone();
        Self {
            record_dir,
            rolling_dir,
            target,
            max_bytes,
            header,
            limits,
            reporter,
            shared,
            open: None,
            pending: VecDeque::new(),
            incident: IncidentTracker::default(),
            stopped: false,
            error_reported: false,
            backoff_until_ms: 0,
        }
    }

    /// Processes one record: the incident state machine, the rotation and
    /// target switch, the pending metadata events and the record itself.
    fn write_data(&mut self, record: &Record) {
        // The driver side counts the records the full channel dropped; the
        // count is reported before the next record that gets through.
        let dropped = self.shared.dropped_records.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            self.pending
                .push_back(RecorderEvent::Dropped { count: dropped });
        }

        // The incident state machine: the first critical map or multipathd
        // issue starts an incident (the rolling history moves with it), the
        // last clear ends it after the quiet window.
        self.note_record(record);

        // While the size cap has stopped recording, records are drained and
        // counted, never written.
        if self.stopped {
            self.shared.dropped_records.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // A failed open or write backs off for `retry_after_ms`; records are
        // dropped and counted until then.
        if (self.limits.clock)() < self.backoff_until_ms {
            self.shared.dropped_records.fetch_add(1, Ordering::Relaxed);
            return;
        }

        // The pending metadata events ride the current segment; the incident
        // end marker lands in the last incident segment before the target
        // switch below.
        if let Some(open) = self.open.as_mut() {
            open.flush_pending(&mut self.pending, record.seq);
        }

        // Rotation: close the open segment when it overflows or the target
        // directory changed (the incident start/end switch).
        let rotate = self
            .open
            .as_ref()
            .is_some_and(|open| self.segment_overflows(open) || open.dir != self.target);
        if rotate {
            self.close_segment();
            self.pending.push_back(RecorderEvent::Rotated);
        }

        // Open the next segment; a failed open reports the error and starts
        // the backoff (the record is lost).
        if self.open.is_none() && self.ensure_open().is_err() {
            return;
        }

        // The events queued by this record's own processing (the incident
        // start marker, the rotation marker) ride the new segment.
        if let Some(open) = self.open.as_mut() {
            open.flush_pending(&mut self.pending, record.seq);
        }

        // Write the record; a failed write reports the error and starts the
        // backoff (the record is lost).
        let write_error = match self.open.as_mut() {
            Some(open) => open.append(record).err(),
            None => None,
        };
        if let Some(err) = write_error {
            self.report_error(format!("failed to write record segment: {err}"));
            self.close_segment();
            return;
        }

        // The first success after a reported error clears the report.
        if self.error_reported {
            self.error_reported = false;
            if let Some(report) = &self.reporter {
                report(None);
            }
        }

        // After a rotation: prune the rolling history to the retention
        // window.
        if rotate {
            self.prune_healthy();
        }
    }

    /// Feeds the record to the incident state machine and acts on its
    /// change: a start moves the rolling history into a new incident
    /// directory, an end switches the target back to the rolling directory.
    fn note_record(&mut self, record: &Record) {
        let change = self.incident.note(record, self.limits.quiet_ms);
        match change {
            Change::None => {}
            Change::Start => self.begin_incident(record),
            Change::End => self.end_incident(),
            Change::StartAndEnd => {
                self.begin_incident(record);
                self.end_incident();
            }
        }
    }

    /// Ends the incident: new segments open in the rolling directory again.
    fn end_incident(&mut self) {
        self.target = self.rolling_dir.clone();
        self.pending.push_back(RecorderEvent::IncidentEnd);
    }

    /// Starts an incident: closes the open segment (fsync), moves the rolling
    /// history into the new incident directory and continues writing there.
    fn begin_incident(&mut self, record: &Record) {
        self.close_segment();
        let incident_dir = self.record_dir.join(format!("incident-{}", record.wall));
        let incident_rolling = incident_dir.join(ROLLING_DIR);
        if std::fs::create_dir_all(&incident_rolling).is_ok() {
            let _ = std::fs::set_permissions(&incident_dir, std::fs::Permissions::from_mode(0o700));
            let _ =
                std::fs::set_permissions(&incident_rolling, std::fs::Permissions::from_mode(0o700));
        }
        for segment in list_segments(&self.rolling_dir) {
            if let Some(name) = segment.path.file_name() {
                let _ = std::fs::rename(&segment.path, incident_rolling.join(name));
            }
        }
        self.target = incident_rolling;
        self.pending.push_back(RecorderEvent::IncidentStart {
            dir: incident_dir.display().to_string(),
        });
    }

    /// Opens the next segment in the target directory, enforcing the size cap
    /// first: when the tree is over the cap, the oldest incidents go first
    /// (only while a newer one remains), then the rolling history; the newest
    /// incident is never deleted and when even that does not fit, recording
    /// stops. Returns `Err` when the open failed or recording stopped.
    pub(super) fn ensure_open(&mut self) -> io::Result<()> {
        if self.max_bytes != u64::MAX {
            let plan = plan_cap_pruning(&self.record_dir, &self.rolling_dir, self.max_bytes);
            for path in &plan.incidents {
                let _ = std::fs::remove_dir_all(path);
            }
            for path in &plan.segments {
                let _ = std::fs::remove_file(path);
            }
            if plan.stopped {
                self.stopped = true;
                self.report_error(STOP_MSG.to_string());
                return Err(io::Error::other(STOP_MSG));
            }
        }
        match OpenSegment::open(&self.target, &self.header, (self.limits.clock)()) {
            Ok(segment) => {
                self.open = Some(segment);
                Ok(())
            }
            Err(err) => {
                self.report_error(format!("failed to open record segment: {err}"));
                Err(err)
            }
        }
    }

    /// True when the open segment reached the size or the age rotation limit.
    fn segment_overflows(&self, open: &OpenSegment) -> bool {
        open.size >= self.limits.segment_bytes
            || (self.limits.clock)() - open.start_ms >= self.limits.segment_age_ms
    }

    /// Reports a write or open error once (the first success after it clears
    /// the report) and starts the retry backoff.
    fn report_error(&mut self, message: String) {
        self.backoff_until_ms = (self.limits.clock)() + self.limits.retry_after_ms;
        if self.error_reported {
            return;
        }
        self.error_reported = true;
        self.pending.push_back(RecorderEvent::WriteError {
            message: message.clone(),
        });
        if let Some(report) = &self.reporter {
            report(Some(message));
        }
    }

    /// Closes the open segment (flush + fsync).
    fn close_segment(&mut self) {
        if let Some(mut open) = self.open.take() {
            open.sync();
        }
    }

    /// Flushes and fsyncs the open segment; the result acks a
    /// `flush_before_escalation` request.
    fn flush_open(&mut self) -> bool {
        match &mut self.open {
            Some(open) => open.sync(),
            None => true,
        }
    }

    /// Prunes the rolling history to the retention window: a segment goes
    /// when its successor started before the window began.
    fn prune_healthy(&mut self) {
        for path in plan_healthy_pruning(
            &self.rolling_dir,
            self.limits.keep_ms,
            (self.limits.clock)(),
        ) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Flushes the leftover metadata events and the final drop count with
    /// writer-consumed `seq`s, then fsyncs the open segment (the channel is
    /// closed: no record will share a `seq` with them anymore).
    fn finish(&mut self, shared: &Shared) {
        let dropped = shared.dropped_records.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            self.pending
                .push_back(RecorderEvent::Dropped { count: dropped });
        }
        if let Some(open) = &mut self.open {
            while let Some(event) = self.pending.pop_front() {
                let record = Record {
                    seq: shared.next_seq.fetch_add(1, Ordering::Relaxed),
                    t_ms: 0,
                    wall: wall_now_rfc3339(),
                    body: RecordBody::Recorder(event),
                };
                if open.append(&record).is_err() {
                    break;
                }
            }
            open.sync();
        }
    }
}
