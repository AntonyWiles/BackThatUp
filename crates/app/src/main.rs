//! `btu`: BackThatUp command-line entry point.

mod localtime;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use btu_core::{Compression, Repo, backup, restore, snapshot::Kind, verify};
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
    backup <repo> <folder> [--compression C]
                                    Back up <folder> as a new snapshot
    snapshots <repo>                List snapshots
    ls <repo> <snapshot> [path]     List files in a snapshot
    restore <repo> <snapshot> <target> [--only path]
                                    Restore into an empty or new folder
    verify <repo> [--full]          Check every needed chunk exists;
                                    --full also re-reads and re-hashes them all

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
        "backup" => Args::parse(rest, &["--compression"], &[]).and_then(|a| cmd_backup(&a)),
        "snapshots" => Args::parse(rest, &[], &[]).and_then(|a| cmd_snapshots(&a)),
        "ls" => Args::parse(rest, &[], &[]).and_then(|a| cmd_ls(&a)),
        "restore" => Args::parse(rest, &["--only"], &[]).and_then(|a| cmd_restore(&a)),
        "verify" => Args::parse(rest, &[], &["--full"]).and_then(|a| cmd_verify(&a)),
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
}

impl Status {
    fn new() -> Self {
        Status {
            last: Instant::now() - Duration::from_secs(1),
            width: 0,
        }
    }

    fn show(&mut self, msg: impl FnOnce() -> String) {
        if self.last.elapsed() < Duration::from_millis(200) {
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
    let p = a.positional(2, 0, "backup <repo> <folder> [--compression C]")?;
    let mut repo = open_repo(&p[0])?;
    if let Some(c) = a.compression()? {
        repo.set_compression(c);
    }
    let t0 = Instant::now();
    let mut status = Status::new();
    let (id, snap, s) = backup::backup(&mut repo, Path::new(&p[1]), &mut |pr| {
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
            localtime::format(s.time),
            s.files,
            human_bytes(s.bytes),
            s.errors.len(),
            s.source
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
    let p = a.positional(1, 0, "verify <repo> [--full]")?;
    let mut repo = open_repo(&p[0])?;
    let full = a.flag("--full");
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
