//! End-to-end tests for pve-san-capture against mpath-mockd and pvesh-mock.
//!
//! Run them with `cargo test --workspace` so that the mock binaries are built.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

const WWID: &str = "368caaaaaaaaae2069fb9e3e1000001c4";
const JOURNAL_WWID: &str = "360aaaabbbbccccddddeeeeffff000011";

fn workspace() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Path of a workspace binary.
///
/// The binaries live in the profile directory (`target/debug`); the test
/// executable sits below it, in `deps/` with the classic Cargo layout or in
/// `build/<package>/<hash>/out/` with the newer build-dir layout, so the
/// nearest ancestor directory that holds `name` is used.
fn bin(name: &str) -> PathBuf {
    let exe = std::env::current_exe().expect("test executable path");
    exe.ancestors()
        .skip(1)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| {
            panic!(
                "{name} is missing above {}, run `cargo test --workspace`",
                exe.display()
            )
        })
}

struct Ctx {
    temp: PathBuf,
    socket: String,
    mockd: Option<Child>,
}

impl Ctx {
    fn new(name: &str) -> Self {
        let temp = std::env::temp_dir().join(format!("pcap-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&temp);
        fs::create_dir_all(temp.join("sys/class/fc_host/host1")).unwrap();
        fs::write(temp.join("sys/class/fc_host/host1/port_state"), "Online\n").unwrap();
        fs::write(
            temp.join("sys/class/fc_host/host1/port_name"),
            "0x51402ec001bd6558\n",
        )
        .unwrap();
        fs::create_dir_all(temp.join("sys/class/fc_remote_ports/rport-1:0-0")).unwrap();
        fs::write(
            temp.join("sys/class/fc_remote_ports/rport-1:0-0/port_state"),
            "Online\n",
        )
        .unwrap();
        fs::create_dir_all(temp.join("pids")).unwrap();
        let ctx = Self {
            socket: format!("@/tmp/test-pve-san-capture-{name}-{}", std::process::id()),
            temp,
            mockd: None,
        };
        ctx.script(
            "journalctl",
            &format!("echo '2026-10-22T10:00:00+0000 host kernel: lost {JOURNAL_WWID}'"),
        );
        ctx
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.temp.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn start_mockd(&mut self, maps: &[&str]) {
        let files: Vec<String> = maps.iter().map(|m| format!("show_maps_json/{m}")).collect();
        let child = Command::new(bin("mpath-mockd"))
            .arg("--socket")
            .arg(&self.socket)
            .arg("--test-data-dir")
            .arg(workspace().join("test-data/multipathd"))
            .arg("--file-map")
            .arg(format!("show maps json={}", files.join(",")))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("start mpath-mockd");
        self.mockd = Some(child);
        std::thread::sleep(Duration::from_millis(300));
    }

    /// The capture process, not yet started.
    fn capture(&self, extra: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pve-san-capture"));
        cmd.args(["--scenario", "e2e", "--node-name", "pve001"])
            .arg("--output-dir")
            .arg(self.temp.join("out"))
            .arg("--socket")
            .arg(&self.socket)
            .arg("--pvesh-command")
            .arg(bin("pvesh-mock"))
            .arg("--mpath-query-command")
            .arg(bin("mpath-query"))
            .arg("--journalctl-command")
            .arg(self.temp.join("journalctl"))
            .args(["--lvs-command", "true"])
            .arg("--qemu-pid-dir")
            .arg(self.temp.join("pids"))
            .arg("--sys-root")
            .arg(self.temp.join("sys"))
            .args([
                "--interval",
                "1",
                "--slow-interval",
                "1",
                "--probe-timeout",
                "2",
            ])
            .args(extra)
            .env("PVE_SAN_TEST_DATA_DIR", workspace().join("test-data/pvesh"))
            // The storage configuration of the captured test data is served
            // from the fixture, so the probe does not depend on a file in
            // test-data/.
            .env(
                "PVE_SAN_STORAGE_JSON",
                workspace()
                    .join("libpve-san")
                    .join("tests")
                    .join("fixtures")
                    .join("storage-capture.json"),
            )
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        if !extra.contains(&"--vgs-command") {
            cmd.args(["--vgs-command", "true"]);
        }
        cmd
    }

    fn run_dir(&self) -> PathBuf {
        let mut dirs: Vec<PathBuf> = fs::read_dir(self.temp.join("out"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(dirs.len(), 1, "expected exactly one run dir: {dirs:?}");
        dirs.remove(0)
    }
}

impl Drop for Ctx {
    fn drop(&mut self) {
        if let Some(mut mockd) = self.mockd.take() {
            mockd.kill().ok();
            mockd.wait().ok();
        }
        fs::remove_dir_all(&self.temp).ok();
    }
}

fn wait_for_exit(child: &mut Child, limit: Duration) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > limit {
            child.kill().ok();
            panic!("capture did not exit within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sigint(child: &Child) {
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.id()).unwrap()).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::INT).unwrap();
}

fn run_and_interrupt(cmd: &mut Command, after: Duration) -> ExitStatus {
    let mut child = cmd.spawn().expect("start pve-san-capture");
    std::thread::sleep(after);
    sigint(&child);
    wait_for_exit(&mut child, Duration::from_secs(30))
}

fn json(path: &Path) -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files.extend(files_below(&path));
        } else {
            files.push(path);
        }
    }
    files
}

fn count_files(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |d| d.count())
}

fn assert_absent(run: &Path, needles: &[&str]) {
    for file in files_below(run) {
        let data = fs::read(&file).unwrap();
        let text = String::from_utf8_lossy(&data);
        for needle in needles {
            assert!(
                !text.contains(needle),
                "{needle} found in {}",
                file.display()
            );
        }
    }
}

#[test]
fn settled_run_records_failure_sequence() {
    let mut ctx = Ctx::new("settled");
    ctx.start_mockd(&[
        "all_active_running.json",
        "paths_disappear_failing.json",
        "paths_disappear_failed.json",
        "paths_disappear_failed.json",
        "paths_disappear_failed.json",
        "paths_disappear_failed.json",
        "paths_disappear_failed.json",
    ]);
    let mut child = ctx.capture(&["--stop-when-settled"]).spawn().unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(60));
    assert_eq!(status.code(), Some(0));

    let run = ctx.run_dir();
    for file in [
        "baseline/show_maps_json.json",
        "final/show_maps_json.json",
        "probes.jsonl",
        "summary.txt",
        "events.jsonl",
        "meta.json",
    ] {
        assert!(run.join(file).exists(), "{file} missing");
    }
    assert!(count_files(&run.join("samples/show_maps_json")) >= 3);
    let events = fs::read_to_string(run.join("events.jsonl")).unwrap();
    assert!(
        events
            .lines()
            .map(json_line)
            .any(|e| { e["event"] == "map-queueing" && e["from"] == "67 sec" && e["to"] == "off" }),
        "no 67 sec -> off event in {events}"
    );
    let meta = json(&run.join("meta.json"));
    assert_eq!(meta["stop_reason"], "settled");
    assert_eq!(meta["leak_check"], "passed");
    assert_absent(
        &run,
        &[WWID, "HUAWEI", "customer-test", "team-beta", JOURNAL_WWID],
    );
}

fn json_line(line: &str) -> serde_json::Value {
    serde_json::from_str(line).unwrap()
}

#[test]
fn sigint_writes_summary_and_meta() {
    let mut ctx = Ctx::new("sigint");
    ctx.start_mockd(&["all_active_running.json"]);
    let status = run_and_interrupt(&mut ctx.capture(&[]), Duration::from_secs(3));
    assert_eq!(status.code(), Some(0), "signal: {:?}", status.signal());

    let run = ctx.run_dir();
    assert!(run.join("summary.txt").exists());
    assert_eq!(json(&run.join("meta.json"))["stop_reason"], "signal");
}

#[test]
fn hanging_vgs_is_recorded_not_piled_up() {
    let mut ctx = Ctx::new("hangvgs");
    ctx.start_mockd(&["all_active_running.json"]);
    let pids = ctx.temp.join("vgs.pids");
    let vgs = ctx.script(
        "vgs-hang",
        &format!("echo $$ >> {}\nexec sleep 20", pids.display()),
    );
    let mut cmd = ctx.capture(&["--vgs-command", vgs.to_str().unwrap()]);
    let status = run_and_interrupt(&mut cmd, Duration::from_secs(10));
    assert_eq!(status.code(), Some(0));

    let run = ctx.run_dir();
    let records: Vec<serde_json::Value> = fs::read_to_string(run.join("probes.jsonl"))
        .unwrap()
        .lines()
        .map(json_line)
        .collect();
    let status_of = |wanted: &str| {
        records
            .iter()
            .any(|r| r["source"] == "vgs_pvestatd" && r["status"] == wanted)
    };
    assert!(status_of("timeout"));
    assert!(status_of("still-blocked"));
    assert!(fs::read_to_string(&pids).unwrap().lines().count() <= 2);
    assert!(count_files(&run.join("samples/show_maps_json")) >= 4);
}

#[test]
fn slow_probe_hanging_later_does_not_stall_fast_sampling() {
    let mut ctx = Ctx::new("latehang");
    ctx.start_mockd(&["all_active_running.json"]);
    // The baseline runs `vgs` twice (pvestatd options and JSON); later calls
    // hang, like `vgs` once a map queues I/O.
    let calls = ctx.temp.join("vgs.calls");
    let vgs = ctx.script(
        "vgs-late-hang",
        &format!(
            "echo $$ >> {calls}\n[ $(wc -l < {calls}) -le 2 ] && exit 0\nexec sleep 20",
            calls = calls.display()
        ),
    );
    let mut cmd = ctx.capture(&["--vgs-command", vgs.to_str().unwrap()]);
    let status = run_and_interrupt(&mut cmd, Duration::from_secs(8));
    assert_eq!(status.code(), Some(0));

    let probes = fs::read_to_string(ctx.run_dir().join("probes.jsonl")).unwrap();
    let records: Vec<serde_json::Value> = probes.lines().map(json_line).collect();
    assert!(records
        .iter()
        .any(|r| r["source"] == "vgs_pvestatd" && r["status"] == "timeout"));
    // The first and last entries are the baseline and final snapshots, which
    // run their sources one after the other.
    let fast_starts: Vec<u64> = records
        .iter()
        .filter(|r| r["source"] == "show_maps_json")
        .map(|r| r["start_ms"].as_u64().unwrap())
        .collect();
    let loop_starts = &fast_starts[1..fast_starts.len() - 1];
    let max_gap = loop_starts.windows(2).map(|w| w[1] - w[0]).max().unwrap();
    assert!(max_gap < 1500, "fast sampling stalled for {max_gap} ms");
    // Baseline twice, then one hanging call per vgs source: no pile-up.
    assert_eq!(fs::read_to_string(&calls).unwrap().lines().count(), 4);
}

#[test]
fn kill_pid_end_to_end() {
    let mut ctx = Ctx::new("kill");
    ctx.start_mockd(&["mpatha_active_mpathb_failed.json"]);
    let mut victim = Command::new("sleep").arg("600").spawn().unwrap();
    fs::write(ctx.temp.join("pids/999.pid"), format!("{}\n", victim.id())).unwrap();
    let pid = victim.id().to_string();
    // Reap the victim as soon as it dies, like init reaps a daemon, so its PID
    // disappears instead of lingering as a zombie.
    let reaper = std::thread::spawn(move || victim.wait().unwrap());
    let mut cmd = ctx.capture(&[
        "--kill-pid",
        &pid,
        "--kill-map",
        "mpathb",
        "--kill-when",
        "dead",
    ]);
    let status = run_and_interrupt(&mut cmd, Duration::from_secs(4));
    assert_eq!(status.code(), Some(0));

    let run = ctx.run_dir();
    assert_eq!(json(&run.join("kill.json"))["outcome"], "killed");
    assert_eq!(reaper.join().unwrap().signal(), Some(9));
}

#[test]
fn raw_mode_keeps_values() {
    let mut ctx = Ctx::new("raw");
    ctx.start_mockd(&["all_active_running.json"]);
    let status = run_and_interrupt(&mut ctx.capture(&["--raw"]), Duration::from_secs(2));
    assert_eq!(status.code(), Some(0));

    let run = ctx.run_dir();
    let maps = fs::read_to_string(run.join("baseline/show_maps_json.json")).unwrap();
    assert!(maps.contains(WWID));
    assert_eq!(json(&run.join("meta.json"))["leak_check"], "skipped-raw");
}
