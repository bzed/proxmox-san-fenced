//! pve-san-replay: replay, export and convert SAN fencing recordings
//!
//! The tool replays a recording of a `pve-san-fenced` run through a fresh
//! decision core and compares the regenerated decisions against the recorded
//! ones, anonymizes a recording for publication into `test-data/`, and
//! converts a `pve-san-capture` run into a record stream the replay consumes.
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

mod export;

use std::path::{Path, PathBuf};

use clap::{Parser, Subcommand};
use pve_san_fenced::fencing::CoreOptions;
use pve_san_fenced::record::{read_recording, recording_from_capture, RecordBody};

/// Replay a recording, export it anonymized, or convert a capture run.
#[derive(Parser, Debug)]
#[command(name = "pve-san-replay")]
#[command(author = "PVE SAN Fenced")]
#[command(version = "0.4.0")]
#[command(about = "Replay, export and convert SAN fencing recordings", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Replay a recording and compare the regenerated actions
    Run {
        /// The recording directory (the one `pve-san-fenced` recorded into)
        dir: PathBuf,

        /// Override one decision option (`key=value`); replaces the recorded
        /// options and implies `--no-compare`. `poll_interval`, `kill_margin`
        /// and `kill_timeout` are seconds, `max_failures` a raw count.
        #[arg(long = "set")]
        set: Vec<String>,

        /// Do not compare the regenerated actions with the recorded ones
        #[arg(long)]
        no_compare: bool,
    },

    /// Write an anonymized recording that can be published into `test-data/`
    Export {
        /// The recording directory to export
        from: PathBuf,

        /// The directory to write the anonymized recording into
        to: PathBuf,
    },

    /// Convert a `pve-san-capture` run into a record stream tree
    FromCapture {
        /// The capture run directory
        run: PathBuf,

        /// The directory to write the recording tree into
        out: PathBuf,

        /// The storage definitions the discovery resolves against
        /// (`pvesh get /storage` JSON or a `storage.cfg`)
        #[arg(long)]
        storage: PathBuf,

        /// Override one decision option (`key=value`); `poll_interval`,
        /// `kill_margin` and `kill_timeout` are seconds, `max_failures` a
        /// raw count
        #[arg(long = "set")]
        set: Vec<String>,
    },
}

fn main() {
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Run {
            dir,
            set,
            no_compare,
        } => run(&dir, &set, no_compare),
        Command::Export { from, to } => match export::export(&from, &to) {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Command::FromCapture {
            run,
            out,
            storage,
            set,
        } => from_capture(&run, &out, &storage, &set),
    };
    std::process::exit(code);
}

/// The exit code of a replay: 0 when the regenerated decisions match, 1 on an
/// error or a difference (while comparing), 2 when the recording is incomplete
/// (a `seq` gap) — the incomplete flag takes priority over the difference.
fn run(dir: &Path, set: &[String], no_compare: bool) -> i32 {
    let records = match read_recording(dir) {
        Ok(records) => records,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    let base = records.iter().find_map(|record| match &record.body {
        RecordBody::Header(header) => Some(header.options.clone()),
        _ => None,
    });
    let Some(base) = base else {
        eprintln!("error: the recording has no header record");
        return 1;
    };
    let options = match apply_overrides(base, set) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    let result = match pve_san_fenced::record::replay(&records, Some(options)) {
        Ok(result) => result,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    if result.incomplete {
        eprintln!(
            "warning: the recording is incomplete (a record is missing); the comparison is only a lower bound"
        );
        return 2;
    }
    let compare = !no_compare && set.is_empty();
    if !compare {
        println!(
            "replay: regenerated {} actions (comparison disabled)",
            result.actions.len()
        );
        return 0;
    }
    match result.first_difference {
        None => {
            println!(
                "replay: no difference between the {} recorded and the regenerated actions",
                result.actions.len()
            );
            0
        }
        Some(difference) => {
            eprintln!("error: the replay differs from the recording at: {difference}");
            1
        }
    }
}

/// Convert a capture run into a record tree: the same stream the replay
/// consumes, written below `out`.
fn from_capture(run: &Path, out: &Path, storage: &Path, set: &[String]) -> i32 {
    let storage = match parse_storage_file(storage) {
        Ok(storage) => storage,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    let options = match apply_overrides(default_options(), set) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    let records = match recording_from_capture(run, &storage, options) {
        Ok(records) => records,
        Err(message) => {
            eprintln!("error: {message}");
            return 1;
        }
    };
    match export::write_tree(out, &records) {
        Ok(()) => {
            println!(
                "from-capture: wrote {} records to {}",
                records.len(),
                out.display()
            );
            0
        }
        Err(message) => {
            eprintln!("error: {message}");
            1
        }
    }
}

/// The default decision options of the daemon, used as the base of the
/// conversions and `--set` overrides.
fn default_options() -> CoreOptions {
    CoreOptions {
        poll_interval_ms: 5_000,
        max_failures: 6,
        kill_margin_ms: 5_000,
        kill_timeout_ms: 30_000,
    }
}

/// Apply the `--set key=value` entries on top of `base`; the durations are
/// seconds (`max_failures` is a raw count).
fn apply_overrides(mut base: CoreOptions, set: &[String]) -> Result<CoreOptions, String> {
    for entry in set {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| format!("--set expects key=value, got '{entry}'"))?;
        let value: u64 = value
            .parse()
            .map_err(|_| format!("--set value must be a number, got '{entry}'"))?;
        match key {
            "poll_interval" => base.poll_interval_ms = value.saturating_mul(1000),
            "kill_margin" => base.kill_margin_ms = value.saturating_mul(1000),
            "kill_timeout" => base.kill_timeout_ms = value.saturating_mul(1000),
            "max_failures" => base.max_failures = value,
            other => return Err(format!("unknown --set key '{other}'")),
        }
    }
    Ok(base)
}

/// Parse a storage definition file: JSON (`pvesh get /storage`) first, then
/// the `storage.cfg` text. The capture runs do not carry a storage
/// configuration, so the caller lends the file that stands in for it.
fn parse_storage_file(path: &Path) -> Result<Vec<libpve_san::StorageDef>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
    if let Ok(storage) = libpve_san::parse_storage_json(&text) {
        return Ok(storage);
    }
    libpve_san::parse_storage_cfg(&text)
        .map_err(|e| format!("Failed to parse {}: {e}", path.display()))
}
