//! The partitions on a virtual disk (GPT, MBR with logical partitions, or
//! a file system on the whole disk, as in WSL's `ext4.vhdx`), LVM logical
//! volumes inside them, and what file system each holds.

use std::io;
use std::sync::Arc;

use crate::file::{guid_str, le16, le32, le64, utf16le};
use crate::{ReadAt, Slice, lvm};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fs {
    Ntfs,
    Fat,
    Exfat,
    Refs,
    /// ext2, ext3 or ext4.
    Ext,
    Xfs,
    Btrfs,
    Swap,
    BitLocker,
    Luks,
    /// An LVM physical volume (its logical volumes are listed after it).
    Lvm,
    Unknown,
}

impl Fs {
    pub fn as_str(self) -> &'static str {
        match self {
            Fs::Ntfs => "NTFS",
            Fs::Fat => "FAT",
            Fs::Exfat => "exFAT",
            Fs::Refs => "ReFS",
            Fs::Ext => "ext4",
            Fs::Xfs => "XFS",
            Fs::Btrfs => "Btrfs",
            Fs::Swap => "swap",
            Fs::BitLocker => "BitLocker",
            Fs::Luks => "LUKS",
            Fs::Lvm => "LVM",
            Fs::Unknown => "",
        }
    }

    /// Windows reads these itself once the partition is presented as a disk.
    pub fn windows_reads(self) -> bool {
        matches!(self, Fs::Ntfs | Fs::Fat | Fs::Exfat | Fs::Refs)
    }

    /// Files inside can be backed up (by Windows, or by the app's own reader).
    pub fn has_files(self) -> bool {
        self.windows_reads() || self == Fs::Ext
    }
}

/// Where a part's bytes are on the disk.
#[derive(Debug, Clone)]
pub enum Place {
    /// `len` bytes from `start`.
    Range { start: u64, len: u64 },
    /// An LVM logical volume: its segments on the partition `pv` (an
    /// index into [`Layout::parts`]).
    Lv { pv: usize, map: lvm::Map },
}

#[derive(Debug, Clone)]
pub struct Part {
    /// Stable name of the part within the disk: `p1`… for partitions
    /// (their number in the table), `disk` for a file system on the whole
    /// disk, `lv-<vg>-<lv>` for a logical volume.
    pub key: String,
    /// Partition number (1-based); 0 for a whole disk or a logical volume.
    pub number: u32,
    pub place: Place,
    pub len: u64,
    pub fs: Fs,
    pub label: String,
    /// GPT partition name, or the LV name.
    pub name: String,
    /// GPT type GUID, or `0x07` for an MBR type byte.
    pub type_id: String,
    /// GPT unique partition GUID (empty otherwise).
    pub guid: String,
    pub active: bool,
}

impl Part {
    /// Where it starts on the disk (a logical volume: its partition's start).
    pub fn start(&self, layout: &Layout) -> u64 {
        match &self.place {
            Place::Range { start, .. } => *start,
            Place::Lv { pv, .. } => layout.parts.get(*pv).map_or(0, |p| p.start(layout)),
        }
    }

    /// "EFI System", "Microsoft reserved" and so on, from its type.
    pub fn role(&self) -> &'static str {
        match self.type_id.to_uppercase().as_str() {
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" | "0XEF" => "EFI System",
            "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
            "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" | "0X27" => "Recovery",
            "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
            "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" | "0X82" => "Linux swap",
            "E6D6D379-F507-44C2-A23C-238F2A3DF928" | "0X8E" => "Linux LVM",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Layout {
    /// `gpt`, `mbr` or `none`.
    pub style: &'static str,
    /// GPT disk GUID, or the MBR disk signature as 8 hex digits.
    pub disk_id: String,
    pub parts: Vec<Part>,
    /// Things worth saying: an unsupported LVM layout, a bad table copy.
    pub notes: Vec<String>,
}

impl Layout {
    pub fn get(&self, key: &str) -> Option<&Part> {
        self.parts.iter().find(|p| p.key.eq_ignore_ascii_case(key))
    }

    /// The part's bytes.
    pub fn open(&self, disk: Arc<dyn ReadAt>, part: &Part) -> Box<dyn ReadAt> {
        match &part.place {
            Place::Range { start, len } => Box::new(Slice { inner: disk, start: *start, len: *len }),
            Place::Lv { pv, map } => {
                let base = self.parts.get(*pv).map_or(0, |p| p.start(self));
                Box::new(lvm::Volume { inner: disk, base, map: map.clone() })
            }
        }
    }
}

const GPT_EMPTY: &str = "00000000-0000-0000-0000-000000000000";

/// What file system starts here.
pub fn probe(r: &dyn ReadAt, len: u64) -> (Fs, String) {
    let mut b = vec![0u8; 8192];
    if r.read_at(0, &mut b).is_err() {
        return (Fs::Unknown, String::new());
    }
    let text = |s: &[u8]| {
        let s = &s[..s.iter().position(|&c| c == 0).unwrap_or(s.len())];
        String::from_utf8_lossy(s).trim().to_string()
    };
    if &b[3..11] == b"NTFS    " {
        return (Fs::Ntfs, String::new());
    }
    if &b[3..11] == b"EXFAT   " {
        return (Fs::Exfat, String::new());
    }
    if &b[3..11] == b"-FVE-FS-" {
        return (Fs::BitLocker, String::new());
    }
    if &b[3..7] == b"ReFS" {
        return (Fs::Refs, String::new());
    }
    if b[510] == 0x55 && b[511] == 0xAA {
        // "NO NAME" is how FAT says "no label".
        let fat_label = |s: String| if s == "NO NAME" { String::new() } else { s };
        if &b[82..87] == b"FAT32" {
            return (Fs::Fat, fat_label(text(&b[71..82])));
        }
        if &b[54..57] == b"FAT" {
            return (Fs::Fat, fat_label(text(&b[43..54])));
        }
    }
    if le16(&b, 1080) == 0xEF53 {
        return (Fs::Ext, text(&b[1144..1160]));
    }
    if &b[..4] == b"XFSB" {
        return (Fs::Xfs, text(&b[108..120]));
    }
    if &b[..6] == b"LUKS\xBA\xBE" {
        return (Fs::Luks, String::new());
    }
    if &b[4086..4096] == b"SWAPSPACE2" || &b[4086..4096] == b"SWAP-SPACE" {
        return (Fs::Swap, text(&b[1052..1068]));
    }
    if lvm::label(r).is_some() {
        return (Fs::Lvm, String::new());
    }
    if len > 65536 + 4096 {
        let mut s = vec![0u8; 4096];
        if r.read_at(65536, &mut s).is_ok() && &s[64..72] == b"_BHRfS_M" {
            return (Fs::Btrfs, text(&s[0x12B..0x22B]));
        }
    }
    (Fs::Unknown, String::new())
}

/// Read the partition table of `disk` (logical sector `sector`) and look
/// inside each partition.
pub fn layout(disk: Arc<dyn ReadAt>, sector: u32) -> io::Result<Layout> {
    let size = disk.size();
    let ss = u64::from(sector);
    let mut l = Layout { style: "none", ..Default::default() };
    let mut s0 = vec![0u8; ss.max(512) as usize];
    disk.read_at(0, &mut s0)?;
    let mbr_sig = s0[510] == 0x55 && s0[511] == 0xAA;
    let entries: Vec<&[u8]> = (0..4).map(|i| &s0[446 + i * 16..462 + i * 16]).collect();
    let protective = mbr_sig && entries.iter().any(|e| e[4] == 0xEE);
    let mut ranges: Vec<Part> = Vec::new();
    if let Some((id, parts, note)) = gpt(&*disk, ss, size, protective)? {
        l.style = "gpt";
        l.disk_id = id;
        ranges = parts;
        l.notes.extend(note);
    } else if mbr_sig && !looks_like_boot_sector(&s0) {
        l.style = "mbr";
        l.disk_id = format!("{:08X}", le32(&s0, 440));
        ranges = mbr(&*disk, &s0, ss, size)?;
    }
    if l.style == "none" {
        let (fs, label) = probe(&*disk, size);
        if fs != Fs::Unknown {
            ranges.push(Part {
                key: "disk".into(),
                number: 0,
                place: Place::Range { start: 0, len: size },
                len: size,
                fs,
                label,
                name: String::new(),
                type_id: String::new(),
                guid: String::new(),
                active: false,
            });
        }
    }
    for p in &mut ranges {
        if p.fs == Fs::Unknown && p.len > 0 {
            let Place::Range { start, len } = p.place else { continue };
            let r = Slice { inner: disk.clone(), start, len };
            let (fs, label) = probe(&r, len);
            p.fs = fs;
            p.label = label;
        }
    }
    l.parts = ranges;
    // Logical volumes of each LVM physical volume.
    let pvs: Vec<usize> = (0..l.parts.len()).filter(|&i| l.parts[i].fs == Fs::Lvm).collect();
    for i in pvs {
        let Place::Range { start, len } = l.parts[i].place else { continue };
        let r = Slice { inner: disk.clone(), start, len };
        match lvm::volumes(&r) {
            Ok((lvs, notes)) => {
                l.notes.extend(notes);
                for lv in lvs {
                    let vol = lvm::Volume { inner: disk.clone(), base: start, map: lv.map.clone() };
                    let (fs, label) = probe(&vol, lv.map.size);
                    l.parts.push(Part {
                        key: format!("lv-{}-{}", lv.vg, lv.name),
                        number: 0,
                        len: lv.map.size,
                        place: Place::Lv { pv: i, map: lv.map },
                        fs,
                        label,
                        name: format!("{}/{}", lv.vg, lv.name),
                        type_id: String::new(),
                        guid: String::new(),
                        active: false,
                    });
                }
            }
            Err(e) => l.notes.push(format!("{}: LVM: {e}", l.parts[i].key)),
        }
    }
    Ok(l)
}

/// A FAT or NTFS volume boot sector also ends in 55 AA; it's not an MBR.
fn looks_like_boot_sector(s: &[u8]) -> bool {
    let oem = &s[3..11];
    oem == b"NTFS    " || oem == b"EXFAT   " || oem == b"-FVE-FS-" || &s[82..87] == b"FAT32" || &s[54..57] == b"FAT"
}

type GptResult = Option<(String, Vec<Part>, Option<String>)>;

fn gpt(disk: &dyn ReadAt, ss: u64, size: u64, protective: bool) -> io::Result<GptResult> {
    let try_header = |lba: u64| -> io::Result<Option<Vec<u8>>> {
        if (lba + 1) * ss > size {
            return Ok(None);
        }
        let mut h = vec![0u8; ss as usize];
        disk.read_at(lba * ss, &mut h)?;
        if &h[..8] != b"EFI PART" {
            return Ok(None);
        }
        let hs = (le32(&h, 12) as usize).clamp(92, ss as usize);
        let mut c = h[..hs].to_vec();
        c[16..20].fill(0);
        if crc32(&c) != le32(&h, 16) {
            return Ok(None);
        }
        Ok(Some(h))
    };
    let mut note = None;
    let h = match try_header(1)? {
        Some(h) => h,
        None => match try_header(size / ss - 1)? {
            Some(h) => {
                note = Some("the main GPT header is damaged; the backup copy was used".to_string());
                h
            }
            None => {
                if protective {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "the disk says it has a GPT, but neither copy is valid"));
                }
                return Ok(None);
            }
        },
    };
    let entries_lba = le64(&h, 72);
    let count = le32(&h, 80).min(1024) as u64;
    let esize = u64::from(le32(&h, 84));
    if !(128..=4096).contains(&esize) || entries_lba.checked_mul(ss).is_none_or(|o| o + count * esize > size) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the GPT's partition entries are outside the disk"));
    }
    let mut e = vec![0u8; (count * esize) as usize];
    disk.read_at(entries_lba * ss, &mut e)?;
    if crc32(&e) != le32(&h, 88) {
        note = Some("the GPT's partition entries fail their checksum".to_string());
    }
    let mut parts = Vec::new();
    for i in 0..count as usize {
        let x = &e[i * esize as usize..(i + 1) * esize as usize];
        let t = guid_str(&x[..16]);
        if t == GPT_EMPTY {
            continue;
        }
        let (first, last) = (le64(x, 32), le64(x, 40));
        if last < first || (last + 1).checked_mul(ss).is_none_or(|e| e > size) {
            continue;
        }
        let (start, len) = (first * ss, (last - first + 1) * ss);
        parts.push(Part {
            key: format!("p{}", i + 1),
            number: i as u32 + 1,
            place: Place::Range { start, len },
            len,
            fs: Fs::Unknown,
            label: String::new(),
            name: utf16le(&x[56..128]),
            type_id: t,
            guid: guid_str(&x[16..32]),
            active: false,
        });
    }
    Ok(Some((guid_str(&h[56..72]), parts, note)))
}

fn mbr(disk: &dyn ReadAt, s0: &[u8], ss: u64, size: u64) -> io::Result<Vec<Part>> {
    let mut parts = Vec::new();
    let add = |parts: &mut Vec<Part>, number: u32, e: &[u8], base: u64| {
        let (lba, n) = (u64::from(le32(e, 8)), u64::from(le32(e, 12)));
        let start = (base + lba) * ss;
        let len = (n * ss).min(size.saturating_sub(start));
        if n == 0 || start >= size {
            return;
        }
        parts.push(Part {
            key: format!("p{number}"),
            number,
            place: Place::Range { start, len },
            len,
            fs: Fs::Unknown,
            label: String::new(),
            name: String::new(),
            type_id: format!("0x{:02X}", e[4]),
            guid: String::new(),
            active: e[0] == 0x80,
        });
    };
    let mut ext = None;
    for i in 0..4 {
        let e = &s0[446 + i * 16..462 + i * 16];
        match e[4] {
            0 => {}
            0x05 | 0x0F | 0x85 => ext = Some(u64::from(le32(e, 8))),
            _ => add(&mut parts, i as u32 + 1, e, 0),
        }
    }
    if let Some(ext_start) = ext {
        let mut ebr = ext_start;
        let mut number = 5;
        let mut seen = std::collections::HashSet::new();
        while seen.insert(ebr) && number < 256 && (ebr + 1) * ss <= size {
            let mut b = vec![0u8; ss as usize];
            disk.read_at(ebr * ss, &mut b)?;
            if b[510] != 0x55 || b[511] != 0xAA {
                break;
            }
            let first = b[446..462].to_vec();
            if first[4] != 0 {
                add(&mut parts, number, &first, ebr);
                number += 1;
            }
            let next = &b[462..478];
            if next[4] == 0 || le32(next, 8) == 0 {
                break;
            }
            ebr = ext_start + u64::from(le32(next, 8));
        }
    }
    Ok(parts)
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
