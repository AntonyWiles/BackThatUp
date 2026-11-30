//! Browsing and copying files out of a partition backup, on a real NTFS
//! filesystem (see `data/README.md`).

use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

use btu_core::archive::Archive;
use btu_core::browse::Browser;
use btu_core::partition::ImageOptions;
use btu_core::{Compression, Ignore, PartitionInfo};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("btu-browse-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn image() -> Vec<u8> {
    fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ntfs-testfs1.img")).unwrap()
}

fn backed_up(t: &TempDir, disk: &[u8]) -> Archive {
    let p = t.0.join("T.btu");
    let mut a = Archive::open_for_backup(&p).unwrap();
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
        .unwrap();
    a
}

#[test]
fn lists_folders_and_files_with_sizes_and_times() {
    let t = TempDir::new("list");
    let a = backed_up(&t, &image());
    let mut b = Browser::open(&a, 1).unwrap();
    let root = b.list("").unwrap();
    let names: Vec<&str> = root.iter().map(|e| e.name.as_str()).collect();
    // Folders first; NTFS metadata files ($MFT...) and 8.3 names are left out.
    assert_eq!(names[0], "many_subdirs", "{names:?}");
    for want in ["1000-bytes-file", "empty-file", "file-with-12345", "sparse-file"] {
        assert!(names.contains(&want), "{names:?}");
    }
    assert!(!names.iter().any(|n| n.starts_with('$')), "{names:?}");
    let get = |n: &str| root.iter().find(|e| e.name == n).unwrap().clone();
    assert!(get("many_subdirs").dir);
    assert_eq!(get("1000-bytes-file").size, 1000);
    assert_eq!(get("file-with-12345").size, 5);
    assert_eq!(get("sparse-file").size, 500_005);
    // 2021-01-01 13:37 (in whatever zone the image was made): within a day.
    let empty = get("empty-file");
    assert!((empty.modified - 1_609_508_220).abs() < 86_400, "{}", empty.modified);

    // Folder 187's file record is damaged in the image; it still lists,
    // from the folder's own index.
    let subs = b.list("many_subdirs").unwrap();
    assert_eq!(subs.len(), 512);
    assert!(subs.iter().all(|e| e.dir));
    assert!(subs.iter().any(|e| e.name == "187"));
    assert!(b.list(r"many_subdirs\77").unwrap().is_empty());
    assert!(b.list("many_subdirs/77").unwrap().is_empty());
    assert!(b.list("nope").is_err());
    assert!(b.is_dir("many_subdirs").unwrap() && !b.is_dir("empty-file").unwrap());
}

#[test]
fn copies_files_folders_and_everything_out() {
    let t = TempDir::new("copy");
    let a = backed_up(&t, &image());
    let mut b = Browser::open(&a, 1).unwrap();

    let out = t.0.join("one");
    let st = b.copy_out("1000-bytes-file", &out, true, &mut |_, _| {}).unwrap();
    assert_eq!((st.files, st.bytes), (1, 1000));
    assert_eq!(fs::read(out.join("1000-bytes-file")).unwrap(), b"12345".repeat(200));
    // Never overwrites.
    assert!(b.copy_out("1000-bytes-file", &out, true, &mut |_, _| {}).is_err());

    let sparse = fs::read({
        b.copy_out("sparse-file", &out, true, &mut |_, _| {}).unwrap();
        out.join("sparse-file")
    })
    .unwrap();
    assert_eq!(sparse.len(), 500_005);
    assert_eq!(&sparse[..5], b"12345");
    assert_eq!(&sparse[500_000..], b"11111");
    assert!(sparse[5..500_000].iter().all(|&c| c == 0));

    // The image has one damaged file record (folder 187): it is reported,
    // the rest is copied.
    let st = b.copy_out("many_subdirs", &out, true, &mut |_, _| {}).unwrap();
    assert_eq!(st.dirs, 512);
    assert_eq!(st.errors.len(), 1, "{:?}", st.errors);
    assert!(st.errors[0].starts_with(r"many_subdirs\187: damaged in the backup"), "{:?}", st.errors);
    assert!(out.join("many_subdirs").join("512").is_dir());

    let all = t.0.join("all");
    let st = b.copy_out("", &all, true, &mut |_, _| {}).unwrap();
    assert_eq!(st.errors.len(), 1, "{:?}", st.errors);
    assert_eq!(fs::read(all.join("file-with-12345")).unwrap(), b"12345");
    assert_eq!(fs::read(all.join("empty-file")).unwrap(), b"");
    assert!(all.join("many_subdirs").join("1").is_dir());
}

#[test]
fn an_incremental_version_shows_its_own_files() {
    let t = TempDir::new("inc");
    let mut disk = image();
    let mut a = backed_up(&t, &disk);
    // Change the resident file's content in place: "12345" -> "54321".
    let at = disk.windows(5).position(|w| w == b"12345").unwrap();
    disk[at..at + 5].copy_from_slice(b"54321");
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
    let (v2, _) = a
        .backup(&mut Cursor::new(&disk), None, &[], &opts, Compression::Fast, false, &mut |_| {})
        .unwrap();
    assert!(!v2.full && v2.new_blocks == 1);

    let read = |id: u32| {
        let out = t.0.join(format!("v{id}"));
        Browser::open(&a, id).unwrap().copy_out("file-with-12345", &out, true, &mut |_, _| {}).unwrap();
        fs::read(out.join("file-with-12345")).unwrap()
    };
    assert_eq!(read(1), b"12345");
    assert_eq!(read(2), b"54321");
}



/// Write a demo backup file to look at in the app:
/// `$env:BTU_DEMO='C:\x\T.btu'; cargo test -p btu-core --test browse demo -- --ignored`
#[test]
#[ignore]
fn demo_file() {
    let p = PathBuf::from(std::env::var("BTU_DEMO").expect("set BTU_DEMO"));
    let _ = fs::remove_file(&p);
    let t = TempDir::new("demo");
    let a = backed_up(&t, &image());
    drop(a);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::copy(t.0.join("T.btu"), &p).unwrap();
}
