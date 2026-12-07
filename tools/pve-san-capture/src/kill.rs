//! Guarded SIGKILL of exactly one operator-named process.
//!
//! The process start time (field 22 of `/proc/<pid>/stat`) is recorded at
//! startup and checked again right before the signal, so a recycled PID is
//! never killed.

use std::io;
use std::path::Path;
use std::time::Duration;

use rustix::process::{kill_process, Pid, Signal};
use serde::Serialize;

use crate::cli::KillWhen;
use crate::maps::{is_dead, Map, Queueing};

pub(crate) struct KillConfig {
    pub(crate) pid: i32,
    /// Matches a map's `name` or `uuid`.
    pub(crate) map: String,
    pub(crate) when: KillWhen,
    pub(crate) delay: Duration,
}

#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum KillOutcome {
    NotTriggered {
        reason: String,
    },
    Refused {
        reason: String,
    },
    SentStillAlive,
    /// The thread group leader exited, but the PID was still there at the end
    /// of the run: other threads are stuck, e.g. in uninterruptible I/O.
    SentZombie,
    Killed,
}

/// The content of `kill.json`.
#[derive(Serialize, Debug, PartialEq)]
pub(crate) struct KillReport {
    pub(crate) pid: i32,
    pub(crate) map: String,
    pub(crate) when: String,
    pub(crate) triggered_ms: Option<u64>,
    pub(crate) sent_ms: Option<u64>,
    /// First sample with the process in state `Z` (or already gone).
    pub(crate) zombie_ms: Option<u64>,
    /// First sample without the PID (or with a different start time).
    pub(crate) gone_ms: Option<u64>,
    pub(crate) outcome: KillOutcome,
}

#[derive(Debug, PartialEq)]
pub(crate) enum KillAction {
    Wait,
    SendNow,
}

pub(crate) struct KillController {
    cfg: KillConfig,
    start_time: u64,
    seen: bool,
    vanished: bool,
    last_queueing: Option<String>,
    triggered_ms: Option<u64>,
    requested: bool,
    sent_ms: Option<u64>,
    zombie_ms: Option<u64>,
    gone_ms: Option<u64>,
    refused: Option<String>,
}

/// Process state letter and start time (clock ticks since boot) of `pid`.
fn read_stat(proc_root: &Path, pid: i32) -> io::Result<(char, u64)> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat"))?;
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "unparsable stat");
    // The command name in field 2 may contain spaces and parentheses.
    let (_, rest) = stat.rsplit_once(')').ok_or_else(invalid)?;
    let mut fields = rest.split_whitespace();
    let state = fields
        .next()
        .and_then(|s| s.chars().next())
        .ok_or_else(invalid)?;
    let start_time = fields
        .nth(18)
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?;
    Ok((state, start_time))
}

impl KillController {
    /// Record the start time of the target; errors if the process does not exist.
    pub(crate) fn new(cfg: KillConfig, proc_root: &Path) -> io::Result<Self> {
        let (_, start_time) = read_stat(proc_root, cfg.pid)?;
        Ok(Self {
            cfg,
            start_time,
            seen: false,
            vanished: false,
            last_queueing: None,
            triggered_ms: None,
            requested: false,
            sent_ms: None,
            zombie_ms: None,
            gone_ms: None,
            refused: None,
        })
    }

    /// Feed one `show maps json` sample.
    pub(crate) fn observe_maps(&mut self, t_ms: u64, maps: &[Map]) -> KillAction {
        if self.requested || self.vanished {
            return KillAction::Wait;
        }
        let target = maps
            .iter()
            .find(|map| map.name == self.cfg.map || map.uuid == self.cfg.map);
        if let Some(map) = target {
            self.seen = true;
            self.last_queueing.clone_from(&map.queueing);
        }
        let triggered = match (self.cfg.when, target) {
            (KillWhen::Dead, Some(map)) => is_dead(map),
            (KillWhen::Dead, None) => self.seen,
            (KillWhen::QueueingOff, Some(map)) => {
                match map.queueing.as_deref().map(Queueing::parse) {
                    Some(Queueing::Off) => true,
                    Some(Queueing::Undefined) => !map
                        .features
                        .as_deref()
                        .is_some_and(|f| f.contains("queue_if_no_path")),
                    Some(_) | None => false,
                }
            }
            (KillWhen::QueueingOff, None) => {
                self.vanished = self.seen && self.triggered_ms.is_none();
                false
            }
        };
        if triggered {
            let triggered_ms = *self.triggered_ms.get_or_insert(t_ms);
            let delay_ms = u64::try_from(self.cfg.delay.as_millis()).unwrap_or(u64::MAX);
            if t_ms >= triggered_ms.saturating_add(delay_ms) {
                self.requested = true;
                return KillAction::SendNow;
            }
        }
        KillAction::Wait
    }

    /// Send SIGKILL unless the PID now belongs to a different process.
    pub(crate) fn send(&mut self, t_ms: u64, proc_root: &Path) {
        match read_stat(proc_root, self.cfg.pid) {
            Ok((_, start_time)) if start_time == self.start_time => {}
            Ok((_, start_time)) => {
                self.refused = Some(format!(
                    "start time changed from {} to {start_time}, PID was reused",
                    self.start_time
                ));
                return;
            }
            Err(e) => {
                self.refused = Some(format!("process is not readable any more: {e}"));
                return;
            }
        }
        let Some(pid) = Pid::from_raw(self.cfg.pid) else {
            self.refused = Some("invalid PID".to_string());
            return;
        };
        match kill_process(pid, Signal::KILL) {
            Ok(()) => self.sent_ms = Some(t_ms),
            Err(e) => self.refused = Some(format!("kill failed: {e}")),
        }
    }

    /// After the signal: note when the process became a zombie and when its
    /// PID disappeared. A killed QEMU can stay a zombie for as long as one of
    /// its threads waits for queued I/O, so the two are recorded separately.
    pub(crate) fn observe_pid(&mut self, t_ms: u64, proc_root: &Path) {
        if self.sent_ms.is_none() || self.gone_ms.is_some() {
            return;
        }
        let (zombie, gone) = match read_stat(proc_root, self.cfg.pid) {
            Ok((_, start_time)) if start_time != self.start_time => (true, true),
            Ok((state, _)) => (state == 'Z', false),
            Err(_) => (true, true),
        };
        if zombie {
            self.zombie_ms.get_or_insert(t_ms);
        }
        if gone {
            self.gone_ms = Some(t_ms);
        }
    }

    pub(crate) fn finish(self) -> KillReport {
        let outcome = if let Some(reason) = self.refused {
            KillOutcome::Refused { reason }
        } else if self.sent_ms.is_some() {
            match (self.zombie_ms, self.gone_ms) {
                (_, Some(_)) => KillOutcome::Killed,
                (Some(_), None) => KillOutcome::SentZombie,
                (None, None) => KillOutcome::SentStillAlive,
            }
        } else if self.vanished {
            KillOutcome::NotTriggered {
                reason: "map vanished before queueing turned off".to_string(),
            }
        } else if self.triggered_ms.is_some() {
            KillOutcome::NotTriggered {
                reason: "run ended before the kill delay elapsed".to_string(),
            }
        } else {
            let seen = self
                .last_queueing
                .map_or("map never seen".to_string(), |q| {
                    format!("last seen queueing '{q}'")
                });
            KillOutcome::NotTriggered {
                reason: format!("trigger condition never held, {seen}"),
            }
        };
        KillReport {
            pid: self.cfg.pid,
            map: self.cfg.map,
            when: match self.cfg.when {
                KillWhen::Dead => "dead",
                KillWhen::QueueingOff => "queueing-off",
            }
            .to_string(),
            triggered_ms: self.triggered_ms,
            sent_ms: self.sent_ms,
            zombie_ms: self.zombie_ms,
            gone_ms: self.gone_ms,
            outcome,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{Child, Command};
    use std::time::Duration;

    use super::*;
    use crate::cli::KillWhen;
    use crate::maps::{parse_maps, Map};

    fn fixture(name: &str) -> Vec<Map> {
        let path = format!(
            "{}/../../test-data/multipathd/show_maps_json/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        parse_maps(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn victim() -> Child {
        Command::new("sleep").arg("600").spawn().unwrap()
    }

    fn config(pid: i32, map: &str, when: KillWhen, delay_ms: u64) -> KillConfig {
        KillConfig {
            pid,
            map: map.to_string(),
            when,
            delay: Duration::from_millis(delay_ms),
        }
    }

    fn own_pid() -> i32 {
        i32::try_from(std::process::id()).unwrap()
    }

    #[test]
    fn kills_when_queueing_turns_off() {
        let mut child = victim();
        let pid = i32::try_from(child.id()).unwrap();
        let proc_root = Path::new("/proc");
        let mut ctl =
            KillController::new(config(pid, "mpatha", KillWhen::QueueingOff, 0), proc_root)
                .unwrap();

        assert_eq!(
            ctl.observe_maps(0, &fixture("paths_disappear_failing")),
            KillAction::Wait
        );
        assert_eq!(
            ctl.observe_maps(1000, &fixture("paths_disappear_failed")),
            KillAction::SendNow
        );
        ctl.send(1000, proc_root);
        let mut status = None;
        for step in 0..40 {
            ctl.observe_pid(1000 + step * 50, proc_root);
            // Reap the zombie, so the PID disappears like a daemon's would.
            if ctl.zombie_ms.is_some() && status.is_none() {
                status = Some(child.wait().unwrap());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let report = ctl.finish();
        // Reaps the child if the loop above did not.
        let status = status.unwrap_or(child.wait().unwrap());

        let zombie_ms = report.zombie_ms.expect("process became a zombie");
        let gone_ms = report.gone_ms.expect("process disappeared");
        assert!(zombie_ms < gone_ms);
        assert_eq!(
            report,
            KillReport {
                pid,
                map: "mpatha".to_string(),
                when: "queueing-off".to_string(),
                triggered_ms: Some(1000),
                sent_ms: Some(1000),
                zombie_ms: Some(zombie_ms),
                gone_ms: Some(gone_ms),
                outcome: KillOutcome::Killed,
            }
        );
        assert_eq!(status.signal(), Some(9));
    }

    #[test]
    fn lingering_zombie_is_not_gone() {
        let mut child = victim();
        let pid = i32::try_from(child.id()).unwrap();
        let proc_root = Path::new("/proc");
        let mut ctl =
            KillController::new(config(pid, "mpatha", KillWhen::QueueingOff, 0), proc_root)
                .unwrap();
        ctl.observe_maps(0, &fixture("paths_disappear_failing"));
        ctl.observe_maps(1000, &fixture("paths_disappear_failed"));
        ctl.send(1000, proc_root);
        // Nobody reaps the child: it stays a zombie, like a QEMU whose I/O
        // threads are still blocked.
        for step in 0..20 {
            ctl.observe_pid(1000 + step * 50, proc_root);
            std::thread::sleep(Duration::from_millis(50));
        }
        let report = ctl.finish();
        assert_eq!(
            (report.gone_ms, report.outcome),
            (None, KillOutcome::SentZombie)
        );
        assert!(report.zombie_ms.is_some());
        assert_eq!(child.wait().unwrap().signal(), Some(9));
    }

    #[test]
    fn kill_delay_is_respected() {
        let mut ctl = KillController::new(
            config(own_pid(), "mpatha", KillWhen::QueueingOff, 2000),
            Path::new("/proc"),
        )
        .unwrap();
        let failed = fixture("paths_disappear_failed");
        assert_eq!(ctl.observe_maps(5000, &failed), KillAction::Wait);
        assert_eq!(ctl.observe_maps(6000, &failed), KillAction::Wait);
        assert_eq!(ctl.observe_maps(7000, &failed), KillAction::SendNow);
    }

    #[test]
    fn dead_trigger_fires_while_queueing() {
        let mut ctl = KillController::new(
            config(own_pid(), "mpathb", KillWhen::Dead, 0),
            Path::new("/proc"),
        )
        .unwrap();
        assert_eq!(
            ctl.observe_maps(0, &fixture("mpatha_active_mpathb_failed")),
            KillAction::SendNow
        );
    }

    #[test]
    fn refuses_kill_on_start_time_mismatch() {
        let mut child = victim();
        let pid = i32::try_from(child.id()).unwrap();
        let proc_root = std::env::temp_dir().join(format!("kill-proc-{pid}"));
        std::fs::create_dir_all(proc_root.join(pid.to_string())).unwrap();
        let stat_path = proc_root.join(pid.to_string()).join("stat");
        let real = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
        std::fs::write(&stat_path, &real).unwrap();

        let mut ctl =
            KillController::new(config(pid, "mpatha", KillWhen::Dead, 0), &proc_root).unwrap();
        // Field 22 (start time) is the 20th token after the closing parenthesis.
        let (head, tail) = real.rsplit_once(')').unwrap();
        let mut tokens: Vec<&str> = tail.split_whitespace().collect();
        tokens[19] = "1";
        std::fs::write(&stat_path, format!("{head}) {}", tokens.join(" "))).unwrap();

        assert_eq!(
            ctl.observe_maps(0, &fixture("failed_all_timeout")),
            KillAction::SendNow
        );
        ctl.send(0, &proc_root);
        let report = ctl.finish();
        assert!(matches!(report.outcome, KillOutcome::Refused { .. }));
        assert_eq!(report.sent_ms, None);
        assert_eq!(child.try_wait().unwrap(), None);
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_dir_all(&proc_root).unwrap();
    }

    #[test]
    fn dead_trigger_ignores_a_map_that_was_never_seen() {
        let mut ctl = KillController::new(
            config(own_pid(), "mpathzz", KillWhen::Dead, 0),
            Path::new("/proc"),
        )
        .unwrap();
        assert_eq!(
            ctl.observe_maps(0, &fixture("all_active_running")),
            KillAction::Wait
        );
    }

    #[test]
    fn queueing_on_never_triggers() {
        let mut ctl = KillController::new(
            config(own_pid(), "mpatha", KillWhen::QueueingOff, 0),
            Path::new("/proc"),
        )
        .unwrap();
        let healthy = fixture("all_active_running");
        let mut on = healthy.clone();
        on[0].queueing = Some("on".to_string());
        assert_eq!(ctl.observe_maps(0, &on), KillAction::Wait);
        let report = ctl.finish();
        let KillOutcome::NotTriggered { reason } = report.outcome else {
            panic!("expected not-triggered, got {:?}", report.outcome);
        };
        assert!(reason.contains("on"), "{reason}");
    }
}
