# pve-san-fenced lab recordings, 2026-12-09

Recordings written by `pve-san-fenced` 0.4.0 (`--record-dir`) on the iSCSI
lab, during the capture runs of `test-data/captures/iscsi-lab-2026-12-09/`
(the same directory names; see that README for the scenarios and timings).
Each directory is the output of

    pve-san-replay export <raw recording> <directory>

which anonymized every record and passed the leak check; each directory has
the `README.md` stub the export writes. The kill and fail runs recorded an
incident (the history under `incident-*/rolling/`); the export flattens
every recording into one `rolling/` segment. The first four runs predate
the fix that also starts an incident on a dead map, an unreachable
multipathd or an escalation, so their queue and recover runs had none; the
two `pr1` runs (the PR #1 `multipath.conf`) ran with it and both have an
incident from the moment the map died. The decisions and the replay are
not affected.

`pve-san-replay run <directory>` replays every recording with exit code 0
(no difference between the recorded and the regenerated actions, no `seq`
gap); `tests/recording_replay_test.rs` does the same and pins the fencing
decisions of each run.

Known anonymizer artefact: the LIO target reports the SCSI revision `4.0`
in `show maps json`; the anonymizer learns it and replaces the substring
everywhere, so the header's `daemon_version` `0.4.0` reads `0.REV01`.
