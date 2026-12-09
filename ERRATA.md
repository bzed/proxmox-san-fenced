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

## Capture tool and anonymizer tests

The capture tool and the shared `libsan-anonymize` library are tested before
any capture exists, so some tests use synthetic data. Captures made with
`pve-san-capture` will replace it.

- `harvests_lvm_report` (`libsan-anonymize/src/harvest.rs`): there is no
  capture of `vgs`/`lvs --reportformat json`; the report is written inline in
  the test.
- `harvests_storage_config` (`libsan-anonymize/src/harvest.rs`): there is no
  capture of `pvesh get /storage`; the storage configuration is written inline
  in the test.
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
`/etc/pve/storage.cfg`) yet. All storage configurations used by the tests are
hand-written in `libpve-san/tests/fixtures/` and pointed at by the tests
through the override environment variable of the respective parser:
`PVE_SAN_STORAGE_JSON` for the `get /storage` query of pvesh-mock and
`PVE_SAN_STORAGE_CFG` for the local-files mode of libpve-san. No test keeps a
copy of a storage configuration in `test-data/`.

- `storage-lab.json` and `storage-lab.cfg`: the iSCSI lab with the
  anonymized names of the capture: `san-storage-01` (type `lvm`, VG
  `vg-san-01`), `local` (type `dir`, path `/var/lib/vz`) and `local-lvm`
  (type `lvmthin`, VG `pve`, thin pool `data`). Used by the parser unit
  tests `parses_storage_json` and `parses_storage_cfg`
  (`libpve-san/src/storage.rs`), by the storage-override test
  `test_pvesh_mock_get_storage_uses_override`, and by the generated data
  directories of the libpve-san integration tests
  `storage_id_differs_from_vg_name`, `thin_on_multipath_is_warned`,
  `raw_mapper_disk_is_warned`, `pid_with_wrong_cmdline_is_not_protected` and
  `missing_pid_file_is_not_protected` (which copy the fixture into their
  data directory).
- `iscsi-lab-storage.cfg` (`tests/fixtures/`): a copy of
  `libpve-san/tests/fixtures/storage-lab.cfg` for the capture replay module
  `src/capture_replay.rs`, which replays the iSCSI lab captures through the
  fencing core. The replay constructs the discovery against the capture's
  baseline files and takes the storage definitions as a parameter, so the
  fixture is parsed by the tests and injected directly; the capture does not
  contain a storage configuration, so the fixture stands in for it. The same
  fixture is reused by `recording_from_capture` (`src/record/replay.rs`) and
  by the `from-capture` test of the `pve-san-replay` CLI
  (`tools/pve-san-replay/tests/replay_test.rs`), which convert the lab
  capture into a recording tree.
- `storage-capture.json` and `storage-capture.cfg`: the storage configuration
  of the anonymized pvesh capture: they declare the storage IDs used by the
  captured VM configs (`local`, `storage-nvme-001`, `local-lvm`,
  `storage-pool-001`, `storage-pool-002`) with the same types and volume
  group names. Served through the overrides to the libpve-san integration
  tests that resolve VM disks (`run_library_test`:
  `test_library_with_mock_list_vms`, `test_library_with_mock_parse_vm_104`,
  `test_library_with_mock_parse_vm_117`, `test_library_with_mock_parse_vm_141`,
  `test_library_with_mock_parse_vm_145`, `test_library_with_mock_parse_vm_147`,
  `test_stopped_vms_not_included`, `test_vm_tags_preserved`,
  `test_vmid_extraction_from_pve001_qemu_json`; plus
  `test_library_local_files_mode` and `test_library_sys_traversal_mode`,
  which use the `.cfg` variant), and to the pve-san-query integration tests
  that run the captured data (`run_pve_san_query`).

- ZFS storage cannot be resolved to a multipath map from sysfs/proc alone (the
  pool's virtual devices are only known to the ZFS tools), so no captured data
  exercises ZFS disk resolution. The parser test `zfs_storage_keeps_pool`
  (`libpve-san/src/storage.rs`) covers ZFS parsing; the limitation is
  documented in the `protect` module documentation and in the `pve-san-query`
  man page.

The daemon integration tests (`tests/integration_test.rs`) generate their own
storage configuration inline in their data directories (`write_vm_data` writes
a `storage.json` and points `PVE_SAN_STORAGE_JSON` at it), as do
`test_wwid_named_map_detection` (libpve-san),
`test_integration_disappeared_paths_recovers`,
`test_integration_wwid_named_maps`,
`test_integration_transient_failure_recovery` and
`query_reports_unprotected_reason`; the parser tests
`lvm_without_vgname_is_an_error` and `unknown_type_is_other` test the parsers
with inline configurations.
