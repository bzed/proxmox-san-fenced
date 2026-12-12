//! Capture replay: feeds captured observation streams into the decision core
//! and answers its `Kill`/`CheckLiveness` actions from the capture's recorded
//! kill timeline.
//!
//! Each run directory of `test-data/captures/` is replayed as the observation
//! stream the daemon would have produced: at `t = 0` the merged multipathd
//! config (`baseline/show_config_local.txt`) and the discovery run
//! (`baseline/pvesh_config_100.json`, `baseline/sys`,
//! `baseline/qemu_100_{pid,stat,cmdline}.txt` and the injected storage
//! definitions), then one `Maps` observation per
//! `samples/show_maps_json/<seq>-<t_ms>.json` at its recorded timestamp.
//!
//! The core's `Kill`/`CheckLiveness` actions are answered from the timeline
//! recorded in `kill.json` ([`replay_capture`]): a `Kill` is reported as
//! delivered, and every `CheckLiveness` is answered with the recorded process
//! state at that poll — `Zombie` from `zombie_ms` on, `Gone` from `gone_ms`
//! on — so the episode is confirmed gone at the first poll past the recorded
//! process death. A run without `kill.json` assumes the kill lands at the
//! next poll (the model in the ERRATA entry for this module); a `Liveness`
//! check and the kill report of the driver are answered the same way.
//!
//! The adapter lives outside `src/fencing/` on purpose: the core tree must
//! stay pure (no I/O, no clocks), so this module is the only bridge between
//! the capture files and the public API of the fencing core.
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use libpve_san::{Discovery, HostPaths, MpathDetector, PveSanClient, QemuProcess, StorageDef};

use crate::config::parse_multipath_config;
use crate::fencing::{
    parse_multipathd_response, Action, CoreOptions, FencingCore, KillOutcome, Liveness, MapConfig,
    MultipathMap, Observation, Transport,
};
use crate::transport_sysfs::fc_rport_timeouts;

/// One observation of a replay, tagged with the time of the poll that
/// produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedObservation {
    /// The time of the poll, in ms since the start of the replay.
    pub t_ms: u64,
    /// The observation fed to the core at `t_ms`.
    pub observation: Observation,
}

/// The observation stream of a capture run: `Config` and `Discovery` at
/// `t = 0`, then one `Maps` observation per sample at its recorded time.
///
/// `storage` holds the storage definitions the discovery resolves the disk
/// configurations against; the captures do not contain a storage
/// configuration, so callers pass the fixture that stands in for it (see the
/// ERRATA entry for this module).
pub fn observations_from_capture(
    run_dir: &Path,
    storage: &[StorageDef],
) -> Result<Vec<TimedObservation>, String> {
    let mut observations: Vec<TimedObservation> = Vec::new();
    observations.push(TimedObservation {
        t_ms: 0,
        observation: Observation::Config(config_from_capture(run_dir)?.0),
    });
    observations.push(TimedObservation {
        t_ms: 0,
        observation: Observation::Discovery(Ok(discovery_from_capture(run_dir, storage)?)),
    });
    for (t_ms, path) in sample_files(run_dir)? {
        observations.push(TimedObservation {
            t_ms,
            observation: Observation::Maps(Ok(maps_from_file(&path)?)),
        });
    }
    Ok(observations)
}

/// The `show maps json` sample files of a run, as `(t_ms, path)` pairs
/// sorted by time.
pub(crate) fn sample_files(run_dir: &Path) -> Result<Vec<(u64, PathBuf)>, String> {
    let dir = run_dir.join("samples").join("show_maps_json");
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
    Ok(samples)
}

/// Feeds the observation stream of a capture run through a fresh core and
/// returns the actions with their timestamps.
///
/// `liveness_at` answers each `CheckLiveness` request with the process state
/// the caller derives at the poll's time; `replay_capture` derives it from the
/// run's recorded `kill.json` timeline.
pub fn replay_observations(
    observations: &[TimedObservation],
    options: CoreOptions,
    liveness_at: impl Fn(u64, &QemuProcess) -> Liveness,
) -> Vec<(u64, Action)> {
    let mut core = FencingCore::new(options);
    let mut actions: Vec<(u64, Action)> = Vec::new();
    for TimedObservation { t_ms, observation } in observations {
        for action in core.step(*t_ms, observation) {
            match &action {
                // The model does not signal anything; the kill is reported as
                // delivered and the liveness checks below confirm it.
                Action::Kill { vmid, process, .. } => {
                    actions.extend(feed(
                        &mut core,
                        *t_ms,
                        &Observation::KillResult {
                            vmid: *vmid,
                            pid: process.pid,
                            outcome: KillOutcome::Sent,
                        },
                    ));
                }
                Action::CheckLiveness { vmid, process } => {
                    actions.extend(feed(
                        &mut core,
                        *t_ms,
                        &Observation::Liveness {
                            vmid: *vmid,
                            pid: process.pid,
                            state: liveness_at(*t_ms, process),
                        },
                    ));
                }
                _ => {}
            }
            actions.push((*t_ms, action));
        }
    }
    actions
}

/// The `Kill`/`CheckLiveness` replay of a capture run: the observation stream
/// of `observations_from_capture` is fed through a fresh core, and the kill
/// actions are answered from the run's recorded `kill.json` timeline (see the
/// module documentation). `storage` holds the storage definitions the
/// discovery resolves the disk configurations against.
pub fn replay_capture(
    run_dir: &Path,
    storage: &[StorageDef],
    options: CoreOptions,
) -> Result<Vec<(u64, Action)>, String> {
    let observations = observations_from_capture(run_dir, storage)?;
    let kill = kill_report(run_dir)?;
    Ok(replay_observations(
        &observations,
        options,
        |t_ms, _process| liveness_state(kill.as_ref(), t_ms),
    ))
}

/// The actions the core returns for one observation, as `(t_ms, action)`
/// pairs.
fn feed(core: &mut FencingCore, t_ms: u64, observation: &Observation) -> Vec<(u64, Action)> {
    core.step(t_ms, observation)
        .into_iter()
        .map(|action| (t_ms, action))
        .collect()
}

/// The recorded process state at time `t_ms` of a killed episode: `Zombie`
/// from `zombie_ms` on, `Gone` from `gone_ms` on. Without a recorded timeline
/// the model assumes the kill lands at the next poll, so the first check is
/// already answered `Gone`.
pub(crate) fn liveness_state(kill: Option<&KillReport>, t_ms: u64) -> Liveness {
    let Some(report) = kill else {
        return Liveness::Gone;
    };
    let Some(gone) = report.gone_ms else {
        return Liveness::Gone;
    };
    if t_ms >= gone {
        Liveness::Gone
    } else if report.zombie_ms.is_some_and(|zombie| t_ms >= zombie) {
        Liveness::Zombie
    } else {
        Liveness::Alive
    }
}

/// The kill timeline recorded in a run's `kill.json`: the time the killed
/// process turned into a zombie and the time it was gone.
pub(crate) struct KillReport {
    /// The time the process became a zombie, when the capture recorded it.
    zombie_ms: Option<u64>,
    /// The time the process was gone, when the capture recorded it.
    gone_ms: Option<u64>,
}

/// The recorded kill timeline of a run; `None` when the capture never killed
/// (no `kill.json`), in which case the model assumes the kill lands at the
/// next poll (see [`liveness_state`]).
pub(crate) fn kill_report(run_dir: &Path) -> Result<Option<KillReport>, String> {
    let path = run_dir.join("kill.json");
    if !path.exists() {
        return Ok(None);
    }
    let report: serde_json::Value =
        serde_json::from_str(&read_str(&path)?).map_err(|e| format!("Bad kill.json: {e}"))?;
    Ok(Some(KillReport {
        zombie_ms: report.get("zombie_ms").and_then(serde_json::Value::as_u64),
        gone_ms: report.get("gone_ms").and_then(serde_json::Value::as_u64),
    }))
}

/// The identity of the first map of a run's first sample: `(name, vendor,
/// product)`, read from the recorded `show maps json` reply.
fn map_identity(run_dir: &Path) -> Result<(String, String, String), String> {
    let dir = run_dir.join("samples").join("show_maps_json");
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

/// The merged multipathd config of the capture's map: the runtime `defaults`
/// of `show config local`, overlaid by the matching `device` entries and the
/// `overrides`, following the same precedence as the daemon's config policy.
///
/// The transport of the map follows the capture: when
/// `baseline/sys/class/fc_remote_ports` has entries (the FCoE lab, real FC
/// transport class sysfs) the map is [`Transport::Fc`] and `path_timeouts`
/// carries the captured rport attributes; otherwise it is an iSCSI lab map
/// ([`Transport::Iscsi`], no runtime timeouts: the iSCSI captures have no
/// `class/iscsi_*` attributes, see `ERRATA.md`). Captures flatten
/// `block/<dm>/slaves/*`, so the transport cannot be derived from the slave
/// symlinks as the daemon does. Returns the merged per-map config together
/// with the raw `show config local` reply text (the replay records it
/// verbatim).
pub(crate) fn config_from_capture(
    run_dir: &Path,
) -> Result<(BTreeMap<String, MapConfig>, String), String> {
    let runtime_text = read_str(&run_dir.join("baseline").join("show_config_local.txt"))?;
    let runtime = parse_multipath_config(&runtime_text);
    let (name, vendor, product) = map_identity(run_dir)?;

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

    let rports_dir = run_dir
        .join("baseline")
        .join("sys")
        .join("class")
        .join("fc_remote_ports");
    let mut rports: Vec<String> = std::fs::read_dir(&rports_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    rports.sort();
    let (transport, path_timeouts) = if rports.is_empty() {
        (Transport::Iscsi, Vec::new())
    } else {
        let class_root = run_dir.join("baseline").join("sys").join("class");
        (
            Transport::Fc,
            rports
                .iter()
                .map(|rport| fc_rport_timeouts(&class_root, rport))
                .collect(),
        )
    };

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
            transport,
            path_timeouts,
        },
    );
    Ok((configs, runtime_text))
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

/// Runs the real discovery over the capture's baseline files: the VM config
/// (written as the local `.conf` file the discovery reads, the parser accepts
/// the recorded JSON verbatim), the QEMU pid/stat/cmdline and the lab sysfs
/// tree, with the injected storage definitions in place of the (uncaptured)
/// storage configuration.
///
/// The discovery runs in the local-files mode of `PveSanClient`, pointed at
/// the scratch tree by `PVE_SAN_TEST_DATA_DIR`; the environment mutation is
/// serialised by [`ENV_LOCK`], the process environment is process-wide.
pub(crate) fn discovery_from_capture(
    run_dir: &Path,
    storage: &[StorageDef],
) -> Result<Discovery, String> {
    // The guard removes the directory when the discovery returns.
    let scratch_guard =
        ScratchDir::create(run_dir.file_name().unwrap().to_string_lossy().as_ref())?;
    let scratch = scratch_guard.0.as_path();
    let qemu_dir = scratch.join("pve").join("local").join("qemu-server");
    let proc_root = scratch.join("proc");
    let pid_dir = scratch.join("pids");
    std::fs::create_dir_all(&qemu_dir)
        .map_err(|e| format!("Failed to create {qemu_dir:?}: {e}"))?;
    std::fs::create_dir_all(&proc_root)
        .map_err(|e| format!("Failed to create {proc_root:?}: {e}"))?;
    std::fs::create_dir_all(&pid_dir).map_err(|e| format!("Failed to create {pid_dir:?}: {e}"))?;

    // The pvesh config of the VM, written as the local conf file the
    // discovery reads; the capture recorded it as JSON, which the parser
    // accepts verbatim.
    let config_json = read_str(&run_dir.join("baseline").join("pvesh_config_100.json"))?;
    std::fs::write(qemu_dir.join("100.conf"), config_json)
        .map_err(|e| format!("Failed to write the VM config: {e}"))?;

    // The QEMU process identity: the pid file plus the recorded
    // /proc/<pid>/stat and cmdline.
    let pid_text = read_str(&run_dir.join("baseline").join("qemu_100_pid.txt"))?;
    let pid: u32 = pid_text
        .trim()
        .parse()
        .map_err(|e| format!("Bad pid in the capture: {e}"))?;
    std::fs::write(pid_dir.join("100.pid"), pid_text)
        .map_err(|e| format!("Failed to write the pid file: {e}"))?;
    let proc_pid_dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&proc_pid_dir)
        .map_err(|e| format!("Failed to create {proc_pid_dir:?}: {e}"))?;
    let stat = read_str(&run_dir.join("baseline").join("qemu_100_stat.txt"))?;
    std::fs::write(proc_pid_dir.join("stat"), stat)
        .map_err(|e| format!("Failed to write the stat file: {e}"))?;
    let cmdline = read_bytes(&run_dir.join("baseline").join("qemu_100_cmdline.txt"))?;
    std::fs::write(proc_pid_dir.join("cmdline"), cmdline)
        .map_err(|e| format!("Failed to write the cmdline file: {e}"))?;

    let _env = ENV_LOCK
        .lock()
        .map_err(|e| format!("Env lock poisoned: {e}"))?;
    let _guard = EnvGuard::new(&["PVE_SAN_TEST_DATA_DIR"]);
    std::env::set_var("PVE_SAN_TEST_DATA_DIR", scratch.join("pvesh"));

    let client = PveSanClient::with_node("pve001")
        .map_err(|e| format!("Failed to build the PVE SAN client: {e}"))?;
    let paths = HostPaths {
        sys_root: run_dir.join("baseline").join("sys"),
        proc_root,
        dev_root: scratch.join("dev"),
        qemu_pid_dir: pid_dir,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Failed to build the runtime: {e}"))?;
    rt.block_on(client.discover_with_storages(&MpathDetector::new(), &paths, storage))
        .map_err(|e| format!("Discovery failed: {e}"))
}

/// A fresh scratch directory for one discovery run, in the system temporary
/// directory (never below the workspace or `$HOME`); it is removed when the
/// value is dropped.
///
/// The name carries the process ID and a per-process counter: concurrent runs
/// over the same capture (parallel tests, or several test binaries) must
/// never share a directory, because each run starts from an empty one and
/// removes it when it is done.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create(name: &str) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pve-san-capture-replay-{}-{n}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create {dir:?}: {e}"))?;
        Ok(Self(dir))
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Reads a capture file, mapping read errors to a plain string.
fn read_str(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))
}

/// Reads a capture file as raw bytes, mapping read errors to a plain string.
fn read_bytes(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("Failed to read {}: {e}", path.display()))
}

/// Serialises the replays that mutate the process environment: every
/// discovery run needs its own `PVE_SAN_TEST_DATA_DIR` and the environment is
/// process-wide.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Restores the environment variables of a discovery run when it finishes;
/// the saved values are removed (not restored to unset) to keep the
/// environment of the caller unchanged.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::testutil::{discovery_100, opts, reply};
    use crate::fencing::PathTimeouts;

    /// The recorded timeline of the `20261207T184923Z-all-paths-kill-off`
    /// run: the process was killed at 96_405 ms and gone at 96_938 ms.
    fn recorded_kill() -> KillReport {
        KillReport {
            zombie_ms: Some(96_405),
            gone_ms: Some(96_938),
        }
    }

    fn capture_run(set: &str, run: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test-data")
            .join("captures")
            .join(set)
            .join(run)
    }

    #[test]
    fn fcoe_capture_converts_to_fc_with_the_captured_rport_timeouts() {
        let run = capture_run(
            "fcoe-lab-2026-12-11",
            "20261211T174609Z-fenced-pr1-all-paths-kill-off",
        );
        let (configs, _) = config_from_capture(&run).unwrap();
        let config = &configs["mpatha"];
        assert_eq!(config.transport, Transport::Fc);
        assert_eq!(
            config.path_timeouts,
            ["rport-6:0-0", "rport-7:0-0"]
                .iter()
                .map(|rport| PathTimeouts::FcRport {
                    rport: (*rport).to_string(),
                    port_state: Some("Online".to_string()),
                    dev_loss_tmo: Some("81".to_string()),
                    fast_io_fail_tmo: Some("5".to_string()),
                })
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn iscsi_capture_converts_to_iscsi_without_timeouts() {
        let run = capture_run(
            "iscsi-lab-2026-12-09",
            "20261209T084737Z-fenced-all-paths-kill-off",
        );
        let (configs, _) = config_from_capture(&run).unwrap();
        let config = &configs["mpatha"];
        assert_eq!(config.transport, Transport::Iscsi);
        assert_eq!(config.path_timeouts, Vec::new());
    }

    #[test]
    fn liveness_state_reports_zombie_before_gone() {
        let report = recorded_kill();
        // Without a recorded timeline the model assumes the kill lands at
        // the next poll, so the first check is already answered `Gone`.
        assert_eq!(liveness_state(None, 0), Liveness::Gone);
        // Before the recorded kill the process is still alive.
        assert_eq!(liveness_state(Some(&report), 96_404), Liveness::Alive);
        // From the zombie until the process is gone: `Zombie`.
        assert_eq!(liveness_state(Some(&report), 96_405), Liveness::Zombie);
        assert_eq!(liveness_state(Some(&report), 96_937), Liveness::Zombie);
        // From the recorded death on: `Gone`.
        assert_eq!(liveness_state(Some(&report), 96_938), Liveness::Gone);
    }

    #[test]
    fn replay_answers_kill_and_checkliveness_from_the_timeline() {
        // Discovery of VM 100 on mpatha, then the map stays dead: the kill
        // fires at the 6th dead poll (30_000), and the checks of the killed
        // episode are answered at the polls that follow.
        let mut observations = vec![TimedObservation {
            t_ms: 0,
            observation: Observation::Discovery(Ok(discovery_100())),
        }];
        for t_ms in [
            5_000, 10_000, 15_000, 20_000, 25_000, 30_000, 35_000, 40_000, 45_000, 50_000,
        ] {
            observations.push(TimedObservation {
                t_ms,
                observation: Observation::Maps(Ok(reply("mpatha"))),
            });
        }

        // Every check is answered `Gone` at its first poll: the episode is
        // confirmed at the next poll (35_000).
        let actions = replay_observations(&observations, opts(), |_, _| Liveness::Gone);
        let kills: Vec<u64> = actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(kills, vec![30_000]);
        assert!(
            actions
                .iter()
                .any(|(t, action)| *t == 35_000 && matches!(action, Action::CheckLiveness { .. })),
            "the killed episode is checked at the next poll: {actions:?}"
        );
        assert!(
            actions.iter().any(|(t, action)| *t == 35_000
                && matches!(
                    action,
                    Action::SetIssue {
                        level: crate::fencing::IssueLevel::Critical,
                        ..
                    }
                )),
            "the fenced map reports its issue: {actions:?}"
        );
        assert!(
            !actions
                .iter()
                .any(|(_, action)| matches!(action, Action::Escalate(_))),
            "no escalation: {actions:?}"
        );

        // The checks of a zombie window keep the episode pinned until the
        // recorded death: the states fed by the caller decide when the
        // episode is confirmed (40_000, past `gone_ms`).
        let report = KillReport {
            zombie_ms: Some(35_000),
            gone_ms: Some(40_000),
        };
        let zombie_actions = replay_observations(&observations, opts(), |t_ms, _process| {
            liveness_state(Some(&report), t_ms)
        });
        let zombie_kills: Vec<u64> = zombie_actions
            .iter()
            .filter(|(_, action)| matches!(action, Action::Kill { .. }))
            .map(|(t, _)| *t)
            .collect();
        assert_eq!(zombie_kills, vec![30_000]);
        assert!(
            zombie_actions
                .iter()
                .any(|(t, action)| *t == 35_000 && matches!(action, Action::CheckLiveness { .. })),
            "the episode keeps being checked in the zombie window: {zombie_actions:?}"
        );
        assert!(
            zombie_actions.iter().any(|(t, action)| *t == 40_000
                && matches!(
                    action,
                    Action::SetIssue {
                        level: crate::fencing::IssueLevel::Critical,
                        ..
                    }
                )),
            "the episode is confirmed past the recorded death: {zombie_actions:?}"
        );
        assert!(
            !zombie_actions
                .iter()
                .any(|(_, action)| matches!(action, Action::Escalate(_))),
            "no escalation while the episode is still pinned: {zombie_actions:?}"
        );
    }
}
