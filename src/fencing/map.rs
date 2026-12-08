//! Multipath map model, health assessment and queueing state.
//!
//! This module owns the parsed `show maps json` model and the pure helpers
//! the decision core builds on:
//!
//! - [`MultipathMap`] and its nested path-group/path types, parsed from the
//!   multipathd transport reply by [`parse_multipathd_response`].
//! - [`assess`], the health rule that decides whether a map has lost all
//!   usable paths (the former `is_map_dead`), returning [`MapNote`]s instead
//!   of touching the global status tracker, so the core stays pure.
//! - [`Queueing`] plus [`queue_releases_io`] and [`queues_forever`], which
//!   interpret the runtime `queueing`/`features` fields: the kill may only
//!   proceed once multipathd stopped queueing I/O for the map.
//!
//! # Invariants
//!
//! - Pure: no I/O, no clock, no global state. [`assess`], [`queue_releases_io`]
//!   and [`queues_forever`] are deterministic functions of their input.
//! - Missing fields never fence on their own: a missing `path_groups` or
//!   `dm_st` is treated as alive and reported through a [`MapNote`] (the
//!   caller turns it into a status issue), because transient multipathd
//!   omissions must not trigger a fence.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use log::warn;
use serde::{Deserialize, Serialize};
use std::env;

/// Returns `true` if the given multipath map is part of the active LUN set.
///
/// Active LUNs are stored as map names or UUIDs; multiple multipath devices
/// of a single VM are stored as a `+`-joined group.
pub(crate) fn map_matches_active_lun(map: &MultipathMap, lun: &str) -> bool {
    if lun.contains('+') {
        lun.split('+')
            .any(|part| part == map.name || part == map.uuid)
    } else {
        lun == map.name || lun == map.uuid
    }
}

/// The top-level `show maps json` reply from the multipathd transport.
#[derive(Deserialize, Debug)]
pub(crate) struct MultipathOutput {
    pub(crate) major_version: Option<u32>,
    pub(crate) minor_version: Option<u32>,
    pub(crate) maps: Option<Vec<MultipathMap>>,
}

/// Parses a `show maps json` reply into the list of maps.
///
/// Returns `None` when the reply is too large, malformed, or from an
/// unsupported schema version. The size limit defaults to the multipathd
/// transport's own maximum reply length and can be overridden with
/// `PVE_SAN_MAX_RESPONSE_SIZE` (used by tests).
pub fn parse_multipathd_response(response_json: &str) -> Option<Vec<MultipathMap>> {
    // The multipathd transport in libmultipath never delivers more than
    // MAX_REPLY_LEN bytes, so the same value is the natural default here. The
    // env var exists as an override for tests and unusual setups.
    let max_size = env::var("PVE_SAN_MAX_RESPONSE_SIZE")
        .ok()
        .and_then(|val| val.parse::<usize>().ok())
        .unwrap_or(libmultipath::MAX_REPLY_LEN);

    if response_json.len() > max_size {
        warn!("Rejected multipathd response: size exceeds limit of {max_size} bytes");
        return None;
    }

    match serde_json::from_str::<MultipathOutput>(response_json) {
        Ok(out) => {
            if let (Some(major), Some(minor)) = (out.major_version, out.minor_version) {
                if major != 0 {
                    warn!("Unsupported multipathd JSON schema version: {major}.{minor}");
                }
            } else {
                warn!("Missing version fields in multipathd JSON response");
            }
            Some(out.maps.unwrap_or_default())
        }
        Err(e) => {
            warn!("Failed to parse multipathd response: {e}");
            None
        }
    }
}

/// One multipath map as reported by `show maps json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MultipathMap {
    pub(crate) name: String,
    pub(crate) uuid: String,
    #[serde(rename = "path_groups")]
    pub(crate) path_groups: Option<Vec<PathGroup>>,
    pub(crate) vend: Option<String>,
    pub(crate) prod: Option<String>,
    /// Runtime queueing state (`"<n> chk"`, `"<n> sec"`, `"off"`, `"on"`,
    /// `"-"`); `None` when the field is absent or could not be interpreted.
    pub(crate) queueing: Option<String>,
    /// Runtime feature flags (e.g. `"1 queue_if_no_path"`).
    pub(crate) features: Option<String>,
    /// The sysfs device name of the map (e.g. `"dm-0"`).
    pub(crate) sysfs: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PathGroup {
    #[serde(rename = "dm_st")]
    pub(crate) dm_st: Option<String>,
    pub(crate) paths: Option<Vec<MpathPath>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct MpathPath {
    #[serde(rename = "dm_st")]
    pub(crate) dm_st: Option<String>,
}

/// The runtime queueing state of a map, parsed from the `queueing` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Queueing {
    /// Numeric `no_path_retry`, paths available, not queueing (`n` is the
    /// retry count, not seconds).
    Checking(u32),
    /// All paths down, queueing, `n` seconds left.
    Seconds(u32),
    /// Not queueing: `no_path_retry fail`, or the countdown expired. Queued
    /// I/O has failed; a killed QEMU can exit.
    Off,
    /// Queues forever (`no_path_retry queue`): unsupported, the fencing
    /// action is the SysRq escalation.
    On,
    /// `no_path_retry` undefined; queueing then follows `features`.
    Unset,
    /// The field was absent or could not be interpreted.
    Unknown(String),
}

impl Queueing {
    /// Parses the raw `queueing` string of `show maps json`.
    ///
    /// Recognised values are `"<n> chk"`, `"<n> sec"`, `"off"`, `"on"` and
    /// `"-"`; anything else becomes [`Queueing::Unknown`] with the raw text
    /// preserved.
    pub fn parse(s: &str) -> Queueing {
        let fields: Vec<&str> = s.split_whitespace().collect();
        match fields.as_slice() {
            [n, "chk"] => n
                .parse()
                .map_or_else(|_| Queueing::Unknown(s.to_string()), Queueing::Checking),
            [n, "sec"] => n
                .parse()
                .map_or_else(|_| Queueing::Unknown(s.to_string()), Queueing::Seconds),
            ["off"] => Queueing::Off,
            ["on"] => Queueing::On,
            ["-"] => Queueing::Unset,
            _ => Queueing::Unknown(s.to_string()),
        }
    }
}

/// A finding about a map that is not its dead/alive verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapNote {
    /// The `path_groups` array was missing; the map is treated as alive to
    /// avoid false fencing on transient multipathd omissions.
    MissingPathGroups,
    /// A `dm_st` field (path group or individual path) was missing; the
    /// affected group/path is treated as alive.
    MissingDmState,
}

/// The health verdict of a map: whether it lost all usable paths, plus any
/// notes about missing fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapHealth {
    /// `true` when the map has no usable path (or vanished), `false` when at
    /// least one path is usable.
    pub dead: bool,
    /// Missing-field findings; the caller turns them into status issues.
    pub notes: Vec<MapNote>,
}

/// Assesses whether a map has lost all usable paths.
///
/// These are the exact rules of the former `is_map_dead`, but the findings
/// about missing fields are returned as [`MapNote`]s instead of being pushed
/// into the global status tracker, so the decision core stays pure. Missing
/// `path_groups` or `dm_st` fields are treated as alive (a transient
/// multipathd omission must not fence); a pathless or path-less map is
/// deliberately treated as dead, because multipathd only removes failed paths
/// after `dev_loss_tmo` expires.
pub fn assess(map: &MultipathMap) -> MapHealth {
    let mut notes = Vec::new();
    let dead = match &map.path_groups {
        None => {
            notes.push(MapNote::MissingPathGroups);
            false
        }
        Some(path_groups) => {
            let mut active_path_found = false;
            for pg in path_groups {
                let pg_alive = match &pg.dm_st {
                    Some(st) => st != "offline" && st != "failed",
                    None => {
                        notes.push(MapNote::MissingDmState);
                        true
                    }
                };
                if !pg_alive {
                    continue;
                }
                if let Some(paths) = &pg.paths {
                    for path in paths {
                        match &path.dm_st {
                            Some(dm_st) => {
                                if dm_st != "failed" && dm_st != "faulty" && dm_st != "ghost" {
                                    active_path_found = true;
                                    break;
                                }
                            }
                            None => {
                                notes.push(MapNote::MissingDmState);
                                active_path_found = true;
                                break;
                            }
                        }
                    }
                    if active_path_found {
                        break;
                    }
                }
            }
            !active_path_found
        }
    };
    MapHealth { dead, notes }
}

/// Whether the map's current queueing state releases I/O (queued requests now
/// fail, so a killed QEMU can exit).
///
/// `None` when the `queueing` field is missing or unparseable (the caller
/// falls back to the configured deadline); `Some(true)` for `"off"` and for
/// `"-"` without `queue_if_no_path` in `features`; `Some(false)` while the map
/// is still queueing (`"on"`, `"<n> sec"`, `"<n> chk"`).
pub fn queue_releases_io(map: &MultipathMap) -> Option<bool> {
    match Queueing::parse(map.queueing.as_deref()?) {
        Queueing::Off => Some(true),
        Queueing::Unset => Some(
            !map.features
                .as_deref()
                .is_some_and(|f| f.contains("queue_if_no_path")),
        ),
        Queueing::Checking(_) | Queueing::Seconds(_) | Queueing::On => Some(false),
        Queueing::Unknown(_) => None,
    }
}

/// Whether the map queues I/O forever (`no_path_retry queue`), which no kill
/// can ever survive: the fencing action is the SysRq escalation.
///
/// True for queueing `"on"`, and for `"-"` with `queue_if_no_path` in the
/// map's runtime `features`.
pub fn queues_forever(map: &MultipathMap) -> bool {
    match map.queueing.as_deref() {
        None => false,
        Some(queueing) => match Queueing::parse(queueing) {
            Queueing::On => true,
            Queueing::Unset => map
                .features
                .as_deref()
                .is_some_and(|f| f.contains("queue_if_no_path")),
            Queueing::Checking(_) | Queueing::Seconds(_) | Queueing::Off => false,
            Queueing::Unknown(_) => false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn workspace_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    fn read_capture(rel: &str) -> String {
        let path = workspace_root()
            .join("test-data")
            .join("captures")
            .join("iscsi-lab-2026-12-07")
            .join(rel);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to read {}: {e}", path.display()))
    }

    #[test]
    fn parses_queueing_values() {
        let cases: &[(&str, Queueing)] = &[
            ("12 chk", Queueing::Checking(12)),
            ("61 sec", Queueing::Seconds(61)),
            ("off", Queueing::Off),
            ("on", Queueing::On),
            ("-", Queueing::Unset),
            ("garbage", Queueing::Unknown("garbage".to_string())),
        ];
        for (input, expected) in cases {
            assert_eq!(Queueing::parse(input), *expected, "input {input:?}");
        }
    }

    #[test]
    fn assess_matches_old_rules() {
        // Every case of the old `is_map_dead` tests, converted to compare the
        // whole `MapHealth` value.
        let cases: &[(MultipathMap, MapHealth)] = &[
            // --- alive cases ---
            (
                // 1. at least one active path
                map(
                    "mpatha",
                    "36001405a415ff6800000000000000000",
                    Some(vec![group(
                        Some("active"),
                        Some(vec![path(Some("active")), path(Some("failed"))]),
                    )]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![],
                },
            ),
            (
                // 2. missing dm_st on the path group and on the path (treated
                // as alive, one note per missing field)
                map(
                    "mpatha",
                    "36001",
                    Some(vec![group(None, Some(vec![path(None)]))]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![MapNote::MissingDmState, MapNote::MissingDmState],
                },
            ),
            (
                // 3. path state "undef" (alive: not failed/faulty/ghost)
                map(
                    "mpatha",
                    "36002",
                    Some(vec![group(Some("active"), Some(vec![path(Some("undef"))]))]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![],
                },
            ),
            (
                // 4. path group state "enabled"
                map(
                    "mpatha",
                    "36003",
                    Some(vec![group(
                        Some("enabled"),
                        Some(vec![path(Some("active"))]),
                    )]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![],
                },
            ),
            (
                // 5. path group state "disabled" but an active path
                map(
                    "mpatha",
                    "36004",
                    Some(vec![group(
                        Some("disabled"),
                        Some(vec![path(Some("active"))]),
                    )]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![],
                },
            ),
            (
                // 6. path group state "undef"
                map(
                    "mpatha",
                    "36005",
                    Some(vec![group(Some("undef"), Some(vec![path(Some("active"))]))]),
                ),
                MapHealth {
                    dead: false,
                    notes: vec![],
                },
            ),
            // --- dead cases ---
            (
                // 1. all paths failed
                map(
                    "mpatha",
                    "368a",
                    Some(vec![group(
                        Some("active"),
                        Some(vec![path(Some("failed")), path(Some("failed"))]),
                    )]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
            (
                // 2. empty paths list
                map(
                    "mpatha",
                    "368b",
                    Some(vec![group(Some("active"), Some(vec![]))]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
            (
                // 3. no path_groups field (treated as alive, safe tradeoff)
                map("mpatha", "368c", None),
                MapHealth {
                    dead: false,
                    notes: vec![MapNote::MissingPathGroups],
                },
            ),
            (
                // 4. ghost paths only
                map(
                    "mpatha",
                    "368d",
                    Some(vec![group(Some("active"), Some(vec![path(Some("ghost"))]))]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
            (
                // 5. inactive path group (offline)
                map(
                    "mpatha",
                    "368e",
                    Some(vec![group(
                        Some("offline"),
                        Some(vec![path(Some("active"))]),
                    )]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
            (
                // 6. path group state "failed"
                map(
                    "mpatha",
                    "368f",
                    Some(vec![group(
                        Some("failed"),
                        Some(vec![path(Some("active"))]),
                    )]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
            (
                // 7. path state "faulty"
                map(
                    "mpatha",
                    "368g",
                    Some(vec![group(
                        Some("active"),
                        Some(vec![path(Some("faulty"))]),
                    )]),
                ),
                MapHealth {
                    dead: true,
                    notes: vec![],
                },
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(&assess(input), expected, "map {:?}", input.name);
        }
    }

    #[test]
    fn unset_without_queue_if_no_path_releases_io() {
        // The unset-all-paths sample at the point where the map has 0 active
        // paths: queueing "-" with features "0" means the queued I/O is
        // released, so the kill may proceed once the debounce passed.
        let json = read_capture(
            "20261207T190544Z-unset-all-paths/samples/show_maps_json/000040-000040904.json",
        );
        let maps = parse_multipathd_response(&json).expect("sample parses");
        let map = maps
            .iter()
            .find(|m| m.name == "mpatha")
            .expect("mpatha present");
        assert_eq!(
            assess(map),
            MapHealth {
                dead: true,
                notes: vec![]
            },
            "the sample map has 0 active paths"
        );
        assert_eq!(queue_releases_io(map), Some(true));
    }

    #[test]
    fn on_queues_forever() {
        // The queue-kill-dead sample: queueing "on" is the unsupported
        // infinite queueing; the fencing action is the SysRq escalation.
        let json = read_capture(
            "20261207T185605Z-queue-kill-dead/samples/show_maps_json/000001-000001439.json",
        );
        let maps = parse_multipathd_response(&json).expect("sample parses");
        let map = maps
            .iter()
            .find(|m| m.name == "mpatha")
            .expect("mpatha present");
        assert!(queues_forever(map));
    }

    fn map(name: &str, uuid: &str, path_groups: Option<Vec<PathGroup>>) -> MultipathMap {
        MultipathMap {
            name: name.to_string(),
            uuid: uuid.to_string(),
            path_groups,
            vend: None,
            prod: None,
            queueing: None,
            features: None,
            sysfs: None,
        }
    }

    fn group(dm_st: Option<&str>, paths: Option<Vec<MpathPath>>) -> PathGroup {
        PathGroup {
            dm_st: dm_st.map(str::to_string),
            paths,
        }
    }

    fn path(dm_st: Option<&str>) -> MpathPath {
        MpathPath {
            dm_st: dm_st.map(str::to_string),
        }
    }
}
