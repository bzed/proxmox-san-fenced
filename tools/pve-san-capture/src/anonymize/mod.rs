//! Consistent anonymization of everything the tool writes.
//!
//! Two layers: a dictionary of real values learned from structured sources
//! (replaced literally, longest first, never inside a longer token), then
//! pattern scrubbers for values nobody told the dictionary about. The same
//! real value always gets the same placeholder within a run. The mapping
//! lives in memory only.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use regex::bytes::Regex;

mod harvest;
mod placeholder;
mod scrub;

#[allow(unused_imports)] // Removed once the capture loop uses them.
pub(crate) use harvest::{
    harvest_lvm, harvest_maps, harvest_nodes, harvest_pvesh_qemu, harvest_san_query,
    harvest_sysfs_files, harvest_vm_config,
};
use scrub::Scrubber;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ValueKind {
    Wwid,
    Wwn,
    Serial,
    NodeName,
    VmName,
    VgName,
    LvName,
    StorageId,
    Mac,
    Uuid,
    Ipv4,
    Ipv6,
    Vendor,
    Product,
    Revision,
    Tag,
}

/// Replaces real values by placeholders and finds the ones that slipped through.
pub(crate) struct Anonymizer {
    enabled: bool,
    counters: HashMap<ValueKind, u64>,
    /// Every learned form of a real value, with its placeholder.
    map: HashMap<String, String>,
    /// The real values of `map`, longest first.
    ordered: Vec<String>,
    /// Every placeholder handed out, so placeholders are never learned or scrubbed.
    placeholders: HashSet<String>,
    dictionary: OnceCell<Option<Regex>>,
    scrubbers: Vec<Scrubber>,
}

fn is_alnum_at(data: &[u8], index: usize) -> bool {
    data.get(index).is_some_and(u8::is_ascii_alphanumeric)
}

/// Whether `data[start..end]` is not part of a longer alphanumeric token.
fn is_bordered(data: &[u8], start: usize, end: usize) -> bool {
    (start == 0 || !is_alnum_at(data, start - 1)) && !is_alnum_at(data, end)
}

impl Anonymizer {
    pub(crate) fn new() -> Self {
        Self {
            enabled: true,
            counters: HashMap::new(),
            map: HashMap::new(),
            ordered: Vec::new(),
            placeholders: HashSet::new(),
            dictionary: OnceCell::new(),
            scrubbers: scrub::scrubbers(),
        }
    }

    /// An anonymizer for `--raw`: nothing is learned and nothing is replaced.
    pub(crate) fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::new()
        }
    }

    fn fresh_placeholder(&mut self, kind: ValueKind, real: &str) -> String {
        loop {
            let counter = self.counters.entry(kind).or_insert(0);
            *counter += 1;
            let candidate = placeholder::format(kind, *counter);
            if candidate != real && !self.map.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    fn insert(&mut self, real: String, placeholder: String) {
        if self.map.contains_key(&real) {
            return;
        }
        let at = self
            .ordered
            .partition_point(|known| (known.len(), known) > (real.len(), &real));
        self.ordered.insert(at, real.clone());
        self.placeholders.insert(placeholder.clone());
        self.map.insert(real, placeholder);
        self.dictionary = OnceCell::new();
    }

    /// Remember `real` and every derived form of it.
    ///
    /// Values shorter than three characters are ignored. Callers that find values
    /// by pattern must not pass placeholders, see `scrub`.
    pub(crate) fn learn(&mut self, kind: ValueKind, real: &str) {
        if !self.enabled || real.len() < 3 {
            return;
        }
        let hex_kind = matches!(
            kind,
            ValueKind::Wwid | ValueKind::Wwn | ValueKind::Mac | ValueKind::Uuid
        );
        let existing = self
            .map
            .get(real)
            .or_else(|| {
                self.map
                    .get(&real.to_ascii_lowercase())
                    .filter(|_| hex_kind)
            })
            .cloned();
        let placeholder = match existing {
            Some(placeholder) => placeholder,
            None => self.fresh_placeholder(kind, real),
        };

        let mut forms = vec![(real.to_string(), placeholder.clone())];
        if hex_kind {
            forms.push((real.to_ascii_lowercase(), placeholder.clone()));
            forms.push((real.to_ascii_uppercase(), placeholder.clone()));
        }
        match kind {
            ValueKind::Wwid => {
                if let Some(rest) = real.strip_prefix('3') {
                    let derived = format!("0x{}", &placeholder[1..]);
                    for rest in [rest.to_ascii_lowercase(), rest.to_ascii_uppercase()] {
                        forms.push((format!("0x{rest}"), derived.clone()));
                    }
                }
            }
            ValueKind::Wwn => {
                let body = real
                    .strip_prefix("0x")
                    .or_else(|| real.strip_prefix("0X"))
                    .unwrap_or(real);
                let bare = placeholder.strip_prefix("0x").unwrap_or(&placeholder);
                for body in [body.to_ascii_lowercase(), body.to_ascii_uppercase()] {
                    forms.push((format!("0x{body}"), format!("0x{bare}")));
                    forms.push((body, bare.to_string()));
                }
            }
            ValueKind::VgName | ValueKind::LvName => {
                forms.push((real.replace('-', "--"), placeholder.replace('-', "--")));
            }
            ValueKind::Serial
            | ValueKind::NodeName
            | ValueKind::VmName
            | ValueKind::StorageId
            | ValueKind::Mac
            | ValueKind::Uuid
            | ValueKind::Ipv4
            | ValueKind::Ipv6
            | ValueKind::Vendor
            | ValueKind::Product
            | ValueKind::Revision
            | ValueKind::Tag => {}
        }
        for (form, form_placeholder) in forms {
            self.insert(form, form_placeholder);
        }
    }

    fn dictionary(&self) -> Option<&Regex> {
        self.dictionary
            .get_or_init(|| {
                let alternatives: Vec<String> = self
                    .ordered
                    .iter()
                    .map(|real| regex::escape(real))
                    .collect();
                (!alternatives.is_empty())
                    .then(|| Regex::new(&alternatives.join("|")).expect("escaped literals"))
            })
            .as_ref()
    }

    /// Byte ranges and real values of every bordered dictionary match in `input`.
    fn dictionary_matches(&self, input: &[u8]) -> Vec<(usize, usize, &str)> {
        let Some(regex) = self.dictionary() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        let mut pos = 0;
        while let Some(m) = regex.find_at(input, pos) {
            if is_bordered(input, m.start(), m.end()) {
                let (real, _) = self
                    .map
                    .get_key_value(std::str::from_utf8(m.as_bytes()).expect("literal"))
                    .expect("match is a dictionary entry");
                found.push((m.start(), m.end(), real.as_str()));
                pos = m.end();
                continue;
            }
            // A shorter value may still fit at this start, e.g. `web` in `web-x1`.
            let shorter = self.ordered.iter().find(|known| {
                input[m.start()..].starts_with(known.as_bytes())
                    && is_bordered(input, m.start(), m.start() + known.len())
            });
            if let Some(known) = shorter {
                found.push((m.start(), m.start() + known.len(), known.as_str()));
                pos = m.start() + known.len();
            } else {
                pos = m.start() + 1;
            }
        }
        found
    }

    fn replace_dictionary(&self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        let mut last = 0;
        for (start, end, real) in self.dictionary_matches(input) {
            out.extend_from_slice(&input[last..start]);
            out.extend_from_slice(self.map[real].as_bytes());
            last = end;
        }
        out.extend_from_slice(&input[last..]);
        out
    }

    fn scrub(&mut self, mut input: Vec<u8>) -> Vec<u8> {
        for index in 0..self.scrubbers.len() {
            let mut out = Vec::with_capacity(input.len());
            let mut last = 0;
            let mut pos = 0;
            let mut replacements = Vec::new();
            let scrubber = &self.scrubbers[index];
            while let Some(m) = scrubber.regex.find_at(&input, pos) {
                let candidate = &input[m.start()..m.end()];
                let text = std::str::from_utf8(candidate).unwrap_or_default();
                if is_bordered(&input, m.start(), m.end())
                    && scrubber.accepts(candidate)
                    && !self.placeholders.contains(text)
                {
                    replacements.push((m.start(), m.end(), scrubber.kind, text.to_string()));
                }
                pos = m.end();
            }
            for (start, end, kind, text) in replacements {
                self.learn(kind, &text);
                out.extend_from_slice(&input[last..start]);
                out.extend_from_slice(self.map[&text].as_bytes());
                last = end;
            }
            out.extend_from_slice(&input[last..]);
            input = out;
        }
        input
    }

    /// Replace learned values, then scrub unknown ones; both learn what they find.
    pub(crate) fn anonymize(&mut self, input: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return input.to_vec();
        }
        let replaced = self.replace_dictionary(input);
        self.scrub(replaced)
    }

    /// Replace learned values only, for `meta.json` where version strings must stay.
    pub(crate) fn anonymize_dictionary_only(&mut self, input: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return input.to_vec();
        }
        self.replace_dictionary(input)
    }

    /// Byte offsets of every learned real value (in any form) left in `data`.
    pub(crate) fn leaks(&self, data: &[u8]) -> Vec<usize> {
        if !self.enabled {
            return Vec::new();
        }
        self.dictionary_matches(data)
            .into_iter()
            .map(|(start, _, _)| start)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WWID: &str = "368caaaaaaaaae2069fb9e3e1000001c4";
    const WWID_PLACEHOLDER: &str = "360000000000000000000000000000001";

    fn text(anon: &mut Anonymizer, input: &str) -> String {
        String::from_utf8(anon.anonymize(input.as_bytes())).unwrap()
    }

    #[test]
    fn same_value_gets_same_placeholder() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Wwid, WWID);
        let first = text(&mut anon, &format!("a {WWID} b"));
        let second = text(&mut anon, &format!("{WWID}\n"));
        assert_eq!(first, format!("a {WWID_PLACEHOLDER} b"));
        assert_eq!(second, format!("{WWID_PLACEHOLDER}\n"));
    }

    #[test]
    fn learns_all_wwid_and_lvm_forms() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Wwid, WWID);
        anon.learn(ValueKind::VgName, "san-vg-a");
        anon.learn(ValueKind::LvName, "vm-104-disk-0");
        let input = "mpath-368caaaaaaaaae2069fb9e3e1000001c4 368CAAAAAAAAAE2069FB9E3E1000001C4 \
                     0x68caaaaaaaaae2069fb9e3e1000001c4 /dev/san-vg-a/vm-104-disk-0 \
                     /dev/mapper/san--vg--a-vm--104--disk--0";
        assert_eq!(
            text(&mut anon, input),
            "mpath-360000000000000000000000000000001 360000000000000000000000000000001 \
             0x60000000000000000000000000000001 /dev/vg-san-01/lv-0001 \
             /dev/mapper/vg--san--01-lv--0001"
        );
    }

    #[test]
    fn border_rule_protects_longer_tokens() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "web");
        assert_eq!(
            text(&mut anon, "web webserver web."),
            "test-vm-001 webserver test-vm-001."
        );
    }

    #[test]
    fn longest_value_wins() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::StorageId, "storage");
        anon.learn(ValueKind::StorageId, "storage-pool-002");
        assert_eq!(text(&mut anon, "storage-pool-002:vm"), "san-storage-02:vm");
    }

    #[test]
    fn placeholder_equal_to_a_real_value_is_not_reused() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "test-vm-001");
        assert_eq!(text(&mut anon, "test-vm-001"), "test-vm-002");
    }

    #[test]
    fn scrubbers_replace_unknown_values() {
        let mut anon = Anonymizer::new();
        let input = "mac BC:24:11:AA:BB:CC uuid 123e4567-e89b-12d3-a456-426614174000 \
                     ip 10.1.2.3 v6 fe80::1 wwn 0x51402ec001bd6558 lun 0x0001000000000000 \
                     wwid 368caaaaaaaaae2069fb9e3e1000001c4 ts 2026-10-22T10:00:00.123+0200";
        let expected = "mac 02:00:00:00:00:01 uuid 00000000-0000-0000-0000-000000000001 \
                        ip 192.0.2.1 v6 2001:db8::1 wwn 0x5000000000000001 lun 0x0001000000000000 \
                        wwid 360000000000000000000000000000001 ts 2026-10-22T10:00:00.123+0200";
        assert_eq!(text(&mut anon, input), expected);
        // The same values keep their placeholders, and placeholders are not scrubbed again.
        assert_eq!(text(&mut anon, expected), expected);
        assert_eq!(text(&mut anon, "10.1.2.3"), "192.0.2.1");
    }

    #[test]
    fn anonymized_maps_json_keeps_structure() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test-data/multipathd/show_maps_json/mpatha_active_mpathb_failed.json"
        );
        let raw = std::fs::read(path).unwrap();
        let original: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        let mut anon = Anonymizer::new();
        let mut stack = vec![&original];
        while let Some(value) = stack.pop() {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, child) in map {
                        let kind = match key.as_str() {
                            "uuid" => Some(ValueKind::Wwid),
                            "host_wwnn" | "host_wwpn" | "target_wwnn" | "target_wwpn" => {
                                Some(ValueKind::Wwn)
                            }
                            "vend" => Some(ValueKind::Vendor),
                            "prod" => Some(ValueKind::Product),
                            "rev" => Some(ValueKind::Revision),
                            _ => None,
                        };
                        if let (Some(kind), Some(s)) = (kind, child.as_str()) {
                            anon.learn(kind, s);
                        }
                        stack.push(child);
                    }
                }
                serde_json::Value::Array(items) => stack.extend(items),
                _ => {}
            }
        }

        fn map_strings(
            value: &serde_json::Value,
            f: &mut dyn FnMut(&str) -> String,
        ) -> serde_json::Value {
            match value {
                serde_json::Value::String(s) => serde_json::Value::String(f(s)),
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.iter().map(|v| map_strings(v, f)).collect())
                }
                serde_json::Value::Object(map) => serde_json::Value::Object(
                    map.iter()
                        .map(|(k, v)| (k.clone(), map_strings(v, f)))
                        .collect(),
                ),
                other => other.clone(),
            }
        }

        let anonymized: serde_json::Value =
            serde_json::from_slice(&anon.anonymize(&raw)).expect("anonymized JSON must parse");
        let expected = map_strings(&original, &mut |s| {
            String::from_utf8(anon.anonymize(s.as_bytes())).unwrap()
        });
        assert_eq!(anonymized, expected);
        assert_ne!(anonymized, original);
    }

    #[test]
    fn leaks_finds_remaining_values() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Wwid, WWID);
        assert_eq!(anon.leaks(format!("x {WWID}").as_bytes()), vec![2]);
        let mut disabled = Anonymizer::disabled();
        let data = format!("x {WWID}");
        assert_eq!(disabled.anonymize(data.as_bytes()), data.as_bytes());
    }

    #[test]
    fn dictionary_only_leaves_version_strings_alone() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::NodeName, "pvehost");
        let out = anon.anonymize_dictionary_only(b"pvehost 1.2.3.4");
        assert_eq!(out, b"pve001 1.2.3.4");
    }
}
