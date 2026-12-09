//! Integration tests for pve-san-query tool
//!
//! These tests use the pvesh-mock tool to simulate pvesh responses.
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

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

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

static TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Helper to get the workspace root directory
fn workspace_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is the directory containing pve-san-query's Cargo.toml
    // which is /home/bzed/workspace/conova/vibe/pve-san-fenced/tools/pve-san-query
    // We need to go up two levels to get the workspace root
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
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

/// Get the path to the pve-san-query binary
fn pve_san_query_path() -> PathBuf {
    get_bin_path("pve-san-query")
}

static RUN_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Run pve-san-query with pvesh-mock in PATH against the captured test data.
fn run_pve_san_query(args: &[&str]) -> Vec<u8> {
    run_pve_san_query_in(args, &test_data_dir(), None, Some("storage-capture"))
}

/// Run pve-san-query with pvesh-mock in PATH, pointing the tool at a custom
/// test-data directory and, optionally, a custom sysfs root (so the device
/// topology of a generated fixture is used instead of the real `/sys`).
///
/// If `storage_fixture` names a storage configuration fixture (the file name
/// without extension under `libpve-san/tests/fixtures`), both storage parsers
/// are pointed at it through their override environment variables
/// (`PVE_SAN_STORAGE_CFG`, `PVE_SAN_STORAGE_JSON`) instead of the data
/// directory's own storage configuration.
fn run_pve_san_query_in(
    args: &[&str],
    data_dir: &Path,
    sys_root: Option<&Path>,
    storage_fixture: Option<&str>,
) -> Vec<u8> {
    let _lock = TEST_MUTEX.lock().unwrap();
    let count = RUN_COUNTER.fetch_add(1, Ordering::SeqCst);
    let unique_temp = env::temp_dir().join(format!(
        "pve-san-query-test-run-{}-{}",
        std::process::id(),
        count
    ));
    fs::create_dir_all(&unique_temp).unwrap();
    let script_path = unique_temp.join("pvesh");

    // Create a wrapper script that calls pvesh-mock
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script_content = format!("#!/bin/sh\nexec {} \"$@\"", pvesh_mock_path().display());
        fs::write(&script_path, script_content).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        // Set PATH to include temp dir with our mock pvesh
        let path = env::var_os("PATH").unwrap();
        let new_path = format!("{}:{}", unique_temp.display(), path.to_string_lossy());
        let mut guard_keys = vec!["PATH", "PVE_SAN_TEST_DATA_DIR"];
        if sys_root.is_some() {
            guard_keys.push("PVE_SAN_SYS_PATH");
        }
        if storage_fixture.is_some() {
            guard_keys.extend_from_slice(&["PVE_SAN_STORAGE_CFG", "PVE_SAN_STORAGE_JSON"]);
        }
        let _guard = EnvGuard::new(&guard_keys);
        env::set_var("PATH", new_path);

        // Set environment variable for pvesh-mock
        env::set_var("PVE_SAN_TEST_DATA_DIR", data_dir);
        if let Some(sys_root) = sys_root {
            env::set_var("PVE_SAN_SYS_PATH", sys_root);
        }
        if let Some(fixture) = storage_fixture {
            let fixtures = workspace_root()
                .join("libpve-san")
                .join("tests")
                .join("fixtures");
            env::set_var(
                "PVE_SAN_STORAGE_CFG",
                fixtures.join(format!("{fixture}.cfg")),
            );
            env::set_var(
                "PVE_SAN_STORAGE_JSON",
                fixtures.join(format!("{fixture}.json")),
            );
        }

        // Run pve-san-query
        let output = Command::new(pve_san_query_path())
            .args(args)
            .current_dir(workspace_root())
            .output()
            .expect("Failed to run pve-san-query");

        // Clean up
        fs::remove_dir_all(&unique_temp).ok();

        output.stdout
    }

    #[cfg(not(unix))]
    {
        let _ = (data_dir, sys_root);
        // On non-Unix systems, we can't use a script wrapper
        // Return empty for now
        vec![]
    }
}

/// Writes a minimal sysfs `block` tree: one directory per device under
/// `sys_root/block/<kernel_name>/` with a `dm/name` file holding the mapped
/// name, an optional `dm/uuid` file and optional `slaves` entries (as plain
/// files, which is all the device-mapper resolution needs).
fn write_dm_sysfs(sys_root: &Path, devices: &[(&str, &str, Option<&str>, &[&str])]) {
    for (kernel_name, mapped_name, uuid, slaves) in devices {
        let dm_dir = sys_root.join("block").join(kernel_name);
        fs::create_dir_all(dm_dir.join("dm")).unwrap();
        fs::write(dm_dir.join("dm").join("name"), format!("{mapped_name}\n")).unwrap();
        if let Some(uuid) = uuid {
            fs::write(dm_dir.join("dm").join("uuid"), format!("{uuid}\n")).unwrap();
        }
        if !slaves.is_empty() {
            fs::create_dir_all(dm_dir.join("slaves")).unwrap();
            for slave in *slaves {
                fs::write(dm_dir.join("slaves").join(slave), "").unwrap();
            }
        }
    }
}

#[test]
fn test_pve_san_query_outputs_valid_json() {
    let output = run_pve_san_query(&["--node", "pve001"]);

    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let _data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    // If we got here, the JSON is valid
}

#[test]
fn test_pve_san_query_has_expected_structure() {
    let output = run_pve_san_query(&["--node", "pve001"]);

    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    // Check that we have the expected structure
    assert!(data.get("node").is_some(), "Should have 'node' field");
    assert!(data.get("vms").is_some(), "Should have 'vms' field");

    // Check node value
    assert_eq!(data["node"], "pve001");

    // Check that vms is an array
    assert!(data["vms"].is_array(), "vms should be an array");
}

static FILE_COUNTER: AtomicUsize = AtomicUsize::new(0);

#[test]
fn test_pve_san_query_with_output_file() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let count = FILE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let unique_temp = env::temp_dir().join(format!(
        "pve-san-query-file-test-{}-{}",
        std::process::id(),
        count
    ));
    fs::create_dir_all(&unique_temp).unwrap();
    let output_file = unique_temp.join("pve_san_query_test_output.json");
    let output_file_clone = output_file.clone();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let script_path = unique_temp.join("pvesh");
        let script_content = format!("#!/bin/sh\nexec {} \"$@\"", pvesh_mock_path().display());
        fs::write(&script_path, script_content).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        // Set PATH to include temp dir with our mock pvesh
        let path = env::var_os("PATH").unwrap();
        let new_path = format!("{}:{}", unique_temp.display(), path.to_string_lossy());
        let _guard = EnvGuard::new(&[
            "PATH",
            "PVE_SAN_TEST_DATA_DIR",
            "PVE_SAN_STORAGE_CFG",
            "PVE_SAN_STORAGE_JSON",
        ]);
        env::set_var("PATH", new_path);

        // Set environment variable for pvesh-mock
        env::set_var("PVE_SAN_TEST_DATA_DIR", test_data_dir());
        // The storage configuration of the captured test data is served from
        // the fixture, so the query does not depend on a file in test-data/.
        let fixtures = workspace_root()
            .join("libpve-san")
            .join("tests")
            .join("fixtures");
        env::set_var("PVE_SAN_STORAGE_CFG", fixtures.join("storage-capture.cfg"));
        env::set_var(
            "PVE_SAN_STORAGE_JSON",
            fixtures.join("storage-capture.json"),
        );

        // Run pve-san-query with output file
        let output = Command::new(pve_san_query_path())
            .args([
                "--node",
                "pve001",
                "--output",
                output_file.to_str().unwrap(),
            ])
            .current_dir(workspace_root())
            .output()
            .expect("Failed to run pve-san-query");

        // Check that the command succeeded
        assert!(output.status.success(), "pve-san-query should succeed");

        // Check that the output file was created
        assert!(output_file_clone.exists(), "Output file should exist");

        // Read and verify the output file
        let data =
            fs::read_to_string(&output_file_clone).expect("Should be able to read output file");
        let _json: serde_json::Value =
            serde_json::from_str(&data).expect("Output file should contain valid JSON");

        // Clean up the output file
        fs::remove_file(&output_file_clone).ok();

        // Clean up the unique directory
        fs::remove_dir_all(&unique_temp).ok();
    }

    #[cfg(not(unix))]
    {
        // Skip on non-Unix
        return;
    }
}

#[test]
fn test_pve_san_query_pretty_output() {
    let output = run_pve_san_query(&["--node", "pve001", "--pretty"]);

    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");

    // The output should be pretty-printed (contain newlines and indentation)
    assert!(
        json_output.contains('\n'),
        "Pretty output should contain newlines"
    );
    assert!(
        json_output.contains("  "),
        "Pretty output should contain indentation"
    );

    // Should still be valid JSON
    let _data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Pretty output should still be valid JSON");
}

#[test]
fn test_pve_san_query_mode_pvesh() {
    let output = run_pve_san_query(&["--node", "pve001", "--mode", "pvesh"]);
    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    let vms = data["vms"].as_array().expect("vms should be an array");
    let mut vmids: Vec<u64> = vms.iter().map(|vm| vm["vmid"].as_u64().unwrap()).collect();
    vmids.sort_unstable();

    let mut expected = vec![
        132, 145, 141, 105, 144, 147, 131, 122, 114, 126, 116, 104, 133, 140, 117,
    ];
    expected.sort_unstable();

    assert_eq!(vmids, expected);
}

#[test]
fn test_pve_san_query_mode_local_files() {
    let output = run_pve_san_query(&["--node", "pve001", "--mode", "local-files"]);
    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    let vms = data["vms"].as_array().expect("vms should be an array");
    let mut vmids: Vec<u64> = vms.iter().map(|vm| vm["vmid"].as_u64().unwrap()).collect();
    vmids.sort_unstable();

    let mut expected = vec![
        104, 105, 114, 116, 117, 122, 126, 130, 131, 132, 133, 140, 141, 144, 145, 147, 999,
    ];
    expected.sort_unstable();

    assert_eq!(vmids, expected);
}

#[test]
fn test_pve_san_query_no_node_local_files() {
    let output = run_pve_san_query(&["--mode", "local-files"]);
    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");

    let vms = data["vms"].as_array().expect("vms should be an array");
    assert!(!vms.is_empty());
}

#[test]
fn test_pve_san_query_no_node_pvesh_fails() {
    let _lock = TEST_MUTEX.lock().unwrap();
    let count = RUN_COUNTER.fetch_add(1, Ordering::SeqCst);
    let unique_temp = env::temp_dir().join(format!(
        "pve-san-query-test-run-{}-{}",
        std::process::id(),
        count
    ));
    fs::create_dir_all(&unique_temp).unwrap();
    let script_path = unique_temp.join("pvesh");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let script_content = format!("#!/bin/sh\nexec {} \"$@\"", pvesh_mock_path().display());
        fs::write(&script_path, script_content).unwrap();
        let mut perms = fs::metadata(&script_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).unwrap();

        let path = env::var_os("PATH").unwrap();
        let new_path = format!("{}:{}", unique_temp.display(), path.to_string_lossy());
        let _guard = EnvGuard::new(&["PATH", "PVE_SAN_TEST_DATA_DIR"]);
        env::set_var("PATH", new_path);
        env::set_var("PVE_SAN_TEST_DATA_DIR", test_data_dir());

        let output = Command::new(pve_san_query_path())
            .args(["--mode", "pvesh"])
            .current_dir(workspace_root())
            .output()
            .expect("Failed to run pve-san-query");

        fs::remove_dir_all(&unique_temp).ok();

        assert!(
            !output.status.success(),
            "pve-san-query should fail when node is omitted in pvesh mode"
        );
    }
}

#[test]
fn query_reports_unprotected_reason() {
    // A VM whose disk lives on an LVM-thin pool that reaches a multipath map
    // is reported, but never protected: the output must carry the reason.
    // No test-level lock: `run_pve_san_query_in` takes `TEST_MUTEX` itself and
    // the fixture below uses a uniquely named directory, so nothing here
    // needs serializing against the other tests.
    let root = env::temp_dir().join(format!(
        "pve-san-query-thin-{}-{}",
        std::process::id(),
        RUN_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(root.join("pvesh/get_nodes/config")).unwrap();
    fs::create_dir_all(root.join("sys/block")).unwrap();

    // Storage configuration: `local` is a dir, `local-lvm` an LVM-thin pool
    // on the VG `pve`.
    fs::write(
        root.join("pvesh/storage.json"),
        r#"[{"storage": "local", "type": "dir"},
            {"storage": "local-lvm", "type": "lvmthin", "vgname": "pve", "thinpool": "data"}]"#,
    )
    .unwrap();
    // One running VM whose only disk lives on the thin pool.
    fs::write(
        root.join("pvesh/get_nodes/pve001_qemu.json"),
        r#"[{"name": "test-vm", "status": "running", "vmid": 101}]"#,
    )
    .unwrap();
    fs::write(
        root.join("pvesh/get_nodes/config/101.json"),
        r#"{"name": "test-vm", "scsi0": "local-lvm:vm-101-disk-0,size=10G"}"#,
    )
    .unwrap();
    // sysfs: dm-1 is the thin volume, stacked on the multipath map dm-0.
    write_dm_sysfs(
        &root.join("sys"),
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

    let output = run_pve_san_query_in(
        &["--node", "pve001", "--mode", "pvesh"],
        &root.join("pvesh"),
        Some(&root.join("sys")),
        None,
    );
    fs::remove_dir_all(&root).ok();

    let json_output = String::from_utf8(output).expect("Output should be valid UTF-8");
    let data: serde_json::Value =
        serde_json::from_str(&json_output).expect("Output should be valid JSON");
    let vms = data["vms"].as_array().expect("vms should be an array");
    assert_eq!(vms.len(), 1, "exactly one running VM expected");
    assert_eq!(vms[0]["vmid"], 101);
    assert_eq!(vms[0]["protected"], false, "thin VM must not be protected");
    assert_eq!(
        vms[0]["reason"], "lvm-thin on multipath",
        "unexpected reason: {}",
        vms[0]["reason"]
    );
}

struct EnvGuard {
    saved_vars: Vec<(String, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn new(keys: &[&str]) -> Self {
        let mut saved_vars = Vec::new();
        for key in keys {
            let val = std::env::var_os(key);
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
