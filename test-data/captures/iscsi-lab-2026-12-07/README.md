# iSCSI lab captures, 2026-12-07

Recorded with `pve-san-capture` (workspace at `f690c4a` plus the fixes made
during this session: per-source slow sampling, zombie vs. gone in
`kill.json`, time-sorted summary, anonymizer fixes) on the lab described in
`lab/iscsi-multipath/README.md`, using `run-scenario.sh`. All fifteen runs used the same binary.
Every run passed the leak check. Fast sampling (`show maps json`, QEMU
`/proc/<pid>/stat`) never stalled by more than 1.01 s.

Versions: Proxmox VE 9.3.1, kernel 7.0.14-32-pve, multipath-tools 0.11.1-2,
lvm2 2.03.31-2+pmx1, qemu-server 9.2.24. Target: Debian 13 LIO (kernel 6.12).
iSCSI: `replacement_timeout 5`, `noop_out_interval 5`, `noop_out_timeout 5`.
multipath: `polling_interval 5`, the `no_path_retry` variant per run in a
`devices` entry for `LIO-ORG` (see `lab/iscsi-multipath/mpconf/`). No run sets device
timeouts in `multipath.conf`. The built-in default `fast_io_fail_tmo 5` is
active, and multipathd applies it to iSCSI as the session `recovery_tmo`;
it ignores `dev_loss_tmo` on iSCSI. LVM only sees `/dev/mapper/mpatha`:
`global_filter` rejects `/dev/sd.*`, and the only PV is the multipath map.

This is iSCSI lab data, not FC data. The maintainer added it to
`test-data/`: iSCSI multipath shows the same failure behaviour as FC.
Where it differs, mainly because path devices are never removed, see
"Differences from FC" below.

## Files added next to the `pve-san-capture` output

These come from `run-scenario.sh`, not from the tool, so they are **not
anonymized**. They only contain lab names and addresses: `pve-node`,
`san-target`, the `iqn.2026-12.lab.pvesan:*` IQNs and `10.150.x.x`.

- `operator-actions.log`: host-side timestamps (UTC, ms) of every link cut
  and restore, the config variant, the VM PID and the capture start/stop.
- `iscsi-sessions.log`: iSCSI session state and SCSI device state, sampled
  every second (the tool only knows FC sysfs).
- `iscsiadm-session-P3.txt`: `iscsiadm -m session -P 3` at the end of the run.
- `capture-stdout.log`: stdout/stderr of `pve-san-capture`.

## Runs

`t` is relative to the capture start. Link cuts happen at t=20 s.

| run | config | what happened |
|---|---|---|
| `single-path` | 12 | path A cut 20–60 s: one path failed at 35 s, back at 86 s (iscsid reconnects with a delay) |
| `all-paths-recover` | 12 | both cut 20–45 s: dead at 35.5 s, countdown from `60 sec` at 36.5 s, first path back at 54.5 s (`43 sec` left), second at 85.5 s |
| `all-paths-kill-off` | 12 | both cut 20–200 s: dead at 35 s, `61 sec` countdown, `off` at 96.4 s, SIGKILL at once; QEMU zombie at once, gone 0.5 s later; paths back at 237 s |
| `all-paths-initiator-side` | 12 | both cut on the PVE NICs (carrier loss) 20–45 s: detection at 35.4 s, the same as a target-side cut; both paths back at 81.4 s (`16 sec` left), later than with a target-side cut |
| `queue-kill-dead` | queue | both cut 20–150 s: dead at 35 s, `queueing` stays `on`, SIGKILL at 45 s; **QEMU is a zombie from 46 s until the paths return at 190 s** |
| `fail-all-paths` | fail | both cut 20–60 s: dead at 35.7 s, `queueing` `off` throughout, first path back at 80.7 s |
| `paths-sequential` | 12 | A cut at 20 s (failed 32.9 s), B cut at 40 s (dead and `61 sec` at 52.9 s), B back at 60 s (path at 68.9 s), A back at 80 s (path at 88.9 s) |
| `unset-all-paths` | unset | vendor changed to `PVESANLB` (no hwtable entry): `queueing` `-`, `features '0'`; both cut 20–110 s |
| `config-features-queue-if-no-path` | 12 + `overrides { features "1 queue_if_no_path" }` | baseline only |
| `config-queue-without-daemon` | 12 + `queue_without_daemon yes` | baseline only |

## Comparison runs: short timeouts, LVM without the sd filter

Five more runs, made with the same binary after the ten above, answer two
questions. Do shorter device timeouts shorten the `vgs` hang? Does the LVM
`global_filter` entry for `/dev/sd.*` matter? Each was run once, so their
timings depend on where in the NOP-Out cycle the cut happens.

| run | config | path failed after the cut | `vgs` started right after the cut |
|---|---|---|---|
| `single-path` | 12, timeouts 5 | 15.5 s | 13.5 s |
| `short-timeouts-single-path` | 12, `fast_io_fail_tmo 2`, NOP-Out 2/2 | 6.6 s | 2.4 s |
| `fail-all-paths` | fail, timeouts 5 | 15.7 s | 13.7 s |
| `short-timeouts-fail-all-paths` | fail, `fast_io_fail_tmo 2`, NOP-Out 2/2 | 6.5 s | 3.7 s |
| `all-paths-recover` | 12, timeouts 5 | 15.5 s | blocked until a path returned (beyond 30 s) |
| `short-timeouts-all-paths-recover` | 12, `fast_io_fail_tmo 2`, NOP-Out 2/2 | 5.9 s | blocked 21.9–61.9 s, until a path returned |
| `no-lvm-filter-single-path` | 12, timeouts 5, no sd filter | 14.5 s | 11.3 s |
| `no-lvm-filter-fail-all-paths` | fail, timeouts 5, no sd filter | 15.7 s | 13.4 s |

- **Short timeouts** cut the detection window from about 15 s to about 6 s,
  and `vgs` from about 13 s to 2–4 s. The `recovery_tmo` of 2 s is set by
  multipathd from `fast_io_fail_tmo` (iscsid would set 5). See
  `operator-actions.log`, which also records `ping_tmo`/`recv_tmo` 2 after
  the re-login and the restore to 5 at the end.
- While the map queues, short timeouts change nothing: `vgs` waits on
  `mpatha` until queueing ends or a path returns.
- **Without the sd filter** LVM still uses only `/dev/mapper/mpatha` (`pvs`
  in `operator-actions.log`). lvm2's `multipath_component_detection=1` (the
  default) skips the path devices, so the `vgs` times match the filtered runs.
  The filter is a safety net, for example for the time before multipathd
  has claimed the paths at boot.
- After `no-lvm-filter-fail-all-paths` the driver at that time left the
  `fail` variant installed. It was restored by hand before anything else ran,
  and the driver now restores it itself.

## Coverage of "Required test data" (vm-level-fencing design)

1. Failure sequence with the recommended config, a kill and the effective
   timeouts: `all-paths-kill-off`. The countdown is visible while the failed
   paths are still listed (`dm_st failed`, `chk_st faulty`). Not covered: the
   map is never flushed, because iSCSI devices are not removed the way
   `dev_loss_tmo` removes FC devices.
2. `no_path_retry queue`: `queue-kill-dead` (`queueing "on"`, healthy and
   failed).
3. `no_path_retry fail`: `fail-all-paths` (`"off"`, healthy and failed).
4. `no_path_retry` unset: `unset-all-paths` (`"-"`). This only works with a
   vendor that has no hwtable entry.
5. `show config local`: in `baseline/` of every run, including
   `config-features-queue-if-no-path` and `config-queue-without-daemon`.
6. QEMU process data: `baseline/qemu_100_*` and `baseline/pvesh_qemu.json`
   of every run.
7. `vgs` (pvestatd options), by run:
   - **Detection window, about 13 s.** `vgs` started at 21 s took 13.5 s in
     `single-path` (one path still healthy), 13.7 s in `fail-all-paths` and
     13.1 s in `unset-all-paths`. I/O on the cut path hangs until the NOP-Out
     timeout notices the dead connection (5 + 5 s). The recovery timeout of
     5 s then fails it back to dm-multipath. This is the iSCSI counterpart of
     `fast_io_fail_tmo` on FC, and shorter timeouts shrink it.
   - **Queueing.** With `queue_if_no_path` active (`no_path_retry 12` or
     `queue`), `vgs` blocks from the cut (21 s) until queueing ends or a path
     returns. That is beyond the 30 s probe timeout in `all-paths-*` and
     `queue-kill-dead`. This is dm queueing on `mpatha` itself, so device
     timeouts don't shorten it; only `no_path_retry` does.
   - **On the production SAN the hang ends.** It runs with a low
     `dev_loss_tmo` and a low `no_path_retry`, so on a default Proxmox VE
     installation `vgs` returns at some point. Queueing ends after
     `no_path_retry × polling_interval`, the queued I/O fails, and the FC
     path devices are removed after `dev_loss_tmo`. In the lab the iSCSI
     devices are never removed, so only the end of queueing (or a returning
     path) releases `vgs` here.
   - pvestatd logs "LVM status unavailable" in `final/journal/pvestatd.log`.
   - The `vgs_*` lines in `probes.jsonl` and the `probe … blocked` /
     `recovered` events bound the hang: a probe is abandoned after
     `--probe-timeout` (30 s), then reported `still-blocked` every 5 s until
     the first completed run.
8. SIGKILL to disappearance: about 0.5 s after `off` (`all-paths-kill-off`),
   and about 145 s while queueing (`queue-kill-dead`: zombie until the I/O
   was released). Not covered: the HA reaction, because the lab is a
   single node without HA.

## Differences from FC

- No `/sys/class/fc_host` or `fc_remote_ports`, so the `fc_port_state`
  samples are empty. The iSCSI equivalents are in `iscsi-sessions.log`.
- Path failure is detected by iSCSI NOP-Out timeouts (about 15 s after the
  cut), not by an RSCN or a link-down event.
- Devices stay present (`transport-offline`), so maps never vanish. On the
  production FC SAN a low `dev_loss_tmo` removes them, together with a low
  `no_path_retry`, so `vgs` returns there at some point.
- The hwtable entry for `LIO-ORG` differs from the HUAWEI entries.
