//! The input and output types of the pure fencing decision core.
//!
//! Everything the core consumes is an [`Observation`] and everything it
//! returns is a list of [`Action`]s; both sides are plain serializable data so
//! a run can be recorded and replayed without a second schema (see
//! `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! # Invariants
//!
//! - Pure data: no I/O, no clocks, no globals. `step` derives the actions
//!   solely from the option tuple, the observations fed so far and the
//!   supplied `now_ms`.
//! - Incomplete or failed observations never fence on their own: a `Maps`
//!   error stops the evaluation for that poll, a failed `Maps` reply of a
//!   map is not treated as vanished, and a discovery error keeps the last
//!   successful discovery.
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

use libpve_san::{Discovery, QemuProcess};
use serde::{Deserialize, Serialize};

use super::map::MultipathMap;
use super::timeouts::DEFAULT_POLLING_INTERVAL_S;

/// The effective runtime options of the decision core.
///
/// All values are in milliseconds; `poll_interval_ms` is the fence polling
/// period.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreOptions {
    /// Interval between two `show maps json` polls.
    pub poll_interval_ms: u64,
    /// Number of consecutive dead polls before a kill may fire.
    pub max_failures: u64,
    /// Time the map must have stayed in `queueing "off"` before the kill
    /// fires; lets the EIO propagate to the guest.
    pub kill_margin_ms: u64,
    /// How long a killed VM may stay (or keep being checked) before the
    /// fencing action escalates to a SysRq reset.
    pub kill_timeout_ms: u64,
}

/// The transport a map's path devices run over, derived from the sysfs
/// symlinks of the map's slaves (`/rport-H:B-R/` names FC, `/sessionN/`
/// names iSCSI).
///
/// The trigger uses `Fc` and `Iscsi` (a ZFS filesystem is not an FC path,
/// only iSCSI maps are); the config policy selects the timeout rules per
/// transport, `Other` is anything not recognised.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Transport {
    /// A Fibre Channel map.
    Fc,
    /// An iSCSI map.
    Iscsi,
    /// Some other or unknown transport.
    Other,
}

/// The merged multipathd configuration of one map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MapConfig {
    /// The map name this config belongs to.
    pub name: String,
    /// The merged `no_path_retry` value (`"<n>"`, `"fail"`, `"queue"`);
    /// `None` when it is not set or could not be interpreted.
    pub no_path_retry: Option<String>,
    /// The configured `polling_interval` in seconds; `None` when unset.
    pub polling_interval_s: Option<u64>,
    /// The merged `dev_loss_tmo` value.
    pub dev_loss_tmo: Option<String>,
    /// The merged `fast_io_fail_tmo` value.
    pub fast_io_fail_tmo: Option<String>,
    /// Whether multipathd should queue I/O when it is not running.
    pub queue_without_daemon: Option<bool>,
    /// The transport of the map.
    pub transport: Transport,
    /// The runtime transport timeouts read from sysfs, one entry per FC
    /// rport or iSCSI session behind the map. Empty when they are unknown
    /// (no sysfs, a recording made before this field existed).
    #[serde(default)]
    pub path_timeouts: Vec<PathTimeouts>,
}

/// The runtime timeouts of one transport endpoint behind a map, as the raw
/// sysfs attribute strings (`None` when the attribute could not be read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathTimeouts {
    /// An FC remote port (`/sys/class/fc_remote_ports/<rport>`).
    FcRport {
        /// The rport name, e.g. `rport-6:0-0`.
        rport: String,
        /// The `port_state` attribute, e.g. `Online` or `Blocked`.
        port_state: Option<String>,
        /// The `dev_loss_tmo` attribute (`4294967295` is infinity).
        dev_loss_tmo: Option<String>,
        /// The `fast_io_fail_tmo` attribute (`off` when disabled).
        fast_io_fail_tmo: Option<String>,
    },
    /// An iSCSI session (`/sys/class/iscsi_session/<session>`) with the
    /// NOP-Out timeouts of its connection.
    IscsiSession {
        /// The session name, e.g. `session2`.
        session: String,
        /// The `recovery_tmo` attribute of the session.
        recovery_tmo: Option<String>,
        /// The `ping_tmo` attribute of the connection.
        ping_tmo: Option<String>,
        /// The `recv_tmo` attribute of the connection.
        recv_tmo: Option<String>,
    },
}

impl MapConfig {
    /// What the `no_path_retry` value of this map's config schedules.
    ///
    /// `"fail"` and `"0"` yield no queueing (the kill follows the debounce),
    /// a number `n` yields a countdown of `n` polling intervals, `"queue"`
    /// yields infinite queueing and anything else, or a missing value, is
    /// [`Retry::Unknown`]. Unset intervals fall back to multipathd's default
    /// of [`DEFAULT_POLLING_INTERVAL_S`] seconds.
    pub(crate) fn retry_countdown(&self) -> Retry {
        let Some(retry) = self.no_path_retry.as_deref() else {
            return Retry::Unknown;
        };
        if retry.eq_ignore_ascii_case("fail") {
            return Retry::CountdownMs(0);
        }
        if retry.eq_ignore_ascii_case("queue") {
            return Retry::Forever;
        }
        let Ok(seconds) = retry.parse::<u64>() else {
            return Retry::Unknown;
        };
        Retry::CountdownMs(
            seconds
                .saturating_mul(
                    self.polling_interval_s
                        .unwrap_or(DEFAULT_POLLING_INTERVAL_S),
                )
                .saturating_mul(1000),
        )
    }
}

/// What the `no_path_retry` value of a map's config schedules.
pub(crate) enum Retry {
    /// A fixed countdown of `n * polling_interval` seconds.
    CountdownMs(u64),
    /// Infinite queueing: the fencing action is the SysRq escalation.
    Forever,
    /// Missing or unparseable: neither a kill nor an escalation can be
    /// derived from the config.
    Unknown,
}

/// The result of a liveness check for a killed VM's process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Liveness {
    /// `/proc/<pid>` exists with the recorded start time.
    Alive,
    /// The process is a zombie: it still counts as existing until reaped.
    Zombie,
    /// `/proc/<pid>` no longer exists.
    Gone,
    /// `/proc/<pid>` exists but belongs to a different process (start time
    /// differs): the instance at kill time is gone.
    Changed,
    /// The check timed out; counted as alive.
    TimedOut,
}

/// The result of a kill attempt for one protected VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum KillOutcome {
    /// The signal was delivered.
    Sent,
    /// The start time changed between kill decision and signal: the old
    /// instance is gone and the PID was reused (or restarted); the VM counts
    /// as gone.
    StartTimeChanged,
    /// The process was already gone.
    AlreadyGone,
    /// The kill could not be performed; the VM keeps being checked.
    Failed(String),
}

/// Why a map escalated to the SysRq reset instead of being fenced by killing
/// its VMs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscalationReason {
    /// A killed VM's process still exists after `kill_timeout`.
    KillTimeout {
        /// The map whose kill times out.
        map: String,
        /// The VMs whose processes are still alive.
        vmids: Vec<u64>,
    },
    /// The map uses unsupported infinite queueing.
    QueuesForever {
        /// The escalating map.
        map: String,
    },
    /// Neither the runtime `queueing` field nor the multipathd config gave a
    /// usable queue time for the dead map.
    NoQueueTime {
        /// The escalating map.
        map: String,
    },
}

/// The level of a status issue or log entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IssueLevel {
    /// Information only.
    Info,
    /// A degraded condition that does not fence.
    Warning,
    /// A failed or fenced condition; visible as CRITICAL in the status file.
    Critical,
}

/// One observation of the driver, fed to[`FencingCore::step`](super::FencingCore::step).
///
/// `Maps` carries the parsed `show maps json` reply (or the transport error);
/// `Config` the merged multipathd config keyed by map name; `Discovery` the
/// last protected-VM resolution; `PidDir` the current QEMU PID directory
/// listing; `KillResult`/`Liveness` the driver's report back per killed
/// process; `DiscoveryDone` the end of an in-flight discovery run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Observation {
    /// A `show maps json` reply, in whole or in error.
    Maps(Result<Vec<MultipathMap>, String>),
    /// The merged multipathd config per map name.
    Config(BTreeMap<String, MapConfig>),
    /// A discovery run finished, with the protected VMs or the error.
    Discovery(Result<Discovery, String>),
    /// The listing of the QEMU PID directory (file name -> PID).
    PidDir(BTreeMap<u64, u32>),
    /// The outcome of a kill attempt.
    KillResult {
        /// The VM the kill was aimed at.
        vmid: u64,
        /// The PID that was signalled.
        pid: u32,
        /// What the driver reported.
        outcome: KillOutcome,
    },
    /// The result of a liveness check.
    Liveness {
        /// The VM whose process was checked.
        vmid: u64,
        /// The PID of the checked process.
        pid: u32,
        /// The state of the process.
        state: Liveness,
    },
    /// An in-flight discovery run is done; further triggers may request one.
    DiscoveryDone,
}

/// One action the core asks the driver to carry out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Action {
    /// Kill the QEMU process of a protected VM once it is dead.
    Kill {
        /// The VM to kill.
        vmid: u64,
        /// The process discovered for the VM.
        process: QemuProcess,
        /// The map that caused the kill.
        map: String,
    },
    /// Check whether the process of a killed VM is still alive.
    CheckLiveness {
        /// The VM to check.
        vmid: u64,
        /// The process check.
        process: QemuProcess,
    },
    /// Run a new discovery now instead of waiting for the interval.
    RunDiscovery,
    /// Escalate to the SysRq reset.
    Escalate(EscalationReason),
    /// Set a status issue.
    SetIssue {
        /// The issue key.
        key: String,
        /// The level of the issue.
        level: IssueLevel,
        /// The human-readable message.
        message: String,
    },
    /// Clear a status issue.
    ClearIssue {
        /// The issue key to clear.
        key: String,
    },
    /// Emit a log line.
    Log {
        /// The level of the entry.
        level: IssueLevel,
        /// The human-readable message.
        message: String,
    },
}
