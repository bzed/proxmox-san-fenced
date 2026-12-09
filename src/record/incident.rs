//! The recorder's incident rule: a pure state machine over the recorded
//! stream that says when an incident starts and when it ends.
//!
//! The writer thread feeds every record through [`IncidentTracker::note`]
//! and acts on the returned [`Change`] (moving the rolling history into an
//! incident directory, switching back to the rolling directory); this module
//! does no I/O.
//!
//! The rule:
//!
//! - An incident starts on a `show maps json` reply that shows a map without
//!   a usable path (or multipathd not answering), on a CRITICAL map or
//!   `multipathd` issue, or on an escalation.
//! - It ends once every map is healthy again, every tracked issue is clear
//!   and the quiet window has passed since the last clear (or since the
//!   escalation, for a test-mode escalation without a dead map or issue).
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

use crate::fencing::{Action, IssueLevel};

use super::format::{Record, RecordBody};

/// What one record changed about the incident state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    /// Nothing: no incident started or ended.
    None,
    /// An incident started with this record.
    Start,
    /// The running incident ended with this record.
    End,
    /// An incident started and ended with this record (only possible with a
    /// zero quiet window).
    StartAndEnd,
}

/// The incident state: whether an incident runs and what keeps it running.
#[derive(Debug, Default)]
pub(super) struct IncidentTracker {
    /// The incident issue keys currently set.
    issues: BTreeSet<String>,
    /// True while an incident is running.
    in_incident: bool,
    /// True while the last `show maps json` reply showed a map without a
    /// usable path, or multipathd did not answer.
    maps_unhealthy: bool,
    /// The `t_ms` of the last clear (an issue cleared, the maps healthy
    /// again, an escalation), the start of the quiet window.
    last_clear_ms: Option<u64>,
}

impl IncidentTracker {
    /// Updates the incident state from one record; `quiet_ms` is the quiet
    /// window that has to pass before an incident ends.
    pub(super) fn note(&mut self, record: &Record, quiet_ms: u64) -> Change {
        let started = match &record.body {
            RecordBody::Maps { raw } => self.note_maps(raw, record.t_ms),
            RecordBody::Action { action, .. } => self.note_action(action, record.t_ms),
            RecordBody::Header(_)
            | RecordBody::Config { .. }
            | RecordBody::Observation(_)
            | RecordBody::Recorder(_) => false,
        };
        let ended = self.check_end(record.t_ms, quiet_ms);
        match (started, ended) {
            (false, false) => Change::None,
            (true, false) => Change::Start,
            (false, true) => Change::End,
            (true, true) => Change::StartAndEnd,
        }
    }

    /// The maps rule: any map leaving Healthy (or multipathd not answering)
    /// starts an incident; the core sets its CRITICAL map issue only once the
    /// VMs are killed. Returns whether an incident started.
    fn note_maps(&mut self, raw: &Result<String, String>, t_ms: u64) -> bool {
        let unhealthy = match raw {
            Ok(text) => match crate::fencing::parse_multipathd_response(text) {
                Some(maps) => maps.iter().any(|map| crate::fencing::assess(map).dead),
                None => true,
            },
            Err(_) => true,
        };
        let started = unhealthy && self.start();
        if self.maps_unhealthy && !unhealthy && self.in_incident {
            self.last_clear_ms = Some(t_ms);
        }
        self.maps_unhealthy = unhealthy;
        started
    }

    /// The issue and escalation rule. Returns whether an incident started.
    fn note_action(&mut self, action: &Action, t_ms: u64) -> bool {
        match action {
            Action::SetIssue { key, level, .. } => {
                if *level != IssueLevel::Critical || !is_incident_key(key) {
                    return false;
                }
                self.issues.insert(key.clone());
                self.start()
            }
            Action::ClearIssue { key } => {
                if self.in_incident {
                    self.issues.remove(key);
                    self.last_clear_ms = Some(t_ms);
                }
                false
            }
            Action::Escalate(_) => {
                // The SysRq reset follows: the history must survive the
                // reboot as an incident. Without a dead map or an issue (test
                // mode) it ends after the quiet window.
                let started = self.start();
                if started {
                    self.last_clear_ms = Some(t_ms);
                }
                started
            }
            Action::Kill { .. }
            | Action::CheckLiveness { .. }
            | Action::RunDiscovery
            | Action::Log { .. } => false,
        }
    }

    /// Marks an incident as running; returns whether it was not running yet.
    fn start(&mut self) -> bool {
        !std::mem::replace(&mut self.in_incident, true)
    }

    /// Ends the incident once every map is healthy, every tracked issue is
    /// clear and the quiet window has passed. Returns whether it ended.
    fn check_end(&mut self, t_ms: u64, quiet_ms: u64) -> bool {
        if !self.in_incident || !self.issues.is_empty() || self.maps_unhealthy {
            return false;
        }
        let Some(last_clear_ms) = self.last_clear_ms else {
            return false;
        };
        if t_ms.saturating_sub(last_clear_ms) < quiet_ms {
            return false;
        }
        self.in_incident = false;
        self.last_clear_ms = None;
        true
    }
}

/// True when the issue key belongs to the incident rule: a map (`map_*`) or
/// the multipathd daemon itself.
fn is_incident_key(key: &str) -> bool {
    key.starts_with("map_") || key == "multipathd"
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUIET_MS: u64 = 5_000;

    fn record(t_ms: u64, body: RecordBody) -> Record {
        Record {
            seq: 1,
            t_ms,
            wall: "2026-12-09T12:00:00.000Z".into(),
            body,
        }
    }

    fn action(t_ms: u64, action: Action) -> Record {
        record(
            t_ms,
            RecordBody::Action {
                observation_seq: 0,
                action,
            },
        )
    }

    fn set_issue(t_ms: u64, key: &str, level: IssueLevel) -> Record {
        action(
            t_ms,
            Action::SetIssue {
                key: key.into(),
                level,
                message: "test".into(),
            },
        )
    }

    fn clear_issue(t_ms: u64, key: &str) -> Record {
        action(t_ms, Action::ClearIssue { key: key.into() })
    }

    /// A `show maps json` reply with one map whose only path is `path_state`.
    fn maps(t_ms: u64, path_state: &str) -> Record {
        let raw = format!(
            r#"{{"major_version":0,"minor_version":1,"maps":[{{"name":"mpatha","uuid":"mpath-1","path_groups":[{{"dm_st":"active","paths":[{{"dm_st":"{path_state}"}}]}}]}}]}}"#
        );
        record(t_ms, RecordBody::Maps { raw: Ok(raw) })
    }

    #[test]
    fn critical_map_issue_runs_until_cleared_and_quiet() {
        let mut tracker = IncidentTracker::default();
        let changes = [
            tracker.note(&set_issue(0, "map_a", IssueLevel::Critical), QUIET_MS),
            tracker.note(&set_issue(1_000, "map_b", IssueLevel::Critical), QUIET_MS),
            tracker.note(&clear_issue(2_000, "map_a"), QUIET_MS),
            tracker.note(&clear_issue(3_000, "map_b"), QUIET_MS),
            tracker.note(&maps(7_999, "active"), QUIET_MS),
            tracker.note(&maps(8_000, "active"), QUIET_MS),
        ];
        assert_eq!(
            changes,
            [
                Change::Start,
                Change::None,
                Change::None,
                Change::None,
                Change::None,
                Change::End,
            ]
        );
    }

    #[test]
    fn warnings_and_foreign_keys_do_not_start_incidents() {
        let mut tracker = IncidentTracker::default();
        let changes = [
            tracker.note(&set_issue(0, "map_a", IssueLevel::Warning), QUIET_MS),
            tracker.note(&set_issue(0, "recorder", IssueLevel::Critical), QUIET_MS),
            tracker.note(&set_issue(0, "multipathd", IssueLevel::Critical), QUIET_MS),
        ];
        assert_eq!(changes, [Change::None, Change::None, Change::Start]);
    }

    #[test]
    fn unreachable_multipathd_starts_and_healthy_maps_clear() {
        let mut tracker = IncidentTracker::default();
        let down = record(
            0,
            RecordBody::Maps {
                raw: Err("down".into()),
            },
        );
        let changes = [
            tracker.note(&down, QUIET_MS),
            tracker.note(&maps(500, "failed"), QUIET_MS),
            tracker.note(&maps(1_000, "active"), QUIET_MS),
            tracker.note(&maps(6_000, "active"), QUIET_MS),
        ];
        assert_eq!(
            changes,
            [Change::Start, Change::None, Change::None, Change::End]
        );
    }

    #[test]
    fn escalation_alone_starts_and_ends_after_quiet() {
        let mut tracker = IncidentTracker::default();
        let escalate = action(
            0,
            Action::Escalate(crate::fencing::EscalationReason::QueuesForever { map: "a".into() }),
        );
        assert_eq!(tracker.note(&escalate, 0), Change::StartAndEnd);
    }
}
