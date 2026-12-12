# VM-level fencing design

Date: 2026-10-22, revised 2026-12-07 after the iSCSI lab captures
Status: revised, awaiting maintainer approval
Companion: `2026-12-07-fencing-recorder-design.md` (recording and replay)

## Intent

Today `pve-san-fenced` fences by writing `s,b` to `/proc/sysrq-trigger`,
i.e. it hard-resets the whole node when the monitored multipath LUNs lose
all paths. A reset takes down every VM on the node, including VMs on
healthy storage, and a node dropping out abruptly can destabilise the
whole cluster.

The new behaviour fences at the smallest possible scope: only the QEMU
processes of the VMs using a dead LUN are killed. Proxmox VE then notices
that the storage is gone from this node and starts the VMs elsewhere. The
SysRq reset stays, but only as the last resort when VM-level fencing
cannot be verified to have worked.

## Goals

- A dead LUN causes `SIGKILL` of exactly the running VMs whose disks live
  on a thick LVM volume group on that LUN, and nothing else on the node is
  touched.
- The kill only happens once it can succeed: after multipathd stopped
  queueing I/O for that map, so QEMU's in-flight I/O fails with EIO and
  the process can actually exit.
- A transient outage shorter than the queue time causes no action at all.
- The daemon verifies the result (every killed QEMU process is gone) and
  escalates to the SysRq reset when it is not.
- Configurations that queue I/O forever are rejected, because no kill can
  ever succeed on them.
- The wrong `dev_loss_tmo infinity` recommendation is removed everywhere;
  `dev_loss_tmo` goes back to its default. (multipathd raises it itself and
  tolerates infinity while `fast_io_fail_tmo` is active, see Config policy.)
- The fencing decisions are made by a pure decision core, so recordings of
  real incidents can be replayed exactly as regression tests (see the
  companion design).

## Non-goals

- Restarting or relocating VMs. Proxmox VE (pvestatd, and the HA manager
  for HA-managed VMs) is responsible for that once the VG is no longer
  usable on this node.
- Forcing queue expiry early (e.g. `disablequeueing` via the multipathd
  socket). Decided against: we let the configured timeouts run down.
- **A `vgs` health check.** Decided with the maintainer (2026-12-07) and
  removed from the earlier draft. The captures show that the multipath
  state predicts `vgs` exactly: `vgs` blocks while the map queues I/O and
  returns the moment queueing ends, even with failed paths still listed
  (`all-paths-kill-off`: `vgs` recovered at `off`, +96.4 s). A killed QEMU
  only disappears once its I/O is released, so "every killed PID is gone"
  already implies that pvestatd's `vgs` gets through. With it go the
  "settling" phase, the settle time limit and `--health-timeout`.
- VMs on storage other than thick LVM on multipath (see "Which VMs are
  protected"). They are reported, never killed.
- Transport-specific timeout handling in the decisions. The fencing
  decisions use only multipathd's view, which is the same for FC and iSCSI
  (see Background); only the config policy looks at the transport timeouts
  (see Config policy).

## Anti-goals (failure even if it "works")

- Killing a VM whose storage is healthy, or killing a process that is not
  that VM's QEMU (PID reuse).
- Killing a VM that is not on thick LVM on multipath.
- The daemon itself blocking forever on multipathd, pvesh, or `/proc` of a
  D-state process, and therefore never escalating.
- Declaring the fence successful while a QEMU process for a killed VM
  still exists, including as a zombie.

## Background: the multipath timeline

From upstream `multipath.conf(5)` and the captures in
`test-data/captures/iscsi-lab-2026-12-07/` (iSCSI, two paths, one LUN,
`polling_interval 5`; timings are relative to a cut of all paths at t0):

1. **Detection.** The transport fails I/O on the dead paths and multipathd
   marks them failed. FC: `fast_io_fail_tmo` after the link loss. iSCSI:
   NOP-Out interval + timeout, then `recovery_tmo`, which multipathd sets
   from `fast_io_fail_tmo` (lab: about 15 s with 5/5/5, about 6 s with
   2/2/2). Until then, I/O on a dead path hangs even if another path is
   healthy (`vgs` took 13.5 s in `single-path`).
2. **Queueing.** Last path failed: with numeric `no_path_retry`,
   multipathd queues I/O for `no_path_retry × polling_interval` (the
   *queue time*; lab: `queueing "60 sec"`/`"61 sec"` counting down, failed
   paths still listed). Then it disables queueing (`"off"`) and queued I/O
   fails with EIO. Only from here can a QEMU process with I/O on that map
   exit after `SIGKILL`: killed at `off`, QEMU was gone after 0.5 s.
   Killed while queueing (`no_path_retry queue`), it stayed a zombie for
   145 s, until the paths returned.
3. **Removal.** FC: the `dev_loss_tmo` timer runs per rport from the
   moment it is `Blocked`; when it expires the `sdX` path devices are
   removed. The paths already failed earlier, through `fast_io_fail_tmo`
   (step 1), not through `dev_loss_tmo`. After the last path device is
   removed multipathd disables queueing; a map that is still held open
   (by QEMU) stays with `path_groups: []`, `vend`/`prod` `"##"` and
   `features "0"`, an unused map is flushed and vanishes from the reply.
   iSCSI: multipathd ignores `dev_loss_tmo` ("ignoring dev_loss_tmo on
   iSCSI"), the devices stay `transport-offline` until a logout, so maps
   never vanish.

Queueing (step 2) starts at the last path failure while the `dev_loss_tmo`
timer (step 3) started at the link loss, so the path devices can be removed
before the queueing ends; the design does not depend on the order. The
existing FC capture `paths_disappear_failing.json` shows 0 paths with
`"67 sec"` left; `is_map_dead` treats a pathless map as dead.

multipathd also decides the effective timeouts (`sysfs_set_rport_tmo`): a
numeric `no_path_retry` N raises `dev_loss_tmo` to at least `t + t/60 + 5`
with `t = N * polling_interval` (lab: 81 s for 15, 66 s for 12), `queue`
gives infinity, and a `fast_io_fail_tmo` that is not below the effective
`dev_loss_tmo` is switched off. A `dev_loss_tmo` of infinity (hwtable
entries of some arrays use it) does not break fencing while
`fast_io_fail_tmo` is active: the paths fail, queueing ends, `vgs` returns
because the queueing ended, but the dead path devices are never removed
(lab scenario 22); the policy reports it as a WARNING.
What breaks fencing is `fast_io_fail_tmo off`: the paths never fail during
an outage, `vgs` hangs and nothing is fenced (lab scenario 23). On iSCSI
disabling the NOP-Out probes (`ping_tmo`/`recv_tmo` 0) only delays the
detection, from 15 s to 33 s in the lab (scenario 24). Because the kill
follows the runtime `queueing` field, every order is handled, and no
explicit `dev_loss_tmo` is recommended.

Note on today's fencer (`Fencer::update_with_maps` in `src/lib.rs`): it
fires only when *all* active LUN groups failed (or one member of a spanned
`a+b` group). Because the new action is scoped per LUN, the new fencer
acts on *each* dead LUN independently.

## Which VMs are protected

Decided with the maintainer: only VMs whose disks live on **thick LVM
volume groups on top of multipath devices**.

A disk qualifies when this chain resolves completely:

1. The disk spec in the VM config is `<storage id>:<volume>` (`scsi0`,
   `virtio0`, `sata0`, `ide0`, `efidisk0`, `tpmstate0`, ...; CD-ROM media
   and `none` are skipped).
2. The PVE storage with that ID has **type `lvm`**. Its `vgname` is the VG.
   Source: `pvesh get /storage --output-format json` in pvesh mode,
   `/etc/pve/storage.cfg` in local mode.
3. The LV's device-mapper device is `<vg>-<lv>` with `-` doubled in both
   parts (e.g. `vg--san-vm--100--disk--0`), found under `/sys/block/dm-*/dm/name`.
4. Following `slaves/` down from that device reaches one or more
   multipath maps (dm `uuid` prefix `mpath-`, or a map name known to
   multipathd).

A VM is protected when at least one disk qualifies. It is killed when any
map under any qualifying disk is dead (or any member of a spanned group,
see below). Disks on other storage (local, NFS, ...) don't matter.

Everything else is reported, never killed:

- Storage type `lvmthin` on multipath: WARNING status issue "VM X disk Y
  on LVM-thin pool on multipath, not protected". A thin pool cannot be
  shared, so PVE could not restart the VM elsewhere anyway.
- Any other use of a multipath device by a VM (a raw `/dev/mapper/...`
  or `/dev/disk/by-id/...` disk, ZFS, a directory storage on a filesystem
  on multipath): WARNING "not protected".
- A storage ID that is not found, or a `lvm` storage whose VG has no
  multipath underneath: not a SAN disk, no issue.

**Bug fixed with this:** today's discovery builds the dm name from the
*storage ID* (`storage_to_dm_name`), which only works when the storage ID
equals the VG name. In the lab (storage `san-lvm`, VG `vg-san`) the VM was
not detected at all (`pve_san_query.json`: `"multipath_devices": {}`).
The legacy name heuristics (`storage_to_dm_name_legacy`, matching the
storage string directly) are removed with it.

*(Builder's call)* The storage list is read once per discovery run, with
the same timeout and retry/backoff as the VM queries.

## Architecture

Decided with the maintainer: a **pure decision core** with the I/O around
it (option A of three: extending today's `Fencer` in place, and one task
per map, were rejected because replay could not be exact and `src/lib.rs`
is already three times the module size limit).

- **Decision core** (new module tree, e.g. `src/fencing/`): a plain
  state machine. Each step takes the current time (milliseconds, from a
  monotonic clock in the daemon, from the recording in replay) and one
  observation, and returns actions. It does no I/O, reads no clock, spawns
  nothing.
  - Observations: a `show maps json` result (parsed maps, or "multipathd
    unreachable"), a merged multipathd config snapshot, a discovery result
    (protected VMs with map, PID and start time; warnings), a QEMU PID
    directory listing, the outcome of a kill (sent / refused because the
    start time changed / already gone), a liveness check result per PID
    (alive / zombie / gone / changed).
  - Actions: kill PID (with the expected start time), check liveness of
    PIDs, run discovery now, escalate (SysRq), set/clear status issues,
    log a decision.
- **Driver** (the daemon's loops): polls multipathd, runs discovery in its
  own task as today, lists the PID directory, feeds every observation to
  the core, carries out the actions (kill and `/proc` reads in the blocking
  pool with a timeout), feeds their results back. In `--test-mode` the
  driver logs kill and escalate actions instead of carrying them out and
  reports them back to the core as sent, so the state machine runs on.
- **Recorder hook**: the driver hands every observation and every action
  to the recorder (companion design) before acting.

`--test-mode`, the status file and the Nagios `--status` query keep their
meaning. *(Builder's call)* The old `Fencer`, `update_with_maps` and the
"all active groups failed" rule are removed once the core replaces them;
`is_map_dead` and the map parsing stay and move next to the core if that
keeps `src/lib.rs` shrinking.

## Behaviour

### Per-LUN state machine

Each monitored map (by name/WWID) has a state:

- **Healthy**: at least one usable path.
- **Failing { since }**: all paths dead (existing `is_map_dead` /
  vanished / latched-broken rules unchanged). `since` is the first poll
  at which it was seen dead. Returning to healthy before the kill resets
  it to Healthy and logs the recovery, with no action taken.
- **Kill trigger** for a failing map. Primary signal is the runtime
  `queueing` field of `show maps json`, confirmed by the captures:
  - `"<n> chk"`: numeric `no_path_retry`, paths available, not queueing
    (`n` is the retry count, not seconds).
  - `"<n> sec"`: all paths down, queueing, `n` seconds left.
  - `"off"`: not queueing: `no_path_retry fail`, or the countdown expired.
    Queued I/O has failed, QEMU can exit.
  - `"on"`: queues forever (`no_path_retry queue`): unsupported.
  - `"-"`: `no_path_retry` undefined (no hwtable entry, nothing
    configured). Queueing then follows `features`: `queue_if_no_path`
    there means forever (unsupported); otherwise (`features '0'`, as in
    `unset-all-paths`) treated like `"off"`.

  The kill fires when the map has been dead for at least `max_failures`
  consecutive polls (existing debounce, unchanged) **and** `queueing` has
  been `"off"` for at least `kill_margin` (new option, default 5 s, lets
  the EIO propagate). Fallback when the `queueing` field is missing or
  unparseable: `since + max(max_failures × poll_interval, queue_time +
  kill_margin)` with `queue_time = no_path_retry × polling_interval` from
  the merged multipathd config for that map.
- **Killing**: the core asks for `SIGKILL` of each protected, running VM
  on this map, with the PID and start time from the last successful
  discovery (see below). It then asks for liveness checks every poll until
  every killed PID is gone, for up to `kill_timeout` (new option, default
  30 s).
- **Fenced**: every killed PID is gone. Status stays CRITICAL ("map X
  dead, VMs a, b killed") while the map is dead or absent. No repeated
  kills for the same VMs. If a *new* running VM shows up on a still-dead
  map, it goes through the kill path again immediately (the deadline has
  already passed). *(Builder's call)* The map is re-armed (back to
  Healthy, issue cleared, INFO log) only when multipathd reports it with
  an active path again. This replaces the current "latched broken
  forever" rule for `permanently_broken_luns`: the latch still keeps a
  pathless or vanished map dead, but active paths reset it.
- **Escalate**: any of these triggers the existing `trigger_fencing`
  SysRq path:
  - a killed PID still exists after `kill_timeout` (a zombie counts as
    existing);
  - the map uses unsupported infinite queueing (see Config policy), and
    it has been dead for `max_failures` polls with a protected VM on it;
  - neither the runtime `queueing` field nor the multipathd config give a
    usable queue time for the dead map, again after the `max_failures`
    debounce.

Several maps can be in different states at the same time. A VM using two
dead maps is killed once.

*(Builder's call)* A dead map that no protected VM uses gets no action
beyond a WARNING, as today.

*(Builder's call)* Spanned groups (`a+b`, one VG over several LUNs): if
any member dies, the kill set is every protected VM using any member of
the group. A partial VG would never become usable again, so PVE would not
move the remaining VMs either. This matches today's spanned-group rule.

### multipathd unreachable during a failure

Decided with the maintainer: while every map is healthy, an unreachable
multipathd keeps today's behaviour (CRITICAL, evaluation paused, no
action). If a map is already **Failing** when multipathd stops answering,
the kill falls back to the config-based deadline (`since + max(...)`
above, using the last successfully read multipathd config). At that
deadline the affected VMs are killed as usual; the kill and the liveness
checks do not need multipathd. All PIDs gone → Fenced, status stays
CRITICAL until multipathd answers again. A PID left after `kill_timeout`
→ escalate.

*(Builder's call)* No `multipath -l` / `dmsetup` fallback probing: those
tools can block on the same dm devices.

`--test-mode` logs every decision (would kill VM X PID Y, would escalate)
without sending signals or writing SysRq.

### Finding and killing the QEMU process

- Discovery returns, per map, the protected running VMIDs with their PID
  (see "Which VMs are protected"; the data partly exists in
  `SanStorageInfo.multipath_devices`).
- Decided with the maintainer: only **discovered** VMs are handled, using
  the PID learned at discovery time. There is no scan at kill time (no
  `/sys/block/<dm>/holders` walk, no `/proc` search for QEMU processes).
  Discovery goes through pvesh/pmxcfs and may be stale or hanging during
  the outage, so the kill never waits for fresh discovery. It uses the
  **last successful** discovery, however old.
- PID learned at discovery: for each running VM, discovery reads
  `/var/run/qemu-server/<vmid>.pid` (directory configurable for tests)
  and records the PID together with its start time (`/proc/<pid>/stat`
  field 22) and a check that `/proc/<pid>/cmdline` contains `-id <vmid>`.
  The PID file is used rather than the `pid` field of
  `pvesh get /nodes/{node}/qemu`, because it works the same in the local
  config mode and in pvesh mode. A VM whose PID cannot be learned is
  logged with a WARNING status issue and is not protected until the next
  discovery.
- Instant discovery on new VMs: on every monitoring poll, the driver lists
  the `*.pid` files in the QEMU PID directory and hands the listing to the
  core. A new PID file, or a PID file whose PID changed, makes the core ask
  for an immediate discovery run instead of waiting for
  `discovery_interval`. While a run is in progress, further requests are
  merged into one follow-up run. Polling, not inotify: no new dependency,
  and the 5 s poll cadence is fast enough. A removed PID file triggers
  nothing; the next regular discovery prunes that VM.
- At kill time, the learned PID is killed only if `/proc/<pid>` still
  exists with the **same start time**. Otherwise that QEMU instance has
  already exited (stopped, migrated, or restarted); the VM then counts as
  gone, and a restarted instance will be picked up by the next discovery.
  The PID is never killed when the start time differs.
- All `/proc` reads, kill, and liveness checks run off the async runtime
  (blocking pool or dedicated thread) with a timeout, since `/proc` of a
  D-state process can block. A liveness check that times out counts as
  "alive".
- Liveness: the VM counts as gone only when `/proc/<pid>` no longer
  exists, or now belongs to a different process (start time differs). A
  zombie (`Z`) still counts as alive until it is reaped. The captures show
  why: a QEMU killed while queueing stayed a zombie until its I/O was
  released.

### Config policy

Evaluated per map, primarily on the runtime `queueing` field (`"on"`, or
`"-"` with `queue_if_no_path` in the map's runtime `features`), and
secondarily on the merged multipathd config (the existing `config.rs`
machinery) for warnings about values that are not yet active. The runtime
`features` string shows `1 queue_if_no_path` for *numeric*
`no_path_retry` too while paths are up, so `features` alone never
decides:

- Runtime `queueing "on"` (or `"-"` with `queue_if_no_path`):
  **unsupported**. Status CRITICAL with a clear message; the map's fencing
  action is the SysRq reset directly (a kill could never succeed). The
  reset fires once the map has been dead for `max_failures` consecutive
  polls (the same debounce as a kill), so a short blip does not reset the
  node.
- The runtime state always decides. Config `no_path_retry queue` while
  the runtime shows something else (config changed, not yet reloaded):
  WARNING "configured but not active", and the map is handled by its
  runtime state. A numeric config with runtime `"on"`: handled as `"on"`.
  The config only decides when the runtime `queueing` field is missing or
  unparseable (the fallback deadline above); config `queue` then means
  escalation after the debounce.
- Numeric `no_path_retry`: supported; queue time as above. No longer
  required to be larger than the fencing time — the old rule is reversed.
- `no_path_retry fail` / `0`: supported (queue time 0, VMs see I/O errors
  immediately, the kill follows after the debounce). Status WARNING
  noting that VMs get I/O errors before they are killed.
- A finite or unset `dev_loss_tmo` is not judged, because multipathd
  raises it itself. FC `dev_loss_tmo` infinity (runtime rport value, or
  computed without runtime data) is a WARNING (`dev_loss_tmo is infinity
  on <rports>: dead path devices are never removed, use a finite
  dev_loss_tmo`), except with `no_path_retry queue`, where multipathd sets
  it itself and the queueing is the finding.
- Transport timeouts, judged per map from the runtime sysfs values read via
  the slave symlinks (`rport-*` FC, `session<N>` iSCSI) and, without runtime
  data, from the effective values computed from the config:
  - FC: `fast_io_fail_tmo` off (configured, or switched off by multipathd
    because it is not below the effective `dev_loss_tmo`): **CRITICAL**
    (paths never fail while the link is down, no fencing until
    `dev_loss_tmo` expires).
  - iSCSI: `recovery_tmo` off or negative: CRITICAL; `recovery_tmo` above
    30 s: WARNING; NOP-Out disabled (`ping_tmo` or `recv_tmo` 0): WARNING.
  - Other transports: `fast_io_fail_tmo` missing, non-numeric or not below
    the effective `dev_loss_tmo`: WARNING.
- The daemon never refuses to start because of a config value: a stopped
  daemon fences nothing, and the values are per map and change at runtime.
  All findings are continuous per-map status issues.
- The core retains the config per map: a poll that cannot identify the map
  (`vend`/`prod` `"##"` of a map without paths, a failed config query, an
  empty reply) keeps the previous config, transport and timeouts. A map in
  `Fenced` or `Escalated` that vanishes from a successful reply is
  forgotten (CRITICAL issue cleared, WARNING logged).
- `queue_without_daemon yes`: WARNING (queues forever if multipathd dies).
- Config entries belong in a `devices` entry (or `overrides`) when the
  array has a built-in hwtable entry: the hwtable entry beats `defaults`
  (the lab's `LIO-ORG` entry sets `no_path_retry 12`). The README says so.

New recommended defaults (README, man page, examples):

```text
defaults {
    polling_interval 5
    fast_io_fail_tmo 5
}
devices {
    device {
        vendor  "<array vendor>"
        product "<array product>"
        no_path_retry 12    # queue 60s, then fail I/O
        # dev_loss_tmo: leave at the hardware/kernel default, never "infinity"
    }
}
```

## Interfaces decided

- New CLI/env options on `pve-san-fenced`:
  `--kill-margin` / `PVE_SAN_KILL_MARGIN` (5),
  `--kill-timeout` / `PVE_SAN_KILL_TIMEOUT` (30),
  `--qemu-pid-dir` / `PVE_SAN_QEMU_PID_DIR` (`/var/run/qemu-server`),
  `--proc-root` / `PVE_SAN_PROC_ROOT` (`/proc`),
  `--sys-root` / `PVE_SAN_SYS_ROOT` (`/sys`).
  The last two exist for tests. Recording options are in the companion
  design. `--health-timeout` and `--vgs-command` from the earlier draft
  are dropped.
- Existing `--sysrq-char` keeps its meaning for the escalation.
- The decision message changes from "Rebooting node" to per-VM kill
  decisions; the status file reports per-map state.
- `pve-san-query` shows, per VM, whether it is protected, and why not
  (thin pool, raw multipath disk, ...).

## Testing

- Unit tests for the decision core with synthetic sequences (recovery
  before the deadline, kill at `off` + margin, zombie until timeout →
  escalate, `"on"` → escalate, `"-"` with `features '0'` → kill, PID reuse
  → no kill, multipathd unreachable during Failing).
- **Capture-driven tests**: the `show_maps_json` samples of the runs in
  `test-data/captures/iscsi-lab-2026-12-07/` (with their millisecond
  timestamps from the file names) are fed through the core, together with
  a discovery result built from the same run's baseline. Expected
  decisions per run, e.g.: `all-paths-recover` → no kill;
  `all-paths-kill-off` → kill at `off` + margin; `fail-all-paths` → kill
  after the debounce; `queue-kill-dead` → escalate (`"on"`);
  `unset-all-paths` → kill (`"-"`, `features '0'`); `single-path`,
  `paths-sequential` with one path left → no kill. The older FC captures
  `paths_disappear_*.json` cover pathless and vanished maps.
- Kill path tested against real spawned dummy processes in a temp PID dir
  whose cmdline carries `-id <vmid>`, never against real QEMU, including a
  zombie child that is not reaped.
- Discovery tests for the resolution chain, including storage ID ≠ VG name
  (the lab's case), `lvmthin` → warning, raw multipath disk → warning.
- PID directory listing: new file, changed PID and removed file, and
  requests merged while a discovery run is in progress.
- `mpath-mockd` scenarios for dead maps, recovery, and vanished maps in
  the end-to-end daemon tests.
- Replay of recordings (companion design).
- Anything that cannot be captured goes into `ERRATA.md` per test case.

## Test data

Available in `test-data/` (README per capture session):

- `captures/iscsi-lab-2026-12-07/`: items 1–7 of the earlier "Required
  test data" list on iSCSI (failure sequences with kill, `queue`, `fail`,
  unset `"-"`, config variants, QEMU process data, `vgs` timing), plus
  comparison runs with short timeouts and without the LVM sd filter.
- The older FC captures: healthy maps, a countdown with paths already
  removed (`"67 sec"`, 0 paths), expired queueing with 0 paths (`"off"`),
  and the pvesh qemu list including `pid`.

Missing, to be documented in `ERRATA.md` for the affected tests until
captured:

- **The PVE storage configuration** (`pvesh get /storage`,
  `/etc/pve/storage.cfg`): no capture contains it, but discovery now needs
  it. `pve-san-capture` gets it as a new baseline source (plan task), and
  the next lab or FC run records it. Until then the discovery tests use a
  storage list written to match the lab run's IDs (`san-storage-01` → VG
  `vg-san-01`, anonymized names as in the capture).
- FC: the effective `fc_remote_ports` timeouts are recorded by the FCoE lab
  captures (`captures/fcoe-lab-2026-12-11/`, 66/5 and 81/5) and checked
  against the computed values by a test. Still missing: a map flushed after
  `dev_loss_tmo` with a kill on a production SAN.
- The slave symlinks of `block/<dm>/slaves/*` and the `class/iscsi_*`
  attributes: the captures flatten the former and the iSCSI captures lack
  the latter (see `ERRATA.md`); generated trees cover them.
- HA/pvestatd reaction after a kill on a cluster (the lab has no HA).

## Constraints (from AGENTS.md)

- Pure Rust, no unsafe C libraries (`rustix` for `kill`).
- Modules under ~500 LoC: `src/lib.rs` (1526), `src/main.rs` (873),
  `src/config.rs` (996) and `libpve-san/src/lib.rs` (990) are already
  large; new logic goes into new modules, and code that the core replaces
  is removed from them.
- Manpages and README updated; semantic version bump to 0.4.0
  (behaviour change, pre-1.0).
- Mocks must not listen on real sockets.

## Order of work

The iSCSI lab captures are in `test-data/` (maintainer's decision,
2026-12-07: iSCSI shows the same failure behaviour as FC), so the plan is
written and executed now. FC captures from the production SAN are added
later and checked against the same tests. Hand-written fixtures are used
only for the gaps listed under "Test data", each documented in `ERRATA.md`.

## Left to the builder

- Module split and names, and the exact observation/action types.
- Exact status issue keys and log wording.
- How the driver schedules polls, discovery and liveness checks.

## Open items to verify on real hardware

- That pvestatd / HA react to the VG becoming unusable as expected and how
  long that takes (timing raised as a concern; no HA in the lab).
- The FC timeline with the production values (low `dev_loss_tmo`, low
  `no_path_retry`), including the map flush after the kill.
