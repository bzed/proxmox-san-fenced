//! Bookkeeping of the killed VM instances of the decision core.
//!
//! Every `Kill` action the core issues pins one `(vmid, pid, start_time)`
//! instance; the driver's liveness results mark instances gone until every
//! instance of the map's episode is gone (the map becomes `Fenced`) or the
//! `kill_timeout` deadline passes (the escalation fires). A pinned instance
//! is never killed twice, even across maps: the kill set is computed over
//! the whole spanned group of the triggered map.
//!
//! # Invariants
//!
//! - Pure: no I/O, no clock; the tracker only derives from the observations
//!   and discoveries the core feeds it.
//! - Identity: an instance is identified by PID and start time, so a restart
//!   under the same PID is a new instance that can be killed again.
//! - `mark_gone` matches by `(vmid, pid)`: the driver reports exactly the
//!   process the core asked it to check, and a gone or changed process makes
//!   the pinned instance gone.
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

use libpve_san::{Discovery, ProtectedVm, QemuProcess};

/// A pinned QEMU process instance of a protected VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KilledVm {
    /// The VM the process belongs to.
    pub(crate) vmid: u64,
    /// The discovered process instance; the start time identifies the
    /// instance, so a restart under the same PID is a different instance.
    pub(crate) process: QemuProcess,
}

impl KilledVm {
    /// The instance of a discovered VM.
    fn new(vmid: u64, process: &QemuProcess) -> Self {
        Self {
            vmid,
            process: process.clone(),
        }
    }

    /// The identity of the instance: VM, PID and start time.
    fn key(&self) -> (u64, u32, u64) {
        (self.vmid, self.process.pid, self.process.start_time)
    }
}

/// One map's kill episode: the instances pinned for the map's trigger and
/// the identities the driver reported gone.
#[derive(Debug, Default)]
struct Episode {
    /// The instances pinned for the map, in kill order.
    targets: Vec<KilledVm>,
    /// The `(vmid, pid)` identities reported gone for the targets.
    gone: BTreeSet<(u64, u32)>,
}

impl Episode {
    /// Whether the driver reported every pinned instance gone.
    fn all_gone(&self) -> bool {
        self.targets
            .iter()
            .all(|target| self.gone.contains(&(target.vmid, target.process.pid)))
    }

    /// The VMs of the episode whose process is still alive.
    fn alive_vmids(&self) -> Vec<u64> {
        self.targets
            .iter()
            .filter(|target| !self.gone.contains(&(target.vmid, target.process.pid)))
            .map(|target| target.vmid)
            .collect()
    }
}

/// The killed-instance bookkeeping of one core.
///
/// Registers every instance a `Kill` action was issued for, so the same
/// instance is never killed twice, and tracks the liveness per episode
/// until the episode completes or escalates.
#[derive(Debug, Default)]
pub(crate) struct KillTracker {
    /// Every instance identity a `Kill` action was issued for, ever.
    killed: BTreeSet<(u64, u32, u64)>,
    /// The live episodes, keyed by the triggered map's name.
    episodes: BTreeMap<String, Episode>,
}

impl KillTracker {
    /// The instances of the spanned group of `map` that no `Kill` action was
    /// issued for yet, or empty when no discovery is known.
    ///
    /// The group is the set of maps sharing at least one VM's maps with
    /// `map`, closed transitively (one VG over several LUNs). Nothing is
    /// registered here: [`KillTracker::start_episode`] registers the
    /// instances the caller turns into `Kill` actions.
    pub(crate) fn plan(&self, map: &str, discovery: Option<&Discovery>) -> Vec<KilledVm> {
        let Some(discovery) = discovery else {
            return Vec::new();
        };
        let group = group_of(map, &discovery.vms);
        discovery
            .vms
            .iter()
            .filter(|vm| vm.maps.iter().any(|m| group.contains(m)))
            .map(|vm| KilledVm::new(vm.vmid, &vm.process))
            .filter(|instance| !self.killed.contains(&instance.key()))
            .collect()
    }

    /// Pins the plan's instances as the live episode of `map`.
    pub(crate) fn start_episode(&mut self, map: &str, targets: &[KilledVm]) {
        self.episodes.insert(
            map.to_string(),
            Episode {
                targets: targets.to_vec(),
                gone: BTreeSet::new(),
            },
        );
        for target in targets {
            self.killed.insert(target.key());
        }
    }

    /// The instances of `map`'s episode whose process the driver has not
    /// reported gone yet.
    pub(crate) fn pending(&self, map: &str) -> Vec<KilledVm> {
        self.episodes
            .get(map)
            .map(|episode| {
                episode
                    .targets
                    .iter()
                    .filter(|target| !episode.gone.contains(&(target.vmid, target.process.pid)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether every instance of `map`'s episode is gone.
    pub(crate) fn all_gone(&self, map: &str) -> bool {
        self.episodes.get(map).is_some_and(Episode::all_gone)
    }

    /// The VMs of `map`'s episode whose process is still alive; empty when
    /// the episode is finished or gone.
    pub(crate) fn alive_vmids(&self, map: &str) -> Vec<u64> {
        self.episodes
            .get(map)
            .map_or_else(Vec::new, Episode::alive_vmids)
    }

    /// Marks the instance `(vmid, pid)` gone in every live episode that
    /// targets it.
    pub(crate) fn mark_gone(&mut self, vmid: u64, pid: u32) {
        for episode in self.episodes.values_mut() {
            if episode
                .targets
                .iter()
                .any(|target| target.vmid == vmid && target.process.pid == pid)
            {
                episode.gone.insert((vmid, pid));
            }
        }
    }

    /// Ends `map`'s episode; the map left the `Killing` phase. Returns the
    /// VM IDs the episode pinned, for the completion issue.
    pub(crate) fn end_episode(&mut self, map: &str) -> Vec<u64> {
        self.episodes
            .remove(map)
            .map(|episode| episode.targets.iter().map(|target| target.vmid).collect())
            .unwrap_or_default()
    }
}

/// The maps of the group of `map`: every map sharing at least one VM's maps
/// with `map`, transitively (a VM on two maps joins both maps into one
/// group).
fn group_of(map: &str, vms: &[ProtectedVm]) -> BTreeSet<String> {
    let mut group: BTreeSet<String> = BTreeSet::from([map.to_string()]);
    loop {
        let mut grew = false;
        for vm in vms {
            if vm.maps.iter().any(|m| group.contains(m)) {
                for m in &vm.maps {
                    if group.insert(m.clone()) {
                        grew = true;
                    }
                }
            }
        }
        if !grew {
            return group;
        }
    }
}
