//! End-to-end tests for the `pve-san-replay` CLI: exit codes of `run`,
//! the anonymized `export` tree and the `from-capture` conversion.
//!
//! The tests build synthetic record trees (header plus hand-crafted records)
//! for the exit-code cases, and convert a real lab capture for the export
//! case, so the anonymizer learns real-looking values and the leak check has
//! something to catch.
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
use std::path::{Path, PathBuf};
use std::process::Command;

use libpve_san::{parse_storage_cfg, QemuProcess};
use pve_san_fenced::fencing::{Action, CoreOptions, Observation};
use pve_san_fenced::record::{
    read_recording, recording_from_capture, Header, Record, RecordBody, FORMAT_VERSION,
};

/// The path of the CLI binary under test.
fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_pve-san-replay"))
}

/// The workspace root (the directory of this crate's parent's parent).
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A fresh empty test directory.
fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pve-san-replay-test-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The header of a synthetic recording.
fn header() -> Header {
    Header {
        format: FORMAT_VERSION,
        daemon_version: "0.4.0".into(),
        host: "pve-test".into(),
        options: CoreOptions {
            poll_interval_ms: 5_000,
            max_failures: 6,
            kill_margin_ms: 5_000,
            kill_timeout_ms: 30_000,
        },
        sysrq_chars: "s,b".into(),
        test_mode: true,
        start_wall: "1970-01-01T00:00:00.000Z".into(),
    }
}

/// One record of the synthetic stream.
fn record(seq: u64, t_ms: u64, body: RecordBody) -> Record {
    Record {
        seq,
        t_ms,
        wall: format!(
            "1970-01-01T00:{:02}:{:02}.000Z",
            t_ms / 60_000,
            (t_ms / 1_000) % 60
        ),
        body,
    }
}

/// Writes `records` into a single rolling segment under `dir`.
fn write_records_tree(dir: &Path, records: &[Record]) {
    let rolling = dir.join("rolling");
    std::fs::create_dir_all(&rolling).unwrap();
    let mut content = String::new();
    for record in records {
        content.push_str(&serde_json::to_string(record).unwrap());
        content.push('\n');
    }
    let name = format!("segment-{}.jsonl", records[0].wall);
    std::fs::write(rolling.join(name), content).unwrap();
}

/// Writes `records` into a single rolling segment under `dir`, renaming every
/// occurrence of the map name `from` to the site-chosen alias `to`. The
/// serialized JSON keeps its structure: the map name only ever sits inside a
/// JSON string (a value or an object key), so replacing its bytes is a valid
/// rename of the map everywhere the record references it.
fn write_renamed_tree(dir: &Path, records: &[Record], from: &str, to: &str) {
    let rolling = dir.join("rolling");
    std::fs::create_dir_all(&rolling).unwrap();
    let mut content = Vec::new();
    for record in records {
        let line = serde_json::to_vec(record).unwrap();
        let from = from.as_bytes();
        let to = to.as_bytes();
        let mut renamed = Vec::with_capacity(line.len());
        let mut i = 0;
        while i < line.len() {
            if line[i..].starts_with(from) {
                renamed.extend_from_slice(to);
                i += from.len();
            } else {
                renamed.push(line[i]);
                i += 1;
            }
        }
        content.extend_from_slice(&renamed);
        content.push(b'\n');
    }
    let name = format!("segment-{}.jsonl", records[0].wall);
    std::fs::write(rolling.join(name), content).unwrap();
}

/// The concatenated bytes of every file below `dir`: the bytes the export
/// wrote, for the leak assertion.
fn all_written_bytes(dir: &Path) -> Vec<u8> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                out.extend_from_slice(&std::fs::read(&path).unwrap());
            }
        }
    }
    out
}

/// The exit code of `pve-san-replay <args>`.
fn run_cli(args: &[&str]) -> i32 {
    let status = Command::new(bin())
        .args(args)
        .status()
        .expect("the CLI binary runs");
    status.code().unwrap_or(-1)
}

#[test]
fn run_exits_zero_for_a_clean_recording() {
    let dir = test_dir("run-clean");
    write_records_tree(
        &dir,
        &[
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
        ],
    );
    assert_eq!(run_cli(&["run", dir.to_str().unwrap()]), 0);
}

#[test]
fn run_exits_one_on_a_difference() {
    let dir = test_dir("run-difference");
    // An action record the recorded observations can never produce: the
    // comparison must report a difference.
    write_records_tree(
        &dir,
        &[
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Action {
                    observation_seq: 0,
                    action: Action::Kill {
                        vmid: 999,
                        process: QemuProcess {
                            pid: 4711,
                            start_time: 99,
                        },
                        map: "mpatha".into(),
                    },
                },
            ),
        ],
    );
    assert_eq!(run_cli(&["run", dir.to_str().unwrap()]), 1);
}

#[test]
fn run_exits_two_on_an_incomplete_recording() {
    let dir = test_dir("run-incomplete");
    // seq 3 is missing: the recording lost a record, so the replay is
    // incomplete and the exit code 2 takes priority over the difference.
    write_records_tree(
        &dir,
        &[
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Action {
                    observation_seq: 0,
                    action: Action::Kill {
                        vmid: 999,
                        process: QemuProcess {
                            pid: 4711,
                            start_time: 99,
                        },
                        map: "mpatha".into(),
                    },
                },
            ),
            record(
                2,
                10_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
            record(
                4,
                20_000,
                RecordBody::Observation(Observation::PidDir(BTreeMap::new())),
            ),
        ],
    );
    assert_eq!(run_cli(&["run", dir.to_str().unwrap()]), 2);
}

#[test]
fn run_set_implies_no_compare() {
    let dir = test_dir("run-set");
    write_records_tree(
        &dir,
        &[
            record(0, 0, RecordBody::Header(header())),
            record(
                1,
                5_000,
                RecordBody::Action {
                    observation_seq: 0,
                    action: Action::Kill {
                        vmid: 999,
                        process: QemuProcess {
                            pid: 4711,
                            start_time: 99,
                        },
                        map: "mpatha".into(),
                    },
                },
            ),
        ],
    );
    // --set replaces the recorded options, so the comparison would report a
    // difference; --set implies --no-compare and the run succeeds.
    assert_eq!(
        run_cli(&["run", dir.to_str().unwrap(), "--set", "kill_margin=60"]),
        0
    );
}

#[test]
fn export_anonymizes_and_replays() {
    let temp = test_dir("export");
    let storage = parse_storage_cfg(
        &std::fs::read_to_string(
            workspace_root()
                .join("test-data")
                .join("captures")
                .join("iscsi-lab-2026-12-09")
                .join("20261209T085942Z-fenced-all-paths-recover")
                .join("baseline")
                .join("storage_cfg.conf"),
        )
        .unwrap(),
    )
    .unwrap();
    let run = workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-07")
        .join("20261207T184923Z-all-paths-kill-off");
    let mut records =
        recording_from_capture(&run, &storage, header().options).expect("the capture converts");

    // Inject realistic values the export must learn and replace: the host
    // name in the header and a WWID in the first Maps record's raw reply.
    if let RecordBody::Header(h) = &mut records[0].body {
        h.host = "san-lab-node-01".into();
    }
    for record in &mut records {
        if let RecordBody::Maps { raw: Ok(text), .. } = &mut record.body {
            let mut value: serde_json::Value = serde_json::from_str(text).unwrap();
            value["maps"][0]["uuid"] = serde_json::json!("3600508b40000123456789abcdef01");
            *text = serde_json::to_string(&value).unwrap();
            break;
        }
    }

    let record_dir = temp.join("rec");
    write_records_tree(&record_dir, &records);
    let out = temp.join("out");
    assert_eq!(
        run_cli(&[
            "export",
            record_dir.to_str().unwrap(),
            out.to_str().unwrap()
        ]),
        0
    );

    // The exported tree must not contain the injected real values, and it
    // must replay with its own recorded decisions.
    let exported = std::fs::read_to_string(
        out.join("rolling")
            .join(format!("segment-{}.jsonl", records[0].wall)),
    )
    .expect("the exported segment reads");
    assert!(!exported.contains("san-lab-node-01"), "the host leaked");
    assert!(
        !exported.contains("3600508b40000123456789abcdef01"),
        "the WWID leaked"
    );
    // The README stub carries the anonymized header, never the real host.
    let readme = std::fs::read_to_string(out.join("README.md")).expect("the README reads");
    assert!(
        readme.contains("pve-san-replay export"),
        "the README is a stub"
    );
    assert!(
        !readme.contains("san-lab-node-01"),
        "the README leaks the host"
    );
    assert_eq!(run_cli(&["run", out.to_str().unwrap()]), 0);
}

#[test]
fn export_rewrites_map_aliases() {
    let temp = test_dir("export-alias");
    let storage = parse_storage_cfg(
        &std::fs::read_to_string(
            workspace_root()
                .join("test-data")
                .join("captures")
                .join("iscsi-lab-2026-12-09")
                .join("20261209T085942Z-fenced-all-paths-recover")
                .join("baseline")
                .join("storage_cfg.conf"),
        )
        .unwrap(),
    )
    .unwrap();
    let run = workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-07")
        .join("20261207T184923Z-all-paths-kill-off");
    let records =
        recording_from_capture(&run, &storage, header().options).expect("the capture converts");

    // The site chose a customer-naming alias for the map `mpatha`: every
    // record that references the map (the raw Maps reply, the config record,
    // the discovery, the actions and their `map_`/`config_` issue keys)
    // carries the alias, and the export must replace it everywhere so no
    // site-chosen name is published.
    const ALIAS: &str = "db_customerX_lun3";
    let record_dir = temp.join("rec");
    write_renamed_tree(&record_dir, &records, "mpatha", ALIAS);
    let out = temp.join("out");
    assert_eq!(
        run_cli(&[
            "export",
            record_dir.to_str().unwrap(),
            out.to_str().unwrap()
        ]),
        0
    );

    // The alias is absent from every written byte ...
    let written = String::from_utf8(all_written_bytes(&out)).expect("the export is UTF-8");
    assert!(!written.contains(ALIAS), "the alias leaked into the export");
    // ... and the exported tree replays with its own recorded decisions: the
    // issue keys and messages were rewritten consistently, so the regenerated
    // actions match the recorded ones.
    assert_eq!(run_cli(&["run", out.to_str().unwrap()]), 0);
}

#[test]
fn from_capture_writes_a_replayable_tree() {
    let temp = test_dir("from-capture");
    let storage = workspace_root()
        .join("libpve-san")
        .join("tests")
        .join("fixtures")
        .join("storage-lab.json");
    let run = workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-07")
        .join("20261207T184923Z-all-paths-kill-off");
    let out = temp.join("rec");
    assert_eq!(
        run_cli(&[
            "from-capture",
            run.to_str().unwrap(),
            out.to_str().unwrap(),
            "--storage",
            storage.to_str().unwrap(),
        ]),
        0
    );

    // The written tree must carry the header first and replay cleanly.
    let records = read_recording(&out).expect("the converted tree reads");
    assert!(matches!(records[0].body, RecordBody::Header(_)));
    assert_eq!(run_cli(&["run", out.to_str().unwrap()]), 0);
}
