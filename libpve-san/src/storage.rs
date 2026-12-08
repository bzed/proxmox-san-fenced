//! Parsing of the PVE storage configuration.
//!
//! The storage configuration maps the storage IDs used in VM disk specs
//! (`<storage id>:<volume>`) to the storage type and its properties. It is
//! read from `pvesh get /storage --output-format json` in pvesh mode and
//! from `/etc/pve/storage.cfg` in local file mode.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::{PveSanError, PveSanResult};

/// The type of a PVE storage together with its defining properties.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StorageKind {
    /// A thick LVM volume group (`type: lvm`); disks on it are the only
    /// ones the fencer protects.
    Lvm { vgname: String },
    /// An LVM thin pool (`type: lvmthin`); reported, never killed.
    LvmThin { vgname: String, thinpool: String },
    /// Any other storage type; the payload is the type name.
    Other(String),
}

/// One entry of the PVE storage configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageDef {
    /// The storage ID as used in VM disk specs (`<id>:<volume>`).
    pub id: String,
    /// The storage type and its properties.
    pub kind: StorageKind,
}

/// Parses the JSON output of `pvesh get /storage --output-format json`.
///
/// The output is an array of objects with the keys `storage` (the ID),
/// `type`, and — for LVM storages — `vgname` and `thinpool`.
pub fn parse_storage_json(json: &str) -> PveSanResult<Vec<StorageDef>> {
    let value: serde_json::Value = serde_json::from_str(json)
        .map_err(|e| PveSanError::StorageConfigError(format!("invalid JSON: {e}")))?;
    let entries = value
        .as_array()
        .ok_or_else(|| PveSanError::StorageConfigError("expected a JSON array".to_string()))?;

    let mut defs = Vec::with_capacity(entries.len());
    for entry in entries {
        let id = entry
            .get("storage")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                PveSanError::StorageConfigError("storage entry without 'storage' id".to_string())
            })?;
        let type_name = entry
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                PveSanError::StorageConfigError(format!("storage '{id}' without 'type'"))
            })?;
        let vgname = entry.get("vgname").and_then(serde_json::Value::as_str);
        let thinpool = entry.get("thinpool").and_then(serde_json::Value::as_str);
        defs.push(build_storage_def(id, type_name, vgname, thinpool)?);
    }
    Ok(defs)
}

/// Parses the text of `/etc/pve/storage.cfg`.
///
/// The file consists of `<type>: <id>` section headers followed by
/// indented `key value` lines; blank lines and `#` comments are skipped.
pub fn parse_storage_cfg(text: &str) -> PveSanResult<Vec<StorageDef>> {
    let mut sections: Vec<(String, String, HashMap<String, String>)> = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if line.starts_with(char::is_whitespace) {
            let (key, value) = trimmed.split_once(char::is_whitespace).ok_or_else(|| {
                PveSanError::StorageConfigError(format!("invalid property line '{trimmed}'"))
            })?;
            sections
                .last_mut()
                .ok_or_else(|| {
                    PveSanError::StorageConfigError(format!(
                        "property '{key}' before any storage section"
                    ))
                })?
                .2
                .insert(key.to_string(), value.to_string());
        } else {
            let (type_name, id) = trimmed.split_once(':').ok_or_else(|| {
                PveSanError::StorageConfigError(format!("invalid storage section '{trimmed}'"))
            })?;
            sections.push((
                type_name.trim().to_string(),
                id.trim().to_string(),
                HashMap::new(),
            ));
        }
    }

    sections
        .into_iter()
        .map(|(type_name, id, props)| {
            build_storage_def(
                &id,
                &type_name,
                props.get("vgname").map(String::as_str),
                props.get("thinpool").map(String::as_str),
            )
        })
        .collect()
}

fn build_storage_def(
    id: &str,
    type_name: &str,
    vgname: Option<&str>,
    thinpool: Option<&str>,
) -> PveSanResult<StorageDef> {
    let kind = match type_name {
        "lvm" => StorageKind::Lvm {
            vgname: vgname
                .ok_or_else(|| {
                    PveSanError::StorageConfigError(format!("LVM storage '{id}' without 'vgname'"))
                })?
                .to_string(),
        },
        "lvmthin" => StorageKind::LvmThin {
            vgname: vgname
                .ok_or_else(|| {
                    PveSanError::StorageConfigError(format!(
                        "LVM-thin storage '{id}' without 'vgname'"
                    ))
                })?
                .to_string(),
            thinpool: thinpool
                .ok_or_else(|| {
                    PveSanError::StorageConfigError(format!(
                        "LVM-thin storage '{id}' without 'thinpool'"
                    ))
                })?
                .to_string(),
        },
        other => StorageKind::Other(other.to_string()),
    };

    Ok(StorageDef {
        id: id.to_string(),
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_storage_cfg, parse_storage_json, StorageDef, StorageKind};
    use std::path::PathBuf;

    fn fixture(name: &str) -> String {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        std::fs::read_to_string(path).unwrap()
    }

    fn expected_defs() -> Vec<StorageDef> {
        vec![
            StorageDef {
                id: "local".to_string(),
                kind: StorageKind::Other("dir".to_string()),
            },
            StorageDef {
                id: "local-lvm".to_string(),
                kind: StorageKind::LvmThin {
                    vgname: "pve".to_string(),
                    thinpool: "data".to_string(),
                },
            },
            StorageDef {
                id: "san-storage-01".to_string(),
                kind: StorageKind::Lvm {
                    vgname: "vg-san-01".to_string(),
                },
            },
        ]
    }

    #[test]
    fn parses_storage_json() {
        let defs = parse_storage_json(&fixture("storage-lab.json")).unwrap();
        assert_eq!(defs, expected_defs());
    }

    #[test]
    fn parses_storage_cfg() {
        let defs = parse_storage_cfg(&fixture("storage-lab.cfg")).unwrap();
        assert_eq!(defs, expected_defs());
    }

    #[test]
    fn lvm_without_vgname_is_an_error() {
        let json = r#"[{"storage": "broken", "type": "lvm"}]"#;
        assert!(parse_storage_json(json).is_err());

        let cfg = "lvm: broken\n\tcontent images\n";
        assert!(parse_storage_cfg(cfg).is_err());
    }

    #[test]
    fn unknown_type_is_other() {
        let json = r#"[{"storage": "nas", "type": "nfs"}]"#;
        let defs = parse_storage_json(json).unwrap();
        assert_eq!(
            defs,
            vec![StorageDef {
                id: "nas".to_string(),
                kind: StorageKind::Other("nfs".to_string()),
            }]
        );
    }
}
