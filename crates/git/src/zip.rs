//! Just enough of the zip format: count the files in a zip `git archive`
//! wrote, and write a small zip of loose files (stored, not compressed).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

fn u16_at(b: &[u8], i: usize) -> u64 {
    u16::from_le_bytes([b[i], b[i + 1]]) as u64
}

fn u32_at(b: &[u8], i: usize) -> u64 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap()) as u64
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("not a readable zip: {what}"))
}

/// Files (not folders) in the zip at `path`, from its central directory.
pub fn count_files(path: &Path) -> io::Result<usize> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    // The end record is 22 bytes plus a comment of up to 64 KiB.
    let tail_len = len.min(22 + 65_535 + 20);
    f.seek(SeekFrom::Start(len - tail_len))?;
    let mut tail = vec![0u8; tail_len as usize];
    f.read_exact(&mut tail)?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| tail[i..i + 4] == [0x50, 0x4b, 0x05, 0x06])
        .ok_or_else(|| bad("no end record"))?;
    let mut entries = u16_at(&tail, eocd + 10);
    let mut cd_size = u32_at(&tail, eocd + 12);
    let mut cd_off = u32_at(&tail, eocd + 16);
    if entries == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
        // Zip64: a locator sits just before the end record.
        if eocd < 20 || tail[eocd - 20..eocd - 16] != [0x50, 0x4b, 0x06, 0x07] {
            return Err(bad("no zip64 locator"));
        }
        let at = u64_at(&tail, eocd - 20 + 8);
        f.seek(SeekFrom::Start(at))?;
        let mut rec = [0u8; 56];
        f.read_exact(&mut rec)?;
        if rec[..4] != [0x50, 0x4b, 0x06, 0x06] {
            return Err(bad("no zip64 end record"));
        }
        entries = u64_at(&rec, 32);
        cd_size = u64_at(&rec, 40);
        cd_off = u64_at(&rec, 48);
    }
    if cd_off.checked_add(cd_size).is_none_or(|e| e > len) {
        return Err(bad("directory outside the file"));
    }
    f.seek(SeekFrom::Start(cd_off))?;
    let mut cd = vec![0u8; cd_size as usize];
    f.read_exact(&mut cd)?;
    let mut i = 0usize;
    let mut files = 0usize;
    for _ in 0..entries {
        if i + 46 > cd.len() || cd[i..i + 4] != [0x50, 0x4b, 0x01, 0x02] {
            return Err(bad("damaged directory"));
        }
        let name_len = u16_at(&cd, i + 28) as usize;
        let extra = u16_at(&cd, i + 30) as usize;
        let comment = u16_at(&cd, i + 32) as usize;
        let name = cd.get(i + 46..i + 46 + name_len).ok_or_else(|| bad("damaged directory"))?;
        if !name.ends_with(b"/") {
            files += 1;
        }
        i += 46 + name_len + extra + comment;
    }
    Ok(files)
}

/// DOS date and time (local) of a Unix time.
fn dos_time(unix: u64) -> (u16, u16) {
    match btu_core::time::Local::of(unix) {
        Some(l) if l.year >= 1980 => (
            (l.hour << 11) | (l.minute << 5) | (l.second / 2),
            ((l.year - 1980) << 9) | (l.month << 5) | l.day,
        ),
        _ => (0, (1 << 5) | 1),
    }
}

/// Write `files` (name in the zip, file on disk) into a new zip at `out`,
/// stored as they are. Each file must be under 4 GiB.
pub fn write_stored(out: &Path, files: &[(String, std::path::PathBuf)]) -> io::Result<()> {
    let mut w = io::BufWriter::new(File::create(out)?);
    let mut central = Vec::new();
    let mut off: u64 = 0;
    for (name, path) in files {
        let data = std::fs::read(path)?;
        if data.len() as u64 >= 0xFFFF_FFFF || off >= 0xFFFF_FFFF {
            return Err(io::Error::other(format!("{}: too big for this zip", path.display())));
        }
        let mtime = std::fs::metadata(path)?
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let (t, d) = dos_time(mtime);
        let crc = crc32fast::hash(&data);
        let n = name.as_bytes();
        // Bit 11: the name is UTF-8.
        let common = |h: &mut Vec<u8>| {
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&0x0800u16.to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            h.extend_from_slice(&t.to_le_bytes());
            h.extend_from_slice(&d.to_le_bytes());
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(n.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
        };
        let mut local = vec![0x50, 0x4b, 0x03, 0x04];
        common(&mut local);
        local.extend_from_slice(n);
        w.write_all(&local)?;
        w.write_all(&data)?;
        let mut c = vec![0x50, 0x4b, 0x01, 0x02];
        c.extend_from_slice(&20u16.to_le_bytes());
        common(&mut c);
        c.extend_from_slice(&[0u8; 6]); // comment length, disk, internal attributes
        c.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        c.extend_from_slice(&(off as u32).to_le_bytes());
        c.extend_from_slice(n);
        central.extend_from_slice(&c);
        off += (local.len() + data.len()) as u64;
    }
    if off >= 0xFFFF_FFFF || files.len() >= 0xFFFF {
        return Err(io::Error::other("too much for this zip"));
    }
    w.write_all(&central)?;
    let mut end = vec![0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0];
    end.extend_from_slice(&(files.len() as u16).to_le_bytes());
    end.extend_from_slice(&(files.len() as u16).to_le_bytes());
    end.extend_from_slice(&(central.len() as u32).to_le_bytes());
    end.extend_from_slice(&(off as u32).to_le_bytes());
    end.extend_from_slice(&0u16.to_le_bytes());
    w.write_all(&end)?;
    w.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_zip_counts() {
        let dir = std::env::temp_dir().join(format!("btu-git-zip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.ps1");
        std::fs::write(&a, b"hello").unwrap();
        std::fs::write(&b, b"Write-Host hi").unwrap();
        let z = dir.join("x.zip");
        write_stored(&z, &[("a.txt".into(), a), ("b.ps1".into(), b)]).unwrap();
        assert_eq!(count_files(&z).unwrap(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
