//! The kill-episode handling of the decision core.
//!
//! This file holds the parts of [`FencingCore`] that turn a fired
//! [`TriggerEvent`] into actions and drive the episode to completion:
//! [`FencingCore::apply_trigger`] maps the events to the `Kill`/`Escalate`
//! actions (suppressing them to a WARNING when no protected VM is known),
//! [`FencingCore::liveness_checks`] repeats the liveness requests of the
//! killed episodes, [`FencingCore::escalation_sweep`] escalates the
//! timed-out kills and [`FencingCore::complete_fenced_maps`] fences the
//! maps whose every pinned instance is gone.
//!
//! # Invariants
//!
//! - Pure: this moves no state the core does not own; the phase moves
//!   follow the trigger events one-to-one.
//! - A trigger event fires once per death episode: `apply_trigger` records
//!   suppressed events as [`PendingFire`] and only the re-arm path of the
//!   trigger fires them again.
//! - The `Escalate` action fires once per core lifetime; the map still
//!   moves past a re-escalation to `Escalated`.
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

use super::core::FencingCore;
use super::trigger::{MapPhase, PendingFire, TriggerEvent};
use super::types::{Action, EscalationReason, IssueLevel};

impl FencingCore {
    /// A snapshot of the currently Killing maps and their kill deadlines,
    /// taken before the map phases advance: the poll that fires the kill must
    /// not check the liveness of the fresh episode in the same poll.
    pub(super) fn killing_maps(&self) -> Vec<(String, u64)> {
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
    pub(super) fn apply_trigger(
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
    pub(super) fn liveness_checks(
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

    /// Escalates every `Killing` map whose `kill_timeout` deadline passed
    /// while a pinned instance is still alive. The `Escalate` action fires
    /// once per core lifetime; the map still moves past the re-escalation to
    /// `Escalated`.
    pub(super) fn escalation_sweep(&mut self, now_ms: u64, actions: &mut Vec<Action>) {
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
    pub(super) fn complete_fenced_maps(&mut self, actions: &mut Vec<Action>) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::testutil::{discovery, map, opts, reply, reply_dead, reply_with};
    use crate::fencing::types::{KillOutcome, Liveness, Observation};
    use libpve_san::QemuProcess;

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
    fn vanished_fenced_map_is_forgotten_and_a_reappearing_one_only_warns() {
        let mut core = FencingCore::new(opts());
        assert_eq!(
            core.step(31_400, &Observation::Discovery(Ok(discovery()))),
            Vec::new()
        );
        for poll in 1..7 {
            core.step(
                36_400 + (poll - 1) * 5_000,
                &Observation::Maps(Ok(reply("mpatha"))),
            );
        }
        for (vmid, pid) in [(100, 1000), (101, 1010)] {
            core.step(
                62_400,
                &Observation::Liveness {
                    vmid,
                    pid,
                    state: Liveness::Gone,
                },
            );
        }
        assert_eq!(core.map_states()["mpatha"], "fenced");

        // The map disappears from a successful reply (the LUN was removed
        // after the fencing): the phase is dropped and the CRITICAL issue
        // cleared, with a WARNING log line.
        assert_eq!(
            core.step(
                70_000,
                &Observation::Maps(Ok(reply_dead(&[])[1..].to_vec()))
            ),
            vec![
                Action::ClearIssue {
                    key: "map_mpatha".to_string(),
                },
                Action::Log {
                    level: IssueLevel::Warning,
                    message: "map mpatha vanished from multipathd after fencing; forgetting it"
                        .to_string(),
                },
            ]
        );
        assert!(!core.map_states().contains_key("mpatha"));

        // The map comes back dead: its VMs were killed already, so the
        // episode finds no protected VM and only warns.
        for poll in 1..6 {
            assert_eq!(
                core.step(
                    75_000 + (poll - 1) * 5_000,
                    &Observation::Maps(Ok(reply("mpatha")))
                ),
                Vec::new()
            );
        }
        assert_eq!(
            core.step(95_000, &Observation::Maps(Ok(reply("mpatha")))),
            vec![Action::SetIssue {
                key: "map_mpatha".to_string(),
                level: IssueLevel::Warning,
                message: "map mpatha dead, no protected VMs".to_string(),
            }]
        );
    }

    #[test]
    fn vanished_escalated_map_is_forgotten() {
        let mut core = FencingCore::new(opts());
        core.map_phases
            .insert("mpatha".to_string(), MapPhase::Escalated);
        assert_eq!(
            core.step(
                70_000,
                &Observation::Maps(Ok(reply_dead(&[])[1..].to_vec()))
            ),
            vec![
                Action::ClearIssue {
                    key: "map_mpatha".to_string(),
                },
                Action::Log {
                    level: IssueLevel::Warning,
                    message: "map mpatha vanished from multipathd after fencing; forgetting it"
                        .to_string(),
                },
            ]
        );
        assert!(!core.map_states().contains_key("mpatha"));
    }
}
