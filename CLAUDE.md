# backthatup

Machine-specific rules, paths and the privacy rules live in `CLAUDE.local.md`
(git-ignored). Read and follow it. Nothing private ever goes into this
repository: no names, no real paths from the PC, no secrets, nothing from
`.claude/`.

## Finishing every session

Do all of these at the end of every task, without asking:

1. **Build the release** (when code changed): `.\tools\release.ps1`. It
   builds and *moves* the exe to `dist\btu.exe`, the only btu.exe there may
   be. Never copy it, never run `cargo build --release` by itself (it leaves
   a second copy in `target\release`), and never point anything at `target`.
2. **Recovery ISO**: if the change touches anything the recovery environment
   runs (restore, disk/partition writing, the recovery GUI, the ISO builder,
   the archive format or reading), rebuild it from the Windows ISO in
   `.winsrc\` (git-ignored; exact command in `CLAUDE.local.md`). A disc
   built from this PC's own boot files does not start with Secure Boot on.
   It needs admin and there is no elevated runner: start it with
   `Start-Process powershell.exe -Verb RunAs -Wait` (the user clicks Yes on
   the UAC prompt), its output sent to a log in `.winsrc\`. Delete the log
   and `.winsrc\work` afterwards; keep the Windows ISO.
3. **Tell the user** in the closing message, explicitly, both:
   - whether they need to replace their recovery ISO (and that it was rebuilt), and
   - whether they need to redo a backup (and why or why not).
4. **Commit and push** to `main`.

Keep everything inside the repository folder: scratch in `.work\`
(git-ignored), outputs in `dist\`. Don't touch other drives and stay out of
Hyper-V.

Keep it clean: if a running `btu.exe` (or anything else) locks a file the
build needs, kill that process. Never rename or move the locked file aside,
and never leave leftover copies or stray files around; delete scratch when done.
