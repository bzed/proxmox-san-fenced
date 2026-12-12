# pve-san-fenced FCoE lab recordings, 2026-12-12

Recordings written by the 0.5.0 `pve-san-fenced` (`--record-dir`, live mode)
during the runs of `test-data/captures/fcoe-lab-2026-12-12/` with the same
directory names (see that README). Each directory is the output of
`pve-san-replay export <raw recording> <directory>`: anonymized, leak check
passed. The config records carry the 0.5.0 `transport` (`Fc`) and the
`path_timeouts` of the rports read from sysfs; `pve-san-replay run` replays
each with exit code 0, and `tests/recording_replay_test.rs` pins them:

- `fenced-pr1-all-paths-kill-off`: one kill; the config record after the
  path devices were removed shows `Other` without timeouts (a map without
  paths, vend/prod `##`), which the core's config retention ignores.
- `fenced-pr1-dlt-infinity-all-paths-240s`: one kill, no config issue, the
  Info log line about the harmless `dev_loss_tmo` infinity.
- `fenced-pr1-ffio-off-all-paths-300s`: no kill, the CRITICAL issue
  `fast_io_fail_tmo is off on rport-6:0-0, rport-7:0-0` from the start.
