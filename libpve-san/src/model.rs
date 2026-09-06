//! Data model types for SAN/FC storage information.
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Information about a VM's disk
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VmDisk {
    /// The disk identifier (e.g., "scsi0", "virtio0")
    pub device_id: String,

    /// The backing storage (e.g., "local-lvm:vm-100-disk-0")
    pub storage: String,

    /// The underlying device path if discovered (e.g., "/dev/dm-0")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_path: Option<String>,

    /// The device mapper name if applicable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_mapper_name: Option<String>,

    /// The size of the disk in bytes
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,

    /// Additional metadata from the config
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
}

/// Information about a VM
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmInfo {
    /// The VM ID
    pub vmid: u64,

    /// The VM name
    pub name: String,

    /// The VM status
    pub status: String,

    /// List of disks configured for this VM
    pub disks: Vec<VmDisk>,
}

/// Complete SAN storage information for a host
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SanStorageInfo {
    /// The node name
    pub node: String,

    /// List of running VMs with their disk information
    pub vms: Vec<VmInfo>,

    /// List of block devices (from lsblk)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub block_devices: Option<Vec<BlockDeviceInfo>>,

    /// Discovered multipath devices associated with each VMID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub multipath_devices: Option<HashMap<String, Vec<String>>>,
}

/// Simplified block device information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockDeviceInfo {
    /// Device name (e.g., "sda", "dm-0")
    pub name: String,

    /// Full device path (e.g., "/dev/sda", "/dev/dm-0")
    pub path: String,

    /// Device type (e.g., "disk", "part", "lvm", "mpath")
    #[serde(rename = "type")]
    pub device_type: String,

    /// Size in bytes
    pub size: u64,

    /// Device mapper name if applicable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dm_name: Option<String>,

    /// Parent device name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,

    /// Children device names
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<String>,

    /// UUID if available
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,

    /// Model information
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,

    /// Serial number
    #[serde(skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,

    /// Mount point
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<String>,
}

/// A block device as reported by lsblk (subset of fields)
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct LsblkDevice {
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) device_type: String,
    pub(crate) children: Option<Vec<LsblkDevice>>,
}

/// The lsblk JSON output root
#[derive(Deserialize, Debug, Clone)]
pub(crate) struct LsblkOutput {
    pub(crate) blockdevices: Option<Vec<LsblkDevice>>,
}
