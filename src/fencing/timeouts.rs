//! The effective FC transport timeouts multipathd applies to a map's rports.
//!
//! The configured `dev_loss_tmo`, `fast_io_fail_tmo` and `no_path_retry` are
//! not what ends up in sysfs: multipathd (`sysfs_set_rport_tmo` in
//! multipath-tools 0.11.1) adjusts them so the path devices outlive the
//! queueing and so `fast_io_fail_tmo` stays below `dev_loss_tmo`.
//! [`effective_fc_timeouts`] reproduces those rules without any I/O, so the
//! config policy can judge the value that is really active when no runtime
//! sysfs data is available.
//!
//! The rules:
//!
//! - A numeric `no_path_retry` N > 0 gives `t = N * polling_interval` and the
//!   minimum `dev_loss_tmo` `t + t / 60 + 5`; the effective value is the
//!   larger of the configured one and this minimum (the minimum alone when
//!   unset). `queue` gives infinity. `fail`, `0` and unset keep the
//!   configured value, or the kernel default when none is configured.
//! - A positive `fast_io_fail_tmo` that is not below the effective
//!   `dev_loss_tmo` is switched off. An unset `fast_io_fail_tmo` is multipathd's
//!   default of 5 s.
//! - With `fast_io_fail_tmo` off or 0 a `dev_loss_tmo` above 600 s that is not
//!   infinity from `queue` is limited to 600 s.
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

use super::types::MapConfig;

/// multipathd's default `polling_interval`, used when a map's config does not
/// state one.
pub(crate) const DEFAULT_POLLING_INTERVAL_S: u64 = 5;

/// multipathd's default `fast_io_fail_tmo`.
const DEFAULT_FAST_IO_FAIL_S: u64 = 5;

/// The `dev_loss_tmo` limit multipathd applies when `fast_io_fail_tmo` is
/// off and the value is not infinity.
const DEV_LOSS_LIMIT_WITHOUT_FAST_IO_FAIL_S: u64 = 600;

/// The effective `dev_loss_tmo` of an rport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DevLoss {
    /// Neither configured nor raised by multipathd: the kernel default
    /// applies.
    KernelDefault,
    /// A finite value in seconds.
    Seconds(u64),
    /// Never expires (sysfs `4294967295`).
    Infinity,
}

/// Why `fast_io_fail_tmo` is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OffReason {
    /// The configuration says `off`.
    Configured,
    /// multipathd switches a value that is not below `dev_loss_tmo` off.
    NotBelowDevLoss {
        /// The configured `fast_io_fail_tmo` in seconds.
        fast: u64,
        /// The effective `dev_loss_tmo` in seconds.
        dev_loss: u64,
    },
}

/// The effective `fast_io_fail_tmo` of an rport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FastIoFail {
    /// Active: paths fail after this many seconds without a link.
    Seconds(u64),
    /// Off: paths never fail while the link is down.
    Off(OffReason),
}

/// The timeouts multipathd ends up applying to the rports of one map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EffectiveTimeouts {
    /// The effective `dev_loss_tmo`.
    pub(crate) dev_loss: DevLoss,
    /// The effective `fast_io_fail_tmo`.
    pub(crate) fast_io_fail: FastIoFail,
}

/// The effective FC timeouts of a map's config (see the module docs).
pub(crate) fn effective_fc_timeouts(config: &MapConfig) -> EffectiveTimeouts {
    let configured_dev_loss = match config.dev_loss_tmo.as_deref().map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("infinity") => DevLoss::Infinity,
        Some(value) => value
            .parse::<u64>()
            .map_or(DevLoss::KernelDefault, DevLoss::Seconds),
        None => DevLoss::KernelDefault,
    };
    let mut dev_loss = configured_dev_loss;
    let mut limit_exempt = false;
    match config.no_path_retry.as_deref().map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("queue") => {
            dev_loss = DevLoss::Infinity;
            limit_exempt = true;
        }
        Some(value) => {
            if let Ok(retries @ 1..) = value.parse::<u64>() {
                let interval = config
                    .polling_interval_s
                    .unwrap_or(DEFAULT_POLLING_INTERVAL_S);
                let queue_s = retries.saturating_mul(interval);
                let minimum = queue_s.saturating_add(queue_s / 60).saturating_add(5);
                dev_loss = match configured_dev_loss {
                    DevLoss::Seconds(configured) if configured > minimum => {
                        DevLoss::Seconds(configured)
                    }
                    DevLoss::Infinity => DevLoss::Infinity,
                    DevLoss::KernelDefault | DevLoss::Seconds(_) => DevLoss::Seconds(minimum),
                };
            }
        }
        None => {}
    }

    let fast_io_fail = match config.fast_io_fail_tmo.as_deref().map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("off") => FastIoFail::Off(OffReason::Configured),
        Some(value) => FastIoFail::Seconds(value.parse().unwrap_or(DEFAULT_FAST_IO_FAIL_S)),
        None => FastIoFail::Seconds(DEFAULT_FAST_IO_FAIL_S),
    };
    let fast_io_fail = match (fast_io_fail, dev_loss) {
        (FastIoFail::Seconds(fast), DevLoss::Seconds(limit)) if fast > 0 && fast >= limit => {
            FastIoFail::Off(OffReason::NotBelowDevLoss {
                fast,
                dev_loss: limit,
            })
        }
        (fast_io_fail, _) => fast_io_fail,
    };

    let fast_inactive = matches!(fast_io_fail, FastIoFail::Off(_) | FastIoFail::Seconds(0));
    if fast_inactive && !limit_exempt {
        dev_loss = match dev_loss {
            DevLoss::Infinity => DevLoss::Seconds(DEV_LOSS_LIMIT_WITHOUT_FAST_IO_FAIL_S),
            DevLoss::Seconds(seconds) => {
                DevLoss::Seconds(seconds.min(DEV_LOSS_LIMIT_WITHOUT_FAST_IO_FAIL_S))
            }
            DevLoss::KernelDefault => DevLoss::KernelDefault,
        };
    }
    EffectiveTimeouts {
        dev_loss,
        fast_io_fail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::Transport;

    fn config(dev_loss: Option<&str>, fast: Option<&str>, retry: Option<&str>) -> MapConfig {
        MapConfig {
            name: "mpatha".to_string(),
            no_path_retry: retry.map(str::to_string),
            polling_interval_s: Some(5),
            dev_loss_tmo: dev_loss.map(str::to_string),
            fast_io_fail_tmo: fast.map(str::to_string),
            queue_without_daemon: None,
            transport: Transport::Fc,
            path_timeouts: Vec::new(),
        }
    }

    #[test]
    fn effective_timeouts_follow_multipathd() {
        let vectors = [
            // (dev_loss, fast_io_fail, no_path_retry) -> effective
            (
                (Some("30"), Some("5"), Some("15")),
                DevLoss::Seconds(81),
                FastIoFail::Seconds(5),
            ),
            (
                (None, Some("5"), Some("12")),
                DevLoss::Seconds(66),
                FastIoFail::Seconds(5),
            ),
            (
                (Some("infinity"), Some("5"), Some("15")),
                DevLoss::Infinity,
                FastIoFail::Seconds(5),
            ),
            (
                (Some("infinity"), Some("off"), Some("15")),
                DevLoss::Seconds(600),
                FastIoFail::Off(OffReason::Configured),
            ),
            (
                (Some("30"), Some("90"), Some("15")),
                DevLoss::Seconds(81),
                FastIoFail::Off(OffReason::NotBelowDevLoss {
                    fast: 90,
                    dev_loss: 81,
                }),
            ),
            (
                (Some("30"), Some("40"), Some("15")),
                DevLoss::Seconds(81),
                FastIoFail::Seconds(40),
            ),
            (
                (Some("infinity"), Some("off"), Some("queue")),
                DevLoss::Infinity,
                FastIoFail::Off(OffReason::Configured),
            ),
            // No queueing time to cover: the configured value stays.
            (
                (Some("30"), None, Some("fail")),
                DevLoss::Seconds(30),
                FastIoFail::Seconds(5),
            ),
            (
                (None, Some("5"), None),
                DevLoss::KernelDefault,
                FastIoFail::Seconds(5),
            ),
            // A configured value above the minimum is kept.
            (
                (Some("120"), Some("5"), Some("12")),
                DevLoss::Seconds(120),
                FastIoFail::Seconds(5),
            ),
        ];
        for ((dev_loss, fast, retry), want_dev_loss, want_fast) in vectors {
            assert_eq!(
                effective_fc_timeouts(&config(dev_loss, fast, retry)),
                EffectiveTimeouts {
                    dev_loss: want_dev_loss,
                    fast_io_fail: want_fast,
                },
                "dev_loss {dev_loss:?}, fast_io_fail {fast:?}, no_path_retry {retry:?}"
            );
        }
    }

    /// The effective values as sysfs shows them.
    fn sysfs_style(timeouts: EffectiveTimeouts) -> (String, String) {
        let dev_loss = match timeouts.dev_loss {
            DevLoss::KernelDefault => "30".to_string(),
            DevLoss::Seconds(seconds) => seconds.to_string(),
            DevLoss::Infinity => "4294967295".to_string(),
        };
        let fast = match timeouts.fast_io_fail {
            FastIoFail::Seconds(seconds) => seconds.to_string(),
            FastIoFail::Off(_) => "off".to_string(),
        };
        (dev_loss, fast)
    }

    #[test]
    fn effective_timeouts_match_the_fcoe_captures() {
        let captures = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-data")
            .join("captures");
        let mut checked = 0;
        for set in std::fs::read_dir(&captures).unwrap().flatten() {
            if !set.file_name().to_string_lossy().starts_with("fcoe-") {
                continue;
            }
            for run in std::fs::read_dir(set.path()).unwrap().flatten() {
                let baseline = run.path().join("baseline");
                let Ok(maps_text) = std::fs::read_to_string(baseline.join("show_maps_json.json"))
                else {
                    continue;
                };
                let maps = crate::fencing::parse_multipathd_response(&maps_text)
                    .expect("the captured maps parse");
                let config_text =
                    std::fs::read_to_string(baseline.join("show_config_local.txt")).unwrap();
                let configs =
                    crate::config::map_configs(&maps, &config_text, &baseline.join("sys"));
                let config = configs.get("mpatha").expect("the capture has mpatha");
                let want = sysfs_style(effective_fc_timeouts(config));
                let rports = baseline.join("sys/class/fc_remote_ports");
                for rport in std::fs::read_dir(rports).unwrap().flatten() {
                    let read = |attr: &str| {
                        std::fs::read_to_string(rport.path().join(attr))
                            .unwrap()
                            .trim()
                            .to_string()
                    };
                    assert_eq!(
                        (read("dev_loss_tmo"), read("fast_io_fail_tmo")),
                        want,
                        "{}",
                        rport.path().display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked >= 6, "only {checked} rports checked");
    }
}
