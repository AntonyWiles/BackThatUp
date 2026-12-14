//! End-to-end tests of the `btu` command line: every command and option in
//! the usage text, run as the real binary against real folders.
//!
//! Every test works in its own temporary folder and passes `--config` (and
//! sets `BTU_CONFIG` and `ProgramData` for the child) so the real job file
//! and app log are never touched. `clean --delete` only runs with every
//! cleanup folder moved into the test folder, and checks that first.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use btu_core::Repo;
use btu_jobs::{Kind, Schedule, Store, Vss};

const BTU: &str = env!("CARGO_BIN_EXE_btu");

/// A fixed, long-past modified time, so unchanged-file detection is not at
/// the mercy of the clock.
const T0: u64 = 1_700_000_000;

// ---------------------------------------------------------------- helpers

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("btu-cli-{tag}-{}", std::process::id()));
        if p.exists() {
            clear_readonly(&p);
            let _ = fs::remove_dir_all(&p);
        }
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            clear_readonly(&self.0);
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn clear_readonly(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if let Ok(md) = fs::symlink_metadata(&p) {
            if md.is_dir() {
                clear_readonly(&p);
            }
            let mut perm = md.permissions();
            if perm.readonly() {
                perm.set_readonly(false);
                let _ = fs::set_permissions(&p, perm);
            }
        }
    }
}

/// One test's sandbox: a temp folder with its own job file.
struct T {
    dir: TempDir,
}

/// What a `btu` run printed and how it exited.
struct Res {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Res {
    #[track_caller]
    fn ok(self) -> Res {
        assert_eq!(
            self.code,
            Some(0),
            "expected success\n--- stdout\n{}\n--- stderr\n{}",
            self.out,
            self.err
        );
        self
    }

    /// Must fail, and say `needle` (on stderr or stdout).
    #[track_caller]
    fn fails(self, needle: &str) -> Res {
        assert!(
            self.code.is_some_and(|c| c != 0),
            "expected failure\n--- stdout\n{}\n--- stderr\n{}",
            self.out,
            self.err
        );
        assert!(
            self.err.contains(needle) || self.out.contains(needle),
            "expected the message to contain {needle:?}\n--- stdout\n{}\n--- stderr\n{}",
            self.out,
            self.err
        );
        self
    }

    #[track_caller]
    fn says(&self, needle: &str) -> &Res {
        assert!(
            self.out.contains(needle),
            "expected stdout to contain {needle:?}\n--- stdout\n{}\n--- stderr\n{}",
            self.out,
            self.err
        );
        self
    }
}

impl T {
    fn new(tag: &str) -> T {
        T {
            dir: TempDir::new(tag),
        }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.0.join(rel)
    }

    fn config(&self) -> PathBuf {
        self.p("cfg\\config.json")
    }

    fn store(&self) -> Store {
        Store::new(Some(self.config()))
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BTU);
        // Safety nets: even a run without --config never sees the real job
        // file or writes the real app log.
        c.env("BTU_CONFIG", self.p("cfg-env\\config.json"));
        c.env("ProgramData", self.p("programdata"));
        c.stdin(Stdio::null());
        c
    }

    /// Run with exactly these arguments (no --config added).
    fn raw(&self, args: &[&str]) -> Res {
        self.raw_with(self.cmd(), args)
    }

    fn raw_with(&self, mut c: Command, args: &[&str]) -> Res {
        let o = c.args(args).output().expect("run btu");
        Res {
            code: o.status.code(),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }

    /// Run with `--config <tmp>\cfg\config.json` first.
    fn run(&self, args: &[&str]) -> Res {
        let cfg = self.config();
        let mut all = vec!["--config", s(&cfg)];
        all.extend_from_slice(args);
        self.raw(&all)
    }

    fn init(&self, repo: &Path) {
        self.run(&["init", s(repo)]).ok();
    }

    /// Back up and return the short snapshot id it printed.
    fn backup(&self, repo: &Path, src: &Path, extra: &[&str]) -> (String, Res) {
        let mut a = vec!["backup", s(repo), s(src), "--vss", "off"];
        a.extend_from_slice(extra);
        let r = self.run(&a).ok();
        (snap_id(&r.out), r)
    }
}

fn s(p: &Path) -> &str {
    p.to_str().expect("utf-8 path")
}

fn write(p: &Path, data: &[u8]) {
    if let Some(d) = p.parent() {
        fs::create_dir_all(d).unwrap();
    }
    fs::write(p, data).unwrap();
}

fn set_mtime(p: &Path, secs: u64) {
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
        .unwrap();
}

/// Write and give the file a fixed modified time.
fn write_at(p: &Path, data: &[u8], secs: u64) {
    write(p, data);
    set_mtime(p, secs);
}

fn set_readonly(p: &Path) {
    let mut perm = fs::metadata(p).unwrap().permissions();
    perm.set_readonly(true);
    fs::set_permissions(p, perm).unwrap();
}

/// Deterministic incompressible bytes.
fn rand_bytes(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.truncate(n);
    out
}

/// Every file and folder under `root`: path -> contents (`None` for a
/// folder). The `.btu-deleted` / `.btu-sync` folders at the top are left out.
fn tree(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if !rel.contains('/') && rel.starts_with(".btu-") {
                continue;
            }
            if p.is_dir() {
                out.insert(rel, None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// Like [`tree`] but including the reserved folders: everything on disk.
fn everything(root: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        for e in fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if p.is_dir() {
                out.insert(rel, None);
                walk(root, &p, out);
            } else {
                out.insert(rel, Some(fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    if root.exists() {
        walk(root, root, &mut out);
    }
    out
}

#[track_caller]
fn assert_same(
    got: &BTreeMap<String, Option<Vec<u8>>>,
    want: &BTreeMap<String, Option<Vec<u8>>>,
    what: &str,
) {
    let gk: BTreeSet<&String> = got.keys().collect();
    let wk: BTreeSet<&String> = want.keys().collect();
    if gk != wk {
        panic!(
            "{what}: different entries\n  unexpected: {:?}\n  missing: {:?}",
            gk.difference(&wk).collect::<Vec<_>>(),
            wk.difference(&gk).collect::<Vec<_>>()
        );
    }
    for (k, v) in want {
        let g = &got[k];
        if g != v {
            panic!(
                "{what}: {k} differs ({:?} vs {:?} bytes)",
                g.as_ref().map(Vec::len),
                v.as_ref().map(Vec::len)
            );
        }
    }
}

fn file_mtimes(root: &Path) -> BTreeMap<String, SystemTime> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, fs::metadata(&p).unwrap().modified().unwrap());
            }
        }
    }
    out
}

/// Files under `root` (recursively), excluding folders.
fn set_all_mtimes(root: &Path, secs: u64) {
    for k in file_mtimes(root).keys() {
        set_mtime(&root.join(k.replace('/', "\\")), secs);
    }
}

/// The short id from "Snapshot 0123456789ab of ...".
fn snap_id(out: &str) -> String {
    let line = out
        .lines()
        .find(|l| l.starts_with("Snapshot "))
        .unwrap_or_else(|| panic!("no snapshot line in:\n{out}"));
    line[9..21].to_string()
}

/// Number after `label` in text like "  3 unchanged files skipped".
fn number_before(out: &str, label: &str) -> u64 {
    for l in out.lines() {
        if let Some(i) = l.find(label) {
            let head = l[..i].trim_end();
            let num: String = head
                .chars()
                .rev()
                .take_while(char::is_ascii_digit)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            return num.parse().unwrap_or_else(|_| panic!("no number before {label:?} in {l:?}"));
        }
    }
    panic!("{label:?} not in:\n{out}");
}

/// A stored chunk: its id and where its bytes are (packs hold many).
#[derive(Debug, Clone, PartialEq)]
struct StoredChunk {
    id: String,
    file: PathBuf,
    offset: u64,
    len: u64,
}

impl StoredChunk {
    fn raw(&self) -> Vec<u8> {
        let b = fs::read(&self.file).unwrap();
        b[self.offset as usize..(self.offset + self.len) as usize].to_vec()
    }

    /// Flip the byte in the middle of the stored chunk.
    fn damage(&self) {
        let mut b = fs::read(&self.file).unwrap();
        b[(self.offset + self.len / 2) as usize] ^= 0xFF;
        fs::write(&self.file, b).unwrap();
    }

    fn remove(&self, repo: &Path) {
        let mut r = btu_core::Repo::open(repo).unwrap();
        r.delete_chunk(&btu_core::snapshot::ChunkId::from_hex(&self.id).unwrap()).unwrap();
    }
}

/// Every chunk stored in a repository, by id.
fn chunk_files(repo: &Path) -> Vec<StoredChunk> {
    let mut r = btu_core::Repo::open(repo).unwrap();
    let mut out: Vec<StoredChunk> = r
        .chunk_ids()
        .unwrap()
        .iter()
        .map(|id| {
            let (file, offset, len) = r.chunk_location(id).unwrap();
            StoredChunk { id: id.to_hex(), file, offset, len }
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn snapshot_files(repo: &Path) -> BTreeSet<String> {
    fs::read_dir(repo.join("snapshots"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Snapshot rows in `btu snapshots` output (their short ids).
fn snapshot_rows(out: &str) -> Vec<String> {
    out.lines()
        .take_while(|l| !l.is_empty())
        .filter(|l| l.len() > 12 && l[..12].bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|l| l[..12].to_string())
        .collect()
}

/// Paths `btu ls` printed (folders end in `/`).
fn ls_paths(out: &str) -> BTreeSet<String> {
    out.lines()
        .filter(|l| l.len() > 13)
        .map(|l| l[13..].to_string())
        .collect()
}

/// Days from 1970-01-01 to a date (proleptic Gregorian).
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Noon UTC on a date: the same local day in every time zone.
fn noon(y: i64, m: i64, d: i64) -> u64 {
    (days(y, m, d) * 86_400 + 43_200) as u64
}

/// Give the repository's snapshots (oldest first) these start times.
fn retime(repo: &Path, times: &[u64]) {
    let r = Repo::open(repo).unwrap();
    let snaps = r.snapshots().unwrap();
    assert_eq!(snaps.len(), times.len());
    for ((id, mut snap), &t) in snaps.into_iter().zip(times) {
        snap.time = t;
        snap.time_ns = t * 1_000_000_000;
        let new = r.save_snapshot(&snap).unwrap();
        assert_ne!(new, id);
        r.delete_snapshot(&id).unwrap();
    }
}

fn snapshot_times(repo: &Path) -> Vec<u64> {
    let mut v: Vec<u64> = Repo::open(repo)
        .unwrap()
        .snapshots()
        .unwrap()
        .into_iter()
        .map(|(_, s)| s.time)
        .collect();
    v.sort_unstable();
    v
}

/// The test tree: nested folders, an empty file and folder, a 5 MiB file
/// (several chunks), unicode names, and a read-only file.
fn sample_tree(root: &Path) {
    write(&root.join("a.txt"), b"hello world\n");
    write(&root.join("empty.txt"), b"");
    write(
        &root.join("sub\\b.txt"),
        "compressible line of text\n".repeat(400).as_bytes(),
    );
    write(&root.join("sub\\deeper\\deepest\\c.bin"), &rand_bytes(7, 3000));
    fs::create_dir_all(root.join("sub\\empty_dir")).unwrap();
    write(&root.join("big.bin"), &rand_bytes(1, 5 << 20));
    write(
        &root.join("Ñandú\\café ünïcødé 日本語.txt"),
        "unicode ✓".as_bytes(),
    );
    write(&root.join("Ñandú\\emoji 😀 name.txt"), b"emoji");
    write(&root.join("readonly.txt"), b"do not touch");
    set_all_mtimes(root, T0);
    set_readonly(&root.join("readonly.txt"));
}

fn job_named(t: &T, name: &str) -> btu_jobs::Job {
    t.store()
        .load()
        .unwrap()
        .jobs
        .into_iter()
        .find(|j| j.name == name)
        .unwrap_or_else(|| panic!("no job {name}"))
}

/// Kills the child when dropped, so a failing test leaves nothing running.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ------------------------------------------------- help, version, options

#[test]
fn help_lists_every_command() {
    let t = T::new("help");
    for flag in ["help", "-h", "--help"] {
        let r = t.raw(&[flag]).ok();
        r.says("USAGE:");
        for cmd in [
            "drives",
            "scan <path>",
            "init <repo>",
            "backup <repo> <folder>",
            "--exclude-file",
            "--max-size",
            "--vss MODE",
            "snapshots <repo>",
            "ls <repo>",
            "restore <repo>",
            "verify <repo>",
            "test-restore <repo>",
            "forget <repo>",
            "prune <repo>",
            "log <repo>",
            "job add <name>",
            "job list",
            "job remove <name>",
            "job enable <name>",
            "run <name> | run --due | run --all",
            "mirror <source> <dest>",
            "skip add-type",
            "agent",
            "service status",
            "service install",
            "service uninstall",
            "service start | service stop",
            "--no-elevate",
            "clean --list",
            "--config FILE",
            "ctl <command>",
            "version",
        ] {
            r.says(cmd);
        }
    }
}

#[test]
fn version_prints_the_package_version() {
    let t = T::new("version");
    let want = format!("btu {}", env!("CARGO_PKG_VERSION"));
    for flag in ["version", "-V", "--version"] {
        let r = t.raw(&[flag]).ok();
        assert_eq!(r.out.trim(), want);
    }
}

#[test]
fn unknown_commands_and_options_fail() {
    let t = T::new("unknown");
    t.run(&["frobnicate"]).fails("unknown command 'frobnicate'");
    t.run(&["snapshots", "x", "--bogus"]).fails("unknown option '--bogus'");
    t.run(&["scan", s(t.dir.0.as_path()), "--top"]).fails("--top needs a value");
    t.run(&["snapshots"]).fails("usage: btu snapshots <repo>");
    t.run(&["job"]).fails("usage: btu job");
    t.run(&["job", "frob"]).fails("unknown job command 'frob'");
}

#[test]
fn config_option_and_env_var() {
    let t = T::new("config");
    t.raw(&["--config"]).fails("--config needs a file");
    t.raw(&["job", "list", "--config"]).fails("--config needs a file");

    let src = t.p("src");
    fs::create_dir_all(&src).unwrap();
    let dest = t.p("dest");
    // --config after the command works too.
    let cfg = t.p("after\\jobs.json");
    t.raw(&[
        "job", "add", "A", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
        "--config", s(&cfg),
    ])
    .ok()
    .says(&format!("Saved in {}", cfg.display()));
    assert!(cfg.is_file());
    assert_eq!(Store::new(Some(cfg.clone())).load().unwrap().jobs.len(), 1);

    // BTU_CONFIG is used when there's no --config...
    let env_cfg = t.p("env\\jobs.json");
    let mut c = t.cmd();
    c.env("BTU_CONFIG", &env_cfg);
    t.raw_with(
        c,
        &["job", "add", "B", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest)],
    )
    .ok();
    let jobs = Store::new(Some(env_cfg.clone())).load().unwrap().jobs;
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].name, "B");
    let mut c = t.cmd();
    c.env("BTU_CONFIG", &env_cfg);
    t.raw_with(c, &["job", "list"]).ok().says("B  [mirror]");

    // ...and --config wins over it.
    let mut c = t.cmd();
    c.env("BTU_CONFIG", &env_cfg);
    let r = t.raw_with(c, &["--config", s(&cfg), "job", "list"]).ok();
    r.says("A  [mirror]");
    assert!(!r.out.contains("B  [mirror]"));

    // The default sandbox config was never written by the runs above.
    assert!(!t.config().exists());
    assert!(!t.p("cfg-env\\config.json").exists());
}

// ---------------------------------------------------------- drives, scan

#[test]
fn drives_lists_the_system_drive() {
    let t = T::new("drives");
    let r = t.run(&["drives"]).ok();
    assert!(r.out.lines().next().unwrap().starts_with("Drive"));
    let sys = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    assert!(
        r.out.lines().any(|l| l.to_uppercase().starts_with(&sys.to_uppercase())),
        "{}",
        r.out
    );
}

#[test]
fn scan_reports_sizes_and_top() {
    let t = T::new("scan");
    let root = t.p("data");
    for i in 0..3 {
        write(&root.join(format!("big\\f{i}.bin")), &[1u8; 300]);
    }
    write(&root.join("root.bin"), &[2u8; 500]);
    write(&root.join("small\\y.bin"), &[3u8; 100]);

    let r = t.run(&["scan", s(&root)]).ok();
    r.says("in 5 files, 2 folders");
    let entries: Vec<&str> = r
        .out
        .lines()
        .skip_while(|l| !l.starts_with("Largest entries"))
        .skip(1)
        .take_while(|l| !l.is_empty())
        .collect();
    assert_eq!(entries.len(), 3, "{}", r.out);
    assert!(entries[0].ends_with("big") && entries[0].contains("900 B"), "{entries:?}");
    assert!(entries[1].ends_with("root.bin"), "{entries:?}");
    assert!(entries[2].ends_with("small"), "{entries:?}");
    let files: Vec<&str> = r
        .out
        .lines()
        .skip_while(|l| !l.starts_with("Largest files"))
        .skip(1)
        .collect();
    assert_eq!(files.len(), 5);
    assert!(files[0].contains("500 B") && files[0].ends_with("root.bin"));

    let r = t.run(&["scan", s(&root), "--top", "1"]).ok();
    let entries = r
        .out
        .lines()
        .skip_while(|l| !l.starts_with("Largest entries"))
        .skip(1)
        .take_while(|l| !l.is_empty())
        .count();
    let files: Vec<&str> = r
        .out
        .lines()
        .skip_while(|l| !l.starts_with("Largest files"))
        .skip(1)
        .collect();
    assert_eq!(entries, 1, "{}", r.out);
    assert_eq!(files.len(), 1, "{}", r.out);
    assert!(files[0].ends_with("root.bin"));

    t.run(&["scan", s(&root), "--top", "x"]).fails("--top needs a number");
    t.run(&["scan", s(&root.join("root.bin"))]).fails("not a folder");
}

// ------------------------------------------------------------------ init

#[test]
fn init_each_compression_level() {
    let t = T::new("init-levels");
    let src = t.p("src");
    let text = "the same words again and again\n".repeat(2000);
    write_at(&src.join("f.txt"), text.as_bytes(), T0);
    for (level, flag) in [("none", 0u8), ("fast", 1), ("balanced", 1), ("max", 1)] {
        let repo = t.p(&format!("repo-{level}"));
        t.run(&["init", s(&repo), "--compression", level])
            .ok()
            .says(&format!("compression {level}"));
        assert!(repo.join("chunks").is_dir() && repo.join("snapshots").is_dir());
        let cfg: serde_json::Value =
            serde_json::from_slice(&fs::read(repo.join("config")).unwrap()).unwrap();
        assert_eq!(cfg["compression"], level);

        t.backup(&repo, &src, &[]);
        let chunks = chunk_files(&repo);
        assert_eq!(chunks.len(), 1);
        let obj = chunks[0].raw();
        assert_eq!(&obj[..4], b"BTUO");
        assert_eq!(obj[5] & 1, flag, "{level}: compressed flag");
        if flag == 0 {
            assert_eq!(obj.len(), text.len() + 6);
        } else {
            assert!(obj.len() < text.len() / 4, "{level}: {} bytes", obj.len());
        }
        let out = t.p(&format!("out-{level}"));
        t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
        assert_same(&tree(&out), &tree(&src), level);
    }

    // The default is balanced.
    let repo = t.p("repo-default");
    t.run(&["init", s(&repo)]).ok().says("compression balanced");
}

#[test]
fn init_refuses_existing_and_bad_input() {
    let t = T::new("init-refuse");
    let repo = t.p("repo");
    t.init(&repo);
    let before = fs::read(repo.join("config")).unwrap();
    t.run(&["init", s(&repo)]).fails("is not empty");
    assert_eq!(fs::read(repo.join("config")).unwrap(), before, "config untouched");

    let full = t.p("full");
    write(&full.join("x.txt"), b"x");
    t.run(&["init", s(&full)]).fails("is not empty");
    assert!(!full.join("config").exists());

    // An empty existing folder is fine.
    let empty = t.p("empty");
    fs::create_dir_all(&empty).unwrap();
    t.init(&empty);

    t.run(&["init", s(&t.p("r2")), "--compression", "ultra"])
        .fails("unknown compression 'ultra'");
    assert!(!t.p("r2").exists());
    t.run(&["init"]).fails("usage: btu init");
}

// ------------------------------------------------------ backup / restore

#[test]
fn backup_and_restore_round_trip() {
    let t = T::new("roundtrip");
    let src = t.p("src");
    sample_tree(&src);
    let want = tree(&src);
    let repo = t.p("repo");
    t.init(&repo);
    let (id, r) = t.backup(&repo, &src, &[]);
    r.says("  8 files, 5 folders");
    r.says(&format!("of {}", src.display()));

    // latest, into a new folder.
    let out1 = t.p("out1");
    t.run(&["restore", s(&repo), "latest", s(&out1)])
        .ok()
        .says(&format!("Restored snapshot {id}"))
        .says("8 files, 5 folders");
    assert_same(&tree(&out1), &want, "restore latest");
    assert_eq!(file_mtimes(&out1), file_mtimes(&src), "modified times");
    assert!(fs::metadata(out1.join("readonly.txt")).unwrap().permissions().readonly());
    assert!(!fs::metadata(out1.join("a.txt")).unwrap().permissions().readonly());

    // An id prefix, into an existing empty folder.
    let out2 = t.p("out2");
    fs::create_dir_all(&out2).unwrap();
    t.run(&["restore", s(&repo), &id[..6], s(&out2)]).ok();
    assert_same(&tree(&out2), &want, "restore by prefix");
    // Prefixes are case-insensitive.
    let out3 = t.p("out3");
    t.run(&["restore", s(&repo), &id.to_uppercase(), s(&out3)]).ok();
    assert_same(&tree(&out3), &want, "restore by upper-case id");

    // A non-empty target is refused and left alone.
    let busy = t.p("busy");
    write(&busy.join("mine.txt"), b"keep me");
    t.run(&["restore", s(&repo), "latest", s(&busy)]).fails("is not empty");
    let mut only_mine = BTreeMap::new();
    only_mine.insert("mine.txt".to_string(), Some(b"keep me".to_vec()));
    assert_same(&tree(&busy), &only_mine, "refused target");

    t.run(&["restore", s(&repo), "ffffffffffff0", s(&t.p("x"))])
        .fails("no snapshot matches");
    t.run(&["restore", s(&repo), "latest"]).fails("usage: btu restore");
}

#[test]
fn restore_only_part_of_a_snapshot() {
    let t = T::new("restore-only");
    let src = t.p("src");
    sample_tree(&src);
    let repo = t.p("repo");
    t.init(&repo);
    t.backup(&repo, &src, &[]);
    let all = tree(&src);

    let out = t.p("sub");
    t.run(&["restore", s(&repo), "latest", s(&out), "--only", "sub"]).ok();
    let want: BTreeMap<_, _> = all
        .iter()
        .filter(|(k, _)| k.as_str() == "sub" || k.starts_with("sub/"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_same(&tree(&out), &want, "--only sub");

    // A single file, given with backslashes, with a unicode name.
    let out = t.p("one");
    t.run(&[
        "restore",
        s(&repo),
        "latest",
        s(&out),
        "--only",
        "Ñandú\\café ünïcødé 日本語.txt",
    ])
    .ok()
    .says("1 files, 0 folders");
    let got = tree(&out);
    assert_eq!(
        got.get("Ñandú/café ünïcødé 日本語.txt").cloned().flatten(),
        Some("unicode ✓".as_bytes().to_vec())
    );
    assert_eq!(got.values().filter(|v| v.is_some()).count(), 1);

    t.run(&["restore", s(&repo), "latest", s(&t.p("none")), "--only", "nope"])
        .fails("'nope' is not in this snapshot");
}

#[test]
fn backup_exclusions_really_leave_files_out() {
    let t = T::new("exclude");
    let src = t.p("src");
    for f in [
        "keep.txt",
        "x.tmp",
        "keep.tmp",
        "node_modules\\a.js",
        "sub\\node_modules\\b.js",
        "build\\out.o",
        "sub\\build\\kept.o",
        "Downloads\\disk.iso",
        "sub\\Downloads\\kept.iso",
        "notes.log",
    ] {
        write_at(&src.join(f), f.as_bytes(), T0);
    }
    write_at(&src.join("big.dat"), &[7u8; 2000], T0);
    write_at(&src.join("small.dat"), &[7u8; 1000], T0);
    let rules = t.p("rules.txt");
    write(&rules, b"# a comment\n\n*.log\n");

    let repo = t.p("repo");
    t.init(&repo);
    let (_, r) = t.backup(
        &repo,
        &src,
        &[
            "--exclude", "node_modules/", "--exclude", "*.tmp", "--exclude", "!keep.tmp",
            "--exclude", "/build", "--exclude", "Downloads/*.iso", "--exclude-file",
            s(&rules), "--max-size", "1K",
        ],
    );
    r.says("excluded by rules");

    let out = t.p("out");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    let files: BTreeSet<String> = tree(&out)
        .into_iter()
        .filter(|(_, v)| v.is_some())
        .map(|(k, _)| k)
        .collect();
    let want: BTreeSet<String> = [
        "keep.txt",
        "keep.tmp",
        "sub/build/kept.o",
        "sub/Downloads/kept.iso",
        "small.dat",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    assert_eq!(files, want);
    assert!(!out.join("node_modules").exists() && !out.join("build").exists());
    // ls agrees with what was restored.
    let listed = ls_paths(&t.run(&["ls", s(&repo), "latest"]).ok().out);
    for f in &want {
        assert!(listed.contains(f), "{f} missing from ls: {listed:?}");
    }
    assert!(!listed.iter().any(|p| p.contains("node_modules") || p.ends_with(".log")));
}

#[test]
fn backup_rejects_bad_input() {
    let t = T::new("backup-bad");
    let src = t.p("src");
    write(&src.join("a.txt"), b"a");
    let repo = t.p("repo");
    t.init(&repo);
    let r = s(&repo);
    t.run(&["backup", s(&t.p("nope")), s(&src), "--vss", "off"])
        .fails("is not a BTU repository");
    t.run(&["backup", r, s(&src), "--vss", "sometimes"]).fails("unknown --vss mode");
    t.run(&["backup", r, s(&src), "--vss", "off", "--max-size", "lots"])
        .fails("can't read size 'lots'");
    t.run(&["backup", r, s(&src), "--vss", "off", "--exclude-file", s(&t.p("missing.txt"))])
        .fails("missing.txt");
    t.run(&["backup", r, s(&src), "--vss", "off", "--exclude", "/"]).fails("matches nothing");
    t.run(&["backup", r, s(&src), "--vss", "off", "--compression", "zip"])
        .fails("unknown compression");
    t.run(&["backup", r, s(&src.join("a.txt")), "--vss", "off"]).fails("is not a folder");
    t.run(&["backup", r]).fails("usage: btu backup");
    assert!(snapshot_files(&repo).is_empty(), "no snapshot from failed runs");
}

#[test]
fn backup_compression_option_applies_to_this_run_only() {
    let t = T::new("backup-compr");
    let src = t.p("src");
    let text = "squeeze me please\n".repeat(3000);
    write_at(&src.join("f.txt"), text.as_bytes(), T0);
    let repo = t.p("repo");
    t.init(&repo);
    t.backup(&repo, &src, &["--compression", "none"]);
    let chunks = chunk_files(&repo);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].raw()[5] & 1, 0, "stored uncompressed");
    let cfg: serde_json::Value =
        serde_json::from_slice(&fs::read(repo.join("config")).unwrap()).unwrap();
    assert_eq!(cfg["compression"], "balanced", "repository setting unchanged");
    let out = t.p("out");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    assert_same(&tree(&out), &tree(&src), "restore");
}

#[test]
fn incremental_backups_restore_each_version() {
    let t = T::new("incremental");
    let src = t.p("src");
    write_at(&src.join("keep1.txt"), b"one", T0);
    write_at(&src.join("keep2.txt"), b"two", T0);
    write_at(&src.join("sub\\mod.txt"), b"old", T0);
    write_at(&src.join("sub\\del.txt"), b"deleted later", T0);
    write_at(&src.join("gone\\x.txt"), b"folder removed later", T0);
    let mut big = rand_bytes(3, 2 << 20);
    write_at(&src.join("big.bin"), &big, T0);
    let v1 = tree(&src);

    let repo = t.p("repo");
    t.init(&repo);
    let (id1, r) = t.backup(&repo, &src, &[]);
    r.says("6 files, 2 folders");
    let chunks1 = chunk_files(&repo).len();

    // Change, add and delete files and folders.
    write_at(&src.join("sub\\mod.txt"), b"new and longer", T0 + 100);
    fs::remove_file(src.join("sub\\del.txt")).unwrap();
    fs::remove_dir_all(src.join("gone")).unwrap();
    write_at(&src.join("new\\added.txt"), b"brand new", T0 + 200);
    for b in &mut big[1_000_000..1_000_010] {
        *b ^= 0x5A;
    }
    write_at(&src.join("big.bin"), &big, T0 + 300);
    let v2 = tree(&src);
    assert_ne!(v1, v2);

    let (id2, r) = t.backup(&repo, &src, &[]);
    assert_ne!(id1, id2);
    r.says("5 files, 2 folders");
    assert_eq!(number_before(&r.out, "unchanged files skipped"), 2);
    let added = chunk_files(&repo).len() - chunks1;
    assert!((2..=5).contains(&added), "{added} new chunks; only the changes should be stored");
    assert_eq!(number_before(&r.out, "new chunks"), added as u64);

    // Nothing changed: nothing read, nothing stored.
    let (_, r) = t.backup(&repo, &src, &[]);
    assert_eq!(number_before(&r.out, "unchanged files skipped"), 5);
    assert_eq!(number_before(&r.out, "new chunks"), 0);

    let snaps = snapshot_rows(&t.run(&["snapshots", s(&repo)]).ok().out);
    assert_eq!(snaps.len(), 3);
    assert_eq!(snaps[0], id1, "oldest first");

    let out1 = t.p("out1");
    t.run(&["restore", s(&repo), &id1[..8], s(&out1)]).ok();
    assert_same(&tree(&out1), &v1, "first snapshot");
    let out2 = t.p("out2");
    t.run(&["restore", s(&repo), &id2, s(&out2)]).ok();
    assert_same(&tree(&out2), &v2, "second snapshot");
    let out3 = t.p("out3");
    t.run(&["restore", s(&repo), "latest", s(&out3)]).ok();
    assert_same(&tree(&out3), &v2, "latest");
    t.run(&["verify", s(&repo), "--full"]).ok();
}

// ------------------------------------------------------- snapshots, ls

#[test]
fn snapshots_and_ls() {
    let t = T::new("snapshots-ls");
    let repo = t.p("repo");
    t.init(&repo);
    t.run(&["snapshots", s(&repo)]).ok().says("No snapshots yet.");
    t.run(&["ls", s(&repo), "latest"]).fails("the repository has no snapshots");

    let a = t.p("a");
    sample_tree(&a);
    let b = t.p("b");
    write_at(&b.join("only.txt"), b"b", T0);
    let (ida, _) = t.backup(&repo, &a, &[]);
    let (idb, _) = t.backup(&repo, &b, &[]);

    let r = t.run(&["snapshots", s(&repo)]).ok();
    assert!(r.out.starts_with("ID"));
    assert_eq!(snapshot_rows(&r.out), vec![ida.clone(), idb.clone()]);
    r.says(&a.display().to_string()).says(&b.display().to_string());
    let last: Vec<&str> = r
        .out
        .lines()
        .skip_while(|l| !l.starts_with("Last backup:"))
        .skip(1)
        .collect();
    assert_eq!(last.len(), 2, "{}", r.out);

    let all = ls_paths(&t.run(&["ls", s(&repo), &ida]).ok().out);
    let want: BTreeSet<String> = tree(&a)
        .into_iter()
        .map(|(k, v)| if v.is_none() { format!("{k}/") } else { k })
        .collect();
    assert_eq!(all, want);

    let sub = ls_paths(&t.run(&["ls", s(&repo), &ida, "sub"]).ok().out);
    assert!(!sub.is_empty());
    assert!(sub.iter().all(|p| p.starts_with("sub/")), "{sub:?}");
    assert_eq!(sub.len(), want.iter().filter(|p| p.starts_with("sub/")).count());
    let deeper = ls_paths(&t.run(&["ls", s(&repo), &ida, "sub\\deeper\\"]).ok().out);
    let want_deeper: BTreeSet<String> = ["sub/deeper/", "sub/deeper/deepest/", "sub/deeper/deepest/c.bin"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(deeper, want_deeper);

    let latest = ls_paths(&t.run(&["ls", s(&repo), "latest"]).ok().out);
    assert_eq!(latest, ["only.txt".to_string()].into_iter().collect());
    t.run(&["ls", s(&repo), &ida, "no/such"]).fails("nothing at 'no/such'");
    t.run(&["ls", s(&repo)]).fails("usage: btu ls");
}

// ----------------------------------------------------------------- verify

#[test]
fn verify_quick_and_full() {
    let t = T::new("verify");
    let src = t.p("src");
    sample_tree(&src);
    let repo = t.p("repo");
    t.init(&repo);
    t.backup(&repo, &src, &[]);
    let n = chunk_files(&repo).len();
    t.run(&["verify", s(&repo)])
        .ok()
        .says("Quick check (use --full to re-read all data): OK")
        .says(&format!("1 snapshots, {n} chunks referenced, {n} stored, 0 unused"));
    t.run(&["verify", s(&repo), "--full"]).ok().says("Full check (all data re-read): OK");
    t.run(&["verify", s(&repo), "--repair"]).fails("--repair needs --full");
    t.run(&["verify", s(&t.p("nope"))]).fails("is not a BTU repository");

    // A chunk that has gone missing is found by the quick check.
    let victim = chunk_files(&repo)[0].clone();
    victim.remove(&repo);
    let name = victim.id.clone();
    t.run(&["verify", s(&repo)])
        .fails("FAILED - 1 missing")
        .says(&format!("missing chunk: {name}"));
}

#[test]
fn corrupt_chunk_is_found_repaired_and_healed() {
    let t = T::new("repair");
    let src = t.p("src");
    sample_tree(&src);
    let want = tree(&src);
    let repo = t.p("repo");
    t.init(&repo);
    let (id1, _) = t.backup(&repo, &src, &[]);

    // Damage the largest chunk (part of big.bin, stored uncompressed).
    let victim = chunk_files(&repo)
        .into_iter()
        .max_by_key(|c| c.len)
        .unwrap();
    victim.damage();
    let name = victim.id.clone();

    // The quick check only looks for presence, so it passes.
    t.run(&["verify", s(&repo)]).ok();
    t.run(&["verify", s(&repo), "--full"])
        .fails("FAILED - 0 missing, 1 damaged")
        .says(&format!("damaged chunk {}", &name[..12]));
    // Restoring and test-restoring see the damage.
    t.run(&["restore", s(&repo), "latest", s(&t.p("bad"))]).fails("items failed");
    t.run(&["test-restore", s(&repo), "--all"]).fails("files FAILED");

    t.run(&["verify", s(&repo), "--full", "--repair"]).fails("removed 1 damaged chunks");
    assert!(!chunk_files(&repo).iter().any(|c| c.id == victim.id), "damaged chunk removed");
    t.run(&["verify", s(&repo)])
        .fails("1 missing")
        .says(&format!("missing chunk: {name}"));

    // The next backup stores the chunk again from the unchanged original.
    let (_, r) = t.backup(&repo, &src, &[]);
    assert_eq!(number_before(&r.out, "new chunks"), 1, "{}", r.out);
    assert!(chunk_files(&repo).iter().any(|c| c.id == victim.id));
    t.run(&["verify", s(&repo), "--full"]).ok().says("OK");
    for (snap, dir) in [(id1.as_str(), "out1"), ("latest", "out2")] {
        let out = t.p(dir);
        t.run(&["restore", s(&repo), snap, s(&out)]).ok();
        assert_same(&tree(&out), &want, snap);
    }
}

// ------------------------------------------------------------ test-restore

#[test]
fn test_restore_sample_all_and_scratch() {
    let t = T::new("test-restore");
    let src = t.p("src");
    let mut contents = Vec::new();
    for i in 0..10 {
        let data = format!("file number {i}\n").repeat(i + 1).into_bytes();
        write_at(&src.join(format!("d{}\\f{i}.txt", i % 3)), &data, T0);
        contents.push(data);
    }
    let repo = t.p("repo");
    t.init(&repo);
    let (id, _) = t.backup(&repo, &src, &[]);
    let r = s(&repo);

    t.run(&["test-restore", r, "--sample", "3"])
        .ok()
        .says(": 3 files")
        .says("3 identical to the original")
        .says("Test restore: OK");
    t.run(&["test-restore", r, "--all"]).ok().says(": 10 files").says("10 identical");
    t.run(&["test-restore", r]).ok().says(": 10 files");
    t.run(&["test-restore", r, &id[..7], "--sample", "20"]).ok().says(": 10 files");

    // Scratch folder: written, then removed...
    let scratch = t.p("scratch");
    t.run(&["test-restore", r, "--all", "--scratch", s(&scratch)]).ok().says("10 identical");
    assert!(!scratch.exists(), "scratch removed without --keep");
    // ...or kept, holding exact copies.
    t.run(&["test-restore", r, "--all", "--scratch", s(&scratch), "--keep"]).ok();
    let mut kept: Vec<Vec<u8>> = tree(&scratch).into_values().flatten().collect();
    kept.sort();
    contents.sort();
    assert_eq!(kept, contents);
    // A non-empty scratch folder is refused.
    t.run(&["test-restore", r, "--scratch", s(&scratch)]).fails("is not empty");

    // Originals changed or deleted since are not failures.
    write_at(&src.join("d0\\f0.txt"), b"changed", T0 + 50);
    fs::remove_file(src.join("d1\\f1.txt")).unwrap();
    t.run(&["test-restore", r, "--all"])
        .ok()
        .says("8 identical")
        .says("1 changed since the backup")
        .says("1 no longer on disk");
    t.run(&["test-restore", r, "--sample", "x"]).fails("--sample needs a whole number");
}

// ---------------------------------------------------------------- forget

/// Make one snapshot per time in `times`, run forget with `rule`, and check
/// exactly `kept` remain.
fn forget_case(tag: &str, times: &[u64], rule: &[&str], kept: &[u64]) {
    let t = T::new(tag);
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"x", T0);
    let repo = t.p("repo");
    t.init(&repo);
    for _ in times {
        t.backup(&repo, &src, &[]);
    }
    retime(&repo, times);
    let mut args = vec!["forget", s(&repo)];
    args.extend_from_slice(rule);
    let r = t.run(&args).ok();
    r.says(&format!(
        "Forgot {} of {} snapshots",
        times.len() - kept.len(),
        times.len()
    ));
    let mut want = kept.to_vec();
    want.sort_unstable();
    assert_eq!(snapshot_times(&repo), want, "{rule:?}\n{}", r.out);
    t.run(&["verify", s(&repo)]).ok();
}

#[test]
fn forget_keep_last_and_dry_run() {
    let t = T::new("forget-last");
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"x", T0);
    let repo = t.p("repo");
    t.init(&repo);
    for _ in 0..4 {
        t.backup(&repo, &src, &[]);
    }
    let times = [noon(2024, 3, 1), noon(2024, 3, 2), noon(2024, 3, 3), noon(2024, 3, 4)];
    retime(&repo, &times);
    let before = snapshot_files(&repo);

    t.run(&["forget", s(&repo), "--keep-last", "2", "--dry-run"])
        .ok()
        .says("Dry run: would forget 2 of 4 snapshots")
        .says("keep (last)")
        .says("forget");
    assert_eq!(snapshot_files(&repo), before, "dry run changes nothing");

    t.run(&["forget", s(&repo), "--keep-last", "2"])
        .ok()
        .says("Forgot 2 of 4 snapshots")
        .says("Run 'btu prune'");
    assert_eq!(snapshot_times(&repo), times[2..].to_vec());

    t.run(&["forget", s(&repo)]).fails("no keep rule given");
    t.run(&["forget", s(&repo), "--keep-last", "two"]).fails("--keep-last needs a whole number");
    assert_eq!(snapshot_times(&repo).len(), 2);
}

#[test]
fn forget_keep_hourly() {
    let b = noon(2024, 6, 10);
    forget_case(
        "forget-hourly",
        &[b, b + 60, b + 3600, b + 7200, b + 10_800],
        &["--keep-hourly", "3"],
        &[b + 3600, b + 7200, b + 10_800],
    );
}

#[test]
fn forget_keep_daily() {
    let d = |k: u64| noon(2024, 6, 10) + k * 86_400;
    forget_case(
        "forget-daily",
        &[d(0), d(1), d(2), d(3), d(3) + 60],
        &["--keep-daily", "3"],
        &[d(1), d(2), d(3) + 60],
    );
}

#[test]
fn forget_keep_weekly() {
    let w = |k: u64| noon(2024, 6, 12) + k * 7 * 86_400;
    forget_case(
        "forget-weekly",
        &[w(0), w(1), w(2), w(3), w(3) + 60],
        &["--keep-weekly", "2"],
        &[w(2), w(3) + 60],
    );
}

#[test]
fn forget_keep_monthly() {
    let m = |k: i64| noon(2024, k, 15);
    forget_case(
        "forget-monthly",
        &[m(1), m(2), m(3), m(4), m(4) + 60],
        &["--keep-monthly", "2"],
        &[m(3), m(4) + 60],
    );
}

#[test]
fn forget_keep_yearly_combined_with_last() {
    let y = |k: i64| noon(k, 7, 1);
    // last 1 keeps the newest; yearly 3 keeps the newest of 2023, 2022, 2021.
    forget_case(
        "forget-yearly",
        &[y(2020), y(2021), y(2022), y(2023), y(2023) + 60],
        &["--keep-yearly", "3", "--keep-last", "1"],
        &[y(2021), y(2022), y(2023) + 60],
    );
}

#[test]
fn forget_works_per_source_folder() {
    let t = T::new("forget-groups");
    let a = t.p("a");
    let b = t.p("b");
    write_at(&a.join("f.txt"), b"a", T0);
    write_at(&b.join("f.txt"), b"b", T0);
    let repo = t.p("repo");
    t.init(&repo);
    for _ in 0..3 {
        t.backup(&repo, &a, &[]);
        t.backup(&repo, &b, &[]);
    }
    t.run(&["forget", s(&repo), "--keep-last", "1"]).ok().says("Forgot 4 of 6 snapshots");
    let snaps = Repo::open(&repo).unwrap().snapshots().unwrap();
    let mut sources: Vec<String> = snaps.into_iter().map(|(_, s)| s.source).collect();
    sources.sort();
    assert_eq!(sources, vec![a.display().to_string(), b.display().to_string()]);
    for (src, dir) in [(&a, "oa"), (&b, "ob")] {
        let id = Repo::open(&repo)
            .unwrap()
            .snapshots()
            .unwrap()
            .into_iter()
            .find(|(_, s)| s.source == src.display().to_string())
            .unwrap()
            .0;
        let out = t.p(dir);
        t.run(&["restore", s(&repo), &id[..12], s(&out)]).ok();
        assert_same(&tree(&out), &tree(src), dir);
    }
}

#[test]
fn forget_with_prune_frees_space() {
    let t = T::new("forget-prune");
    let src = t.p("src");
    write_at(&src.join("same.txt"), b"shared by both", T0);
    write_at(&src.join("v.bin"), &rand_bytes(10, 300_000), T0);
    let repo = t.p("repo");
    t.init(&repo);
    t.backup(&repo, &src, &[]);
    let first = chunk_files(&repo);
    write_at(&src.join("v.bin"), &rand_bytes(11, 300_000), T0 + 10);
    t.backup(&repo, &src, &[]);
    let both = chunk_files(&repo);
    assert!(both.len() > first.len());

    t.run(&["forget", s(&repo), "--keep-last", "1", "--prune"])
        .ok()
        .says("Forgot 1 of 2 snapshots")
        .says("Removed ");
    let after = chunk_files(&repo);
    assert_eq!(after.len(), both.len() - (first.len() - 1), "old v.bin chunks gone, shared kept");
    t.run(&["verify", s(&repo), "--full"]).ok().says("0 unused");
    let out = t.p("out");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    assert_same(&tree(&out), &tree(&src), "after prune");
}

// ----------------------------------------------------------------- prune

#[test]
fn prune_dry_run_and_real() {
    let t = T::new("prune");
    let src = t.p("src");
    write_at(&src.join("v.bin"), &rand_bytes(20, 200_000), T0);
    let repo = t.p("repo");
    t.init(&repo);
    t.backup(&repo, &src, &[]);
    write_at(&src.join("v.bin"), &rand_bytes(21, 200_000), T0 + 10);
    t.backup(&repo, &src, &[]);
    t.run(&["forget", s(&repo), "--keep-last", "1"]).ok();
    let before = chunk_files(&repo);
    t.run(&["verify", s(&repo)]).ok().says("1 unused");
    // A leftover from an interrupted backup.
    let stray = repo.join("snapshots").join("leftover.tmp");
    write(&stray, b"half written");

    t.run(&["prune", s(&repo), "--dry-run"])
        .ok()
        .says("Would remove 1 unused chunks");
    assert_eq!(chunk_files(&repo), before, "dry run removes nothing");
    assert!(stray.exists());

    t.run(&["prune", s(&repo)])
        .ok()
        .says("Removed 1 unused chunks")
        .says("1 chunks still used by 1 snapshots")
        .says("Cleaned up 1 temporary files");
    assert_eq!(chunk_files(&repo).len(), before.len() - 1);
    assert!(!stray.exists());
    t.run(&["verify", s(&repo), "--full"]).ok().says("0 unused");
    t.run(&["prune", s(&repo)]).ok().says("Removed 0 unused chunks");
    let out = t.p("out");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    assert_same(&tree(&out), &tree(&src), "after prune");
}

// ------------------------------------------------------------------- log

#[test]
fn log_shows_the_end() {
    let t = T::new("log");
    let repo = t.p("repo");
    t.init(&repo);
    t.run(&["log", s(&repo)]).ok().says("The log is empty.");
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"x", T0);
    t.backup(&repo, &src, &[]);
    t.backup(&repo, &src, &[]);
    t.run(&["forget", s(&repo), "--keep-last", "1"]).ok();

    let all = t.run(&["log", s(&repo)]).ok().out;
    let lines: Vec<&str> = all.lines().collect();
    assert!(lines.len() >= 4, "{all}");
    assert_eq!(lines.iter().filter(|l| l.contains("backup ")).count(), 2, "{all}");
    assert!(all.contains("forget (keep 1 last)"));

    let one = t.run(&["log", s(&repo), "--lines", "1"]).ok().out;
    assert_eq!(one.lines().collect::<Vec<_>>(), vec![*lines.last().unwrap()]);
    let three = t.run(&["log", s(&repo), "--lines", "3"]).ok().out;
    assert_eq!(three.lines().collect::<Vec<_>>(), lines[lines.len() - 3..].to_vec());
    t.run(&["log", s(&repo), "--lines", "many"]).fails("--lines needs a whole number");
}

// ------------------------------------------------------------------ jobs

#[test]
fn job_add_versioned_with_every_option() {
    let t = T::new("job-add");
    let src = t.p("src");
    let src2 = t.p("src2");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&src2).unwrap();
    let repo = t.p("repo");
    let rules = t.p("rules.txt");
    write(&rules, b"# comment\n\n*.log\nnode_modules/\n");
    let cache = src.join("cache");
    t.run(&[
        "job", "add", "Docs", "--kind", "versioned", "--source", s(&src), "--source", s(&src2),
        "--dest", s(&repo), "--schedule", "daily 02:30", "--watch", "--no-catch-up",
        "--skip-on-battery", "--no-shared-skip", "--exclude", "*.tmp", "--exclude-file",
        s(&rules), "--max-size", "4GiB", "--skip", s(&cache), "--skip-type", "iso",
        "--skip-type", ".bak", "--keep-last", "3", "--keep-hourly", "5", "--keep-daily", "7",
        "--keep-weekly", "4", "--keep-monthly", "6", "--keep-yearly", "2", "--test-restore",
        "5", "--vss", "off", "--verify", "--full-verify-days", "14",
    ])
    .ok()
    .says("Added versioned job 'Docs' (Every day at 02:30), runs when files change")
    .says(&format!("Saved in {}", t.config().display()));

    let j = job_named(&t, "Docs");
    assert_eq!(j.kind, Kind::Versioned);
    assert_eq!(j.sources, vec![src.display().to_string(), src2.display().to_string()]);
    assert_eq!(j.destination, repo.display().to_string());
    assert_eq!(j.schedule, Schedule::parse("daily 02:30").unwrap());
    assert!(j.watch && !j.catch_up && j.skip_on_battery && !j.shared_skip && j.enabled);
    assert_eq!(j.exclude, vec!["*.log", "node_modules/", "*.tmp"]);
    assert_eq!(j.max_size, Some(4 << 30));
    assert_eq!(j.skip, vec![cache.display().to_string()]);
    assert_eq!(j.skip_types, vec!["iso", "bak"]);
    let k = j.retention;
    assert_eq!(
        (k.last, k.hourly, k.daily, k.weekly, k.monthly, k.yearly),
        (3, 5, 7, 4, 6, 2)
    );
    assert_eq!(j.test_restore, 5);
    assert!(j.verify);
    assert_eq!(j.full_verify_days, 14);
    assert_eq!(j.vss, Vss::Off);

    // The list shows the options.
    t.run(&["skip", "add-type", "iso"]).ok();
    let r = t.run(&["job", "list"]).ok();
    r.says("Docs  [versioned]  Every day at 02:30 + on change")
        .says("missed runs are skipped, not on battery, ignores the shared skip list")
        .says("skip types: iso bak")
        .says("exclude: *.log  node_modules/  *.tmp")
        .says("shadow copy: off")
        .says("last good run: never");

    // Relative paths are stored absolute.
    let rel_src = t.p("rel");
    fs::create_dir_all(&rel_src).unwrap();
    let mut c = t.cmd();
    c.current_dir(&t.dir.0);
    let cfg = t.config();
    t.raw_with(
        c,
        &["--config", s(&cfg), "job", "add", "Rel", "--kind", "mirror", "--source", "rel",
          "--dest", "relout"],
    )
    .ok();
    let j = job_named(&t, "Rel");
    assert_eq!(j.sources, vec![rel_src.display().to_string()]);
    assert_eq!(j.destination, t.p("relout").display().to_string());
}

#[test]
fn job_add_defaults_mirror_and_sync() {
    let t = T::new("job-defaults");
    let src = t.p("src");
    fs::create_dir_all(&src).unwrap();
    t.run(&["job", "add", "M", "--kind", "mirror", "--source", s(&src), "--dest", s(&t.p("m"))])
        .ok()
        .says("Added mirror job 'M' (Manual)");
    let j = job_named(&t, "M");
    assert_eq!(j.kind, Kind::Mirror);
    assert_eq!(j.schedule, Schedule::Manual);
    assert!(j.keep_deleted && j.catch_up && j.shared_skip && j.enabled);
    assert!(!j.watch && !j.skip_on_battery);
    assert!(j.retention.is_empty() && j.test_restore == 0 && j.vss == Vss::Auto);
    assert!(!j.verify && j.full_verify_days == 0);

    t.run(&[
        "job", "add", "S", "--kind", "sync", "--source", s(&src), "--dest", s(&t.p("s")),
        "--no-keep-deleted",
    ])
    .ok()
    .says("Added sync job 'S'");
    let j = job_named(&t, "S");
    assert_eq!(j.kind, Kind::Sync);
    assert!(!j.keep_deleted);
}

#[test]
fn job_add_every_schedule_form() {
    let t = T::new("job-schedules");
    let src = t.p("src");
    fs::create_dir_all(&src).unwrap();
    let forms = [
        "manual",
        "every 30m",
        "every 2h",
        "every 1h mon-fri 08:00-18:00",
        "daily 02:30",
        "daily 02:30,14:00",
        "weekly mon,thu 21:00",
        "weekly mon-fri 09:00,21:00",
        "monthly 1,15,last 03:00",
    ];
    for (i, form) in forms.iter().enumerate() {
        let name = format!("J{i}");
        let dest = t.p(&format!("d{i}"));
        let want = Schedule::parse(form).unwrap();
        t.run(&[
            "job", "add", &name, "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
            "--schedule", form,
        ])
        .ok()
        .says(&format!("({})", want.describe()));
        assert_eq!(job_named(&t, &name).schedule, want, "{form}");
    }
    // Spot-check a few parses, so a parser that returned Manual for
    // everything would not pass.
    assert_eq!(job_named(&t, "J1").schedule.describe(), "Every 30 min");
    assert_eq!(job_named(&t, "J2").schedule.describe(), "Every 2 hours");
    assert!(job_named(&t, "J8").schedule.describe().starts_with("Monthly on the 1st, 15th"));
    let list = t.run(&["job", "list"]).ok().out;
    assert_eq!(list.matches("[mirror]").count(), forms.len());
    assert!(list.contains("J1  [mirror]  Every 30 min"));
    // A repeating job that never ran is due now; manual jobs have no next run.
    let j1 = list.split("J1  [mirror]").nth(1).unwrap();
    assert!(j1.lines().take(3).any(|l| l.contains("next run: due now")), "{list}");
    let j0 = list.split("J0  [mirror]").nth(1).unwrap();
    assert!(!j0.lines().take(3).any(|l| l.contains("next run")), "{list}");
}

#[test]
fn job_add_rejects_bad_values() {
    let t = T::new("job-bad");
    let src = t.p("src");
    let src2 = t.p("src2");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&src2).unwrap();
    let dest = t.p("dest");
    let (inner_repo, inner_copy, inner_src, nofile) = (
        src.join("repo"),
        src.join("copy"),
        src.join("inner"),
        t.p("nofile.txt"),
    );
    let (sv, dv) = (s(&src), s(&dest));
    let base = |name, kind| vec!["job", "add", name, "--kind", kind, "--source", sv, "--dest", dv];
    t.run(&[base("Good", "versioned"), vec!["--vss", "off"]].concat()).ok();

    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec!["job", "add", "A", "--source", sv, "--dest", dv], "--kind is required"),
        (base("A", "backup"), "unknown kind 'backup'"),
        (vec!["job", "add", "A", "--kind", "mirror", "--dest", dv], "at least one source"),
        (vec!["job", "add", "A", "--kind", "mirror", "--source", sv], "--dest is required"),
        (
            vec!["job", "add", "A", "--kind", "mirror", "--source", sv, "--source", s(&src2),
                 "--dest", dv],
            "exactly one source",
        ),
        ([base("A", "mirror"), vec!["--schedule", "sometimes"]].concat(), "can't read schedule"),
        ([base("A", "mirror"), vec!["--schedule", "every 0m"]].concat(), "can't read schedule"),
        ([base("A", "mirror"), vec!["--schedule", "daily 25:00"]].concat(), "can't read schedule"),
        (
            [base("A", "mirror"), vec!["--schedule", "weekly someday 21:00"]].concat(),
            "can't read schedule",
        ),
        ([base("A", "versioned"), vec!["--keep-last", "many"]].concat(), "--keep-last needs a whole number"),
        ([base("A", "versioned"), vec!["--keep-daily", "-1"]].concat(), "--keep-daily needs a whole number"),
        ([base("A", "versioned"), vec!["--test-restore", "x"]].concat(), "--test-restore needs a whole number"),
        ([base("A", "versioned"), vec!["--full-verify-days", "soon"]].concat(), "--full-verify-days needs a whole number"),
        ([base("A", "versioned"), vec!["--vss", "maybe"]].concat(), "unknown --vss mode"),
        ([base("A", "mirror"), vec!["--max-size", "huge"]].concat(), "can't read size"),
        ([base("A", "mirror"), vec!["--skip-type", "*/x"]].concat(), "is not a file type"),
        ([base("A", "mirror"), vec!["--exclude", "/"]].concat(), "matches nothing"),
        (
            [base("A", "mirror"), vec!["--exclude-file", s(&nofile)]].concat(),
            "nofile.txt",
        ),
        ([base("A", "mirror"), vec!["--bogus"]].concat(), "unknown option '--bogus'"),
        ([base("A", "mirror"), vec!["extra"]].concat(), "usage: btu job add"),
        (base("a/b", "mirror"), "job names can't contain"),
        (base("good", "mirror"), "there is already a job called 'good'"),
        (
            vec!["job", "add", "A", "--kind", "versioned", "--source", sv, "--dest",
                 s(&inner_repo)],
            "inside the source",
        ),
        (
            vec!["job", "add", "A", "--kind", "mirror", "--source", sv, "--dest",
                 s(&inner_copy)],
            "",
        ),
        (
            vec!["job", "add", "A", "--kind", "versioned", "--source", sv, "--source",
                 s(&inner_src), "--dest", dv],
            "is inside the source",
        ),
    ];
    for (args, needle) in cases {
        let r = t.run(&args);
        assert!(r.code != Some(0), "{args:?} should fail\n{}", r.out);
        assert!(
            r.err.contains(needle),
            "{args:?}: expected {needle:?} in {:?}",
            r.err
        );
    }
    let cfg = t.store().load().unwrap();
    assert_eq!(cfg.jobs.len(), 1, "only the good job was saved");
    assert_eq!(cfg.jobs[0].name, "Good");
}

#[test]
fn job_list_enable_disable_remove() {
    let t = T::new("job-manage");
    t.run(&["job", "list"]).ok().says("No jobs yet.");
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"data", T0);
    let repo = t.p("repo");
    t.run(&[
        "job", "add", "Keep", "--kind", "versioned", "--source", s(&src), "--dest", s(&repo),
        "--vss", "off", "--schedule", "every 30m",
    ])
    .ok();
    t.run(&["job", "add", "Other", "--kind", "mirror", "--source", s(&src), "--dest", s(&t.p("m"))])
        .ok();

    t.run(&["job", "disable", "keep"]).ok();
    assert!(!job_named(&t, "Keep").enabled);
    let list = t.run(&["job", "list"]).ok().out;
    assert!(list.contains("Keep (disabled)  [versioned]  Every 30 min"), "{list}");
    let keep = list.split("Keep (disabled)").nth(1).unwrap();
    assert!(!keep.lines().take(3).any(|l| l.contains("next run")), "disabled: no next run");
    // Disabled jobs don't run with --all or --due.
    t.run(&["run", "--all"]).ok();
    t.run(&["run", "--due"]).ok();
    assert!(!repo.exists(), "disabled job did not run");

    t.run(&["job", "enable", "KEEP"]).ok();
    assert!(job_named(&t, "Keep").enabled);
    t.run(&["run", "Keep"]).ok();
    let list = t.run(&["job", "list"]).ok().out;
    assert!(list.contains("Keep  [versioned]"), "{list}");
    let keep: String = list
        .split("Keep  [versioned]")
        .nth(1)
        .unwrap()
        .lines()
        .take_while(|l| !l.starts_with("Other"))
        .collect();
    assert!(keep.contains("last good run: ") && !keep.contains("last good run: never"), "{list}");
    // Other is enabled, so the earlier `run --all` ran it.
    assert_eq!(fs::read(t.p("m\\f.txt")).unwrap(), b"data");

    t.run(&["job", "remove", "keep"])
        .ok()
        .says("Removed job 'Keep' (its backups are untouched)");
    let cfg = t.store().load().unwrap();
    assert_eq!(cfg.jobs.iter().map(|j| j.name.as_str()).collect::<Vec<_>>(), vec!["Other"]);
    assert_eq!(snapshot_files(&repo).len(), 1, "backups untouched");

    for sub in ["remove", "enable", "disable"] {
        t.run(&["job", sub, "Nope"]).fails("no job called 'Nope'");
        t.run(&["job", sub]).fails(&format!("usage: btu job {sub} <name>"));
    }
}

#[test]
fn run_versioned_job_applies_its_rules() {
    let t = T::new("run-versioned");
    let src = t.p("src");
    write_at(&src.join("keep.txt"), b"keep", T0);
    write_at(&src.join("deep\\keep2.txt"), b"keep2", T0);
    write_at(&src.join("cache\\junk.txt"), b"skipped path", T0);
    write_at(&src.join("disk.iso"), b"skipped type", T0);
    write_at(&src.join("x.tmp"), b"excluded", T0);
    write_at(&src.join("big.bin"), &[1u8; 5000], T0);
    let repo = t.p("repo");
    t.run(&[
        "job", "add", "V", "--kind", "versioned", "--source", s(&src), "--dest", s(&repo),
        "--vss", "off", "--skip", s(&src.join("cache")), "--skip-type", "iso", "--exclude",
        "*.tmp", "--max-size", "4K", "--keep-last", "2", "--test-restore", "10",
    ])
    .ok();

    let r = t.run(&["run", "V"]).ok();
    assert!(r.out.starts_with("OK"), "{}", r.out);
    r.says("snapshot ").says("2 files");
    let out = t.p("out1");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    let mut want = BTreeMap::new();
    want.insert("keep.txt".to_string(), Some(b"keep".to_vec()));
    want.insert("deep".to_string(), None);
    want.insert("deep/keep2.txt".to_string(), Some(b"keep2".to_vec()));
    assert_same(&tree(&out), &want, "job rules");

    // Retention: three runs, two snapshots kept.
    write_at(&src.join("keep.txt"), b"second", T0 + 10);
    t.run(&["run", "V"]).ok();
    write_at(&src.join("keep.txt"), b"third", T0 + 20);
    t.run(&["run", "v"]).ok().says("forgot 1 old snapshots");
    assert_eq!(snapshot_files(&repo).len(), 2);
    let out = t.p("out3");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"third");
    t.run(&["verify", s(&repo), "--full"]).ok().says("0 unused");

    t.run(&["run", "Nope"]).fails("no job called 'Nope'");
    t.run(&["run"]).fails("usage: btu run");
}

#[test]
fn run_failing_job_reports_failure() {
    let t = T::new("run-fail");
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"x", T0);
    // The destination is a non-empty folder that isn't a repository.
    let dest = t.p("notrepo");
    write(&dest.join("other.txt"), b"x");
    t.run(&[
        "job", "add", "Bad", "--kind", "versioned", "--source", s(&src), "--dest", s(&dest),
        "--vss", "off",
    ])
    .ok();
    let r = t.run(&["run", "Bad"]).fails("1 of 1 jobs failed");
    assert!(r.out.starts_with("FAILED 'Bad'"), "{}", r.out);
    t.run(&["job", "list"]).ok().says("LAST RUN FAILED").says("last good run: never");
}

#[test]
fn run_mirror_and_sync_jobs() {
    let t = T::new("run-mirror-sync");
    let src = t.p("src");
    write_at(&src.join("a.txt"), b"a", T0);
    write_at(&src.join("sub\\b.txt"), b"b", T0);
    let m = t.p("m");
    t.run(&["job", "add", "Mir", "--kind", "mirror", "--source", s(&src), "--dest", s(&m)]).ok();
    let nk = t.p("nk");
    t.run(&[
        "job", "add", "NoKeep", "--kind", "mirror", "--source", s(&src), "--dest", s(&nk),
        "--no-keep-deleted",
    ])
    .ok();
    t.run(&["run", "Mir"]).ok();
    t.run(&["run", "NoKeep"]).ok();
    assert_same(&tree(&m), &tree(&src), "mirror job");
    assert_same(&tree(&nk), &tree(&src), "mirror job (no keep)");

    fs::remove_file(src.join("sub\\b.txt")).unwrap();
    t.run(&["run", "Mir"]).ok();
    t.run(&["run", "NoKeep"]).ok();
    assert_same(&tree(&m), &tree(&src), "mirror job after delete");
    assert_same(&tree(&nk), &tree(&src), "no-keep mirror job after delete");
    let kept: Vec<Vec<u8>> = everything(&m.join(".btu-deleted")).into_values().flatten().collect();
    assert_eq!(kept, vec![b"b".to_vec()], "deleted file kept in .btu-deleted");
    assert!(!nk.join(".btu-deleted").exists());

    // Sync carries changes both ways.
    let a = t.p("left");
    let b = t.p("right");
    write_at(&a.join("from_left.txt"), b"L", T0);
    write_at(&b.join("from_right.txt"), b"R", T0);
    t.run(&["job", "add", "Sy", "--kind", "sync", "--source", s(&a), "--dest", s(&b)]).ok();
    t.run(&["run", "Sy"]).ok();
    assert_same(&tree(&a), &tree(&b), "sync");
    assert_eq!(tree(&a).len(), 2);
    write_at(&b.join("later.txt"), b"later", T0 + 5);
    t.run(&["run", "Sy"]).ok();
    assert_eq!(fs::read(a.join("later.txt")).unwrap(), b"later");
    assert!(t.p("cfg\\sync\\Sy.json").is_file(), "sync state next to the job file");
}

#[test]
fn run_due_and_all() {
    let t = T::new("run-due");
    let src = t.p("src");
    write_at(&src.join("f.txt"), b"payload", T0);
    let (dm, de, dd) = (t.p("manual"), t.p("every"), t.p("disabled"));
    t.run(&["job", "add", "Man", "--kind", "mirror", "--source", s(&src), "--dest", s(&dm)]).ok();
    t.run(&[
        "job", "add", "Ev", "--kind", "mirror", "--source", s(&src), "--dest", s(&de),
        "--schedule", "every 30m",
    ])
    .ok();
    t.run(&[
        "job", "add", "Dis", "--kind", "mirror", "--source", s(&src), "--dest", s(&dd),
        "--schedule", "every 30m",
    ])
    .ok();
    t.run(&["job", "disable", "Dis"]).ok();

    let r = t.run(&["run", "--due"]).ok();
    r.says("'Ev'");
    assert!(!r.out.contains("'Man'") && !r.out.contains("'Dis'"), "{}", r.out);
    assert_eq!(fs::read(de.join("f.txt")).unwrap(), b"payload");
    assert!(!dm.exists() && !dd.exists());
    // It just ran, so it isn't due again.
    t.run(&["run", "--due"]).ok().says("Nothing to run.");

    let r = t.run(&["run", "--all"]).ok();
    r.says("'Man'").says("'Ev'");
    assert!(!r.out.contains("'Dis'"));
    assert_eq!(fs::read(dm.join("f.txt")).unwrap(), b"payload");
    assert!(!dd.exists());
}

// ---------------------------------------------------------------- mirror

#[test]
fn mirror_copies_and_keeps_replaced_files() {
    let t = T::new("mirror-keep");
    let src = t.p("src");
    let dst = t.p("dst");
    write_at(&src.join("a.txt"), b"version 1", T0);
    write_at(&src.join("sub\\b.txt"), b"b", T0);
    write_at(&src.join("sub\\c.txt"), b"c, deleted later", T0);
    fs::create_dir_all(src.join("emptydir")).unwrap();
    t.run(&["mirror", s(&src), s(&dst)]).ok().says("3 copied, 0 updated, 0 deleted");
    assert_same(&tree(&dst), &tree(&src), "first mirror");

    write_at(&src.join("a.txt"), b"version 2, longer", T0 + 100);
    fs::remove_file(src.join("sub\\c.txt")).unwrap();
    write_at(&src.join("d.txt"), b"new", T0);
    t.run(&["mirror", s(&src), s(&dst)])
        .ok()
        .says("1 copied, 1 updated, 1 deleted, 1 unchanged")
        .says("Replaced and deleted files were moved to");
    assert_same(&tree(&dst), &tree(&src), "second mirror");

    // The old a.txt and the deleted c.txt are in .btu-deleted\<time>\.
    let trash = dst.join(".btu-deleted");
    let stamps: Vec<PathBuf> = fs::read_dir(&trash).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(stamps.len(), 1);
    let mut want = BTreeMap::new();
    want.insert("a.txt".to_string(), Some(b"version 1".to_vec()));
    want.insert("sub".to_string(), None);
    want.insert("sub/c.txt".to_string(), Some(b"c, deleted later".to_vec()));
    assert_same(&everything(&stamps[0]), &want, ".btu-deleted");

    t.run(&["mirror", s(&src), s(&dst)])
        .ok()
        .says("0 copied, 0 updated, 0 deleted, 3 unchanged");
    t.run(&["mirror", s(&src), s(&src.join("inside"))]).fails("");
    t.run(&["mirror", s(&src)]).fails("usage: btu mirror");
}

#[test]
fn mirror_no_keep_deleted() {
    let t = T::new("mirror-nokeep");
    let src = t.p("src");
    let dst = t.p("dst");
    write_at(&src.join("a.txt"), b"v1", T0);
    write_at(&src.join("b.txt"), b"b", T0);
    t.run(&["mirror", s(&src), s(&dst), "--no-keep-deleted"]).ok();
    write_at(&src.join("a.txt"), b"v2 longer", T0 + 100);
    fs::remove_file(src.join("b.txt")).unwrap();
    let r = t.run(&["mirror", s(&src), s(&dst), "--no-keep-deleted"]).ok();
    r.says("0 copied, 1 updated, 1 deleted");
    assert!(!r.out.contains("moved to"));
    assert_same(&tree(&dst), &tree(&src), "mirror");
    assert!(!dst.join(".btu-deleted").exists());
}

#[test]
fn mirror_dry_run_changes_nothing() {
    let t = T::new("mirror-dry");
    let src = t.p("src");
    let dst = t.p("dst");
    write_at(&src.join("a.txt"), b"a", T0);
    write_at(&src.join("b.txt"), b"b", T0);

    // Into a folder that doesn't exist: it isn't created.
    t.run(&["mirror", s(&src), s(&dst), "--dry-run"])
        .ok()
        .says("Dry run: 2 copied");
    assert!(!dst.exists());

    t.run(&["mirror", s(&src), s(&dst)]).ok();
    write_at(&src.join("a.txt"), b"changed a", T0 + 100);
    fs::remove_file(src.join("b.txt")).unwrap();
    write_at(&src.join("c.txt"), b"c", T0);
    let before = everything(&dst);
    let r = t.run(&["mirror", s(&src), s(&dst), "--dry-run"]).ok();
    r.says("Dry run: 1 copied, 1 updated, 1 deleted");
    assert!(!r.out.contains("moved to"));
    assert_same(&everything(&dst), &before, "dry run");
    t.run(&["mirror", s(&src), s(&dst), "--dry-run", "--no-keep-deleted"]).ok();
    assert_same(&everything(&dst), &before, "dry run, no keep");
}

#[test]
fn mirror_exclude() {
    let t = T::new("mirror-exclude");
    let src = t.p("src");
    let dst = t.p("dst");
    write_at(&src.join("a.txt"), b"a", T0);
    write_at(&src.join("x.tmp"), b"x", T0);
    write_at(&src.join("node_modules\\m.js"), b"m", T0);
    write_at(&src.join("big.bin"), &[0u8; 3000], T0);
    // Excluded things already in the destination are left alone.
    write_at(&dst.join("theirs.tmp"), b"theirs", T0);
    t.run(&[
        "mirror", s(&src), s(&dst), "--exclude", "*.tmp", "--exclude", "node_modules/",
        "--max-size", "2K",
    ])
    .ok();
    let mut want = BTreeMap::new();
    want.insert("a.txt".to_string(), Some(b"a".to_vec()));
    want.insert("theirs.tmp".to_string(), Some(b"theirs".to_vec()));
    assert_same(&tree(&dst), &want, "excluded mirror");
}

// ------------------------------------------------------------------ skip

#[test]
fn skip_list_commands() {
    let t = T::new("skip");
    let src = t.p("src");
    fs::create_dir_all(&src).unwrap();
    t.run(&["skip"]).ok().says("The shared skip list is empty.");

    t.run(&["skip", "add-type", ".ISO", "*.tmp"]).ok().says("Saved the shared skip list");
    t.run(&["skip", "add-type", "iso"]).ok();
    t.run(&["skip", "add-rule", "node_modules/", "*.bak"]).ok();
    let private = src.join("private");
    t.run(&["skip", "add-path", &format!("{}\\", private.display())]).ok();
    t.run(&["skip", "max-size", "1K"]).ok();
    let sk = t.store().load().unwrap().skip;
    assert_eq!(sk.types, vec!["iso", "tmp"]);
    assert_eq!(sk.exclude, vec!["node_modules/", "*.bak"]);
    assert_eq!(sk.paths, vec![private.display().to_string()], "trailing slash dropped");
    assert_eq!(sk.max_size, Some(1024));

    t.run(&[
        "job", "add", "Raw", "--kind", "mirror", "--source", s(&src), "--dest", s(&t.p("d")),
        "--no-shared-skip",
    ])
    .ok();
    t.run(&["skip"])
        .ok()
        .says("file types: iso tmp")
        .says("rules:      node_modules/  *.bak")
        .says(&format!("path:       {}", private.display()))
        .says("max size:   1.0 KiB")
        .says("not used by: Raw");

    // Bad input fails and saves nothing.
    let before = t.store().load().unwrap().skip;
    t.run(&["skip", "add-type"]).fails("needs at least one value");
    t.run(&["skip", "add-type", "*/x"]).fails("is not a file type");
    t.run(&["skip", "add-rule", "/"]).fails("matches nothing");
    t.run(&["skip", "remove-type", "exe"]).fails("'exe' is not in the shared skip list");
    t.run(&["skip", "remove-rule", "nope/"]).fails("is not in the shared skip list");
    t.run(&["skip", "remove-path", s(&src)]).fails("is not in the shared skip list");
    t.run(&["skip", "max-size", "lots"]).fails("can't read size 'lots'");
    t.run(&["skip", "max-size"]).fails("usage: btu skip");
    t.run(&["skip", "max-size", "1K", "2K"]).fails("usage: btu skip");
    t.run(&["skip", "frob"]).fails("usage: btu skip");
    assert_eq!(t.store().load().unwrap().skip, before);

    t.run(&["skip", "remove-type", "ISO"]).ok();
    t.run(&["skip", "remove-rule", "*.BAK"]).ok();
    t.run(&["skip", "remove-path", s(&private)]).ok();
    t.run(&["skip", "max-size", "none"]).ok();
    let sk = t.store().load().unwrap().skip;
    assert_eq!(sk.types, vec!["tmp"]);
    assert_eq!(sk.exclude, vec!["node_modules/"]);
    assert!(sk.paths.is_empty() && sk.max_size.is_none());
    t.run(&["skip", "remove-type", "tmp"]).ok();
    t.run(&["skip", "remove-rule", "node_modules/"]).ok();
    t.run(&["skip"]).ok().says("The shared skip list is empty.");
    // The job is untouched by all this.
    assert_eq!(t.store().load().unwrap().jobs.len(), 1);
}

#[test]
fn shared_skip_list_affects_job_runs() {
    let t = T::new("skip-runs");
    let src = t.p("src");
    write_at(&src.join("keep.txt"), b"keep", T0);
    write_at(&src.join("disk.iso"), b"iso", T0);
    write_at(&src.join("scratch.tmp"), b"tmp", T0);
    write_at(&src.join("node_modules\\x.js"), b"js", T0);
    write_at(&src.join("private\\secret.txt"), b"secret", T0);
    write_at(&src.join("big.bin"), &[9u8; 2000], T0);
    let everything_in_src = tree(&src);

    t.run(&["skip", "add-type", "iso", "tmp"]).ok();
    t.run(&["skip", "add-rule", "node_modules/"]).ok();
    t.run(&["skip", "add-path", s(&src.join("private"))]).ok();
    t.run(&["skip", "max-size", "1K"]).ok();

    let (d1, d2, repo) = (t.p("uses"), t.p("ignores"), t.p("repo"));
    t.run(&["job", "add", "Uses", "--kind", "mirror", "--source", s(&src), "--dest", s(&d1)]).ok();
    t.run(&[
        "job", "add", "Ignores", "--kind", "mirror", "--source", s(&src), "--dest", s(&d2),
        "--no-shared-skip",
    ])
    .ok();
    t.run(&[
        "job", "add", "Ver", "--kind", "versioned", "--source", s(&src), "--dest", s(&repo),
        "--vss", "off",
    ])
    .ok();
    t.run(&["job", "list"]).ok().says("ignores the shared skip list");
    t.run(&["run", "--all"]).ok();

    let mut only_keep = BTreeMap::new();
    only_keep.insert("keep.txt".to_string(), Some(b"keep".to_vec()));
    assert_same(&tree(&d1), &only_keep, "job using the shared list");
    assert_same(&tree(&d2), &everything_in_src, "job ignoring the shared list");
    let out = t.p("out");
    t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
    assert_same(&tree(&out), &only_keep, "versioned job using the shared list");

    // Taking a type off the list lets it through on the next run.
    t.run(&["skip", "remove-type", "iso"]).ok();
    t.run(&["run", "Uses"]).ok();
    only_keep.insert("disk.iso".to_string(), Some(b"iso".to_vec()));
    assert_same(&tree(&d1), &only_keep, "after remove-type");
}

// ----------------------------------------------------------------- agent

#[test]
fn agent_runs_a_due_job() {
    let t = T::new("agent");
    let src = t.p("src");
    write_at(&src.join("hello.txt"), b"from the agent", T0);
    let dest = t.p("dest");
    t.run(&[
        "job", "add", "Tick", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
        "--schedule", "every 30m",
    ])
    .ok();
    let log = t.p("agent.log");
    let cfg = t.config();
    let mut c = t.cmd();
    c.args(["--config", s(&cfg), "agent"])
        .stdout(fs::File::create(&log).unwrap())
        .stderr(Stdio::null());
    let mut child = KillOnDrop(c.spawn().unwrap());

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let text = fs::read_to_string(&log).unwrap_or_default();
        if text.contains("'Tick' finished") || text.contains("'Tick' FAILED") {
            break;
        }
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("agent exited early ({st}):\n{text}");
        }
        assert!(Instant::now() < deadline, "agent did not run the job in time:\n{text}");
        std::thread::sleep(Duration::from_millis(200));
    }
    drop(child);

    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("agent started, config"), "{text}");
    assert!(text.contains("running 'Tick' (scheduled)"), "{text}");
    assert!(text.contains("'Tick' finished"), "{text}");
    assert_eq!(fs::read(dest.join("hello.txt")).unwrap(), b"from the agent");
    let state = t.store().load_state();
    assert!(state.last_ok.get("Tick").is_some_and(|r| r.ok));
}

#[test]
fn agent_rejects_arguments() {
    let t = T::new("agent-args");
    t.run(&["agent", "--now"]).fails("unknown option '--now'");
}

// ----------------------------------------------------------------- clean

#[test]
fn clean_list_shows_rules() {
    let t = T::new("clean-list");
    let r = t.run(&["clean", "--list"]).ok();
    for id in ["user-temp", "windows-temp", "crash-dumps", "thumbnails", "browser-cache",
               "update-cache", "delivery-optimization", "shader-cache", "app-cache",
               "windows-logs", "recycle-bin"] {
        assert!(r.out.lines().any(|l| l.starts_with(id)), "{id} missing:\n{}", r.out);
    }
}

#[test]
fn clean_preview_deletes_nothing() {
    let t = T::new("clean-preview");
    // An old file in our own folder under %TEMP%: the user-temp rule finds
    // it, but a preview must leave it.
    let old = t.p("old-junk.tmp");
    write_at(&old, b"still here", 1_000_000_000);
    let r = t.run(&["clean", "--only", "user-temp", "--min-age", "1", "--top", "3"]).ok();
    r.says("Rule").says("user-temp").says("total").says("Nothing was deleted.");
    assert!(!r.out.contains("crash-dumps"), "--only limits the rules");
    assert_eq!(fs::read(&old).unwrap(), b"still here");

    t.run(&["clean", "--only", "thumbnails,crash-dumps"])
        .ok()
        .says("thumbnails")
        .says("crash-dumps")
        .says("Nothing was deleted.");
    t.run(&["clean", "--only", "nope"]).fails("no cleanup rule 'nope'");
    t.run(&["clean", "--only", "user-temp", "--min-size", "1M", "--skip", "*.iso", "--drives", "c,D:"])
        .ok()
        .says("Nothing was deleted.");
    t.run(&["clean", "--drives", "CD"]).fails("--drives takes drive letters");
    t.run(&["clean", "--min-size", "lots"]).fails("--min-size");
    t.run(&["clean", "--min-age", "soon"]).fails("--min-age needs a whole number");
    t.run(&["clean", "extra"]).fails("usage: btu clean");
    assert_eq!(fs::read(&old).unwrap(), b"still here");
}

// ------------------------------------------------------------------- ctl

#[test]
fn ctl_without_a_window_fails_clearly() {
    let t = T::new("ctl");
    t.run(&["ctl", "state"]).fails("no window with --api is running");
    t.run(&["ctl"]).fails("usage: btu ctl");
}

// ------------------------------------- catch-up, battery, watch, VSS, log

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

/// Pretend `job` last started at `started` (unix seconds).
fn set_last_run(t: &T, job: &str, started: u64) {
    let path = t.store().state_path();
    let mut st: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let rec = serde_json::json!({
        "started": started, "finished": started + 1, "ok": true, "summary": "earlier run",
    });
    st["last"][job] = rec.clone();
    st["last_ok"][job] = rec;
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, st.to_string()).unwrap();
}

#[test]
fn missed_daily_run_is_caught_up_unless_turned_off() {
    let t = T::new("catchup");
    let src = t.p("src");
    write_at(&src.join("a.txt"), b"catch me", T0);
    // A daily slot two hours ago, last run the day before: the PC was off.
    let now = now_secs();
    let at = btu_core::time::Local::of(now - 2 * 3600).unwrap();
    let sched = format!("daily {:02}:{:02}", at.hour, at.minute);
    for (name, extra) in [("Late", vec![]), ("Strict", vec!["--no-catch-up"])] {
        let dest = t.p(&format!("dest-{name}"));
        let mut a = vec![
            "job", "add", name, "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
            "--schedule", &sched,
        ];
        a.extend(extra);
        t.run(&a).ok();
        set_last_run(&t, name, now - 30 * 3600);
    }
    let r = t.run(&["run", "--due"]).ok();
    assert!(r.out.contains("'Late'"), "the missed run was not caught up:\n{}", r.out);
    assert!(!r.out.contains("'Strict'"), "--no-catch-up ran a missed slot:\n{}", r.out);
    assert_eq!(fs::read(t.p("dest-Late\\a.txt")).unwrap(), b"catch me");
    assert!(!t.p("dest-Strict").join("a.txt").exists());
    // Once caught up it is not due again until the next slot.
    t.run(&["run", "--due"]).ok().says("Nothing to run.");
}

#[test]
fn skip_on_battery_waits_for_mains_power() {
    let t = T::new("battery");
    let src = t.p("src");
    write_at(&src.join("a.txt"), b"power", T0);
    for (name, extra) in [("Plugged", vec!["--skip-on-battery"]), ("Always", vec![])] {
        let dest = t.p(&format!("dest-{name}"));
        let mut a = vec![
            "job", "add", name, "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
            "--schedule", "every 30m",
        ];
        a.extend(extra);
        t.run(&a).ok();
    }
    let cfg = t.config();
    let due = |battery: &str| {
        let mut c = t.cmd();
        c.env("BTU_TEST_ON_BATTERY", battery);
        t.raw_with(c, &["--config", s(&cfg), "run", "--due"]).ok()
    };
    let r = due("1");
    assert!(r.out.contains("'Always'"), "{}", r.out);
    assert!(!r.out.contains("'Plugged'"), "ran on battery:\n{}", r.out);
    assert!(!t.p("dest-Plugged").join("a.txt").exists());
    // Plugged in again: the held-back job runs; the other isn't due yet.
    let r = due("0");
    assert!(r.out.contains("'Plugged'"), "{}", r.out);
    assert!(!r.out.contains("'Always'"), "{}", r.out);
    assert_eq!(fs::read(t.p("dest-Plugged\\a.txt")).unwrap(), b"power");
    // A manual run ignores the battery rule.
    let mut c = t.cmd();
    c.env("BTU_TEST_ON_BATTERY", "1");
    t.raw_with(c, &["--config", s(&cfg), "run", "Plugged"]).ok();
}

/// Start the agent with short waits; returns it and its log file.
fn fast_agent(t: &T, battery: &str) -> (KillOnDrop, PathBuf) {
    let log = t.p("agent.log");
    let cfg = t.config();
    let mut c = t.cmd();
    c.env("BTU_TEST_FAST_AGENT", "1")
        .env("BTU_TEST_ON_BATTERY", battery)
        .args(["--config", s(&cfg), "agent"])
        .stdout(fs::File::create(&log).unwrap())
        .stderr(Stdio::null());
    (KillOnDrop(c.spawn().unwrap()), log)
}

#[track_caller]
fn wait_for_log(child: &mut KillOnDrop, log: &Path, needle: &str, secs: u64) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let text = fs::read_to_string(log).unwrap_or_default();
        if text.contains(needle) {
            return text;
        }
        if let Some(st) = child.0.try_wait().unwrap() {
            panic!("agent exited early ({st}):\n{text}");
        }
        assert!(Instant::now() < deadline, "no {needle:?} in the agent log:\n{text}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn watched_job_runs_after_files_change() {
    let t = T::new("watch");
    let src = t.p("src");
    let dest = t.p("dest");
    write_at(&src.join("a.txt"), b"first", T0);
    t.run(&[
        "job", "add", "W", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest), "--watch",
    ])
    .ok();
    let (mut child, log) = fast_agent(&t, "0");
    wait_for_log(&mut child, &log, "agent started", 20);
    // Give the watch time to be set up, then change a file.
    std::thread::sleep(Duration::from_secs(2));
    write(&src.join("new.txt"), b"changed while watched");
    let text = wait_for_log(&mut child, &log, "'W' finished", 30);
    assert!(text.contains("running 'W' (files changed)"), "{text}");
    drop(child);
    assert_eq!(fs::read(dest.join("new.txt")).unwrap(), b"changed while watched");
    assert_eq!(fs::read(dest.join("a.txt")).unwrap(), b"first");
}

#[test]
fn watched_job_on_battery_waits() {
    let t = T::new("watch-batt");
    let src = t.p("src");
    let dest = t.p("dest");
    write_at(&src.join("a.txt"), b"first", T0);
    t.run(&[
        "job", "add", "W", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest), "--watch",
        "--skip-on-battery",
    ])
    .ok();
    let (mut child, log) = fast_agent(&t, "1");
    wait_for_log(&mut child, &log, "agent started", 20);
    std::thread::sleep(Duration::from_secs(2));
    write(&src.join("new.txt"), b"changed on battery");
    wait_for_log(&mut child, &log, "'W' waits for mains power", 30);
    // A little longer: still nothing may run.
    std::thread::sleep(Duration::from_secs(2));
    drop(child);
    let text = fs::read_to_string(&log).unwrap();
    assert!(!text.contains("running 'W'"), "ran on battery:\n{text}");
    assert!(!dest.join("new.txt").exists());
}

fn is_admin() -> bool {
    Command::new("net")
        .arg("session")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn locked_files_are_reported_and_shadow_copies_read_them() {
    use std::os::windows::fs::OpenOptionsExt;
    let t = T::new("vss");
    let src = t.p("src");
    let repo = t.p("repo");
    write_at(&src.join("free.txt"), b"readable", T0);
    write_at(&src.join("locked.db"), b"held open by another program", T0);
    t.init(&repo);
    // Open with no sharing at all, as a database or mail program would.
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(src.join("locked.db"))
        .unwrap();

    // Live files: the locked one is reported, never silently dropped.
    let r = t.run(&["backup", s(&repo), s(&src), "--vss", "off"]);
    let all = format!("{}\n{}", r.out, r.err);
    assert!(all.contains("locked.db"), "the locked file was not reported:\n{all}");
    let ls = t.run(&["ls", s(&repo), "latest"]).ok();
    assert!(ls.out.contains("free.txt"), "{}", ls.out);

    if is_admin() {
        // A shadow copy reads the locked file too.
        t.run(&["backup", s(&repo), s(&src), "--vss", "require"]).ok();
        let out = t.p("out");
        t.run(&["restore", s(&repo), "latest", s(&out)]).ok();
        assert_eq!(fs::read(out.join("locked.db")).unwrap(), b"held open by another program");
    } else {
        // Without admin rights: require refuses, auto falls back to live files.
        t.run(&["backup", s(&repo), s(&src), "--vss", "require"]).fails("no shadow copy");
        let r = t.run(&["backup", s(&repo), s(&src), "--vss", "auto"]);
        r.says("No shadow copy");
    }
    drop(lock);
}

#[test]
fn clean_delete_removes_old_junk_only_from_its_folders() {
    let t = T::new("clean-delete");
    let fake = t.p("pc");
    let profile = fake.join("Users\\me");
    let local = profile.join("AppData\\Local");
    let windows = fake.join("Windows");
    let user_temp = fake.join("usertemp");
    let cfg = t.config();
    // Every place the rules look is moved into the test folder.
    let run = |args: &[&str]| {
        let mut c = t.cmd();
        c.env("USERPROFILE", &profile)
            .env("TEMP", &user_temp)
            .env("TMP", &user_temp)
            .env("SystemRoot", &windows)
            .env("SystemDrive", s(&fake))
            .env("ProgramData", fake.join("ProgramData"));
        let mut a = vec!["--config", s(&cfg)];
        a.extend_from_slice(args);
        t.raw_with(c, &a)
    };

    // Safety first: before anything is deleted, every folder these two rules
    // use must be inside the test folder.
    let list = run(&["clean", "--list"]).ok();
    let mut in_rule = false;
    let mut checked = 0;
    let fake_lc = fake.to_string_lossy().to_lowercase();
    for line in list.out.lines() {
        if !line.starts_with(' ') {
            in_rule = line.starts_with("user-temp") || line.starts_with("crash-dumps");
        } else if in_rule && !line.trim().is_empty() {
            let loc = line.trim();
            assert!(
                loc.to_lowercase().starts_with(&fake_lc),
                "a cleanup folder is outside the test folder, refusing to delete: {loc}"
            );
            checked += 1;
        }
    }
    assert!(checked >= 5, "expected the rules' folders in:\n{}", list.out);

    // Cleanup goes by the later of created and modified, so set both.
    let old = 1_000_000_000; // 2001
    let junk: [(PathBuf, &[u8]); 7] = [
        (local.join("Temp\\old.tmp"), b"old junk"),
        (local.join("Temp\\sub\\older.log"), b"old junk"),
        (user_temp.join("setup.tmp"), b"old junk"),
        (local.join("CrashDumps\\app.dmp"), b"dump"),
        (windows.join("memory.dmp"), b"big dump"),
        (windows.join("notes.txt"), b"not junk"),
        (fake.join("Documents\\old.tmp"), b"not a cleanup folder"),
    ];
    for (p, data) in &junk {
        write(p, data);
        backdate(p, old);
    }
    backdate(&local.join("Temp\\sub"), old);
    write(&local.join("Temp\\fresh.tmp"), b"in use today");

    // Without --yes and no console, it refuses and deletes nothing.
    run(&["clean", "--only", "user-temp,crash-dumps", "--delete"]).fails("--yes");
    assert!(local.join("Temp\\old.tmp").exists());

    let r = run(&["clean", "--only", "user-temp,crash-dumps", "--delete", "--yes"]).ok();
    r.says("Deleted 5 files");
    for gone in [
        local.join("Temp\\old.tmp"),
        local.join("Temp\\sub\\older.log"),
        user_temp.join("setup.tmp"),
        local.join("CrashDumps\\app.dmp"),
        windows.join("memory.dmp"),
    ] {
        assert!(!gone.exists(), "not deleted: {}", gone.display());
    }
    assert!(!local.join("Temp\\sub").exists(), "empty folder left behind");
    // Kept: too new, not matched, or not in a cleanup folder at all; and the
    // cleanup folders themselves.
    assert_eq!(fs::read(local.join("Temp\\fresh.tmp")).unwrap(), b"in use today");
    assert_eq!(fs::read(windows.join("notes.txt")).unwrap(), b"not junk");
    assert_eq!(fs::read(fake.join("Documents\\old.tmp")).unwrap(), b"not a cleanup folder");
    assert!(local.join("Temp").is_dir() && user_temp.is_dir());
}

/// Set created, modified and accessed times of a file or folder.
fn backdate(p: &Path, secs: u64) {
    use std::os::windows::fs::{FileTimesExt, OpenOptionsExt};
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    let f = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(p)
        .unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let t = UNIX_EPOCH + Duration::from_secs(secs);
    f.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t).set_created(t))
        .unwrap();
}

#[test]
fn app_log_goes_next_to_the_job_file() {
    let t = T::new("applog");
    t.run(&["snapshots", s(&t.p("not-a-repo"))]).fails("");
    let log = fs::read_to_string(t.p("cfg\\logs\\app.log")).expect("app log next to --config");
    assert!(log.contains("`btu snapshots` failed"), "{log}");
    assert!(!t.p("programdata\\BackThatUp\\logs\\app.log").exists(), "wrote the ProgramData log");
}

#[test]
fn skip_type_is_stored_without_the_dot() {
    let t = T::new("skiptype");
    let src = t.p("src");
    fs::create_dir_all(&src).unwrap();
    t.run(&[
        "job", "add", "J", "--kind", "mirror", "--source", s(&src), "--dest", s(&t.p("d")),
        "--skip-type", ".BAK", "--skip-type", "*.iso", "--skip-type", "bak",
    ])
    .ok();
    assert_eq!(job_named(&t, "J").skip_types, vec!["bak", "iso"]);
}

#[test]
fn mirror_usage_lists_every_option() {
    let t = T::new("mirror-usage");
    let r = t.raw(&["help"]).ok();
    let start = r.out.find("    mirror <source>").expect("mirror in help");
    let usage = &r.out[start..];
    let usage = &usage[..usage.find("    skip ").unwrap()];
    for o in ["--exclude", "--exclude-file", "--max-size", "--dry-run", "--no-keep-deleted"] {
        assert!(usage.contains(o), "mirror help is missing {o}:\n{usage}");
    }
}

// ----------------------------------------------- service, elevation, lock

/// Is this test process running as administrator?
fn elevated() -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: valid pseudo-handle and out pointer.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0;
    // SAFETY: `e` has the size passed; `token` is open.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut e as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    // SAFETY: opened above.
    unsafe { CloseHandle(token) };
    ok != 0 && e.TokenIsElevated != 0
}

/// A service name no real install uses.
fn test_service_name(tag: &str) -> String {
    format!("BtuTest{tag}{}", std::process::id())
}

impl T {
    /// Run as `run` does, with `BTU_SERVICE_NAME` set.
    fn run_svc(&self, name: &str, args: &[&str]) -> Res {
        let cfg = self.config();
        let mut all = vec!["--config", s(&cfg)];
        all.extend_from_slice(args);
        let mut c = self.cmd();
        c.env("BTU_SERVICE_NAME", name);
        self.raw_with(c, &all)
    }
}

#[test]
fn service_status_works_without_admin() {
    let t = T::new("svc-status");
    // A name that is surely not installed.
    let r = t.run_svc(&test_service_name("None"), &["service", "status"]).ok();
    r.says("service is not installed.");
    r.says("running as administrator.");
    // The real one: whatever its state, status must say it plainly.
    let r = t.run(&["service", "status"]).ok();
    assert!(
        ["not installed", "stopped", "starting", "stopping", "running", "in state"]
            .iter()
            .any(|w| r.out.contains(&format!("The BackThatUp service is {w}"))),
        "{}",
        r.out
    );
}

#[test]
fn service_commands_need_admin_when_not_elevated() {
    if elevated() {
        println!("skipped: this test process is running as administrator");
        return;
    }
    let t = T::new("svc-noadmin");
    let n = test_service_name("NoAdmin");
    t.run_svc(&n, &["service", "install"]).fails("needs administrator rights");
    // Not installed: these say so without needing rights.
    t.run_svc(&n, &["service", "uninstall"]).ok().says("not installed");
    t.run_svc(&n, &["service", "start"]).fails("not installed");
}

#[test]
fn service_usage_errors() {
    let t = T::new("svc-usage");
    t.run(&["service"]).fails("usage: btu service");
    t.run(&["service", "frob"]).fails("unknown service command 'frob'");
    t.run(&["service", "status", "--now"]).fails("unknown option '--now'");
    t.run(&["service", "run"]).fails("can't be started from a command prompt");
}

#[test]
fn no_elevate_flag_is_accepted_anywhere() {
    let t = T::new("no-elevate");
    let want = format!("btu {}", env!("CARGO_PKG_VERSION"));
    assert_eq!(t.raw(&["--no-elevate", "version"]).ok().out.trim(), want);
    assert_eq!(t.raw(&["version", "--no-elevate"]).ok().out.trim(), want);
    t.run(&["--no-elevate", "job", "list"]).ok();
}

#[test]
fn only_one_agent_per_job_file() {
    let t = T::new("agent-lock");
    let log = t.p("agent.log");
    let cfg = t.config();
    let mut c = t.cmd();
    c.args(["--config", s(&cfg), "agent"])
        .stdout(fs::File::create(&log).unwrap())
        .stderr(Stdio::null());
    let child = KillOnDrop(c.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fs::read_to_string(&log).unwrap_or_default().contains("agent started") {
        assert!(Instant::now() < deadline, "first agent did not start");
        std::thread::sleep(Duration::from_millis(100));
    }
    t.run(&["agent"]).fails("another scheduler is already running for this job file");
    // A different job file is not blocked.
    let other = T::new("agent-lock-other");
    let mut c = other.cmd();
    c.args(["--config", s(&other.config()), "agent"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut second = KillOnDrop(c.spawn().unwrap());
    std::thread::sleep(Duration::from_secs(2));
    assert!(second.0.try_wait().unwrap().is_none(), "agent for another job file exited");
    drop(second);
    drop(child);
    // Free again once the first has gone.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut c = t.cmd();
        c.args(["--config", s(&cfg), "agent"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut again = KillOnDrop(c.spawn().unwrap());
        std::thread::sleep(Duration::from_millis(1500));
        if again.0.try_wait().unwrap().is_none() {
            break;
        }
        assert!(Instant::now() < deadline, "lock was not released");
    }
}

/// Removes the test service however the test ends.
struct ServiceGuard<'a> {
    t: &'a T,
    name: String,
}

impl Drop for ServiceGuard<'_> {
    fn drop(&mut self) {
        let _ = self.t.run_svc(&self.name, &["service", "uninstall"]);
    }
}

#[test]
fn service_install_start_stop_uninstall_when_elevated() {
    if !elevated() {
        println!("skipped: needs a test process running as administrator");
        return;
    }
    let t = T::new("svc-real");
    let n = test_service_name("Real");
    // An empty job file, so the scheduler has nothing to run.
    t.run(&["job", "list"]).ok();
    let _guard = ServiceGuard { t: &t, name: n.clone() };
    t.run_svc(&n, &["service", "install"]).ok().says("Installed the");
    t.run_svc(&n, &["service", "status"]).ok().says("service is stopped.");
    // Installing again updates it.
    t.run_svc(&n, &["service", "install"]).ok().says("already installed");
    t.run_svc(&n, &["service", "start"]).ok().says("Started the");
    t.run_svc(&n, &["service", "status"]).ok().says("service is running.");
    t.run_svc(&n, &["service", "start"]).ok().says("already running");

    // The service's scheduler holds this job file's lock.
    let deadline = Instant::now() + Duration::from_secs(20);
    let app_log = t.p(r"cfg\logs\app.log");
    while !fs::read_to_string(&app_log).unwrap_or_default().contains("service: agent started") {
        assert!(Instant::now() < deadline, "no service lines in the app log");
        std::thread::sleep(Duration::from_millis(200));
    }
    t.run(&["agent"]).fails("another scheduler is already running");

    t.run_svc(&n, &["service", "stop"]).ok().says("Stopped the");
    t.run_svc(&n, &["service", "status"]).ok().says("service is stopped.");
    t.run_svc(&n, &["service", "uninstall"]).ok().says("Removed the");
    t.run_svc(&n, &["service", "status"]).ok().says("service is not installed.");
    let log = fs::read_to_string(&app_log).unwrap();
    assert!(log.contains("service: started") && log.contains("service: stopped"), "{log}");
}

#[test]
fn partitions_lists_system_partition_and_help_mentions_partition_commands() {
    let t = T::new("partitions-list");
    t.run(&["help"])
        .ok()
        .says("partitions")
        .says("partition-backup")
        .says("--full-every");
    t.run(&["partitions"]).ok().says("C:\\").says("[System]");
}

#[test]
fn partition_job_add_options_defaults_and_validation() {
    let t = T::new("partition-job");
    // Adding a partition job with defaults populates Windows exclusions and requires VSS.
    t.run(&[
        "job",
        "add",
        "SysPart",
        "--kind",
        "partition",
        "--source",
        "C:\\",
        "--dest",
        "Z:\\Backups\\C-Image",
        "--compression",
        "fast",
        "--verify",
        "--full-verify-days",
        "14",
        "--test-restore",
        "10",
        "--keep-daily",
        "7",
    ])
    .ok()
    .says("Added partition job 'SysPart'");

    let cfg = t.store().load().unwrap();
    assert_eq!(cfg.jobs.len(), 1);
    let j = &cfg.jobs[0];
    assert_eq!(j.kind, Kind::Partition);
    assert_eq!(j.sources, ["C:\\"]);
    assert_eq!(j.vss, Vss::Require);
    assert_eq!(j.compression, Some(btu_core::Compression::Fast));
    assert_eq!(j.full_every, 0);
    assert!(!j.image_all_sectors);
    assert!(j.verify && j.full_verify_days == 14 && j.test_restore == 10);
    assert!(j.exclude.iter().any(|e| e.eq_ignore_ascii_case("pagefile.sys")));
    assert!(j.exclude.iter().any(|e| e.eq_ignore_ascii_case("hiberfil.sys")));
    assert!(j.exclude.iter().any(|e| e.eq_ignore_ascii_case("swapfile.sys")));

    t.run(&["job", "list"])
        .ok()
        .says("SysPart")
        .says(r"backup file: Z:\Backups\C-Image\SysPart.btu")
        .says("full backup: first only, then incremental")
        .says("files: all backups in one file")
        .says("compression: fast")
        .says("shadow copy: require");

    // Files mode + --no-default-excludes + --all-sectors + custom excludes.
    t.run(&[
        "job",
        "add",
        "SysFiles",
        "--kind",
        "partition",
        "--source",
        "c:",
        "--dest",
        "Z:\\Backups\\C-Files",
        "--full-every",
        "4",
        "--split-files",
        "--piece-mb",
        "4096",
        "--compression",
        "max",
        "--no-default-excludes",
        "--exclude",
        "Games/",
    ])
    .ok();
    let cfg = t.store().load().unwrap();
    let jf = cfg.jobs.iter().find(|j| j.name == "SysFiles").unwrap();
    assert_eq!(jf.sources, ["C:\\"]);
    assert_eq!(jf.full_every, 4);
    assert!(jf.split_files);
    assert_eq!(jf.piece_mb, 4096);
    assert_eq!(jf.compression, Some(btu_core::Compression::Max));
    t.run(&["job", "list"]).ok().says("files: one per backup, in pieces of at most 4096 MB");
    t.run(&[
        "job", "add", "Tiny", "--kind", "partition", "--source", "D:", "--dest", "Z:	", "--split-files", "--piece-mb", "10",
    ])
    .fails("pieces must be at least 64 MB");
    assert_eq!(jf.exclude, ["Games/"]);

    // Rejections: non-root source, same partition destination, --vss off/auto, --watch, bad mode.
    t.run(&[
        "job", "add", "Bad1", "--kind", "partition", "--source", "C:\\Users", "--dest", "Z:\\r",
    ])
    .fails("not a partition root");
    t.run(&[
        "job", "add", "Bad2", "--kind", "partition", "--source", "C:\\", "--dest", "C:\\Backups",
    ])
    .fails("same partition");
    t.run(&[
        "job", "add", "Bad3", "--kind", "partition", "--source", "C:\\", "--dest", "Z:\\r", "--vss", "off",
    ])
    .fails("Volume Shadow Copy");
    t.run(&[
        "job", "add", "Bad4", "--kind", "partition", "--source", "C:\\", "--dest", "Z:\\r", "--vss", "auto",
    ])
    .fails("Volume Shadow Copy");
    t.run(&[
        "job", "add", "Bad5", "--kind", "partition", "--source", "C:\\", "--dest", "Z:\\r", "--watch",
    ])
    .fails("not on every file change");
    t.run(&[
        "job", "add", "Bad6", "--kind", "partition", "--source", "C:\\", "--dest", "Z:\\r", "--full-every", "often",
    ])
    .fails("--full-every wants a number");
}

#[test]
fn partition_image_cli_snapshots_ls_verify_test_restore_and_restore() {
    use btu_core::{Compression, Ignore, PartitionInfo, partition};
    use std::io::Cursor;

    let t = T::new("part-img-cli");
    let repo_dir = t.p("repo");
    let mut repo = Repo::init(&repo_dir, Compression::Balanced).unwrap();

    // Create a synthetic raw partition image snapshot directly in the repo.
    let mut disk = vec![0u8; 128 * 1024];
    for (i, b) in disk[0..65536].iter_mut().enumerate() {
        *b = (i % 199) as u8;
    }
    let opts = partition::ImageOptions {
        partition: PartitionInfo {
            mount: "X:\\".into(),
            label: "Data".into(),
            filesystem: "NTFS".into(),
            style: "gpt".into(),
            disk_number: Some(1),
            partition_number: Some(2),
            size: disk.len() as u64,
            sector_size: 512,
            cluster_size: 4096,
            ..Default::default()
        },
        total_bytes: disk.len() as u64,
        block_size: 64 * 1024,
        used_clusters_only: false,
        vss: true,
        taken_ns: Some(T0 * 1_000_000_000),
        ignore: Ignore::new(),
        excluded_files: 0,
        excluded_paths: Vec::new(),
        errors: Vec::new(),
    };
    let mut cursor = Cursor::new(&disk);
    partition::image_reader(&mut repo, &mut cursor, None, &[], &opts, &mut |_| {}).unwrap();
    drop(repo);

    t.run(&["snapshots", s(&repo_dir)])
        .ok()
        .says("partition image")
        .says("1 blk");
    t.run(&["ls", s(&repo_dir), "latest"])
        .ok()
        .says("Raw partition image")
        .says("Disk 1, Part 2");
    t.run(&["verify", s(&repo_dir), "--full"])
        .ok()
        .says("OK");
    t.run(&["test-restore", s(&repo_dir), "latest"])
        .ok()
        .says("verified against BLAKE3 hashes")
        .says("Test restore: OK");

    // Restore to .img file and verify exact bytes.
    let out_img = t.p("out.img");
    t.run(&["restore", s(&repo_dir), "latest", s(&out_img)])
        .ok()
        .says("Restored partition image");
    assert_eq!(fs::read(&out_img).unwrap(), disk);

    // Safety guards on --to-partition: requires --force and refuses system drive C:\.
    t.run(&["restore", s(&repo_dir), "latest", "C:\\", "--to-partition"])
        .fails("--force");
    t.run(&["restore", s(&repo_dir), "latest", "C:\\", "--to-partition", "--force"])
        .fails("system partition");
    t.run(&["restore", s(&repo_dir), "latest", s(&t.p("x.img")), "--only", "foo"])
        .fails("raw partition images are restored whole");
}

#[test]
fn job_options_shared_sets_history_and_named_drives() {
    let t = T::new("jobopts");
    let (src, dest) = (t.p("src"), t.p("dst"));
    write(&src.join("a.txt"), b"a");
    write(&src.join("docs/old.txt"), b"o");
    write(&dest.join("extra.txt"), b"x");

    // Decisions on the command line: a mirror that keeps what only the
    // destination has.
    t.run(&[
        "job", "add", "M", "--kind", "mirror", "--source", s(&src), "--dest", s(&dest),
        "--only-dest", "keep", "--differ", "ifnewer", "--retries", "2", "--retry-wait", "1",
        "--keep-runs", "2", "--compare-content", "--copy-created",
    ])
    .ok();
    let j = t.store().load().unwrap().jobs[0].clone();
    assert_eq!(j.options.decisions.only_dest, btu_jobs::OnlyDest::Keep);
    assert_eq!(j.options.decisions.differ, btu_jobs::Differ::IfNewer);
    assert!(j.options.compare.content && j.options.copy.created);
    assert_eq!((j.options.copy.retries, j.options.copy.retry_wait, j.options.keep_runs), (2, 1, 2));
    t.run(&["job", "add", "X", "--kind", "mirror", "--source", s(&src), "--dest", s(&t.p("d2")), "--differ", "sideways"])
        .fails("--differ is replace, ifnewer, newer, skip");

    // Folders that take no new files.
    t.run(&["job", "new-items", "M", s(&src.join("docs")), "--files", "off"]).ok().says("new files are left out");
    write(&src.join("docs/new.txt"), b"n");
    for _ in 0..3 {
        t.run(&["run", "M"]).ok();
    }
    assert!(dest.join("extra.txt").exists() && dest.join("docs/old.txt").exists());
    assert!(!dest.join("docs/new.txt").exists());
    t.run(&["job", "know", "M", s(&src.join("docs/new.txt"))]).ok();
    t.run(&["run", "M"]).ok();
    assert!(dest.join("docs/new.txt").exists());

    // The history keeps the newest two runs.
    let h = t.run(&["history", "M"]).ok();
    h.says("Success").says("changed");
    assert_eq!(t.store().runs("M").len(), 2);
    t.run(&["history", "M", "--keep", "1"]).ok();
    assert_eq!(t.store().runs("M").len(), 1);

    // A shared set, made from the job, used by it, renamed and removed.
    t.run(&["options", "add", "Careful", "--from", "M", "--only-dest", "copyback"]).ok();
    t.run(&["job", "options", "M", "--options", "Careful"]).ok().says("the shared set 'Careful'");
    t.run(&["options", "rename", "Careful", "Safe"]).ok();
    let cfg = t.store().load().unwrap();
    assert_eq!(cfg.jobs[0].shared_options.as_deref(), Some("Safe"));
    assert_eq!(cfg.jobs[0].options_in(&cfg).decisions.only_dest, btu_jobs::OnlyDest::CopyBack);
    t.run(&["options"]).ok().says("Safe  (used by M)");
    t.run(&["options", "remove", "Safe"]).ok().says("'M' goes back to its own options");
    assert!(t.store().load().unwrap().jobs[0].shared_options.is_none());

    // The destination named by its drive's serial number.
    let alt = t.run(&["volume", s(&dest)]).ok();
    let named = alt.out.lines().find(|l| l.starts_with("%SERIAL=")).expect("a serial form").to_string();
    t.run(&["job", "options", "M", "--dest", &named]).ok().says("destination drive: the drive with serial number");
    t.run(&["run", "M"]).ok();
    t.run(&["job", "list"]).ok().says(&named);
    t.run(&["job", "add", "Away", "--kind", "mirror", "--source", s(&src), "--dest", "%SERIAL=0000-0001%\\x"]).ok();
    t.run(&["run", "Away"]).fails("no drive with the serial number 0000-0001");
}
