//! The per-VM protection annotation of the query output.
//!
//! Every VM entry of the serialized storage info gets a `protected` flag and
//! a `reason` string. The reason is `null` for a protected VM and otherwise
//! the most specific finding of the discovery run; a VM whose disks do not
//! reach a multipath map at all is reported with [`NO_PROTECTION`].
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! This program is distributed in the hope that it will be useful,
//! but WITHOUT ANY WARRANTY; without even the implied warranty of
//! MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
//! GNU Affero General Public License for more details.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use std::collections::BTreeSet;

use serde_json::Value;

use libpve_san::{Discovery, DiscoveryWarning};

/// Reported when a VM has no disk that reaches a multipath map.
const NO_PROTECTION: &str = "no multipath-backed disks";
/// Reported when a VM's disk lives on an LVM-thin pool that reaches a map.
const THIN_ON_MULTIPATH: &str = "lvm-thin on multipath";
/// Reported when a VM's disk is not an LVM volume but reaches a map.
const OTHER_ON_MULTIPATH: &str = "non-LVM disk on multipath";
/// Reported when the QEMU process of a VM with protected disks is missing.
const NO_QEMU_PROCESS: &str = "QEMU process not running";

/// Adds the `protected` and `reason` fields to every VM in the serialized
/// storage info.
pub(crate) fn annotate(info: &mut Value, discovery: &Discovery) {
    let protected: BTreeSet<u64> = discovery.vms.iter().map(|vm| vm.vmid).collect();
    let Some(vms) = info.get_mut("vms").and_then(Value::as_array_mut) else {
        return;
    };
    for vm in vms {
        let Some(vmid) = vm.get("vmid").and_then(Value::as_u64) else {
            continue;
        };
        let is_protected = protected.contains(&vmid);
        // The most specific issue wins when several apply to one VM: a missing
        // QEMU process beats a thin pool, which beats a plain non-LVM disk.
        // VMs without any finding are reported as having no multipath-backed
        // disks at all.
        let reason = if is_protected {
            None
        } else {
            let mut best: Option<(u8, &'static str)> = None;
            for warning in &discovery.warnings {
                let (warning_vmid, priority, text) = match warning {
                    DiscoveryWarning::ThinOnMultipath { vmid, .. } => (*vmid, 1, THIN_ON_MULTIPATH),
                    DiscoveryWarning::OtherOnMultipath { vmid, .. } => {
                        (*vmid, 2, OTHER_ON_MULTIPATH)
                    }
                    DiscoveryWarning::NoProcess { vmid, .. } => (*vmid, 0, NO_QEMU_PROCESS),
                };
                if warning_vmid == vmid
                    && best.is_none_or(|(best_priority, _)| priority < best_priority)
                {
                    best = Some((priority, text));
                }
            }
            Some(best.map(|(_, text)| text).unwrap_or(NO_PROTECTION))
        };
        vm["protected"] = Value::Bool(is_protected);
        vm["reason"] = reason.map_or(Value::Null, |text| Value::String(text.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libpve_san::{ProtectedVm, QemuProcess};

    #[test]
    fn annotates_protected_and_unprotected_vms() {
        let discovery = Discovery {
            vms: vec![ProtectedVm {
                vmid: 101,
                name: "test-vm-101".to_string(),
                maps: BTreeSet::from(["mpatha".to_string()]),
                process: QemuProcess {
                    pid: 1101,
                    start_time: 42,
                },
            }],
            warnings: vec![
                DiscoveryWarning::ThinOnMultipath {
                    vmid: 102,
                    disk: "scsi0".to_string(),
                    storage: "local-lvm".to_string(),
                },
                DiscoveryWarning::NoProcess {
                    vmid: 103,
                    reason: "no pid file".to_string(),
                },
                DiscoveryWarning::OtherOnMultipath {
                    vmid: 104,
                    disk: "scsi0".to_string(),
                    detail: "mpatha".to_string(),
                },
                DiscoveryWarning::OtherOnMultipath {
                    vmid: 104,
                    disk: "virtio0".to_string(),
                    detail: "mpathb".to_string(),
                },
            ],
        };
        let mut info = serde_json::json!({
            "node": "pve001",
            "vms": [
                {"vmid": 101, "name": "test-vm-101"},
                {"vmid": 102, "name": "test-vm-102"},
                {"vmid": 103, "name": "test-vm-103"},
                {"vmid": 104, "name": "test-vm-104"},
                {"vmid": 105, "name": "test-vm-105"},
            ],
        });
        annotate(&mut info, &discovery);
        assert_eq!(
            info,
            serde_json::json!({
                "node": "pve001",
                "vms": [
                    {"vmid": 101, "name": "test-vm-101", "protected": true, "reason": null},
                    {"vmid": 102, "name": "test-vm-102", "protected": false, "reason": "lvm-thin on multipath"},
                    {"vmid": 103, "name": "test-vm-103", "protected": false, "reason": "QEMU process not running"},
                    {"vmid": 104, "name": "test-vm-104", "protected": false, "reason": "non-LVM disk on multipath"},
                    {"vmid": 105, "name": "test-vm-105", "protected": false, "reason": "no multipath-backed disks"},
                ],
            })
        );
    }

    #[test]
    fn missing_vms_field_is_ignored() {
        let mut info = serde_json::json!({"node": "pve001"});
        annotate(
            &mut info,
            &Discovery {
                vms: vec![],
                warnings: vec![],
            },
        );
        assert_eq!(info, serde_json::json!({"node": "pve001"}));
    }
}
