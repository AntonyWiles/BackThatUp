# BTU as a daily-driver file explorer

Goal: one lean native exe that replaces Windows File Explorer for daily use and
has the backup tools built in. The window should look and work like the Files
app (files-community/Files): tabs at the top, a toolbar with back/forward/up,
an address bar and search, a sidebar with Home, pinned folders and drives, a
details list in the middle, an optional details pane on the right, and a status
bar. The backup pages become places in the same sidebar, opened in tabs like
folders.

Files (C#/WinUI) is the reference for behaviour and look only. No code from it
is used.

## Stages

1. **Shell** *(this pass)*
   - Dark caption bar matching the window (DWM), tab strip at the top of the
     window: each tab is a place (Home, a folder, or a backup page). Ctrl+T,
     Ctrl+W, Ctrl+Tab, middle-click to close.
   - Toolbar: back, forward, up, refresh, address bar (breadcrumbs; click to
     type a path), search box.
   - Sidebar: Home; Pinned (Desktop, Downloads, Documents, Pictures, Music,
     Videos, plus your own pins); Drives with free-space bars; Backup (overview,
     commander, jobs, schedule, restore, destinations, exclusions, log); Tools
     (PC map, cleanup); Settings at the bottom.
   - Home page: pinned folders, drives, backup health.
2. **Explorer** *(this pass)*
   - Details list: name with icon, date modified, type, size; sort by any
     column; virtualized rows; hidden files toggle.
   - Explorer keyboard: arrows, Home/End, PgUp/PgDn, Enter, Backspace,
     Alt+arrows, F2, Del, Shift+Del, Ctrl+A/C/X/V, Ctrl+Shift+N, F5, Ctrl+L,
     Ctrl+F, type-to-jump, Alt+Enter.
   - File operations through the Windows shell (SHFileOperation): the same
     progress, conflict and recycle bin behaviour as Explorer, with undo.
   - Clipboard in Explorer's format (CF_HDROP + Preferred DropEffect), so copy
     and paste works both ways between this app and Explorer.
   - Rename in place, new folder, open with default app, properties dialog,
     copy path, open terminal here.
   - Shell icons (SHGetFileInfo), cached per extension.
   - Status bar: item count, selection count and size.
   - *(done)* Folder tree in the sidebar (pinned folders and drives open in
     place) and split panes per tab (Alt+Shift+=, Ctrl+Shift+W, drag the
     bar), with drag and drop between panes, onto folders and onto the
     sidebar.
   - *(done)* The tree opens itself down to the folder shown; tabs and
     panes are saved and reopen at the next start; files dragged past the
     window's edge go to the shell's drag loop, so they drop into Explorer
     or any other program.
3. **Backup in the explorer**: backup status column and the commander's
   details pane in every folder view; right-click: back up now, add to job,
   exclude, restore earlier version. Then retire the separate commander page.
4. **Git backup page**: *(done: the `btu-git` crate, the `git` job kind
   and `btu git` commands; SSH key tools still to do)* port the existing git backup script
   (bundle + zip per repo, changed-only, SHA-256 verify, GitHub via `gh`)
   into a `btu-git` crate and a page; scheduled like any job. SSH key tools
   alongside.
5. **Explorer depth**: native shell context menu (IContextMenu), folder
   change watching, recursive search, preview pane, multiple layouts (grid/thumbnails). *(done)* Tags
   on files and folders (sidebar section, tag lists, Tags/Drive/Full path
   columns) and a customisable sidebar order.
6. **Replace Explorer**: optional registration as the default folder handler
   (HKCU Folder/Directory open verbs, Win+E), with a one-click undo.
