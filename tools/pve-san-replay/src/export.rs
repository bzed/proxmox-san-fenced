//! Anonymized export of a recording for publication into `test-data/`.
//!
//! The recording is read, the real values it carries are learned (the map
//! identities of every `Maps` record, the map names that are neither WWID
//! names nor the generic `mpath<letters>` friendly names, the VM names of
//! every discovery, the host of the header) and every record is rewritten
//! through the anonymizer. A learned map name is rewritten consistently
//! wherever it appears — the raw `Maps` replies, the `Config` records, the
//! `map_<name>` and `config_<name>` issue keys and the messages, and every
//! `Action`/`Observation` that carries a map name: the issue-key replacement
//! keeps the `map_`/`config_` prefix, so the exported tree replays into the
//! same decisions the decision core regenerated from it.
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
use pve_san_fenced::fencing::{Action, EscalationReason, Observation};
use pve_san_fenced::record::{read_recording, Header, Record, RecordBody};

/// Learns a multipath map name unless it is one of the generic `mpath<letters>`
/// friendly names multipathd assigns without site input: those carry no site
/// information and keep their name. A learned name also registers its
/// `map_<name>` and `config_<name>` issue-key forms, so the status issues the
/// decision core keys by map name are rewritten with the prefix kept: the
/// regenerated keys stay the keys the core builds, and the exported tree
/// replays into the same decisions.
fn learn_map_name(anon: &mut Anonymizer, name: &str) {
    let friendly = name
        .strip_prefix("mpath")
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_lowercase()));
    if friendly {
        return;
    }
    anon.learn(ValueKind::MapName, name);
}

/// The map names of a raw `show maps json` reply, in reply order. An
/// unparseable reply contributes nothing (the harvest functions parse
/// leniently; the pattern scrubbers are the second line of defence).
fn map_names_from_maps_raw(raw: &str) -> Vec<String> {
    let Ok(doc) = serde_json::from_str::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    doc["maps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|map| map["name"].as_str().map(str::to_string))
        .collect()
}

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
            RecordBody::Config { maps, .. } => {
                for (name, config) in maps {
                    learn_map_name(&mut anon, name);
                    learn_map_name(&mut anon, &config.name);
                }
            }
            RecordBody::Maps { raw } => {
                if let Ok(text) = raw {
                    harvest_maps(&mut anon, text.as_bytes());
                    for name in map_names_from_maps_raw(text) {
                        learn_map_name(&mut anon, &name);
                    }
                }
            }
            RecordBody::Observation(observation) => match observation {
                // The per-poll maps reach the recorder as the raw `Maps` reply
                // (learned above) and the `Config` record, and the replay
                // re-parses that raw text; the parsed observation is redundant
                // and `MultipathMap`'s name field is crate-private, so there is
                // nothing to learn here.
                Observation::Maps(Ok(_)) => {}
                Observation::Maps(Err(_)) => {}
                Observation::Config(maps) => {
                    for (name, config) in maps {
                        learn_map_name(&mut anon, name);
                        learn_map_name(&mut anon, &config.name);
                    }
                }
                Observation::Discovery(Ok(discovery)) => {
                    for vm in &discovery.vms {
                        anon.learn(ValueKind::VmName, &vm.name);
                        for name in &vm.maps {
                            learn_map_name(&mut anon, name);
                        }
                    }
                }
                Observation::Discovery(Err(_)) => {}
                Observation::PidDir(_) | Observation::KillResult { .. } => {}
                Observation::Liveness { .. } => {}
                Observation::DiscoveryDone => {}
            },
            RecordBody::Action { action, .. } => match action {
                Action::Kill { map, .. } => learn_map_name(&mut anon, map),
                Action::Escalate(reason) => match reason {
                    EscalationReason::KillTimeout { map, .. } => learn_map_name(&mut anon, map),
                    EscalationReason::QueuesForever { map } => learn_map_name(&mut anon, map),
                    EscalationReason::NoQueueTime { map } => learn_map_name(&mut anon, map),
                },
                Action::CheckLiveness { .. }
                | Action::RunDiscovery
                | Action::SetIssue { .. }
                | Action::ClearIssue { .. }
                | Action::Log { .. } => {}
            },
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
