//! Shared fixtures of the decision core's tests.
//!
//! The helpers build the observations the `fencing` tests feed the core:
//! the option set, synthetic multipath maps and `Maps` replies, the
//! discovery fixtures and the merged multipathd config. They are test-only
//! and shared by the test modules of the core, its episode handling and
//! its discovery handling; the fixtures are pure data, no I/O.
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

use libpve_san::{Discovery, ProtectedVm, QemuProcess};

use super::map::{MpathPath, MultipathMap, PathGroup};
use super::types::{CoreOptions, MapConfig, Observation, Transport};

/// One poll every 5 s, a kill after 6 dead polls, a 5 s margin past the
/// queueing release and a 30 s kill timeout.
pub(crate) fn opts() -> CoreOptions {
    CoreOptions {
        poll_interval_ms: 5_000,
        max_failures: 6,
        kill_margin_ms: 5_000,
        kill_timeout_ms: 30_000,
    }
}

/// A multipath map with one path group; `active` selects an active path
/// (alive) or a failed path (dead); `queueing` is the runtime queueing
/// state of the reply as multipathd reports it. The map has a known device
/// identity (`vend`/`prod`), so a new config replaces the retained one.
pub(crate) fn map(name: &str, queueing: Option<&str>, active: bool) -> MultipathMap {
    MultipathMap {
        name: name.to_string(),
        uuid: format!("3600000000000000000{name}"),
        path_groups: Some(vec![PathGroup {
            dm_st: Some(if active { "active" } else { "failed" }.to_string()),
            paths: Some(vec![MpathPath {
                dm_st: Some(if active { "active" } else { "failed" }.to_string()),
            }]),
        }]),
        vend: Some("TEST".to_string()),
        prod: Some("LUN".to_string()),
        queueing: queueing.map(str::to_string),
        features: None,
        sysfs: None,
    }
}

/// The discovery fixture: VM 100 on mpatha, 101 on mpatha+mpathb, 102 on
/// mpathc, each with its own QEMU process.
pub(crate) fn discovery() -> Discovery {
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

/// A discovery with the single protected VM 100 on mpatha.
pub(crate) fn discovery_100() -> Discovery {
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

/// The successful `Maps` reply with the one dead map `dead` queueing
/// `"off"`, every other map alive.
pub(crate) fn reply(dead: &str) -> Vec<MultipathMap> {
    reply_dead(&[dead])
}

/// The successful `Maps` reply whose dead map is `names` (all dead maps
/// queueing `"off"`), every other map alive.
pub(crate) fn reply_dead(names: &[&str]) -> Vec<MultipathMap> {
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

/// The successful `Maps` reply with `dead` dead and the other maps alive;
/// `queueing` is the runtime state of the dead map.
pub(crate) fn reply_with(dead: &str, queueing: &str) -> Vec<MultipathMap> {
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

/// A PID directory listing observation.
pub(crate) fn pid_listing(pids: &[(u64, u32)]) -> Observation {
    Observation::PidDir(pids.iter().copied().collect())
}

/// The merged config of one map; `no_path_retry` is the only value the
/// caller cares about, the timeouts default to a sane `fast_io_fail_tmo`
/// and the transport is unknown.
pub(crate) fn config1(name: &str, no_path_retry: Option<&str>) -> BTreeMap<String, MapConfig> {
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
            path_timeouts: Vec::new(),
        },
    );
    configs
}
