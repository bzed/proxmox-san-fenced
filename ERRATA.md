# Test data errata

Missing or incomplete test data is documented here, as required by the
project guidelines. The contents of `test-data/` come from real-life
systems and are never modified, so gaps in the captured data are
compensated in the affected test cases.

## test-data/sys

Collected with `collect-sysfs-mock.sh` from a real Proxmox VE node.

- The capture predates the collection of `block/dm-*/dm/uuid`, so all
  `dm/uuid` files are missing. On real systems multipath maps carry a
  device-mapper UUID with the `mpath-` prefix; multipath map detection
  relies on it when no multipathd map list is available.
  - Affected tests: `test_library_sys_traversal_mode`
    (libpve-san), `test_existing_collected_sysfs_mock_still_resolves`
    (libpve-san).
  - Workaround: these tests exercise the legacy `mpath` name prefix
    fallback, which keeps working for this capture. Detection via
    multipathd map names and via `dm/uuid` is covered by the dedicated
    sysfs unit tests with generated mock trees, and by the daemon
    integration tests. `collect-sysfs-mock.sh` now collects
    `dm/uuid`, so future captures do not have this gap.

## pve-san-capture tests

The tool that records new test data is itself tested before any capture
exists, so some tests use synthetic data. Captures made with
`pve-san-capture` will replace it.

- `harvests_lvm_report` (`anonymize/harvest.rs`): there is no capture of
  `vgs`/`lvs --reportformat json`; the report is written inline in the test.
- `baseline_sources_cover_spec` (`sources.rs`) and the end-to-end tests in
  `tools/pve-san-capture/tests/capture_test.rs`: there is no capture of
  `/sys/class/fc_host` or `/sys/class/fc_remote_ports`; the tests build small
  synthetic trees.
- `refuses_kill_on_start_time_mismatch` (`kill.rs`): uses a copy of a real
  `/proc/<pid>/stat` of a spawned process with a modified start time; there
  is no capture of QEMU `/proc` files.
- The end-to-end tests: `pvesh-mock` has no `get /nodes` capture, so the
  `pvesh_nodes` probe fails there; the `test-data` names are already
  placeholder-style, so the tests check tags and identifiers instead of names.
