//! pvesh interaction for the PVE SAN client.
//!
//! Implements the `pvesh` command execution and the API/VM configuration
//! retrieval on top of it.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use crate::{
    parse_storage_cfg, parse_storage_json, PveMode, PveSanClient, PveSanError, PveSanResult,
    StorageDef,
};
use std::collections::HashMap;
use std::process::Stdio;

impl PveSanClient {
    /// Returns the PVE storage configuration of this node.
    ///
    /// In [`PveMode::Pvesh`] mode this runs `pvesh get /storage
    /// --output-format json`; in [`PveMode::LocalFiles`] mode it reads
    /// `/etc/pve/storage.cfg` (or the file next to the test data directory
    /// override). The query uses the same pvesh invocation as the other
    /// queries, including its error handling.
    #[tracing::instrument(skip(self))]
    pub async fn list_storage(&self) -> PveSanResult<Vec<StorageDef>> {
        match self.config.mode {
            PveMode::Pvesh => {
                let json = self.run_pvesh_get("/storage").await?;
                parse_storage_json(&json)
            }
            PveMode::LocalFiles => {
                let path = std::env::var("PVE_SAN_TEST_DATA_DIR")
                    .ok()
                    .and_then(|test_dir| {
                        std::path::Path::new(&test_dir)
                            .parent()
                            .map(|p| p.join("pve").join("storage.cfg"))
                    })
                    .unwrap_or_else(|| std::path::PathBuf::from("/etc/pve/storage.cfg"));
                let text = std::fs::read_to_string(&path).map_err(|e| {
                    PveSanError::StorageConfigError(format!(
                        "Failed to read {}: {e}",
                        path.display()
                    ))
                })?;
                parse_storage_cfg(&text)
            }
        }
    }

    #[tracing::instrument(skip(self))]
    pub(crate) async fn list_running_vms(&self) -> PveSanResult<Vec<(u64, String)>> {
        match self.config.mode {
            PveMode::Pvesh => {
                let node = &self.config.node;
                let path = format!("/nodes/{node}/qemu");

                let json_output = self.run_pvesh_get(&path).await?;
                let data: Vec<serde_json::Value> = serde_json::from_str(&json_output)
                    .map_err(|e| PveSanError::JsonParseError(e.to_string()))?;

                let mut vms = Vec::new();
                for item in data {
                    let vmid_opt = item["vmid"]
                        .as_u64()
                        .or_else(|| item["vmid"].as_str().and_then(|s| s.parse::<u64>().ok()))
                        .or_else(|| item["subdir"].as_u64())
                        .or_else(|| item["subdir"].as_str().and_then(|s| s.parse::<u64>().ok()));

                    let vmid = match vmid_opt {
                        Some(id) => id,
                        None => {
                            log::warn!("Skipping malformed VM entry in pvesh output: {:?}", item);
                            continue;
                        }
                    };

                    let status = item["status"].as_str().unwrap_or("unknown").to_string();

                    if status == "running" {
                        vms.push((vmid, status));
                    }
                }
                Ok(vms)
            }
            PveMode::LocalFiles => {
                let dir_path = if let Ok(test_dir) = std::env::var("PVE_SAN_TEST_DATA_DIR") {
                    std::path::Path::new(&test_dir)
                        .parent()
                        .map(|p| p.join("pve/local/qemu-server"))
                        .unwrap_or_else(|| std::path::PathBuf::from("/etc/pve/local/qemu-server"))
                } else {
                    std::path::PathBuf::from("/etc/pve/local/qemu-server")
                };

                let mut vms = Vec::new();
                if dir_path.exists() {
                    let entries = std::fs::read_dir(&dir_path).map_err(|e| {
                        let dir_path_str = dir_path.display();
                        PveSanError::ListVmError(format!(
                            "Failed to read config directory '{dir_path_str}': {e}"
                        ))
                    })?;

                    for entry in entries {
                        let entry = entry.map_err(|e| {
                            PveSanError::ListVmError(format!("Failed to read directory entry: {e}"))
                        })?;
                        let path = entry.path();
                        if path.is_file() && path.extension() == Some(std::ffi::OsStr::new("conf"))
                        {
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                                if let Ok(vmid) = stem.parse::<u64>() {
                                    vms.push((vmid, "running".to_string()));
                                }
                            }
                        }
                    }
                }
                vms.sort_by_key(|(vmid, _)| *vmid);
                Ok(vms)
            }
        }
    }

    // NOTE: `vmid` is currently a u64, preventing path traversal vulnerabilities.
    // If the API is ever changed to accept a string identifier, the input MUST be validated
    // as a pure numeric string to prevent path traversal via config file path construction.
    #[tracing::instrument(skip(self))]
    pub(crate) async fn get_vm_config(&self, vmid: u64) -> PveSanResult<HashMap<String, String>> {
        let local_path = if let Ok(test_dir) = std::env::var("PVE_SAN_TEST_DATA_DIR") {
            let path = std::path::Path::new(&test_dir)
                .parent()
                .map(|p| p.join("pve/local/qemu-server").join(format!("{vmid}.conf")))
                .unwrap_or_else(|| {
                    std::path::PathBuf::from(format!("/etc/pve/local/qemu-server/{vmid}.conf"))
                });
            if path.exists() {
                path.to_string_lossy().to_string()
            } else {
                format!("/etc/pve/local/qemu-server/{vmid}.conf")
            }
        } else {
            format!("/etc/pve/local/qemu-server/{vmid}.conf")
        };

        // Try reading directly from pmxcfs config file first (optimization)
        if let Ok(config_text) = std::fs::read_to_string(&local_path) {
            return self.parse_vm_config(&config_text);
        }

        let node = &self.config.node;
        let path = format!("/nodes/{node}/qemu/{vmid}/config");

        // Use pvesh get to retrieve the VM config as a string
        let config_text = self.run_pvesh_get(&path).await?;

        self.parse_vm_config(&config_text)
    }

    pub(crate) fn parse_vm_config(
        &self,
        config_text: &str,
    ) -> PveSanResult<HashMap<String, String>> {
        let mut config_map = HashMap::new();

        // Try parsing as JSON first
        if let Ok(json_value) = serde_json::from_str::<serde_json::Value>(config_text) {
            if let Some(obj) = json_value.as_object() {
                for (key, value) in obj {
                    // Convert JSON value to string
                    let value_str = match value {
                        serde_json::Value::Null => "".to_string(),
                        serde_json::Value::Bool(b) => b.to_string(),
                        serde_json::Value::Number(n) => n.to_string(),
                        serde_json::Value::String(s) => s.clone(),
                        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
                            serde_json::to_string(value).unwrap_or_else(|_| {
                                format!("<unrepresentable JSON value: {value:?}>")
                            })
                        }
                    };
                    config_map.insert(key.clone(), value_str);
                }
                return Ok(config_map);
            }
        }

        // Fall back to key: value format
        for line in config_text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }

            if line.starts_with('[') {
                break; // Stop parsing when we hit a section header ([PENDING] or snapshot)
            }

            if let Some((key, value)) = line.split_once(':') {
                let key = key.trim().to_string();
                let value = value.trim().to_string();
                config_map.insert(key, value);
            }
        }

        Ok(config_map)
    }

    /// Run pvesh get command to retrieve a specific resource
    #[tracing::instrument(skip(self))]
    async fn run_pvesh_get(&self, path: &str) -> PveSanResult<String> {
        self.run_pvesh(&["get", path, "--output-format", "json"])
            .await
    }

    /// Execute a pvesh command and return its stdout as a string
    #[tracing::instrument(skip(self))]
    async fn run_pvesh(&self, args: &[&str]) -> PveSanResult<String> {
        let output = tokio::process::Command::new(&self.config.pvesh_command)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| {
                let cmd = &self.config.pvesh_command;
                PveSanError::PveshError(format!("Failed to spawn {cmd}: {e}"))
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let status = output.status;
            return Err(PveSanError::PveshError(format!(
                "pvesh command failed with status {status}: {stderr}"
            )));
        }

        String::from_utf8(output.stdout)
            .map_err(|e| PveSanError::PveshError(format!("Invalid UTF-8 output: {e}")))
    }
}
