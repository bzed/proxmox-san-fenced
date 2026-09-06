//! Traversal helpers for the Linux sysfs block device directory structure.
//!
//! Provides utilities to resolve parent multipath devices for device-mapper
//! devices by recursively exploring their slave devices, and the
//! [`MpathDetector`] used to decide whether a device-mapper device is a
//! multipath map.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use std::collections::HashSet;

/// Decides whether a device-mapper device is a multipath map.
///
/// Detection uses the following sources, in order:
///
/// 1. The map names from the `multipathd show maps json` output. The `name`
///    of a map is always its device-mapper name, no matter which naming
///    scheme is configured (`user_friendly_names` enabled or disabled, or
///    user aliases), so this is the most reliable source.
/// 2. The `mpath-` prefix of the device-mapper UUID exported in
///    `/sys/block/<device>/dm/uuid`, which multipath sets on every map it
///    creates.
/// 3. As a last resort for environments without device-mapper UUID support,
///    the legacy convention of naming maps with an `mpath` prefix.
///
/// Implementations must treat the first two sources as authoritative; the
/// legacy name prefix is only a compatibility fallback.
pub struct MpathDetector {
    map_names: HashSet<String>,
}

impl Default for MpathDetector {
    fn default() -> Self {
        Self::new()
    }
}

impl MpathDetector {
    /// Creates a detector without multipathd data.
    ///
    /// Detection then relies on the device-mapper UUID and the legacy name
    /// prefix only.
    pub fn new() -> Self {
        Self {
            map_names: HashSet::new(),
        }
    }

    /// Creates a detector primed with the map names of the
    /// `multipathd show maps json` output.
    pub fn from_map_names<I>(names: I) -> Self
    where
        I: IntoIterator<Item = String>,
    {
        Self {
            map_names: names.into_iter().collect(),
        }
    }

    /// Returns `true` if the given device-mapper device is a multipath map.
    ///
    /// `dm_name` is the kernel name of the device (`dm-N` as listed in
    /// `/sys/block/`). Multipath maps are identified by their mapped name
    /// (the content of `dm/name`, which equals the map name reported by
    /// multipathd) or by the `mpath-` prefix of their device-mapper UUID.
    pub fn is_multipath_map(&self, sys_prefix: &str, dm_name: &str) -> bool {
        let name_path = format!("{sys_prefix}/block/{dm_name}/dm/name");
        let mapped_name = std::fs::read_to_string(name_path)
            .map(|name| name.trim().to_string())
            .ok();

        if let Some(mapped_name) = &mapped_name {
            if self.map_names.contains(mapped_name) {
                return true;
            }
        }

        let uuid_path = format!("{sys_prefix}/block/{dm_name}/dm/uuid");
        if let Ok(uuid) = std::fs::read_to_string(uuid_path) {
            if uuid.trim().starts_with("mpath-") {
                return true;
            }
        }

        // Legacy fallback for trees without device-mapper UUID support.
        mapped_name.is_some_and(|name| name.starts_with("mpath"))
    }
}

/// Recursively traverses `{sys_prefix}/block/{dm_name}/slaves/` to find all
/// parent multipath devices.
///
/// A device is considered a multipath map if [`MpathDetector::is_multipath_map`]
/// says so; otherwise its `dm-` slaves are traversed recursively. Keeps track
/// of visited devices to prevent infinite loops.
pub fn find_multipaths_for_dm(
    dm_name: &str,
    visited: &mut HashSet<String>,
    detector: &MpathDetector,
    sys_prefix: &str,
) -> HashSet<String> {
    let mut mpaths = HashSet::new();
    if !visited.insert(dm_name.to_string()) {
        return mpaths;
    }

    // Check if dm_name itself is a multipath device. The dm name of a
    // multipath map equals the map name reported by multipathd.
    if detector.is_multipath_map(sys_prefix, dm_name) {
        let mapped_name = std::fs::read_to_string(format!("{sys_prefix}/block/{dm_name}/dm/name"))
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|_| dm_name.to_string());
        mpaths.insert(mapped_name);
        return mpaths;
    }

    // Otherwise, check its slaves
    let slaves_dir = format!("{sys_prefix}/block/{dm_name}/slaves");
    if let Ok(entries) = std::fs::read_dir(slaves_dir) {
        for entry in entries.flatten() {
            let slave_name = entry.file_name().to_string_lossy().to_string();
            if slave_name.starts_with("dm-") {
                let sub_mpaths = find_multipaths_for_dm(&slave_name, visited, detector, sys_prefix);
                mpaths.extend(sub_mpaths);
            }
        }
    }

    mpaths
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{create_dir_all, write};
    use std::path::Path;

    fn write_mock_sys(name: &str, dm_devices: &[(&str, &str, Option<&str>)]) -> std::path::PathBuf {
        let temp_dir_path = std::env::temp_dir()
            .join(format!(
                "mock-sys-mpath-detector-{}",
                std::process::id()
            ))
            .join(name);
        let _ = std::fs::remove_dir_all(&temp_dir_path);

        for (dm_name, mapped_name, uuid) in dm_devices {
            let dm_dir = temp_dir_path.join("block").join(dm_name);
            create_dir_all(dm_dir.join("dm")).unwrap();
            write(dm_dir.join("dm/name"), format!("{mapped_name}\n")).unwrap();
            if let Some(uuid) = uuid {
                write(dm_dir.join("dm/uuid"), format!("{uuid}\n")).unwrap();
            }
        }

        temp_dir_path
    }

    #[test]
    fn test_find_multipaths_for_dm_with_multipathd_names() {
        // WWID-named maps as produced by `user_friendly_names no`: neither
        // device carries the legacy "mpath" name prefix.
        let temp_dir_path = write_mock_sys(
            "multipathd-names",
            &[
                (
                    "dm-0",
                    "36001405a415ff6800000000000000000",
                    Some("mpath-36001405a415ff6800000000000000000"),
                ),
                (
                    "dm-1",
                    "36001405a415ff6800000000000000001",
                    Some("mpath-36001405a415ff6800000000000000001"),
                ),
                ("dm-2", "storage-vm--104--disk--0", None),
            ],
        );
        let dm2_dir = temp_dir_path.join("block/dm-2");
        create_dir_all(dm2_dir.join("slaves")).unwrap();
        write(dm2_dir.join("slaves/dm-0"), "").unwrap();
        write(dm2_dir.join("slaves/dm-1"), "").unwrap();

        let detector = MpathDetector::from_map_names([
            "36001405a415ff6800000000000000000".to_string(),
            "36001405a415ff6800000000000000001".to_string(),
        ]);

        let mut visited = HashSet::new();
        let mpaths = find_multipaths_for_dm(
            "dm-2",
            &mut visited,
            &detector,
            &temp_dir_path.to_string_lossy(),
        );

        assert_eq!(mpaths.len(), 2);
        assert!(mpaths.contains("36001405a415ff6800000000000000000"));
        assert!(mpaths.contains("36001405a415ff6800000000000000001"));

        let _ = std::fs::remove_dir_all(&temp_dir_path);
    }

    #[test]
    fn test_find_multipaths_for_dm_uuid_fallback() {
        // No multipathd data available: the dm UUID prefix must be enough to
        // detect the WWID-named map.
        let temp_dir_path = write_mock_sys(
            "uuid-fallback",
            &[
                (
                    "dm-0",
                    "36001405a415ff6800000000000000000",
                    Some("mpath-36001405a415ff6800000000000000000"),
                ),
                ("dm-2", "storage-vm--104--disk--0", None),
            ],
        );
        let dm2_dir = temp_dir_path.join("block/dm-2");
        create_dir_all(dm2_dir.join("slaves")).unwrap();
        write(dm2_dir.join("slaves/dm-0"), "").unwrap();

        let detector = MpathDetector::new();
        let mut visited = HashSet::new();
        let mpaths = find_multipaths_for_dm(
            "dm-2",
            &mut visited,
            &detector,
            &temp_dir_path.to_string_lossy(),
        );

        assert_eq!(mpaths.len(), 1);
        assert!(mpaths.contains("36001405a415ff6800000000000000000"));

        let _ = std::fs::remove_dir_all(&temp_dir_path);
    }

    #[test]
    fn test_non_multipath_devices_are_ignored() {
        // LVM volumes carry LVM- UUIDs (or none in the collected mock data)
        // and must not be detected as multipath maps.
        let temp_dir_path = write_mock_sys(
            "non-mpath",
            &[
                ("dm-0", "pve-swap", Some("LVM-abc123")),
                ("dm-1", "pve-root", None),
                ("dm-2", "storage-vm--104--disk--0", None),
            ],
        );
        let dm2_dir = temp_dir_path.join("block/dm-2");
        create_dir_all(dm2_dir.join("slaves")).unwrap();
        write(dm2_dir.join("slaves/dm-0"), "").unwrap();
        write(dm2_dir.join("slaves/dm-1"), "").unwrap();

        let detector = MpathDetector::new();
        let mut visited = HashSet::new();
        let mpaths = find_multipaths_for_dm(
            "dm-2",
            &mut visited,
            &detector,
            &temp_dir_path.to_string_lossy(),
        );

        assert!(mpaths.is_empty());

        let _ = std::fs::remove_dir_all(&temp_dir_path);
    }

    #[test]
    fn test_legacy_name_prefix_fallback() {
        // Trees without dm UUID support: the legacy "mpath" name prefix is
        // still honored as last resort.
        let temp_dir_path = write_mock_sys("legacy", &[("dm-0", "mpatha", None)]);
        let detector = MpathDetector::new();

        assert!(detector.is_multipath_map(&temp_dir_path.to_string_lossy(), "dm-0"));
        let mut visited = HashSet::new();
        let mpaths = find_multipaths_for_dm(
            "dm-0",
            &mut visited,
            &detector,
            &temp_dir_path.to_string_lossy(),
        );
        assert_eq!(mpaths, HashSet::from(["mpatha".to_string()]));

        let _ = std::fs::remove_dir_all(&temp_dir_path);
    }

    #[test]
    fn test_existing_collected_sysfs_mock_still_resolves() {
        // The collected real-life sysfs mock in test-data/sys has no dm UUID
        // files (see the errata notes); the legacy name prefix must keep it
        // working when no multipathd data is available.
        let sys_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-data/sys");
        if !sys_root.is_dir() {
            return;
        }

        let detector = MpathDetector::new();
        assert!(detector.is_multipath_map(&sys_root.to_string_lossy(), "dm-23"));
        assert!(detector.is_multipath_map(&sys_root.to_string_lossy(), "dm-24"));
        assert!(!detector.is_multipath_map(&sys_root.to_string_lossy(), "dm-0"));

        let mut visited = HashSet::new();
        let mpaths = find_multipaths_for_dm(
            "dm-23",
            &mut visited,
            &detector,
            &sys_root.to_string_lossy(),
        );
        assert_eq!(mpaths, HashSet::from(["mpatha".to_string()]));
    }
}
