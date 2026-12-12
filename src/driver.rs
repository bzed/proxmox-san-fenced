//! The driver: the loop that connects the decision core to the machine.
//!
//! The [`FencingCore`](crate::fencing::FencingCore) is a pure state machine:
//! every poll the driver fetches the inputs (the multipathd maps reply, the
//! multipathd config, the QEMU PID directory listing), feeds them to the core
//! and carries out the [`Action`]s it returns. The core never talks to the
//! outside world; this module is the only part of the daemon that does:
//!
//! - [`FenceMode::Live`] executes every action (kills the QEMU processes,
//!   checks their liveness, triggers the SysRq escalation);
//! - [`FenceMode::Test`] logs the decisions instead ("would kill ...",
//!   "would escalate ...") and synthesizes their outcomes, so the daemon can
//!   run against a real node without touching any process.
//!
//! The discovery task (a separate tokio task) resolves the protected VMs on
//! its own schedule and reports every run back to the loop; a new or changed
//! PID file requests an immediate run.
//!
//! # Invariants
//!
//! - The driver owns no decision logic: every kill, escalation and issue comes
//!   from the core; the driver only executes and feeds back.
//! - Every observation the driver feeds to the core is also handed to the
//!   [`Recorder`], so a live run can be captured and replayed exactly.
//! - The first poll always feeds the maps (seeding the core state) and the
//!   discovery task runs once at start, so the protected-VM set is populated
//!   before any trigger can fire.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program
//! If not, see <https://www.gnu.org/licenses/>.

mod discovery;
mod inputs;

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use discovery::DiscoveryTask;
use libpve_san::QemuProcess;

use crate::fencing::{Action, CoreOptions, EscalationReason, FencingCore, MapConfig, Observation};

pub use discovery::DiscoveryBackoff;

/// What the driver does when a decision fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FenceMode {
    /// Carry the actions out: kill the QEMU processes, send the SysRq
    /// triggers.
    #[default]
    Live,
    /// Log the decisions instead of carrying them out ("would kill ...").
    /// Nothing is sent to any process.
    Test,
}

/// The sink of the driver's progress reports.
///
/// The live daemon uses [`NoRecorder`]; the capture replay feeds a recording
/// implementation, so every observation and action of a live run can be
/// written to a capture directory and replayed later. The `Maps` and `Config`
/// observations are reported only through [`Recorder::maps_raw`] and
/// [`Recorder::config`] (the replay re-parses the raw text); every other
/// observation goes through [`Recorder::observation`].
pub trait Recorder: Send + Sync {
    /// Records the raw `show maps json` reply of one poll (the error when the
    /// query failed).
    fn maps_raw(&self, t_ms: u64, raw: &Result<String, String>);

    /// Records the raw `show config local` reply and the merged per-map
    /// configs of one poll.
    fn config(&self, t_ms: u64, text: &str, maps: &BTreeMap<String, MapConfig>);

    /// Records one observation the driver fed to the core.
    fn observation(&self, t_ms: u64, observation: &Observation);

    /// Records one action the driver carried out.
    fn actions(&self, t_ms: u64, actions: &[Action]);

    /// Flushes pending reports before the escalation leaves the process.
    fn flush_before_escalation(&self, max_wait: Duration);
}

/// The [`Recorder`] that records nothing: the live daemon's only sink.
#[derive(Debug, Default)]
pub struct NoRecorder;

impl Recorder for NoRecorder {
    fn maps_raw(&self, _t_ms: u64, _raw: &Result<String, String>) {}

    fn config(&self, _t_ms: u64, _text: &str, _maps: &BTreeMap<String, MapConfig>) {}

    fn observation(&self, _t_ms: u64, _observation: &Observation) {}

    fn actions(&self, _t_ms: u64, _actions: &[Action]) {}

    fn flush_before_escalation(&self, _max_wait: Duration) {}
}

/// The driver's options: everything the loop needs that is not derived from
/// the inputs.
#[derive(Clone)]
pub struct DriverOptions {
    /// The decision core's options (poll interval, kill margin, kill
    /// timeout).
    pub core: CoreOptions,
    /// The multipathd socket to query.
    pub socket: String,
    /// The PVE node whose running VMs are protected.
    pub node: String,
    /// The pvesh command to discover the protected VMs with.
    pub pvesh_command: Option<String>,
    /// How often the discovery task re-queries the protected VMs.
    pub discovery_interval: Duration,
    /// The host paths of the real /proc, /sys, /dev and the QEMU PID dir.
    pub host: libpve_san::HostPaths,
    /// The SysRq characters the escalation sends (validated by the CLI).
    pub sysrq_chars: String,
    /// What the driver does when a decision fires.
    pub mode: FenceMode,
    /// How long the driver waits for a multipathd reply.
    pub op_timeout: Duration,
    /// The discovery task's retry/backoff policy.
    pub discovery_backoff: DiscoveryBackoff,
}

/// Runs the driver loop until the process exits.
///
/// Every poll: drain the discovery result, query the maps and the config,
/// list the PID directory, feed the core and execute the actions; the
/// execution feeds the outcomes back and repeats until the poll is done. The
/// first poll seeds the core with the maps and the first discovery result, so
/// a trigger can only fire once the protected-VM set is known.
pub async fn run(options: DriverOptions, recorder: &dyn Recorder) -> ! {
    let poll_interval_ms = options.core.poll_interval_ms;
    let mut core = FencingCore::new(options.clone().core);
    // The map names of the last successful maps poll; the discovery task
    // primes its detector from them (the first run may still see none).
    let names = Arc::new(Mutex::new(Vec::new()));
    let mut discovery = DiscoveryTask::spawn(options.clone(), Arc::clone(&names));
    let first_poll = Instant::now();

    loop {
        let t_ms = first_poll.elapsed().as_millis() as u64;

        let actions = poll_core(&mut core, &options, &mut discovery, &names, t_ms, recorder).await;
        execute_actions(&mut core, &options, &mut discovery, recorder, actions, t_ms).await;

        // Keep the status file fresh so the status query can tell a live
        // daemon from a stale file.
        crate::status::get_status_tracker().touch();
        tokio::time::sleep(Duration::from_millis(poll_interval_ms.max(100))).await;
    }
}

/// One poll: fetch the inputs, feed them to the core, return its actions.
///
/// The discovery result of the last run is drained first: its observation
/// re-arms the core's pending events and the merged discovery requests, so
/// the poll's own actions can request the next run.
async fn poll_core(
    core: &mut FencingCore,
    options: &DriverOptions,
    discovery: &mut DiscoveryTask,
    names: &Mutex<Vec<String>>,
    t_ms: u64,
    recorder: &dyn Recorder,
) -> Vec<Action> {
    let mut actions = Vec::new();

    // The discovery result of the last run: its observation re-arms the
    // pending trigger events and the merged discovery requests.
    if let Some(result) = discovery.result() {
        let observation = match result {
            Ok(discovery) => Observation::Discovery(Ok(discovery)),
            Err(err) => Observation::Discovery(Err(err)),
        };
        recorder.observation(t_ms, &observation);
        actions.extend(core.step(t_ms, &observation));
        recorder.observation(t_ms, &Observation::DiscoveryDone);
        actions.extend(core.step(t_ms, &Observation::DiscoveryDone));
    }

    // The multipathd maps reply and the merged config of the poll. The Maps
    // and Config observations reach the recorder only as the raw replies
    // (the replay re-parses them).
    let maps = inputs::fetch_maps(&options.socket, options.op_timeout).await;
    let maps_raw = match &maps.result {
        Ok(_) => Ok(maps.raw.clone()),
        Err(err) => Err(err.clone()),
    };
    recorder.maps_raw(t_ms, &maps_raw);
    let maps_result = maps.result;
    if let Ok(maps) = &maps_result {
        // The map names feed the discovery detector on its next run; the
        // discovery never queries multipathd on its own.
        let mut cached = names.lock().expect("map names cache poisoned");
        *cached = maps.iter().map(|map| map.name.clone()).collect();
    }
    let maps_observation = match &maps_result {
        Ok(maps) => Observation::Maps(Ok(maps.clone())),
        Err(err) => Observation::Maps(Err(err.clone())),
    };
    actions.extend(core.step(t_ms, &maps_observation));

    // A failed config query (empty text) or a failed maps poll has nothing to
    // merge: no Config observation is fed or recorded for it, so the core
    // keeps the configs it has (an empty observation would not be a change
    // of the config but a loss of it).
    let config_text = inputs::fetch_config(&options.socket, options.op_timeout).await;
    if let (Ok(maps), false) = (&maps_result, config_text.is_empty()) {
        let configs = crate::config::map_configs(maps, &config_text, &options.host.sys_root);
        recorder.config(t_ms, &config_text, &configs);
        actions.extend(core.step(t_ms, &Observation::Config(configs)));
    }

    // The QEMU PID directory listing: a new or changed PID file requests an
    // immediate discovery run.
    let pids = inputs::PidDir::new(&options.host.qemu_pid_dir).list();
    recorder.observation(t_ms, &Observation::PidDir(pids.clone()));
    actions.extend(core.step(t_ms, &Observation::PidDir(pids)));

    actions
}

/// Executes the actions of one poll and feeds their outcomes back to the
/// core; the feedback's actions are executed too, until none are left.
///
/// The actions run first in, first out: in the order the core emitted them,
/// with the feedback's actions queued behind the ones still pending. The
/// order matters (a stale `map_*` issue is cleared before the kill whose
/// feedback sets the new one, so the new issue survives).
async fn execute_actions(
    core: &mut FencingCore,
    options: &DriverOptions,
    discovery: &mut DiscoveryTask,
    recorder: &dyn Recorder,
    actions: Vec<Action>,
    t_ms: u64,
) {
    let mut pending = VecDeque::from(actions);
    while let Some(action) = pending.pop_front() {
        recorder.actions(t_ms, std::slice::from_ref(&action));
        match action {
            Action::Log { level, message } => {
                log_level(level, &message);
            }
            Action::SetIssue {
                key,
                level,
                message,
            } => {
                crate::status::get_status_tracker().set_issue(
                    &key,
                    status_level(level),
                    message.clone(),
                );
                log_level(level, &message);
            }
            Action::ClearIssue { key } => {
                crate::status::get_status_tracker().clear_issue(&key);
            }
            Action::Kill { vmid, process, map } => {
                let outcome = kill_action(options, vmid, &process, &map).await;
                let observation = Observation::KillResult {
                    vmid,
                    pid: process.pid,
                    outcome,
                };
                recorder.observation(t_ms, &observation);
                pending.extend(core.step(t_ms, &observation));
            }
            Action::CheckLiveness { vmid, process } => {
                let state = check_liveness_action(options, &process).await;
                let observation = Observation::Liveness {
                    vmid,
                    pid: process.pid,
                    state,
                };
                recorder.observation(t_ms, &observation);
                pending.extend(core.step(t_ms, &observation));
            }
            Action::RunDiscovery => discovery.request(),
            Action::Escalate(reason) => escalate_action(options, recorder, reason).await,
        }
    }
}

/// Executes a [`Action::Kill`]: in test mode the decision is only logged and
/// the outcome synthesized, in live mode the QEMU process is signalled.
async fn kill_action(
    options: &DriverOptions,
    vmid: u64,
    process: &QemuProcess,
    map: &str,
) -> crate::fencing::KillOutcome {
    match options.mode {
        FenceMode::Test => {
            log::info!("would kill VM {vmid} PID {} ({map})", process.pid);
            crate::fencing::KillOutcome::Sent
        }
        FenceMode::Live => {
            let outcome = crate::procops::kill_checked(
                &options.host.proc_root,
                process.clone(),
                options.op_timeout,
            )
            .await;
            match &outcome {
                crate::fencing::KillOutcome::Sent => {
                    log::info!("Killed VM {vmid} PID {} ({map})", process.pid)
                }
                crate::fencing::KillOutcome::StartTimeChanged => {
                    log::warn!(
                        "VM {vmid} PID {} restarted before the kill ({map})",
                        process.pid
                    )
                }
                crate::fencing::KillOutcome::AlreadyGone => {
                    log::warn!("VM {vmid} PID {} was already gone ({map})", process.pid)
                }
                crate::fencing::KillOutcome::Failed(err) => {
                    log::error!(
                        "Failed to kill VM {vmid} PID {} ({map}): {err}",
                        process.pid
                    )
                }
            }
            outcome
        }
    }
}

/// Executes a [`Action::CheckLiveness`]: in test mode the process counts as
/// gone, in live mode its state is read from `/proc`.
async fn check_liveness_action(
    options: &DriverOptions,
    process: &QemuProcess,
) -> crate::fencing::Liveness {
    match options.mode {
        FenceMode::Test => crate::fencing::Liveness::Gone,
        FenceMode::Live => {
            crate::procops::liveness(&options.host.proc_root, process.clone(), options.op_timeout)
                .await
        }
    }
}

/// Runs the escalation: flush the reports, then trigger the SysRq fencing.
async fn escalate_action(
    options: &DriverOptions,
    recorder: &dyn Recorder,
    reason: EscalationReason,
) {
    recorder.flush_before_escalation(Duration::from_secs(1));
    match options.mode {
        FenceMode::Test => log::info!("would escalate: {reason:?}"),
        FenceMode::Live => {
            crate::trigger_fencing(&options.sysrq_chars).await;
        }
    }
}

fn log_level(level: crate::fencing::IssueLevel, message: &str) {
    match level {
        crate::fencing::IssueLevel::Info => log::info!("{message}"),
        crate::fencing::IssueLevel::Warning => log::warn!("{message}"),
        crate::fencing::IssueLevel::Critical => log::error!("{message}"),
    }
}

fn status_level(level: crate::fencing::IssueLevel) -> crate::status::StatusLevel {
    match level {
        crate::fencing::IssueLevel::Info => crate::status::StatusLevel::Ok,
        crate::fencing::IssueLevel::Warning => crate::status::StatusLevel::Warning,
        crate::fencing::IssueLevel::Critical => crate::status::StatusLevel::Critical,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorder that keeps the executed actions in execution order.
    #[derive(Default)]
    struct ActionLog(Mutex<Vec<Action>>);

    impl Recorder for ActionLog {
        fn maps_raw(&self, _t_ms: u64, _raw: &Result<String, String>) {}

        fn config(&self, _t_ms: u64, _text: &str, _maps: &BTreeMap<String, MapConfig>) {}

        fn observation(&self, _t_ms: u64, _observation: &Observation) {}

        fn actions(&self, _t_ms: u64, actions: &[Action]) {
            self.0.lock().unwrap().extend_from_slice(actions);
        }

        fn flush_before_escalation(&self, _max_wait: Duration) {}
    }

    fn log_action(message: &str) -> Action {
        Action::Log {
            level: crate::fencing::IssueLevel::Info,
            message: message.to_string(),
        }
    }

    /// The core emits its actions in a meaningful order (a stale issue is
    /// cleared before the kill whose feedback sets the new one); the driver
    /// must execute them in exactly that order.
    #[tokio::test]
    async fn executes_actions_in_emission_order() {
        let options = test_options();
        let mut core = FencingCore::new(options.core.clone());
        let mut discovery = DiscoveryTask::spawn(options.clone(), Arc::default());
        let recorder = ActionLog::default();
        let actions = vec![
            log_action("first"),
            log_action("second"),
            log_action("third"),
        ];

        execute_actions(
            &mut core,
            &options,
            &mut discovery,
            &recorder,
            actions.clone(),
            /*t_ms*/ 0,
        )
        .await;

        assert_eq!(*recorder.0.lock().unwrap(), actions);
    }

    fn test_options() -> DriverOptions {
        DriverOptions {
            core: CoreOptions {
                poll_interval_ms: 1000,
                max_failures: 3,
                kill_margin_ms: 5000,
                kill_timeout_ms: 30000,
            },
            socket: "@/test".to_string(),
            node: "pve001".to_string(),
            pvesh_command: None,
            discovery_interval: Duration::from_secs(30),
            host: libpve_san::HostPaths {
                sys_root: "/sys".into(),
                proc_root: "/proc".into(),
                dev_root: "/dev".into(),
                qemu_pid_dir: "/run/qemu-server".into(),
            },
            sysrq_chars: "s,b".to_string(),
            mode: FenceMode::Test,
            op_timeout: Duration::from_secs(5),
            discovery_backoff: DiscoveryBackoff {
                max_retries: 5,
                base: Duration::from_secs(1),
                max: Duration::from_secs(30),
            },
        }
    }
}
