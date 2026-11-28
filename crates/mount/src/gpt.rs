//! A whole disk around one partition image: a GPT with a single basic
//! data partition at 1 MiB, so Windows mounts the partition and gives it a
//! drive letter. Only the partition's bytes come from the backup; the
//! partition tables are made here.

use std::io;

/// Bytes per sector of the disk.
pub const SECTOR: u64 = 512;
/// The partition starts at 1 MiB and 1 MiB is left after it.
const GAP: u64 = 2048;
/// 128 entries of 128 bytes.
const ENTRIES: u64 = 128;
const ENTRY: u64 = 128;
const ENTRY_SECTORS: u64 = ENTRIES * ENTRY / SECTOR;

/// Microsoft basic data partition, as stored on disk (mixed-endian).
const BASIC_DATA: [u8; 16] = [
    0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26, 0x99, 0xC7,
];

/// The partition's bytes.
pub trait Source: Send {
    fn size(&self) -> u64;
    /// Fill `buf` from `offset`; offsets past the end read as zeroes.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
}

pub struct VirtualDisk<S> {
    source: S,
    /// Sectors 0..GAP: protective MBR, GPT header, entries, zeroes.
    head: Vec<u8>,
    /// The last GAP sectors: zeroes, backup entries, backup header.
    tail: Vec<u8>,
    part_sectors: u64,
}

fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

/// A GUID from 16 bytes of `seed`, marked as a random (version 4) one.
fn guid(seed: &[u8]) -> [u8; 16] {
    let mut g: [u8; 16] = blake3::hash(seed).as_bytes()[..16].try_into().expect("16 bytes");
    g[7] = (g[7] & 0x0F) | 0x40;
    g[8] = (g[8] & 0x3F) | 0x80;
    g
}

impl<S: Source> VirtualDisk<S> {
    /// `id` makes the disk and partition GUIDs: the same backup mounts with
    /// the same ones (and so gets the same drive letter back).
    pub fn new(source: S, id: &str, name: &str) -> VirtualDisk<S> {
        let part_sectors = source.size().div_ceil(SECTOR).max(1);
        let sectors = GAP + part_sectors + GAP;
        let last = sectors - 1;
        let first_part = GAP;
        let last_part = GAP + part_sectors - 1;

        let mut entries = vec![0u8; (ENTRIES * ENTRY) as usize];
        entries[..16].copy_from_slice(&BASIC_DATA);
        entries[16..32].copy_from_slice(&guid(format!("{id}/partition").as_bytes()));
        entries[32..40].copy_from_slice(&first_part.to_le_bytes());
        entries[40..48].copy_from_slice(&last_part.to_le_bytes());
        for (i, u) in name.encode_utf16().take(36).enumerate() {
            entries[56 + i * 2..58 + i * 2].copy_from_slice(&u.to_le_bytes());
        }
        let entries_crc = crc32(&entries);
        let disk_guid = guid(format!("{id}/disk").as_bytes());

        let header = |me: u64, other: u64, entries_at: u64| {
            let mut h = vec![0u8; SECTOR as usize];
            h[..8].copy_from_slice(b"EFI PART");
            h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            h[12..16].copy_from_slice(&92u32.to_le_bytes());
            h[24..32].copy_from_slice(&me.to_le_bytes());
            h[32..40].copy_from_slice(&other.to_le_bytes());
            h[40..48].copy_from_slice(&(2 + ENTRY_SECTORS).to_le_bytes());
            h[48..56].copy_from_slice(&(last - 1 - ENTRY_SECTORS).to_le_bytes());
            h[56..72].copy_from_slice(&disk_guid);
            h[72..80].copy_from_slice(&entries_at.to_le_bytes());
            h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
            h[84..88].copy_from_slice(&(ENTRY as u32).to_le_bytes());
            h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let crc = crc32(&h[..92]);
            h[16..20].copy_from_slice(&crc.to_le_bytes());
            h
        };

        let s = SECTOR as usize;
        let mut head = vec![0u8; (GAP * SECTOR) as usize];
        // Protective MBR: one partition of type EE over the whole disk.
        let mbr = &mut head[446..462];
        mbr[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
        mbr[4] = 0xEE;
        mbr[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
        mbr[8..12].copy_from_slice(&1u32.to_le_bytes());
        mbr[12..16].copy_from_slice(&(last.min(u64::from(u32::MAX)) as u32).to_le_bytes());
        head[510] = 0x55;
        head[511] = 0xAA;
        head[s..2 * s].copy_from_slice(&header(1, last, 2));
        head[2 * s..2 * s + entries.len()].copy_from_slice(&entries);

        let mut tail = vec![0u8; (GAP * SECTOR) as usize];
        let backup_entries = last - ENTRY_SECTORS;
        let t0 = GAP + part_sectors;
        let at = ((backup_entries - t0) * SECTOR) as usize;
        tail[at..at + entries.len()].copy_from_slice(&entries);
        let at = ((last - t0) * SECTOR) as usize;
        tail[at..at + s].copy_from_slice(&header(last, 1, backup_entries));

        VirtualDisk { source, head, tail, part_sectors }
    }

    pub fn sectors(&self) -> u64 {
        GAP + self.part_sectors + GAP
    }

    /// Read whole sectors starting at `lba`.
    pub fn read(&mut self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut pos = lba * SECTOR;
        let part_start = GAP * SECTOR;
        let part_end = part_start + self.part_sectors * SECTOR;
        let end = self.sectors() * SECTOR;
        if pos + buf.len() as u64 > end {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the disk"));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let out = &mut buf[done..];
            let n = if pos < part_start {
                let n = out.len().min((part_start - pos) as usize);
                out[..n].copy_from_slice(&self.head[pos as usize..pos as usize + n]);
                n
            } else if pos < part_end {
                let n = out.len().min((part_end - pos) as usize);
                let off = pos - part_start;
                let have = self.source.size();
                // The last sector may run past the image: zeroes there.
                let real = if off >= have { 0 } else { n.min((have - off) as usize) };
                self.source.read_at(off, &mut out[..real])?;
                out[real..n].fill(0);
                n
            } else {
                let t = (pos - part_end) as usize;
                let n = out.len().min(self.tail.len() - t);
                out[..n].copy_from_slice(&self.tail[t..t + n]);
                n
            };
            done += n;
            pos += n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pattern(u64);
    impl Source for Pattern {
        fn size(&self) -> u64 {
            self.0
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = ((offset + i as u64) % 251) as u8;
            }
            Ok(())
        }
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn layout_and_tables() {
        let mut d = VirtualDisk::new(Pattern(10 * 1024 * 1024 + 100), "x", "BackThatUp");
        let part = (10 * 1024 * 1024 + 100u64).div_ceil(512);
        assert_eq!(d.sectors(), 2048 + part + 2048);
        let mut s = vec![0u8; 512 * 3];
        d.read(0, &mut s).unwrap();
        assert_eq!(&s[510..512], &[0x55, 0xAA]);
        assert_eq!(s[446 + 4], 0xEE);
        let h = &s[512..1024];
        assert_eq!(&h[..8], b"EFI PART");
        let mut z = h[..92].to_vec();
        z[16..20].fill(0);
        assert_eq!(crc32(&z).to_le_bytes(), h[16..20]);
        assert_eq!(&s[1024..1040], &BASIC_DATA);
        assert_eq!(u64::from_le_bytes(s[1024 + 32..1024 + 40].try_into().unwrap()), 2048);
        // Partition bytes, then zeroes past the image within its last sector.
        let mut p = vec![0u8; 1024];
        d.read(2048, &mut p).unwrap();
        assert_eq!(p[300], (300 % 251) as u8);
        let mut l = vec![0u8; 512];
        d.read(2048 + part - 1, &mut l).unwrap();
        assert_eq!(l[99], ((10 * 1024 * 1024 + 99) % 251) as u8);
        assert!(l[100..].iter().all(|&b| b == 0));
        // Backup header in the last sector.
        let mut b = vec![0u8; 512];
        d.read(d.sectors() - 1, &mut b).unwrap();
        assert_eq!(&b[..8], b"EFI PART");
        assert_eq!(u64::from_le_bytes(b[24..32].try_into().unwrap()), d.sectors() - 1);
        // A read across the partition's start.
        let mut x = vec![0u8; 1024];
        d.read(2047, &mut x).unwrap();
        assert!(x[..512].iter().all(|&b| b == 0));
        assert_eq!(x[512], 0);
        assert_eq!(x[513], 1);
        assert!(d.read(d.sectors(), &mut b).is_err());
    }
}
