//! One segment file of a recording: opening it with its header record,
//! appending records as JSON lines and closing it durably.
//!
//! Segment files are created with mode 0600 (records contain VM names, WWIDs
//! and host names) and are only ever appended to.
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
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::format::{wall_now_rfc3339, wall_rfc3339_ms, Header, Record, RecordBody, RecorderEvent};

/// An open segment file and the writer's bookkeeping for it.
pub(super) struct OpenSegment {
    /// The open file handle.
    file: File,
    /// The directory the segment lives in (for the target switch).
    pub(super) dir: PathBuf,
    /// The segment size in bytes (the header record plus every record).
    pub(super) size: u64,
    /// The clock value at the open (the age rotation's anchor).
    pub(super) start_ms: u64,
}

impl OpenSegment {
    /// Opens a new segment file `segment-<wall>.jsonl` in `dir`, named after
    /// the clock value `now_ms`, and writes the header record (`seq` 0) as its
    /// first line.
    pub(super) fn open(dir: &Path, header: &Header, now_ms: u64) -> io::Result<Self> {
        let path = dir.join(format!("segment-{}.jsonl", wall_rfc3339_ms(now_ms)));
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        let header_record = Record {
            seq: 0,
            t_ms: 0,
            wall: wall_now_rfc3339(),
            body: RecordBody::Header(header.clone()),
        };
        let size = write_line(&mut file, &header_record)?;
        Ok(Self {
            file,
            dir: dir.to_path_buf(),
            size,
            start_ms: now_ms,
        })
    }

    /// Appends one record as one JSON line and accounts for its size.
    pub(super) fn append(&mut self, record: &Record) -> io::Result<()> {
        self.size += write_line(&mut self.file, record)?;
        Ok(())
    }

    /// Writes the pending metadata events, each sharing `seq`; a failed
    /// write leaves the events queued for the next record.
    pub(super) fn flush_pending(&mut self, pending: &mut VecDeque<RecorderEvent>, seq: u64) {
        while let Some(event) = pending.front() {
            let record = Record {
                seq,
                t_ms: 0,
                wall: wall_now_rfc3339(),
                body: RecordBody::Recorder(event.clone()),
            };
            if self.append(&record).is_err() {
                return;
            }
            pending.pop_front();
        }
    }

    /// Flushes and fsyncs the segment; true when both succeeded.
    pub(super) fn sync(&mut self) -> bool {
        self.file.flush().is_ok() && self.file.sync_all().is_ok()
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
