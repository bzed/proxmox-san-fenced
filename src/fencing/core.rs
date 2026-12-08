//! The pure fencing decision core.
//!
//! [`FencingCore::step`] turns one [`Observation`] into the list of
//! [`Action`]s the driver has to carry out, combining the per-map trigger
//! ([`next_phase`](super::trigger::next_phase)) with the last known
//! occurrences. The core owns no I/O, clock or global state: recordings feed
//! it and it answers with the same actions every time (see
//! `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! # Invariants
//!
//! - Pure and deterministic: the same option set and observation sequence
//!   always produce the same actions; time enters only through `now_ms`.
//! - The core never touches the global status tracker or signals processes:
//!   every effect surfaces as an [`Action`].
//! - Failure of an observation never fences on its own: a failed `Maps`
//!   reply stops the map evaluation for that poll and a failed discovery
//!   keeps the last successful discovery.
//! - Kill episodes own their instances: an instance is pinned when the
//!   `Kill` action is issued, the driver's liveness results decide when the
//!   episode is complete (all gone, `Fenced`) or expired (`kill_timeout`,
//!   escalation), and no pinned instance is ever killed twice.
//! - A trigger event only fires for a map whose group has a protected VM in
//!   the last successful discovery; a dead map with no protected VM gets a
//!   WARNING issue only. A suppressed event is recorded ([`PendingFire`])
//!   and fires when a later discovery reveals a protected VM.
//! - A map that vanished from a successful `Maps` reply, whose episode
//!   already fired (WARNING issued) and whose group has no known protected
//!   VM, leaves the state machine: its phase and pending event are dropped
//!   and its issue cleared, so forgotten maps do not accumulate state.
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

use std::collections::{BTreeMap, BTreeSet};

use libpve_san::{Discovery, DiscoveryWarning};

use super::kills::KillTracker;
use super::map::MultipathMap;
use super::pid_watch::PidWatch;
use super::policy;
use super::trigger::{next_phase, MapPhase, PendingFire, TriggerEvent};
use super::types::{
    Action, CoreOptions, EscalationReason, IssueLevel, KillOutcome, Liveness, MapConfig,
    Observation,
};

/// The pure decision core of the SAN fencer.
///
/// Keeps the phase of every monitored map, the last multipathd config and
/// the last successful discovery, and maps the trigger events of the polls
/// to the actions the driver performs.
pub struct FencingCore {
    /// The effective options of the core.
    opts: CoreOptions,
    /// The phase of every monitored map, keyed by map name.
    map_phases: BTreeMap<String, MapPhase>,
    /// The last merged multipathd config, keyed by map name.
    map_configs: BTreeMap<String, MapConfig>,
    /// The last successful `show maps json` reply, keyed by map name; the
    /// config policy evaluates the runtime queueing state against it.
    last_maps: BTreeMap<String, MultipathMap>,
    /// The last successful discovery, used for the kill set.
    last_discovery: Option<Discovery>,
    /// The killed-instance bookkeeping of the trigger events.
    killers: KillTracker,
    /// Trigger events that fired while the map's group had no known
    /// protected VM; each fires when a later discovery reveals one
    /// ([`PendingFire`]).
    pending_fires: BTreeMap<String, PendingFire>,
    /// Whether the SysRq escalation already fired once; the plan's
    /// "Escalate" action is emitted once per core lifetime.
    escalation_fired: bool,
    /// The PID directory watch: new or changed VMs request a discovery run.
    pid_watch: PidWatch,
    /// The config policy issues currently reported, keyed by issue key
    /// (`config_<name>`); the diff against the new evaluation drives the
    /// SetIssue/ClearIssue actions.
    config_issues: BTreeMap<String, (IssueLevel, String)>,
    /// The discovery warnings currently reported, keyed by issue key
    /// (`unprotected_<vmid>`).
    unprotected: BTreeMap<String, String>,
    /// Whether the multipathd issue (`multipathd`) is currently reported;
    /// the SetIssue fires on the down transition, the ClearIssue on the
    /// first successful reply after it.
    multipathd_down: bool,
}

impl FencingCore {
    /// Creates a core with the given options; all maps start healthy.
    pub fn new(opts: CoreOptions) -> Self {
        Self {
            opts,
            map_phases: BTreeMap::new(),
            map_configs: BTreeMap::new(),
            last_maps: BTreeMap::new(),
            last_discovery: None,
            killers: KillTracker::default(),
            pending_fires: BTreeMap::new(),
            escalation_fired: false,
            pid_watch: PidWatch::new(),
            config_issues: BTreeMap::new(),
            unprotected: BTreeMap::new(),
            multipathd_down: false,
        }
    }

    /// Feeds one observation to the core and returns the actions for it.
    pub fn step(&mut self, now_ms: u64, observation: &Observation) -> Vec<Action> {
        match observation {
            Observation::Maps(Ok(maps)) => {
                let mut actions = Vec::new();
                if self.multipathd_down {
                    self.multipathd_down = false;
                    actions.push(Action::ClearIssue {
                        key: "multipathd".to_string(),
                    });
                }
                actions.extend(self.step_maps(now_ms, maps));
                actions.extend(self.config_issue_actions());
                self.escalation_sweep(now_ms, &mut actions);
                actions
            }
            // The maps cannot advance from a reply while multipathd does not
            // answer; the failing maps keep counting dead polls and their
            // trigger fires at the config deadline of the last successfully
            // read config (the kill and the liveness checks do not need
            // multipathd).
            Observation::Maps(Err(err)) => {
                let mut actions = Vec::new();
                if !self.multipathd_down {
                    self.multipathd_down = true;
                    actions.push(Action::SetIssue {
                        key: "multipathd".to_string(),
                        level: IssueLevel::Critical,
                        message: format!("multipathd unreachable: {err}"),
                    });
                }
                // Snapshot the Killing maps before advancing: the poll that
                // fires the kill must not check liveness in the same poll.
                let killing_before = self.killing_maps();
                let failing: Vec<String> = self
                    .map_phases
                    .iter()
                    .filter(|(_, phase)| matches!(phase, MapPhase::Failing { .. }))
                    .map(|(name, _)| name.clone())
                    .collect();
                for name in failing {
                    let phase = self
                        .map_phases
                        .get(&name)
                        .cloned()
                        .unwrap_or(MapPhase::Healthy);
                    let (next, event) = next_phase(
                        &phase,
                        now_ms,
                        None,
                        self.map_configs.get(&name),
                        &self.opts,
                    );
                    self.apply_trigger(name, event, next, now_ms, &mut actions);
                }
                self.liveness_checks(&killing_before, now_ms, &mut actions);
                self.escalation_sweep(now_ms, &mut actions);
                actions
            }
            Observation::Config(configs) => {
                self.map_configs = configs.clone();
                self.config_issue_actions()
            }
            Observation::Discovery(Ok(discovery)) => self.step_discovery(now_ms, discovery),
            // A failed discovery or a missing PID listing changes nothing:
            // the last successful discovery keeps driving the kill set.
            Observation::Discovery(Err(_)) => Vec::new(),
            // A new or changed VM PID file requests an immediate discovery
            // run; requests while a run is in flight merge into one
            // follow-up.
            Observation::PidDir(listing) => {
                if self.pid_watch.listing(listing) {
                    vec![Action::RunDiscovery]
                } else {
                    Vec::new()
                }
            }
            Observation::KillResult { vmid, pid, outcome } => {
                let mut actions = Vec::new();
                if matches!(
                    outcome,
                    KillOutcome::StartTimeChanged | KillOutcome::AlreadyGone
                ) {
                    self.killers.mark_gone(*vmid, *pid);
                    self.complete_fenced_maps(&mut actions);
                    self.escalation_sweep(now_ms, &mut actions);
                }
                actions
            }
            // The liveness result decides whether a killed VM's process is
            // still around: `Alive`, `Zombie` and `TimedOut` keep the pin,
            // only `Gone`/`Changed` mark the instance gone.
            Observation::Liveness { vmid, pid, state } => {
                let mut actions = Vec::new();
                if matches!(state, Liveness::Gone | Liveness::Changed) {
                    self.killers.mark_gone(*vmid, *pid);
                    self.complete_fenced_maps(&mut actions);
                    self.escalation_sweep(now_ms, &mut actions);
                }
                actions
            }
            Observation::DiscoveryDone => {
                if self.pid_watch.discovery_done() {
                    vec![Action::RunDiscovery]
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// The phase name of every monitored map, for the status file.
    pub fn map_states(&self) -> BTreeMap<String, String> {
        self.map_phases
            .iter()
            .map(|(name, phase)| {
                let state = match phase {
                    MapPhase::Healthy => "healthy",
                    MapPhase::Failing { .. } => "failing",
                    MapPhase::Killing { .. } => "killing",
                    MapPhase::Fenced => "fenced",
                    MapPhase::Escalated => "escalated",
                };
                (name.clone(), state.to_string())
            })
            .collect()
    }

    /// Advances every monitored map by one successful `Maps` reply and
    /// collects the actions of the triggered maps.
    fn step_maps(&mut self, now_ms: u64, maps: &[MultipathMap]) -> Vec<Action> {
        // The last successful reply is the runtime state the config policy
        // evaluates against.
        self.last_maps = maps
            .iter()
            .map(|map| (map.name.clone(), map.clone()))
            .collect();
        let mut actions = Vec::new();
        // The liveness checks belong to the maps that were already Killing
        // before this poll; the poll that fires the kill must not check in
        // the same poll.
        let killing_before = self.killing_maps();
        let names: BTreeSet<String> = self
            .map_phases
            .keys()
            .map(Clone::clone)
            .chain(maps.iter().map(|map| map.name.clone()))
            .collect();
        for name in names {
            let observed = maps.iter().find(|map| map.name == name);
            let phase = self
                .map_phases
                .get(&name)
                .cloned()
                .unwrap_or(MapPhase::Healthy);
            let (next, event) = next_phase(
                &phase,
                now_ms,
                observed,
                self.map_configs.get(&name),
                &self.opts,
            );
            self.apply_trigger(name, event, next, now_ms, &mut actions);
        }
        // A map that vanished from a successful reply, whose episode already
        // fired (the WARNING went out) and whose group has no known protected
        // VM, leaves the state machine: the forgotten map must not accumulate
        // state, and its issue is cleared because the condition is gone.
        let forgotten: Vec<String> = self
            .map_phases
            .iter()
            .filter_map(|(name, phase)| {
                let fired = matches!(
                    phase,
                    MapPhase::Failing {
                        kill_fired: true,
                        ..
                    }
                );
                let absent = !maps.iter().any(|map| map.name == *name);
                let unused = self
                    .killers
                    .plan(name, self.last_discovery.as_ref())
                    .is_empty();
                if fired && absent && unused {
                    Some(name.clone())
                } else {
                    None
                }
            })
            .collect();
        for name in forgotten {
            self.map_phases.remove(&name);
            self.pending_fires.remove(&name);
            actions.push(Action::ClearIssue {
                key: format!("map_{name}"),
            });
        }
        self.liveness_checks(&killing_before, now_ms, &mut actions);
        actions
    }

    /// A snapshot of the currently Killing maps and their kill deadlines,
    /// taken before the map phases advance: the poll that fires the kill must
    /// not check the liveness of the fresh episode in the same poll.
    fn killing_maps(&self) -> Vec<(String, u64)> {
        self.map_phases
            .iter()
            .filter_map(|(name, phase)| match phase {
                MapPhase::Killing { deadline_ms } => Some((name.clone(), *deadline_ms)),
                MapPhase::Healthy
                | MapPhase::Failing { .. }
                | MapPhase::Fenced
                | MapPhase::Escalated => None,
            })
            .collect()
    }

    /// Applies a [`TriggerEvent`] to one monitored map and inserts its new
    /// phase. Shared by the successful `Maps` reply (the event comes from the
    /// observed map) and the failed `Maps` reply (a dead poll keeps the map
    /// counting and the config deadline decides).
    fn apply_trigger(
        &mut self,
        name: String,
        event: TriggerEvent,
        next: MapPhase,
        now_ms: u64,
        actions: &mut Vec<Action>,
    ) {
        let next = match event {
            TriggerEvent::None => next,
            TriggerEvent::Recovered => {
                // The recorded trigger event (if any) is obsolete now
                // that the map is healthy again.
                self.pending_fires.remove(&name);
                actions.push(Action::ClearIssue {
                    key: format!("map_{name}"),
                });
                actions.push(Action::Log {
                    level: IssueLevel::Info,
                    message: format!("map {name} recovered"),
                });
                next
            }
            TriggerEvent::Kill => {
                let targets = self.killers.plan(&name, self.last_discovery.as_ref());
                if targets.is_empty() {
                    // A dead map without protected VMs: no kill and no
                    // escalation, just a WARNING. The event is recorded
                    // and fires when a discovery reveals the group's
                    // first protected VM; the phase stays `Failing`
                    // (kill_fired suppresses the re-trigger).
                    actions.push(Action::SetIssue {
                        key: format!("map_{name}"),
                        level: IssueLevel::Warning,
                        message: format!("map {name} dead, no protected VMs"),
                    });
                    self.pending_fires.insert(name.clone(), PendingFire::Kill);
                    next
                } else {
                    self.killers.start_episode(&name, &targets);
                    for target in &targets {
                        actions.push(Action::Kill {
                            vmid: target.vmid,
                            process: target.process.clone(),
                            map: name.clone(),
                        });
                    }
                    MapPhase::Killing {
                        deadline_ms: now_ms.saturating_add(self.opts.kill_timeout_ms),
                    }
                }
            }
            TriggerEvent::Escalate(reason) => {
                // The reason names the escalated map; the argument is the
                // monitored map, so a vanished map (no reply entry and no
                // config) still gets its own name in the escalation.
                let reason = match reason {
                    EscalationReason::KillTimeout { vmids, .. } => EscalationReason::KillTimeout {
                        map: name.clone(),
                        vmids,
                    },
                    EscalationReason::QueuesForever { .. } => {
                        EscalationReason::QueuesForever { map: name.clone() }
                    }
                    EscalationReason::NoQueueTime { .. } => {
                        EscalationReason::NoQueueTime { map: name.clone() }
                    }
                };
                let targets = self.killers.plan(&name, self.last_discovery.as_ref());
                if targets.is_empty() {
                    // A dead map without protected VMs: no escalation,
                    // just a WARNING with the reason. The event is
                    // recorded and fires when a discovery reveals the
                    // group's first protected VM; the phase stays
                    // `Failing` (kill_fired suppresses the re-trigger).
                    let reason_text = match &reason {
                        EscalationReason::KillTimeout { .. } => "kill timed out",
                        EscalationReason::QueuesForever { .. } => "queues forever",
                        EscalationReason::NoQueueTime { .. } => "no usable queue time",
                    };
                    actions.push(Action::SetIssue {
                        key: format!("map_{name}"),
                        level: IssueLevel::Warning,
                        message: format!("map {name} dead, no protected VMs; {reason_text}"),
                    });
                    self.pending_fires
                        .insert(name.clone(), PendingFire::Escalate(reason));
                    next
                } else {
                    if !self.escalation_fired {
                        self.escalation_fired = true;
                        actions.push(Action::Escalate(reason));
                    }
                    MapPhase::Escalated
                }
            }
        };
        self.map_phases.insert(name, next);
    }

    /// The liveness checks of the killed episodes at a poll boundary, based
    /// on the `killing_before` snapshot of the maps that were already Killing:
    /// used when no successful `Maps` reply advanced the maps.
    fn liveness_checks(
        &mut self,
        killing_before: &[(String, u64)],
        now_ms: u64,
        actions: &mut Vec<Action>,
    ) {
        for (name, deadline_ms) in killing_before {
            // The escalation sweep escalates the timed-out maps; only the
            // unexpired episodes keep requesting the liveness checks.
            if now_ms >= *deadline_ms {
                continue;
            }
            for target in self.killers.pending(name) {
                actions.push(Action::CheckLiveness {
                    vmid: target.vmid,
                    process: target.process.clone(),
                });
            }
        }
    }

    /// Re-evaluates the config policy of every known map and returns the
    /// SetIssue/ClearIssue actions for the difference against the last
    /// reported issues; a map whose findings changed is re-set with the new
    /// level and message.
    fn config_issue_actions(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut issues: BTreeMap<String, (IssueLevel, String)> = BTreeMap::new();
        for (name, config) in &self.map_configs {
            if let Some(issue) = policy::map_policy_issue(self.last_maps.get(name), config) {
                issues.insert(format!("config_{name}"), (issue.level, issue.message));
            }
        }
        for key in self.config_issues.keys() {
            if !issues.contains_key(key) {
                actions.push(Action::ClearIssue { key: key.clone() });
            }
        }
        for (key, (level, message)) in &issues {
            if self.config_issues.get(key) != Some(&(*level, message.clone())) {
                actions.push(Action::SetIssue {
                    key: key.clone(),
                    level: *level,
                    message: message.clone(),
                });
            }
        }
        self.config_issues = issues;
        actions
    }

    /// Escalates every `Killing` map whose `kill_timeout` deadline passed
    /// while a pinned instance is still alive. The `Escalate` action fires
    /// once per core lifetime; the map still moves past the re-escalation to
    /// `Escalated`.
    fn escalation_sweep(&mut self, now_ms: u64, actions: &mut Vec<Action>) {
        let timed_out: Vec<String> = self
            .map_phases
            .iter()
            .filter_map(|(name, phase)| match phase {
                MapPhase::Killing { deadline_ms } if now_ms >= *deadline_ms => Some(name.clone()),
                MapPhase::Healthy
                | MapPhase::Failing { .. }
                | MapPhase::Killing { .. }
                | MapPhase::Fenced
                | MapPhase::Escalated => None,
            })
            .collect();
        for name in timed_out {
            if !self.escalation_fired {
                self.escalation_fired = true;
                let vmids = self.killers.alive_vmids(&name);
                actions.push(Action::Escalate(EscalationReason::KillTimeout {
                    map: name.clone(),
                    vmids,
                }));
            }
            self.killers.end_episode(&name);
            self.map_phases.insert(name, MapPhase::Escalated);
        }
    }

    /// Moves every `Killing` map whose every pinned instance is gone to
    /// `Fenced`, with a CRITICAL issue for the status file.
    fn complete_fenced_maps(&mut self, actions: &mut Vec<Action>) {
        let completed: Vec<String> = self
            .map_phases
            .iter()
            .filter_map(|(name, phase)| match phase {
                MapPhase::Killing { .. } if self.killers.all_gone(name) => Some(name.clone()),
                MapPhase::Healthy
                | MapPhase::Failing { .. }
                | MapPhase::Killing { .. }
                | MapPhase::Fenced
                | MapPhase::Escalated => None,
            })
            .collect();
        for name in completed {
            let vmids = self.killers.end_episode(&name);
            let vmids_list = vmids
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            self.map_phases.insert(name.clone(), MapPhase::Fenced);
            actions.push(Action::SetIssue {
                key: format!("map_{name}"),
                level: IssueLevel::Critical,
                message: format!("map {name} dead, VMs {vmids_list} killed"),
            });
        }
    }

    /// A successful discovery re-arms the maps whose trigger event fired
    /// while no protected VM was known: the recorded kill or escalation
    /// fires now. A protected VM on a `Fenced` map whose instance is not
    /// pinned yet is killed at once, with a fresh `Killing` deadline.
    fn step_discovery(&mut self, now_ms: u64, discovery: &Discovery) -> Vec<Action> {
        self.last_discovery = Some(discovery.clone());
        let mut actions = Vec::new();
        // The discovery warnings are reported as one issue per VM
        // (`unprotected_<vmid>`): the diff against the last reported
        // warnings drives the SetIssue/ClearIssue actions; a failed
        // discovery keeps the last warnings.
        let mut warnings: BTreeMap<String, String> = BTreeMap::new();
        for warning in &discovery.warnings {
            let (vmid, message) = match warning {
                DiscoveryWarning::ThinOnMultipath {
                    vmid,
                    disk,
                    storage,
                } => (
                    *vmid,
                    format!(
                        "VM {vmid} disk {disk} on LVM-thin storage {storage} on multipath, not protected"
                    ),
                ),
                DiscoveryWarning::OtherOnMultipath { vmid, disk, detail } => (
                    *vmid,
                    format!(
                        "VM {vmid} disk {disk} on non-LVM storage ({detail}), not protected"
                    ),
                ),
                DiscoveryWarning::NoProcess { vmid, reason } => {
                    (*vmid, format!("VM {vmid} {reason}, not protected"))
                }
            };
            warnings.insert(format!("unprotected_{vmid}"), message);
        }
        for key in self.unprotected.keys() {
            if !warnings.contains_key(key) {
                actions.push(Action::ClearIssue { key: key.clone() });
            }
        }
        for (key, message) in &warnings {
            if self.unprotected.get(key) != Some(message) {
                actions.push(Action::SetIssue {
                    key: key.clone(),
                    level: IssueLevel::Warning,
                    message: message.clone(),
                });
            }
        }
        self.unprotected = warnings;
        // The recorded events of the suppressed triggers fire with the first
        // discovery that reveals a protected VM on their group; a group
        // still without one keeps its event recorded.
        let pending: Vec<(String, PendingFire)> = self
            .pending_fires
            .iter()
            .map(|(name, fire)| (name.clone(), fire.clone()))
            .collect();
        self.pending_fires.clear();
        for (name, fire) in pending {
            let targets = self.killers.plan(&name, Some(discovery));
            if targets.is_empty() {
                self.pending_fires.insert(name, fire);
                continue;
            }
            // The stale "no protected VMs" warning is cleared with the event
            // that replaces it.
            actions.push(Action::ClearIssue {
                key: format!("map_{name}"),
            });
            match fire {
                PendingFire::Kill => {
                    self.killers.start_episode(&name, &targets);
                    for target in &targets {
                        actions.push(Action::Kill {
                            vmid: target.vmid,
                            process: target.process.clone(),
                            map: name.clone(),
                        });
                    }
                    self.map_phases.insert(
                        name,
                        MapPhase::Killing {
                            deadline_ms: now_ms.saturating_add(self.opts.kill_timeout_ms),
                        },
                    );
                }
                PendingFire::Escalate(reason) => {
                    if !self.escalation_fired {
                        self.escalation_fired = true;
                        actions.push(Action::Escalate(reason));
                    }
                    self.map_phases.insert(name, MapPhase::Escalated);
                }
            }
        }
        let fenced: Vec<String> = self
            .map_phases
            .iter()
            .filter_map(|(name, phase)| match phase {
                MapPhase::Fenced => Some(name.clone()),
                MapPhase::Healthy
                | MapPhase::Failing { .. }
                | MapPhase::Killing { .. }
                | MapPhase::Escalated => None,
            })
            .collect();
        for name in fenced {
            let targets = self.killers.plan(&name, Some(discovery));
            if targets.is_empty() {
                continue;
            }
            self.killers.start_episode(&name, &targets);
            for target in &targets {
                actions.push(Action::Kill {
                    vmid: target.vmid,
                    process: target.process.clone(),
                    map: name.clone(),
                });
            }
            self.map_phases.insert(
                name,
                MapPhase::Killing {
                    deadline_ms: now_ms.saturating_add(self.opts.kill_timeout_ms),
                },
            );
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::map::{MpathPath, PathGroup};
    use crate::fencing::Transport;
    use libpve_san::{DiscoveryWarning, ProtectedVm, QemuProcess};

    /// One poll every 5 s, a kill after 6 dead polls, a 5 s margin past the
    /// queueing release and a 30 s kill timeout.
    fn opts() -> CoreOptions {
        CoreOptions {
            poll_interval_ms: 5_000,
            max_failures: 6,
            kill_margin_ms: 5_000,
            kill_timeout_ms: 30_000,
        }
    }

    /// A multipath map with one path group; `active` selects an active path
    /// (alive) or a failed path (dead); `queueing` is the runtime queueing
    /// state of the reply as multipathd reports it.
    fn map(name: &str, queueing: Option<&str>, active: bool) -> MultipathMap {
        MultipathMap {
            name: name.to_string(),
            uuid: format!("3600000000000000000{name}"),
            path_groups: Some(vec![PathGroup {
                dm_st: Some(if active { "active" } else { "failed" }.to_string()),
                paths: Some(vec![MpathPath {
                    dm_st: Some(if active { "active" } else { "failed" }.to_string()),
                }]),
            }]),
            vend: None,
            prod: None,
            queueing: queueing.map(str::to_string),
            features: None,
            sysfs: None,
        }
    }

    /// The discovery fixture: VM 100 on mpatha, 101 on mpatha+mpathb, 102 on
    /// mpathc, each with its own QEMU process.
    fn discovery() -> Discovery {
        Discovery {
            vms: vec![
                ProtectedVm {
                    vmid: 100,
                    name: "vm100".to_string(),
                    maps: ["mpatha".to_string()].into(),
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                },
                ProtectedVm {
                    vmid: 101,
                    name: "vm101".to_string(),
                    maps: ["mpatha".to_string(), "mpathb".to_string()].into(),
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                },
                ProtectedVm {
                    vmid: 102,
                    name: "vm102".to_string(),
                    maps: ["mpathc".to_string()].into(),
                    process: QemuProcess {
                        pid: 1020,
                        start_time: 300,
                    },
                },
            ],
            warnings: Vec::new(),
        }
    }

    /// The successful `Maps` reply with the one dead map `dead` queueing
    /// `"off"`, every other map alive.
    fn reply(dead: &str) -> Vec<MultipathMap> {
        reply_dead(&[dead])
    }

    /// The successful `Maps` reply whose dead map is `names` (all dead maps
    /// queueing `"off"`), every other map alive.
    fn reply_dead(names: &[&str]) -> Vec<MultipathMap> {
        ["mpatha", "mpathb", "mpathc"]
            .iter()
            .map(|name| {
                if names.contains(name) {
                    map(name, Some("off"), false)
                } else {
                    map(name, None, true)
                }
            })
            .collect()
    }

    #[test]
    fn kills_every_vm_of_the_dead_map_once() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        // Polls 1-5: the map is dead but the debounce is not reached.
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        // Poll 6: the trigger fires and the group {mpatha, mpathb} (via the
        // spanned VM 101) is killed.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // Poll 7: only the liveness checks repeat; no second kill happens.
        assert_eq!(
            core.step(66_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::CheckLiveness {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                },
                Action::CheckLiveness {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                },
            ]
        );
        assert_eq!(core.map_states()["mpatha"], "killing");
    }

    #[test]
    fn spanned_group_kills_all_members() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply_dead(&["mpathb"])))
                ),
                Vec::new()
            );
        }
        // mpathb dies: the group closure joins mpatha (VM 101 spans both),
        // so both VMs are killed once.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply_dead(&["mpathb"])))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpathb".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpathb".to_string(),
                },
            ]
        );
    }

    #[test]
    fn all_gone_is_fenced() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // The first gone instance only removes the pin.
        assert_eq!(
            core.step(
                62_400,
                &Observation::Liveness {
                    vmid: 100,
                    pid: 1000,
                    state: Liveness::Gone,
                }
            ),
            Vec::new()
        );
        // The second gone instance completes the episode.
        assert_eq!(
            core.step(
                63_400,
                &Observation::Liveness {
                    vmid: 101,
                    pid: 1010,
                    state: Liveness::Gone,
                }
            ),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha dead, VMs 100, 101 killed".to_string(),
            }]
        );
        // Polling a fenced, still-dead map neither kills nor escalates.
        for poll in 7..13 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(core.map_states()["mpatha"], "fenced");
    }

    #[test]
    fn zombie_until_timeout_escalates() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // Poll 7 + the liveness results: 100 is gone, 101 stays a zombie.
        assert_eq!(
            core.step(66_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::CheckLiveness {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                },
                Action::CheckLiveness {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                },
            ]
        );
        assert_eq!(
            core.step(
                67_400,
                &Observation::Liveness {
                    vmid: 100,
                    pid: 1000,
                    state: Liveness::Gone,
                }
            ),
            Vec::new()
        );
        assert_eq!(
            core.step(
                68_400,
                &Observation::Liveness {
                    vmid: 101,
                    pid: 1010,
                    state: Liveness::Zombie,
                }
            ),
            Vec::new()
        );
        // Polls 8-11: the gone instance is no longer checked, the zombie
        // keeps being checked (the deadline is poll 12 at 91_400).
        for poll in 8..12 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                vec![Action::CheckLiveness {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                }]
            );
        }
        // Poll 12: the deadline passed with the zombie around, so the
        // fencing escalates.
        assert_eq!(
            core.step(91_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![Action::Escalate(EscalationReason::KillTimeout {
                map: "mpatha".to_string(),
                vmids: vec![101],
            })]
        );
        // The escalation fires once per core lifetime; the map stays
        // Escalated.
        assert_eq!(
            core.step(96_400, &Observation::Maps(Ok(reply("mpatha")))),
            Vec::new()
        );
        assert_eq!(core.map_states()["mpatha"], "escalated");
    }

    #[test]
    fn timed_out_liveness_counts_as_alive() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // A timed-out liveness check keeps the instance pinned.
        assert_eq!(
            core.step(
                62_400,
                &Observation::Liveness {
                    vmid: 100,
                    pid: 1000,
                    state: Liveness::TimedOut,
                }
            ),
            Vec::new()
        );
        assert_eq!(
            core.step(
                63_400,
                &Observation::Liveness {
                    vmid: 101,
                    pid: 1010,
                    state: Liveness::TimedOut,
                }
            ),
            Vec::new()
        );
        // Polls 7-11 keep checking, poll 12 escalates with both VMs.
        for poll in 7..12 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                vec![
                    Action::CheckLiveness {
                        vmid: 100,
                        process: QemuProcess {
                            pid: 1000,
                            start_time: 100,
                        },
                    },
                    Action::CheckLiveness {
                        vmid: 101,
                        process: QemuProcess {
                            pid: 1010,
                            start_time: 200,
                        },
                    },
                ]
            );
        }
        assert_eq!(
            core.step(91_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![Action::Escalate(EscalationReason::KillTimeout {
                map: "mpatha".to_string(),
                vmids: vec![100, 101],
            })]
        );
    }

    #[test]
    fn start_time_changed_counts_as_gone() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // A failed kill keeps the instance pinned.
        assert_eq!(
            core.step(
                62_400,
                &Observation::KillResult {
                    vmid: 100,
                    pid: 1000,
                    outcome: KillOutcome::Failed("cannot signal".to_string()),
                }
            ),
            Vec::new()
        );
        // A start-time change means the old instance is gone.
        assert_eq!(
            core.step(
                63_400,
                &Observation::KillResult {
                    vmid: 100,
                    pid: 1000,
                    outcome: KillOutcome::StartTimeChanged,
                }
            ),
            Vec::new()
        );
        assert_eq!(core.map_states()["mpatha"], "killing");
        // The last gone instance completes the episode.
        assert_eq!(
            core.step(
                64_400,
                &Observation::Liveness {
                    vmid: 101,
                    pid: 1010,
                    state: Liveness::Gone,
                }
            ),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha dead, VMs 100, 101 killed".to_string(),
            }]
        );
    }

    #[test]
    fn new_vm_on_fenced_map_is_killed_at_once() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        // Fenced: both instances are gone.
        assert_eq!(
            core.step(
                62_400,
                &Observation::Liveness {
                    vmid: 100,
                    pid: 1000,
                    state: Liveness::Gone,
                }
            ),
            Vec::new()
        );
        assert_eq!(
            core.step(
                63_400,
                &Observation::Liveness {
                    vmid: 101,
                    pid: 1010,
                    state: Liveness::Gone,
                }
            ),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha dead, VMs 100, 101 killed".to_string(),
            }]
        );
        // A new discovery with one more protected VM on the fenced map kills
        // the new instance at once.
        let mut new_instance = discovery();
        new_instance.vms.push(ProtectedVm {
            vmid: 103,
            name: "vm103".to_string(),
            maps: ["mpatha".to_string()].into(),
            process: QemuProcess {
                pid: 1030,
                start_time: 500,
            },
        });
        assert_eq!(
            core.step(64_400, &Observation::Discovery(Ok(new_instance))),
            vec![Action::Kill {
                vmid: 103,
                process: QemuProcess {
                    pid: 1030,
                    start_time: 500,
                },
                map: "mpatha".to_string(),
            }]
        );
        assert_eq!(core.map_states()["mpatha"], "killing");
        // The new instance goes too: the episode completes and the map is
        // fenced again.
        assert_eq!(
            core.step(
                65_400,
                &Observation::Liveness {
                    vmid: 103,
                    pid: 1030,
                    state: Liveness::Gone,
                }
            ),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha dead, VMs 103 killed".to_string(),
            }]
        );
        // A restarted VM (a new process under the same vmid) is a new
        // instance and is killed as well; the pinned ones are not.
        let mut restarted = discovery();
        restarted.vms[0].process = QemuProcess {
            pid: 1100,
            start_time: 500,
        };
        assert_eq!(
            core.step(66_400, &Observation::Discovery(Ok(restarted))),
            vec![Action::Kill {
                vmid: 100,
                process: QemuProcess {
                    pid: 1100,
                    start_time: 500,
                },
                map: "mpatha".to_string(),
            }]
        );
        assert_eq!(core.map_states()["mpatha"], "killing");
    }

    #[test]
    fn dead_map_without_vms_only_warns() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..6 {
            let mut maps = reply_dead(&["mpathd"]);
            maps.push(map("mpathd", Some("off"), false));
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(maps.clone()))
                ),
                Vec::new()
            );
        }
        // The trigger fires but no protected VM uses the map: a WARNING
        // issue only, no kill or escalation.
        let mut maps = reply_dead(&["mpathd"]);
        maps.push(map("mpathd", Some("off"), false));
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(maps.clone()))),
            vec![Action::SetIssue {
                key: "map_mpathd".to_string(),
                level: IssueLevel::Warning,
                message: "map mpathd dead, no protected VMs".to_string(),
            }]
        );
        // The episode does not warn again; the map stays Failing.
        assert_eq!(
            core.step(66_400, &Observation::Maps(Ok(maps.clone()))),
            Vec::new()
        );
        assert_eq!(core.map_states()["mpathd"], "failing");
    }

    /// A discovery with the single protected VM 100 on mpatha.
    fn discovery_100() -> Discovery {
        Discovery {
            vms: vec![ProtectedVm {
                vmid: 100,
                name: "vm100".to_string(),
                maps: ["mpatha".to_string()].into(),
                process: QemuProcess {
                    pid: 1000,
                    start_time: 100,
                },
            }],
            warnings: Vec::new(),
        }
    }

    /// The successful `Maps` reply with `dead` dead and the other maps
    /// alive; `queueing` is the runtime state of the dead map.
    fn reply_with(dead: &str, queueing: &str) -> Vec<MultipathMap> {
        ["mpatha", "mpathb", "mpathc"]
            .iter()
            .map(|name| {
                if *name == dead {
                    map(name, Some(queueing), false)
                } else {
                    map(name, None, true)
                }
            })
            .collect()
    }

    #[test]
    fn vanished_unused_map_never_escalates() {
        // No protected VM is ever known for the vanished map: the trigger
        // fires once as a WARNING (the escalation is suppressed), the
        // forgotten map leaves the state machine and no SysRq escalation
        // ever fires.
        let mut core = FencingCore::new(opts());
        // Polls 1-5: the unused map is dead with no usable queueing state;
        // the debounce has not passed yet.
        for poll in 1..6 {
            let mut maps = reply_dead(&[]);
            maps.push(map("mpathx", None, false));
            assert_eq!(
                core.step(36_400 + (poll - 1) * 5_000, &Observation::Maps(Ok(maps))),
                Vec::new()
            );
        }
        // Poll 6: the map vanished from the successful reply (the operator
        // removed the unused LUN). The episode fires with no protected VM
        // known: WARNING only, and the forgotten map leaves the state
        // machine.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply_dead(&[])))),
            vec![
                Action::SetIssue {
                    key: "map_mpathx".to_string(),
                    level: IssueLevel::Warning,
                    message: "map mpathx dead, no protected VMs; no usable queue time".to_string(),
                },
                Action::ClearIssue {
                    key: "map_mpathx".to_string(),
                },
            ]
        );
        // The map is gone from the state machine: later polls are silent.
        for poll in 7..10 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply_dead(&[])))
                ),
                Vec::new()
            );
        }
        assert!(!core.map_states().contains_key("mpathx"));
    }

    #[test]
    fn unused_map_queueing_on_only_warns() {
        // An unused map with queueing "on" fires the escalation trigger but
        // no protected VM is known: the escalation is suppressed to a
        // WARNING and the map keeps waiting for a discovery.
        let mut core = FencingCore::new(opts());
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply_with("mpatha", "on")))
                ),
                Vec::new()
            );
        }
        // Poll 6: the QueuesForever trigger fires but the group has no
        // known protected VM: WARNING only, never Action::Escalate.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply_with("mpatha", "on")))),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha dead, no protected VMs; queues forever".to_string(),
            }]
        );
        // Further polls are silent while the map stays dead and unused.
        assert_eq!(
            core.step(66_400, &Observation::Maps(Ok(reply_with("mpatha", "on")))),
            Vec::new()
        );
        assert_eq!(core.map_states()["mpatha"], "failing");
    }

    #[test]
    fn kill_after_late_discovery() {
        // The kill trigger fires while no discovery is known: the map stays
        // Failing with a WARNING. The first successful discovery afterwards
        // reveals the protected VM, so the kill fires then.
        let mut core = FencingCore::new(opts());
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        // Poll 6: the trigger fires but no protected VM is known yet: the
        // warning stands in for the kill.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha dead, no protected VMs".to_string(),
            }]
        );
        // The late discovery reveals the protected VM on the dead map: the
        // pending kill fires now, with a fresh deadline.
        assert_eq!(
            core.step(66_400, &Observation::Discovery(Ok(discovery_100()))),
            vec![
                Action::ClearIssue {
                    key: "map_mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
        assert_eq!(core.map_states()["mpatha"], "killing");
    }

    #[test]
    fn escalation_after_late_discovery() {
        // The escalation trigger fired while no protected VM was known; once
        // the discovery reveals one, the escalation fires.
        let mut core = FencingCore::new(opts());
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply_with("mpatha", "on")))
                ),
                Vec::new()
            );
        }
        // Poll 6: suppressed to the WARNING (see unused_map_queueing_on_only_warns).
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply_with("mpatha", "on")))),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha dead, no protected VMs; queues forever".to_string(),
            }]
        );
        // The late discovery reveals the protected VM: the suppressed
        // QueuesForever escalation fires now.
        assert_eq!(
            core.step(66_400, &Observation::Discovery(Ok(discovery_100()))),
            vec![
                Action::ClearIssue {
                    key: "map_mpatha".to_string(),
                },
                Action::Escalate(EscalationReason::QueuesForever {
                    map: "mpatha".to_string(),
                }),
            ]
        );
        assert_eq!(core.map_states()["mpatha"], "escalated");
    }

    #[test]
    fn uses_last_successful_discovery() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        // A failed discovery keeps the last successful one.
        assert_eq!(
            core.step(
                32_400,
                &Observation::Discovery(Err("discovery hung".to_string()))
            ),
            Vec::new()
        );
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        // The kill set comes from the last successful discovery.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply("mpatha")))),
            vec![
                Action::Kill {
                    vmid: 100,
                    process: QemuProcess {
                        pid: 1000,
                        start_time: 100,
                    },
                    map: "mpatha".to_string(),
                },
                Action::Kill {
                    vmid: 101,
                    process: QemuProcess {
                        pid: 1010,
                        start_time: 200,
                    },
                    map: "mpatha".to_string(),
                },
            ]
        );
    }

    /// A PID directory listing observation.
    fn pid_listing(pids: &[(u64, u32)]) -> Observation {
        Observation::PidDir(pids.iter().copied().collect())
    }

    /// The merged config of one map; `no_path_retry` is the only value the
    /// caller cares about, the timeouts default to a sane `fast_io_fail_tmo`
    /// and the transport is unknown.
    fn config1(name: &str, no_path_retry: Option<&str>) -> BTreeMap<String, MapConfig> {
        let mut configs = BTreeMap::new();
        configs.insert(
            name.to_string(),
            MapConfig {
                name: name.to_string(),
                no_path_retry: no_path_retry.map(str::to_string),
                polling_interval_s: None,
                dev_loss_tmo: None,
                fast_io_fail_tmo: Some("5".to_string()),
                queue_without_daemon: None,
                transport: Transport::Other,
            },
        );
        configs
    }

    #[test]
    fn new_pid_file_requests_discovery() {
        let mut core = FencingCore::new(opts());
        // The first listing only records: the PID files that were already
        // there at start must not request a discovery.
        assert_eq!(core.step(1_000, &pid_listing(&[(100, 1000)])), Vec::new());
        // A new PID file requests a discovery run.
        assert_eq!(
            core.step(6_000, &pid_listing(&[(100, 1000), (101, 1010)])),
            vec![Action::RunDiscovery]
        );
        // While the run is in flight, further changes merge into the
        // follow-up run.
        assert_eq!(
            core.step(
                11_000,
                &pid_listing(&[(100, 1000), (101, 1010), (102, 1020)])
            ),
            Vec::new()
        );
        // DiscoveryDone starts exactly one follow-up run.
        assert_eq!(
            core.step(16_000, &Observation::DiscoveryDone),
            vec![Action::RunDiscovery]
        );
        // Without a change, the next DiscoveryDone does nothing.
        assert_eq!(core.step(21_000, &Observation::DiscoveryDone), Vec::new());
    }

    #[test]
    fn changed_pid_requests_discovery() {
        let mut core = FencingCore::new(opts());
        assert_eq!(core.step(1_000, &pid_listing(&[(100, 1000)])), Vec::new());
        // The same VM under a new PID (restarted) requests a discovery.
        assert_eq!(
            core.step(6_000, &pid_listing(&[(100, 2000)])),
            vec![Action::RunDiscovery]
        );
    }

    #[test]
    fn requests_merge_while_running() {
        let mut core = FencingCore::new(opts());
        assert_eq!(core.step(1_000, &pid_listing(&[(100, 1000)])), Vec::new());
        // A change starts a discovery run ...
        assert_eq!(
            core.step(6_000, &pid_listing(&[(100, 1000), (101, 1010)])),
            vec![Action::RunDiscovery]
        );
        // ... and three further changes while it is in flight merge into
        // one follow-up run.
        assert_eq!(
            core.step(
                11_000,
                &pid_listing(&[(100, 1000), (101, 1010), (102, 1020)])
            ),
            Vec::new()
        );
        assert_eq!(
            core.step(
                16_000,
                &pid_listing(&[(100, 2000), (101, 1010), (102, 1020)])
            ),
            Vec::new()
        );
        assert_eq!(
            core.step(
                21_000,
                &pid_listing(&[(100, 3000), (101, 1010), (102, 1020)])
            ),
            Vec::new()
        );
        // The merged changes produce exactly one follow-up run.
        assert_eq!(
            core.step(26_000, &Observation::DiscoveryDone),
            vec![Action::RunDiscovery]
        );
        assert_eq!(core.step(31_000, &Observation::DiscoveryDone), Vec::new());
    }

    #[test]
    fn removed_pid_file_does_nothing() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(1_000, &pid_listing(&[(100, 1000), (101, 1010)])),
            Vec::new()
        );
        // A removed PID file triggers nothing; the next regular discovery
        // prunes the VM.
        assert_eq!(core.step(6_000, &pid_listing(&[(100, 1000)])), Vec::new());
        // An unchanged listing also triggers nothing.
        assert_eq!(core.step(11_000, &pid_listing(&[(100, 1000)])), Vec::new());
    }

    #[test]
    fn multipathd_down_while_healthy_only_reports() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..4 {
            assert_eq!(
                core.step(
                    36_400 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply_dead(&[])))
                ),
                Vec::new()
            );
        }
        // multipathd stops answering while every map is healthy: only the
        // CRITICAL issue is reported, the evaluation is paused.
        assert_eq!(
            core.step(
                51_400,
                &Observation::Maps(Err("connection refused".to_string()))
            ),
            vec![Action::SetIssue {
                key: "multipathd".to_string(),
                level: IssueLevel::Critical,
                message: "multipathd unreachable: connection refused".to_string(),
            }]
        );
        // The issue is not repeated while multipathd stays down.
        assert_eq!(
            core.step(
                56_400,
                &Observation::Maps(Err("connection refused".to_string()))
            ),
            Vec::new()
        );
        // The first successful reply clears the issue.
        assert_eq!(
            core.step(61_400, &Observation::Maps(Ok(reply_dead(&[])))),
            vec![Action::ClearIssue {
                key: "multipathd".to_string(),
            }]
        );
    }

    #[test]
    fn multipathd_down_while_failing_kills_at_config_deadline() {
        let mut core = FencingCore::new(opts());
        // The config: no_path_retry 12 with a 5 s polling interval.
        let mut config = config1("mpatha", Some("12"));
        config.get_mut("mpatha").unwrap().polling_interval_s = Some(5);
        assert_eq!(core.step(30_000, &Observation::Config(config)), Vec::new());
        // The discovery knows VM 100 on mpatha.
        assert_eq!(
            core.step(31_000, &Observation::Discovery(Ok(discovery_100()))),
            Vec::new()
        );
        // The map is seen dead with an unknown queueing state at 35_000
        // (the first dead poll): the config deadline decides.
        let dead_unknown: Vec<MultipathMap> = ["mpatha", "mpathb", "mpathc"]
            .iter()
            .map(|name| map(name, None, *name != "mpatha"))
            .collect();
        assert_eq!(
            core.step(35_000, &Observation::Maps(Ok(dead_unknown))),
            Vec::new()
        );
        // multipathd stops answering from 40_000 on: the first failed poll
        // reports the CRITICAL issue; the failing map keeps counting dead
        // polls and the config deadline decides (since 35_000 +
        // max(6*5 s, 12*5 s + 5 s margin) = 100_000).
        assert_eq!(
            core.step(
                40_000,
                &Observation::Maps(Err("connection refused".to_string()))
            ),
            vec![Action::SetIssue {
                key: "multipathd".to_string(),
                level: IssueLevel::Critical,
                message: "multipathd unreachable: connection refused".to_string(),
            }]
        );
        for t in [
            45_000, 50_000, 55_000, 60_000, 65_000, 70_000, 75_000, 80_000, 85_000, 90_000, 95_000,
        ] {
            assert_eq!(
                core.step(t, &Observation::Maps(Err("connection refused".to_string()))),
                Vec::new()
            );
        }
        // At 100_000 the config deadline passed: the kill proceeds.
        assert_eq!(
            core.step(
                100_000,
                &Observation::Maps(Err("connection refused".to_string()))
            ),
            vec![Action::Kill {
                vmid: 100,
                process: QemuProcess {
                    pid: 1000,
                    start_time: 100,
                },
                map: "mpatha".to_string(),
            }]
        );
        // The liveness checks keep going on every failed poll.
        assert_eq!(
            core.step(
                105_000,
                &Observation::Maps(Err("connection refused".to_string()))
            ),
            vec![Action::CheckLiveness {
                vmid: 100,
                process: QemuProcess {
                    pid: 1000,
                    start_time: 100,
                },
            }]
        );
    }

    #[test]
    fn config_queue_not_active_warns() {
        let mut core = FencingCore::new(opts());
        // The runtime shows a numeric countdown (not queueing forever).
        assert_eq!(
            core.step(
                31_400,
                &Observation::Maps(Ok(reply_with("mpatha", "61 sec")))
            ),
            Vec::new()
        );
        // The config says queue: configured but not active.
        assert_eq!(
            core.step(
                36_400,
                &Observation::Config(config1("mpatha", Some("queue")))
            ),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: no_path_retry queue configured but not active".to_string(),
            }]
        );
        // The config changes back to a numeric value: the condition is
        // gone and the issue is cleared.
        assert_eq!(
            core.step(41_400, &Observation::Config(config1("mpatha", Some("12")))),
            vec![Action::ClearIssue {
                key: "config_mpatha".to_string(),
            }]
        );
    }

    #[test]
    fn runtime_on_is_critical() {
        let mut core = FencingCore::new(opts());
        // The runtime shows forever-queueing.
        assert_eq!(
            core.step(31_400, &Observation::Maps(Ok(reply_with("mpatha", "on")))),
            Vec::new()
        );
        // A numeric config does not change the runtime verdict: the
        // CRITICAL says the fencing action is the SysRq reset.
        assert_eq!(
            core.step(36_400, &Observation::Config(config1("mpatha", Some("12")))),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha: queues forever, node reset on failure".to_string(),
            }]
        );
    }

    #[test]
    fn dev_loss_infinity_ignored_on_iscsi() {
        let mut core = FencingCore::new(opts());
        let mut config = config1("mpatha", None);
        config.get_mut("mpatha").unwrap().dev_loss_tmo = Some("infinity".to_string());
        config.get_mut("mpatha").unwrap().transport = Transport::Iscsi;
        // iSCSI maps are exempt: multipathd ignores dev_loss_tmo there.
        assert_eq!(core.step(31_000, &Observation::Config(config)), Vec::new());
    }

    #[test]
    fn dev_loss_infinity_warns_on_fc() {
        let mut core = FencingCore::new(opts());
        let mut config = config1("mpatha", None);
        config.get_mut("mpatha").unwrap().dev_loss_tmo = Some("infinity".to_string());
        config.get_mut("mpatha").unwrap().transport = Transport::Fc;
        assert_eq!(
            core.step(31_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: dev_loss_tmo infinity, paths not removed in time".to_string(),
            }]
        );
    }

    #[test]
    fn config_fail_zero_warns() {
        let mut core = FencingCore::new(opts());
        // no_path_retry fail: the VMs see I/O errors before the kill.
        assert_eq!(
            core.step(
                31_000,
                &Observation::Config(config1("mpatha", Some("fail")))
            ),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message:
                    "map mpatha: no_path_retry fail: VMs get I/O errors before they are killed"
                        .to_string(),
            }]
        );
        // The same for the numeric 0.
        assert_eq!(
            core.step(36_000, &Observation::Config(config1("mpatha", Some("0")))),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: no_path_retry 0: VMs get I/O errors before they are killed"
                    .to_string(),
            }]
        );
    }

    #[test]
    fn queue_without_daemon_warns() {
        let mut core = FencingCore::new(opts());
        let mut config = config1("mpatha", None);
        config.get_mut("mpatha").unwrap().queue_without_daemon = Some(true);
        assert_eq!(
            core.step(31_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: queue_without_daemon on: queues forever if multipathd dies"
                    .to_string(),
            }]
        );
    }

    #[test]
    fn fast_io_fail_tmo_checks() {
        let mut core = FencingCore::new(opts());
        // Not numeric: the old check is kept.
        let mut config = config1("mpatha", None);
        config.get_mut("mpatha").unwrap().fast_io_fail_tmo = Some("off".to_string());
        assert_eq!(
            core.step(31_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: fast_io_fail_tmo is set to 'off' instead of a low numeric value like 5"
                    .to_string(),
            }]
        );
        // Numeric but not lower than a numeric dev_loss_tmo.
        let mut config = config1("mpatha", None);
        let cfg = config.get_mut("mpatha").unwrap();
        cfg.dev_loss_tmo = Some("5".to_string());
        cfg.fast_io_fail_tmo = Some("10".to_string());
        assert_eq!(
            core.step(36_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: fast_io_fail_tmo (10s) must be lower than dev_loss_tmo (5s)"
                    .to_string(),
            }]
        );
        // A numeric fast_io_fail_tmo below an unset dev_loss_tmo: no issue.
        assert_eq!(
            core.step(41_000, &Observation::Config(config1("mpatha", None))),
            vec![Action::ClearIssue {
                key: "config_mpatha".to_string(),
            }]
        );
    }

    #[test]
    fn discovery_warnings_set_and_clear_issues() {
        let mut core = FencingCore::new(opts());
        // A discovery that cannot protect one of its disks.
        let mut discovery = discovery_100();
        discovery.warnings.push(DiscoveryWarning::ThinOnMultipath {
            vmid: 101,
            disk: "scsi1".to_string(),
            storage: "vmdata".to_string(),
        });
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery))),
            vec![Action::SetIssue {
                key: "unprotected_101".to_string(),
                level: IssueLevel::Warning,
                message: "VM 101 disk scsi1 on LVM-thin storage vmdata on multipath, not protected"
                    .to_string(),
            }]
        );
        // The next discovery no longer reports the warning: the issue is
        // cleared.
        assert_eq!(
            core.step(61_400, &Observation::Discovery(Ok(discovery_100()))),
            vec![Action::ClearIssue {
                key: "unprotected_101".to_string(),
            }]
        );
        // A failed discovery changes nothing.
        assert_eq!(
            core.step(
                66_400,
                &Observation::Discovery(Err("pvesh down".to_string()))
            ),
            Vec::new()
        );
    }
}
