//! Model of `multipathd show maps json` and the state checks built on it.

use serde::Deserialize;

/// One multipath map as reported by `show maps json`.
#[derive(Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct Map {
    pub(crate) name: String,
    pub(crate) uuid: String,
    pub(crate) queueing: Option<String>,
    pub(crate) features: Option<String>,
    pub(crate) dm_st: Option<String>,
    /// The `paths` counter multipathd reports for the map.
    pub(crate) paths: Option<u64>,
    pub(crate) path_groups: Option<Vec<PathGroup>>,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct PathGroup {
    pub(crate) dm_st: Option<String>,
    pub(crate) paths: Option<Vec<MapPath>>,
}

#[derive(Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct MapPath {
    pub(crate) dev: Option<String>,
    pub(crate) dm_st: Option<String>,
    pub(crate) chk_st: Option<String>,
}

#[derive(Deserialize)]
struct MapsDocument {
    maps: Vec<Map>,
}

/// Parse a `show maps json` document; `None` if it is not one.
pub(crate) fn parse_maps(json: &str) -> Option<Vec<Map>> {
    serde_json::from_str::<MapsDocument>(json)
        .ok()
        .map(|doc| doc.maps)
}

/// The `queueing` field of a map, decoded.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Queueing {
    Checks(u32),
    Seconds(u32),
    Off,
    On,
    Undefined,
    Unknown(String),
}

impl Queueing {
    pub(crate) fn parse(value: &str) -> Queueing {
        match value {
            "off" => return Queueing::Off,
            "on" => return Queueing::On,
            "-" => return Queueing::Undefined,
            _ => {}
        }
        match value.split_once(' ') {
            Some((n, "chk")) => n.parse().map(Queueing::Checks),
            Some((n, "sec")) => n.parse().map(Queueing::Seconds),
            _ => return Queueing::Unknown(value.to_string()),
        }
        .unwrap_or_else(|_| Queueing::Unknown(value.to_string()))
    }
}

/// Same semantics as `is_map_dead` in the daemon, without its status side effects.
///
/// A map without `path_groups` is alive. A group whose `dm_st` is offline or
/// failed is skipped. A path is usable unless its `dm_st` is failed, faulty
/// or ghost; a missing path `dm_st` counts as usable. A map with no usable
/// path in any group, including a map without groups, is dead.
pub(crate) fn is_dead(map: &Map) -> bool {
    let Some(groups) = &map.path_groups else {
        return false;
    };
    !groups.iter().any(|group| {
        let group_alive = group
            .dm_st
            .as_deref()
            .is_none_or(|st| st != "offline" && st != "failed");
        group_alive
            && group.paths.as_ref().is_some_and(|paths| {
                paths.iter().any(|path| {
                    path.dm_st
                        .as_deref()
                        .is_none_or(|st| !matches!(st, "failed" | "faulty" | "ghost"))
                })
            })
    })
}

/// No map is counting down and no path is failed.
pub(crate) fn is_settled(maps: &[Map]) -> bool {
    maps.iter().all(|map| {
        let counting_down = map
            .queueing
            .as_deref()
            .is_some_and(|q| matches!(Queueing::parse(q), Queueing::Seconds(_)));
        let path_failed = map
            .path_groups
            .iter()
            .flatten()
            .flat_map(|group| group.paths.iter().flatten())
            .any(|path| {
                path.dm_st.as_deref() == Some("failed")
                    || matches!(
                        path.chk_st.as_deref(),
                        Some("faulty" | "shaky" | "i/o timeout")
                    )
            });
        !counting_down && !path_failed
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<Map> {
        let path = format!(
            "{}/../../test-data/multipathd/show_maps_json/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        parse_maps(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn queueing_values_parse() {
        let parsed: Vec<Queueing> = ["15 chk", "67 sec", "off", "on", "-", "x"]
            .into_iter()
            .map(Queueing::parse)
            .collect();
        assert_eq!(
            parsed,
            vec![
                Queueing::Checks(15),
                Queueing::Seconds(67),
                Queueing::Off,
                Queueing::On,
                Queueing::Undefined,
                Queueing::Unknown("x".to_string()),
            ]
        );
    }

    #[test]
    fn dead_maps_match_daemon_semantics() {
        let dead = |name: &str| -> Vec<(String, bool)> {
            fixture(name)
                .iter()
                .map(|m| (m.name.clone(), is_dead(m)))
                .collect()
        };
        let one = |dead: bool| vec![("mpatha".to_string(), dead)];
        assert_eq!(dead("failed_all_timeout"), one(true));
        assert_eq!(dead("failed_ghost_only"), one(true));
        assert_eq!(dead("paths_disappear_failed"), one(true));
        assert_eq!(
            dead("mpatha_active_mpathb_failed"),
            vec![("mpatha".to_string(), false), ("mpathb".to_string(), true)]
        );
        assert_eq!(dead("all_active_running"), one(false));
        assert_eq!(dead("disabled_pg_active_path"), one(false));
        assert_eq!(dead("some_undef_some_active"), one(false));
    }

    #[test]
    fn settled_detection() {
        let settled: Vec<(&str, bool)> = [
            "all_active_running",
            "paths_disappear_failed",
            "paths_disappear_failing",
            "failed_all_timeout",
            "mpatha_active_mpathb_failed",
        ]
        .into_iter()
        .map(|name| (name, is_settled(&fixture(name))))
        .collect();
        assert_eq!(
            settled,
            vec![
                ("all_active_running", true),
                ("paths_disappear_failed", true),
                ("paths_disappear_failing", false),
                ("failed_all_timeout", false),
                ("mpatha_active_mpathb_failed", false),
            ]
        );
    }
}
