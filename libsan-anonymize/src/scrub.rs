//! Pattern scrubbers for identifying values the dictionary does not know.

use std::net::Ipv6Addr;

use regex::bytes::Regex;

use super::ValueKind;

/// One pattern and the kind of value it finds.
pub(super) struct Scrubber {
    pub(super) kind: ValueKind,
    pub(super) regex: Regex,
    accept: fn(&[u8]) -> bool,
}

impl Scrubber {
    /// Whether a regex match is really a value of this scrubber's kind.
    pub(super) fn accepts(&self, candidate: &[u8]) -> bool {
        (self.accept)(candidate)
    }
}

fn always(_: &[u8]) -> bool {
    true
}

fn ipv4_octets_in_range(candidate: &[u8]) -> bool {
    candidate
        .split(|&b| b == b'.')
        .all(|octet| std::str::from_utf8(octet).is_ok_and(|s| s.parse::<u8>().is_ok()))
}

/// IPv6 only if it has `::` or all eight groups, so `10:00:00` never matches.
fn is_ipv6(candidate: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(candidate) else {
        return false;
    };
    (text.contains("::") || text.split(':').count() == 8) && text.parse::<Ipv6Addr>().is_ok()
}

/// The scrubbers in the order they are applied.
pub(super) fn scrubbers() -> Vec<Scrubber> {
    let build = |kind, pattern: &str, accept| Scrubber {
        kind,
        regex: Regex::new(&format!("(?i-u){pattern}")).expect("scrubber pattern is valid"),
        accept,
    };
    vec![
        build(ValueKind::Mac, "[0-9a-f]{2}(?::[0-9a-f]{2}){5}", always),
        build(
            ValueKind::Uuid,
            "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}",
            always,
        ),
        // A leading nibble of 0 is not a valid NAA WWN; it is a LUN id like `lun_hex`.
        build(ValueKind::Wwn, "0x[1-9a-f][0-9a-f]{15}", always),
        build(ValueKind::Wwid, "3[0-9a-f]{32}", always),
        // `wwn-0x6…` style names of a 128-bit NAA identifier.
        build(ValueKind::Wwid, "0x6[0-9a-f]{31}", always),
        build(
            ValueKind::Ipv4,
            "[0-9]{1,3}(?:[.][0-9]{1,3}){3}",
            ipv4_octets_in_range,
        ),
        build(ValueKind::Ipv6, "[0-9a-f:]{3,}", is_ipv6),
    ]
}
