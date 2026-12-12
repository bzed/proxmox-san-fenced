//! The retained multipathd config of the monitored maps.
//!
//! The driver reads the merged config again on every poll, but a single poll
//! can deliver a worse picture than the previous one: a map without any path
//! device reports `vend`/`prod` `"##"`, so its `devices` entry no longer
//! matches and the merge falls back to `defaults`; a failed config query
//! delivers no maps at all; a map whose paths are all gone has no slave
//! symlinks to read the transport from. Replacing the stored configs
//! wholesale would turn each of these into a changed config exactly when the
//! map fails, so [`ConfigStore`] merges instead:
//!
//! - A map whose identity is unknown (absent from the last maps reply, or
//!   `vend`/`prod` missing or `"##"`) keeps its stored config; a new config
//!   is only inserted when none is stored yet.
//! - A map with a known identity takes the new config, but keeps the
//!   previous `transport` when the new one is `Other` and the previous
//!   `path_timeouts` when the new list is empty.
//! - Names missing from the new set are kept; [`ConfigStore::forget`] drops
//!   a name where the core drops the map's phase.
//!
//! Residual risk: a config that is changed in the middle of an outage is not
//! seen until the map is healthy again; the runtime `queueing` field still
//! decides the kill.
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

use std::collections::BTreeMap;

use super::map::MultipathMap;
use super::types::{MapConfig, Transport};

/// The placeholder multipathd reports for the vendor and product of a map
/// without path devices.
const NO_IDENTITY: &str = "##";

/// The retained configs, keyed by map name.
#[derive(Debug, Default)]
pub(super) struct ConfigStore {
    configs: BTreeMap<String, MapConfig>,
}

/// Whether a `vend`/`prod` value names a real device.
fn known_value(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != NO_IDENTITY)
}

impl ConfigStore {
    /// The retained config of a map.
    pub(super) fn get(&self, name: &str) -> Option<&MapConfig> {
        self.configs.get(name)
    }

    /// All retained configs, by map name.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &MapConfig)> {
        self.configs.iter()
    }

    /// Drops the retained config of a map.
    pub(super) fn forget(&mut self, name: &str) {
        self.configs.remove(name);
    }

    /// Merges a new config observation into the store; `maps` is the last
    /// successful maps reply the identity check looks at.
    pub(super) fn update(
        &mut self,
        new: &BTreeMap<String, MapConfig>,
        maps: &BTreeMap<String, MultipathMap>,
    ) {
        for (name, config) in new {
            let identity_known = maps.get(name).is_some_and(|map| {
                known_value(map.vend.as_deref()) && known_value(map.prod.as_deref())
            });
            let Some(previous) = self.configs.get(name) else {
                self.configs.insert(name.clone(), config.clone());
                continue;
            };
            if !identity_known {
                continue;
            }
            let mut merged = config.clone();
            if merged.transport == Transport::Other {
                merged.transport = previous.transport.clone();
            }
            if merged.path_timeouts.is_empty() {
                merged.path_timeouts = previous.path_timeouts.clone();
            }
            self.configs.insert(name.clone(), merged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fencing::PathTimeouts;

    fn config(no_path_retry: &str, transport: Transport) -> MapConfig {
        MapConfig {
            name: "mpatha".to_string(),
            no_path_retry: Some(no_path_retry.to_string()),
            polling_interval_s: Some(5),
            dev_loss_tmo: None,
            fast_io_fail_tmo: Some("5".to_string()),
            queue_without_daemon: None,
            transport,
            path_timeouts: Vec::new(),
        }
    }

    fn rport() -> Vec<PathTimeouts> {
        vec![PathTimeouts::FcRport {
            rport: "rport-6:0-0".to_string(),
            port_state: Some("Online".to_string()),
            dev_loss_tmo: Some("66".to_string()),
            fast_io_fail_tmo: Some("5".to_string()),
        }]
    }

    fn maps(vend: Option<&str>, prod: Option<&str>) -> BTreeMap<String, MultipathMap> {
        let mut map = crate::fencing::testutil::map("mpatha", None, true);
        map.vend = vend.map(str::to_string);
        map.prod = prod.map(str::to_string);
        [("mpatha".to_string(), map)].into()
    }

    fn set(configs: Vec<MapConfig>) -> BTreeMap<String, MapConfig> {
        configs
            .into_iter()
            .map(|config| (config.name.clone(), config))
            .collect()
    }

    fn stored(store: &ConfigStore) -> BTreeMap<String, MapConfig> {
        store
            .iter()
            .map(|(name, config)| (name.clone(), config.clone()))
            .collect()
    }

    #[test]
    fn unknown_identity_keeps_the_stored_config() {
        let mut full = config("15", Transport::Fc);
        full.path_timeouts = rport();
        let mut store = ConfigStore::default();
        store.update(&set(vec![full.clone()]), &maps(Some("LIO"), Some("LUN")));
        // The `##` poll falls back to the defaults and finds no slaves.
        let degraded = config("queue", Transport::Other);
        store.update(&set(vec![degraded.clone()]), &maps(Some("##"), Some("##")));
        assert_eq!(stored(&store), set(vec![full.clone()]));
        // A map missing from the reply, or without vend/prod, is the same.
        store.update(&set(vec![degraded.clone()]), &BTreeMap::new());
        store.update(&set(vec![degraded.clone()]), &maps(None, None));
        assert_eq!(stored(&store), set(vec![full]));
        // Without a stored config the first one is taken.
        let mut fresh = ConfigStore::default();
        fresh.update(&set(vec![degraded.clone()]), &maps(Some("##"), Some("##")));
        assert_eq!(stored(&fresh), set(vec![degraded]));
    }

    #[test]
    fn known_identity_takes_the_new_config_but_keeps_the_transport_data() {
        let mut full = config("15", Transport::Fc);
        full.path_timeouts = rport();
        let mut store = ConfigStore::default();
        store.update(&set(vec![full]), &maps(Some("LIO"), Some("LUN")));
        let mut changed = config("12", Transport::Other);
        store.update(&set(vec![changed.clone()]), &maps(Some("LIO"), Some("LUN")));
        changed.transport = Transport::Fc;
        changed.path_timeouts = rport();
        assert_eq!(stored(&store), set(vec![changed]));
        // A recognised transport and new timeouts replace the old ones.
        let mut iscsi = config("12", Transport::Iscsi);
        iscsi.path_timeouts = vec![PathTimeouts::IscsiSession {
            session: "session2".to_string(),
            recovery_tmo: Some("15".to_string()),
            ping_tmo: Some("5".to_string()),
            recv_tmo: Some("5".to_string()),
        }];
        store.update(&set(vec![iscsi.clone()]), &maps(Some("LIO"), Some("LUN")));
        assert_eq!(stored(&store), set(vec![iscsi]));
    }

    #[test]
    fn missing_names_are_kept_until_forgotten() {
        let full = config("15", Transport::Fc);
        let mut store = ConfigStore::default();
        store.update(&set(vec![full.clone()]), &maps(Some("LIO"), Some("LUN")));
        store.update(&BTreeMap::new(), &maps(Some("LIO"), Some("LUN")));
        assert_eq!(stored(&store), set(vec![full]));
        store.forget("mpatha");
        assert_eq!(stored(&store), BTreeMap::new());
    }
}
