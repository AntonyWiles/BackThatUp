//! Backup jobs: what to back up, where, how and when.
//!
//! - [`config`]: job definitions and run history (JSON in ProgramData).
//! - [`mirror`]: one-way exact copy; [`sync`]: two-way sync.
//! - [`schedule`]: when jobs run; [`watch`]: run when files change.
//! - [`runner`]: run a job; the agent loop that runs jobs by themselves.
//! - [`typescan`]: how many files and bytes of each file type a folder holds.

pub mod config;
pub mod fsutil;
pub mod mirror;
pub mod runner;
pub mod schedule;
pub mod selection;
pub mod sync;
pub mod typescan;
pub mod watch;

pub use config::{Config, Job, Kind, Retention, RunRecord, SkipList, State, Store, Vss};
pub use runner::{next_run, on_battery};
pub use schedule::{DAY_SHORT, Schedule, Window};
pub use typescan::{TypeStat, scan_types};
