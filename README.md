# pve-san-fenced

[![Proxmox](https://img.shields.io/badge/Proxmox-E57000?style=for-the-badge&logo=proxmox&logoColor=white)](https://proxmox.com/)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/bzed/proxmox-san-fenced)
[![Debian Package](https://github.com/bzed/proxmox-san-fenced/actions/workflows/build-debian-package.yml/badge.svg?branch=main)](https://github.com/bzed/proxmox-san-fenced/actions/workflows/build-debian-package.yml)
[![Coverage Workflow](https://github.com/bzed/proxmox-san-fenced/actions/workflows/coverage.yml/badge.svg?branch=main)](https://github.com/bzed/proxmox-san-fenced/actions/workflows/coverage.yml)
[![codecov](https://codecov.io/gh/bzed/proxmox-san-fenced/branch/main/graph/badge.svg)](https://codecov.io/gh/bzed/proxmox-san-fenced)
[![License: AGPL v3](https://img.shields.io/badge/License-AGPL_v3-blue.svg)](https://www.gnu.org/licenses/agpl-3.0)

A SAN fencing daemon for Proxmox VE (PVE) that fences at the smallest possible scope: when the multipath device a running VM's disk lives on loses all paths, the daemon SIGKILLs exactly that VM's QEMU processes, and only escalates to a node-wide SysRq reset when the kill could not be verified. This prevents split-brain scenarios and storage corruption without taking down the VMs on healthy storage.

## Project Structure

The project consists of the following components:

- **`pve-san-fenced` (Daemon)**: The main background service that continuously monitors multipath maps in use by running VMs on the Proxmox VE node. When a map's paths stay down, it SIGKILLs the QEMU processes of exactly the VMs whose disks live on that map, verifies that they are gone, and only escalates to the Linux SysRq reset (`/proc/sysrq-trigger`) when the kill could not be verified or the map queues I/O forever.
- **`libmultipath` (Library)**: A Rust library that communicates with `multipathd` via its abstract namespace Unix socket using the protocol defined by `libmpathcmd`.
- **`libpve-san` (Library)**: A Rust library that queries Proxmox VE VM configurations (either directly from local files or via `pvesh`), resolves each VM's disks to multipath maps through the PVE storage configuration and `/sys/block` sysfs traversal, and returns structured info.
- **`libsan-anonymize` (Library)**: A Rust library that replaces real SAN identifiers (WWIDs, WWNs, node/VM/storage/volume-group names, MACs, UUIDs, IPs, SCSI vendor/product/revision, tags) by placeholders in the style of `test-data/`, shared by the capture and replay tools.
- **`pve-san-query` (Tool)**: A CLI tool to inspect the local Proxmox node's VM storage mappings in JSON format.
- **`mpath-query` (Tool)**: A CLI tool that queries `multipathd` using commands like `show maps json` or `show config`.
- **`pve-san-capture` (Tool)**: A test-node tool that records multipathd, FC, QEMU, pvesh, LVM and journal data during an externally cut FC outage (optionally killing one named PID) and writes anonymized files suitable for `test-data/`.
- **`pve-san-replay` (Tool)**: A CLI tool that replays the decision recordings of `--record-dir` through a fresh decision core, exports an anonymized recording for `test-data/`, and converts `pve-san-capture` runs into the same record format.
- **`mpath-mockd` (Mock Tool)**: A mock socket daemon used in tests to simulate `multipathd` behaviour.
- **`pvesh-mock` (Mock Tool)**: A mock executable used in tests to simulate `pvesh` output.

## How it Works

1. **Discovery Phase**: On startup and at configurable intervals (default: 60 seconds), `pve-san-fenced` queries running VMs using `libpve-san` and discovers which multipath maps are actively used. Multipath devices are identified through the `multipathd show maps json` output, so any naming scheme works: WWID names (`user_friendly_names no`), friendly `mpathN` names, and user aliases. When multipathd is unreachable, detection falls back to the `mpath-` device-mapper UUID prefix and finally to the legacy `mpath` name prefix. A loud warning is logged when running VMs exist but no multipath devices can be resolved, since the fencer would not protect anything in that state.
2. **Monitoring Phase**: At regular intervals (default: 5 seconds), it queries `multipathd` for the path state of every multipath map and tracks the health of each map.
3. **Fencing Mechanism**: When all paths of a map used by protected VMs are down and multipathd stopped queueing I/O for it for the kill margin (default: 5 s), the daemon kills the affected VMs (SIGKILL to their QEMU processes, guarded by the process start time against PID reuse) and verifies that every killed process is gone. If a killed VM is still alive (or a zombie) after the kill timeout (default: 30 s), or the map queues I/O forever, the fencing escalates to the kernel SysRq reset (default sequence `s,b`: sync followed by reboot) written to `/proc/sysrq-trigger`. A dead map without protected VMs only raises a WARNING.
4. **Status & Monitoring Reporting**: The daemon periodically aggregates its warning and error states (e.g. discovery failures, config recommendation warnings, path failures) into a Nagios-compatible status file (default: `/run/pve-san-fenced/status`).

### Which VMs are protected

Only VMs whose disks live on **thick LVM volume groups on top of multipath
devices** are protected: a disk qualifies when its PVE storage has type
`lvm`, and the device-mapper name derived from its `<storage>:<volume>` spec
resolves through `/sys/block` to one or more multipath maps. A protected VM
is killed when any map of any of its disks dies (or any member of a spanned
group, one VG over several LUNs). Disks on other storage (local, NFS, ...)
don't matter.

Everything else is reported, never killed:

- An LVM-thin storage on multipath: WARNING "VM X disk Y on LVM-thin
  storage ... not protected". A thin pool cannot be shared, so PVE could not
  restart the VM elsewhere anyway.
- Any other use of a multipath device by a VM (a raw `/dev/mapper/...` or
  `/dev/disk/by-id/...` disk, a directory storage on a filesystem on
  multipath): WARNING "not protected".
- A storage ID that is not found, or an `lvm` storage whose VG has no
  multipath underneath: not a SAN disk, no issue.
- ZFS pools on multipath cannot be resolved from sysfs or the proc mount
  table, so disks on them are not reported either.

## Recommended Multipath Configuration

For the fencing daemon to operate safely and reliably, `multipathd` must
queue I/O for a bounded time when all paths are down and then fail it, so
the killed QEMU processes can exit. The recommendation belongs in a
`devices` entry for your array's vendor/product, not in `defaults`: a
built-in hwtable entry beats `defaults` (the lab's `LIO-ORG` hwtable entry
sets `no_path_retry 12`, and a `defaults` value would be silently
overruled). Put per-array settings in the same `devices` entry or in
`overrides`:

```text
defaults {
    # Fast detection configuration
    polling_interval 5
    fast_io_fail_tmo 5
}
devices {
    device {
        vendor  "<array vendor>"
        product "<array product>"
        no_path_retry 12    # queue 60s, then fail I/O
        # dev_loss_tmo: leave unset, multipathd raises it above the queue time
    }
}
```

- **`polling_interval 5`**: Aligns multipathd's path checking interval with
  the fencing daemon's poll interval.
- **`fast_io_fail_tmo 5`**: Fails the paths of a dead FC link after 5 s
  instead of waiting for `dev_loss_tmo`. It must stay active (a low number,
  the multipathd default is 5): with `off`, or with a value that is not
  below the effective `dev_loss_tmo` (multipathd then switches it off), the
  paths never fail while the link is down and nothing is fenced until
  `dev_loss_tmo` expires. The daemon reports this as CRITICAL for the map.
- **`no_path_retry 12`**: Keeps I/O queued when all paths are lost for a
  bounded period (12 retries × 5 s polling interval = 60 s), then fails it
  so the killed QEMU processes can exit and PVE can restart the VMs
  elsewhere. It is **highly recommended** to use a numeric value instead of
  `"queue"`: `queue` instructs the kernel to queue indefinitely, which no
  kill can survive — the daemon then escalates to the SysRq reset after the
  debounce. `fail` or `0` is supported, but the VMs get I/O errors before
  they are killed (WARNING).
- **`dev_loss_tmo`**: Leave it unset. multipathd raises it itself so the
  path devices outlive the queueing (with a numeric `no_path_retry` N it is
  at least `t + t/60 + 5` seconds, `t` = N × `polling_interval`; 66 s for
  `no_path_retry 12`), and some built-in hwtable entries use `infinity`.
  A finite value is not judged. `infinity` is a WARNING on FC: fencing
  still works as long as `fast_io_fail_tmo` is active (the paths fail
  through it), but the dead path devices are never removed and stay behind
  for LVM and other device scans. Set a finite value (or leave it unset) if
  your array's hwtable entry uses `infinity`. Not reported when
  `no_path_retry queue` makes multipathd set it.
- **iSCSI**: there is no `dev_loss_tmo`. Paths fail after the NOP-Out probe
  (`node.conn[0].timeo.noop_out_interval` and `noop_out_timeout`, 5 s each
  by default) and the session `recovery_tmo` (multipathd sets it from
  `fast_io_fail_tmo`). A disabled NOP-Out (`ping_tmo` or `recv_tmo` 0) and a
  `recovery_tmo` above 30 s are WARNINGs, `recovery_tmo` off is CRITICAL.
- **`queue_without_daemon`**: Do not set it to `yes`: the kernel would
  queue I/O forever if multipathd dies (WARNING).

The `pve-san-fenced` daemon automatically and continuously inspects these
settings for actively used multipath devices and reports the findings per
map (`map <name>: ...`) in its status output while they do not match the
recommendations. The values are read per map and change at runtime, so a
finding never stops the daemon: a stopped daemon fences nothing. The
transport (FC `rport-*` or iSCSI `session<N>`) and the sysfs timeouts of
the rports and sessions are read from the path devices of the map; when a
map has lost all its paths the daemon keeps the config it had before.

A map that was fenced (or escalated) and then disappears from multipathd
(an unused map is flushed once its last path device is gone) is forgotten:
its CRITICAL status issue is cleared and a warning is logged.

## Installation & Configuration

### Debian Package Build

The project includes standard Debian packaging (`debian/` directory). To build the package:

```bash
# Clean up target and temporary build files
./debian/rules clean

# Build the Debian package
dpkg-buildpackage -us -uc -b
```

During the package build, a current stable Rust toolchain is downloaded and installed locally via `rustup` within `.cargo_home/` and `.rustup_home/` directories.

### Systemd Integration

The Debian package installs `pve-san-fenced` as a systemd service that depends on `multipathd.service`:

- Systemd Unit: `pve-san-fenced.service`
- Config File: `/etc/default/pve-san-fenced`

Configuration options can be customized in `/etc/default/pve-san-fenced`:

- `PVE_SAN_POLL_INTERVAL`: Check interval in seconds (default: 5).
- `PVE_SAN_DISCOVERY_INTERVAL`: Discovery rescanning interval in seconds (default: 60).
- `PVE_SAN_MAX_FAILURES`: Number of consecutive failures before fencing (default: 6).
- `PVE_SAN_KILL_MARGIN`: Seconds a map must have stopped queueing I/O before its VMs are killed (default: 5).
- `PVE_SAN_KILL_TIMEOUT`: Seconds a killed VM may stay alive before the fencing escalates to the SysRq reset (default: 30).
- `PVE_SAN_SOCKET`: Path to the `multipathd` Unix socket (default: `@/org/kernel/linux/storage/multipathd`). Supports both abstract namespace sockets (prefixed with `@`) and standard Unix domain socket files.
- `PVE_SAN_NODE_NAME`: The name of the local Proxmox VE node (default: the system hostname; must exist under `PVE_SAN_SYS_NODES_DIR`).
- `PVE_SAN_SYSRQ_CHAR`: Comma-separated list of SysRq characters to send sequentially (default: `s,b` for sync followed by reboot. A sync `'s'` causes a 1-second sleep). `'b'` (reboot) and `'o'` (poweroff) are terminal characters; a configured poweroff is never followed by a fallback reboot.
- `PVE_SAN_TEST_MODE`: Run in test mode. Fencing decisions are logged ("would kill ...", "would escalate ...") but no process is signalled and no SysRq character is written, and the daemon stays running (default: empty).
- `PVE_SAN_FENCE_DRY_RUN`: If set, `trigger_fencing` is called on a fencing decision, but instead of writing to SysRq the daemon logs the decision, flushes the status file, and exits with code 0. Unlike `PVE_SAN_TEST_MODE`, the daemon does not continue running. Use this for one-shot integration tests; use `PVE_SAN_TEST_MODE` for long-running validation (default: empty).
- `PVE_SAN_STATUS_FILE`: Path to write the Nagios-compatible status file (default: `/run/pve-san-fenced/status`).
- `PVE_SAN_QEMU_PID_DIR`: Directory holding the QEMU PID files of the node's VMs (default: `/var/run/qemu-server`).
- `PVE_SAN_PROC_ROOT`: Root of the proc filesystem the daemon reads process states from (default: `/proc`).
- `PVE_SAN_SYS_ROOT`: Root of the sysfs filesystem the daemon reads the device-mapper topology from (default: `/sys`).
- `PVE_SAN_DISCOVERY_MAX_RETRIES`: Maximum consecutive discovery failures before extending the retry interval with exponential backoff; 0 disables backoff (default: 5).
- `PVE_SAN_DISCOVERY_BACKOFF_BASE`: Base delay in seconds for the exponential backoff extension (default: 1).
- `PVE_SAN_DISCOVERY_BACKOFF_MAX`: Maximum additional backoff delay in seconds (default: 30).
- `PVE_SAN_FENCE_REBOOT_TIMEOUT`: Seconds to wait after sending the terminal SysRq character (`'b'` or `'o'`) before retrying it (default: 10).
- `PVE_SAN_MAX_RESPONSE_SIZE`: Maximum size in bytes of a multipathd JSON response (default: 33554432, i.e. 32 MB, matching the multipathd reply limit of the transport).
- `PVE_SAN_SYS_NODES_DIR`: Directory containing Proxmox VE node subdirectories, used to validate the node name at startup (default: `/etc/pve/nodes`).
- `PVE_SAN_SYS_PATH`: Test-only override for the sysfs root directory (default: `/sys`). The daemon refuses to start when this is set outside of test/dry-run mode.
- `PVE_SAN_RECORD_DIR`: Directory to record every poll's inputs and the decisions derived from them into; recording is off when unset (see [Recording](#recording)).
- `PVE_SAN_RECORD_MAX_MB`: Hard size cap for the recording directory in megabytes (default: 256).

### Nagios Monitoring Integration

The daemon provides a Nagios-compatible health-check mechanism. You can query the current daemon health by running the daemon executable in status-query mode:

```bash
pve-san-fenced --status [--status-file /run/pve-san-fenced/status]
```

The status query exits with the corresponding Nagios-compliant exit codes:
- `0` (OK): The daemon is running normally and all monitored maps are healthy.
- `1` (WARNING): Non-critical conditions need attention (e.g. a dead map without protected VMs, unprotected VM disks, multipath config findings, discovery failures, or a recording error).
- `2` (CRITICAL): A monitored map is dead (its VMs were killed and the SysRq escalation may have run), `multipathd` is unreachable (fencing evaluation paused), or the multipath config queues I/O forever.
- `3` (UNKNOWN): Status file missing, unreadable, or invalid.

## Capturing test data

`pve-san-capture` records what multipathd, the FC transport, LVM and QEMU do during a SAN outage on a test node. Start it as root, cut FC from outside, and stop it with Ctrl-C (or use `--stop-when-settled`):

```
pve-san-capture --scenario all-fc --stop-when-settled
```

All output is anonymized and checked for leaks; see `man pve-san-capture` for the scenarios, the output layout and the exit codes. Never commit a run made with `--raw`.

No FC SAN at hand? `lab/iscsi-multipath/` builds a reproducible libvirt lab (a LIO iSCSI target with two paths, a Proxmox VE node with dm-multipath, LVM and a test VM with a write load) and scripts the capture scenarios; see its README.

## Recording

`pve-san-fenced` can record every poll's inputs (the raw `show maps json` and `show config local` replies, the discovery and PID-directory results) and the decisions derived from them into a JSON Lines tree, so an incident can be analysed and replayed through the decision core afterwards:

```bash
pve-san-fenced --record-dir /var/lib/pve-san-fenced/recordings
```

- The record directory is created with mode 0700 and the record files with mode 0600 (records contain VM names, WWIDs and host names).
- Records go into `<dir>/rolling/segment-<wall>.jsonl`; segments are closed at 8 MiB or after one hour, and while every map is healthy only the segments covering the last 30 minutes are kept.
- A map losing all usable paths, multipathd not answering, a critical map or `multipathd` issue or an escalation starts an incident: the rolling history moves into `<dir>/incident-<wall>/` and writing continues there until every map has been healthy for 10 minutes.
- `--record-max-mb` (default 256) caps the total recording size: the oldest incidents are deleted first (only while a newer one remains), then the rolling history is cut; the newest incident is never deleted, and when even that does not fit, recording stops with a WARNING status issue.
- Recording never delays a poll or a fence: the records are handed to a dedicated writer thread over a bounded channel, and a failed write only costs records, never a decision. The status file reports the recording directory and the last recording error.

`pve-san-replay` (see its man page) reads such recordings back, replays them through the decision core to check for differences, anonymizes them for sharing and converts `pve-san-capture` runs into the same format.

## Development and Testing

The codebase has extensive integration tests covering daemon logic, multipath socket interactions, binary garbage, and error conditions.

To run the test suite locally:

```bash
cargo test --workspace
```

## License

This project is licensed under the GNU Affero General Public License (AGPL) version 3 or later. See [LICENSE](LICENSE) for the full text.
