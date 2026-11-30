//! VHD (Virtual PC / Hyper-V generation 1 format): fixed, dynamic and
//! differencing disks.
//!
//! The 512-byte footer at the end of the file says which. A fixed disk is
//! the raw disk followed by the footer. A dynamic or differencing disk has
//! a header (at the footer's data offset) pointing to a block allocation
//! table: one big-endian sector number per block (2 MiB by default), or
//! all ones for a block not in the file. Each stored block starts with a
//! sector bitmap (most significant bit first, one bit per 512-byte
//! sector) and then the data. In a differencing disk a clear bit, or a
//! block not in the file, means "read it from the parent".

use std::io;
use std::sync::Mutex;

use crate::Error;
use crate::file::{HostFile, be32, be64, utf16be, utf16le};
use crate::layer::{Layer, ParentRef, Piece};

const SECTOR: u64 = 512;
const FIXED: u32 = 2;
const DYNAMIC: u32 = 3;
const DIFFERENCING: u32 = 4;
const UNUSED: u32 = 0xFFFF_FFFF;
/// A disk bigger than this is not a VHD (the format's limit is 2040 GiB).
const MAX_SIZE: u64 = 2048 << 30;

pub struct Vhd {
    file: HostFile,
    size: u64,
    kind: u32,
    block_size: u64,
    /// Bytes of sector bitmap before each block's data.
    bitmap_bytes: u64,
    bat: Vec<u32>,
    parent: Option<ParentRef>,
    /// The last block's bitmap read (differencing disks).
    last_bitmap: Mutex<Option<(usize, Vec<u8>)>>,
    pub unique_id: [u8; 16],
}

fn checksum(b: &[u8], skip: usize) -> u32 {
    let mut s = 0u32;
    for (i, &x) in b.iter().enumerate() {
        if !(skip..skip + 4).contains(&i) {
            s = s.wrapping_add(u32::from(x));
        }
    }
    !s
}

/// Does the file end with a VHD footer?
pub fn is_vhd(file: &HostFile) -> bool {
    file.len() >= SECTOR && file.read_vec(file.len() - SECTOR, 8).is_ok_and(|c| c == b"conectix")
}

impl Vhd {
    pub fn open(file: HostFile) -> Result<Vhd, Error> {
        let len = file.len();
        let shown = file.path.display().to_string();
        let bad = |why: &str| Error::Format(format!("{shown}: {why}"));
        if len < SECTOR {
            return Err(bad("too small to be a VHD"));
        }
        let mut footer = file.read_vec(len - SECTOR, SECTOR as usize)?;
        if &footer[..8] != b"conectix" {
            // Before Virtual PC 2004 the footer was 511 bytes.
            let old = file.read_vec(len - 511, 511)?;
            if &old[..8] != b"conectix" {
                return Err(bad("no VHD footer"));
            }
            footer = old;
            footer.push(0);
        }
        if checksum(&footer[..85], 64) != be32(&footer, 64) {
            // Keep going with a dynamic disk's copy at the start, if any.
            let head = file.read_vec(0, SECTOR as usize)?;
            if &head[..8] == b"conectix" && checksum(&head[..85], 64) == be32(&head, 64) {
                footer = head;
            } else {
                return Err(bad("the VHD footer's checksum is wrong"));
            }
        }
        let size = be64(&footer, 48);
        let kind = be32(&footer, 60);
        let unique_id: [u8; 16] = footer[68..84].try_into().expect("16 bytes");
        if size == 0 || size > MAX_SIZE || !size.is_multiple_of(SECTOR) {
            return Err(bad(&format!("unlikely disk size {size}")));
        }
        match kind {
            FIXED => {
                if len < size + SECTOR - 1 {
                    return Err(bad("the file is shorter than the disk it holds"));
                }
                Ok(Vhd {
                    file,
                    size,
                    kind,
                    block_size: size,
                    bitmap_bytes: 0,
                    bat: Vec::new(),
                    parent: None,
                    last_bitmap: Mutex::new(None),
                    unique_id,
                })
            }
            DYNAMIC | DIFFERENCING => {
                let at = be64(&footer, 16);
                if at.checked_add(1024).is_none_or(|e| e > len) {
                    return Err(bad("the dynamic disk header is outside the file"));
                }
                let h = file.read_vec(at, 1024)?;
                if &h[..8] != b"cxsparse" {
                    return Err(bad("no dynamic disk header"));
                }
                if checksum(&h, 36) != be32(&h, 36) {
                    return Err(bad("the dynamic disk header's checksum is wrong"));
                }
                let table = be64(&h, 16);
                let entries = be32(&h, 28) as u64;
                let block_size = be32(&h, 32) as u64;
                if block_size < SECTOR || !block_size.is_power_of_two() || block_size > (256 << 20) {
                    return Err(bad(&format!("unlikely block size {block_size}")));
                }
                let need = size.div_ceil(block_size);
                if entries < need {
                    return Err(bad("the block table is smaller than the disk"));
                }
                if table.checked_add(need * 4).is_none_or(|e| e > len) {
                    return Err(bad("the block table is outside the file"));
                }
                let raw = file.read_vec(table, (need * 4) as usize)?;
                let bat: Vec<u32> = raw.as_chunks::<4>().0.iter().map(|c| u32::from_be_bytes(*c)).collect();
                let sectors = block_size / SECTOR;
                let bitmap_bytes = sectors.div_ceil(8).div_ceil(SECTOR) * SECTOR;
                let parent = if kind == DIFFERENCING {
                    let mut paths = Vec::new();
                    for i in 0..8 {
                        let e = &h[576 + i * 24..600 + i * 24];
                        let code = &e[0..4];
                        let dlen = be32(e, 8) as u64;
                        let off = be64(e, 16);
                        if code == [0; 4] || dlen == 0 || dlen > 4096 || off.checked_add(dlen).is_none_or(|x| x > len) {
                            continue;
                        }
                        let data = file.read_vec(off, dlen as usize)?;
                        let text = match code {
                            b"W2ru" | b"W2ku" => utf16le(&data),
                            // Deprecated, but old tools wrote them.
                            b"Wi2r" | b"Wi2k" => String::from_utf8_lossy(&data).trim_end_matches('\0').to_string(),
                            _ => continue,
                        };
                        let relative = matches!(code, b"W2ru" | b"Wi2r");
                        paths.push((relative, text));
                    }
                    // Relative paths first: they survive the folder moving.
                    paths.sort_by_key(|(rel, _)| !*rel);
                    Some(ParentRef {
                        linkage: crate::file::guid_str(&h[40..56]),
                        name: utf16be(&h[64..576]),
                        paths: paths.into_iter().map(|(_, p)| p).collect(),
                    })
                } else {
                    None
                };
                Ok(Vhd {
                    file,
                    size,
                    kind,
                    block_size,
                    bitmap_bytes,
                    bat,
                    parent,
                    last_bitmap: Mutex::new(None),
                    unique_id,
                })
            }
            k => Err(bad(&format!("unknown VHD disk type {k}"))),
        }
    }

    fn bitmap(&self, block: usize, start: u64) -> io::Result<Vec<u8>> {
        let mut last = self.last_bitmap.lock().expect("bitmap lock");
        if let Some((b, bm)) = last.as_ref()
            && *b == block
        {
            return Ok(bm.clone());
        }
        let bm = self.file.read_vec(start, self.bitmap_bytes as usize)?;
        *last = Some((block, bm.clone()));
        Ok(bm)
    }
}

impl Layer for Vhd {
    fn size(&self) -> u64 {
        self.size
    }
    fn sector_size(&self) -> u32 {
        SECTOR as u32
    }
    fn file(&self) -> &HostFile {
        &self.file
    }
    fn parent(&self) -> Option<&ParentRef> {
        self.parent.as_ref()
    }
    fn kind(&self) -> &'static str {
        match self.kind {
            FIXED => "fixed VHD",
            DYNAMIC => "dynamic VHD",
            _ => "differencing VHD",
        }
    }
    fn identity(&self) -> String {
        crate::file::guid_str(&self.unique_id)
    }

    fn map(&self, offset: u64, len: u64) -> io::Result<(Piece, u64)> {
        if self.kind == FIXED {
            return Ok((Piece::Data(offset), len));
        }
        let block = (offset / self.block_size) as usize;
        let within = offset % self.block_size;
        let run = len.min(self.block_size - within);
        let entry = self.bat.get(block).copied().unwrap_or(UNUSED);
        let none = if self.kind == DIFFERENCING { Piece::Parent } else { Piece::Zero };
        if entry == UNUSED {
            return Ok((none, run));
        }
        let start = u64::from(entry) * SECTOR;
        let data = start + self.bitmap_bytes + within;
        if self.kind == DYNAMIC {
            return Ok((Piece::Data(data), run));
        }
        // Differencing: as many sectors as share the first one's bit.
        let bm = self.bitmap(block, start)?;
        let bit = |s: u64| bm.get((s / 8) as usize).is_some_and(|b| b & (0x80 >> (s % 8)) != 0);
        let first = within / SECTOR;
        let here = bit(first);
        let last = (within + run).div_ceil(SECTOR);
        let mut s = first + 1;
        while s < last && bit(s) == here {
            s += 1;
        }
        let n = (s * SECTOR - within).min(run);
        Ok((if here { Piece::Data(data) } else { Piece::Parent }, n))
    }
}
