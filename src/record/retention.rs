//! The retention plans of the recorder: which stored segments and incident
//! directories to delete, decided without touching the filesystem.
//!
//! Two policies live here, both pure functions over the directory tree that
//! the writer thread executes as deletion lists:
//!
//! - Healthy pruning (after a rotation): a segment is deleted when its
//!   successor started before the retention window (`now_ms - keep_ms`),
//!   that is when the segment ended before the window began; the retained
//!   rolling history keeps covering the last `keep_ms` without a gap. The
//!   newest segment (the one being written, with no successor) is never
//!   deleted.
//! - Cap pruning (when the tree exceeds `max_bytes`): the oldest incident
//!   directories are deleted first, but only while a newer incident remains;
//!   only then is the rolling history cut, oldest segment first. The newest
//!   incident is never deleted, and when even that does not fit, recording
//!   stops (`CapPlan::stopped`).
//!
//! Timestamps come from the segment and incident names
//! (`segment-<wall>.jsonl`, `incident-<wall>`, RFC 3339 UTC), so the plans
//! are deterministic functions of the tree and the supplied clock value.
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

use std::path::{Path, PathBuf};

/// The name prefix of the rolling segment files.
const SEGMENT_PREFIX: &str = "segment-";

/// The name prefix of the incident directories.
const INCIDENT_PREFIX: &str = "incident-";

/// One stored segment file with the metadata the plans need.
pub(crate) struct Stored {
    /// The segment file path.
    pub path: PathBuf,
    /// Its size in bytes.
    pub size_bytes: u64,
    /// Its wall-clock start (epoch milliseconds) parsed from its name.
    pub start_ms: u64,
}

/// The cap-pruning plan of [`plan_cap_pruning`].
pub(crate) struct CapPlan {
    /// The incident directories to delete, oldest first.
    pub incidents: Vec<PathBuf>,
    /// The rolling segments to delete, oldest first.
    pub segments: Vec<PathBuf>,
    /// True when even deleting everything the policy allows would not fit
    /// under the cap: recording must stop.
    pub stopped: bool,
}

/// Lists the segment files under `dir` (`segment-<wall>.jsonl`), oldest
/// first by name.
pub(crate) fn list_segments(dir: &Path) -> Vec<Stored> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut segments: Vec<Stored> = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        let Some(stem) = name.strip_prefix(SEGMENT_PREFIX) else {
            continue;
        };
        let Some(stem) = stem.strip_suffix(".jsonl") else {
            continue;
        };
        let Some(start_ms) = wall_ms(stem) else {
            continue;
        };
        let size_bytes = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
        segments.push(Stored {
            path: entry.path(),
            size_bytes,
            start_ms,
        });
    }
    segments.sort_by_key(|segment| segment.start_ms);
    segments
}

/// Lists the incident directories under `dir` (`incident-<wall>`), oldest
/// first by name.
pub(crate) fn list_incidents(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut incidents: Vec<PathBuf> = entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(INCIDENT_PREFIX))
                && entry.path().is_dir()
        })
        .map(|entry| entry.path())
        .collect();
    incidents.sort();
    incidents
}

/// The deletion plan for the healthy rolling history: a segment is deleted
/// when its successor started before the retention window
/// (`now_ms - keep_ms`), that is when the segment ended before the window
/// began, so the retained history covers the whole window without a gap.
/// The newest segment (with no successor, the one being written) is never
/// deleted.
pub(crate) fn plan_healthy_pruning(segment_dir: &Path, keep_ms: u64, now_ms: u64) -> Vec<PathBuf> {
    let segments = list_segments(segment_dir);
    let cutoff_ms = now_ms.saturating_sub(keep_ms);
    // A segment goes when the next one started before the window, so the
    // segment itself ended before the window began. The newest segment has
    // no successor in the list and is never deleted.
    segments
        .windows(2)
        .filter(|pair| pair[1].start_ms < cutoff_ms)
        .map(|pair| pair[0].path.clone())
        .collect()
}

/// The cap-pruning plan: the tree is brought under `max_bytes` by deleting
/// the oldest incident directories first (only while a newer incident
/// remains), then the oldest closed rolling segments; the newest incident
/// and the newest segment (the one being written) are never deleted.
/// `stopped` is true when even deleting everything the policy allows would
/// not fit. The incidents live directly under `incident_dir`, the rolling
/// segments inside `segment_dir`.
pub(crate) fn plan_cap_pruning(incident_dir: &Path, segment_dir: &Path, max_bytes: u64) -> CapPlan {
    let mut incidents = list_incidents(incident_dir);
    let mut segments = list_segments(segment_dir);
    let mut total: u64 = segments.iter().map(|segment| segment.size_bytes).sum();
    for incident in &incidents {
        total = total.saturating_add(dir_size(incident));
    }

    let mut plan = CapPlan {
        incidents: Vec::new(),
        segments: Vec::new(),
        stopped: false,
    };
    while total > max_bytes {
        if incidents.len() >= 2 {
            // Oldest incident goes, a newer one remains: allowed.
            let oldest = incidents.remove(0);
            total = total.saturating_sub(dir_size(&oldest));
            plan.incidents.push(oldest);
            continue;
        }
        if segments.len() >= 2 {
            // The newest segment is the one being written: everything
            // before it is closed history and may be cut.
            let oldest = segments.remove(0);
            total = total.saturating_sub(oldest.size_bytes);
            plan.segments.push(oldest.path);
            continue;
        }
        // Only the newest incident and the current segment are left: the
        // recorder must not delete either, so recording stops.
        plan.stopped = true;
        break;
    }
    plan
}

/// The total size of the files under `dir` (recursively).
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Parses an RFC 3339 UTC wall-clock string (`YYYY-MM-DDTHH:MM:SS.mmmZ`)
/// into epoch milliseconds; `None` when the shape or the values do not fit.
fn wall_ms(wall: &str) -> Option<u64> {
    let bytes = wall.as_bytes();
    if bytes.len() != 24
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'.'
        || bytes[23] != b'Z'
    {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u64> { wall.get(range)?.parse().ok() };
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    let millis = number(20..23)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    Some(
        days_from_civil(year, month, day) * 86_400_000
            + hour * 3_600_000
            + minute * 60_000
            + second * 1000
            + millis,
    )
}

/// Days from 1970-01-01 to the given civil date (Howard Hinnant's
/// `days_from_civil`, the inverse of `civil_from_days` in `format.rs`).
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * if month > 2 { month - 3 } else { month + 9 } + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Creates a segment file with `size` bytes of content and the given
    /// wall-clock name; returns its path.
    fn segment(dir: &Path, wall: &str, size: u64) -> PathBuf {
        let path = dir.join(format!("{SEGMENT_PREFIX}{wall}.jsonl"));
        fs::write(&path, vec![b'x'; size as usize]).unwrap();
        path
    }

    /// Creates an incident directory with one segment file of `size` bytes.
    fn incident(dir: &Path, wall: &str, size: u64) -> PathBuf {
        let path = dir.join(format!("{INCIDENT_PREFIX}{wall}"));
        fs::create_dir_all(&path).unwrap();
        segment(&path, wall, size);
        path
    }

    #[test]
    fn wall_ms_parses_the_documented_shape() {
        assert_eq!(wall_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(wall_ms("2026-12-09T12:34:56.789Z"), Some(1_796_819_696_789));
        // A leap day and the shape checks.
        assert!(wall_ms("2024-02-29T00:00:00.000Z").is_some());
        assert_eq!(wall_ms("not-a-wall"), None);
        assert_eq!(wall_ms("2026-13-01T00:00:00.000Z"), None);
        assert_eq!(wall_ms("2026-12-32T00:00:00.000Z"), None);
        assert_eq!(wall_ms("2026-12-09T24:00:00.000Z"), None);
    }

    #[test]
    fn days_from_civil_matches_the_epoch() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 9), 20_796);
    }

    #[test]
    fn healthy_pruning_keeps_the_window_and_never_the_newest() {
        let dir = tempfile_dir("retention-healthy");
        // Segments closing at 100 s intervals; keep 250 s, now at 1000 s:
        // the cutoff is 750 s, so segments closing before it go.
        segment(&dir, "2026-12-09T10:00:00.000Z", 10);
        segment(&dir, "2026-12-09T10:01:40.000Z", 10);
        segment(&dir, "2026-12-09T10:03:20.000Z", 10);
        segment(&dir, "2026-12-09T10:05:00.000Z", 10);
        let now_ms = wall_ms("2026-12-09T10:06:40.000Z").unwrap();

        let plan = plan_healthy_pruning(&dir, 250_000, now_ms);
        // The segment closing at 10:01:40 (next starts 10:03:20 < 10:02:30)
        // and the one closing at 10:03:20 (next starts 10:05:00 >= cutoff,
        // so it stays) — only the first goes; the newest is never deleted.
        assert_eq!(
            plan,
            vec![dir.join("segment-2026-12-09T10:00:00.000Z.jsonl")]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cap_pruning_deletes_oldest_incidents_first() {
        let dir = tempfile_dir("retention-cap");
        segment(&dir, "2026-12-09T10:00:00.000Z", 100);
        segment(&dir, "2026-12-09T10:01:00.000Z", 50);
        incident(&dir, "2026-12-09T09:00:00.000Z", 80);
        incident(&dir, "2026-12-09T09:30:00.000Z", 40);
        // Total: 100 + 50 + 80 + 40 = 270; cap 200: the oldest incident
        // (80) goes first, a newer one remains, and the remainder (190) fits.
        // Incidents and segments both live directly under `dir` here.
        let plan = plan_cap_pruning(&dir, &dir, 200);
        assert_eq!(
            plan.incidents,
            vec![dir.join("incident-2026-12-09T09:00:00.000Z")]
        );
        assert!(plan.segments.is_empty());
        assert!(!plan.stopped);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cap_pruning_never_deletes_the_newest_incident() {
        let dir = tempfile_dir("retention-cap-newest");
        segment(&dir, "2026-12-09T10:00:00.000Z", 100);
        incident(&dir, "2026-12-09T09:00:00.000Z", 150);
        // Total 250, cap 100: no second incident and no closed segment, so
        // nothing may be deleted and recording must stop.
        let plan = plan_cap_pruning(&dir, &dir, 100);
        assert!(plan.incidents.is_empty());
        assert!(plan.segments.is_empty());
        assert!(plan.stopped);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cap_pruning_cuts_rolling_history_when_only_one_incident() {
        let dir = tempfile_dir("retention-cap-rolling");
        segment(&dir, "2026-12-09T10:00:00.000Z", 100);
        segment(&dir, "2026-12-09T10:01:00.000Z", 50);
        incident(&dir, "2026-12-09T09:00:00.000Z", 40);
        // Total 190, cap 120: the single incident stays; the oldest closed
        // segment (100) goes, bringing the total to 90.
        let plan = plan_cap_pruning(&dir, &dir, 120);
        assert!(plan.incidents.is_empty());
        assert_eq!(
            plan.segments,
            vec![dir.join("segment-2026-12-09T10:00:00.000Z.jsonl")]
        );
        assert!(!plan.stopped);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn tempfile_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pve-san-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
