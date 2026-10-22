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

// Removed once the capture loop uses every module.
#![allow(dead_code)]

mod anonymize;
mod cli;
mod events;
mod kill;
mod maps;
mod output;
mod probe;
mod sources;
mod summary;

use clap::Parser;

fn main() {
    let cli = cli::Cli::parse();
    if let Err(message) = cli::validate(&cli) {
        eprintln!("error: {message}");
        std::process::exit(1);
    }
}
