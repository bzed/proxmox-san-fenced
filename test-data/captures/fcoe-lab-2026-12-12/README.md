# FCoE lab captures, 2026-12-12

Recorded with `pve-san-capture` on the lab described in
`lab/iscsi-multipath/README.md`, switched to the FCoE transport
(`switch-transport.sh fcoe`), with the 0.5.0 `pve-san-fenced` running live
next to the capture (`run-scenario.sh` 20, 22 and 23). Same versions and
setup as `captures/fcoe-lab-2026-12-11/`; `multipath-tools 0.11.1-2`,
`polling_interval 5`. The `fenced/` directory of each run (raw recording,
daemon log) is **not** part of this set (it is not anonymized); the
anonymized recordings are in `test-data/recordings/fcoe-lab-2026-12-12/`.
The files `operator-actions.log`, `fc-state.log`, `fc-sysfs.txt` and
`capture-stdout.log` come from `run-scenario.sh`, not from the tool, and are
not anonymized (lab names, MACs and the WWPNs derived from them).

All three runs cut both paths on the target side; times are relative to the
cut. The runs answer what the FC transport timeouts do to fencing:

| run | variant | cut | what happened |
|---|---|---|---|
| `fenced-pr1-all-paths-kill-off` | `pr1` (`dev_loss_tmo 30`, `fast_io_fail_tmo 5`, `no_path_retry 15`) | 180 s | rports got `dev_loss_tmo 81`/`fast_io_fail_tmo 5` (multipathd raised the 30 s); the daemon killed VM 100 at +100.1 s, queueing end plus the kill margin; the path devices were removed by then, so the later config records show the map without paths |
| `fenced-pr1-dlt-infinity-all-paths-240s` | `pr1-dlt-infinity` (`dev_loss_tmo infinity`) | 240 s | rports got `dev_loss_tmo 4294967295`/`fast_io_fail_tmo 5`; the devices were never removed, paths failed through `fast_io_fail_tmo`; the daemon killed VM 100 at +105.1 s; no status issue, one Info log line about the harmless infinity |
| `fenced-pr1-ffio-off-all-paths-300s` | `pr1-dlt-infinity-ffio-off` (`fast_io_fail_tmo off`) | 300 s | multipathd limited `dev_loss_tmo` to 600 and left `fast_io_fail_tmo off`: the paths never failed during the cut, the map never went dead, nothing was fenced; the daemon reported CRITICAL `fast_io_fail_tmo is off on rport-6:0-0, rport-7:0-0` from its first poll |

Errata: the 2026-12-11 `pr1` run (kill at +104 s) is the same scenario as
`fenced-pr1-all-paths-kill-off` here; the difference is the daemon version.
Nothing in the runs is missing; there is no `kill.json` because the daemon,
not `pve-san-capture`, kills the VM.
