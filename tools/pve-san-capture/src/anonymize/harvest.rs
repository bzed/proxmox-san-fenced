//! Learning real values from the structured sources.
//!
//! Every function parses leniently and silently ignores input it does not
//! understand: a harvest that finds nothing is not an error, the pattern
//! scrubbers are the second line of defence.

use std::path::PathBuf;

use super::{Anonymizer, ValueKind};

fn parse(json: &[u8]) -> Option<serde_json::Value> {
    serde_json::from_slice(json).ok()
}

fn learn_str(anon: &mut Anonymizer, kind: ValueKind, value: &serde_json::Value) {
    if let Some(s) = value.as_str() {
        anon.learn(kind, s.trim());
    }
}

fn learn_tags(anon: &mut Anonymizer, tags: &serde_json::Value) {
    for tag in tags.as_str().unwrap_or_default().split(';') {
        anon.learn(ValueKind::Tag, tag);
    }
}

/// Learn `storage:volume[,options]` as a storage ID and a volume (LV) name.
fn learn_volume(anon: &mut Anonymizer, spec: &str) {
    if let Some((storage, rest)) = spec.split_once(':') {
        anon.learn(ValueKind::StorageId, storage);
        let volume = rest.split(',').next().unwrap_or_default();
        anon.learn(ValueKind::LvName, volume);
    }
}

fn is_disk_key(key: &str) -> bool {
    [
        "scsi", "virtio", "sata", "ide", "efidisk", "tpmstate", "unused",
    ]
    .iter()
    .any(|prefix| {
        key.strip_prefix(prefix)
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// `multipathd show maps json`: WWIDs, array identity and FC port names.
pub(crate) fn harvest_maps(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    for map in doc["maps"].as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::Wwid, &map["uuid"]);
        learn_str(anon, ValueKind::Vendor, &map["vend"]);
        learn_str(anon, ValueKind::Product, &map["prod"]);
        learn_str(anon, ValueKind::Revision, &map["rev"]);
        let paths = map["path_groups"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|group| group["paths"].as_array().into_iter().flatten());
        for path in paths {
            for key in ["host_wwnn", "host_wwpn", "target_wwnn", "target_wwpn"] {
                learn_str(anon, ValueKind::Wwn, &path[key]);
            }
        }
    }
}

/// `pvesh get /nodes/<node>/qemu`: VM names and tags.
pub(crate) fn harvest_pvesh_qemu(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    for vm in doc.as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::VmName, &vm["name"]);
        learn_tags(anon, &vm["tags"]);
    }
}

/// `pvesh get /nodes/<node>/qemu/<vmid>/config`: names, storage, MACs and UUIDs.
pub(crate) fn harvest_vm_config(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    let Some(config) = doc.as_object() else {
        return;
    };
    // Index the `Value`, not the `Map`: a missing key (a VM without tags) is
    // `Null` there instead of a panic.
    learn_str(anon, ValueKind::VmName, &doc["name"]);
    learn_tags(anon, &doc["tags"]);
    learn_str(anon, ValueKind::Uuid, &doc["vmgenid"]);
    for (key, value) in config {
        let Some(value) = value.as_str() else {
            continue;
        };
        if is_disk_key(key) {
            learn_volume(anon, value);
        } else if key == "smbios1" {
            for part in value.split(',') {
                if let Some(uuid) = part.strip_prefix("uuid=") {
                    anon.learn(ValueKind::Uuid, uuid);
                }
            }
        } else if key
            .strip_prefix("net")
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
        {
            let first = value.split(',').next().unwrap_or_default();
            if let Some((_model, mac)) = first.split_once('=') {
                anon.learn(ValueKind::Mac, mac);
            }
        }
    }
}

/// `pvesh get /storage`: storage IDs, volume group names and thin pools.
///
/// The storage configuration is the authoritative source of the names used in
/// VM disk specs (`<storage id>:<volume>`); learning them here catches the
/// values even when no VM configuration is recorded.
pub(crate) fn harvest_storage(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    for entry in doc.as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::StorageId, &entry["storage"]);
        learn_str(anon, ValueKind::VgName, &entry["vgname"]);
        learn_str(anon, ValueKind::LvName, &entry["thinpool"]);
    }
}

/// `pvesh get /nodes`: cluster node names.
pub(crate) fn harvest_nodes(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    for node in doc.as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::NodeName, &node["node"]);
    }
}

/// `vgs`/`lvs --reportformat json`: VG and LV names.
pub(crate) fn harvest_lvm(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    for report in doc["report"].as_array().into_iter().flatten() {
        for vg in report["vg"].as_array().into_iter().flatten() {
            learn_str(anon, ValueKind::VgName, &vg["vg_name"]);
        }
        for lv in report["lv"].as_array().into_iter().flatten() {
            learn_str(anon, ValueKind::LvName, &lv["lv_name"]);
            learn_str(anon, ValueKind::VgName, &lv["vg_name"]);
        }
    }
}

/// `pve-san-query` output: node, VMs, disks and block device identity.
pub(crate) fn harvest_san_query(anon: &mut Anonymizer, json: &[u8]) {
    let Some(doc) = parse(json) else { return };
    learn_str(anon, ValueKind::NodeName, &doc["node"]);
    for vm in doc["vms"].as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::VmName, &vm["name"]);
        for disk in vm["disks"].as_array().into_iter().flatten() {
            if let Some(spec) = disk["storage"].as_str() {
                learn_volume(anon, spec);
            }
        }
    }
    for device in doc["block_devices"].as_array().into_iter().flatten() {
        learn_str(anon, ValueKind::Serial, &device["serial"]);
        learn_str(anon, ValueKind::Product, &device["model"]);
        learn_str(anon, ValueKind::Uuid, &device["uuid"]);
    }
}

/// Mirrored sysfs files: FC port names and SCSI vendor/model/revision.
pub(crate) fn harvest_sysfs_files(anon: &mut Anonymizer, files: &[(PathBuf, Vec<u8>)]) {
    for (path, content) in files {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let in_device_dir = path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|d| d == "device");
        let kind = match name {
            "port_name" | "node_name" => ValueKind::Wwn,
            "vendor" if in_device_dir => ValueKind::Vendor,
            "model" if in_device_dir => ValueKind::Product,
            "rev" if in_device_dir => ValueKind::Revision,
            _ => continue,
        };
        anon.learn(kind, String::from_utf8_lossy(content).trim());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_data(rel: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/../../test-data/{rel}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    fn anonymized(anon: &mut Anonymizer, data: &[u8]) -> String {
        String::from_utf8(anon.anonymize(data)).unwrap()
    }

    #[test]
    fn harvests_vm_config() {
        let json = test_data("pvesh/get_nodes/config/104.json");
        let mut anon = Anonymizer::new();
        harvest_vm_config(&mut anon, &json);
        let out = anonymized(&mut anon, &json);
        for original in [
            "storage-pool-002",
            "vm-104-disk-0",
            "test-vm-001",
            "customer-test",
            "02:00:00:00:00:7B",
        ] {
            assert!(!out.contains(original), "{original} leaked in {out}");
        }
        serde_json::from_str::<serde_json::Value>(&out).expect("still JSON");
    }

    #[test]
    fn harvests_vm_config_without_optional_keys() {
        let json = br#"{"name":"web","net0":"virtio=BC:24:11:00:00:01,bridge=vmbr0"}"#;
        let mut anon = Anonymizer::new();
        harvest_vm_config(&mut anon, json);
        assert_eq!(
            anonymized(&mut anon, json),
            r#"{"name":"test-vm-001","net0":"virtio=02:00:00:00:00:01,bridge=vmbr0"}"#
        );
    }

    #[test]
    fn harvests_pvesh_qemu() {
        let json = test_data("pvesh/get_nodes/pve001_qemu.json");
        let mut anon = Anonymizer::new();
        harvest_pvesh_qemu(&mut anon, &json);
        let out = anonymized(&mut anon, &json);
        // The fixture's names already look like placeholders, so a replacement may equal
        // another VM's original name. What must hold is that every VM got a new name.
        let before: Vec<serde_json::Value> = serde_json::from_slice(&json).unwrap();
        let after: Vec<serde_json::Value> = serde_json::from_str(&out).unwrap();
        assert_eq!(before.len(), after.len());
        for (old, new) in before.iter().zip(&after) {
            assert_ne!(old["name"], new["name"], "{} not replaced", old["name"]);
            assert_eq!(old["vmid"], new["vmid"]);
        }
    }

    #[test]
    fn harvests_maps() {
        let json = test_data("multipathd/show_maps_json/all_active_running.json");
        let mut anon = Anonymizer::new();
        harvest_maps(&mut anon, &json);
        let out = anonymized(&mut anon, &json);
        for original in [
            "HUAWEI",
            "XSG1",
            "368caaaaaaaaae2069fb9e3e1000001c4",
            "0x51402ec001bd6558",
        ] {
            assert!(!out.contains(original), "{original} leaked");
        }
        serde_json::from_str::<serde_json::Value>(&out).expect("still JSON");
    }

    #[test]
    fn harvests_lvm_report() {
        let vgs = br#"{"report":[{"vg":[{"vg_name":"san-vg-a","vg_size":"1"}]}]}"#;
        let lvs = br#"{"report":[{"lv":[{"lv_name":"vm-104-disk-0","vg_name":"san-vg-a","devices":"/dev/mapper/mpatha(0)"}]}]}"#;
        let mut anon = Anonymizer::new();
        harvest_lvm(&mut anon, vgs);
        harvest_lvm(&mut anon, lvs);
        assert_eq!(
            anonymized(&mut anon, lvs),
            r#"{"report":[{"lv":[{"lv_name":"lv-0001","vg_name":"vg-san-01","devices":"/dev/mapper/mpatha(0)"}]}]}"#
        );
        assert_eq!(
            anonymized(&mut anon, b"/dev/mapper/san--vg--a-vm--104--disk--0"),
            "/dev/mapper/vg--san--01-lv--0001"
        );
    }

    #[test]
    fn harvests_sysfs_port_names() {
        let mut anon = Anonymizer::new();
        harvest_sysfs_files(
            &mut anon,
            &[
                (
                    PathBuf::from("class/fc_remote_ports/rport-0:0-1/port_name"),
                    b"0x20388c426dfae206\n".to_vec(),
                ),
                (
                    PathBuf::from("block/sda/device/vendor"),
                    b"HUAWEI  \n".to_vec(),
                ),
            ],
        );
        assert_eq!(
            anonymized(&mut anon, b"0x20388c426dfae206 HUAWEI"),
            "0x5000000000000001 VENDOR01"
        );
    }

    #[test]
    fn harvests_nodes_and_san_query() {
        let mut anon = Anonymizer::new();
        harvest_nodes(&mut anon, br#"[{"node":"pvehost1","status":"online"}]"#);
        harvest_san_query(
            &mut anon,
            br#"{"node":"pvehost1","vms":[{"name":"web","disks":[{"storage":"stor-a:vm-1-disk-0"}]}],
                "block_devices":[{"serial":"SN12345","model":"XSG1","uuid":"abc-uuid"}]}"#,
        );
        assert_eq!(
            anonymized(&mut anon, b"pvehost1 web stor-a vm-1-disk-0 SN12345 XSG1 abc-uuid"),
            "pve001 test-vm-001 san-storage-01 lv-0001 SERIAL000001 PRODUCT01 00000000-0000-0000-0000-000000000001"
        );
    }

    #[test]
    fn harvests_storage_config() {
        // `pvesh get /storage`: storage IDs, volume group names and thin pools.
        // The ignored words (`local`, `local-lvm`, `pve`, `data`) are not learned,
        // so the first learned value of each kind gets the first placeholder.
        let json = br#"[
            {"storage": "local", "type": "dir", "path": "/var/lib/vz"},
            {"storage": "local-lvm", "type": "lvmthin", "vgname": "pve", "thinpool": "data"},
            {"storage": "prod-san", "type": "lvm", "vgname": "vg_prod", "content": "images"},
            {"storage": "fast-pool", "type": "lvmthin", "vgname": "vg_fast", "thinpool": "fast-thin"}
        ]"#;
        let mut anon = Anonymizer::new();
        harvest_storage(&mut anon, json);
        let out = anonymized(&mut anon, json);
        for original in ["prod-san", "vg_prod", "fast-pool", "vg_fast", "fast-thin"] {
            assert!(!out.contains(original), "{original} leaked in {out}");
        }
        let value: serde_json::Value = serde_json::from_str(&out).expect("still JSON");
        assert_eq!(value[2]["storage"], "san-storage-01");
        assert_eq!(value[2]["vgname"], "vg-san-01");
        assert_eq!(value[3]["storage"], "san-storage-02");
        assert_eq!(value[3]["vgname"], "vg-san-02");
        assert_eq!(value[3]["thinpool"], "lv-0001");
    }
}
