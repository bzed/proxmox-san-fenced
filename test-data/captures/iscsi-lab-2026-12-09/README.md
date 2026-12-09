# iSCSI lab captures, 2026-12-09

Recorded with `pve-san-capture` 0.4.0 (branch `feat/vm-level-fencing`) on the
lab described in `lab/iscsi-multipath/README.md`, using
`run-scenario.sh` scenarios 16-21. Each run also had `pve-san-fenced` 0.4.0
running next to the capture with `--record-dir`; its anonymized recordings
are in `test-data/recordings/iscsi-lab-2026-12-09/` (the raw recordings,
logs and status files are not published: they are not anonymized).
Every capture passed the leak check.

The lab and the versions are the same as in
`test-data/captures/iscsi-lab-2026-12-07/README.md` (Proxmox VE 9.3.1,
multipath-tools 0.11.1-2, iSCSI timeouts 5/5/5, `polling_interval 5`, the
`no_path_retry` variant per run in a `devices` entry for `LIO-ORG`). New in
these captures: the PVE storage configuration (`baseline/pvesh_storage.json`
and `baseline/storage_cfg.conf`), which the 2026-12-07 captures lack.

## Files added next to the `pve-san-capture` output

As in the 2026-12-07 set, `operator-actions.log`, `iscsi-sessions.log`,
`iscsiadm-session-P3.txt` and `capture-stdout.log` come from
`run-scenario.sh` and are **not anonymized**; they only contain lab names
and addresses. `operator-actions.log` also records the daemon's start (mode,
PID) and the exit code and first line of `pve-san-fenced --status` right
before the daemon was stopped.

## Runs

Times are relative to the link cut (both target-side links, 20 s after the
capture start). The daemon ran with its defaults: `poll_interval 5`,
`max_failures 6`, `kill_margin 5`, `kill_timeout 30`. Daemon log times have
one-second resolution.

| run | config | daemon | what the daemon did | status at stop |
|---|---|---|---|---|
| `fenced-all-paths-kill-off` | 12 | live | SIGKILL of VM 100 at +84 s (queueing `off` plus the kill margin), VM gone and CRITICAL "map mpatha dead, VMs 100 killed" at +89 s; links back at +180 s | CRITICAL (2) |
| `fenced-fail-all-paths` | fail | live | WARNING for the `fail` config from the start; SIGKILL at +39 s (the debounce), CRITICAL at +44 s; links back at +100 s, map recovered and the issue cleared at +139 s | WARNING (1), the config warning |
| `fenced-queue-kill-dead` | queue | **test** | CRITICAL for the `queue` config from the start; "would escalate: QueuesForever" at +44 s, no kill; links back at +130 s, map recovered at +159 s | CRITICAL (2), the config issue |
| `fenced-all-paths-recover` | 12 | live | links back at +25 s, before the debounce ran out: no kill, no escalation; map recovered at +64 s | OK (0) |
| `fenced-pr1-all-paths-kill-off` | `pr1` | live | incident (dead map) at +15 s; SIGKILL at +95 s (15 s detection, 75 s queueing, 5 s margin), CRITICAL at +100 s; links back at +180 s, map recovered and the issue cleared at +200 s | OK (0) |
| `fenced-pr1-all-paths-recover` | `pr1` | live | incident (dead map) at +15 s; links back at +25 s: no kill, no escalation; map recovered at +65 s | OK (0) |

`fenced-queue-kill-dead` ran in test mode on purpose: in live mode the
escalation writes `s,b` to `/proc/sysrq-trigger` and resets the PVE node.

The two `pr1` runs (scenarios 20-21) are the test case from the review of
PR #1: the maintainer's production-style `multipath.conf`
(`lab/iscsi-multipath/mpconf/pr1.conf`: `find_multipaths "strict"`,
`group_by_prio`, `round-robin 0`, `failback immediate`, and in the device
entry `no_path_retry 15`, `dev_loss_tmo 30`, `fast_io_fail_tmo 5`; the
vendor/product placeholders replaced by the lab's `LIO-ORG` LUN). The daemon
raised no config finding for it. They ran with the recorder fix that also
starts an incident on a dead map (the incident directories start 15 s after
the cut).
