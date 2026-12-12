# Plan: transport detection, effective timeouts, config retention (0.5.0)

Date: 2026-12-12. Design review: Fable. Implementation: Sonnet.
Inputs: FCoE lab (`lab/iscsi-multipath`, scenarios 20-24), multipath-tools
0.11.1 source (`libmultipath/discovery.c` `sysfs_set_scsi_tmo`,
`sysfs_set_rport_tmo`; `multipathd/main.c` `flush_map_nopaths`;
`libmultipath/hwtable.c`).

## Facts this plan relies on

1. Effective rport `dev_loss_tmo` (multipathd): numeric `no_path_retry` N > 0
   gives `min = t + t/60 + 5` with `t = N * polling_interval`;
   `dev_loss = max(configured, min)`, `min` alone when unset; `queue` gives
   infinity (UINT_MAX, sysfs `4294967295`); `fail`/`0`/unset give the
   configured value or the kernel default. If `fast_io_fail > 0` and
   `fast_io_fail >= dev_loss`, multipathd switches `fast_io_fail` **off**.
   If `fast_io_fail` is off/0/unset, `dev_loss > 600` and not `queue`,
   `dev_loss` is limited to 600. `fast_io_fail` defaults to 5.
   Lab: pr1 (30, 5, npr 15) -> 81/5; recommended (npr 12) -> 66/5;
   infinity/5/15 -> 4294967295/5; infinity/off/15 -> 600/off.
2. Paths fail after `fast_io_fail_tmo` (FC) or NOP-Out + `recovery_tmo`
   (iSCSI) or the checker, not after `dev_loss_tmo`. The `dev_loss_tmo`
   timer runs per rport from `Blocked`; queueing starts at the last path
   failure, so a path device can be removed before queueing ends.
3. After the last path device is removed multipathd disables queueing; an
   in-use map stays with `path_groups: []`, `vend`/`prod` `"##"`,
   `features "0"`; an unused map is flushed and vanishes.
4. Lab scenario 22 (`dev_loss_tmo infinity`, `fast_io_fail_tmo 5`): fencing
   works, `vgs` blocks only until queueing ends, devices never removed.
   Scenario 23 (`fast_io_fail_tmo off`): paths never fail during a 300 s
   cut, `vgs` hangs, nothing is fenced. Scenario 24 (iSCSI NOP-Out 0/0):
   detection after 33 s instead of 15 s, fencing works.

## Bugs found

- B1 `map_transport` (`src/config.rs`) reads the relative `<slave>/device`
  link (`../../../7:0:0:0`): every real map is `Transport::Other`. The slave
  link itself names `/sessionN/` or `/rport-H:B-R/`.
- B2 With `vend`/`prod` `"##"` the `devices` entry no longer matches and the
  merged config falls back to `defaults` (`no_path_retry` null): the trigger
  fallback becomes `Retry::Unknown` (escalation) and policy issues flip.
- B3 On a failed maps poll the driver still sends `Observation::Config({})`
  (`src/driver.rs` ~216) and the core replaces `map_configs` wholesale: on
  a second failed poll a Failing map past the debounce with queueing not
  `off` escalates (`NoQueueTime`) -> SysRq reset. The existing test
  `multipathd_down_while_failing_kills_at_config_deadline` does not send the
  empty Config.
- B4 `src/fencing/types.rs` ~111: `polling_interval_s.unwrap_or(opts.poll_interval_ms)`
  is multiplied by 1000 (ms taken as s). The fallback must be multipathd's
  default 5 s.
- B5 `config_from_capture` (`src/capture_replay.rs` ~336) hardcodes
  `Transport::Iscsi`.
- B6 Policy compares `fast_io_fail_tmo` with the configured `dev_loss_tmo`
  and warns on `dev_loss_tmo` infinity/>600, which multipathd sets itself
  (hwtable: 3PARdata VV and NETAPP LUN use infinity).
- B7 Wrong statements: `src/fencing/trigger.rs` module doc (paths fail only
  after `dev_loss_tmo`), `assess` doc in `src/fencing/map.rs`, spec
  `2026-10-22-vm-level-fencing-design.md` (a low production `dev_loss_tmo`
  removes paths early, `vgs` returns because of it).

## Decisions

- Never refuse to start because of a config value: a stopped daemon fences
  nothing, and the values are per map and change at runtime. Findings are
  continuous per-map status issues.
- Levels:

  | case | level |
  |---|---|
  | FC: runtime rport `fast_io_fail_tmo` `off` (or, without runtime data, effective value off: configured `off`, or not below the effective `dev_loss_tmo`) | CRITICAL |
  | iSCSI: session `recovery_tmo` off / negative | CRITICAL |
  | iSCSI: `recovery_tmo` > 30 | WARNING |
  | iSCSI: NOP-Out disabled (`ping_tmo` or `recv_tmo` 0) | WARNING |
  | transport Other: `fast_io_fail_tmo` non-numeric/missing, or not below the effective `dev_loss_tmo` | WARNING (texts as today where unchanged) |
  | `dev_loss_tmo` infinity (configured or effective) with `fast_io_fail_tmo` active | no status issue; one Info log line per map when first seen: `map {name}: dev_loss_tmo infinity, dead path devices are never removed (harmless while fast_io_fail_tmo is active)` |

  Kept verbatim (replay compatibility): "queues forever, node reset on
  failure", "no_path_retry {v}: VMs get I/O errors before they are killed",
  "no_path_retry queue configured but not active", "queue_without_daemon
  on: queues forever if multipathd dies", "map {n} dead, VMs … killed".
- A map in `Fenced` or `Escalated` that vanishes from a successful reply is
  forgotten: phase and retained config dropped, `map_<name>` cleared, Warning
  log `map {name} vanished from multipathd after fencing; forgetting it`.
  `Killing` stays until its episode completes.
- Runtime sysfs timeouts are recorded inside `MapConfig` (additive serde
  field), no new Observation, `FORMAT_VERSION` unchanged, old recordings
  still deserialize.

## Steps (each its own commit; `cargo clippy --workspace --all-targets`,
`cargo fmt --check`, `cargo test --workspace`, `git diff --check` before
each)

1. **Types** (`src/fencing/types.rs`): `MapConfig` gets
   `#[serde(default)] pub path_timeouts: Vec<PathTimeouts>`;
   `enum PathTimeouts { FcRport { rport, port_state, dev_loss_tmo, fast_io_fail_tmo }, IscsiSession { session, recovery_tmo, ping_tmo, recv_tmo } }`
   with raw sysfs strings (`Option<String>`). Update every `MapConfig`
   literal. Fix the `Transport` doc.
2. **Transport + sysfs timeouts** (new private module
   `src/transport_sysfs.rs`; move `map_transport` and its test out of
   `config.rs`): `fn map_transport_state(map, sys_root) -> (Transport, Vec<PathTimeouts>)`.
   `read_link` each `block/<dm>/slaves/<entry>` itself and scan the
   components: `rport-*` -> Fc, read `class/fc_remote_ports/<rport>/{port_state,dev_loss_tmo,fast_io_fail_tmo}`;
   `session<N>` -> Iscsi, read `class/iscsi_session/session<N>/recovery_tmo`
   and `class/iscsi_connection/connection<N>:*/{ping_tmo,recv_tmo}`.
   Dedup, sort by name; no slaves -> `(Other, [])`. Test with a tempdir
   using the real relative link shapes (iSCSI:
   `../../../../platform/host7/session2/target7:0:0/7:0:0:0/block/sda`; FC:
   a path containing `/rport-6:0-0/`) plus class files; compare the whole
   tuple. `ERRATA.md`: captures flatten `slaves/*` to files, so no captured
   data can test the link parsing.
3. **Config retention** (new `src/fencing/config_store.rs`, replaces the
   wholesale `map_configs` replacement in `core.rs`): per map, if the
   identity is unknown (absent from the last maps reply, or `vend`/`prod`
   `None`/`"##"`) keep the stored config (insert only if none); if known,
   take the new config but keep the previous `transport` when the new one
   is `Other` and the previous `path_timeouts` when the new list is empty;
   names missing from the new set are kept; `forget(name)` wherever a map
   phase is removed. Driver: do not send (or record) a Config observation
   when the config fetch failed / text is empty. Tests: `"##"` poll keeps
   `no_path_retry 15` and Fc; `Maps(Err)`, `Config({})`, `Maps(Err)`
   yields no escalation and a kill at the config deadline (fix B3; write
   this test first and see it fail); a vanished map keeps its config.
4. **Effective timeouts** (new pure `src/fencing/timeouts.rs`):
   `DEFAULT_POLLING_INTERVAL_S = 5` (also used by the retry countdown: fix
   B4, adjust affected trigger tests); `DevLoss::{KernelDefault, Seconds(u64), Infinity}`,
   `FastIoFail::{Seconds(u64), Off(OffReason)}`,
   `OffReason::{Configured, NotBelowDevLoss { fast, dev_loss }}`;
   `fn effective_fc_timeouts(&MapConfig) -> EffectiveTimeouts` per fact 1.
   Unit vectors: (30,5,15)->81/5; (unset,5,12)->66/5; (infinity,5,15)->Infinity/5;
   (infinity,off,15)->600/Off(Configured); (30,90,15)->81/Off(NotBelowDevLoss);
   (30,40,15)->81/40; (infinity,off,queue)->Infinity/Off(Configured).
   Real-data test: for each FCoE capture in `test-data/captures/`, run
   `config::map_configs` on `baseline/show_maps_json.json` and
   `baseline/show_config_local.txt`, render the effective values
   sysfs-style (`4294967295`, `off`) and compare with
   `baseline/sys/class/fc_remote_ports/*/{dev_loss_tmo,fast_io_fail_tmo}`.
5. **Policy** (`src/fencing/policy.rs`): rules and levels from Decisions,
   exhaustive match on `Transport`; runtime `path_timeouts` win over the
   computed values; the `dev_loss_tmo` infinity/>600 rule and the
   configured-value comparison go away (B6). Messages:
   - FC CRITICAL: `fast_io_fail_tmo is off on {rports}: paths never fail while the link is down, no fencing until dev_loss_tmo expires`
     (+ ` (fast_io_fail_tmo {f}s is not below the effective dev_loss_tmo {d}s, multipathd switches it off)` for NotBelowDevLoss);
     without rports the same from the effective value (`map {name}: fast_io_fail_tmo is off: …`).
   - iSCSI CRITICAL: `recovery_tmo is off on {sessions}: paths never fail while the target is unreachable`.
   - iSCSI WARNING: `recovery_tmo {n}s on {sessions}: paths fail late`;
     `iSCSI NOP-Out disabled on {sessions}: slow path failure detection`.
   - Other WARNING: today's "is set to '{v}'" / "is not configured" texts,
     plus `fast_io_fail_tmo ({f}s) is not below the effective dev_loss_tmo ({d}s)`.
   - The Info log for `dev_loss_tmo` infinity (Decisions) is emitted by the
     core once per map when first seen, not as an issue.
   Update the policy tests and `core.rs` tests; compare whole values.
6. **Vanished Fenced/Escalated maps** (`core.rs` `step_maps`): extend the
   forget filter (exhaustive match) per Decisions; check that
   `src/record/incident.rs` ends the incident. Tests: Fenced then absent ->
   `[ClearIssue, Log]`, gone from `map_states()`; a reappearing dead map
   without VMs gives a WARNING only.
7. **Capture conversion** (`capture_replay.rs`): Fc when
   `baseline/sys/class/fc_remote_ports` has entries (fill `path_timeouts`
   from it), else Iscsi (B5). Re-run `tests/capture_replay_test.rs`.
8. **Docs** (B7): `trigger.rs` module doc, `assess` doc, `map_configs` doc,
   `capture_replay.rs` doc, `policy.rs`/`core.rs` module docs (retention,
   forget rule); `README.md` config section and `man/pve-san-fenced.8`
   (`dev_loss_tmo` is raised by multipathd and infinity is tolerated;
   `fast_io_fail_tmo` must stay active, `off` is CRITICAL; iSCSI NOP-Out and
   `recovery_tmo` paragraph; vanish behaviour); `MONITORING.md` (findings,
   levels, vanish); spec `2026-10-22` timeline (fact 2/3, `vgs` returns
   because queueing ends), policy rules, test-data notes; spec `2026-12-07`
   if it lists `MapConfig`; `ERRATA.md`.
9. **Version 0.5.0**: `Cargo.toml`, `Cargo.lock`, `debian/changelog`, man
   page `.TH`.
10. **Lab verification with 0.5.0** (`lab/iscsi-multipath`, see its README;
    deploy with `60-tools.sh`): switch to FCoE, rerun scenarios 20, 22, 23;
    switch to iSCSI, rerun 24 and 1. Check in every recording that the
    transport is Fc/Iscsi and `path_timeouts` are filled; 23 must show the
    CRITICAL fast_io_fail issue from the start; 22 the Info log line and no
    issue; 24 the NOP-Out WARNING; 20 no issue and one kill. Add the
    captures (without `fenced/`) and `pve-san-replay export`s of the
    recordings to `test-data/captures/{fcoe,iscsi}-lab-2026-12-12/` and
    `test-data/recordings/...` with READMEs (as the 2026-12-11 sets), and pin
    them strictly in `tests/recording_replay_test.rs` (decisions plus, for
    23, the CRITICAL issue). Lab end state: iSCSI, `recommended`, NOP-Out
    5/5, both VMs shut off (node first).

## Residual risks

- Retention freezes a config changed mid-outage; the runtime `queueing`
  still decides.
- A transiently empty successful reply (multipathd restart) forgets a
  Fenced map: CRITICAL drops to "dead, no protected VMs" if it comes back
  dead.
- The sysfs reads run in the poll loop (attribute reads only).
