//! Probe runner: executes one data source with a timeout and tracks hangs.
//!
//! A probe is either a child process or a set of file reads on a dedicated
//! thread. A probe that exceeds its timeout is recorded and abandoned, and
//! the source is not started again until the abandoned child or thread has
//! finished, so a source stuck in uninterruptible sleep never piles up.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

/// What to run for one probe.
#[derive(Clone)]
pub(crate) enum ProbeSpec {
    Command { program: String, args: Vec<String> },
    ReadFiles(Vec<PathBuf>),
}

/// Raw result of a probe that finished in time.
#[derive(Debug, PartialEq)]
pub(crate) enum ProbeOutput {
    Command {
        exit_code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Files(Vec<(PathBuf, Result<Vec<u8>, String>)>),
}

/// Result of one `run` call.
#[derive(Debug, PartialEq)]
pub(crate) enum ProbeOutcome {
    Completed(ProbeOutput),
    TimedOut,
    StillBlocked { since_ms: u64 },
    SpawnFailed(String),
}

#[derive(Serialize, Debug, PartialEq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ProbeStatus {
    Completed,
    Timeout,
    StillBlocked,
    SpawnFailed,
}

/// One line of `probes.jsonl`.
#[derive(Serialize, Debug, PartialEq)]
pub(crate) struct ProbeRecord {
    pub(crate) source: String,
    pub(crate) seq: u64,
    pub(crate) start_ms: u64,
    pub(crate) duration_ms: u64,
    pub(crate) status: ProbeStatus,
    pub(crate) exit_code: Option<i32>,
}

enum Abandoned {
    Child(Child),
    Thread(std::thread::JoinHandle<()>),
}

struct Blocked {
    since_ms: u64,
    probe: Abandoned,
}

impl Blocked {
    fn is_finished(&mut self) -> bool {
        match &mut self.probe {
            Abandoned::Child(child) => !matches!(child.try_wait(), Ok(None)),
            Abandoned::Thread(handle) => handle.is_finished(),
        }
    }
}

/// Runs probes and remembers which sources are currently blocked.
///
/// Clones share the table of blocked sources, so a source abandoned by one
/// runner (the baseline) is not started again by another (a slow task).
#[derive(Clone)]
pub(crate) struct ProbeRunner {
    timeout: Duration,
    run_start: Instant,
    blocked: Arc<Mutex<HashMap<String, Blocked>>>,
}

impl ProbeRunner {
    pub(crate) fn new(timeout: Duration, run_start: Instant) -> Self {
        Self {
            timeout,
            run_start,
            blocked: Arc::default(),
        }
    }

    fn blocked(&self) -> MutexGuard<'_, HashMap<String, Blocked>> {
        // A panic while holding the lock cannot leave the map inconsistent.
        self.blocked
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.run_start.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Run `spec` for `source`, or report that the previous run is still stuck.
    pub(crate) async fn run(
        &mut self,
        source: &str,
        seq: u64,
        spec: ProbeSpec,
    ) -> (ProbeRecord, ProbeOutcome) {
        let start_ms = self.elapsed_ms();
        let still_blocked = {
            let mut table = self.blocked();
            let since_ms = table
                .get_mut(source)
                .map(|blocked| (!blocked.is_finished()).then_some(blocked.since_ms));
            if since_ms == Some(None) {
                table.remove(source);
            }
            since_ms.flatten()
        };
        if let Some(since_ms) = still_blocked {
            let record = ProbeRecord {
                source: source.to_string(),
                seq,
                start_ms,
                duration_ms: 0,
                status: ProbeStatus::StillBlocked,
                exit_code: None,
            };
            return (record, ProbeOutcome::StillBlocked { since_ms });
        }

        let started = Instant::now();
        let outcome = match spec {
            ProbeSpec::Command { program, args } => {
                self.run_command(source, start_ms, &program, &args).await
            }
            ProbeSpec::ReadFiles(paths) => self.run_files(source, start_ms, paths).await,
        };
        let (status, exit_code) = match &outcome {
            ProbeOutcome::Completed(ProbeOutput::Command { exit_code, .. }) => {
                (ProbeStatus::Completed, *exit_code)
            }
            ProbeOutcome::Completed(ProbeOutput::Files(_)) => (ProbeStatus::Completed, None),
            ProbeOutcome::TimedOut => (ProbeStatus::Timeout, None),
            ProbeOutcome::StillBlocked { .. } => (ProbeStatus::StillBlocked, None),
            ProbeOutcome::SpawnFailed(_) => (ProbeStatus::SpawnFailed, None),
        };
        let record = ProbeRecord {
            source: source.to_string(),
            seq,
            start_ms,
            duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            status,
            exit_code,
        };
        (record, outcome)
    }

    async fn run_command(
        &mut self,
        source: &str,
        start_ms: u64,
        program: &str,
        args: &[String],
    ) -> ProbeOutcome {
        let mut child = match Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => return ProbeOutcome::SpawnFailed(format!("{program}: {e}")),
        };
        let (mut stdout_pipe, mut stderr_pipe) = (child.stdout.take(), child.stderr.take());
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let finished = tokio::time::timeout(self.timeout, async {
            let (out, err, status) = tokio::join!(
                async {
                    match stdout_pipe.as_mut() {
                        Some(pipe) => pipe.read_to_end(&mut stdout).await.map(|_| ()),
                        None => Ok(()),
                    }
                },
                async {
                    match stderr_pipe.as_mut() {
                        Some(pipe) => pipe.read_to_end(&mut stderr).await.map(|_| ()),
                        None => Ok(()),
                    }
                },
                child.wait()
            );
            out.and(err).and(status)
        })
        .await;
        match finished {
            Ok(Ok(status)) => ProbeOutcome::Completed(ProbeOutput::Command {
                exit_code: status.code(),
                stdout,
                stderr,
            }),
            Ok(Err(e)) => ProbeOutcome::SpawnFailed(format!("{program}: {e}")),
            Err(_) => {
                self.blocked().insert(
                    source.to_string(),
                    Blocked {
                        since_ms: start_ms,
                        probe: Abandoned::Child(child),
                    },
                );
                ProbeOutcome::TimedOut
            }
        }
    }

    async fn run_files(
        &mut self,
        source: &str,
        start_ms: u64,
        paths: Vec<PathBuf>,
    ) -> ProbeOutcome {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = std::thread::spawn(move || {
            let files = paths
                .into_iter()
                .map(|path| {
                    let content = std::fs::read(&path).map_err(|e| e.to_string());
                    (path, content)
                })
                .collect();
            // The receiver is gone when the probe timed out; nobody to tell.
            let _ = tx.send(files);
        });
        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(files)) => ProbeOutcome::Completed(ProbeOutput::Files(files)),
            Ok(Err(_)) => ProbeOutcome::SpawnFailed("file reader thread died".to_string()),
            Err(_) => {
                self.blocked().insert(
                    source.to_string(),
                    Blocked {
                        since_ms: start_ms,
                        probe: Abandoned::Thread(handle),
                    },
                );
                ProbeOutcome::TimedOut
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> ProbeSpec {
        ProbeSpec::Command {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
        }
    }

    fn runner(timeout_ms: u64) -> ProbeRunner {
        ProbeRunner::new(Duration::from_millis(timeout_ms), Instant::now())
    }

    #[tokio::test]
    async fn command_output_is_captured() {
        let mut runner = runner(5000);
        let (record, outcome) = runner
            .run("x", 0, sh("echo out; echo err >&2; exit 3"))
            .await;
        assert_eq!(
            outcome,
            ProbeOutcome::Completed(ProbeOutput::Command {
                exit_code: Some(3),
                stdout: b"out\n".to_vec(),
                stderr: b"err\n".to_vec(),
            })
        );
        assert_eq!(record.status, ProbeStatus::Completed);
        assert_eq!(record.exit_code, Some(3));
    }

    #[tokio::test]
    async fn slow_command_times_out() {
        let mut runner = runner(200);
        let (record, outcome) = runner.run("x", 0, sh("sleep 5")).await;
        assert_eq!(outcome, ProbeOutcome::TimedOut);
        assert_eq!(record.status, ProbeStatus::Timeout);
        assert!((200..1000).contains(&record.duration_ms));
    }

    #[tokio::test]
    async fn blocked_source_is_not_restarted() {
        let dir = std::env::temp_dir().join(format!("probe-blocked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker");
        let script = format!("echo started >> {}; sleep 2", marker.display());
        let mut runner = runner(200);

        let (_, first) = runner.run("vgs", 0, sh(&script)).await;
        assert_eq!(first, ProbeOutcome::TimedOut);
        let (record, second) = runner.run("vgs", 1, sh(&script)).await;
        assert!(matches!(second, ProbeOutcome::StillBlocked { .. }));
        assert_eq!(record.status, ProbeStatus::StillBlocked);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "started\n");

        tokio::time::sleep(Duration::from_millis(2500)).await;
        let (_, third) = runner.run("vgs", 2, sh(&script)).await;
        assert!(matches!(third, ProbeOutcome::TimedOut));
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "started\nstarted\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn missing_program_is_spawn_failed() {
        let mut runner = runner(1000);
        let spec = ProbeSpec::Command {
            program: "/nonexistent/x".to_string(),
            args: Vec::new(),
        };
        let (record, outcome) = runner.run("x", 0, spec).await;
        assert!(matches!(outcome, ProbeOutcome::SpawnFailed(_)));
        assert_eq!(record.status, ProbeStatus::SpawnFailed);
    }

    #[tokio::test]
    async fn files_are_read_with_individual_errors() {
        let dir = std::env::temp_dir().join(format!("probe-files-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let present = dir.join("present");
        let missing = dir.join("missing");
        std::fs::write(&present, b"data").unwrap();
        let mut runner = runner(1000);

        let (_, outcome) = runner
            .run(
                "files",
                0,
                ProbeSpec::ReadFiles(vec![present.clone(), missing.clone()]),
            )
            .await;
        let ProbeOutcome::Completed(ProbeOutput::Files(files)) = outcome else {
            panic!("expected files, got {outcome:?}");
        };
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].0, present);
        assert_eq!(files[0].1, Ok(b"data".to_vec()));
        assert_eq!(files[1].0, missing);
        assert!(files[1].1.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
