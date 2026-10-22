//! Command line of `pve-san-capture`.

use std::path::PathBuf;

use clap::{Parser, ValueEnum};

/// When the kill controller considers its trigger condition met.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum KillWhen {
    /// The map has no usable path left, or has vanished.
    Dead,
    /// The map stopped queueing I/O (`queueing` is `off`).
    QueueingOff,
}

/// Record multipathd, FC, QEMU, pvesh, LVM and journal data during an FC outage
#[derive(Parser, Debug)]
#[command(name = "pve-san-capture")]
#[command(author = "PVE SAN Fenced")]
#[command(version = "0.3.0")]
#[command(about = "Record SAN outage behaviour on a Proxmox VE test node", long_about = None)]
pub(crate) struct Cli {
    /// Label of this run; becomes part of the run directory name
    #[arg(long)]
    pub(crate) scenario: String,

    /// Directory in which the run directory is created
    #[arg(long, default_value = ".")]
    pub(crate) output_dir: PathBuf,

    /// Fast sampling interval in seconds
    #[arg(long, default_value_t = 1)]
    pub(crate) interval: u64,

    /// Slow sampling interval in seconds
    #[arg(long, default_value_t = 5)]
    pub(crate) slow_interval: u64,

    /// Per-probe timeout in seconds
    #[arg(long, default_value_t = 30)]
    pub(crate) probe_timeout: u64,

    /// PID to SIGKILL once the trigger condition of --kill-map is met
    #[arg(long)]
    pub(crate) kill_pid: Option<i32>,

    /// Multipath map name or WWID the kill trigger watches
    #[arg(long)]
    pub(crate) kill_map: Option<String>,

    /// Condition that triggers the kill
    #[arg(long, value_enum, default_value = "queueing-off")]
    pub(crate) kill_when: KillWhen,

    /// Seconds to wait between the trigger and the kill
    #[arg(long, default_value_t = 0)]
    pub(crate) kill_delay: u64,

    /// Stop once the outage has settled instead of waiting for SIGINT/SIGTERM
    #[arg(long)]
    pub(crate) stop_when_settled: bool,

    /// Do not anonymize the output (never commit such a run)
    #[arg(long)]
    pub(crate) raw: bool,

    /// multipathd socket
    #[arg(long, env = "PVE_SAN_SOCKET", default_value = libmultipath::DEFAULT_SOCKET)]
    pub(crate) socket: String,

    /// Name of this node in the Proxmox VE cluster
    #[arg(long, env = "PVE_SAN_NODE_NAME", default_value_t = default_node_name())]
    pub(crate) node_name: String,

    /// pvesh command (for testing)
    #[arg(long, env = "PVE_SAN_PVESH_COMMAND", default_value = "pvesh")]
    pub(crate) pvesh_command: String,

    /// vgs command (for testing)
    #[arg(long, env = "PVE_SAN_VGS_COMMAND", default_value = "vgs")]
    pub(crate) vgs_command: String,

    /// lvs command (for testing)
    #[arg(long, default_value = "lvs")]
    pub(crate) lvs_command: String,

    /// mpath-query command (for testing)
    #[arg(long, default_value = "mpath-query")]
    pub(crate) mpath_query_command: String,

    /// pve-san-query command (for testing)
    #[arg(long, default_value = "pve-san-query")]
    pub(crate) pve_san_query_command: String,

    /// journalctl command (for testing)
    #[arg(long, default_value = "journalctl")]
    pub(crate) journalctl_command: String,

    /// Directory with the QEMU PID files
    #[arg(
        long,
        env = "PVE_SAN_QEMU_PID_DIR",
        default_value = "/var/run/qemu-server"
    )]
    pub(crate) qemu_pid_dir: PathBuf,

    /// Root of the sysfs tree (for testing)
    #[arg(long, default_value = "/sys")]
    pub(crate) sys_root: PathBuf,

    /// Root of the procfs tree (for testing)
    #[arg(long, default_value = "/proc")]
    pub(crate) proc_root: PathBuf,
}

fn default_node_name() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "localhost".to_string())
}

/// Check the combinations of options that clap cannot express.
pub(crate) fn validate(cli: &Cli) -> Result<(), String> {
    if cli.scenario.is_empty()
        || !cli
            .scenario
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err("--scenario may only contain [A-Za-z0-9._-]".to_string());
    }
    if cli.interval == 0 {
        return Err("--interval must be at least 1".to_string());
    }
    if cli.slow_interval < cli.interval {
        return Err("--slow-interval must not be below --interval".to_string());
    }
    if cli.kill_pid.is_some() != cli.kill_map.is_some() {
        return Err("--kill-pid and --kill-map must be given together".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("pve-san-capture").chain(args.iter().copied())).unwrap()
    }

    #[test]
    fn kill_pid_without_kill_map_is_rejected() {
        let cli = parse(&["--scenario", "s", "--kill-pid", "5"]);
        assert!(validate(&cli).is_err());
    }

    #[test]
    fn kill_map_without_kill_pid_is_rejected() {
        let cli = parse(&["--scenario", "s", "--kill-map", "mpatha"]);
        assert!(validate(&cli).is_err());
    }

    #[test]
    fn scenario_with_path_separator_is_rejected() {
        let cli = parse(&["--scenario", "a/b"]);
        assert!(validate(&cli).is_err());
    }

    #[test]
    fn zero_interval_is_rejected() {
        let cli = parse(&["--scenario", "s", "--interval", "0"]);
        assert!(validate(&cli).is_err());
    }

    #[test]
    fn slow_interval_below_interval_is_rejected() {
        let cli = parse(&["--scenario", "s", "--interval", "5", "--slow-interval", "1"]);
        assert!(validate(&cli).is_err());
    }

    #[test]
    fn valid_kill_configuration_is_accepted() {
        let cli = parse(&[
            "--scenario",
            "all-fc",
            "--kill-pid",
            "5",
            "--kill-map",
            "mpatha",
            "--kill-when",
            "dead",
        ]);
        assert_eq!(validate(&cli), Ok(()));
        assert_eq!(cli.kill_when, KillWhen::Dead);
    }
}
