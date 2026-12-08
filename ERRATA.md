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
- `harvests_storage_config` (`anonymize/harvest.rs`): there is no capture of
  `pvesh get /storage`; the storage configuration is written inline in the test.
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

## PVE storage configuration

No capture contains the PVE storage configuration (`pvesh get /storage` or
`/etc/pve/storage.cfg`) yet. The fixtures
`libpve-san/tests/fixtures/storage-lab.json` and
`libpve-san/tests/fixtures/storage-lab.cfg` are hand-written to describe
the iSCSI lab with the anonymized names of the capture: `san-storage-01`
(type `lvm`, VG `vg-san-01`), `local` (type `dir`) and `local-lvm`
(type `lvmthin`, VG `pve`, thin pool `data`). They stand in for the real
configuration until a capture records one.

The mock-test data `test-data/pvesh/storage.json` and `test-data/pve/storage.cfg`
are likewise fabricated stand-ins for the storage configuration of the
anonymized pvesh capture: they declare the storage IDs used by the captured
VM configs (`local`, `storage-nvme-001`, `local-lvm`, `storage-pool-001`,
`storage-pool-002`) with the same types and volume group names.

- Affected tests: `parses_storage_json`, `parses_storage_cfg`,
  `lvm_without_vgname_is_an_error` and `unknown_type_is_other`
  (libpve-san, `src/storage.rs`); the libpve-san integration tests that
  resolve VM disks through the storage configuration
  (`storage_id_differs_from_vg_name`, `thin_on_multipath_is_warned`,
  `raw_mapper_disk_is_warned`, `pid_with_wrong_cmdline_is_not_protected`,
  `missing_pid_file_is_not_protected`, `test_wwid_named_map_detection`,
  `test_library_with_mock_parse_vm_104`, `test_library_sys_traversal_mode`,
  `test_library_local_files_mode`), the daemon test
  `test_integration_disappeared_paths_fencing` and the pve-san-query test
  `query_reports_unprotected_reason` (which generates its own storage
  configuration fixture inline).
