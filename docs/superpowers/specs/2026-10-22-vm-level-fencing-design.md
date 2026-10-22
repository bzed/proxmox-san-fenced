# VM-level fencing design

Date: 2026-10-22
Status: draft, awaiting maintainer approval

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

- A dead LUN causes `SIGKILL` of exactly the running VMs that use it, and
  nothing else on the node is touched.
- The kill only happens once it can succeed: after multipathd stopped
  queueing I/O for that map, so QEMU's in-flight I/O fails with EIO and
  the process can actually exit.
- A transient outage shorter than the queue time causes no action at all.
- The daemon verifies the result (QEMU processes gone, `vgs` and
  multipathd responsive) and escalates to the SysRq reset when it cannot.
- Configurations that queue I/O forever are rejected, because no kill can
  ever succeed on them.
- The wrong `dev_loss_tmo infinity` recommendation is removed everywhere;
  `dev_loss_tmo` goes back to its default.

## Non-goals

- Restarting or relocating VMs. Proxmox VE (pvestatd, and the HA manager
  for HA-managed VMs) is responsible for that once `vgs` shows the VG is
  no longer available on this node.
- Forcing queue expiry early (e.g. `disablequeueing` via the multipathd
  socket). Decided against: we let the configured timeouts run down.
- iSCSI-specific timeouts (`replacement_timeout`). The daemon targets FC
  SANs; iSCSI behaviour is not designed or tested here.

## Anti-goals (failure even if it "works")

- Killing a VM whose storage is healthy, or killing a process that is not
  that VM's QEMU (PID reuse).
- The daemon itself blocking forever on `vgs`, on multipathd, or on
  `/proc` of a D-state process, and therefore never escalating.
- Declaring the fence successful while a QEMU process for a killed VM
  still exists.

## Background: the multipath timeline

Taken from upstream `multipath.conf(5)`. For an FC link loss at `t0`:

1. `t0 + fast_io_fail_tmo`: the SCSI layer fails I/O on the remote port
   and multipathd marks the paths failed. A silently hanging path may take
   up to `checker_timeout` / the SCSI command timeout.
2. Last path failed + `no_path_retry × polling_interval` (the *queue
   time*): multipathd disables queueing, queued I/O fails with EIO. Only
   from here can a QEMU process with I/O on that map finish exiting after
   `SIGKILL`.
3. `t0 + dev_loss_tmo`: the `sdX` path devices are removed. The dm map
   itself stays while it is held open (by QEMU). After the kill multipathd
   can flush it, the VG disappears from `vgs`, and PVE notices.

Steps 2 and 3 can happen in either order, and the design does not depend
on it. If `dev_loss_tmo` is shorter than the queue time, the paths vanish
first while the countdown keeps running on the pathless map. The existing
capture `paths_disappear_failing.json` shows this: 0 paths, `"67 sec"`
left. `is_map_dead` already treats a pathless map as dead. If multipathd
disables queueing when the last path is deleted (`flush_on_last_del`),
`"off"` simply comes earlier. Because the kill follows the runtime
`queueing` field, either way is handled. That is why the default
`dev_loss_tmo` (low, around 10–30s depending on hardware and kernel) is
fine again, and no explicit value is recommended any more.

`multipath.conf(5)` says multipathd keeps `dev_loss_tmo` above
`no_path_retry × polling_interval` when `fast_io_fail_tmo` is set, but the
existing capture (configured `dev_loss_tmo 30`, queue time 75s) contradicts
that. The effective value per remote port is captured (Required test data
item 1). With `dev_loss_tmo infinity` step 3 never happens, which is why
that old recommendation was wrong.

Note on today's fencer (`Fencer::update_with_maps` in `src/lib.rs`): it
fires only when *all* active LUN groups failed (or one member of a spanned
`a+b` group). Because the new action is scoped per LUN, the new fencer
acts on *each* dead LUN independently.

## Behaviour

### Per-LUN state machine

Each monitored map (by name/WWID) has a state:

- **Healthy**: at least one usable path.
- **Failing { since }**: all paths dead (existing `is_map_dead` /
  vanished / latched-broken rules unchanged). `since` is the first poll
  at which it was seen dead. Returning to healthy before the kill deadline
  resets it to Healthy and logs the recovery, with no action taken.
- **Kill trigger** for a failing map. Primary signal is the runtime
  `queueing` field of `show maps json`, which multipathd fills per map
  (seen in `test-data/multipathd/show_maps_json/`):
  - `"<n> chk"`: numeric `no_path_retry`, paths available, not queueing.
  - `"<n> sec"`: all paths down, queueing, `n` seconds left.
  - `"off"`: not queueing: either `no_path_retry fail` or the countdown
    expired. Queued I/O has failed, QEMU can exit.
  - `"on"`: queues forever (`no_path_retry queue`): unsupported.
  - `"-"`: `no_path_retry` undefined; queueing then follows `features`
    (`queue_if_no_path` there means forever: unsupported; otherwise
    treated like `"off"`).

  The kill fires when the map has been dead for at least `max_failures`
  consecutive polls (existing debounce, unchanged) **and** `queueing` has
  been `"off"` for at least `kill_margin` (new option, default 5s, lets
  the EIO propagate). Fallback when the `queueing` field is missing or
  unparseable: `since + max(max_failures × poll_interval, queue_time +
  kill_margin)` with `queue_time = no_path_retry × polling_interval` from
  the merged multipathd config for that map.
  (The value semantics above follow `snprint_queueing` in multipath-tools
  `libmultipath/print.c` as I recall it; the `"on"`, `"-"` and
  `no_path_retry fail` cases are not captured yet, see Required test
  data.)
- **Killing**: at the deadline, the daemon resolves the running VMs that
  use this map and sends `SIGKILL` to each verified QEMU PID (see below).
  It then waits up to `kill_timeout` (new option, default 30s) for every
  killed PID to disappear.
- **Settling**: once all PIDs are gone, wait for multipathd to settle,
  then run the health check (both below).
- **Fenced**: health check passed. Status stays CRITICAL ("map X dead,
  VMs a, b killed") while the map is dead or absent. No repeated kills
  for the same VMs. If a *new* running VM shows up on a still-dead map
  (e.g. a local HA restart that somehow succeeded), it goes through the
  kill path again immediately (the deadline has already passed).
  *(Builder's call)* The map is re-armed (back to Healthy, issue cleared,
  INFO log) only when multipathd reports it with an active path again.
  This replaces the current "latched broken forever" rule for
  `permanently_broken_luns`: the latch still keeps a pathless or vanished
  map dead, but active paths reset it.
- **Escalate**: any of these triggers the existing `trigger_fencing`
  SysRq path:
  - a killed PID still exists after `kill_timeout`;
  - the health check's `vgs` does not return in time;
  - the map uses unsupported infinite queueing (see Config policy);
  - neither the runtime `queueing` field nor the multipathd config give a
    usable queue time for the map.

Several maps can be in different states at the same time. A VM using two
dead maps is killed once.

*(Builder's call)* A dead map that no running VM uses gets no action
beyond a WARNING, as today.

*(Builder's call)* Spanned groups (`a+b`, one VG over several LUNs): if
any member dies, the kill set is every VM using any member of the group.
A partial VG would never disappear from `vgs`, so PVE would not move the
remaining VMs either. This matches today's spanned-group rule.

### multipathd unreachable during a failure

Decided with the maintainer: while every map is healthy, an unreachable
multipathd keeps today's behaviour (CRITICAL, evaluation paused, no
action). If a map is already **Failing** when multipathd stops answering:

1. The kill falls back to the config-based deadline (`since + max(...)`
   above, using the last successfully read multipathd config). At that
   deadline the affected VMs are killed as usual. The kill itself does
   not need multipathd.
2. Without multipathd the settle state cannot be observed, so the daemon
   waits for the settle time limit (below), then runs `vgs` anyway.
3. `vgs` blocks past `health_timeout` → escalate. `vgs` returns →
   no reset, status stays CRITICAL until multipathd answers again.

*(Builder's call)* No `multipath -l` / `dmsetup` fallback probing: those
tools can block on the same dm devices, and `vgs` is the check that
actually matters to PVE.

`--test-mode` logs every decision (would kill VM X PID Y, would escalate)
without sending signals or writing SysRq.

### Finding and killing the QEMU process

- VM → map association comes from discovery. `discover_in_use_mpaths`
  currently returns only a set of LUNs; it must also return which running
  VMIDs use each LUN (the data already exists in
  `SanStorageInfo.multipath_devices`).
- Decided with the maintainer: only **discovered** VMs are handled, using
  the PID learned at discovery time. There is no scan at kill time (no
  `/sys/block/<dm>/holders` walk: device-mapper removes the device, and
  what happens to the holders then is unclear; no `/proc` search for
  QEMU processes). Discovery goes through pvesh/pmxcfs and may be stale
  or hanging during the outage, so the kill never waits for fresh
  discovery. It uses the **last successful** discovery, however old.
- PID learned at discovery: for each running VM, discovery reads
  `/var/run/qemu-server/<vmid>.pid` (directory configurable for tests)
  and records the PID together with its start time (`/proc/<pid>/stat`
  field 22) and a check that `/proc/<pid>/cmdline` contains `-id <vmid>`.
  *(Builder's call)* The PID file is used rather than the `pid` field of
  `pvesh get /nodes/{node}/qemu`, because it works the same in the local
  config mode (no pvesh) and in pvesh mode. A VM whose PID cannot be
  learned is logged with a WARNING status issue and is not protected
  until the next discovery.
- Instant discovery on new VMs (maintainer's request): on every
  monitoring poll, the daemon lists the `*.pid` files in the QEMU PID
  directory. Listing one local directory is cheap and needs no pmxcfs.
  A new PID file, or a PID file whose PID changed, wakes the discovery
  thread for an immediate run instead of waiting for
  `discovery_interval`. While a run is in progress, further triggers are
  merged into one follow-up run. *(Builder's call)* Polling instead of
  inotify: no new dependency, and the 5s poll cadence is fast enough.
  A removed PID file triggers nothing; the next regular discovery prunes
  that VM.
- At kill time, the learned PID is killed only if `/proc/<pid>` still
  exists with the **same start time**. Otherwise that QEMU instance has
  already exited (stopped, migrated, or restarted). The VM then counts as
  gone, and a restarted instance will be picked up by the next
  discovery. The PID is never killed when the start time differs.
- All `/proc` reads, kill, and liveness checks run off the async runtime
  (blocking pool or dedicated thread) with a timeout, since `/proc` of a
  D-state process can block.
- Liveness: the VM counts as gone only when `/proc/<pid>` no longer
  exists, or now belongs to a different process (start time in
  `/proc/<pid>/stat` field 22 differs from the one recorded at
  discovery). A zombie (`Z`) still counts as alive until it is reaped.

### Settling, then the health check

Decided with the maintainer: `vgs` must not be started while multipathd
still has failed devices, because a scan over a queueing or failing
device can hang. The point of the check is whether LVM works again once
the failure has been cleaned up.

**Settled** means multipathd's `show maps json`, across **all** maps on
the host (monitored or not), shows:
- no map in a queueing countdown (`queueing "<n> sec"`), and
- no path in a failed state (path `dm_st` failed/faulty, or the checker
  state failed/faulty). This applies to single failed paths in an
  otherwise healthy map too. Failed paths disappear once `dev_loss_tmo`
  removes them, or turn active again.

The daemon polls this every `poll_interval` after the kill.

**Settle time limit** (maintainer's formula, to cover LUNs failing one
after another): `number of multipath maps on the host × device timeout`,
counted from the kill. *(Builder's call)* With a low `dev_loss_tmo` the
queue countdown can outlast path removal, so the device timeout is
`max(dev_loss_tmo, queue_time) + kill_margin`, taking the largest value
over all maps:
- `queue_time` comes from the merged config as above.
- `dev_loss_tmo` is the effective value read from
  `/sys/class/fc_remote_ports/rport-*/dev_loss_tmo` (under `--sys-root`),
  falling back to a numeric value in the merged config, then to 600s
  (the kernel cap).

If the limit is reached without settling, run the health check anyway: a
blocking `vgs` then decides.

**Health check**: `vgs` (command configurable, default `vgs`) runs in a
**child process**, never in a thread. A thread stuck in a D-state
syscall cannot be cancelled; a child can be abandoned (logged, never
waited for). It must exit within `health_timeout` (new option, default
30s). The exit code is not judged: returning at all is the criterion,
because only a returning `vgs` lets pvestatd learn that the VG is gone.
Blocking past the timeout → escalate.

While one map is settling, another map can fail. Each map's kill still
happens on its own trigger. The health check runs once for all pending
maps, after the host has settled.

### Config policy

Evaluated per map, primarily on the runtime `queueing` field (`"on"`, or
`"-"` with `queue_if_no_path` in the map's runtime `features`), and
secondarily on the merged multipathd config (the existing `config.rs`
machinery) for warnings about values that are not yet active. Note that
the runtime `features` string shows `1 queue_if_no_path` for *numeric*
`no_path_retry` too while paths are up, so `features` alone never
decides:

- Runtime `queueing "on"`, or config `no_path_retry queue`:
  **unsupported**.
  Status CRITICAL with a clear message; the map's fencing action is the
  SysRq reset directly (kill could never succeed).
- Numeric `no_path_retry`: supported; queue time as above. No longer
  required to be larger than the fencing time — the old rule is reversed.
- `no_path_retry fail` / `0`: supported (queue time 0, VMs see I/O errors
  immediately, kill follows after the debounce). Status WARNING noting
  that VMs get I/O errors before they are killed.
- `dev_loss_tmo`: unset or any numeric value is fine. The old rules
  ("infinity or >= fencing time + 60", "greater than queue time") are
  removed. `infinity`, or a value above 600s: WARNING (paths are not
  removed in time, the VG does not disappear, and the settle limit grows
  accordingly).
- `fast_io_fail_tmo`: unchanged checks (numeric, lower than
  `dev_loss_tmo` when that is numeric).
- `queue_without_daemon yes`: WARNING (queues forever if multipathd dies).

New recommended defaults (README, man page, examples):

```text
defaults {
    no_path_retry 12        # queue 60s, then fail I/O
    polling_interval 5
    fast_io_fail_tmo 5
    # dev_loss_tmo: leave at the hardware/kernel default, never "infinity"
}
```

## Interfaces decided

- New CLI/env options on `pve-san-fenced`:
  `--kill-margin` / `PVE_SAN_KILL_MARGIN` (5),
  `--kill-timeout` / `PVE_SAN_KILL_TIMEOUT` (30),
  `--health-timeout` / `PVE_SAN_HEALTH_TIMEOUT` (30),
  `--vgs-command` / `PVE_SAN_VGS_COMMAND` (`vgs`),
  `--qemu-pid-dir` / `PVE_SAN_QEMU_PID_DIR` (`/var/run/qemu-server`),
  `--proc-root` / `PVE_SAN_PROC_ROOT` (`/proc`),
  `--sys-root` / `PVE_SAN_SYS_ROOT` (`/sys`).
  The last two exist for tests.
  Existing `--sysrq-char` keeps its meaning for the escalation.
- The decision message changes from "Rebooting node" to per-VM kill
  decisions; the status file reports per-map state.

## Testing

- Unit tests for the state machine with synthetic map sequences
  (recovery before deadline, kill at deadline, escalation paths).
- Kill path tested against real spawned dummy processes in a temp PID dir
  whose cmdline carries `-id <vmid>` (e.g. a small test helper binary),
  never against real QEMU.
- A `vgs` mock that can hang or return, selected via `--vgs-command`.
- PID directory watcher: new file, changed PID and removed file in a temp
  directory, and triggers merged while a discovery run is in progress.
- `mpath-mockd` scenarios for dead maps, recovery, and vanished maps.
- Anything that cannot be captured goes into `ERRATA.md` per test case.

## Required test data (capture before implementation)

`test-data/` is never edited by the implementation; these captures are
added by the maintainer from a real PVE node with an FC SAN before work
starts. Existing captures already cover: healthy maps (`"15 chk"`), a
countdown with paths already removed (`"67 sec"`, 0 paths), expired
queueing with 0 paths (`"off"`), and the pvesh qemu list including `pid`.

1. **Failure sequence with the new recommended config**
   (`no_path_retry 12`, `polling_interval 5`, `fast_io_fail_tmo 5`,
   `dev_loss_tmo` not set), a VM running on the LUN, `show maps json`
   every 5s from before the link loss until the map is gone, including
   the kill of the QEMU process. Also record the effective
   `/sys/class/fc_remote_ports/rport-*/{dev_loss_tmo,fast_io_fail_tmo}`
   before the failure.
   Needed because the existing sequence has no kill and no flush, does
   not record the effective timeouts, and starts only after the paths
   were gone. It also shows whether the `"N sec"` countdown is visible
   while failed paths are still present.
2. **`show maps json` with `no_path_retry queue`**, healthy and with all
   paths failed (expected `queueing "on"`).
3. **`show maps json` with `no_path_retry fail`**, healthy and failed
   (expected `"off"` in both).
4. **`show maps json` with `no_path_retry` unset** (hardware default),
   to capture the `"-"` case if the array's hwtable entry leaves it
   undefined.
5. **`show config local`** with the new recommended defaults, with a
   `devices`/`overrides` section setting `features "1 queue_if_no_path"`,
   and with `queue_without_daemon yes`.
6. **QEMU process data for one running VM**: `/var/run/qemu-server/<vmid>.pid`,
   `/proc/<pid>/cmdline` (raw, NUL-separated), `/proc/<pid>/stat`, and
   the matching `pvesh get /nodes/<node>/qemu --output-format json`
   entry, all taken at the same moment.
7. **`vgs`** stdout, stderr and exit code: healthy; during the failure
   while queueing (expected to hang: note how long); after queueing
   `"off"` with paths still present; after the map is flushed. Use the
   same `vgs` options pvestatd uses, if different from plain `vgs`.
8. **Evidence for the open items** (not unit-test input, but needed to
   set the defaults): timestamps from `SIGKILL` to the QEMU PID
   disappearing, once while queueing was still active and once after
   `"off"`; and the pvestatd / HA journal from the kill until the VM runs
   elsewhere.

All items are recorded with the `pve-san-capture` tool, designed
separately in `2026-10-22-fencing-data-collector-design.md`.

## Constraints (from AGENTS.md)

- Pure Rust, no unsafe C libraries (use the `rustix` crate for `kill`).
- Modules under ~500 LoC: `src/lib.rs` (1526), `src/main.rs` (873) and
  `src/config.rs` (996) are already large; new logic goes into new
  modules, not into these files.
- Manpages and README updated; semantic version bump to 0.4.0
  (behaviour change, pre-1.0; 0.3.0 is the release adding
  `pve-san-capture`).
- Mocks must not listen on real sockets.

## Order of work

The test data listed above is captured **before** the implementation
starts, with `pve-san-capture`, which is built first under its own design
and plan. The fencing plan is written and executed only after the
maintainer has added the captures to `test-data/`. All following tasks use real captures. Hand-written
fixtures (documented in `ERRATA.md`) are only for cases the maintainer
reports as impossible to capture.

## Left to the builder

- Module split and names.
- Exact status issue keys and log wording.
- How the state machine is driven from the existing monitoring loop.

## Open items to verify on real hardware

- That `SIGKILL` on a PVE QEMU process completes within `kill_timeout`
  once queueing has expired (expected from kernel behaviour, untested).
- That pvestatd / HA react to the VG disappearing as expected and how long
  that takes (timing raised as a concern).
