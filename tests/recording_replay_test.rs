//! Replay of the anonymized `pve-san-fenced` lab recordings.
//!
//! Every directory of `test-data/recordings/iscsi-lab-2026-12-09/` is a
//! `pve-san-replay export` of a recording the 0.4.0 daemon wrote on the
//! iSCSI lab (`lab/iscsi-multipath/run-scenario.sh` scenarios 16-21);
//! `test-data/recordings/fcoe-lab-2026-12-11/` holds one recording of the
//! same lab on the FCoE transport, where the path devices are removed by
//! `dev_loss_tmo` while the map is dead. The `2026-12-12` sets
//! (`fcoe-lab-2026-12-12/`, `iscsi-lab-2026-12-12/`) are recordings of the
//! 0.5.0 daemon, whose config records carry the transport and the runtime
//! `path_timeouts`; they also pin the config policy findings. Each
//! test reads the recording, replays its observations through a fresh
//! decision core with the recorded options, and checks that
//!
//! - the regenerated actions match the recorded ones (no difference),
//! - the recording is complete (no `seq` gap), and
//! - the fencing decisions are the ones the scenario expects (the `Kill` and
//!   `Escalate` actions, with their time relative to the recording start).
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

use std::path::PathBuf;

use pve_san_fenced::fencing::{Action, EscalationReason, IssueLevel};
use pve_san_fenced::record::{read_recording, replay, Difference, ReplayResult};

/// One recording directory: `<session>/<run>` below `test-data/recordings/`.
fn recording_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("test-data")
        .join("recordings")
        .join(name)
}

/// The fencing decisions of one recording: the regenerated `Kill` and
/// `Escalate` actions as (vmid or map, action kind) pairs, after checking
/// that the replay reproduces the recorded actions of a complete recording.
fn fencing_decisions(name: &str) -> Vec<String> {
    let records = read_recording(&recording_dir(name)).expect("the recording reads");
    let result = replay(&records, /*overrides*/ None).expect("the recording replays");
    assert_eq!(result.first_difference, None, "{name}: replay differs");
    assert!(!result.incomplete, "{name}: the recording has a seq gap");
    decisions(&result)
}

/// The regenerated `Kill` and `Escalate` actions of a replay as (vmid or
/// map, action kind) pairs.
fn decisions(result: &ReplayResult) -> Vec<String> {
    result
        .actions
        .iter()
        .filter_map(|(_, action)| match action {
            Action::Kill { vmid, map, .. } => Some(format!("kill VM {vmid} on {map}")),
            Action::Escalate(EscalationReason::QueuesForever { map }) => {
                Some(format!("escalate: {map} queues forever"))
            }
            Action::Escalate(reason) => Some(format!("escalate: {reason:?}")),
            Action::Log { .. }
            | Action::SetIssue { .. }
            | Action::ClearIssue { .. }
            | Action::CheckLiveness { .. }
            | Action::RunDiscovery => None,
        })
        .collect()
}

#[test]
fn fenced_all_paths_kill_off_kills_the_vm_once() {
    // no_path_retry 12: the map queues for 60 s, then the daemon (live mode)
    // kills the test VM once and verifies it is gone; no escalation.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T084737Z-fenced-all-paths-kill-off"),
        vec!["kill VM 100 on mpatha".to_string()]
    );
}

#[test]
fn fenced_fail_all_paths_kills_the_vm_once() {
    // no_path_retry fail: I/O errors at once, the kill follows the debounce;
    // the map recovers afterwards without a second kill.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T085241Z-fenced-fail-all-paths"),
        vec!["kill VM 100 on mpatha".to_string()]
    );
}

#[test]
fn fenced_queue_kill_dead_escalates() {
    // no_path_retry queue (test mode): the map queues forever, no kill can
    // succeed, the daemon escalates instead of killing.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T085625Z-fenced-queue-kill-dead"),
        vec!["escalate: mpatha queues forever".to_string()]
    );
}

#[test]
fn fenced_all_paths_recover_takes_no_action() {
    // The paths come back after 25 s, before the debounce and the queueing
    // end: no kill, no escalation.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T085942Z-fenced-all-paths-recover"),
        Vec::<String>::new()
    );
}

#[test]
fn fenced_pr1_all_paths_kill_off_kills_the_vm_once() {
    // The PR #1 multipath.conf (no_path_retry 15, dev_loss_tmo 30,
    // fast_io_fail_tmo 5): the map queues for 75 s, then the daemon kills
    // the test VM once; no escalation.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T091940Z-fenced-pr1-all-paths-kill-off"),
        vec!["kill VM 100 on mpatha".to_string()]
    );
}

#[test]
fn fenced_pr1_all_paths_recover_takes_no_action() {
    // The PR #1 multipath.conf with the paths back after 25 s, inside the
    // 75 s queueing window: no kill, no escalation.
    assert_eq!(
        fencing_decisions("iscsi-lab-2026-12-09/20261209T092439Z-fenced-pr1-all-paths-recover"),
        Vec::<String>::new()
    );
}

#[test]
fn fcoe_pr1_all_paths_kill_off_kills_the_vm_once() {
    // FCoE, the PR #1 multipath.conf: multipathd raises the rport
    // dev_loss_tmo to 81 s, so the path devices are removed around the end
    // of the 75 s queueing; the daemon still kills the test VM once after
    // queueing ended, no escalation.
    assert_eq!(
        fencing_decisions("fcoe-lab-2026-12-11/20261211T174609Z-fenced-pr1-all-paths-kill-off"),
        vec!["kill VM 100 on mpatha".to_string()]
    );
}

/// The config policy findings and Info log lines of one recording, as
/// regenerated by the replay: `SetIssue` of `config_*` keys and `Log` actions
/// that are not the recovery line, with their level and message.
fn config_findings(name: &str) -> Vec<(IssueLevel, String)> {
    let records = read_recording(&recording_dir(name)).expect("the recording reads");
    let result = replay(&records, /*overrides*/ None).expect("the recording replays");
    result
        .actions
        .iter()
        .filter_map(|(_, action)| match action {
            Action::SetIssue {
                key,
                level,
                message,
            } if key.starts_with("config_") => Some((*level, message.clone())),
            Action::Log { level, message } if !message.ends_with("recovered") => {
                Some((*level, message.clone()))
            }
            Action::SetIssue { .. }
            | Action::Log { .. }
            | Action::ClearIssue { .. }
            | Action::Kill { .. }
            | Action::CheckLiveness { .. }
            | Action::RunDiscovery
            | Action::Escalate(_) => None,
        })
        .collect()
}

#[test]
fn fcoe_2026_12_12_pr1_kills_the_vm_once_without_findings() {
    // The 0.5.0 daemon on FCoE with the PR #1 config: rport dev_loss_tmo 81,
    // fast_io_fail_tmo 5 are fine, the kill follows the end of the queueing.
    // The later config records of the map without paths (`##`) must not
    // change that.
    let name = "fcoe-lab-2026-12-12/20261212T004300Z-fenced-pr1-all-paths-kill-off";
    assert_eq!(
        fencing_decisions(name),
        vec!["kill VM 100 on mpatha".to_string()]
    );
    assert_eq!(config_findings(name), Vec::new());
}

#[test]
fn fcoe_dev_loss_infinity_kills_once_and_warns() {
    // dev_loss_tmo infinity with fast_io_fail_tmo 5: the paths fail and the
    // kill happens, but the dead path devices are never removed. The 0.5.0
    // daemon that wrote the recording logged one Info line; the policy now
    // raises a WARNING instead, which is the only difference of the replay.
    let name = "fcoe-lab-2026-12-12/20261212T004744Z-fenced-pr1-dlt-infinity-all-paths-240s";
    let records = read_recording(&recording_dir(name)).expect("the recording reads");
    let result = replay(&records, /*overrides*/ None).expect("the recording replays");
    let warning = "map mpatha: dev_loss_tmo is infinity on rport-6:0-0, rport-7:0-0: dead path devices are never removed, use a finite dev_loss_tmo";
    assert_eq!(
        result.first_difference,
        Some(Difference::Changed {
            t_ms: 0,
            expected: Action::Log {
                level: IssueLevel::Info,
                message: "map mpatha: dev_loss_tmo infinity, dead path devices are never removed (harmless while fast_io_fail_tmo is active)".to_string(),
            },
            got: Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: warning.to_string(),
            },
        })
    );
    assert!(!result.incomplete, "{name}: the recording has a seq gap");
    assert_eq!(
        decisions(&result),
        vec!["kill VM 100 on mpatha".to_string()]
    );
    assert_eq!(
        config_findings(name),
        vec![(IssueLevel::Warning, warning.to_string())]
    );
}

#[test]
fn fcoe_fast_io_fail_off_fences_nothing_and_is_critical_from_the_start() {
    // fast_io_fail_tmo off: the paths never fail during the 300 s cut, the
    // map never goes dead, nothing is fenced; the daemon says CRITICAL.
    let name = "fcoe-lab-2026-12-12/20261212T005358Z-fenced-pr1-ffio-off-all-paths-300s";
    assert_eq!(fencing_decisions(name), Vec::<String>::new());
    assert_eq!(
        config_findings(name),
        vec![(
            IssueLevel::Critical,
            "map mpatha: fast_io_fail_tmo is off on rport-6:0-0, rport-7:0-0: paths never fail while the link is down, no fencing until dev_loss_tmo expires"
                .to_string()
        )]
    );
}

#[test]
fn iscsi_nop_out_off_kills_once_and_warns_from_the_start() {
    // iSCSI with NOP-Out disabled: detection is slower, fencing still works.
    let name = "iscsi-lab-2026-12-12/20261212T010534Z-fenced-iscsi-noop-off-all-paths-300s";
    assert_eq!(
        fencing_decisions(name),
        vec!["kill VM 100 on mpatha".to_string()]
    );
    assert_eq!(
        config_findings(name),
        vec![(
            IssueLevel::Warning,
            "map mpatha: iSCSI NOP-Out disabled on session5, session6: slow path failure detection"
                .to_string()
        )]
    );
}
