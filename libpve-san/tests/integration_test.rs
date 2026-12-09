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

use libpve_san::{
    get_san_storage_info_sync_with_pvesh, Discovery, DiscoveryWarning, HostPaths, MpathDetector,
    PveSanClient, PveSanError, SanStorageInfo,
};
use std::collections::BTreeSet;
use std::env;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// The path of the workspace binary `name` (built by `cargo build
/// --workspace` or `cargo test --workspace`).
///
/// The binaries live in the profile directory (`target/debug`); the test
/// executable sits below it, in `deps/` with the classic Cargo layout or in
/// `build/<package>/<hash>/out/` with the newer build-dir layout, so the
/// nearest ancestor directory that holds `name` is used.
fn get_bin_path(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("Failed to get current executable path");
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} not found above {}", exe.display()))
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

/// Path of a storage configuration fixture in `libpve-san/tests/fixtures`.
/// Tests point pvesh-mock (`PVE_SAN_STORAGE_JSON`) and the local-files mode
/// (`PVE_SAN_STORAGE_CFG`) at these files instead of keeping a copy in the
/// test data directory.
fn storage_fixture(name: &str) -> PathBuf {
    workspace_root()
        .join("libpve-san")
        .join("tests")
        .join("fixtures")
        .join(name)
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

    let _guard = EnvGuard::new(&[
        "PVE_SAN_TEST_DATA_DIR",
        "PVE_SAN_SYS_PATH",
        "PVE_SAN_STORAGE_JSON",
    ]);
    env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);
    // The storage configuration of the captured test data is served from the
    // fixture, so the resolution does not depend on a file in test-data/.
    env::set_var(
        "PVE_SAN_STORAGE_JSON",
        storage_fixture("storage-capture.json"),
    );
    // The real sysfs capture resolves the LVM disks of the test VMs to the
    // captured multipath maps.
    env::set_var("PVE_SAN_SYS_PATH", workspace_root().join("test-data/sys"));

    let result = get_san_storage_info_sync_with_pvesh(node, pvesh_mock_path.to_str().unwrap());

    result
}

/// Writes a minimal sysfs `block` tree: one directory per device under
/// `sys_root/block/<kernel_name>/` with a `dm/name` file holding the mapped
/// name, an optional `dm/uuid` file and optional `slaves` symlinks (as
/// plain files, which is all [`libpve_san::MpathDetector`] needs).
fn write_dm_sysfs(sys_root: &std::path::Path, devices: &[(&str, &str, Option<&str>, &[&str])]) {
    for (kernel_name, mapped_name, uuid, slaves) in devices {
        let dm_dir = sys_root.join("block").join(kernel_name);
        std::fs::create_dir_all(dm_dir.join("dm")).unwrap();
        std::fs::write(dm_dir.join("dm").join("name"), format!("{mapped_name}\n")).unwrap();
        if let Some(uuid) = uuid {
            std::fs::write(dm_dir.join("dm").join("uuid"), format!("{uuid}\n")).unwrap();
        }
        if !slaves.is_empty() {
            std::fs::create_dir_all(dm_dir.join("slaves")).unwrap();
            for slave in *slaves {
                std::fs::write(dm_dir.join("slaves").join(slave), "").unwrap();
            }
        }
    }
}

/// Writes a proc mount table at `<proc_root>/self/mountinfo` with the given
/// `<mount id> <parent id> <maj:min> <root> <mount point> <opts> ... - <fstype>
/// <source> <super opts>` lines.
fn write_mountinfo(proc_root: &std::path::Path, lines: &[&str]) {
    std::fs::create_dir_all(proc_root.join("self")).unwrap();
    std::fs::write(proc_root.join("self").join("mountinfo"), lines.join("\n")).unwrap();
}

/// Writes a `/dev/disk/by-id/<name>` symlink under `dev_root` pointing at
/// `target`, the device the by-id name stands for.
fn write_by_id_symlink(dev_root: &std::path::Path, name: &str, target: &str) {
    let dir = dev_root.join("disk").join("by-id");
    std::fs::create_dir_all(&dir).unwrap();
    let _ = std::fs::remove_file(dir.join(name));
    std::os::unix::fs::symlink(target, dir.join(name)).unwrap();
}

/// Writes a fake `<proc_root>/<pid>` tree (stat and cmdline) so that the
/// QEMU process check of a discovery reads the generated process state
/// instead of the real /proc of the test host. The command line carries the
/// given consecutive arguments; the start time is a fixed placeholder.
fn write_proc_tree(proc_root: &std::path::Path, pid: u32, args: &[&str]) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    // Field 22 of the stat line is the process start time in clock ticks
    // since boot; the command name may contain spaces and parentheses, so
    // the fields are counted after the last ')'.
    let mut stat = format!("{pid} (qemu-system-x86_64) S");
    for _ in 4..22 {
        stat.push_str(" 0");
    }
    stat.push_str(" 424242 0 0 0 0 0 0 0 0 0 0 0 0\n");
    std::fs::write(dir.join("stat"), stat).unwrap();
    let mut cmdline = Vec::new();
    for arg in args {
        cmdline.extend_from_slice(arg.as_bytes());
        cmdline.push(0);
    }
    std::fs::write(dir.join("cmdline"), cmdline).unwrap();
}

/// A dummy process whose command line carries `-id <vmid>`, mimicking the
/// QEMU process of that VM. It is killed and reaped when dropped, also when
/// the test fails.
struct DummyProcess {
    child: std::process::Child,
}

impl DummyProcess {
    fn spawn(id: u64) -> Self {
        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 600; :")
            .arg("-id")
            .arg(id.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("Failed to spawn dummy process");
        Self { child }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for DummyProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The generated directories of a discovery test: the pvesh data directory
/// (with the storage-lab fixture as its storage configuration), the sysfs
/// root, the proc root (with the mount table), the device root (with the
/// `/dev/disk/by-id` symlinks) and the QEMU PID directory.
struct DiscoveryFixture {
    data_dir: PathBuf,
    sys_root: PathBuf,
    proc_root: PathBuf,
    dev_root: PathBuf,
    pid_dir: PathBuf,
}

/// Creates an isolated fixture for the discovery tests: a pvesh data
/// directory with the storage-lab fixture as its storage configuration, a
/// generated sysfs root, a generated proc root and a generated device root.
/// The fixture lives in the system temporary directory (never below the
/// workspace or `$HOME`), named per test and process.
fn discovery_fixture(name: &str) -> DiscoveryFixture {
    let root =
        std::env::temp_dir().join(format!("pve-san-discovery-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("pvesh/get_nodes/config")).unwrap();
    std::fs::create_dir_all(root.join("sys/block")).unwrap();
    std::fs::create_dir_all(root.join("proc/self")).unwrap();
    std::fs::create_dir_all(root.join("dev/disk/by-id")).unwrap();
    std::fs::create_dir_all(root.join("pids")).unwrap();

    // Mirror the storage-lab fixture: `san-storage-01` is an LVM storage
    // whose VG name differs from the storage ID used in VM configs.
    std::fs::write(
        root.join("pvesh/storage.json"),
        std::fs::read_to_string(
            workspace_root()
                .join("libpve-san")
                .join("tests")
                .join("fixtures")
                .join("storage-lab.json"),
        )
        .unwrap(),
    )
    .unwrap();

    DiscoveryFixture {
        data_dir: root.join("pvesh"),
        sys_root: root.join("sys"),
        proc_root: root.join("proc"),
        dev_root: root.join("dev"),
        pid_dir: root.join("pids"),
    }
}

/// Runs a discovery against the given fixture.
fn run_discovery(fixture: &DiscoveryFixture) -> Discovery {
    let _lock = ENV_LOCK.lock().unwrap();
    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_SYS_PATH"]);
    env::set_var("PVE_SAN_TEST_DATA_DIR", &fixture.data_dir);

    let client =
        PveSanClient::with_node_and_pvesh("pve001", pvesh_mock_path().to_str().unwrap()).unwrap();
    let paths = HostPaths {
        sys_root: fixture.sys_root.clone(),
        proc_root: fixture.proc_root.clone(),
        dev_root: fixture.dev_root.clone(),
        qemu_pid_dir: fixture.pid_dir.clone(),
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(client.discover(&MpathDetector::new(), &paths))
        .unwrap()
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
fn test_pvesh_mock_get_storage_uses_override() {
    // The `get /storage` query is served from the file given by the
    // PVE_SAN_STORAGE_JSON override, so tests can point it at a fixture
    // without keeping a storage.json in the test data directory.
    let _lock = ENV_LOCK.lock().unwrap();
    let _guard = EnvGuard::new(&["PVE_SAN_STORAGE_JSON"]);
    env::set_var("PVE_SAN_STORAGE_JSON", storage_fixture("storage-lab.json"));

    let output = Command::new(pvesh_mock_path())
        .args(["get", "/storage", "--output-format", "json"])
        .env("PVE_SAN_TEST_DATA_DIR", test_data_dir())
        .output()
        .expect("Failed to run pvesh-mock");

    assert!(
        output.status.success(),
        "pvesh-mock get /storage should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let data: serde_json::Value =
        serde_json::from_str(&String::from_utf8(output.stdout).expect("valid JSON")).unwrap();
    let ids: Vec<&str> = data
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|entry| entry.get("storage"))
        .filter_map(|id| id.as_str())
        .collect();
    assert!(
        ids.contains(&"san-storage-01"),
        "override not used, got storage ids: {ids:?}"
    );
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
            assert_eq!(disk.device_mapper_name, Some("mpatha".to_string()));
            assert_eq!(disk.device_path, Some("/dev/mapper/mpatha".to_string()));

            // Check root-level multipath_devices section
            assert_eq!(
                info.multipath_devices.as_ref().and_then(|m| m.get("104")),
                Some(&vec!["mpatha".to_string()])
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

    let _guard = EnvGuard::new(&[
        "PVE_SAN_TEST_DATA_DIR",
        "PVE_SAN_SYS_PATH",
        "PVE_SAN_STORAGE_CFG",
    ]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);
    // Local-files mode reads the storage configuration from the explicit
    // override, not from a file in test-data/.
    std::env::set_var(
        "PVE_SAN_STORAGE_CFG",
        storage_fixture("storage-capture.cfg"),
    );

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

    let _guard = EnvGuard::new(&[
        "PVE_SAN_TEST_DATA_DIR",
        "PVE_SAN_SYS_PATH",
        "PVE_SAN_STORAGE_CFG",
    ]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", &test_data);
    std::env::set_var("PVE_SAN_SYS_PATH", &mock_sys);
    // Local-files mode reads the storage configuration from the explicit
    // override, not from a file in test-data/.
    std::env::set_var(
        "PVE_SAN_STORAGE_CFG",
        storage_fixture("storage-capture.cfg"),
    );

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

    let mock_root =
        std::env::temp_dir().join(format!("pve-san-mock-sys-wwid-test-{}", std::process::id()));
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
    std::fs::write(
        test_data.join("storage.json"),
        r#"[{"storage": "teststore", "type": "lvm", "vgname": "teststore"}]"#,
    )
    .unwrap();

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

#[test]
fn storage_id_differs_from_vg_name() {
    // The VM config references the storage by its ID (`san-storage-01`);
    // the actual LVM volume group is `vg-san-01`, so resolution must go
    // through the storage configuration, and the cdrom disk must be skipped.
    let fixture = discovery_fixture("storage_id_differs");

    // dm-1 is the LVM volume of the VM, stacked on the multipath map dm-0.
    write_dm_sysfs(
        &fixture.sys_root,
        &[
            (
                "dm-0",
                "mpatha",
                Some("mpath-360000000000000000000000000000001"),
                &[],
            ),
            ("dm-1", "vg--san--01-lv--0001", None, &["dm-0"]),
        ],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":100}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/100.json"),
        r#"{"name":"test-vm","scsi0":"san-storage-01:lv-0001,size=3G","ide2":"local:iso/x.iso,media=cdrom"}"#,
    )
    .unwrap();

    let dummy = DummyProcess::spawn(100);
    std::fs::write(
        fixture.pid_dir.join("100.pid"),
        format!("{}\n", dummy.pid()),
    )
    .unwrap();
    // The discovery reads the process state of the fixture, not the real
    // /proc of the test host.
    write_proc_tree(&fixture.proc_root, dummy.pid(), &["-id", "100"]);

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.warnings.is_empty(),
        "unexpected warnings: {:?}",
        discovery.warnings
    );
    assert_eq!(discovery.vms.len(), 1, "VM 100 should be protected");
    let vm = &discovery.vms[0];
    assert_eq!(vm.vmid, 100);
    assert_eq!(vm.name, "test-vm");
    assert_eq!(vm.maps, BTreeSet::from(["mpatha".to_string()]));
    assert_eq!(vm.process.pid, dummy.pid());
    assert!(vm.process.start_time > 0);

    drop(dummy);
}

#[test]
fn thin_on_multipath_is_warned() {
    // An LVM-thin disk whose device chain reaches a multipath map is
    // reported but never protected.
    let fixture = discovery_fixture("thin_on_multipath");

    write_dm_sysfs(
        &fixture.sys_root,
        &[
            (
                "dm-0",
                "mpatha",
                Some("mpath-360000000000000000000000000000001"),
                &[],
            ),
            ("dm-1", "pve-vm--101--disk--0", None, &["dm-0"]),
        ],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":101}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/101.json"),
        r#"{"name":"test-vm","scsi0":"local-lvm:vm-101-disk-0,size=10G","ide2":"local:iso/x.iso,media=cdrom"}"#,
    )
    .unwrap();

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "thin storage must not be protected"
    );
    assert_eq!(
        discovery.warnings,
        vec![DiscoveryWarning::ThinOnMultipath {
            vmid: 101,
            disk: "scsi0".to_string(),
            storage: "local-lvm".to_string(),
        }]
    );
}

#[test]
fn raw_mapper_disk_is_warned() {
    // A disk that references a device-mapper device directly is reported,
    // but only LVM volumes are protected.
    let fixture = discovery_fixture("raw_mapper_disk");

    write_dm_sysfs(
        &fixture.sys_root,
        &[(
            "dm-0",
            "mpatha",
            Some("mpath-360000000000000000000000000000001"),
            &[],
        )],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":102}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/102.json"),
        r#"{"name":"test-vm","scsi0":"/dev/mapper/mpatha,size=10G"}"#,
    )
    .unwrap();

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "raw mapper disks must not be protected"
    );
    assert_eq!(
        discovery.warnings,
        vec![DiscoveryWarning::OtherOnMultipath {
            vmid: 102,
            disk: "scsi0".to_string(),
            detail: "mpatha".to_string(),
        }]
    );
}

#[test]
fn by_id_disk_is_warned() {
    // A disk that is referenced through the `/dev/disk/by-id/` symlink tree
    // whose target sits on a multipath map is reported, but not protected.
    // The symlink is resolved relative to the generated device root, so the
    // resolution does not touch the real /dev.
    let fixture = discovery_fixture("by_id_disk");

    write_dm_sysfs(
        &fixture.sys_root,
        &[(
            "dm-0",
            "mpatha",
            Some("mpath-360000000000000000000000000000001"),
            &[],
        )],
    );
    // The by-id name of the multipath map points at its dm device.
    write_by_id_symlink(
        &fixture.dev_root,
        "wwid-360000000000000000000000000000001",
        "../../dm-0",
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":105}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/105.json"),
        r#"{"name":"test-vm","scsi0":"/dev/disk/by-id/wwid-360000000000000000000000000000001,size=10G"}"#,
    )
    .unwrap();

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "by-id disks must not be protected"
    );
    assert_eq!(
        discovery.warnings,
        vec![DiscoveryWarning::OtherOnMultipath {
            vmid: 105,
            disk: "scsi0".to_string(),
            detail: "mpatha".to_string(),
        }]
    );
}

#[test]
fn dir_storage_on_multipath_is_warned() {
    // A disk on a `dir` storage whose file system is mounted from a
    // multipath map is reported, but not protected. The mount table is the
    // generated one of the fixture, so the resolution does not depend on
    // the mounts of the test host.
    let fixture = discovery_fixture("dir_storage");

    write_dm_sysfs(
        &fixture.sys_root,
        &[(
            "dm-0",
            "mpatha",
            Some("mpath-360000000000000000000000000000001"),
            &[],
        )],
    );
    // The `local` dir storage lives at /var/lib/vz (see the storage-lab
    // fixture); its mount source is the multipath map.
    write_mountinfo(
        &fixture.proc_root,
        &[
            "21 1 0:21 / / rw - ext4 /dev/mapper/mpatha rw",
            "26 21 98:1 /var/lib/vz /var/lib/vz rw - ext4 /dev/mapper/mpatha rw",
        ],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":106}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/106.json"),
        r#"{"name":"test-vm","scsi0":"local:vm-106-disk-0,size=10G"}"#,
    )
    .unwrap();

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "dir storages on multipath must not be protected"
    );
    assert_eq!(
        discovery.warnings,
        vec![DiscoveryWarning::OtherOnMultipath {
            vmid: 106,
            disk: "scsi0".to_string(),
            detail: "mpatha".to_string(),
        }]
    );
}

#[test]
fn pid_with_wrong_cmdline_is_not_protected() {
    // The PID file points at a process that is not the QEMU process of the
    // VM (stale PID or unrelated process): the VM is not protected.
    let fixture = discovery_fixture("pid_wrong_cmdline");

    write_dm_sysfs(
        &fixture.sys_root,
        &[
            (
                "dm-0",
                "mpatha",
                Some("mpath-360000000000000000000000000000001"),
                &[],
            ),
            ("dm-1", "vg--san--01-lv--0002", None, &["dm-0"]),
        ],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":103}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/103.json"),
        r#"{"name":"test-vm","scsi0":"san-storage-01:lv-0002,size=5G"}"#,
    )
    .unwrap();

    // A process whose command line names a different VM.
    let dummy = DummyProcess::spawn(999);
    std::fs::write(
        fixture.pid_dir.join("103.pid"),
        format!("{}\n", dummy.pid()),
    )
    .unwrap();
    write_proc_tree(
        &fixture.proc_root,
        dummy.pid(),
        &["sh", "-c", "sleep 600; :", "-id", "999"],
    );

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "VM with a foreign process must not be protected"
    );
    let DiscoveryWarning::NoProcess { vmid, reason } = &discovery.warnings[0] else {
        panic!("expected a NoProcess warning, got {:?}", discovery.warnings);
    };
    assert_eq!(*vmid, 103);
    assert!(reason.contains("103"), "unexpected reason: {reason}");

    drop(dummy);
}

#[test]
fn missing_pid_file_is_not_protected() {
    // No PID file at all: the QEMU process of the VM is unknown, so the VM
    // is not protected.
    let fixture = discovery_fixture("missing_pid_file");

    write_dm_sysfs(
        &fixture.sys_root,
        &[
            (
                "dm-0",
                "mpatha",
                Some("mpath-360000000000000000000000000000001"),
                &[],
            ),
            ("dm-1", "vg--san--01-lv--0003", None, &["dm-0"]),
        ],
    );

    std::fs::write(
        fixture.data_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","status":"running","vmid":104}]"#,
    )
    .unwrap();
    std::fs::write(
        fixture.data_dir.join("get_nodes/config/104.json"),
        r#"{"name":"test-vm","scsi0":"san-storage-01:lv-0003,size=5G"}"#,
    )
    .unwrap();

    let discovery = run_discovery(&fixture);

    assert!(
        discovery.vms.is_empty(),
        "VM without a PID file must not be protected"
    );
    let DiscoveryWarning::NoProcess { vmid, reason } = &discovery.warnings[0] else {
        panic!("expected a NoProcess warning, got {:?}", discovery.warnings);
    };
    assert_eq!(*vmid, 104);
    assert!(reason.contains("PID file"), "unexpected reason: {reason}");
}
