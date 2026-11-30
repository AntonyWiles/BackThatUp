//! The up-case table: the bytes stored on the volume, the full mapping
//! decompressed from them (for name hashes and case-insensitive collision
//! checks), and the checksums the spec defines over a run of bytes.

use std::sync::OnceLock;

use crate::upcase_table::COMPRESSED;

/// Size of the stored (compressed) table in bytes.
pub(crate) const TABLE_BYTES: u64 = COMPRESSED.len() as u64 * 2;

/// The table as stored on the volume.
pub(crate) fn table_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| COMPRESSED.iter().flat_map(|u| u.to_le_bytes()).collect())
}

/// The table's checksum, as recorded in its root directory entry.
pub(crate) fn table_checksum() -> u32 {
    checksum32(0, table_bytes())
}

/// The full mapping, one up-cased unit per UTF-16 unit.
fn map() -> &'static [u16] {
    static MAP: OnceLock<Vec<u16>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m: Vec<u16> = Vec::with_capacity(0x10000);
        let mut i = 0;
        while i < COMPRESSED.len() && m.len() < 0x10000 {
            let u = COMPRESSED[i];
            // FFFFh followed by a count is a run of identity mappings; a
            // final FFFFh with nothing after it is the mapping of FFFFh.
            if u == 0xFFFF && i + 1 < COMPRESSED.len() {
                for _ in 0..COMPRESSED[i + 1] {
                    let c = m.len() as u16;
                    m.push(c);
                }
                i += 2;
            } else {
                m.push(u);
                i += 1;
            }
        }
        m.truncate(0x10000);
        while m.len() < 0x10000 {
            let c = m.len() as u16;
            m.push(c);
        }
        m
    })
}

/// The up-cased form of one UTF-16 unit, per the volume's table.
pub(crate) fn upcase(u: u16) -> u16 {
    map()[usize::from(u)]
}

/// The spec's 32-bit rotate-and-add checksum (boot region, up-case table).
pub(crate) fn checksum32(mut c: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        c = c.rotate_right(1).wrapping_add(u32::from(b));
    }
    c
}

/// The spec's 16-bit rotate-and-add checksum (entry sets, name hashes).
pub(crate) fn checksum16(mut c: u16, bytes: &[u8]) -> u16 {
    for &b in bytes {
        c = c.rotate_right(1).wrapping_add(u16::from(b));
    }
    c
}

/// NameHash of a file name: the 16-bit checksum over its up-cased units.
pub(crate) fn name_hash(name: &[u16]) -> u16 {
    name.iter().fold(0, |h, &u| checksum16(h, &upcase(u).to_le_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_the_recommended_one() {
        assert_eq!(table_bytes().len(), 5836);
        assert_eq!(table_checksum(), 0xE619_D30D);
    }

    #[test]
    fn mapping_covers_every_unit() {
        // Decompression must land exactly on 65536 mappings without padding.
        let mut n = 0usize;
        let mut i = 0;
        while i < COMPRESSED.len() {
            if COMPRESSED[i] == 0xFFFF && i + 1 < COMPRESSED.len() {
                n += usize::from(COMPRESSED[i + 1]);
                i += 2;
            } else {
                n += 1;
                i += 1;
            }
        }
        assert_eq!(n, 0x10000);
        assert_eq!(upcase(u16::from(b'a')), u16::from(b'A'));
        assert_eq!(upcase(u16::from(b'Z')), u16::from(b'Z'));
        assert_eq!(upcase(0x00E9), 0x00C9); // é
        assert_eq!(upcase(0x03B1), 0x0391); // α
        assert_eq!(upcase(0x0436), 0x0416); // ж
        assert_eq!(upcase(0x00FF), 0x0178); // ÿ
        assert_eq!(upcase(0x00DF), 0x00DF); // ß has no single-unit capital
        assert_eq!(upcase(0xD83D), 0xD83D); // surrogates map to themselves
        assert_eq!(upcase(0xFFFF), 0xFFFF);
    }

    #[test]
    fn name_hash_ignores_case() {
        let a: Vec<u16> = "Readme.TXT".encode_utf16().collect();
        let b: Vec<u16> = "README.txt".encode_utf16().collect();
        assert_eq!(name_hash(&a), name_hash(&b));
        // Worked by hand: "A" up-cases to 0041h, bytes 41h 00h.
        // 0 -> 0041h; then rotate right: 8020h, + 0 = 8020h.
        assert_eq!(name_hash(&[u16::from(b'a')]), 0x8020);
    }

    #[test]
    fn checksums_rotate_and_add() {
        assert_eq!(checksum32(0, &[1]), 1);
        assert_eq!(checksum32(0, &[1, 0]), 0x8000_0000);
        assert_eq!(checksum16(0, &[1, 0, 2]), 0x4002);
    }
}
