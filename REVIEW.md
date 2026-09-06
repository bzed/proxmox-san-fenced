# Project Review: pve-san-fenced

Date: 2026-09-06
Reviewer scope: full workspace (`pve-san-fenced`, `libmultipath`, `libpve-san`, all
`tools/`), packaging (`debian/`), CI, scripts, manpages, documentation, tests.

## Verification performed during this review

- `cargo build --workspace`: clean
- `cargo test --workspace`: all 142 tests pass (18+11+15+12+6+26+3 unit, 35 daemon
  integration, 8+1 tool integration, 5 doc tests)
- `cargo clippy --workspace --all-targets`: no warnings
- `git diff --check`: clean; no trailing whitespace outside `test-data/` and `LICENSE`
- Version consistency: all Cargo.tomls, CLI `--version` strings, and manpages are 0.1.13

Overall this is a well-tested, security-conscious codebase with good documentation.
The issues below are ordered by severity; file:line references use the state of
`main` at commit `049699c`.

---

## High severity (correctness of the core fencing function)

### H1. Multipath detection only recognizes maps named `mpath*`

`libpve-san/src/sysfs.rs:34` considers a device a multipath map only when its
`/sys/block/dm-*/dm/name` starts with `"mpath"`. With the upstream multipath
default `user_friendly_names no` (or with user aliases configured in
`multipath.conf`), maps are named after their WWID (e.g. `36001405...`) or the
alias, and:

- `find_multipaths_for_dm` never identifies them as mpaths,
- `mpath_map` in `get_san_storage_info` stays empty,
- disks get no `device_mapper_name`, discovery returns an empty set,
- the daemon monitors nothing and will never fence.

All shipped test data uses `mpathX` names (`test-data/sys/block/*/dm/name`), so
this configuration is completely untested. This silently defeats the daemon's
purpose on WWID-named systems. Suggested fix: resolve mpath membership via
`/sys/block/dm-*/dm/uuid` (`mpath-...` prefix), the `multipathd show maps json`
output, or `/sys/block/<mpath>/holders` instead of the name prefix heuristic.
At minimum, warn loudly when discovery finds running VMs but no mpath devices.

### H2. The `permanently_broken_luns` latch defeats the "missing path_groups is alive" safe tradeoff

`src/lib.rs:413-428` computes `total_paths` as `0` when `path_groups` is absent
(`unwrap_or(0)`), and latches the map into `permanently_broken_luns` if it had
paths before. `src/lib.rs:435-437` then forces `is_dead = true` for latched maps.

Consequence: a single multipathd response that transiently omits `path_groups`
( exactly the transient API omission that fix B2 in `PLAN.md` defends against in
`is_map_dead`, `src/lib.rs:201-215`) permanently marks the LUN dead and leads to
fencing, even though `is_map_dead` alone would have treated it as alive. The same
applies to a group whose `paths` array is missing (`paths: None` counted as 0).
The latch should use the same "treat missing data as alive, warn" rule as
`is_map_dead`.

### H3. `is_map_dead` treats a path group with missing `paths` field as dead

`src/lib.rs:238-263`: for a group with `dm_st: "active"` and the `paths` field
absent, `active_path_found` stays `false` and the function falls through to
`return true` (dead). This is inconsistent with the documented safe tradeoffs for
missing `dm_st` (path-level and group-level) and missing `path_groups`, which all
treat missing data as alive to prevent false fencing. A transient omission of the
`paths` array can start the failure counter.

### H4. Unparseable multipathd responses are invisible in the status file

`src/main.rs:579-584`: when `parse_multipathd_response` returns `None` (invalid
JSON, binary garbage, oversize response, unsupported schema), the daemon only
logs a warning and skips the fencer update. No status issue is set, so
`pve-san-fenced --status` keeps reporting OK while fencing evaluation is
effectively disabled. A hung/corrupt multipathd is a condition an operator must
see; the `query_failure` handling two lines above shows the intended pattern.

---

## Medium severity

### M1. `missing_path_groups_*` status issues are never cleared

`src/lib.rs:209-213` sets a `missing_path_groups_{map}` issue, but only the
`missing_dm_st_` prefix is cleared each cycle (`src/lib.rs:385`). Once a map
transiently omits `path_groups`, the WARNING stays in the status file forever
(until restart), even after the map is healthy again.

### M2. `permanently_broken_luns` latch is dropped when the map disappears entirely

`src/lib.rs:456-464` retains the latch only for maps present in `monitored_maps`.
If multipathd removes the map from `show maps json` between two polls (e.g.
`dev_loss_tmo` exceeded despite the recommendations), the latch is cleared and a
later healthy reappearance is not fenced. This contradicts the stated intent of
B3 in `PLAN.md` ("once all paths disappear ... the node must fence even if paths
return"). Relatedly, the comment above the retain lines is self-contradictory
("We do NOT retain permanently_broken_luns ..." followed by exactly that retain)
and reads like an unresolved design question left in the code.

### M3. Vanishing maps never fence

Building on M2: `src/lib.rs:478-503` computes `group_failed = false` for any LUN
whose map is not found in `monitored_maps`. If all monitored maps vanish from the
multipathd output entirely, `all_groups_failed` stays `false` and no fencing
decision is ever made. This is only mitigated by the README's (unenforced)
`dev_loss_tmo infinity` recommendation.

### M4. Wrong SysRq bitmask for `c`; several valid SysRq chars rejected

`src/main.rs:142-153` maps `'c'` to bit `2` (console loglevel control). The
kernel assigns the crash character to `SYSRQ_ENABLE_DUMP` (bit `8`), so the
validation in `validate_sysrq` produces false "char is disabled" warnings for
e.g. `sysrq=8` and falsely accepts `sysrq=2`. Additionally, valid SysRq keys such
as `k` (SAK), `l`, `q`, or the loglevel digits `0`-`9` are rejected as invalid
configuration.

### M5. `trigger_fencing` forces a reboot after a configured poweroff

`src/lib.rs:296-332`: only `'b'` sets `sent_reboot`. If the admin configures
`PVE_SAN_SYSRQ_CHAR=s,o` (sync + poweroff), the sequence sends `'o'`, then the
fallback path sends an extra `'b'`, converting a deliberate poweroff into a
reboot. `'o'` should be treated as a terminal character like `'b'`.

### M6. LocalFiles mode reports every VM on the host as "running"

`libpve-san/src/lib.rs:543-579` pushes `(vmid, "running")` for every
`/etc/pve/local/qemu-server/*.conf`. Stopped VMs have config files too, so
`pve-san-query` (default mode) and `get_san_storage_info_sync` report stopped
VMs as running. The daemon itself is unaffected (it uses Pvesh mode via
`with_node_and_pvesh`), but any consumer using the synchronous/LocalFiles API
gets wrong data. There is no local source of runtime state being consulted
(e.g. `/proc` qemu processes or `qm status`).

### M7. `--status` outdated-file threshold uses the query-side poll interval

`src/main.rs:278` computes `max(30, 3 * cli.poll_interval)` from the *querying*
process's arguments. A daemon running with `--poll-interval 60` that is queried
with defaults reports UNKNOWN (outdated) despite being healthy, because the
status file legitimately only changes every 60s. Operators must know to pass the
daemon's interval to the check; documenting that (or persisting the interval in
the status file) would prevent false alerts.

### M8. Discovery "backoff" speeds retries up instead of slowing them down

`src/main.rs:484-510`: after `max_retries` (default 5) consecutive failures, the
retry delay becomes `base * 2^(failures - max_retries)` capped at
`backoff_max` (default 1-30s), which is *faster* than the normal 60s discovery
interval. Traditional backoff delays grow beyond the baseline; this
implementation accelerates after the threshold. Either the semantics or the
naming/documented expectation ("Maximum consecutive discovery failures before
applying exponential backoff") is wrong.

### M9. Blocking I/O inside the async runtimes

- The monitoring loop calls `send_multipath_command_to_socket` (synchronous
  `std::os::unix::net::UnixStream` with up to 2s connect + 4s reply timeout)
  directly inside the `current_thread` tokio loop (`src/main.rs:559-606`).
- `run_pvesh` uses blocking `std::process::Command` inside `async fn`
  (`libpve-san/src/lib.rs:801-822`).
- The debug branch of `discover_in_use_mpaths` performs the blocking socket
  query inside the async discovery body (`src/lib.rs:131-149`).

With the single-threaded runtime this stalls all tasks on the thread for up to
~6s per poll; `check_maps_config` (regex compile + parse) also runs inline. It
works because of the timeouts, but it is fragile and contrary to tokio
guidelines (`spawn_blocking`/`tokio::process` would be idiomatic).

### M10. Response-size limits are inconsistent and partly unreachable

`libmultipath` caps replies at `MAX_REPLY_LEN = 32 MB`
(`libmultipath/src/lib.rs:35`), while `parse_multipathd_response` defaults its
own limit to 100 MB (`src/lib.rs:42-50`, `PVE_SAN_MAX_RESPONSE_SIZE`). The 100 MB
default can never be reached through the library; the two limits should be
aligned or the env var documented as protocol-bound.

### M11. Env-var test hooks embedded in production code, `PVE_SAN_SYS_PATH` unguarded

`libpve-san/src/lib.rs:327-370`, `:543-551`, `:588-602`,
`libpve-san/src/sysfs.rs:15-17` branch production behavior on
`PVE_SAN_TEST_DATA_DIR` and `PVE_SAN_SYS_PATH`. The daemon guards
`PVE_SAN_TEST_DATA_DIR` at startup (`src/main.rs:321-334`) but there is no
equivalent guard for `PVE_SAN_SYS_PATH`; an inherited env var silently redirects
sysfs traversal to a fake tree while the daemon otherwise reports normal.

---

## Low severity / code quality

### L1. AGENTS.md contains instructions that do not apply to this repository

`AGENTS.md` references `just argument-comment-lint` "powered by Bazel" and notes
"CI checks all three platforms". There is no justfile, no Bazel setup, and CI is
Linux-only (GitHub + Salsa). The section appears copied from another project and
should be adapted or removed.

### L2. AGENTS.md module-size rules are violated

`AGENTS.md` targets modules under 500 LoC (excl. tests) and forbids extending
files beyond ~800 LoC. Current sizes excluding test modules:
`libpve-san/src/lib.rs` ~955 LoC (clearly over), `src/config.rs` ~533 LoC,
`src/lib.rs` ~565 LoC (over the 500 target). New functionality should go into
new modules (e.g. move the pvesh/lsblk/sysfs plumbing of `libpve-san` out of
`lib.rs`).

### L3. Duplicated merge logic: `get_merged_config` is test-only

`src/config.rs:233-282` implements the same merge semantics as
`get_merged_config_compiled` (`src/config.rs:346-391`) but is only used by tests
(`src/config.rs:605`, `:651`). Two implementations of the same rules will drift.
Remove it or restrict it to `#[cfg(test)]` by making the tests use the compiled
path.

### L4. Only `unsafe` block in the workspace is test-only API

`libmultipath/src/lib.rs:132-150` (`send_command_on_fd`) wraps a raw fd with
`unsafe { UnixStream::from_raw_fd } }` and is only exercised by tests
(`libmultipath/tests/integration_test.rs:368`, `:435`). Given the project's
no-unsafe stance, removing this API (or gating it) would make the workspace
`unsafe`-free.

### L5. Unused dependencies

`tools/mpath-mockd/Cargo.toml` declares `serde` and `serde_json` (neither used in
`src/main.rs`); `tools/pvesh-mock/Cargo.toml` declares `serde` (only `serde_json`
is used).

### L6. `debian/pve-san-fenced.default` is missing documented variables

The defaults file does not mention `PVE_SAN_STATUS_FILE`,
`PVE_SAN_NODE_NAME`, `PVE_SAN_PVESH_COMMAND`, or `PVE_SAN_SYS_NODES_DIR`,
although README.md documents the first, third (as CLI/env), and fourth, and
`PLAN.md` (D3) claims the defaults file was completed. Same gap exists in
`examples/pve_san_fenced.pp`.

### L7. MONITORING.md suggests a non-existent unit reload

`MONITORING.md` recommends `systemctl reload multipath-tools`; the service is
`multipathd.service` (also `multipathd reconfigure` would be the protocol-level
equivalent).

### L8. README recommendations vs. validator behavior

- README.md:53 says using `no_path_retry "queue"` is dangerous (D-state risk)
  and "highly recommended" against, but `validate_merged_device_config`
  (`src/config.rs:404-405`) silently accepts `"queue"` without a warning.
- README recommends `fast_io_fail_tmo 5`, but the value is neither parsed
  (`parse_block` drops it) nor validated, and README.md:58 implies the daemon
  checks "these settings".

### L9. Mid-file imports and duplicated monitored-map filtering

- `src/config.rs:393-395` places `use` statements in the middle of the file.
- The active-LUN spanned-group filter is implemented twice:
  `src/config.rs:475-487` (`check_maps_config`) and `src/lib.rs:388-405`
  (`Fencer::update_with_maps`), the former additionally ignoring
  `--target-wwids`. Extracting a shared helper would prevent drift.

### L10. Multipath config tokenizer edge cases

`src/config.rs:10-83`, `:190-212`:

- `!` is treated as a comment start (`src/config.rs:38`); multipath.conf only
  uses `#`, so an unquoted value containing `!` is silently truncated.
- A quoted value that exactly matches a known key name (e.g.
  `product "features"`) is misparsed as a valueless key because quotes are
  stripped during tokenization and the heuristic compares raw words
  (`src/config.rs:194-199`).

### L11. Misc small items

- `parse_disk_value` dead check: `parts.is_empty()` can never be true after
  `split(',')` (`libpve-san/src/lib.rs:719-723`).
- `PveSanError::PveshNotFound` is never constructed (`libpve-san/src/lib.rs:60`).
- First observation of every map logs a misleading "state changed to" message
  (`src/lib.rs:441-453`).
- `--target-wwids` actually accepts map names as well as WWIDs
  (`src/lib.rs:399-403`); docs say WWIDs only.
- `convert_block_device` labels every `dm-*` device type "mpath" and uses
  `dm-N` as `dm_name`, and assumes 512-byte sectors for capacity
  (`libpve-san/src/lib.rs:750-790`); only affects `pve-san-query` output.
- Operator precedence in the test assertion
  `a && b || c` relies on binding order without parentheses
  (`tests/integration_test.rs:790-792`).
- Unit test `test_fencer_update_large_json_and_recursion` mutates
  `PVE_SAN_MAX_RESPONSE_SIZE` without save/restore (`src/lib.rs:1080-1083`);
  several tests mutate process env in general, which is safe under nextest
  (process-per-test) but can interleave under the default threaded
  `cargo test` harness used by `debian/rules` and README instructions.
- `anonymize.py` reads a `new-tests/` directory that does not exist in the
  repository (stale helper).
- Manpage dates are inconsistent (June 2026 vs September 2026).

---

## Packaging / CI observations

- `debian/rules` test step rebuilds all workspace binaries in debug and runs the
  full suite; version consistency check between `debian/changelog` and all
  Cargo.tomls is a nice touch. `dpkg-buildpackage` requires network (rustup +
  crates.io) which is enabled via `SALSA_CI_SBUILD_ARGS: --enable-network` in
  `debian/.gitlab-ci.yml`; the Salsa pipeline disables package builds
  (`SALSA_CI_DISABLE_BUILD_PACKAGE_ALL/ANY: 1`) and lintian, so the only place
  the package is actually built is the GitHub workflow.
- The GitHub build workflow swallows `cp` glob failures
  (`cp ../pve-san-fenced_* debian-build/ 2>/dev/null || true`,
  `.github/workflows/build-debian-package.yml`); a failed glob silently produces
  an empty artifact instead of a visible error. `shopt -s nullglob` with an
  explicit check would be clearer.
- There is no `cargo fmt --check` or `cargo clippy` CI job; the coverage job
  (`coverage.yml`) only runs tests. Both currently pass locally, but nothing
  keeps them clean.
- `debian/pve-san-fenced.service`: `TimeoutStartSec=120` has no effect for
  `Type=simple` (cosmetic). `RuntimeDirectory=` + `ProtectSystem=strict`
  interaction is handled correctly by systemd.

---

## Positive observations

- Unusually thorough integration test suite: real daemon binary against mock
  multipathd/pvesh with hang/unresponsive/garbage/binary-protocol edge cases,
  fencing latch scenarios, backoff, and status-file transitions (142 tests).
- Atomic status-file writes (temp file + rename, serialized writer threads).
- No shell invocation anywhere: `pvesh` is spawned via argv with a charset-
  validated command path; VMIDs are numeric, blocking path traversal
  (`libpve-san/src/lib.rs:216-238`, `:583-586`).
- Mock daemons refuse to bind the real multipathd socket
  (`tools/mpath-mockd/src/main.rs:323-346`).
- Test-only env vars are guarded at daemon startup (for
  `PVE_SAN_TEST_DATA_DIR`), and dry-run/test-mode distinctions are well
  documented across README, manpage, and defaults file.
- `test-data/` is sourced from real systems and is kept pristine; coverage
  tooling (llvm-cov + nextest + codecov) is fully wired up.

## Suggested priorities

1. Fix H1 (WWID-named multipath maps) - the daemon's core function depends on it.
2. Fix H2/H3 (missing-field latch inconsistency) - false-fencing risk.
3. Add a status issue for unparseable responses (H4) - monitoring blind spot.
4. Address M1-M5 (status leaks, latch-vs-disappearance, SysRq mapping/poweroff).
5. Clean up the L items opportunistically; align AGENTS.md with reality.

---

## Resolution addendum (2026-09-06)

All findings were either fixed or refuted with a documented rationale.
Each fix landed as its own commit; the larger multipath detection rework
was developed on the `fix/h1-multipathd-map-detection` branch and
merged. Behavior changes are collected in the 0.2.0 version bump.

| Item | Resolution | Commit(s) |
|---|---|---|
| H1 | **Fixed** as requested: multipath maps are detected via the `multipathd show maps json` output (map name = dm name), with the `mpath-` dm UUID prefix and the legacy name prefix as fallbacks. Loud warning when running VMs exist but no maps resolve. Covered by new unit and end-to-end WWID-named-map tests. | branch `fix/h1-multipathd-map-detection` (1eb506b, 2f2ea46, merged in 1a01806) |
| H2 | **Refuted, rationale documented.** multipathd removes paths only after `dev_loss_tmo`, so a responsive multipathd reporting a pathless map means the failure window was missed; latching as broken (including `path_groups` missing, which counts as zero paths) is intentional. | 534e702 |
| H3 | **Refuted, same rationale** as H2: a group with a missing/empty `paths` array is treated as dead on purpose. | 534e702 |
| H4 | **Fixed** as requested: unreachable, unresponsive and unparseable multipathd responses now set a CRITICAL status issue; fencing is never triggered from them. Documented in MONITORING.md. | 41844ce |
| M1 | Fixed: `missing_path_groups_` issues cleared each cycle. | 77d4eb5 |
| M2 | Fixed: the latch persists across disappearances; contradictory comment replaced. | 37b39b9 |
| M3 | Fixed: active LUNs missing from the multipathd output count as failed (respecting target-wwids exclusions) and appear in the fencing decision message. | 37b39b9 |
| M4 | Fixed: mapping follows `drivers/tty/sysrq.c`; 'c' is DUMP (8), 0-9/d/j/k/l/n/q/z accepted, mask-less chars require sysrq=1. | beebbeb |
| M5 | Fixed: 'o' is terminal like 'b' and never followed by a fallback 'b'. | beebbeb |
| M6 | **Documented** rather than changed: LocalFiles mode has no runtime state source, so configured VMs are always reported as `running`. Documented on `PveMode::LocalFiles` and in the pve-san-query manpage. | a6413a8 |
| M7 | Fixed: the daemon persists its poll interval in the status file; `--status` derives the threshold from it. | 55dff90 |
| M8 | Fixed: backoff now adds to the discovery interval and grows up to `backoff_max`. | 8ad42c7 |
| M9 | Fixed: multipathd socket queries run via `spawn_blocking`, pvesh via `tokio::process`, lsblk on the blocking pool. | 9679f29 |
| M10 | Fixed: parser default is `libmultipath::MAX_REPLY_LEN` (32 MB); env var documented as override. | cd8c2f7 |
| M11 | Fixed: daemon refuses to start with `PVE_SAN_SYS_PATH` set outside test/dry-run mode; variable documented as test-only. | 2a7ab96 |
| L1 | Fixed: AGENTS.md aligned with the repository (no just/Bazel, Linux-only CI, cargo commands documented). | aa299c9 |
| L2 | Fixed: libpve-san data model and pvesh plumbing extracted into `model.rs`/`pvesh.rs`; new code goes into new modules. | 05915bc |
| L3 | Fixed: test-only `get_merged_config` removed; tests use the compiled path. | 002a27a |
| L4 | Fixed: unsafe fd-based API removed; workspace is unsafe-free. | 337f5f7 |
| L5 | Fixed: unused serde dependencies dropped from the mock tools. | 9385111 |
| L6 | Fixed: defaults file and puppet example list all documented variables. | 54e749c |
| L7 | Fixed: `systemctl reload multipathd`. | 41844ce |
| L8 | Fixed: `no_path_retry "queue"` warns (D-state risk) and `fast_io_fail_tmo` is parsed and validated. | febebca, c7dc7ec |
| L9 | Fixed: shared active-LUN matching helper; imports moved to the top. | 84bfa4d |
| L10 | Fixed: '!' is not a comment; quoted values are a distinct token type. | dd31ab0 |
| L11 | Fixed: dead `parts.is_empty()` check, unused `PveshNotFound`, misleading first-observation log, target-wwids docs, dm device labeling via dm uuid, test assertion parentheses, env restore in a unit test, `anonymize.py` directory argument, manpage dates. | 7683a80 |
| CI/packaging | Fixed: package artifact glob failure fails the build; new lint workflow (fmt + clippy); `TimeoutStartSec` removed from the service unit. | 1b1fe85 |
| Version | Behavior changes released as 0.2.0 (SemVer 2.0.0). | c27e4c1 |

Verification at resolution time: `cargo build --workspace` clean,
`cargo test --workspace` 155/155 passing, `cargo clippy --workspace
--all-targets` without warnings, `cargo fmt --check` clean.
