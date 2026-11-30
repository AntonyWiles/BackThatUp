//! CRC-32C (Castagnoli), which VHDX uses for its headers, region tables
//! and log entries.

const POLY: u32 = 0x82F6_3B78;

const fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static TABLE: [u32; 256] = table();

/// CRC-32C of `data`, with the four bytes at `skip` (the checksum field
/// itself) read as zeroes.
pub fn crc32c_skip(data: &[u8], skip: Option<usize>) -> u32 {
    let mut c = !0u32;
    for (i, &b) in data.iter().enumerate() {
        let b = match skip {
            Some(s) if i >= s && i < s + 4 => 0,
            _ => b,
        };
        c = TABLE[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_value() {
        // RFC 3720 B.4: 32 bytes of zeroes.
        assert_eq!(crc32c_skip(&[0u8; 32], None), 0x8A91_36AA);
        assert_eq!(crc32c_skip(b"123456789", None), 0xE306_9283);
        let mut d = *b"12345678\xFF\xFF\xFF\xFF9";
        let a = crc32c_skip(&d, Some(8));
        d[8..12].fill(0);
        assert_eq!(a, crc32c_skip(&d, None));
    }
}
