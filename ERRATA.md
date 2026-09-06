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
