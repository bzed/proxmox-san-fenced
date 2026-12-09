//! The non-blocking [`FileRecorder`]: the [`Recorder`] implementation that
//! writes records to a JSON Lines tree from a dedicated writer thread.
//!
//! Invariants:
//!
//! - The driver side never blocks: every record goes through a single
//!   `try_send` on a bounded channel; a full or dead channel drops the
//!   record and counts it (the count is reported in a `recorder` record by
//!   the writer thread). A stalled or failing disk therefore costs records,
//!   never a decision.
//! - All file I/O happens on the writer thread, in order; the driver side
//!   only hands over already built records.
//! - The record files are created with mode 0600 and the directories with
//!   0700 (records contain VM names, WWIDs and host names).
//!
//! # On-disk layout
//!
//! The rolling history lives in `<dir>/rolling/segment-<wall>.jsonl`; a
//! segment opens with a synchronous header record (`seq` 0) and rotates at
//! [`Limits::segment_bytes`] or [`Limits::segment_age_ms`]. On rotation the
//! rolling history is pruned to [`Limits::keep_ms`] (a segment goes when its
//! successor started before the window began). An incident starts when a
//! recorded `show maps json` reply shows a map without a usable path, when
//! multipathd does not answer, on a critical map or `multipathd` issue, or
//! on an escalation: the rolling history moves into
//! `<dir>/incident-<wall>/rolling/`, writing continues there, and the
//! incident ends once every map is healthy, every issue is clear and
//! [`Limits::quiet_ms`] has passed since. Metadata events ([`RecorderEvent`]) ride the next data
//! record's `seq`; on channel close the leftovers get writer-consumed
//! `seq`s.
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

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use crate::driver::Recorder;
use crate::fencing::{Action, IssueLevel, MapConfig, Observation};

use super::format::{wall_now_rfc3339, wall_rfc3339_ms, Header, Record, RecordBody, RecorderEvent};
use super::retention::{list_segments, plan_cap_pruning, plan_healthy_pruning};

/// The name of the rolling-history directory inside the record directory.
const ROLLING_DIR: &str = "rolling";

/// How many records the driver side may hand to the writer thread before
/// records start being dropped: the channel bound that keeps a stalled
/// writer from delaying the polling loop.
const CHANNEL_CAPACITY: usize = 4096;

/// The message reported when the size cap cannot be satisfied and recording
/// stops.
const STOP_MSG: &str = "recording stopped: size cap reached";

/// The recorder's tunable limits: segment rotation, the retention window,
/// the incident quiet period and the error retry interval.
///
/// The clock is injected so the tests drive rotation, retention and retry
/// deterministically; the default is the real epoch-millisecond clock.
pub(crate) struct Limits {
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
enum Job {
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
struct Shared {
    /// The `seq` of the next record. Every record attempt consumes its
    /// number here, so a dropped record leaves a gap in the file's `seq`
    /// sequence instead of silently renumbering.
    next_seq: AtomicU64,
    /// Records the driver side could not queue because the writer could not
    /// keep up; the writer reports the running delta in `recorder` records.
    dropped_records: AtomicU64,
}

/// The currently open segment file and the writer's bookkeeping for it.
struct OpenSegment {
    /// The open file handle.
    file: File,
    /// The directory the segment lives in (for the target switch).
    dir: PathBuf,
    /// The segment size in bytes (the header record plus every record).
    size: u64,
    /// The clock value at the open (the age rotation's anchor).
    start_ms: u64,
}

/// The [`Recorder`] that writes records to a JSON Lines tree from a dedicated
/// writer thread.
///
/// Every record is handed to the writer thread with a single non-blocking
/// `try_send`: a full or dead channel drops the record and counts it instead
/// of ever blocking the polling loop. The writer thread owns the files and
/// writes the records in arrival order.
pub struct FileRecorder {
    /// The channel to the writer thread.
    tx: SyncSender<Job>,
    /// The shared seq and drop counters.
    shared: Arc<Shared>,
    /// The `seq` of the most recent observation record; the `action` records
    /// reference it. Starts at 0 (the header record) until the first
    /// observation is queued.
    last_observation_seq: AtomicU64,
}

impl FileRecorder {
    /// Starts recording into `dir` with the default limits and the status
    /// tracker as error reporter.
    ///
    /// `max_bytes` bounds the total recording size; the cap is enforced at
    /// every segment open (see [`Limits`]). `header` describes the run for
    /// replay.
    pub fn start(dir: &Path, max_bytes: u64, header: Header) -> io::Result<Self> {
        Self::start_impl(
            dir,
            max_bytes,
            header,
            None,
            Limits::default(),
            Some(status_reporter()),
        )
    }

    fn start_impl(
        dir: &Path,
        max_bytes: u64,
        header: Header,
        hook: Option<Arc<dyn Fn() + Send + Sync>>,
        limits: Limits,
        reporter: Option<Arc<dyn Fn(Option<String>) + Send + Sync>>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let rolling_dir = dir.join(ROLLING_DIR);
        std::fs::create_dir_all(&rolling_dir)?;
        std::fs::set_permissions(&rolling_dir, std::fs::Permissions::from_mode(0o700))?;

        let shared = Arc::new(Shared {
            next_seq: AtomicU64::new(1),
            dropped_records: AtomicU64::new(0),
        });
        let mut state = WriterState::new(
            dir.to_path_buf(),
            rolling_dir,
            max_bytes,
            header,
            limits,
            reporter,
            Arc::clone(&shared),
        );
        // The first segment is opened synchronously, and the size cap is
        // enforced before anything is recorded.
        state.ensure_open()?;

        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let writer_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("pve-san-fenced-record-writer".to_string())
            .spawn(move || {
                if let Some(hook) = hook {
                    hook();
                }
                writer_main(state, rx, writer_shared);
            })?;
        Ok(Self {
            tx,
            shared,
            last_observation_seq: AtomicU64::new(0),
        })
    }

    /// Queues one record: takes the next `seq`, hands it to the writer thread
    /// and counts the record as dropped when the channel is full or gone.
    /// Never blocks.
    fn push(&self, t_ms: u64, body: RecordBody) {
        let observation = matches!(body, RecordBody::Observation(_));
        let seq = self.shared.next_seq.fetch_add(1, Ordering::Relaxed);
        if observation {
            self.last_observation_seq.store(seq, Ordering::Relaxed);
        }
        let record = Record {
            seq,
            t_ms,
            wall: wall_now_rfc3339(),
            body,
        };
        if self.tx.try_send(Job::Record(record)).is_err() {
            self.shared.dropped_records.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Recorder for FileRecorder {
    fn maps_raw(&self, t_ms: u64, raw: &Result<String, String>) {
        self.push(t_ms, RecordBody::Maps { raw: raw.clone() });
    }

    fn config(&self, t_ms: u64, text: &str, maps: &BTreeMap<String, MapConfig>) {
        self.push(
            t_ms,
            RecordBody::Config {
                text: text.to_string(),
                maps: maps.clone(),
            },
        );
    }

    fn observation(&self, t_ms: u64, observation: &Observation) {
        self.push(t_ms, RecordBody::Observation(observation.clone()));
    }

    fn actions(&self, t_ms: u64, actions: &[Action]) {
        let observation_seq = self.last_observation_seq.load(Ordering::Relaxed);
        for action in actions {
            self.push(
                t_ms,
                RecordBody::Action {
                    observation_seq,
                    action: action.clone(),
                },
            );
        }
    }

    fn flush_before_escalation(&self, max_wait: Duration) {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if self.tx.try_send(Job::Sync { reply: reply_tx }).is_err() {
            // The channel is full: the escalation proceeds without waiting.
            return;
        }
        // The bounded wait: a stalled writer must never delay the escalation.
        let _ = reply_rx.recv_timeout(max_wait);
    }
}

/// The reporter that maps recorder errors onto the status tracker: an error
/// sets the `recorder` WARNING issue and the recorded last error, a recovery
/// clears both.
fn status_reporter() -> Arc<dyn Fn(Option<String>) + Send + Sync> {
    Arc::new(|msg: Option<String>| {
        let tracker = crate::status::get_status_tracker();
        match msg {
            Some(msg) => {
                tracker.set_recording_error(Some(msg.clone()));
                tracker.set_issue("recorder", crate::status::StatusLevel::Warning, msg);
            }
            None => {
                tracker.clear_issue("recorder");
                tracker.set_recording_error(None);
            }
        }
    })
}

/// The writer thread: writes the records in arrival order, flushes the
/// pending metadata events and acknowledges the sync requests.
fn writer_main(mut state: WriterState, rx: Receiver<Job>, shared: Arc<Shared>) {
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
struct WriterState {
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
    /// The incident issue keys currently tracked.
    issues: BTreeSet<String>,
    /// True while an incident is running.
    in_incident: bool,
    /// True while the last `show maps json` reply showed a map without a
    /// usable path, or multipathd did not answer.
    maps_unhealthy: bool,
    /// The `t_ms` of the last `ClearIssue` record, for the quiet window.
    last_clear_ms: Option<u64>,
    /// True while the size cap has stopped recording.
    stopped: bool,
    /// True while a write error has been reported (the recovery reports
    /// `None`).
    error_reported: bool,
    /// The earliest clock value at which a failed open or write is retried.
    backoff_until_ms: u64,
}

impl WriterState {
    fn new(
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
            issues: BTreeSet::new(),
            in_incident: false,
            maps_unhealthy: false,
            last_clear_ms: None,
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
            flush_pending(open, &mut self.pending, record.seq);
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
            flush_pending(open, &mut self.pending, record.seq);
        }

        // Write the record; a failed write reports the error and starts the
        // backoff (the record is lost).
        let write_error = match self.open.as_mut() {
            Some(open) => match write_line(&mut open.file, record) {
                Ok(bytes) => {
                    open.size += bytes;
                    None
                }
                Err(err) => Some(err),
            },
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

    /// Updates the incident state from the record: a maps reply with a dead
    /// map (or multipathd not answering), a critical map or `multipathd`
    /// issue, or an escalation starts an incident; it ends after the quiet
    /// window once every map is healthy and every issue is clear.
    fn note_record(&mut self, record: &Record) {
        if let RecordBody::Maps { raw } = &record.body {
            // The spec's rule: any map leaving Healthy (or multipathd not
            // answering) starts an incident; the core sets its CRITICAL map
            // issue only once the VMs are killed.
            let unhealthy = match raw {
                Ok(text) => match crate::fencing::parse_multipathd_response(text) {
                    Some(maps) => maps.iter().any(|map| crate::fencing::assess(map).dead),
                    None => true,
                },
                Err(_) => true,
            };
            if unhealthy && !self.in_incident {
                self.begin_incident(record);
            }
            if self.maps_unhealthy && !unhealthy && self.in_incident {
                self.last_clear_ms = Some(record.t_ms);
            }
            self.maps_unhealthy = unhealthy;
        }
        if let RecordBody::Action { action, .. } = &record.body {
            match action {
                Action::SetIssue { key, level, .. } => {
                    if *level == IssueLevel::Critical && is_incident_key(key) {
                        if !self.in_incident {
                            self.begin_incident(record);
                        }
                        self.issues.insert(key.clone());
                    }
                }
                Action::ClearIssue { key } => {
                    if self.in_incident {
                        self.issues.remove(key);
                        self.last_clear_ms = Some(record.t_ms);
                    }
                }
                Action::Escalate(_) => {
                    // The SysRq reset follows: the history must survive the
                    // reboot as an incident. Without a dead map or an issue
                    // (test mode) it ends after the quiet window.
                    if !self.in_incident {
                        self.begin_incident(record);
                        self.last_clear_ms = Some(record.t_ms);
                    }
                }
                Action::Kill { .. }
                | Action::CheckLiveness { .. }
                | Action::RunDiscovery
                | Action::Log { .. } => {}
            }
        }
        self.check_incident_end(record);
    }

    /// Ends the incident once every map is healthy, every tracked issue is
    /// clear and the quiet window has passed; the target switches back to the rolling directory.
    fn check_incident_end(&mut self, record: &Record) {
        if !self.in_incident || !self.issues.is_empty() || self.maps_unhealthy {
            return;
        }
        let Some(last_clear_ms) = self.last_clear_ms else {
            return;
        };
        if record.t_ms.saturating_sub(last_clear_ms) < self.limits.quiet_ms {
            return;
        }
        self.in_incident = false;
        self.last_clear_ms = None;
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
        self.in_incident = true;
        self.pending.push_back(RecorderEvent::IncidentStart {
            dir: incident_dir.display().to_string(),
        });
    }

    /// Opens the next segment in the target directory, enforcing the size cap
    /// first: when the tree is over the cap, the oldest incidents go first
    /// (only while a newer one remains), then the rolling history; the newest
    /// incident is never deleted and when even that does not fit, recording
    /// stops. Returns `Err` when the open failed or recording stopped.
    fn ensure_open(&mut self) -> io::Result<()> {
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
        match self.open_segment_file() {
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

    /// Opens a new segment file in the target directory and writes the header
    /// record (seq 0) as its first line.
    fn open_segment_file(&self) -> io::Result<OpenSegment> {
        let name = format!("segment-{}.jsonl", wall_rfc3339_ms((self.limits.clock)()));
        let path = self.target.join(name);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        let header_record = Record {
            seq: 0,
            t_ms: 0,
            wall: wall_now_rfc3339(),
            body: RecordBody::Header(self.header.clone()),
        };
        let size = write_line(&mut file, &header_record)?;
        Ok(OpenSegment {
            file,
            dir: self.target.clone(),
            size,
            start_ms: (self.limits.clock)(),
        })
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
            let _ = open.file.flush();
            let _ = open.file.sync_all();
        }
    }

    /// Flushes and fsyncs the open segment; the result acks a
    /// `flush_before_escalation` request.
    fn flush_open(&mut self) -> bool {
        match &mut self.open {
            Some(open) => open.file.flush().is_ok() && open.file.sync_all().is_ok(),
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
                if write_line(&mut open.file, &record).is_err() {
                    break;
                }
            }
            let _ = open.file.flush();
            let _ = open.file.sync_all();
        }
    }
}

/// True when the issue key belongs to the incident rule: a map (`map_*`) or
/// the multipathd daemon itself.
fn is_incident_key(key: &str) -> bool {
    key.starts_with("map_") || key == "multipathd"
}

/// Writes the pending metadata events into the open segment, each sharing the
/// record's `seq`; a failed write leaves the events queued for the next
/// record.
fn flush_pending(open: &mut OpenSegment, pending: &mut VecDeque<RecorderEvent>, seq: u64) {
    loop {
        let Some(event) = pending.front() else {
            return;
        };
        let record = Record {
            seq,
            t_ms: 0,
            wall: wall_now_rfc3339(),
            body: RecordBody::Recorder(event.clone()),
        };
        match write_line(&mut open.file, &record) {
            Ok(bytes) => {
                open.size += bytes;
                pending.pop_front();
            }
            Err(_) => return,
        }
    }
}

/// Serialises one record as one JSON line and appends it to `file`; returns
/// the number of bytes written.
fn write_line(file: &mut File, record: &Record) -> io::Result<u64> {
    let line = serde_json::to_string(record)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    writeln!(file, "{line}")?;
    Ok(line.len() as u64 + 1)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::record::retention::list_incidents;
    use serde_json::Value;

    /// The fake-clock anchor: 2026-12-09T12:00:00.000Z.
    const BASE_MS: u64 = 1_796_817_600_000;

    /// Every segment opens with a header record of this shape.
    fn header() -> Header {
        Header {
            format: super::super::format::FORMAT_VERSION,
            daemon_version: "0.4.0".into(),
            host: "pve-test".into(),
            options: crate::fencing::CoreOptions {
                poll_interval_ms: 5_000,
                max_failures: 3,
                kill_margin_ms: 15_000,
                kill_timeout_ms: 120_000,
            },
            sysrq_chars: "s,b".into(),
            test_mode: true,
            start_wall: "2026-12-09T12:00:00.000Z".into(),
        }
    }

    /// A fresh empty test directory.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pve-san-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A controllable clock: the closure returns the current value of the
    /// atomic, which the test advances to drive rotation and pruning.
    fn fake_clock(start_ms: u64) -> (Arc<AtomicU64>, Arc<dyn Fn() -> u64 + Send + Sync>) {
        let value = Arc::new(AtomicU64::new(start_ms));
        let clock: Arc<dyn Fn() -> u64 + Send + Sync> = {
            let value = Arc::clone(&value);
            Arc::new(move || value.load(Ordering::Relaxed))
        };
        (value, clock)
    }

    /// Collects the `seq`s of the data records (maps, config, observation or
    /// action) below `dir`, sorted: the writer writes in arrival order, but
    /// the directory listing order is not guaranteed.
    fn data_seqs(dir: &Path) -> Vec<u64> {
        let mut seqs = Vec::new();
        collect_data_seqs(dir, &mut seqs);
        seqs.sort_unstable();
        seqs
    }

    fn collect_data_seqs(dir: &Path, seqs: &mut Vec<u64>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if path.is_dir() {
                collect_data_seqs(&path, seqs);
            } else if name.starts_with("segment-") && name.ends_with(".jsonl") {
                collect_data_seqs_in_file(&path, seqs);
            }
        }
    }

    fn collect_data_seqs_in_file(path: &Path, seqs: &mut Vec<u64>) {
        let Ok(content) = std::fs::read_to_string(path) else {
            return;
        };
        for line in content.lines() {
            // Unparseable lines are skipped: the cap tests leave junk files
            // behind on purpose.
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let is_data = matches!(
                record.get("kind").and_then(Value::as_str),
                Some("maps" | "config" | "observation" | "action")
            );
            if is_data {
                if let Some(seq) = record.get("seq").and_then(Value::as_u64) {
                    seqs.push(seq);
                }
            }
        }
    }

    /// The segment files below `dir`, sorted by name.
    fn segment_files(dir: &Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        collect_segment_files(dir, &mut files);
        files.sort();
        files
    }

    fn collect_segment_files(dir: &Path, files: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if path.is_dir() {
                collect_segment_files(&path, files);
            } else if name.starts_with("segment-") && name.ends_with(".jsonl") {
                files.push(path);
            }
        }
    }

    /// Waits until the writer thread has written `expected` lines (headers,
    /// recorder events and data records alike) across all segment files.
    fn wait_for_records(dir: &Path, expected: usize) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let lines = collect_all_lines(dir);
            if lines.len() >= expected {
                return lines;
            }
            assert!(
                Instant::now() < deadline,
                "the writer thread did not write {expected} records in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn collect_all_lines(dir: &Path) -> Vec<Value> {
        let mut lines = Vec::new();
        collect_lines(dir, &mut lines);
        lines
    }

    fn collect_lines(dir: &Path, lines: &mut Vec<Value>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if path.is_dir() {
                collect_lines(&path, lines);
            } else if name.starts_with("segment-") && name.ends_with(".jsonl") {
                let Ok(content) = std::fs::read_to_string(&path) else {
                    continue;
                };
                for line in content.lines() {
                    if let Ok(value) = serde_json::from_str::<Value>(line) {
                        lines.push(value);
                    }
                }
            }
        }
    }

    /// The rolling directory of the single incident under `dir`.
    fn incident_rolling(dir: &Path) -> PathBuf {
        let incidents = list_incidents(dir);
        assert_eq!(incidents.len(), 1, "exactly one incident must exist");
        incidents[0].join("rolling")
    }

    /// Writes `size` bytes of non-JSON content (the cap planner counts bytes,
    /// the record parser skips them).
    fn junk_file(path: &Path, size: usize) {
        let mut content = vec![b'x'; size.saturating_sub(1)];
        content.push(b'\n');
        std::fs::write(path, content).unwrap();
    }

    /// Builds a record tree of `incidents` incidents (named oldest first) and
    /// one rolling segment, each file exactly 1000 bytes.
    fn build_cap_tree(dir: &Path, incidents: u8) {
        std::fs::create_dir_all(dir.join("rolling")).unwrap();
        junk_file(
            &dir.join("rolling/segment-2026-12-09T11:00:00.000Z.jsonl"),
            1_000,
        );
        for index in 0..incidents {
            let stamp = format!("2026-12-09T{:02}:00:00.000Z", 10 + index);
            std::fs::create_dir_all(dir.join(format!("incident-{stamp}"))).unwrap();
            junk_file(
                &dir.join(format!("incident-{stamp}"))
                    .join(format!("segment-{stamp}.jsonl")),
                1_000,
            );
        }
    }

    /// Test hook: parks the writer thread until released, so the channel
    /// fills up while the test drives records into it.
    #[derive(Default)]
    struct Gate(AtomicBool);

    impl Gate {
        fn park(&self) {
            while !self.0.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        fn release(&self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn writes_header_first_and_modes() {
        let dir = test_dir("record-modes");
        let recorder = FileRecorder::start_impl(
            &dir,
            256 * 1024 * 1024,
            header(),
            None,
            Limits::default(),
            None,
        )
        .unwrap();

        let mode = |path: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(&dir), 0o700, "the record directory must be mode 0700");
        assert_eq!(
            mode(&dir.join("rolling")),
            0o700,
            "the rolling directory must be mode 0700"
        );
        let segments = segment_files(&dir);
        assert_eq!(segments.len(), 1, "the first segment must exist");
        assert_eq!(
            mode(&segments[0]),
            0o600,
            "the segment file must be mode 0600"
        );

        let lines = wait_for_records(&dir, 1);
        assert_eq!(lines[0].get("kind"), Some(&Value::from("header")));
        assert_eq!(lines[0].get("seq"), Some(&Value::from(0)));

        recorder.observation(1_000, &Observation::DiscoveryDone);
        let lines = wait_for_records(&dir, 2);
        assert_eq!(lines[1].get("seq"), Some(&Value::from(1)));
        assert_eq!(lines[1].get("kind"), Some(&Value::from("observation")));
    }

    #[test]
    fn full_channel_drops_and_counts() {
        let dir = test_dir("record-drops");
        let gate = Arc::new(Gate::default());
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let gate = Arc::clone(&gate);
            Arc::new(move || gate.park())
        };
        // The writer thread parks before consuming anything: the bounded
        // channel fills up while the test drives records into it.
        let recorder = FileRecorder::start_impl(
            &dir,
            u64::MAX,
            header(),
            Some(hook),
            Limits::default(),
            None,
        )
        .unwrap();

        let total = 5_000;
        for t_ms in 0..total {
            recorder.observation(t_ms, &Observation::DiscoveryDone);
        }
        assert!(
            recorder.shared.dropped_records.load(Ordering::Relaxed) >= 904,
            "the driver side must count the records the full channel dropped"
        );
        gate.release();

        // The segment gets the header, the Dropped record and the 4096
        // records that made it into the channel.
        let lines = wait_for_records(&dir, 2 + CHANNEL_CAPACITY);
        assert_eq!(lines[0].get("kind"), Some(&Value::from("header")));
        let dropped = lines
            .iter()
            .find(|record| record.get("kind") == Some(&Value::from("recorder")))
            .expect("a recorder record with the dropped count");
        let count = dropped
            .get("event")
            .and_then(|event| event.get("Dropped"))
            .and_then(|dropped| dropped.get("count"))
            .and_then(Value::as_u64)
            .expect("the recorder record must carry the Dropped count");
        assert!(
            count >= 904,
            "the Dropped record must report the counted loss"
        );

        let observation_seqs: Vec<u64> = lines
            .iter()
            .filter(|record| record.get("kind") == Some(&Value::from("observation")))
            .filter_map(|record| record.get("seq").and_then(Value::as_u64))
            .collect();
        assert_eq!(observation_seqs.len(), CHANNEL_CAPACITY);
        assert_eq!(observation_seqs.first(), Some(&1));
        assert_eq!(
            observation_seqs.last(),
            Some(&(1 + CHANNEL_CAPACITY as u64 - 1))
        );
        let missing: u64 = (1..=total)
            .filter(|seq| !observation_seqs.contains(seq))
            .count() as u64;
        assert_eq!(missing, count, "the seq gaps must match the Dropped count");
    }

    #[test]
    fn rotates_by_size_and_age() {
        let (clock, limits_clock) = fake_clock(BASE_MS);
        let limits = Limits {
            segment_bytes: 100,
            segment_age_ms: 3_600_000,
            keep_ms: 100_000_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: limits_clock,
        };
        let dir = test_dir("record-rotation");
        let recorder =
            FileRecorder::start_impl(&dir, u64::MAX, header(), None, limits, None).unwrap();

        // Every record overflows the tiny size limit, so every record rotates
        // into a fresh segment; each record is processed fully (the sync
        // request is the barrier) before the clock moves on.
        for seq in 1..=9 {
            clock.fetch_add(1_000, Ordering::Relaxed);
            recorder.observation(1_000 * seq, &Observation::DiscoveryDone);
            recorder.flush_before_escalation(Duration::from_secs(10));
        }
        assert_eq!(
            data_seqs(&dir),
            (1..=9).collect::<Vec<_>>(),
            "every record must be written, once per segment"
        );
        assert_eq!(
            segment_files(&dir).len(),
            10,
            "size rotation must open a segment per record (the start segment holds only its header)"
        );

        // Age rotation with the size limit out of the way: one hour passes
        // between two records of a fresh recorder and the second open lands
        // in a new segment.
        let (age_clock, age_limits_clock) = fake_clock(BASE_MS);
        let age_limits = Limits {
            segment_bytes: 10 * 1024 * 1024,
            segment_age_ms: 3_600_000,
            keep_ms: 100_000_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: age_limits_clock,
        };
        let age_dir = test_dir("record-rotation-age");
        let age_recorder =
            FileRecorder::start_impl(&age_dir, u64::MAX, header(), None, age_limits, None).unwrap();
        age_clock.fetch_add(1_000, Ordering::Relaxed);
        age_recorder.observation(1_000, &Observation::DiscoveryDone);
        age_recorder.flush_before_escalation(Duration::from_secs(10));
        age_clock.fetch_add(3_600_000, Ordering::Relaxed);
        age_recorder.observation(2_000, &Observation::DiscoveryDone);
        age_recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(
            data_seqs(&age_dir),
            vec![1, 2],
            "the age-rotated record must be written too"
        );
        assert_eq!(
            segment_files(&age_dir).len(),
            2,
            "the age limit must open the next segment"
        );
    }

    #[test]
    fn healthy_history_is_bounded() {
        let (clock, limits_clock) = fake_clock(BASE_MS);
        let limits = Limits {
            segment_bytes: 100,
            segment_age_ms: 3_600_000,
            keep_ms: 4_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: limits_clock,
        };
        let dir = test_dir("record-healthy");
        let recorder =
            FileRecorder::start_impl(&dir, u64::MAX, header(), None, limits, None).unwrap();

        // Nine records at 1 s spacing rotate into segments S_1..S_10 (S_1
        // holds only its header); the end-based rule deletes S_j while
        // S_{j+1} started before the 4 s window, so only the segments
        // covering the window survive.
        for seq in 1..=9 {
            clock.fetch_add(1_000, Ordering::Relaxed);
            recorder.observation(1_000 * seq, &Observation::DiscoveryDone);
            recorder.flush_before_escalation(Duration::from_secs(10));
        }
        assert_eq!(
            data_seqs(&dir),
            vec![4, 5, 6, 7, 8, 9],
            "only the segments covering the retention window may survive"
        );
        assert_eq!(
            segment_files(&dir).len(),
            6,
            "the bounded history must hold exactly the window's segments"
        );
    }

    #[test]
    fn incident_moves_history_and_ends_after_quiet_time() {
        let (clock, limits_clock) = fake_clock(BASE_MS);
        let limits = Limits {
            segment_bytes: 100,
            segment_age_ms: 3_600_000,
            keep_ms: 100_000_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: limits_clock,
        };
        let dir = test_dir("record-incident");
        let recorder =
            FileRecorder::start_impl(&dir, u64::MAX, header(), None, limits, None).unwrap();

        // Three healthy records build the history that the incident moves.
        for seq in 1..=3 {
            clock.fetch_add(1_000, Ordering::Relaxed);
            recorder.observation(1_000 * seq, &Observation::DiscoveryDone);
            recorder.flush_before_escalation(Duration::from_secs(10));
            assert_eq!(data_seqs(&dir), (1..=seq).collect::<Vec<_>>());
        }

        // The first critical map issue starts the incident: the rolling
        // history moves with it and the incident's own history opens there.
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.actions(
            4_000,
            &[Action::SetIssue {
                key: "map_1".to_string(),
                level: IssueLevel::Critical,
                message: "queueing off".to_string(),
            }],
        );
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&dir), vec![1, 2, 3, 4]);
        assert_eq!(
            segment_files(&incident_rolling(&dir)).len(),
            5,
            "the rolling history must move into the incident"
        );

        // The clear is recorded; the incident ends only after the quiet
        // window has passed without any issue.
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.actions(
            5_000,
            &[Action::ClearIssue {
                key: "map_1".to_string(),
            }],
        );
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&dir), vec![1, 2, 3, 4, 5]);
        assert_eq!(segment_files(&incident_rolling(&dir)).len(), 6);

        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.observation(10_001, &Observation::DiscoveryDone);
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&dir), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(segment_files(&incident_rolling(&dir)).len(), 6);

        // The next record writes into the rolling directory again.
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.observation(11_000, &Observation::DiscoveryDone);
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&dir), vec![1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(
            data_seqs(&dir.join("rolling")),
            vec![6, 7],
            "writing must resume in the original rolling directory"
        );

        // Exactly one incident, named after its start time.
        let incidents = list_incidents(&dir);
        assert_eq!(incidents.len(), 1);
        assert!(incidents[0]
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("incident-")));
    }

    /// A `show maps json` reply with one map whose only path is `path_state`.
    fn maps_reply(path_state: &str) -> Result<String, String> {
        Ok(format!(
            r#"{{"major_version":0,"minor_version":1,"maps":[{{"name":"mpatha","uuid":"mpath-1","path_groups":[{{"dm_st":"active","paths":[{{"dm_st":"{path_state}"}}]}}]}}]}}"#
        ))
    }

    /// A recorder with a fake clock and a 5 s quiet window.
    fn incident_recorder(name: &str) -> (Arc<AtomicU64>, PathBuf, FileRecorder) {
        let (clock, limits_clock) = fake_clock(BASE_MS);
        let limits = Limits {
            segment_bytes: 1_000_000,
            segment_age_ms: 3_600_000,
            keep_ms: 100_000_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: limits_clock,
        };
        let dir = test_dir(name);
        let recorder =
            FileRecorder::start_impl(&dir, u64::MAX, header(), None, limits, None).unwrap();
        (clock, dir, recorder)
    }

    #[test]
    fn dead_map_reply_starts_incident_until_healthy_and_quiet() {
        // The spec's rule: an incident starts when any map leaves Healthy,
        // long before the core sets a CRITICAL issue (only after a kill).
        let (clock, dir, recorder) = incident_recorder("record-dead-map");
        recorder.maps_raw(1_000, &maps_reply("active"));
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert!(
            list_incidents(&dir).is_empty(),
            "a healthy reply is no incident"
        );

        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.maps_raw(2_000, &maps_reply("failed"));
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(
            list_incidents(&dir).len(),
            1,
            "a dead map starts an incident"
        );

        // Healthy again: the incident lasts for the quiet window.
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.maps_raw(3_000, &maps_reply("active"));
        recorder.maps_raw(7_999, &maps_reply("active"));
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&incident_rolling(&dir)), vec![1, 2, 3, 4]);

        recorder.maps_raw(8_000, &maps_reply("active"));
        recorder.maps_raw(9_000, &maps_reply("active"));
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(
            data_seqs(&dir.join("rolling")),
            vec![5, 6],
            "the incident must end after the quiet window"
        );
    }

    #[test]
    fn unreachable_multipathd_starts_incident() {
        let (_clock, dir, recorder) = incident_recorder("record-mpathd-down");
        recorder.maps_raw(1_000, &Err("connection refused".to_string()));
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(list_incidents(&dir).len(), 1);
    }

    #[test]
    fn escalation_starts_incident() {
        // A `queue` map escalates without a CRITICAL map issue; the reset
        // follows, so the history must be kept as an incident.
        let (_clock, dir, recorder) = incident_recorder("record-escalation");
        recorder.actions(
            1_000,
            &[Action::Escalate(
                crate::fencing::EscalationReason::QueuesForever {
                    map: "mpatha".to_string(),
                },
            )],
        );
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(list_incidents(&dir).len(), 1);
    }

    #[test]
    fn cap_deletes_oldest_incident_first() {
        let dir = test_dir("record-cap");
        // Three incidents (1000 bytes each) plus one rolling segment:
        // 4000 bytes, but the cap allows only 2500, so the two oldest
        // incidents go before the rolling history is touched.
        build_cap_tree(&dir, 3);

        let recorder =
            FileRecorder::start_impl(&dir, 2_500, header(), None, Limits::default(), None).unwrap();

        let incidents: Vec<PathBuf> = vec![
            dir.join("incident-2026-12-09T10:00:00.000Z"),
            dir.join("incident-2026-12-09T11:00:00.000Z"),
            dir.join("incident-2026-12-09T12:00:00.000Z"),
        ];
        assert!(!incidents[0].exists(), "the oldest incident must go first");
        assert!(
            !incidents[1].exists(),
            "the second-oldest incident must follow"
        );
        assert!(incidents[2].exists(), "the newest incident must survive");
        assert_eq!(segment_files(&dir.join("rolling")).len(), 2);

        // Recording continues under the cap: the next record lands.
        recorder.observation(1_000, &Observation::DiscoveryDone);
        wait_for_records(&dir, 2);
        assert_eq!(data_seqs(&dir), vec![1]);
    }

    #[test]
    fn cap_never_deletes_newest_incident() {
        let dir = test_dir("record-cap-stopped");
        // One incident and one rolling segment (4000 bytes), but the cap
        // only allows 1500: even the newest incident must not be deleted, so
        // recording stops instead.
        build_cap_tree(&dir, 1);

        let result = FileRecorder::start_impl(&dir, 1_500, header(), None, Limits::default(), None);
        assert!(
            result.is_err(),
            "recording must stop under an unsatisfiable cap"
        );
        assert!(
            dir.join("incident-2026-12-09T10:00:00.000Z").exists(),
            "the newest incident must never be deleted"
        );
        assert_eq!(segment_files(&dir.join("rolling")).len(), 1);
    }

    #[test]
    fn write_error_sets_warning_and_retries() {
        let (clock, limits_clock) = fake_clock(BASE_MS);
        let limits = Limits {
            segment_bytes: 100,
            segment_age_ms: 3_600_000,
            keep_ms: 100_000_000,
            quiet_ms: 5_000,
            retry_after_ms: 1_000,
            clock: limits_clock,
        };
        let dir = test_dir("record-write-error");
        // The error reports are captured through the reporter callback.
        let reports: Arc<std::sync::Mutex<Vec<Option<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let report: Arc<dyn Fn(Option<String>) + Send + Sync> = {
            let reports = Arc::clone(&reports);
            Arc::new(move |msg: Option<String>| reports.lock().unwrap().push(msg))
        };
        let recorder =
            FileRecorder::start_impl(&dir, u64::MAX, header(), None, limits, Some(report)).unwrap();

        // The first record lands (the rolling directory is writable).
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.observation(1_000, &Observation::DiscoveryDone);
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(data_seqs(&dir), vec![1]);

        // Block the next segment's path with a directory: the rotation's
        // open fails (also as root, which a read-only directory would not
        // stop), the failure is reported and the record is lost.
        clock.fetch_add(1_000, Ordering::Relaxed);
        let blocker = dir.join("rolling").join(format!(
            "segment-{}.jsonl",
            wall_rfc3339_ms(clock.load(Ordering::Relaxed))
        ));
        std::fs::create_dir(&blocker).unwrap();
        recorder.observation(2_000, &Observation::DiscoveryDone);
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(
            data_seqs(&dir),
            vec![1],
            "the record whose segment could not open must be lost"
        );
        assert!(
            reports
                .lock()
                .unwrap()
                .last()
                .is_some_and(|msg| msg.is_some()),
            "the failed open must be reported to the status tracker"
        );

        // Clear the path and let the backoff expire: the next record is
        // written to a new segment and the error report is cleared.
        std::fs::remove_dir(&blocker).unwrap();
        clock.fetch_add(1_000, Ordering::Relaxed);
        recorder.observation(3_000, &Observation::DiscoveryDone);
        recorder.flush_before_escalation(Duration::from_secs(10));
        assert_eq!(
            data_seqs(&dir),
            vec![1, 3],
            "the writer must retry with a new segment after the backoff"
        );
        assert_eq!(
            reports.lock().unwrap().last(),
            Some(&None),
            "the first success must clear the error report"
        );
    }

    #[test]
    fn flush_before_escalation_is_bounded() {
        let gate = Arc::new(Gate::default());
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let gate = Arc::clone(&gate);
            Arc::new(move || gate.park())
        };
        let dir = test_dir("record-flush");
        let recorder = FileRecorder::start_impl(
            &dir,
            u64::MAX,
            header(),
            Some(hook),
            Limits::default(),
            None,
        )
        .unwrap();

        recorder.observation(1_000, &Observation::DiscoveryDone);
        let started = Instant::now();
        recorder.flush_before_escalation(Duration::from_millis(300));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(1_000),
            "a stalled writer must release the escalation within the bound"
        );
        gate.release();
        wait_for_records(&dir, 2);
        assert!(data_seqs(&dir).contains(&1));
    }
}
