//! The config policy of the decision core.
//!
//! Evaluates the merged multipathd config of one map against its last
//! runtime `queueing` state and the transport timeouts, and answers the
//! status issues the spec's "Config policy" section schedules. The issues are
//! advisory: the fencing action itself comes from the trigger
//! ([`super::trigger`]), and a config value never stops the daemon.
//!
//! # Invariants
//!
//! - Pure: the issues are a function of the config and the runtime state,
//!   never of a clock or global state.
//! - The runtime state always decides: a config value that is not active yet
//!   (not reloaded) is reported as "configured but not active", and the
//!   config is only the fallback when no runtime state was observed. The
//!   same holds for the transport timeouts: the sysfs values in
//!   `MapConfig::path_timeouts` win over the values computed from the config
//!   ([`super::timeouts`]).
//! - One issue per map, keyed `config_<name>` in the status file, at the
//!   highest level of its findings; the driver clears it when this function
//!   stops reporting it.
//!
//! # Transport rules
//!
//! multipathd raises a low `dev_loss_tmo` itself, so a finite configured
//! `dev_loss_tmo` is not judged. What matters is that paths fail at all
//! while a link is down, and that dead path devices are removed eventually:
//!
//! - FC: `fast_io_fail_tmo` off (at runtime, or effectively when no runtime
//!   data exists) is CRITICAL, paths then only fail after `dev_loss_tmo`.
//! - FC: an infinite `dev_loss_tmo` is a WARNING: the dead path devices are
//!   never removed and stay behind for LVM scans. Not reported when
//!   `no_path_retry queue` makes multipathd set it (the queueing is the
//!   finding then).
//! - iSCSI: `recovery_tmo` off is CRITICAL, above 30 s and a disabled
//!   NOP-Out (`ping_tmo`/`recv_tmo` 0) are WARNINGs.
//! - Other transports: a non-numeric or missing `fast_io_fail_tmo`, or one
//!   not below the effective `dev_loss_tmo`, is a WARNING.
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

use super::map::{queues_forever, MultipathMap};
use super::timeouts::{effective_fc_timeouts, DevLoss, FastIoFail, OffReason};
use super::types::{IssueLevel, MapConfig, PathTimeouts, Transport};

/// The sysfs spelling of an infinite `dev_loss_tmo` (`UINT_MAX`).
const SYSFS_DEV_LOSS_INFINITY: &str = "4294967295";

/// The longest iSCSI `recovery_tmo` that still counts as timely, in seconds.
const RECOVERY_TMO_LIMIT_S: u64 = 30;

/// The config policy issue of one map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PolicyIssue {
    /// The level of the issue.
    pub(crate) level: IssueLevel,
    /// The message listing the findings of the map.
    pub(crate) message: String,
}

/// The findings of one map and the highest level among them.
struct Findings {
    level: IssueLevel,
    messages: Vec<String>,
}

impl Findings {
    fn warning(&mut self, message: String) {
        self.messages.push(message);
    }

    fn critical(&mut self, message: String) {
        self.level = IssueLevel::Critical;
        self.messages.push(message);
    }
}

/// Endpoint names (rports or sessions), comma-joined for a message.
fn names(names: &[&str]) -> String {
    names.join(", ")
}

/// Evaluates the config policy of one map.
///
/// `runtime` is the map as the last successful `show maps json` reply
/// reported it (`None` when no reply was observed yet). Returns `None` when
/// the map has no findings.
pub(crate) fn map_policy_issue(
    runtime: Option<&MultipathMap>,
    config: &MapConfig,
) -> Option<PolicyIssue> {
    let mut findings = Findings {
        level: IssueLevel::Warning,
        messages: Vec::new(),
    };

    // Runtime forever-queueing ("on", or "-" with queue_if_no_path): the
    // fencing action is the SysRq reset, so the CRITICAL states so.
    if runtime.is_some_and(queues_forever) {
        findings.critical("queues forever, node reset on failure".to_string());
    }

    match config.no_path_retry.as_deref() {
        // Configured to queue forever but the runtime is not queueing: the
        // config was not (re)loaded yet. With no runtime state observed the
        // config is the fallback, so it counts as active.
        Some(value) if value.eq_ignore_ascii_case("queue") => {
            if runtime.is_some_and(|map| !queues_forever(map)) {
                findings.warning("no_path_retry queue configured but not active".to_string());
            }
        }
        // fail/0: no queueing, the VMs see I/O errors before the kill.
        Some(value) if value.eq_ignore_ascii_case("fail") || value == "0" => {
            findings.warning(format!(
                "no_path_retry {value}: VMs get I/O errors before they are killed"
            ));
        }
        _ => {}
    }

    match config.transport {
        Transport::Fc => fc_findings(config, &mut findings),
        Transport::Iscsi => iscsi_findings(config, &mut findings),
        Transport::Other => other_findings(config, &mut findings),
    }

    // queue_without_daemon: queues forever if multipathd dies.
    if config.queue_without_daemon == Some(true) {
        findings.warning("queue_without_daemon on: queues forever if multipathd dies".to_string());
    }

    (!findings.messages.is_empty()).then(|| PolicyIssue {
        level: findings.level,
        message: format!("map {}: {}", config.name, findings.messages.join("; ")),
    })
}

/// FC: `fast_io_fail_tmo` off is CRITICAL, because the paths then only fail
/// when `dev_loss_tmo` expires; an infinite `dev_loss_tmo` is a WARNING,
/// because the dead path devices are then never removed. The runtime rport
/// values win; without any, the effective values computed from the config
/// decide.
fn fc_findings(config: &MapConfig, findings: &mut Findings) {
    let rports: Vec<(&str, Option<&str>, Option<&str>)> = config
        .path_timeouts
        .iter()
        .filter_map(|timeouts| match timeouts {
            PathTimeouts::FcRport {
                rport,
                dev_loss_tmo,
                fast_io_fail_tmo,
                ..
            } => Some((
                rport.as_str(),
                dev_loss_tmo.as_deref(),
                fast_io_fail_tmo.as_deref(),
            )),
            PathTimeouts::IscsiSession { .. } => None,
        })
        .collect();
    let effective = effective_fc_timeouts(config);
    let not_below = match effective.fast_io_fail {
        FastIoFail::Off(OffReason::NotBelowDevLoss { fast, dev_loss }) => format!(
            " (fast_io_fail_tmo {fast}s is not below the effective dev_loss_tmo {dev_loss}s, multipathd switches it off)"
        ),
        FastIoFail::Off(OffReason::Configured) | FastIoFail::Seconds(_) => String::new(),
    };
    const CONSEQUENCE: &str =
        "paths never fail while the link is down, no fencing until dev_loss_tmo expires";
    const NEVER_REMOVED: &str = "dead path devices are never removed, use a finite dev_loss_tmo";
    let computed_off = matches!(effective.fast_io_fail, FastIoFail::Off(_));
    let computed_infinite = effective.dev_loss == DevLoss::Infinity;
    let queue_configured = config
        .no_path_retry
        .as_deref()
        .is_some_and(|value| value.eq_ignore_ascii_case("queue"));
    if rports.is_empty() {
        if computed_off {
            findings.critical(format!("fast_io_fail_tmo is off: {CONSEQUENCE}{not_below}"));
        }
        if computed_infinite && !queue_configured {
            findings.warning(format!("dev_loss_tmo is infinity: {NEVER_REMOVED}"));
        }
        return;
    }
    // An unreadable attribute falls back to the computed value.
    let off: Vec<&str> = rports
        .iter()
        .filter(|(_, _, fast)| fast.map_or(computed_off, |fast| fast.eq_ignore_ascii_case("off")))
        .map(|(rport, _, _)| *rport)
        .collect();
    if !off.is_empty() {
        findings.critical(format!(
            "fast_io_fail_tmo is off on {}: {CONSEQUENCE}{not_below}",
            names(&off)
        ));
    }
    let infinite: Vec<&str> = rports
        .iter()
        .filter(|(_, dev_loss, _)| {
            dev_loss.map_or(computed_infinite, |value| value == SYSFS_DEV_LOSS_INFINITY)
        })
        .map(|(rport, _, _)| *rport)
        .collect();
    if !infinite.is_empty() && !queue_configured {
        findings.warning(format!(
            "dev_loss_tmo is infinity on {}: {NEVER_REMOVED}",
            names(&infinite)
        ));
    }
}

/// iSCSI: `recovery_tmo` off is CRITICAL, one above 30 s and a disabled
/// NOP-Out are WARNINGs. Without runtime session data nothing is known.
fn iscsi_findings(config: &MapConfig, findings: &mut Findings) {
    /// The runtime timeouts of one session.
    struct Session<'a> {
        name: &'a str,
        recovery_tmo: Option<&'a str>,
        ping_tmo: Option<&'a str>,
        recv_tmo: Option<&'a str>,
    }
    let sessions: Vec<Session> = config
        .path_timeouts
        .iter()
        .filter_map(|timeouts| match timeouts {
            PathTimeouts::IscsiSession {
                session,
                recovery_tmo,
                ping_tmo,
                recv_tmo,
            } => Some(Session {
                name: session.as_str(),
                recovery_tmo: recovery_tmo.as_deref(),
                ping_tmo: ping_tmo.as_deref(),
                recv_tmo: recv_tmo.as_deref(),
            }),
            PathTimeouts::FcRport { .. } => None,
        })
        .collect();
    let off: Vec<&str> = sessions
        .iter()
        .filter(|session| {
            session
                .recovery_tmo
                .is_some_and(|value| value.eq_ignore_ascii_case("off") || value.starts_with('-'))
        })
        .map(|session| session.name)
        .collect();
    if !off.is_empty() {
        findings.critical(format!(
            "recovery_tmo is off on {}: paths never fail while the target is unreachable",
            names(&off)
        ));
    }
    // One finding per distinct late value, in ascending order.
    let mut late: Vec<(u64, Vec<&str>)> = Vec::new();
    for session in &sessions {
        let Some(seconds) = session
            .recovery_tmo
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        if seconds <= RECOVERY_TMO_LIMIT_S {
            continue;
        }
        match late.iter_mut().find(|(value, _)| *value == seconds) {
            Some((_, listed)) => listed.push(session.name),
            None => late.push((seconds, vec![session.name])),
        }
    }
    late.sort_by_key(|(seconds, _)| *seconds);
    for (seconds, listed) in late {
        findings.warning(format!(
            "recovery_tmo {seconds}s on {}: paths fail late",
            names(&listed)
        ));
    }
    let no_nop_out: Vec<&str> = sessions
        .iter()
        .filter(|session| session.ping_tmo == Some("0") || session.recv_tmo == Some("0"))
        .map(|session| session.name)
        .collect();
    if !no_nop_out.is_empty() {
        findings.warning(format!(
            "iSCSI NOP-Out disabled on {}: slow path failure detection",
            names(&no_nop_out)
        ));
    }
}

/// Other transports: no runtime data exists, so the configured
/// `fast_io_fail_tmo` must be a low number below the effective
/// `dev_loss_tmo`.
fn other_findings(config: &MapConfig, findings: &mut Findings) {
    match config.fast_io_fail_tmo.as_deref() {
        None => findings.warning(
            "fast_io_fail_tmo is not configured (expected a low numeric value like 5)".to_string(),
        ),
        Some(value) if value.parse::<u64>().is_err() => findings.warning(format!(
            "fast_io_fail_tmo is set to '{value}' instead of a low numeric value like 5"
        )),
        Some(_) => {
            if let FastIoFail::Off(OffReason::NotBelowDevLoss { fast, dev_loss }) =
                effective_fc_timeouts(config).fast_io_fail
            {
                findings.warning(format!(
                    "fast_io_fail_tmo ({fast}s) is not below the effective dev_loss_tmo ({dev_loss}s)"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A map with the given runtime `queueing` state.
    fn runtime(queueing: Option<&str>) -> Option<MultipathMap> {
        queueing.map(|queueing| MultipathMap {
            name: "mpatha".to_string(),
            uuid: "3600000000000000000mpatha".to_string(),
            path_groups: None,
            vend: None,
            prod: None,
            queueing: Some(queueing.to_string()),
            features: None,
            sysfs: None,
        })
    }

    fn config(no_path_retry: Option<&str>) -> MapConfig {
        MapConfig {
            name: "mpatha".to_string(),
            no_path_retry: no_path_retry.map(str::to_string),
            polling_interval_s: None,
            dev_loss_tmo: None,
            fast_io_fail_tmo: Some("5".to_string()),
            queue_without_daemon: None,
            transport: Transport::Other,
            path_timeouts: Vec::new(),
        }
    }

    #[test]
    fn clean_config_has_no_issue() {
        assert_eq!(map_policy_issue(None, &config(Some("12"))), None);
    }

    #[test]
    fn runtime_on_is_critical() {
        let issue = map_policy_issue(runtime(Some("on")).as_ref(), &config(Some("12")));
        assert_eq!(
            issue,
            Some(PolicyIssue {
                level: IssueLevel::Critical,
                message: "map mpatha: queues forever, node reset on failure".to_string(),
            })
        );
    }

    #[test]
    fn config_queue_not_active_warns() {
        let issue = map_policy_issue(runtime(Some("61 sec")).as_ref(), &config(Some("queue")));
        assert_eq!(
            issue,
            Some(PolicyIssue {
                level: IssueLevel::Warning,
                message: "map mpatha: no_path_retry queue configured but not active".to_string(),
            })
        );
        // With no runtime state observed the config decides, so it is not
        // "not active".
        assert_eq!(map_policy_issue(None, &config(Some("queue"))), None);
    }

    #[test]
    fn fail_and_zero_warn_about_io_errors() {
        for value in ["fail", "0"] {
            let issue = map_policy_issue(None, &config(Some(value)));
            assert_eq!(
                issue,
                Some(PolicyIssue {
                    level: IssueLevel::Warning,
                    message: format!(
                        "map mpatha: no_path_retry {value}: VMs get I/O errors before they are killed"
                    ),
                })
            );
        }
    }

    fn issue(level: IssueLevel, message: &str) -> Option<PolicyIssue> {
        Some(PolicyIssue {
            level,
            message: format!("map mpatha: {message}"),
        })
    }

    fn fc_config(
        dev_loss: Option<&str>,
        fast: Option<&str>,
        retry: Option<&str>,
        rports: &[(&str, &str, &str)],
    ) -> MapConfig {
        let mut config = config(retry);
        config.transport = Transport::Fc;
        config.dev_loss_tmo = dev_loss.map(str::to_string);
        config.fast_io_fail_tmo = fast.map(str::to_string);
        config.path_timeouts = rports
            .iter()
            .map(|(rport, dev_loss, fast)| PathTimeouts::FcRport {
                rport: (*rport).to_string(),
                port_state: Some("Online".to_string()),
                dev_loss_tmo: Some((*dev_loss).to_string()),
                fast_io_fail_tmo: Some((*fast).to_string()),
            })
            .collect();
        config
    }

    fn iscsi_config(sessions: &[(&str, &str, &str, &str)]) -> MapConfig {
        let mut config = config(Some("12"));
        config.transport = Transport::Iscsi;
        config.fast_io_fail_tmo = None;
        config.path_timeouts = sessions
            .iter()
            .map(
                |(session, recovery, ping, recv)| PathTimeouts::IscsiSession {
                    session: (*session).to_string(),
                    recovery_tmo: Some((*recovery).to_string()),
                    ping_tmo: Some((*ping).to_string()),
                    recv_tmo: Some((*recv).to_string()),
                },
            )
            .collect();
        config
    }

    const FC_OFF: &str =
        "paths never fail while the link is down, no fencing until dev_loss_tmo expires";

    #[test]
    fn fc_runtime_fast_io_fail_off_is_critical() {
        // The configured value is fine, the runtime says off: the runtime wins.
        let config = fc_config(
            None,
            Some("5"),
            Some("12"),
            &[
                ("rport-6:0-0", "66", "off"),
                ("rport-7:0-0", "66", "5"),
                ("rport-8:0-0", "66", "off"),
            ],
        );
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Critical,
                &format!("fast_io_fail_tmo is off on rport-6:0-0, rport-8:0-0: {FC_OFF}")
            )
        );
        // The runtime is fine, the configured value says off: no finding.
        let config = fc_config(
            None,
            Some("off"),
            Some("12"),
            &[("rport-6:0-0", "66", "5"), ("rport-7:0-0", "66", "5")],
        );
        assert_eq!(map_policy_issue(None, &config), None);
    }

    #[test]
    fn fc_effective_fast_io_fail_off_without_runtime_data() {
        let config = fc_config(Some("30"), Some("off"), Some("15"), &[]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Critical,
                &format!("fast_io_fail_tmo is off: {FC_OFF}")
            )
        );
        // Not below the effective dev_loss_tmo (81 s): multipathd switches it off.
        let config = fc_config(Some("30"), Some("90"), Some("15"), &[]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Critical,
                &format!(
                    "fast_io_fail_tmo is off: {FC_OFF} (fast_io_fail_tmo 90s is not below the effective dev_loss_tmo 81s, multipathd switches it off)"
                )
            )
        );
    }

    #[test]
    fn fc_infinite_dev_loss_is_a_warning() {
        const NEVER_REMOVED: &str =
            "dead path devices are never removed, use a finite dev_loss_tmo";
        // Configured, no runtime data.
        let config = fc_config(Some("infinity"), Some("5"), Some("15"), &[]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                &format!("dev_loss_tmo is infinity: {NEVER_REMOVED}")
            )
        );
        // The runtime rports win over the config, both ways.
        let config = fc_config(
            None,
            Some("5"),
            Some("12"),
            &[
                ("rport-6:0-0", "4294967295", "5"),
                ("rport-7:0-0", "81", "5"),
            ],
        );
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                &format!("dev_loss_tmo is infinity on rport-6:0-0: {NEVER_REMOVED}")
            )
        );
        let config = fc_config(
            Some("infinity"),
            Some("5"),
            Some("12"),
            &[("rport-6:0-0", "66", "5")],
        );
        assert_eq!(map_policy_issue(None, &config), None);
        // Unreadable rport attributes fall back to the computed values.
        let mut unreadable = fc_config(Some("infinity"), Some("5"), Some("12"), &[]);
        unreadable.path_timeouts = vec![PathTimeouts::FcRport {
            rport: "rport-6:0-0".to_string(),
            port_state: None,
            dev_loss_tmo: None,
            fast_io_fail_tmo: None,
        }];
        assert_eq!(
            map_policy_issue(None, &unreadable),
            issue(
                IssueLevel::Warning,
                &format!("dev_loss_tmo is infinity on rport-6:0-0: {NEVER_REMOVED}")
            )
        );
        // no_path_retry queue makes multipathd set infinity itself: the
        // queueing is the finding, not the dev_loss_tmo.
        let config = fc_config(
            None,
            Some("5"),
            Some("queue"),
            &[("rport-6:0-0", "4294967295", "5")],
        );
        assert_eq!(map_policy_issue(None, &config), None);
        // Not judged on iSCSI.
        let mut iscsi = iscsi_config(&[]);
        iscsi.dev_loss_tmo = Some("infinity".to_string());
        assert_eq!(map_policy_issue(None, &iscsi), None);
    }

    #[test]
    fn iscsi_timeouts_are_judged_per_session() {
        let config = iscsi_config(&[("session2", "15", "5", "5"), ("session3", "15", "5", "5")]);
        assert_eq!(map_policy_issue(None, &config), None);

        let config = iscsi_config(&[("session2", "off", "5", "5"), ("session3", "-1", "5", "5")]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Critical,
                "recovery_tmo is off on session2, session3: paths never fail while the target is unreachable"
            )
        );

        let config = iscsi_config(&[("session2", "120", "5", "5"), ("session3", "15", "5", "5")]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                "recovery_tmo 120s on session2: paths fail late"
            )
        );

        let config = iscsi_config(&[("session2", "15", "0", "0"), ("session3", "15", "5", "0")]);
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                "iSCSI NOP-Out disabled on session2, session3: slow path failure detection"
            )
        );

        // No fast_io_fail_tmo findings on iSCSI, and no runtime data, no findings.
        assert_eq!(map_policy_issue(None, &iscsi_config(&[])), None);
    }

    #[test]
    fn other_transport_checks_fast_io_fail_tmo() {
        let mut config = config(None);
        config.fast_io_fail_tmo = Some("off".to_string());
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                "fast_io_fail_tmo is set to 'off' instead of a low numeric value like 5"
            )
        );
        config.fast_io_fail_tmo = None;
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                "fast_io_fail_tmo is not configured (expected a low numeric value like 5)"
            )
        );
        config.fast_io_fail_tmo = Some("10".to_string());
        config.dev_loss_tmo = Some("5".to_string());
        assert_eq!(
            map_policy_issue(None, &config),
            issue(
                IssueLevel::Warning,
                "fast_io_fail_tmo (10s) is not below the effective dev_loss_tmo (5s)"
            )
        );
        // An infinite dev_loss_tmo is not a finding.
        config.dev_loss_tmo = Some("infinity".to_string());
        assert_eq!(map_policy_issue(None, &config), None);
    }

    #[test]
    fn queue_without_daemon_warns() {
        let mut config = config(None);
        config.queue_without_daemon = Some(true);
        assert_eq!(
            map_policy_issue(None, &config),
            Some(PolicyIssue {
                level: IssueLevel::Warning,
                message: "map mpatha: queue_without_daemon on: queues forever if multipathd dies"
                    .to_string(),
            })
        );
    }
}
