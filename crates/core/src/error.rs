use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// An I/O error on a specific path.
    Io(PathBuf, io::Error),
    /// Data in the repository failed a check: bad header, wrong hash, bad JSON.
    Corrupt(String),
    /// The request can't be satisfied (unknown snapshot, non-empty target...).
    Invalid(String),
}

impl Error {
    pub fn io(path: &Path, e: io::Error) -> Self {
        Error::Io(path.to_path_buf(), e)
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(p, e) => write!(f, "{}: {e}", p.display()),
            Error::Corrupt(m) => write!(f, "repository data is damaged: {m}"),
            Error::Invalid(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

/// Attach a path to an `io::Result`.
pub(crate) trait IoCtx<T> {
    fn ctx(self, path: &Path) -> Result<T>;
}

impl<T> IoCtx<T> for io::Result<T> {
    fn ctx(self, path: &Path) -> Result<T> {
        self.map_err(|e| Error::io(path, e))
    }
}
