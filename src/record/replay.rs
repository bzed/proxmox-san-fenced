//! Replay of a recording: the recorded observations of a [`FileRecorder`]
//! run are fed back through a fresh decision core and the regenerated
//! actions are compared against the recorded ones.
//!
//! [`read_recording`] rebuilds the record stream of a written recording,
//! [`replay`] feeds it through a fresh core and reports the first difference
//! against the recorded actions, and [`recording_from_capture`] converts a
//! `pve-san-capture` run into the record stream the other two consume.
//!
//! # Invariants
//!
//! - The replay feeds every observation record (in stream order) to a fresh
//!   core; the regenerated action list is therefore the same multiset as the
//!   recorded one when the core is deterministic. The comparison is
//!   multiset-based: the driver records the actions in execution order
//!   (first in, first out, with the feedback's actions queued behind the
//!   pending ones) while the replay collects them per fed observation.
//! - A `seq` gap marks the recording incomplete: the kind of the lost records
//!   is unknown, so the comparison result is only a lower bound. The
//!   comparison still runs and the difference is reported alongside the flag.
//! - The conversion mirrors the driver: it feeds the same observation stream
//!   (`Config`, `Discovery`, then one `Maps` reply per sample) and executes
//!   the returned actions FIFO with the same feedback loop, recording every
//!   fed observation and every executed action, so the replay of the
//!   converted stream reproduces its own decisions.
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

use std::cmp::Ordering;
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

use libpve_san::StorageDef;

use crate::capture_replay::{
    config_from_capture, discovery_from_capture, kill_report, liveness_state, sample_files,
    KillReport,
};
use crate::fencing::{
    parse_multipathd_response, Action, CoreOptions, FencingCore, KillOutcome, MapConfig,
    Observation,
};

use super::format::{wall_rfc3339_ms, Header, Record, RecordBody, FORMAT_VERSION};

/// The result of a replay: the regenerated decisions, the first difference
/// against the recorded actions (if any) and the incomplete flag.
#[derive(Debug)]
pub struct ReplayResult {
    /// The actions the replay regenerated, as `(t_ms, action)` pairs in feed
    /// order.
    pub actions: Vec<(u64, Action)>,
    /// The first difference between the recorded and the regenerated
    /// actions; `None` when both sides match.
    pub first_difference: Option<Difference>,
    /// Whether the recording lost records (a `seq` gap): the kind of the lost
    /// records is unknown, so the comparison result is only a lower bound.
    pub incomplete: bool,
}

/// The first difference between the recorded and the regenerated actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Difference {
    /// The recording contains an action the replay did not regenerate.
    Missing {
        /// The time of the recorded action.
        t_ms: u64,
        /// The recorded action.
        expected: Action,
    },
    /// The replay regenerated an action the recording does not contain.
    Unexpected {
        /// The time of the regenerated action.
        t_ms: u64,
        /// The regenerated action.
        got: Action,
    },
    /// The recorded and the regenerated action differ at the same position.
    Changed {
        /// The time of the recorded action.
        t_ms: u64,
        /// The recorded action.
        expected: Action,
        /// The regenerated action.
        got: Action,
    },
}

impl std::fmt::Display for Difference {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Difference::Missing { t_ms, expected } => {
                write!(f, "missing {expected:?} at {t_ms} ms")
            }
            Difference::Unexpected { t_ms, got } => {
                write!(f, "unexpected {got:?} at {t_ms} ms")
            }
            Difference::Changed {
                t_ms,
                expected,
                got,
            } => {
                write!(
                    f,
                    "changed at {t_ms} ms: expected {expected:?}, got {got:?}"
                )
            }
        }
    }
}

/// Reads every record of the recording below `dir`, in `seq` order.
///
/// The segment files are collected recursively (`rolling/` and every
/// `incident-*/rolling/`), parsed line by line and merged by their `seq`:
/// gaps are kept (they mark the dropped records) and the result is sorted by
/// `seq` so the feed order of the replay is the write order. The recording
/// must carry a header record; the format version is checked against
/// [`FORMAT_VERSION`].
pub fn read_recording(dir: &Path) -> Result<Vec<Record>, String> {
    let mut files = Vec::new();
    collect_segment_files(dir, &mut files);
    files.sort();

    let mut records: Vec<Record> = Vec::new();
    for path in &files {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        for (index, line) in content.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Record = serde_json::from_str(line)
                .map_err(|e| format!("{}:{}: {e}", path.display(), index + 1))?;
            records.push(record);
        }
    }
    match records
        .iter()
        .find(|record| matches!(record.body, RecordBody::Header(_)))
    {
        Some(Record {
            body: RecordBody::Header(header),
            ..
        }) if header.format != FORMAT_VERSION => {
            return Err(format!(
                "unsupported record format {} in {}",
                header.format,
                dir.display()
            ));
        }
        Some(_) => {}
        None => {
            return Err(format!("{} has no header record", dir.display()));
        }
    }
    records.sort_by_key(|record| record.seq);
    Ok(records)
}

/// Replays a recording through a fresh decision core.
///
/// The options come from the first header record of the recording, or from
/// `overrides` (which replaces them wholesale). Every record is fed in stream
/// order: `Maps` records are re-parsed from their raw reply (a parse failure
/// is fed as the error observation the driver would have produced), `Config`
/// records are fed as their stored maps (no re-parse), `Observation` records
/// are fed as-is, `Action` records only feed the expected side and `Recorder`
/// records are skipped. The regenerated actions are compared against the
/// recorded ones as multisets (see the module docs); a `seq` gap marks the
/// result [`ReplayResult::incomplete`].
pub fn replay(records: &[Record], overrides: Option<CoreOptions>) -> Result<ReplayResult, String> {
    let options = match overrides {
        Some(options) => options,
        None => records
            .iter()
            .find_map(|record| match &record.body {
                RecordBody::Header(header) => Some(header.options.clone()),
                _ => None,
            })
            .ok_or_else(|| "the recording has no header record".to_string())?,
    };

    let mut expected: Vec<(u64, Action)> = Vec::new();
    let mut got: Vec<(u64, Action)> = Vec::new();
    let mut core = FencingCore::new(options);
    for record in records {
        let observation = match &record.body {
            RecordBody::Header(header) => {
                if header.format != FORMAT_VERSION {
                    return Err(format!("unsupported record format {}", header.format));
                }
                continue;
            }
            RecordBody::Maps { raw } => match raw {
                Ok(text) => match parse_multipathd_response(text) {
                    Some(maps) => Observation::Maps(Ok(maps)),
                    None => Observation::Maps(Err("failed to parse multipathd response".into())),
                },
                Err(err) => Observation::Maps(Err(err.clone())),
            },
            RecordBody::Config { maps, .. } => Observation::Config(maps.clone()),
            RecordBody::Observation(observation) => observation.clone(),
            RecordBody::Action { action, .. } => {
                expected.push((record.t_ms, action.clone()));
                continue;
            }
            RecordBody::Recorder(_) => continue,
        };
        for action in core.step(record.t_ms, &observation) {
            got.push((record.t_ms, action));
        }
    }

    let first_difference = first_difference(&expected, &got);
    Ok(ReplayResult {
        actions: got,
        first_difference,
        incomplete: has_seq_gap(records),
    })
}

/// Builds the record stream of a `pve-san-capture` run.
///
/// The stream carries the same observation sequence the capture replay feeds
/// the core (`Config` and `Discovery` at `t = 0`, then one `Maps` reply per
/// sample at its recorded time), executed with the driver's FIFO execution
/// and feedback loop; every fed observation and every executed action is
/// recorded, so a replay of the converted stream reproduces the conversion's
/// own decisions. The header carries synthetic epoch-anchored walls (the
/// record times are the capture's `t_ms`), a `test_mode` header and the
/// caller's options.
pub fn recording_from_capture(
    run_dir: &Path,
    storage: &[StorageDef],
    options: CoreOptions,
) -> Result<Vec<Record>, String> {
    let (config, config_text) = config_from_capture(run_dir)?;
    let discovery = discovery_from_capture(run_dir, storage)?;
    let kill = kill_report(run_dir)?;

    let mut sink = RecordSink::new(&Header {
        format: FORMAT_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").into(),
        host: "pve-san-replay".into(),
        options: options.clone(),
        sysrq_chars: String::new(),
        test_mode: true,
        start_wall: wall_rfc3339_ms(0),
    });
    let mut core = FencingCore::new(options);

    sink.config(0, &config_text, &config);
    drive(&mut core, &mut sink, 0, &Observation::Config(config), &kill);
    sink.observation(0, &Observation::Discovery(Ok(discovery.clone())));
    drive(
        &mut core,
        &mut sink,
        0,
        &Observation::Discovery(Ok(discovery)),
        &kill,
    );
    for (t_ms, path) in sample_files(run_dir)? {
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        let maps = parse_multipathd_response(&text)
            .ok_or_else(|| format!("Failed to parse {}", path.display()))?;
        sink.maps_raw(t_ms, &Ok(text));
        drive(
            &mut core,
            &mut sink,
            t_ms,
            &Observation::Maps(Ok(maps)),
            &kill,
        );
    }
    Ok(sink.records)
}

/// The record sink of the conversion: accumulates the record stream with the
/// same `seq` and `last_observation_seq` semantics as `FileRecorder::push`.
///
/// It is a private struct with `&mut` methods (not a [`Recorder`]
/// implementation): the driver side of [`FileRecorder`] takes `&self` and
/// needs interior mutability, while the conversion owns one sink and can
/// hand it over mutably.
struct RecordSink {
    /// The records collected so far, in feed order.
    records: Vec<Record>,
    /// The `seq` of the next record.
    next_seq: u64,
    /// The `seq` of the most recent observation record; the `action` records
    /// reference it.
    last_observation_seq: u64,
}

impl RecordSink {
    fn new(header: &Header) -> Self {
        Self {
            records: vec![Record {
                seq: 0,
                t_ms: 0,
                wall: wall_rfc3339_ms(0),
                body: RecordBody::Header(header.clone()),
            }],
            next_seq: 1,
            last_observation_seq: 0,
        }
    }

    fn push(&mut self, t_ms: u64, body: RecordBody) {
        let observation = matches!(body, RecordBody::Observation(_));
        let seq = self.next_seq;
        self.next_seq += 1;
        if observation {
            self.last_observation_seq = seq;
        }
        self.records.push(Record {
            seq,
            t_ms,
            wall: wall_rfc3339_ms(t_ms),
            body,
        });
    }

    fn maps_raw(&mut self, t_ms: u64, raw: &Result<String, String>) {
        self.push(t_ms, RecordBody::Maps { raw: raw.clone() });
    }

    fn config(&mut self, t_ms: u64, text: &str, maps: &BTreeMap<String, MapConfig>) {
        self.push(
            t_ms,
            RecordBody::Config {
                text: text.to_string(),
                maps: maps.clone(),
            },
        );
    }

    fn observation(&mut self, t_ms: u64, observation: &Observation) {
        self.push(t_ms, RecordBody::Observation(observation.clone()));
    }

    fn actions(&mut self, t_ms: u64, action: &Action) {
        self.push(
            t_ms,
            RecordBody::Action {
                observation_seq: self.last_observation_seq,
                action: action.clone(),
            },
        );
    }
}

/// Feeds one observation to the core and executes the returned actions with
/// the driver's FIFO loop, recording every executed action and the feedback
/// observations of every `Kill`/`CheckLiveness`.
fn drive(
    core: &mut FencingCore,
    sink: &mut RecordSink,
    t_ms: u64,
    observation: &Observation,
    kill: &Option<KillReport>,
) {
    let mut pending: VecDeque<Action> = core.step(t_ms, observation).into();
    while let Some(action) = pending.pop_front() {
        sink.actions(t_ms, &action);
        let feedback = match &action {
            Action::Kill { vmid, process, .. } => Some(Observation::KillResult {
                vmid: *vmid,
                pid: process.pid,
                outcome: KillOutcome::Sent,
            }),
            Action::CheckLiveness { vmid, process } => Some(Observation::Liveness {
                vmid: *vmid,
                pid: process.pid,
                state: liveness_state(kill.as_ref(), t_ms),
            }),
            Action::RunDiscovery
            | Action::Escalate(_)
            | Action::Log { .. }
            | Action::SetIssue { .. }
            | Action::ClearIssue { .. } => None,
        };
        if let Some(feedback) = feedback {
            sink.observation(t_ms, &feedback);
            pending.extend(core.step(t_ms, &feedback));
        }
    }
}

/// True when the data records of the recording carry a `seq` gap: the data
/// records do not cover the sequence `[1, max]` exactly (the first data `seq`
/// is not 1, or two neighbours are not consecutive). `Recorder` events share
/// the `seq` of the data record they ride with, so they are not data records
/// here.
fn has_seq_gap(records: &[Record]) -> bool {
    let mut seqs: Vec<u64> = Vec::new();
    for record in records {
        let is_data = !matches!(record.body, RecordBody::Header(_) | RecordBody::Recorder(_));
        if is_data {
            seqs.push(record.seq);
        }
    }
    seqs.sort_unstable();
    !seqs.is_empty()
        && (seqs.first() != Some(&1) || seqs.windows(2).any(|window| window[1] != window[0] + 1))
}

/// The first difference between the recorded and the regenerated actions:
/// both sides are sorted by `(t_ms, action JSON)` (the driver records the
/// feedback's actions behind the pending ones while the replay collects them
/// per fed observation, so only the multiset is comparable) and compared
/// element-wise.
fn first_difference(expected: &[(u64, Action)], got: &[(u64, Action)]) -> Option<Difference> {
    let sort = |list: &[(u64, Action)]| {
        let mut sorted = list.to_vec();
        sorted.sort_by(|(t1, a1), (t2, a2)| {
            t1.cmp(t2).then_with(|| action_key(a1).cmp(&action_key(a2)))
        });
        sorted
    };
    let expected = sort(expected);
    let got = sort(got);
    for (expected, got) in expected.iter().zip(&got) {
        if expected != got {
            return Some(Difference::Changed {
                t_ms: expected.0,
                expected: expected.1.clone(),
                got: got.1.clone(),
            });
        }
    }
    match expected.len().cmp(&got.len()) {
        Ordering::Greater => Some(Difference::Missing {
            t_ms: expected[got.len()].0,
            expected: expected[got.len()].1.clone(),
        }),
        Ordering::Less => Some(Difference::Unexpected {
            t_ms: got[expected.len()].0,
            got: got[expected.len()].1.clone(),
        }),
        Ordering::Equal => None,
    }
}

/// The identity of one action for the comparison: its serialized form.
fn action_key(action: &Action) -> String {
    serde_json::to_string(action).expect("actions serialize")
}

/// Collects the `segment-*.jsonl` files below `dir` recursively.
fn collect_segment_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_segment_files(&path, files);
        } else if let Some(name) = entry.file_name().to_str() {
            if name.starts_with("segment-") && name.ends_with(".jsonl") {
                files.push(path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::driver::Recorder;
    use crate::fencing::testutil::{discovery_100, opts, reply};
    use crate::fencing::Liveness;
    use crate::record::FileRecorder;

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

    /// The header of a synthetic run: the test options, a synthetic start.
    fn header() -> Header {
        Header {
            format: FORMAT_VERSION,
            daemon_version: "0.4.0".into(),
            host: "pve-test".into(),
            options: opts(),
            sysrq_chars: "s,b".into(),
            test_mode: true,
            start_wall: wall_rfc3339_ms(0),
        }
    }

    /// One record of the synthetic stream.
    fn record(seq: u64, t_ms: u64, body: RecordBody) -> Record {
        Record {
            seq,
            t_ms,
            wall: wall_rfc3339_ms(t_ms),
            body,
        }
    }

    /// Drives one observation through the core, executing the returned
    /// actions FIFO (mirroring the driver) and recording every fed
    /// observation and every executed action, including the feedback loop.
    fn drive_for_test(
        recorder: &dyn Recorder,
        core: &mut crate::fencing::FencingCore,
        t_ms: u64,
        observation: &Observation,
    ) {
        recorder.observation(t_ms, observation);
        let mut pending: VecDeque<Action> = core.step(t_ms, observation).into();
        while let Some(action) = pending.pop_front() {
            recorder.actions(t_ms, std::slice::from_ref(&action));
            let feedback = match action {
                Action::Kill { vmid, process, .. } => Some(Observation::KillResult {
                    vmid,
                    pid: process.pid,
                    outcome: KillOutcome::Sent,
                }),
                Action::CheckLiveness { vmid, process } => Some(Observation::Liveness {
                    vmid,
                    pid: process.pid,
                    state: Liveness::Gone,
                }),
                Action::RunDiscovery
                | Action::Escalate(_)
                | Action::Log { .. }
                | Action::SetIssue { .. }
                | Action::ClearIssue { .. } => None,
            };
            if let Some(observation) = feedback {
                recorder.observation(t_ms, &observation);
                pending.extend(core.step(t_ms, &observation));
            }
        }
    }

    /// A synthetic run recorded through the real [`FileRecorder`]: the
    /// discovery of VM 100 on mpatha, then mpatha dead for six polls (the
    /// kill fires at the sixth one) and a `Gone` liveness answer.
    fn synthetic_run() -> Vec<Record> {
        let dir = test_dir("replay-roundtrip");
        let recorder = FileRecorder::start(&dir, 256 * 1024 * 1024, header()).unwrap();
        let mut core = crate::fencing::FencingCore::new(opts());
        drive_for_test(
            &recorder,
            &mut core,
            0,
            &Observation::Discovery(Ok(discovery_100())),
        );
        for t_ms in [5_000, 10_000, 15_000, 20_000, 25_000, 30_000] {
            drive_for_test(
                &recorder,
                &mut core,
                t_ms,
                &Observation::Maps(Ok(reply("mpatha"))),
            );
        }
        // The flush is the FIFO barrier: once it acks, every record is written.
        recorder.flush_before_escalation(std::time::Duration::from_secs(10));
        read_recording(&dir).unwrap()
    }

    #[test]
    fn round_trip_has_no_difference() {
        let records = synthetic_run();
        let result = replay(&records, None).expect("the recording replays");
        assert!(
            !result.incomplete,
            "the recorded stream must be complete: {:?}",
            result.first_difference
        );
        assert_eq!(result.first_difference, None, "records: {records:?}");
        // The synthetic stream kills VM 100 on mpatha at the sixth dead poll.
        assert!(
            result
                .actions
                .iter()
                .any(|(t, action)| *t == 30_000 && matches!(action, Action::Kill { vmid: 100, .. })),
            "the kill must fire at the sixth dead poll: {:?}",
            result.actions
        );
    }

    #[test]
    fn changed_option_differs_at_kill() {
        let records = synthetic_run();
        // The recorded run kills at the 6th dead poll (30 s: the debounce
        // needs 6 dead polls); with `max_failures` halved the kill fires at
        // the 3rd dead poll (15 s), so the regenerated actions differ from
        // the recorded ones at the kill.
        let changed = CoreOptions {
            max_failures: 3,
            ..opts()
        };
        let result = replay(&records, Some(changed)).expect("the recording replays");
        assert!(
            matches!(result.first_difference, Some(Difference::Changed { .. })),
            "the smaller max_failures must move the kill: {:?}",
            result.first_difference
        );
    }

    #[test]
    fn gap_on_observation_is_incomplete() {
        // A header plus observation records with seq 2, 3 missing: the
        // recording lost records, so the replay is incomplete.
        let complete = vec![
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
            record(
                2,
                10_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
        ];
        assert!(!replay(&complete, None).expect("replay").incomplete);

        let gapped = vec![
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
            record(
                4,
                20_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
        ];
        let result = replay(&gapped, None).expect("replay");
        assert!(result.incomplete, "the seq gap must mark the replay");
    }

    #[test]
    fn every_lab_capture_converts() {
        let storage_cfg = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-data")
            .join("captures")
            .join("iscsi-lab-2026-12-09")
            .join("20261209T085942Z-fenced-all-paths-recover")
            .join("baseline")
            .join("storage_cfg.conf");
        let storage = libpve_san::parse_storage_cfg(
            &std::fs::read_to_string(&storage_cfg).expect("the captured storage config reads"),
        )
        .expect("the captured storage config parses");

        let runs_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-data")
            .join("captures")
            .join("iscsi-lab-2026-12-07");
        let mut runs: Vec<PathBuf> = std::fs::read_dir(&runs_dir)
            .expect("the lab captures read")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        runs.sort();
        assert!(!runs.is_empty(), "the lab captures must exist");

        for run in &runs {
            let records = recording_from_capture(run, &storage, opts())
                .unwrap_or_else(|err| panic!("{}: {err}", run.display()));
            let result = replay(&records, None).expect("the converted stream replays");
            assert!(
                !result.incomplete,
                "{}: the converted stream must be complete",
                run.display()
            );
            assert_eq!(
                result.first_difference,
                None,
                "{}: the conversion must reproduce its own decisions",
                run.display()
            );
        }
    }
}
