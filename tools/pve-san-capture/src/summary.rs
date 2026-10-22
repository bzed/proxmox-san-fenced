//! Human-readable timeline built from the derived events.

use crate::events::{Event, TimedEvent};
use crate::kill::{KillOutcome, KillReport};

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

fn at(t_ms: Option<u64>) -> String {
    t_ms.map_or("-".to_string(), |t| {
        format!("+{}.{:03}s", t / 1000, t % 1000)
    })
}

/// One line per event: `+{secs}.{ms:03}s {description}`, then the kill section.
pub(crate) fn render_summary(
    scenario: &str,
    events: &[TimedEvent],
    kill: Option<&KillReport>,
) -> String {
    let mut out = format!("scenario: {scenario}\n");
    for timed in events {
        let t = at(Some(timed.t_ms));
        out.push_str(&format!("{t} {}\n", describe(&timed.event)));
    }
    if let Some(report) = kill {
        let outcome = match &report.outcome {
            KillOutcome::NotTriggered { reason } => format!("not-triggered: {reason}"),
            KillOutcome::Refused { reason } => format!("refused: {reason}"),
            KillOutcome::SentStillAlive => "sent-still-alive".to_string(),
            KillOutcome::Killed => "killed".to_string(),
        };
        out.push_str(&format!(
            "kill: pid {} map {} ({})\n  triggered: {}\n  sent: {}\n  gone: {}\n  outcome: {outcome}\n",
            report.pid,
            report.map,
            report.when,
            at(report.triggered_ms),
            at(report.sent_ms),
            at(report.gone_ms),
        ));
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
            render_summary("all-fc", &events, None),
            "scenario: all-fc\n\
             +12.345s mpatha queueing: 15 chk -> 67 sec\n\
             +13.000s qemu 10: D -> gone\n"
        );
    }

    #[test]
    fn summary_kill_section() {
        let report = KillReport {
            pid: 5,
            map: "mpatha".to_string(),
            when: "queueing-off".to_string(),
            triggered_ms: Some(1000),
            sent_ms: Some(1000),
            gone_ms: None,
            outcome: KillOutcome::SentStillAlive,
        };
        assert_eq!(
            render_summary("s", &[], Some(&report)),
            "scenario: s\n\
             kill: pid 5 map mpatha (queueing-off)\n  triggered: +1.000s\n  sent: +1.000s\n  gone: -\n  outcome: sent-still-alive\n"
        );
    }
}
