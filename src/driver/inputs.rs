//! The input fetching of the driver: the multipathd socket queries and the
//! QEMU PID directory listing.
//!
//! Every fetch runs under the driver's `op_timeout` in a blocking task, so a
//! hung socket or a busy sysfs can never stall the polling loop; a failed
//! fetch is reported as an error observation, never as a missing map (the
//! core's failed-`Maps` handling owns the recovery).
//!
//! # Invariants
//!
//! - Pure of decisions: the functions here only fetch and parse; the
//!   [`FencingCore`](crate::fencing::FencingCore) decides what a reply means.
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

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::fencing::MultipathMap;

/// The result of one `show maps json` query.
#[derive(Debug, Clone)]
pub(crate) struct MapsReply {
    /// The raw socket reply (empty when the query failed).
    pub raw: String,
    /// The parsed maps, or the error of the query/parse.
    pub result: Result<Vec<MultipathMap>, String>,
}

/// Queries the multipathd socket for the `show maps json` reply.
pub(crate) async fn fetch_maps(socket: &str, timeout: Duration) -> MapsReply {
    let reply = query_multipathd(socket, "show maps json", timeout).await;
    match crate::fencing::parse_multipathd_response(&reply) {
        Some(maps) => MapsReply {
            raw: reply,
            result: Ok(maps),
        },
        None => MapsReply {
            raw: reply,
            result: Err("failed to parse multipathd response".to_string()),
        },
    }
}

/// Queries the multipathd socket for the `show config local` reply.
pub(crate) async fn fetch_config(socket: &str, timeout: Duration) -> String {
    query_multipathd(socket, "show config local", timeout).await
}

/// One blocking query against the multipathd socket, bounded by `timeout`.
///
/// The socket connection is synchronous; a hung or dead multipathd must never
/// stall the polling loop, so the query runs on the blocking pool and the
/// whole fetch waits at most `timeout`. A failed or timed-out query returns
/// the empty reply: the caller reports the loss as an error observation
/// (which pauses the fencing evaluation), never as an empty map list.
async fn query_multipathd(socket: &str, command: &str, timeout: Duration) -> String {
    let socket = socket.to_string();
    let cmd = command.to_string();
    let query = tokio::task::spawn_blocking(move || {
        libmultipath::send_multipath_command_to_socket(&socket, &cmd)
    });
    match tokio::time::timeout(timeout, query).await {
        Ok(Ok(Ok(reply))) => reply,
        Ok(Ok(Err(e))) => {
            log::warn!("Failed to query multipathd ({command}): {e}");
            String::new()
        }
        Ok(Err(e)) => {
            log::warn!("blocking multipathd {command} task failed: {e}");
            String::new()
        }
        Err(_) => {
            log::warn!("multipathd {command} query timed out");
            String::new()
        }
    }
}

/// The QEMU PID directory of the node: `<vmid>.pid` files naming the QEMU
/// process of each running VM.
#[derive(Debug)]
pub(crate) struct PidDir {
    dir: PathBuf,
}

impl PidDir {
    /// Points the watch at the given PID directory.
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
        }
    }

    /// The current listing: VM ID -> PID. A file that cannot be read or
    /// parsed is skipped (the VM simply is not protected this poll).
    pub(crate) fn list(&self) -> BTreeMap<u64, u32> {
        let mut listing = BTreeMap::new();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return listing;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(vmid) = name.strip_suffix(".pid") else {
                continue;
            };
            let Ok(vmid) = vmid.parse::<u64>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(pid) = text.trim().parse::<u32>() else {
                continue;
            };
            listing.insert(vmid, pid);
        }
        listing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_dir_lists_vmids() {
        let root = std::env::temp_dir().join(format!("pve-san-test-pid-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("100.pid"), "1234\n").unwrap();
        std::fs::write(root.join("101.pid"), " 5678 ").unwrap();
        std::fs::write(root.join("not-a-pid.txt"), "x").unwrap();

        let listing = PidDir::new(&root).list();
        assert_eq!(listing.len(), 2);
        assert_eq!(listing.get(&100), Some(&1234));
        assert_eq!(listing.get(&101), Some(&5678));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
