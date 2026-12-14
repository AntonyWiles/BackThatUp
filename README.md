# BTU

An all-in-one backup tool for Windows: one small native executable, no runtime,
no installer, no background bloat.

> Status: **pre-alpha / design stage.** Nothing here is safe to rely on yet.

---

## One tool, one place

BTU is growing into a single Windows supertool, all in Rust and all in
this folder (the repository folder): backups, a daily-driver File Explorer
replacement, and the git backup tools. The build goes to one place only:
`dist\btu.exe`.

One other project feeds into it.

| Project | Location | Role |
|---|---|---|
| **Files** (C#/WinUI 3 fork of the Files app) | `..\file-explorer` | **Reference only.** It shows the features and look the BTU explorer should have. It is not built, shipped or trimmed down; features are rewritten in Rust here. |

The explorer plan is in `docs\plans\explorer\PLAN.md`.

---

## What it will do

### See what you have
- **Drive / folder / file picker** for choosing what to protect.
- **Free-space scanner**: what is using the space on each drive, fast (reads the
  NTFS master file table directly where possible, instead of walking folders).
- **Map of the PC**: a tree list of every drive, largest first, with size bars coloured by importance:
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
| **Plain folders** | A dated, ordinary copy per run, unchanged files hard-linked; readable without the app |
| **Full OS image** | Whole system volume via Volume Shadow Copy (VSS), restorable to bare metal |
| **Git repositories** | Every repo in a git server folder and on GitHub: a zip of the latest commit and a full-history bundle each, only what changed |

- **Virtual disks** (`.vhd`, `.vhdx`, with `.avhdx` checkpoints): partitions
  and folders inside a VM's disk file are backed up like any drive, whether
  the VM is running or not. Each run reads the disk file from a shadow copy
  (nothing asks the VM anything; the copy is as after a power cut, unless the
  job's *Hyper-V clean copy* option is on and Hyper-V can have the guest
  flush first without pausing it). The app reads VHD/VHDX itself (replaying a
  VHDX log in memory), and GPT, MBR, LVM, NTFS and ext4 inside them. Partition
  jobs read the partitions straight from the file (free space skipped where
  that's safe); file jobs see each partition as a read-only drive (ext4 shown
  to Windows as exFAT). A job names them as `D:\VMs\win.vhdx` (whole disk),
  `D:\VMs\win.vhdx\p3` (a partition) or `D:\VMs\win.vhdx\p3\Users` (a
  folder); the Backup commander shows each disk a job uses as a drive.
- **File watcher**: picks up changes as they happen (NTFS change journal +
  directory notifications) so backups are incremental and near-instant.
- **Ignore rules**: folders, files, glob patterns, extensions, size limits.
- **Drive by serial or label**: a destination such as `%SERIAL=1A2B-3C4D%\Backups`
  or `%LABEL=Backup%\Backups` follows a USB drive when its drive letter changes.
- **Decisions, compare and copy options** for mirror, update and sync jobs:
  what to do with files only on one side or that differ, how files are
  compared (size and time with tolerances, or content), and what copies keep
  (attributes, created time, permissions), with retries for locked files.
  One shared set of options can serve several jobs.
- **Run history**: every run with its result, computer and user, both drives'
  serial numbers and free space, and how many files changed, by date or by
  size, or exist on one side only.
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
  (BLAKE3). On demand, or per job: a quick check after every run and a full
  re-read every so many days; a check that finds missing or damaged data
  fails the run.
- **Compare with source** (on by default, per job): after a partition backup,
  read the sources again from the same shadow copies and compare every block
  with what was stored, and read every block the new backup needs back off
  the backup disk, bypassing the Windows file cache. For a versioned job,
  only the data the run added is read back and checked against the hashes
  taken from the source as it was read; unchanged files (same size and
  modified time) are neither read from the source nor read back, so an
  incremental run costs about what changed. A difference fails the run. The checks after a run go in this
  order (compare with source or test restore, then the quick or full check),
  and the status line names each one, as "check 2 of 2: full check".
- **Destinations** page: every job's destination, whether it can be
  reached (and if it is a network share), free space, the backup file or
  folder itself with its size and date, every version kept there (full or
  incremental, data, what it added, what it holds), and the last quick
  check, full check and comparison with the source, with their result.
  Check or full check it there, tick versions and delete them (a second
  click confirms), and reclaim the space deleted partition backups leave
  in their file. For mirror, update and sync jobs the versions are the
  `.btu-deleted` folders of replaced files. Every check, from a run or by
  hand, is kept in `state.json`.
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
framework DLLs. It suits custom visuals like the PC map size bars well.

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
  git/       git repository backups: server folder and GitHub (done)
  image/     full-volume imaging and bare-metal restore
  clean/     disk cleanup rules (done)
  mount/     a partition backup as a read-only drive (done)
  recovery/  the recovery ISO: WinRE with btu in it, ISO 9660/UDF writer (done)
  app/       the executable: GUI, CLI, service
```

### Repository format
A backup destination is a folder (local disk, USB, network share) holding:
- `config`: JSON with format version, repository id, compression, chunk sizes
- `packs/<name>.pack` and `<name>.idx`: file contents split into chunks of
  256 KiB–4 MiB (about 1 MiB on average) at content-defined boundaries
  (FastCDC), stored back to back in packs of up to 512 MiB, so a 175 GB file
  is a few hundred files on the destination rather than hundreds of
  thousands. Each `.idx` lists the chunks in its pack. A chunk is identified
  by the BLAKE3 hash of its contents, so identical data is stored once, even
  across files and snapshots. Pruning rewrites a pack without its unused
  chunks.
- `chunks/ab/abcd…`: one file per chunk, from destinations made before packs
  (format 1); still read, never written. A destination gets format 2 when new
  chunks are first added, and older versions of BTU then refuse it.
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
   saved in `config.json` next to `btu.exe` (with the other settings, run
   history and the app log, so the program is portable); `btu agent` runs them on
   schedule and when watched folders change. (The NTFS change journal for
   faster change detection is still to do.)
6. **GUI** *(done)*: home page (job health, run now), Backup commander
   (every drive, folder and file with all jobs' backup status), job editor in
   sections (destination, files, skip, schedule, options), the shared skip
   list, a week view of every job's schedule, folder picker, restore browser
   (restore, test restore, verify), PC map tree list, log viewer, and a
   control API for scripting it. It uses Windows' own Segoe UI font and
   Fluent icons. It is laid out for 1920x1080 and larger: the first time it
   fills most of the screen (maximized on a 1920x1080 one), after that it
   opens where it was last closed (kept in `settings.json`). It draws itself on the CPU and never uses the GPU, so it
   needs no graphics driver and is fast in VMs and over Remote Desktop.
7. **Disk cleanup** *(done)*: temp files, crash dumps, thumbnail and browser
   caches, Windows Update downloads, old logs, recycle bin; previewed with
   sizes, then deleted only from those places, leaving in-use files alone.
8. **VSS** *(done)*: versioned backups read from a Volume Shadow Copy when
   running as administrator, so open and locked files are included and every
   file is from the same moment.
9. **Full OS image and bare-metal restore**, tested only on throwaway VMs.
   *(On hold until there is a plan for TPM and Secure Boot.)* A recovery
   ISO that boots on UEFI and BIOS and restores a partition backup is done,
   and so are whole-disk backups (every partition, the partition table and
   boot code) that restore onto a disk and boot as they are.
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
.\tools\release.ps1
```

`tools\release.ps1` builds the release and moves it to `dist\btu.exe`, the
one copy there is (nothing runs from `target`). It is a single file with no
DLLs to ship alongside it.
Its icon (`crates/app/assets/btu.ico`, drawn by `python tools/make-icon.py`) is
built in by `crates/app/build.rs` with the toolchain's `llvm-windres`.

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

btu partitions                          partitions: disk, offset, filesystem, VSS support
btu disks                               disks: partition style and id (disk:<id>)
btu partition-backup E:\Backups\pc.btu C:\ D:\       two partitions in one backup file
btu partition-backup E:\Backups\pc.btu disk:0        a whole disk
btu partition-backup E:\Backups\pc.btu C:\ --verify  then compare it with the source
btu partition-backup E:\Backups\pc.btu C:\ --split-files --piece-mb 4096
                                        this backup in its own file, in 4 GB pieces
btu backups E:\Backups\pc.btu [--version N]          backups in the file, and what each holds
btu restore-disk E:\Backups\pc.btu 2 --force         put the whole disk back onto disk 2
btu restore-disk E:\Backups\pc.btu E:\disk0.img      or into a raw disk image file

btu mount E:\Backups\pc.btu [--version N] [--part P]  a partition backup as a read-only drive
btu mounts                              mounted backups and their drive letters
btu unmount F: | E:\Backups\pc.btu | all
```

**Partition backups**: one job (or `partition-backup` run) backs up any
number of partitions and whole disks into one `.btu` file, every volume read
from one set of shadow copies taken at the same moment. A whole disk
(`disk:<id>` as a job source, "Whole disk" on the disk in the job editor, or
every partition on it picked) also keeps the space around its partitions:
the protective MBR or MBR with its boot code, the GPT at both ends, EBRs,
and partitions with no filesystem Windows reads (MSR, unformatted, other
systems) sector by sector. Gaps over 64 MiB are read only at their ends.
Each partition is its own part of the backup, incremental against itself.

Backup files: either every backup in one `.btu` file, or (the default for
new jobs, *Each backup in its own file*, `--split-files`) one file per
backup next to it, `<name>-00004-20261206-125301-incr.btu`, written under
a `.partial` name and renamed when complete, then never changed again.
Pieces of at most a chosen size (`--piece-mb`, at least 64 MB) make them
easy to move: `...-incr.btu`, `...-incr.btu.002`, and so on. An
incremental reads unchanged blocks from the files before it, so retention
deletes a full backup and the incrementals after it together, once none
of them is kept (*Full backup every* starts a new chain). A stopped backup
leaves nothing: its own files are deleted, a single file is cut back to
its last finished backup (or deleted if it has none), and whatever a
killed run left is removed when the run is stopped or by the next run.
A job that changes layout keeps its old backups readable next to the new.

Exclusions on a partition backup: the excluded files' clusters are stored
as zeroes. What Windows needs to start is never excluded, whatever the
rules say (`crates/core/src/protect.rs` has the list):

- EFI, Recovery and BIOS System Reserved partitions are kept whole.
- On a volume with a Windows install (a top-level folder holding
  `System32\ntoskrnl.exe` and `System32\config`): the Windows folder, except
  Temp, Logs, Panther, System32\LogFiles, System32\winevt\Logs, Prefetch,
  SoftwareDistribution\Download, Minidump, MEMORY.DMP, LiveKernelReports,
  WinSxS\Temp, CbsTemp and Installer\$PatchCache$; `bootmgr`, `BOOTNXT`,
  `Boot\`, `Recovery\WindowsRE\`; the Windows parts of Program Files
  (Defender, Common Files\System, ink, PowerShell modules, Microsoft
  WindowsApps packages, EdgeWebView); ProgramData's AppRepository, ClipSVC,
  Crypto and Defender Platform; each user's registry hives, DPAPI keys,
  certificates and saved credentials; `Users\Default\`.
- A file with more than one hard link is never zeroed (its clusters may
  be a kept file's too).

Everything else follows the rules. Each volume records the files it
zeroed; after a restore (whole disk, over a partition, or to a new one)
exactly those are deleted, so they are gone rather than left full of
zeroes. A restore into a disk image file keeps them. Backups made before
this recorded no such list, and nothing is deleted when they are restored.

Restore disk puts it all back where it was: same partition table, disk GUID
(or MBR signature), partition GUIDs and offsets, so the boot manager and
its BCD find their partitions with nothing changed afterwards. The target
disk can be larger (a GPT's backup copy moves to its new end and the
headers are rewritten) or smaller if the partitions fit; sector sizes must
match. Free space inside volumes isn't written, only data and the stretches
that read as zeroes. The disk running Windows and the disk holding the
backup file are refused. Tried with a GPT disk holding WinPE on its EFI
partition: backed up whole, restored onto a larger disk, and booted in
QEMU. A clone restored while its original is still attached shares its
disk and partition IDs; Windows takes one of the two offline.

**Recovery ISO**: a disc to boot a PC whose Windows won't start, and put a
partition or disk backup back.

```
btu recovery-iso D:\btu-recovery.iso   (as administrator; about a minute)
```

or Settings, Recovery ISO, Make ISO. It is this PC's own Windows Recovery
Environment (`Winre.wim`, so its storage and network drivers come along)
with `btu.exe` added and started in place of the recovery menu, plus the
Microsoft-signed boot files from `C:\Windows\Boot`: it boots on UEFI and
on BIOS (tried in QEMU; Secure Boot on is not tried yet, though everything
the firmware loads is signed by Microsoft). The image is changed with DISM in a
copy under `%TEMP%` (`--work DIR` elsewhere; about 4 GB, local NTFS), so
nothing on the PC changes. `--wim` uses another WinPE or WinRE image,
`--exe` another `btu.exe`. `--windows <Windows install ISO>` builds from
a Microsoft Windows ISO instead of this PC: its boot files, laid out as on
it (Secure Boot policy files included; without them the boot manager stops
with 0xc000000f when Secure Boot is on), and its WinRE. Build the disc for
real PCs this way: one built from a Windows 11 25H2 ISO (in `.winsrc\`)
booted on a real UEFI PC where one built from this PC's boot files did not.
The ISO itself is written by btu (ISO 9660 and
Joliet with a UDF bridge, El Torito for BIOS and UEFI, the UEFI entry
loading 1 sector as on Microsoft's discs), so no ADK is needed.
Attach it to a VM, burn it, or write it to USB (with Rufus, or the files
copied onto a FAT32 stick: the ISO copied byte for byte onto a stick does
not boot on UEFI).

Booted, it opens the recovery window, full screen: Restore (open a `.btu`,
pick a backup, Restore disk: onto a disk, or to an `.img`; Restore
partition: into free space as a new partition of any size, over a
partition, or to an `.img`), Disks (every disk with its partition
table, GPT or MBR, IDs, a map and each partition's type, letter, label,
file system and use; initialize as GPT or MBR, clean, create Basic data,
EFI System, MS Reserved or Recovery partitions, format NTFS, FAT32 or
exFAT, delete, assign or remove letters, set active, extend, shrink,
bring online; erasing changes take a second click; the disk running
Windows is refused), Drives (every drive, connect a network share with a
user and password, load a storage driver from an `.inf` for disks WinPE
can't see), Command prompt, Restart and Shut down. On BIOS machines the
boot entry asks for the firmware's highest screen mode (`highestmode`):
the basic display driver can't change modes there once WinPE runs.
WinPE has no PowerShell, so there disks are read with IOCTLs and changed
with diskpart; a blank disk is made GPT first (`BTU_DISKPART=1` uses the
same path on a full Windows, to test it). Restore disk needs nothing after
it. A Windows partition restored alone onto a new disk still needs its boot
files (`bcdboot E:\Windows`, with its letter, from the Command prompt);
restoring over the old partition keeps them.

Mounting needs no driver: `btu` serves the backup as a read-only disk from a
small iSCSI target on 127.0.0.1 (crates/mount), and the iSCSI initiator built
into Windows attaches it. Windows mounts the backed-up file system itself, so
everything (ACLs, streams, any file size) reads as it was. It needs
administrator rights (Windows asks); an elevated background `btu mount-serve`
keeps the drive attached until it is unmounted. A program holding the drive
open (Task Manager does) stops the unmount and is named in the error. In the
window: Restore, open a `.btu`, pick a backup, Mount as drive.

Ignore rules (`--exclude`, or one per line in an `--exclude-file`) are
case-insensitive: `name/` matches a folder anywhere, `*.ext` a name anywhere,
a rule with a slash (`Downloads/*.iso`, `/build`) matches from the backup
source, `**` spans folders, and `!rule` re-includes. The rules each backup
used are recorded in its snapshot.

Saved jobs:

```
btu job add docs --kind versioned --source C:\Users\me\Documents --dest E:\Backups\repo ^
    --schedule "daily 02:30" --keep-daily 7 --keep-monthly 12 --test-restore 20 ^
    --verify --full-verify-days 30
btu job add photos --kind mirror --source D:\Photos --dest F:\PhotosCopy --watch
btu job add work --kind sync --source C:\Work --dest \\nas\share\Work --schedule "every 30m"
btu job add notes --kind folders --source C:\Notes --dest E:\Backups --keep-last 30
btu job add pc --kind versioned --source C:\Users --dest E:\Backups\repo ^
    --skip C:\Users\me\AppData\Local\Temp --skip-type iso --skip-type tmp
btu job add laptop --kind versioned --source C:\Users\me --dest E:\Backups\repo ^
    --schedule "every 1h mon-fri 08:00-18:00" --skip-on-battery
btu job list                            jobs, schedules, next run, last good run, failures
btu destination docs                    where docs' backups are: reachable, free space, the
                                        backup file(s), every version, the last checks
btu destination docs --check | --full-check | --delete ID,ID | --reclaim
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

Mirror, update and sync jobs can be told what to do in each case. A file
only in the source is copied or skipped; a file only in the destination is
deleted (a mirror), kept (an update), or copied back; a file both sides have
that differs is replaced, replaced only when the source's is newer, won by
the newer side, or skipped; empty folders are created or not, deleted or
kept. Sync jobs pick a conflict rule (the newer wins and the other is kept
renamed, the newer wins outright, the source or the destination always
wins, or both are left alone) and whether a file deleted on one side is
deleted on the other or copied back. Files are compared by size and
modified time (with a tolerance in seconds, an hour's leeway for daylight
saving, and 2 seconds for FAT/exFAT drives), or by their content. Copies can
keep the original's attributes, created time and access list, and a locked
file can be tried again a few times. These options can be the job's own or
a shared set that several jobs use; deleting a set leaves its jobs with a
copy of its options.

```
btu job add usb --kind mirror --source C:\Users\me\Documents --dest %LABEL=Backup%\Docs ^
    --only-dest keep --differ ifnewer --compare-content --copy-created --retries 3
btu job options usb                     show the job's options; add options to change them
btu volume                              every drive's serial number and label
btu options add careful --from usb      make a shared set from a job's options
btu job options work --options careful  use it (--options none: the job's own again)
btu job new-items docs C:\Users\me\Documents\Inbox --files off --folders off
btu job know docs C:\Users\me\Documents\Inbox\new.txt
btu history usb --last 10               the job's runs, newest first
btu history usb --keep 20 | --clear
```

A folder can be set not to take new files or new folders: it keeps backing
up what was there when the switch was turned off, and anything that turns
up later is left out (shown as *New, not taken* until it is ticked). In the
window the Files section of a mirror, update or sync job shows the source
and the destination as one tree: items on one side only are highlighted,
and a Show menu filters it to items on the left only, on the right only, on
both sides, or missing. The Decisions section holds the options above and
the History section the run table, with how many runs to keep (50 by
default).

What a job backs up is a set of ticked folders (its sources), minus the
files and folders inside them that are unticked again (`skip`), minus file
types (`skip_types`, which match files only, never folders), ignore rules
and the shared skip list. In the window this is the tree in a job's Files
section: tick a folder to take it with everything in it, untick what to
leave out, and tick a file deep inside an unticked folder to take just that
file. Each source only uses the skips that are inside it. The Exclusions
section shows the job's own folders as a tree: click a box to leave that
folder or file out (a red cross; a red dash means part of it is left out),
click it again to back it up again. Beside the tree is everything the job
leaves out (click an excluded path to find it in the tree), with ready-made
file types (videos, disk images, archives...), folders (`node_modules`,
`.git`...) and junk files to click or drag across, the file types found in
the job's own folders sorted by size, and folders dropped straight from
Explorer. The Shared exclusions page edits the shared list the same way and
saves each change at once.

Mirror and sync move files they replace or delete into `.btu-deleted\<time>\`
in that folder (unless `--no-keep-deleted`), so a mistake can be undone.
Sync remembers the state of both sides after each run: a change on one side
is carried over, an edit beats a delete, and when both sides changed the
newer file wins and the other is kept as `name (conflict <time> A|B).ext`.
A sync side that is suddenly empty is refused rather than wiping the other.

Plain-folder jobs (`--kind folders`) make one ordinary copy per run,
`E:\Backups\2026-11-24 020000 [notes]\C\Notes\...`, named after when the run
started and the job; unchanged files are hard links to the job's previous
version, so each version only takes the space of what changed. A
half-written version is `<name>.partial` until it is complete. The job's
name keeps jobs that share a destination apart: each one links against,
keeps (`--keep-*`) and deletes only its own versions, and leaves other
jobs' versions and `.partial` folders alone. Renaming a job in the window
renames its versions with it.

Versions from before folder names carried the job (`2026-11-24 020000`,
untagged) are never deleted while another plain-folder job uses the same
destination. Where a job has the destination to itself, it takes over
(renames to its own) each untagged version that holds nothing but its own
folders, and from then on keeps or deletes it like any other of its
versions; untagged versions holding anything else are never touched. Either
way an untagged version holding one of a job's folders is listed for it on
the Restore page and is what its first run links against. Delete untagged
versions in Explorer once they are no longer needed.

Two jobs can't use the same destination, or one inside the other, unless
both keep plain-folder versions, or both store into one repository and back
up different folders. Anything may sit inside a plain-folder destination.
A repository job's retention only applies to its own sources' snapshots
from this PC; other jobs' snapshots in a shared repository keep their own
rules.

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

**Git repository backups** (--kind git jobs, or tu git ... by hand)
back up a git server folder of bare repositories (
ame.git folders)
and, with the source github:, every GitHub repository the GitHub CLI
(gh, signed in for the account the run uses) says you own:

```
btu job add repos --kind git --source D:\Git\server --source github: --dest E:\Backups\git --schedule "daily 03:00"
btu git repos --server D:\Git\server --github   what there is to back up
btu git backup E:\Backups\git --server D:\Git\server --github [--force] [--only app,notes]
btu git list E:\Backups\git                       the backups there
btu git verify E:\Backups\git [--all] [--quick]   re-hash against SHA256SUMS.txt
btu git sizes --server D:\Git\server            where the space goes in each repo
```

Each run makes one folder, E:\Backups\git\2026-12-08_030000\, with per
repo local-server\<repo>\ or github\<repo>\ holding
<repo>_<branch>_<commit>.zip (the default branch's latest commit) and
<repo>_full-history.bundle (every branch, tag and commit: git clone
x.bundle restores it); local-server\_server-scripts.zip (the server
folder's own files); loose-backups\ (the server folder's
loose-backups, as it is; the job's *Also copy its loose-backups folder*,
--no-loose to leave it out); manifest.csv, size-report.txt,
README-RESTORE.txt, SHA256SUMS.txt and ackup-log.txt. Only what
changed since its last backup is copied: each repo's branch and tag tips
are compared with the newest manifest that has it (GitHub's are read with
ls-remote, so unchanged repos are not downloaded), and an unchanged repo
gets a manifest row naming the folder that holds its copy. A repo moved
from GitHub to the server counts as backed up by its GitHub copy. Empty
repos are skipped. The folder is written as <name>.partial, every zip
and bundle read back and checked (file count, git bundle verify, ref
count), every file hashed, and only then renamed. It reads and writes the
same layout and manifest as the earlier ackup-repos.ps1, so backups
made by either count for both. The Destinations page lists the folders,
checks them against their hashes and deletes old ones.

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

**Backup commander** (second item in the window's menu) shows every drive,
folder and file in an Explorer-style view, with what all the jobs together
do with each one: its folder tree in the window's side rail, under the
Backup commander item (the chevron opens and closes it), the open folder's
contents in the middle, and the selected item's details on the right. Each row has a
status mark and columns for the backup status, the jobs that back it up,
when that last happened and where it went:

| Mark | Meaning |
|---|---|
| green dot | backed up, by an enabled job whose last run went well |
| blue ring | partly backed up (a job backs up something inside it, or leaves part of it out) |
| amber dot | needs a look: changed since the last backup, the job is overdue or never ran, or the folder was added to the job after its last run |
| red dot | the job that backs it up failed last time |
| crossed ring | inside a job's folders, but unticked, left out by a rule, or on the shared exclusions |
| empty ring | not backed up |

The details pane lists every job that has a say about the item: how it
treats it, the job's health, source and destination, last good run, last
run and its result, last full check of the repository, schedule and next
run, and, for plain-copy jobs, where the backed-up copy is. Filter the list
to *Not backed up*, *Backed up* or *Needs a look*. Select with click,
Ctrl+click and Shift+click, and right-click to: back up now (runs every job
that covers the selection), make a new job from it, add it to a job,
exclude it from a job or include it again, run or edit one job, restore it
or open the backed-up copy, plus Open, Show in Explorer, Copy path, Map this
folder and Leave out of every backup. Changes to jobs are saved at once.
The status comes from the job definitions and the run history (each run
now records the sources it covered), so it is instant for any folder; it
does not open the backups themselves. A backed-up folder also turns amber,
*Changed since last backup*, when any file inside it that the job backs up
was written after the job's last good run started. A background thread
looks through folders as they come on screen (up to 50,000 items each, again
every half minute or on F5), and the details pane names one such file.

**Folder sizes** are shown in the Backup commander (its Size column, with a
bar for each folder's share of the open one, and in its folder tree), in both
of the job editor's folder trees, beside them in the files pane, and in the
file explorer's Size column. Nothing is scanned on its own: open the *Folder
sizes* menu (next to the trees and in the commander's options row) to scan
the folder in view, pick a drive to scan, scan everything scanned before
again, stop a scan, switch the size bars off, or forget every size; or
right-click any folder and choose *Scan folder sizes here* to scan just
that one again (the folders above it are corrected to match). Scans read
several folders at once, don't follow junctions or links, and don't count
files that live only in the cloud. Sizes are kept in `sizes\` next to the
job file, so they are there the next time the window opens, and each says
when it was scanned. Big folders stand out: amber from 10 GiB, white from
1 GiB. When [Everything](https://www.voidtools.com/) is running and keeps
folder sizes (its Options, Indexes, *Index folder size*), the file
explorer's Size column (and the files pane) take each folder's size from it
instead, with no scan, on the drives it indexes; BTU's own scans are used
for folders it has no size for.

**Keeping up to date.** The open folders follow what other programs do:
items added, deleted or renamed show at once, files being written (a
download, a copy) show their size and date as they grow, and scanned folder
sizes are corrected as files change inside them (just the folder that
changed is counted again, and the totals above it adjusted; a new folder is
scanned, a deleted one taken off). Windows says when something changes, so
this costs nothing while nothing does; files on screen are also looked at
every second and a half, since Windows says nothing while a file still open
for writing grows. Each of the three can follow changes also in the
background, only while BTU is in front (what changed meanwhile shows when it
comes back), or only on F5 (Settings, View, *Keeping up to date*). Where
Everything gives the folder sizes, it is asked again every two seconds (the
window redraws only when a size has changed) and BTU doesn't follow changes
under the folder itself. F5 and
the Refresh button work wherever the keyboard is (the search box too): they
read the folders shown in the tab again, the sidebar's folders and the
drives, and say so.

The keyboard works as in Explorer: arrow keys, Page Up/Down, Home and End
move the selection (with Shift to extend it), Enter opens a folder or file,
Backspace or Alt+Up goes up a folder (selecting the one you came out of),
Alt+Left goes back, Ctrl+A selects all, Escape clears the selection, and F5
reads everything shown again.

**Search** (the box at the top right, Ctrl+F) uses
[Everything](https://www.voidtools.com/) when it is running: it finds
matches anywhere under the open folder, however deep, as you type, and
lists them with a *Full path* column. Everything's search syntax works
(`*.jpg`, `ext:`, `size:`, `dm:`, `|` and so on). The drive button in the
box switches to searching every drive and back. Every result is listed
(hundreds of thousands come up in under a second), and they are checked
again every few seconds (less often for very big searches), so new,
changed and deleted items show. Sizes, dates and whether an item is hidden
come from Everything's index: whichever of size, date modified, date
created and attributes it is set to index (Everything's Options, Indexes)
are shown, the rest are left blank, and hidden items show unless
attributes are indexed. Without
Everything (or in a tag's list, or a network folder when not searching
every drive) the box filters the open folder by name.

**Tags** label files and folders with coloured names. Tag items from their
right-click menu (*Tags*, which also makes new tags), or drop them on a tag
in the sidebar's Tags section. Clicking a tag lists everything with it, from
every drive, like a folder (pasting or dropping files there tags them).
Tagged items show a dot per tag after their name; the file list can also
show *Tags*, *Drive* and *Full path* columns (right-click a column heading,
or View, Columns), and sort by them. Rename, recolour, reorder or delete
tags from the sidebar's right-click menu or Settings, Tags. Tags follow
items renamed or moved in BTU, and go with items deleted for good. They are
kept in `tags.json` next to the job file.

The sidebar's sections (Home, Pinned, Drives, Tags, Backup, Tools) can be
shown, hidden and put in any order in Settings, Sidebar; click a section's
heading to fold it away.

Win+E can open BTU instead of File Explorer: turn it on in Settings,
View. It only changes your own account's settings (no administrator rights),
opens Home in a new tab of the window already open (next to the current tab
or at the far right, as Settings says), and gives Win+E back to File Explorer
when turned off.

The window:

```
btu                                     open the window (same as 'btu gui')
btu open [folder]                       a folder (or Home) in a new tab of the open window,
                                        or start the window when none is open
btu gui --api                           ...and let scripts drive it with 'btu ctl'
btu ctl help                            list the API commands
btu ctl state                           tab, running task, jobs and health, restore and map state (JSON)
btu ctl run_job name=docs               then 'btu ctl wait' until it finishes
btu ctl editor_open name=docs section=exclusions
btu ctl shared_set types=iso,tmp exclude=node_modules/ max_size=4GiB
btu ctl drop_files paths=C:\Users\me\Downloads   as if dropped from Explorer
btu ctl restore_open repo=E:\Backups\repo
btu ctl commander_open path=C:\Users\me   the Backup commander, at a folder
btu ctl commander_rows                  its rows: status, jobs, last backup (JSON)
btu ctl commander_act action=backup paths=C:\Users\me\Documents
btu ctl commander_key key=down shift=true   a key press in its list
btu ctl sizes action=scan path=C:\        scan folder sizes (get, status, stop, rescan_all, forget, bars on=)
btu ctl pointer_click x=580 y=276 button=right   a real mouse click (in points), e.g. to open a menu
btu ctl pointer_drag x=600 y=217 x2=700 y2=217   a real mouse drag (in points)
btu ctl screenshot path=D:\shot.png
```

The control API is off unless the window is started with `--api`. It listens
on 127.0.0.1 only, on a random port, and every request must carry a random
token. Both are written to `api.json` next to the job file while the window is
open. Requests run through the same code as the buttons. The protocol is one
JSON object per line: `{"token":"...","cmd":"tab","tab":"restore"}` gets back
`{"ok":true,"result":"restore"}`.

Tested so far: 1,816 files (56 MiB) on the old host and 23,406 files (1.4 GiB)
on the test-vm VM were backed up, re-backed-up with nothing changed, fully verified,
restored, and compared file by file with SHA-256: no differences.

## Testing

- **In a throwaway VM**: this checkout now lives in the VM itself
  (`test-bed`), moved off the host, so everything is built, run and tested
  right here. Anything that writes to disks, takes snapshots, deletes files or
  restores images runs in a VM before it ever runs on a real machine. Open the
  window and drive it directly:
  ```powershell
  .\target\debug\btu.exe gui --api
  .\target\debug\btu.exe ctl editor_open name=docs section=exclusions
  .\target\debug\btu.exe ctl screenshot path=C:\BackThatUp\scratch\shot.png
  ```
  Set `BTU_CONFIG` to a copy of the job file to try things without touching
  the real jobs.
- **Old host-to-VM scripts**: `tools\vm.ps1`, `vm-test.ps1`, `vm-gui.ps1`,
  `vm-run.ps1`, `vm-log.ps1` and the `vmlink-*` / `vmrepo-setup.ps1` setup
  scripts are from when the code lived on the host and drove the `test-vm` VM
  over SSH (release build copied to `C:\backthatup\.work`, logs written back into
  `vmlink\test-vm\` through a hidden share, the checkout shared to the VM as
  `btu-repo$`). They are not needed when working inside the VM.
- **Recovery ISO in QEMU**: there is no nested virtualisation here, so
  `tools\recovery-vm.ps1 -Iso X.iso [-Bios] [-Backups B.vhd]` boots it in
  QEMU's software emulation (WinPE takes 2-3 minutes), and `tools\qmp.py`
  takes screenshots, clicks and types into it.
- **Virtual disks in QEMU**: `tools\vdisk-*` build test guests (Alpine on
  ext4 with BIOS, UEFI and LVM; WinPE on NTFS with BIOS and UEFI; checkpoint
  chains made with diskpart; a BitLocker data disk; WSL-style ext4) and boot
  them from their disk files with `tools\vdisk-guest.ps1 -Writer`, which
  keeps the guest writing numbered files while it is backed up;
  `tools\vdisk-check.py` checks what was restored. `btu vdisk <file>` shows
  what the app reads in a disk file.
- **Then a real machine**, once a feature has passed in the VM and the owner
  says so.
- Destructive tests (cleanup, mirror deletions, image restore) refuse to run
  against a system drive unless explicitly forced.

## Licence

Not decided yet. All rights reserved until a licence file is added.
