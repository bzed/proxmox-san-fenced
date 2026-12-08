//! The pure fencing decision core.
//!
//! [`FencingCore::step`] turns one [`Observation`] into the list of
//! [`Action`]s the driver has to carry out, combining the per-map trigger
//! ([`next_phase`](super::trigger::next_phase)) with the last known
//! occurrences. The core owns no I/O, clock or global state: recordings feed
//! it and it answers with the same actions every time (see
//! `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! # Invariants
//!
//! - Pure and deterministic: the same option set and observation sequence
//!   always produce the same actions; time enters only through `now_ms`.
//! - The core never touches the global status tracker or signals processes:
//!   every effect surfaces as an [`Action`].
//! - Failure of an observation never fences on its own: a failed `Maps`
//!   reply stops the map evaluation for that poll and a failed discovery
//!   keeps the last successful discovery.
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

use std::collections::{BTreeMap, BTreeSet};

use libpve_san::Discovery;

use super::map::MultipathMap;
use super::trigger::{next_phase, MapPhase, TriggerEvent};
use super::types::{Action, CoreOptions, IssueLevel, MapConfig, Observation};

/// The pure decision core of the SAN fencer.
///
/// Keeps the phase of every monitored map, the last multipathd config and
/// the last successful discovery, and maps the trigger events of the polls
/// to the actions the driver performs.
pub struct FencingCore {
    /// The effective options of the core.
    opts: CoreOptions,
    /// The phase of every monitored map, keyed by map name.
    map_phases: BTreeMap<String, MapPhase>,
    /// The last merged multipathd config, keyed by map name.
    map_configs: BTreeMap<String, MapConfig>,
    /// The last successful discovery, used for the kill set.
    last_discovery: Option<Discovery>,
}

impl FencingCore {
    /// Creates a core with the given options; all maps start healthy.
    pub fn new(opts: CoreOptions) -> Self {
        Self {
            opts,
            map_phases: BTreeMap::new(),
            map_configs: BTreeMap::new(),
            last_discovery: None,
        }
    }

    /// Feeds one observation to the core and returns the actions for it.
    pub fn step(&mut self, now_ms: u64, observation: &Observation) -> Vec<Action> {
        match observation {
            Observation::Maps(Ok(maps)) => self.step_maps(now_ms, maps),
            // The maps stay as they are while multipathd does not answer;
            // the driver keeps requesting the liveness checks.
            Observation::Maps(Err(_)) => Vec::new(),
            Observation::Config(configs) => {
                self.map_configs = configs.clone();
                Vec::new()
            }
            Observation::Discovery(Ok(discovery)) => {
                self.last_discovery = Some(discovery.clone());
                Vec::new()
            }
            // A failed discovery or a missing PID listing changes nothing:
            // the last successful discovery keeps driving the kill set.
            Observation::Discovery(Err(_)) => Vec::new(),
            Observation::PidDir(_) => Vec::new(),
            Observation::KillResult { .. } => Vec::new(),
            Observation::Liveness { .. } => Vec::new(),
            Observation::DiscoveryDone => Vec::new(),
        }
    }

    /// Advances every monitored map by one successful `Maps` reply and
    /// collects the actions of the triggered maps.
    fn step_maps(&mut self, now_ms: u64, maps: &[MultipathMap]) -> Vec<Action> {
        let mut actions = Vec::new();
        let names: BTreeSet<String> = self
            .map_phases
            .keys()
            .map(Clone::clone)
            .chain(maps.iter().map(|map| map.name.clone()))
            .collect();
        for name in names {
            let observed = maps.iter().find(|map| map.name == name);
            let phase = self
                .map_phases
                .get(&name)
                .cloned()
                .unwrap_or(MapPhase::Healthy);
            let (next, event) = next_phase(
                &phase,
                now_ms,
                observed,
                self.map_configs.get(&name),
                &self.opts,
            );
            match event {
                TriggerEvent::None => {}
                TriggerEvent::Recovered => {
                    // Re-arming; a possibly stale issue is cleared with the
                    // next status write (Task 6+.
                    actions.push(Action::Log {
                        level: IssueLevel::Info,
                        message: format!("map {name} recovered"),
                    });
                }
                // The kill set, its liveness checks and the escalation are
                // wired in the driver-facing steps (Tasks 6 and 7); the core
                // only stops the re-triggering by moving the map on.
                TriggerEvent::Kill => {
                    // TODO(Task 6): issue the kill of the map's protected VMs.
                }
                TriggerEvent::Escalate(_) => {
                    // TODO(Task 7): the SysRq escalation, once per core
                    // lifetime.
                }
            }
            // The event endpoints move the map past the re-triggering polls;
            // the phase of an uneventful poll stays the same.
            let next = match event {
                TriggerEvent::Kill => MapPhase::Killing {
                    deadline_ms: now_ms.saturating_add(self.opts.kill_timeout_ms),
                },
                TriggerEvent::Escalate(_) => MapPhase::Escalated,
                _ => next,
            };
            self.map_phases.insert(name, next);
        }
        actions
    }
}
