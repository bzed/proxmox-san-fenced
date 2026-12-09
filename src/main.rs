//! pve-san-fenced: SAN fencing daemon for Proxmox VE
//!
//! Continuously monitors multipath storage states and, once a LUN used by
//! running VMs is persistently lost, fences the affected VMs and escalates to
//! the kernel SysRq trigger. The decision logic lives in the pure
//! [`FencingCore`](pve_san_fenced::fencing::FencingCore); this binary only
//! parses the command line, validates the configuration and runs the driver
//! loop ([`pve_san_fenced::driver::run`]).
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

use clap::Parser;
use std::time::Duration;

use libpve_san::HostPaths;
use pve_san_fenced::driver::{run, FenceMode, NoRecorder, Recorder};
use pve_san_fenced::{sysrq, CoreOptions, DiscoveryBackoff};

/// The host name of this node from `/proc/sys/kernel/hostname`, or
/// `localhost` when it cannot be read; PVE node names are host names.
fn default_node_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// SAN fencing daemon for Proxmox VE
#[derive(Parser, Debug, PartialEq)]
#[command(name = "pve-san-fenced")]
#[command(author = "PVE SAN Fenced")]
#[command(version = "0.4.0")]
#[command(about = "SAN fencing daemon for Proxmox VE", long_about = None)]
struct Cli {
    /// Seconds between multipathd checks
    #[arg(long, env = "PVE_SAN_POLL_INTERVAL", default_value = "5")]
    poll_interval: u64,

    /// Seconds between VM and storage discovery scans
    #[arg(long, env = "PVE_SAN_DISCOVERY_INTERVAL", default_value = "60")]
    discovery_interval: u64,

    /// Number of consecutive failures before fencing
    #[arg(long, env = "PVE_SAN_MAX_FAILURES", default_value = "6")]
    max_failures: u64,

    /// Seconds a multipath map must have been queueing-free before its VMs
    /// are killed (lets the EIO propagate to the guest)
    #[arg(long, env = "PVE_SAN_KILL_MARGIN", default_value = "5")]
    kill_margin: u64,

    /// Seconds a killed VM may stay (or keep being checked) before the
    /// fencing action escalates to a SysRq reset
    #[arg(long, env = "PVE_SAN_KILL_TIMEOUT", default_value = "30")]
    kill_timeout: u64,

    /// Multipath socket to connect to
    #[arg(long, env = "PVE_SAN_SOCKET", default_value = libmultipath::DEFAULT_SOCKET)]
    socket: String,

    /// The name of the local Proxmox node (default: the host name)
    #[arg(
        long = "node-name",
        short = 'n',
        env = "PVE_SAN_NODE_NAME",
        default_value_t = default_node_name()
    )]
    node_name: String,

    /// Command to use for Proxmox VE API queries
    #[arg(long, env = "PVE_SAN_PVESH_COMMAND", default_value = "pvesh")]
    pvesh_command: String,

    /// Run in test mode (only logs changes and decisions, does not trigger
    /// reboot or kill any process)
    #[arg(long, short = 't', env = "PVE_SAN_TEST_MODE")]
    test_mode: bool,

    /// The character(s) to write to /proc/sysrq-trigger (default: s,b for
    /// sync followed by reboot)
    #[arg(
        long = "sysrq-char",
        alias = "sysrq-chars",
        env = "PVE_SAN_SYSRQ_CHAR",
        default_value = "s,b"
    )]
    sysrq_char: String,

    /// Query and print the daemon status from the status file, exiting with
    /// the corresponding Nagios exit code
    #[arg(long)]
    status: bool,

    /// Path to write Nagios-compatible status file
    #[arg(
        long = "status-file",
        env = "PVE_SAN_STATUS_FILE",
        default_value = "/run/pve-san-fenced/status"
    )]
    status_file: String,

    /// Directory holding the QEMU PID files of the node's VMs
    #[arg(
        long = "qemu-pid-dir",
        env = "PVE_SAN_QEMU_PID_DIR",
        default_value = "/var/run/qemu-server"
    )]
    qemu_pid_dir: String,

    /// Root of the proc filesystem the daemon reads process states from
    #[arg(long, env = "PVE_SAN_PROC_ROOT", default_value = "/proc")]
    proc_root: String,

    /// Root of the sysfs filesystem the daemon reads the device-mapper
    /// topology from
    #[arg(long, env = "PVE_SAN_SYS_ROOT", default_value = "/sys")]
    sys_root: String,

    /// Maximum number of consecutive discovery failures before extending the
    /// retry interval with exponential backoff (0 = no backoff)
    #[arg(long, env = "PVE_SAN_DISCOVERY_MAX_RETRIES", default_value = "5")]
    discovery_max_retries: u64,

    /// Base delay in seconds for the exponential backoff extension
    #[arg(long, env = "PVE_SAN_DISCOVERY_BACKOFF_BASE", default_value = "1")]
    discovery_backoff_base: u64,

    /// Maximum additional backoff delay in seconds
    #[arg(long, env = "PVE_SAN_DISCOVERY_BACKOFF_MAX", default_value = "30")]
    discovery_backoff_max: u64,

    /// Record every poll's inputs and decisions to this directory (recording
    /// is off when the option is unset)
    #[arg(long, env = "PVE_SAN_RECORD_DIR")]
    record_dir: Option<String>,

    /// Size cap for the recording directory in megabytes (the default is 256)
    #[arg(long, env = "PVE_SAN_RECORD_MAX_MB", default_value = "256")]
    record_max_mb: u64,
}

/// The `--status` query: print the status file's headline and exit with the
/// Nagios exit code.
///
/// A daemon that writes the file with a non-default poll interval is judged
/// against the interval it recorded itself, so a slow node is not falsely
/// reported as stale by a querying process that uses its own default.
fn status_query(cli: &Cli) -> ! {
    let path = &cli.status_file;
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) => {
            println!("UNKNOWN - Failed to read status file '{path}': {e}");
            std::process::exit(3);
        }
    };

    // Prefer the daemon's own poll interval persisted in the status file
    // over the querying process's arguments, so that a daemon running with
    // a non-default interval is not falsely reported as outdated.
    let poll_interval = pve_san_fenced::status::StatusTracker::parse_poll_interval(&content)
        .unwrap_or(cli.poll_interval);

    // Check if file is outdated (modified time exceeds threshold)
    if let Ok(metadata) = std::fs::metadata(path) {
        if let Ok(modified) = metadata.modified() {
            if let Ok(elapsed) = modified.elapsed() {
                let threshold = std::cmp::max(30, 3 * poll_interval);
                if elapsed.as_secs() > threshold {
                    println!(
                        "UNKNOWN - Status file is outdated (last modified {} seconds ago)",
                        elapsed.as_secs()
                    );
                    std::process::exit(3);
                }
            }
        }
    }

    let trimmed = content.trim();
    if trimmed.is_empty() {
        println!("UNKNOWN - Status file is empty");
        std::process::exit(3);
    }
    if trimmed.starts_with("OK -") {
        println!("{trimmed}");
        std::process::exit(0);
    } else if trimmed.starts_with("WARNING -") {
        println!("{trimmed}");
        std::process::exit(1);
    } else if trimmed.starts_with("CRITICAL -") {
        println!("{trimmed}");
        std::process::exit(2);
    } else {
        println!("UNKNOWN - Badly formatted status file: {trimmed}");
        std::process::exit(3);
    }
}

fn exit_with_flush(code: i32) -> ! {
    pve_san_fenced::status::get_status_tracker().flush();
    std::process::exit(code);
}

fn config_error(msg: &str) -> ! {
    log::error!("{msg}");
    pve_san_fenced::status::get_status_tracker().set_issue(
        "config_error",
        pve_san_fenced::status::StatusLevel::Critical,
        msg.to_string(),
    );
    exit_with_flush(1)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Set default log level to info if not set
    if std::env::var("RUST_LOG").is_err() {
        std::env::set_var("RUST_LOG", "info");
    }
    env_logger::init();

    let cli = Cli::parse();

    // Validate the status file path: it must be absolute and its parent
    // directory must exist, so the daemon fails before it writes anything.
    let status_path = std::path::Path::new(&cli.status_file);
    if !status_path.is_absolute() {
        eprintln!(
            "Error: Status file path must be absolute: {}",
            cli.status_file
        );
        std::process::exit(1);
    }
    match status_path.parent() {
        Some(parent) if parent.is_dir() => {}
        _ => {
            eprintln!(
                "Error: Parent directory of status file does not exist: {}",
                status_path
                    .parent()
                    .map_or_else(String::new, |p| p.display().to_string())
            );
            std::process::exit(1);
        }
    }

    if cli.status {
        status_query(&cli);
    }

    let node_name = cli.node_name.clone();

    // Set the status file and the poll interval now, so every configuration
    // error below is reported in the status file before the daemon exits.
    pve_san_fenced::status::get_status_tracker().set_status_file(Some(cli.status_file.clone()));
    pve_san_fenced::status::get_status_tracker().set_poll_interval(cli.poll_interval);

    // The test fixtures are only safe with the test/dry-run modes: a
    // non-test run with them set would monitor generated data.
    if std::env::var("PVE_SAN_TEST_DATA_DIR").is_ok()
        && !cli.test_mode
        && std::env::var("PVE_SAN_FENCE_DRY_RUN").is_err()
    {
        config_error("PVE_SAN_TEST_DATA_DIR is set but daemon is not running in test/dry-run mode");
    }
    if std::env::var("PVE_SAN_SYS_PATH").is_ok()
        && !cli.test_mode
        && std::env::var("PVE_SAN_FENCE_DRY_RUN").is_err()
    {
        config_error("PVE_SAN_SYS_PATH is set but daemon is not running in test/dry-run mode");
    }

    if cli.poll_interval == 0 {
        config_error("poll-interval cannot be 0");
    }
    if cli.max_failures == 0 {
        config_error("max-failures cannot be 0");
    }
    if cli.discovery_interval == 0 {
        config_error("discovery-interval cannot be 0");
    }
    if node_name.contains('/') || node_name.contains('\\') || node_name.contains("..") {
        config_error(&format!("Invalid node name: {node_name}"));
    }

    let base_dir =
        std::env::var("PVE_SAN_SYS_NODES_DIR").unwrap_or_else(|_| "/etc/pve/nodes".to_string());
    let node_dir = std::path::Path::new(&base_dir).join(&node_name);
    if !node_dir.is_dir() {
        config_error(&format!(
            "Node directory '{}' does not exist under {base_dir}",
            node_dir.display()
        ));
    }

    log::info!("Starting PVE SAN fencing daemon on node: {node_name}");

    if let Err(e) = sysrq::validate_sysrq(&cli.sysrq_char) {
        config_error(&format!("Configuration error: {e}"));
    }

    // Validations passed, write the initial OK status
    pve_san_fenced::status::get_status_tracker().touch();

    // The recorder reads its header inputs from the CLI; the option struct
    // below moves several of those fields, so capture what the recorder needs
    // first.
    let record_dir = cli.record_dir.clone();
    let record_max_mb = cli.record_max_mb;
    let record_host = node_name.clone();
    let record_sysrq = cli.sysrq_char.clone();
    let record_test_mode = cli.test_mode;
    let record_core = CoreOptions {
        poll_interval_ms: cli.poll_interval.saturating_mul(1000),
        max_failures: cli.max_failures,
        kill_margin_ms: cli.kill_margin.saturating_mul(1000),
        kill_timeout_ms: cli.kill_timeout.saturating_mul(1000),
    };

    let options = pve_san_fenced::driver::DriverOptions {
        core: record_core.clone(),
        socket: cli.socket,
        node: node_name,
        pvesh_command: Some(cli.pvesh_command),
        discovery_interval: Duration::from_secs(cli.discovery_interval),
        host: HostPaths {
            sys_root: cli.sys_root.into(),
            proc_root: cli.proc_root.into(),
            dev_root: "/dev".into(),
            qemu_pid_dir: cli.qemu_pid_dir.into(),
        },
        sysrq_chars: cli.sysrq_char,
        mode: if cli.test_mode {
            FenceMode::Test
        } else {
            FenceMode::Live
        },
        // The polling timeout of the multipathd queries; the socket client is
        // synchronous and bounded, so a hung query never stalls the loop.
        op_timeout: Duration::from_secs(5),
        discovery_backoff: DiscoveryBackoff {
            max_retries: cli.discovery_max_retries as u32,
            base: Duration::from_secs(cli.discovery_backoff_base),
            max: Duration::from_secs(cli.discovery_backoff_max),
        },
    };

    // The recorder: start one when `--record-dir` is set, recording is off
    // when it is unset. A recorder failure (the directory cannot be created)
    // never stops the daemon: it logs the error, reports a WARNING issue and
    // runs without recording.
    let recording = record_dir.as_deref().and_then(|dir| {
        match start_recorder(
            dir,
            &record_host,
            &record_sysrq,
            record_test_mode,
            &record_core,
            record_max_mb,
        ) {
            Ok(file_recorder) => Some(file_recorder),
            Err(e) => {
                log::warn!("recording to {dir} failed: {e}; continuing without recording");
                pve_san_fenced::status::get_status_tracker().set_issue(
                    "recorder",
                    pve_san_fenced::status::StatusLevel::Warning,
                    format!("recording unavailable: {e}"),
                );
                None
            }
        }
    });
    if recording.is_some() {
        pve_san_fenced::status::get_status_tracker().set_recording_dir(record_dir);
    }

    let no_recorder = NoRecorder;
    let recorder: &dyn Recorder = match recording.as_ref() {
        Some(file_recorder) => file_recorder,
        None => &no_recorder,
    };

    run(options, recorder).await;
}

/// Starts the file recorder for `dir`: builds the run header (the format
/// version, the daemon's version and host, the decision options and the SysRq
/// characters) and opens the record directory with the size cap.
fn start_recorder(
    dir: &str,
    host: &str,
    sysrq_chars: &str,
    test_mode: bool,
    core: &CoreOptions,
    max_mb: u64,
) -> std::io::Result<pve_san_fenced::record::FileRecorder> {
    let header = pve_san_fenced::record::Header {
        format: pve_san_fenced::record::FORMAT_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        host: host.to_string(),
        options: core.clone(),
        sysrq_chars: sysrq_chars.to_string(),
        test_mode,
        start_wall: pve_san_fenced::record::wall_now_rfc3339(),
    };
    let max_bytes = max_mb.saturating_mul(1024 * 1024);
    pve_san_fenced::record::FileRecorder::start(std::path::Path::new(dir), max_bytes, header)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packaged service runs the daemon without `--node-name` and the
    /// default file only has `PVE_SAN_NODE_NAME` commented out, so the node
    /// name must keep falling back to the host name.
    #[test]
    fn node_name_defaults_to_hostname() {
        std::env::remove_var("PVE_SAN_NODE_NAME");
        let cli = Cli::try_parse_from(["pve-san-fenced"]).expect("parses without --node-name");
        assert_eq!(cli.node_name, default_node_name());
    }
}
