//! The discovery handling of the decision core.
//!
//! This file holds the part of [`FencingCore`] that takes the last
//! successful discovery: [`FencingCore::step_discovery`] stores it, reports
//! the discovery warnings as per-VM issues and re-arms the maps whose
//! trigger events fired while no protected VM was known — a protected VM on
//! a `Fenced` map whose instance is not pinned yet is killed at once.
//!
//! # Invariants
//!
//! - Pure: the discovery is an input; no I/O, no clock. The core keeps the
//!   last successful discovery, so a failed discovery changes nothing.
//! - A recorded [`PendingFire`] (the trigger fired while no protected VM was
//!   known) fires with the first discovery that reveals a protected VM on
//!   the map's group; a group still without one keeps its event recorded.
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

use libpve_san::{Discovery, DiscoveryWarning};

use super::core::FencingCore;
use super::trigger::{MapPhase, PendingFire};
use super::types::{Action, IssueLevel};

impl FencingCore {
    /// A successful discovery re-arms the maps whose trigger event fired
    /// while no protected VM was known: the recorded kill or escalation
    /// fires now. A protected VM on a `Fenced` map whose instance is not
    /// pinned yet is killed at once, with a fresh `Killing` deadline.
    pub(super) fn step_discovery(&mut self, now_ms: u64, discovery: &Discovery) -> Vec<Action> {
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
    use crate::fencing::testutil::{discovery, discovery_100, opts, reply, reply_with};
    use crate::fencing::types::{EscalationReason, Liveness, Observation};
    use libpve_san::{DiscoveryWarning, ProtectedVm, QemuProcess};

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
