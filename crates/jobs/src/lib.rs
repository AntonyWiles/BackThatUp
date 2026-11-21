//! Backup jobs: what to back up, where, how and when.
//!
//! - [`config`]: job definitions and run history (JSON in ProgramData).
//! - [`mirror`]: one-way exact copy; [`sync`]: two-way sync.
//! - [`schedule`]: when jobs run; [`watch`]: run when files change.
//! - [`runner`]: run a job; the agent loop that runs jobs by themselves.

pub mod config;
pub mod fsutil;
pub mod mirror;
pub mod runner;
pub mod schedule;
pub mod selection;
pub mod sync;
pub mod watch;

pub use config::{Config, Job, Kind, Retention, RunRecord, State, Store, Vss};
pub use schedule::Schedule;
