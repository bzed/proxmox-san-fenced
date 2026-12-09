//! Slow sources, each sampled by its own task.
//!
//! A slow probe can hang for the whole probe timeout (`vgs` while a map is
//! queueing). Each slow source runs in its own task with its own
//! `ProbeRunner`, so such a hang delays neither the fast samples nor the
//! other slow sources. The tasks only run probes; everything is recorded by
//! the capture loop, which receives the results over a channel.

use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::MissedTickBehavior;

use super::Executed;
use crate::probe::ProbeRunner;
use crate::sources::Source;

/// Start sampling every `(source, first seq)` each `every`. Dropping the
/// returned set stops the sampling.
pub(super) fn spawn(
    sources: Vec<(Source, u64)>,
    every: Duration,
    runner: &ProbeRunner,
) -> (JoinSet<()>, mpsc::UnboundedReceiver<Executed>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut tasks = JoinSet::new();
    for (source, first_seq) in sources {
        let tx = tx.clone();
        // A clone shares the blocked table, so a source still hanging from
        // the baseline is reported as blocked instead of started again.
        let mut runner = runner.clone();
        tasks.spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            for seq in first_seq.. {
                ticker.tick().await;
                let (record, outcome) = runner.run(&source.name, seq, source.spec.clone()).await;
                if tx.send((source.clone(), record, outcome)).is_err() {
                    break;
                }
            }
        });
    }
    (tasks, rx)
}
