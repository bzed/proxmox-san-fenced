//! The JSON Lines record types of the recorder: the flat record envelope
//! ([`Record`]), its payload variants ([`RecordBody`]) and the header record
//! that opens every file.
//!
//! The wire format is one JSON object per line with a flat `"kind"` field
//! selecting the payload: `header`, `config`, `maps`, `observation`,
//! `action` or `recorder`. The payload fields of a record body are inlined
//! next to `seq`, `t_ms` and `wall`, so a line carries the record's identity
//! and its full content; replay refuses records whose `format` differs from
//! [`FORMAT_VERSION`].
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

use serde::{Deserialize, Serialize};

use crate::fencing::{Action, CoreOptions, MapConfig, Observation};

/// The on-disk format version written by this crate.
///
/// Effectively a major version: replay refuses to process records with a
/// different major version instead of guessing the meaning of fields.
pub const FORMAT_VERSION: u32 = 1;

/// The header record that opens every recording.
///
/// It carries everything replay needs to reconstruct the run: the format
/// version, the daemon version and host, the effective decision-core options
/// and the SysRq characters, plus the wall-clock time the daemon started
/// (`start_wall`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    /// The on-disk format version (see [`FORMAT_VERSION`]).
    pub format: u32,
    /// The version of the writing daemon.
    pub daemon_version: String,
    /// The host name the daemon recorded on.
    pub host: String,
    /// The effective decision-core options.
    pub options: CoreOptions,
    /// The configured SysRq trigger characters, as the operator gave them.
    pub sysrq_chars: String,
    /// Whether the daemon runs in test mode (decisions logged, not carried
    /// out).
    pub test_mode: bool,
    /// The wall-clock time (RFC 3339, UTC) at daemon start.
    pub start_wall: String,
}

/// A record of the recorder's own state.
///
/// These events ride in [`RecordBody::Recorder`] records and tell the reader
/// what the recorder did between the data records: records dropped because
/// the writer could not keep up, segment rotations, incident boundaries and
/// write errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecorderEvent {
    /// Records dropped since the last reported record because the writer
    /// could not keep up; `count` is that number.
    Dropped {
        /// The number of dropped records.
        count: u64,
    },
    /// The recording rotated into a new segment.
    Rotated,
    /// A recording incident started; `dir` is the incident directory.
    IncidentStart {
        /// The incident directory.
        dir: String,
    },
    /// The running incident ended (all maps healthy again, or the daemon
    /// stopped).
    IncidentEnd,
    /// A write to the record file failed; `message` describes the failure.
    WriteError {
        /// The failure description.
        message: String,
    },
}

/// The payload of one [`Record`].
///
/// The variant name selects the flat `"kind"` field on the wire; the payload
/// fields are inlined next to it. [`RecordBody`] therefore does not derive
/// `Serialize`/`Deserialize` (serde cannot inline a newtype variant's payload
/// through the tag); the manual implementations delegate to the private
/// [`BodyFormat`] helper that does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordBody {
    /// The header record that opens a recording ([`Header`]).
    Header(Header),
    /// The merged multipathd config snapshot of one poll, as handed to the
    /// core, with the raw `show config local` reply.
    Config {
        /// The raw `show config local` reply text.
        text: String,
        /// The merged per-map configuration, keyed by map name.
        maps: BTreeMap<String, MapConfig>,
    },
    /// The raw `show maps json` reply of one poll (or the transport error).
    Maps {
        /// The raw reply text, or the error when the query failed.
        raw: Result<String, String>,
    },
    /// One observation the driver fed to the core.
    Observation(Observation),
    /// One action the core returned for an observation.
    Action {
        /// The `seq` of the observation record this action was derived
        /// from.
        observation_seq: u64,
        /// The action the core returned.
        action: Action,
    },
    /// A record of the recorder's own state ([`RecorderEvent`]).
    Recorder(RecorderEvent),
}

/// The wire shape of [`RecordBody`].
///
/// The derived implementations of this helper do the flat tagged serialisation
/// (variant names snake-cased into `"kind"`, payload fields inlined);
/// [`RecordBody`]'s manual implementations only convert between the two
/// shapes. It is private: callers see only [`RecordBody`].
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum BodyFormat {
    /// [`RecordBody::Header`].
    Header {
        /// The header payload, inlined.
        #[serde(flatten)]
        header: Header,
    },
    /// [`RecordBody::Config`].
    Config {
        /// The raw config text.
        text: String,
        /// The merged per-map configuration.
        maps: BTreeMap<String, MapConfig>,
    },
    /// [`RecordBody::Maps`].
    Maps {
        /// The raw reply text or error.
        raw: Result<String, String>,
    },
    /// [`RecordBody::Observation`].
    Observation {
        /// The observation, inlined as its externally tagged form.
        #[serde(flatten)]
        observation: Observation,
    },
    /// [`RecordBody::Action`].
    Action {
        /// The `seq` of the observation record.
        observation_seq: u64,
        /// The action, inlined as its externally tagged form.
        #[serde(flatten)]
        action: Action,
    },
    /// [`RecordBody::Recorder`].
    Recorder {
        /// The recorder event.
        event: RecorderEvent,
    },
}

impl Serialize for RecordBody {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let format = match self {
            Self::Header(header) => BodyFormat::Header {
                header: header.clone(),
            },
            Self::Config { text, maps } => BodyFormat::Config {
                text: text.clone(),
                maps: maps.clone(),
            },
            Self::Maps { raw } => BodyFormat::Maps { raw: raw.clone() },
            Self::Observation(observation) => BodyFormat::Observation {
                observation: observation.clone(),
            },
            Self::Action {
                observation_seq,
                action,
            } => BodyFormat::Action {
                observation_seq: *observation_seq,
                action: action.clone(),
            },
            Self::Recorder(event) => BodyFormat::Recorder {
                event: event.clone(),
            },
        };
        format.serialize(serializer)
    }
}

/// Reads a [`RecordBody`] through a buffered [`serde_json::Value`].
///
/// The flattened `Observation`/`Action` payloads are decoded from the value
/// directly instead of through `BodyFormat`'s derived implementation: serde
/// buffers a flattened field as generic content, which cannot turn the string
/// keys of a JSON object back into integers, so an observation with a
/// `vmid`-keyed map (`PidDir`) would not parse. Decoding from a
/// `serde_json::Value` parses such keys.
impl<'de> Deserialize<'de> for RecordBody {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;

        let mut value = serde_json::Value::deserialize(deserializer)?;
        let fields = value
            .as_object_mut()
            .ok_or_else(|| D::Error::custom("a record body must be a JSON object"))?;
        match fields.get("kind").and_then(serde_json::Value::as_str) {
            Some("observation") => {
                fields.remove("kind");
                let observation = serde_json::from_value(value).map_err(D::Error::custom)?;
                return Ok(Self::Observation(observation));
            }
            Some("action") => {
                fields.remove("kind");
                let observation_seq = fields
                    .remove("observation_seq")
                    .ok_or_else(|| D::Error::missing_field("observation_seq"))?;
                let observation_seq =
                    serde_json::from_value(observation_seq).map_err(D::Error::custom)?;
                let action = serde_json::from_value(value).map_err(D::Error::custom)?;
                return Ok(Self::Action {
                    observation_seq,
                    action,
                });
            }
            _ => {}
        }
        let format = BodyFormat::deserialize(value).map_err(D::Error::custom)?;
        Ok(match format {
            BodyFormat::Header { header } => Self::Header(header),
            BodyFormat::Config { text, maps } => Self::Config { text, maps },
            BodyFormat::Maps { raw } => Self::Maps { raw },
            BodyFormat::Observation { observation } => Self::Observation(observation),
            BodyFormat::Action {
                observation_seq,
                action,
            } => Self::Action {
                observation_seq,
                action,
            },
            BodyFormat::Recorder { event } => Self::Recorder(event),
        })
    }
}

/// One record of a recording: the identity fields plus the payload.
///
/// `seq` is the running record number; gaps mark records the writer dropped
/// (the [`RecorderEvent::Dropped`] count quantifies them). `t_ms` is the
/// driver's monotonic clock (milliseconds since daemon start) — exactly the
/// value passed to the decision core — and `wall` the wall-clock time
/// (RFC 3339, UTC) for humans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The running record number; gaps mark dropped records.
    pub seq: u64,
    /// The monotonic clock value (ms since daemon start) the core saw.
    pub t_ms: u64,
    /// The wall-clock time (RFC 3339, UTC) of the record.
    pub wall: String,
    /// The record payload, selected by its flat `"kind"` field.
    #[serde(flatten)]
    pub body: RecordBody,
}

/// The current wall-clock time as an RFC 3339 UTC string with milliseconds.
pub fn wall_now_rfc3339() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    wall_rfc3339(now.as_secs(), now.subsec_millis())
}

/// Formats epoch milliseconds as an RFC 3339 UTC string with milliseconds.
///
/// Used for the segment and incident names (the writer's clock), which are
/// parsed back by the retention planner.
pub(crate) fn wall_rfc3339_ms(ms: u64) -> String {
    wall_rfc3339(ms / 1000, (ms % 1000) as u32)
}

/// Formats seconds and milliseconds since the Unix epoch as RFC 3339 UTC.
fn wall_rfc3339(secs: u64, millis: u32) -> String {
    let days = (secs / 86_400) as i64;
    let seconds_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    )
}

/// Converts days since 1970-01-01 to a `(year, month, day)` tuple.
///
/// Howard Hinnant's `civil_from_days` algorithm; valid for the whole range
/// of plausible record timestamps.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    fn core_options() -> CoreOptions {
        CoreOptions {
            poll_interval_ms: 5_000,
            max_failures: 3,
            kill_margin_ms: 15_000,
            kill_timeout_ms: 120_000,
        }
    }

    fn header() -> Header {
        Header {
            format: FORMAT_VERSION,
            daemon_version: "0.4.0".into(),
            host: "pve-test".into(),
            options: core_options(),
            sysrq_chars: "s,b".into(),
            test_mode: true,
            start_wall: "2026-12-09T00:00:00.000Z".into(),
        }
    }

    fn map_config(name: &str) -> MapConfig {
        MapConfig {
            name: name.into(),
            no_path_retry: Some("20".into()),
            polling_interval_s: Some(5),
            dev_loss_tmo: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: Some(false),
            transport: crate::fencing::Transport::Iscsi,
            path_timeouts: Vec::new(),
        }
    }

    #[test]
    fn record_round_trip() {
        let mut maps = BTreeMap::new();
        maps.insert("mpatha".to_string(), map_config("mpatha"));
        let bodies = [
            RecordBody::Header(header()),
            RecordBody::Config {
                text: "devices {\n}".into(),
                maps: maps.clone(),
            },
            RecordBody::Maps {
                raw: Ok("[{\"map\":\"mpatha\"}]".into()),
            },
            RecordBody::Observation(Observation::DiscoveryDone),
            // Integer map keys (vmid -> PID) inside the flattened payload:
            // the daemon writes this observation every poll.
            RecordBody::Observation(Observation::PidDir(BTreeMap::from([(100, 9068)]))),
            RecordBody::Observation(Observation::KillResult {
                vmid: 100,
                pid: 9068,
                outcome: crate::fencing::KillOutcome::Failed("EPERM".into()),
            }),
            RecordBody::Observation(Observation::Liveness {
                vmid: 100,
                pid: 9068,
                state: crate::fencing::Liveness::Gone,
            }),
            RecordBody::Observation(Observation::Discovery(Err("pvesh failed".into()))),
            RecordBody::Action {
                observation_seq: 42,
                action: Action::Kill {
                    vmid: 101,
                    process: libpve_san::QemuProcess {
                        pid: 4711,
                        start_time: 99,
                    },
                    map: "mpatha".into(),
                },
            },
            RecordBody::Recorder(RecorderEvent::Dropped { count: 904 }),
        ];
        for body in bodies {
            let record = Record {
                seq: 7,
                t_ms: 1234,
                wall: "2026-12-09T00:00:00.000Z".into(),
                body: body.clone(),
            };
            let line = serde_json::to_string(&record).unwrap();
            let parsed: Record = serde_json::from_str(&line).unwrap();
            assert_eq!(parsed, record, "round trip failed for {body:?}");
        }
    }

    #[test]
    fn record_body_variant_maps_to_flat_kind() {
        // The kind label is flat next to seq/t_ms/wall, not nested.
        let record = Record {
            seq: 0,
            t_ms: 0,
            wall: "2026-12-09T00:00:00.000Z".into(),
            body: RecordBody::Header(header()),
        };
        let value: Value = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(value["kind"], json!("header"));
        // The payload is inlined: format and options are top-level fields.
        assert_eq!(value["format"], json!(1));
        assert_eq!(value["options"]["poll_interval_ms"], json!(5000));
        assert_eq!(value["sysrq_chars"], json!("s,b"));

        let record = Record {
            seq: 2,
            t_ms: 5_000,
            wall: "2026-12-09T00:00:05.000Z".into(),
            body: RecordBody::Observation(Observation::PidDir(BTreeMap::from([(101, 4711)]))),
        };
        let value: Value = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
        assert_eq!(value["kind"], json!("observation"));
        assert_eq!(value["PidDir"], json!({"101": 4711}));
    }

    #[test]
    fn header_record_parses_from_the_documented_wire_shape() {
        // Pins the wire shape of the header record: flat kind, inlined
        // header fields.
        let json = json!({
            "seq": 0,
            "t_ms": 0,
            "wall": "2026-12-09T00:00:00.000Z",
            "kind": "header",
            "format": 1,
            "daemon_version": "0.4.0",
            "host": "pve-test",
            "options": {
                "poll_interval_ms": 5000,
                "max_failures": 3,
                "kill_margin_ms": 15000,
                "kill_timeout_ms": 120000,
            },
            "sysrq_chars": "s,b",
            "test_mode": true,
            "start_wall": "2026-12-09T00:00:00.000Z",
        });
        let record: Record = serde_json::from_value(json).unwrap();
        assert_eq!(record.seq, 0);
        assert_eq!(record.body, RecordBody::Header(header()));
    }

    #[test]
    fn wall_rfc3339_formats_epoch_values() {
        assert_eq!(wall_rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(wall_rfc3339(1_577_836_800, 0), "2020-01-01T00:00:00.000Z");
        assert_eq!(wall_rfc3339(1_709_210_096, 789), "2024-02-29T12:34:56.789Z");
        // A leap day and a year boundary.
        assert_eq!(wall_rfc3339(1_893_456_000, 0), "2030-01-01T00:00:00.000Z");
    }
}
