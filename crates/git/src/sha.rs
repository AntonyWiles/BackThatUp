//! SHA-256 through Windows' own CNG provider (`bcrypt.dll`), so the
//! `SHA256SUMS.txt` lists match `Get-FileHash` and `sha256sum`.

use std::io::Read;
use std::path::Path;

use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_HASH_HANDLE, BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash, BCryptDestroyHash, BCryptFinishHash,
    BCryptHashData,
};

pub struct Sha256 {
    h: BCRYPT_HASH_HANDLE,
}

impl Sha256 {
    pub fn new() -> Sha256 {
        let mut h: BCRYPT_HASH_HANDLE = std::ptr::null_mut();
        // SAFETY: the SHA-256 pseudo-handle needs no hash object buffer; `h`
        // is a live local the call writes the new handle into.
        let st = unsafe {
            BCryptCreateHash(BCRYPT_SHA256_ALG_HANDLE, &mut h, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0)
        };
        assert!(st >= 0 && !h.is_null(), "BCryptCreateHash failed: {st:#x}");
        Sha256 { h }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let n = data.len().min(u32::MAX as usize);
            // SAFETY: `self.h` is a live hash handle and `data[..n]` a live slice.
            let st = unsafe { BCryptHashData(self.h, data.as_ptr(), n as u32, 0) };
            assert!(st >= 0, "BCryptHashData failed: {st:#x}");
            data = &data[n..];
        }
    }

    pub fn finish(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        // SAFETY: `self.h` is live and `out` holds the 32 bytes SHA-256 makes.
        let st = unsafe { BCryptFinishHash(self.h, out.as_mut_ptr(), 32, 0) };
        assert!(st >= 0, "BCryptFinishHash failed: {st:#x}");
        out
    }
}

impl Default for Sha256 {
    fn default() -> Self {
        Sha256::new()
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        // SAFETY: the handle was made by BCryptCreateHash and is freed once.
        unsafe { BCryptDestroyHash(self.h) };
    }
}

/// Lowercase hex.
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn of_bytes(b: &[u8]) -> String {
    let mut s = Sha256::new();
    s.update(b);
    hex(&s.finish())
}

/// The file's hash (lowercase hex) and its length.
pub fn of_file(p: &Path) -> std::io::Result<(String, u64)> {
    let mut f = std::fs::File::open(p)?;
    let mut s = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        len += n as u64;
        s.update(&buf[..n]);
    }
    Ok((hex(&s.finish()), len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_values() {
        assert_eq!(of_bytes(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(of_bytes(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
