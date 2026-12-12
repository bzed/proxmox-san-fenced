//! The pure fencing decision core.
//!
//! [`FencingCore::step`] turns one [`Observation`] into the list of
//! [`Action`]s the driver has to carry out, combining the per-map trigger
//! ([`next_phase`](super::trigger::next_phase)) with the last known
//! occurrences. The core owns no I/O, clock or global state: recordings feed
//! it and it answers with the same actions every time (see
//! `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! The kill-episode handling lives in [`super::episodes`] (applying the
//! trigger events, the liveness checks, the escalation sweep and the fenced
//! completion), the discovery handling in [`super::discovery`] (storing the
//! last successful discovery and re-arming the recorded events). This file
//! keeps the observation dispatch, the map-phase bookkeeping of the successful
//! polls and the config policy issues. The merged multipathd configs are
//! retained per map by [`super::config_store`]: a degraded poll (a map with
//! `vend`/`prod` `"##"`, a failed config query) never replaces a good config,
//! and a map's config is forgotten together with its phase.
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
//!   VM, leaves the state machine: its phase, pending event and retained
//!   config are dropped and its issue cleared, so forgotten maps do not
//!   accumulate state. The same holds for a `Fenced` or `Escalated` map (an
//!   unused or flushed map vanishes from multipathd), with a WARNING log
//!   line; a `Killing` map stays until its episode completes.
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

use libpve_san::Discovery;

use super::config_store::ConfigStore;
use super::kills::KillTracker;
use super::map::MultipathMap;
use super::pid_watch::PidWatch;
use super::policy;
use super::trigger::{next_phase, MapPhase, PendingFire};
use super::types::{Action, CoreOptions, IssueLevel, KillOutcome, Liveness, Observation};

/// The pure decision core of the SAN fencer.
///
/// Keeps the phase of every monitored map, the last multipathd config and
/// the last successful discovery, and maps the trigger events of the polls
/// to the actions the driver performs.
pub struct FencingCore {
    /// The effective options of the core.
    pub(super) opts: CoreOptions,
    /// The phase of every monitored map, keyed by map name.
    pub(super) map_phases: BTreeMap<String, MapPhase>,
    /// The retained merged multipathd config, keyed by map name.
    map_configs: ConfigStore,
    /// The last successful `show maps json` reply, keyed by map name; the
    /// config policy evaluates the runtime queueing state against it.
    last_maps: BTreeMap<String, MultipathMap>,
    /// The last successful discovery, used for the kill set.
    pub(super) last_discovery: Option<Discovery>,
    /// The killed-instance bookkeeping of the trigger events.
    pub(super) killers: KillTracker,
    /// Trigger events that fired while the map's group had no known
    /// protected VM; each fires when a later discovery reveals one
    /// ([`PendingFire`]).
    pub(super) pending_fires: BTreeMap<String, PendingFire>,
    /// Whether the SysRq escalation already fired once; the plan's
    /// "Escalate" action is emitted once per core lifetime.
    pub(super) escalation_fired: bool,
    /// The PID directory watch: new or changed VMs request a discovery run.
    pid_watch: PidWatch,
    /// The config policy issues currently reported, keyed by issue key
    /// (`config_<name>`); the diff against the new evaluation drives the
    /// SetIssue/ClearIssue actions.
    config_issues: BTreeMap<String, (IssueLevel, String)>,
    /// The maps whose harmless `dev_loss_tmo` infinity was already logged;
    /// the Info line is emitted when a map enters the set.
    infinity_logged: BTreeSet<String>,
    /// The discovery warnings currently reported, keyed by issue key
    /// (`unprotected_<vmid>`).
    pub(super) unprotected: BTreeMap<String, String>,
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
            map_configs: ConfigStore::default(),
            last_maps: BTreeMap::new(),
            last_discovery: None,
            killers: KillTracker::default(),
            pending_fires: BTreeMap::new(),
            escalation_fired: false,
            pid_watch: PidWatch::new(),
            config_issues: BTreeMap::new(),
            infinity_logged: BTreeSet::new(),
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
                self.map_configs.update(configs, &self.last_maps);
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
        // A map that vanished from a successful reply leaves the state
        // machine when nothing is left to wait for: its episode already fired
        // (the WARNING went out) and its group has no known protected VM, or
        // its VMs were already fenced or escalated. The forgotten map must
        // not accumulate state, and its issue is cleared because the
        // condition is gone. A `Killing` map stays until its episode
        // completes; a `Failing` map that did not fire yet keeps counting.
        let forgotten: Vec<(String, bool)> = self
            .map_phases
            .iter()
            .filter(|(name, _)| !maps.iter().any(|map| map.name == **name))
            .filter_map(|(name, phase)| match phase {
                MapPhase::Failing {
                    kill_fired: true, ..
                } if self
                    .killers
                    .plan(name, self.last_discovery.as_ref())
                    .is_empty() =>
                {
                    Some((name.clone(), false))
                }
                MapPhase::Fenced | MapPhase::Escalated => Some((name.clone(), true)),
                MapPhase::Healthy | MapPhase::Failing { .. } | MapPhase::Killing { .. } => None,
            })
            .collect();
        for (name, after_fencing) in forgotten {
            self.map_phases.remove(&name);
            self.pending_fires.remove(&name);
            self.map_configs.forget(&name);
            actions.push(Action::ClearIssue {
                key: format!("map_{name}"),
            });
            if after_fencing {
                actions.push(Action::Log {
                    level: IssueLevel::Warning,
                    message: format!(
                        "map {name} vanished from multipathd after fencing; forgetting it"
                    ),
                });
            }
        }
        self.liveness_checks(&killing_before, now_ms, &mut actions);
        actions
    }

    /// Re-evaluates the config policy of every known map and returns the
    /// SetIssue/ClearIssue actions for the difference against the last
    /// reported issues; a map whose findings changed is re-set with the new
    /// level and message.
    fn config_issue_actions(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut issues: BTreeMap<String, (IssueLevel, String)> = BTreeMap::new();
        for (name, config) in self.map_configs.iter() {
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
        let infinite: BTreeSet<String> = self
            .map_configs
            .iter()
            .filter(|(_, config)| policy::dev_loss_infinite_but_harmless(config))
            .map(|(name, _)| name.clone())
            .collect();
        for name in infinite.difference(&self.infinity_logged) {
            actions.push(Action::Log {
                level: IssueLevel::Info,
                message: format!(
                    "map {name}: dev_loss_tmo infinity, dead path devices are never removed (harmless while fast_io_fail_tmo is active)"
                ),
            });
        }
        self.infinity_logged = infinite;
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::testutil::{
        config1, discovery, discovery_100, map, opts, pid_listing, reply, reply_dead, reply_with,
    };
    use crate::fencing::{PathTimeouts, Transport};
    use libpve_san::QemuProcess;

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
    fn empty_config_while_multipathd_down_keeps_the_config_deadline() {
        // The driver feeds `Config({})` after every failed poll (no maps, no
        // config text): the retained config must keep deciding the kill, the
        // map must not escalate for a missing queue time.
        let mut core = FencingCore::new(opts());
        let mut config = config1("mpatha", Some("12"));
        config.get_mut("mpatha").unwrap().polling_interval_s = Some(5);
        assert_eq!(core.step(30_000, &Observation::Config(config)), Vec::new());
        assert_eq!(
            core.step(31_000, &Observation::Discovery(Ok(discovery_100()))),
            Vec::new()
        );
        let dead_unknown: Vec<MultipathMap> = ["mpatha", "mpathb", "mpathc"]
            .iter()
            .map(|name| map(name, None, *name != "mpatha"))
            .collect();
        assert_eq!(
            core.step(35_000, &Observation::Maps(Ok(dead_unknown))),
            Vec::new()
        );
        for t in (40_000..100_000).step_by(5_000) {
            let down = core.step(t, &Observation::Maps(Err("connection refused".to_string())));
            if t == 40_000 {
                assert_eq!(
                    down,
                    vec![Action::SetIssue {
                        key: "multipathd".to_string(),
                        level: IssueLevel::Critical,
                        message: "multipathd unreachable: connection refused".to_string(),
                    }]
                );
            } else {
                assert_eq!(down, Vec::new(), "no action at {t}");
            }
            assert_eq!(
                core.step(t, &Observation::Config(BTreeMap::new())),
                Vec::new(),
                "an empty config at {t} changes nothing"
            );
        }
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
    }

    #[test]
    fn vanished_failing_map_keeps_its_config() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(30_000, &Observation::Maps(Ok(reply_dead(&[])))),
            Vec::new()
        );
        let issue = Action::SetIssue {
            key: "config_mpatha".to_string(),
            level: IssueLevel::Warning,
            message: "map mpatha: no_path_retry fail: VMs get I/O errors before they are killed"
                .to_string(),
        };
        assert_eq!(
            core.step(
                31_000,
                &Observation::Config(config1("mpatha", Some("fail")))
            ),
            vec![issue.clone()]
        );
        // The map is dead (Failing), then disappears from the reply: its
        // config, and with it the policy issue, stays.
        assert_eq!(
            core.step(35_000, &Observation::Maps(Ok(reply("mpatha")))),
            Vec::new()
        );
        let vanished: Vec<MultipathMap> = reply("mpatha").into_iter().skip(1).collect();
        assert_eq!(
            core.step(40_000, &Observation::Maps(Ok(vanished))),
            Vec::new()
        );
        assert_eq!(
            core.step(41_000, &Observation::Config(BTreeMap::new())),
            Vec::new()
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
    fn dev_loss_infinity_on_fc_logs_once_without_issue() {
        let mut core = FencingCore::new(opts());
        let mut config = config1("mpatha", None);
        config.get_mut("mpatha").unwrap().dev_loss_tmo = Some("infinity".to_string());
        config.get_mut("mpatha").unwrap().transport = Transport::Fc;
        // fast_io_fail_tmo 5 is active: no issue, one Info line.
        assert_eq!(
            core.step(31_000, &Observation::Config(config.clone())),
            vec![Action::Log {
                level: IssueLevel::Info,
                message: "map mpatha: dev_loss_tmo infinity, dead path devices are never removed (harmless while fast_io_fail_tmo is active)".to_string(),
            }]
        );
        // Not repeated while the condition stays.
        assert_eq!(
            core.step(36_000, &Observation::Config(config.clone())),
            Vec::new()
        );
    }

    #[test]
    fn fc_fast_io_fail_off_is_critical_from_the_first_config() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(30_000, &Observation::Maps(Ok(reply_dead(&[])))),
            Vec::new()
        );
        let mut config = config1("mpatha", Some("15"));
        let cfg = config.get_mut("mpatha").unwrap();
        cfg.transport = Transport::Fc;
        cfg.dev_loss_tmo = Some("infinity".to_string());
        cfg.fast_io_fail_tmo = Some("off".to_string());
        cfg.path_timeouts = vec![PathTimeouts::FcRport {
            rport: "rport-6:0-0".to_string(),
            port_state: Some("Online".to_string()),
            dev_loss_tmo: Some("600".to_string()),
            fast_io_fail_tmo: Some("off".to_string()),
        }];
        assert_eq!(
            core.step(31_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Critical,
                message: "map mpatha: fast_io_fail_tmo is off on rport-6:0-0: paths never fail while the link is down, no fencing until dev_loss_tmo expires".to_string(),
            }]
        );
    }

    #[test]
    fn config_fail_zero_warns() {
        let mut core = FencingCore::new(opts());
        // A maps reply first: the map's device identity is known, so a new
        // config replaces the retained one.
        assert_eq!(
            core.step(30_000, &Observation::Maps(Ok(reply_dead(&[])))),
            Vec::new()
        );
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
        // A maps reply first: the map's device identity is known, so a new
        // config replaces the retained one.
        assert_eq!(
            core.step(30_000, &Observation::Maps(Ok(reply_dead(&[])))),
            Vec::new()
        );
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
        // Numeric but not below the effective dev_loss_tmo.
        let mut config = config1("mpatha", None);
        let cfg = config.get_mut("mpatha").unwrap();
        cfg.dev_loss_tmo = Some("5".to_string());
        cfg.fast_io_fail_tmo = Some("10".to_string());
        assert_eq!(
            core.step(36_000, &Observation::Config(config)),
            vec![Action::SetIssue {
                key: "config_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha: fast_io_fail_tmo (10s) is not below the effective dev_loss_tmo (5s)"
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
}
