//! The per-map trigger state machine of the decision core.
//!
//! Every monitored map lives in a [`MapPhase`]; the driver feeds each
//! successful `show maps json` reply (or the absence of the map) to
//! [`next_phase`], which advances the map's phase and reports what happened
//! as a [`TriggerEvent`]. The map's phases are the single source of "is this
//! map dead for long enough to act".
//!
//! # Invariants
//!
//! - Pure: [`next_phase`] is a deterministic function of its arguments; no
//!   I/O, no clock, no global state. Time enters only through `now_ms`.
//! - A poll never fences early: the kill fires only once the debounce
//!   (`max_failures` dead polls) passed **and** the `queueing` state stopped
//!   queueing I/O for at least `kill_margin` (`off` observed, or `-` without
//!   the `queue_if_no_path` feature), or — when the runtime `queueing` state
//!   is unknown — once the config-derived deadline
//!   `since + max(max_failures * poll_interval, no_path_retry *
//!   polling_interval + kill_margin)` passed.
//! - Missing or unparseable `queueing` never fences on its own: a numeric or
//!   `fail`/`0` `no_path_retry` drives the deadline-based kill, `queue`
//!   escalates to the SysRq reset, and no usable config escalates without
//!   any queue time.
//! - Maps that are absent from a successful reply count as dead polls
//!   (vanished maps keep their time and poll count). Paths fail through
//!   `fast_io_fail_tmo` (FC), NOP-Out plus `recovery_tmo` (iSCSI) or the
//!   path checker, not through `dev_loss_tmo`; `dev_loss_tmo` only removes
//!   the path devices of an rport that stays gone, and queueing starts at
//!   the last path failure, so a map can lose its path devices before the
//!   queueing ends. A map without paths, or one that is absent, is
//!   therefore still down.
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

use super::map::{assess, queue_releases_io, queues_forever, MultipathMap};
use super::types::{CoreOptions, EscalationReason, MapConfig, Retry};

/// The health phase of one monitored map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapPhase {
    /// At least one usable path is reported.
    Healthy,
    /// All paths are dead (or the map vanished). The phase remembers the
    /// time of the first dead poll, the polls counted so far and the time
    /// the queueing first stopped queueing I/O.
    Failing {
        /// `now_ms` of the first dead poll.
        since_ms: u64,
        /// Consecutive dead polls, including vanished ones.
        dead_polls: u64,
        /// `now_ms` of the first poll where `queueing` stopped queueing I/O.
        off_since_ms: Option<u64>,
        /// Whether the trigger already fired for this death episode. A
        /// dead map whose kill found no protected VM must not warn again
        /// every poll; the episode re-arms only through `Recovered`.
        kill_fired: bool,
    },
    /// The driver was asked to kill the map's protected VMs; once the
    /// deadline passes with a VM not gone, the fencing escalates.
    Killing {
        /// `now_ms` plus `kill_timeout_ms` at the trigger.
        deadline_ms: u64,
    },
    /// Every killed VM is gone; the map stays dead until multipathd reports
    /// an active path again.
    Fenced,
    /// The map escalated to the SysRq reset instead of being fenced.
    Escalated,
}

/// What a [`next_phase`] transition means for the driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TriggerEvent {
    /// Nothing happened that the driver has to act on.
    None,
    /// The map has an active path again: the issues are cleared and the
    /// state machine is re-armed.
    Recovered,
    /// The map was dead for at least `max_failures` polls and the queueing
    /// stopped: the protected VMs may be killed now.
    Kill,
    /// The map needs the SysRq reset instead of a kill.
    Escalate(EscalationReason),
}

/// A trigger event that fired while the map's group had no known protected
/// VM: no successful discovery was known at the time, so neither the kill
/// nor the escalation could be carried out.
///
/// The core records the event and resolves it once a successful discovery
/// reveals the first protected VM of the map's group (the kill fires, or the
/// recorded escalation is emitted), or the map recovers or is forgotten by
/// the state machine and the event is dropped. A map episode fires its
/// trigger event once ([`MapPhase::Failing`]'s `kill_fired` flag), so the
/// re-arm path is the only way the event fires again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PendingFire {
    /// The kill trigger fired while no protected VM was known.
    Kill,
    /// The escalation trigger fired while no protected VM was known.
    Escalate(EscalationReason),
}

/// Advances one map by the observation of one poll.
///
/// `map` is the map as it appeared in a successful `show maps json` reply,
/// or `None` when the map is absent from the reply (vanished maps count as
/// dead). `config` is the merged multipathd config of the map, used only
/// while no usable runtime `queueing` state was observed. Returns the new
/// phase and the event of the transition.
pub(crate) fn next_phase(
    phase: &MapPhase,
    now_ms: u64,
    map: Option<&MultipathMap>,
    config: Option<&MapConfig>,
    opts: &CoreOptions,
) -> (MapPhase, TriggerEvent) {
    let dead = !map.is_some_and(|m| !assess(m).dead);
    match phase {
        MapPhase::Healthy => {
            let phase = if dead {
                MapPhase::Failing {
                    since_ms: now_ms,
                    dead_polls: 1,
                    off_since_ms: off_start(map, now_ms),
                    kill_fired: false,
                }
            } else {
                MapPhase::Healthy
            };
            (phase, TriggerEvent::None)
        }
        MapPhase::Failing {
            since_ms,
            dead_polls,
            off_since_ms,
            kill_fired,
        } => {
            if !dead {
                return (MapPhase::Healthy, TriggerEvent::Recovered);
            }
            let dead_polls = dead_polls + 1;
            let off_since_ms = match off_since_ms {
                Some(at) => Some(*at),
                None => off_start(map, now_ms),
            };
            // The event fires only for the first qualifying poll of the
            // episode: the core moves the map on (Killing/Escalated), and
            // the empty-kill case must not warn again every poll.
            let event = if *kill_fired {
                TriggerEvent::None
            } else {
                trigger_event(
                    *since_ms,
                    dead_polls,
                    off_since_ms,
                    now_ms,
                    map,
                    config,
                    opts,
                )
            };
            let kill_fired = *kill_fired || !matches!(event, TriggerEvent::None);
            (
                MapPhase::Failing {
                    since_ms: *since_ms,
                    dead_polls,
                    off_since_ms,
                    kill_fired,
                },
                event,
            )
        }
        // The Killing, Fenced and Escalated phases change on their own
        // signals (liveness feedback and re-arming by an active path); a
        // plain poll never produces an event there.
        MapPhase::Killing { .. } => (phase.clone(), TriggerEvent::None),
        MapPhase::Fenced | MapPhase::Escalated => {
            if dead {
                (phase.clone(), TriggerEvent::None)
            } else {
                (MapPhase::Healthy, TriggerEvent::Recovered)
            }
        }
    }
}

/// The time of the poll at which the observed map first released its I/O:
/// `queueing` is `"off"`, or `"-"` without the `queue_if_no_path` feature.
/// A map that is absent from the reply, or still queueing, has no observed
/// release and returns `None`.
fn off_start(map: Option<&MultipathMap>, now_ms: u64) -> Option<u64> {
    if map.is_some_and(|m| queue_releases_io(m) == Some(true)) {
        Some(now_ms)
    } else {
        None
    }
}

/// The trigger event of a poll in which a dead map stayed dead.
fn trigger_event(
    since_ms: u64,
    dead_polls: u64,
    off_since_ms: Option<u64>,
    now_ms: u64,
    map: Option<&MultipathMap>,
    config: Option<&MapConfig>,
    opts: &CoreOptions,
) -> TriggerEvent {
    if dead_polls < opts.max_failures {
        return TriggerEvent::None;
    }
    // Unsupported infinite queueing: a kill could never succeed, so the
    // fencing action is the SysRq reset.
    if map.is_some_and(queues_forever) {
        return TriggerEvent::Escalate(EscalationReason::QueuesForever {
            map: map_name(map, config),
        });
    }
    match off_since_ms {
        Some(at) if now_ms >= at.saturating_add(opts.kill_margin_ms) => TriggerEvent::Kill,
        Some(_) => TriggerEvent::None,
        None => match map.and_then(queue_releases_io) {
            // The runtime `queueing` state is known and still queues; wait
            // for the map to stop queueing.
            Some(false) => TriggerEvent::None,
            // The field is missing or unparseable: fall back to the multipathd
            // config of the map.
            _ => config_deadline(since_ms, now_ms, map, config, opts),
        },
    }
}

/// The event of a dead map whose runtime `queueing` state was never usable:
/// a numeric or `fail`/`0` config counts down until the kill, `queue`
/// escalates to the SysRq reset, and a missing or unreadable config
/// escalates without any queue time.
fn config_deadline(
    since_ms: u64,
    now_ms: u64,
    map: Option<&MultipathMap>,
    config: Option<&MapConfig>,
    opts: &CoreOptions,
) -> TriggerEvent {
    match config.map_or(Retry::Unknown, |config| config.retry_countdown()) {
        Retry::CountdownMs(countdown) => {
            // The config counts `no_path_retry * polling_interval` seconds,
            // but never longer than the map being dead for `max_failures`
            // polls plus the kill margin.
            let hold = opts
                .max_failures
                .saturating_mul(opts.poll_interval_ms)
                .max(countdown.saturating_add(opts.kill_margin_ms));
            if now_ms >= since_ms.saturating_add(hold) {
                TriggerEvent::Kill
            } else {
                TriggerEvent::None
            }
        }
        Retry::Forever => TriggerEvent::Escalate(EscalationReason::QueuesForever {
            map: map_name(map, config),
        }),
        Retry::Unknown => TriggerEvent::Escalate(EscalationReason::NoQueueTime {
            map: map_name(map, config),
        }),
    }
}

/// The name of the map that escalated: the observed map's name, or the name
/// of its config when the map vanished from the reply.
fn map_name(map: Option<&MultipathMap>, config: Option<&MapConfig>) -> String {
    map.map_or_else(
        || config.map_or_else(String::new, |config| config.name.clone()),
        |map| map.name.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::map::{MpathPath, PathGroup};
    use crate::fencing::Transport;

    /// The options of the trigger tests: one poll per 5 s, a kill after 6
    /// dead polls and a 5 s margin past the queueing release.
    fn opts() -> CoreOptions {
        CoreOptions {
            poll_interval_ms: 5_000,
            max_failures: 6,
            kill_margin_ms: 5_000,
            kill_timeout_ms: 30_000,
        }
    }

    /// A map with one path group; `active` selects an active path (alive) or
    /// a failed path (dead). `queueing`/`features` are set as the capture
    /// would report them.
    fn map(
        name: &str,
        queueing: Option<&str>,
        features: Option<&str>,
        active: bool,
    ) -> MultipathMap {
        MultipathMap {
            name: name.to_string(),
            uuid: format!("3600000000000000000{name}"),
            path_groups: Some(vec![PathGroup {
                dm_st: Some("active".to_string()),
                paths: Some(vec![MpathPath {
                    dm_st: Some(if active { "active" } else { "failed" }.to_string()),
                }]),
            }]),
            vend: None,
            prod: None,
            queueing: queueing.map(str::to_string),
            features: features.map(str::to_string),
            sysfs: None,
        }
    }

    fn map_config(
        name: &str,
        no_path_retry: Option<&str>,
        polling_interval_s: Option<u64>,
    ) -> MapConfig {
        MapConfig {
            name: name.to_string(),
            no_path_retry: no_path_retry.map(str::to_string),
            polling_interval_s,
            dev_loss_tmo: None,
            fast_io_fail_tmo: None,
            queue_without_daemon: None,
            transport: Transport::Other,
            path_timeouts: Vec::new(),
        }
    }

    /// Drives `initial` through the polls (time and observed map, `None` when
    /// the map is absent from the reply) and returns the time and event of
    /// the first event other than `None`, or `None` when all polls produced
    /// `None`.
    fn first_event(
        initial: &MapPhase,
        config: Option<&MapConfig>,
        opts: &CoreOptions,
        polls: &[(u64, Option<MultipathMap>)],
    ) -> Option<(u64, TriggerEvent)> {
        let mut phase = initial.clone();
        for (now_ms, map) in polls {
            let (next, event) = next_phase(&phase, *now_ms, map.as_ref(), config, opts);
            if !matches!(event, TriggerEvent::None) {
                return Some((*now_ms, event));
            }
            phase = next;
        }
        None
    }

    #[test]
    fn recovery_before_off_takes_no_action() {
        // Dead with a queueing countdown for three polls, then healthy: the
        // trigger recovers without ever firing a kill.
        let event = first_event(
            &MapPhase::Healthy,
            None,
            &opts(),
            &[
                (36_400, Some(map("mpatha", Some("61 sec"), None, false))),
                (41_400, Some(map("mpatha", Some("61 sec"), None, false))),
                (46_400, Some(map("mpatha", Some("56 sec"), None, false))),
                (51_400, Some(map("mpatha", None, None, true))),
            ],
        );
        assert_eq!(event, Some((51_400, TriggerEvent::Recovered)));
    }

    #[test]
    fn kill_at_off_plus_margin() {
        // Polls every 5 s from 36_400: dead with a "61 sec" countdown until
        // "off" arrives at 96_400; the kill fires at the first poll that is
        // at least kill_margin past that, namely 101_400.
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..14)
            .map(|poll| {
                let now_ms = 36_400 + poll * 5_000;
                let queueing = if now_ms >= 96_400 { "off" } else { "61 sec" };
                (now_ms, Some(map("mpatha", Some(queueing), None, false)))
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, None, &opts(), &polls);
        assert_eq!(event, Some((101_400, TriggerEvent::Kill)));
    }

    #[test]
    fn fail_kills_after_debounce() {
        // "off" from the first dead poll: the kill fires only once the
        // debounce (6 dead polls) passed.
        let event = first_event(
            &MapPhase::Healthy,
            None,
            &opts(),
            &[
                (36_400, Some(map("mpatha", Some("off"), None, false))),
                (41_400, Some(map("mpatha", Some("off"), None, false))),
                (46_400, Some(map("mpatha", Some("off"), None, false))),
                (51_400, Some(map("mpatha", Some("off"), None, false))),
                (56_400, Some(map("mpatha", Some("off"), None, false))),
                (61_400, Some(map("mpatha", Some("off"), None, false))),
            ],
        );
        assert_eq!(event, Some((61_400, TriggerEvent::Kill)));
    }

    #[test]
    fn unset_features_0_kills() {
        // Queueing "-" with features "0" releases I/O (the unset-all-paths
        // capture): the kill fires once the debounce passed.
        let event = first_event(
            &MapPhase::Healthy,
            None,
            &opts(),
            &[
                (36_400, Some(map("mpatha", Some("-"), Some("0"), false))),
                (41_400, Some(map("mpatha", Some("-"), Some("0"), false))),
                (46_400, Some(map("mpatha", Some("-"), Some("0"), false))),
                (51_400, Some(map("mpatha", Some("-"), Some("0"), false))),
                (56_400, Some(map("mpatha", Some("-"), Some("0"), false))),
                (61_400, Some(map("mpatha", Some("-"), Some("0"), false))),
            ],
        );
        assert_eq!(event, Some((61_400, TriggerEvent::Kill)));
    }

    #[test]
    fn on_escalates_after_debounce() {
        // Queueing "on" (no_path_retry queue): the SysRq reset fires once
        // the debounce passed.
        let event = first_event(
            &MapPhase::Healthy,
            None,
            &opts(),
            &[
                (36_400, Some(map("mpatha", Some("on"), None, false))),
                (41_400, Some(map("mpatha", Some("on"), None, false))),
                (46_400, Some(map("mpatha", Some("on"), None, false))),
                (51_400, Some(map("mpatha", Some("on"), None, false))),
                (56_400, Some(map("mpatha", Some("on"), None, false))),
                (61_400, Some(map("mpatha", Some("on"), None, false))),
            ],
        );
        assert_eq!(
            event,
            Some((
                61_400,
                TriggerEvent::Escalate(EscalationReason::QueuesForever {
                    map: "mpatha".to_string(),
                })
            ))
        );
    }

    #[test]
    fn missing_queueing_uses_config_deadline() {
        // No usable runtime queueing state and a numeric config
        // (no_path_retry 12, polling_interval 5): the kill fires at
        // since + 65_000 ms (12 * 5 s + 5 s margin).
        let config = map_config("mpatha", Some("12"), Some(5));
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..14)
            .map(|poll| {
                (
                    36_400 + poll * 5_000,
                    Some(map("mpatha", None, None, false)),
                )
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, Some(&config), &opts(), &polls);
        assert_eq!(event, Some((101_400, TriggerEvent::Kill)));
    }

    #[test]
    fn unset_polling_interval_counts_multipathds_default_of_five_seconds() {
        // Without a polling_interval in the config multipathd uses 5 s, not
        // the daemon's poll interval: a poll interval of 1 s must not shrink
        // the countdown of 12 * 5 s + 5 s margin.
        let config = map_config("mpatha", Some("12"), None);
        let fast_polling = CoreOptions {
            poll_interval_ms: 1_000,
            ..opts()
        };
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..80)
            .map(|poll| {
                (
                    36_400 + poll * 1_000,
                    Some(map("mpatha", None, None, false)),
                )
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, Some(&config), &fast_polling, &polls);
        assert_eq!(event, Some((101_400, TriggerEvent::Kill)));
    }

    #[test]
    fn missing_queueing_config_queue_escalates() {
        // No usable runtime state, config no_path_retry "queue": infinite
        // queueing, the SysRq reset fires after the debounce.
        let config = map_config("mpatha", Some("queue"), None);
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..6)
            .map(|poll| {
                (
                    36_400 + poll * 5_000,
                    Some(map("mpatha", None, None, false)),
                )
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, Some(&config), &opts(), &polls);
        assert_eq!(
            event,
            Some((
                61_400,
                TriggerEvent::Escalate(EscalationReason::QueuesForever {
                    map: "mpatha".to_string(),
                })
            ))
        );
    }

    #[test]
    fn missing_queueing_no_config_escalates_no_queue_time() {
        // Neither a runtime queueing state nor a config is known: no usable
        // queue time, the SysRq reset fires after the debounce.
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..6)
            .map(|poll| {
                (
                    36_400 + poll * 5_000,
                    Some(map("mpatha", None, None, false)),
                )
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, None, &opts(), &polls);
        assert_eq!(
            event,
            Some((
                61_400,
                TriggerEvent::Escalate(EscalationReason::NoQueueTime {
                    map: "mpatha".to_string(),
                })
            ))
        );
    }

    #[test]
    fn rearm_needs_active_path() {
        // A fenced map stays fenced while it has no path; an active path
        // re-arms it to Healthy.
        let dead = map("mpatha", Some("off"), None, false);
        let alive = map("mpatha", None, None, true);
        let (phase, event) = next_phase(&MapPhase::Fenced, 36_400, Some(&dead), None, &opts());
        assert_eq!(phase, MapPhase::Fenced);
        assert_eq!(event, TriggerEvent::None);
        let (phase, event) = next_phase(&MapPhase::Fenced, 41_400, Some(&alive), None, &opts());
        assert_eq!(phase, MapPhase::Healthy);
        assert_eq!(event, TriggerEvent::Recovered);
    }

    #[test]
    fn unset_with_queue_if_no_path_escalates_after_debounce() {
        // Queueing "-" with the queue_if_no_path feature queues forever:
        // the SysRq reset fires after the debounce.
        let polls: Vec<(u64, Option<MultipathMap>)> = (0..6)
            .map(|poll| {
                (
                    36_400 + poll * 5_000,
                    Some(map("mpatha", Some("-"), Some("1 queue_if_no_path"), false)),
                )
            })
            .collect();
        let event = first_event(&MapPhase::Healthy, None, &opts(), &polls);
        assert_eq!(
            event,
            Some((
                61_400,
                TriggerEvent::Escalate(EscalationReason::QueuesForever {
                    map: "mpatha".to_string(),
                })
            ))
        );
    }
}
