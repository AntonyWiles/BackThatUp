//! What every disk file format answers: for a stretch of the virtual
//! disk, where its bytes are.

use std::io;

use crate::file::HostFile;

/// Where a stretch of the virtual disk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Piece {
    /// In this file, starting at this file offset.
    Data(u64),
    /// Zeroes.
    Zero,
    /// In the parent disk (differencing disks), at the same disk offset.
    Parent,
}

/// How a differencing disk names its parent.
#[derive(Debug, Clone)]
pub struct ParentRef {
    /// What the parent's [`Layer::identity`] must be.
    pub linkage: String,
    /// The parent's file name, as recorded (VHD only).
    pub name: String,
    /// Places to look, best first: relative to the child's folder, or absolute.
    pub paths: Vec<String>,
}

pub trait Layer: Send + Sync {
    fn size(&self) -> u64;
    fn sector_size(&self) -> u32;
    fn file(&self) -> &HostFile;
    fn parent(&self) -> Option<&ParentRef>;
    /// "dynamic VHDX" and so on.
    fn kind(&self) -> &'static str;
    /// What a child's [`ParentRef::linkage`] names this disk by.
    fn identity(&self) -> String;
    /// Where the disk's bytes at `offset` are, and for how many bytes
    /// (at least one sector, at most `len`) that holds.
    fn map(&self, offset: u64, len: u64) -> io::Result<(Piece, u64)>;
}
