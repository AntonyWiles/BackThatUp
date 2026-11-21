//! `btu`: BackThatUp command-line entry point.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use btu_core::forget::{self, Policy};
use btu_core::ignore::parse_size;
use btu_core::{
    Compression, Ignore, Repo, backup, restore, snapshot::Kind, testrestore, time, verify,
};
use btu_scan::{drives, human_bytes, tree};

const USAGE: &str = "\
BackThatUp - all-in-one backup tool for Windows

USAGE:
    btu <command> [options]

LOOK AROUND:
    drives                          List drives with type, filesystem and free space
    scan <path> [--top N]           Folder size, biggest children, largest files

BACK UP:
    init <repo> [--compression C]   Create an empty repository in <repo>
                                    C = none (default) | fast | balanced | max
    backup <repo> <folder> [options]
                                    Back up <folder> as a new snapshot
        --exclude PATTERN           Leave out matching files/folders (repeatable):
                                    node_modules/  *.tmp  /build  Downloads/*.iso
        --exclude-file FILE         Read exclude patterns from FILE, one per line
        --max-size SIZE             Skip files larger than SIZE (e.g. 4GiB, 500M)
        --compression C             Compression for new data in this run
    snapshots <repo>                List snapshots and when each source was last backed up
    ls <repo> <snapshot> [path]     List files in a snapshot
    restore <repo> <snapshot> <target> [--only path]
                                    Restore into an empty or new folder

KEEP IT HEALTHY:
    verify <repo> [--full] [--repair]
                                    Check every needed chunk exists; --full also
                                    re-reads and re-hashes them all; --repair (with
                                    --full) removes damaged chunks so the next
                                    backup stores them again
    test-restore <repo> [snapshot] [--sample N | --all] [--scratch DIR [--keep]]
                                    Restore N random files (default 50) and compare
                                    them byte-for-byte with the originals. In memory
                                    unless --scratch is given
    forget <repo> --keep-last N | --keep-hourly N | --keep-daily N |
           --keep-weekly N | --keep-monthly N | --keep-yearly N [--prune] [--dry-run]
                                    Forget snapshots the rules don't keep (per
                                    computer and folder); --prune then frees space
    prune <repo> [--dry-run]        Delete data no snapshot uses any more, and
                                    leftovers from interrupted backups
    log <repo> [--lines N]          Show the end of the repository log

    <snapshot> is an id prefix (from 'snapshots') or 'latest'.

    version                         Print version
    help                            Show this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("help", &[][..]),
    };
    let result = match cmd {
        "help" | "-h" | "--help" => {
            print!("{USAGE}");
            Ok(())
        }
        "version" | "-V" | "--version" => {
            println!("btu {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "drives" => cmd_drives(),
        "scan" => Args::parse(rest, &["--top"], &[]).and_then(|a| cmd_scan(&a)),
        "init" => Args::parse(rest, &["--compression"], &[]).and_then(|a| cmd_init(&a)),
        "backup" => Args::parse(
            rest,
            &["--compression", "--exclude", "--exclude-file", "--max-size"],
            &[],
        )
        .and_then(|a| cmd_backup(&a)),
        "snapshots" => Args::parse(rest, &[], &[]).and_then(|a| cmd_snapshots(&a)),
        "ls" => Args::parse(rest, &[], &[]).and_then(|a| cmd_ls(&a)),
        "restore" => Args::parse(rest, &["--only"], &[]).and_then(|a| cmd_restore(&a)),
        "verify" => Args::parse(rest, &[], &["--full", "--repair"]).and_then(|a| cmd_verify(&a)),
        "test-restore" => Args::parse(rest, &["--sample", "--scratch"], &["--all", "--keep"])
            .and_then(|a| cmd_test_restore(&a)),
        "forget" => Args::parse(
            rest,
            &[
                "--keep-last",
                "--keep-hourly",
                "--keep-daily",
                "--keep-weekly",
                "--keep-monthly",
                "--keep-yearly",
            ],
            &["--prune", "--dry-run"],
        )
        .and_then(|a| cmd_forget(&a)),
        "prune" => Args::parse(rest, &[], &["--dry-run"]).and_then(|a| cmd_prune(&a)),
        "log" => Args::parse(rest, &["--lines"], &[]).and_then(|a| cmd_log(&a)),
        other => Err(format!("unknown command '{other}'. Try 'btu help'.")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Positional arguments plus `--name value` options and `--flag` switches.
struct Args {
    pos: Vec<String>,
    opts: Vec<(String, String)>,
    flags: Vec<String>,
}

impl Args {
    fn parse(raw: &[String], with_value: &[&str], switches: &[&str]) -> Result<Args, String> {
        let mut a = Args {
            pos: Vec::new(),
            opts: Vec::new(),
            flags: Vec::new(),
        };
        let mut it = raw.iter();
        while let Some(s) = it.next() {
            if with_value.contains(&s.as_str()) {
                let v = it.next().ok_or_else(|| format!("{s} needs a value"))?;
                a.opts.push((s.clone(), v.clone()));
            } else if switches.contains(&s.as_str()) {
                a.flags.push(s.clone());
            } else if s.starts_with("--") {
                return Err(format!("unknown option '{s}'"));
            } else {
                a.pos.push(s.clone());
            }
        }
        Ok(a)
    }

    fn opt(&self, name: &str) -> Option<&str> {
        self.opts
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn opts_all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.opts
            .iter()
            .filter(move |(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn num(&self, name: &str) -> Result<Option<u32>, String> {
        self.opt(name)
            .map(|v| {
                v.parse()
                    .map_err(|_| format!("{name} needs a whole number"))
            })
            .transpose()
    }

    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|f| f == name)
    }

    /// Exactly `n` required positionals, plus up to `optional` more.
    fn positional(&self, n: usize, optional: usize, usage: &str) -> Result<&[String], String> {
        if self.pos.len() < n || self.pos.len() > n + optional {
            return Err(format!("usage: btu {usage}"));
        }
        Ok(&self.pos)
    }

    fn compression(&self) -> Result<Option<Compression>, String> {
        self.opt("--compression")
            .map(|c| {
                Compression::parse(c).ok_or_else(|| {
                    format!("unknown compression '{c}' (use none, fast, balanced or max)")
                })
            })
            .transpose()
    }
}

/// Rewrites one status line on stderr, at most ~5 times a second.
struct Status {
    last: Instant,
    width: usize,
    /// Only draw on a console: in a pipe or log file the carriage returns are noise.
    tty: bool,
}

impl Status {
    fn new() -> Self {
        Status {
            last: Instant::now() - Duration::from_secs(1),
            width: 0,
            tty: std::io::IsTerminal::is_terminal(&std::io::stderr()),
        }
    }

    fn show(&mut self, msg: impl FnOnce() -> String) {
        if !self.tty || self.last.elapsed() < Duration::from_millis(200) {
            return;
        }
        self.last = Instant::now();
        let mut m = msg();
        if m.chars().count() > 110 {
            let tail: String = m
                .chars()
                .rev()
                .take(107)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            m = format!("...{tail}");
        }
        let pad = self.width.saturating_sub(m.chars().count());
        self.width = m.chars().count();
        eprint!("\r{m}{}", " ".repeat(pad));
        let _ = std::io::stderr().flush();
    }

    fn clear(&mut self) {
        if self.width > 0 {
            eprint!("\r{}\r", " ".repeat(self.width));
            self.width = 0;
        }
    }
}

fn open_repo(path: &str) -> Result<Repo, String> {
    Repo::open(Path::new(path)).map_err(|e| e.to_string())
}

fn cmd_init(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "init <repo> [--compression C]")?;
    let c = a.compression()?.unwrap_or(Compression::None);
    let repo = Repo::init(Path::new(&p[0]), c).map_err(|e| e.to_string())?;
    println!(
        "Created repository {} (id {}, compression {})",
        repo.root().display(),
        repo.config.id,
        c.as_str()
    );
    Ok(())
}

fn cmd_backup(a: &Args) -> Result<(), String> {
    let p = a.positional(2, 0, "backup <repo> <folder> [options]")?;
    let mut repo = open_repo(&p[0])?;
    if let Some(c) = a.compression()? {
        repo.set_compression(c);
    }
    let mut ignore = Ignore::new();
    for f in a.opts_all("--exclude-file") {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
        ignore.add_lines(&text).map_err(|e| format!("{f}: {e}"))?;
    }
    for pat in a.opts_all("--exclude") {
        ignore.add(pat).map_err(|e| e.to_string())?;
    }
    if let Some(m) = a.opt("--max-size") {
        ignore.max_size =
            Some(parse_size(m).ok_or_else(|| format!("can't read size '{m}' (try 4GiB or 500M)"))?);
    }
    let t0 = Instant::now();
    let mut status = Status::new();
    let (id, snap, s) = backup::backup(&mut repo, Path::new(&p[1]), &ignore, &mut |pr| {
        status.show(|| {
            format!(
                "{} files, {} read, {} stored  {}",
                pr.stats.files,
                human_bytes(pr.stats.bytes_read),
                human_bytes(pr.stats.bytes_stored),
                pr.current.display()
            )
        })
    })
    .map_err(|e| e.to_string())?;
    status.clear();
    let secs = t0.elapsed().as_secs_f64();

    println!("Snapshot {} of {}", &id[..12], snap.source);
    println!(
        "  {} files, {} folders, {}",
        s.files,
        s.dirs,
        human_bytes(s.bytes)
    );
    println!(
        "  {} unchanged files skipped, {} read, {} new chunks, {} written",
        s.unchanged_files,
        human_bytes(s.bytes_read),
        s.new_chunks,
        human_bytes(s.bytes_stored)
    );
    println!(
        "  {:.1}s ({}/s){}",
        secs,
        human_bytes((s.bytes_read as f64 / secs.max(0.001)) as u64),
        if s.skipped_links > 0 {
            format!(", {} links/junctions not followed", s.skipped_links)
        } else {
            String::new()
        }
    );
    if s.excluded > 0 {
        println!("  {} files/folders excluded by rules", s.excluded);
    }
    if s.stray_temp_files > 0 {
        println!(
            "  cleaned up {} temporary files from an interrupted backup",
            s.stray_temp_files
        );
    }
    if !snap.errors.is_empty() {
        println!("\n  {} items could not be backed up:", snap.errors.len());
        for e in snap.errors.iter().take(20) {
            println!("    {e}");
        }
        if snap.errors.len() > 20 {
            println!("    ... and {} more", snap.errors.len() - 20);
        }
    }
    Ok(())
}

fn cmd_snapshots(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "snapshots <repo>")?;
    let repo = open_repo(&p[0])?;
    let snaps = repo.snapshots().map_err(|e| e.to_string())?;
    if snaps.is_empty() {
        println!("No snapshots yet.");
        return Ok(());
    }
    println!(
        "{:<12}  {:<19}  {:>8}  {:>11}  {:>6}  Source",
        "ID", "Time", "Files", "Size", "Errors"
    );
    for (id, s) in &snaps {
        println!(
            "{:<12}  {:<19}  {:>8}  {:>11}  {:>6}  {}",
            &id[..12],
            time::format(s.time),
            s.files,
            human_bytes(s.bytes),
            s.errors.len(),
            s.source
        );
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut last: Vec<(&str, &str, u64)> = Vec::new();
    for (_, s) in &snaps {
        match last.iter_mut().find(|(h, src, _)| {
            h.eq_ignore_ascii_case(&s.host) && src.eq_ignore_ascii_case(&s.source)
        }) {
            Some(l) => l.2 = l.2.max(s.time),
            None => last.push((&s.host, &s.source, s.time)),
        }
    }
    println!("\nLast backup:");
    for (host, src, t) in last {
        println!(
            "  {:<15} {}  {host}  {src}",
            time::ago(t, now),
            time::format(t)
        );
    }
    Ok(())
}

fn cmd_ls(a: &Args) -> Result<(), String> {
    let p = a.positional(2, 1, "ls <repo> <snapshot> [path]")?;
    let repo = open_repo(&p[0])?;
    let (_, snap) = repo.find_snapshot(&p[1]).map_err(|e| e.to_string())?;
    let prefix = p
        .get(2)
        .map(|s| s.replace('\\', "/").trim_matches('/').to_string())
        .unwrap_or_default();
    let mut shown = 0;
    for e in &snap.entries {
        let inside =
            prefix.is_empty() || e.path == prefix || e.path.starts_with(&format!("{prefix}/"));
        if !inside {
            continue;
        }
        match e.kind {
            Kind::Dir => println!("{:>11}  {}/", "", e.path),
            Kind::File => println!("{:>11}  {}", human_bytes(e.size), e.path),
        }
        shown += 1;
    }
    if shown == 0 {
        return Err(format!("nothing at '{prefix}' in this snapshot"));
    }
    Ok(())
}

fn cmd_restore(a: &Args) -> Result<(), String> {
    let p = a.positional(3, 0, "restore <repo> <snapshot> <target> [--only path]")?;
    let repo = open_repo(&p[0])?;
    let (id, snap) = repo.find_snapshot(&p[1]).map_err(|e| e.to_string())?;
    let target = PathBuf::from(&p[2]);
    let t0 = Instant::now();
    let mut status = Status::new();
    let st = restore::restore(&repo, &snap, &target, a.opt("--only"), &mut |s, cur| {
        status.show(|| format!("{} files, {}  {cur}", s.files, human_bytes(s.bytes)))
    })
    .map_err(|e| e.to_string())?;
    status.clear();
    println!(
        "Restored snapshot {} to {}: {} files, {} folders, {} in {:.1}s",
        &id[..12],
        target.display(),
        st.files,
        st.dirs,
        human_bytes(st.bytes),
        t0.elapsed().as_secs_f64()
    );
    if !st.errors.is_empty() {
        println!("\n{} items could not be restored:", st.errors.len());
        for e in st.errors.iter().take(20) {
            println!("  {e}");
        }
        return Err(format!("{} items failed", st.errors.len()));
    }
    Ok(())
}

fn cmd_verify(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "verify <repo> [--full] [--repair]")?;
    let mut repo = open_repo(&p[0])?;
    let full = a.flag("--full");
    if a.flag("--repair") && !full {
        return Err("--repair needs --full (damage is only found by re-reading data)".into());
    }
    let t0 = Instant::now();
    let mut status = Status::new();
    let r = verify::verify(&mut repo, full, &mut |done, total| {
        status.show(|| format!("checking chunk {done} of {total}"))
    })
    .map_err(|e| e.to_string())?;
    status.clear();

    println!(
        "{} snapshots, {} chunks referenced, {} stored, {} unused",
        r.snapshots, r.referenced, r.stored, r.unreferenced
    );
    for s in &r.bad_snapshots {
        println!("  unreadable snapshot: {s}");
    }
    for id in r.missing.iter().take(20) {
        println!("  missing chunk: {id}");
    }
    for (id, why) in r.damaged.iter().take(20) {
        println!("  damaged chunk {}: {why}", &id.to_hex()[..12]);
    }
    let kind = if full {
        "Full check (all data re-read)"
    } else {
        "Quick check (use --full to re-read all data)"
    };
    if r.ok() {
        println!("{kind}: OK in {:.1}s", t0.elapsed().as_secs_f64());
        Ok(())
    } else if a.flag("--repair") && !r.damaged.is_empty() {
        let n = verify::remove_damaged(&mut repo, &r).map_err(|e| e.to_string())?;
        Err(format!(
            "{kind}: FAILED - removed {n} damaged chunks; back up the affected \
             folders again to store them ({} missing, {} unreadable snapshots remain)",
            r.missing.len(),
            r.bad_snapshots.len()
        ))
    } else {
        Err(format!(
            "{kind}: FAILED - {} missing, {} damaged, {} unreadable snapshots",
            r.missing.len(),
            r.damaged.len(),
            r.bad_snapshots.len()
        ))
    }
}

fn cmd_drives() -> Result<(), String> {
    println!(
        "{:<5} {:<10} {:<6} {:>11} {:>11} {:>6}  Label",
        "Drive", "Type", "FS", "Size", "Free", "Free%"
    );
    for d in drives::list() {
        let (size, free, pct) = match (d.total, d.free) {
            (Some(t), Some(f)) if t > 0 => (
                human_bytes(t),
                human_bytes(f),
                format!("{:.0}%", f as f64 * 100.0 / t as f64),
            ),
            _ => ("-".into(), "-".into(), "-".into()),
        };
        println!(
            "{:<5} {:<10} {:<6} {:>11} {:>11} {:>6}  {}",
            d.root,
            d.kind.as_str(),
            d.filesystem,
            size,
            free,
            pct,
            d.label
        );
    }
    Ok(())
}

fn cmd_scan(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "scan <path> [--top N]")?;
    let top = match a.opt("--top") {
        Some(v) => v.parse().map_err(|_| "--top needs a number".to_string())?,
        None => 20usize,
    };
    let path = PathBuf::from(&p[0]);
    if !path.is_dir() {
        return Err(format!("not a folder: {}", path.display()));
    }

    let t0 = Instant::now();
    let r = tree::scan(&path, top);
    let secs = t0.elapsed().as_secs_f64();

    println!("{}", path.display());
    println!(
        "  {} in {} files, {} folders  ({:.1}s, {} unreadable, {} links skipped)",
        human_bytes(r.bytes),
        r.files,
        r.dirs,
        secs,
        r.errors,
        r.skipped_links
    );

    println!("\nLargest entries:");
    for c in r.children.iter().take(top) {
        let pct = if r.bytes > 0 {
            c.bytes as f64 * 100.0 / r.bytes as f64
        } else {
            0.0
        };
        let name = c
            .path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        println!("  {:>11} {:>5.1}%  {}", human_bytes(c.bytes), pct, name);
    }

    println!("\nLargest files:");
    for (bytes, p) in &r.largest {
        println!("  {:>11}  {}", human_bytes(*bytes), p.display());
    }
    Ok(())
}

fn cmd_test_restore(a: &Args) -> Result<(), String> {
    let p = a.positional(
        1,
        1,
        "test-restore <repo> [snapshot] [--sample N | --all] [--scratch DIR [--keep]]",
    )?;
    let repo = open_repo(&p[0])?;
    let (id, snap) = repo
        .find_snapshot(p.get(1).map_or("latest", String::as_str))
        .map_err(|e| e.to_string())?;
    let sample = if a.flag("--all") {
        None
    } else {
        Some(a.num("--sample")?.unwrap_or(50) as usize)
    };
    let scratch = a.opt("--scratch").map(PathBuf::from);
    let mut status = Status::new();
    let t0 = Instant::now();
    let r = testrestore::test_restore(
        &repo,
        &snap,
        sample,
        scratch.as_deref(),
        a.flag("--keep"),
        &mut |i, n, cur| status.show(|| format!("file {i} of {n}  {cur}")),
    )
    .map_err(|e| e.to_string())?;
    status.clear();
    println!(
        "Test restore of snapshot {} ({}): {} files, {} in {:.1}s",
        &id[..12],
        snap.source,
        r.checked,
        human_bytes(r.bytes),
        t0.elapsed().as_secs_f64()
    );
    println!("  {} identical to the original", r.identical);
    if r.changed_since > 0 {
        println!(
            "  {} changed since the backup (restored copy matched its checksums)",
            r.changed_since
        );
    }
    if r.original_gone > 0 {
        println!(
            "  {} no longer on disk (restored copy matched its checksums)",
            r.original_gone
        );
    }
    for f in r.failures.iter().take(20) {
        println!("  FAILED: {f}");
    }
    if r.ok() {
        println!("Test restore: OK");
        Ok(())
    } else {
        Err(format!("test restore: {} files FAILED", r.failures.len()))
    }
}

fn cmd_forget(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "forget <repo> --keep-... N [--prune] [--dry-run]")?;
    let mut repo = open_repo(&p[0])?;
    let policy = Policy {
        last: a.num("--keep-last")?.unwrap_or(0),
        hourly: a.num("--keep-hourly")?.unwrap_or(0),
        daily: a.num("--keep-daily")?.unwrap_or(0),
        weekly: a.num("--keep-weekly")?.unwrap_or(0),
        monthly: a.num("--keep-monthly")?.unwrap_or(0),
        yearly: a.num("--keep-yearly")?.unwrap_or(0),
    };
    let dry = a.flag("--dry-run");
    let r = forget::forget(&mut repo, &policy, dry).map_err(|e| e.to_string())?;
    let mut group = (String::new(), String::new());
    for d in &r.decisions {
        if (d.host.as_str(), d.source.as_str()) != (group.0.as_str(), group.1.as_str()) {
            group = (d.host.clone(), d.source.clone());
            println!("{}  {}", d.host, d.source);
        }
        println!(
            "  {}  {}  {}",
            &d.id[..12],
            time::format(d.time),
            if d.keep() {
                format!("keep ({})", d.reasons.join(", "))
            } else {
                "forget".into()
            }
        );
    }
    let n_forget = r.decisions.iter().filter(|d| !d.keep()).count();
    if dry {
        println!(
            "Dry run: would forget {n_forget} of {} snapshots",
            r.decisions.len()
        );
        return Ok(());
    }
    println!("Forgot {} of {} snapshots", r.forgotten, r.decisions.len());
    if a.flag("--prune") {
        run_prune(&mut repo, false)?;
    } else if r.forgotten > 0 {
        println!("Run 'btu prune' to free the space they used.");
    }
    Ok(())
}

fn cmd_prune(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "prune <repo> [--dry-run]")?;
    let mut repo = open_repo(&p[0])?;
    run_prune(&mut repo, a.flag("--dry-run"))
}

fn run_prune(repo: &mut Repo, dry: bool) -> Result<(), String> {
    let mut status = Status::new();
    let r = forget::prune(repo, dry, &mut |i, n| {
        status.show(|| format!("removing unused chunk {i} of {n}"))
    })
    .map_err(|e| e.to_string())?;
    status.clear();
    println!(
        "{} {} unused chunks ({}); {} chunks still used by {} snapshots",
        if dry { "Would remove" } else { "Removed" },
        r.chunks_removed,
        human_bytes(r.bytes_freed),
        r.chunks_kept,
        r.snapshots
    );
    if r.stray_temp_files > 0 {
        println!(
            "Cleaned up {} temporary files from interrupted backups",
            r.stray_temp_files
        );
    }
    Ok(())
}

fn cmd_log(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "log <repo> [--lines N]")?;
    let repo = open_repo(&p[0])?;
    let n = a.num("--lines")?.unwrap_or(40) as usize;
    let dir = repo.root().join("logs");
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|rd| rd.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    files.retain(|f| f.extension().is_some_and(|e| e == "log"));
    files.sort();
    // Read the newest files until there are enough lines.
    let mut lines: Vec<String> = Vec::new();
    for f in files.iter().rev() {
        let text = std::fs::read_to_string(f).map_err(|e| format!("{}: {e}", f.display()))?;
        let mut chunk: Vec<String> = text.lines().map(str::to_owned).collect();
        chunk.append(&mut lines);
        lines = chunk;
        if lines.len() >= n {
            break;
        }
    }
    if lines.is_empty() {
        println!("The log is empty.");
    }
    for l in &lines[lines.len().saturating_sub(n)..] {
        println!("{l}");
    }
    Ok(())
}
