//! Resolution of the mount source of a path from the proc mount table.
//!
//! A `dir` storage is a directory on a filesystem; whether that filesystem
//! sits on a multipath map is decided by the mount source of the
//! longest-prefix mount point of the directory in the proc mount table
//! (`<proc_root>/self/mountinfo`). The source is only meaningful when it
//! names a device-mapper device (`/dev/mapper/<name>`, `/dev/dm-<n>` or a
//! device-mapper name); other sources (plain partitions, network
//! filesystems, `tmpfs`, ...) resolve to no multipath maps.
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

use std::path::Path;

/// Returns the mount source of the longest-prefix mount point of `path` in
/// the mount table at `<proc_root>/self/mountinfo`, or `None` if no mount
/// point covers `path` or the mount table cannot be read.
///
/// Every line of the mount table has the format
/// `<mount id> <parent id> <major>:<minor> <root> <mount point> <options>
/// ... - <fstype> <source> <super options>`; the mount point is the fifth
/// field and the source follows the `-` separator token.
pub(crate) fn mount_source_for(path: &str, proc_root: &Path) -> Option<String> {
    let mountinfo = std::fs::read_to_string(proc_root.join("self").join("mountinfo")).ok()?;

    let mut best: Option<(usize, String)> = None;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(mount_point) = fields.get(4) else {
            continue;
        };
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        let Some(source) = fields.get(separator + 2) else {
            continue;
        };

        // A mount point covers the path when the path is the mount point
        // itself or lives below it; the root mount ("/") covers everything.
        let prefix = if mount_point.ends_with('/') {
            mount_point.to_string()
        } else {
            format!("{mount_point}/")
        };
        let covers = path == *mount_point || path.starts_with(&prefix);
        if covers
            && best
                .as_ref()
                .is_none_or(|(len, _)| mount_point.len() > *len)
        {
            best = Some((mount_point.len(), source.to_string()));
        }
    }

    best.map(|(_, source)| source)
}

#[cfg(test)]
mod tests {
    use super::mount_source_for;
    use std::path::PathBuf;

    /// Writes a mount table with the given lines into a temporary proc root
    /// and returns the root.
    fn proc_root_with_mounts(name: &str, lines: &[&str]) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("mountinfo-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("self")).unwrap();
        std::fs::write(root.join("self").join("mountinfo"), lines.join("\n")).unwrap();
        root
    }

    #[test]
    fn longest_prefix_mount_wins() {
        let root = proc_root_with_mounts(
            "longest-prefix",
            &[
                "25 35 98:0 /var/lib /var/lib rw shared:100 - ext4 /dev/mapper/rootvg-var rw",
                "26 25 98:1 /var/lib/vz /var/lib/vz rw - ext4 /dev/mapper/vg--vip-disk rw",
            ],
        );

        assert_eq!(
            mount_source_for("/var/lib/vz", &root).as_deref(),
            Some("/dev/mapper/vg--vip-disk")
        );
        // A path below the deeper mount still resolves through it.
        assert_eq!(
            mount_source_for("/var/lib/vz/images", &root).as_deref(),
            Some("/dev/mapper/vg--vip-disk")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn root_mount_covers_every_path() {
        let root = proc_root_with_mounts(
            "root-mount",
            &["25 35 98:0 / / rw - ext4 /dev/mapper/rootvg-root rw"],
        );

        // The root mount covers every path, so even a path that is not
        // separately mounted resolves to the root source.
        assert_eq!(
            mount_source_for("/nonexistent", &root).as_deref(),
            Some("/dev/mapper/rootvg-root")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_mount_table_resolves_to_nothing() {
        let root =
            std::env::temp_dir().join(format!("mountinfo-test-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        assert_eq!(mount_source_for("/var/lib/vz", &root), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn non_device_sources_are_reported_as_is() {
        // The caller decides what a source means; a tmpfs source simply
        // never matches a device-mapper map.
        let root = proc_root_with_mounts(
            "non-device",
            &["21 1 0:21 /run /run rw nosuid - tmpfs tmpfs rw"],
        );

        assert_eq!(
            mount_source_for("/run/lock", &root).as_deref(),
            Some("tmpfs")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
