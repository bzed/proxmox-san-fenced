# pve-san-fenced iSCSI lab recordings, 2026-12-12

Recording of the 0.5.0 `pve-san-fenced` (live mode) during
`test-data/captures/iscsi-lab-2026-12-12/20261212T010534Z-fenced-iscsi-noop-off-all-paths-300s`,
exported with `pve-san-replay export` (anonymized, leak check passed). The
config records carry `transport` `Iscsi` and the `path_timeouts` of the two
sessions (`recovery_tmo 5`, `ping_tmo 0`, `recv_tmo 0`). The daemon reported the
WARNING `iSCSI NOP-Out disabled` from the first poll and killed VM 100 once.
`pve-san-replay run` replays it with exit code 0;
`tests/recording_replay_test.rs` pins it.
