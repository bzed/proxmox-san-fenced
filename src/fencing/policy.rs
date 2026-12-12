//! The config policy of the decision core.
//!
//! Evaluates the merged multipathd config of one map against its last
//! runtime `queueing` state and answers the status issues the spec's "Config
//! policy" section schedules. The issues are advisory: the fencing action
//! itself comes from the trigger ([`super::trigger`]).
//!
//! # Invariants
//!
//! - Pure: the issues are a function of the config and the runtime state,
//!   never of a clock or global state.
//! - The runtime state always decides: a config value that is not active yet
//!   (not reloaded) is reported as "configured but not active", and the
//!   config is only the fallback when no runtime state was observed.
//! - One issue per map, keyed `config_<name>` in the status file, at the
//!   highest level of its findings; the driver clears it when this function
//!   stops reporting it.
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
use super::types::{IssueLevel, MapConfig, Transport};

/// The config policy issue of one map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PolicyIssue {
    /// The level of the issue.
    pub(crate) level: IssueLevel,
    /// The message listing the findings of the map.
    pub(crate) message: String,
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
    let mut warnings: Vec<String> = Vec::new();
    let mut level = IssueLevel::Warning;

    // Runtime forever-queueing ("on", or "-" with queue_if_no_path): the
    // fencing action is the SysRq reset, so the CRITICAL states so.
    if runtime.is_some_and(queues_forever) {
        warnings.push("queues forever, node reset on failure".to_string());
        level = IssueLevel::Critical;
    }

    match config.no_path_retry.as_deref() {
        // Configured to queue forever but the runtime is not queueing: the
        // config was not (re)loaded yet. With no runtime state observed the
        // config is the fallback, so it counts as active.
        Some(value) if value.eq_ignore_ascii_case("queue") => {
            if runtime.is_some_and(|map| !queues_forever(map)) {
                warnings.push("no_path_retry queue configured but not active".to_string());
            }
        }
        // fail/0: no queueing, the VMs see I/O errors before the kill.
        Some(value) if value.eq_ignore_ascii_case("fail") || value == "0" => {
            warnings.push(format!(
                "no_path_retry {value}: VMs get I/O errors before they are killed"
            ));
        }
        _ => {}
    }

    // dev_loss_tmo infinity or above 600 s: the paths are not removed in
    // time. iSCSI maps are exempt: multipathd ignores dev_loss_tmo there.
    if config.transport != Transport::Iscsi {
        if let Some(tmo) = config.dev_loss_tmo.as_deref() {
            if tmo.eq_ignore_ascii_case("infinity") || tmo.parse::<u64>().is_ok_and(|s| s > 600) {
                warnings.push(format!("dev_loss_tmo {tmo}, paths not removed in time"));
            }
        }
    }

    // fast_io_fail_tmo: today's check, kept - numeric and lower than a
    // numeric dev_loss_tmo.
    match config.fast_io_fail_tmo.as_deref() {
        None => warnings.push(
            "fast_io_fail_tmo is not configured (expected a low numeric value like 5)".to_string(),
        ),
        Some(value) => match value.parse::<u64>() {
            Ok(fast) => {
                if let Some(dev_loss) = config
                    .dev_loss_tmo
                    .as_deref()
                    .and_then(|dev_loss| dev_loss.parse::<u64>().ok())
                {
                    if fast >= dev_loss {
                        warnings.push(format!(
                            "fast_io_fail_tmo ({fast}s) must be lower than dev_loss_tmo ({dev_loss}s)"
                        ));
                    }
                }
            }
            Err(_) => warnings.push(format!(
                "fast_io_fail_tmo is set to '{value}' instead of a low numeric value like 5"
            )),
        },
    }

    // queue_without_daemon: queues forever if multipathd dies.
    if config.queue_without_daemon == Some(true) {
        warnings.push("queue_without_daemon on: queues forever if multipathd dies".to_string());
    }

    (!warnings.is_empty()).then(|| PolicyIssue {
        level,
        message: format!("map {}: {}", config.name, warnings.join("; ")),
    })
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

    #[test]
    fn dev_loss_infinity_warns_off_iscsi() {
        let mut config = config(None);
        config.dev_loss_tmo = Some("infinity".to_string());
        config.transport = Transport::Fc;
        let issue = map_policy_issue(None, &config);
        assert_eq!(
            issue,
            Some(PolicyIssue {
                level: IssueLevel::Warning,
                message: "map mpatha: dev_loss_tmo infinity, paths not removed in time".to_string(),
            })
        );
        config.transport = Transport::Iscsi;
        assert_eq!(map_policy_issue(None, &config), None);
    }

    #[test]
    fn fast_io_fail_tmo_must_be_low_numeric() {
        let mut config = config(None);
        config.fast_io_fail_tmo = Some("off".to_string());
        assert_eq!(
            map_policy_issue(None, &config),
            Some(PolicyIssue {
                level: IssueLevel::Warning,
                message: "map mpatha: fast_io_fail_tmo is set to 'off' instead of a low numeric value like 5"
                    .to_string(),
            })
        );
        config.fast_io_fail_tmo = Some("10".to_string());
        config.dev_loss_tmo = Some("5".to_string());
        assert_eq!(
            map_policy_issue(None, &config),
            Some(PolicyIssue {
                level: IssueLevel::Warning,
                message: "map mpatha: fast_io_fail_tmo (10s) must be lower than dev_loss_tmo (5s)"
                    .to_string(),
            })
        );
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
