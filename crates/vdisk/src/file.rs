//! A disk file opened for positional reads, with an optional overlay of
//! 4 KiB pages (a VHDX log replayed in memory: nothing is ever written).

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};

pub const PAGE: u64 = 4096;

pub struct HostFile {
    file: File,
    /// The path it was opened from (a shadow copy path, say).
    pub path: PathBuf,
    len: u64,
    /// Page offset → contents (`None`: zeroes), from a replayed log.
    overlay: BTreeMap<u64, Option<Box<[u8]>>>,
}

impl HostFile {
    pub fn open(path: &Path) -> io::Result<HostFile> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(HostFile { file, path: path.to_path_buf(), len, overlay: BTreeMap::new() })
    }

    /// The file's length, counting pages the overlay adds past its end.
    pub fn len(&self) -> u64 {
        let over = self.overlay.keys().next_back().map_or(0, |&p| p + PAGE);
        self.len.max(over)
    }

    /// Replace page `offset` (a multiple of [`PAGE`]); `None` makes it zeroes.
    pub fn set_page(&mut self, offset: u64, data: Option<Box<[u8]>>) {
        self.overlay.insert(offset, data);
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn patched(&self) -> bool {
        !self.overlay.is_empty()
    }

    /// Fill all of `buf` from `offset`. Bytes past the end of the file
    /// read as zeroes.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            if pos >= self.len {
                buf[done..].fill(0);
                break;
            }
            let n = self.file.seek_read(&mut buf[done..], pos)?;
            if n == 0 {
                buf[done..].fill(0);
                break;
            }
            done += n;
        }
        if !self.overlay.is_empty() {
            let end = offset + buf.len() as u64;
            let first = offset / PAGE * PAGE;
            for (&p, data) in self.overlay.range(first..end) {
                let lo = p.max(offset);
                let hi = (p + PAGE).min(end);
                let dst = &mut buf[(lo - offset) as usize..(hi - offset) as usize];
                match data {
                    Some(d) => dst.copy_from_slice(&d[(lo - p) as usize..(hi - p) as usize]),
                    None => dst.fill(0),
                }
            }
        }
        Ok(())
    }

    pub fn read_vec(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; len];
        self.read_at(offset, &mut v)?;
        Ok(v)
    }
}

pub fn le16(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
pub fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
pub fn le64(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}
pub fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes(b[at..at + 4].try_into().expect("4 bytes"))
}
pub fn be64(b: &[u8], at: usize) -> u64 {
    u64::from_be_bytes(b[at..at + 8].try_into().expect("8 bytes"))
}

/// A GUID as stored on disk (mixed-endian) to its usual text form.
pub fn guid_str(b: &[u8]) -> String {
    format!(
        "{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        le32(b, 0),
        le16(b, 4),
        le16(b, 6),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// UTF-16LE bytes to a string, stopping at the first NUL.
pub fn utf16le(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}

/// UTF-16BE bytes to a string, stopping at the first NUL.
pub fn utf16be(b: &[u8]) -> String {
    let units: Vec<u16> = b.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).take_while(|&u| u != 0).collect();
    String::from_utf16_lossy(&units)
}
