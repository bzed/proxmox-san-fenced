//! pve-san-fenced: SAN fencing daemon library for Proxmox VE
//!
//! Exposes the decision core ([`fencing`](crate::fencing)), the driver loop
//! that connects it to the machine ([`driver`](crate::driver)) and the helper
//! modules of the daemon (multipathd config parsing, process operations,
//! status reporting, capture replay).
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

pub mod capture_replay;
pub mod config;
pub mod driver;
pub mod fencing;
pub mod procops;
pub mod record;
pub mod status;
pub mod sysrq;
mod transport_sysfs;

pub use crate::capture_replay::{
    observations_from_capture, replay_capture, replay_observations, TimedObservation,
};
pub use crate::driver::DiscoveryBackoff;
pub use crate::fencing::parse_multipathd_response;
pub use crate::fencing::{CoreOptions, MultipathMap};

use log::{error, warn};
use std::env;
use std::time::Duration;

static FENCING_IN_PROGRESS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Triggers the SysRq fencing sequence once, protecting the daemon against
/// duplicate requests (the escalation fires once per decision; a repeated
/// request while one is running is ignored).
#[tracing::instrument]
pub async fn trigger_fencing(sysrq_char: &str) {
    warn!("SAN FENCER: Total persistent storage loss detected. Threshold met.");

    if env::var("PVE_SAN_FENCE_DRY_RUN").is_ok() {
        warn!("SAN FENCER: DRY RUN: Fencing triggered. Exiting daemon.");
        // Wait for the status writing thread to finish writing the final CRITICAL state
        crate::status::get_status_tracker().flush();
        std::process::exit(/*code*/ 0);
    }

    if FENCING_IN_PROGRESS.swap(true, std::sync::atomic::Ordering::SeqCst) {
        warn!("SAN FENCER: Fencing operation already in progress. Ignoring duplicate request.");
        return;
    }

    let chars: Vec<char> = sysrq_char
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .flat_map(str::chars)
        .collect();

    warn!("SAN FENCER: Triggering SysRq Fencing sequence: {chars:?}");

    let mut sent_terminal = false;
    for &c in &chars {
        warn!("SAN FENCER: Sending SysRq '{c}' to sysrq-trigger");
        if let Err(e) = tokio::fs::write("/proc/sysrq-trigger", c.to_string()).await {
            error!("Failed to write '{c}' to sysrq-trigger: {e}");
        }

        if c == 'b' || c == 'o' {
            // Both characters are terminal operations: 'b' reboots, 'o' powers
            // off. Neither must be followed by a fallback 'b', which would
            // turn a configured poweroff into a reboot.
            sent_terminal = true;
            let timeout_secs = match env::var("PVE_SAN_FENCE_REBOOT_TIMEOUT") {
                Ok(val) => val.parse::<u64>().unwrap_or(10),
                Err(_) => 10,
            };
            warn!(
                "SAN FENCER: Sent terminal SysRq '{c}'. Waiting {timeout_secs} seconds for the system to power off/reboot..."
            );
            tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
            error!("SAN FENCER: CRITICAL: System did not power off/reboot after {timeout_secs} seconds! Trying '{c}' again...");
            if let Err(err) = tokio::fs::write("/proc/sysrq-trigger", c.to_string()).await {
                error!("Failed to write fallback '{c}' to sysrq-trigger: {err}");
            }
        }

        if c == 's' {
            warn!("SAN FENCER: Waiting for sync to complete...");
            tokio::time::sleep(Duration::from_secs(/*secs*/ 1)).await;
        }
    }

    // Fallback to reboot if no terminal character ('b' or 'o') was sent
    if !sent_terminal {
        warn!("SAN FENCER: Sequence did not contain 'b' or 'o' or failed to reboot. Attempting fallback reboot ('b')...");
        if let Err(err) = tokio::fs::write("/proc/sysrq-trigger", "b").await {
            error!("Failed to write fallback 'b' to sysrq-trigger: {err}");
        }
        let timeout_secs = match env::var("PVE_SAN_FENCE_REBOOT_TIMEOUT") {
            Ok(val) => val.parse::<u64>().unwrap_or(10),
            Err(_) => 10,
        };
        tokio::time::sleep(Duration::from_secs(timeout_secs)).await;
    }
}
