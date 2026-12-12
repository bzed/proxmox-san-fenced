# iSCSI lab captures, 2026-12-12

Recorded with `pve-san-capture` on the lab described in
`lab/iscsi-multipath/README.md` (iSCSI transport, after
`switch-transport.sh iscsi`), `run-scenario.sh` 24 and 1, 0.5.0 binaries.
The `fenced/` directory of `fenced-iscsi-noop-off-all-paths-300s` is not
part of this set (not anonymized); its anonymized recording is in
`test-data/recordings/iscsi-lab-2026-12-12/`. `operator-actions.log`,
`iscsi-sessions.log` and `capture-stdout.log` are from `run-scenario.sh`
and not anonymized.

| run | variant | cut | what happened |
|---|---|---|---|
| `fenced-iscsi-noop-off-all-paths-300s` | `recommended`, iSCSI NOP-Out 0/0 | both paths, target side, 300 s | sessions showed `ping_tmo 0`, `recv_tmo 0`, `recovery_tmo 5`; the daemon reported the WARNING `iSCSI NOP-Out disabled on session5, session6` from its first poll and killed VM 100 at +105.0 s; NOP-Out 5/5 was restored on exit |
| `single-path` | `recommended` | path A, target side, 40 s | path failed at +16 s, both paths active again at +68 s; no daemon |

Errata: the iSCSI captures carry no `class/iscsi_session` or
`class/iscsi_connection` attributes in `baseline/sys` (see `ERRATA.md`); the
timeouts are in `operator-actions.log` and `iscsi-sessions.log`.
