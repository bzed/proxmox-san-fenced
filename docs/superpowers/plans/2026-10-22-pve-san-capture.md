# pve-san-capture Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build `pve-san-capture`, a read-only recording tool that captures multipathd, FC sysfs, QEMU process, pvesh, LVM and journal data on a PVE test node during externally cut FC outages, optionally kills one named PID, and writes anonymized, timestamped files ready for `test-data/`.

**Architecture:** A new workspace binary crate `tools/pve-san-capture`. A probe runner executes every data source either as a child process or as a file read on a dedicated thread, each with a timeout. A hung probe is recorded and never piles up. multipathd is queried through the installed `mpath-query` binary, so it is a child process like every other probe. A capture loop drives baseline, fast (1s) and slow (5s) sampling, derives state-change events, drives an optional kill controller, and on stop writes the final snapshot, the journal, a summary and a leak check. Every byte written goes through an anonymizer: a dictionary of real values harvested from structured sources, plus pattern scrubbers.

**Tech Stack:** Rust 2021, clap 4 (derive, env), tokio (rt, macros, process, time, signal, sync), serde/serde_json, regex, humantime, rustix (process feature) for `kill`.

**Spec:** `docs/superpowers/specs/2026-10-22-fencing-data-collector-design.md`. Context on why the data is needed: `docs/superpowers/specs/2026-10-22-vm-level-fencing-design.md`, section "Required test data".

## Global Constraints

- Pure Rust; no unsafe C libraries. `kill` via the `rustix` crate (`rustix::process::kill_process`), no `nix`, no `libc` calls.
- The tool never writes to devices, multipath maps or PVE config. The only side effect is the optional `SIGKILL` to the one `--kill-pid`.
- `test-data/` is never edited. Fixtures that tests generate (scripts, fake sysfs/proc trees) live in temp dirs created by the test.
- Mock daemons never listen on real sockets: use unique abstract sockets like the existing `tests/integration_test.rs` does.
- Modules under ~500 LoC excluding tests. Prefer private modules.
- AGENTS.md style: inline `format!` args; collapsed `if`s; method references over closures; no bool or `Option` positional params where an enum fits (use `/*param*/` comments otherwise); exhaustive `match` without wildcard arms where possible; no single-use helper functions; compare whole objects in tests; no tests of statically defined values.
- `cargo clippy --workspace --all-targets -- -D warnings`, `cargo fmt --check` and `git diff --check` pass before every commit. Commits: summary ≤ 70 chars, blank line, verbose description, ending with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
- Version stays 0.2.0 in every `Cargo.toml` until Task 10, which bumps the whole workspace to 0.3.0. `debian/rules` checks that all versions match.
- Placeholders (spec, "Anonymization"): WWID `36` + 31-digit counter (e.g. `360000000000000000000000000000001`), MAC `02:00:00:00:XX:XX`, UUID `00000000-0000-0000-0000-NNNNNNNNNNNN`, VM `test-vm-NNN`, node `pveNNN`, VG `vg-san-NN`, LV `lv-NNNN`, storage `san-storage-NN`, vendor/product/rev `VENDORNN`/`PRODUCTNN`/`REVNN`.
- Kept unanonymized: map names (`mpatha`), VMIDs, PIDs, dm/sd device names, kernel and package versions.

## Review Focus

1. **Anonymization breaks the data.** A replacement must never make JSON unparseable or shift a placeholder into the middle of another token. Expected: anonymized `show maps json` still parses into the same structure, with only values changed. Test in Task 4: `anonymized_maps_json_keeps_structure`.
2. **A real value leaks in a form the dictionary doesn't know.** WWIDs show up as `3…` (maps JSON), `mpath-3…` (dm uuid), `0x6…` (lsblk WWN, without the leading `3`), and in upper case. VG/LV names show up dm-escaped (`vg--a-lv--b`) and in `/dev/` paths. Expected: none of them survives. Test in Task 4: `learns_all_wwid_and_lvm_forms`.
3. **A hung probe piles up children every tick.** `vgs` stuck in D state must yield one child, then `still-blocked` records, never a second child. Test in Task 2: `blocked_source_is_not_restarted`.
4. **Killing the wrong process.** The PID was reused after startup. Expected: no signal is sent and `kill.json` records the refusal. Test in Task 8: `refuses_kill_on_start_time_mismatch`.
5. **Ctrl-C (SIGINT/SIGTERM) mid-run loses the result.** Expected: final snapshot, `summary.txt`, `meta.json` and the leak check are still written, with exit code 0. Test in Task 9: `sigint_writes_summary_and_meta`.

---

### Task 1: Crate scaffold and CLI

**Files:**
- Create: `tools/pve-san-capture/Cargo.toml`, `tools/pve-san-capture/src/main.rs`, `tools/pve-san-capture/src/cli.rs`
- Modify: `Cargo.toml` (workspace `members`, add `regex`, `humantime`, `rustix` to `[workspace.dependencies]`)

**Interfaces:**
- Produces (`cli.rs`, `pub(crate)`):
  - `struct Cli` (clap derive). Fields and defaults: `scenario: String` (required, `--scenario`); `output_dir: PathBuf` (`.`); `interval: u64` (1); `slow_interval: u64` (5); `probe_timeout: u64` (30); `kill_pid: Option<i32>`; `kill_map: Option<String>`; `kill_when: KillWhen` (`queueing-off`); `kill_delay: u64` (0); `stop_when_settled: bool`; `raw: bool`; `socket: String` (`libmultipath::DEFAULT_SOCKET` value, env `PVE_SAN_SOCKET`); `node_name: String` (hostname, env `PVE_SAN_NODE_NAME`); `pvesh_command` (`pvesh`, env `PVE_SAN_PVESH_COMMAND`); `vgs_command` (`vgs`, env `PVE_SAN_VGS_COMMAND`); `lvs_command` (`lvs`); `mpath_query_command` (`mpath-query`); `pve_san_query_command` (`pve-san-query`); `journalctl_command` (`journalctl`); `qemu_pid_dir: PathBuf` (`/var/run/qemu-server`, env `PVE_SAN_QEMU_PID_DIR`); `sys_root: PathBuf` (`/sys`); `proc_root: PathBuf` (`/proc`). The last two, and the `*_command` options, are documented as "for testing".
  - `enum KillWhen { Dead, QueueingOff }` (`clap::ValueEnum`, values `dead`, `queueing-off`).
  - `fn validate(cli: &Cli) -> Result<(), String>`.
- `main.rs` declares the modules, parses `Cli`, calls `validate` (error → stderr, exit 1). Later tasks add `capture::run`.

- [ ] **Step 1: Write the failing tests** in `cli.rs` `#[cfg(test)]`, using `Cli::try_parse_from`:
  - `kill_pid_without_kill_map_is_rejected`: `--scenario s --kill-pid 5` → `validate` is `Err`.
  - `kill_map_without_kill_pid_is_rejected`: same the other way round.
  - `scenario_with_path_separator_is_rejected`: `--scenario a/b` → `Err`. Allowed characters: `[A-Za-z0-9._-]`, non-empty.
  - `zero_interval_is_rejected`, and `slow_interval_below_interval_is_rejected` (`--interval 5 --slow-interval 1` → `Err`).
  - `valid_kill_configuration_is_accepted`: `--scenario all-fc --kill-pid 5 --kill-map mpatha --kill-when dead` → `Ok(())`, and `cli.kill_when == KillWhen::Dead`.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture` → FAIL (crate or functions missing).
- [ ] **Step 3: Implement** the crate (version `0.2.0`, license and authors as in `tools/pve-san-query/Cargo.toml`), `Cli`, `KillWhen` and `validate`. Use the same file header comment (AGPL notice) as the other tools. The crate doc comment in `main.rs` describes the tool. Hostname default: same approach as `get_default_node_name` in `src/main.rs`.
- [ ] **Step 4: Run** `cargo test -p pve-san-capture` → PASS. Then run `cargo clippy --workspace --all-targets -- -D warnings` and `cargo fmt --check`.
- [ ] **Step 5: Commit** `pve-san-capture: add crate skeleton and command line`.

### Task 2: Probe runner

**Files:**
- Create: `tools/pve-san-capture/src/probe.rs`

**Interfaces:**
- Produces (`pub(crate)`):
  - `enum ProbeSpec { Command { program: String, args: Vec<String> }, ReadFiles(Vec<PathBuf>) }`
  - `enum ProbeOutput { Command { exit_code: Option<i32>, stdout: Vec<u8>, stderr: Vec<u8> }, Files(Vec<(PathBuf, Result<Vec<u8>, String>)>) }`
  - `enum ProbeOutcome { Completed(ProbeOutput), TimedOut, StillBlocked { since_ms: u64 }, SpawnFailed(String) }`
  - `#[derive(Serialize, Debug, PartialEq)] struct ProbeRecord { source: String, seq: u64, start_ms: u64, duration_ms: u64, status: ProbeStatus, exit_code: Option<i32> }` with `#[serde(rename_all = "kebab-case")] enum ProbeStatus { Completed, Timeout, StillBlocked, SpawnFailed }`
  - `struct ProbeRunner`; `fn new(timeout: Duration, run_start: Instant) -> Self`; `async fn run(&mut self, source: &str, seq: u64, spec: ProbeSpec) -> (ProbeRecord, ProbeOutcome)`.
- Behaviour: `Command` runs via `tokio::process::Command` with `kill_on_drop(false)`, stdin null, stdout/stderr piped, under `tokio::time::timeout`. On timeout the child handle is kept in a per-source map. `ReadFiles` reads every file on one `std::thread::spawn`ed thread, reporting back over `std::sync::mpsc` with `recv_timeout`. On timeout the `JoinHandle` is kept. On the next `run` for that source: if the kept child or thread has finished, drop it and run normally; otherwise return `StillBlocked { since_ms }` without starting anything. A timed-out child gets one `start_kill()` attempt (harmless if it is in D state) but is never waited for synchronously. Times are milliseconds since `run_start`.

- [ ] **Step 1: Write the failing tests** (`#[tokio::test]`):
  - `command_output_is_captured`: `sh -c 'echo out; echo err >&2; exit 3'` → `ProbeOutcome::Completed(ProbeOutput::Command { exit_code: Some(3), stdout: b"out\n", stderr: b"err\n" })`. The record has `status: Completed`, `exit_code: Some(3)`.
  - `slow_command_times_out`: timeout 200ms, `sleep 5` → `TimedOut`, record `status: Timeout`, `duration_ms` ≥ 200 and < 1000.
  - `blocked_source_is_not_restarted`: timeout 200ms. First `run("vgs", …)` of `sh -c 'echo started >> $MARKER; sleep 2'` (MARKER = file in a temp dir) → `TimedOut`. An immediate second run → `StillBlocked`. Then `$MARKER` holds exactly one line. After 2.5s a third run executes again (two lines).
  - `missing_program_is_spawn_failed`: program `/nonexistent/x` → `SpawnFailed(_)`.
  - `files_are_read_with_individual_errors`: one existing file, one missing → `Files` with `Ok(content)` and `Err(_)` in input order.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture probe` → FAIL.
- [ ] **Step 3: Implement** `probe.rs` as described.
- [ ] **Step 4: Run** `cargo test -p pve-san-capture probe` → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: add probe runner with timeout and hang tracking`.

### Task 3: multipathd map model

**Files:**
- Create: `tools/pve-san-capture/src/maps.rs`

**Interfaces:**
- Produces (`pub(crate)`):
  - Serde structs for `show maps json`: `Map { name: String, uuid: String, queueing: Option<String>, features: Option<String>, dm_st: Option<String>, path_groups: Option<Vec<PathGroup>> }`, `PathGroup { dm_st: Option<String>, paths: Option<Vec<MapPath>> }`, `MapPath { dev: Option<String>, dm_st: Option<String>, chk_st: Option<String> }`. Unknown fields are ignored.
  - `fn parse_maps(json: &str) -> Option<Vec<Map>>` (top-level `{"maps": [...]}`).
  - `enum Queueing { Checks(u32), Seconds(u32), Off, On, Undefined, Unknown(String) }` and `fn parse(value: &str) -> Queueing`: `"<n> chk"`, `"<n> sec"`, `"off"`, `"on"`, `"-"`, anything else.
  - `fn is_dead(map: &Map) -> bool`: the same semantics as `is_map_dead` in `src/lib.rs` (missing `path_groups` → alive; a group with `dm_st` offline/failed is skipped; a path counts as usable unless its `dm_st` is failed/faulty/ghost; a missing path `dm_st` counts as usable; no usable path in any group → dead). It is reimplemented here because the daemon version writes to the global status tracker.
  - `fn is_settled(maps: &[Map]) -> bool`: no map with `Queueing::Seconds(_)`, and no path whose `dm_st` is `failed` or whose `chk_st` is `faulty`, `shaky` or `i/o timeout`.

- [ ] **Step 1: Write the failing tests**, reading the fixtures from `test-data/multipathd/show_maps_json/` via `env!("CARGO_MANIFEST_DIR")/../../test-data/...`:
  - `queueing_values_parse`: `"15 chk"` → `Checks(15)`, `"67 sec"` → `Seconds(67)`, `"off"` → `Off`, `"on"` → `On`, `"-"` → `Undefined`, `"x"` → `Unknown("x")`.
  - `dead_maps_match_daemon_semantics`: dead per map name: `failed_all_timeout.json` mpatha true; `failed_ghost_only.json` true; `paths_disappear_failed.json` true; `mpatha_active_mpathb_failed.json` → `[("mpatha", false), ("mpathb", true)]`; `all_active_running.json`, `disabled_pg_active_path.json`, `some_undef_some_active.json` false.
  - `settled_detection`: `all_active_running.json` true; `paths_disappear_failed.json` true (`off`, 0 paths); `paths_disappear_failing.json` false (`67 sec`); `failed_all_timeout.json` false (failed paths still listed); `mpatha_active_mpathb_failed.json` false.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture maps` → FAIL.
- [ ] **Step 3: Implement** `maps.rs`.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: add multipathd map model and state checks`.

### Task 4: Anonymizer core

**Files:**
- Create: `tools/pve-san-capture/src/anonymize/mod.rs`, `tools/pve-san-capture/src/anonymize/scrub.rs`

**Interfaces:**
- Produces (`pub(crate)`):
  - `enum ValueKind { Wwid, Wwn, Serial, NodeName, VmName, VgName, LvName, StorageId, Mac, Uuid, Ipv4, Ipv6, Vendor, Product, Revision, Tag }`
  - `struct Anonymizer`; `fn new() -> Self`; `fn disabled() -> Self` (for `--raw`: every method is a no-op or pass-through).
  - `fn learn(&mut self, kind: ValueKind, real: &str)`. Ignores values shorter than 3 characters and values that are already placeholders. Also learns derived forms that map to the matching derived placeholder:
    - `Wwid`: the upper-case form, and `0x` + the value without its leading `3` (the lsblk WWN form), lower and upper case.
    - `Wwn`: lower and upper case, with and without `0x`.
    - `VgName`/`LvName`: the dm-escaped form (`-` → `--`).
  - `fn anonymize(&mut self, input: &[u8]) -> Vec<u8>`. First the dictionary: literal replacement, longest real value first, only where the match is not bordered by `[A-Za-z0-9]` on either side. Then the scrubbers from `scrub.rs`, which `learn` every match (so the same value gets the same placeholder later in the run) and replace it. Non-UTF-8 input: treat it lossily only for matching and write the original bytes outside matches. Use `regex::bytes`.
  - `fn anonymize_dictionary_only(&mut self, input: &[u8]) -> Vec<u8>` for `meta.json`, so version strings are not hit by the IP scrubber.
  - `fn leaks(&self, data: &[u8]) -> Vec<usize>`: byte offsets of any learned real value (all forms), using the same border rule.
- `scrub.rs` patterns (case-insensitive), in this order: MAC `[0-9a-f]{2}(:[0-9a-f]{2}){5}`; UUID `[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}`; WWN `0x[0-9a-f]{16}`; WWID `3[0-9a-f]{32}`; IPv4 with octets ≤ 255; IPv6 only if the candidate contains `::` or has 8 groups (so `10:00:00` timestamps never match). All are bordered by non-alphanumerics.

- [ ] **Step 1: Write the failing tests**:
  - `same_value_gets_same_placeholder`: learn `Wwid "368caaaaaaaaae2069fb9e3e1000001c4"`, then anonymize two inputs containing it → both contain `360000000000000000000000000000001`, and neither contains the original.
  - `learns_all_wwid_and_lvm_forms`: learn that WWID, `VgName "san-vg-a"`, `LvName "vm-104-disk-0"`. Input: `mpath-368caaaaaaaaae2069fb9e3e1000001c4 368CAAAAAAAAAE2069FB9E3E1000001C4 0x68caaaaaaaaae2069fb9e3e1000001c4 /dev/san-vg-a/vm-104-disk-0 /dev/mapper/san--vg--a-vm--104--disk--0`. Output == `mpath-360000000000000000000000000000001 360000000000000000000000000000001 0x60000000000000000000000000000001 /dev/vg-san-01/lv-0001 /dev/mapper/vg--san--01-lv--0001`. Upper-case input becomes the plain placeholder.
  - `border_rule_protects_longer_tokens`: learn `VmName "web"` → `"web webserver web."` becomes `"test-vm-001 webserver test-vm-001."`.
  - `longest_value_wins`: learn `StorageId "storage"` and `StorageId "storage-pool-002"` → `"storage-pool-002:vm"` has the long form replaced as a whole.
  - `scrubbers_replace_unknown_values`: input with MAC `BC:24:11:AA:BB:CC`, UUID, `10.1.2.3`, `fe80::1`, `0x51402ec001bd6558` and the timestamp `2026-10-22T10:00:00.123+0200` → everything is replaced except the timestamp, which stays byte-identical.
  - `anonymized_maps_json_keeps_structure`: anonymize `test-data/multipathd/show_maps_json/mpatha_active_mpathb_failed.json` after learning its uuids and wwns → `serde_json::from_slice::<serde_json::Value>` succeeds. The anonymized document equals the original with only the learned string values substituted (compare whole `Value`s after applying the same substitution to the original's string leaves).
  - `leaks_finds_remaining_values`: after learning, `leaks(b"x 368caaaaaaaaae2069fb9e3e1000001c4")` → `vec![2]`. `Anonymizer::disabled().anonymize(x) == x`.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture anonymize` → FAIL.
- [ ] **Step 3: Implement** `anonymize/mod.rs` and `anonymize/scrub.rs`.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: add consistent anonymizer with leak detection`.

### Task 5: Harvesting real values

**Files:**
- Create: `tools/pve-san-capture/src/anonymize/harvest.rs`

**Interfaces:**
- Consumes: `Anonymizer::learn`, `ValueKind` (Task 4).
- Produces (`pub(crate)`). Each function takes `&mut Anonymizer` plus the raw source bytes, parses leniently, and silently ignores unparseable input:
  - `fn harvest_maps(anon, json: &[u8])`: map `uuid` → Wwid; `vend`/`prod`/`rev` → Vendor/Product/Revision; path `host_wwnn`/`host_wwpn`/`target_wwnn`/`target_wwpn` → Wwn.
  - `fn harvest_pvesh_qemu(anon, json)`: `name` → VmName; `tags` split on `;` → Tag.
  - `fn harvest_vm_config(anon, json)`: `name`, `tags`. For keys `(scsi|virtio|sata|ide|efidisk|tpmstate|unused)\d+`, the part before `:` → StorageId and the volume name up to `,` → LvName. `smbios1` `uuid=` and `vmgenid` → Uuid; `netN` MAC → Mac.
  - `fn harvest_nodes(anon, json)`: `pvesh get /nodes` entries' `node` → NodeName.
  - `fn harvest_lvm(anon, json)`: `vgs`/`lvs --reportformat json` (`report[].vg[].vg_name`, `report[].lv[].{lv_name,vg_name}`) → VgName/LvName.
  - `fn harvest_san_query(anon, json)`: `pve-san-query` output: `node` → NodeName, `vms[].name` → VmName, `vms[].disks[].storage` (split like the VM config), `block_devices[].{serial,model,uuid}` → Serial/Product/Uuid.
  - `fn harvest_sysfs_files(anon, files: &[(PathBuf, Vec<u8>)])`: files named `port_name`/`node_name` → Wwn; `vendor`/`model`/`rev` under `device/` → Vendor/Product/Revision.
  - The capture loop (Task 9) also learns the node name from `Cli` directly, as `NodeName`.

- [ ] **Step 1: Write the failing tests** against the real captures. After harvesting and then anonymizing the same input, the original value must be gone:
  - `harvests_vm_config`: `test-data/pvesh/get_nodes/config/104.json` → the anonymized output no longer contains `storage-pool-002`, `vm-104-disk-0`, `test-vm-001` or `customer-test`, and still parses as JSON.
  - `harvests_pvesh_qemu`: `test-data/pvesh/get_nodes/pve001_qemu.json` → no original `name` value is left.
  - `harvests_maps`: `test-data/multipathd/show_maps_json/all_active_running.json` → no `HUAWEI`, no `XSG1`, no original uuid, no `0x51402ec001bd6558`.
  - `harvests_lvm_report`: an inline `lvs` JSON report string (written in the test; there is no capture yet, see Task 10 ERRATA) → VG and LV names replaced, including the dm-escaped forms in a second input.
  - `harvests_sysfs_port_names`: `[("class/fc_remote_ports/rport-0:0-1/port_name", b"0x20388c426dfae206\n")]` → `0x20388c426dfae206` is replaced in later input.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture harvest` → FAIL.
- [ ] **Step 3: Implement** `harvest.rs`.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: harvest identifying values from structured sources`.

### Task 6: Run directory and sources

**Files:**
- Create: `tools/pve-san-capture/src/output.rs`, `tools/pve-san-capture/src/sources.rs`

**Interfaces:**
- Consumes: `ProbeSpec`, `ProbeOutput` (Task 2); `Anonymizer` (Task 4); `Cli` (Task 1).
- Produces (`pub(crate)`), `output.rs`:
  - `struct RunDir { root: PathBuf }`; `fn create(output_dir: &Path, scenario: &str, now: SystemTime) -> io::Result<RunDir>`. Directory name: `humantime::format_rfc3339_seconds(now)` with `-` and `:` removed (`20261022T100000Z`), then `-{scenario}`. Fails if it already exists.
  - `fn root(&self) -> &Path`.
  - `fn write(&self, anon: &mut Anonymizer, rel: &Path, data: &[u8]) -> io::Result<()>`: anonymizes, creates parents, writes.
  - `fn append_jsonl<T: Serialize>(&self, anon: &mut Anonymizer, file: &str, record: &T) -> io::Result<()>`.
  - `fn sample_path(source: &str, seq: u64, t_ms: u64, ext: &str) -> PathBuf` → `samples/{source}/{seq:06}-{t_ms:09}.{ext}`.
- Produces, `sources.rs`:
  - `struct Source { name: String, ext: &'static str, spec: ProbeSpec, layout: Layout }` with `enum Layout { SingleFile, SysTree }`. `SingleFile` writes the stdout (or the single file content) as `<name>.<ext>`, plus `<name>.stderr` when non-empty. `SysTree` writes each `ReadFiles` result under `<phase>/sys/` (`baseline/sys/`, `final/sys/`), mirroring its path relative to `--sys-root` like `test-data/sys`. The fast/slow FC state samples write one text file with `path value` lines instead.
  - `fn baseline_sources(cli: &Cli, vmids: &[u64]) -> Vec<Source>`. The same list is used for the final snapshot (`baseline/` vs `final/`). Contents, as in the spec "Sources/Baseline":
    - via `mpath-query --socket S --command C`: `show config local`, `show maps json`, `show topology`, `show status`
    - `ReadFiles` of `/etc/multipath.conf` and `/etc/multipath/conf.d/*` (under `/`, not `--sys-root`)
    - `SysTree` for `class/fc_host/host*/{port_state,port_name,node_name,speed}`, `class/fc_remote_ports/rport-*/{port_state,dev_loss_tmo,fast_io_fail_tmo,port_name,node_name,roles}`, `block/sd*/device/{state,timeout,vendor,model,rev}`, `block/dm-*/dm/{name,uuid}`; `block/dm-*/slaves/*` recorded as empty files named like the entries
    - `pvesh get /nodes --output-format json`, `pvesh get /nodes/<node>/qemu --output-format json`, and `pvesh get /nodes/<node>/qemu/<vmid>/config --output-format json` per vmid
    - `pve-san-query --node <node>`
    - per PID file in `--qemu-pid-dir`: the file itself, plus `<proc_root>/<pid>/{cmdline,stat,status}`
    - `vgs` pvestatd form: `--separator : --noheadings --units b --unbuffered --nosuffix --options vg_name,vg_size,vg_free,lv_count`. The tool's man page tells the operator to compare this against `lvm_vgs` in `/usr/share/perl5/PVE/Storage/LVMPlugin.pm` on the test node.
    - `vgs --reportformat json`, `lvs --reportformat json -o lv_name,vg_name,devices`
    - `uname -r`, `dpkg-query -W -f '${Package} ${Version}\n' multipath-tools lvm2 pve-manager qemu-server`
  - `fn fast_sources(cli: &Cli, pids: &[i32]) -> Vec<Source>`: `show maps json`; FC `port_state` of all hosts and rports (one `ReadFiles`); `<proc_root>/<pid>/stat` for each PID.
  - `fn slow_sources(cli: &Cli) -> Vec<Source>`: both `vgs` forms, `pvesh … /qemu`, `block/sd*/device/state`, the `dm-*` listing, and the PID dir listing (as `ReadFiles` of each `*.pid`).
  - `fn journal_sources(cli: &Cli, since: SystemTime, until: SystemTime) -> Vec<Source>`: `journalctl -o short-iso-precise --no-pager --since "<YYYY-MM-DD HH:MM:SS> UTC" --until …` with `-k`, `-u multipathd`, `-u pvestatd`, `-u pve-ha-lrm`, `-u pve-ha-crm`, `-u pvedaemon`, `_SYSTEMD_SLICE=qemu.slice`; one source each, written to `final/journal/<name>.log`.
  - `fn read_qemu_pids(pid_dir: &Path) -> Vec<(u64, i32)>`: `(vmid, pid)` from `<vmid>.pid` files, ignoring others.
  - Directory listing (`host*`, `rport-*`, `sd*`, `dm-*`): a plain `read_dir` with a name-prefix filter. No glob crate.

- [ ] **Step 1: Write the failing tests**:
  - `run_dir_name_and_collision`: `create(tmp, "all-fc", UNIX_EPOCH + 1_761_127_200s)` → name `20251022T100000Z-all-fc`. A second create with the same arguments → `Err`.
  - `write_anonymizes`: learned WWID written via `write` → the file content holds the placeholder.
  - `sample_path_format`: `sample_path("show_maps_json", 7, 1234, "json")` == `samples/show_maps_json/000007-000001234.json`.
  - `baseline_sources_cover_spec`: build a fake `--sys-root` tree in a temp dir with `class/fc_host/host1/port_state` and `class/fc_remote_ports/rport-1:0-0/dev_loss_tmo` → the `SysTree` source's file list contains both paths. The `Command` sources' `(program, args)` for `show maps json` equal `("mpath-query", ["--socket", S, "--command", "show maps json"])`.
  - `qemu_pids_are_read`: temp dir with `104.pid` ("1234\n") and `foo.txt` → `vec![(104, 1234)]`.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture output sources` → FAIL.
- [ ] **Step 3: Implement** `output.rs` and `sources.rs`. Neither reads the clock: callers pass `t_ms` and `SystemTime`.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: add run directory layout and source definitions`.

### Task 7: Events and summary

**Files:**
- Create: `tools/pve-san-capture/src/events.rs`, `tools/pve-san-capture/src/summary.rs`

**Interfaces:**
- Consumes: `Map`, `Queueing`, `is_dead` (Task 3); `ProbeRecord`, `ProbeStatus` (Task 2).
- Produces (`pub(crate)`):
  - `#[derive(Serialize, Debug, PartialEq)] #[serde(tag = "event", rename_all = "kebab-case")] enum Event`:
    - `MapAppeared { map }`, `MapVanished { map }`
    - `MapQueueing { map, from: Option<String>, to: Option<String> }`, `MapDmState { map, from, to }`, `MapDead { map, dead: bool }`, `MapPathCount { map, from: usize, to: usize }`
    - `PathState { map, dev, dm_st: Option<String>, chk_st: Option<String> }`
    - `FcPortState { port: String, from: Option<String>, to: Option<String> }`
    - `QemuState { pid: i32, from: Option<char>, to: Option<char> }` (`None` = gone)
    - `ProbeBlocked { source }`, `ProbeRecovered { source }`
  - `#[derive(Serialize)] struct TimedEvent { t_ms: u64, #[serde(flatten)] event: Event }`
  - `struct EventDeriver`; `fn new() -> Self`; `fn on_maps(&mut self, t_ms, maps: &[Map]) -> Vec<TimedEvent>`; `fn on_fc_ports(&mut self, t_ms, states: &[(String, String)]) -> Vec<TimedEvent>`; `fn on_qemu(&mut self, t_ms, states: &[(i32, Option<char>)]) -> Vec<TimedEvent>`; `fn on_probe(&mut self, record: &ProbeRecord) -> Vec<TimedEvent>` (`Timeout` → `ProbeBlocked` once; the next `Completed` → `ProbeRecovered`). The first call of each `on_*` only records state and returns no events.
  - `summary.rs`: `fn render_summary(scenario: &str, events: &[TimedEvent], kill: Option<&KillReport>) -> String`. One line per event: `+{secs}.{ms:03}s {description}`, e.g. `+12.345s mpatha queueing: 15 chk -> 67 sec`. A kill section is appended when given. `KillReport` comes from Task 8, so Task 7 defines `render_summary` without the kill parameter, and Task 8 adds it.

- [ ] **Step 1: Write the failing tests**:
  - `first_observation_emits_nothing`.
  - `map_transition_sequence`: feed `all_active_running.json`, `paths_disappear_failing.json`, `paths_disappear_failed.json` at t = 0, 1000, 2000 → the exact `Vec<Event>`s per step, compared whole. Expected at 1000: `MapQueueing { "15 chk" → "67 sec" }`, `MapDead { true }`, `MapPathCount { 16 → 0 }`. At 2000: `MapQueueing { "67 sec" → "off" }`. (Read the fixtures to confirm the counts and fill in the exact expected vectors.)
  - `map_vanishes`: maps `[mpatha, mpathb]` then `[mpatha]` → `MapVanished { mpathb }`.
  - `qemu_gone`: `[(10, Some('S'))]` then `[(10, Some('D'))]` then `[(10, None)]` → two `QemuState` events.
  - `probe_block_and_recover`: Timeout, StillBlocked, Completed → `[ProbeBlocked]`, `[]`, `[ProbeRecovered]`.
  - `summary_lines`: two fixed events → exact expected string.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture events summary` → FAIL.
- [ ] **Step 3: Implement** both modules.
- [ ] **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: derive state change events and render summary`.

### Task 8: Kill controller

**Files:**
- Create: `tools/pve-san-capture/src/kill.rs`
- Modify: `tools/pve-san-capture/src/summary.rs` (add the `kill: Option<&KillReport>` parameter)

**Interfaces:**
- Consumes: `KillWhen` (Task 1); `Map`, `Queueing`, `is_dead` (Task 3).
- Produces (`pub(crate)`):
  - `struct KillConfig { pid: i32, map: String, when: KillWhen, delay: Duration }`. `map` matches a map's `name` or `uuid`.
  - `#[derive(Serialize, Debug, PartialEq)] struct KillReport { pid: i32, map: String, when: String, triggered_ms: Option<u64>, sent_ms: Option<u64>, gone_ms: Option<u64>, outcome: KillOutcome }` with `#[serde(rename_all = "kebab-case")] enum KillOutcome { NotTriggered { reason: String }, Refused { reason: String }, SentStillAlive, Killed }`.
  - `struct KillController`; `fn new(cfg: KillConfig, proc_root: &Path) -> io::Result<Self>`: reads and stores the start time (field 22 of `<proc_root>/<pid>/stat`, parsed after the last `)`). Errors if the PID does not exist.
  - `fn observe_maps(&mut self, t_ms: u64, maps: &[Map]) -> KillAction` with `enum KillAction { Wait, SendNow }`. Trigger rule: for `Dead`, the map is dead (`is_dead`) or absent from `maps`. For `QueueingOff`, the map's `queueing` parses to `Off`, or to `Undefined` while `features` lacks `queue_if_no_path`. The first time the trigger holds, `triggered_ms` is set. `SendNow` is returned once `t_ms >= triggered_ms + delay`. With `QueueingOff`, a vanished map sets `NotTriggered { "map vanished before queueing turned off" }` permanently.
  - `fn send(&mut self, t_ms: u64, proc_root: &Path)`: re-reads the start time. On mismatch or a missing PID → `Refused` and no signal. Otherwise `rustix::process::kill_process(Pid::from_raw(pid), Signal::KILL)` and set `sent_ms`.
  - `fn observe_pid(&mut self, t_ms: u64, proc_root: &Path)`: after sending, `gone_ms` is set once `<proc_root>/<pid>` is missing or its start time differs.
  - `fn finish(self) -> KillReport`. Never triggered → `NotTriggered { reason }`, where the reason names the last seen `queueing` value. Sent but not gone → `SentStillAlive`.

- [ ] **Step 1: Write the failing tests** (spawn `sleep 600` via `std::process::Command` as the victim):
  - `kills_when_queueing_turns_off`: maps where the target has `"67 sec"`, then `"off"` → `Wait`, then `SendNow`. After `send` plus `observe_pid` in a loop (≤ 2s), `finish()` == `KillReport { …, outcome: Killed }` with all three timestamps set. The child's `wait()` status shows signal 9.
  - `kill_delay_is_respected`: delay 2000ms → `Wait` at trigger + 1000, `SendNow` at trigger + 2000.
  - `dead_trigger_fires_while_queueing`: `--kill-when dead` with the `mpatha_active_mpathb_failed.json` map `mpathb` → `SendNow` immediately.
  - `refuses_kill_on_start_time_mismatch`: copy the victim's real `/proc/<pid>/stat` into a temp `proc_root`, construct the controller, then rewrite the temp stat with a different field 22. `send` → outcome `Refused`, and the victim is still alive (`try_wait()` is `None`). Kill the victim at the end.
  - `queueing_on_never_triggers`: the map has `"on"` throughout → `finish()` outcome `NotTriggered { reason }`, with `reason` containing `on`.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture kill` → FAIL.
- [ ] **Step 3: Implement** `kill.rs`. Extend `render_summary` with the kill section and update its tests.
- [ ] **Step 4: Run** `cargo test -p pve-san-capture` → PASS.
- [ ] **Step 5: Commit** `pve-san-capture: add guarded single-PID kill controller`.

### Task 9: Capture loop and end-to-end tests

**Files:**
- Create: `tools/pve-san-capture/src/capture.rs`, `tools/pve-san-capture/tests/capture_test.rs`
- Modify: `tools/pve-san-capture/src/main.rs` (build a current-thread runtime, run `capture::run`, exit code; `rt.shutdown_background()` so hung probe threads/children do not block exit)

**Interfaces:**
- Consumes: everything above.
- Produces: `pub(crate) async fn run(cli: Cli) -> Result<RunResult, String>` with `pub(crate) enum RunResult { Clean, LeakDetected }`. `main` maps `Ok(Clean)` → 0, `Ok(LeakDetected)` → 2, `Err` → 1.
- Algorithm (the order matters for anonymization):
  1. Check that the process is root, unless `--sys-root` or `--proc-root` is not the default (test mode). If not root, `Err("must run as root")`.
  2. Create the `RunDir`. Create `Anonymizer::new()` (or `disabled()` with `--raw`). Learn the node name. Create the `KillController` if configured.
  3. Baseline: run all `baseline_sources` (vmids from `read_qemu_pids`). Harvest from every completed output **before writing anything**, then write all of them under `baseline/` and append their `ProbeRecord`s to `probes.jsonl`.
  4. Install a stop signal: `tokio::signal::ctrl_c()` and `tokio::signal::unix::signal(SignalKind::terminate())` set a `tokio::sync::watch` flag.
  5. Loop on `tokio::time::interval(interval)`, `tick` counter. Every tick, run the fast sources. Every `slow_interval / interval` ticks, run the slow sources too. For each result: harvest, write the sample, append the probe record, feed `EventDeriver` (maps → `on_maps`; FC state file → `on_fc_ports`; `stat` files → `on_qemu`, where a missing file means gone), append the events to `events.jsonl`, and keep them for the summary. Feed the kill controller (`observe_maps` → `send`; `observe_pid` every tick). `--stop-when-settled`: once any map was dead or `is_settled` was false at least once, stop after `is_settled` has held continuously for `3 × slow_interval`. Stop on the signal flag.
  6. Final: the `baseline_sources` again into `final/`, then `journal_sources(start, now)` into `final/journal/`. Write `kill.json` (if configured) and `summary.txt`.
  7. `meta.json` (via `anonymize_dictionary_only`): args (with the `kill_map` value anonymized like any other value), versions, start/stop (RFC 3339), `stop_reason` (`signal` / `settled`), and `leak_check`: `passed` / `failed` / `skipped-raw`. The leak check walks every file under the run dir and calls `leaks`. Each hit is printed to stderr as `path:offset`, never the value. `meta.json` is written last, and itself only through the dictionary path.
- Test helpers: copy the `get_bin_path` / unique abstract socket / `mpath-mockd` start pattern from `tests/integration_test.rs`. `pvesh-mock` is used with `PVE_SAN_TEST_DATA_DIR=<workspace>/test-data/pvesh` and node `pve001`. `--journalctl-command` points to a temp script that prints one line containing a known WWID (to prove that journal output is anonymized). `--sys-root` is a temp tree with one `fc_host` and one `rport` (FC sysfs has no real capture; ERRATA in Task 10). `--qemu-pid-dir` is a temp dir. `--interval 1 --slow-interval 1 --probe-timeout 2`.

- [ ] **Step 1: Write the failing integration tests** in `tests/capture_test.rs`:
  - `settled_run_records_failure_sequence`: mockd `--file-map "show maps json=all_active_running.json,paths_disappear_failing.json,paths_disappear_failed.json,paths_disappear_failed.json,paths_disappear_failed.json,paths_disappear_failed.json,paths_disappear_failed.json"` (the last file is repeated so round robin stays settled long enough). Run with `--stop-when-settled`. Assert:
    - exit 0, exactly one run dir
    - `baseline/show_maps_json.json`, `final/show_maps_json.json`, at least 3 files in `samples/show_maps_json/`, `probes.jsonl`, `summary.txt`
    - `events.jsonl` contains a `map-queueing` event `"67 sec" → "off"`
    - `meta.json` `stop_reason == "settled"`, `leak_check == "passed"`
    - a recursive byte search of the run dir finds none of `368caaaaaaaaae2069fb9e3e1000001c4`, `HUAWEI`, `test-vm-0` names from the pvesh fixture, or the WWID printed by the fake journalctl
  - `sigint_writes_summary_and_meta`: no `--stop-when-settled`. Send SIGINT (`rustix::process::kill_process`) after 3s → exit 0; `summary.txt` and `meta.json` exist, with `stop_reason == "signal"`.
  - `hanging_vgs_is_recorded_not_piled_up`: `--vgs-command` = temp script `echo $$ >> $DIR/vgs.pids; exec sleep 20`. Run 6s, then SIGINT. `probes.jsonl` has `timeout` and `still-blocked` records for the vgs source. The baseline and the first slow tick each spawn at most one (the baseline one may still be running), so `vgs.pids` has ≤ 2 lines. `samples/show_maps_json/` keeps growing (≥ 4 files).
  - `kill_pid_end_to_end`: spawn `sleep 600` and write `<tmp pid dir>/999.pid`. `--kill-pid <pid> --kill-map mpathb --kill-when dead`, mockd serving `mpatha_active_mpathb_failed.json`. After 4s, SIGINT. `kill.json` outcome is `killed`, and the victim's `wait()` shows signal 9.
  - `raw_mode_keeps_values`: `--raw` → `baseline/show_maps_json.json` contains `368caaaaaaaaae2069fb9e3e1000001c4`, and `meta.json` `leak_check == "skipped-raw"`.
- [ ] **Step 2: Run** `cargo test -p pve-san-capture --test capture_test` → FAIL.
- [ ] **Step 3: Implement** `capture.rs` and the `main.rs` wiring.
- [ ] **Step 4: Run** `cargo test --workspace` → PASS. Also run `cargo clippy --workspace --all-targets -- -D warnings`.
- [ ] **Step 5: Commit** `pve-san-capture: add capture loop with signal and settle handling`.

### Task 10: Packaging, documentation, release 0.3.0

**Files:**
- Create: `man/pve-san-capture.8`
- Modify: `debian/rules`, `debian/changelog`, `README.md`, `AGENTS.md`, `ERRATA.md`, every `Cargo.toml` (version), every `#[command(version = …)]`, and the `Version` in every `man/*` header

**Interfaces:** none (no code consumed by later tasks).

- [ ] **Step 1: Man page** `man/pve-san-capture.8`, in the style of `man/mpath-query.1`. Sections:
  - NAME, SYNOPSIS, DESCRIPTION (read-only, run as root, FC is cut externally)
  - OPTIONS (every option from Task 1, defaults included)
  - OUTPUT (directory layout from the spec)
  - ANONYMIZATION (what is replaced, what is kept, the leak check and exit code 2, `--raw` never to be committed)
  - SCENARIOS: `single-path`, `one-lun-all-paths`, `all-fc`, `luns-sequential`, `all-fc-recover`, each with/without a kill, plus the config variants (`no_path_retry queue`/`fail`/unset, `features "1 queue_if_no_path"`, `queue_without_daemon yes`) and which items of "Required test data" in the fencing design each one covers
  - NOTES (disk usage of ~1 sample/s of `show maps json`; verify the `vgs` arguments against `lvm_vgs` in `LVMPlugin.pm`)
  - EXIT STATUS (0, 1, 2), EXAMPLES, SEE ALSO
- [ ] **Step 2: Packaging.** In `debian/rules`, add `-p pve-san-capture` to the release build, install the binary to `usr/sbin/pve-san-capture` and the man page to `usr/share/man/man8/`.
- [ ] **Step 3: Docs.**
  - `README.md`: tool list entry plus a short "Capturing test data" section pointing to the man page.
  - `AGENTS.md`: add `pve-san-capture` to the `tools/` line.
  - `ERRATA.md`: entries for the test cases that use synthetic data because no capture exists yet: `harvests_lvm_report` (no `lvs` JSON capture), the FC sysfs trees in `baseline_sources_cover_spec` and `capture_test.rs` (no `fc_host`/`fc_remote_ports` capture), and the `/proc` copies in `refuses_kill_on_start_time_mismatch`. Each says that captures from `pve-san-capture` will replace it.
- [ ] **Step 4: Version 0.3.0.** All `Cargo.toml` `version`s, `#[command(version)]` strings and man page headers go to `0.3.0`. Add a `debian/changelog` entry for 0.3.0 describing the new tool. Run `cargo build --workspace` (updates `Cargo.lock`).
- [ ] **Step 5: Verify.**
  - `grep -h '^version' Cargo.toml libmultipath/Cargo.toml libpve-san/Cargo.toml tools/*/Cargo.toml | sort -u` → a single line, `version = "0.3.0"`.
  - `cargo test --workspace`, clippy, `cargo fmt --check` and `git diff --check` are clean.
  - `man -l man/pve-san-capture.8 | cat` renders without warnings.
- [ ] **Step 6: Commit** `release: add pve-san-capture and bump version to 0.3.0`.

---

## After this plan

The operator runs the scenarios on the test node, reviews the anonymized runs, and copies the selected files into `test-data/`. Only then is the VM-level fencing plan written (see "Order of work" in the fencing design).
