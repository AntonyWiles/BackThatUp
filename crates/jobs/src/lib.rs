//! Backup jobs: what to back up, where, how and when.
//!
//! - [`config`]: job definitions and run history (JSON in ProgramData).
//! - [`mirror`]: one-way exact copy (or update: add only); [`sync`]: two-way
//!   sync; [`folders`]: versions as plain dated folders.
//! - [`schedule`]: when jobs run; [`watch`]: run when files change.
//! - [`runner`]: run a job; the agent loop that runs jobs by themselves.
//! - [`typescan`]: how many files and bytes of each file type a folder holds.

pub mod config;
pub mod coverage;
pub mod dest;
pub mod diskmgmt;
pub mod diskplan;
pub mod folders;
pub mod fsutil;
pub mod mirror;
pub mod netshares;
pub mod newpart;
pub mod runner;
pub mod schedule;
pub mod selection;
pub mod sync;
pub mod typescan;
pub mod vdisk;
mod vext;
pub mod watch;

pub use config::{
    CheckKind, CheckRecord, Checks, Config, Conflict, Job, Kind, PARTITION_DEFAULT_EXCLUDES, Retention, RunRecord, RunRoot,
    SkipList, State, Store, Vss,
};
pub use runner::{next_run, on_battery};
pub use schedule::{DAY_SHORT, Schedule, Window};
pub use typescan::{TypeStat, scan_types};
