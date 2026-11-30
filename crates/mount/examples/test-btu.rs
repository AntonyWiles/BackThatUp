//! Make a small `.btu` backup from a partition image, to try mounting:
//!     cargo run -p btu-mount --example test-btu -- <image> <out.btu>
//! (`crates/core/tests/data/ntfs-testfs1.img` is a 2 MiB NTFS.) A `.vhd`
//! (fixed size, MBR) is read as a disk: its first partition is backed up.

use std::io::Cursor;

use btu_core::archive::Archive;
use btu_core::partition::ImageOptions;
use btu_core::{Compression, Ignore, PartitionInfo};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [image, out] = &args[..] else {
        eprintln!("usage: test-btu <image> <out.btu>");
        std::process::exit(2);
    };
    let mut disk = std::fs::read(image).expect("read the image");
    if image.to_lowercase().ends_with(".vhd") {
        let e = &disk[446..462];
        let start = u32::from_le_bytes(e[8..12].try_into().unwrap()) as usize * 512;
        let len = u32::from_le_bytes(e[12..16].try_into().unwrap()) as usize * 512;
        disk = disk[start..start + len].to_vec();
    }
    let mut a = Archive::open_for_backup(std::path::Path::new(out)).expect("open the backup file");
    let opts = ImageOptions {
        partition: PartitionInfo {
            mount: "T:\\".into(),
            filesystem: "NTFS".into(),
            size: disk.len() as u64,
            ..Default::default()
        },
        total_bytes: disk.len() as u64,
        block_size: 64 * 1024,
        used_clusters_only: false,
        vss: false,
        taken_ns: None,
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    a.backup(&mut Cursor::new(disk), None, &[], &opts, Compression::Fast, false, &mut |_| {})
        .expect("back up");
    println!("wrote {out}");
}
