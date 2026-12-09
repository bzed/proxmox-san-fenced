//! Replay of the recorded iSCSI lab captures through the decision core.
//!
//! Every run of `test-data/captures/iscsi-lab-2026-12-07/` is replayed as
//! the observation stream the daemon would have produced: at `t = 0` the
//! merged multipathd config (`baseline/show_config_local.txt`) and the
//! discovery run (`baseline/pvesh_config_100.json`, `baseline/sys`,
//! `baseline/qemu_100_{pid,stat,cmdline}.txt` and the storage config
//! captured on the same lab on 2026-12-09), then one `Maps` observation per
//! `samples/show_maps_json/<seq>-<t_ms>.json` at its recorded timestamp. The
//! driver's `Kill`/`CheckLiveness` actions are
//! answered from the recorded kill timeline in `kill.json`: the pinned
//! instance is reported `Zombie` from `zombie_ms` on and `Gone` from
//! `gone_ms` on, or — when the capture has no `kill.json` — at the next poll
//! (the model assumes the kill lands one poll later; see the ERRATA entry for
//! this file).
//!
//! The replay helpers live in the library module
//! `pve_san_fenced::capture_replay` (outside `src/fencing/` on purpose: the
//! core tree must stay pure, no I/O, no clocks); the tests here only build
//! the capture paths and the expected action lists over its public API.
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

use std::path::{Path, PathBuf};

use libpve_san::{Discovery, ProtectedVm, QemuProcess, StorageDef};
use pve_san_fenced::capture_replay::{replay_capture, replay_observations, TimedObservation};
use pve_san_fenced::fencing::{Action, CoreOptions, Liveness, MultipathMap, Observation};
use pve_san_fenced::parse_multipathd_response;

/// The workspace root (the directory of this crate's `Cargo.toml`).
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// One capture run directory.
fn run_dir(name: &str) -> PathBuf {
    workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-07")
        .join(name)
}

/// The storage definitions of the iSCSI lab: the 2026-12-07 captures carry no
/// storage configuration, so the `/etc/pve/storage.cfg` captured on the same
/// lab on 2026-12-09 stands in for it (same anonymized names).
fn lab_storage() -> Vec<StorageDef> {
    let path = workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-09")
        .join("20261209T085942Z-fenced-all-paths-recover")
        .join("baseline")
        .join("storage_cfg.conf");
    let text = std::fs::read_to_string(&path).expect("the captured storage config reads");
    libpve_san::parse_storage_cfg(&text).expect("the captured storage config parses")
}

/// One `show maps json` sample file, parsed.
fn maps_from_file(path: &Path) -> Vec<MultipathMap> {
    let text = std::fs::read_to_string(path).expect("the sample file reads");
    parse_multipathd_response(&text).expect("the sample file parses")
}

/// The options of the replayed runs: one poll per second in the captures, a
/// kill after 6 dead polls, a 5 s margin past the queueing release and a 30 s
/// kill timeout (the recorded kill timelines fit the margin).
fn opts() -> CoreOptions {
    CoreOptions {
        poll_interval_ms: 5_000,
        max_failures: 6,
        kill_margin_ms: 5_000,
        kill_timeout_ms: 30_000,
    }
}

/// The `Kill`/`Escalate` actions of a replay, as (time, action) pairs.
fn fencing_actions(replay: &[(u64, Action)]) -> Vec<(u64, Action)> {
    replay
        .iter()
        .filter(|(_, action)| matches!(action, Action::Kill { .. } | Action::Escalate(_)))
        .cloned()
        .collect()
}

/// The `Kill`/`Escalate` actions of one run.
fn replay_run(name: &str) -> Vec<(u64, Action)> {
    fencing_actions(&replay_capture(&run_dir(name), &lab_storage(), opts()).unwrap())
}

#[test]
fn all_paths_recover_no_action() {
    // The map stays alive throughout: no debounce, no kill, no escalation.
    assert_eq!(replay_run("20261207T184735Z-all-paths-recover"), vec![]);
}

#[test]
fn all_paths_kill_off_kills_after_margin() {
    // Dead from the first sample (35_403, "1 sec" countdown); the queueing
    // releases at 96_404 ("off"), the kill fires at the first poll past the
    // 5 s margin: 101_404. The capture recorded the kill at 96_405 and the
    // process gone at 96_938, so the replay's liveness feedback lands at the
    // next poll (106_404).
    let actions = replay_run("20261207T184923Z-all-paths-kill-off");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![101_404]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn fail_all_paths_kills_after_debounce() {
    // Dead with "off" from the first dead sample (35_711): the kill fires at
    // the 6th dead poll, 40_711; no kill.json, so the feedback lands at the
    // next poll (45_711).
    let actions = replay_run("20261207T190022Z-fail-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![40_711]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn queue_kill_dead_escalates() {
    // Dead from the first sample (35_439) with the queueing "on" (forever):
    // the SysRq reset fires at the 6th dead poll, 40_440; no kill.
    let actions = replay_run("20261207T185605Z-queue-kill-dead");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Escalate(_)))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![40_440]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Kill { .. })),
        "no kill: {actions:?}"
    );
}

#[test]
fn unset_all_paths_kills() {
    // Dead from the first dead sample (35_905) with the queueing "-" and the
    // feature "0" (I/O released): the kill fires at the 7th dead poll, 41_904
    // (the 6th poll lands 1 ms short of the release + margin).
    let actions = replay_run("20261207T190544Z-unset-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![41_904]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn single_path_no_action() {
    // One path stays active throughout: never dead, no action.
    assert_eq!(replay_run("20261207T184548Z-single-path"), vec![]);
}

#[test]
fn paths_sequential_no_action() {
    // 16 dead polls (52_875 to 67_875) with the countdown "61 sec" down to
    // "55 sec": the map recovers before the config deadline (12 * 5 s + 5 s
    // margin = 65 s past 52_875), so the kill never fires.
    assert_eq!(replay_run("20261207T190225Z-paths-sequential"), vec![]);
}

#[test]
fn short_timeouts_fail_all_paths_kills() {
    // Dead with "off" from the first dead sample (26_475): the kill fires at
    // the 6th dead poll, 31_475.
    let actions = replay_run("20261207T203211Z-short-timeouts-fail-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![31_475]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn fc_pathless_and_expired_maps_kill() {
    // The synthetic sequence from the FC probe data, 5 s apart, each state
    // repeated until the debounce passes, VM 100 protected on mpatha:
    //   ok(0)        alive, "15 chk" countdown
    //   failing(5)   dead, "67 sec" countdown  -> dead poll 1
    //   failing(10)  dead, "66 sec"           -> dead poll 2, no kill
    //   failed(15)   dead, "off"              -> dead poll 3, release observed
    //   failed(20)   dead poll 4
    //   failed(25)   dead poll 5
    //   failed(30)   dead poll 6: the 5 s margin past 15_000 passed and the
    //                debounce passed -> kill at 30_000
    //   back(35)     active again: the fenced map re-arms
    let dir = workspace_root()
        .join("test-data")
        .join("multipathd")
        .join("show_maps_json");
    let sequence = [
        ("paths_disappear_ok.json", 0),
        ("paths_disappear_failing.json", 5_000),
        ("paths_disappear_failing.json", 10_000),
        ("paths_disappear_failed.json", 15_000),
        ("paths_disappear_failed.json", 20_000),
        ("paths_disappear_failed.json", 25_000),
        ("paths_disappear_failed.json", 30_000),
        ("paths_disappear_back.json", 35_000),
    ];
    let mut observations: Vec<TimedObservation> = Vec::new();
    observations.push(TimedObservation {
        t_ms: 0,
        observation: Observation::Discovery(Ok(Discovery {
            vms: vec![ProtectedVm {
                vmid: 100,
                name: "test-vm-001".to_string(),
                maps: ["mpatha".to_string()].into_iter().collect(),
                process: QemuProcess {
                    pid: 49687,
                    start_time: 375_344,
                },
            }],
            warnings: Vec::new(),
        })),
    });
    for (file, t_ms) in sequence {
        observations.push(TimedObservation {
            t_ms,
            observation: Observation::Maps(Ok(maps_from_file(&dir.join(file)))),
        });
    }

    // No kill.json: the model assumes the kill lands at the next poll, so
    // every check is answered `Gone` at its first poll.
    let actions = replay_observations(&observations, opts(), |_t_ms, _process| Liveness::Gone);

    let kills: Vec<u64> = actions
        .iter()
        .filter(|(_, action)| matches!(action, Action::Kill { .. }))
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(kills, vec![30_000]);
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}
