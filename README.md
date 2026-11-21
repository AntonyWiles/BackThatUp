# BackThatUp

An all-in-one backup tool for Windows: one small native executable, no runtime,
no installer, no background bloat.

> Status: **pre-alpha / design stage.** Nothing here is safe to rely on yet.

---

## What it will do

### See what you have
- **Drive / folder / file picker** for choosing what to protect.
- **Free-space scanner**: what is using the space on each drive, fast (reads the
  NTFS master file table directly where possible, instead of walking folders).
- **Map of the PC**: a treemap of every drive, coloured by importance:
  - *Irreplaceable*: documents, photos, projects, mail, browser profiles, keys
  - *Rebuildable*: installed programs, games, package caches, `node_modules`, build output
  - *Junk*: temp files, logs, crash dumps, caches
- **Large file detection**, with thresholds you set.

### Back it up
| Mode | Meaning |
|---|---|
| **Sync** | Two-way: changes on either side are carried to the other |
| **Mirror** | One-way: destination becomes an exact copy of source (deletions included) |
| **Versioned** | Every change kept as a version, deduplicated, restorable to any point |
| **Full OS image** | Whole system volume via Volume Shadow Copy (VSS), restorable to bare metal |

- **File watcher**: picks up changes as they happen (NTFS change journal +
  directory notifications) so backups are incremental and near-instant.
- **Ignore rules**: folders, files, glob patterns, extensions, size limits.
- **Compression**: `none`, `fast`, `balanced` (default for new repositories),
  `max` (zstd levels 1, 3 and 19). Chunks are compressed and written on one
  thread per core while the next files are read.
- **Encryption**: none, or authenticated encryption (XChaCha20-Poly1305) with a
  key derived from a passphrase (Argon2id). Optional key file.
- **Deduplication**: content-defined chunking, so a 1 KB change to a 4 GB file
  stores about 1 KB, not 4 GB.

### Trust it
- **Last backup** date per job, per source, shown up front.
- **Verification**: re-read the backup and check every chunk against its hash
  (BLAKE3). Scheduled or on demand.
- **Test restore**: restore a random sample to a scratch folder and compare
  byte-for-byte with the original, automatically.
- **Full machine restore**: boot from recovery media, point at the image, put
  the machine back.

### Clean up
- **Disk cleanup** for the usual suspects: `%TEMP%`, Windows temp, `*.tmp`,
  `*.log`, crash dumps, thumbnail caches, browser caches, Windows Update leftovers,
  recycle bin. Always previewed with sizes before anything is deleted, and nothing
  touched while it is in use.

---

## How it is built

**Language: [Rust](https://www.rust-lang.org/).**

| Need | Why Rust fits |
|---|---|
| Lean, native, fast | Compiles to a single native `.exe`, no runtime, no GC. Expect a few MB. |
| Correctness | It's a backup tool, so silent corruption is the worst possible bug. Memory safety rules out a whole class of it. |
| Windows internals | The `windows` crate is Microsoft's own binding to Win32 and COM: VSS, the NTFS change journal, volume and disk APIs, all directly. |
| No hand-rolled crypto or compression | Audited, well-used libraries for zstd, BLAKE3, XChaCha20-Poly1305 and Argon2. |

Alternatives that were considered:
- **C / C++ with raw Win32**: smallest binaries, but compression, crypto and
  dedup would need either large C dependencies or hand-written code, and memory
  bugs in a backup tool are unacceptable.
- **Zig**: lean and pleasant, but the language is not yet 1.0 and has a thin
  library ecosystem for crypto and Windows COM.
- **Go**: easy, but ships a garbage-collected runtime (10 MB+ binaries), and COM
  interop for VSS is awkward.
- **.NET / Electron**: ruled out. Too heavy.

### UI
[egui](https://github.com/emilk/egui): an immediate-mode GUI drawn by the app
itself, compiled into the same executable. Native speed, no web view, no
framework DLLs. It suits custom visuals like the treemap well.

The same executable also runs as a **command-line tool** and as a **Windows
service**, so scheduled and watched backups run without the GUI open.

### Planned layout
```
crates/
  core/      repository format: chunking, dedup, compression, encryption, index
  scan/      MFT / folder scanner, classifier, large-file finder, PC map
  watch/     change journal + directory watcher
  jobs/      sync, mirror, versioned, scheduling, retention
  vss/       Volume Shadow Copy snapshots (done)
  image/     full-volume imaging and bare-metal restore
  clean/     disk cleanup rules (done)
  app/       the executable: GUI, CLI, service
```

### Repository format
A backup destination is a folder (local disk, USB, network share) holding:
- `config`: JSON with format version, repository id, compression, chunk sizes
- `chunks/ab/abcdâ€¦`: file contents split into chunks of 256 KiBâ€“4 MiB
  (about 1 MiB on average) at content-defined boundaries (FastCDC). Each chunk
  is named by the BLAKE3 hash of its contents, so identical data is stored
  once, even across files and snapshots.
- `snapshots/<id>`: one per backup run: the file tree (paths, sizes, times,
  attributes) and the chunk list for each file.

Chunks and snapshots share a small envelope: a magic number, a version byte
and a flags byte (compressed yes/no; one bit reserved for encryption), then the
data. Every write goes to a temp file first and is then renamed into place, so
an interrupted backup never leaves a half-written chunk under its real name.

Because chunks are named by their hash, verification is "re-read, re-hash,
compare", and a damaged chunk only affects the files that use it. A 1-byte
edit in the middle of a large file stores roughly one new chunk.

---

## Roadmap

1. **Foundations**: toolchain, workspace, CLI skeleton *(done)*; logging, config.
2. **Scanner**: drive list, free space, folder sizes, large files *(done, basic)*;
   MFT fast path, classifier, count hard-linked files once (`WinSxS` currently
   shows more than its real size).
3. **Repository core** *(done)*: chunking, dedup, snapshots, incremental
   backup (unchanged files are skipped), restore (full or one folder), verify
   (quick and full).
4. **Basics hardening** *(done)*: ignore rules, retention (forget old
   snapshots, prune unused data), repository lock, interrupted-backup
   recovery, test restore, repair, logging.
5. **Mirror and sync jobs**, scheduling, file watcher *(done)*. Jobs are
   saved in `%ProgramData%\BackThatUp\config.json`; `btu agent` runs them on
   schedule and when watched folders change. (The NTFS change journal for
   faster change detection is still to do.)
6. **GUI** *(done)*: home page (job health, run now), job editor in
   sections (destination, files, skip, schedule, options), the shared skip
   list, a week view of every job's schedule, folder picker, restore browser
   (restore, test restore, verify), PC map treemap, log viewer, and a
   control API for scripting it. It uses Windows' own Segoe UI font and
   Fluent icons. Where there is no GPU (VMs, Remote Desktop) it draws itself
   on the CPU instead of going through Windows' software rasterizer, which
   is many times slower.
7. **Disk cleanup** *(done)*: temp files, crash dumps, thumbnail and browser
   caches, Windows Update downloads, old logs, recycle bin; previewed with
   sizes, then deleted only from those places, leaving in-use files alone.
8. **VSS** *(done)*: versioned backups read from a Volume Shadow Copy when
   running as administrator, so open and locked files are included and every
   file is from the same moment.
9. **Full OS image and bare-metal restore**, tested only on throwaway VMs.
   *(On hold until there is a plan for TPM and Secure Boot.)*
10. **Compression tuning** *(done)*: chunks are compressed and written in
    parallel; `balanced` (zstd 3) is the default for new repositories.
11. **Encryption.** The storage format already reserves a flag for it.
12. Windows service, polish, installer-free release.

---

## Building

Everything the build needs lives inside this folder. Nothing is installed
system-wide and nothing is written to `C:`.

```
.tools/      Rust toolchain, crate cache, temp files (git-ignored, ~2 GB)
target/      build output (git-ignored)
```

One-time setup (downloads Rust and a portable llvm-mingw into `.tools\`; does
not touch PATH, the registry, or `C:`; no Visual Studio needed):

```powershell
.\tools\bootstrap.ps1
```

Then in each new shell:

```powershell
. .\tools\env.ps1
cargo test
cargo build --release
```

Output is a single `target\release\btu.exe` with no DLLs to ship alongside it.

The toolchain is Rust's `x86_64-pc-windows-gnu` target. Its bundled `dlltool`
can't run by itself, so `env.ps1` points rustc at llvm-mingw's `llvm-dlltool`
instead, and links with llvm-mingw's `ld.lld` (GNU ld mis-links the mix of
raw-dylib and import-library imports the GUI crates use).

## Using it (so far)

```
btu drives                              list drives: type, filesystem, size, free space
btu scan D:\ --top 20                   folder size, biggest children, largest files

btu init E:\Backups\repo                create an empty repository
btu backup E:\Backups\repo C:\Users\me  back up a folder (only changed files are read)
btu snapshots E:\Backups\repo           list snapshots
btu ls E:\Backups\repo latest Documents list files in a snapshot
btu restore E:\Backups\repo latest D:\Restored [--only Documents]
                                        restore into an empty or new folder
btu verify E:\Backups\repo [--full]     check all data is present (--full: re-read and re-hash it)

btu backup E:\Backups\repo C:\Users\me --exclude node_modules/ --exclude *.tmp --max-size 4GiB
btu test-restore E:\Backups\repo        restore 50 random files and compare with the originals
btu forget E:\Backups\repo --keep-daily 7 --keep-weekly 4 --keep-monthly 12 --prune
btu prune E:\Backups\repo               free space no snapshot uses any more
btu log E:\Backups\repo                 what recent backups, forgets and prunes did
```

Ignore rules (`--exclude`, or one per line in an `--exclude-file`) are
case-insensitive: `name/` matches a folder anywhere, `*.ext` a name anywhere,
a rule with a slash (`Downloads/*.iso`, `/build`) matches from the backup
source, `**` spans folders, and `!rule` re-includes. The rules each backup
used are recorded in its snapshot.

Saved jobs:

```
btu job add docs --kind versioned --source C:\Users\me\Documents --dest E:\Backups\repo ^
    --schedule "daily 02:30" --keep-daily 7 --keep-monthly 12 --test-restore 20
btu job add photos --kind mirror --source D:\Photos --dest F:\PhotosCopy --watch
btu job add work --kind sync --source C:\Work --dest \\nas\share\Work --schedule "every 30m"
btu job add pc --kind versioned --source C:\Users --dest E:\Backups\repo ^
    --skip C:\Users\me\AppData\Local\Temp --skip-type iso --skip-type tmp
btu job add laptop --kind versioned --source C:\Users\me --dest E:\Backups\repo ^
    --schedule "every 1h mon-fri 08:00-18:00" --skip-on-battery
btu job list                            jobs, schedules, next run, last good run, failures
btu run docs | btu run --due | btu run --all
btu agent                               keep running; start jobs on schedule and on change
```

Schedules: `manual`, `every 30m` / `every 2h` (optionally only on some days
and between two times: `every 1h mon-fri 08:00-18:00`), `daily 02:30,14:00`,
`weekly mon,thu 21:00` (day ranges such as `mon-fri`, or `weekdays` and
`weekends`), and `monthly 1,15,last 03:00` (`last` is the last day of the
month; a day a month doesn't have is skipped). A run that was missed while
the PC was off or asleep runs as soon as it is back, unless the job was
added with `--no-catch-up`. `--skip-on-battery` holds scheduled and watched
runs until the PC is plugged in.

The shared skip list is left out of every job that uses it (all jobs,
unless added with `--no-shared-skip`): file types, ignore rules, files and
folders (each applies to the sources it is inside) and a size limit. It is
kept in the job file next to the jobs.

```
btu skip                                show the shared list and which jobs don't use it
btu skip add-type iso tmp               remove-type to take one off
btu skip add-rule node_modules/ .git/   remove-rule
btu skip add-path C:\Users\me\Downloads remove-path
btu skip max-size 4GiB                  max-size none to drop the limit
```

What a job backs up is a set of ticked folders (its sources), minus the
files and folders inside them that are unticked again (`skip`), minus file
types (`skip_types`, which match files only, never folders), ignore rules
and the shared skip list. In the window this is the tree in a job's Files
section: tick a folder to take it with everything in it, untick what to
leave out, and tick a file deep inside an unticked folder to take just that
file. Each source only uses the skips that are inside it. The Skip section
shows everything a job leaves out, with ready-made file types (videos, disk
images, archives...), folders (`node_modules`, `.git`...) and junk files to
click or drag across, the file types found in the job's own folders sorted
by size, and folders dropped straight from Explorer. The Skip list page
edits the shared list the same way and saves each change at once.

Mirror and sync move files they replace or delete into `.btu-deleted\<time>\`
in that folder (unless `--no-keep-deleted`), so a mistake can be undone.
Sync remembers the state of both sides after each run: a change on one side
is carried over, an edit beats a delete, and when both sides changed the
newer file wins and the other is kept as `name (conflict <time> A|B).ext`.
A sync side that is suddenly empty is refused rather than wiping the other.

Only one process changes a repository at a time (backup, forget, prune,
repair). The lock is an open file handle, so a crash never leaves it stuck.
An interrupted backup does no damage: temporary files are cleaned up on the
next run, and the chunks it had already written are reused.

Open and locked files: when run as administrator, `backup` and versioned
jobs first take a Volume Shadow Copy of the drives involved (one copy for all
of a job's sources, so they match each other) and read the files from it.
The snapshot still records the real paths, and is marked "(shadow copy)".
The copies are deleted as soon as the backup has read them, and Windows
removes them by itself if the process dies. It is a *copy* backup, so other
backup software's history is left alone. Without administrator rights, or on
drives that can't be shadow-copied (network shares, FAT), the live files are
read and the run says so. `--vss off` never uses a copy, `--vss require`
fails instead of falling back (`btu job add ... --vss MODE` for jobs; the
"Open and locked files" in a job's Options section).

Files that can't be read (locked, access denied) are listed after the backup
and recorded in the snapshot; the backup carries on without them. Junctions and
symlinks are not followed.

Disk cleanup:

```
btu clean                               what can be cleaned, with sizes (deletes nothing)
btu clean --top 5                       ...and the 5 largest files in each group
btu clean --only user-temp,crash-dumps --delete
                                        delete those groups (asks first; --yes to skip)
btu clean --list                        the rules and the folders each one looks in
```

Cleanup only ever looks in its fixed list of junk folders. A folder that is a
junction or link, or that is too close to a drive root, is refused, and links
inside them are never followed. Deleting works from the preview, not a new
scan: each file is opened exclusively first, so anything in use is left
alone, and its real path, size and time must still match what was shown.
Temp files and update downloads newer than a day, and logs newer than a week,
are not offered (`--min-age HOURS` changes that). The recycle bin is never
ticked by default in the window.

The window:

```
btu                                     open the window (same as 'btu gui')
btu gui --api                           ...and let scripts drive it with 'btu ctl'
btu ctl help                            list the API commands
btu ctl state                           tab, running task, jobs and health, restore and map state (JSON)
btu ctl run_job name=docs               then 'btu ctl wait' until it finishes
btu ctl editor_open name=docs section=skip
btu ctl shared_set types=iso,tmp exclude=node_modules/ max_size=4GiB
btu ctl drop_files paths=C:\Users\me\Downloads   as if dropped from Explorer
btu ctl restore_open repo=E:\Backups\repo
btu ctl screenshot path=D:\shot.png
```

The control API is off unless the window is started with `--api`. It listens
on 127.0.0.1 only, on a random port, and every request must carry a random
token. Both are written to `api.json` next to the job file while the window is
open. Requests run through the same code as the buttons. The protocol is one
JSON object per line: `{"token":"...","cmd":"tab","tab":"restore"}` gets back
`{"ok":true,"result":"restore"}`.

Tested so far: 1,816 files (56 MiB) on the host and 23,406 files (1.4 GiB) on
test-vm were backed up, re-backed-up with nothing changed, fully verified,
restored, and compared file by file with SHA-256: no differences.

## Testing

- **Throwaway VM first**: everything is developed and tested on the `test-vm`
  Hyper-V VM. Anything that writes to disks, takes snapshots, deletes files or
  restores images runs there before it ever runs on a real machine.
  `tools\vm.ps1` copies the release build there over SSH and runs it:
  ```powershell
  .\tools\vm.ps1 drives
  .\tools\vm.ps1 scan C:\Windows --top 10
  .\tools\vm.ps1 -Shell 'Get-Volume'     # any PowerShell command on the VM
  ```
  The VM needs OpenSSH Server with this host's key in
  `C:\ProgramData\ssh\administrators_authorized_keys`, and port 22 open to the LAN.
  `tools\vm-test.ps1` builds the test executables here and runs them there.
  `tools\vm-gui.ps1` opens the window on the VM's desktop and drives it:
  ```powershell
  .\tools\vm-gui.ps1 -Start                       # copy the build, open the window with --api
  .\tools\vm-gui.ps1 -Ctl run_job,name=docs       # any 'btu ctl' command
  .\tools\vm-gui.ps1 -Ctl screenshot -Shot dash   # saved to scratch\vm-dash.png
  ```
  **VM link**: the VM writes logs straight into `vmlink\test-vm\` here
  (git-ignored), through a hidden share that only a dedicated local account
  (`btu-vm`, in no groups) can use, only for that folder, and only from the
  VM's address. `tools\vmlink-setup.ps1` sets it up (once, elevated);
  `tools\vmlink-vm.ps1` sets up the VM end. Then long runs don't hold an SSH
  session open:
  ```powershell
  .\tools\vm-run.ps1 -Name preview clean --top 3   # starts on the VM and returns at once
  .\tools\vm-run.ps1 -Name t -Shell 'C:\btu\tests\clean-*.exe'
  .\tools\vm-log.ps1 preview                       # follow vmlink\test-vm\logs\preview.log live
  ```
  Each log ends with `=== exit N`; `vm-log.ps1` exits with N.
  **Repository share**: `tools\vmrepo-setup.ps1` (once, elevated, after
  vmlink-setup) shares this folder to the same account as `btu-repo$`, with
  `.tools\` denied, so work can be done inside the VM on this checkout
  without cloning it. The VM keeps its own toolchain and build output on its
  own disk (`BTU_TOOLS=C:\btu\.tools`, `CARGO_TARGET_DIR=C:\btu\target`).
- **Then the host**, once a feature has passed on the VM and the owner says so.
- Destructive tests (cleanup, mirror deletions, image restore) refuse to run
  against a system drive unless explicitly forced.

## Licence

Not decided yet. All rights reserved until a licence file is added.
