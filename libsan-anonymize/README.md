# libsan-anonymize

Consistent anonymization of captured SAN data for `pve-san-capture` and
`pve-san-replay`.

The library replaces real values (WWIDs, WWNs, node/VM/storage/volume-group
names, MACs, UUIDs, IP addresses, SCSI vendor/product/revision strings, VM
tags) by placeholders in the style of the existing `test-data/` (for example
`test-vm-001`, `san-storage-01`, `vg-san-01`). The same real value always
gets the same placeholder within a run, and a leak check reports any learned
real value that survived, so a run can be verified before it is published.

Two layers do the work: a dictionary of real values learned from structured
sources, and pattern scrubbers for values nobody told the dictionary about.
The mapping lives in memory only.

```rust
use libsan_anonymize::{harvest_maps, harvest_vm_config, Anonymizer, ValueKind};

let mut anon = Anonymizer::new();
harvest_maps(&mut anon, maps_json);
harvest_vm_config(&mut anon, config_json);
anon.learn(ValueKind::NodeName, "pve001");

let anonymized = anon.anonymize(raw_line);
assert!(anon.leaks(&anonymized).is_empty());
```

Part of the `pve-san-fenced` project; see the repository `README.md` and the
crate documentation for the full API.
