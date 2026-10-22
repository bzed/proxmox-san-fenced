//! pve-san-capture: record SAN outage behaviour on a Proxmox VE test node
//!
//! The tool observes multipathd, the FC transport, QEMU processes, pvesh, LVM
//! and the journal while the operator cuts Fibre Channel externally. It can
//! optionally SIGKILL one named process. All output is anonymized and written
//! as timestamped files that can be copied into `test-data/`.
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

mod anonymize;
mod capture;
mod cli;
mod events;
mod kill;
mod maps;
mod output;
mod probe;
mod render;
mod sources;
mod summary;

use clap::Parser;

fn main() {
    let cli = cli::Cli::parse();
    if let Err(message) = cli::validate(&cli) {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match runtime.block_on(capture::run(cli)) {
        Ok(capture::RunResult::Clean) => 0,
        Ok(capture::RunResult::LeakDetected) => {
            eprintln!("error: real values were found in the output, do not publish this run");
            2
        }
        Err(message) => {
            eprintln!("error: {message}");
            1
        }
    };
    // Hung probe threads and children must not delay the exit.
    runtime.shutdown_background();
    std::process::exit(code);
}
