//! JSON Lines recording of the driver's observations and actions.
//!
//! The [`FileRecorder`] turns every input of the decision core and every
//! action it returned into one record per line, so an incident can be
//! analysed afterwards, replayed through the core as a regression test, and
//! anonymized into `test-data/` (the design lives in
//! `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! # Invariants
//!
//! - Recording never blocks or delays the polling loop: the driver side only
//!   does a `try_send` on a bounded channel; a full or stalled writer drops
//!   the record and counts it, and the count is reported in a `recorder`
//!   record. The worst case is therefore a dropped record, never a delayed
//!   or missed fence.
//! - Records are written by a single dedicated writer thread; the driver
//!   side never touches the files.
//! - The rolling history is a sequence of segment files that are appended
//!   while open and closed (never rewritten) afterwards, so a daemon restart
//!   keeps the previous recording instead of overwriting it.
//!
//! # On-disk format
//!
//! One JSON object per line ([`Record`]): `seq`, `t_ms`, `wall` and the
//! record body ([`RecordBody`]), whose variant is selected by the flat
//! `"kind"` field. Every segment opens with the header record (`kind:
//! "header"`, `seq: 0`) as its first line; the segments live in
//! `<dir>/rolling/` while healthy and move into `<dir>/incident-<wall>/`
//! when a map loses all paths, multipathd stops answering, a critical issue
//! is set or the daemon escalates (an incident, see [`FileRecorder`]).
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

mod format;
mod incident;
mod replay;
mod retention;
mod segment;
mod writer;
mod writer_thread;

pub use format::{wall_now_rfc3339, Header, Record, RecordBody, RecorderEvent, FORMAT_VERSION};
pub use replay::{read_recording, recording_from_capture, replay, Difference, ReplayResult};
pub use writer::FileRecorder;
