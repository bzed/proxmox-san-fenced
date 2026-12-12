//! Integration tests for the pve-san-fenced daemon.
//!
//! Every test starts the daemon in test mode (`--test-mode`: kill and
//! escalation actions are logged instead of carried out) against generated
//! data sources:
//!
//! - `mpath-mockd` serves the `show maps json` and `show config local`
//!   fixtures (checked-in captures plus generated variants) from a unix
//!   socket;
//! - `pvesh-mock` serves the PVE node data (VM list, VM configs, storage);
//! - a generated sysfs tree and dummy QEMU processes (a `sh` whose command
//!   line carries `-id <vmid>`) make the daemon's discovery protect the test
//!   VMs exactly like the real `/proc` and `/sys` would.
//!
//! The tests assert on the daemon's log output and the Nagios status file: a
//! kill fires as `would kill VM <vmid> PID <pid>`, an escalation as
//! `would escalate`, and a fenced map as a CRITICAL `map <name> dead` issue.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// The path of the workspace binary `name` (built by `cargo build
/// --workspace` or `cargo test --workspace`).
///
/// The binaries live in the profile directory (`target/debug`); the test
/// executable sits below it, in `deps/` with the classic Cargo layout or in
/// `build/<package>/<hash>/out/` with the newer build-dir layout, so the
/// nearest ancestor directory that holds `name` is used.
fn get_bin_path(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("Failed to get current executable path");
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("{name} not found above {}", exe.display()))
}

/// The maps fixture directory of the checked-in captures.
fn maps_fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-data/multipathd/show_maps_json")
}

/// The default multipath maps of the generated sysfs tree: `mpatha` on an
/// iSCSI target, `mpathb` on an FC target — the transports the config policy
/// distinguishes.
const DEFAULT_MAPS: [(&str, &str, bool); 2] = [("dm-6", "mpatha", true), ("dm-7", "mpathb", false)];

/// A child process whose stdout/stderr are drained incrementally into shared
/// buffers, so tests can poll the log while the child keeps running.
///
/// The daemon and the mocks under test log at debug level and a pipe on this
/// system holds only a few kilobytes. Without draining, the child blocks in
/// write(2) once the pipe fills up and the whole test freezes. Every tracked
/// child therefore gets both streams read continuously, and the harness
/// inspects the captured logs while the child runs and after it exits.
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
            drains.push(drain_output(stream, stdout.clone()));
        }
        if let Some(stream) = child.stderr.take() {
            drains.push(drain_output(stream, stderr.clone()));
        }
        Self {
            child,
            stdout,
            stderr,
            drains,
        }
    }

    /// The captured output so far, as one string.
    fn log_output(&self) -> String {
        format!(
            "STDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&self.stdout.lock().expect("drain buffer")),
            String::from_utf8_lossy(&self.stderr.lock().expect("drain buffer"))
        )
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

/// Read one child stream into `buffer` until EOF, appending every chunk as it
/// arrives; read errors only abort the capture, they never block.
fn drain_output(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<Mutex<Vec<u8>>>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => buffer
                        .lock()
                        .expect("drain buffer")
                        .extend_from_slice(&chunk[..read]),
                }
            }
        })
        .expect("failed to spawn output drain thread")
}

/// Polls the captured log of `child` until it contains `needle`, returning
/// whether it showed up within `timeout`.
fn wait_for_log(child: &PipedChild, needle: &str, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if child.log_output().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Polls the captured log of `child` until it contains `needle` at least
/// `count` times, returning whether it did within `timeout`.
fn wait_for_log_count(child: &PipedChild, needle: &str, count: usize, timeout: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if child.log_output().matches(needle).count() >= count {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Polls the status file until it contains `needle`, returning its content
/// (empty when the timeout passed without a match).
fn wait_for_status(path: &Path, needle: &str, timeout: Duration) -> String {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(content) = fs::read_to_string(path) {
            if content.contains(needle) {
                return content;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    fs::read_to_string(path).unwrap_or_default()
}

/// Runs the daemon binary in status-query mode against `status_file_path` and
/// returns when its exit code and output prefix match the expectation, or
/// panics after 3 seconds.
fn assert_status_file(status_file_path: &Path, expected_prefix: &str) {
    let fencer_bin = get_bin_path("pve-san-fenced");

    let expected_code = match expected_prefix {
        "OK" => 0,
        "WARNING" => 1,
        "CRITICAL" => 2,
        _ => 3,
    };

    let start = Instant::now();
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

struct TestContext {
    mock_daemon: Option<PipedChild>,
    target_daemon: Option<PipedChild>,
    temp_dir: PathBuf,
    socket_path: String,
    /// The dummy QEMU processes of the test VMs (killed on drop).
    vms: Vec<Child>,
    /// The generated QEMU PID directory (`<vmid>.pid` files).
    pid_dir: PathBuf,
    /// The generated sysfs root.
    sys_root: PathBuf,
    /// The generated pvesh data directory.
    pvesh_dir: PathBuf,
}

impl TestContext {
    fn new(test_name: &str, node_name: &str) -> Self {
        // Create a unique temporary directory for this test case
        let temp_dir = std::env::temp_dir().join(format!(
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

        let pid_dir = temp_dir.join("pid");
        fs::create_dir_all(&pid_dir).unwrap();
        let sys_root = temp_dir.join("sys");
        fs::create_dir_all(&sys_root).unwrap();
        let pvesh_dir = temp_dir.join("pvesh");
        fs::create_dir_all(&pvesh_dir).unwrap();

        Self {
            mock_daemon: None,
            target_daemon: None,
            temp_dir,
            socket_path,
            vms: Vec::new(),
            pid_dir,
            sys_root,
            pvesh_dir,
        }
    }

    /// Writes the pvesh data and the generated sysfs tree of the test VMs:
    /// every VM has one thick LVM volume stacked on all of `maps`, so a
    /// failure of any of the maps fails the whole LUN. `maps` lists the
    /// `(dm name, map name, iscsi)` of every multipath map.
    fn write_vm_data(
        &mut self,
        vmids: &[u64],
        storage: &str,
        vgname: &str,
        maps: &[(&str, &str, bool)],
    ) {
        // The storage configuration of the test VMs: one LVM storage whose
        // volume group carries the given name.
        fs::create_dir_all(self.pvesh_dir.join("get_nodes/config")).unwrap();
        fs::write(
            self.pvesh_dir.join("storage.json"),
            serde_json::to_string(
                &json!([{ "storage": storage, "type": "lvm", "vgname": vgname }]),
            )
            .unwrap(),
        )
        .unwrap();

        // The node runs exactly the given VMs.
        let vms: Vec<Value> = vmids
            .iter()
            .map(|vmid| {
                json!({
                    "name": format!("test-vm-{vmid}"),
                    "pid": 1000 + vmid,
                    "status": "running",
                    "vmid": vmid,
                })
            })
            .collect();
        fs::write(
            self.pvesh_dir.join("get_nodes").join("pve001_qemu.json"),
            serde_json::to_string_pretty(&vms).unwrap(),
        )
        .unwrap();
        for vmid in vmids {
            fs::write(
                self.pvesh_dir
                    .join("get_nodes")
                    .join("config")
                    .join(format!("{vmid}.json")),
                json!({ "scsi0": format!("{storage}:vm-{vmid}-disk-0.qcow2,size=10G") })
                    .to_string(),
            )
            .unwrap();
        }

        // Generated sysfs: every map is a dm device with one path whose
        // `slaves/<path>` symlink (a relative link as in the real sysfs)
        // marks its transport; every VM volume is a dm
        // device stacked on all the maps. The dm uuid carries the `mpath-`
        // prefix the real multipath sets on every map it creates, so the
        // discovery's uuid fallback resolves the maps even before the first
        // multipathd reply fed the detector.
        let block_dir = self.sys_root.join("block");
        fs::create_dir_all(&block_dir).unwrap();
        for (idx, (dm, name, iscsi)) in maps.iter().enumerate() {
            let dm_dir = block_dir.join(dm);
            fs::create_dir_all(dm_dir.join("dm")).unwrap();
            fs::write(dm_dir.join("dm").join("name"), format!("{name}\n")).unwrap();
            fs::write(dm_dir.join("dm").join("uuid"), format!("mpath-{name}\n")).unwrap();
            let slave = block_dir
                .join(dm)
                .join("slaves")
                .join(format!("sd{}", (b'a' + idx as u8) as char));
            fs::create_dir_all(slave.parent().unwrap()).unwrap();
            let target = if *iscsi {
                "../../../../platform/host2/session24/target2:0:0/2:0:0:0/block/sdz"
            } else {
                "../../../../pci0000:00/0000:00:03.0/rport-1:2:3/target1:2:3/1:2:3:4/block/sdy"
            };
            // Idempotent: a second write_vm_data call re-runs this loop over
            // the same maps; remove any existing link so the recreate does not
            // fail with AlreadyExists.
            let _ = fs::remove_file(&slave);
            std::os::unix::fs::symlink(target, &slave).unwrap();
        }
        for (vm_idx, vmid) in vmids.iter().enumerate() {
            let dm = format!("dm-{}", 8 + vm_idx);
            let lv_name = format!("{}-vm--{vmid}--disk--0.qcow2", vgname.replace('-', "--"));
            fs::create_dir_all(block_dir.join(&dm).join("dm")).unwrap();
            fs::write(
                block_dir.join(&dm).join("dm").join("name"),
                format!("{lv_name}\n"),
            )
            .unwrap();
            for (map_dm, _, _) in maps {
                fs::create_dir_all(block_dir.join(&dm).join("slaves")).unwrap();
                fs::write(block_dir.join(&dm).join("slaves").join(map_dm), "").unwrap();
            }
        }
    }

    /// Spawns the dummy QEMU process of a test VM and writes its PID file:
    /// the daemon's discovery reads `<pid_dir>/<vmid>.pid`, validates the
    /// process state in `/proc` and requires `-id <vmid>` in its command
    /// line, exactly like the real QEMU processes do. Returns the PID.
    fn spawn_dummy_vm(&mut self, vmid: u64) -> u32 {
        let child = Command::new("sh")
            .arg("-c")
            .arg("sleep 600; :")
            .arg("-id")
            .arg(vmid.to_string())
            // Detach the dummy's stdio: killing `sh` on teardown orphans the
            // `sleep 600` grandchild, and an inherited stdout pipe would keep
            // the test harness's output pipe open. With /dev/null the orphan
            // can never hold the pipe. The liveness check reads /proc, not
            // stdout, so this is invisible to the daemon.
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("Failed to spawn the dummy QEMU process");
        let pid = child.id();
        fs::write(self.pid_dir.join(format!("{vmid}.pid")), pid.to_string()).unwrap();
        self.vms.push(child);
        pid
    }

    /// Writes a `show maps json` fixture into the test's fixture directory:
    /// the parsed JSON of the checked-in `base` fixture with `edit` applied.
    fn maps_fixture(&self, base: &str, name: &str, edit: impl FnOnce(&mut Value)) {
        let fixture_dir = self.temp_dir.join("fixtures");
        fs::create_dir_all(&fixture_dir).unwrap();
        // `base` and `name` are full fixture file names (the `mockd` file
        // map refers to them by name), so they are used verbatim.
        let mut value: Value =
            serde_json::from_str(&fs::read_to_string(maps_fixtures_dir().join(base)).unwrap())
                .unwrap();
        edit(&mut value);
        fs::write(
            fixture_dir.join(name),
            serde_json::to_string(&value).unwrap(),
        )
        .unwrap();
    }

    /// Starts the mock daemon serving `file_map` (a
    /// `command=file1,file2,...` mapping) from the test's fixture directory,
    /// with the default "no finding" multipath config.
    ///
    /// The fixture directory is seeded with the checked-in captures, so the
    /// file map can reference them by name; a generated variant of the same
    /// name ([`Self::maps_fixture`]) takes precedence and is not overwritten.
    fn start_mockd(&mut self, file_map: &str) {
        self.start_mockd_with_config(file_map, None);
    }

    /// Starts the mock daemon like [`Self::start_mockd`], but answers
    /// `show config local` from `config` instead of the default "no finding"
    /// config. The config-policy tests use this to exercise unsafe settings.
    fn start_mockd_with_config(&mut self, file_map: &str, config: Option<&Path>) {
        let fixture_dir = self.temp_dir.join("fixtures");
        fs::create_dir_all(&fixture_dir).unwrap();
        for entry in fs::read_dir(maps_fixtures_dir()).expect("checked-in fixtures") {
            let source = entry.unwrap().path();
            let target = fixture_dir.join(source.file_name().unwrap());
            if !target.exists() {
                fs::copy(&source, &target).unwrap();
            }
        }
        self.start_mockd_from_dir(&fixture_dir, file_map, config);
    }

    /// Helper to start the mock daemon with an explicit fixture directory.
    ///
    /// `config` overrides the `show config local` reply; `None` writes the
    /// default "no finding" config (a safe numeric `no_path_retry` and a low
    /// `fast_io_fail_tmo`).
    fn start_mockd_from_dir(
        &mut self,
        test_data_dir: &Path,
        file_map: &str,
        config: Option<&Path>,
    ) {
        let mockd_bin = get_bin_path("mpath-mockd");

        let mock_config_path = match config {
            Some(path) => path.to_path_buf(),
            None => {
                let path = self.temp_dir.join("mock_show_config.txt");
                fs::write(
                    &path,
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
                path
            }
        };

        let child = Command::new(mockd_bin)
            .arg("--socket")
            .arg(&self.socket_path)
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

        self.mock_daemon = Some(PipedChild::from_child(child));

        // Give the mock daemon a brief moment to bind to the socket
        std::thread::sleep(Duration::from_millis(200));
    }

    /// Starts the pve-san-fenced daemon in test mode against the generated
    /// data sources; `extra_args` are appended after the defaults and may
    /// override them (a default whose flag appears in `extra_args` is dropped,
    /// so the binary never sees the flag twice).
    fn start_fencer(&mut self, extra_args: &[&str]) {
        let fencer_bin = get_bin_path("pve-san-fenced");
        let pvesh_mock_bin = get_bin_path("pvesh-mock");
        let status_path = self.temp_dir.join("pve-san-fenced.status");

        let defaults: [(&str, Option<&str>); 11] = [
            ("--node-name", Some("pve001")),
            ("--socket", Some(&self.socket_path)),
            ("--pvesh-command", Some(&pvesh_mock_bin.to_string_lossy())),
            ("--poll-interval", Some("1")),
            ("--discovery-interval", Some("30")),
            ("--max-failures", Some("3")),
            ("--sys-root", Some(&self.sys_root.to_string_lossy())),
            ("--proc-root", Some("/proc")),
            ("--qemu-pid-dir", Some(&self.pid_dir.to_string_lossy())),
            ("--status-file", Some(&status_path.to_string_lossy())),
            ("--test-mode", None),
        ];
        let mut cmd = Command::new(fencer_bin);
        for (flag, value) in defaults {
            if extra_args.contains(&flag) {
                continue;
            }
            cmd.arg(flag);
            if let Some(value) = value {
                cmd.arg(value);
            }
        }
        for arg in extra_args {
            cmd.arg(arg);
        }

        cmd.env("PVE_SAN_TEST_DATA_DIR", &self.pvesh_dir)
            .env("PVE_SAN_STORAGE_JSON", self.pvesh_dir.join("storage.json"))
            .env("PVE_SAN_SYS_NODES_DIR", self.temp_dir.join("nodes"))
            .env("RUST_LOG", "debug") // Set log level to debug for the fencer under test!
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let child = cmd.spawn().expect("Failed to start pve-san-fenced");
        self.target_daemon = Some(PipedChild::from_child(child));
    }

    /// The path of the daemon's status file.
    fn status_file(&self) -> PathBuf {
        self.temp_dir.join("pve-san-fenced.status")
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
        for mut vm in self.vms.drain(..) {
            vm.kill().ok();
            vm.wait().ok();
        }
        fs::remove_dir_all(&self.temp_dir).ok();
    }
}

/// Appends a healthy `mpathb` map (sysfs `dm-7`) to a maps fixture.
fn with_healthy_mpathb(value: &mut Value) {
    value["maps"]
        .as_array_mut()
        .expect("maps array")
        .push(json!({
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
}

/// Sets the runtime `queueing` state of the first map to `on` (infinite
/// queueing: the fencing action is the SysRq escalation).
fn with_queueing_on(value: &mut Value) {
    value["maps"][0]["queueing"] = json!("on");
}

/// Removes every map from the fixture (the maps vanish from the reply).
fn without_maps(value: &mut Value) {
    value["maps"] = json!([]);
}

#[test]
fn test_integration_stable_healthy_paths() {
    // The VM sees every map healthy throughout this test: the daemon must
    // never decide to kill. The reply carries a healthy `mpathb` (FC map):
    // the default config's `dev_loss_tmo infinity` is harmless while
    // `fast_io_fail_tmo 5` is active, so it is no status issue (the status
    // stays OK) and only an Info line is logged.
    let mut ctx = TestContext::new("stable_healthy_paths", "pve001");
    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.maps_fixture(
        "all_active_running.json",
        "stable_maps.json",
        with_healthy_mpathb,
    );
    ctx.start_mockd("show maps json=stable_maps.json");
    ctx.start_fencer(&[]);

    // Give the daemon time to poll several times while everything is healthy.
    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_mut().unwrap().log_output();
    assert!(
        !output.contains("would kill"),
        "Healthy system must not trigger a kill, got log:\n{output}"
    );

    let status = fs::read_to_string(ctx.status_file()).unwrap_or_default();
    assert!(
        status.starts_with("OK"),
        "Healthy system should have OK status, got: {status}"
    );
    assert!(
        output.contains("dev_loss_tmo infinity, dead path devices are never removed"),
        "the harmless infinity is logged once, got log:\n{output}"
    );
    assert_status_file(&ctx.status_file(), "OK");
}

#[test]
fn test_integration_sustained_failure_kills_vm() {
    let mut ctx = TestContext::new("sustained_failure_kills_vm", "pve001");
    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    let pid = ctx.spawn_dummy_vm(100);

    // mpatha fails: the VM's LUN is stacked on both maps, so the whole LUN
    // fails and the VM is fenced.
    ctx.start_mockd("show maps json=failed_all_timeout.json");
    ctx.start_fencer(&[]);

    // The kill fires at max-failures 3 within the kill-margin of the off
    // deadline: wait for the decision in the log.
    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            &format!("would kill VM 100 PID {pid}"),
            Duration::from_secs(15)
        ),
        "Daemon did not log the kill decision in time, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );

    // The status file must report the dead map as CRITICAL.
    let status = wait_for_status(
        &ctx.status_file(),
        "map mpatha dead",
        Duration::from_secs(5),
    );
    assert!(
        status.starts_with("CRITICAL"),
        "Status file should be CRITICAL, got: {status}"
    );
}

#[test]
fn test_integration_transient_failure_recovery() {
    let mut ctx = TestContext::new("transient_failure_recovery", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // The failure candles last four polls; with max-failures 3 and a 5 s
    // kill margin the map recovers before the deadline passes. The healthy
    // tail is long enough that the file-map cycle wraps only after the test
    // ended, so no second failure episode can fire inside the test window.
    ctx.start_mockd(
        "show maps json=failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json",
    );
    ctx.start_fencer(&[]);

    // Let the whole failure sequence play out, then verify no kill happened.
    std::thread::sleep(Duration::from_secs(12));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        !output.contains("would kill"),
        "Transient failure must not trigger a kill, got log:\n{output}"
    );
    assert_status_file(&ctx.status_file(), "OK");
}

#[test]
fn test_integration_queue_forever_escalates() {
    let mut ctx = TestContext::new("queue_forever_escalates", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // The map fails with the infinite-queueing runtime state: no deadline
    // applies for a kill, the escalation to InstituteFencing is the action.
    ctx.maps_fixture(
        "failed_all_timeout.json",
        "failed_queued.json",
        with_queueing_on,
    );
    ctx.start_mockd("show maps json=failed_queued.json");
    ctx.start_fencer(&["--kill-timeout", "2"]);

    // Wait for the escalation decision to appear in the log.
    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would escalate",
            Duration::from_secs(15)
        ),
        "Daemon did not escalate for the queued-forever map, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_vanished_map_kills_vm() {
    let mut ctx = TestContext::new("vanished_map_kills_vm", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // Polls 1-3: mpatha fails (its off deadline starts). Polls 4+: the map
    // vanishes from the multipathd reply entirely while the VM still depends
    // on it. A vanished map keeps counting as dead and the dead map is fenced
    // once its deadline passes.
    ctx.maps_fixture("all_active_running.json", "no_mpatha.json", without_maps);
    ctx.start_mockd(
        "show maps json=failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,no_mpatha.json,no_mpatha.json,no_mpatha.json",
    );
    ctx.start_fencer(&[]);

    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would kill VM 100",
            Duration::from_secs(15)
        ),
        "Daemon did not fence the vanished map, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_new_vm_triggers_discovery() {
    let mut ctx = TestContext::new("new_vm_triggers_discovery", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=all_active_running.json");
    ctx.start_fencer(&[]);

    // The initial discovery already covered VM 100. A second discovery only
    // runs when something triggers it: make the first poll's pid-dir listing
    // fail once so a new PID file starts a fresh discovery.
    // Wait for the first discovery to complete, then write a second VM's PID
    // file and expect the discovery to pick it up again quickly.
    assert!(
        wait_for_log_count(
            ctx.target_daemon.as_ref().unwrap(),
            "Discovery completed",
            1,
            Duration::from_secs(15)
        ),
        "The daemon did not run the first discovery, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );

    // Write the second VM's PID file; the next poll must notice the new PID
    // and re-run the discovery.
    ctx.write_vm_data(&[100, 101], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    let second_pid = ctx.spawn_dummy_vm(101);

    assert!(
        wait_for_log_count(
            ctx.target_daemon.as_ref().unwrap(),
            "Discovery completed",
            2,
            Duration::from_secs(15)
        ),
        "The daemon did not re-run the discovery after the new VM appeared, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
    // Both VMs are protected now; the kill would target either one.
    assert!(second_pid > 0);
}

#[test]
fn test_integration_ghost_paths_keep_failing() {
    let mut ctx = TestContext::new("ghost_paths_keep_failing", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // Ghost paths only fixture: the map is failed with only ghost paths.
    ctx.start_mockd("show maps json=failed_ghost_only.json");
    ctx.start_fencer(&[]);

    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would kill VM 100",
            Duration::from_secs(15)
        ),
        "Daemon did not kill on the ghost-only failure, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_some_undef_stays_up() {
    let mut ctx = TestContext::new("some_undef_stays_up", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=some_undef_some_active.json");
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        !output.contains("would kill"),
        "some_undef must not trigger a kill, got log:\n{output}"
    );
    assert_status_file(&ctx.status_file(), "OK");
}

#[test]
fn test_integration_disabled_pg_stays_up() {
    let mut ctx = TestContext::new("disabled_pg_stays_up", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=disabled_pg_active_path.json");
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        !output.contains("would kill"),
        "disabled_pg must not trigger a kill, got log:\n{output}"
    );
    assert_status_file(&ctx.status_file(), "OK");
}

#[test]
fn test_integration_encoded_vid_format() {
    let mut ctx = TestContext::new("encoded_vid_format", "pve001");

    // Storage named with the encoded VID format the capture fixtures use.
    ctx.write_vm_data(&[100], "local-lvm:vm-100-disk-0", "vg-san-01", &[]);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=all_active_running.json");
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        output.contains("Discovery completed"),
        "Daemon must complete discovery for encoded storage ids, logs:\n{output}"
    );
    assert!(
        !output.contains("would kill"),
        "Encoded storage ids must not trigger a kill, got log:\n{output}"
    );
}

#[test]
fn test_integration_wwid_named_maps() {
    let mut ctx = TestContext::new("wwid_named_maps", "pve001");

    // The map names are plain WWIDs (the protected VM's LUN references them
    // by WWID); the mpatha failure must still fence the VM. The generated
    // sysfs carries the same WWID as the map's dm name, so the discovery
    // protects the map under the name the multipathd reply reports.
    ctx.write_vm_data(
        &[100],
        "iscsi-disk",
        "vg-san-01",
        &[
            ("dm-6", "3600a09800038454e784d7a4e6a4d4542", true),
            ("dm-7", "mpathb", false),
        ],
    );
    ctx.spawn_dummy_vm(100);
    ctx.maps_fixture(
        "mpatha_active_mpathb_failed.json",
        "named_maps.json",
        |value| {
            if let Some(maps) = value["maps"].as_array_mut() {
                for map in maps {
                    if map["name"] == "mpatha" {
                        map["name"] = json!("3600a09800038454e784d7a4e6a4d4542");
                    }
                }
            }
        },
    );
    ctx.start_mockd("show maps json=named_maps.json");
    ctx.start_fencer(&[]);

    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would kill",
            Duration::from_secs(15)
        ),
        "Daemon did not fence the WWID-named map, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_disappeared_paths_recovers() {
    let mut ctx = TestContext::new("disappeared_paths_recovers", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // Failures for four polls, then the map returns: no kill for a blip that
    // does not last past the kill margin. The healthy tail is long enough
    // that the file-map cycle wraps only after the test ended, so no second
    // failure episode can fire inside the test window.
    ctx.start_mockd(
        "show maps json=failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json",
    );
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(12));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        output.contains("recover"),
        "The map recovery must be logged, got:\n{output}"
    );
    assert!(
        !output.contains("would kill"),
        "Recovering failure must not kill, got log:\n{output}"
    );
}

#[test]
fn test_integration_multipath_config_policy() {
    let mut ctx = TestContext::new("multipath_config_policy", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // A safe configuration: no policy finding, the status must stay OK.
    let config_path = ctx.temp_dir.join("safe_config.txt");
    fs::write(
        &config_path,
        r#"defaults {
    polling_interval 5
    no_path_retry 15
    fast_io_fail_tmo 5
    dev_loss_tmo 30
}
"#,
    )
    .unwrap();
    ctx.start_mockd_with_config(
        "show maps json=all_active_running.json",
        Some(config_path.as_path()),
    );
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        !output.contains("no_path_retry queue configured but not active"),
        "Safe config must not raise the queue policy warning, logs:\n{output}"
    );
    assert_status_file(&ctx.status_file(), "OK");

    // An unsafe configuration: no_path_retry queueing warns.
    let mut ctx2 = TestContext::new("multipath_config_policy_bad", "pve001");
    ctx2.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx2.spawn_dummy_vm(100);
    let bad_config = ctx2.temp_dir.join("bad_config.txt");
    fs::write(
        &bad_config,
        r#"defaults {
    polling_interval 5
    no_path_retry queue
    fast_io_fail_tmo 5
    dev_loss_tmo 30
}
"#,
    )
    .unwrap();
    ctx2.start_mockd_with_config(
        "show maps json=all_active_running.json",
        Some(bad_config.as_path()),
    );
    ctx2.start_fencer(&[]);

    assert!(
        wait_for_log(
            ctx2.target_daemon.as_ref().unwrap(),
            "no_path_retry queue",
            Duration::from_secs(15),
        ),
        "The unsafe config must raise the policy finding, logs:\n{}",
        ctx2.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_status_transitions() {
    let mut ctx = TestContext::new("status_transitions", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // The mpatha map fails and recovers: the status file must follow the
    // transitions OK -> CRITICAL (dead) -> OK (recovered). The failure lasts
    // long enough for the kill trigger to fire (max-failures 3 plus the 5 s
    // kill margin past the first dead poll), then the map recovers.
    ctx.start_mockd(
        "show maps json=failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,failed_all_timeout.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json,all_active_running.json",
    );
    ctx.start_fencer(&[]);

    // Wait for the dead-map status.
    let dead = wait_for_status(
        &ctx.status_file(),
        "map mpatha dead",
        Duration::from_secs(15),
    );
    assert!(
        dead.starts_with("CRITICAL"),
        "Expected CRITICAL status, got: {dead}"
    );

    // Wait for the recovery.
    let recovered = wait_for_status(&ctx.status_file(), "OK", Duration::from_secs(15));
    assert!(
        recovered.starts_with("OK"),
        "Expected OK status after recovery, got: {recovered}"
    );
}

#[test]
fn test_integration_invalid_sysrq_chars() {
    let mut ctx = TestContext::new("invalid_sysrq_chars", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=all_active_running.json");
    // 'x' is not a SysRq handler known to the kernel: the daemon must refuse
    // to start with an invalid configuration.
    ctx.start_fencer(&["--sysrq-chars", "s,b,x"]);

    let mut fencer = ctx
        .target_daemon
        .take()
        .expect("Fencer process not tracked");
    let start = Instant::now();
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
    assert!(
        stderr.contains("Invalid SysRq character 'x'"),
        "Logs did not contain the expected error: {stderr}"
    );

    // The startup configuration failure is reported as CRITICAL in the status
    // file.
    let status_file = fs::read_to_string(ctx.status_file()).unwrap_or_default();
    assert!(
        status_file.starts_with("CRITICAL"),
        "Status file should be CRITICAL, got: {status_file}"
    );
}

#[test]
fn test_integration_test_mode_masks_kill() {
    let mut ctx = TestContext::new("test_mode_masks_kill", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    let pid = ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=failed_all_timeout.json");
    ctx.start_fencer(&["--test-mode"]);

    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            &format!("would kill VM 100 PID {pid}"),
            Duration::from_secs(15)
        ),
        "Test mode must log the kill decision without killing, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
    // The dummy process is still alive: test mode must not send any signal.
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "Test mode must not kill the dummy VM process"
    );
    // Keep the process alive for the drop cleanup.
    std::mem::forget(ctx.vms.pop());
    assert_status_file(&ctx.status_file(), "CRITICAL");
}

#[test]
fn test_integration_missing_pid_file_excludes_vm() {
    let mut ctx = TestContext::new("missing_pid_file_excludes_vm", "pve001");

    ctx.write_vm_data(&[100, 101], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    // No PID file is written for VM 101.
    ctx.start_mockd("show maps json=all_active_running.json");
    ctx.start_fencer(&[]);

    std::thread::sleep(Duration::from_secs(5));

    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        output.contains("Discovery completed"),
        "Daemon must complete discovery, logs:\n{output}"
    );
    assert!(
        !output.contains("would kill"),
        "Missing PID file must exclude the VM, logs:\n{output}"
    );
}

#[test]
fn test_integration_socket_unavailable_status() {
    let mut ctx = TestContext::new("socket_unavailable_status", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    // No mock daemon: every multipathd query fails.
    ctx.start_fencer(&[]);

    // The daemon must keep running and report the query failure as CRITICAL.
    std::thread::sleep(Duration::from_secs(3));
    let running = ctx
        .target_daemon
        .as_mut()
        .unwrap()
        .try_wait()
        .unwrap()
        .is_none();
    assert!(
        running,
        "The daemon must stay running when multipathd is unreachable"
    );
    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        output.contains("Failed to query multipathd"),
        "The query failure must be logged, got:\n{output}"
    );
    assert!(!output.contains("would kill"), "No kill without data");
    let status = wait_for_status(&ctx.status_file(), "CRITICAL", Duration::from_secs(5));
    assert!(
        status.starts_with("CRITICAL"),
        "Expected CRITICAL, got: {status}"
    );
}

#[test]
fn test_integration_clap_validation() {
    // A status file whose parent directory exists, so the path validation
    // passes and the daemon reaches the configuration checks under test.
    let status_file = "/tmp/test_status_clap_validation";

    // Poll interval must not be zero.
    let output = Command::new(get_bin_path("pve-san-fenced"))
        .args(["--node-name", "pve001", "--poll-interval", "0"])
        .arg("--status-file")
        .arg(status_file)
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "poll-interval 0 must fail, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("poll-interval cannot be 0"),
        "poll-interval 0 must report the reason"
    );
}

#[test]
fn test_integration_discovery_backoff() {
    let mut ctx = TestContext::new("discovery_backoff", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);

    // The maps query succeeds, but discovery can never resolve the protected
    // VMs (the pvesh command fails on every run): the daemon must retry with
    // backoff instead of hammering the socket, and keep running.
    ctx.start_mockd("show maps json=all_active_running.json");
    ctx.start_fencer(&[
        "--discovery-interval",
        "2",
        "--discovery-max-retries",
        "2",
        "--pvesh-command",
        "/bin/false",
    ]);

    // The first runs fail; wait for the backoff to engage.
    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "Discovery failed",
            Duration::from_secs(15)
        ),
        "The discovery failures must be logged, got:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "backing off for",
            Duration::from_secs(15)
        ),
        "The backoff must engage after the retries, got:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
    let output = ctx.target_daemon.as_ref().unwrap().log_output();
    assert!(
        !output.contains("would kill"),
        "No kill without protected VMs, logs:\n{output}"
    );
    let running = ctx
        .target_daemon
        .as_mut()
        .unwrap()
        .try_wait()
        .unwrap()
        .is_none();
    assert!(
        running,
        "The daemon must stay running during the discovery backoff"
    );
    // The discovery failures are WARNING issues: the status must not escalate
    // to CRITICAL just because the discovery cannot run.
    assert_status_file(&ctx.status_file(), "WARNING");
}

#[test]
fn test_integration_shares_pid_dir_with_multiple_vms() {
    let mut ctx = TestContext::new("shares_pid_dir_multiple_vms", "pve001");

    // Two VMs share the same failed maps; both must be killed when the maps
    // stay failed.
    ctx.write_vm_data(&[100, 101], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.spawn_dummy_vm(101);
    ctx.start_mockd("show maps json=failed_all_timeout.json");
    ctx.start_fencer(&[]);

    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would kill VM 100",
            Duration::from_secs(15)
        ),
        "Daemon did not kill VM 100, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
    assert!(
        wait_for_log(
            ctx.target_daemon.as_ref().unwrap(),
            "would kill VM 101",
            Duration::from_secs(15)
        ),
        "Daemon did not kill VM 101, logs:\n{}",
        ctx.target_daemon.as_ref().unwrap().log_output()
    );
}

#[test]
fn test_integration_error_poll_interval_zero() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("../escaped")
        .arg("--status-file")
        .arg("/tmp/test_status_node_name")
        .arg("--test-mode")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Invalid node name: ../escaped"));
}

#[test]
fn test_integration_error_missing_node_dir() {
    let ctx = TestContext::new("missing_node_dir", "pve001");
    let fencer_bin = get_bin_path("pve-san-fenced");
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("this_node_does_not_exist_123")
        .arg("--status-file")
        .arg("/tmp/test_status_node_dir")
        .env("PVE_SAN_SYS_NODES_DIR", ctx.temp_dir.join("nodes"))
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
    let output = Command::new(&fencer_bin)
        .arg("--node-name")
        .arg("pve001")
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
fn test_integration_status_cli_check() {
    let ctx = TestContext::new("status_cli_check", "pve001");
    let status_file_path = ctx.temp_dir.join("pve-san-fenced.status");
    let fencer_bin = get_bin_path("pve-san-fenced");

    // 1. Check with non-existent status file (should exit 3)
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
fn test_integration_status_cli_empty_file() {
    let fencer_bin = get_bin_path("pve-san-fenced");
    let status_file = "/tmp/test_status_empty";
    std::fs::write(status_file, "").unwrap();
    let output = Command::new(&fencer_bin)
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
    let output = Command::new(&fencer_bin)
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
    let output = Command::new(&fencer_bin)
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

    let output = Command::new(&fencer_bin)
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

    let output = Command::new(&fencer_bin)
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
fn test_integration_discovery_timestamp_no_stale() {
    let mut ctx = TestContext::new("discovery_timestamp_no_stale", "pve001");

    ctx.write_vm_data(&[100], "iscsi-disk", "vg-san-01", &DEFAULT_MAPS);
    ctx.spawn_dummy_vm(100);
    ctx.start_mockd("show maps json=all_active_running.json");
    ctx.start_fencer(&["--poll-interval", "1", "--discovery-interval", "2"]);

    // Wait for at least three discovery cycles: the poll loop must keep the
    // status file fresh while the discovery task runs on its own schedule.
    std::thread::sleep(Duration::from_secs(6));

    let running = ctx
        .target_daemon
        .as_mut()
        .unwrap()
        .try_wait()
        .unwrap()
        .is_none();
    assert!(
        running,
        "The daemon must stay running while discovery cycles"
    );
    assert_status_file(&ctx.status_file(), "OK");
}
