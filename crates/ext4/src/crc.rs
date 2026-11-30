//! The three checksums ext4 and jbd2 use, written out by hand (they are
//! small and the crate has no dependencies):
//!
//! - CRC32C (Castagnoli, reflected), in the "raw" form the kernel's
//!   `ext4_chksum`/`jbd2_chksum` use: no inversion on the way in or out, the
//!   caller passes the seed (usually `!0`).
//! - CRC16 (ANSI, reflected polynomial 0xA001), for `gdt_csum` group
//!   descriptors.
//! - CRC32 big-endian (polynomial 0x04C11DB7, not reflected), for the old
//!   jbd2 `COMPAT_CHECKSUM` commit checksums.

const fn crc32c_table() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static CRC32C: [[u32; 256]; 8] = crc32c_table();

/// Raw CRC32C of `data` continuing from `crc` (no pre/post inversion).
pub fn crc32c(mut crc: u32, data: &[u8]) -> u32 {
    let t = &CRC32C;
    let (chunks, rest) = data.as_chunks::<8>();
    for c in chunks {
        let lo = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) ^ crc;
        let hi = u32::from_le_bytes([c[4], c[5], c[6], c[7]]);
        crc = t[7][(lo & 0xFF) as usize]
            ^ t[6][((lo >> 8) & 0xFF) as usize]
            ^ t[5][((lo >> 16) & 0xFF) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xFF) as usize]
            ^ t[2][((hi >> 8) & 0xFF) as usize]
            ^ t[1][((hi >> 16) & 0xFF) as usize]
            ^ t[0][(hi >> 24) as usize];
    }
    for &b in rest {
        crc = (crc >> 8) ^ t[0][((crc ^ u32::from(b)) & 0xFF) as usize];
    }
    crc
}

/// CRC16 (ANSI, reflected) of `data` continuing from `crc`.
pub fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// CRC32 big-endian (not reflected) of `data` continuing from `crc`, as the
/// kernel's `crc32_be`.
pub fn crc32_be(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_check_value() {
        // The standard check value is with pre/post inversion.
        assert_eq!(!crc32c(!0, b"123456789"), 0xE306_9283);
        // Split input gives the same result.
        let a = crc32c(!0, b"1234");
        assert_eq!(!crc32c(a, b"56789"), 0xE306_9283);
        // Long input exercises the 8-byte path against the byte path.
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let mut slow = !0u32;
        for &b in &data {
            slow = (slow >> 8) ^ CRC32C[0][((slow ^ u32::from(b)) & 0xFF) as usize];
        }
        assert_eq!(crc32c(!0, &data), slow);
    }

    #[test]
    fn crc16_check_value() {
        // CRC-16/ARC check value.
        assert_eq!(crc16(0, b"123456789"), 0xBB3D);
    }

    #[test]
    fn crc32_be_check_value() {
        // CRC-32/MPEG-2 check value (init !0, no final xor).
        assert_eq!(crc32_be(!0, b"123456789"), 0x0376_E6E7);
    }
}
