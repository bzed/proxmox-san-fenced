//! Human-readable timeline built from the derived events.

use crate::events::{Event, TimedEvent};

fn show(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("-")
}

fn describe(event: &Event) -> String {
    match event {
        Event::MapAppeared { map } => format!("{map} appeared"),
        Event::MapVanished { map } => format!("{map} vanished"),
        Event::MapQueueing { map, from, to } => {
            format!("{map} queueing: {} -> {}", show(from), show(to))
        }
        Event::MapDmState { map, from, to } => {
            format!("{map} dm_st: {} -> {}", show(from), show(to))
        }
        Event::MapDead { map, dead } => format!("{map} dead: {dead}"),
        Event::MapPathCount { map, from, to } => format!("{map} paths: {from} -> {to}"),
        Event::PathState {
            map,
            dev,
            dm_st: None,
            chk_st: None,
        } => format!("{map} path {dev}: gone"),
        Event::PathState {
            map,
            dev,
            dm_st,
            chk_st,
        } => format!(
            "{map} path {dev}: dm_st={} chk_st={}",
            show(dm_st),
            show(chk_st)
        ),
        Event::FcPortState { port, from, to } => {
            format!("fc {port}: {} -> {}", show(from), show(to))
        }
        Event::QemuState { pid, from, to } => {
            let state = |s: &Option<char>| s.map_or("gone".to_string(), String::from);
            format!("qemu {pid}: {} -> {}", state(from), state(to))
        }
        Event::ProbeBlocked { source } => format!("probe {source} blocked"),
        Event::ProbeRecovered { source } => format!("probe {source} recovered"),
    }
}

/// One line per event: `+{secs}.{ms:03}s {description}`.
pub(crate) fn render_summary(scenario: &str, events: &[TimedEvent]) -> String {
    let mut out = format!("scenario: {scenario}\n");
    for timed in events {
        let (secs, ms) = (timed.t_ms / 1000, timed.t_ms % 1000);
        out.push_str(&format!("+{secs}.{ms:03}s {}\n", describe(&timed.event)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_lines() {
        let events = vec![
            TimedEvent {
                t_ms: 12_345,
                event: Event::MapQueueing {
                    map: "mpatha".to_string(),
                    from: Some("15 chk".to_string()),
                    to: Some("67 sec".to_string()),
                },
            },
            TimedEvent {
                t_ms: 13_000,
                event: Event::QemuState {
                    pid: 10,
                    from: Some('D'),
                    to: None,
                },
            },
        ];
        assert_eq!(
            render_summary("all-fc", &events),
            "scenario: all-fc\n\
             +12.345s mpatha queueing: 15 chk -> 67 sec\n\
             +13.000s qemu 10: D -> gone\n"
        );
    }
}
