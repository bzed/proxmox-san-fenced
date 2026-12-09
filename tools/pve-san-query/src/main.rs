//! pve-san-query: Query Proxmox VE hosts for SAN/FC storage information
//!
//! This tool retrieves information about running VMs on a Proxmox host,
//! their configured disks, and underlying block devices.
//! It can output the data to stdout or a file in JSON format.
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
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use clap::Parser;
use std::io::{self, Write};
use std::process;

mod protection;

/// Query modes for retrieving VM configurations
#[derive(clap::ValueEnum, Clone, Debug, Copy, PartialEq, Eq)]
enum QueryMode {
    /// Retrieve VM information using pvesh command
    #[value(name = "pvesh")]
    Pvesh,
    /// Retrieve VM information from local config files only (default)
    #[value(name = "local-files")]
    LocalFiles,
}

/// Query Proxmox VE hosts for SAN/FC storage information
#[derive(Parser, Debug)]
#[command(name = "pve-san-query")]
#[command(author = "PVE SAN Fenced")]
#[command(version = "0.4.0")]
#[command(about = "Retrieve SAN/FC storage information from Proxmox VE hosts", long_about = None)]
struct Cli {
    /// The Proxmox node name to query (optional in local-files mode)
    #[arg(long, short = 'n')]
    node: Option<String>,

    /// The output file (default: stdout)
    #[arg(long, short = 'o')]
    output: Option<String>,

    /// Pretty print JSON output
    #[arg(long, short = 'p')]
    pretty: bool,

    /// Query mode to use (default: local-files)
    #[arg(long, short = 'm', value_enum, default_value_t = QueryMode::LocalFiles)]
    mode: QueryMode,

    /// Verbose output
    #[arg(long, short = 'v')]
    verbose: bool,
}

fn main() {
    let cli = Cli::parse();

    let node = match cli.node {
        Some(n) => n,
        None => {
            if cli.mode == QueryMode::Pvesh {
                eprintln!("Error: Node name is required in pvesh mode");
                process::exit(1);
            }
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "localhost".to_string())
        }
    };

    if cli.verbose {
        let mode_val = cli.mode;
        eprintln!("Querying node: {node}");
        eprintln!("Query mode: {mode_val:?}");
    }

    let pve_mode = match cli.mode {
        QueryMode::Pvesh => libpve_san::PveMode::Pvesh,
        QueryMode::LocalFiles => libpve_san::PveMode::LocalFiles,
    };

    let config = match libpve_san::PveSanConfig::with_node(node) {
        Ok(config) => config.with_mode(pve_mode),
        Err(e) => {
            eprintln!("Error: {e}");
            process::exit(1);
        }
    };
    let client = libpve_san::PveSanClient::new(config);

    // Discovery reads the device-mapper topology from the same sysfs root as
    // the storage-info query and the QEMU PID files from the directory
    // pve-san-capture uses by default.
    let host_paths = libpve_san::HostPaths {
        sys_root: std::env::var_os("PVE_SAN_SYS_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/sys")),
        proc_root: std::path::PathBuf::from("/proc"),
        dev_root: std::path::PathBuf::from("/dev"),
        qemu_pid_dir: std::path::PathBuf::from("/var/run/qemu-server"),
    };

    // Run the storage-info query and the protection discovery in one
    // current-thread runtime. A discovery failure is fatal: the tool must not
    // report VMs as unprotected while their protection state is unknown.
    let (info, discovery) = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => match runtime.block_on(async {
            let info = client.get_san_storage_info().await?;
            let discovery = client
                .discover(&libpve_san::MpathDetector::new(), &host_paths)
                .await?;
            Ok::<_, libpve_san::PveSanError>((info, discovery))
        }) {
            Ok(result) => result,
            Err(e) => {
                eprintln!("Error: {e}");
                if cli.verbose {
                    eprintln!("This error typically occurs when:");
                    eprintln!("  - pvesh command is not available on this system");
                    eprintln!("  - The Proxmox VE API is not accessible");
                    eprintln!("  - The specified node does not exist");
                    eprintln!("  - Network connectivity issues");
                }
                process::exit(1);
            }
        },
        Err(e) => {
            eprintln!("Error: Failed to create the async runtime: {e}");
            process::exit(1);
        }
    };

    // Annotate every VM with its protection result before serializing.
    let mut json_data = match serde_json::to_value(&info) {
        Ok(value) => value,
        Err(e) => {
            eprintln!("Error serializing to JSON: {e}");
            process::exit(1);
        }
    };
    protection::annotate(&mut json_data, &discovery);

    let json_output = if cli.pretty {
        serde_json::to_string_pretty(&json_data)
    } else {
        serde_json::to_string(&json_data)
    };

    match json_output {
        Ok(json) => {
            match &cli.output {
                Some(output_path) => {
                    let validated_path = match validate_output_path(output_path) {
                        Ok(p) => p,
                        Err(err) => {
                            eprintln!("Invalid output path: {err}");
                            process::exit(1);
                        }
                    };
                    if let Err(e) = std::fs::write(&validated_path, &json) {
                        eprintln!("Error writing to file '{}': {}", output_path, e);
                        process::exit(1);
                    }
                    if cli.verbose {
                        eprintln!(
                            "Successfully wrote {} bytes to '{}'",
                            json.len(),
                            output_path
                        );
                    }
                }
                None => {
                    // Output to stdout
                    if let Err(e) = io::stdout().write_all(json.as_bytes()) {
                        eprintln!("Error writing to stdout: {}", e);
                        process::exit(1);
                    }
                    if cli.verbose {
                        eprintln!("Successfully wrote {} bytes to stdout", json.len());
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("Error serializing to JSON: {e}");
            process::exit(1);
        }
    }
}

fn validate_output_path(path: &str) -> Result<std::path::PathBuf, String> {
    let p = std::path::Path::new(path);
    if p == std::path::Path::new("/dev/null") {
        return Ok(p.to_path_buf());
    }
    let abs_path = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("Failed to get current directory: {e}"))?
            .join(p)
    };

    for component in abs_path.components() {
        if let std::path::Component::ParentDir = component {
            return Err("Path traversal (..) is not allowed in output path".to_string());
        }
    }

    let cwd = std::env::current_dir().unwrap_or_default();
    let is_in_tmp = abs_path.starts_with("/tmp") || abs_path.starts_with("/var/tmp");
    let is_in_cwd = abs_path.starts_with(&cwd);

    if !is_in_tmp && !is_in_cwd {
        return Err(
            "Output path must be located within /tmp, /var/tmp, or the current working directory"
                .to_string(),
        );
    }

    Ok(abs_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_output_path() {
        // Allowed paths
        assert!(validate_output_path("/dev/null").is_ok());
        assert!(validate_output_path("/tmp/test_output.json").is_ok());
        assert!(validate_output_path("/var/tmp/test_output.json").is_ok());

        let cwd = std::env::current_dir().unwrap_or_default();
        let cwd_file = cwd.join("local_file.json");
        assert!(validate_output_path(cwd_file.to_str().unwrap()).is_ok());

        // Disallowed paths (path traversal)
        assert!(validate_output_path("/tmp/../etc/passwd").is_err());
        assert!(validate_output_path("some/../../path").is_err());

        // Disallowed paths (outside permitted dirs)
        assert!(validate_output_path("/etc/passwd").is_err());
    }
}
