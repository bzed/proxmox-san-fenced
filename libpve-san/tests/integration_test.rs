//! Integration tests for libpve-san
//!
//! These tests use the pvesh-mock tool to simulate pvesh responses.
//!
//! To run these tests, first build pvesh-mock:
//!   cargo build --package pvesh-mock
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! This program is distributed in the hope that it will be useful,
//! but WITHOUT ANY WARRANTY; without even the implied warranty of
//! MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
//! GNU Affero General Public License for more details.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use libpve_san::{get_san_storage_info_sync_with_pvesh, PveSanError, SanStorageInfo};
use std::env;
use std::path::PathBuf;
use std::process::{Command, Output};

/// Helper to dynamically find workspace binaries whether running via `cargo test` (target/debug)
/// or `cargo llvm-cov` (target/llvm-cov-target/debug)
fn get_bin_path(name: &str) -> std::path::PathBuf {
    let mut path = std::env::current_exe().expect("Failed to get current executable path");
    path.pop(); // remove test binary name
    if path.ends_with("deps") {
        path.pop();
    }
    path.join(name)
}

static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct EnvGuard {
    saved_vars: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn new(keys: &[&str]) -> Self {
        let mut saved_vars = Vec::new();
        for key in keys {
            let val = std::env::var(key).ok();
            saved_vars.push((key.to_string(), val));
        }
        Self { saved_vars }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, val) in &self.saved_vars {
            if let Some(v) = val {
                std::env::set_var(key, v);
            } else {
                std::env::remove_var(key);
            }
        }
    }
}

/// Helper to get the workspace root directory
fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is the directory containing libpve-san's Cargo.toml
    // which is /home/bzed/workspace/conova/vibe/pve-san-fenced/libpve-san
    // We need to go up one level to get the workspace root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Helper to get the test data directory
fn test_data_dir() -> PathBuf {
    workspace_root().join("test-data/pvesh")
}

/// Get the path to the pvesh-mock binary
fn pvesh_mock_path() -> PathBuf {
    get_bin_path("pvesh-mock")
}

/// Run pvesh-mock with given arguments and return the output
fn run_pvesh_mock(args: &[&str]) -> Output {
    let _lock = ENV_LOCK.lock().unwrap();
    let pvesh_mock_path = pvesh_mock_path();
    let test_data = test_data_dir();
    let cwd = workspace_root();

    Command::new(pvesh_mock_path)
        .args(args)
        .env("PVE_SAN_TEST_DATA_DIR", test_data)
        .current_dir(&cwd)
        .output()
        .expect("Failed to run pvesh-mock")
}

/// Run the actual library code with the mock pvesh command
fn run_library_test(node: &str) -> Result<SanStorageInfo, PveSanError> {
    let _lock = ENV_LOCK.lock().unwrap();
    let pvesh_mock_path = pvesh_mock_path();
    let test_data = test_data_dir();

    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_SYS_PATH"]);
    env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);

    let result = get_san_storage_info_sync_with_pvesh(node, pvesh_mock_path.to_str().unwrap());

    result
}

// Simple tests that verify the mock pvesh returns the expected data

#[test]
fn test_pvesh_mock_ls_qemu() {
    let output = run_pvesh_mock(&["ls", "/nodes/pve001/qemu", "--output-format", "json"]);

    assert!(output.status.success(), "pvesh-mock ls should succeed");

    let json_output = String::from_utf8(output.stdout).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    // Should be an array
    assert!(data.is_array(), "Expected JSON array");

    // Should have at least one VM
    let vms = data.as_array().unwrap();
    assert!(!vms.is_empty(), "Expected at least one VM");

    // Check that VMs have required fields
    for vm in vms {
        assert!(vm.get("vmid").is_some(), "VM should have vmid");
        assert!(vm.get("name").is_some(), "VM should have name");
        assert!(vm.get("status").is_some(), "VM should have status");
    }
}

#[test]
fn test_pvesh_mock_get_vm_config() {
    let output = run_pvesh_mock(&[
        "get",
        "/nodes/pve001/qemu/104/config",
        "--output-format",
        "json",
    ]);

    assert!(output.status.success(), "pvesh-mock get should succeed");

    let json_output = String::from_utf8(output.stdout).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    // Should be an object
    assert!(data.is_object(), "Expected JSON object");

    // Check for expected fields
    assert_eq!(data["name"], "test-vm-001");
    assert_eq!(
        data["virtio0"],
        "storage-pool-002:vm-104-disk-0.qcow2,cache=none,size=50G"
    );

    // Check for disk
    assert!(data.get("virtio0").is_some(), "Should have virtio0 disk");
}

#[test]
fn test_library_with_mock_list_vms() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Should have the correct node name
            assert_eq!(info.node, "pve001");

            // Should have multiple running VMs
            let running_vms: Vec<_> = info
                .vms
                .iter()
                .filter(|vm| vm.status == "running")
                .collect();

            assert!(
                !running_vms.is_empty(),
                "Expected at least one running VM, got {}",
                running_vms.len()
            );

            // Check that all running VMs have valid VMIDs
            for vm in &running_vms {
                assert!(vm.vmid > 0, "VMID should be positive");
                assert!(!vm.name.is_empty(), "VM name should not be empty");
            }
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_library_with_mock_parse_vm_104() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Find VM with ID 104
            let vm_104 = info.vms.iter().find(|vm| vm.vmid == 104);
            assert!(vm_104.is_some(), "Expected to find VM 104");

            let vm = vm_104.unwrap();
            assert_eq!(vm.name, "test-vm-001");
            assert!(vm.status == "running");

            // Check disks
            assert!(!vm.disks.is_empty(), "VM 104 should have at least one disk");

            // Find the virtio0 disk
            let virtio0 = vm.disks.iter().find(|d| d.device_id == "virtio0");
            assert!(virtio0.is_some(), "Expected to find virtio0 disk");

            let disk = virtio0.unwrap();
            assert_eq!(disk.storage, "storage-pool-002:vm-104-disk-0.qcow2");
            assert_eq!(disk.size_bytes, Some(50 * 1024 * 1024 * 1024)); // 50G
            assert_eq!(disk.device_mapper_name, Some("mpatha / mpathb".to_string()));
            assert_eq!(
                disk.device_path,
                Some("/dev/mapper/mpatha / /dev/mapper/mpathb".to_string())
            );

            // Check root-level multipath_devices section
            assert_eq!(
                info.multipath_devices.as_ref().and_then(|m| m.get("104")),
                Some(&vec!["mpatha".to_string(), "mpathb".to_string()])
            );
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_library_with_mock_parse_vm_117() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Find VM with ID 117 (has multiple disks including efidisk)
            let vm_117 = info.vms.iter().find(|vm| vm.vmid == 117);
            assert!(vm_117.is_some(), "Expected to find VM 117");

            let vm = vm_117.unwrap();
            assert_eq!(vm.name, "test-vm-005");

            // Should have virtio0 and efidisk0
            let disk_ids: Vec<_> = vm.disks.iter().map(|d| &d.device_id).collect();
            assert!(
                disk_ids.contains(&&"virtio0".to_string()),
                "Should have virtio0"
            );
            assert!(
                disk_ids.contains(&&"efidisk0".to_string()),
                "Should have efidisk0"
            );

            // Check virtio0 disk size
            let virtio0 = vm.disks.iter().find(|d| d.device_id == "virtio0").unwrap();
            assert_eq!(virtio0.size_bytes, Some(100 * 1024 * 1024 * 1024)); // 100G
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_library_with_mock_parse_vm_141() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Find VM with ID 141 (has nvme storage)
            let vm_141 = info.vms.iter().find(|vm| vm.vmid == 141);
            assert!(vm_141.is_some(), "Expected to find VM 141");

            let vm = vm_141.unwrap();
            assert_eq!(vm.name, "test-vm-013");

            // Should have scsi0 and efidisk0
            let disk_ids: Vec<_> = vm.disks.iter().map(|d| &d.device_id).collect();
            assert!(
                disk_ids.contains(&&"scsi0".to_string()),
                "Should have scsi0"
            );
            assert!(
                disk_ids.contains(&&"efidisk0".to_string()),
                "Should have efidisk0"
            );

            // Check scsi0 disk
            let scsi0 = vm.disks.iter().find(|d| d.device_id == "scsi0").unwrap();
            assert_eq!(scsi0.storage, "storage-nvme-001:vm-141-disk-0");
            assert_eq!(scsi0.size_bytes, Some(100 * 1024 * 1024 * 1024)); // 100G
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_library_with_mock_parse_vm_145() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Find VM with ID 145 (has scsi0 with size=20G)
            let vm_145 = info.vms.iter().find(|vm| vm.vmid == 145);
            assert!(vm_145.is_some(), "Expected to find VM 145");

            let vm = vm_145.unwrap();
            assert_eq!(vm.name, "test-vm-015");

            // Should have scsi0
            let scsi0 = vm.disks.iter().find(|d| d.device_id == "scsi0");
            assert!(scsi0.is_some(), "Expected to find scsi0 disk");

            let disk = scsi0.unwrap();
            assert_eq!(disk.storage, "storage-pool-001:vm-145-disk-1.qcow2");
            assert_eq!(disk.size_bytes, Some(20 * 1024 * 1024 * 1024)); // 20G
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_library_with_mock_parse_vm_147() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // Find VM with ID 147 (has sata1)
            let vm_147 = info.vms.iter().find(|vm| vm.vmid == 147);
            assert!(vm_147.is_some(), "Expected to find VM 147");

            let vm = vm_147.unwrap();
            assert_eq!(vm.name, "test-vm-016");

            // Should have sata1
            let sata1 = vm.disks.iter().find(|d| d.device_id == "sata1");
            assert!(sata1.is_some(), "Expected to find sata1 disk");

            let disk = sata1.unwrap();
            assert_eq!(disk.storage, "storage-pool-001:vm-147-disk-1.qcow2");
            assert_eq!(disk.size_bytes, Some(100 * 1024 * 1024 * 1024)); // 100G
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_pvesh_not_found_error() {
    let _lock = ENV_LOCK.lock().unwrap();
    // Test with a non-existent pvesh command
    let result = get_san_storage_info_sync_with_pvesh("pve001", "nonexistent-pvesh-command");

    match result {
        Ok(_) => panic!("Expected error when pvesh command not found"),
        Err(e) => {
            // With the new implementation, we get a PveshError when the command doesn't exist
            // (the error happens when trying to spawn the command)
            assert!(matches!(e, PveSanError::PveshError(_)));
        }
    }
}

#[test]
fn test_node_not_specified_error() {
    // Test with empty node - should fail at config creation
    use libpve_san::{PveSanConfig, PveSanError};

    let config_result = PveSanConfig::with_node("");
    assert!(matches!(config_result, Err(PveSanError::NoNodeError)));
}

#[test]
fn test_stopped_vms_not_included() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // VM 130 is stopped, should not be in the list
            let vm_130 = info.vms.iter().find(|vm| vm.vmid == 130);
            assert!(vm_130.is_none(), "Stopped VM 130 should not be in the list");
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_vm_tags_preserved() {
    let result = run_library_test("pve001");

    match result {
        Ok(info) => {
            // VM 145 has tags
            let vm_145 = info.vms.iter().find(|vm| vm.vmid == 145).unwrap();
            // Note: tags are in the config but not currently stored in VmInfo
            // This test just verifies the VM exists
            assert_eq!(vm_145.name, "test-vm-015");
        }
        Err(e) => panic!("Failed to get SAN storage info: {}", e),
    }
}

#[test]
fn test_vmid_extraction_from_pve001_qemu_json() {
    let result = run_library_test("pve001").unwrap();
    let mut vmids: Vec<_> = result.vms.iter().map(|vm| vm.vmid).collect();
    vmids.sort_unstable();

    let mut expected_vmids = vec![
        132, 145, 141, 105, 144, 147, 131, 122, 114, 126, 116, 104, 133, 140, 117,
    ];
    expected_vmids.sort_unstable();

    assert_eq!(vmids, expected_vmids);
}

#[test]
fn test_library_local_files_mode() {
    let _lock = ENV_LOCK.lock().unwrap();
    let test_data = test_data_dir();

    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_SYS_PATH"]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);

    let result = libpve_san::get_san_storage_info_sync("pve001");

    match result {
        Ok(info) => {
            assert_eq!(info.node, "pve001");

            // Local files mode should find all 16 VMs (including 130)
            let mut vmids: Vec<u64> = info.vms.iter().map(|vm| vm.vmid).collect();
            vmids.sort_unstable();

            let mut expected = vec![
                104, 105, 114, 116, 117, 122, 126, 130, 131, 132, 133, 140, 141, 144, 145, 147, 999,
            ];
            expected.sort_unstable();

            assert_eq!(vmids, expected);

            // Verify VM 130 is present and has status "running" (since local mode treats all as running)
            let vm_130 = info.vms.iter().find(|vm| vm.vmid == 130).unwrap();
            assert_eq!(vm_130.status, "running");
        }
        Err(e) => panic!("Failed to get SAN storage info in LocalFiles mode: {e}"),
    }
}

#[test]
fn test_library_sys_traversal_mode() {
    let _lock = ENV_LOCK.lock().unwrap();
    let test_data = test_data_dir();
    let mock_sys = workspace_root().join("test-data/sys");

    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_SYS_PATH"]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);
    std::env::set_var("PVE_SAN_SYS_PATH", &mock_sys);

    let result = libpve_san::get_san_storage_info_sync("pve001");

    match result {
        Ok(info) => {
            assert_eq!(info.node, "pve001");

            // Find VM 104
            let vm_104 = info.vms.iter().find(|vm| vm.vmid == 104).unwrap();
            let disk = &vm_104.disks[0];
            assert_eq!(disk.storage, "storage-pool-002:vm-104-disk-0.qcow2");
            assert_eq!(disk.device_mapper_name, Some("mpatha".to_string()));
            assert_eq!(disk.device_path, Some("/dev/mapper/mpatha".to_string()));

            // Check root-level multipath_devices section for 104
            assert_eq!(
                info.multipath_devices.as_ref().and_then(|m| m.get("104")),
                Some(&vec!["mpatha".to_string()])
            );

            // Verify expected multipath mappings for all other active VMs
            let expected_mappings = vec![
                ("104", vec!["mpatha"]),
                ("114", vec!["mpathb"]),
                ("116", vec!["mpatha", "mpathb"]),
                ("126", vec!["mpatha"]),
                ("130", vec!["mpatha", "mpathb"]),
                ("131", vec!["mpatha", "mpathb"]),
                ("132", vec!["mpatha", "mpathb"]),
                ("133", vec!["mpatha", "mpathb"]),
                ("140", vec!["mpatha", "mpathb"]),
                ("144", vec!["mpathb"]),
                ("145", vec!["mpathb"]),
                ("147", vec!["mpathb"]),
            ];

            let mpaths = info.multipath_devices.as_ref().unwrap();
            for (vmid, expected) in expected_mappings {
                let actual = mpaths.get(vmid).unwrap_or_else(|| {
                    panic!("VM {vmid} should have mapped multipath devices");
                });
                let expected_strs: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
                assert_eq!(actual, &expected_strs, "VM {vmid} mapping mismatch");
            }

            // Ensure other VMs (105, 117, 122, 141, 999) do not have any multipath devices mapped
            for unmapped in &["105", "117", "122", "141", "999"] {
                assert!(
                    mpaths.get(*unmapped).is_none(),
                    "VM {unmapped} should not have any mapped multipath devices"
                );
            }
        }
        Err(e) => panic!("Failed to get SAN storage info in SysTraversal mode: {e}"),
    }
}

#[test]
fn test_wwid_named_map_detection() {
    // WWID-named multipath maps (user_friendly_names no) must be detected via
    // the multipathd map list or the dm uuid fallback - never silently missed.
    let _lock = ENV_LOCK.lock().unwrap();
    let pvesh_mock = pvesh_mock_path();

    let mock_root = workspace_root().join("target/mock-sys-wwid-test");
    let _ = std::fs::remove_dir_all(&mock_root);
    let wwid = "36001405a415ff6800000000000000100";

    // sysfs mock: dm-0 is the WWID-named map, dm-1 the VM disk volume on top
    let mock_sys = mock_root.join("sys");
    std::fs::create_dir_all(mock_sys.join("block/dm-0/dm")).unwrap();
    std::fs::create_dir_all(mock_sys.join("block/dm-1/dm")).unwrap();
    std::fs::create_dir_all(mock_sys.join("block/dm-1/slaves")).unwrap();
    std::fs::write(
        mock_sys.join("block/dm-0/dm/name"),
        format!(
            "{wwid}
"
        ),
    )
    .unwrap();
    std::fs::write(
        mock_sys.join("block/dm-0/dm/uuid"),
        format!(
            "mpath-{wwid}
"
        ),
    )
    .unwrap();
    std::fs::write(
        mock_sys.join("block/dm-1/dm/name"),
        "teststore-vm--100--disk--0
",
    )
    .unwrap();
    std::fs::write(mock_sys.join("block/dm-1/slaves/dm-0"), "").unwrap();

    // pvesh mock data: one running VM with a disk on the volume
    let test_data = mock_root.join("pvesh");
    std::fs::create_dir_all(test_data.join("get_nodes/config")).unwrap();
    std::fs::write(
        test_data.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","pid":1234,"status":"running","vmid":100}]"#,
    )
    .unwrap();
    std::fs::write(
        test_data.join("get_nodes/config/100.json"),
        r#"{"scsi0":"teststore:vm-100-disk-0,size=10G"}"#,
    )
    .unwrap();
    std::fs::write(test_data.join("lsblk.json"), r#"{"blockdevices": []}"#).unwrap();

    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_SYS_PATH"]);
    env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);
    env::set_var("PVE_SAN_SYS_PATH", &mock_sys);

    let assert_wwid_found = |info: &SanStorageInfo, label: &str| {
        let vm = info.vms.iter().find(|vm| vm.vmid == 100).unwrap();
        let disk = &vm.disks[0];
        assert_eq!(
            disk.device_mapper_name,
            Some(wwid.to_string()),
            "{label}: WWID-named map not resolved"
        );
        assert_eq!(disk.device_path, Some(format!("/dev/mapper/{wwid}")));
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    // 1. Detection via the multipathd map list (map name is the WWID)
    {
        let detector = libpve_san::MpathDetector::from_map_names([wwid.to_string()]);
        let client =
            libpve_san::PveSanClient::with_node_and_pvesh("pve001", pvesh_mock.to_str().unwrap())
                .unwrap();
        let info = rt
            .block_on(client.get_san_storage_info_with_detector(&detector))
            .unwrap();
        assert_wwid_found(&info, "multipathd map list");
    }

    // 2. Detection via the dm uuid fallback (no multipathd data available)
    {
        let detector = libpve_san::MpathDetector::new();
        let client =
            libpve_san::PveSanClient::with_node_and_pvesh("pve001", pvesh_mock.to_str().unwrap())
                .unwrap();
        let info = rt
            .block_on(client.get_san_storage_info_with_detector(&detector))
            .unwrap();
        assert_wwid_found(&info, "dm uuid fallback");
    }
}
