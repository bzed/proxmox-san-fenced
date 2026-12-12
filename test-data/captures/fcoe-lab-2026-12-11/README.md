# FCoE lab captures, 2026-12-11

Recorded with `pve-san-capture` on the lab described in
`lab/iscsi-multipath/README.md`, switched to the FCoE transport
(`switch-transport.sh fcoe`, section "FCoE transport"): software FCoE in
VN2VN mode over the two SAN networks, LIO `tcm_fc` on the target. Unlike
the iSCSI sets, the PVE node has real FC transport class sysfs
(`fc_host`, `fc_remote_ports`), so the FC samples of the capture are
filled, `dev_loss_tmo`/`fast_io_fail_tmo` apply to the rports and path
devices are removed after `dev_loss_tmo`. Every run passed the leak check.

Versions: Proxmox VE 9.3.1, kernel 7.0.14-32-pve, multipath-tools
0.11.1-2, lvm2 2.03.31-2+pmx1, qemu-server 9.2.24, fcoe-utils 1.0.34
(only its config files; the ports are created through libfcoe's
`create_vn2vn`). Target: Debian 13 LIO (kernel 6.12). multipath:
`polling_interval 5`, variant per run (`lab/iscsi-multipath/mpconf/`).

## Files added next to the `pve-san-capture` output

These come from `run-scenario.sh`, not from the tool, so they are **not
anonymized**; they only contain lab names, MACs and the WWPNs derived from
them (`20:00:<mac>`).

- `operator-actions.log`: host-side timestamps (UTC, ms) of every link cut
  and restore, the config variant, the VM PID, the capture start/stop and,
  for the `fenced` run, the daemon start and its status at stop.
- `fc-state.log`: fc_host port state, rport port state/roles and SCSI
  device state, sampled every second.
- `fc-sysfs.txt`: the `fc_host` and `fc_remote_ports` attributes at the
  start of the run.
- `capture-stdout.log`: stdout/stderr of `pve-san-capture`.

## Runs

Times are relative to the link cut (20 s after the capture start).

| run | variant | cut | what happened |
|---|---|---|---|
| `single-path` | `recommended` | target side, path A, 40 s | rport Blocked at +17 s (FIP VN2VN keep-alive timeout, the node keeps carrier), path failed at +22 s; link back at +40 s, rport Online at +42 s, path `active ready` at +64 s |
| `all-paths-initiator-side` | `recommended` | node side, both paths, 25 s | fc_host Linkdown and rports Blocked within 1 s (carrier loss), first path failed at +6 s, map dead at +7 s (queueing 60 s); links back at +25 s, rports Online at +26 s, both paths back at +45 s |
| `fenced-pr1-all-paths-kill-off` | `pr1` | target side, both paths, 180 s | rports Blocked at +15 s and +20 s, map dead and queueing (75 s) at +24 s; rports `Not Present` and `sdb`/`sda` removed at +96 s and +101 s (rport `dev_loss_tmo` 81 s: multipathd raised the configured 30 s, see below); queueing ended at about +99 s; `pve-san-fenced` (live mode) killed VM 100 at +104 s and reported CRITICAL at +110 s; links back at +180 s, rports and paths rediscovered, map recovered at +185 s |

In the `pr1` run the rports got `dev_loss_tmo 81` and `fast_io_fail_tmo 5`
although `pr1.conf` sets `dev_loss_tmo 30`: with `no_path_retry 15` and
`polling_interval 5` multipathd raises `dev_loss_tmo` so that the path
devices outlive the queueing. The `recommended` variant (`no_path_retry
12`) gave 66. The daemon's recording of the `pr1` run is in
`test-data/recordings/fcoe-lab-2026-12-11/`.
