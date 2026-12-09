# VM-level fencing and recorder Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace the node-wide SysRq fence of `pve-san-fenced` by killing
only the QEMU processes of VMs on thick LVM on a dead multipath map, with
SysRq as the verified last resort, and add a recorder plus replay tool so
real incidents become regression tests.

**Architecture:** A pure decision core (`src/fencing/`) turns timed
observations (multipathd maps, discovery results, PID directory listings,
kill and liveness results) into actions. The daemon's driver gathers the
observations, records them, calls the core and carries out the actions in
the blocking pool with timeouts. Discovery in `libpve-san` is rebuilt on
the PVE storage configuration (storage ID → VG), fixing the storage-ID bug.

**Tech Stack:** Rust 2021, tokio, serde/serde_json, clap (derive, env),
rustix (`process` feature for `kill`), tracing/log. No new C dependencies.

**Spec:** `docs/superpowers/specs/2026-10-22-vm-level-fencing-design.md`
and `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`. Read
both before starting any task.

## Global Constraints

- Follow `AGENTS.md` in full: inline `format!` args, collapsed `if`s,
  method references, no bool/`Option` positional params (or
  `/*param*/` comments), exhaustive `match`es, no `#[async_trait]`, RPITIT
  with `Send` for new async traits, private modules with explicit exports,
  modules under ~500 LoC excluding tests, no single-use helpers, pure Rust.
- `cargo build --workspace`, `cargo test --workspace`,
  `cargo clippy --workspace --all-targets` (no warnings), `cargo fmt
  --check`, `git diff --check` pass before every commit.
- Never edit `test-data/`. Hand-written fixtures live under
  `tests/fixtures/` (daemon) or `libpve-san/tests/fixtures/`, and every one
  of them gets an `ERRATA.md` entry naming the affected tests.
- Builds use `CARGO_TARGET_DIR` under `/var/tmp`, never under `$HOME`; use
  at most half of `nproc` jobs. Never kill a running cargo by PID.
- Mocks never listen on real sockets (`/run/multipathd.sock` etc.).
- Commits: summary ≤ 70 chars, blank line, verbose body, ending with
  `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`. Never amend.
- Option defaults (spec): `--kill-margin 5`, `--kill-timeout 30`,
  `--qemu-pid-dir /var/run/qemu-server`, `--proc-root /proc`,
  `--sys-root /sys`, `--record-max-mb 256`; env names
  `PVE_SAN_KILL_MARGIN`, `PVE_SAN_KILL_TIMEOUT`, `PVE_SAN_QEMU_PID_DIR`,
  `PVE_SAN_PROC_ROOT`, `PVE_SAN_SYS_ROOT`, `PVE_SAN_RECORD_DIR`,
  `PVE_SAN_RECORD_MAX_MB`. Existing options keep name and default.
- Release version 0.4.0 for every workspace crate (new crates start at
  0.4.0).

## Review Focus

- **PID reuse between discovery and kill**: a PID whose start time
  differs, or whose cmdline lacks `-id <vmid>`, is never signalled
  (tests in Task 9).
- **A zombie QEMU is "alive"**: an unreaped killed child keeps the map in
  Killing until `kill_timeout`, then escalates (Tasks 6 and 9).
- **`/proc` reads that hang**: liveness and kill run with a timeout; a
  timed-out liveness check counts as alive and leads to escalation, never
  to a stuck driver (Task 9, test with a blocking fake reader).
- **multipathd stops answering mid-incident**: a Failing map still gets
  its kill at the config deadline (Task 7).
- **A recorder with a full or stalled disk** never delays a poll or the
  escalation by more than 1 s (Task 13).

---

## Phase 1: discovery on the PVE storage configuration

### Task 1: PVE storage list in libpve-san

**Files:**
- Create: `libpve-san/src/storage.rs`
- Modify: `libpve-san/src/lib.rs` (module + exports), `libpve-san/src/pvesh.rs`
  (new query), `tools/pvesh-mock/src/main.rs` (serve `/storage`)
- Create: `libpve-san/tests/fixtures/storage-lab.json`,
  `libpve-san/tests/fixtures/storage-lab.cfg`
- Modify: `ERRATA.md`

**Interfaces:**
- Produces:
  - `pub enum StorageKind { Lvm { vgname: String }, LvmThin { vgname: String, thinpool: String }, Other(String) }`
  - `pub struct StorageDef { pub id: String, pub kind: StorageKind }`
    (`Debug, Clone, PartialEq, Eq, Serialize, Deserialize`)
  - `pub fn parse_storage_json(json: &str) -> PveSanResult<Vec<StorageDef>>`
    (output of `pvesh get /storage --output-format json`: objects with
    `storage`, `type`, `vgname`, `thinpool`)
  - `pub fn parse_storage_cfg(text: &str) -> PveSanResult<Vec<StorageDef>>`
    (`/etc/pve/storage.cfg`: `<type>: <id>` headers, indented
    `key value` lines)
  - `PveSanClient::list_storage(&self) -> PveSanResult<Vec<StorageDef>>`:
    pvesh mode runs the query with the existing pvesh timeout/backoff;
    local mode reads `storage.cfg` from the directory next to
    `local/qemu-server` (`/etc/pve/storage.cfg`; tests use the existing
    test-data-dir override).

- [ ] **Step 1: Write the fixtures.** `storage-lab.json` and
  `storage-lab.cfg` describe the lab with the anonymized names of the
  capture: `san-storage-01` type `lvm` vgname `vg-san-01`,
  `local` type `dir`, `local-lvm` type `lvmthin` vgname `pve`
  thinpool `data`. Add an `ERRATA.md` section "PVE storage configuration"
  stating no capture contains it yet and listing the tests of Tasks 1, 2
  and 8 that use these fixtures.
- [ ] **Step 2: Write failing tests** in `storage.rs`:
  `parses_storage_json` and `parses_storage_cfg` each assert the whole
  `Vec<StorageDef>` equals the three expected entries;
  `lvm_without_vgname_is_an_error` (returns `Err`);
  `unknown_type_is_other` (`nfs` → `StorageKind::Other("nfs")`).
- [ ] **Step 3: Run** `cargo test -p libpve-san storage` → FAIL (missing module).
- [ ] **Step 4: Implement** the parsers and `list_storage`; make
  `pvesh-mock` answer `get /storage` from `storage.json` in its data dir.
- [ ] **Step 5: Run** `cargo test -p libpve-san` → PASS.
- [ ] **Step 6: Commit** "libpve-san: read the PVE storage configuration".

### Task 2: protection resolution and QEMU PIDs

**Files:**
- Create: `libpve-san/src/protect.rs`, `libpve-san/src/qemu_pid.rs`
- Modify: `libpve-san/src/lib.rs` (new discovery entry point; remove
  `storage_to_dm_name`, `storage_to_dm_name_legacy` and the raw-storage
  matching chain), `libpve-san/src/model.rs`
- Test: unit tests in the new modules, `libpve-san/tests/integration_test.rs`

**Interfaces:**
- Consumes: `StorageDef`, `StorageKind` (Task 1), existing
  `sysfs::find_multipaths_for_dm`, `MpathDetector`.
- Produces (all `Debug, Clone, PartialEq, Eq, Serialize, Deserialize`):
  - `pub struct QemuProcess { pub pid: u32, pub start_time: u64 }`
  - `pub struct ProtectedVm { pub vmid: u64, pub name: String, pub maps: BTreeSet<String>, pub process: QemuProcess }`
  - `pub enum DiscoveryWarning { ThinOnMultipath { vmid: u64, disk: String, storage: String }, OtherOnMultipath { vmid: u64, disk: String, detail: String }, NoProcess { vmid: u64, reason: String } }`
  - `pub struct Discovery { pub vms: Vec<ProtectedVm>, pub warnings: Vec<DiscoveryWarning> }`
    (`vms` sorted by vmid)
  - `pub struct HostPaths { pub sys_root: PathBuf, pub proc_root: PathBuf, pub qemu_pid_dir: PathBuf }`
  - `PveSanClient::discover(&self, detector: &MpathDetector, paths: &HostPaths) -> PveSanResult<Discovery>`
  - `pub fn lv_dm_name(vg: &str, lv: &str) -> String` (dashes doubled in
    both parts, joined with `-`)
  - `pub fn read_qemu_process(paths: &HostPaths, vmid: u64) -> Result<QemuProcess, String>`:
    PID from `<qemu_pid_dir>/<vmid>.pid`, start time = field 22 of
    `<proc_root>/<pid>/stat` (parse after the last `)`), and
    `<proc_root>/<pid>/cmdline` (NUL-separated) must contain the
    consecutive args `-id`, `<vmid>`.

Resolution per disk (spec "Which VMs are protected"): skip `media=cdrom`
and `none`; split `<storage>:<volume>`; storage `Lvm` → dm name
`lv_dm_name(vgname, volume)` → maps via sysfs; any map found makes the
disk qualify. `LvmThin` whose VG device chain reaches a multipath map →
`ThinOnMultipath`. A disk value that is a `/dev/...` path resolving to a
multipath map, or a non-LVM storage whose block device chain reaches one
(only checked for `dir`/`zfspool` storages with a `path`/`pool` on a
dm device; anything else is skipped) → `OtherOnMultipath`. Spec item
`tpmstate0` joins the existing disk-key prefixes.

- [ ] **Step 1: Write failing tests:**
  - `lv_dm_name_doubles_dashes`: `lv_dm_name("vg-san-01", "lv-0001") == "vg--san--01-lv--0001"`.
  - `storage_id_differs_from_vg_name`: generated sysfs tree with
    `dm-1` named `vg--san--01-lv--0001` whose slave is the map `dm-0`
    (`dm/uuid` `mpath-3600...01`, name `mpatha`), storage fixture from
    Task 1, VM 100 config `scsi0: san-storage-01:lv-0001,size=3G`,
    `ide2: local:iso/x.iso,media=cdrom`, PID dir with `100.pid` → a
    spawned dummy (see below) → `Discovery { vms: [ProtectedVm { vmid: 100, name, maps: {"mpatha"}, process }], warnings: [] }`.
  - `thin_on_multipath_is_warned`: VM disk on `local-lvm` whose
    thin-pool device chain reaches `mpatha` → no `vms`, warning
    `ThinOnMultipath`.
  - `raw_mapper_disk_is_warned`: `scsi1: /dev/mapper/mpatha` →
    `OtherOnMultipath`.
  - `pid_with_wrong_cmdline_is_not_protected` and
    `missing_pid_file_is_not_protected` → `NoProcess` warning, VM absent
    from `vms`.
  - Dummy process helper for tests: spawn `sh -c 'sleep 600; :' -id 100`
    (the `; :` stops `sh` from exec'ing away its cmdline) and write its
    PID to the PID file; kill and reap it at the end of the test.
- [ ] **Step 2: Run** `cargo test -p libpve-san protect qemu_pid` → FAIL.
- [ ] **Step 3: Implement** `discover`, `lv_dm_name`, `read_qemu_process`;
  build `SanStorageInfo.multipath_devices` from the new resolution so
  `get_san_storage_info*` keep working for `pve-san-query`; delete the
  legacy name heuristics and their tests (no negative tests for them).
- [ ] **Step 4: Run** `cargo test -p libpve-san` → PASS. Existing tests
  that relied on storage ID = VG name get the Task 1 storage fixture
  instead (update their ERRATA entries).
- [ ] **Step 5: Commit** "libpve-san: resolve disks via storage config, learn QEMU PIDs".

### Task 3: capture and query tools follow the new discovery

**Files:**
- Modify: `tools/pve-san-capture/src/sources.rs` (baseline sources
  `pvesh_storage` = `pvesh get /storage --output-format json`,
  `storage_cfg` = copy of `/etc/pve/storage.cfg`),
  `tools/pve-san-capture/src/anonymize/harvest.rs` (storage IDs → `san-storage-NN`,
  `vgname` → `vg-san-NN`, thin pools → `lv-NNNN`),
  `tools/pve-san-query/src/main.rs` (per VM: protected / reason),
  `man/pve-san-capture.8`, `man/pve-san-query.1`
- Test: existing tests of both tools, plus new ones below.

**Interfaces:**
- Consumes: `PveSanClient::discover`, `Discovery`, `DiscoveryWarning` (Task 2).

- [ ] **Step 1: Write failing tests:** `harvests_storage_config` (pvesh
  JSON with storage `prod-san`, vgname `vg_prod` → both names in the
  dictionary with the expected placeholders, leak check clean on the
  anonymized text); `query_reports_unprotected_reason` (pve-san-query
  JSON output for the Task 2 thin fixture contains
  `"protected": false, "reason": "lvm-thin on multipath"`).
- [ ] **Step 2: Run** the two tests → FAIL.
- [ ] **Step 3: Implement** the sources, harvesting and query output;
  document both in the man pages.
- [ ] **Step 4: Run** `cargo test -p pve-san-capture -p pve-san-query` → PASS.
- [ ] **Step 5: Commit** "tools: capture storage config, show VM protection".

## Phase 2: the pure decision core

All core modules live in `src/fencing/`, exported from `src/fencing/mod.rs`
and re-exported from `src/lib.rs` as `pub mod fencing`. No module in
`src/fencing/` may use tokio, `std::fs`, `std::time::Instant`/`SystemTime`
or the global status tracker.

### Task 4: map model, queueing and map health

**Files:**
- Create: `src/fencing/mod.rs`, `src/fencing/map.rs`
- Modify: `src/lib.rs` (move `MultipathOutput`, `MultipathMap`,
  `PathGroup`, `MpathPath`, `parse_multipathd_response`,
  `map_matches_active_lun` into `src/fencing/map.rs`; add the fields)

**Interfaces:**
- Produces:
  - `MultipathMap` gains `pub(crate) queueing: Option<String>`,
    `pub(crate) features: Option<String>`, `pub(crate) sysfs: Option<String>`;
    all map types get `Serialize` too.
  - `pub enum Queueing { Checking(u32), Seconds(u32), Off, On, Unset, Unknown(String) }`
    with `pub fn parse(s: &str) -> Queueing` (`"12 chk"`, `"61 sec"`,
    `"off"`, `"on"`, `"-"`).
  - `pub enum MapNote { MissingPathGroups, MissingDmState }`
  - `pub struct MapHealth { pub dead: bool, pub notes: Vec<MapNote> }`
  - `pub fn assess(map: &MultipathMap) -> MapHealth`: the exact rules of
    today's `is_map_dead`, but notes instead of status-tracker calls.
  - `pub fn queue_releases_io(map: &MultipathMap) -> Option<bool>`:
    `Off` → `Some(true)`; `Unset` → `Some(true)` unless `features`
    contains `queue_if_no_path`, then `Some(false)`; `On`, `Seconds`,
    `Checking` → `Some(false)`; `Unknown` or missing → `None`.
  - `pub fn queues_forever(map: &MultipathMap) -> bool`: `On`, or `Unset`
    with `queue_if_no_path` in `features`.

- [ ] **Step 1: Write failing tests:** `parses_queueing_values` (table of
  the five strings plus `"garbage"`); `assess_matches_old_rules` — move
  every existing `is_map_dead` test and convert it to compare whole
  `MapHealth` values; `unset_without_queue_if_no_path_releases_io` using
  the map of `test-data/captures/iscsi-lab-2026-12-07/20261207T190544Z-unset-all-paths/samples/show_maps_json/`
  sample with 0 active paths; `on_queues_forever` from the
  `20261207T185605Z-queue-kill-dead` samples.
- [ ] **Step 2: Run** `cargo test --lib fencing::map` → FAIL.
- [ ] **Step 3: Implement**; keep `is_map_dead` as a thin wrapper that
  turns notes into status issues until Task 10 removes the old fencer.
- [ ] **Step 4: Run** `cargo test --workspace` → PASS.
- [ ] **Step 5: Commit** "fencing: parse queueing state, pure map health".

### Task 5: core types and the per-map trigger

**Files:**
- Create: `src/fencing/types.rs`, `src/fencing/trigger.rs`, `src/fencing/core.rs`

**Interfaces:**
- Consumes: `MultipathMap`, `assess`, `Queueing`, `queue_releases_io`,
  `queues_forever` (Task 4); `Discovery`, `QemuProcess` (Task 2).
- Produces (types `Debug, Clone, PartialEq, Eq, Serialize, Deserialize`):
  - `pub struct CoreOptions { pub poll_interval_ms: u64, pub max_failures: u64, pub kill_margin_ms: u64, pub kill_timeout_ms: u64 }`
  - `pub struct MapConfig { pub no_path_retry: Option<String>, pub polling_interval_s: Option<u64>, pub dev_loss_tmo: Option<String>, pub fast_io_fail_tmo: Option<String>, pub queue_without_daemon: Option<bool>, pub transport: Transport }`
    and `pub enum Transport { Fc, Iscsi, Other }` (Task 5 uses only the
    first two fields; Task 7 the rest)
  - `pub enum Observation { Maps(Result<Vec<MultipathMap>, String>), Config(BTreeMap<String, MapConfig>), Discovery(Result<Discovery, String>), PidDir(BTreeMap<u64, u32>), KillResult { vmid: u64, pid: u32, outcome: KillOutcome }, Liveness { vmid: u64, pid: u32, state: Liveness }, DiscoveryDone }`
    (`Config` is keyed by map name)
  - `pub enum KillOutcome { Sent, StartTimeChanged, AlreadyGone, Failed(String) }`
  - `pub enum Liveness { Alive, Zombie, Gone, Changed, TimedOut }`
  - `pub enum EscalationReason { KillTimeout { map: String, vmids: Vec<u64> }, QueuesForever { map: String }, NoQueueTime { map: String } }`
  - `pub enum Action { Kill { vmid: u64, process: QemuProcess, map: String }, CheckLiveness { vmid: u64, process: QemuProcess }, RunDiscovery, Escalate(EscalationReason), SetIssue { key: String, level: IssueLevel, message: String }, ClearIssue { key: String }, Log { level: IssueLevel, message: String } }`
  - `pub enum IssueLevel { Info, Warning, Critical }`
  - `pub struct FencingCore` with `pub fn new(options: CoreOptions) -> Self`
    and `pub fn step(&mut self, now_ms: u64, observation: &Observation) -> Vec<Action>`.
  - `trigger.rs`: `pub(crate) enum MapPhase { Healthy, Failing { since_ms: u64, dead_polls: u64, off_since_ms: Option<u64> }, Killing { deadline_ms: u64 }, Fenced, Escalated }`
    and `pub(crate) fn next_phase(phase: &MapPhase, now_ms: u64, map: Option<&MultipathMap>, config: Option<&MapConfig>, opts: &CoreOptions) -> (MapPhase, TriggerEvent)`
    with `pub(crate) enum TriggerEvent { None, Recovered, Kill, Escalate(EscalationReason) }`.

Trigger rules (spec "Per-LUN state machine"): dead when `assess` says so
or the map vanished from a successful `Maps` reply. Kill when
`dead_polls >= max_failures` **and** `now - off_since >= kill_margin`
(`off_since` set on the first poll where `queue_releases_io == Some(true)`).
`queues_forever` → `Escalate(QueuesForever)` after `max_failures`. Field
missing/unparseable → fallback deadline `since + max(max_failures ×
poll_interval, no_path_retry × polling_interval + kill_margin)`; config
`queue` there → `QueuesForever`; no numeric/`fail`/`0` value →
`NoQueueTime`, both after the debounce. A map seen healthy again from
`Failing` → `Recovered` (INFO log, no action); from `Fenced`/`Escalated`
only when it has an active path → `Healthy`, issue cleared.

- [ ] **Step 1: Write failing tests** in `trigger.rs` driving
  `next_phase` with hand-built maps (helper `map(name, queueing, active_paths, features)`)
  every 5000 ms, `max_failures 6`, `kill_margin 5000`:
  - `recovery_before_off_takes_no_action` (dead 3 polls, then healthy →
    `Recovered`, never `Kill`).
  - `kill_at_off_plus_margin`: dead with `"61 sec"`… then `"off"` at
    t=96_400 → `Kill` exactly at the first poll ≥ 101_400.
  - `fail_kills_after_debounce`: `"off"` from the first dead poll → `Kill`
    at the 6th dead poll.
  - `unset_features_0_kills`, `on_escalates_after_debounce`,
    `missing_queueing_uses_config_deadline` (`no_path_retry 12`,
    `polling_interval 5` → kill at since + 65_000),
    `missing_queueing_config_queue_escalates`,
    `missing_queueing_no_config_escalates_no_queue_time`.
  - `rearm_needs_active_path`: `Fenced` + pathless map stays `Fenced`;
    an active path → `Healthy`.
- [ ] **Step 2: Run** `cargo test --lib fencing::trigger` → FAIL.
- [ ] **Step 3: Implement** `types.rs`, `trigger.rs`, and the skeleton of
  `FencingCore::step` that keeps a `BTreeMap<String, MapPhase>` and maps
  `TriggerEvent`s to `Log`/`SetIssue` actions (kills come in Task 6).
- [ ] **Step 4: Run** `cargo test --lib fencing` → PASS.
- [ ] **Step 5: Commit** "fencing: core types and per-map kill trigger".

### Task 6: kills, liveness and escalation in the core

**Files:**
- Create: `src/fencing/kills.rs`
- Modify: `src/fencing/core.rs`

**Interfaces:**
- Consumes: everything from Task 5.
- Produces: the full `FencingCore::step` behaviour below; `pub fn
  map_states(&self) -> BTreeMap<String, String>` (phase names for the
  status file).

Behaviour (spec "Killing", "Fenced", "Escalate", spanned groups):
- The kill set of a triggered map is every `ProtectedVm` of the **last
  successful** `Discovery` whose `maps` intersect the map's group. A group
  is the set of maps that share at least one VM's `maps` (one VG over
  several LUNs). A VM already in the killed set is not killed twice.
- `Kill` actions are followed by `CheckLiveness` for every killed VM on
  every following `Maps` observation while Killing.
- `KillResult` `StartTimeChanged`/`AlreadyGone` and `Liveness`
  `Gone`/`Changed` mark the VM gone. `Alive`, `Zombie`, `TimedOut` keep it.
  `KillResult::Failed` keeps it alive (escalates at the timeout).
- All gone → `Fenced`, CRITICAL issue `map_<name>` "map X dead, VMs a, b
  killed". `deadline_ms = trigger time + kill_timeout_ms` passed with a VM
  not gone → `Escalate(KillTimeout { map, vmids })`, phase `Escalated`;
  `Escalate` is emitted once per core lifetime.
- A new `Discovery` that shows a protected VM (new vmid, or new
  `process`) on a map in `Fenced` → immediate `Kill`, phase back to
  `Killing` with a fresh deadline.
- A dead map with no protected VM: WARNING issue only, no kill/escalate.

- [ ] **Step 1: Write failing tests** in `core.rs` (helper builds a
  `Discovery` with VMs 100 on `{mpatha}`, 101 on `{mpatha, mpathb}`,
  102 on `{mpathc}`); each asserts the complete `Vec<Action>` of the
  relevant step:
  - `kills_every_vm_of_the_dead_map_once` (mpatha dies → kills 100, 101).
  - `spanned_group_kills_all_members` (mpathb dies → kills 100 and 101,
    since 101 joins mpatha and mpathb into one group).
  - `all_gone_is_fenced`, `zombie_until_timeout_escalates`
    (`Liveness::Zombie` until `kill_timeout` → `Escalate(KillTimeout)`),
    `timed_out_liveness_counts_as_alive`,
    `start_time_changed_counts_as_gone`.
  - `new_vm_on_fenced_map_is_killed_at_once`.
  - `dead_map_without_vms_only_warns`.
  - `uses_last_successful_discovery` (a later `Discovery(Err)` does not
    clear the kill set).
- [ ] **Step 2: Run** `cargo test --lib fencing::core` → FAIL.
- [ ] **Step 3: Implement** `kills.rs` (killed-VM bookkeeping) and wire it
  into `step`.
- [ ] **Step 4: Run** `cargo test --lib fencing` → PASS.
- [ ] **Step 5: Commit** "fencing: kill, verify and escalate in the core".

### Task 7: PID directory, discovery requests, multipathd outages, config issues

**Files:**
- Create: `src/fencing/pid_watch.rs`, `src/fencing/policy.rs`
- Modify: `src/fencing/core.rs`

**Interfaces:**
- Consumes: Tasks 5–6.
- Produces: `step` handling of `PidDir`, `DiscoveryDone`, `Maps(Err)`,
  `Config`.

Rules:
- `PidDir`: a vmid not in the previous listing, or with a different PID →
  one `RunDiscovery`. While a run is outstanding (between `RunDiscovery`
  and `DiscoveryDone`), further triggers set a pending flag; `DiscoveryDone`
  with the flag set → one more `RunDiscovery`. Removed files: nothing.
  The first listing after start only records.
- `Maps(Err)`: all maps Healthy → CRITICAL issue `multipathd`, nothing
  else. A map in Failing → it keeps its `since_ms`, and the fallback
  deadline from the last `Config` applies (Task 5 rule); at the deadline
  the kill proceeds; liveness checks keep being requested on every
  `Maps(Err)` too.
- `Config` + runtime maps → issues per spec "Config policy":
  `fail`/`0` → WARNING "VMs get I/O errors before they are killed";
  config `queue` while the runtime is not `On` → WARNING "configured but
  not active"; runtime `On` → CRITICAL "queues forever, node reset on
  failure"; `dev_loss_tmo` `infinity` or > 600 on a non-iSCSI map →
  WARNING (`MapConfig.transport == Iscsi` skips it); `fast_io_fail_tmo`
  not numeric, or not lower than a numeric `dev_loss_tmo` → WARNING
  (today's check, kept); `queue_without_daemon == Some(true)` → WARNING.
  Issues for a map are cleared when the condition is gone.
- `Discovery(Ok)` warnings → one WARNING issue per entry, key
  `unprotected_<vmid>` (message names disk and reason, e.g. "VM 101 disk
  scsi1 on LVM-thin pool on multipath, not protected"); keys absent from
  the next successful discovery are cleared.

- [ ] **Step 1: Write failing tests:** `new_pid_file_requests_discovery`,
  `changed_pid_requests_discovery`, `requests_merge_while_running`
  (three triggers during a run → exactly one follow-up `RunDiscovery`
  after `DiscoveryDone`), `removed_pid_file_does_nothing`,
  `multipathd_down_while_healthy_only_reports`,
  `multipathd_down_while_failing_kills_at_config_deadline`
  (`no_path_retry 12`, `polling_interval 5`, dead seen at 35_000,
  `Maps(Err)` from 40_000 → `Kill` at the first step ≥ 100_000),
  `config_queue_not_active_warns`, `runtime_on_is_critical`,
  `dev_loss_infinity_ignored_on_iscsi`, `dev_loss_infinity_warns_on_fc`,
  `discovery_warnings_set_and_clear_issues`.
- [ ] **Step 2: Run** `cargo test --lib fencing` → FAIL.
- [ ] **Step 3: Implement** `pid_watch.rs`, `policy.rs`, wire into `step`.
- [ ] **Step 4: Run** `cargo test --lib fencing` → PASS.
- [ ] **Step 5: Commit** "fencing: PID watch, multipathd outages, config policy".

### Task 8: capture runs drive the core

**Files:**
- Create: `src/fencing/capture.rs`, `tests/capture_replay_test.rs`,
  `tests/fixtures/iscsi-lab-storage.json` (copy of the Task 1 JSON
  fixture is fine; ERRATA entry)

**Interfaces:**
- Consumes: `Observation`, `FencingCore` (Tasks 5–7), `PveSanClient`
  resolution pieces (Task 2).
- Produces:
  - `pub struct TimedObservation { pub t_ms: u64, pub observation: Observation }`
  - `pub fn observations_from_capture(run_dir: &Path, storage: &[StorageDef]) -> Result<Vec<TimedObservation>, String>`:
    `Config` from `baseline/multipath_conf.conf` + `baseline/show_config_local.txt`
    (existing config parser, merged per map) at t=0; `Discovery` at t=0
    built from `baseline/pvesh_config_<vmid>.json`, `baseline/sys`,
    `baseline/qemu_<vmid>_{pid,stat,cmdline}.txt` and `storage`;
    one `Maps` per `samples/show_maps_json/<seq>-<t_ms>.json` at its
    `t_ms`; after the first `Kill` action of the replay, a `Liveness`
    per later sample derived from `kill.json` (`Zombie` from `zombie_ms`,
    `Gone` from `gone_ms`) — so the adapter is an iterator-like
    `pub fn replay_capture(run_dir, storage, options: CoreOptions) -> Result<Vec<(u64, Action)>, String>`
    that feeds the core and answers its `Kill`/`CheckLiveness` actions
    from `kill.json`.
- [ ] **Step 1: Write failing tests** in `tests/capture_replay_test.rs`
  with `CoreOptions { poll_interval_ms: 5000, max_failures: 6, kill_margin_ms: 5000, kill_timeout_ms: 30000 }`,
  asserting the filtered list of `Kill`/`Escalate` actions with times:
  - `all_paths_recover_no_action` (`20261207T184735Z-all-paths-recover`): empty.
  - `all_paths_kill_off_kills_after_margin` (`…184923Z-all-paths-kill-off`):
    one `Kill` of VM 100 at the first sample ≥ 101_400 and no `Escalate`.
  - `fail_all_paths_kills_after_debounce` (`…190022Z-fail-all-paths`).
  - `queue_kill_dead_escalates` (`…185605Z-queue-kill-dead`):
    `Escalate(QueuesForever)` after the debounce, no `Kill`.
  - `unset_all_paths_kills` (`…190544Z-unset-all-paths`).
  - `single_path_no_action`, `paths_sequential_no_action` while one
    path is left (check the README's timeline for where both are cut
    and assert accordingly), `short_timeouts_fail_all_paths_kills`.
  - `fc_pathless_and_expired_maps_kill`: feed
    `test-data/multipathd/show_maps_json/paths_disappear_{ok,failing,failed,back}.json`
    as a synthetic sequence (5 s apart, each repeated until the debounce
    passes, VM 100 protected on the map they contain): `failing`
    (`"67 sec"`, 0 paths) counts as dead but does not kill, `failed`
    (`"off"`, 0 paths) kills after the margin, `back` re-arms.
  - Exact expected `t_ms` values are read from each run's
    `events.jsonl`/`summary.txt` when writing the test and noted in a
    comment next to the assertion.
- [ ] **Step 2: Run** `cargo test --test capture_replay_test` → FAIL.
- [ ] **Step 3: Implement** `capture.rs`. If a run lacks a file the
  adapter needs, add the gap to `ERRATA.md` for that test instead of
  inventing data.
- [ ] **Step 4: Run** → PASS. If an expectation fails because the core is
  wrong, fix the core (Tasks 5–7 tests must still pass), not the
  expectation.
- [ ] **Step 5: Commit** "fencing: replay the iSCSI lab captures through the core".

## Phase 3: the I/O driver

### Task 9: process operations with timeouts

**Files:**
- Create: `src/procops.rs`

**Interfaces:**
- Consumes: `QemuProcess` (Task 2), `KillOutcome`, `Liveness` (Task 5),
  `read_qemu_process` parsing helpers (Task 2; export a
  `pub fn proc_start_time(proc_root: &Path, pid: u32) -> io::Result<Option<(u64, char)>>`
  from `libpve-san` returning start time and state char).
- Produces:
  - `pub async fn kill_checked(proc_root: &Path, process: QemuProcess, timeout: Duration) -> KillOutcome`
    (start time equal → `rustix::process::kill_process(.., Signal::KILL)`;
    differs → `StartTimeChanged`; no `/proc/<pid>` → `AlreadyGone`;
    timeout or error → `Failed(..)`)
  - `pub async fn liveness(proc_root: &Path, process: QemuProcess, timeout: Duration) -> Liveness`
    (`Z` state → `Zombie`; timeout → `TimedOut`)
  - Both run the work in `tokio::task::spawn_blocking` under
    `tokio::time::timeout`, and are `#[tracing::instrument]`ed.
- [ ] **Step 1: Write failing tests:** `kills_matching_process` (dummy
  `sh -c 'sleep 600; :' -id 100` → `Sent`, then `liveness` reaches
  `Zombie` before the test reaps it and `Gone` after);
  `refuses_changed_start_time` (start time + 1 → `StartTimeChanged`,
  process still running); `absent_pid_is_already_gone`;
  `hanging_read_times_out` (proc_root is a FIFO-backed fake tree where
  `stat` is a named pipe nobody writes → `liveness` returns `TimedOut`
  within timeout + 200 ms).
- [ ] **Step 2: Run** `cargo test --lib procops` → FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** "procops: checked SIGKILL and liveness with timeouts".

### Task 10: driver, CLI options and removal of the old fencer

**Files:**
- Create: `src/driver.rs`, `src/driver/discovery.rs` (or
  `src/driver_discovery.rs`), `src/driver/inputs.rs` (maps/config/PID dir
  gathering)
- Modify: `src/main.rs` (options, start the driver; remove the inline
  loops), `src/lib.rs` (delete `Fencer`, `update_with_maps`,
  `discover_in_use_mpaths`, `is_map_dead` wrapper and their tests;
  `trigger_fencing` stays and is used for `Escalate`), `src/status.rs`
  (per-map state in the status file), `tests/integration_test.rs`,
  `tools/mpath-mockd` fixtures under `tests/fixtures/mpath/` if new
  `show maps json` variants are needed (ERRATA)

**Interfaces:**
- Consumes: `FencingCore`, `Observation`, `Action` (Tasks 5–7),
  `kill_checked`, `liveness` (Task 9), `PveSanClient::discover`,
  `HostPaths` (Task 2).
- Produces:
  - `pub struct DriverOptions { pub core: CoreOptions, pub socket: String, pub node: String, pub pvesh_command: Option<String>, pub discovery_interval: Duration, pub host: HostPaths, pub sysrq_chars: String, pub mode: FenceMode, pub op_timeout: Duration }`
    with `pub enum FenceMode { Live, Test }`.
  - `pub trait Recorder { fn maps_raw(&self, t_ms: u64, raw: &Result<String, String>); fn config(&self, t_ms: u64, text: &str, maps: &BTreeMap<String, MapConfig>); fn observation(&self, t_ms: u64, obs: &Observation); fn actions(&self, t_ms: u64, actions: &[Action]); fn flush_before_escalation(&self, max_wait: Duration); }`
    with a doc comment, and `pub struct NoRecorder` (all no-ops). The
    driver reports `Maps` and `Config` observations only through
    `maps_raw`/`config` (raw text, replay re-parses), all others through
    `observation`. Task 12 implements the real one.
  - `pub async fn run(options: DriverOptions, recorder: &dyn Recorder) -> !`
- The loop: one monotonic `Instant` taken at start; `t_ms` is
  milliseconds since then. Every poll: read maps (existing socket client
  with timeout) → `Maps`; list `*.pid` in `qemu_pid_dir` → `PidDir`;
  re-read multipathd config every discovery interval → `Config`.
  Discovery runs in its own task (as today, with backoff), its result is
  sent back over a channel and fed as `Discovery` + `DiscoveryDone`.
  Each observation goes to the recorder, then `step`, then the actions go
  to the recorder, then they are executed: `Kill` → `kill_checked` →
  `KillResult` fed back at once; `CheckLiveness` → `Liveness`;
  `SetIssue`/`ClearIssue` → status tracker; `Log` → log; `Escalate` →
  `recorder.flush_before_escalation(1 s)` then `trigger_fencing`.
  `FenceMode::Test`: `Kill` is logged as "would kill" and reported back as
  `KillOutcome::Sent` followed by `Liveness::Gone` on the next check;
  `Escalate` is logged only.
- New CLI options in `main.rs` with the Global Constraints defaults;
  `--test-mode` maps to `FenceMode::Test`. The old
  `validate_merged_device_config` rules go (Task 7 policy replaces them);
  `config.rs` keeps parsing and merging, plus a function that builds the
  per-map `MapConfig` (`pub fn map_configs(maps: &[MultipathMap], config_text: &str, sys_root: &Path) -> BTreeMap<String, MapConfig>`;
  transport from the resolved path of `<sys_root>/block/<sysfs>/slaves/*/device`:
  contains `/session` → `Iscsi`, `/rport-` → `Fc`, else `Other`).
  `DeviceConfig` and the parser learn `queue_without_daemon` (a
  `defaults`-only key) for it.
- [ ] **Step 1: Rewrite the integration tests** for the new behaviour
  (each test spawns the daemon with `--test-mode`, a temp PID dir with a
  dummy `-id 100` process, a temp pvesh data dir = copy of
  `test-data/pvesh` + `tests/fixtures/iscsi-lab-storage.json` as
  `storage.json`, and a generated sysfs tree under `--sys-root`):
  `test_integration_stable_healthy_paths` (no "would kill");
  `test_integration_sustained_failure_kills_vm` ("would kill VM 100
  PID <pid>" logged, status file CRITICAL with `map mpatha dead`);
  `test_integration_transient_failure_recovery` (no kill);
  `test_integration_queue_forever_escalates` ("would escalate");
  `test_integration_vanished_map_kills_vm`;
  `test_integration_new_vm_triggers_discovery` (write `101.pid` mid-run
  → discovery log line within 2 polls). Keep the other existing tests
  that still describe valid behaviour; drop the ones about the removed
  rules.
- [ ] **Step 2: Run** `cargo test --test integration_test` → FAIL.
- [ ] **Step 3: Implement** the driver, options, removals.
- [ ] **Step 4: Run** `cargo test --workspace`, clippy, fmt → PASS; check
  `wc -l src/*.rs src/*/*.rs` — `src/lib.rs` and `src/main.rs` must
  shrink, no new file over 500 LoC excluding tests.
- [ ] **Step 5: Commit** "pve-san-fenced: fence per VM through the decision core".

## Phase 4: recording and replay

### Task 11: anonymizer library crate

**Files:**
- Create: `libsan-anonymize/Cargo.toml` (version 0.4.0),
  `libsan-anonymize/src/lib.rs` + the moved modules
- Move: `tools/pve-san-capture/src/anonymize/*` → `libsan-anonymize/src/`
  (with their tests)
- Modify: root `Cargo.toml` (workspace member), `tools/pve-san-capture`
  (depend on it), `AGENTS.md` layout

**Interfaces:**
- Produces: the same public items `pve-san-capture` used before
  (dictionary, harvest functions, `anonymize`, `leaks`), now `pub` from
  `libsan_anonymize`.
- [ ] **Step 1:** Move the code with `git mv`, fix paths.
- [ ] **Step 2: Run** `cargo test --workspace` → PASS with the moved tests
  (no new tests: pure move).
- [ ] **Step 3: Commit** "libsan-anonymize: move the anonymizer out of pve-san-capture".

### Task 12: record format and writer

**Files:**
- Create: `src/record/mod.rs`, `src/record/format.rs`, `src/record/writer.rs`

**Interfaces:**
- Consumes: `Observation`, `Action`, `CoreOptions` (Task 5), `Recorder`
  (Task 10).
- Produces:
  - `pub const FORMAT_VERSION: u32 = 1;`
  - `pub enum RecordBody { Header(Header), Config { text: String, maps: BTreeMap<String, MapConfig> }, Maps { raw: Result<String, String> }, Observation(Observation), Action { observation_seq: u64, action: Action }, Recorder(RecorderEvent) }`
    serialised with `#[serde(tag = "kind", rename_all = "snake_case")]`;
    `Maps` keeps the raw reply text (spec), replay parses it.
  - `pub struct Record { pub seq: u64, pub t_ms: u64, pub wall: String, #[serde(flatten)] pub body: RecordBody }`
  - `pub struct Header { pub format: u32, pub daemon_version: String, pub host: String, pub options: CoreOptions, pub sysrq_chars: String, pub test_mode: bool, pub start_wall: String }`
  - `pub enum RecorderEvent { Dropped { count: u64 }, Rotated, IncidentStart { dir: String }, IncidentEnd, WriteError { message: String } }`
  - `pub struct FileRecorder` implementing `Recorder`:
    `pub fn start(dir: &Path, max_bytes: u64, header: Header) -> io::Result<FileRecorder>`;
    dedicated `std::thread`, `std::sync::mpsc::sync_channel(4096)`,
    `try_send` only; dir mode 0700, files 0600.
  - `maps_raw` writes `RecordBody::Maps`, `config` writes
    `RecordBody::Config`, `observation` writes `RecordBody::Observation`,
    `actions` writes one `RecordBody::Action` per action with the `seq` of
    the last observation record.
- [ ] **Step 1: Write failing tests:** `record_round_trip` (every
  `RecordBody` variant serialises and parses back equal);
  `writes_header_first_and_modes` (dir 0700, file 0600, first line
  `kind: header`); `full_channel_drops_and_counts` (writer thread parked
  by a test hook; 5000 `observation` calls return within 50 ms total; after
  unparking, a `recorder` record with `Dropped { count: 904 }` or more
  appears and `seq` has a matching gap).
- [ ] **Step 2: Run** `cargo test --lib record` → FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** "record: JSON Lines recording on a writer thread".

### Task 13: retention, incidents, size cap, escalation flush, CLI

**Files:**
- Create: `src/record/retention.rs`
- Modify: `src/record/writer.rs`, `src/main.rs` (`--record-dir`,
  `--record-max-mb`), `src/status.rs` (recording state and last error)

**Interfaces:**
- Consumes: Task 12.
- Rules (recorder spec "Where and how much"): segments in
  `<dir>/rolling/segment-<wall>.jsonl`, closed at 8 MiB or 1 h; while
  healthy keep the newest segments covering ≥ 30 min. Incident start
  (first `SetIssue` CRITICAL for a map, or for `multipathd`, seen in
  `actions`) → `<dir>/incident-<wall>/`, rolling segments moved in,
  writing continues there until every map is healthy for 10 min (the
  writer sees this from `ClearIssue` actions plus elapsed `t_ms`). Cap:
  delete oldest incidents first while a newer one remains, then cut
  rolling history, never the newest incident; still over → stop with a
  WARNING issue "recording stopped: size cap reached". Write error →
  WARNING issue, retry with a new segment after 60 s. Incident files are
  `fsync`ed on close. `flush_before_escalation(max_wait)` sends a flush
  request and waits on a reply channel with `recv_timeout(max_wait)`.
- [ ] **Step 1: Write failing tests** (time and sizes injected via a
  test constructor `FileRecorder::start_with_limits(dir, max_bytes, segment_bytes, segment_age_ms, keep_ms, quiet_ms, header)`):
  `rotates_by_size_and_age`, `healthy_history_is_bounded`,
  `incident_moves_history_and_ends_after_quiet_time`,
  `cap_deletes_oldest_incident_first`, `cap_never_deletes_newest_incident`,
  `write_error_sets_warning_and_retries` (read-only dir),
  `flush_before_escalation_is_bounded` (parked writer: returns within
  1.1 s).
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement**; wire `--record-dir`/`--record-max-mb` in
  `main.rs` (unset → `NoRecorder`).
- [ ] **Step 4: Run** `cargo test --workspace` → PASS.
- [ ] **Step 5: Commit** "record: rolling history, incidents and size cap".

### Task 14: replay library and pve-san-replay

**Files:**
- Create: `src/record/replay.rs`, `tools/pve-san-replay/` (Cargo.toml
  0.4.0, `src/main.rs`, `src/export.rs`), `man/pve-san-replay.1`
- Modify: root `Cargo.toml`, `debian/` packaging lists (install the
  binary and man page like `pve-san-capture`)

**Interfaces:**
- Consumes: `Record`, `RecordBody` (Task 12), `FencingCore`,
  `parse_multipathd_response` (Task 4), `observations_from_capture` /
  `replay_capture` (Task 8), `libsan_anonymize` (Task 11).
- Produces:
  - `pub fn read_recording(dir: &Path) -> Result<Vec<Record>, String>`
    (all segment files in name order; refuses `format` ≠ 1)
  - `pub struct ReplayResult { pub actions: Vec<(u64, Action)>, pub first_difference: Option<Difference>, pub incomplete: bool }`
  - `pub enum Difference { Missing { t_ms: u64, expected: Action }, Unexpected { t_ms: u64, got: Action }, Changed { t_ms: u64, expected: Action, got: Action } }`
  - `pub fn replay(records: &[Record], overrides: Option<CoreOptions>) -> ReplayResult`
    — `incomplete` when a `seq` gap falls on an observation record (gaps
    over `action`/`recorder` records are fine; the comparison then
    ignores the missing actions).
  - `pub fn recording_from_capture(run_dir: &Path, storage: &[StorageDef], options: CoreOptions) -> Result<Vec<Record>, String>`
    (uses Task 8, writes the actions it produced as `Action` records).
  - CLI: `pve-san-replay run <dir> [--no-compare] [--set key=value]...`
    (keys `kill_margin`, `kill_timeout`, `max_failures`,
    `poll_interval`, in seconds; any `--set` implies `--no-compare`; exit
    1 on a difference, 2 on incomplete), `export <dir> <out>` (anonymize
    every record line plus a `README.md` stub with header data; leak check
    failure → exit 1, no output dir left behind), `from-capture <run dir>
    <out> --storage <json>`.
- [ ] **Step 1: Write failing tests:** `round_trip_has_no_difference`
  (record a synthetic core run via `FileRecorder` into a temp dir, replay
  → `first_difference == None`); `changed_option_differs_at_kill`
  (override `kill_margin_ms` 10_000 → `Changed` at the kill record);
  `gap_on_observation_is_incomplete`; `every_lab_capture_converts`
  (all 15 runs through `recording_from_capture` + `replay` → no
  difference); `export_has_no_leaks_and_replays_equal` (export a
  recording made from `all-paths-kill-off` with real-looking names
  injected into the header host and storage IDs; anonymized replay gives
  the same action kinds and times); CLI tests in
  `tools/pve-san-replay/tests/` for exit codes 0/1/2.
- [ ] **Step 2: Run** → FAIL.
- [ ] **Step 3: Implement**; man page documents format version 1 and
  every record kind (spec "What is recorded").
- [ ] **Step 4: Run** `cargo test --workspace` → PASS.
- [ ] **Step 5: Commit** "pve-san-replay: replay, export and capture conversion".

## Phase 5: documentation, release, lab validation

### Task 15: docs and 0.4.0

**Files:**
- Modify: `README.md` (VM-level fencing, protected VMs, new recommended
  `multipath.conf` from the spec, remove `dev_loss_tmo infinity`
  everywhere, `devices` section note for hwtable entries, recorder),
  `man/pve-san-fenced.8` (new options, behaviour, status values,
  recording), `debian/pve-san-fenced.default` (new env vars commented),
  `debian/changelog` (0.4.0 entry), every `Cargo.toml` version → 0.4.0,
  `Cargo.lock`, `AGENTS.md` (layout: `src/fencing/`, `src/record/`,
  `libsan-anonymize/`, `tools/pve-san-replay`), `ERRATA.md` (final
  state of all entries added in this plan)
- [ ] **Step 1:** `grep -rn 'infinity\|health-timeout\|vgs-command\|Rebooting node' README.md man debian src`
  → only intended hits remain after editing.
- [ ] **Step 2:** Update the files.
- [ ] **Step 3: Run** `cargo build --workspace`, `cargo test --workspace`,
  clippy, fmt, `git diff --check`, `man -l man/pve-san-fenced.8 >/dev/null`
  and the same for `pve-san-replay.1` → all clean.
- [ ] **Step 4: Commit** "release: VM-level fencing and recorder, version 0.4.0".

### Task 16: lab validation run (needs the maintainer's go to start the VMs)

**Files:**
- Modify: `lab/iscsi-multipath/run-scenario.sh` (scenarios that run
  `pve-san-fenced --record-dir` in test mode and live mode next to
  `pve-san-capture`), `lab/iscsi-multipath/README.md`
- Create (after export): `test-data/recordings/iscsi-lab-<date>/` with
  `README.md` — new data, not an edit of existing test data.

- [ ] **Step 1:** Ask the maintainer before starting `san-target` and
  `pve-node` (start order: target first; shutdown: node first).
- [ ] **Step 2:** Build the static musl binaries, copy them with
  `60-tools.sh`; run the `all-paths-kill-off`, `fail-all-paths`,
  `queue-kill-dead` (test mode only: it would reset the node) and
  `all-paths-recover` equivalents with recording on, plus one capture
  each with the new storage-config sources.
- [ ] **Step 3:** `pve-san-replay export` each recording, check the
  leak check passed, `pve-san-replay run` each export → exit 0.
- [ ] **Step 4:** Add a replay test per recording to
  `tests/capture_replay_test.rs`; remove the ERRATA entries that the new
  storage captures close (switch those tests to the captured data).
- [ ] **Step 5:** Stop the VMs (node first), run the full checks, commit
  "test-data: add lab recordings of the new daemon".
