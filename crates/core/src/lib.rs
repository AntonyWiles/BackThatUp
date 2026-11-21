//! Backup repository: content-defined chunking, deduplication, compression,
//! snapshots, restore and verification.
//!
//! A repository is a folder:
//!
//! ```text
//! config              JSON: format version, compression, chunker sizes
//! chunks/ab/abcd...   content-addressed objects, named by BLAKE3 of their plaintext
//! snapshots/<id>      one object per backup run: the file tree + chunk references
//! ```
//!
//! Every chunk and snapshot is stored as an [`object`]: a small header plus an
//! optionally compressed payload. The header has room for an encryption flag,
//! which is not implemented yet.

pub mod backup;
pub mod error;
pub mod object;
pub mod repo;
pub mod restore;
pub mod snapshot;
pub mod verify;

pub use error::{Error, Result};
pub use object::Compression;
pub use repo::Repo;
pub use snapshot::{ChunkId, Snapshot};
