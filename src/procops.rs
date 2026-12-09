//! Checked process operations for the fencing driver.
//!
//! [`kill_checked`] sends SIGKILL only to the process instance whose start
//! time matches the recorded one (a recycled PID is never killed);
//! [`liveness`] reads the process state and maps it to the core's
//! [`Liveness`]. Both run the file work in `spawn_blocking` under a timeout,
//! so a hung `/proc` read can never stall the polling loop.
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

use std::path::Path;
use std::time::Duration;

use libpve_san::QemuProcess;

use crate::fencing::{KillOutcome, Liveness};

/// Sends SIGKILL to the process of `process`, guarded by its start time.
///
/// The start time is read from `<proc_root>/<pid>/stat` and compared with the
/// recorded one before the signal: a recycled PID (different start time) is
/// never killed and the outcome is
/// [`KillOutcome::StartTimeChanged`]. A PID that no process owns is
/// [`KillOutcome::AlreadyGone`]. The kernel call itself runs in a blocking
/// task under `timeout`.
#[tracing::instrument(
    skip_all,
    fields(pid = %process.pid, start_time, timeout_ms = timeout.as_millis())
)]
pub async fn kill_checked(
    proc_root: &Path,
    process: QemuProcess,
    timeout: Duration,
) -> KillOutcome {
    let root = proc_root.to_path_buf();
    let recorded = process.start_time;
    let outcome = tokio::task::spawn_blocking(move || {
        // A stat read of a hung /proc blocks forever otherwise: cap it.
        let result = match libpve_san::proc_start_time(&root, process.pid) {
            Ok(None) => KillOutcome::AlreadyGone,
            Ok(Some((start_time, _state))) if start_time != recorded => {
                KillOutcome::StartTimeChanged
            }
            Ok(Some((_start_time, _state))) => {
                let Some(target_pid) = rustix::process::Pid::from_raw(process.pid as i32) else {
                    return KillOutcome::Failed("invalid PID".to_string());
                };
                match rustix::process::kill_process(target_pid, rustix::process::Signal::KILL) {
                    Ok(()) => KillOutcome::Sent,
                    // The process vanished between the stat and the signal.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => KillOutcome::AlreadyGone,
                    Err(e) => {
                        tracing::warn!(pid = process.pid, error = %e, "SIGKILL failed");
                        KillOutcome::Failed(format!("SIGKILL failed: {e}"))
                    }
                }
            }
            Err(e) => KillOutcome::Failed(format!("start-time check failed: {e}")),
        };
        result
    });
    match timed_out(outcome, timeout, "kill").await {
        Some(outcome) => outcome,
        None => KillOutcome::Failed("start-time check or signal timed out".into()),
    }
}

/// The liveness state of the process of `process`: the state letter of
/// `/proc/<pid>/stat` mapped to [`Liveness`].
///
/// A process whose start time differs from the recorded one is another
/// instance on a reused PID and maps to [`Liveness::Changed`] (the killed
/// instance is gone). For the recorded instance, `Z` maps to
/// [`Liveness::Zombie`] and any other state to [`Liveness::Alive`]; a
/// vanished PID is [`Liveness::Gone`]; a `stat` read
/// that does not complete within `timeout` yields [`Liveness::TimedOut`],
/// which the core counts as still alive (the episode keeps being checked).
#[tracing::instrument(
    skip_all,
    fields(pid = %process.pid, timeout_ms = timeout.as_millis())
)]
pub async fn liveness(proc_root: &Path, process: QemuProcess, timeout: Duration) -> Liveness {
    let root = proc_root.to_path_buf();
    let recorded = process.start_time;
    let state = tokio::task::spawn_blocking(move || {
        libpve_san::proc_start_time(&root, process.pid).inspect_err(|e| {
            tracing::warn!(pid = process.pid, error = %e, "liveness read failed");
        })
    });
    match timed_out(state, timeout, "liveness").await {
        // A different start time is a new process on a reused PID: the
        // killed instance is gone.
        Some(Ok(Some((start_time, _)))) if start_time != recorded => Liveness::Changed,
        Some(Ok(Some((_, 'Z')))) => Liveness::Zombie,
        Some(Ok(Some(_))) => Liveness::Alive,
        Some(Ok(None)) => Liveness::Gone,
        // No answer within the timeout: the core keeps the episode pinned,
        // which is the safe side of a false "gone".
        Some(Err(_)) | None => Liveness::TimedOut,
    }
}

/// The result of `handle` once it is done, or `None` when the deadline
/// passed: the blocking task is then left running (its result is dropped).
async fn timed_out<T>(
    handle: tokio::task::JoinHandle<T>,
    timeout: Duration,
    what: &str,
) -> Option<T> {
    match tokio::time::timeout(timeout, handle).await {
        Ok(Ok(value)) => Some(value),
        // A cancelled blocking task still holds its thread; the caller
        // must treat the work as incomplete.
        Ok(Err(e)) => {
            tracing::warn!(what, error = %e, "blocking task panicked");
            None
        }
        Err(_) => {
            tracing::warn!(what, "timed out");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    use super::*;

    /// A scratch directory under the system temp dir (never `$HOME`).
    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("procops-test-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The dummy QEMU-shaped process of the kill tests: `sh -c 'sleep 600;
    /// :' -id 100`. Its stdio goes to /dev/null: killing the shell orphans
    /// the `sleep` grandchild, and an inherited stdout would keep the test
    /// harness's output pipe open for the full 600 s.
    fn victim() -> std::process::Child {
        Command::new("sh")
            .arg("-c")
            .arg("sleep 600; :")
            .arg("-id")
            .arg("100")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }

    /// The start time of the running process `pid` from the real `/proc`.
    fn start_time(pid: u32) -> u64 {
        libpve_san::proc_start_time(Path::new("/proc"), pid)
            .unwrap()
            .expect("the spawned process exists")
            .0
    }

    #[tokio::test]
    async fn kills_matching_process() {
        let mut child = victim();
        let pid = child.id();
        let process = QemuProcess {
            pid,
            start_time: start_time(pid),
        };

        let outcome =
            kill_checked(Path::new("/proc"), process.clone(), Duration::from_secs(5)).await;
        assert_eq!(outcome, KillOutcome::Sent);

        // The killed process stays a zombie until the test reaps it; poll
        // until the state settles (the signal delivery is asynchronous).
        let mut seen_zombie = false;
        for _ in 0..40 {
            if liveness(Path::new("/proc"), process.clone(), Duration::from_secs(5)).await
                == Liveness::Zombie
            {
                seen_zombie = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(seen_zombie, "the process became a zombie");

        // Reaping the child makes the PID disappear.
        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(9), "killed by SIGKILL");
        assert_eq!(
            liveness(Path::new("/proc"), process, Duration::from_secs(5)).await,
            Liveness::Gone
        );
    }

    #[tokio::test]
    async fn refuses_changed_start_time() {
        let mut child = victim();
        let pid = child.id();
        // The recorded start time belongs to a different instance now.
        let process = QemuProcess {
            pid,
            start_time: start_time(pid) + 1,
        };

        let outcome = kill_checked(Path::new("/proc"), process, Duration::from_secs(5)).await;
        assert_eq!(outcome, KillOutcome::StartTimeChanged);
        // The process was not signalled and is still running.
        assert!(child.try_wait().unwrap().is_none());

        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn reused_pid_is_changed() {
        let mut child = victim();
        let pid = child.id();
        // The PID now belongs to another instance than the killed one: it
        // must never count as the killed VM still running.
        let process = QemuProcess {
            pid,
            start_time: start_time(pid) + 1,
        };

        assert_eq!(
            liveness(Path::new("/proc"), process, Duration::from_secs(5)).await,
            Liveness::Changed
        );

        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[tokio::test]
    async fn absent_pid_is_already_gone() {
        // A PID that no process owns: the scan starts above the usual
        // PID space and takes the first free one.
        let mut pid = 99_999;
        while libpve_san::proc_start_time(Path::new("/proc"), pid)
            .unwrap()
            .is_some()
        {
            pid += 1;
        }
        let process = QemuProcess { pid, start_time: 1 };

        assert_eq!(
            kill_checked(Path::new("/proc"), process.clone(), Duration::from_secs(5)).await,
            KillOutcome::AlreadyGone
        );
        assert_eq!(
            liveness(Path::new("/proc"), process, Duration::from_secs(5)).await,
            Liveness::Gone
        );
    }

    #[tokio::test]
    async fn hanging_read_times_out() {
        // The fake proc tree: the `stat` file is a named pipe nobody writes
        // to, so the blocking read hangs.
        let root = scratch_dir("hanging");
        let proc_dir = root.join("4242");
        std::fs::create_dir_all(&proc_dir).unwrap();
        rustix::fs::mkfifoat(
            rustix::fs::CWD,
            proc_dir.join("stat"),
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .unwrap();
        let process = QemuProcess {
            pid: 4242,
            start_time: 999,
        };

        // The writer appears after the check has timed out: it unblocks the
        // hanging read, so the test does not leak a blocked blocking task
        // into the runtime shutdown.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            use std::io::Write;
            let mut file = std::fs::File::options()
                .write(true)
                .open(proc_dir.join("stat"))
                .unwrap();
            file.write_all(b"garbage\n").unwrap();
        });

        let started = std::time::Instant::now();
        let state = liveness(&root, process, Duration::from_millis(200)).await;
        assert_eq!(state, Liveness::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "the timeout fired late: {:?}",
            started.elapsed()
        );
        // The blocked read completes with the garbage the writer delivered.
        writer.join().unwrap();
    }
}
