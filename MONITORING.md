# Monitoring pve-san-fenced

The `pve-san-fenced` daemon maintains a status file to communicate its internal health and the state of monitored SAN storage paths. Monitoring tools (such as Nagios, Icinga, Zabbix, or Prometheus) can inspect this status file to raise alerts or trigger reboots.

---

## The Status Check Interface

The fencer daemon writes its status to a text file (default: `/run/pve-san-fenced/status`).
You can query this status and receive Nagios-compatible exit codes and health descriptions by running:

```bash
pve-san-fenced --status
```

While recording is active, the status line also carries the recording directory and the recorder's last error: `OK - Daemon is running normally (poll_interval=5s) (recording=/var/lib/pve-san-fenced/recordings)`. A write error adds `recorder_error=<message>` inside the same group.

### Exit Code Mapping
The status check exits with one of the following standard Nagios/Icinga codes:

| Exit Code | Status | Description |
|---|---|---|
| **0** | **OK** | The daemon is running normally and all monitored storage paths are healthy. |
| **1** | **WARNING** | Non-critical conditions need attention (e.g. a dead map without protected VMs, unprotected VM disks, multipath config findings, discovery failures, or a recording error). |
| **2** | **CRITICAL** | Critical health issues. A monitored map is dead (its VMs were killed and the SysRq escalation may have run), `multipathd` is unreachable (fencing evaluation paused), the multipath config queues I/O forever, or a startup configuration validation failed. |
| **3** | **UNKNOWN** | Status file is missing, empty, badly formatted, or outdated (indicating the daemon has crashed or hung). |

---

## Status Messages, Reasons & Solutions

### 1. OK - Daemon is running normally
* **Meaning**: Storage paths are healthy, VM discovery is up to date, and the daemon is active.
* **Troubleshooting**: No action required.

---

### 2. UNKNOWN - Status file is outdated (last modified X seconds ago)
* **Meaning**: The daemon has stopped updating the status file. Outdated check threshold is `max(30, 3 * poll_interval)` seconds (default 30 seconds).
* **Possible Reasons**:
  * The `pve-san-fenced` service is stopped.
  * The daemon crashed due to an unhandled panic.
  * The daemon is hung (e.g. blocked on a synchronous system call or lockup).
* **Solutions**:
  1. Check if the service is running:
     ```bash
     systemctl status pve-san-fenced
     ```
  2. Inspect the service logs:
     ```bash
     journalctl -u pve-san-fenced -n 50
     ```
  3. Restart the service:
     ```bash
     systemctl restart pve-san-fenced
     ```

---

### 3. WARNING - Discovery failed: <error>
* **Meaning**: The daemon could not refresh the list of protected VMs and the maps they use. The last successful discovery keeps being used for the fencing decisions; the daemon retries with the normal discovery interval and slows down with exponential backoff after `PVE_SAN_DISCOVERY_MAX_RETRIES` consecutive failures (the issue then changes to `Discovery backing off for N seconds`).
* **Possible Reasons**:
  * The Proxmox VE cluster API (`pvesh`) is unreachable, locked or slow.
  * The VM or storage configuration files under `/etc/pve` are unreadable.
  * A storage configuration the discovery needs is missing.
* **Solutions**:
  1. Check the daemon log for the discovery error:
     ```bash
     journalctl -u pve-san-fenced | grep -i discovery
     ```
  2. Verify that the Proxmox VE cluster API is responsive:
     ```bash
     pvesh get /nodes/localhost/qemu --output-format json
     ```
  3. The issue clears automatically once a discovery run succeeds.

---

### 4. WARNING - map <name> dead, no protected VMs
* **Meaning**: A monitored multipath map lost all its paths, but no running VM uses it (or none of its VMs could be resolved to a running process), so no kill and no escalation happens. The daemon re-checks the map every poll; the warning clears when the map reports an active path again or a discovery resolves a protected VM on it (then the kill/escalation fires).
* **Possible Reasons**:
  * Storage controller (Fibre Channel/iSCSI target) port flap or offline event.
  * Fiber optic cable or switch port failures.
  * Storage array controller reboot/takeover.
* **Solutions**:
  1. Inspect the multipath configuration and paths state:
     ```bash
     multipath -ll
     ```
  2. Inspect kernel storage connection logs:
     ```bash
     dmesg -T | grep -E "sd|lpfc|qla|iscsi|multipath"
     ```
  3. Investigate SAN switches and storage controller health.

---

### 5. WARNING / CRITICAL - map <name>: <findings>
* **Meaning**: The daemon read the merged `multipathd` config and found settings that do not match the fencing recommendations for an actively used map. The findings are advisory: the fencing action itself comes from the runtime state. A CRITICAL level means the map queues I/O forever (`queues forever, node reset on failure`): no kill can succeed on it, so the fencing action is the SysRq reset after the debounce.
* **Possible Reasons**:
  * `no_path_retry fail` or `0`: the VMs get I/O errors before they are killed.
  * `no_path_retry queue` configured but not active yet (the runtime shows a different state, the config was not reloaded).
  * CRITICAL, FC: `fast_io_fail_tmo is off on <rports>`: the paths never fail while the link is down and nothing is fenced until `dev_loss_tmo` expires. `off` is configured, or the value is not below the effective `dev_loss_tmo` and `multipathd` switched it off (the message says so). Set `fast_io_fail_tmo 5`.
  * CRITICAL, iSCSI: `recovery_tmo is off on <sessions>`: the paths never fail while the target is unreachable.
  * WARNING, iSCSI: `recovery_tmo <n>s on <sessions>: paths fail late` (above 30 s), or `iSCSI NOP-Out disabled on <sessions>` (`ping_tmo` or `recv_tmo` 0): slow path failure detection.
  * WARNING, other transports: `fast_io_fail_tmo` missing or not numeric, or not below the effective `dev_loss_tmo`.
  * WARNING, FC: `dev_loss_tmo is infinity on <rports>`: the dead path devices are never removed and stay behind for LVM and other device scans (fencing itself still works while `fast_io_fail_tmo` is active). Set a finite `dev_loss_tmo` or leave it unset; some hwtable entries use infinity, override them in the `devices` section. Not reported when `no_path_retry queue` makes `multipathd` set it.
  * `queue_without_daemon yes`: the kernel queues I/O forever if `multipathd` dies.
* **Solutions**:
  1. Edit `/etc/multipath.conf` and update the `defaults` or `devices` section as described in the README's "Recommended Multipath Configuration".
  2. Reload `multipathd` to apply:
     ```bash
     systemctl reload multipathd
     ```
  3. The issue clears automatically once the settings are corrected in `multipathd`.
* **Note**: The daemon never refuses to start because of a config value (a stopped daemon fences nothing); the findings are continuous per-map status issues. When a map loses all its paths the daemon keeps the config it read before.

---

### 6. CRITICAL - multipathd unreachable (fencing evaluation paused)
* **Meaning**: The daemon cannot talk to `multipathd` (connection refused/timeout) or cannot parse its response (invalid JSON, binary garbage, unsupported schema). No new fencing decisions are made from the map data while this condition persists, because decisions must never be based on broken multipathd data. Storage path states are unknown at this time. (Maps that were already Failing when `multipathd` stopped answering still reach their config-based kill deadline: the kill and the liveness checks do not need `multipathd`.)
* **Possible Reasons**:
  * `multipathd` is stopped, hung, or restarting.
  * The multipathd socket is unreachable or another daemon is listening.
  * A multipathd version with incompatible `show maps json` output.
* **Solutions**:
  1. Check `multipathd` health:
     ```bash
     systemctl status multipathd
     multipathd show maps json
     ```
  2. Restart `multipathd` if it is hung:
     ```bash
     systemctl restart multipathd
     ```
  3. The status clears automatically on the next successful query.

---

### 7. CRITICAL - map <name> dead, VMs <ids> killed
* **Meaning**: A monitored multipath map lost all its paths and the daemon fenced the affected VMs: the QEMU processes of the protected VMs on that map (and any member of a spanned group) were SIGKILLed, guarded by the process start time against PID reuse. The daemon verifies every killed process is gone; if one stays alive (or a zombie) after the kill timeout, or the map queues I/O forever, the fencing escalates to the SysRq reset. The status stays CRITICAL until the map reports an active path again, or until the map disappears from `multipathd` after the fencing (an unused map is flushed once its last path device is removed): the daemon then forgets the map, clears the issue and logs `map <name> vanished from multipathd after fencing; forgetting it`.
* **Possible Reasons**:
  * Total connection loss to the storage array (e.g. host-bus adapter failure, storage target failure, or SAN fabric disruption).
* **Solutions**:
  1. Inspect the daemon log to identify the failing map and the killed VMs:
     ```bash
     journalctl -u pve-san-fenced
     ```
  2. Resolve the underlying hardware/network connectivity issue; Proxmox VE then restarts the killed VMs on healthy storage (HA-managed VMs via the HA manager).

---

## General Debugging & Diagnostics

### Run in Debug/Verbose Mode
To output detailed discovery logs and state evaluations, set the log level with `RUST_LOG=debug`:

```bash
# Run manually to inspect output
RUST_LOG=debug pve-san-fenced --node-name $(hostname)
```

### Inspect the Status File Directly
To check the status raw content without using the CLI status tool:

```bash
cat /run/pve-san-fenced/status
```

### Verify Status Configuration
Ensure that `/lib/systemd/system/pve-san-fenced.service` has the correct `RuntimeDirectory` configuration so that `/run/pve-san-fenced/` exists and has the correct permissions:

```ini
[Service]
RuntimeDirectory=pve-san-fenced
```
