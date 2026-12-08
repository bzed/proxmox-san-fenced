//! The non-blocking [`FileRecorder`]: the [`Recorder`] implementation that
//! writes records to a JSON Lines file from a dedicated writer thread.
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
//! - The record file is created with mode 0600 and the directory with 0700
//!   (records contain VM names, WWIDs and host names).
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

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use crate::driver::Recorder;
use crate::fencing::{Action, MapConfig, Observation};

use super::format::{wall_now_rfc3339, Header, Record, RecordBody, RecorderEvent};

/// The record file inside the record directory.
const RECORD_FILE_NAME: &str = "records.jsonl";

/// How many records the driver side may hand to the writer thread before
/// records start being dropped: the channel bound that keeps a stalled
/// writer from delaying the polling loop.
const CHANNEL_CAPACITY: usize = 4096;

/// One message from the driver side to the writer thread.
enum Job {
    /// Append one ready record.
    Record(Record),
    /// Flush the OS buffers; the driver asks for this before a SysRq
    /// escalation so that the recorded decisions reach the page cache.
    Sync,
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

/// The [`Recorder`] that writes records to a JSON Lines file from a dedicated
/// writer thread.
///
/// Every record is handed to the writer thread with a single non-blocking
/// `try_send`: a full or dead channel drops the record and counts it instead
/// of ever blocking the polling loop. The writer thread owns the file and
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
    /// Starts recording into `dir`: creates the directory (mode 0700), opens
    /// the record file inside it (mode 0600, appended to) and writes the
    /// header record as the first line.
    ///
    /// `max_bytes` bounds the total recording size (enforced from Task 13
    /// on; currently recorded but not yet acted on). `header` describes the
    /// run for replay.
    pub fn start(dir: &Path, max_bytes: u64, header: Header) -> io::Result<Self> {
        Self::start_inner(dir, max_bytes, header, None)
    }

    fn start_inner(
        dir: &Path,
        max_bytes: u64,
        header: Header,
        writer_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        let path: PathBuf = dir.join(RECORD_FILE_NAME);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        // The header record is seq 0; the data records start at 1.
        let header_record = Record {
            seq: 0,
            t_ms: 0,
            wall: wall_now_rfc3339(),
            body: RecordBody::Header(header),
        };
        write_record(&mut file, &header_record)?;
        file.flush()?;

        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let shared = Arc::new(Shared {
            next_seq: AtomicU64::new(1),
            dropped_records: AtomicU64::new(0),
        });
        let writer_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("pve-san-fenced-record-writer".to_string())
            .spawn(move || writer_main(file, rx, writer_shared, writer_hook))?;
        // max_bytes is the size cap enforced from Task 13 on; recorded here so
        // the caller's value is not silently dropped.
        let _ = max_bytes;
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

    fn flush_before_escalation(&self, _max_wait: Duration) {
        // Never blocks: the Sync goes through the same try_send as the
        // records; if the channel is full, the escalation proceeds without
        // waiting (the bounded wait with escalation guarantee lands in
        // Task 13).
        let _ = self.tx.try_send(Job::Sync);
    }
}

/// The writer thread: writes the records in arrival order to the file.
fn writer_main(
    mut file: File,
    rx: Receiver<Job>,
    shared: Arc<Shared>,
    writer_hook: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    if let Some(hook) = writer_hook {
        hook();
    }
    loop {
        let job = match rx.recv() {
            Ok(job) => job,
            // All senders are gone and the backlog is drained: the last
            // chance to report the records the driver counted as dropped.
            Err(mpsc::RecvError) => {
                let dropped = shared.dropped_records.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let _ = write_record(
                        &mut file,
                        &Record {
                            seq: shared.next_seq.fetch_add(1, Ordering::Relaxed),
                            t_ms: 0,
                            wall: wall_now_rfc3339(),
                            body: RecordBody::Recorder(RecorderEvent::Dropped { count: dropped }),
                        },
                    );
                }
                break;
            }
        };
        match job {
            Job::Record(record) => {
                // Records arrived after dropped ones: report the count
                // before the record that got through.
                let dropped = shared.dropped_records.swap(0, Ordering::Relaxed);
                if dropped > 0 {
                    let _ = write_record(
                        &mut file,
                        &Record {
                            seq: shared.next_seq.fetch_add(1, Ordering::Relaxed),
                            t_ms: record.t_ms,
                            wall: record.wall.clone(),
                            body: RecordBody::Recorder(RecorderEvent::Dropped { count: dropped }),
                        },
                    );
                }
                write_record(&mut file, &record).ok();
            }
            Job::Sync => {
                let _ = file.flush();
            }
        }
    }
    let _ = file.flush();
}

/// Serialises one record as one JSON line and appends it to the file.
fn write_record<W: Write>(file: &mut W, record: &Record) -> io::Result<()> {
    if let Ok(line) = serde_json::to_string(record) {
        // A write error (disk full, read-only) costs the record; retry with a
        // new segment and the WARNING status issue land in Task 13.
        writeln!(file, "{line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;
    use serde_json::Value;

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
            start_wall: "2026-12-09T00:00:00.000Z".into(),
        }
    }

    /// Polls the record file until it holds `expected` records (complete
    /// lines only; a record is written with a single append).
    fn wait_for_records(path: &Path, expected: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let content = std::fs::read_to_string(path).unwrap_or_default();
            let lines: Vec<String> = content.lines().map(String::from).collect();
            if lines.len() >= expected {
                return lines;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the writer thread did not write {expected} records in time"
            );
            std::thread::sleep(Duration::from_millis(5));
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
        let recorder = FileRecorder::start(&dir, 256 * 1024 * 1024, header()).unwrap();

        let mode = |path: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777
        };
        assert_eq!(mode(&dir), 0o700, "record dir must be mode 0700");
        let path = dir.join(RECORD_FILE_NAME);
        assert_eq!(mode(&path), 0o600, "record file must be mode 0600");

        let lines = wait_for_records(&path, 1);
        let header: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(header["kind"], Value::from("header"));
        assert_eq!(header["seq"], Value::from(0));

        recorder.observation(0, &Observation::DiscoveryDone);
        let lines = wait_for_records(&path, 2);
        let observation: Value = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(observation["kind"], Value::from("observation"));
        assert_eq!(observation["seq"], Value::from(1));
    }

    #[test]
    fn full_channel_drops_and_counts() {
        let dir = test_dir("record-drops");
        let gate = Arc::new(Gate::default());
        let hook: Arc<dyn Fn() + Send + Sync> = {
            let gate = gate.clone();
            Arc::new(move || gate.park())
        };
        // The writer thread parks before consuming anything: the bounded
        // channel fills up while the test drives records into it.
        let recorder =
            FileRecorder::start_inner(&dir, 256 * 1024 * 1024, header(), Some(hook)).unwrap();

        let total = 5_000;
        for t_ms in 0..total {
            recorder.observation(t_ms, &Observation::DiscoveryDone);
        }
        assert!(
            recorder.shared.dropped_records.load(Ordering::Relaxed)
                >= total - CHANNEL_CAPACITY as u64,
            "the driver side must count the records the full channel dropped"
        );
        gate.release();

        // Wait for the whole backlog (plus the Dropped record) to land.
        let expected = 1 + 1 + CHANNEL_CAPACITY;
        let lines = wait_for_records(&path(&dir), expected);
        let records: Vec<Value> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0]["kind"], Value::from("header"));

        // The Dropped record reports the counted loss and the seq gap
        // matches it: the missing seqs are exactly the dropped records.
        let dropped = records
            .iter()
            .find(|record| record["kind"] == "recorder")
            .expect("a recorder record with the dropped count");
        let count = dropped["event"]["Dropped"]["count"].as_u64().unwrap();
        assert!(
            count >= total - CHANNEL_CAPACITY as u64,
            "the Dropped record must report the counted loss"
        );

        let observation_seqs: Vec<u64> = records
            .iter()
            .filter(|record| record["kind"] == "observation")
            .map(|record| record["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(observation_seqs.len(), CHANNEL_CAPACITY);
        // The first seq of the queue is 1 and the queue is complete up to
        // its capacity: everything beyond is what the drops consumed.
        assert_eq!(observation_seqs.first(), Some(&1));
        assert_eq!(
            observation_seqs.last(),
            Some(&(1 + CHANNEL_CAPACITY as u64 - 1))
        );
        let missing: u64 = (1 + CHANNEL_CAPACITY as u64..=total)
            .filter(|seq| !observation_seqs.contains(seq))
            .count() as u64;
        assert_eq!(missing, count, "the seq gaps must match the Dropped count");
    }

    fn path(dir: &Path) -> PathBuf {
        dir.join(RECORD_FILE_NAME)
    }
}
