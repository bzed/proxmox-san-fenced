//! Consistent anonymization of captured SAN data.
//!
//! Two layers: a dictionary of real values learned from structured sources
//! (replaced literally, longest first, never inside a longer token), then
//! pattern scrubbers for values nobody told the dictionary about. The same
//! real value always gets the same placeholder within a run. The mapping
//! lives in memory only.
//!
//! # Usage
//!
//! Teach the [`Anonymizer`] the real values of a run with the
//! `harvest_*` functions (they parse the structured capture sources
//! leniently), then pass every byte that leaves the tool through
//! [`Anonymizer::anonymize`]. [`Anonymizer::leaks`] reports the learned real
//! values that survived, so a run can be checked before it is published.
//! Placeholders follow the style of the existing `test-data/` (for example
//! `test-vm-001`, `san-storage-01`, `vg-san-01`).
//!
//! Copyright (C) 2026 Bernd Zeimetz <bernd@bzed.de>
//!
//! This program is free software: you can redistribute it and/or modify
//! it under the terms of the GNU Affero General Public License as published by
//! the Free Software Foundation, either version 3 of the License, or
//! (at your option) any later version.
//!
//! You should have received a copy of the GNU Affero General Public License
//! along with this program. If not, see <https://www.gnu.org/licenses/>.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use regex::bytes::Regex;

mod harvest;
mod placeholder;
mod scrub;

pub use harvest::{
    harvest_lvm, harvest_maps, harvest_nodes, harvest_pvesh_qemu, harvest_san_query,
    harvest_storage, harvest_sysfs_files, harvest_vm_config,
};
use scrub::Scrubber;

/// The kind of a real value, which fixes the placeholder format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// A device-mapper/multipath WWID (`3600...`).
    Wwid,
    /// A World Wide Name or port name (`0x5...`).
    Wwn,
    /// A disk serial number.
    Serial,
    /// A cluster node name.
    NodeName,
    /// A virtual machine name.
    VmName,
    /// A volume group name.
    VgName,
    /// A logical volume or thin pool name.
    LvName,
    /// A storage ID from the PVE storage configuration.
    StorageId,
    /// A MAC address.
    Mac,
    /// A UUID (VM generation ID, SMBIOS UUID, ...).
    Uuid,
    /// An IPv4 address.
    Ipv4,
    /// An IPv6 address.
    Ipv6,
    /// A SCSI vendor string.
    Vendor,
    /// A SCSI product string.
    Product,
    /// A SCSI revision string.
    Revision,
    /// A VM tag.
    Tag,
    /// A multipath map name that is neither a WWID nor one of the generic
    /// `mpath<letters>` friendly names: a site-chosen alias. Learning a map
    /// name also registers its `map_<name>` and `config_<name>` issue-key
    /// forms, so the status issues the decision core keys by map name are
    /// rewritten with the prefix kept (the regenerated keys stay the ones the
    /// core builds), and the bare name is replaced everywhere it appears.
    MapName,
}

/// Values never worth learning: they would rewrite JSON literals, PVE paths and unit names.
const IGNORED_WORDS: [&str; 10] = [
    "pve",
    "root",
    "data",
    "swap",
    "local",
    "local-lvm",
    "true",
    "false",
    "null",
    "none",
];

/// How the placeholder of one form of a value derives from the group's base placeholder.
#[derive(Clone, Copy)]
enum Derive {
    Same,
    /// `0x` + the WWID placeholder without its leading `3` (the lsblk WWN form).
    WwidAsWwn,
    /// The WWN placeholder without its `0x`.
    WithoutHexPrefix,
    /// dm-escaped: `-` doubled.
    Escaped,
    /// The `map_` status-issue key form of a map name.
    MapIssue,
    /// The `config_` status-issue key form of a map name.
    ConfigIssue,
}

impl Derive {
    fn apply(self, base: &str) -> String {
        match self {
            Derive::Same => base.to_string(),
            Derive::WwidAsWwn => format!("0x{}", &base[1..]),
            Derive::WithoutHexPrefix => base.strip_prefix("0x").unwrap_or(base).to_string(),
            Derive::Escaped => base.replace('-', "--"),
            Derive::MapIssue => format!("map_{base}"),
            Derive::ConfigIssue => format!("config_{base}"),
        }
    }
}

/// All forms of one real value share one placeholder, assigned on first use so
/// that it can avoid every real value learned until then.
struct Group {
    kind: ValueKind,
    base: Option<String>,
}

/// Replaces real values by placeholders and finds the ones that slipped through.
///
/// An [`Anonymizer`] is stateful: values are learned ([`Anonymizer::learn`],
/// the `harvest_*` functions) and every [`Anonymizer::anonymize`] call
/// replaces the learned values and scrubs unknown values of the known value
/// shapes, learning what it finds. One anonymizer covers one run: the same
/// real value always maps to the same placeholder within it.
pub struct Anonymizer {
    enabled: bool,
    counters: HashMap<ValueKind, u64>,
    groups: Vec<Group>,
    /// Every learned form of a real value.
    forms: HashMap<String, (usize, Derive)>,
    /// The real values of `forms`, longest first.
    ordered: Vec<String>,
    /// Every placeholder handed out, so placeholders are never scrubbed again.
    placeholders: HashSet<String>,
    dictionary: OnceCell<Option<Regex>>,
    scrubbers: Vec<Scrubber>,
}

fn is_alnum_at(data: &[u8], index: usize) -> bool {
    data.get(index)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn is_digit_at(data: &[u8], index: usize) -> bool {
    data.get(index).is_some_and(u8::is_ascii_digit)
}

/// Whether `data[start..end]` is not part of a longer token: neither of a
/// longer alphanumeric token nor of a longer dotted number (a revision
/// `4.0` is not replaced inside a version `0.4.0` or `4.0.1`).
fn is_bordered(data: &[u8], start: usize, end: usize) -> bool {
    let dotted_before = start >= 2
        && is_digit_at(data, start)
        && data[start - 1] == b'.'
        && is_digit_at(data, start - 2);
    let dotted_after = end > start
        && is_digit_at(data, end - 1)
        && data.get(end) == Some(&b'.')
        && is_digit_at(data, end + 1);
    (start == 0 || !is_alnum_at(data, start - 1))
        && !is_alnum_at(data, end)
        && !dotted_before
        && !dotted_after
}

impl Anonymizer {
    /// A new, enabled anonymizer with an empty dictionary.
    pub fn new() -> Self {
        Self {
            enabled: true,
            counters: HashMap::new(),
            groups: Vec::new(),
            forms: HashMap::new(),
            ordered: Vec::new(),
            placeholders: HashSet::new(),
            dictionary: OnceCell::new(),
            scrubbers: scrub::scrubbers(),
        }
    }

    /// An anonymizer that neither learns nor replaces anything: output passes
    /// through unchanged (used for the tool's `--raw` mode).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::new()
        }
    }

    fn insert(&mut self, real: String, group: usize, derive: Derive) {
        if self.forms.contains_key(&real) {
            return;
        }
        let at = self
            .ordered
            .partition_point(|known| (known.len(), known) > (real.len(), &real));
        self.ordered.insert(at, real.clone());
        self.forms.insert(real, (group, derive));
        self.dictionary = OnceCell::new();
    }

    /// Remember `real` and every derived form of it.
    ///
    /// Values shorter than three characters are ignored. Callers that find values
    /// by pattern must not pass placeholders, see `scrub`.
    pub fn learn(&mut self, kind: ValueKind, real: &str) {
        let numeric = real.bytes().all(|b| b.is_ascii_digit());
        if !self.enabled || real.len() < 3 || numeric || IGNORED_WORDS.contains(&real) {
            return;
        }
        let hex_kind = matches!(
            kind,
            ValueKind::Wwid | ValueKind::Wwn | ValueKind::Mac | ValueKind::Uuid
        );
        let existing = self
            .forms
            .get(real)
            .or_else(|| {
                self.forms
                    .get(&real.to_ascii_lowercase())
                    .filter(|_| hex_kind)
            })
            .map(|(group, _)| *group);
        let group = existing.unwrap_or_else(|| {
            self.groups.push(Group { kind, base: None });
            self.groups.len() - 1
        });

        let mut forms = vec![(real.to_string(), Derive::Same)];
        if hex_kind {
            forms.push((real.to_ascii_lowercase(), Derive::Same));
            forms.push((real.to_ascii_uppercase(), Derive::Same));
        }
        match kind {
            ValueKind::Wwid => {
                if let Some(rest) = real.strip_prefix('3') {
                    for rest in [rest.to_ascii_lowercase(), rest.to_ascii_uppercase()] {
                        forms.push((format!("0x{rest}"), Derive::WwidAsWwn));
                    }
                }
            }
            ValueKind::Wwn => {
                let body = real
                    .strip_prefix("0x")
                    .or_else(|| real.strip_prefix("0X"))
                    .unwrap_or(real);
                for body in [body.to_ascii_lowercase(), body.to_ascii_uppercase()] {
                    forms.push((format!("0x{body}"), Derive::Same));
                    forms.push((body, Derive::WithoutHexPrefix));
                }
            }
            ValueKind::VgName | ValueKind::LvName => {
                forms.push((real.replace('-', "--"), Derive::Escaped));
            }
            ValueKind::MapName => {
                // The status issues of the decision core key a map by
                // `map_<name>` and `config_<name>`; the prefixed forms keep
                // the prefix so the rewritten keys stay the keys the core
                // regenerates, while the bare name replaces every other
                // occurrence (the Maps reply, the config, the discovery).
                forms.push((format!("map_{real}"), Derive::MapIssue));
                forms.push((format!("config_{real}"), Derive::ConfigIssue));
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
        for (form, derive) in forms {
            self.insert(form, group, derive);
        }
    }

    /// The placeholder of a learned form, assigned on first use.
    ///
    /// A new placeholder never equals a value learned so far, so output never
    /// contains something the leak check would flag.
    fn placeholder_of(&mut self, real: &str) -> String {
        let (group, derive) = self.forms[real];
        if self.groups[group].base.is_none() {
            let kind = self.groups[group].kind;
            let base = loop {
                let counter = self.counters.entry(kind).or_insert(0);
                *counter += 1;
                let candidate = placeholder::format(kind, *counter);
                if !self.forms.contains_key(&candidate) {
                    break candidate;
                }
            };
            self.groups[group].base = Some(base);
        }
        let base = self.groups[group].base.as_deref().unwrap_or_default();
        let placeholder = derive.apply(base);
        self.placeholders.insert(placeholder.clone());
        placeholder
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
    fn dictionary_matches(&self, input: &[u8]) -> Vec<(usize, usize, String)> {
        let Some(regex) = self.dictionary() else {
            return Vec::new();
        };
        let mut found = Vec::new();
        let mut pos = 0;
        while let Some(m) = regex.find_at(input, pos) {
            if is_bordered(input, m.start(), m.end()) {
                let real = String::from_utf8_lossy(m.as_bytes()).into_owned();
                found.push((m.start(), m.end(), real));
                pos = m.end();
                continue;
            }
            // A shorter value may still fit at this start, e.g. `web` in `web-x1`.
            let shorter = self.ordered.iter().find(|known| {
                input[m.start()..].starts_with(known.as_bytes())
                    && is_bordered(input, m.start(), m.start() + known.len())
            });
            if let Some(known) = shorter {
                found.push((m.start(), m.start() + known.len(), known.clone()));
                pos = m.start() + known.len();
            } else {
                pos = m.start() + 1;
            }
        }
        found
    }

    fn replace_dictionary(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());
        let mut last = 0;
        for (start, end, real) in self.dictionary_matches(input) {
            out.extend_from_slice(&input[last..start]);
            out.extend_from_slice(self.placeholder_of(&real).as_bytes());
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
                // A scrubber can match a value `learn` refuses (an all-digit
                // run, a too-short token): leaving the original bytes is the
                // only safe answer, panicking on a missing dictionary entry
                // would take the whole tool down.
                if self.forms.contains_key(text.as_str()) {
                    out.extend_from_slice(self.placeholder_of(&text).as_bytes());
                } else {
                    out.extend_from_slice(&input[start..end]);
                }
                last = end;
            }
            out.extend_from_slice(&input[last..]);
            input = out;
        }
        input
    }

    /// Replace learned values, then scrub unknown ones; both learn what they find.
    pub fn anonymize(&mut self, input: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return input.to_vec();
        }
        let replaced = self.replace_dictionary(input);
        self.scrub(replaced)
    }

    /// Replace learned values only, for `meta.json` where version strings must stay.
    pub fn anonymize_dictionary_only(&mut self, input: &[u8]) -> Vec<u8> {
        if !self.enabled {
            return input.to_vec();
        }
        self.replace_dictionary(input)
    }

    /// Byte offsets of every learned real value (in any form) left in `data`.
    pub fn leaks(&self, data: &[u8]) -> Vec<usize> {
        if !self.enabled {
            return Vec::new();
        }
        // A real value that equals a placeholder issued earlier cannot be told
        // apart from that placeholder, so it is not reported. Neither is a real
        // value found inside an issued placeholder (`test-vm` in `test-vm-001`):
        // `-` is a token border, so the match alone looks like a leak.
        self.dictionary_matches(data)
            .into_iter()
            .filter(|(start, end, real)| {
                !self.placeholders.contains(real) && !self.inside_placeholder(data, *start, *end)
            })
            .map(|(start, _, _)| start)
            .collect()
    }

    /// Whether `data[start..end]` lies within a bordered occurrence of an issued placeholder.
    fn inside_placeholder(&self, data: &[u8], start: usize, end: usize) -> bool {
        let len = end - start;
        self.placeholders.iter().any(|placeholder| {
            let placeholder = placeholder.as_bytes();
            placeholder.len() > len
                && (0..=(placeholder.len() - len).min(start)).any(|offset| {
                    let from = start - offset;
                    data[from..].starts_with(placeholder)
                        && is_bordered(data, from, from + placeholder.len())
                })
        })
    }
}

impl Default for Anonymizer {
    fn default() -> Self {
        Self::new()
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
    fn map_name_rewrites_the_bare_name_and_both_issue_key_forms() {
        // A site-chosen map alias: the bare name, the `map_` and the
        // `config_` issue-key forms all rewrite to one placeholder, the
        // prefixes of the issue keys stay so the decision core regenerates
        // the same keys.
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::MapName, "db_customerX_lun3");
        assert_eq!(
            text(&mut anon, "db_customerX_lun3"),
            "san-map-01",
            "the bare name"
        );
        assert_eq!(
            text(&mut anon, "map_db_customerX_lun3"),
            "map_san-map-01",
            "the map issue key"
        );
        assert_eq!(
            text(&mut anon, "config_db_customerX_lun3"),
            "config_san-map-01",
            "the config issue key"
        );
        // The message form (the name bordered by spaces) uses the bare name.
        assert_eq!(
            text(&mut anon, "map db_customerX_lun3 dead"),
            "map san-map-01 dead"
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
    fn dotted_value_is_not_replaced_inside_a_longer_dotted_number() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Revision, "4.0");
        let json = br#"{"daemon_version":"0.4.0","rev":"4.0","v":"4.0.1","t":"rev 4.0."}"#;
        assert_eq!(
            text(&mut anon, std::str::from_utf8(json).unwrap()),
            r#"{"daemon_version":"0.4.0","rev":"REV01","v":"4.0.1","t":"rev REV01."}"#
        );
        assert_eq!(anon.leaks(b"0.4.0 4.0.1"), Vec::<usize>::new());
    }

    #[test]
    fn longest_value_wins() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::StorageId, "storage");
        anon.learn(ValueKind::StorageId, "storage-pool-002");
        assert_eq!(text(&mut anon, "storage-pool-002:vm"), "san-storage-01:vm");
    }

    #[test]
    fn placeholder_equal_to_a_real_value_is_not_reused() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "test-vm-001");
        assert_eq!(text(&mut anon, "test-vm-001"), "test-vm-002");
    }

    #[test]
    fn placeholders_avoid_values_learned_later() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "test-vm-001");
        anon.learn(ValueKind::VmName, "test-vm-002");
        assert_eq!(
            text(&mut anon, "test-vm-001 test-vm-002"),
            "test-vm-003 test-vm-004"
        );
        assert_eq!(anon.leaks(b"test-vm-003 test-vm-004"), Vec::<usize>::new());
    }

    #[test]
    fn issued_placeholder_learned_later_is_not_a_leak() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "alpha");
        assert_eq!(text(&mut anon, "alpha"), "test-vm-001");
        // The real name of another VM happens to equal the placeholder issued above.
        anon.learn(ValueKind::VmName, "test-vm-001");
        assert_eq!(anon.leaks(b"test-vm-001 alpha"), vec![12]);
    }

    #[test]
    fn real_value_inside_a_placeholder_is_not_a_leak() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::VmName, "test-vm");
        anon.learn(ValueKind::VgName, "vg-san");
        assert_eq!(text(&mut anon, "test-vm vg-san"), "test-vm-001 vg-san-01");
        assert_eq!(anon.leaks(b"test-vm-001 vg-san-01:1"), Vec::<usize>::new());
        assert_eq!(anon.leaks(b"test-vm-001 test-vm x-vg-san"), vec![12, 22]);
    }

    #[test]
    fn numeric_and_common_words_are_not_learned() {
        let mut anon = Anonymizer::new();
        anon.learn(ValueKind::Revision, "4507");
        anon.learn(ValueKind::VgName, "pve");
        anon.learn(ValueKind::LvName, "data");
        anon.learn(ValueKind::StorageId, "local");
        let json = br#"{"t_ms":4507,"data":"pve","source":"show_config_local"}"#;
        assert_eq!(anon.anonymize(json), json);
    }

    #[test]
    fn long_wwn_form_is_scrubbed() {
        let mut anon = Anonymizer::new();
        assert_eq!(
            text(&mut anon, "wwn-0x600a0980000000000000000000004a52"),
            "wwn-360000000000000000000000000000001"
        );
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
    fn scrub_leaves_all_digit_values_that_learn_refuses() {
        // A fresh anonymizer scrubbing data that already carries an all-digit
        // WWID-shaped value (a placeholder from an earlier anonymization):
        // `learn` refuses all-digit values, so the scrubber must leave the
        // bytes as-is instead of panicking on a missing dictionary entry.
        let mut anon = Anonymizer::new();
        assert_eq!(
            text(&mut anon, &format!("wwid {WWID_PLACEHOLDER}")),
            format!("wwid {WWID_PLACEHOLDER}")
        );
    }

    #[test]
    fn anonymized_maps_json_keeps_structure() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../test-data/multipathd/show_maps_json/mpatha_active_mpathb_failed.json"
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
