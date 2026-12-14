# BTU control API: a guide for scripts and AI agents

BTU (BackThatUp) is a Windows backup program. Its window can be driven by
commands instead of clicks: create, change and run backup jobs, restore
files, read state. This page is all an agent needs to know to use it.

## 1. Turn it on

The API exists only while the window runs with `--api`:

```
btu.exe gui --api
```

The window then listens on `127.0.0.1` (this PC only), on a random port, and
writes `api.json` (port, token, process id) next to its `config.json`. Every
request must carry that token. The file is deleted when the window closes.

Check it is up:

```
btu.exe ctl state
```

"no window with --api is running" means the window isn't open, or wasn't
started with `--api`.

## 2. Two ways to send a command

### a) `btu ctl` (simple values)

```
btu.exe ctl <command> key=value key=value ...
```

Each value is read as JSON if it can be (`7`, `true`, `["a","b"]`), and as
text otherwise (`C:\Users\me\Documents`, `daily 02:30`). Quote values with
spaces. The reply is printed; an error sets a non-zero exit code.

Windows PowerShell 5.1 strips the inner `"` from arguments it passes to
programs, so JSON lists (`["a","b"]`) arrive broken. For lists, objects or
anything quoted, use (b).

### b) Raw JSON (anything)

One JSON object per line over TCP, one JSON reply per line:

```
-> {"token":"...","cmd":"editor_set","sources":["C:\\Data","D:\\Photos"]}
<- {"ok":true,"result":"set"}
<- {"ok":false,"error":"a job needs a destination"}
```

A PowerShell helper that does this (paste it once per session):

```powershell
function Invoke-Btu([hashtable]$Body) {
    $cfg  = Split-Path (Get-Command btu.exe).Source   # or the folder btu.exe is in
    $info = Get-Content (Join-Path $cfg 'api.json') -Raw | ConvertFrom-Json
    $Body.token = $info.token
    $c = New-Object Net.Sockets.TcpClient('127.0.0.1', [int]$info.port)
    $s = $c.GetStream()
    $w = New-Object IO.StreamWriter($s); $w.WriteLine(($Body | ConvertTo-Json -Compress -Depth 10)); $w.Flush()
    $r = (New-Object IO.StreamReader($s)).ReadLine(); $c.Close()
    $r | ConvertFrom-Json
}

Invoke-Btu @{ cmd = 'editor_set'; sources = @('C:\Data', 'D:\Photos') }
```

`api.json` sits next to `config.json`, which is next to `btu.exe` unless the
`BTU_CONFIG` environment variable points elsewhere; `btu.exe ctl state`
prints the config path as `config`.

## 3. Read first: `state`

`state` returns everything the window knows, as JSON. The parts that matter
most:

- `jobs`: every job with all its settings, `health`, `last` (the last run's
  result) and `next_run`.
- `editor`: the open job editor's fields, or `null`. `editor.problem` is
  why it can't be saved yet (`null` when it can); `editor.dirty` says it has
  unsaved changes.
- `task`: what is running now (`null` when idle), and `toast`: the last
  message shown (`ok` false means it failed).

`help` lists every command in one line each.

## 4. Create or change a backup job

Jobs are made through the same editor the window shows, so the same checks
apply. The steps:

1. `editor_open` (a new job) or `editor_open name=<job>` (change one).
2. `editor_set` with any fields from the table below, in one call or several.
   `kind` is applied first and sets that kind's defaults, so set it in the
   first call and set other fields after or alongside it.
3. `state` and look at `editor.problem`: fix whatever it names.
4. `editor_save`. On error the reply says why and the editor stays open.
   `editor_cancel` throws the changes away; `editor_delete` deletes the job
   being edited.

### Job kinds (`kind`)

| kind | What it does | Sources | Destination |
|------|--------------|---------|-------------|
| `versioned` | Snapshots in a BTU repository: every version kept, deduplicated, compressed, checkable. The usual choice. | one or more folders | a folder (the repository) |
| `folders` | Each run as a plain dated folder, readable without BTU; unchanged files are hard links. | one or more folders | a folder |
| `mirror` | The destination becomes an exact copy of the source (deletes extras). | exactly one folder | a folder |
| `update` | Copies new and changed files; never deletes from the destination. | exactly one folder | a folder |
| `sync` | Two-way: changes on either side go to the other. | exactly one folder | a folder |
| `partition` | A whole partition from a shadow copy into one `.btu` backup file: full, then incremental. | partitions (drive roots such as `C:\`) | the folder the backup file goes in |
| `git` | Git repos: a server folder's bare repos and/or the GitHub CLI user's repos, as zip + bundle. | one git server folder and/or the GitHub entry | a folder |

### Fields for `editor_set`

Lists can be a JSON list or, for a single item, plain text.

**What to back up**

| field | value | meaning |
|-------|-------|---------|
| `name` | text | the job's name (unique) |
| `kind` | see above | the job kind |
| `sources` | list of paths | folders (or partitions) to back up |
| `skip` | list of paths | folders/files inside the sources to leave out |
| `skip_types` | list, or text split at spaces/commas | file types to leave out: `.iso .tmp` |
| `exclude` | list of rules | name/path rules, see below |
| `max_size` | text: `500MB`, `2GiB`, `none` | leave out files bigger than this |
| `shared_skip` | true/false | also apply the skip rules shared by all jobs |
| `destination` | path | where the backup goes |
| `hyperv` | true/false | sources inside virtual disk files: ask Hyper-V to have the VMs flush their writes before the shadow copy |
| `git_loose` | true/false | git jobs: also copy the server folder's `loose-backups` folder |

Exclude rules (`exclude`):

| rule | leaves out |
|------|-----------|
| `node_modules/` | every folder with that name, anywhere |
| `*.log` or `Thumbs.db` | every file or folder with that name, anywhere |
| `cache/tmp` | that path inside each source |
| `!important.log` | keep this after all (overrides the others) |

**When it runs**

| field | value | meaning |
|-------|-------|---------|
| `schedule` | text, see below | when it runs by itself |
| `watch` | true/false | also run when files in the sources change |
| `catch_up` | true/false | run missed times (PC off/asleep) as soon as possible |
| `skip_on_battery` | true/false | don't start on battery power |
| `enabled` | true/false | the job runs at all |

Schedules: `manual`, `every 30m`, `every 2h`, `every 1h mon-fri 08:00-18:00`,
`daily 02:30`, `daily 02:30,14:00`, `weekly mon,thu 21:00`,
`weekly mon-fri 09:00,21:00`, `monthly 1,15,last 03:00`.

**Versions kept** (versioned, folders, partition)

| field | value | meaning |
|-------|-------|---------|
| `keep_last` | number | always keep the newest N |
| `keep_hourly` `keep_daily` `keep_weekly` `keep_monthly` `keep_yearly` | number | keep one per hour/day/week/month/year, for the last N of them |
| `keep_deleted` | true/false | mirror/update/sync: move deleted or replaced files aside instead of losing them |
| `undo_days` | number | how many days those are kept |

**Checks and format** (versioned, partition)

| field | value | meaning |
|-------|-------|---------|
| `verify` | true/false | check the backup after each run |
| `full_verify_days` | number | a full (read everything) check every N days |
| `compare_source` | true/false | also compare the backup with the source files |
| `test_restore` | number | versioned: test-restore this many random files after each run |
| `check_copies` | true/false | mirror/update/sync: read copies back to check them |
| `compression` | `none`, `fast`, `balanced`, `max`, `default` | |
| `full_every` | number | a full backup every N runs (0 = only the first) |
| `vss` | `auto`, `off`, `require` | read from a shadow copy (needs admin): try, never, or fail without |
| `image_all_sectors` | true/false | partition: copy every sector, not just used ones |
| `split_files` | true/false | partition: write the backup in pieces |
| `piece_mb` | number | partition: piece size in MB |

**Mirror, update and sync behaviour**

| field | values |
|-------|--------|
| `conflict` (sync: changed on both sides) | `keepboth` (default), `newer`, `source`, `destination`, `skip` |
| `only_source` (file only in source) | `copy`, `skip` |
| `only_dest` (file only in destination) | `auto` (mirror deletes, update keeps), `delete`, `keep`, `copyback` |
| `differ` (file differs) | `replace`, `ifnewer`, `newer`, `skip` |
| `empty_source` (empty folder only in source) | `create`, `skip` |
| `empty_dest` (folder only in destination) | `auto`, `delete`, `keep` |
| `sync_deleted` (sync: deleted on one side) | `delete`, `restore` |
| `compare_content` | true/false: compare bytes, not just size and time (slow) |
| `time_tolerance` | seconds: times this close count as equal |
| `ignore_dst` | true/false: times exactly 1 hour apart count as equal |
| `fat_tolerance` | true/false: allow FAT's 2-second times |
| `copy_attributes` `copy_created` `copy_permissions` | true/false |
| `retries` `retry_wait` | number of retries, seconds between them |
| `keep_runs` | number of runs kept in the job's history |
| `shared_options` | a named option set shared by several jobs, or `none` |
| `new_items` | `{"folder": "...", "files": true, "folders": true}`: whether new files/folders that appear later in that folder are included |

**Editor view only** (change what the window shows, not the job):
`section` (`type`, `destination`, `files`, `exclusions`, `schedule`,
`options`, `rules`, `history`), `folder`, `picked`, `show_hidden`,
`only_backed_up`, `filter`, `compare_filters`, `vdisks` (the virtual disk
files listed in the partition picker).

### Picking files like the tree does

- `tree_tick path=<path> on=true|false`: tick or untick a folder or file, as
  the checkbox tree does (unticking inside a source adds it to `skip`).
- `tree_open path=<path> open=true files=true`: expand a folder in the tree.
- `files_pane`: what the editor's file list shows now.
- `type_scan`: find the file types under the sources (wait, then read
  `editor` in `state`), to choose `skip_types`.

### Example

```
btu.exe ctl editor_open
btu.exe ctl editor_set kind=versioned name=Documents sources=C:\Users\me\Documents destination=E:\Backups\docs
btu.exe ctl editor_set "schedule=daily 02:30" keep_daily=14 keep_weekly=8 keep_monthly=12 compression=balanced vss=auto
btu.exe ctl editor_set "exclude=node_modules/"
btu.exe ctl state
btu.exe ctl editor_save
btu.exe ctl run_job name=Documents
btu.exe ctl wait
```

## 5. Running and watching

| command | does |
|---------|------|
| `run_job name=` | run one job now |
| `run_all` | run every enabled job |
| `job_toggle name=` | enable/disable a job |
| `stop_job name=` | stop a running job |
| `cancel` | cancel what the window is doing |
| `wait [timeout_ms=]` | reply once nothing is running (default 10 minutes); the reply includes the last message |
| `log_show repo=` | show a destination's log (then `wait`) |

If the window isn't running as administrator and a job uses shadow copies,
`run_job`/`run_all` start nothing: the reply says so and the window asks the
user to restart as administrator or run anyway.

Only one thing runs at a time: a run refused with "something is already
running" needs a `wait` first. Long commands reply "(use wait)": send `wait`,
then read `state`.

## 6. Shared skip rules

`shared_set` changes the rules every job with `shared_skip` on uses:
`types=` (text split at commas, or a list), `exclude=` (list of rules as
above), `paths=` (list), `max_size=`. `shared_scan` finds the file types in
all jobs' sources.

## 7. Restoring

From a versioned destination folder:

```
restore_open repo=<destination folder>   (then wait)
state                                   (restore.snapshots)
restore_select index=<n>
restore_cd path=<folder in the snapshot>
restore_pick path=<file or folder>
restore_target path=<where to restore to>
restore_start                           (then wait)
```

From a partition job's `.btu` file: `restore_open repo=<file.btu>`, then
`restore_select id=<backup id>`, `restore_cd`/`restore_pick`, and
`restore_start`. Also: `restore_mount`/`restore_unmount` (show a backup as a
drive), `restore_image file=` (to a `.img`), `restore_disks`,
`restore_new_partition disk= size=`, `restore_over root=`,
`restore_disk target=|file=`. Those write to disks: only with the user's
say-so.

`verify [full=true]` checks the open backup; `test_restore` test-restores it.

## 8. Destinations (existing backups)

`dest_select job=`, then `dest_pick ids=[...]` (backup ids from `state`'s
`destinations`), then `dest_act act=read|check|full_check|delete|reclaim`.
`delete` removes backups: only with the user's say-so.

## 9. Rules for agents

- Read `state` before and after changing anything, and report what changed.
- Never delete jobs, backups or files (`editor_delete`, `dest_act
  act=delete`, `clean_delete`, disk restores) unless the user asked for that
  exact thing.
- A job's destination must not be inside its sources, and two jobs can't
  write to the same place; `editor_save`'s error says so if they do.
- Paths are this PC's real paths: check they exist before using them.
- Errors are plain sentences saying what to fix; act on them rather than
  retrying the same call.
