//! Placeholder formats, in the style of the existing `test-data/`.

use super::ValueKind;

/// The `n`th placeholder (starting at 1) for values of `kind`.
pub(super) fn format(kind: ValueKind, n: u64) -> String {
    match kind {
        ValueKind::Wwid => format!("36{n:031}"),
        ValueKind::Wwn => format!("0x50000000{n:08}"),
        ValueKind::Serial => format!("SERIAL{n:06}"),
        ValueKind::NodeName => format!("pve{n:03}"),
        ValueKind::VmName => format!("test-vm-{n:03}"),
        ValueKind::VgName => format!("vg-san-{n:02}"),
        ValueKind::LvName => format!("lv-{n:04}"),
        ValueKind::StorageId => format!("san-storage-{n:02}"),
        ValueKind::MapName => format!("san-map-{n:02}"),
        ValueKind::Mac => format!("02:00:00:00:{:02x}:{:02x}", (n >> 8) & 0xff, n & 0xff),
        ValueKind::Uuid => format!("00000000-0000-0000-0000-{n:012}"),
        ValueKind::Ipv4 if n < 255 => format!("192.0.2.{n}"),
        ValueKind::Ipv4 => format!("198.18.{}.{}", (n >> 8) & 0xff, n & 0xff),
        ValueKind::Ipv6 => format!("2001:db8::{n:x}"),
        ValueKind::Vendor => format!("VENDOR{n:02}"),
        ValueKind::Product => format!("PRODUCT{n:02}"),
        ValueKind::Revision => format!("REV{n:02}"),
        ValueKind::Tag => format!("tag-{n:02}"),
    }
}
