//! The discovery task of the daemon.
//!
//! One tokio task resolves the protected VMs on its own schedule: it builds
//! the [`MpathDetector`] from the map names of the last successful multipathd
//! poll (shared with the driver), runs the [`PveSanClient::discover`]
//! resolution against the host paths and reports every run back to the driver
//! loop. The task wakes up immediately when the driver requests a run (a new
//! or changed PID file), otherwise it runs on the discovery interval with the
//! old backoff semantics: after `max_retries` consecutive failures the
//! interval grows exponentially (capped at `max`) until a run succeeds again.
//!
//! # Invariants
//!
//! - The task owns no decision logic: it only produces [`Discovery`] results
//!   (or errors) and reports them; the decision core decides what to do.
//! - A failed run keeps the last successful discovery: the task reports the
//!   error and lets the core keep the old set.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program
//! If not, see <https://www.gnu.org/licenses/>.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use libpve_san::{Discovery, MpathDetector, PveSanClient};
use tokio::sync::mpsc;

use super::DriverOptions;

/// The retry policy of the discovery task: after `max_retries` consecutive
/// failures the interval grows exponentially (capped at `max`) until a run
/// succeeds again.
#[derive(Debug, Clone, Copy)]
pub struct DiscoveryBackoff {
    /// Consecutive failures tolerated before the interval starts growing.
    pub max_retries: u32,
    /// The base interval the task waits between runs.
    pub base: Duration,
    /// The cap of the backoff: the task never waits longer than this.
    pub max: Duration,
}

impl DiscoveryBackoff {
    /// The interval to wait after `failures` consecutive failures: the base
    /// interval while the failures stay within `max_retries`, then the base
    /// interval doubled per exceeded failure, capped at `max`.
    fn delay_for(&self, failures: u32) -> Duration {
        if failures <= self.max_retries {
            return self.base;
        }
        let factor = 1u64 << (failures - self.max_retries).min(16);
        self.base
            .saturating_mul(u32::try_from(factor).unwrap_or(u32::MAX))
            .min(self.max.max(self.base))
    }
}

/// The handle of the spawned discovery task: the driver drains the results
/// and requests runs through it. The map names the task resolves with are
/// shared with the driver loop (the last successful `show maps json` reply).
pub struct DiscoveryTask {
    /// The options the task runs with; used to restart a dead task.
    options: DriverOptions,
    /// The map names of the last successful maps poll; the task reads them
    /// when it builds its detector.
    names: Arc<Mutex<Vec<String>>>,
    /// Wakes the task up for an immediate run.
    request_tx: mpsc::Sender<()>,
    /// The result of the last completed run.
    result_rx: mpsc::Receiver<Result<Discovery, String>>,
    /// Join handle of the task, kept so a dead task can be restarted.
    #[allow(dead_code)]
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl DiscoveryTask {
    /// Spawns the discovery task with the given options and returns its
    /// handle. The `names` cache is owned by the driver loop and updated on
    /// every successful maps poll.
    pub(crate) fn spawn(options: DriverOptions, names: Arc<Mutex<Vec<String>>>) -> Self {
        let (request_tx, request_rx) = mpsc::channel(1);
        let (result_tx, result_rx) = mpsc::channel(1);
        let handle = tokio::spawn(run_discovery(
            options.clone(),
            Arc::clone(&names),
            request_rx,
            result_tx,
        ));
        Self {
            options,
            names,
            request_tx,
            result_rx,
            handle: Some(handle),
        }
    }

    /// Requests an immediate run; a request while the task is busy merges
    /// into the follow-up run (the core merges the requests, so at most one
    /// request is outstanding).
    pub(crate) fn request(&self) {
        if self.request_tx.try_send(()).is_err() {
            log::warn!("Discovery request dropped: the task is already running");
        }
    }

    /// The result of the last completed run, if one is pending; `None` while
    /// the task is still running or no run completed yet. A dead task is
    /// restarted and the driver keeps polling.
    pub(crate) fn result(&mut self) -> Option<Result<Discovery, String>> {
        match self.result_rx.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::error::TryRecvError::Empty) => None,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                log::warn!("Discovery task stopped unexpectedly, restarting it");
                let (request_tx, request_rx) = mpsc::channel(1);
                let (result_tx, result_rx) = mpsc::channel(1);
                self.request_tx = request_tx;
                self.result_rx = result_rx;
                self.handle = Some(tokio::spawn(run_discovery(
                    self.options.clone(),
                    Arc::clone(&self.names),
                    request_rx,
                    result_tx,
                )));
                None
            }
        }
    }
}

/// The discovery task loop: runs immediately, then on the request channel or
/// the discovery interval, with the backoff on failures.
async fn run_discovery(
    options: DriverOptions,
    names: Arc<Mutex<Vec<String>>>,
    mut request_rx: mpsc::Receiver<()>,
    result_tx: mpsc::Sender<Result<Discovery, String>>,
) {
    let mut failures = 0u32;
    loop {
        let result = run_once(&options, &names).await;
        let wait = match &result {
            Ok(discovery) => {
                failures = 0;
                log::info!(
                    "Discovery completed: {} protected VM(s)",
                    discovery.vms.len()
                );
                crate::status::get_status_tracker().clear_issue("discovery_failure");
                crate::status::get_status_tracker().clear_issue("discovery_backoff");
                options.discovery_interval
            }
            Err(err) => {
                failures += 1;
                log::warn!("Discovery failed: {err}");
                crate::status::get_status_tracker().set_issue(
                    "discovery_failure",
                    crate::status::StatusLevel::Warning,
                    format!("Discovery failed: {err}"),
                );
                if failures >= options.discovery_backoff.max_retries {
                    let extra = options.discovery_backoff.delay_for(failures);
                    let wait = options.discovery_interval.saturating_add(extra);
                    log::warn!(
                        "Discovery: {failures} consecutive failures, backing off for {} seconds",
                        wait.as_secs()
                    );
                    crate::status::get_status_tracker().set_issue(
                        "discovery_backoff",
                        crate::status::StatusLevel::Warning,
                        format!("Discovery backing off for {} seconds", wait.as_secs()),
                    );
                    wait
                } else {
                    options.discovery_interval
                }
            }
        };
        if result_tx.send(result).await.is_err() {
            // The driver is gone: nothing to report to anymore.
            return;
        }

        tokio::select! {
            maybe_request = request_rx.recv() => {
                if maybe_request.is_none() {
                    // The driver died; the task has nothing to do.
                    return;
                }
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

/// One discovery run: the map names of the last successful multipathd reply
/// feed the detector, the protected VMs come from the PVE node through pvesh.
///
/// A failed maps query degrades to the empty name list (the detector falls
/// back to its sysfs heuristics), never to an error: the discovery itself can
/// still succeed.
async fn run_once(
    options: &DriverOptions,
    names: &Mutex<Vec<String>>,
) -> Result<Discovery, String> {
    let names = names.lock().expect("map names cache poisoned").clone();
    let detector = MpathDetector::from_map_names(names);
    let pvesh = options.pvesh_command.as_deref().unwrap_or("pvesh");
    let client = PveSanClient::with_node_and_pvesh(options.node.clone(), pvesh)
        .map_err(|e| format!("invalid PVE node config: {e}"))?;
    let fut = client.discover(&detector, &options.host);
    match tokio::time::timeout(Duration::from_secs(/*secs*/ 30), fut).await {
        Ok(result) => result.map_err(|e| format!("PVE SAN discovery failed: {e}")),
        Err(_) => Err("Discovery task timed out (30s limit exceeded)".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_after_max_retries() {
        let backoff = DiscoveryBackoff {
            max_retries: 2,
            base: Duration::from_secs(1),
            max: Duration::from_secs(10),
        };
        assert_eq!(backoff.delay_for(0), Duration::from_secs(1));
        assert_eq!(backoff.delay_for(2), Duration::from_secs(1));
        assert_eq!(backoff.delay_for(3), Duration::from_secs(2));
        assert_eq!(backoff.delay_for(4), Duration::from_secs(4));
        assert_eq!(backoff.delay_for(5), Duration::from_secs(8));
        // The cap holds: 16 s would be unbounded, 10 s is the cap.
        assert_eq!(backoff.delay_for(6), Duration::from_secs(10));
    }
}
