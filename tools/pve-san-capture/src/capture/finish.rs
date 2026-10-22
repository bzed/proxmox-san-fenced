//! The end of a run: kill report, summary, leak check and `meta.json`.

use std::fs;
use std::io;
use std::path::Path;
use std::time::SystemTime;

use serde_json::json;

use super::{Recorder, RunResult};
use crate::kill::KillController;
use crate::summary::render_summary;

/// Every file below `dir`, with its path relative to `root`.
fn files_below(root: &Path, dir: &Path, out: &mut Vec<std::path::PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            files_below(root, &path, out)?;
        } else {
            out.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
        }
    }
    Ok(())
}

impl Recorder<'_> {
    pub(super) fn finish(
        &mut self,
        started_at: SystemTime,
        stopped_at: SystemTime,
        stop_reason: &str,
    ) -> io::Result<RunResult> {
        let kill_report = self.kill.take().map(KillController::finish);
        if let Some(report) = &kill_report {
            let json = serde_json::to_vec_pretty(report).map_err(io::Error::other)?;
            self.run
                .write(&mut self.anon, Path::new("kill.json"), &json)?;
        }
        let summary = render_summary(&self.cli.scenario, &self.events, kill_report.as_ref());
        self.run
            .write(&mut self.anon, Path::new("summary.txt"), summary.as_bytes())?;

        let (leak_check, result) = if self.cli.raw {
            ("skipped-raw", RunResult::Clean)
        } else {
            let mut files = Vec::new();
            files_below(self.run.root(), self.run.root(), &mut files)?;
            let mut leaks = 0;
            for rel in files {
                let data = fs::read(self.run.root().join(&rel))?;
                for offset in self.anon.leaks(&data) {
                    eprintln!("leak: {}:{offset}", rel.display());
                    leaks += 1;
                }
            }
            if leaks == 0 {
                ("passed", RunResult::Clean)
            } else {
                ("failed", RunResult::LeakDetected)
            }
        };

        let cli = self.cli;
        let rfc3339 = |t: SystemTime| humantime::format_rfc3339_seconds(t).to_string();
        let meta = json!({
            "args": {
                "scenario": cli.scenario,
                "interval": cli.interval,
                "slow_interval": cli.slow_interval,
                "probe_timeout": cli.probe_timeout,
                "kill_pid": cli.kill_pid,
                "kill_map": cli.kill_map,
                "kill_delay": cli.kill_delay,
                "stop_when_settled": cli.stop_when_settled,
                "raw": cli.raw,
                "socket": cli.socket,
                "node_name": cli.node_name,
            },
            "versions": self.versions,
            "start": rfc3339(started_at),
            "stop": rfc3339(stopped_at),
            "stop_reason": stop_reason,
            "leak_check": leak_check,
        });
        let meta = serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?;
        fs::write(
            self.run.root().join("meta.json"),
            self.anon.anonymize_dictionary_only(&meta),
        )?;
        Ok(result)
    }
}
