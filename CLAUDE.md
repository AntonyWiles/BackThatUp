# backthatup

## Finishing every session

Do all of these at the end of every task, without asking:

1. **Build the release**: `. .\tools\env.ps1; cargo build --release`, then copy
   `target\release\btu.exe` to `dist\btu.exe`.
2. **Recovery ISO**: if the change touches anything the recovery environment
   runs (restore, disk/partition writing, the recovery GUI, the ISO builder,
   the archive format or reading), rebuild it:
   `dist\btu.exe recovery-iso C:\backthatup\dist\btu-recovery.iso`
   (needs admin: run it through the elevated runner, `.work\elev\run.sh`).
3. **Tell the user** in the closing message, explicitly, both:
   - whether they need to replace their recovery ISO (and that it was rebuilt), and
   - whether they need to redo a backup (and why or why not).
4. **Commit and push** to `main`.

Keep everything inside `C:\backthatup`: scratch in `.work\`, outputs in `dist\`.

Keep it clean: if a running `btu.exe` (or anything else) locks a file the
build needs, kill that process. Never rename or move the locked file aside,
and never leave leftover copies or stray files around; delete scratch when done.
