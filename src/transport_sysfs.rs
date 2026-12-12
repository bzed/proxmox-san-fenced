//! Transport detection and runtime transport timeouts from sysfs.
//!
//! A multipath map's `block/<dm>/slaves/<path>` entries are symlinks to the
//! path devices; the link target names the transport's device path
//! (`.../host7/session2/target7:0:0/7:0:0:0/block/sda` for iSCSI,
//! `.../host6/rport-6:0-0/target6:0-0/6:0-0:0/block/sda` for FC). The link
//! itself is read (not the `device` attribute below it) and its components
//! are scanned for `rport-*` or `session<N>`, so the detection needs no
//! further directory walk. The runtime timeouts are then read from the
//! transport classes (`fc_remote_ports`, `iscsi_session`,
//! `iscsi_connection`); these are attribute reads only.
//!
//! Captures flatten `slaves/*` to plain files, so no captured data can test
//! the link parsing (see `ERRATA.md`); the unit tests use generated trees
//! with the real relative link shapes.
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

use std::collections::BTreeSet;
use std::path::Path;

use crate::fencing::{MultipathMap, PathTimeouts, Transport};

/// The transport endpoint a path device hangs off.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Endpoint {
    /// An FC remote port, e.g. `rport-6:0-0`.
    Rport(String),
    /// An iSCSI session, e.g. `session2`.
    Session(String),
}

/// Finds the transport endpoint in the components of a slave symlink target.
fn endpoint_of(target: &Path) -> Option<Endpoint> {
    target.components().find_map(|component| {
        let name = component.as_os_str().to_str()?;
        if name.starts_with("rport-") {
            return Some(Endpoint::Rport(name.to_string()));
        }
        let number = name.strip_prefix("session")?;
        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
            .then(|| Endpoint::Session(name.to_string()))
    })
}

/// Reads one sysfs attribute, trimmed; `None` when it cannot be read.
fn read_attr(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

/// The first `connection<N>:*` directory of an iSCSI session, by name.
fn session_connection(class_root: &Path, session: &str) -> Option<std::path::PathBuf> {
    let prefix = format!("connection{}:", session.strip_prefix("session")?);
    let mut connections: Vec<_> = std::fs::read_dir(class_root.join("iscsi_connection"))
        .ok()?
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
        .map(|entry| entry.path())
        .collect();
    connections.sort();
    connections.into_iter().next()
}

/// The runtime timeouts of one FC remote port, read from
/// `<class_root>/fc_remote_ports/<rport>`.
pub(crate) fn fc_rport_timeouts(class_root: &Path, rport: &str) -> PathTimeouts {
    let dir = class_root.join("fc_remote_ports").join(rport);
    PathTimeouts::FcRport {
        rport: rport.to_string(),
        port_state: read_attr(&dir.join("port_state")),
        dev_loss_tmo: read_attr(&dir.join("dev_loss_tmo")),
        fast_io_fail_tmo: read_attr(&dir.join("fast_io_fail_tmo")),
    }
}

/// The transport of a map and the runtime timeouts of its endpoints.
///
/// Every `slaves/<entry>` symlink of the map is read and scanned for an
/// `rport-*` ([`Transport::Fc`]) or `session<N>` ([`Transport::Iscsi`])
/// component. The first recognised slave (by name) decides the transport;
/// the timeouts are those of the endpoints of that transport, deduplicated
/// and sorted by name. A map without a sysfs entry, without readable slaves
/// or without a recognised endpoint is `(Transport::Other, [])`.
pub(crate) fn map_transport_state(
    map: &MultipathMap,
    sys_root: &Path,
) -> (Transport, Vec<PathTimeouts>) {
    let Some(sysfs) = map.sysfs.as_deref() else {
        return (Transport::Other, Vec::new());
    };
    let Ok(entries) = std::fs::read_dir(sys_root.join("block").join(sysfs).join("slaves")) else {
        return (Transport::Other, Vec::new());
    };
    let mut slaves: Vec<_> = entries.flatten().collect();
    slaves.sort_by_key(std::fs::DirEntry::file_name);
    let endpoints: Vec<Endpoint> = slaves
        .iter()
        .filter_map(|slave| endpoint_of(&std::fs::read_link(slave.path()).ok()?))
        .collect();
    let Some(first) = endpoints.first() else {
        return (Transport::Other, Vec::new());
    };
    let class_root = sys_root.join("class");
    match first {
        Endpoint::Rport(_) => {
            let rports: BTreeSet<&String> = endpoints
                .iter()
                .filter_map(|endpoint| match endpoint {
                    Endpoint::Rport(name) => Some(name),
                    Endpoint::Session(_) => None,
                })
                .collect();
            let timeouts = rports
                .into_iter()
                .map(|rport| fc_rport_timeouts(&class_root, rport))
                .collect();
            (Transport::Fc, timeouts)
        }
        Endpoint::Session(_) => {
            let sessions: BTreeSet<&String> = endpoints
                .iter()
                .filter_map(|endpoint| match endpoint {
                    Endpoint::Session(name) => Some(name),
                    Endpoint::Rport(_) => None,
                })
                .collect();
            let timeouts = sessions
                .into_iter()
                .map(|session| {
                    let connection = session_connection(&class_root, session);
                    PathTimeouts::IscsiSession {
                        session: session.clone(),
                        recovery_tmo: read_attr(
                            &class_root
                                .join("iscsi_session")
                                .join(session)
                                .join("recovery_tmo"),
                        ),
                        ping_tmo: connection
                            .as_ref()
                            .and_then(|dir| read_attr(&dir.join("ping_tmo"))),
                        recv_tmo: connection
                            .as_ref()
                            .and_then(|dir| read_attr(&dir.join("recv_tmo"))),
                    }
                })
                .collect();
            (Transport::Iscsi, timeouts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(sysfs: Option<&str>) -> MultipathMap {
        MultipathMap {
            name: "mpatha".to_string(),
            uuid: "3600000000000000000a".to_string(),
            path_groups: None,
            vend: None,
            prod: None,
            queueing: None,
            features: None,
            sysfs: sysfs.map(str::to_string),
        }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn tempdir(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "pve-san-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn slave(root: &Path, dm: &str, name: &str, target: &str) {
        let slaves = root.join("block").join(dm).join("slaves");
        std::fs::create_dir_all(&slaves).unwrap();
        std::os::unix::fs::symlink(target, slaves.join(name)).unwrap();
    }

    #[test]
    fn iscsi_sessions_are_detected_with_timeouts() {
        let root = tempdir("iscsi");
        slave(
            &root,
            "dm-6",
            "sda",
            "../../../../platform/host7/session2/target7:0:0/7:0:0:0/block/sda",
        );
        slave(
            &root,
            "dm-6",
            "sdb",
            "../../../../platform/host8/session3/target8:0:0/8:0:0:0/block/sdb",
        );
        // A second path over the same session is deduplicated.
        slave(
            &root,
            "dm-6",
            "sdc",
            "../../../../platform/host7/session2/target7:0:0/7:0:0:1/block/sdc",
        );
        let class = root.join("class");
        write(&class.join("iscsi_session/session2/recovery_tmo"), "15\n");
        write(
            &class.join("iscsi_connection/connection2:0/ping_tmo"),
            "5\n",
        );
        write(
            &class.join("iscsi_connection/connection2:0/recv_tmo"),
            "5\n",
        );
        write(&class.join("iscsi_session/session3/recovery_tmo"), "15\n");
        write(
            &class.join("iscsi_connection/connection3:0/ping_tmo"),
            "0\n",
        );

        assert_eq!(
            map_transport_state(&map(Some("dm-6")), &root),
            (
                Transport::Iscsi,
                vec![
                    PathTimeouts::IscsiSession {
                        session: "session2".to_string(),
                        recovery_tmo: Some("15".to_string()),
                        ping_tmo: Some("5".to_string()),
                        recv_tmo: Some("5".to_string()),
                    },
                    PathTimeouts::IscsiSession {
                        session: "session3".to_string(),
                        recovery_tmo: Some("15".to_string()),
                        ping_tmo: Some("0".to_string()),
                        recv_tmo: None,
                    },
                ]
            )
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fc_rports_are_detected_with_timeouts() {
        let root = tempdir("fc");
        slave(
            &root,
            "dm-0",
            "sda",
            "../../../../pci0000:00/0000:00:03.0/host6/rport-6:0-0/target6:0-0/6:0-0:0/block/sda",
        );
        slave(
            &root,
            "dm-0",
            "sdb",
            "../../../../pci0000:00/0000:00:04.0/host7/rport-7:0-0/target7:0-0/7:0-0:0/block/sdb",
        );
        let class = root.join("class/fc_remote_ports");
        write(&class.join("rport-6:0-0/port_state"), "Online\n");
        write(&class.join("rport-6:0-0/dev_loss_tmo"), "66\n");
        write(&class.join("rport-6:0-0/fast_io_fail_tmo"), "5\n");
        write(&class.join("rport-7:0-0/port_state"), "Blocked\n");
        write(&class.join("rport-7:0-0/dev_loss_tmo"), "4294967295\n");

        assert_eq!(
            map_transport_state(&map(Some("dm-0")), &root),
            (
                Transport::Fc,
                vec![
                    PathTimeouts::FcRport {
                        rport: "rport-6:0-0".to_string(),
                        port_state: Some("Online".to_string()),
                        dev_loss_tmo: Some("66".to_string()),
                        fast_io_fail_tmo: Some("5".to_string()),
                    },
                    PathTimeouts::FcRport {
                        rport: "rport-7:0-0".to_string(),
                        port_state: Some("Blocked".to_string()),
                        dev_loss_tmo: Some("4294967295".to_string()),
                        fast_io_fail_tmo: None,
                    },
                ]
            )
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn unrecognised_or_missing_slaves_are_other() {
        let root = tempdir("other");
        slave(&root, "dm-1", "dm-0", "../../dm-0");
        assert_eq!(
            map_transport_state(&map(Some("dm-1")), &root),
            (Transport::Other, Vec::new())
        );
        // Not a session component: `sessions` is no `session<N>`.
        slave(
            &root,
            "dm-2",
            "sda",
            "../../../platform/host1/sessions/x/block/sda",
        );
        assert_eq!(
            map_transport_state(&map(Some("dm-2")), &root),
            (Transport::Other, Vec::new())
        );
        assert_eq!(
            map_transport_state(&map(Some("dm-9")), &root),
            (Transport::Other, Vec::new())
        );
        assert_eq!(
            map_transport_state(&map(None), &root),
            (Transport::Other, Vec::new())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
