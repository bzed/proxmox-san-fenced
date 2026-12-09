//! Anonymized export of a recording for publication into `test-data/`.
//!
//! The recording is read, the real values it carries are learned (the map
//! identity of every `Maps` record, the VM names of every discovery, the
//! host of the header) and every record is rewritten through the
//! anonymizer. The map names themselves are never learned: they key the
//! recorded decisions, so replacing them would break the replay of the
//! exported tree.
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

use std::path::Path;

use libsan_anonymize::{harvest_maps, Anonymizer, ValueKind};
use pve_san_fenced::fencing::Observation;
use pve_san_fenced::record::{read_recording, Header, Record, RecordBody};

/// Write the record stream below `out`: one rolling segment carrying every
/// record in `seq` order, the header first.
pub(crate) fn write_tree(out: &Path, records: &[Record]) -> Result<(), String> {
    if records.is_empty() {
        return Err("the record stream is empty".to_string());
    }
    let name = format!("segment-{}.jsonl", records[0].wall);
    let rolling = out.join("rolling");
    std::fs::create_dir_all(&rolling)
        .map_err(|e| format!("Failed to create {}: {e}", rolling.display()))?;
    let mut content = Vec::new();
    for record in records {
        let line = serde_json::to_vec(record)
            .map_err(|e| format!("Failed to serialize record {}: {e}", record.seq))?;
        content.extend_from_slice(&line);
        content.push(b'\n');
    }
    std::fs::write(rolling.join(name), content)
        .map_err(|e| format!("Failed to write the segment: {e}"))
}

/// Read the recording below `dir`, learn its real values and write an
/// anonymized copy below `out`. A recording that still leaks a real value is
/// refused and the half-written tree is removed.
pub(crate) fn export(dir: &Path, out: &Path) -> Result<(), String> {
    let records = read_recording(dir)?;
    if records.is_empty() {
        return Err(format!("{} has no records", dir.display()));
    }

    let mut anon = Anonymizer::new();
    for record in &records {
        match &record.body {
            RecordBody::Header(header) => {
                anon.learn(ValueKind::NodeName, &header.host);
            }
            // Config, the `Maps` transport error, the action records and the
            // recorder's own events carry no real value this export rewrites.
            RecordBody::Config { .. } => {}
            RecordBody::Maps { raw } => {
                if let Ok(text) = raw {
                    harvest_maps(&mut anon, text.as_bytes());
                }
            }
            RecordBody::Observation(observation) => match observation {
                // The per-poll maps observation is redundant with the raw
                // `Maps` record that the recorder also stores, and the replay
                // re-parses that raw text, so there is nothing to learn here.
                Observation::Maps(Ok(_)) | Observation::Maps(Err(_)) => {}
                Observation::Discovery(Ok(discovery)) => {
                    for vm in &discovery.vms {
                        anon.learn(ValueKind::VmName, &vm.name);
                    }
                }
                Observation::Discovery(Err(_)) => {}
                Observation::Config(_) => {}
                Observation::PidDir(_) | Observation::KillResult { .. } => {}
                Observation::Liveness { .. } => {}
                Observation::DiscoveryDone => {}
            },
            RecordBody::Action { .. } => {}
            RecordBody::Recorder(_) => {}
        }
    }

    if let Err(message) = write_anonymized(out, &records, &mut anon) {
        // A half-written tree must never survive as an export candidate.
        let _ = std::fs::remove_dir_all(out);
        return Err(message);
    }
    println!(
        "export: wrote the anonymized recording to {}",
        out.display()
    );
    Ok(())
}

/// Anonymize every record and write the tree; the leak check runs on the
/// written bytes so a single missed value refuses the export.
fn write_anonymized(out: &Path, records: &[Record], anon: &mut Anonymizer) -> Result<(), String> {
    let header = match &records[0].body {
        RecordBody::Header(header) => header,
        _ => return Err(format!("{} has no header record", out.display())),
    };
    let name = format!("segment-{}.jsonl", records[0].wall);
    let rolling = out.join("rolling");
    std::fs::create_dir_all(&rolling)
        .map_err(|e| format!("Failed to create {}: {e}", rolling.display()))?;
    let mut content = Vec::new();
    for record in records {
        let line = serde_json::to_vec(record)
            .map_err(|e| format!("Failed to serialize record {}: {e}", record.seq))?;
        content.extend_from_slice(&anon.anonymize(&line));
        content.push(b'\n');
    }
    let path = rolling.join(&name);
    std::fs::write(&path, &content)
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
    let readme = write_readme(out, header, &name, anon)?;
    if !anon.leaks(&content).is_empty() || !anon.leaks(readme.as_bytes()).is_empty() {
        return Err(format!(
            "{}: real values survived the anonymization, do not publish this tree",
            path.display()
        ));
    }
    Ok(())
}

/// Write the `README.md` stub of an exported tree: a short description and
/// the anonymized header record, so the tree is self-describing.
fn write_readme(
    out: &Path,
    header: &Header,
    segment: &str,
    anon: &mut Anonymizer,
) -> Result<String, String> {
    let header_json = serde_json::to_string_pretty(header)
        .map_err(|e| format!("Failed to serialize the header: {e}"))?;
    let raw = format!(
        "# pve-san-replay export\n\n\
         Anonymized recording of a `pve-san-fenced` run, ready to be published\n\
         into `test-data/`. Every record passed through the shared anonymizer\n\
         and the leak check passed.\n\n\
         Header record (anonymized), stored in `{segment}`:\n\n\
         ```json\n{header_json}\n```\n"
    );
    let text = String::from_utf8(anon.anonymize(raw.as_bytes()))
        .map_err(|e| format!("Failed to build the README: {e}"))?;
    let path = out.join("README.md");
    std::fs::write(&path, text.as_bytes())
        .map_err(|e| format!("Failed to write {}: {e}", path.display()))?;
    Ok(text)
}
