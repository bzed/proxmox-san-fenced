//! The capture loop: baseline, fast and slow sampling, final snapshot.
//!
//! Order matters for anonymization: every completed output of a snapshot is
//! harvested for identifying values before anything of it is written.

mod finish;
mod slow;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::watch;
use tokio::time::MissedTickBehavior;

use crate::anonymize::{
    harvest_lvm, harvest_maps, harvest_nodes, harvest_pvesh_qemu, harvest_san_query,
    harvest_storage, harvest_sysfs_files, harvest_vm_config, Anonymizer, ValueKind,
};
use crate::cli::Cli;
use crate::events::{EventDeriver, TimedEvent};
use crate::kill::{KillAction, KillConfig, KillController};
use crate::maps::{is_dead, is_settled, parse_maps};
use crate::output::RunDir;
use crate::probe::{ProbeOutcome, ProbeOutput, ProbeRecord, ProbeRunner};
use crate::render::render;
use crate::sources::{
    baseline_sources, fast_sources, journal_sources, read_qemu_pids, slow_sources, Source,
};

/// How a finished run ended; `main` maps it to the exit code.
pub(crate) enum RunResult {
    Clean,
    LeakDetected,
}

type Executed = (Source, ProbeRecord, ProbeOutcome);

struct Recorder<'a> {
    cli: &'a Cli,
    run: RunDir,
    anon: Anonymizer,
    runner: ProbeRunner,
    deriver: EventDeriver,
    events: Vec<TimedEvent>,
    kill: Option<KillController>,
    start: Instant,
    seqs: HashMap<String, u64>,
    stop: watch::Receiver<bool>,
    /// Whether a pending stop request cuts a source list short.
    stoppable: bool,
    versions: HashMap<String, String>,
    seen_failure: bool,
    settled_since: Option<u64>,
}

fn stdout_of(outcome: &ProbeOutcome) -> Option<&[u8]> {
    match outcome {
        ProbeOutcome::Completed(ProbeOutput::Command { stdout, .. }) => Some(stdout),
        ProbeOutcome::Completed(ProbeOutput::Files(_))
        | ProbeOutcome::TimedOut
        | ProbeOutcome::StillBlocked { .. }
        | ProbeOutcome::SpawnFailed(_) => None,
    }
}

fn files_of(outcome: &ProbeOutcome) -> &[(PathBuf, Result<Vec<u8>, String>)] {
    match outcome {
        ProbeOutcome::Completed(ProbeOutput::Files(files)) => files,
        ProbeOutcome::Completed(ProbeOutput::Command { .. })
        | ProbeOutcome::TimedOut
        | ProbeOutcome::StillBlocked { .. }
        | ProbeOutcome::SpawnFailed(_) => &[],
    }
}

/// Process state letter of a `/proc/<pid>/stat` content.
fn proc_state(stat: &[u8]) -> Option<char> {
    let text = String::from_utf8_lossy(stat);
    text.rsplit_once(')')?.1.trim_start().chars().next()
}

impl Recorder<'_> {
    fn t_ms(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn push_events(&mut self, new: Vec<TimedEvent>) -> io::Result<()> {
        for event in new {
            self.run
                .append_jsonl(&mut self.anon, "events.jsonl", &event)?;
            self.events.push(event);
        }
        Ok(())
    }

    /// Run `sources` one after the other, recording every probe.
    async fn execute(&mut self, sources: Vec<Source>) -> io::Result<Vec<Executed>> {
        let mut results = Vec::new();
        for source in sources {
            if self.stoppable && *self.stop.borrow() {
                break;
            }
            let seq = self
                .seqs
                .entry(source.name.clone())
                .and_modify(|seq| *seq += 1)
                .or_insert(0);
            let (record, outcome) = self
                .runner
                .run(&source.name, *seq, source.spec.clone())
                .await;
            self.record_probe(&record)?;
            results.push((source, record, outcome));
        }
        Ok(results)
    }

    /// Append one line to `probes.jsonl` and derive the probe events.
    fn record_probe(&mut self, record: &ProbeRecord) -> io::Result<()> {
        self.seqs.insert(record.source.clone(), record.seq);
        self.run
            .append_jsonl(&mut self.anon, "probes.jsonl", record)?;
        let probe_events = self.deriver.on_probe(record);
        self.push_events(probe_events)
    }

    fn harvest(&mut self, source: &Source, outcome: &ProbeOutcome) {
        let stdout = stdout_of(outcome).unwrap_or_default();
        let anon = &mut self.anon;
        match source.name.as_str() {
            "show_maps_json" => harvest_maps(anon, stdout),
            "pvesh_nodes" => harvest_nodes(anon, stdout),
            "pvesh_qemu" => harvest_pvesh_qemu(anon, stdout),
            "pvesh_storage" => harvest_storage(anon, stdout),
            "vgs_json" | "lvs_json" => harvest_lvm(anon, stdout),
            "pve_san_query" => harvest_san_query(anon, stdout),
            "sys" => {
                let files: Vec<(PathBuf, Vec<u8>)> = files_of(outcome)
                    .iter()
                    .filter_map(|(path, content)| Some((path.clone(), content.clone().ok()?)))
                    .collect();
                harvest_sysfs_files(anon, &files);
            }
            name if name.starts_with("pvesh_config_") => harvest_vm_config(anon, stdout),
            _ => {}
        }
    }

    /// Harvest everything first, then write every file below `phase`.
    fn write_phase(&mut self, phase: &str, results: &[Executed]) -> io::Result<()> {
        for (source, _, outcome) in results {
            self.harvest(source, outcome);
        }
        for (source, _, outcome) in results {
            let ProbeOutcome::Completed(output) = outcome else {
                continue;
            };
            for (rel, content) in render(source, output, &self.cli.sys_root) {
                self.run
                    .write(&mut self.anon, &Path::new(phase).join(rel), &content)?;
            }
        }
        Ok(())
    }

    async fn snapshot(&mut self, phase: &str, sources: Vec<Source>) -> io::Result<()> {
        let results = self.execute(sources).await?;
        for (source, _, outcome) in &results {
            let text = stdout_of(outcome).map(|s| String::from_utf8_lossy(s).trim().to_string());
            if let (Some(text), "uname" | "versions") = (text, source.name.as_str()) {
                self.versions.insert(source.name.clone(), text);
            }
        }
        self.write_phase(phase, &results)
    }

    /// Write one sample per completed source and derive events and kill actions.
    fn record_samples(&mut self, results: &[Executed]) -> io::Result<()> {
        for (source, record, outcome) in results {
            self.harvest(source, outcome);
            let ProbeOutcome::Completed(output) = outcome else {
                continue;
            };
            let first = render(source, output, &self.cli.sys_root)
                .into_iter()
                .next();
            if let Some((_, content)) = first {
                let rel =
                    RunDir::sample_path(&source.name, record.seq, record.start_ms, source.ext);
                self.run.write(&mut self.anon, &rel, &content)?;
            }
        }

        let t_ms = self.t_ms();
        let mut new_events = Vec::new();
        let mut qemu_states = Vec::new();
        for (source, _, outcome) in results {
            if source.name == "show_maps_json" {
                let maps = stdout_of(outcome).and_then(|s| parse_maps(&String::from_utf8_lossy(s)));
                let Some(maps) = maps else { continue };
                new_events.extend(self.deriver.on_maps(t_ms, &maps));
                let settled = is_settled(&maps);
                self.seen_failure |= !settled || maps.iter().any(is_dead);
                self.settled_since =
                    (self.seen_failure && settled).then(|| self.settled_since.unwrap_or(t_ms));
                if let Some(kill) = &mut self.kill {
                    if kill.observe_maps(t_ms, &maps) == KillAction::SendNow {
                        kill.send(t_ms, &self.cli.proc_root);
                    }
                }
            } else if source.name == "fc_port_state" {
                let states: Vec<(String, String)> = files_of(outcome)
                    .iter()
                    .filter_map(|(path, content)| {
                        let port = path.parent()?.file_name()?.to_string_lossy().into_owned();
                        let state = String::from_utf8_lossy(content.as_ref().ok()?);
                        Some((port, state.trim().to_string()))
                    })
                    .collect();
                new_events.extend(self.deriver.on_fc_ports(t_ms, &states));
            } else if let Some(pid) = source.name.strip_prefix("proc_stat_") {
                if let (Ok(pid), ProbeOutcome::Completed(_)) = (pid.parse::<i32>(), outcome) {
                    let state = files_of(outcome)
                        .first()
                        .and_then(|(_, content)| content.as_ref().ok())
                        .and_then(|stat| proc_state(stat));
                    qemu_states.push((pid, state));
                }
            }
        }
        if !qemu_states.is_empty() {
            new_events.extend(self.deriver.on_qemu(t_ms, &qemu_states));
        }
        if let Some(kill) = &mut self.kill {
            kill.observe_pid(t_ms, &self.cli.proc_root);
        }
        self.push_events(new_events)
    }

    /// Whether the outage has been over for `3 × slow-interval`.
    fn settled_long_enough(&self, t_ms: u64) -> bool {
        self.settled_since
            .is_some_and(|since| t_ms - since >= 3 * self.cli.slow_interval * 1000)
    }
}

/// Wait for SIGINT or SIGTERM and raise the stop flag.
fn watch_signals() -> io::Result<watch::Receiver<bool>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        let _ = tx.send(true);
    });
    Ok(rx)
}

/// Record one outage. Returns when stopped by a signal or by settling.
pub(crate) async fn run(cli: Cli) -> Result<RunResult, String> {
    let default_roots = cli.sys_root == Path::new("/sys") && cli.proc_root == Path::new("/proc");
    if default_roots && !rustix::process::geteuid().is_root() {
        return Err("must run as root".to_string());
    }
    let stop = watch_signals().map_err(|e| format!("cannot install signal handlers: {e}"))?;
    let started_at = SystemTime::now();
    let run = RunDir::create(&cli.output_dir, &cli.scenario, started_at)
        .map_err(|e| format!("cannot create run directory: {e}"))?;
    let mut anon = if cli.raw {
        Anonymizer::disabled()
    } else {
        Anonymizer::new()
    };
    anon.learn(ValueKind::NodeName, &cli.node_name);
    let kill = match (cli.kill_pid, &cli.kill_map) {
        (Some(pid), Some(map)) => {
            let config = KillConfig {
                pid,
                map: map.clone(),
                when: cli.kill_when,
                delay: Duration::from_secs(cli.kill_delay),
            };
            Some(
                KillController::new(config, &cli.proc_root)
                    .map_err(|e| format!("--kill-pid {pid}: {e}"))?,
            )
        }
        (Some(_), None) | (None, Some(_)) | (None, None) => None,
    };

    let start = Instant::now();
    let mut rec = Recorder {
        cli: &cli,
        run,
        anon,
        runner: ProbeRunner::new(Duration::from_secs(cli.probe_timeout), start),
        deriver: EventDeriver::new(),
        events: Vec::new(),
        kill,
        start,
        seqs: HashMap::new(),
        stop,
        stoppable: true,
        versions: HashMap::new(),
        seen_failure: false,
        settled_since: None,
    };
    capture(&mut rec, started_at)
        .await
        .map_err(|e| format!("cannot write the run: {e}"))
}

async fn capture(rec: &mut Recorder<'_>, started_at: SystemTime) -> io::Result<RunResult> {
    let cli = rec.cli;
    let qemu = read_qemu_pids(&cli.qemu_pid_dir);
    let vmids: Vec<u64> = qemu.iter().map(|(vmid, _)| *vmid).collect();
    let pids: Vec<i32> = qemu.iter().map(|(_, pid)| *pid).collect();

    rec.snapshot("baseline", baseline_sources(cli, &vmids))
        .await?;

    let mut ticker = tokio::time::interval(Duration::from_secs(cli.interval));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let slow = slow_sources(cli)
        .into_iter()
        .map(|source| {
            let seq = rec.seqs.get(&source.name).map_or(0, |seq| seq + 1);
            (source, seq)
        })
        .collect();
    let (slow_tasks, mut slow_results) =
        slow::spawn(slow, Duration::from_secs(cli.slow_interval), &rec.runner);
    let mut stop = rec.stop.clone();
    let stop_reason = loop {
        if *stop.borrow() {
            break "signal";
        }
        tokio::select! {
            _ = ticker.tick() => {
                let results = rec.execute(fast_sources(cli, &pids)).await?;
                rec.record_samples(&results)?;
            }
            Some(executed) = slow_results.recv() => {
                rec.record_probe(&executed.1)?;
                rec.record_samples(std::slice::from_ref(&executed))?;
            }
            _ = stop.changed() => break "signal",
        }
        if cli.stop_when_settled && rec.settled_long_enough(rec.t_ms()) {
            break "settled";
        }
    };
    // Dropping the set aborts the slow tasks; their abandoned children stay abandoned.
    drop(slow_tasks);

    rec.stoppable = false;
    rec.snapshot("final", baseline_sources(cli, &vmids)).await?;
    let stopped_at = SystemTime::now();
    let journal = rec
        .execute(journal_sources(cli, started_at, stopped_at))
        .await?;
    rec.write_phase("final/journal", &journal)?;
    rec.finish(started_at, stopped_at, stop_reason)
}
