//! Protection resolution for the fencer.
//!
//! Decides which running VMs are protected by multipath: their disks are
//! resolved through the PVE storage configuration (storage ID to volume
//! group, directory or device path) and the device-mapper topology in sysfs,
//! and each protected VM is bound to its QEMU process. Disks that cannot be
//! protected (LVM-thin, non-LVM) produce [`DiscoveryWarning`]s instead.
//!
//! A disk is resolved to the multipath maps whose device chain reaches it:
//!
//! - `<storage id>:<volume>` disks of a thick LVM storage resolve through
//!   the volume group's device-mapper name;
//! - `<storage id>:<volume>` disks of a `dir` storage resolve through the
//!   mount source of the directory's longest-prefix mount point in the proc
//!   mount table (see [`crate::mountinfo`]);
//! - `/dev/mapper/<name>` and `/dev/disk/by-id/<name>` disks resolve through
//!   the device-mapper device they name;
//! - `zfs`/`zfspool` storages are NOT resolved: their pools cannot be
//!   mapped to a multipath device from sysfs/proc alone (the pool's vdevs
//!   are only known to the ZFS tools), so disks on them are never reported.
//!   This is a documented limitation, not a silent miss.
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

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use log::warn;

use crate::mountinfo;
use crate::qemu_pid::{read_qemu_process, QemuProcess};
use crate::storage::{StorageDef, StorageKind};
use crate::sysfs;
use crate::sysfs::MpathDetector;
use crate::{PveSanClient, PveSanResult, VmDisk};

/// The host paths are read from during discovery.
///
/// All four roots are plain paths so that tests can point discovery at a
/// generated sysfs/proc/dev tree instead of the real host.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HostPaths {
    /// Root of the sysfs tree; the device-mapper topology is read from
    /// `<sys_root>/block/dm-N/`.
    pub sys_root: PathBuf,
    /// Root of the proc tree; the mount table of the dir storages is read
    /// from `<proc_root>/self/mountinfo` and the QEMU process state from
    /// `<proc_root>/<pid>/`.
    pub proc_root: PathBuf,
    /// Root of the device tree; `/dev/disk/by-id/` symlinks are resolved
    /// relative to `<dev_root>/`.
    pub dev_root: PathBuf,
    /// Directory holding the QEMU PID files (`<vmid>.pid`).
    pub qemu_pid_dir: PathBuf,
}

/// A running VM whose disks are protected by multipath.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ProtectedVm {
    /// The VM ID.
    pub vmid: u64,
    /// The VM name from its configuration.
    pub name: String,
    /// The multipath maps (device-mapper names) backing the VM's protected
    /// disks, sorted.
    pub maps: BTreeSet<String>,
    /// The QEMU process backing the VM.
    pub process: QemuProcess,
}

/// A discovery finding that is not a protected VM.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DiscoveryWarning {
    /// A disk on an LVM-thin storage sits on (or above) a multipath map.
    /// Thin storage is reported but never fenced.
    ThinOnMultipath {
        /// The VM the disk belongs to.
        vmid: u64,
        /// The disk device ID (e.g. `scsi0`).
        disk: String,
        /// The storage ID the disk lives on.
        storage: String,
    },
    /// A disk that is not an LVM volume resolves to a multipath map.
    OtherOnMultipath {
        /// The VM the disk belongs to.
        vmid: u64,
        /// The disk device ID (e.g. `scsi0`).
        disk: String,
        /// The resolved multipath map name(s), joined with `" / "`.
        detail: String,
    },
    /// A VM has protected disks but its QEMU process could not be read.
    NoProcess {
        /// The VM the warning belongs to.
        vmid: u64,
        /// Why the QEMU process could not be read.
        reason: String,
    },
}

/// The result of a discovery run: the protected VMs and the warnings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Discovery {
    /// The protected VMs, sorted by VM ID.
    pub vms: Vec<ProtectedVm>,
    /// The warnings, grouped per VM in disk order.
    pub warnings: Vec<DiscoveryWarning>,
}

/// The resolved disks of one running VM plus the multipath maps they use.
pub(crate) struct ResolvedVm {
    pub vmid: u64,
    pub name: String,
    pub status: String,
    pub disks: Vec<VmDisk>,
    pub maps: BTreeSet<String>,
}

/// The problem a disk causes during protection resolution.
enum DiskIssue {
    /// The disk lives on an LVM-thin storage that reaches a multipath map.
    Thin { storage: String },
    /// The disk is not an LVM volume but reaches a multipath map.
    Other { detail: String },
}

/// The device-mapper name of an LVM volume.
///
/// LVM doubles dashes in volume group and logical volume names and joins the
/// parts with a single dash; the kernel device-mapper name of the volume is
/// exactly that string (see `lvcons.displayName` in lvm2).
pub fn lv_dm_name(vg: &str, lv: &str) -> String {
    format!("{}-{}", vg.replace('-', "--"), lv.replace('-', "--"))
}

/// Scans the device-mapper topology of `sys_root` and returns, for every
/// device-mapper device whose chain reaches a multipath map, the set of
/// those maps. The map is keyed by both the mapped name (`dm/name`) and the
/// kernel name (`dm-N`), so disks can be resolved by either.
fn scan_dm_maps(sys_root: &Path, detector: &MpathDetector) -> HashMap<String, BTreeSet<String>> {
    let mut maps: HashMap<String, BTreeSet<String>> = HashMap::new();
    let block_dir = sys_root.join("block");
    let entries = match std::fs::read_dir(&block_dir) {
        Ok(entries) => entries,
        Err(e) => {
            warn!("Failed to read {}: {e}", block_dir.display());
            return maps;
        }
    };

    for entry in entries.flatten() {
        let device = entry.file_name().to_string_lossy().to_string();
        if !device.starts_with("dm-") {
            continue;
        }

        let mpaths: BTreeSet<String> = sysfs::find_multipaths_for_dm(
            &device,
            &mut HashSet::new(),
            detector,
            &sys_root.to_string_lossy(),
        )
        .into_iter()
        .collect();
        if mpaths.is_empty() {
            continue;
        }

        let name_path = block_dir.join(&device).join("dm").join("name");
        if let Ok(mapped_name) = std::fs::read_to_string(name_path) {
            maps.insert(mapped_name.trim().to_string(), mpaths.clone());
        }
        maps.insert(device, mpaths);
    }

    maps
}

/// The multipath maps backing a device source like `/dev/mapper/<name>`,
/// `/dev/dm-<n>` or a bare device-mapper name.
fn dm_maps_for_source(
    source: &str,
    dm_maps: &HashMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    let Some(device) = source.strip_prefix("/dev/") else {
        return BTreeSet::new();
    };
    let device = device.strip_prefix("mapper/").unwrap_or(device);
    dm_maps.get(device).cloned().unwrap_or_default()
}

/// The multipath maps backing the filesystem a `dir` storage lives on.
///
/// The directory is resolved through the mount source of its longest-prefix
/// mount point in the proc mount table; a source that names no device-mapper
/// device (plain partitions, network filesystems, `tmpfs`, ...) resolves to
/// no maps.
fn dir_storage_maps(
    path: &str,
    host_paths: &HostPaths,
    dm_maps: &HashMap<String, BTreeSet<String>>,
) -> BTreeSet<String> {
    if path.is_empty() {
        return BTreeSet::new();
    }
    mountinfo::mount_source_for(path, &host_paths.proc_root)
        .and_then(|source| {
            let maps = dm_maps_for_source(&source, dm_maps);
            if maps.is_empty() {
                None
            } else {
                Some(maps)
            }
        })
        .unwrap_or_default()
}

/// Resolves one disk of a VM: `storage` is the disk spec
/// (`<storage id>:<volume>`, `/dev/mapper/<name>`, `/dev/disk/by-id/<name>`
/// or a device path), `metadata` the disk metadata from the VM config.
/// Returns the multipath maps backing the disk (empty unless the disk is a
/// thick LVM volume on a map) and the issue to report.
fn resolve_disk(
    storage: &str,
    metadata: Option<&HashMap<String, String>>,
    storages: &HashMap<String, StorageKind>,
    dm_maps: &HashMap<String, BTreeSet<String>>,
    host_paths: &HostPaths,
) -> (BTreeSet<String>, Option<DiskIssue>) {
    // CD-ROMs and pseudo disks are never protected; only disks without a
    // media entry are resolved by their storage id or device path below.
    let is_pseudo_disk = metadata
        .and_then(|m| m.get("media"))
        .is_some_and(|media| media == "cdrom" || media == "none");
    if is_pseudo_disk {
        return (BTreeSet::new(), None);
    }

    if let Some((storage_id, volume)) = storage.split_once(':') {
        match storages.get(storage_id) {
            Some(StorageKind::Lvm { vgname }) => {
                let dm_name = lv_dm_name(vgname, volume);
                let maps = dm_maps.get(&dm_name).cloned().unwrap_or_default();
                (maps, None)
            }
            Some(StorageKind::LvmThin { vgname, .. }) => {
                let dm_name = lv_dm_name(vgname, volume);
                let maps = dm_maps.get(&dm_name).cloned().unwrap_or_default();
                if maps.is_empty() {
                    (BTreeSet::new(), None)
                } else {
                    (
                        BTreeSet::new(),
                        Some(DiskIssue::Thin {
                            storage: storage_id.to_string(),
                        }),
                    )
                }
            }
            Some(StorageKind::Dir { path }) => {
                let maps = dir_storage_maps(path, host_paths, dm_maps);
                if maps.is_empty() {
                    (BTreeSet::new(), None)
                } else {
                    (
                        BTreeSet::new(),
                        Some(DiskIssue::Other {
                            detail: maps.iter().cloned().collect::<Vec<_>>().join(" / "),
                        }),
                    )
                }
            }
            // ZFS pools and other storage types cannot be resolved to a
            // device-mapper device from sysfs/proc alone (see the module
            // documentation); they are never reported.
            Some(StorageKind::Zfs { .. }) => (BTreeSet::new(), None),
            Some(StorageKind::Other(_)) => (BTreeSet::new(), None),
            None => (BTreeSet::new(), None),
        }
    } else if let Some(map_name) = storage.strip_prefix("/dev/mapper/") {
        match dm_maps.get(map_name) {
            Some(maps) => (
                BTreeSet::new(),
                Some(DiskIssue::Other {
                    detail: maps.iter().cloned().collect::<Vec<_>>().join(" / "),
                }),
            ),
            None => (BTreeSet::new(), None),
        }
    } else if let Some(name) = storage.strip_prefix("/dev/disk/by-id/") {
        // Resolve the symlink under the configurable device root: its
        // target names the device-mapper device whose chain reaches the
        // multipath maps (e.g. `dm-3` or a mapped name).
        let target = host_paths.dev_root.join("disk").join("by-id").join(name);
        match std::fs::read_link(&target) {
            Ok(link) => match link
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
            {
                Some(device) => match dm_maps.get(&device) {
                    Some(maps) => (
                        BTreeSet::new(),
                        Some(DiskIssue::Other {
                            detail: maps.iter().cloned().collect::<Vec<_>>().join(" / "),
                        }),
                    ),
                    None => (BTreeSet::new(), None),
                },
                None => (BTreeSet::new(), None),
            },
            Err(_) => (BTreeSet::new(), None),
        }
    } else {
        (BTreeSet::new(), None)
    }
}

impl PveSanClient {
    /// Resolves the disks of every running VM against the storage
    /// configuration and the device-mapper topology of `paths.sys_root`.
    ///
    /// Returns the resolved VMs, the multipath maps in use per VM (only for
    /// VMs with at least one resolved map) and the warnings about disks that
    /// are not protected.
    pub(crate) async fn resolve_running_vms(
        &self,
        detector: &MpathDetector,
        paths: &HostPaths,
    ) -> PveSanResult<(
        Vec<ResolvedVm>,
        HashMap<String, Vec<String>>,
        Vec<DiscoveryWarning>,
    )> {
        let storages = self.list_storage().await?;
        self.resolve_running_vms_with(detector, paths, &storages)
            .await
    }

    /// [`PveSanClient::resolve_running_vms`] with an explicit storage
    /// configuration; `storages` replaces the `pvesh`/local-files query, so
    /// callers that already hold the definitions (tests, capture replay) do
    /// not have to re-derive them.
    pub(crate) async fn resolve_running_vms_with(
        &self,
        detector: &MpathDetector,
        paths: &HostPaths,
        storage_defs: &[StorageDef],
    ) -> PveSanResult<(
        Vec<ResolvedVm>,
        HashMap<String, Vec<String>>,
        Vec<DiscoveryWarning>,
    )> {
        let storages: HashMap<String, StorageKind> = storage_defs
            .iter()
            .map(|def| (def.id.clone(), def.kind.clone()))
            .collect();
        let dm_maps = scan_dm_maps(&paths.sys_root, detector);

        let mut vms = Vec::new();
        let mut multipath_devices: HashMap<String, Vec<String>> = HashMap::new();
        let mut warnings = Vec::new();

        for (vmid, status) in self.list_running_vms().await? {
            let config_map = match self.get_vm_config(vmid).await {
                Ok(config) => config,
                Err(e) => {
                    warn!("Failed to get config for VM {vmid}: {e}");
                    continue;
                }
            };
            let name = config_map
                .get("name")
                .cloned()
                .unwrap_or_else(|| format!("vm-{vmid}"));
            let mut disks = self.extract_disks(&config_map)?;

            let mut maps = BTreeSet::new();
            for disk in &mut disks {
                let (disk_maps, issue) = resolve_disk(
                    &disk.storage,
                    disk.metadata.as_ref(),
                    &storages,
                    &dm_maps,
                    paths,
                );
                if !disk_maps.is_empty() {
                    let mut mpath_list: Vec<String> = disk_maps.into_iter().collect();
                    mpath_list.sort();
                    disk.device_mapper_name = Some(mpath_list.join(" / "));
                    disk.device_path = Some(
                        mpath_list
                            .iter()
                            .map(|name| format!("/dev/mapper/{name}"))
                            .collect::<Vec<_>>()
                            .join(" / "),
                    );
                    maps.extend(mpath_list);
                }
                if let Some(issue) = issue {
                    warnings.push(match issue {
                        DiskIssue::Thin { storage } => DiscoveryWarning::ThinOnMultipath {
                            vmid,
                            disk: disk.device_id.clone(),
                            storage,
                        },
                        DiskIssue::Other { detail } => DiscoveryWarning::OtherOnMultipath {
                            vmid,
                            disk: disk.device_id.clone(),
                            detail,
                        },
                    });
                }
            }

            if !maps.is_empty() {
                // BTreeSet iteration is sorted, so the list is already ordered.
                let sorted_maps: Vec<String> = maps.iter().cloned().collect();
                multipath_devices.insert(vmid.to_string(), sorted_maps);
            }

            vms.push(ResolvedVm {
                vmid,
                name,
                status,
                disks,
                maps,
            });
        }

        Ok((vms, multipath_devices, warnings))
    }

    /// Discovers the VMs protected by multipath on this node.
    ///
    /// A VM is protected when at least one of its disks is a thick LVM
    /// volume whose device chain reaches a multipath map and its QEMU
    /// process is running; protection is bound to that process (PID plus
    /// start time). Disks that are not protected produce
    /// [`DiscoveryWarning`]s.
    pub async fn discover(
        &self,
        detector: &MpathDetector,
        paths: &HostPaths,
    ) -> PveSanResult<Discovery> {
        let storages = self.list_storage().await?;
        self.discover_with_storages(detector, paths, &storages)
            .await
    }

    /// [`PveSanClient::discover`] with an explicit storage configuration;
    /// `storages` replaces the `pvesh`/local-files query, so callers that
    /// already hold the definitions (tests, capture replay) do not have to
    /// re-derive them from the host.
    pub async fn discover_with_storages(
        &self,
        detector: &MpathDetector,
        paths: &HostPaths,
        storage_defs: &[StorageDef],
    ) -> PveSanResult<Discovery> {
        let (vms, _, warnings) = self
            .resolve_running_vms_with(detector, paths, storage_defs)
            .await?;

        let mut protected_vms = Vec::new();
        let mut warnings = warnings;
        for vm in vms {
            if vm.maps.is_empty() {
                continue;
            }
            match read_qemu_process(paths, vm.vmid) {
                Ok(process) => protected_vms.push(ProtectedVm {
                    vmid: vm.vmid,
                    name: vm.name,
                    maps: vm.maps,
                    process,
                }),
                Err(reason) => warnings.push(DiscoveryWarning::NoProcess {
                    vmid: vm.vmid,
                    reason,
                }),
            }
        }

        protected_vms.sort_by_key(|vm| vm.vmid);
        warnings.sort_by_key(|warning| match warning {
            DiscoveryWarning::ThinOnMultipath { vmid, .. }
            | DiscoveryWarning::OtherOnMultipath { vmid, .. }
            | DiscoveryWarning::NoProcess { vmid, .. } => *vmid,
        });

        Ok(Discovery {
            vms: protected_vms,
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{lv_dm_name, HostPaths};
    use std::path::PathBuf;

    #[test]
    fn lv_dm_name_doubles_dashes() {
        assert_eq!(lv_dm_name("vg-san-01", "lv-0001"), "vg--san--01-lv--0001");
    }

    #[test]
    fn host_paths_round_trips_through_serde() {
        let paths = HostPaths {
            sys_root: PathBuf::from("/sys"),
            proc_root: PathBuf::from("/proc"),
            dev_root: PathBuf::from("/dev"),
            qemu_pid_dir: PathBuf::from("/var/run/qemu-server"),
        };
        let json = serde_json::to_string(&paths).unwrap();
        let back: HostPaths = serde_json::from_str(&json).unwrap();
        assert_eq!(back, paths);
    }
}
