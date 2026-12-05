//! What a partition backup needs to know about an NTFS volume it reads
//! itself (one inside a virtual disk, which Windows hasn't mounted): which
//! clusters are in use, whether that can be trusted, and where the files
//! the job leaves out (`pagefile.sys`…) are.
//!
//! The volume is read as it was at an instant while its machine ran, as
//! after a power cut. NTFS logs metadata changes (the cluster bitmap
//! among them) and writes them to their place later, so in that state the
//! bitmap on disk can call a cluster free that the log, replayed when the
//! volume is next mounted, makes used. Skipping such a cluster would lose
//! data written in the last seconds. So the bitmap is only used when the
//! log says the volume was left clean ([`Info::log_clean`]); otherwise
//! every cluster is read.

use std::io::{Read, Seek, SeekFrom};

use ntfs::structured_values::NtfsFileNamespace;
use ntfs::Ntfs;
use ntfs::attribute_value::NtfsAttributeValue;

use crate::error::{Error, Result};
use crate::ignore::Ignore;
use crate::partition::ClusterBitmap;

const LOGFILE_RECORD: u64 = 2;
const BITMAP_RECORD: u64 = 6;
const ROOT_RECORD: u64 = 5;
const FIRST_USER_RECORD: u64 = 16;
/// Never zero the first 1 MiB of a volume.
const FLOOR: u64 = 1 << 20;

pub struct Info {
    pub cluster_size: u64,
    pub label: String,
    /// The bitmap of clusters in use (`None` when it can't be read).
    pub bitmap: Option<ClusterBitmap>,
    /// The log has nothing left to apply: the bitmap is exact.
    pub log_clean: bool,
    /// Byte ranges of the excluded files' data, merged.
    pub excluded: Vec<(u64, u64)>,
    /// The excluded files (`/` between names).
    pub excluded_paths: Vec<String>,
    pub errors: Vec<String>,
}

fn err(what: &str, e: ntfs::NtfsError) -> Error {
    Error::Corrupt(format!("{what}: {e}"))
}

/// Read the whole of file record `rec`'s unnamed data stream.
fn read_data<R: Read + Seek>(ntfs: &Ntfs, fs: &mut R, rec: u64, max: u64) -> Result<Vec<u8>> {
    let f = ntfs.file(fs, rec).map_err(|e| err("file record", e))?;
    let item = f
        .data(fs, "")
        .ok_or_else(|| Error::Corrupt(format!("file record {rec} has no data")))?
        .map_err(|e| err("data", e))?;
    let attr = item.to_attribute().map_err(|e| err("data", e))?;
    let len = attr.value_length().min(max);
    let mut v = attr.value(fs).map_err(|e| err("data", e))?.attach(fs);
    let mut out = vec![0u8; len as usize];
    let mut done = 0;
    while done < out.len() {
        let n = v.read(&mut out[done..]).map_err(|e| Error::Corrupt(format!("reading file record {rec}: {e}")))?;
        if n == 0 {
            break;
        }
        done += n;
    }
    out.truncate(done);
    Ok(out)
}

/// The `$LogFile` restart areas say the volume was left clean (as
/// `ntfs-3g` judges it: no client in use, or the clean flag set, in the
/// newer of the two restart pages).
pub(crate) fn log_clean(log: &[u8]) -> bool {
    let le16 = |b: &[u8], a: usize| u16::from_le_bytes([b[a], b[a + 1]]);
    let le32 = |b: &[u8], a: usize| u32::from_le_bytes(b[a..a + 4].try_into().expect("4"));
    let le64 = |b: &[u8], a: usize| u64::from_le_bytes(b[a..a + 8].try_into().expect("8"));
    let page = |at: usize| -> Option<(u64, bool)> {
        let p = log.get(at..at + 512)?;
        if &p[..4] != b"RSTR" {
            return None;
        }
        let ra = le16(p, 24) as usize;
        if ra + 16 > 512 {
            return None;
        }
        let lsn = le64(p, ra);
        let in_use = le16(p, ra + 12);
        let flags = le16(p, ra + 14);
        Some((lsn, in_use == 0xFFFF || flags & 2 != 0))
    };
    // An emptied log (all 0xFF, as `mkntfs` and `ntfsfix` leave it).
    if log.len() >= 4096 && log[..4096].iter().all(|&b| b == 0xFF) {
        return true;
    }
    let first = page(0);
    let size = log.get(16..20).map_or(4096, |_| le32(log, 16) as usize);
    let second = if (512..=65536).contains(&size) { page(size) } else { None };
    match (first, second) {
        (Some(a), Some(b)) => if a.0 >= b.0 { a.1 } else { b.1 },
        (Some(a), None) | (None, Some(a)) => a.1,
        (None, None) => false,
    }
}

/// Look at the NTFS volume in `fs` (`size` bytes). With `ignore`, also
/// walk it to find the excluded files' data.
pub fn inspect<R: Read + Seek>(fs: &mut R, size: u64, ignore: &Ignore) -> Result<Info> {
    let mut ntfs = Ntfs::new(fs).map_err(|e| err("not a readable NTFS volume", e))?;
    let _ = ntfs.read_upcase_table(fs);
    let cluster = u64::from(ntfs.cluster_size());
    let label = match ntfs.volume_name(fs) {
        Some(Ok(n)) => n.name().to_string_lossy(),
        _ => String::new(),
    };
    let mut errors = Vec::new();
    let total_clusters = size / cluster;
    let bitmap = match read_data(&ntfs, fs, BITMAP_RECORD, total_clusters.div_ceil(8) + 8) {
        Ok(bits) if bits.len() as u64 * 8 >= total_clusters => Some(ClusterBitmap {
            total_clusters,
            cluster_size: cluster,
            file_area_offset: 0,
            bits,
        }),
        Ok(_) => {
            errors.push("the volume's bitmap is shorter than the volume; reading all of it".into());
            None
        }
        Err(e) => {
            errors.push(format!("the volume's bitmap can't be read ({e}); reading all of it"));
            None
        }
    };
    let log_clean = read_data(&ntfs, fs, LOGFILE_RECORD, 2 * 65536).map(|l| log_clean(&l)).unwrap_or(false);

    let mut excluded = Vec::new();
    let mut excluded_paths = Vec::new();
    if !ignore.is_empty() {
        let mut seen = std::collections::HashSet::new();
        let mut stack: Vec<(u64, String, bool)> = vec![(ROOT_RECORD, String::new(), false)];
        while let Some((rec, rel, inside)) = stack.pop() {
            let Ok(dir) = ntfs.file(fs, rec) else { continue };
            let Ok(index) = dir.directory_index(fs) else { continue };
            let mut it = index.entries();
            let mut kids = Vec::new();
            while let Some(e) = it.next(fs) {
                let Ok(e) = e else { break };
                let Some(Ok(key)) = e.key() else { continue };
                let r = e.file_reference().file_record_number();
                if key.namespace() == NtfsFileNamespace::Dos || r < FIRST_USER_RECORD {
                    continue;
                }
                kids.push((r, key.name().to_string_lossy(), key.is_directory(), key.data_size()));
            }
            for (r, name, is_dir, size) in kids {
                if !seen.insert(r) || stack.len() > 1_000_000 {
                    continue;
                }
                let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                let out = inside || ignore.excluded(&path, is_dir, size);
                if is_dir {
                    stack.push((r, path, out));
                    continue;
                }
                if !out {
                    continue;
                }
                match runs(&ntfs, fs, r) {
                    Ok(rs) if !rs.is_empty() => {
                        for (a, n) in rs {
                            let s = a.max(FLOOR);
                            if a + n > s {
                                excluded.push((s, a + n));
                            }
                        }
                        excluded_paths.push(path);
                    }
                    Ok(_) => {}
                    Err(e) => errors.push(format!("{path}: {e}; kept")),
                }
            }
        }
    }
    excluded.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (a, b) in excluded {
        match merged.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    let _ = fs.seek(SeekFrom::Start(0));
    Ok(Info { cluster_size: cluster, label, bitmap, log_clean, excluded: merged, excluded_paths, errors })
}

/// Where file record `rec`'s data is: (byte offset, length) of each run.
/// Files whose data is in the record itself have none; files whose runs
/// are spread over an attribute list are refused (and so kept).
fn runs<R: Read + Seek>(ntfs: &Ntfs, fs: &mut R, rec: u64) -> Result<Vec<(u64, u64)>> {
    let f = ntfs.file(fs, rec).map_err(|e| err("file record", e))?;
    let Some(item) = f.data(fs, "") else { return Ok(Vec::new()) };
    let item = item.map_err(|e| err("data", e))?;
    let attr = item.to_attribute().map_err(|e| err("data", e))?;
    match attr.value(fs).map_err(|e| err("data", e))? {
        NtfsAttributeValue::Resident(_) => Ok(Vec::new()),
        NtfsAttributeValue::NonResident(v) => {
            let mut out = Vec::new();
            for r in v.data_runs() {
                let r = r.map_err(|e| err("data runs", e))?;
                if let Some(p) = r.data_position().value() {
                    out.push((p.get(), r.allocated_size()));
                }
            }
            Ok(out)
        }
        // Runs spread over several records: walk the file a cluster at a
        // time and ask where each one is.
        v @ NtfsAttributeValue::AttributeListNonResident(_) => {
            let cluster = u64::from(ntfs.cluster_size());
            let len = v.len();
            if len / cluster > 64 << 20 {
                return Err(Error::Invalid("it is too big to map".into()));
            }
            let mut a = v.attach(fs);
            let mut out: Vec<(u64, u64)> = Vec::new();
            let mut off = 0u64;
            while off < len {
                a.seek(SeekFrom::Start(off)).map_err(|e| Error::Corrupt(format!("data: {e}")))?;
                if let Some(p) = a.data_position().value() {
                    let p = p.get();
                    match out.last_mut() {
                        Some(l) if l.0 + l.1 == p => l.1 += cluster,
                        _ => out.push((p, cluster)),
                    }
                }
                off += cluster;
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_volume_is_read() {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/ntfs-testfs1.img");
        let Ok(mut f) = std::fs::File::open(&p) else { return };
        let size = f.metadata().unwrap().len();
        let mut ig = Ignore::new();
        ig.add("file-with-12345").unwrap();
        let i = inspect(&mut f, size, &ig).unwrap();
        let bm = i.bitmap.expect("bitmap");
        assert!(bm.is_allocated(0), "the boot sector's cluster is in use");
        assert!(bm.total_clusters > 0);
        // A cleanly made test image.
        assert!(i.log_clean);
    }

    #[test]
    fn restart_area_clean_flag() {
        let mut log = vec![0u8; 8192];
        log[..4].copy_from_slice(b"RSTR");
        log[16..20].copy_from_slice(&4096u32.to_le_bytes());
        log[24..26].copy_from_slice(&0x30u16.to_le_bytes());
        log[0x30..0x38].copy_from_slice(&5u64.to_le_bytes());
        // A client in use, not clean.
        log[0x3C..0x3E].copy_from_slice(&0u16.to_le_bytes());
        assert!(!log_clean(&log));
        log[0x3E..0x40].copy_from_slice(&2u16.to_le_bytes());
        assert!(log_clean(&log));
    }
}
