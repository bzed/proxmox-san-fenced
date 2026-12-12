//! The pure decision core of the SAN fencer.
//!
//! This module tree turns timed observations into fencing actions. It is
//! deliberately free of I/O, clocks and global state: every function here is
//! a pure state machine over its inputs, so recorded incidents can be replayed
//! exactly (see `docs/superpowers/specs/2026-10-22-vm-level-fencing-design.md`
//! and `docs/superpowers/specs/2026-12-07-fencing-recorder-design.md`).
//!
//! # Invariants
//!
//! - No module in this tree may use `tokio`, `std::fs`,
//!   `std::time::Instant`/`SystemTime` or the global status tracker. Time is
//!   always an input (`now_ms`), never read from a clock.
//! - The core never performs I/O itself; it returns [`Action`]s that the
//!   driver carries out and feeds back as [`Observation`]s.
//! - [`FencingCore::step`] is deterministic: the same observation sequence
//!   and timestamps always produce the same actions.

mod config_store;
mod core;
mod discovery;
mod episodes;
mod kills;
mod map;
mod pid_watch;
mod policy;
#[cfg(test)]
pub(crate) mod testutil;
#[allow(dead_code)] // the config policy uses it from the next commit
mod timeouts;
mod trigger;
mod types;

pub use core::FencingCore;
pub use map::{
    assess, parse_multipathd_response, queue_releases_io, queues_forever, MapHealth, MapNote,
    MultipathMap, Queueing,
};
pub use types::{
    Action, CoreOptions, EscalationReason, IssueLevel, KillOutcome, Liveness, MapConfig,
    Observation, PathTimeouts, Transport,
};
