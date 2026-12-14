//! Backup repository: content-defined chunking, deduplication, compression,
//! snapshots, restore and verification.
//!
//! A repository is a folder:
//!
//! ```text
//! config              JSON: format version, compression, chunker sizes
//! chunks/ab/abcd...   content-addressed objects, named by BLAKE3 of their plaintext
//! snapshots/<id>      one object per backup run: the file tree + chunk references
//! images/*.btuimg     partition images, one self-contained file per run (see container)
//! logs/YYYY-MM.log    what each backup, forget and prune did
//! lock                held open by the process that is changing the repository
//! ```
//!
//! Every chunk and snapshot is stored as an [`object`]: a small header plus an
//! optionally compressed payload. The header has room for an encryption flag,
//! which is not implemented yet.

pub mod archive;
pub mod backup;
pub mod browse;
pub mod container;
pub mod disk;
pub mod error;
pub mod forget;
pub mod ntfsimg;
pub mod ntfsresize;
pub mod ignore;
pub mod object;
pub mod pack;
pub mod partition;
pub mod pipeline;
pub mod protect;
pub mod rawdev;
pub mod readback;
pub mod repo;
pub mod restore;
pub mod snapshot;
pub mod split;
pub mod testrestore;
pub mod time;
mod unpreserved;
pub mod verify;

pub use error::{Error, Result};
pub use ignore::Ignore;
pub use object::Compression;
pub use repo::Repo;
pub use snapshot::{ChunkId, ImageBlock, PartitionImage, PartitionInfo, Snapshot};
