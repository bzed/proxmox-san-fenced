//! The PID directory watch of the decision core.
//!
//! The driver lists the QEMU PID directory on every poll and feeds the
//! listing to the core. A PID file that is new, or whose PID changed,
//! asks for an immediate discovery run instead of waiting for the regular
//! discovery interval; requests that arrive while a run is in flight are
//! merged into one follow-up run. A removed PID file triggers nothing: the
//! next regular discovery prunes that VM.
//!
//! # Invariants
//!
//! - Pure: no I/O, no clock; the listing is an input and the core answers
//!   with actions.
//! - The first listing after start only records: the PID files that were
//!   already there when the daemon started must not request a discovery.
//! - Requests merge: while a discovery run is in flight (between the
//!   `RunDiscovery` action and the `DiscoveryDone` observation) further
//!   changes set one pending flag, and `DiscoveryDone` starts exactly one
//!   follow-up run.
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

/// Watches the QEMU PID directory listings for new and changed VMs.
#[derive(Debug, Default)]
pub(crate) struct PidWatch {
    /// The last listing fed to the core; `None` before the first one.
    last_listing: Option<BTreeMap<u64, u32>>,
    /// A discovery run was requested and its `DiscoveryDone` has not
    /// arrived yet.
    run_in_flight: bool,
    /// A change was requested while the run was in flight; it merges into
    /// one follow-up run.
    follow_up_pending: bool,
}

impl PidWatch {
    /// Creates a watch with no previous listing.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Feeds one PID listing; returns whether a discovery run should start
    /// now because a VM appeared or changed its PID. The first listing only
    /// records; removed files trigger nothing.
    pub(crate) fn listing(&mut self, listing: &BTreeMap<u64, u32>) -> bool {
        let changed = self.last_listing.as_ref().is_some_and(|prev| {
            listing
                .iter()
                .any(|(vmid, pid)| prev.get(vmid) != Some(pid))
        });
        self.last_listing = Some(listing.clone());
        if changed {
            self.request()
        } else {
            false
        }
    }

    /// The `DiscoveryDone` of the in-flight run arrived; returns whether the
    /// merged follow-up run should start now.
    pub(crate) fn discovery_done(&mut self) -> bool {
        self.run_in_flight = false;
        if self.follow_up_pending {
            self.follow_up_pending = false;
            // The follow-up run is in flight from now on.
            self.run_in_flight = true;
            true
        } else {
            false
        }
    }

    /// Records a discovery request: starts a run now, or merges it into the
    /// follow-up run while one is in flight.
    fn request(&mut self) -> bool {
        if self.run_in_flight {
            self.follow_up_pending = true;
            false
        } else {
            self.run_in_flight = true;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_listing_only_records() {
        let mut watch = PidWatch::new();
        assert!(!watch.listing(&BTreeMap::from([(100, 1000)])));
        // An unchanged listing requests nothing either.
        assert!(!watch.listing(&BTreeMap::from([(100, 1000)])));
    }

    #[test]
    fn new_and_changed_vms_request_a_run() {
        let mut watch = PidWatch::new();
        watch.listing(&BTreeMap::from([(100, 1000)]));
        // A new VM requests a run.
        assert!(watch.listing(&BTreeMap::from([(100, 1000), (101, 1010)])));
        // A change while the run is in flight merges into the follow-up.
        assert!(!watch.listing(&BTreeMap::from([(100, 2000), (101, 1010)])));
        // The follow-up run starts at the DiscoveryDone of the first run.
        assert!(watch.discovery_done());
        // ... and a further change merges into its follow-up.
        assert!(!watch.listing(&BTreeMap::from([(100, 3000), (101, 1010)])));
        assert!(watch.discovery_done());
    }

    #[test]
    fn removed_vm_requests_nothing() {
        let mut watch = PidWatch::new();
        watch.listing(&BTreeMap::from([(100, 1000), (101, 1010)]));
        assert!(!watch.listing(&BTreeMap::from([(100, 1000)])));
    }

    #[test]
    fn requests_merge_into_one_follow_up() {
        let mut watch = PidWatch::new();
        watch.listing(&BTreeMap::from([(100, 1000)]));
        // The first change starts a run.
        assert!(watch.listing(&BTreeMap::from([(100, 1000), (101, 1010)])));
        // Further changes while the run is in flight merge.
        assert!(!watch.listing(&BTreeMap::from([(100, 1000), (101, 1010), (102, 1020)])));
        assert!(!watch.listing(&BTreeMap::from([(100, 2000), (101, 1010), (102, 1020)])));
        // DiscoveryDone starts exactly one follow-up run.
        assert!(watch.discovery_done());
        assert!(!watch.discovery_done());
    }
}
