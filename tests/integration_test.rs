//! Workspace-level integration tests for pve-san-fenced daemon
//!
//! These tests run the pve-san-fenced daemon binary against the mpath-mockd
//! and pvesh-mock tools.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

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

/// The storage configuration fixture that stands in for the storage
/// configuration of the captured test data. Tests that run the daemon
/// against the captured data point pvesh-mock at it with the
/// `PVE_SAN_STORAGE_JSON` override instead of keeping a copy in test-data/.
fn fixture_storage_json() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("libpve-san")
        .join("tests")
        .join("fixtures")
        .join("storage-capture.json")
}

struct TestContext {
    mock_daemon: Option<PipedChild>,
    target_daemon: Option<PipedChild>,
    temp_dir: PathBuf,
    socket_path: String,
}

impl TestContext {
    fn new(test_name: &str, node_name: &str) -> Self {
        // Create a unique temporary directory for this test case
        let temp_dir = env::temp_dir().join(format!(
            "pve-san-fenced-test-{}-{}",
            test_name,
            std::process::id()
        ));
        fs::create_dir_all(&temp_dir).unwrap();

        // Create the mock nodes directory required for validation
        let nodes_dir = temp_dir.join("nodes");
        fs::create_dir_all(nodes_dir.join(node_name)).unwrap();

        // Use a unique Unix domain socket path in the abstract namespace
        let socket_path = format!(
            "@/tmp/test-pve-san-fenced-{}-{}",
            test_name,
            std::process::id()
        );

        Self {
            mock_daemon: None,
            target_daemon: None,
            temp_dir,
            socket_path,
        }
    }
}

impl Drop for TestContext {
    fn drop(&mut self) {
        if let Some(mut child) = self.target_daemon.take() {
            child.kill().ok();
            child.wait().ok();
        }
        if let Some(mut child) = self.mock_daemon.take() {
            child.kill().ok();
            child.wait().ok();
        }
        fs::remove_dir_all(&self.temp_dir).ok();
    }
}

/// A tracked child process whose stdout/stderr are read by background
/// threads.
///
/// The daemon and mocks under test log at debug level and a pipe on this
/// system holds only a few kilobytes. Without draining, the child blocks in
/// write(2) once the pipe fills up and the whole test freezes. Every tracked
/// child therefore gets both streams read continuously, and the harness
/// inspects the captured logs when it waits for the child to finish.
struct PipedChild {
    child: Child,
    stdout: Arc<Mutex<Vec<u8>>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    drains: Vec<JoinHandle<()>>,
}

impl PipedChild {
    /// Take over the child's piped output into drain threads and hand back
    /// the wrapper used to control and inspect the process.
    fn from_child(mut child: Child) -> Self {
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let mut drains = Vec::new();
        if let Some(stream) = child.stdout.take() {
            drains.push(drain_output(stream, stdout.clone(), "stdout-drain"));
        }
        if let Some(stream) = child.stderr.take() {
            drains.push(drain_output(stream, stderr.clone(), "stderr-drain"));
        }
        Self {
            child,
            stdout,
            stderr,
            drains,
        }
    }

    /// Wait for the process to exit and return its captured output.
    fn wait_with_output(&mut self) -> io::Result<std::process::Output> {
        let status = self.child.wait()?;
        self.join_drains();
        Ok(std::process::Output {
            status,
            stdout: self.stdout.lock().expect("drain buffer").clone(),
            stderr: self.stderr.lock().expect("drain buffer").clone(),
        })
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn kill(&mut self) -> io::Result<()> {
        self.child.kill()
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait()?;
        self.join_drains();
        Ok(status)
    }

    /// Ensure the drain threads have finished so all captured logs are in
    /// the buffers; called after the child is known to have exited.
    fn join_drains(&mut self) {
        for drain in std::mem::take(&mut self.drains) {
            let _ = drain.join();
        }
    }
}

impl Drop for PipedChild {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
        self.join_drains();
    }
}

/// Read one child stream into `buffer` until EOF; ends when the child closes
/// the stream. Read errors only abort the capture, they never block.
fn drain_output(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
    name: &str,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let mut sink = Vec::new();
            let _ = io::copy(&mut reader, &mut sink);
            *buffer.lock().expect("drain buffer") = sink;
        })
        .expect("failed to spawn output drain thread")
}

/// Helper to start the mock daemon
fn start_mockd(ctx: &mut TestContext, file_map: &str) {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");
    start_mockd_from_dir(ctx, &test_data_dir, file_map);
}

/// Helper to start the mock daemon with an explicit fixture directory
fn start_mockd_from_dir(ctx: &mut TestContext, test_data_dir: &Path, file_map: &str) {
    let mockd_bin = get_bin_path("mpath-mockd");

    // Write a mock config file to temp_dir that passes validation with no warnings
    let mock_config_path = ctx.temp_dir.join("mock_show_config.txt");
    let mock_config_content = r#"
defaults {
    polling_interval 5
    no_path_retry 12
    fast_io_fail_tmo 5
    dev_loss_tmo "infinity"
}
"#;
    fs::write(&mock_config_path, mock_config_content).unwrap();

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg(file_map)
        .arg("--file-map")
        .arg(format!(
            "show config local={}",
            mock_config_path.to_str().unwrap()
        ))
        .arg("--verbose") // Enable verbose logging in the mock daemon
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));

    // Give the mock daemon a brief moment to bind to the socket
    std::thread::sleep(Duration::from_millis(200));
}

/// Creates a fixture directory containing copies of the checked-in multipathd
/// fixtures plus `<name>_with_mpathb.json` variants with a healthy mpathb map
/// appended.
///
/// The checked-in all-healthy fixtures only contain mpatha, while the pvesh
/// test data has VMs using mpathb. Maps missing from the multipathd response
/// count as vanished (and thus failing), so scenarios that expect stable
/// health need responses that cover all maps in use.
fn prepare_multipathd_fixtures(ctx: &TestContext, augment: &[&str]) -> PathBuf {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let src_dir = workspace.join("test-data/multipathd/show_maps_json");
    let dst_dir = ctx.temp_dir.join("multipathd-fixtures");
    fs::create_dir_all(&dst_dir).unwrap();

    for entry in fs::read_dir(&src_dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_file() {
            fs::copy(&path, dst_dir.join(entry.file_name())).unwrap();
        }
    }

    for name in augment {
        let content = fs::read_to_string(src_dir.join(name)).unwrap();
        let mut data: serde_json::Value = serde_json::from_str(&content).unwrap();
        data["maps"]
            .as_array_mut()
            .expect("maps array")
            .push(serde_json::json!({
                "name": "mpathb",
                "uuid": "368caaaaaaaaae2069fb9e3e1000001c5",
                "sysfs": "dm-7",
                "dm_st": "active",
                "vend": "HUAWEI",
                "prod": "XSG1",
                "path_groups": [{
                    "dm_st": "active",
                    "paths": [
                        {"dev": "sdy", "dm_st": "active"},
                        {"dev": "sdz", "dm_st": "active"}
                    ]
                }]
            }));
        let stem = name.strip_suffix(".json").unwrap_or(name);
        let out = dst_dir.join(format!("{stem}_with_mpathb.json"));
        fs::write(&out, serde_json::to_string(&data).unwrap()).unwrap();
    }

    dst_dir
}
fn assert_status_file(status_file_path: &std::path::Path, expected_prefix: &str) {
    let _workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");

    let expected_code = match expected_prefix {
        "OK" => 0,
        "WARNING" => 1,
        "CRITICAL" => 2,
        _ => 3,
    };

    let start = std::time::Instant::now();
    let mut last_code = None;
    let mut last_stdout = String::new();

    while start.elapsed() < Duration::from_secs(3) {
        let output = Command::new(&fencer_bin)
            .arg("--status")
            .arg("--status-file")
            .arg(status_file_path)
            .output()
            .expect("Failed to run fencer in status-query mode");

        let code = output.status.code();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();

        last_code = code;
        last_stdout = stdout.clone();

        if code == Some(expected_code) && stdout.starts_with(expected_prefix) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    panic!(
        "Expected status-query to return exit code {:?}, starts_with '{}', but got code {:?}, stdout: '{}'",
        expected_code, expected_prefix, last_code, last_stdout
    );
}

/// Helper to start the pve-san-fenced daemon with custom PVE data sources.
///
/// Discovery resolves the VM disks through the storage configuration (the
/// `storage_json` file served by pvesh-mock for `get /storage`) and the
/// device-mapper topology of `sys_root`, so tests that need a specific
/// storage or disk layout pass generated data instead of the captured
/// defaults.
fn start_fencer_with_dirs(
    ctx: &mut TestContext,
    node_name: &str,
    extra_args: &[&str],
    pvesh_dir: &Path,
    sys_root: &Path,
    storage_json: &Path,
) {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");

    let nodes_dir = ctx.temp_dir.join("nodes");

    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg(node_name)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10");

    let has_max_failures = extra_args
        .iter()
        .any(|arg| arg.starts_with("--max-failures"));
    if !has_max_failures {
        cmd.arg("--max-failures").arg("3");
    }

    // Always ensure we have a status file inside temp_dir if not overridden
    let has_status_file = extra_args
        .iter()
        .any(|arg| arg.starts_with("--status-file"));
    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    if !has_status_file {
        cmd.arg("--status-file").arg(&status_path);
    }

    for arg in extra_args {
        cmd.arg(arg);
    }

    cmd.env("PVE_SAN_TEST_DATA_DIR", pvesh_dir)
        .env("PVE_SAN_STORAGE_JSON", storage_json)
        .env("PVE_SAN_SYS_PATH", sys_root)
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug") // Set log level to debug for the fencer under test!
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));
}

/// Helper to start the pve-san-fenced daemon with the captured test data
fn start_fencer(ctx: &mut TestContext, node_name: &str, extra_args: &[&str]) {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    start_fencer_with_dirs(
        ctx,
        node_name,
        extra_args,
        &workspace.join("test-data/pvesh"),
        &workspace.join("test-data/sys"),
        &fixture_storage_json(),
    );
}

/// Writes the PVE data and sysfs tree of a single running test VM whose disk
/// is a spanned LUN: its LVM volume is stacked on two multipath maps, so a
/// failure of either map fails the whole spanned LUN and triggers the
/// `has_failed_spanned` fencing path. Returns the PVE data directory and the
/// generated sysfs root.
fn write_spanned_lun_data(temp_dir: &Path, node_name: &str) -> (PathBuf, PathBuf) {
    let pvesh_dir = temp_dir.join("custom_pvesh");
    fs::create_dir_all(pvesh_dir.join("get_nodes/config")).unwrap();

    // Storage configuration of the test VM: `storage-pool-01` is an LVM
    // storage whose volume group carries the same name.
    fs::write(
        pvesh_dir.join("storage.json"),
        r#"[{"storage": "storage-pool-01", "type": "lvm", "vgname": "storage-pool-01"}]"#,
    )
    .unwrap();

    // The test node runs exactly one VM whose only disk is the spanned LUN.
    fs::write(
        pvesh_dir
            .join("get_nodes")
            .join(format!("{node_name}_qemu.json")),
        r#"[{"name":"test-vm","pid":1234,"status":"running","vmid":100}]"#,
    )
    .unwrap();
    fs::write(
        pvesh_dir.join("get_nodes/config/100.json"),
        r#"{"scsi0":"storage-pool-01:vm-100-disk-0.qcow2,size=10G"}"#,
    )
    .unwrap();

    // Generated sysfs: dm-0 and dm-1 are multipath maps, dm-2 is the LVM
    // volume of the test VM stacked on both of them.
    let sys_root = temp_dir.join("sys");
    for (device, name, slaves) in [
        ("dm-0", "mpatha", Vec::<&str>::new()),
        ("dm-1", "mpathb", Vec::<&str>::new()),
        (
            "dm-2",
            "storage--pool--01-vm--100--disk--0.qcow2",
            vec!["dm-0", "dm-1"],
        ),
    ] {
        let dm_dir = sys_root.join("block").join(device);
        fs::create_dir_all(dm_dir.join("dm")).unwrap();
        fs::write(dm_dir.join("dm").join("name"), format!("{name}\n")).unwrap();
        for slave in slaves {
            fs::create_dir_all(dm_dir.join("slaves")).unwrap();
            fs::write(dm_dir.join("slaves").join(slave), "").unwrap();
        }
    }

    (pvesh_dir, sys_root)
}

#[test]
fn test_integration_stable_healthy_paths() {
    let mut ctx = TestContext::new("stable_healthy", "pve001");

    // Start mock daemon with maps always reporting healthy paths, including
    // mpathb which is in use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["all_active_running.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=all_active_running_with_mpathb.json",
    );

    // Start fencer daemon
    start_fencer(&mut ctx, "pve001", &[]);

    // Run for 4 seconds to allow multiple check intervals
    std::thread::sleep(Duration::from_secs(4));

    // Verify it is still running
    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");
    if fencer.try_wait().unwrap().is_some() {
        let output = fencer.wait_with_output().unwrap();
        panic!(
            "Fencer exited prematurely! Logs:\nSTDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Terminate fencer and read output
    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let full_logs = format!(
        "STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("=== LOGS ===\n{full_logs}\n=============");

    // Assert that no fencing trigger was attempted
    assert!(full_logs.contains("Starting PVE SAN fencing daemon on node: pve001"));
    assert!(!full_logs.contains("Consecutive storage failure"));
    assert!(!full_logs.contains("SAN FENCER: Total persistent storage loss detected"));

    // Verify status file is OK
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "OK");
}

#[test]
fn test_integration_sustained_failure_fencing() {
    let mut ctx = TestContext::new("sustained_failure", "pve001");

    // Start mock daemon with maps always reporting failing paths
    start_mockd(&mut ctx, "show maps json=failed_all_timeout.json");

    // Start fencer daemon
    start_fencer(&mut ctx, "pve001", &[]);

    // The daemon should fence after 3 failures (max-failures 3, poll-interval 1s)
    let start = std::time::Instant::now();
    let mut exit_status = None;
    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");

    while start.elapsed() < Duration::from_secs(10) {
        if let Some(status) = fencer.try_wait().unwrap() {
            exit_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    if exit_status.is_none() {
        fencer.kill().ok();
        let output = fencer.wait_with_output().unwrap();
        let mock_out = if let Some(mut mock) = ctx.mock_daemon.take() {
            mock.kill().ok();
            let out = mock.wait_with_output().unwrap();
            format!(
                "STDOUT:\n{}\nSTDERR:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        } else {
            "No mock daemon".to_string();
            "".to_string()
        };
        panic!(
            "Fencer failed to exit within 10 seconds under sustained failure!\nFencer Logs:\nSTDOUT:\n{}\nSTDERR:\n{}\nMock Daemon Logs:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
            mock_out
        );
    }

    let status = exit_status.unwrap();
    assert!(
        status.success(),
        "Fencer daemon exited with failure code instead of clean dry-run exit: {:?}",
        status
    );

    let output = fencer.wait_with_output().unwrap();
    let full_logs = format!(
        "STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("=== LOGS ===\n{full_logs}\n=============");

    // Verify correct progression of failures and final dry-run exit
    assert!(full_logs.contains("Consecutive storage failure: 1/3"));
    assert!(full_logs.contains("Consecutive storage failure: 2/3"));
    assert!(full_logs.contains("Consecutive storage failure: 3/3"));
    assert!(full_logs.contains("SAN FENCER: Total persistent storage loss detected"));
    assert!(full_logs.contains("SAN FENCER: DRY RUN: Fencing triggered. Exiting daemon."));

    // Verify status file is CRITICAL
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "CRITICAL");
}

#[test]
fn test_integration_transient_failure_recovery() {
    let mut ctx = TestContext::new("transient_failure", "pve001");

    // Cycle through maps mapping healthy -> failed -> healthy -> failed...
    // Each failing poll kills the whole monitored set through the spanned LUN
    // (the failing map makes the `+` group fail), so every failing observation
    // increments the counter by one and the alternating healthy observation
    // resets it before the threshold is reached.
    let fixtures = prepare_multipathd_fixtures(
        &ctx,
        &["all_active_running.json", "failed_all_timeout.json"],
    );
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=all_active_running_with_mpathb.json,failed_all_timeout_with_mpathb.json,all_active_running_with_mpathb.json",
    );

    // The only running test VM has its disk as a spanned LUN (an LVM volume
    // stacked on both multipath maps).
    let (pvesh_dir, sys_root) = write_spanned_lun_data(&ctx.temp_dir, "pve001");

    // Start fencer daemon
    start_fencer_with_dirs(
        &mut ctx,
        "pve001",
        &[],
        &pvesh_dir,
        &sys_root,
        &pvesh_dir.join("storage.json"),
    );

    // Sleep for 6 seconds to witness multiple cycles
    std::thread::sleep(Duration::from_secs(6));

    // Verify it is still running
    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");
    if fencer.try_wait().unwrap().is_some() {
        let output = fencer.wait_with_output().unwrap();
        panic!(
            "Fencer exited under transient failures! Logs:\nSTDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Terminate fencer and read output
    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let full_logs = format!(
        "STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("=== LOGS ===\n{full_logs}\n=============");

    // Assert failures were tracked but reset upon recovery
    assert!(full_logs.contains("Consecutive storage failure: 1/3"));
    assert!(full_logs.contains("Storage connectivity restored. Resetting failure counter."));
    assert!(!full_logs.contains("Consecutive storage failure: 2/3"));
    assert!(!full_logs.contains("Consecutive storage failure: 3/3"));
    assert!(!full_logs.contains("SAN FENCER: Total persistent storage loss detected"));

    // Verify status file is OK
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "OK");
}

#[test]
fn test_integration_ghost_paths_fencing() {
    let mut ctx = TestContext::new("ghost_paths_fencing", "pve001");

    // Start mock daemon with maps always reporting ghost paths
    start_mockd(&mut ctx, "show maps json=failed_ghost_only.json");

    // Start fencer daemon
    start_fencer(&mut ctx, "pve001", &[]);

    // The daemon should fence after 3 failures (max-failures 3, poll-interval 1s)
    let start = std::time::Instant::now();
    let mut exit_status = None;
    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");

    while start.elapsed() < Duration::from_secs(10) {
        if let Some(status) = fencer.try_wait().unwrap() {
            exit_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    if exit_status.is_none() {
        fencer.kill().ok();
        let output = fencer.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "Fencer failed to exit within 10 seconds under sustained ghost path failure!\nFencer Logs:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        );
    }

    let status = exit_status.unwrap();
    assert!(
        status.success(),
        "Fencer daemon exited with failure code instead of clean dry-run exit: {status:?}"
    );

    let output = fencer.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    assert!(full_logs.contains("Consecutive storage failure: 1/3"));
    assert!(full_logs.contains("Consecutive storage failure: 2/3"));
    assert!(full_logs.contains("Consecutive storage failure: 3/3"));
    assert!(full_logs.contains("SAN FENCER: Total persistent storage loss detected"));
    assert!(full_logs.contains("SAN FENCER: DRY RUN: Fencing triggered. Exiting daemon."));

    // Verify status file is CRITICAL
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "CRITICAL");
}

#[test]
fn test_integration_some_undef_some_active_stable() {
    let mut ctx = TestContext::new("some_undef_some_active", "pve001");

    // Start mock daemon with some undef paths (which are treated as alive),
    // including mpathb which is in use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["some_undef_some_active.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=some_undef_some_active_with_mpathb.json",
    );

    // Start fencer daemon
    start_fencer(&mut ctx, "pve001", &[]);

    // Run for 4 seconds to verify fencer remains stable and does not fence
    std::thread::sleep(Duration::from_secs(4));

    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");
    if fencer.try_wait().unwrap().is_some() {
        let output = fencer.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "Fencer exited prematurely under stable undef/active mix! Logs:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        );
    }

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");
    assert!(!full_logs.contains("Consecutive storage failure"));
    assert!(!full_logs.contains("SAN FENCER: Total persistent storage loss detected"));

    // Verify status file is OK
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "OK");
}

#[test]
fn test_integration_disabled_pg_active_path_stable() {
    let mut ctx = TestContext::new("disabled_pg_active_path", "pve001");

    // Start mock daemon with a disabled pg but containing active paths,
    // including mpathb which is in use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["disabled_pg_active_path.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=disabled_pg_active_path_with_mpathb.json",
    );

    // Start fencer daemon
    start_fencer(&mut ctx, "pve001", &[]);

    // Run for 4 seconds to verify fencer remains stable and does not fence
    std::thread::sleep(Duration::from_secs(4));

    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");
    if fencer.try_wait().unwrap().is_some() {
        let output = fencer.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "Fencer exited prematurely under disabled pg with active paths! Logs:\nSTDOUT:\n{stdout}\nSTDERR:\n{stderr}"
        );
    }

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");
    assert!(!full_logs.contains("Consecutive storage failure"));
    assert!(!full_logs.contains("SAN FENCER: Total persistent storage loss detected"));

    // Verify status file is OK
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "OK");
}

#[test]
fn test_integration_invalid_sysrq_chars() {
    let mut ctx = TestContext::new("invalid_sysrq_chars", "pve001");

    // Start mock daemon to avoid query connection failure logging
    start_mockd(&mut ctx, "show maps json=all_active_running.json");

    // Start fencer daemon with an invalid sysrq-char 'x'
    start_fencer(&mut ctx, "pve001", &["--sysrq-char", "s,b,x"]);

    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");

    let start = std::time::Instant::now();
    let mut exit_status = None;
    while start.elapsed() < Duration::from_secs(5) {
        if let Some(status) = fencer.try_wait().unwrap() {
            exit_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }

    let status = exit_status.expect("Fencer did not exit after invalid configuration");
    assert_eq!(
        status.code(),
        Some(1),
        "Expected exit status 1 for invalid configuration, got: {status:?}"
    );

    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    assert!(
        full_logs.contains(
            "Configuration error: Invalid SysRq character 'x' specified in configuration"
        ),
        "Logs did not contain expected error: {full_logs}"
    );

    // Verify status file is CRITICAL due to startup configuration failure
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "CRITICAL");
}

#[test]
fn test_integration_debug_log_mode() {
    let mut ctx = TestContext::new("debug_log_mode", "pve001");

    // Start mock daemon with maps always reporting healthy paths, including
    // mpathb which is in use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["all_active_running.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=all_active_running_with_mpathb.json",
    );

    // Start fencer daemon with debug log mode enabled using env variable PVE_SAN_DEBUG=true
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let test_data_dir = workspace.join("test-data/pvesh");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("1")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_path)
        .env("PVE_SAN_TEST_DATA_DIR", test_data_dir)
        .env("PVE_SAN_STORAGE_JSON", fixture_storage_json())
        .env("PVE_SAN_SYS_PATH", workspace.join("test-data/sys"))
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("PVE_SAN_DEBUG", "true")
        .env("RUST_LOG", "info")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd
        .spawn()
        .expect("Failed to start pve-san-fenced with PVE_SAN_DEBUG");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    // Wait for the discovery run to happen and log
    std::thread::sleep(Duration::from_secs(2));

    // Stop and get output
    let mut fencer = ctx.target_daemon.take().unwrap();
    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    assert!(
        logs.contains("Discovered VM:") && logs.contains("state:"),
        "Logs did not contain the debug discovery output:\n{logs}"
    );

    // Verify status file is OK
    assert_status_file(&status_path, "OK");
}

#[test]
fn test_integration_hanging_multipathd() {
    let mut ctx = TestContext::new("hanging_multipathd", "pve001");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--hang")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("Failed to start mpath-mockd in hang mode");

    ctx.mock_daemon = Some(PipedChild::from_child(child));

    std::thread::sleep(Duration::from_millis(200));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let pvesh_test_data = workspace.join("test-data/pvesh");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_path)
        .env("PVE_SAN_TEST_DATA_DIR", pvesh_test_data)
        .env("PVE_SAN_STORAGE_JSON", fixture_storage_json())
        .env("PVE_SAN_SYS_PATH", workspace.join("test-data/sys"))
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    std::thread::sleep(Duration::from_secs(6));

    let mut fencer = ctx.target_daemon.take().unwrap();
    assert!(
        fencer.try_wait().unwrap().is_none(),
        "Fencer daemon exited prematurely during socket hang"
    );

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    assert!(
        full_logs.contains("Failed to query multipathd"),
        "Logs did not warn about failed multipathd query during hang:\n{full_logs}"
    );
    assert!(
        full_logs.contains("Timeout waiting for reply"),
        "Logs did not contain timeout details:\n{full_logs}"
    );
    assert!(
        !full_logs.contains("TEST MODE: Fencing decision reached"),
        "Fencing should NOT have been triggered during daemon query timeouts:\n{full_logs}"
    );

    // Verify status file is CRITICAL due to hanging multipathd query: a broken
    // multipathd disables fencing evaluation and must be visible to operators.
    assert_status_file(&status_path, "CRITICAL");
}

#[test]
fn test_integration_unresponsive_multipathd_connection_timeout() {
    let mut ctx = TestContext::new("unresponsive_multipathd", "pve001");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--unresponsive")
        .arg("--verbose")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("Failed to start mpath-mockd in unresponsive mode");

    ctx.mock_daemon = Some(PipedChild::from_child(child));

    std::thread::sleep(Duration::from_millis(200));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let pvesh_test_data = workspace.join("test-data/pvesh");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_path)
        .env("PVE_SAN_TEST_DATA_DIR", pvesh_test_data)
        .env("PVE_SAN_STORAGE_JSON", fixture_storage_json())
        .env("PVE_SAN_SYS_PATH", workspace.join("test-data/sys"))
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    // Wait for at least one poll cycle to occur (1 second poll interval)
    // The connection should timeout after DEFAULT_CONNECT_TIMEOUT_MS (2000ms)
    // Also need time for discovery to run first
    std::thread::sleep(Duration::from_secs(5));

    let mut fencer = ctx.target_daemon.take().unwrap();
    // The fencer should still be running because connection timeout is handled gracefully
    assert!(
        fencer.try_wait().unwrap().is_none(),
        "Fencer daemon exited prematurely during unresponsive multipathd test"
    );

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    // Verify that connection timeout errors are logged
    assert!(
        (full_logs.contains("Connection") && full_logs.contains("timed out"))
            || full_logs.contains("Failed to query multipathd"),
        "Logs did not contain connection timeout error:\n{full_logs}"
    );

    // Verify that fencing was NOT triggered (connection errors should not cause fencing)
    assert!(
        !full_logs.contains("SAN FENCER: Total persistent storage loss detected"),
        "Fencing should NOT have been triggered during connection timeouts:\n{full_logs}"
    );

    // Verify status file is CRITICAL due to unresponsive multipathd: a broken
    // multipathd disables fencing evaluation and must be visible to operators.
    assert_status_file(&status_path, "CRITICAL");
}

#[test]
fn test_integration_unreachable_multipathd() {
    let mut ctx = TestContext::new("unreachable_multipathd", "pve001");

    // Do NOT start mpath-mockd. The socket file will not exist, making it unreachable.

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let pvesh_test_data = workspace.join("test-data/pvesh");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path) // This path exists in ctx, but no daemon is listening
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_path)
        .env("PVE_SAN_TEST_DATA_DIR", pvesh_test_data)
        .env("PVE_SAN_STORAGE_JSON", fixture_storage_json())
        .env("PVE_SAN_SYS_PATH", workspace.join("test-data/sys"))
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    // Wait for at least one poll cycle
    std::thread::sleep(Duration::from_secs(3));

    let mut fencer = ctx.target_daemon.take().unwrap();
    // The fencer should still be running because unreachable errors are handled gracefully
    assert!(
        fencer.try_wait().unwrap().is_none(),
        "Fencer daemon exited prematurely during unreachable multipathd test"
    );

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    // Verify that unreachable errors are logged
    assert!(
        full_logs.contains("Failed to query multipathd"),
        "Logs did not contain unreachable socket error:\n{full_logs}"
    );

    assert!(
        full_logs.contains("No such file or directory") || full_logs.contains("Connection refused"),
        "Logs did not contain the specific OS error for unreachable socket:\n{full_logs}"
    );

    // Verify that fencing was NOT triggered (connection errors should not cause fencing)
    assert!(
        !full_logs.contains("SAN FENCER: Total persistent storage loss detected"),
        "Fencing should NOT have been triggered during unreachable errors:\n{full_logs}"
    );

    // Verify status file is CRITICAL due to unreachable multipathd: a broken
    // multipathd disables fencing evaluation and must be visible to operators.
    assert_status_file(&status_path, "CRITICAL");
}

#[test]
fn test_integration_partial_failure_fencing() {
    let mut ctx = TestContext::new("partial_failure_fencing", "pve001");

    // The only running test VM has its disk as a spanned LUN (an LVM volume
    // stacked on both multipath maps): while one map stays healthy the death
    // of the other map still fails the whole spanned LUN and must fence.
    let (pvesh_dir, sys_root) = write_spanned_lun_data(&ctx.temp_dir, "pve001");

    // Start mock daemon with maps where mpathb is failed but mpatha is active
    start_mockd(&mut ctx, "show maps json=mpatha_active_mpathb_failed.json");

    // Start fencer daemon
    start_fencer_with_dirs(
        &mut ctx,
        "pve001",
        &[],
        &pvesh_dir,
        &sys_root,
        &pvesh_dir.join("storage.json"),
    );

    // The daemon should fence after 3 failures (max-failures 3, poll-interval 1s)
    let start = std::time::Instant::now();
    let mut exit_status = None;
    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");

    while start.elapsed() < Duration::from_secs(10) {
        if let Some(status) = fencer.try_wait().unwrap() {
            exit_status = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    if exit_status.is_none() {
        fencer.kill().ok();
        let output = fencer.wait_with_output().unwrap();
        panic!(
            "Fencer failed to exit within 10 seconds under partial multipath failure!\nFencer Logs:\nSTDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let status = exit_status.unwrap();
    assert!(
        status.success(),
        "Fencer daemon exited with failure code instead of clean dry-run exit: {:?}",
        status
    );

    let output = fencer.wait_with_output().unwrap();
    let full_logs = format!(
        "STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("=== LOGS ===\n{full_logs}\n=============");

    // Verify correct progression of failures and final dry-run exit
    assert!(full_logs.contains("Consecutive storage failure: 1/3"));
    assert!(full_logs.contains("Consecutive storage failure: 2/3"));
    assert!(full_logs.contains("Consecutive storage failure: 3/3"));
    assert!(full_logs.contains("SAN FENCER: Total persistent storage loss detected"));
    assert!(full_logs.contains("SAN FENCER: DRY RUN: Fencing triggered. Exiting daemon."));

    // Verify status file is CRITICAL
    assert_status_file(&ctx.temp_dir.join("pve-san-fenced.status"), "CRITICAL");
}

// Test that discovery backoff works correctly when discovery encounters errors
#[test]
fn test_integration_discovery_backoff() {
    let mut ctx = TestContext::new("discovery_backoff", "pve001");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Start mpath-mockd normally (not needed for this test but for completeness)
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(&mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=all_active_running.json")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    // Create a fake qemu-server as a FILE (not a directory) to make LocalFiles mode fail
    // The path is constructed as PVE_SAN_TEST_DATA_DIR.parent() / "pve/local/qemu-server"
    let fake_qemu_dir = ctx.temp_dir.parent().unwrap().join("pve/local/qemu-server");
    fs::create_dir_all(fake_qemu_dir.parent().unwrap()).unwrap();
    fs::write(&fake_qemu_dir, "not a directory").unwrap();

    // Start fencer daemon with short discovery interval and backoff settings
    let fencer_bin = get_bin_path("pve-san-fenced");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let status_path = ctx.temp_dir.join("pve-san-fenced.status");
    let mut cmd = Command::new(&fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg("pvesh")
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("1")
        .arg("--max-failures")
        .arg("10")
        .arg("--discovery-max-retries")
        .arg("2")
        .arg("--discovery-backoff-base")
        .arg("1")
        .arg("--discovery-backoff-max")
        .arg("3")
        .arg("--status-file")
        .arg(&status_path)
        .env("PVE_SAN_TEST_DATA_DIR", ctx.temp_dir.clone()) // Point to temp dir with fake file
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    // Run for enough time to trigger multiple discovery failures and backoff
    std::thread::sleep(Duration::from_secs(10));

    let mut fencer = ctx.target_daemon.take().unwrap();
    // The fencer should still be running - discovery failures should not cause fencing
    assert!(
        fencer.try_wait().unwrap().is_none(),
        "Fencer daemon exited prematurely during discovery backoff test"
    );

    fencer.kill().ok();
    let output = fencer.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let full_logs = format!("STDOUT:\n{stdout}\nSTDERR:\n{stderr}");

    println!("=== DISCOVERY BACKOFF TEST LOGS ===\n{full_logs}\n===============================");

    // Verify that discovery errors are logged
    assert!(
        full_logs.contains("Error discovering active multipath devices"),
        "Logs did not contain discovery errors:\n{full_logs}"
    );

    // Verify that backoff warnings are logged
    assert!(
        full_logs.contains("backing off for") && full_logs.contains("consecutive failures"),
        "Logs did not contain backoff warnings:\n{full_logs}"
    );

    // Verify that fencing was NOT triggered (discovery errors should not cause fencing)
    assert!(
        !full_logs.contains("SAN FENCER: Total persistent storage loss detected"),
        "Fencing should NOT have been triggered during discovery failures:\n{full_logs}"
    );

    // Verify status file is WARNING due to discovery failure backoffs
    assert_status_file(&status_path, "WARNING");
}

#[test]
fn test_integration_status_reporting_transitions() {
    let mut ctx = TestContext::new("status_reporting", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    // Start mock daemon with healthy -> failed -> healthy maps, including
    // mpathb which is in use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["all_active_running.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=all_active_running_with_mpathb.json,failed_all_timeout.json,all_active_running_with_mpathb.json",
    );

    // Start fencer daemon with custom status-file argument
    start_fencer(
        &mut ctx,
        "pve001",
        &["--status-file", status_file_path.to_str().unwrap()],
    );

    // Helper to poll status file
    let wait_for_status = |predicate: fn(&str) -> bool, timeout: Duration| -> String {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Ok(content) = fs::read_to_string(&status_file_path) {
                if predicate(&content) {
                    return content;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        fs::read_to_string(&status_file_path).unwrap_or_default()
    };

    // 1. Wait for initial OK status
    let content = wait_for_status(|c| c.starts_with("OK -"), Duration::from_secs(3));
    assert!(
        content.starts_with("OK -"),
        "Expected OK status, got: {content}"
    );

    // 2. Wait for transition to WARNING (poll failures)
    let content = wait_for_status(|c| c.starts_with("WARNING -"), Duration::from_secs(3));
    assert!(
        content.starts_with("WARNING -"),
        "Expected WARNING status, got: {content}"
    );
    assert!(
        content.contains("Consecutive storage failure"),
        "Expected storage failure info in: {content}"
    );

    // 3. Wait for transition back to OK (upon recovery)
    let content = wait_for_status(|c| c.starts_with("OK -"), Duration::from_secs(5));
    assert!(
        content.starts_with("OK -"),
        "Expected recovered OK status, got: {content}"
    );
}

#[test]
fn test_integration_status_cli_check() {
    let ctx = TestContext::new("status_cli_check", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    // 1. Check with non-existent status file (should exit 3)
    let _workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");

    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("UNKNOWN - Failed to read status file"));

    // 2. Write OK status to file and check (should exit 0)
    fs::write(&status_file_path, "OK - Daemon is happy\n").unwrap();
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "OK - Daemon is happy"
    );

    // 3. Write WARNING status to file and check (should exit 1)
    fs::write(&status_file_path, "WARNING - Stale data\n").unwrap();
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "WARNING - Stale data"
    );

    // 4. Write CRITICAL status to file and check (should exit 2)
    fs::write(&status_file_path, "CRITICAL - Reboot failed\n").unwrap();
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "CRITICAL - Reboot failed"
    );

    // 5. Write badly formatted status to file and check (should exit 3)
    fs::write(&status_file_path, "INVALID STATUS FORMAT\n").unwrap();
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("UNKNOWN - Badly formatted status file"));

    // 6. Write empty status file (should exit 3)
    fs::write(&status_file_path, "").unwrap();
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("UNKNOWN - Status file is empty"));

    // 7. Outdated status file (should exit 3)
    fs::write(&status_file_path, "OK - Daemon is happy\n").unwrap();
    let touch_status = Command::new("touch")
        .arg("-d")
        .arg("1 hour ago")
        .arg(&status_file_path)
        .status()
        .expect("Failed to run touch command");
    assert!(touch_status.success());

    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer binary for status query");

    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("UNKNOWN - Status file is outdated"));
}

#[test]
fn test_integration_status_warning_updates() {
    let mut ctx = TestContext::new("status_warning_updates", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    // Write a custom mock config that triggers a dev_loss_tmo warning
    let warning_config_path = ctx.temp_dir.join("mock_warning_config.txt");
    let warning_config_content = r#"
defaults {
    polling_interval 5
    no_path_retry "queue"
    fast_io_fail_tmo 5
}
"#;
    fs::write(&warning_config_path, warning_config_content).unwrap();

    // Start mock daemon manually with the warning config mapped
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=all_active_running.json,failed_all_timeout.json")
        .arg("--file-map")
        .arg(format!(
            "show config local={}",
            warning_config_path.to_str().unwrap()
        ))
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    // Start fencer daemon
    start_fencer(
        &mut ctx,
        "pve001",
        &["--status-file", status_file_path.to_str().unwrap()],
    );

    // Helper to query status from CLI
    let query_status = || -> (Option<i32>, String) {
        let fencer_bin = get_bin_path("pve-san-fenced");
        let output = Command::new(&fencer_bin)
            .arg("--status")
            .arg("--status-file")
            .arg(&status_file_path)
            .output()
            .expect("Failed to run fencer in status-query mode");
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).trim().to_string(),
        )
    };

    // 1. Initial status check: must report the dev_loss_tmo warning
    let start = std::time::Instant::now();
    let mut initial_ok = false;
    while start.elapsed() < Duration::from_secs(3) {
        let (code, stdout) = query_status();
        if code == Some(1) && stdout.contains("dev_loss_tmo is not configured") {
            initial_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        initial_ok,
        "Initial warning status not written or incorrect"
    );

    let start2 = std::time::Instant::now();
    let mut second_ok = false;
    let mut last_stdout = String::new();
    while start2.elapsed() < Duration::from_secs(5) {
        let (code, stdout) = query_status();
        last_stdout = stdout.clone();
        if code == Some(1)
            && stdout.contains("Consecutive storage failure")
            && stdout.contains("dev_loss_tmo is not configured")
        {
            second_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        second_ok,
        "Expected consecutive failure and config warning, last stdout: {last_stdout}"
    );
}

#[test]
fn test_integration_status_warning_no_failures() {
    let mut ctx = TestContext::new("status_warning_no_failures", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    // Write a custom mock config that triggers a dev_loss_tmo warning
    let warning_config_path = ctx.temp_dir.join("mock_warning_config.txt");
    let warning_config_content = r#"
defaults {
    polling_interval 5
    no_path_retry "queue"
    fast_io_fail_tmo 5
}
"#;
    fs::write(&warning_config_path, warning_config_content).unwrap();

    // Start mock daemon with healthy maps only, including mpathb which is in
    // use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["all_active_running.json"]);
    let mockd_bin = get_bin_path("mpath-mockd");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(fixtures)
        .arg("--file-map")
        .arg("show maps json=all_active_running_with_mpathb.json")
        .arg("--file-map")
        .arg(format!(
            "show config local={}",
            warning_config_path.to_str().unwrap()
        ))
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    // Start fencer daemon
    start_fencer(
        &mut ctx,
        "pve001",
        &["--status-file", status_file_path.to_str().unwrap()],
    );

    // Wait for at least 3 times the poll interval (poll interval is 1s, so 3 seconds)
    std::thread::sleep(Duration::from_secs(3));

    // Query status from CLI
    assert_status_file(&status_file_path, "WARNING");

    // Also double check output to ensure dev_loss_tmo was logged
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer in status-query mode");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("dev_loss_tmo is not configured"));
    assert!(!stdout.contains("Consecutive storage failure"));
}

#[test]
fn test_integration_discovery_timestamp_no_stale() {
    let mut ctx = TestContext::new("discovery_timestamp_no_stale", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    // Start mock daemon with healthy maps only, including mpathb which is in
    // use by the test VMs
    let fixtures = prepare_multipathd_fixtures(&ctx, &["all_active_running.json"]);
    start_mockd_from_dir(
        &mut ctx,
        &fixtures,
        "show maps json=all_active_running_with_mpathb.json",
    );

    // Start fencer daemon manually with customized intervals
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let test_data_dir = workspace.join("test-data/pvesh");
    let nodes_dir = ctx.temp_dir.join("nodes");

    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("2")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_file_path);

    cmd.env("PVE_SAN_TEST_DATA_DIR", test_data_dir)
        .env("PVE_SAN_STORAGE_JSON", fixture_storage_json())
        .env("PVE_SAN_SYS_PATH", workspace.join("test-data/sys"))
        .env("PVE_SAN_SYS_NODES_DIR", nodes_dir)
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let child = cmd.spawn().expect("Failed to start pve-san-fenced");
    ctx.target_daemon = Some(PipedChild::from_child(child));

    // Wait for at least 3 discovery cycles (each cycle is 2s discovery_interval + execution time, so 6 seconds total)
    // where active LUNs list remains identical (healthy throughout)
    std::thread::sleep(Duration::from_secs(6));

    // Verify status file is still OK (not WARNING/stale)
    assert_status_file(&status_file_path, "OK");
}

#[test]
fn test_integration_multipath_config_ok() {
    let mut ctx = TestContext::new("multipath_config_ok", "pve001");
    // The captured real-world configs contain no_path_retry "queue", which
    // the daemon (correctly) flags as a recommendation warning; write a clean
    // config instead to verify that a good configuration produces no warnings.
    let clean_config_path = ctx.temp_dir.join("mock_clean_config.txt");
    // The queue time must cover the inflated fencing time of this test
    // (max-failures 9999 x 1s poll interval).
    fs::write(
        &clean_config_path,
        r#"
defaults {
    polling_interval 5
    no_path_retry 2003
    fast_io_fail_tmo 5
    dev_loss_tmo "infinity"
}
"#,
    )
    .unwrap();

    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=mpatha_active_mpathb_failed.json")
        .arg("--file-map")
        .arg(format!(
            "show config local={}",
            clean_config_path.to_str().unwrap()
        ))
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    start_fencer(
        &mut ctx,
        "pve001",
        &[
            "--status-file",
            status_file_path.to_str().unwrap(),
            "--max-failures",
            "9999",
        ],
    );

    std::thread::sleep(Duration::from_secs(3));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer in status-query mode");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Multipath configuration recommendation warnings"));
}

#[test]
fn test_integration_multipath_config_bad() {
    let mut ctx = TestContext::new("multipath_config_bad", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=mpatha_active_mpathb_failed.json")
        .arg("--file-map")
        .arg("show config local=../show_config_local/bad.txt")
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    start_fencer(
        &mut ctx,
        "pve001",
        &[
            "--status-file",
            status_file_path.to_str().unwrap(),
            "--max-failures",
            "9999",
        ],
    );

    std::thread::sleep(Duration::from_secs(3));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer in status-query mode");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Multipath configuration recommendation warnings"));
}

#[test]
fn test_integration_multipath_config_ok2() {
    let mut ctx = TestContext::new("multipath_config_ok2", "pve001");
    // The captured real-world configs contain no_path_retry "queue", which
    // the daemon (correctly) flags as a recommendation warning; write a clean
    // config instead to verify that a good configuration produces no warnings.
    let clean_config_path = ctx.temp_dir.join("mock_clean_config.txt");
    // The queue time must cover the inflated fencing time of this test
    // (max-failures 9999 x 1s poll interval).
    fs::write(
        &clean_config_path,
        r#"
defaults {
    polling_interval 5
    no_path_retry 2003
    fast_io_fail_tmo 5
    dev_loss_tmo "infinity"
}
"#,
    )
    .unwrap();

    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=mpatha_active_mpathb_failed.json")
        .arg("--file-map")
        .arg(format!(
            "show config local={}",
            clean_config_path.to_str().unwrap()
        ))
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    start_fencer(
        &mut ctx,
        "pve001",
        &[
            "--status-file",
            status_file_path.to_str().unwrap(),
            "--max-failures",
            "9999",
        ],
    );

    std::thread::sleep(Duration::from_secs(3));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer in status-query mode");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Multipath configuration recommendation warnings"));
}

#[test]
fn test_integration_multipath_config_bad2() {
    let mut ctx = TestContext::new("multipath_config_bad2", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mockd_bin = get_bin_path("mpath-mockd");
    let test_data_dir = workspace.join("test-data/multipathd/show_maps_json");

    let child = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--test-data-dir")
        .arg(test_data_dir)
        .arg("--file-map")
        .arg("show maps json=mpatha_active_mpathb_failed.json")
        .arg("--file-map")
        .arg("show config local=../show_config_local/bad2.txt")
        .arg("--verbose")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to start mpath-mockd");

    ctx.mock_daemon = Some(PipedChild::from_child(child));
    std::thread::sleep(Duration::from_millis(200));

    start_fencer(
        &mut ctx,
        "pve001",
        &[
            "--status-file",
            status_file_path.to_str().unwrap(),
            "--max-failures",
            "9999",
        ],
    );

    std::thread::sleep(Duration::from_secs(3));

    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(&status_file_path)
        .output()
        .expect("Failed to run fencer in status-query mode");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Multipath configuration recommendation warnings"));
}

#[test]
fn test_integration_disappeared_paths_fencing() {
    let mut ctx = TestContext::new("disappeared_paths_fencing", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    start_mockd(
        &mut ctx,
        "show maps json=paths_disappear_ok.json,paths_disappear_failing.json,paths_disappear_failed.json,paths_disappear_back.json,paths_disappear_back.json",
    );

    let custom_pvesh_dir = ctx.temp_dir.join("custom_pvesh");
    fs::create_dir_all(custom_pvesh_dir.join("get_nodes/config")).unwrap();

    // Storage configuration of the test VM: `storage-pool-01` is an LVM
    // storage whose volume group carries the same name.
    fs::write(
        custom_pvesh_dir.join("storage.json"),
        r#"[{"storage": "storage-pool-01", "type": "lvm", "vgname": "storage-pool-01"}]"#,
    )
    .unwrap();

    // Create a node with only 1 VM that uses mpatha
    fs::write(
        custom_pvesh_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","pid":1234,"status":"running","vmid":100}]"#,
    )
    .unwrap();
    fs::write(
        custom_pvesh_dir.join("get_nodes/config/100.json"),
        r#"{"scsi0":"storage-pool-01:vm-100-disk-0.qcow2,size=10G"}"#,
    )
    .unwrap();

    // Generated sysfs tree: dm-0 is the multipath map, dm-1 the LVM volume
    // of the test VM stacked on it. The generated tree keeps the test
    // independent of the captured device names in test-data/sys.
    let sys_root = ctx.temp_dir.join("sys");
    for (device, name, uuid, slaves) in [
        (
            "dm-0",
            "mpatha",
            "mpath-360000000000000000000000000000001",
            Vec::<&str>::new(),
        ),
        (
            "dm-1",
            "storage--pool--01-vm--100--disk--0.qcow2",
            "",
            vec!["dm-0"],
        ),
    ] {
        let dm_dir = sys_root.join("block").join(device);
        fs::create_dir_all(dm_dir.join("dm")).unwrap();
        fs::write(dm_dir.join("dm").join("name"), format!("{name}\n")).unwrap();
        if !uuid.is_empty() {
            fs::write(dm_dir.join("dm").join("uuid"), format!("{uuid}\n")).unwrap();
        }
        for slave in slaves {
            fs::create_dir_all(dm_dir.join("slaves")).unwrap();
            fs::write(dm_dir.join("slaves").join(slave), "").unwrap();
        }
    }

    // Start fencer with custom PVE_SAN_TEST_DATA_DIR
    let _workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10")
        .arg("--max-failures")
        .arg("4")
        .arg("--status-file")
        .arg(&status_file_path);

    cmd.env("PVE_SAN_TEST_DATA_DIR", custom_pvesh_dir)
        .env("PVE_SAN_SYS_PATH", sys_root)
        .env("PVE_SAN_SYS_NODES_DIR", ctx.temp_dir.join("nodes"))
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let target_daemon = cmd.spawn().expect("Failed to start fencer");
    ctx.target_daemon = Some(PipedChild::from_child(target_daemon));

    // Helper to poll status file
    let wait_for_status = |predicate: fn(&str) -> bool, timeout: Duration| -> String {
        let start = std::time::Instant::now();
        while start.elapsed() < timeout {
            if let Ok(content) = fs::read_to_string(&status_file_path) {
                if predicate(&content) {
                    return content;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        fs::read_to_string(&status_file_path).unwrap_or_default()
    };

    let content = wait_for_status(|c| c.starts_with("CRITICAL -"), Duration::from_secs(8));

    // Dump daemon stderr for debugging
    let mut daemon_stderr = String::new();
    if let Some(mut daemon) = ctx.target_daemon.take() {
        daemon.kill().ok();
        let output = daemon.wait_with_output().unwrap();
        daemon_stderr = String::from_utf8_lossy(&output.stderr).to_string();
    }

    assert!(
        content.starts_with("CRITICAL -"),
        "Fencer should have triggered a reboot despite paths coming back.\nLast status: {content}\nDaemon stderr:\n{daemon_stderr}"
    );
}

#[test]
fn test_integration_error_poll_interval_zero() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_poll_0")
        .arg("--poll-interval")
        .arg("0")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("poll-interval cannot be 0"));
}

#[test]
fn test_integration_error_max_failures_zero() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_failures_0")
        .arg("--max-failures")
        .arg("0")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("max-failures cannot be 0"));
}

#[test]
fn test_integration_error_discovery_interval_zero() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_discovery_0")
        .arg("--discovery-interval")
        .arg("0")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("discovery-interval cannot be 0"));
}

#[test]
fn test_integration_error_invalid_node_name() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_node_name")
        .arg("--node-name")
        .arg("../escaped")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid node name: ../escaped"));
}

#[test]
fn test_integration_error_missing_node_dir() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_node_dir")
        .arg("--node-name")
        .arg("this_node_does_not_exist_123")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not exist under"));
}

#[test]
fn test_integration_error_test_data_dir_without_test_mode() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_test_data")
        .env("PVE_SAN_TEST_DATA_DIR", "/tmp")
        // Note: intentionally excluding --test-mode
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr
        .contains("PVE_SAN_TEST_DATA_DIR is set but daemon is not running in test/dry-run mode"));
}

#[test]
fn test_integration_error_sys_path_without_test_mode() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/test_status_sys_path")
        .env("PVE_SAN_SYS_PATH", "/tmp/mock-sys")
        // Note: intentionally excluding --test-mode
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("PVE_SAN_SYS_PATH is set but daemon is not running in test/dry-run mode")
    );
}

#[test]
fn test_integration_error_status_file_not_absolute() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("relative/path/status")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Status file path must be absolute: relative/path/status"));
}

#[test]
fn test_integration_error_status_file_parent_missing() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status-file")
        .arg("/tmp/non_existent_directory_1234/status")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Parent directory of status file does not exist"));
}

#[test]
fn test_integration_status_cli_empty_file() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_empty";
    std::fs::write(status_file, "").unwrap();
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(status_file)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Status file is empty"));
    std::fs::remove_file(status_file).unwrap();
}

#[test]
fn test_integration_status_cli_badly_formatted() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_badly_formatted";
    std::fs::write(status_file, "FOOBAR - Something broke").unwrap();
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(status_file)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Badly formatted status file: FOOBAR - Something broke"));
    std::fs::remove_file(status_file).unwrap();
}

#[test]
fn test_integration_status_cli_missing_file() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_does_not_exist";
    let _ = std::fs::remove_file(status_file);
    let output = std::process::Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(status_file)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Failed to read status file"));
}

#[test]
fn test_integration_status_cli_outdated_file() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_outdated";
    std::fs::write(status_file, "OK - Everything is fine").unwrap();

    // Fake the modification time to be 10 minutes ago
    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
    filetime::set_file_mtime(status_file, filetime::FileTime::from_system_time(past)).unwrap();

    let output = std::process::Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(status_file)
        .arg("--poll-interval")
        .arg("5")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(3));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Status file is outdated"));
    std::fs::remove_file(status_file).unwrap();
}

#[test]
fn test_integration_status_cli_outdated_uses_daemon_poll_interval() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_outdated_daemon_interval";
    // The daemon persisted a 60s poll interval, the file is 100 seconds old.
    // With the querying process's default interval (5s, threshold 30s) this
    // would falsely be reported as outdated.
    std::fs::write(
        status_file,
        "OK - Daemon is running normally (poll_interval=60s)",
    )
    .unwrap();

    let past = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
    filetime::set_file_mtime(status_file, filetime::FileTime::from_system_time(past)).unwrap();

    let output = std::process::Command::new(&fencer_bin)
        .arg("--status")
        .arg("--status-file")
        .arg(status_file)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("OK - Daemon is running normally"));
    std::fs::remove_file(status_file).unwrap();
}

#[test]
fn test_integration_wwid_named_maps_fencing() {
    // End-to-end regression for multipath maps that are not named with the
    // legacy "mpath" prefix: with `user_friendly_names no` the map name is
    // the WWID. Discovery must resolve the map via the multipathd
    // `show maps json` output and the daemon must fence when it fails.
    let mut ctx = TestContext::new("wwid_named_maps", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");

    let wwid = "36001405a415ff6800000000000000100";

    // Mock sysfs tree: dm-0 is the WWID-named multipath map, dm-1 is the VM
    // disk volume on top of it.
    let mock_sys = ctx.temp_dir.join("sys");
    fs::create_dir_all(mock_sys.join("block/dm-0/dm")).unwrap();
    fs::create_dir_all(mock_sys.join("block/dm-1/dm")).unwrap();
    fs::create_dir_all(mock_sys.join("block/dm-1/slaves")).unwrap();
    fs::write(mock_sys.join("block/dm-0/dm/name"), format!("{wwid}\n")).unwrap();
    fs::write(
        mock_sys.join("block/dm-0/dm/uuid"),
        format!("mpath-{wwid}\n"),
    )
    .unwrap();
    fs::write(
        mock_sys.join("block/dm-1/dm/name"),
        "teststore-vm--100--disk--0\n",
    )
    .unwrap();
    fs::write(mock_sys.join("block/dm-1/slaves/dm-0"), "").unwrap();

    // Multipathd mock data: the WWID-named map with all paths failed.
    let maps_dir = ctx.temp_dir.join("maps");
    fs::create_dir_all(&maps_dir).unwrap();
    let maps_json_path = maps_dir.join("wwid_failed.json");
    fs::write(
        &maps_json_path,
        format!(
            r#"{{"major_version":0,"minor_version":1,"maps":[{{"name":"{wwid}","uuid":"{wwid}","sysfs":"dm-0","dm_st":"active","vend":"NVMe","prod":"X","path_groups":[{{"dm_st":"active","paths":[{{"dev":"sda","dm_st":"failed"}}]}}]}}]}}"#
        ),
    )
    .unwrap();

    // Mock config that passes the recommendation validation.
    let mock_config_path = ctx.temp_dir.join("mock_show_config.txt");
    fs::write(
        &mock_config_path,
        r#"
defaults {
    polling_interval 5
    no_path_retry 12
    fast_io_fail_tmo 5
    dev_loss_tmo "infinity"
}
"#,
    )
    .unwrap();

    let mockd_bin = get_bin_path("mpath-mockd");
    let mockd = Command::new(mockd_bin)
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--file-map")
        .arg(format!("show maps json={}", maps_json_path.display()))
        .arg("--file-map")
        .arg(format!("show config local={}", mock_config_path.display()))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("Failed to start mpath-mockd");
    ctx.mock_daemon = Some(PipedChild::from_child(mockd));
    std::thread::sleep(Duration::from_millis(200));

    // pvesh mock data: one running VM with a disk on the WWID-named map.
    let pvesh_dir = ctx.temp_dir.join("pvesh");
    fs::create_dir_all(pvesh_dir.join("get_nodes/config")).unwrap();
    fs::write(
        pvesh_dir.join("get_nodes/pve001_qemu.json"),
        r#"[{"name":"test-vm","pid":1234,"status":"running","vmid":100}]"#,
    )
    .unwrap();
    fs::write(
        pvesh_dir.join("get_nodes/config/100.json"),
        r#"{"scsi0":"teststore:vm-100-disk-0,size=10G"}"#,
    )
    .unwrap();
    // Storage configuration of the test VM: `teststore` is an LVM storage
    // whose volume group carries the same name, so discovery resolves the VM
    // disk to the device-mapper name of its LVM volume.
    fs::write(
        pvesh_dir.join("storage.json"),
        r#"[{"storage": "teststore", "type": "lvm", "vgname": "teststore"}]"#,
    )
    .unwrap();

    let fencer_bin = get_bin_path("pve-san-fenced");
    let pvesh_mock_bin = get_bin_path("pvesh-mock");
    let mut cmd = Command::new(fencer_bin);
    cmd.arg("--node-name")
        .arg("pve001")
        .arg("--socket")
        .arg(&ctx.socket_path)
        .arg("--pvesh-command")
        .arg(pvesh_mock_bin)
        .arg("--poll-interval")
        .arg("1")
        .arg("--discovery-interval")
        .arg("10")
        .arg("--max-failures")
        .arg("3")
        .arg("--status-file")
        .arg(&status_file_path)
        .env("PVE_SAN_TEST_DATA_DIR", &pvesh_dir)
        .env("PVE_SAN_SYS_PATH", &mock_sys)
        .env("PVE_SAN_SYS_NODES_DIR", ctx.temp_dir.join("nodes"))
        .env("PVE_SAN_FENCE_DRY_RUN", "1")
        .env("RUST_LOG", "debug")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut daemon = cmd.spawn().expect("Failed to start pve-san-fenced");

    let start = std::time::Instant::now();
    let mut exited = None;
    while start.elapsed() < Duration::from_secs(10) {
        if let Some(status) = daemon.try_wait().unwrap() {
            exited = Some(status);
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let exit_status = exited;
    if exit_status.is_none() {
        daemon.kill().ok();
    }
    let output = daemon.wait_with_output().unwrap();
    let full_logs = format!(
        "STDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    println!("=== LOGS ===\n{full_logs}\n=============");

    let exit_status = exit_status.expect("Daemon did not fence WWID-named map within 10 seconds");
    assert!(
        exit_status.success(),
        "Dry-run fencing should exit cleanly, got: {exit_status:?}"
    );

    // The WWID-named map must have been discovered and monitored, and the
    // failure of all its paths must have led to a fencing decision.
    assert!(
        full_logs.contains(wwid),
        "WWID-named map was not discovered or monitored:\n{full_logs}"
    );
    assert!(full_logs.contains("Consecutive storage failure: 1/3"));
    assert!(full_logs.contains("SAN FENCER: DRY RUN: Fencing triggered. Exiting daemon."));
    assert_status_file(&status_file_path, "CRITICAL");
}
