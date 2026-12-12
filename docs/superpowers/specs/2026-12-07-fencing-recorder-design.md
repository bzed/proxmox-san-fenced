# Fencing recorder and replay design

Date: 2026-12-07
Status: draft, awaiting maintainer approval
Companion: `2026-10-22-vm-level-fencing-design.md` (the decision core this
records)

## Intent

Real SAN incidents are rare and cannot be reproduced on demand. When one
happens, `pve-san-fenced` should leave behind everything it saw and
everything it decided, so that:

- the incident can be analysed afterwards,
- the recording can be replayed through the decision core as a regression
  test, giving the same decisions at the same times,
- after anonymization it can go into `test-data/` like the
  `pve-san-capture` runs.

Requested by the maintainer (2026-12-07): "a mode that allows
pve-san-fenced to write debug/replay information so we have test data".

Part of release 0.4.0 together with the decision core. Plan order: the
core and the capture adapter first, then the recorder and the
`pve-san-replay` tool.

## Goals

- An optional recording mode, off by default, that writes every input of
  the decision core and every action it returned, with timestamps.
- Recording never delays or blocks fencing. A full disk, a slow disk or a
  writer failure costs records, never a decision.
- The size on disk is bounded. Healthy periods are kept only as a short
  rolling history; incidents are kept whole.
- Exact replay: feeding a recording to the core gives the recorded actions
  at the recorded times. A difference is a test failure.
- An export path that anonymizes a recording with the existing
  `pve-san-capture` anonymizer, so it can be committed.

## Non-goals

- Recording the multipathd socket traffic byte for byte, or anything the
  core does not see. `pve-san-capture` remains the tool for wide raw
  captures (sysfs, `vgs`, QEMU state).
- Replaying the I/O side (actually killing processes or talking to a
  mock multipathd). Replay drives the core only; the end-to-end daemon
  tests with `mpath-mockd` cover the driver.
- Remote shipping of recordings (syslog, network). Local files only.

## What is recorded

One record per line (JSON Lines). Every record has:

- `seq`: running number, gaps show dropped records,
- `t_ms`: the core's clock (monotonic milliseconds since daemon start),
  exactly the value passed to the core,
- `wall`: wall-clock time (RFC 3339, UTC) for humans,
- `kind` and the payload.

Kinds:

- `header`: first record of every segment. Format version, daemon version,
  host name, the effective options (poll and discovery intervals,
  `max_failures`, `kill_margin`, `kill_timeout`, sysrq chars, test mode),
  and the `t_ms` / `wall` pair at daemon start.
- `config`: the merged multipathd config snapshot as handed to the core,
  each time it is (re)read, and the config-check result. Every map's
  `MapConfig` carries the detected `transport` and, since 0.5.0, the runtime
  `path_timeouts` read from sysfs (`FcRport` or `IscsiSession`, raw
  attribute strings); the field is additive (`#[serde(default)]`), so
  recordings made before it still deserialize and `FORMAT_VERSION` is
  unchanged. A poll whose maps or config query failed records no `config`
  record.
- `maps`: the **raw** `show maps json` reply text (or the error when
  multipathd was unreachable or timed out). Raw, not parsed, so replay also
  exercises the parser and the data is usable like the capture samples.
- `discovery`: the structured discovery result the core received
  (protected VMs per map with PID and start time, warnings), or the
  discovery error.
- `pid_dir`: the QEMU PID directory listing (file name → PID).
- `kill_result` / `liveness`: what the driver reported back per PID.
- `action`: every action the core returned for an observation, with the
  `seq` of that observation.
- `recorder`: the recorder's own events: records dropped since the last
  record, segment rotation, incident start and end.

Everything the core consumes is one of these observation kinds, so the
core's inputs are fully determined by the recording. The core has no
other input (no clock, no randomness); this is the reason for the pure
core in the companion design. The core's observation and action types
implement `serde` so they serialise without a second schema.

*(Builder's call)* Recording `maps` on every poll in healthy times is
cheap enough (a few KiB per 5 s), so no deduplication is needed; if
profiling says otherwise, identical replies may be replaced by a
`maps_same` record referring to the previous `seq`.

## Where and how much

- `--record-dir <dir>` / `PVE_SAN_RECORD_DIR`. Unset: no recording, no
  writer thread. Set: the daemon creates `<dir>` with mode 0700 and files
  with mode 0600 (raw records contain VM names, WWIDs, host names).
- `--record-max-mb` / `PVE_SAN_RECORD_MAX_MB` (default 256): hard cap for
  everything under `<dir>`.
- **Rolling history**: records go to `<dir>/rolling/segment-<start>.jsonl`.
  A segment is closed at 8 MiB or after one hour. *(Builder's call for the
  exact numbers.)* While every map is healthy, only the newest segments
  covering at least the last 30 minutes are kept.
- **Incident**: when any map leaves Healthy (or multipathd becomes
  unreachable), the recorder starts an incident directory
  `<dir>/incident-<wall time>/`, moves the rolling segments into it (the
  30 minutes of history before the incident), and writes into it until
  every map has been Healthy again for 10 minutes or the daemon stops. An
  incident that ends with a SysRq escalation obviously ends with the
  reset.
- When the cap is reached, the oldest **incident** directories are deleted
  first only if at least one newer incident remains; otherwise rolling
  history is cut. The newest incident is never deleted by the recorder.
  When even that does not fit, recording stops with a WARNING status issue
  ("recording stopped: size cap reached").

## Never blocking the daemon

- The driver hands records to a dedicated writer thread through a bounded
  channel (`try_send`, about 4096 records). A full channel drops the
  record and counts it; the count goes into the next `recorder` record.
- File I/O happens only on the writer thread. A write error (disk full,
  read-only file system) sets a WARNING status issue and the writer
  retries with a new segment after a minute; it never touches the
  monitoring or fencing path.
- **Before a SysRq escalation** the driver asks the writer to flush and
  `fsync` the current segment and waits for that for at most 1 s, then
  escalates regardless. The escalation is the one moment where losing the
  tail of the recording is certain and the last seconds matter most. The
  default `--sysrq-char s,b` also syncs, but the writer's buffered data
  must be in the page cache first.
- Every incident file is `fsync`ed when it is closed; rolling segments
  are not.

## Replay

- A library function in the daemon crate,
  `replay(records) -> ReplayResult`, feeds every observation to a fresh
  core with its recorded `t_ms` and collects the returned actions. The
  options come from the `header` record; tests may override them to ask
  "what would a different `kill_margin` have done".
- Exactness: replay compares the produced actions, in order and with their
  `t_ms`, against the recorded `action` records and reports the first
  difference. Expected divergences (the core changed on purpose) are
  handled by updating the expected actions file of the test, not the
  recording.
- A recording with dropped records (gaps in `seq`) replays fine as long as
  no observation is missing; a missing observation makes the comparison
  report "incomplete recording" instead of a false difference.
- `pve-san-replay` CLI (new tool in `tools/`, with man page):
  - `pve-san-replay run <recording dir>`: replay and print the decisions
    as a timeline, `--compare` (default) checks them against the recorded
    actions and exits non-zero on a difference, `--set kill_margin=10`
    style overrides for what-if runs (which disable `--compare`).
  - `pve-san-replay export <recording dir> <out dir>`: anonymize with the
    `pve-san-capture` anonymizer (same placeholders, leak check must pass,
    otherwise no output), write `README.md` stub with the header data.
  - `pve-san-replay from-capture <capture run dir>`: build a recording
    from a `pve-san-capture` run (samples of `show_maps_json`, baseline
    discovery, the `pve_san_query` data), so the existing captures drive
    the core in the same format. The conversion is a library function in
    the daemon crate; the capture-driven tests of the companion design
    call it directly, so they don't wait for the CLI.
- The anonymizer moves from `tools/pve-san-capture/src/anonymize/` into a
  new small library crate (e.g. `libsan-anonymize/`), used by both tools.
  *(Builder's call on the name.)*

## Testing

- Writer: rotation by size and time, incident start/end and the moves,
  the size cap order, mode bits, drop counting with a stalled writer
  (the driver side must not block: a test holds the writer and checks that
  `try_send` returns at once).
- Flush-before-escalation: bounded at 1 s with a stalled writer.
- Replay: round trip (record a synthetic run of the core, replay, no
  difference); a changed option gives a difference at the expected record;
  a gap in `seq` gives "incomplete recording".
- `from-capture`: every run in `test-data/captures/iscsi-lab-2026-12-07/`
  converts, and the expected decisions listed in the companion design
  hold.
- `export`: no leaks on a recording made from the lab captures;
  anonymized output replays with the same decisions (names change, timing
  and decisions don't).
- Recordings from real incidents go to `test-data/recordings/<session>/`,
  exported and with a README like the captures. None exist yet; the first
  ones come from the lab rerun with the new daemon (plan task) and are
  documented in `ERRATA.md` until then.

## Interfaces decided

- `pve-san-fenced`: `--record-dir` / `PVE_SAN_RECORD_DIR`,
  `--record-max-mb` / `PVE_SAN_RECORD_MAX_MB`.
- New tool `pve-san-replay` with `run`, `export`, `from-capture`.
- Recording format version 1, JSON Lines, documented in the
  `pve-san-replay` man page. Replay refuses unknown major versions.
- The status file shows whether recording is active and its last error.

## Left to the builder

- Segment sizes and channel length (within the bounds above).
- The JSON field names beyond the ones listed.
- The anonymizer crate's name and its exact public API.
