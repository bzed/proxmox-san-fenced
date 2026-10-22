//! Derivation of state change events from successive samples.
//!
//! The first observation of each kind only records state, so a run that
//! starts mid-outage does not report the existing state as a change.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::Serialize;

use crate::maps::{is_dead, Map};
use crate::probe::{ProbeRecord, ProbeStatus};

#[derive(Serialize, Debug, PartialEq)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub(crate) enum Event {
    MapAppeared {
        map: String,
    },
    MapVanished {
        map: String,
    },
    MapQueueing {
        map: String,
        from: Option<String>,
        to: Option<String>,
    },
    MapDmState {
        map: String,
        from: Option<String>,
        to: Option<String>,
    },
    MapDead {
        map: String,
        dead: bool,
    },
    MapPathCount {
        map: String,
        from: usize,
        to: usize,
    },
    /// New state of a path; both `None` means the path is gone.
    PathState {
        map: String,
        dev: String,
        dm_st: Option<String>,
        chk_st: Option<String>,
    },
    FcPortState {
        port: String,
        from: Option<String>,
        to: Option<String>,
    },
    /// `None` is a process that is gone.
    QemuState {
        pid: i32,
        from: Option<char>,
        to: Option<char>,
    },
    ProbeBlocked {
        source: String,
    },
    ProbeRecovered {
        source: String,
    },
}

#[derive(Serialize, Debug, PartialEq)]
pub(crate) struct TimedEvent {
    pub(crate) t_ms: u64,
    #[serde(flatten)]
    pub(crate) event: Event,
}

type PathStates = BTreeMap<String, (Option<String>, Option<String>)>;

struct MapSnapshot {
    queueing: Option<String>,
    dm_st: Option<String>,
    dead: bool,
    paths: usize,
    path_states: PathStates,
}

impl MapSnapshot {
    fn of(map: &Map) -> Self {
        let path_states = map
            .path_groups
            .iter()
            .flatten()
            .flat_map(|group| group.paths.iter().flatten())
            .filter_map(|path| {
                let dev = path.dev.clone()?;
                Some((dev, (path.dm_st.clone(), path.chk_st.clone())))
            })
            .collect();
        Self {
            queueing: map.queueing.clone(),
            dm_st: map.dm_st.clone(),
            dead: is_dead(map),
            paths: usize::try_from(map.paths.unwrap_or(0)).unwrap_or(usize::MAX),
            path_states,
        }
    }
}

/// Turns successive samples into [`TimedEvent`]s.
pub(crate) struct EventDeriver {
    maps: Option<BTreeMap<String, MapSnapshot>>,
    fc_ports: Option<BTreeMap<String, String>>,
    qemu: Option<BTreeMap<i32, Option<char>>>,
    blocked: HashSet<String>,
}

impl EventDeriver {
    pub(crate) fn new() -> Self {
        Self {
            maps: None,
            fc_ports: None,
            qemu: None,
            blocked: HashSet::new(),
        }
    }

    pub(crate) fn on_maps(&mut self, t_ms: u64, maps: &[Map]) -> Vec<TimedEvent> {
        let current: BTreeMap<String, MapSnapshot> = maps
            .iter()
            .map(|map| (map.name.clone(), MapSnapshot::of(map)))
            .collect();
        let Some(previous) = self.maps.replace(current) else {
            return Vec::new();
        };
        let current = self.maps.as_ref().expect("just stored");

        let mut events = Vec::new();
        let names: BTreeSet<&String> = previous.keys().chain(current.keys()).collect();
        for name in names {
            let map = name.clone();
            match (previous.get(name), current.get(name)) {
                (Some(_), None) => events.push(Event::MapVanished { map }),
                (None, Some(_)) => events.push(Event::MapAppeared { map }),
                (Some(old), Some(new)) => {
                    if old.queueing != new.queueing {
                        events.push(Event::MapQueueing {
                            map: map.clone(),
                            from: old.queueing.clone(),
                            to: new.queueing.clone(),
                        });
                    }
                    if old.dm_st != new.dm_st {
                        events.push(Event::MapDmState {
                            map: map.clone(),
                            from: old.dm_st.clone(),
                            to: new.dm_st.clone(),
                        });
                    }
                    if old.dead != new.dead {
                        events.push(Event::MapDead {
                            map: map.clone(),
                            dead: new.dead,
                        });
                    }
                    if old.paths != new.paths {
                        events.push(Event::MapPathCount {
                            map: map.clone(),
                            from: old.paths,
                            to: new.paths,
                        });
                    }
                    let devs: BTreeSet<&String> = old
                        .path_states
                        .keys()
                        .chain(new.path_states.keys())
                        .collect();
                    for dev in devs {
                        let (before, after) = (old.path_states.get(dev), new.path_states.get(dev));
                        if before != after {
                            let (dm_st, chk_st) = after.cloned().unwrap_or_default();
                            events.push(Event::PathState {
                                map: map.clone(),
                                dev: dev.clone(),
                                dm_st,
                                chk_st,
                            });
                        }
                    }
                }
                (None, None) => {}
            }
        }
        events
            .into_iter()
            .map(|event| TimedEvent { t_ms, event })
            .collect()
    }

    pub(crate) fn on_fc_ports(
        &mut self,
        t_ms: u64,
        states: &[(String, String)],
    ) -> Vec<TimedEvent> {
        let current: BTreeMap<String, String> = states.iter().cloned().collect();
        let Some(previous) = self.fc_ports.replace(current) else {
            return Vec::new();
        };
        let current = self.fc_ports.as_ref().expect("just stored");
        let ports: BTreeSet<&String> = previous.keys().chain(current.keys()).collect();
        ports
            .into_iter()
            .filter(|port| previous.get(*port) != current.get(*port))
            .map(|port| TimedEvent {
                t_ms,
                event: Event::FcPortState {
                    port: port.clone(),
                    from: previous.get(port).cloned(),
                    to: current.get(port).cloned(),
                },
            })
            .collect()
    }

    pub(crate) fn on_qemu(&mut self, t_ms: u64, states: &[(i32, Option<char>)]) -> Vec<TimedEvent> {
        let current: BTreeMap<i32, Option<char>> = states.iter().copied().collect();
        let Some(previous) = self.qemu.replace(current) else {
            return Vec::new();
        };
        let current = self.qemu.as_ref().expect("just stored");
        current
            .iter()
            .filter(|(pid, state)| previous.get(pid).is_some_and(|old| old != *state))
            .map(|(pid, state)| TimedEvent {
                t_ms,
                event: Event::QemuState {
                    pid: *pid,
                    from: previous[pid],
                    to: *state,
                },
            })
            .collect()
    }

    pub(crate) fn on_probe(&mut self, record: &ProbeRecord) -> Vec<TimedEvent> {
        let event = match record.status {
            ProbeStatus::Timeout if self.blocked.insert(record.source.clone()) => {
                Event::ProbeBlocked {
                    source: record.source.clone(),
                }
            }
            ProbeStatus::Completed if self.blocked.remove(&record.source) => {
                Event::ProbeRecovered {
                    source: record.source.clone(),
                }
            }
            ProbeStatus::Timeout
            | ProbeStatus::Completed
            | ProbeStatus::StillBlocked
            | ProbeStatus::SpawnFailed => return Vec::new(),
        };
        vec![TimedEvent {
            t_ms: record.start_ms,
            event,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maps::{parse_maps, Map};
    use crate::probe::{ProbeRecord, ProbeStatus};

    fn fixture(name: &str) -> Vec<Map> {
        let path = format!(
            "{}/../../test-data/multipathd/show_maps_json/{name}.json",
            env!("CARGO_MANIFEST_DIR")
        );
        parse_maps(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn events(timed: Vec<TimedEvent>) -> Vec<Event> {
        timed.into_iter().map(|t| t.event).collect()
    }

    fn s(value: &str) -> Option<String> {
        Some(value.to_string())
    }

    fn record(status: ProbeStatus) -> ProbeRecord {
        ProbeRecord {
            source: "vgs".to_string(),
            seq: 0,
            start_ms: 5,
            duration_ms: 0,
            status,
            exit_code: None,
        }
    }

    #[test]
    fn first_observation_emits_nothing() {
        let mut deriver = EventDeriver::new();
        assert!(deriver
            .on_maps(0, &fixture("all_active_running"))
            .is_empty());
        assert!(deriver
            .on_fc_ports(0, &[("host1".to_string(), "Online".to_string())])
            .is_empty());
        assert!(deriver.on_qemu(0, &[(10, Some('S'))]).is_empty());
    }

    #[test]
    fn map_transition_sequence() {
        let mut deriver = EventDeriver::new();
        deriver.on_maps(0, &fixture("all_active_running"));

        let mut expected: Vec<Event> = vec![
            Event::MapQueueing {
                map: "mpatha".to_string(),
                from: s("15 chk"),
                to: s("67 sec"),
            },
            Event::MapDead {
                map: "mpatha".to_string(),
                dead: true,
            },
            Event::MapPathCount {
                map: "mpatha".to_string(),
                from: 16,
                to: 0,
            },
        ];
        for dev in "bcdefghi".chars() {
            expected.push(Event::PathState {
                map: "mpatha".to_string(),
                dev: format!("sd{dev}"),
                dm_st: s("failed"),
                chk_st: s("faulty"),
            });
        }
        for dev in "jklmnopq".chars() {
            expected.push(Event::PathState {
                map: "mpatha".to_string(),
                dev: format!("sd{dev}"),
                dm_st: None,
                chk_st: None,
            });
        }
        let timed = deriver.on_maps(1000, &fixture("paths_disappear_failing"));
        assert!(timed.iter().all(|t| t.t_ms == 1000));
        assert_eq!(events(timed), expected);

        let mut expected: Vec<Event> = vec![Event::MapQueueing {
            map: "mpatha".to_string(),
            from: s("67 sec"),
            to: s("off"),
        }];
        for dev in "bcdefghi".chars() {
            expected.push(Event::PathState {
                map: "mpatha".to_string(),
                dev: format!("sd{dev}"),
                dm_st: None,
                chk_st: None,
            });
        }
        assert_eq!(
            events(deriver.on_maps(2000, &fixture("paths_disappear_failed"))),
            expected
        );
    }

    #[test]
    fn map_vanishes() {
        let mut deriver = EventDeriver::new();
        deriver.on_maps(0, &fixture("mpatha_active_mpathb_failed"));
        let only_a: Vec<Map> = fixture("mpatha_active_mpathb_failed")
            .into_iter()
            .filter(|m| m.name == "mpatha")
            .collect();
        assert_eq!(
            events(deriver.on_maps(1000, &only_a)),
            vec![Event::MapVanished {
                map: "mpathb".to_string()
            }]
        );
    }

    #[test]
    fn qemu_gone() {
        let mut deriver = EventDeriver::new();
        deriver.on_qemu(0, &[(10, Some('S'))]);
        assert_eq!(
            events(deriver.on_qemu(1, &[(10, Some('D'))])),
            vec![Event::QemuState {
                pid: 10,
                from: Some('S'),
                to: Some('D')
            }]
        );
        assert_eq!(
            events(deriver.on_qemu(2, &[(10, None)])),
            vec![Event::QemuState {
                pid: 10,
                from: Some('D'),
                to: None
            }]
        );
    }

    #[test]
    fn probe_block_and_recover() {
        let mut deriver = EventDeriver::new();
        let blocked = |d: &mut EventDeriver, status| events(d.on_probe(&record(status)));
        assert_eq!(
            blocked(&mut deriver, ProbeStatus::Timeout),
            vec![Event::ProbeBlocked {
                source: "vgs".to_string()
            }]
        );
        assert_eq!(blocked(&mut deriver, ProbeStatus::StillBlocked), vec![]);
        assert_eq!(
            blocked(&mut deriver, ProbeStatus::Completed),
            vec![Event::ProbeRecovered {
                source: "vgs".to_string()
            }]
        );
    }
}
