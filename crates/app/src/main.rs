//! `btu`: BackThatUp. With no arguments it opens the window; with a command
//! it works as a command-line tool.

mod applog;
mod elevate;
mod gui;
mod service;
mod settings;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use btu_core::forget::{self, Policy};
use btu_core::ignore::parse_size;
use btu_core::{
    Compression, Ignore, Repo, backup, restore, snapshot::Kind, testrestore, time, verify,
};
use btu_jobs::{Job, Retention, Schedule, Store, mirror, runner};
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
                                    C = none | fast | balanced (default) | max
    backup <repo> <folder> [options]
                                    Back up <folder> as a new snapshot
        --exclude PATTERN           Leave out matching files/folders (repeatable):
                                    node_modules/  *.tmp  /build  Downloads/*.iso
        --exclude-file FILE         Read exclude patterns from FILE, one per line
        --max-size SIZE             Skip files larger than SIZE (e.g. 4GiB, 500M)
        --compression C             Compression for new data in this run
        --vss MODE                  auto (default): read from a shadow copy when
                                    running as administrator, so open and locked
                                    files are included | off | require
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

JOBS (saved backups that can run by themselves):
    job add <name> --kind K --source DIR [--source DIR...] --dest D [options]
                                    K = versioned (D is a repository: every version
                                          kept, packed and deduplicated)
                                      | folders (each run adds a dated folder in D
                                          with a plain copy, readable in Explorer;
                                          unchanged files take no extra space)
                                      | mirror (D becomes an exact copy of DIR;
                                          files deleted from DIR are deleted in D)
                                      | update (new and changed files are copied
                                          to D; nothing in D is ever deleted)
                                      | sync (two-way between DIR and D)
        --schedule S                manual (default) | 'every 30m' | 'every 2h' |
                                    'every 1h mon-fri 08:00-18:00' (days and hours
                                    optional) | 'daily 02:30' | 'daily 02:30,14:00' |
                                    'weekly mon,thu 21:00' | 'weekly mon-fri 09:00,21:00' |
                                    'monthly 1,15,last 03:00'
        --no-catch-up               Skip a scheduled run that was missed (PC off or
                                    asleep) instead of running it when the PC is back
        --skip-on-battery           Don't start scheduled or watched runs on battery;
                                    they run once the PC is plugged in
        --no-shared-skip            Don't use the shared skip list ('btu skip')
        --watch                     Also run shortly after files change
        --exclude P, --exclude-file F, --max-size SIZE   as for backup
        --skip PATH                 Leave out this file or folder inside a source
        --skip-type EXT             Leave out files of this type (iso, .tmp)
        --keep-last/-daily/-weekly/-monthly/-yearly N    versioned/folders: which
                                    old versions to keep (default: all)
        --test-restore N            versioned: test-restore N files after each run
        --verify                    versioned: check the repository after each run
        --full-verify-days N        versioned: re-read and re-hash all data after a
                                    run when the last full check is N days old
        --vss MODE                  versioned: auto (default) | off | require
        --no-keep-deleted           mirror/update/sync: delete instead of moving
                                    replaced and deleted files to .btu-deleted
        --undo-days N               mirror/update/sync: empty .btu-deleted of what
                                    was put there more than N days ago (default:
                                    keep forever)
        --conflict C                sync: a file changed on both sides; keepboth
                                    (default: newer wins, the other is kept renamed
                                    '(conflict ...)') | newer (newer wins, the other
                                    goes to .btu-deleted)
        --check-copies              mirror/update/folders: read every copied file
                                    back and compare it with the original
    job list                        Jobs, schedules, next run and when each last ran
    job remove <name>
    job enable <name> | job disable <name>
    run <name> | run --due | run --all
                                    Run a job now / every job that is due / all
    mirror <source> <dest> [options]
                                    One-off mirror without saving a job
        --exclude P, --exclude-file F, --max-size SIZE   as for backup
        --dry-run                   Show what would change; change nothing
        --no-keep-deleted           Delete instead of moving replaced and
                                    deleted files to .btu-deleted
    skip                            The shared skip list, which every job leaves out
                                    (unless added with --no-shared-skip)
    skip add-type EXT... | remove-type EXT...     file types (iso tmp)
    skip add-rule RULE... | remove-rule RULE...   ignore rules ('node_modules/')
    skip add-path PATH... | remove-path PATH...   files and folders (C:\\x\\cache)
    skip max-size SIZE | max-size none            size limit for every job
    agent                         Stay running: start jobs on schedule and when
                                    watched files change (Ctrl+C to stop)
    service status                  Whether the BackThatUp Windows service is
                                    installed and running
    service install                 Install the service: it starts with Windows and
                                    runs scheduled jobs as administrator (so shadow
                                    copies work) from this job file. Run this as
                                    administrator, as for uninstall/start/stop
    service uninstall               Stop and remove the service
    service start | service stop    Start or stop the service
    service run                     What Windows runs inside the service (not for
                                    use from a command prompt)
    Only one scheduler (window, agent or service) runs per job file at a time.

CLEAN UP:
    clean [--only ID,ID] [--min-age HOURS] [--top N]
                                    Show junk in the known places (temp files, crash
                                    dumps, thumbnail and browser caches, Windows Update
                                    downloads, old logs, recycle bin) with sizes.
                                    Deletes nothing. --top N lists the largest files
    clean ... --delete [--yes]      Then delete what was shown. Files in use or changed
                                    since the preview are left alone
    clean --list                    The rules and the folders each one looks in

    --config FILE                   Use this job file instead of
                                    %ProgramData%\\BackThatUp\\config.json (or BTU_CONFIG)

    gui [--api]                     Open the window (also what plain 'btu' does).
                                    --api: let 'btu ctl' drive it (127.0.0.1 only,
                                    with a token written next to the job file)
                                    With the 'always run as administrator' setting
                                    on, it first asks Windows to restart it as
                                    administrator
    --no-elevate                    Never ask to restart as administrator
    ctl <command> [key=value...]    Send a command to a window started with --api,
                                    e.g. 'ctl state', 'ctl tab tab=restore',
                                    'ctl run_job name=Docs', 'ctl wait'. 'ctl help'
                                    lists them. Values are JSON or plain text.
    version                         Print version
    help                            Show this help
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    // Kept as given, to start an elevated copy with the same arguments.
    let given = args.clone();
    let no_elevate = args.iter().any(|a| a == "--no-elevate");
    args.retain(|a| a != "--no-elevate");
    let mut config: Option<PathBuf> = None;
    if let Some(i) = args.iter().position(|a| a == "--config") {
        if i + 1 >= args.len() {
            eprintln!("error: --config needs a file");
            return ExitCode::FAILURE;
        }
        config = Some(PathBuf::from(args.remove(i + 1)));
        args.remove(i);
    }
    let store = Store::new(config);
    applog::set_dir(&store.dir());
    applog::install_panic_hook();
    let (cmd, rest) = match args.split_first() {
        Some((c, r)) => (c.as_str(), r),
        None => ("gui", &[][..]),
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
        "gui" => Args::parse(rest, &[], &["--api"]).and_then(|a| {
            if !no_elevate && relaunched_as_admin(&store, &given) {
                return Ok(());
            }
            hide_own_console();
            applog::log(&format!("window starting: btu {}", env!("CARGO_PKG_VERSION")));
            let r = gui::run(store.clone(), a.flag("--api"));
            applog::log(&match &r {
                Ok(()) => "window closed normally".to_string(),
                Err(e) => format!("window stopped with an error: {e}"),
            });
            r
        }),
        "ctl" => cmd_ctl(&store, rest),
        "drives" => cmd_drives(),
        "scan" => Args::parse(rest, &["--top"], &[]).and_then(|a| cmd_scan(&a)),
        "init" => Args::parse(rest, &["--compression"], &[]).and_then(|a| cmd_init(&a)),
        "backup" => Args::parse(
            rest,
            &["--compression", "--exclude", "--exclude-file", "--max-size", "--vss"],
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
        "job" => cmd_job(&store, rest),
        "skip" => cmd_skip(&store, rest),
        "run" => Args::parse(rest, &[], &["--due", "--all"]).and_then(|a| cmd_run(&store, &a)),
        "mirror" => Args::parse(
            rest,
            &["--exclude", "--exclude-file", "--max-size"],
            &["--dry-run", "--no-keep-deleted"],
        )
        .and_then(|a| cmd_mirror(&a)),
        "agent" => Args::parse(rest, &[], &[]).and_then(|_| cmd_agent(&store)),
        "service" => cmd_service(&store, rest),
        "clean" => Args::parse(
            rest,
            &["--only", "--min-age", "--top"],
            &["--delete", "--yes", "--list"],
        )
        .and_then(|a| cmd_clean(&a)),
        other => Err(format!("unknown command '{other}'. Try 'btu help'.")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            applog::log(&format!("`btu {cmd}` failed: {e}"));
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// A file type as stored: `*.ISO` / `.iso` / `iso` -> `iso`.
fn clean_ext(t: &str) -> String {
    t.trim().trim_start_matches('*').trim_start_matches('.').to_lowercase()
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

    /// `--exclude`, `--exclude-file` and `--max-size` as rules.
    fn exclude_rules(&self) -> Result<(Vec<String>, Option<u64>), String> {
        let mut rules = Vec::new();
        for f in self.opts_all("--exclude-file") {
            let text = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?;
            rules.extend(text.lines().map(str::to_owned));
        }
        rules.extend(self.opts_all("--exclude").map(str::to_owned));
        let max = self
            .opt("--max-size")
            .map(|m| {
                parse_size(m).ok_or_else(|| format!("can't read size '{m}' (try 4GiB or 500M)"))
            })
            .transpose()?;
        Ok((rules, max))
    }

    fn ignore(&self) -> Result<Ignore, String> {
        let (rules, max) = self.exclude_rules()?;
        let mut ig = Ignore::new();
        for r in &rules {
            ig.add(r).map_err(|e| e.to_string())?;
        }
        ig.max_size = max;
        Ok(ig)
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
    let c = a.compression()?.unwrap_or(Compression::DEFAULT);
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
    let ignore = a.ignore()?;
    let mode = vss_mode(a)?;
    let t0 = Instant::now();
    let mut status = Status::new();
    let mut opts = backup::Options::default();
    let mut shadows = None;
    if mode != btu_jobs::Vss::Off {
        status.show(|| "making a shadow copy".to_string());
        match btu_vss::ShadowSet::create(&[&p[1]]) {
            Ok(set) => match set.map(Path::new(&p[1])) {
                Some(root) => {
                    opts.read_from = Some(root);
                    opts.taken_ns = Some(set.taken_ns);
                    shadows = Some(set);
                }
                None => {
                    let why = set
                        .unsupported
                        .first()
                        .map(|u| u.1.clone())
                        .unwrap_or_default();
                    if mode == btu_jobs::Vss::Require {
                        return Err(format!("no shadow copy: {why}"));
                    }
                    status.clear();
                    println!("No shadow copy ({why}); reading the live files.");
                }
            },
            Err(e) if mode == btu_jobs::Vss::Require => return Err(format!("no shadow copy: {e}")),
            Err(e) => {
                status.clear();
                println!("No shadow copy ({e}); reading the live files.");
            }
        }
    }
    let result = backup::backup_with(&mut repo, Path::new(&p[1]), &ignore, &opts, &mut |pr| {
        status.show(|| {
            format!(
                "{} files, {} read, {} stored  {}",
                pr.stats.files,
                human_bytes(pr.stats.bytes_read),
                human_bytes(pr.stats.bytes_stored),
                pr.current.display()
            )
        })
    });
    drop(shadows);
    let (id, snap, s) = result.map_err(|e| e.to_string())?;
    status.clear();
    let secs = t0.elapsed().as_secs_f64();

    println!(
        "Snapshot {} of {}{}",
        &id[..12],
        snap.source,
        if snap.vss { " (read from a shadow copy)" } else { "" }
    );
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
    if s.restored_files > 0 {
        println!(
            "
  WARNING: the repository had lost the data of {} files; stored again:",
            s.restored_files
        );
        for f in &snap.restored {
            println!("    {f}");
        }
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

fn vss_mode(a: &Args) -> Result<btu_jobs::Vss, String> {
    match a.opt("--vss") {
        None => Ok(btu_jobs::Vss::Auto),
        Some(m) => btu_jobs::Vss::parse(m)
            .ok_or_else(|| format!("unknown --vss mode '{m}' (auto, off or require)")),
    }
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
            "{:<12}  {:<19}  {:>8}  {:>11}  {:>6}  {}{}",
            &id[..12],
            time::format(s.time),
            s.files,
            human_bytes(s.bytes),
            s.errors.len(),
            s.source,
            if s.vss { "  (shadow copy)" } else { "" }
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

fn cmd_clean(a: &Args) -> Result<(), String> {
    a.positional(0, 0, "clean [--only ID,ID] [--min-age HOURS] [--top N] [--delete [--yes]]")?;
    let mut rules = btu_clean::known_rules();
    if a.flag("--list") {
        for r in &rules {
            println!("{:<14} {}  ({})", r.id, r.name, r.about);
            for l in &r.locations {
                let names = if l.names.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", l.names.join(", "))
                };
                println!("{:<14}   {}{names}", "", l.pattern.display());
            }
        }
        return Ok(());
    }
    let only: Vec<String> = a
        .opts_all("--only")
        .flat_map(|v| v.split([',', ' ']))
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    for id in &only {
        if !rules.iter().any(|r| &r.id == id) {
            let ids: Vec<&str> = rules.iter().map(|r| r.id.as_str()).collect();
            return Err(format!("no cleanup rule '{id}' (there are: {})", ids.join(", ")));
        }
    }
    if !only.is_empty() {
        rules.retain(|r| only.contains(&r.id));
    }
    if let Some(h) = a.num("--min-age")? {
        for r in rules.iter_mut().filter(|r| r.age_applies) {
            r.min_age_hours = h as u64;
        }
    }
    let top = a.num("--top")?.unwrap_or(0) as usize;

    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut st = Status::new();
    let p = btu_clean::preview(&rules, &mut |m| st.show(|| m), &cancel);
    st.clear();
    println!("{:<14} {:>9} {:>11}  What", "Rule", "Files", "Size");
    for g in &p.groups {
        let mut note = String::new();
        if g.recent > 0 {
            note.push_str(&format!(
                "; {} newer than {}h left alone ({})",
                g.recent,
                g.min_age_hours,
                human_bytes(g.recent_bytes)
            ));
        }
        if g.unreadable > 0 {
            note.push_str(&format!("; {} unreadable", g.unreadable));
        }
        println!(
            "{:<14} {:>9} {:>11}  {}{note}",
            g.id,
            g.files.len(),
            human_bytes(g.bytes),
            g.name
        );
        for e in &g.refused {
            println!("{:<14}   refused: {e}", "");
        }
        for i in g.largest(top) {
            println!("{:<14}   {:>11}  {}", "", human_bytes(i.size), btu_clean::display(&i.path));
        }
    }
    println!(
        "{:<14} {:>9} {:>11}",
        "total",
        p.files(),
        human_bytes(p.bytes())
    );

    if !a.flag("--delete") {
        println!("\nNothing was deleted. Add --delete to delete these files.");
        return Ok(());
    }
    if p.files() == 0 {
        println!("\nNothing to delete.");
        return Ok(());
    }
    if !a.flag("--yes") {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Err("not on a console: add --yes to confirm the delete".into());
        }
        eprint!(
            "\nDelete these {} files ({})? This can't be undone. [y/N] ",
            p.files(),
            human_bytes(p.bytes())
        );
        let mut line = String::new();
        std::io::stdin()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if !line.trim().eq_ignore_ascii_case("y") {
            println!("Nothing was deleted.");
            return Ok(());
        }
    }
    let ids: Vec<String> = p.groups.iter().map(|g| g.id.clone()).collect();
    let r = btu_clean::delete(&p, &ids, &mut |m| st.show(|| m), &cancel);
    st.clear();
    for (id, n, bytes) in &r.per_rule {
        println!("{id:<14} {n:>9} {:>11}  deleted", human_bytes(*bytes));
    }
    println!("{}", r.summary());
    for f in &r.failed {
        println!("  {f}");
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

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn cmd_job(store: &Store, rest: &[String]) -> Result<(), String> {
    let (sub, rest) = rest
        .split_first()
        .ok_or("usage: btu job add|list|remove|enable|disable ...")?;
    match sub.as_str() {
        "add" => {
            let a = Args::parse(
                rest,
                &[
                    "--kind",
                    "--source",
                    "--dest",
                    "--schedule",
                    "--exclude",
                    "--exclude-file",
                    "--max-size",
                    "--keep-last",
                    "--keep-hourly",
                    "--keep-daily",
                    "--keep-weekly",
                    "--keep-monthly",
                    "--keep-yearly",
                    "--test-restore",
                    "--full-verify-days",
                    "--vss",
                    "--skip",
                    "--skip-type",
                    "--undo-days",
                    "--conflict",
                ],
                &[
                    "--watch",
                    "--verify",
                    "--no-keep-deleted",
                    "--no-catch-up",
                    "--skip-on-battery",
                    "--no-shared-skip",
                    "--check-copies",
                ],
            )?;
            let p = a.positional(
                1,
                0,
                "job add <name> --kind K --source DIR --dest D [options]",
            )?;
            let kind = a
                .opt("--kind")
                .ok_or("--kind is required (versioned, folders, mirror, update or sync)")?;
            let kind = btu_jobs::Kind::parse(kind).ok_or_else(|| {
                format!("unknown kind '{kind}' (versioned, folders, mirror, update or sync)")
            })?;
            let conflict = match a.opt("--conflict") {
                None => btu_jobs::Conflict::default(),
                Some(c) => btu_jobs::Conflict::parse(c)
                    .ok_or_else(|| format!("unknown --conflict '{c}' (keepboth or newer)"))?,
            };
            let abs = |s: &str| {
                std::path::absolute(s)
                    .map(|p| p.to_string_lossy().into_owned())
                    .map_err(|e| format!("{s}: {e}"))
            };
            let sources = a
                .opts_all("--source")
                .map(abs)
                .collect::<Result<Vec<_>, _>>()?;
            let dest = abs(a.opt("--dest").ok_or("--dest is required")?)?;
            let (exclude, max_size) = a.exclude_rules()?;
            let exclude = exclude
                .into_iter()
                .filter(|r| !r.trim().is_empty() && !r.trim().starts_with('#'))
                .collect();
            let job = Job {
                name: p[0].clone(),
                kind,
                sources,
                destination: dest,
                skip: a
                    .opts_all("--skip")
                    .map(abs)
                    .collect::<Result<Vec<_>, _>>()?,
                skip_types: {
                    let mut v: Vec<String> = Vec::new();
                    for t in a.opts_all("--skip-type").map(clean_ext) {
                        if !t.is_empty() && !v.contains(&t) {
                            v.push(t);
                        }
                    }
                    v
                },
                exclude,
                max_size,
                schedule: Schedule::parse(a.opt("--schedule").unwrap_or("manual"))?,
                watch: a.flag("--watch"),
                retention: Retention {
                    last: a.num("--keep-last")?.unwrap_or(0),
                    hourly: a.num("--keep-hourly")?.unwrap_or(0),
                    daily: a.num("--keep-daily")?.unwrap_or(0),
                    weekly: a.num("--keep-weekly")?.unwrap_or(0),
                    monthly: a.num("--keep-monthly")?.unwrap_or(0),
                    yearly: a.num("--keep-yearly")?.unwrap_or(0),
                },
                keep_deleted: !a.flag("--no-keep-deleted"),
                test_restore: a.num("--test-restore")?.unwrap_or(0),
                verify: a.flag("--verify"),
                full_verify_days: a.num("--full-verify-days")?.unwrap_or(0),
                vss: vss_mode(&a)?,
                enabled: true,
                catch_up: !a.flag("--no-catch-up"),
                skip_on_battery: a.flag("--skip-on-battery"),
                shared_skip: !a.flag("--no-shared-skip"),
                undo_days: a.num("--undo-days")?.unwrap_or(0),
                conflict,
                check_copies: a.flag("--check-copies"),
            };
            job.validate()?;
            let mut cfg = store.load()?;
            if cfg
                .jobs
                .iter()
                .any(|j| j.name.eq_ignore_ascii_case(&job.name))
            {
                return Err(format!("there is already a job called '{}'", job.name));
            }
            println!(
                "Added {} job '{}' ({}){}",
                job.kind.as_str(),
                job.name,
                job.schedule.describe(),
                if job.watch {
                    ", runs when files change"
                } else {
                    ""
                }
            );
            cfg.jobs.push(job);
            store.save(&cfg)?;
            println!("Saved in {}", store.config_path.display());
            Ok(())
        }
        "list" => {
            Args::parse(rest, &[], &[])?.positional(0, 0, "job list")?;
            let cfg = store.load()?;
            if cfg.jobs.is_empty() {
                println!("No jobs yet. Add one with 'btu job add'.");
                return Ok(());
            }
            let state = store.load_state();
            let now = now_secs();
            for j in &cfg.jobs {
                println!(
                    "{}{}  [{}]  {}{}",
                    j.name,
                    if j.enabled { "" } else { " (disabled)" },
                    j.kind.as_str(),
                    j.schedule.describe(),
                    if j.watch { " + on change" } else { "" }
                );
                println!("    {} -> {}", j.sources.join(", "), j.destination);
                if let Some(t) = runner::next_run(j, &state, now) {
                    if t <= now {
                        println!("    next run: due now");
                    } else {
                        println!("    next run: {}", time::format(t));
                    }
                }
                let mut notes = Vec::new();
                if j.schedule != Schedule::Manual && !j.catch_up {
                    notes.push("missed runs are skipped");
                }
                if j.skip_on_battery {
                    notes.push("not on battery");
                }
                if !j.shared_skip && !cfg.skip.is_empty() {
                    notes.push("ignores the shared skip list");
                }
                if !notes.is_empty() {
                    println!("    {}", notes.join(", "));
                }
                if !j.skip.is_empty() {
                    println!("    skip: {}", j.skip.join("  "));
                }
                if !j.skip_types.is_empty() {
                    println!("    skip types: {}", j.skip_types.join(" "));
                }
                if !j.exclude.is_empty() {
                    println!("    exclude: {}", j.exclude.join("  "));
                }
                if j.kind == btu_jobs::Kind::Versioned && j.vss != btu_jobs::Vss::Auto {
                    println!("    shadow copy: {}", j.vss.as_str());
                }
                match state.last_ok.get(&j.name) {
                    Some(r) => println!(
                        "    last good run: {} ({})",
                        time::ago(r.finished, now),
                        time::format(r.finished)
                    ),
                    None => println!("    last good run: never"),
                }
                if let Some(r) = state.last.get(&j.name)
                    && !r.ok
                {
                    println!(
                        "    LAST RUN FAILED {}: {}",
                        time::ago(r.finished, now),
                        r.summary
                    );
                }
            }
            Ok(())
        }
        "remove" | "enable" | "disable" => {
            let a = Args::parse(rest, &[], &[])?;
            let p = a.positional(1, 0, &format!("job {sub} <name>"))?;
            let mut cfg = store.load()?;
            let i = cfg
                .jobs
                .iter()
                .position(|j| j.name.eq_ignore_ascii_case(&p[0]))
                .ok_or_else(|| format!("no job called '{}'", p[0]))?;
            match sub.as_str() {
                "remove" => {
                    let j = cfg.jobs.remove(i);
                    println!("Removed job '{}' (its backups are untouched)", j.name);
                }
                "enable" => cfg.jobs[i].enabled = true,
                _ => cfg.jobs[i].enabled = false,
            }
            store.save(&cfg)
        }
        other => Err(format!("unknown job command '{other}'")),
    }
}

/// `btu skip ...`: show or change the shared skip list.
fn cmd_skip(store: &Store, rest: &[String]) -> Result<(), String> {
    const USE: &str = "usage: btu skip [add-type|remove-type|add-rule|remove-rule|\
                       add-path|remove-path EACH...] | btu skip max-size SIZE|none";
    let mut cfg = store.load()?;
    let Some((sub, items)) = rest.split_first() else {
        let s = &cfg.skip;
        if s.is_empty() {
            println!("The shared skip list is empty. Add to it with 'btu skip add-type iso'.");
            return Ok(());
        }
        if !s.types.is_empty() {
            println!("file types: {}", s.types.join(" "));
        }
        if !s.exclude.is_empty() {
            println!("rules:      {}", s.exclude.join("  "));
        }
        for p in &s.paths {
            println!("path:       {p}");
        }
        if let Some(m) = s.max_size {
            println!("max size:   {}", human_bytes(m));
        }
        let off: Vec<&str> = cfg
            .jobs
            .iter()
            .filter(|j| !j.shared_skip)
            .map(|j| j.name.as_str())
            .collect();
        if !off.is_empty() {
            println!("not used by: {}", off.join(", "));
        }
        return Ok(());
    };
    let need_items = || {
        if items.is_empty() {
            Err(format!("{USE}\n'btu skip {sub}' needs at least one value"))
        } else {
            Ok(())
        }
    };
    let skip = &mut cfg.skip;
    // Add to or remove from a list, case-insensitively, keeping it in order.
    fn add(list: &mut Vec<String>, v: String) {
        if !list.iter().any(|x| x.eq_ignore_ascii_case(&v)) {
            list.push(v);
        }
    }
    fn remove(list: &mut Vec<String>, v: &str) -> Result<(), String> {
        let before = list.len();
        list.retain(|x| !x.eq_ignore_ascii_case(v));
        if list.len() == before {
            return Err(format!("'{v}' is not in the shared skip list"));
        }
        Ok(())
    }
    let ext = clean_ext;
    let abs = |s: &str| {
        std::path::absolute(s)
            .map(|p| btu_jobs::selection::norm(&p.to_string_lossy()))
            .map_err(|e| format!("{s}: {e}"))
    };
    match sub.as_str() {
        "add-type" => {
            need_items()?;
            for t in items {
                add(&mut skip.types, ext(t));
            }
        }
        "remove-type" => {
            need_items()?;
            for t in items {
                remove(&mut skip.types, &ext(t))?;
            }
        }
        "add-rule" => {
            need_items()?;
            for r in items {
                add(&mut skip.exclude, r.trim().to_string());
            }
        }
        "remove-rule" => {
            need_items()?;
            for r in items {
                remove(&mut skip.exclude, r.trim())?;
            }
        }
        "add-path" => {
            need_items()?;
            for p in items {
                add(&mut skip.paths, abs(p)?);
            }
        }
        "remove-path" => {
            need_items()?;
            for p in items {
                let p = abs(p)?;
                remove(&mut skip.paths, &p)?;
            }
        }
        "max-size" => {
            let [m] = items else {
                return Err(USE.into());
            };
            skip.max_size = if m.eq_ignore_ascii_case("none") {
                None
            } else {
                Some(parse_size(m).ok_or_else(|| {
                    format!("can't read size '{m}' (try 4GiB, 500M or none)")
                })?)
            };
        }
        _ => return Err(USE.into()),
    }
    skip.validate()?;
    store.save(&cfg)?;
    println!("Saved the shared skip list in {}", store.config_path.display());
    Ok(())
}

fn cmd_run(store: &Store, a: &Args) -> Result<(), String> {
    let p = a.positional(0, 1, "run <name> | run --due | run --all")?;
    let cfg = store.load()?;
    let jobs: Vec<Job> = if a.flag("--due") {
        runner::due_jobs(store)?
    } else if a.flag("--all") {
        cfg.jobs.into_iter().filter(|j| j.enabled).collect()
    } else {
        let name = p
            .first()
            .ok_or("usage: btu run <name> | run --due | run --all")?;
        vec![
            cfg.jobs
                .into_iter()
                .find(|j| j.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| format!("no job called '{name}'"))?,
        ]
    };
    if jobs.is_empty() {
        println!("Nothing to run.");
        return Ok(());
    }
    let mut failed = 0;
    for job in &jobs {
        let mut status = Status::new();
        let rec = runner::run_job(store, job, &mut |m| status.show(|| m.to_string()));
        status.clear();
        println!(
            "{} '{}' in {}s: {}",
            if !rec.ok {
                "FAILED"
            } else if rec.unreadable > 0 {
                "INCOMPLETE"
            } else {
                "OK    "
            },
            job.name,
            rec.finished.saturating_sub(rec.started),
            rec.summary
        );
        if !rec.ok {
            failed += 1;
        }
    }
    if failed > 0 {
        Err(format!("{failed} of {} jobs failed", jobs.len()))
    } else {
        Ok(())
    }
}

fn cmd_mirror(a: &Args) -> Result<(), String> {
    let p = a.positional(2, 0, "mirror <source> <dest> [options]")?;
    let ignore = a.ignore()?;
    let dry = a.flag("--dry-run");
    let mut status = Status::new();
    let st = mirror::mirror(
        Path::new(&p[0]),
        Path::new(&p[1]),
        &ignore,
        !a.flag("--no-keep-deleted"),
        dry,
        &mut |_, cur| status.show(|| cur.to_string()),
    )?;
    status.clear();
    println!("{}{}", if dry { "Dry run: " } else { "" }, st.summary());
    if let Some(t) = &st.trash {
        println!("Replaced and deleted files were moved to {}", t.display());
    }
    for e in st.errors.iter().take(20) {
        println!("  {e}");
    }
    Ok(())
}

fn cmd_agent(store: &Store) -> Result<(), String> {
    let _lock = service::agent_lock(store).ok_or(service::LOCK_HELD)?;
    let stop = std::sync::atomic::AtomicBool::new(false);
    runner::agent(store, &stop, &mut |m| {
        println!("{}  {m}", time::format(now_secs()))
    });
    Ok(())
}

/// Opening the window with "always run as administrator" on and not yet
/// elevated: ask Windows to start an elevated copy (with `--no-elevate`, so
/// it can never loop). True if that copy started and this one should exit;
/// false (declined, failed) means carry on unelevated.
fn relaunched_as_admin(store: &Store, given: &[String]) -> bool {
    if !settings::Settings::load(store).always_admin || elevate::is_elevated() {
        return false;
    }
    let mut args = given.to_vec();
    if args.is_empty() {
        args.push("gui".into());
    }
    args.push("--no-elevate".into());
    match elevate::relaunch_elevated(&args) {
        Ok(()) => {
            applog::log("window: restarted as administrator ('always run as administrator' is on)");
            true
        }
        Err(e) => {
            applog::log(&format!("window: staying unelevated: {e}"));
            false
        }
    }
}

/// `btu service status|install|uninstall|start|stop|run`.
fn cmd_service(store: &Store, rest: &[String]) -> Result<(), String> {
    const USE: &str = "usage: btu service status | install | uninstall | start | stop | run";
    let (sub, more) = rest.split_first().ok_or(USE)?;
    Args::parse(more, &[], &[])?;
    let msg = match sub.as_str() {
        "status" => {
            let st = service::status()?;
            format!(
                "The {} service is {}.\nThis program is {}running as administrator.",
                service::name(),
                st.describe(),
                if elevate::is_elevated() { "" } else { "not " }
            )
        }
        "install" => service::install(&store.config_path)?,
        "uninstall" => service::uninstall()?,
        "start" => service::start()?,
        "stop" => service::stop()?,
        "run" => return service::run(store),
        other => return Err(format!("unknown service command '{other}'. {USE}")),
    };
    println!("{msg}");
    Ok(())
}

/// Started by double-clicking (the console was created just for us): hide
/// it so only the window shows. Started from a terminal: leave it alone.
fn hide_own_console() {
    use windows_sys::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 4];
    // SAFETY: the buffer is valid for 4 entries.
    let n = unsafe { GetConsoleProcessList(pids.as_mut_ptr(), pids.len() as u32) };
    if n == 1 {
        // SAFETY: detaching from our own console has no preconditions.
        unsafe {
            FreeConsole();
        }
    }
}

/// Client for the window's control API (`btu gui --api`).
fn cmd_ctl(store: &Store, rest: &[String]) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    let (cmd, kv) = rest.split_first().ok_or("usage: btu ctl <command> [key=value...]; try 'btu ctl help'")?;
    let info_path = store.dir().join("api.json");
    let info: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&info_path)
            .map_err(|_| format!("no window with --api is running ({} not found)", info_path.display()))?,
    )
    .map_err(|e| format!("{}: {e}", info_path.display()))?;
    let port = info["port"].as_u64().ok_or("api.json has no port")?;
    let mut req = serde_json::Map::new();
    req.insert("token".into(), info["token"].clone());
    req.insert("cmd".into(), cmd.clone().into());
    for a in kv {
        let (k, v) = a.split_once('=').ok_or_else(|| format!("'{a}' is not key=value"))?;
        let v = serde_json::from_str(v).unwrap_or_else(|_| serde_json::Value::String(v.to_string()));
        req.insert(k.to_string(), v);
    }
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port as u16))
        .map_err(|e| format!("cannot reach the window on port {port}: {e}"))?;
    writeln!(stream, "{}", serde_json::Value::Object(req)).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).map_err(|e| e.to_string())?;
    let resp: serde_json::Value = serde_json::from_str(&line).map_err(|e| format!("bad reply: {e}"))?;
    if resp["ok"].as_bool() == Some(true) {
        match &resp["result"] {
            serde_json::Value::String(s) => println!("{s}"),
            v => println!("{}", serde_json::to_string_pretty(v).unwrap_or_default()),
        }
        Ok(())
    } else {
        Err(resp["error"].as_str().unwrap_or("unknown error").to_string())
    }
}
