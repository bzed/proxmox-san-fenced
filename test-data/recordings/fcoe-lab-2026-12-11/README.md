# pve-san-fenced FCoE lab recordings, 2026-12-11

Recording written by `pve-san-fenced` (`--record-dir`, live mode) on the
FCoE lab, during the capture run of
`test-data/captures/fcoe-lab-2026-12-11/` with the same directory name (see
that README for the scenario and its timings). It is the output of

    pve-san-replay export <raw recording> <directory>

which anonymized every record and passed the leak check; the directory has
the `README.md` stub the export writes.

`fenced-pr1-all-paths-kill-off` is the first recording where the path
devices of the dead map are removed by the FC transport (`dev_loss_tmo`)
around the end of the queueing: the paths vanish from `show maps json` at
+96 s and +101 s after the cut, queueing ends at about +99 s, and the kill
follows at +104 s (queueing end plus the kill margin). `pve-san-replay run <directory>` replays it with exit
code 0; `tests/recording_replay_test.rs` pins its decision (one kill).
