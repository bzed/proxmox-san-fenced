//! Replay of the recorded iSCSI lab captures through the decision core.
//!
//! Every run of `test-data/captures/iscsi-lab-2026-12-07/` is replayed as
//! the observation stream the daemon would have produced: at `t = 0` the
//! merged multipathd config (`baseline/show_config_local.txt`) and the
//! discovery run (`baseline/pvesh_config_100.json`, `baseline/sys`,
//! `baseline/qemu_100_{pid,stat,cmdline}.txt` and the storage fixture),
//! then one `Maps` observation per `samples/show_maps_json/<seq>-<t_ms>.json`
//! at its recorded timestamp. The driver's `Kill`/`CheckLiveness` actions are
//! answered from the recorded kill timeline in `kill.json`: the pinned
//! instance is reported `Gone` from `gone_ms` on, or — when the capture has
//! no `kill.json` — at the next poll (the model assumes the kill lands one
//! poll later; see the ERRATA entry for this file).
//!
//! The replay helpers live outside `src/fencing/` on purpose: the core tree
//! must stay pure (no I/O, no clocks), so this is test code over the public
//! API of the fencing core and of `libpve_san`.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use libpve_san::{Discovery, HostPaths, MpathDetector, PveSanClient, QemuProcess};
use pve_san_fenced::config::parse_multipath_config;
use pve_san_fenced::fencing::{
    parse_multipathd_response, Action, CoreOptions, FencingCore, Liveness, MapConfig, MultipathMap,
    Observation,
};

/// The workspace root (the directory of this crate's `Cargo.toml`).
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The recorded capture runs.
fn captures_root() -> PathBuf {
    workspace_root()
        .join("test-data")
        .join("captures")
        .join("iscsi-lab-2026-12-07")
}

/// One capture run directory.
fn run_dir(name: &str) -> PathBuf {
    captures_root().join(name)
}

/// A scratch directory under the workspace `target/` (never `$HOME`).
fn scratch_dir(name: &str) -> PathBuf {
    let dir = workspace_root()
        .join("target")
        .join("capture-replay")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Serialises the tests that mutate process environment variables: every
/// discovery run needs its own `PVE_SAN_TEST_DATA_DIR`/`PVE_SAN_STORAGE_CFG`
/// and the environment is process-wide.
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    saved: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn new(keys: &[&str]) -> Self {
        let saved = keys
            .iter()
            .map(|key| (key.to_string(), std::env::var(key).ok()))
            .collect();
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, val) in &self.saved {
            match val {
                Some(val) => std::env::set_var(key, val),
                None => std::env::remove_var(key),
            }
        }
    }
}

/// Reads a capture file, mapping read errors to a test failure string.
fn read_str(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))
}

/// Runs the real discovery over the capture's baseline files: the VM config
/// (written as the local `.conf` file the discovery reads, the parser accepts
/// the recorded JSON verbatim), the QEMU pid/stat/cmdline and the lab sysfs
/// tree, with the storage fixture in place of the (uncaptured) storage
/// configuration.
fn discovery(run: &Path) -> Result<Discovery, String> {
    let scratch = scratch_dir(run.file_name().unwrap().to_string_lossy().as_ref());
    let qemu_dir = scratch.join("pve").join("local").join("qemu-server");
    let proc_root = scratch.join("proc");
    let pid_dir = scratch.join("pids");
    std::fs::create_dir_all(&qemu_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::create_dir_all(&pid_dir).unwrap();

    // The pvesh config of the VM, written as the local conf file the
    // discovery reads; the capture recorded it as JSON, which the parser
    // accepts verbatim.
    let config_json = read_str(&run.join("baseline").join("pvesh_config_100.json"))?;
    std::fs::write(qemu_dir.join("100.conf"), config_json).unwrap();

    // The QEMU process identity: the pid file plus the recorded
    // /proc/<pid>/stat and cmdline.
    let pid_text = read_str(&run.join("baseline").join("qemu_100_pid.txt"))?;
    let pid: u32 = pid_text
        .trim()
        .parse()
        .map_err(|e| format!("Bad pid in the capture: {e}"))?;
    std::fs::write(pid_dir.join("100.pid"), pid_text).unwrap();
    let proc_pid_dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&proc_pid_dir).unwrap();
    let stat = read_str(&run.join("baseline").join("qemu_100_stat.txt"))?;
    std::fs::write(proc_pid_dir.join("stat"), stat).unwrap();
    let cmdline = std::fs::read(run.join("baseline").join("qemu_100_cmdline.txt"))
        .map_err(|e| format!("Failed to read the cmdline: {e}"))?;
    std::fs::write(proc_pid_dir.join("cmdline"), cmdline).unwrap();

    // The storage configuration is not captured; the lab fixture stands in.
    let _env = ENV_LOCK.lock().unwrap();
    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR", "PVE_SAN_STORAGE_CFG"]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", scratch.join("pvesh"));
    std::env::set_var(
        "PVE_SAN_STORAGE_CFG",
        workspace_root()
            .join("tests")
            .join("fixtures")
            .join("iscsi-lab-storage.cfg"),
    );

    let client = PveSanClient::with_node("pve001").unwrap();
    let paths = HostPaths {
        sys_root: run.join("baseline").join("sys"),
        proc_root,
        dev_root: scratch.join("dev"),
        qemu_pid_dir: pid_dir,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to build the runtime: {e}"))?;
    rt.block_on(client.discover(&MpathDetector::new(), &paths))
        .map_err(|e| format!("Discovery failed: {e}"))
}

/// The `queue_without_daemon` value of the runtime config text (`"yes"`/`"no"`
/// in the `defaults` block), `None` when not present.
fn queue_without_daemon(text: &str) -> Option<bool> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line
            .strip_prefix("queue_without_daemon")
            .map(str::trim)
            .and_then(|rest| rest.split_whitespace().next())
        {
            return match value.trim_matches('"').to_ascii_lowercase().as_str() {
                "yes" | "true" | "1" => Some(true),
                "no" | "false" | "0" => Some(false),
                _ => None,
            };
        }
    }
    None
}

/// The merged multipathd config of the capture's map: the runtime `defaults`
/// of `show config local`, overlaid by the matching `device` entries and the
/// `overrides`, following the same precedence as the daemon's config policy.
fn config_from_capture(run: &Path) -> Result<BTreeMap<String, MapConfig>, String> {
    let runtime_text = read_str(&run.join("baseline").join("show_config_local.txt"))?;
    let runtime = parse_multipath_config(&runtime_text);
    let (name, vendor, product) = map_identity(run)?;

    let mut merged = runtime.defaults.clone();
    for device in &runtime.devices {
        let vendor_match = match &device.vendor {
            Some(pattern) => regex::Regex::new(pattern)
                .map_err(|e| format!("Bad vendor pattern {pattern}: {e}"))?
                .is_match(&vendor),
            None => true,
        };
        let product_match = match &device.product {
            Some(pattern) => regex::Regex::new(pattern)
                .map_err(|e| format!("Bad product pattern {pattern}: {e}"))?
                .is_match(&product),
            None => true,
        };
        if vendor_match && product_match {
            if device.dev_loss_tmo.is_some() {
                merged.dev_loss_tmo = device.dev_loss_tmo.clone();
            }
            if device.no_path_retry.is_some() {
                merged.no_path_retry = device.no_path_retry.clone();
            }
            if device.fast_io_fail_tmo.is_some() {
                merged.fast_io_fail_tmo = device.fast_io_fail_tmo.clone();
            }
            if device.polling_interval.is_some() {
                merged.polling_interval = device.polling_interval;
            }
        }
    }
    if runtime.overrides.dev_loss_tmo.is_some() {
        merged.dev_loss_tmo = runtime.overrides.dev_loss_tmo.clone();
    }
    if runtime.overrides.no_path_retry.is_some() {
        merged.no_path_retry = runtime.overrides.no_path_retry.clone();
    }
    if runtime.overrides.fast_io_fail_tmo.is_some() {
        merged.fast_io_fail_tmo = runtime.overrides.fast_io_fail_tmo.clone();
    }
    if runtime.overrides.polling_interval.is_some() {
        merged.polling_interval = runtime.overrides.polling_interval;
    }

    let mut configs = BTreeMap::new();
    configs.insert(
        name.clone(),
        MapConfig {
            name,
            no_path_retry: merged.no_path_retry,
            polling_interval_s: merged.polling_interval,
            dev_loss_tmo: merged.dev_loss_tmo,
            fast_io_fail_tmo: merged.fast_io_fail_tmo,
            queue_without_daemon: queue_without_daemon(&runtime_text),
            // The iSCSI lab map: multipathd ignores dev_loss_tmo there, and
            // the config policy exempts iSCSI maps from it.
            transport: pve_san_fenced::fencing::Transport::Iscsi,
        },
    );
    Ok(configs)
}

/// The identity of the first map of a run's first sample: `(name, vendor,
/// product)`, read from the recorded `show maps json` reply (the map fields
/// of the parsed model are private, the test reads the recorded JSON).
fn map_identity(run: &Path) -> Result<(String, String, String), String> {
    let dir = run.join("samples").join("show_maps_json");
    let first = std::fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name())
        .filter(|name| name.to_string_lossy().ends_with(".json"))
        .min()
        .ok_or_else(|| format!("No samples in {}", dir.display()))?;
    let text = read_str(&dir.join(&first))?;
    let reply: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| format!("Failed to parse {}: {e}", dir.join(&first).display()))?;
    let map = reply
        .get("maps")
        .and_then(serde_json::Value::as_array)
        .and_then(|maps| maps.first())
        .ok_or_else(|| format!("{} has no maps", dir.join(&first).display()))?;
    let string = |key: &str| {
        map.get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok((string("name"), string("vend"), string("prod")))
}

/// One `show maps json` sample file, parsed.
fn maps_from_file(path: &Path) -> Result<Vec<MultipathMap>, String> {
    let text = read_str(path)?;
    parse_multipathd_response(&text).ok_or_else(|| format!("Failed to parse {}", path.display()))
}

/// The recorded kill timeline of a run; `None` when the capture never killed
/// (no `kill.json`), in which case the model assumes the kill lands at the
/// next poll (see the module docs).
fn kill_report(run: &Path) -> Result<Option<KillReport>, String> {
    let path = run.join("kill.json");
    if !path.exists() {
        return Ok(None);
    }
    let report: serde_json::Value =
        serde_json::from_str(&read_str(&path)?).map_err(|e| format!("Bad kill.json: {e}"))?;
    Ok(Some(KillReport {
        gone_ms: report.get("gone_ms").and_then(serde_json::Value::as_u64),
    }))
}

/// The recorded kill timeline of a run: the process is reported `Gone` from
/// `gone_ms` on.
struct KillReport {
    /// The time the process was gone, when the capture recorded it.
    gone_ms: Option<u64>,
}

/// Feeds the observation stream of a capture run to a fresh core and returns
/// the `Kill`/`Escalate` actions with their timestamps. The driver feedback
/// the capture recorded (`kill.json`) answers the pending kill: the pinned
/// instance is reported `Gone` from `gone_ms` on, or at the next poll when
/// the capture has no `kill.json` (the model assumes the kill lands one poll
/// later).
fn replay(run: &Path, options: CoreOptions) -> Result<Vec<(u64, Action)>, String> {
    let observations = observations_from_capture(run)?;
    let kill = kill_report(run)?;
    let mut core = FencingCore::new(options);
    // The pending kill: (vmid, pid, the recorded gone time). `None` gone time:
    // the capture has no kill.json, so the kill lands at the next poll.
    let mut pending: Option<(u64, u32, Option<u64>)> = None;
    let mut actions: Vec<(u64, Action)> = Vec::new();
    for (t_ms, observation) in observations {
        if let Some((vmid, pid, gone_ms)) = pending {
            if gone_ms.is_none_or(|gone| t_ms >= gone) {
                let liveness = Observation::Liveness {
                    vmid,
                    pid,
                    state: Liveness::Gone,
                };
                for action in core.step(t_ms, &liveness) {
                    actions.push((t_ms, action));
                }
                pending = None;
            }
        }
        for action in core.step(t_ms, &observation) {
            if let Action::Kill { vmid, process, .. } = &action {
                pending = Some((
                    *vmid,
                    process.pid,
                    kill.as_ref().and_then(|report| report.gone_ms),
                ));
            }
            actions.push((t_ms, action));
        }
    }
    Ok(actions)
}

/// The `Kill`/`Escalate` actions of a replay, as (time, action) pairs.
fn fencing_actions(replay: &[(u64, Action)]) -> Vec<(u64, Action)> {
    replay
        .iter()
        .filter(|(_, action)| matches!(action, Action::Kill { .. } | Action::Escalate(_)))
        .cloned()
        .collect()
}

/// The observation stream of a capture run: `Config` and `Discovery` at
/// `t = 0`, then one `Maps` observation per sample at its recorded time.
fn observations_from_capture(run: &Path) -> Result<Vec<(u64, Observation)>, String> {
    let mut observations: Vec<(u64, Observation)> = Vec::new();
    observations.push((0, Observation::Config(config_from_capture(run)?)));
    observations.push((0, Observation::Discovery(Ok(discovery(run)?))));
    let dir = run.join("samples").join("show_maps_json");
    let mut samples: Vec<(u64, PathBuf)> = std::fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read {}: {e}", dir.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .map(|path| {
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let t_ms: u64 = name
                .rsplit_once('-')
                .map(|(_, t)| t.parse().unwrap_or(0))
                .unwrap_or(0);
            (t_ms, path)
        })
        .collect();
    samples.sort_by_key(|(t_ms, _)| *t_ms);
    for (t_ms, path) in samples {
        observations.push((t_ms, Observation::Maps(Ok(maps_from_file(&path)?))));
    }
    Ok(observations)
}

/// The options of the replayed runs: one poll per second in the captures, a
/// kill after 6 dead polls, a 5 s margin past the queueing release and a 30 s
/// kill timeout (the recorded kill timelines fit the margin).
fn opts() -> CoreOptions {
    CoreOptions {
        poll_interval_ms: 5_000,
        max_failures: 6,
        kill_margin_ms: 5_000,
        kill_timeout_ms: 30_000,
    }
}

/// The `Kill`/`Escalate` actions of one run.
fn replay_run(name: &str) -> Vec<(u64, Action)> {
    fencing_actions(&replay(&run_dir(name), opts()).unwrap())
}

#[test]
fn all_paths_recover_no_action() {
    // The map stays alive throughout: no debounce, no kill, no escalation.
    assert_eq!(replay_run("20261207T184735Z-all-paths-recover"), vec![]);
}

#[test]
fn all_paths_kill_off_kills_after_margin() {
    // Dead from the first sample (35_403, "1 sec" countdown); the queueing
    // releases at 96_404 ("off"), the kill fires at the first poll past the
    // 5 s margin: 101_404. The capture recorded the kill at 96_405 and the
    // process gone at 96_938, so the replay's liveness feedback lands at the
    // next poll (106_404).
    let actions = replay_run("20261207T184923Z-all-paths-kill-off");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![101_404]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn fail_all_paths_kills_after_debounce() {
    // Dead with "off" from the first dead sample (35_711): the kill fires at
    // the 6th dead poll, 40_711; no kill.json, so the feedback lands at the
    // next poll (45_711).
    let actions = replay_run("20261207T190022Z-fail-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![40_711]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn queue_kill_dead_escalates() {
    // Dead from the first sample (35_439) with the queueing "on" (forever):
    // the SysRq reset fires at the 6th dead poll, 40_440; no kill.
    let actions = replay_run("20261207T185605Z-queue-kill-dead");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Escalate(_)))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![40_440]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Kill { .. })),
        "no kill: {actions:?}"
    );
}

#[test]
fn unset_all_paths_kills() {
    // Dead from the first dead sample (35_905) with the queueing "-" and the
    // feature "0" (I/O released): the kill fires at the 7th dead poll, 41_904
    // (the 6th poll lands 1 ms short of the release + margin).
    let actions = replay_run("20261207T190544Z-unset-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![41_904]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn single_path_no_action() {
    // One path stays active throughout: never dead, no action.
    assert_eq!(replay_run("20261207T184548Z-single-path"), vec![]);
}

#[test]
fn paths_sequential_no_action() {
    // 16 dead polls (52_875 to 67_875) with the countdown "61 sec" down to
    // "55 sec": the map recovers before the config deadline (12 * 5 s + 5 s
    // margin = 65 s past 52_875), so the kill never fires.
    assert_eq!(replay_run("20261207T190225Z-paths-sequential"), vec![]);
}

#[test]
fn short_timeouts_fail_all_paths_kills() {
    // Dead with "off" from the first dead sample (26_475): the kill fires at
    // the 6th dead poll, 31_475.
    let actions = replay_run("20261207T203211Z-short-timeouts-fail-all-paths");
    assert_eq!(
        actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect::<Vec<_>>(),
        vec![31_475]
    );
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}

#[test]
fn fc_pathless_and_expired_maps_kill() {
    // The synthetic sequence from the FC probe data, 5 s apart, each state
    // repeated until the debounce passes, VM 100 protected on mpatha:
    //   ok(0)        alive, "15 chk" countdown
    //   failing(5)   dead, "67 sec" countdown  -> dead poll 1
    //   failing(10)  dead, "66 sec"           -> dead poll 2, no kill
    //   failed(15)   dead, "off"              -> dead poll 3, release observed
    //   failed(20)   dead poll 4
    //   failed(25)   dead poll 5
    //   failed(30)   dead poll 6: the 5 s margin past 15_000 passed and the
    //                debounce passed -> kill at 30_000
    //   back(35)     active again: the fenced map re-arms
    let dir = workspace_root()
        .join("test-data")
        .join("multipathd")
        .join("show_maps_json");
    let sequence = [
        ("paths_disappear_ok.json", 0),
        ("paths_disappear_failing.json", 5_000),
        ("paths_disappear_failing.json", 10_000),
        ("paths_disappear_failed.json", 15_000),
        ("paths_disappear_failed.json", 20_000),
        ("paths_disappear_failed.json", 25_000),
        ("paths_disappear_failed.json", 30_000),
        ("paths_disappear_back.json", 35_000),
    ];
    let mut observations: Vec<(u64, Observation)> = Vec::new();
    observations.push((
        0,
        Observation::Discovery(Ok(Discovery {
            vms: vec![libpve_san::ProtectedVm {
                vmid: 100,
                name: "test-vm-001".to_string(),
                maps: ["mpatha".to_string()].into_iter().collect(),
                process: QemuProcess {
                    pid: 49687,
                    start_time: 375_344,
                },
            }],
            warnings: Vec::new(),
        })),
    ));
    for (file, t_ms) in sequence {
        let maps = maps_from_file(&dir.join(file)).expect("sample file parses");
        observations.push((t_ms, Observation::Maps(Ok(maps))));
    }

    let mut core = FencingCore::new(opts());
    let mut pending: Option<(u64, u32)> = None;
    let mut actions: Vec<(u64, Action)> = Vec::new();
    for (t_ms, observation) in observations {
        // No kill.json: the model assumes the kill lands at the next poll.
        if let Some((vmid, pid)) = pending {
            let liveness = Observation::Liveness {
                vmid,
                pid,
                state: Liveness::Gone,
            };
            for action in core.step(t_ms, &liveness) {
                actions.push((t_ms, action));
            }
            pending = None;
        }
        for action in core.step(t_ms, &observation) {
            if let Action::Kill { vmid, process, .. } = &action {
                pending = Some((*vmid, process.pid));
            }
            actions.push((t_ms, action));
        }
    }

    let kills: Vec<u64> = actions
        .iter()
        .filter(|(_, action)| matches!(action, Action::Kill { .. }))
        .map(|(t, _)| *t)
        .collect();
    assert_eq!(kills, vec![30_000]);
    assert!(
        !actions
            .iter()
            .any(|(_, action)| matches!(action, Action::Escalate(_))),
        "no escalation: {actions:?}"
    );
}
