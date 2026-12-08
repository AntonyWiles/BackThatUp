//! `btu`: BTU. With no arguments it opens the window; with a command
//! it works as a command-line tool.

mod applog;
mod elevate;
mod gui;
mod handoff;
mod history;
mod mount;
mod netsession;
mod service;
mod settings;
mod tags;
mod winkey;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use btu_core::forget::{self, Policy};
use btu_core::ignore::parse_size;
use btu_core::{
    Compression, Ignore, Repo, backup, partition, restore, snapshot::Kind, testrestore, time,
    verify,
};
use btu_jobs::{
    Job, PARTITION_DEFAULT_EXCLUDES, Retention, Schedule, Store, mirror, runner,
};
use btu_scan::{drives, human_bytes, partitions, tree};

const USAGE: &str = "\
BTU - all-in-one backup tool for Windows

USAGE:
    btu <command> [options]

LOOK AROUND:
    drives                          List drives with type, filesystem and free space
    partitions                      List local partitions with disk/partition layout and VSS support
    disks                           List disks, their partition style and id (disk:<id>)
    scan <path> [--top N]           Folder size, biggest children, largest files
    vdisk <file.vhdx>[\\<part>[\\<folder>]]
                                    A virtual disk (.vhd, .vhdx): its files, partitions
                                    and file systems; or a folder in a partition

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
    partition-backup <file.btu> <drive|disk:N|file.vhdx[\\part]>... [options]
                                    Back up partitions (read from one shadow copy set)
                                    into one backup file: full the first time, then
                                    incremental. disk:N is a whole disk: every
                                    partition, the partition table and boot code.
                                    A .vhd/.vhdx (or one of its parts, see vdisk) is
                                    read from a shadow copy, so its VM can be running
        --full                      Make a full backup even if the file has one
        --split-files               Put this backup in its own file next to <file.btu>
                                    (written once, never changed) instead of in it
        --piece-mb N                With --split-files: cut the file into pieces of at
                                    most N MB (at least 64), to move them more easily
        --all-sectors               Include free space
        --verify                    When done, compare the backup with the source
        --compression C             Compression for new data (none | fast | balanced | max)
        --exclude P, --exclude-file F, --max-size SIZE   as for backup
        --no-default-excludes       Don't add default Windows exclusions (pagefile.sys,
                                    hiberfil.sys, swapfile.sys, System Volume Information,
                                    $Recycle.Bin)
    mount <file.btu> [--version N] [--part P]
                                    Show a partition backup (default: the newest, its
                                    first volume) as a read-only drive. Asks for
                                    administrator rights
    backups <file.btu> [--version N]
                                    List the backups in a file, and what each holds
    restore-disk <file.btu> <disk number | file.img> [--version N] [--disk ID] [--fit] [--verify] --force
                                    Put a whole disk back: partition table, boot code
                                    and every partition where they were (a disk at
                                    least as large, or a new raw .img file); --fit
                                    shrinks or grows the NTFS partitions to fill the
                                    disk (a smaller one too); --verify reads it all
                                    back and checks it afterwards
    unmount <E:|file.btu|all>       Detach mounted backups
    mounts                          List mounted backups
    snapshots <repo>                List snapshots and when each source was last backed up
    ls <repo> <snapshot> [path]     List files in a snapshot (or partition image details)
    restore <repo> <snapshot> <target> [--only path] [--to-partition --force] [--verify]
                                    Restore into an empty or new folder; for raw partition
                                    images, writes a .img file (or to a non-system partition
                                    with --to-partition --force); --verify reads everything
                                    back and checks it afterwards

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
                                      | partition (a whole partition into one backup
                                          file, D\\<name>.btu: full, then incremental)
                                      | git (a dated folder in D per run: every repo
                                          in a git server folder DIR of bare repos,
                                          and/or --source github: for every GitHub
                                          repo you own, as a zip and a history
                                          bundle; unchanged repos are skipped)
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
        --test-restore N            versioned/partition: test-restore N files (or verify N
                                    image blocks) after each run
        --verify                    versioned/partition: check the repository after each run
        --no-compare                versioned/partition: don't compare the backup with the
                                    source when done (default: compare)
        --full-verify-days N        versioned/partition: re-read and re-hash all data after a
                                    run when the last full check is N days old
        --compression C             versioned/partition: none | fast | balanced | max
        --full-every N              partition: a full backup every N backups (default:
                                    only the first)
        --all-sectors               partition: include free space
        --split-files               partition: each backup in its own file, written once
                                    and never changed (default: all in one file)
        --piece-mb N                partition, with --split-files: cut each backup's file
                                    into pieces of at most N MB (at least 64)
        --no-default-excludes       partition: don't pre-exclude pagefile.sys/hiberfil.sys/etc.
        --vss MODE                  versioned: auto (default) | off | require (always
                                    require for partition)
        --no-keep-deleted           mirror/update/sync: delete instead of moving
                                    replaced and deleted files to .btu-deleted
        --undo-days N               mirror/update/sync: empty .btu-deleted of what
                                    was put there more than N days ago (default:
                                    keep forever)
        --conflict C                sync: a file changed on both sides; keepboth
                                    (default: newer wins, the other is kept renamed
                                    '(conflict ...)') | newer (newer wins, the other
                                    goes to .btu-deleted) | source | destination
                                    (that side wins) | skip (both left as they are)
        --check-copies              mirror/update/folders: read every copied file
                                    back and compare it with the original
        --no-loose                  git: leave out the server folder's loose-backups
        --dest %SERIAL=1A2B-3C4D%\\DIR | %LABEL=Backup%\\DIR
                                    The destination on whichever drive has that
                                    volume serial number or label now ('btu volume')
        Decisions (mirror/update; --sync-deleted and --empty-source also sync):
        --only-source copy|skip     a file only in the source (default: copy)
        --only-dest auto|delete|keep|copyback
                                    a file only in the destination (auto: a mirror
                                    deletes it, an update keeps it)
        --differ replace|ifnewer|newer|skip
                                    a file both have that differs (default: the
                                    source's replaces it; ifnewer: only when newer;
                                    newer: the newer one wins, either way)
        --empty-source create|skip  an empty folder only in the source
        --empty-dest auto|delete|keep
                                    a folder only in the destination, once empty
        --sync-deleted delete|restore
                                    sync: a file deleted on one side (default:
                                    delete it on the other; restore: copy it back)
        Compare (mirror/update/sync):
        --compare-content | --compare-dates
                                    read files of the same size and compare their
                                    bytes / trust size and modified time (default)
        --time-tolerance SECS       times this far apart count as the same
        --ignore-dst | --no-ignore-dst
                                    times exactly one hour apart count as the same
        --no-fat-tolerance | --fat-tolerance
                                    the 2-second leeway for FAT/exFAT drives (on)
        Copy (mirror/update/sync):
        --no-attributes | --attributes      copies get no read-only/hidden/system
        --copy-created | --no-copy-created  give copies the original's created time
        --copy-permissions | --no-copy-permissions
                                    give copies the original's access list
        --retries N, --retry-wait SECS      try locked files again (default: 0, 5 s)
        --keep-runs N               runs kept in the job's history (default: 50)
        --options SET | none        use the shared options SET (see 'btu options')
                                    instead of the job's own
    job options <name> [the options above]
                                    Show a job's decisions, compare, copy and history
                                    options, or change them (and --dest)
    job new-items <name> <folder> --files on|off --folders on|off
                                    Whether new files / new folders that appear in
                                    the folder (and its subfolders) are taken; off
                                    takes only what is there now
    job know <name> <path>          Take this new file or folder after all
    job list                        Jobs, schedules, next run and when each last ran
    job remove <name>
    job enable <name> | job disable <name>
    options                         Shared option sets: decisions, compare, copy and
                                    history options that several jobs use
    options add <set> [--from JOB] [the options above]
    options set <set> [the options above] | options rename <set> <new>
    options remove <set>            Jobs using it go back to their own options
    history <name> [--last N] [--keep N] [--clear]
                                    Every run of a job: result, start, computer and
                                    user, both drives' serial number and free space,
                                    files changed and unchanged; --keep N keeps the
                                    newest N runs from now on
    volume [PATH]                   Drives with their serial number and label; with a
                                    path, the ways to name its drive
    run <name> | run --due | run --all
                                    Run a job now / every job that is due / all
    destination <name> [--check | --full-check | --delete ID,ID | --reclaim]
                                    A job's destination: reachable, free space, the
                                    backup file(s), every version and the last checks.
                                    --check: everything is there and readable;
                                    --full-check: every byte re-read; --delete:
                                    remove those versions (IDs as listed);
                                    --reclaim: give back the space deleted versions left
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
    service status                  Whether the BTU Windows service is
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

GIT REPOSITORIES (see also 'job add --kind git'):
    git repos [--server DIR] [--github]
                                    The bare repos in a git server folder and/or
                                    the GitHub repos you own (GitHub CLI, 'gh')
    git backup <dest> [--server DIR] [--github] [--no-loose] [--force] [--only NAME,NAME]
                                    One dated folder in <dest>: per repo a zip of the
                                    default branch's latest commit and a bundle of
                                    its whole history (git clone x.bundle restores
                                    it); the server folder's own files and its
                                    loose-backups folder as they are; manifest.csv,
                                    size-report.txt, SHA256SUMS.txt. Repos unchanged
                                    since their last backup in <dest> are skipped
                                    unless --force; --only: just those repos
    git list <dest>                 The backups in <dest>
    git verify <dest | backup folder> [--all] [--quick]
                                    Re-hash a backup against its SHA256SUMS.txt (the
                                    newest in <dest>, or --all); --quick only checks
                                    every file is there
    git sizes --server DIR          Where the space goes in each server repo: largest
                                    files and folders, and the largest in history

CLEAN UP:
    clean [--only ID,ID] [--min-age HOURS] [--top N]
          [--drives C,D] [--min-size SIZE] [--skip PATTERN]...
                                    Show junk in the known places (temp files, crash
                                    dumps, thumbnail, browser, app and shader caches,
                                    Windows Update downloads, old logs, recycle bin)
                                    with sizes. Deletes nothing. --top N lists the
                                    largest files; --drives looks only on those drives;
                                    --min-size leaves smaller files; --skip leaves
                                    files whose name matches (*.iso)
          [--types ID,ID] [--also PATTERN]...
                                    The file-types rule looks everywhere (Windows,
                                    programs, app data too) for: log, etl, evtx, bak,
                                    dmp, tmp (all unless --types names some, or none);
                                    --also adds more (pdb, *.cache)
    clean ... --delete [--yes]      Then delete what was shown. Files in use or changed
                                    since the preview are left alone
    clean --list                    The rules and the folders each one looks in

    --config FILE                   Use this job file instead of config.json next to
                                    btu.exe (or BTU_CONFIG). Settings, run history and
                                    the app log are kept next to the job file

    gui [--api]                     Open the window (also what plain 'btu' does).
                                    --api: let 'btu ctl' drive it (127.0.0.1 only,
                                    with a token written next to the job file)
                                    With the 'always run as administrator' setting
                                    on, it first asks Windows to restart it as
                                    administrator
    --no-elevate                    Never ask to restart as administrator
    open [folder]                   Open a folder (or Home) in a new tab of the open
                                    window, or start the window when none is open.
                                    What Win+E runs once Settings has it open BTU
    window [--at x,y,w,h,max] [folder|page:<name>]
                                    Open another window on a folder (or Home), leaving
                                    the main window's saved tabs alone. What Open in new
                                    window and Ctrl+N run
    recovery-iso <out.iso> [--windows ISO] [--wim FILE] [--exe FILE] [--work DIR]
                                    Make a bootable recovery ISO (UEFI and BIOS): this
                                    PC's Windows RE with btu in it, opening on Restore.
                                    Needs administrator rights. --windows: a Windows
                                    install ISO (or its files) to take the boot files and
                                    Windows RE from instead of this PC; --wim: another
                                    WinPE/WinRE image; --exe: the btu.exe to put on it;
                                    --work: where to change the image (about 4 GB, NTFS)
    recovery [--api]                The recovery window (what the ISO starts)
    ctl <command> [key=value...]    Send a command to a window started with --api,
                                    e.g. 'ctl state', 'ctl tab tab=restore',
                                    'ctl run_job name=Docs', 'ctl wait'. 'ctl help'
                                    lists them. Values are JSON or plain text.
    version                         Print version
    help                            Show this help
";

fn main() -> ExitCode {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    elevate::take_net_drives(&mut args);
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
    let default_place = config.is_none() && std::env::var_os("BTU_CONFIG").is_none();
    let store = Store::new(config);
    applog::set_dir(&store.dir());
    applog::install_panic_hook();
    // Settings used to live in %ProgramData%\BackThatUp: bring them next to
    // the program the first time this one runs.
    if default_place {
        if let Some(m) = store.take_over_from(&Store::old_dir()) {
            applog::log(&m);
        }
    }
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
            let r = gui::run(store.clone(), a.flag("--api"), None);
            applog::log(&match &r {
                Ok(()) => "window closed normally".to_string(),
                Err(e) => format!("window stopped with an error: {e}"),
            });
            r
        }),
        "open" => Args::parse(rest, &[], &[]).and_then(|a| {
            hide_own_console();
            if a.pos.len() > 1 {
                return Err("usage: btu open [folder]".into());
            }
            let folder = a.pos.first().map(|f| f.trim().trim_end_matches('"').to_string()).filter(|f| !f.is_empty());
            // A window is open: it opens the tab and comes to the front.
            match handoff::send(&store.dir(), folder.as_deref()) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => applog::log(&format!("open: couldn't reach the open window: {e}")),
            }
            if !no_elevate && relaunched_as_admin(&store, &given) {
                return Ok(());
            }
            applog::log(&format!("window starting: btu {} (open)", env!("CARGO_PKG_VERSION")));
            let r = gui::run(store.clone(), false, folder);
            applog::log(&match &r {
                Ok(()) => "window closed normally".to_string(),
                Err(e) => format!("window stopped with an error: {e}"),
            });
            r
        }),
        "window" => Args::parse(rest, &["--at"], &[]).and_then(|a| {
            hide_own_console();
            if a.pos.len() > 1 {
                return Err("usage: btu window [--at x,y,width,height,maximized] [folder]".into());
            }
            if !no_elevate && relaunched_as_admin(&store, &given) {
                return Ok(());
            }
            let place = a.pos.first().map(|f| f.trim().trim_end_matches('"').to_string()).filter(|f| !f.is_empty());
            let at = a.opt("--at").and_then(gui::parse_place);
            gui::run_extra(store.clone(), place, at)
        }),
        "ctl" => cmd_ctl(&store, rest),
        "drives" => cmd_drives(),
        "partitions" => cmd_partitions(),
        "vdisk" => Args::parse(rest, &["--copy-to"], &[]).and_then(|a| cmd_vdisk(&a)),
        "scan" => Args::parse(rest, &["--top"], &[]).and_then(|a| cmd_scan(&a)),
        "init" => Args::parse(rest, &["--compression"], &[]).and_then(|a| cmd_init(&a)),
        "backup" => Args::parse(
            rest,
            &["--compression", "--exclude", "--exclude-file", "--max-size", "--vss"],
            &[],
        )
        .and_then(|a| cmd_backup(&a)),
        "partition-backup" => Args::parse(
            rest,
            &["--compression", "--exclude", "--exclude-file", "--max-size", "--piece-mb"],
            &["--all-sectors", "--no-default-excludes", "--full", "--verify", "--split-files"],
        )
        .and_then(|a| cmd_partition_backup(&a)),
        "disks" => cmd_disks(),
        "backups" => Args::parse(rest, &["--version"], &[]).and_then(|a| cmd_backups(&a)),
        "restore-disk" => Args::parse(rest, &["--version", "--disk"], &["--force", "--verify", "--fit"]).and_then(|a| cmd_restore_disk(&a)),
        "mount" => Args::parse(rest, &["--version", "--part", "--trace"], &[]).and_then(|a| cmd_mount(&store, &a)),
        "mount-serve" => Args::parse(rest, &["--record", "--version", "--part", "--trace"], &[]).and_then(|a| {
            hide_own_console();
            let p = a.positional(1, 0, "mount-serve --record R --version N [--part P] <file.btu>")?;
            let rec = a.opt("--record").ok_or("--record is needed")?;
            let v = a.num("--version")?.ok_or("--version is needed")?;
            let part = a.num("--part")?.map(|p: u32| p as usize);
            mount::serve(Path::new(rec), Path::new(&p[0]), v, part, a.opt("--trace").map(Path::new))
        }),
        "unmount" => Args::parse(rest, &[], &[]).and_then(|a| cmd_unmount(&store, &a)),
        "recovery-iso" => Args::parse(rest, &["--windows", "--wim", "--exe", "--work"], &[]).and_then(|a| cmd_recovery_iso(&a)),
        "recovery" => Args::parse(rest, &[], &["--api"]).and_then(|a| {
            hide_own_console();
            applog::log(&format!("recovery window starting: btu {}", env!("CARGO_PKG_VERSION")));
            gui::run_recovery(store.clone(), a.flag("--api"))
        }),
        "mounts" => Args::parse(rest, &[], &[]).map(|_| {
            let all = mount::list(&store);
            if all.is_empty() {
                println!("No backups are mounted.");
            }
            for r in all {
                println!("{}  {} #{}", r.letter, r.file.display(), r.version);
            }
        }),
        "snapshots" => Args::parse(rest, &[], &[]).and_then(|a| cmd_snapshots(&a)),
        "ls" => Args::parse(rest, &[], &[]).and_then(|a| cmd_ls(&a)),
        "restore" => {
            Args::parse(rest, &["--only"], &["--to-partition", "--force", "--verify"]).and_then(|a| cmd_restore(&a))
        }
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
        "options" => cmd_options(&store, rest),
        "history" => cmd_history(&store, rest),
        "volume" => cmd_volume(rest),
        "skip" => cmd_skip(&store, rest),
        "run" => Args::parse(rest, &[], &["--due", "--all", "--progress"]).and_then(|a| cmd_run(&store, &a)),
        "destination" => Args::parse(rest, &["--delete"], &["--check", "--full-check", "--reclaim"])
            .and_then(|a| cmd_destination(&store, &a)),
        "mirror" => Args::parse(
            rest,
            &["--exclude", "--exclude-file", "--max-size"],
            &["--dry-run", "--no-keep-deleted"],
        )
        .and_then(|a| cmd_mirror(&a)),
        "agent" => Args::parse(rest, &[], &[]).and_then(|_| cmd_agent(&store)),
        "git" => cmd_git(rest),
        "service" => cmd_service(&store, rest),
        "clean" => Args::parse(
            rest,
            &["--only", "--min-age", "--top", "--drives", "--min-size", "--skip", "--types", "--also"],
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

/// A partition job source from the command line: a drive, a volume
/// path, `disk:N` (disk number) or `disk:<id>`.
fn partition_source(s: &str) -> Result<String, String> {
    if btu_jobs::vdisk::is_virtual(s) {
        return Ok(s.trim().to_string());
    }
    if let Some(rest) = partitions::parse_disk_source(s) {
        if let Ok(n) = rest.parse::<u32>() {
            let l = partitions::layout(n)
                .ok_or_else(|| format!("disk {n} can't be read (this needs administrator rights)"))?;
            if l.id.is_empty() {
                return Err(format!("disk {n} has no partition table"));
            }
            return Ok(partitions::disk_source(&l.id));
        }
        return Ok(s.trim().to_string());
    }
    partitions::normalize_root(s).ok_or_else(|| format!("{s} is not a partition root or disk (try C:\\ or disk:0)"))
}

fn cmd_vdisk(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 1, r"vdisk <file.vhdx>[\<part>[\<folder>]]")?;
    let v = btu_jobs::vdisk::split(&p[0]).ok_or_else(|| format!("{} is not a .vhd or .vhdx file, or a path in one", p[0]))?;
    if let Some(to) = a.opt("--copy-to") {
        let n = btu_jobs::vdisk::copy_out(&p[0], Path::new(to))?;
        println!("Copied {n} files to {to}");
        return Ok(());
    }
    if v.part.is_none() {
        let (what, layout) = btu_jobs::vdisk::layout(&v.file)?;
        println!("{}: {what}, {} partition table{}", v.file, layout.style, if layout.disk_id.is_empty() { String::new() } else { format!(" {}", layout.disk_id) });
        for part in &layout.parts {
            println!("  {}", btu_jobs::vdisk::part_title(part));
        }
        for n in &layout.notes {
            println!("  note: {n}");
        }
        return Ok(());
    }
    let mut entries = btu_jobs::vdisk::list(&p[0])?;
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    for e in entries {
        let when = btu_core::time::Local::of(e.modified.max(0) as u64)
            .map(|l| format!("{:04}-{:02}-{:02} {:02}:{:02}", l.year, l.month, l.day, l.hour, l.minute))
            .unwrap_or_default();
        if e.dir {
            println!("{when:16}  {:>10}  {}\\", "", e.name);
        } else {
            println!("{when:16}  {:>10}  {}", human_bytes(e.size), e.name);
        }
    }
    Ok(())
}

fn cmd_partition_backup(a: &Args) -> Result<(), String> {
    let usage = "partition-backup <file.btu> <drive|disk:N>... [options]";
    let p = a.positional(2, 64, usage)?;
    let sources = p[1..].iter().map(|s| partition_source(s)).collect::<Result<Vec<_>, _>>()?;
    let all_sectors = a.flag("--all-sectors");
    let compression = a.compression()?.unwrap_or(btu_core::Compression::DEFAULT);
    let mut ignore = a.ignore()?;
    if !a.flag("--no-default-excludes") {
        for r in PARTITION_DEFAULT_EXCLUDES {
            let _ = ignore.add(r);
        }
    }
    let path = PathBuf::from(&p[0]);
    let plan = btu_jobs::diskplan::plan(&sources)?;
    if let Some(on) = btu_jobs::diskplan::holding(&plan, &path) {
        return Err(format!("{} is on {on}, which this backs up", path.display()));
    }
    let mut archive = if a.flag("--split-files") {
        let mb = u64::from(a.num("--piece-mb")?.unwrap_or(0));
        if mb > 0 && mb << 20 < btu_core::split::MIN_PIECE {
            return Err(format!("--piece-mb must be at least {}", btu_core::split::MIN_PIECE >> 20));
        }
        btu_core::archive::Archive::open_for_split_backup(&path, mb << 20)
    } else {
        btu_core::archive::Archive::open_for_backup(&path)
    }
    .map_err(|e| e.to_string())?;
    let leftover = archive.leftover_bytes();
    if leftover > 0 {
        println!("Discarding {} left by an interrupted backup: it can't be used.", human_bytes(leftover));
    }
    let full = a.flag("--full") || !archive.can_add_incremental();
    let t0 = Instant::now();
    let mut status = Status::new();
    let done = runner::back_up_plan(
        &mut archive,
        &plan,
        &|_| Ok(ignore.clone()),
        all_sectors,
        compression,
        full,
        a.flag("--verify").then_some(runner::CHECK_COMPARE),
        &mut |m| status.show(|| m.to_string()),
    );
    status.clear();
    let (v, compared) = match done {
        Ok(d) => d,
        Err(e) => {
            // Leave the file as it was before this backup.
            drop(archive);
            return Err(match btu_core::archive::Archive::discard_unfinished(&path) {
                Ok((_, true)) => format!("{e}; deleted {}: it held no finished backup", path.display()),
                Ok((n, false)) if n > 0 => format!("{e}; removed {} of unfinished data", human_bytes(n)),
                Ok(_) => e,
                Err(c) => format!("{e}; could not clean up {}: {c}", path.display()),
            });
        }
    };
    println!(
        "Backup {} of {} ({}) in {}",
        v.id,
        runner::plan_name(&plan),
        if v.full { "full" } else { "incremental" },
        archive.files_of(v.id)[0].display()
    );
    print_parts(&v);
    println!(
        "  {} of data, {} written  ({:.1}s)",
        human_bytes(v.data_bytes),
        human_bytes(v.added_bytes),
        t0.elapsed().as_secs_f64()
    );
    for e in v.errors.iter().take(20) {
        println!("  note: {e}");
    }
    if let Some(c) = compared {
        if !c.ok() {
            return Err(format!("verify FAILED: {} blocks differ: {}", c.different, c.problems.join("; ")));
        }
        println!("  verified against the source ({})", human_bytes(c.bytes));
        if c.changed > 0 {
            println!("  note: {}", c.changed_note());
        }
    }
    Ok(())
}

fn print_parts(v: &btu_core::archive::Version) {
    use btu_core::archive::PartKind;
    for d in &v.disks {
        println!(
            "  disk {} ({}, {}, {}{}) {}",
            d.number,
            d.style,
            human_bytes(d.size),
            if d.model.is_empty() { "" } else { d.model.as_str() },
            if d.complete { ", whole" } else { "" },
            d.id
        );
    }
    for (i, p) in v.parts.iter().enumerate() {
        let kind = match p.kind {
            PartKind::Volume => p.partition.filesystem.as_str(),
            PartKind::Raw => "raw",
            PartKind::Gap => "disk area",
        };
        let at = match p.partition.disk_number {
            Some(d) => format!("disk {d} at {}", human_bytes(p.partition.offset)),
            None => String::new(),
        };
        println!(
            "  {:>3}  {:<24} {:<10} {:>11}  {:>11} of data  {at}",
            i + 1,
            p.name(),
            kind,
            human_bytes(p.total_bytes),
            human_bytes(p.data_bytes)
        );
    }
}

fn cmd_disks() -> Result<(), String> {
    let nums = partitions::disk_numbers();
    if nums.is_empty() {
        println!("No disks found.");
    }
    for n in nums {
        let d = partitions::disk(n).unwrap_or_default();
        match partitions::layout(n) {
            Some(l) => println!(
                "disk {n}  {:<4} {:>11}  {} partitions  {:<28} disk:{}",
                l.style,
                human_bytes(l.size),
                l.data_entries().len(),
                d.model,
                if l.id.is_empty() { "-" } else { l.id.as_str() }
            ),
            None => println!("disk {n}  {:>16}  {:<28} (needs administrator rights)", human_bytes(d.size), d.model),
        }
    }
    Ok(())
}

fn cmd_backups(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "backups <file.btu> [--version N]")?;
    let archive = btu_core::archive::Archive::open(Path::new(&p[0])).map_err(|e| e.to_string())?;
    let want = a.num("--version")?;
    for v in archive.versions().iter().filter(|v| want.is_none_or(|w| w == v.id)) {
        println!(
            "#{:<4} {}  {:<11}  {} of data, {} added",
            v.id,
            time::format(v.time),
            if v.full { "full" } else { "incremental" },
            human_bytes(v.data_bytes),
            human_bytes(v.added_bytes)
        );
        if want.is_some() || v.parts.len() > 1 {
            print_parts(v);
        }
    }
    Ok(())
}

fn cmd_restore_disk(a: &Args) -> Result<(), String> {
    let usage = "restore-disk <file.btu> <disk number | file.img> [--version N] [--disk ID] [--fit] [--verify] --force";
    let verify = a.flag("--verify");
    let p = a.positional(2, 0, usage)?;
    let file = PathBuf::from(&p[0]);
    let archive = btu_core::archive::Archive::open(&file).map_err(|e| e.to_string())?;
    let v = match a.num("--version")? {
        Some(n) => archive.version(n).map_err(|e| e.to_string())?.clone(),
        None => archive.latest().ok_or("the backup file has no backups yet")?.clone(),
    };
    drop(archive);
    let whole: Vec<_> = v.whole_disks().collect();
    let disk = match a.opt("--disk") {
        Some(id) => whole
            .iter()
            .find(|d| d.id.eq_ignore_ascii_case(id) || d.number.to_string() == id)
            .ok_or_else(|| format!("backup {} holds no whole disk {id}", v.id))?,
        None => match whole.as_slice() {
            [d] => d,
            [] => return Err(format!("backup {} holds no whole disk", v.id)),
            _ => return Err("the backup holds several disks; pick one with --disk".into()),
        },
    };
    let mut status = Status::new();
    let mut say = |m: &str| status.show(|| m.to_string());
    let done = match p[1].parse::<u32>() {
        Ok(n) => {
            if !a.flag("--force") {
                return Err(format!("this erases everything on disk {n}; add --force to go ahead"));
            }
            let layout = if a.flag("--fit") { btu_jobs::newpart::Layout::Fit } else { btu_jobs::newpart::Layout::Original };
            btu_jobs::newpart::restore_whole_disk(&file, v.id, &disk.id, n, &layout, verify, &mut say)?
        }
        Err(_) => btu_jobs::newpart::restore_disk_to_image(&file, v.id, &disk.id, Path::new(&p[1]), verify, &mut say)?,
    };
    status.clear();
    println!("Restored disk {} of backup #{} to {done}{}", disk.number, v.id, if verify { ", verified" } else { "" });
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
        let tag = if s.is_image() {
            if s.vss {
                "  (partition image, shadow copy)"
            } else {
                "  (partition image)"
            }
        } else if s.is_partition() {
            if s.vss {
                "  (partition files, shadow copy)"
            } else {
                "  (partition files)"
            }
        } else if s.vss {
            "  (shadow copy)"
        } else {
            ""
        };
        let count = match &s.image {
            Some(img) => format!("{} blk", img.block_count()),
            None => s.files.to_string(),
        };
        println!(
            "{:<12}  {:<19}  {:>8}  {:>11}  {:>6}  {}{}",
            &id[..12],
            time::format(s.time),
            count,
            human_bytes(s.bytes),
            s.errors.len(),
            s.source,
            tag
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
    let (id, snap) = repo.find_snapshot(&p[1]).map_err(|e| e.to_string())?;
    if let Some(img) = &snap.image {
        println!("Raw partition image {} ({})", &id[..12], snap.source);
        if let Some(pi) = &snap.partition {
            println!(
                "  Partition: {} {} ({}, block size {})",
                pi.mount,
                if pi.label.is_empty() { "(no label)" } else { &pi.label },
                if pi.filesystem.is_empty() { "?" } else { &pi.filesystem },
                human_bytes(u64::from(img.block_size))
            );
            if let Some(d) = pi.disk_number {
                println!(
                    "  Layout:    Disk {d}, Part {}, style {}",
                    pi.partition_number.map_or("?".into(), |n| n.to_string()),
                    pi.style.to_uppercase()
                );
            }
        }
        println!(
            "  Size:      {} ({} stored blocks, {} unallocated skipped, {} excluded, {} zero skipped)",
            human_bytes(img.total_bytes),
            img.block_count(),
            human_bytes(img.unallocated_bytes),
            human_bytes(img.excluded_bytes),
            human_bytes(img.zero_bytes)
        );
        if !img.container.is_empty() {
            println!(
                "  File:      {} ({})",
                repo.image_path(&img.container).map_err(|e| e.to_string())?.display(),
                human_bytes(img.stored_bytes)
            );
        }
        return Ok(());
    }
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

fn cmd_recovery_iso(a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "recovery-iso <out.iso> [--windows ISO] [--wim FILE] [--exe FILE] [--work DIR]")?;
    if !elevate::is_elevated() {
        return Err("making a recovery ISO needs administrator rights (DISM changes a copy of the recovery image)".into());
    }
    let exe = match a.opt("--exe") {
        Some(e) => PathBuf::from(e),
        None => std::env::current_exe().map_err(|e| e.to_string())?,
    };
    let o = btu_recovery::Options {
        out: PathBuf::from(&p[0]),
        exe,
        wim: a.opt("--wim").map(PathBuf::from),
        windows: a.opt("--windows").map(PathBuf::from),
        work: a.opt("--work").map(PathBuf::from),
    };
    let started = std::time::Instant::now();
    let mut last = String::new();
    btu_recovery::build(&o, &mut |m| {
        // One line per step; percentages overwrite each other.
        let step = m.split(':').next().unwrap_or(m).to_string();
        if step != last {
            if !last.is_empty() {
                println!();
            }
            last = step;
        }
        print!("\r{m}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    })?;
    let size = std::fs::metadata(&o.out).map(|m| m.len()).unwrap_or(0);
    println!("\nWrote {} ({}) in {:.0?}", o.out.display(), btu_scan::human_bytes(size), started.elapsed());
    Ok(())
}

fn cmd_restore(a: &Args) -> Result<(), String> {
    let p = a.positional(
        3,
        0,
        "restore <repo> <snapshot> <target> [--only path] [--to-partition --force] [--verify]",
    )?;
    let verify = a.flag("--verify");
    let checked = if verify { ", verified" } else { "" };
    let repo = open_repo(&p[0])?;
    let (id, snap) = repo.find_snapshot(&p[1]).map_err(|e| e.to_string())?;
    let target = PathBuf::from(&p[2]);
    let t0 = Instant::now();
    let mut status = Status::new();

    if snap.is_image() {
        if a.opt("--only").is_some() {
            return Err("--only is for file snapshots; raw partition images are restored whole".into());
        }
        if a.flag("--to-partition") {
            let st = partition::restore_image_to_volume(
                &repo,
                &snap,
                &p[2],
                a.flag("--force"),
                verify,
                &mut |s| {
                    status.show(|| {
                        if s.verify_total > 0 {
                            return btu_jobs::newpart::image_verify_line(s);
                        }
                        format!(
                            "writing {} / {} ({} blocks)",
                            human_bytes(s.bytes_written),
                            human_bytes(if s.to_write > 0 { s.to_write } else { s.total_bytes }),
                            s.blocks
                        )
                    })
                },
            )
            .map_err(|e| e.to_string())?;
            status.clear();
            println!(
                "Restored partition image {} directly to {}: {} ({} blocks){checked} in {:.1}s",
                &id[..12],
                p[2],
                human_bytes(st.total_bytes),
                st.blocks,
                t0.elapsed().as_secs_f64()
            );
            return Ok(());
        }
        let (out_path, st) = partition::restore_image_to_file(&repo, &snap, &target, verify, &mut |s| {
            status.show(|| {
                if s.verify_total > 0 {
                    return btu_jobs::newpart::image_verify_line(s);
                }
                format!(
                    "{} blocks ({} data) of {}",
                    s.blocks,
                    human_bytes(s.bytes_written),
                    human_bytes(s.total_bytes)
                )
            })
        })
        .map_err(|e| e.to_string())?;
        status.clear();
        println!(
            "Restored partition image {} to {}: {} ({} blocks written){checked} in {:.1}s",
            &id[..12],
            out_path.display(),
            human_bytes(st.total_bytes),
            st.blocks,
            t0.elapsed().as_secs_f64()
        );
        return Ok(());
    }
    if a.flag("--to-partition") {
        return Err("--to-partition is for raw partition image snapshots".into());
    }

    let st = restore::restore(&repo, &snap, &target, a.opt("--only"), verify, &mut |s, cur| {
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
    if verify {
        println!("Verified {} of {} files", st.verified, st.files);
    }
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
        status.show(|| format!("checking {done} of {total}"))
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
    if r.images > 0 || r.unreferenced_images > 0 {
        println!("{} image files referenced, {} unused", r.images, r.unreferenced_images);
    }
    for name in &r.missing_images {
        println!("  missing image file: {name}");
    }
    for (name, why) in &r.damaged_images {
        println!("  damaged image file {name}: {why}");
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
            r.missing.len() + r.missing_images.len(),
            r.damaged.len() + r.damaged_images.len(),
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

fn cmd_partitions() -> Result<(), String> {
    let parts = partitions::list();
    if parts.is_empty() {
        println!("No local partitions found.");
        return Ok(());
    }
    println!(
        "{:<5} {:<14} {:<5} {:<6} {:>11} {:>11} {:<4}  Label",
        "Drive", "Disk / Part", "Style", "FS", "Size", "Free", "VSS"
    );
    for p in parts {
        let loc = match (p.disk_number, p.partition_number) {
            (Some(d), Some(n)) => format!("Disk {d}, Part {n}"),
            (Some(d), None) => format!("Disk {d}"),
            _ => "-".into(),
        };
        let free = p.free.map_or("-".into(), human_bytes);
        let mut label = match (p.label.is_empty(), p.is_system) {
            (true, true) => "[System]".to_string(),
            (false, true) => format!("{} [System]", p.label),
            (true, false) => String::new(),
            (false, false) => p.label.clone(),
        };
        if p.role != partitions::Role::Data {
            label = format!("{} [{}]", label, p.role.label()).trim_start().to_string();
        }
        if !p.lettered() {
            label = format!("{label}  {}", p.root).trim_start().to_string();
        }
        println!(
            "{:<5} {:<14} {:<5} {:<6} {:>11} {:>11} {:<4}  {}",
            if p.lettered() { p.root.as_str() } else { "-" },
            loc,
            p.style.label(),
            if p.filesystem.is_empty() { "-" } else { &p.filesystem },
            human_bytes(p.size),
            free,
            if p.vss_supported { "yes" } else { "no" },
            label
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
    a.positional(
        0,
        0,
        "clean [--only ID,ID] [--min-age HOURS] [--top N] [--drives C,D] [--min-size SIZE] [--skip PATTERN] [--types ID,ID] [--also PATTERN] [--delete [--yes]]",
    )?;
    // The file types the "file-types" rule looks for: all, or the ones named.
    let mut types_off: Vec<String> = Vec::new();
    let named: Vec<String> = a
        .opts_all("--types")
        .flat_map(|v| v.split([',', ' ']))
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if !named.is_empty() {
        for n in &named {
            if n != "none" && !btu_clean::FILE_TYPES.iter().any(|t| t.id == n) {
                let ids: Vec<&str> = btu_clean::FILE_TYPES.iter().map(|t| t.id).collect();
                return Err(format!("no file type '{n}' (there are: {}, or none)", ids.join(", ")));
            }
        }
        types_off = btu_clean::FILE_TYPES
            .iter()
            .filter(|t| !named.iter().any(|n| n == t.id))
            .map(|t| t.id.to_string())
            .collect();
    }
    let also: Vec<String> = a.opts_all("--also").flat_map(|v| v.split(',')).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    for p in &also {
        btu_clean::check_type_pattern(p).map_err(|e| format!("--also {e}"))?;
    }
    let mut rules = btu_clean::known_rules_with(&btu_clean::type_patterns(&types_off, &also));
    if a.flag("--list") {
        for r in &rules {
            println!("{:<21} {}  ({})", r.id, r.name, r.about);
            for l in &r.locations {
                let names = if l.names.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", l.names.join(", "))
                };
                println!("{:<21}   {}{names}", "", l.pattern.display());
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
    let mut opts = btu_clean::Options::default();
    for d in a.opts_all("--drives").flat_map(|v| v.split([',', ' '])) {
        let d = d.trim().trim_end_matches(['\\', ':']);
        if d.is_empty() {
            continue;
        }
        match d.chars().next() {
            Some(c) if d.len() == 1 && c.is_ascii_alphabetic() => opts.drives.push(c.to_ascii_uppercase()),
            _ => return Err(format!("--drives takes drive letters such as C,D, not '{d}'")),
        }
    }
    if let Some(v) = a.opt("--min-size") {
        opts.min_size = btu_core::ignore::parse_size(v)
            .ok_or_else(|| format!("--min-size: '{v}' is not a size (such as 100K or 5M)"))?;
    }
    opts.skip = a.opts_all("--skip").map(str::to_string).collect();

    let cancel = std::sync::atomic::AtomicBool::new(false);
    let mut st = Status::new();
    let p = btu_clean::preview_with(&rules, &opts, &mut |m| st.show(|| m), &cancel);
    st.clear();
    println!("{:<21} {:>9} {:>11}  What", "Rule", "Files", "Size");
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
        if g.filtered > 0 {
            note.push_str(&format!(
                "; {} left by the options ({})",
                g.filtered,
                human_bytes(g.filtered_bytes)
            ));
        }
        if g.unreadable > 0 {
            note.push_str(&format!("; {} unreadable", g.unreadable));
        }
        println!(
            "{:<21} {:>9} {:>11}  {}{note}",
            g.id,
            g.files.len(),
            human_bytes(g.bytes),
            g.name
        );
        for e in &g.refused {
            println!("{:<21}   refused: {e}", "");
        }
        for i in g.largest(top) {
            println!("{:<21}   {:>11}  {}", "", human_bytes(i.size), btu_clean::display(&i.path));
        }
    }
    println!(
        "{:<21} {:>9} {:>11}",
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
        println!("{id:<21} {n:>9} {:>11}  deleted", human_bytes(*bytes));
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
    let unit = if snap.is_image() { "blocks" } else { "files" };
    let r = testrestore::test_restore(
        &repo,
        &snap,
        sample,
        scratch.as_deref(),
        a.flag("--keep"),
        &mut |i, n, cur| status.show(|| format!("{} {i} of {n}  {cur}", if snap.is_image() { "block" } else { "file" })),
    )
    .map_err(|e| e.to_string())?;
    status.clear();
    println!(
        "Test restore of snapshot {} ({}): {} {unit}, {} in {:.1}s",
        &id[..12],
        snap.source,
        r.checked,
        human_bytes(r.bytes),
        t0.elapsed().as_secs_f64()
    );
    if snap.is_image() {
        println!("  {} verified against BLAKE3 hashes", r.identical);
    } else {
        println!("  {} identical to the original", r.identical);
    }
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
        Err(format!("test restore: {} {unit} FAILED", r.failures.len()))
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
    if r.images_removed > 0 {
        println!(
            "{} {} unused image files",
            if dry { "Would remove" } else { "Removed" },
            r.images_removed
        );
    }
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

fn cmd_git(rest: &[String]) -> Result<(), String> {
    const USE: &str = "usage: btu git repos|backup|list|verify|sizes ... (see 'btu help')";
    let (sub, rest) = rest.split_first().ok_or(USE)?;
    match sub.as_str() {
        "repos" => {
            let a = Args::parse(rest, &["--server"], &["--github"])?;
            a.positional(0, 0, "git repos [--server DIR] [--github]")?;
            if a.opt("--server").is_none() && !a.flag("--github") {
                return Err("name a git server folder (--server DIR), --github, or both".into());
            }
            if let Some(dir) = a.opt("--server") {
                let repos = btu_git::server_repos(Path::new(dir))?;
                println!("Git server: {dir}");
                for r in &repos {
                    match &r.head {
                        Some(h) => println!(
                            "  {:<28} {:>10}  {}@{}  {}  {} refs",
                            r.name,
                            btu_git::fmt_size(r.bytes),
                            h.branch,
                            h.short,
                            h.date.get(..16).unwrap_or(&h.date),
                            h.refs
                        ),
                        None => println!("  {:<28} {:>10}  (empty)", r.name, btu_git::fmt_size(r.bytes)),
                    }
                }
                let total: u64 = repos.iter().map(|r| r.bytes).sum();
                println!("  {} repos, {} on disk", repos.len(), btu_git::fmt_size(total));
            }
            if a.flag("--github") {
                let repos = btu_git::github_repos()?;
                println!("GitHub");
                for r in &repos {
                    println!(
                        "  {:<40} {:>10}  {:<7}  last push {}",
                        r.full_name,
                        btu_git::fmt_size(r.bytes),
                        if r.private { "private" } else { "public" },
                        r.pushed_at
                    );
                }
                let total: u64 = repos.iter().map(|r| r.bytes).sum();
                println!("  {} repos, about {} (GitHub's estimate)", repos.len(), btu_git::fmt_size(total));
            }
            Ok(())
        }
        "backup" => {
            let a = Args::parse(rest, &["--server", "--only"], &["--github", "--no-loose", "--force"])?;
            let p = a.positional(1, 0, "git backup <dest> [--server DIR] [--github] [--no-loose] [--force]")?;
            let plan = btu_git::Plan {
                server: a.opt("--server").map(PathBuf::from),
                github: a.flag("--github"),
                loose: !a.flag("--no-loose"),
                force: a.flag("--force"),
                only: a
                    .opts_all("--only")
                    .flat_map(|o| o.split(',').map(|s| s.trim().to_string()).collect::<Vec<_>>())
                    .filter(|s| !s.is_empty())
                    .collect(),
            };
            if plan.server.is_none() && !plan.github {
                return Err("name a git server folder (--server DIR), --github, or both".into());
            }
            let o = btu_git::backup(Path::new(&p[0]), &plan, &mut |s| println!("  {s}"))?;
            println!();
            for r in o.rows.iter().filter(|r| r.status != "UNCHANGED") {
                println!(
                    "  {:<9} {:<13} {:<36} {}@{}  {} files, {} refs",
                    r.status,
                    r.source,
                    r.repo,
                    r.branch,
                    r.commit.get(..7).unwrap_or(&r.commit),
                    r.files,
                    r.refs
                );
            }
            println!("{}", o.summary());
            if o.failures().is_empty() { Ok(()) } else { Err("the backup did not finish cleanly (see above)".into()) }
        }
        "list" => {
            let a = Args::parse(rest, &[], &[])?;
            let p = a.positional(1, 0, "git list <dest>")?;
            let sets = btu_git::sets(Path::new(&p[0]));
            if sets.is_empty() {
                println!("No git backups in {}", p[0]);
            }
            for s in &sets {
                println!(
                    "  {}  {:>10}  {} files  {} copied, {} unchanged{}",
                    s.name,
                    btu_git::fmt_size(s.bytes),
                    s.files,
                    s.copied,
                    s.unchanged,
                    if s.failed > 0 { format!(", {} FAILED", s.failed) } else { String::new() }
                );
            }
            Ok(())
        }
        "verify" => {
            let a = Args::parse(rest, &[], &["--all", "--quick"])?;
            let p = a.positional(1, 0, "git verify <dest | backup folder> [--all] [--quick]")?;
            let given = Path::new(&p[0]);
            let folders: Vec<PathBuf> = if given.join("SHA256SUMS.txt").is_file() {
                vec![given.to_path_buf()]
            } else {
                let sets = btu_git::sets(given);
                if sets.is_empty() {
                    return Err(format!("no git backups in {}", given.display()));
                }
                if a.flag("--all") {
                    sets.into_iter().map(|s| s.path).collect()
                } else {
                    sets.into_iter().last().map(|s| s.path).into_iter().collect()
                }
            };
            let mut bad = 0;
            for f in &folders {
                let mut last = Instant::now();
                let r = btu_git::check_set(f, !a.flag("--quick"), &mut |m| {
                    if last.elapsed() > Duration::from_millis(500) {
                        eprint!("\r  {:<100}", m.chars().take(100).collect::<String>());
                        last = Instant::now();
                    }
                });
                eprint!("\r{:<104}\r", "");
                match r {
                    Ok(w) => println!("OK      {}: {w}", f.display()),
                    Err(e) => {
                        bad += 1;
                        println!("FAILED  {}: {e}", f.display());
                    }
                }
            }
            if bad == 0 { Ok(()) } else { Err(format!("{bad} of {} backups failed the check", folders.len())) }
        }
        "sizes" => {
            let a = Args::parse(rest, &["--server"], &[])?;
            a.positional(0, 0, "git sizes --server DIR")?;
            let dir = a.opt("--server").ok_or("--server DIR is needed")?;
            let mut reports = Vec::new();
            for r in btu_git::server_repos(Path::new(dir))? {
                let (Some(h), Some(g)) = (&r.head, &r.git_dir) else { continue };
                let rep = btu_git::size::report(&r.name, g, &h.branch, 10);
                for l in btu_git::size::lines(&rep) {
                    println!("{l}");
                }
                reports.push(rep);
            }
            println!("  Largest files across all repos (latest commits)");
            for (b, w) in btu_git::size::top_files(&reports, 10) {
                println!("      {:>10}  {w}", btu_git::fmt_size(b));
            }
            println!();
            println!("  Most space in history across all repos (these make the bundles big)");
            for (b, w) in btu_git::size::top_history(&reports, 10) {
                println!("      {:>10}  {w}", btu_git::fmt_size(b));
            }
            Ok(())
        }
        _ => Err(USE.into()),
    }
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
                    "--compression",
                    "--full-every",
                    "--piece-mb",
                    "--vss",
                    "--skip",
                    "--skip-type",
                    "--undo-days",
                    "--conflict",
                    OPTION_VALUES[0], OPTION_VALUES[1], OPTION_VALUES[2], OPTION_VALUES[3], OPTION_VALUES[4],
                    OPTION_VALUES[5], OPTION_VALUES[6], OPTION_VALUES[7], OPTION_VALUES[8], OPTION_VALUES[9],
                    OPTION_VALUES[10],
                ],
                &[
                    OPTION_FLAGS[0], OPTION_FLAGS[1], OPTION_FLAGS[2], OPTION_FLAGS[3], OPTION_FLAGS[4],
                    OPTION_FLAGS[5], OPTION_FLAGS[6], OPTION_FLAGS[7], OPTION_FLAGS[8], OPTION_FLAGS[9],
                    OPTION_FLAGS[10], OPTION_FLAGS[11],
                    "--watch",
                    "--verify",
                    "--no-compare",
                    "--all-sectors",
                    "--split-files",
                    "--no-default-excludes",
                    "--no-keep-deleted",
                    "--no-catch-up",
                    "--skip-on-battery",
                    "--no-shared-skip",
                    "--check-copies",
                    "--no-loose",
                ],
            )?;
            let p = a.positional(
                1,
                0,
                "job add <name> --kind K --source DIR --dest D [options]",
            )?;
            let kind = a.opt("--kind").ok_or(
                "--kind is required (versioned, folders, mirror, update, sync, partition or git)",
            )?;
            let kind = btu_jobs::Kind::parse(kind).ok_or_else(|| {
                format!(
                    "unknown kind '{kind}' (versioned, folders, mirror, update, sync, partition or git)"
                )
            })?;
            let full_every: u32 = match a.opt("--full-every") {
                None => 0,
                Some(n) => n.parse().map_err(|_| format!("--full-every wants a number, not '{n}'"))?,
            };
            let compression = a.compression()?;
            let conflict = match a.opt("--conflict") {
                None => btu_jobs::Conflict::default(),
                Some(c) => btu_jobs::Conflict::parse(c).ok_or_else(|| {
                    format!("unknown --conflict '{c}' (keepboth, newer, source, destination or skip)")
                })?,
            };
            let abs = |s: &str| {
                std::path::absolute(s)
                    .map(|p| p.to_string_lossy().into_owned())
                    .map_err(|e| format!("{s}: {e}"))
            };
            let sources = a
                .opts_all("--source")
                .map(|s| {
                    if kind == btu_jobs::Kind::Partition {
                        Ok(partitions::normalize_root(s).unwrap_or_else(|| s.to_string()))
                    } else if kind == btu_jobs::Kind::Git && btu_git::is_github(s) {
                        Ok(btu_git::GITHUB.to_string())
                    } else {
                        abs(s)
                    }
                })
                .collect::<Result<Vec<_>, String>>()?;
            let dest = a.opt("--dest").ok_or("--dest is required")?;
            let dest = if btu_jobs::volume::is_named(dest) { dest.trim().to_string() } else { abs(dest)? };
            let (exclude, max_size) = a.exclude_rules()?;
            let mut exclude: Vec<String> = exclude
                .into_iter()
                .filter(|r| !r.trim().is_empty() && !r.trim().starts_with('#'))
                .collect();
            if kind == btu_jobs::Kind::Partition && !a.flag("--no-default-excludes") {
                for r in PARTITION_DEFAULT_EXCLUDES {
                    if !exclude.iter().any(|e| e.eq_ignore_ascii_case(r)) {
                        exclude.push(r.to_string());
                    }
                }
            }
            let vss = if kind == btu_jobs::Kind::Partition {
                match a.opt("--vss") {
                    None => btu_jobs::Vss::Require,
                    Some(_) => vss_mode(&a)?,
                }
            } else {
                vss_mode(&a)?
            };
            let mut options = btu_jobs::Options::default();
            apply_options(&a, &mut options)?;
            let mut job = Job {
                options,
                shared_options: None,
                new_items: Vec::new(),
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
                compare_source: !a.flag("--no-compare"),
                full_verify_days: a.num("--full-verify-days")?.unwrap_or(0),
                compression: if kind.checked() { compression } else { None },
                full_every: if kind == btu_jobs::Kind::Partition { full_every } else { 0 },
                image_all_sectors: kind == btu_jobs::Kind::Partition && a.flag("--all-sectors"),
                split_files: kind == btu_jobs::Kind::Partition && a.flag("--split-files"),
                piece_mb: if kind == btu_jobs::Kind::Partition && a.flag("--split-files") {
                    a.num("--piece-mb")?.unwrap_or(0)
                } else {
                    0
                },
                vss,
                enabled: true,
                catch_up: !a.flag("--no-catch-up"),
                skip_on_battery: a.flag("--skip-on-battery"),
                shared_skip: !a.flag("--no-shared-skip"),
                hyperv: false,
                git_loose: !a.flag("--no-loose"),
                undo_days: a.num("--undo-days")?.unwrap_or(0),
                conflict,
                check_copies: a.flag("--check-copies"),
            };
            let mut cfg = store.load()?;
            use_options(&a, &cfg, &mut job)?;
            job.validate()?;
            if cfg
                .jobs
                .iter()
                .any(|j| j.name.eq_ignore_ascii_case(&job.name))
            {
                return Err(format!("there is already a job called '{}'", job.name));
            }
            cfg.check_destination(&job, None)?;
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
                if let Some(d) = btu_jobs::volume::describe(&j.destination) {
                    println!("    destination drive: {d}");
                }
                if let Some(set) = &j.shared_options {
                    println!("    options: the shared set '{set}'");
                }
                for n in &j.new_items {
                    println!("    new items in {}: {}", n.folder, new_items_words(n.files, n.folders));
                }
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
                if j.kind == btu_jobs::Kind::Partition {
                    println!("    backup file: {}", j.backup_file().display());
                    match j.full_every {
                        0 => println!("    full backup: first only, then incremental"),
                        n => println!("    full backup: every {n} backups"),
                    }
                    if j.image_all_sectors {
                        println!("    free space: included");
                    }
                    match (j.split_files, j.piece_mb) {
                        (false, _) => println!("    files: all backups in one file"),
                        (true, 0) => println!("    files: one per backup"),
                        (true, n) => println!("    files: one per backup, in pieces of at most {n} MB"),
                    }
                }
                if j.kind == btu_jobs::Kind::Git && j.sources.iter().any(|s| !btu_git::is_github(s)) {
                    println!(
                        "    loose-backups folder: {}",
                        if j.git_loose { "copied" } else { "left out" }
                    );
                }
                if let Some(c) = j.compression {
                    println!("    compression: {}", c.as_str());
                }
                if j.kind.checked() && j.vss != btu_jobs::Vss::Auto {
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
        "options" => {
            let mut values: Vec<&str> = OPTION_VALUES.to_vec();
            values.extend(["--dest", "--conflict"]);
            let a = Args::parse(rest, &values, &OPTION_FLAGS)?;
            let p = a.positional(1, 0, "job options <name> [options]")?;
            let mut cfg = store.load()?;
            let i = job_index(&cfg, &p[0])?;
            let mut job = cfg.jobs[i].clone();
            let mut changed = apply_options(&a, &mut job.options)?;
            changed |= use_options(&a, &cfg, &mut job)?;
            if let Some(d) = a.opt("--dest") {
                job.destination = if btu_jobs::volume::is_named(d) {
                    d.trim().to_string()
                } else {
                    std::path::absolute(d).map_err(|e| format!("{d}: {e}"))?.to_string_lossy().into_owned()
                };
                changed = true;
            }
            if let Some(c) = a.opt("--conflict") {
                job.conflict = btu_jobs::Conflict::parse(c).ok_or_else(|| format!("unknown --conflict '{c}'"))?;
                changed = true;
            }
            if changed {
                job.validate()?;
                let old = cfg.jobs[i].name.clone();
                cfg.check_destination(&job, Some(old.as_str()))?;
                cfg.jobs[i] = job.clone();
                store.save(&cfg)?;
                let keep = job.options_in(&cfg).keep_runs;
                store.trim_runs(&job.name, keep as usize)?;
                println!("Saved job '{}'", job.name);
            }
            println!("{} -> {}", job.sources.join(", "), job.destination);
            if let Some(d) = btu_jobs::volume::describe(&job.destination) {
                println!("destination drive: {d}");
            }
            if job.kind == btu_jobs::Kind::Sync {
                println!("changed on both sides: {}", job.conflict.words());
            }
            match &job.shared_options {
                Some(n) => println!("options: the shared set '{n}'"),
                None => println!("options: the job's own"),
            }
            print_options(&job.options_in(&cfg));
            Ok(())
        }
        "new-items" => {
            let a = Args::parse(rest, &["--files", "--folders"], &[])?;
            let p = a.positional(2, 0, "job new-items <name> <folder> --files on|off --folders on|off")?;
            let mut cfg = store.load()?;
            let i = job_index(&cfg, &p[0])?;
            let folder = std::path::absolute(&p[1]).map_err(|e| format!("{}: {e}", p[1]))?.to_string_lossy().into_owned();
            let (now_files, now_folders, _) = btu_jobs::options::new_items_state(&cfg.jobs[i].new_items, &folder);
            let onoff = |name: &str, cur: bool| -> Result<bool, String> {
                match a.opt(name) {
                    None => Ok(cur),
                    Some("on") => Ok(true),
                    Some("off") => Ok(false),
                    Some(o) => Err(format!("{name} is on or off, not '{o}'")),
                }
            };
            let (files, folders) = (onoff("--files", now_files)?, onoff("--folders", now_folders)?);
            let mut job = cfg.jobs[i].clone();
            btu_jobs::options::set_new_items(&mut job.new_items, &folder, files, folders)?;
            job.validate()?;
            cfg.jobs[i] = job;
            store.save(&cfg)?;
            println!("{folder}: {}", new_items_words(files, folders));
            Ok(())
        }
        "know" => {
            let a = Args::parse(rest, &[], &[])?;
            let p = a.positional(2, 0, "job know <name> <path>")?;
            let mut cfg = store.load()?;
            let i = job_index(&cfg, &p[0])?;
            let path = std::path::absolute(&p[1]).map_err(|e| format!("{}: {e}", p[1]))?.to_string_lossy().into_owned();
            btu_jobs::options::know(&mut cfg.jobs[i].new_items, &path);
            store.save(&cfg)?;
            println!("{path} is taken");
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
                    store.trim_runs(&j.name, 0)?;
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

/// Options that take a value, shared by `job add`, `job options` and
/// `options add|set`.
const OPTION_VALUES: [&str; 11] = [
    "--only-source",
    "--only-dest",
    "--differ",
    "--empty-source",
    "--empty-dest",
    "--sync-deleted",
    "--time-tolerance",
    "--retries",
    "--retry-wait",
    "--keep-runs",
    "--options",
];

/// Their on/off switches.
const OPTION_FLAGS: [&str; 12] = [
    "--compare-content",
    "--compare-dates",
    "--ignore-dst",
    "--no-ignore-dst",
    "--no-fat-tolerance",
    "--fat-tolerance",
    "--no-attributes",
    "--attributes",
    "--copy-created",
    "--no-copy-created",
    "--copy-permissions",
    "--no-copy-permissions",
];

/// Set what the command line names in `o`. True if anything was given.
fn apply_options(a: &Args, o: &mut btu_jobs::Options) -> Result<bool, String> {
    use btu_jobs::options::{Differ, EmptyDest, EmptySource, OnlyDest, OnlySource, SyncDeleted};
    let mut any = false;
    macro_rules! pick {
        ($flag:literal, $ty:ty, $field:expr) => {
            if let Some(v) = a.opt($flag) {
                $field = <$ty>::parse(v).ok_or_else(|| format!("{} is {}, not '{v}'", $flag, <$ty>::names()))?;
                any = true;
            }
        };
    }
    pick!("--only-source", OnlySource, o.decisions.only_source);
    pick!("--only-dest", OnlyDest, o.decisions.only_dest);
    pick!("--differ", Differ, o.decisions.differ);
    pick!("--empty-source", EmptySource, o.decisions.empty_source);
    pick!("--empty-dest", EmptyDest, o.decisions.empty_dest);
    pick!("--sync-deleted", SyncDeleted, o.decisions.sync_deleted);
    for (on, off, field) in [
        ("--compare-content", "--compare-dates", &mut o.compare.content),
        ("--ignore-dst", "--no-ignore-dst", &mut o.compare.ignore_dst),
        ("--fat-tolerance", "--no-fat-tolerance", &mut o.compare.fat),
        ("--attributes", "--no-attributes", &mut o.copy.attributes),
        ("--copy-created", "--no-copy-created", &mut o.copy.created),
        ("--copy-permissions", "--no-copy-permissions", &mut o.copy.permissions),
    ] {
        if a.flag(on) && a.flag(off) {
            return Err(format!("{on} and {off} together"));
        }
        if a.flag(on) || a.flag(off) {
            *field = a.flag(on);
            any = true;
        }
    }
    for (flag, field) in [
        ("--time-tolerance", &mut o.compare.tolerance_secs),
        ("--retries", &mut o.copy.retries),
        ("--retry-wait", &mut o.copy.retry_wait),
        ("--keep-runs", &mut o.keep_runs),
    ] {
        if let Some(n) = a.num(flag)? {
            *field = n;
            any = true;
        }
    }
    Ok(any)
}

/// `--options SET|none`: use a shared set, or the job's own. True if given.
fn use_options(a: &Args, cfg: &btu_jobs::Config, job: &mut Job) -> Result<bool, String> {
    let Some(set) = a.opt("--options") else { return Ok(false) };
    if set.eq_ignore_ascii_case("none") {
        job.shared_options = None;
    } else {
        let s = cfg
            .shared
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(set))
            .ok_or_else(|| format!("no shared options called '{set}' (see 'btu options')"))?;
        job.shared_options = Some(s.name.clone());
    }
    Ok(true)
}

fn job_index(cfg: &btu_jobs::Config, name: &str) -> Result<usize, String> {
    cfg.jobs
        .iter()
        .position(|j| j.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("no job called '{name}'"))
}

fn new_items_words(files: bool, folders: bool) -> &'static str {
    match (files, folders) {
        (true, true) => "new files and folders are taken",
        (false, true) => "new files are left out, new folders taken",
        (true, false) => "new folders are left out, new files taken",
        (false, false) => "new files and folders are left out",
    }
}

fn print_options(o: &btu_jobs::Options) {
    let d = &o.decisions;
    println!("decisions:");
    println!("    only in the source: {}", d.only_source.words());
    println!("    only in the destination: {}", d.only_dest.words());
    println!("    on both, different: {}", d.differ.words());
    println!("    empty folder only in the source: {}", d.empty_source.words());
    println!("    folder only in the destination: {}", d.empty_dest.words());
    println!("    sync, deleted on one side: {}", d.sync_deleted.words());
    let c = &o.compare;
    println!("compare:");
    println!(
        "    {}",
        if c.content { "by content (files of the same size are read)" } else { "by size and modified time" }
    );
    if c.tolerance_secs > 0 {
        println!("    times up to {} s apart count as the same", c.tolerance_secs);
    }
    if c.ignore_dst {
        println!("    times exactly an hour apart count as the same");
    }
    if !c.fat {
        println!("    no 2-second leeway for FAT drives");
    }
    let k = &o.copy;
    println!("copy:");
    println!("    attributes: {}", if k.attributes { "kept" } else { "dropped" });
    println!("    created time: {}", if k.created { "kept" } else { "when copied" });
    println!("    permissions: {}", if k.permissions { "copied" } else { "inherited from the destination" });
    match k.retries {
        0 => println!("    locked files: not retried"),
        n => println!("    locked files: tried {n} more times, {} s apart", k.retry_wait),
    }
    println!("history: the last {} runs", o.keep_runs);
}

/// `btu options ...`: the shared option sets.
fn cmd_options(store: &Store, rest: &[String]) -> Result<(), String> {
    let mut cfg = store.load()?;
    let Some((sub, rest)) = rest.split_first() else {
        if cfg.shared.is_empty() {
            println!("No shared options yet. Make a set with 'btu options add <set> [--from JOB]'.");
        }
        for s in &cfg.shared {
            let users: Vec<&str> = cfg
                .jobs
                .iter()
                .filter(|j| j.shared_options.as_deref() == Some(s.name.as_str()))
                .map(|j| j.name.as_str())
                .collect();
            println!(
                "{}  (used by {})",
                s.name,
                if users.is_empty() { "no job".to_string() } else { users.join(", ") }
            );
            print_options(&s.options);
            println!();
        }
        return Ok(());
    };
    let find = |cfg: &btu_jobs::Config, n: &str| {
        cfg.shared
            .iter()
            .position(|s| s.name.eq_ignore_ascii_case(n))
            .ok_or_else(|| format!("no shared options called '{n}'"))
    };
    match sub.as_str() {
        "add" | "set" => {
            let mut values: Vec<&str> = OPTION_VALUES.iter().copied().filter(|v| *v != "--options").collect();
            if sub == "add" {
                values.push("--from");
            }
            let a = Args::parse(rest, &values, &OPTION_FLAGS)?;
            let p = a.positional(1, 0, &format!("options {sub} <set> [options]"))?;
            let name = p[0].trim().to_string();
            if sub == "add" {
                if name.is_empty() || name.eq_ignore_ascii_case("none") {
                    return Err(format!("'{name}' can't name a set"));
                }
                if find(&cfg, &name).is_ok() {
                    return Err(format!("there are already shared options called '{name}'"));
                }
                let mut options = match a.opt("--from") {
                    Some(j) => {
                        let job = &cfg.jobs[job_index(&cfg, j)?];
                        job.options_in(&cfg)
                    }
                    None => btu_jobs::Options::default(),
                };
                apply_options(&a, &mut options)?;
                cfg.shared.push(btu_jobs::SharedOptions { name: name.clone(), options });
                store.save(&cfg)?;
                println!("Added the shared options '{name}'; use them with 'btu job options <job> --options {name}'");
            } else {
                let i = find(&cfg, &name)?;
                apply_options(&a, &mut cfg.shared[i].options)?;
                store.save(&cfg)?;
                let keep = cfg.shared[i].options.keep_runs as usize;
                let set = cfg.shared[i].name.clone();
                for j in cfg.jobs.iter().filter(|j| j.shared_options.as_deref() == Some(set.as_str())) {
                    store.trim_runs(&j.name, keep)?;
                }
                println!("Saved '{set}'");
                print_options(&cfg.shared[i].options);
            }
            Ok(())
        }
        "rename" => {
            let a = Args::parse(rest, &[], &[])?;
            let p = a.positional(2, 0, "options rename <set> <new name>")?;
            let i = find(&cfg, &p[0])?;
            let new = p[1].trim().to_string();
            if new.is_empty() || new.eq_ignore_ascii_case("none") || cfg.shared.iter().any(|s| s.name.eq_ignore_ascii_case(&new)) {
                return Err(format!("'{new}' can't be used"));
            }
            let old = std::mem::replace(&mut cfg.shared[i].name, new.clone());
            for j in cfg.jobs.iter_mut().filter(|j| j.shared_options.as_deref() == Some(old.as_str())) {
                j.shared_options = Some(new.clone());
            }
            store.save(&cfg)?;
            println!("Renamed '{old}' to '{new}'");
            Ok(())
        }
        "remove" => {
            let a = Args::parse(rest, &[], &[])?;
            let p = a.positional(1, 0, "options remove <set>")?;
            let i = find(&cfg, &p[0])?;
            let s = cfg.shared.remove(i);
            for j in cfg.jobs.iter_mut().filter(|j| j.shared_options.as_deref() == Some(s.name.as_str())) {
                j.shared_options = None;
                println!("'{}' goes back to its own options", j.name);
            }
            store.save(&cfg)?;
            println!("Removed '{}'", s.name);
            Ok(())
        }
        other => Err(format!("unknown options command '{other}' (add, set, rename or remove)")),
    }
}

/// `btu history <job>`: every run the job's history keeps.
fn cmd_history(store: &Store, rest: &[String]) -> Result<(), String> {
    let a = Args::parse(rest, &["--last", "--keep"], &["--clear"])?;
    let p = a.positional(1, 0, "history <name> [--last N] [--keep N] [--clear]")?;
    let mut cfg = store.load()?;
    let i = job_index(&cfg, &p[0])?;
    let name = cfg.jobs[i].name.clone();
    if a.flag("--clear") {
        store.trim_runs(&name, 0)?;
        println!("Cleared the run history of '{name}'");
        return Ok(());
    }
    if let Some(k) = a.num("--keep")? {
        let job = &mut cfg.jobs[i];
        match job.shared_options.clone().and_then(|n| cfg.shared.iter().position(|s| s.name == n)) {
            Some(s) => cfg.shared[s].options.keep_runs = k,
            None => job.options.keep_runs = k,
        }
        store.save(&cfg)?;
        store.trim_runs(&name, k as usize)?;
        println!("'{name}' keeps its last {k} runs");
    }
    let runs = store.runs(&name);
    if runs.is_empty() {
        println!("'{name}' has no runs in its history yet");
        return Ok(());
    }
    let last = a.num("--last")?.map_or(runs.len(), |n| n as usize);
    let free = |f: Option<u64>| f.map(btu_scan::human_bytes).unwrap_or_default();
    for r in runs.iter().take(last) {
        println!(
            "{}  {}  {}s  {}",
            time::format(r.started),
            if r.ok { "Success" } else { "FAILED " },
            r.finished.saturating_sub(r.started),
            r.kind.map(|k| k.as_str()).unwrap_or("")
        );
        if let Some(i) = &r.info {
            println!("    on {} as {}", i.computer, i.user);
            println!("    source {} (serial {}, {} free)", i.source, i.source_serial, free(i.source_free));
            println!("    destination {} (serial {}, {} free)", i.dest, i.dest_serial, free(i.dest_free));
        }
        if let Some(c) = &r.counts {
            println!(
                "    {} changed, {} unchanged; {} by date, {} by size; {} only in the source, {} only in the destination; {} deleted; {} written",
                c.changed, c.unchanged, c.by_date, c.by_size, c.only_source, c.only_dest, c.deleted,
                btu_scan::human_bytes(c.bytes)
            );
        }
        println!("    {}", r.summary);
    }
    Ok(())
}

/// `btu volume [path]`: the drives' serial numbers and labels.
fn cmd_volume(rest: &[String]) -> Result<(), String> {
    let a = Args::parse(rest, &[], &[])?;
    let p = a.positional(0, 1, "volume [path]")?;
    if let Some(path) = p.first() {
        if let Some(d) = btu_jobs::volume::describe(path) {
            println!("{path}: {d}");
        }
        for alt in btu_jobs::volume::alternatives(path) {
            println!("{alt}");
        }
        return Ok(());
    }
    for v in btu_jobs::volume::volumes() {
        println!("{}  serial {}  {}", v.root, v.serial, if v.label.is_empty() { "(no label)" } else { &v.label });
    }
    Ok(())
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

fn cmd_destination(store: &Store, a: &Args) -> Result<(), String> {
    use btu_jobs::dest;
    let p = a.positional(1, 0, "destination <name> [--check | --full-check | --delete ID,ID | --reclaim]")?;
    let cfg = store.load()?;
    let job = cfg
        .jobs
        .into_iter()
        .find(|j| j.name.eq_ignore_ascii_case(&p[0]))
        .ok_or_else(|| format!("no job called '{}'", p[0]))?;
    let mut progress = |m: String| eprint!("\r{m}          ");
    if a.flag("--check") || a.flag("--full-check") {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let r = dest::check(store, &job, a.flag("--full-check"), &cancel, &mut progress);
        eprintln!();
        let m = r?;
        println!("Check OK: {m}");
        return Ok(());
    }
    if let Some(ids) = a.opt("--delete") {
        let ids: Vec<String> = ids.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        // A snapshot id may be given by its first characters, as listed.
        let full: Vec<String> = if job.kind == btu_jobs::Kind::Versioned {
            let items = dest::inspect(&job).items;
            ids.iter()
                .map(|i| {
                    let m: Vec<_> = items.iter().filter(|x| x.id.starts_with(i.as_str())).collect();
                    match m.as_slice() {
                        [one] => Ok(one.id.clone()),
                        [] => Err(format!("no snapshot {i}")),
                        _ => Err(format!("{i} matches more than one snapshot")),
                    }
                })
                .collect::<Result<_, _>>()?
        } else {
            ids
        };
        println!("{}", dest::delete(&job, &full)?);
        return Ok(());
    }
    if a.flag("--reclaim") {
        let r = dest::reclaim(&job, &mut progress);
        eprintln!();
        println!("{}", r?);
        return Ok(());
    }
    let d = dest::inspect(&job);
    println!("{}  ({})", job.name, job.kind.as_str());
    println!(
        "Destination  {}  {}{}",
        d.destination,
        if d.reachable { "reachable" } else { "NOT REACHABLE" },
        if d.network { ", network" } else { "" }
    );
    if let Some((free, total)) = d.space {
        println!("Space        {} free of {}", human_bytes(free), human_bytes(total));
    }
    for f in &d.files {
        println!(
            "{:<12} {}{}{}",
            if f.dir { "Folder" } else { "File" },
            f.path.display(),
            if !f.exists { "  MISSING".to_string() } else { f.bytes.map(|b| format!("  {}", human_bytes(b))).unwrap_or_default() },
            f.modified.map(|t| format!("  modified {}", time::format(t))).unwrap_or_default()
        );
    }
    if let Some(s) = d.stored {
        println!("Stored       {}", human_bytes(s));
    }
    if let Some(u) = d.unused.filter(|&u| u > 0) {
        println!("Reclaimable  {}", human_bytes(u));
    }
    if let Some(p) = &d.problem {
        println!("Problem      {p}");
    }
    let st = store.load_state();
    let c = st.checks_of(&job.name);
    for (word, r) in [("Quick check", &c.quick), ("Full check", &c.full), ("Vs. source", &c.source)] {
        match r {
            Some(r) => println!(
                "{word:<12} {}  {}  {}",
                if r.ok { "OK    " } else { "FAILED" },
                time::format(r.time),
                r.summary
            ),
            None => println!("{word:<12} never"),
        }
    }
    if d.others > 0 {
        println!("Other jobs'  {} snapshots in this repository", d.others);
    }
    println!();
    for i in d.items.iter().rev() {
        println!(
            "{:<14} {}  {:<14} {:>11} {:>11}  {}{}",
            i.short(),
            time::format(i.time),
            i.kind.word(),
            i.data.map(human_bytes).unwrap_or_default(),
            i.added.map(|b| format!("+{}", human_bytes(b))).unwrap_or_default(),
            i.holds,
            if i.errors > 0 { format!("  ({} unreadable)", i.errors) } else { String::new() }
        );
    }
    if d.items.is_empty() {
        println!("No versions.");
    }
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
    // The service: jobs on mapped network drives run in a logon session
    // of their own, where those letters can be mapped for them alone.
    match netsession::rerun_in_own_session(&jobs) {
        None => {}
        Some(Ok(code)) => std::process::exit(code),
        Some(Err(e)) => {
            // Each job fails with the reason, as if it had run.
            for job in &jobs {
                let t = now_secs();
                let rec = btu_jobs::RunRecord {
                    started: t,
                    finished: t,
                    summary: e.clone(),
                    sources: job.sources.clone(),
                    ..Default::default()
                };
                let _ = store.record(&job.name, rec.clone());
                if a.flag("--progress") {
                    println!("R {}", serde_json::to_string(&rec).unwrap_or_default());
                }
            }
            return Err(e);
        }
    }
    if a.flag("--progress") {
        // Machine-readable, for the window: "P <status>" lines, then
        // "R <record json>" per job.
        let mut last = Instant::now() - Duration::from_secs(1);
        for job in &jobs {
            let rec = runner::run_job(store, job, &mut |m| {
                if last.elapsed() >= Duration::from_millis(100) {
                    last = Instant::now();
                    let mut o = std::io::stdout().lock();
                    let _ = writeln!(o, "P {}", m.replace(['\r', '\n'], " "));
                    let _ = o.flush();
                }
            });
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "R {}", serde_json::to_string(&rec).unwrap_or_default());
            let _ = o.flush();
        }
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

fn cmd_mount(store: &Store, a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "mount <file.btu> [--version N]")?;
    let file = PathBuf::from(&p[0]);
    let archive = btu_core::archive::Archive::open(&file).map_err(|e| e.to_string())?;
    let version = match a.num("--version")? {
        Some(v) => archive.version(v).map_err(|e| e.to_string())?.id,
        None => archive.latest().ok_or("the backup file has no backups yet")?.id,
    };
    drop(archive);
    // --part counts from 1, as `btu backups` lists them.
    let part = a.num("--part")?.map(|p: u32| (p as usize).saturating_sub(1));
    let r = mount::start(store, &file, version, part, a.opt("--trace").map(Path::new))?;
    println!("Mounted backup #{version} of {} on {} (read-only)", file.display(), r.letter);
    Ok(())
}

fn cmd_unmount(store: &Store, a: &Args) -> Result<(), String> {
    let p = a.positional(1, 0, "unmount <E:|file.btu|all>")?;
    let what = p[0].trim().trim_end_matches('\\');
    let all = mount::list(store);
    let pick: Vec<_> = all
        .into_iter()
        .filter(|r| {
            what.eq_ignore_ascii_case("all")
                || r.letter.eq_ignore_ascii_case(what)
                || r.letter.eq_ignore_ascii_case(&format!("{what}:"))
                || std::fs::canonicalize(what).ok() == std::fs::canonicalize(&r.file).ok()
        })
        .collect();
    if pick.is_empty() {
        return Err(format!("no mounted backup matches '{what}'"));
    }
    let mut errors = Vec::new();
    for r in pick {
        match mount::stop(&r) {
            Ok(()) => println!("Unmounted {} ({} #{})", r.letter, r.file.display(), r.version),
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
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
    const USE: &str = "usage: btu service status | install | uninstall | start | stop | run | shares \
                       | sign-in <T: | \\\\server\\share> [--unc \\\\server\\share] [--user NAME] \
                       | sign-out <T: | \\\\server\\share>";
    let (sub, more) = rest.split_first().ok_or(USE)?;
    if matches!(sub.as_str(), "shares" | "sign-in" | "sign-out") {
        return cmd_service_shares(store, sub, more);
    }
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

/// `btu service shares | sign-in | sign-out`: the network shares the service
/// signs in to by itself. All need administrator rights.
fn cmd_service_shares(store: &Store, sub: &str, rest: &[String]) -> Result<(), String> {
    use btu_jobs::netshares::{self, Place};
    let a = Args::parse(rest, &["--unc", "--user"], &[])?;
    match sub {
        "shares" => {
            let stored = netshares::load()?;
            for s in &stored {
                println!("{:<4}{}  {}", s.letter.map(|l| format!("{l}:")).unwrap_or_default(), s.unc, s.user);
            }
            let jobs = store.load()?.jobs;
            for (l, u) in netsession::unsigned(&jobs, &stored) {
                println!("{:<4}{u}  (not signed in)", l.map(|l| format!("{l}:")).unwrap_or_default());
            }
            if stored.is_empty() && netsession::used(&jobs).is_empty() {
                println!("No network shares.");
            }
            Ok(())
        }
        "sign-in" => {
            let p = a.positional(1, 1, "service sign-in <T: | \\\\server\\share>")?;
            let (letter, unc) = match netsession::parse_place(&p[0])? {
                Place::Letter(l) => {
                    let unc = a
                        .opt("--unc")
                        .map(str::to_string)
                        .or_else(|| netsession::mapped_unc(l))
                        .ok_or_else(|| format!("{l}: is not a network drive here; give its share with --unc \\\\server\\share"))?;
                    (Some(l), unc)
                }
                Place::Unc(_) => (None, p[0].trim_end_matches('\\').to_string()),
            };
            // With --user and a password piped in: no prompt (for scripts).
            let given = match a.opt("--user") {
                Some(u) if !std::io::IsTerminal::is_terminal(&std::io::stdin()) => {
                    let mut pass = String::new();
                    std::io::stdin().read_line(&mut pass).map_err(|e| format!("reading the password: {e}"))?;
                    Some((u.to_string(), pass.trim_end_matches(['\r', '\n']).to_string()))
                }
                _ => None,
            };
            let given = match (given, a.opt("--user")) {
                (Some(g), _) => Some(g),
                (None, Some(u)) => match netsession::prompt(&unc, Some(u), None)? {
                    Some(c) => Some(c),
                    None => return Err("cancelled".into()),
                },
                (None, None) => None,
            };
            match netsession::sign_in(letter, &unc, given, None)? {
                Some(m) => {
                    println!("The service signs in to {m}.");
                    Ok(())
                }
                None => Err("cancelled".into()),
            }
        }
        _ => {
            let p = a.positional(1, 1, "service sign-out <T: | \\\\server\\share>")?;
            let place = netsession::parse_place(&p[0])?;
            if netshares::remove(&place)? {
                println!("Removed the service's sign-in for {}.", p[0]);
            } else {
                println!("The service has no sign-in for {}.", p[0]);
            }
            Ok(())
        }
    }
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
