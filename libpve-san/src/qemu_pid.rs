//! QEMU process identity for the fencer.
//!
//! A running VM is identified by its QEMU process: the PID from the QEMU
//! PID file, the process start time (to detect PID reuse) and the command
//! line (to verify the process really belongs to the VM).
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! This program is distributed in the hope that it will be useful,
//! but WITHOUT ANY WARRANTY; without even the implied warranty of
//! MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
//! GNU Affero General Public License for more details.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::protect::HostPaths;

/// The QEMU process backing a VM.
///
/// The start time (clock ticks since boot, field 22 of `/proc/<pid>/stat`)
/// identifies the process instance: a PID can be reused by a new process,
/// and only a process with the recorded start time is the VM's QEMU process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QemuProcess {
    /// The process ID of the QEMU process.
    pub pid: u32,
    /// The start time of the process in clock ticks since boot.
    pub start_time: u64,
}

/// Reads the QEMU process of the VM `vmid`.
///
/// The PID is read from `<qemu_pid_dir>/<vmid>.pid`, the start time is
/// field 22 of `<proc_root>/<pid>/stat`, and the command line
/// (`<proc_root>/<pid>/cmdline`, NUL-separated) must contain the consecutive
/// arguments `-id` and `<vmid>` — a stale or unrelated process is therefore
/// never mistaken for the VM's QEMU process.
pub fn read_qemu_process(paths: &HostPaths, vmid: u64) -> Result<QemuProcess, String> {
    let pid_path = paths.qemu_pid_dir.join(format!("{vmid}.pid"));
    let pid_text = std::fs::read_to_string(&pid_path)
        .map_err(|e| format!("Failed to read the PID file {}: {e}", pid_path.display()))?;
    let pid: u32 = pid_text
        .trim()
        .parse()
        .map_err(|e| format!("Invalid PID in {}: {e}", pid_path.display()))?;

    let proc_dir = paths.proc_root.join(pid.to_string());
    let stat = std::fs::read_to_string(proc_dir.join("stat"))
        .map_err(|_| format!("The QEMU process {pid} of VM {vmid} is not running"))?;
    let start_time = parse_start_time(&stat)
        .ok_or_else(|| format!("Could not parse the start time of process {pid}"))?;

    let cmdline = std::fs::read(proc_dir.join("cmdline"))
        .map_err(|_| format!("Failed to read the command line of process {pid}"))?;
    if !cmdline_has_vm_id(&cmdline, vmid) {
        return Err(format!(
            "Process {pid} is not the QEMU process of VM {vmid} (cmdline mismatch)"
        ));
    }

    Ok(QemuProcess { pid, start_time })
}

/// The process state character and the start time (clock ticks since boot)
/// of the process `pid`, read from `<proc_root>/<pid>/stat`.
///
/// `Ok(None)` means the process does not exist (no `<proc_root>/<pid>`
/// tree); any other read error is returned as `Err`. The state character and
/// the start time identify the process instance: field 3 of the stat line is
/// the state letter (`Z` marks a zombie), field 22 the start time.
pub fn proc_start_time(proc_root: &Path, pid: u32) -> io::Result<Option<(u64, char)>> {
    let stat = match std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) {
        Ok(stat) => stat,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    parse_stat(&stat)
        .map(|(state, start_time)| Some((start_time, state)))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unparsable stat"))
}

/// Field 22 of a `/proc/<pid>/stat` line: the process start time in clock
/// ticks since boot.
///
/// The command name (field 2) may contain spaces and parentheses, so the
/// fields are counted after the last `)`; field 22 is the 20th whitespace
/// separated token after the command name.
fn parse_start_time(stat: &str) -> Option<u64> {
    parse_stat(stat).map(|(_, start_time)| start_time)
}

/// The state character (field 3) and the start time (field 22) of a
/// `/proc/<pid>/stat` line; `None` when the line is malformed.
///
/// The command name (field 2) may contain spaces and parentheses, so the
/// fields are counted after the last `)`; the state is the first token
/// after the command name and the start time the 20th.
fn parse_stat(stat: &str) -> Option<(char, u64)> {
    let after_comm = stat.rfind(')').map(|pos| &stat[pos + 1..])?;
    let mut fields = after_comm.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // Field 3 (the process state) is token 0 after the command name, so
    // field 22 (the start time) is token 19; `next()` consumed token 0, so
    // the start time is 18 more tokens ahead.
    let start_time = fields.nth(18)?.parse().ok()?;
    Some((state, start_time))
}

/// Whether the NUL-separated command line contains the consecutive
/// arguments `-id` and the VM ID.
fn cmdline_has_vm_id(cmdline: &[u8], vmid: u64) -> bool {
    let args: Vec<&[u8]> = cmdline
        .split(|&byte| byte == 0)
        .filter(|arg| !arg.is_empty())
        .collect();
    args.windows(2)
        .any(|window| window[0] == b"-id" && window[1] == vmid.to_string().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_paths(root: &std::path::Path) -> HostPaths {
        HostPaths {
            sys_root: root.join("sys"),
            proc_root: root.join("proc"),
            dev_root: root.join("dev"),
            qemu_pid_dir: root.join("pids"),
        }
    }

    /// Writes a fake `/proc/<pid>` tree with the given state, start time and
    /// command-line arguments.
    fn write_proc(root: &std::path::Path, pid: u32, state: char, start_time: u64, args: &[&str]) {
        let dir = root.join("proc").join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        // Fields: 1 = pid, 2 = comm, 3 = state, 4..21 = placeholders,
        // 22 = start time (clock ticks since boot).
        let mut stat = format!("{pid} (qemu-system-x86_64) {state}");
        for _ in 4..22 {
            stat.push_str(" 0");
        }
        stat.push_str(&format!(
            " {start_time} 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n"
        ));
        std::fs::write(dir.join("stat"), stat).unwrap();
        let mut cmdline = Vec::new();
        for arg in args {
            cmdline.extend_from_slice(arg.as_bytes());
            cmdline.push(0);
        }
        std::fs::write(dir.join("cmdline"), cmdline).unwrap();
    }

    #[test]
    fn parses_start_time_after_command_name() {
        // Field 22 is the 20th token after the command name; the command
        // name itself may contain spaces and parentheses.
        let stat = "1234 (my (weird) proc) S 1 1234 1234 0 -1 1024 0 0 0 0 0 0 0 0 0 0 0 0 424242 0 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n";
        assert_eq!(parse_start_time(stat), Some(424242));
    }

    #[test]
    fn start_time_of_missing_command_name_is_none() {
        assert_eq!(parse_start_time("garbage without parens"), None);
    }

    #[test]
    fn cmdline_must_contain_id_and_vmid() {
        assert!(cmdline_has_vm_id(b"-id\x00100\x00kvm\x00", 100));
        assert!(!cmdline_has_vm_id(b"-id\x00999\x00kvm\x00", 100));
        assert!(!cmdline_has_vm_id(b"sleep\x00600\x00", 100));
        // The arguments must be consecutive, not merely present.
        assert!(!cmdline_has_vm_id(b"-id\x00-name\x00100\x00", 100));
    }

    #[test]
    fn reads_process_from_pid_file_and_proc_tree() {
        let root = std::env::temp_dir().join(format!("qemu-pid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pids")).unwrap();
        write_proc(&root, 4242, 'S', 999, &["-id", "100", "kvm"]);
        std::fs::write(root.join("pids/100.pid"), "4242\n").unwrap();

        let process = read_qemu_process(&host_paths(&root), 100).unwrap();
        assert_eq!(
            process,
            QemuProcess {
                pid: 4242,
                start_time: 999
            }
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_pid_file_is_an_error() {
        let root =
            std::env::temp_dir().join(format!("qemu-pid-test-missing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pids")).unwrap();

        let err = read_qemu_process(&host_paths(&root), 100).unwrap_err();
        assert!(err.contains("PID file"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn wrong_cmdline_is_not_the_vm_process() {
        let root =
            std::env::temp_dir().join(format!("qemu-pid-test-cmdline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pids")).unwrap();
        write_proc(&root, 4242, 'S', 999, &["sleep", "600"]);
        std::fs::write(root.join("pids/100.pid"), "4242\n").unwrap();

        let err = read_qemu_process(&host_paths(&root), 100).unwrap_err();
        assert!(err.contains("100"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dead_process_is_an_error() {
        let root = std::env::temp_dir().join(format!("qemu-pid-test-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("pids")).unwrap();
        std::fs::write(root.join("pids/100.pid"), "4242\n").unwrap();

        // No /proc/4242 tree at all: the process is not running.
        let err = read_qemu_process(&host_paths(&root), 100).unwrap_err();
        assert!(err.contains("not running"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&root);
    }
}
