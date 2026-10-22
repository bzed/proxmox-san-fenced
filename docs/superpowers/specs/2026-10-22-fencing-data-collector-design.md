# Fencing test data collector design

Date: 2026-10-22
Status: draft, awaiting maintainer approval
Feeds: `2026-10-22-vm-level-fencing-design.md` (section "Required test
data")

## Intent

VM-level fencing has to be built and tested against real behaviour of
multipathd, the FC transport, LVM and QEMU during a SAN outage. Most of
that behaviour has never been captured. This tool runs on a PVE test node
with a few VMs on FC multipath storage, while the maintainer cuts FC
**externally** (switch ports, array mappings) in several variants. It
records everything the fencing work needs, as timestamped files that can
be copied into `test-data/` directly.

It is built and used **before** any fencing change is implemented.

## Goals

- One run = one scenario, recorded from a healthy baseline through the
  outage until the host has settled (or the operator stops it).
- Never hangs on a stuck device, multipathd, pvesh, or `vgs`: a hang is
  recorded as data (start time, "timed out after N s"), and recording
  goes on.
- Optionally kills one operator-chosen PID at a defined moment, and
  records how long it takes for that process to disappear.
- The output is anonymized consistently (same real value → same fake
  value across all files of a run), matching the style of the existing
  `test-data/`.
- Files that correspond to existing `test-data/` categories use the
  same raw format, so they can be copied over without conversion.

## Non-goals

- Cutting FC itself. The operator does that from outside the host.
- Interpreting or judging the data beyond a factual timeline summary.
- Being part of the fencing daemon's runtime.

## Anti-goals

- Killing anything other than the one PID the operator named.
- Writing to any device, multipath map, or PVE config. The tool only
  reads, apart from the optional kill.
- Leaking real WWIDs/WWPNs, hostnames, or VM names into anonymized
  output.

## Decided with the maintainer

- FC is cut externally. The tool only observes.
- The tool can kill a PID that the operator specifies. Nothing else is
  ever killed.

## Interface

Name: `pve-san-capture` (Rust, `tools/pve-san-capture`, workspace member,
man page `man/pve-san-capture.8`, shipped in the Debian package next to
`mpath-query`). Must run as root.

```
pve-san-capture --scenario <name> [--output-dir <dir>]
                [--interval <secs>] [--slow-interval <secs>]
                [--probe-timeout <secs>]
                [--kill-pid <pid> --kill-map <map name or WWID>
                 [--kill-when dead|queueing-off] [--kill-delay <secs>]]
                [--stop-when-settled] [--raw]
                [--socket <multipathd socket>] [--node-name <name>]
                [--pvesh-command <cmd>] [--vgs-command <cmd>]
                [--qemu-pid-dir <dir>]
```

- `--scenario`: free text label, becomes part of the run directory name.
  Suggested scenarios (documented in the man page, not enforced):
  `single-path`, `one-lun-all-paths`, `all-fc`, `luns-sequential`,
  `all-fc-recover` (paths come back), each optionally with a kill.
- `--interval` (default 1s): fast sampling, see Sources.
- `--slow-interval` (default 5s): slow sampling.
- `--probe-timeout` (default 30s): per probe. A probe that exceeds it is
  recorded as timed out. The child process is abandoned (not waited for),
  and the next sample of that source starts only after the hung child
  has exited, so hung probes don't pile up. The probe is then reported
  as "still blocked since T" in each later sample.
- `--kill-pid`/`--kill-map`: send `SIGKILL` to the PID once the map
  reaches the state given by `--kill-when` (default `queueing-off`),
  plus `--kill-delay` seconds (default 0). *(Builder's call)* `dead`
  uses the daemon's definition (`is_map_dead`): no usable path. Failed,
  faulty or ghost paths may still be listed, the map may have no paths,
  or it may have vanished. `dead` is the way to kill while queueing is
  still active. If the condition never occurs (e.g. `queueing "on"`, or
  the map vanishes before `"off"`), no kill is sent and `kill.json`
  records why.
  Before the kill, the tool checks that the PID's start time is still
  the one it recorded at startup; if not, it refuses and logs it.
  `--kill-pid` without `--kill-map` is an error.
- `--stop-when-settled`: stop automatically once, after at least one
  failure was seen, no map is counting down and no path is failed, and
  this held for `3 × slow-interval`. Otherwise the run stops on SIGINT
  or SIGTERM. Either way it writes the summary and exits cleanly.
- `--raw`: skip anonymization (output must then never be committed).

Defaults for socket, node name, pvesh and the PID dir match
`pve-san-fenced`.

## Sources

Every probe runs in a child process (or, for the multipathd socket, in a
worker thread with the existing socket timeouts of `libmultipath`) and is
timed: start timestamp, duration, exit status or "timed out".

**Baseline** (once, at start, and again at the end of the run):
- multipathd `show config local`, `show maps json`, `show topology`,
  `show status`
- `/etc/multipath.conf` and `/etc/multipath/conf.d/*`
- `/sys/class/fc_host/host*/{port_state,port_name,speed}`
- `/sys/class/fc_remote_ports/rport-*/{port_state,dev_loss_tmo,fast_io_fail_tmo,port_name,roles}`
- `/sys/block/sd*/device/{state,timeout}`, `/sys/block/dm-*/dm/{name,uuid}`,
  `/sys/block/dm-*/slaves/`
- `pvesh get /nodes/<node>/qemu --output-format json`, and per VM the
  same config data `pve-san-query` uses (its JSON output)
- per QEMU PID file in the PID dir: the file, `/proc/<pid>/cmdline` (raw
  bytes), `/proc/<pid>/stat`, `/proc/<pid>/status`
- `vgs` with the options pvestatd uses (stdout, stderr, exit code,
  duration), plus `vgs --reportformat json`
- versions: kernel, multipath-tools, lvm2, pve-manager, qemu-server
  (via `uname -r` and `dpkg-query`)

**Journal** (once, at the end): `journalctl -o short-iso-precise` from
run start to stop, for the kernel (`-k`), `multipathd`, `pvestatd`,
`pve-ha-lrm`, `pve-ha-crm`, `pvedaemon`, and `qemu.slice`. Each goes to
its own file under `final/journal/`. This covers how PVE/HA reacts after
a kill. It is anonymized like everything else.

**Config variants** (`no_path_retry queue`/`fail`/unset, `features`,
`queue_without_daemon`): the operator changes `multipath.conf` and
reloads multipathd between runs. The tool records the active config in
the baseline of each run.

**Fast samples** (`--interval`):
- multipathd `show maps json`
- `port_state` of all FC hosts and remote ports
- `/proc/<pid>/stat` of every QEMU PID from the baseline (state, start
  time; gone = recorded as gone)

**Slow samples** (`--slow-interval`):
- `vgs` (both forms)
- `pvesh get /nodes/<node>/qemu`
- `/sys/block/sd*/device/state`, `dm-*` list
- the PID dir listing

## Output

`<output-dir>/<UTC timestamp>-<scenario>/` (default output dir: current
directory):

```
meta.json            args, versions, host (anonymized), start/stop time
baseline/            baseline sources, one file per source
final/               the same sources again at the end
sys/                 baseline/final sysfs data as a mirrored tree, same
                     layout as test-data/sys (block/dm-0/dm/name, ...)
samples/<source>/<seq>-<ms since start>.<ext>
                     raw output per sample; show_maps_json samples are
                     plain multipathd JSON like test-data/multipathd/show_maps_json
probes.jsonl         one line per probe: source, seq, start, duration,
                     exit status | "timeout" | "still-blocked"
events.jsonl         derived state changes (see below)
kill.json            if a kill was configured: when the trigger fired,
                     when SIGKILL was sent, when the PID disappeared
                     (or that it did not, by the end of the run)
summary.txt          human-readable timeline built from events.jsonl
```

**Events** derived from the fast samples: for each map, changes of
`queueing`, `dm_st`, path count, and each path's `dm_st`/`chk_st`; map
appeared/vanished; FC port state changes; QEMU PID state changes
(running → D → Z → gone); probe started timing out or recovered.

## Anonymization

Decided with the maintainer: replace as much as possible, and at least
VG and LV names. Done in the tool, on everything written to disk
(including free text such as `show config local`, `multipath.conf`,
`/proc/<pid>/cmdline`, `vgs` output and the journal), unless `--raw` is
given.

Two layers, applied to every file:

1. **Dictionary of known real values.** These are collected from the
   structured sources at baseline and extended whenever a new value
   shows up:
   - WWIDs/map UUIDs; WWNN/WWPN (`port_name`, `node_name`,
     `host_wwnn`, ...); SCSI serials
   - the node name and other cluster node names (from pvesh)
   - VM names; VG names; LV names; PVE storage IDs
   - MAC addresses, SMBIOS/VM UUIDs, IP addresses from VM configs
   - `vend`/`prod`/`rev` of the arrays actually in use

   Each value is replaced, literally and longest first, by a stable
   placeholder wherever it appears. VG and LV names are also replaced in
   their device-mapper escaped form (`-` doubled, `<vg>-<lv>` as used by
   `libpve-san`), in `/dev/<vg>/<lv>` and in `/dev/mapper/` paths, so the
   VM → LV → dm mapping stays resolvable after anonymization.
2. **Pattern scrubbers** for values not in the dictionary: MAC
   addresses, UUIDs, IPv4/IPv6 addresses, `0x`-prefixed 16-hex WWNs, and
   33-hex-digit WWIDs starting with `3`. Each match is replaced by a
   placeholder that stays stable within the run.

Placeholders follow the existing `test-data` style: WWIDs like
`360000000000000000000000000000001`, MACs `02:00:00:00:00:NN`, UUIDs
`00000000-0000-0000-0000-0000000000NN`, VM names `test-vm-NNN`, node
names `pveNNN`. *(Builder's call)* VG names become `vg-san-NN`, LV names
`lv-NNNN`, storage IDs `san-storage-NN`, and vendor/product/rev
`VENDORNN`/`PRODUCTNN`/`REVNN`. Vendor names are replaced consistently,
including in hwtable sections of `show config local`, so the hwtable
still matches.

- The mapping is held in memory only and never written.
- *(Builder's call)* Kept as they are: user-friendly map names (`mpatha`),
  VMIDs, PIDs, dm/sd device names, and kernel/package versions. These
  are needed to make sense of the data and identify nothing.
- At the end of a run, the tool searches its output for every
  dictionary value (raw and escaped forms). Any hit is a bug: the run
  is marked failed in `meta.json` and the hit is printed (as a file and
  offset, never the value itself).

## Packaging and versioning

*(Builder's call)* The tool ships in the existing Debian package. It is
a new feature, so the release that adds it is 0.3.0. The VM-level fencing
release then becomes 0.4.0. New Rust crate dependency: `rustix` (Linux raw-syscall backend, no
libc) for `kill`.

This tool replaces the "small capture script" mentioned in the
VM-level fencing design.

## Constraints

- Pure Rust; `kill` via the `rustix` crate (raw syscalls, no unsafe C
  libraries).
- Reuse `libmultipath` for socket access and `libpve-san` for discovery
  where it fits. Discovery must run in a child or worker with a timeout,
  like every other probe.
- Modules under ~500 LoC; tests for the anonymizer, event derivation,
  kill trigger, settle detection and probe timeout, using
  `mpath-mockd`, `pvesh-mock`, a mock `vgs` that can hang, and spawned
  dummy processes. No real devices in tests.
- Man page, README tool list, and `AGENTS.md` repository layout updated.

## Left to the builder

- Module layout, internal types, exact event names and summary wording.
- Whether fast/slow sampling share one loop or run as separate tasks.
