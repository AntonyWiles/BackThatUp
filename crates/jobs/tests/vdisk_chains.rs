//! Checkpoint chains made by Windows itself (diskpart, see
//! tools\vdisk-windows.ps1): each disk in a chain reads back with exactly
//! the files it had at its level. Skipped when the test guests
//! (.work\vdisk\guests) aren't there.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use btu_vdisk::{Disk, Fs};

fn guests() -> Option<PathBuf> {
    let d = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"..\..\.work\vdisk\guests");
    d.join("chain-vhdx.files.json").exists().then_some(d)
}

fn ident(p: &Path) -> Result<PathBuf, String> {
    Ok(p.to_path_buf())
}

fn check_chain(dir: &Path, manifest: &str) {
    let text = std::fs::read_to_string(dir.join(manifest)).unwrap();
    let m: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap();
    for (file, level) in m.as_object().unwrap() {
        let disk = Arc::new(Disk::open(&dir.join(file), &ident).unwrap_or_else(|e| panic!("{file}: {e}")));
        let l = btu_vdisk::parts::layout(disk.clone(), disk.sector_size()).unwrap();
        let part = l.parts.iter().find(|p| p.fs == Fs::Ntfs).unwrap_or_else(|| panic!("{file}: no NTFS"));
        let r = btu_vdisk::Cursor::new(l.open(disk.clone(), part));
        let mut b = btu_core::browse::Browser::open_reader(Box::new(r)).unwrap();
        let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join("chains").join(file);
        let _ = std::fs::remove_dir_all(&out);
        std::fs::create_dir_all(&out).unwrap();
        let st = b.copy_out("", &out, false, &mut |_, _| {}).unwrap();
        assert!(st.errors.is_empty(), "{file}: {:?}", st.errors);
        let files = level["files"].as_array().unwrap();
        for f in files {
            let rel = f["path"].as_str().unwrap().trim_start_matches('/');
            let p = out.join(rel);
            let data = std::fs::read(&p).unwrap_or_else(|e| panic!("{file}: {rel}: {e}"));
            assert_eq!(data.len() as u64, f["size"].as_u64().unwrap(), "{file}: {rel}");
            assert_eq!(hex(&sha256(&data)), f["sha256"].as_str().unwrap(), "{file}: {rel}");
        }
        // Nothing more than the level has (deleted files stay deleted).
        let mut found = Vec::new();
        let mut stack = vec![out.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if e.file_name().eq_ignore_ascii_case("System Volume Information") {
                    continue;
                }
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    found.push(e.path());
                }
            }
        }
        let want: Vec<PathBuf> = files.iter().map(|f| out.join(f["path"].as_str().unwrap().trim_start_matches('/'))).collect();
        for p in &found {
            assert!(want.contains(p), "{file}: unexpected {}", p.display());
        }
        let _ = std::fs::remove_dir_all(&out);
    }
}

#[test]
fn windows_checkpoint_chains_read_level_by_level() {
    let Some(dir) = guests() else {
        eprintln!("no test guests; skipped");
        return;
    };
    check_chain(&dir, "chain-vhdx.files.json");
    check_chain(&dir, "chain-vhd.files.json");
}

#[test]
fn a_base_disk_reads_through_to_its_newest_checkpoint() {
    let Some(dir) = guests() else {
        eprintln!("no test guests; skipped");
        return;
    };
    let kids = btu_vdisk::newest_child(&dir.join("chain-base.vhdx"), &ident).unwrap();
    let names: Vec<String> = kids.iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["chain-child1.avhdx", "chain-child2.avhdx"]);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---- SHA-256, so the test needs no extra crate ----

fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}
