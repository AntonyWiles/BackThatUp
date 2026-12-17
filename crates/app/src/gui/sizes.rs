//! Folder sizes, shown in the Backup commander, the job trees and the file
//! explorer.
//!
//! Nothing is scanned on its own: the user picks a drive or folder to scan
//! (the Folder sizes menu, or right-click a folder) and can scan it again,
//! or everything scanned so far, when they like. Every folder under what was
//! scanned gets its total, kept here for every view to look up, and written
//! to `sizes\<drive letter>.tsv` beside the job file so it is there the next
//! time the window opens. Scanning a folder again corrects the totals of
//! the folders above it.
//!
//! One scan runs at a time (with several threads of its own); the others
//! wait their turn.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use btu_jobs::selection::norm;
use btu_scan::human_bytes;
use btu_scan::sizes::{self, Progress};
use egui::{self, Color32, RichText};

use super::style::{self, ACCENT, AMBER, MUTED, TEXT, icon};

/// A folder's size as last scanned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Size {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// When it was scanned (unix seconds).
    pub at: u64,
}

struct Running {
    root: String,
    progress: Arc<Progress>,
    started: Instant,
}

#[derive(Default)]
struct Store {
    dir: Option<PathBuf>,
    ctx: Option<egui::Context>,
    /// By lowercase path.
    sizes: HashMap<String, Size>,
    /// The folders scanned (as typed), none inside another.
    roots: Vec<String>,
    queue: VecDeque<String>,
    running: Option<Running>,
    worker: bool,
    loading: bool,
    /// What the last scan did, for the status line.
    last: Option<String>,
    /// Draw a bar beside each size.
    bars: bool,
    /// Bumped whenever sizes change, so sorted lists sort again.
    generation: u64,
    drives: Option<(Vec<btu_scan::drives::Drive>, Instant)>,
    /// Folders shown whose own files changed, to count again.
    dirty: std::collections::HashSet<String>,
    /// Changes may be applied now (see `set_live`).
    live: bool,
    live_worker: bool,
    /// Changes seen while they may not be applied, and where.
    held: Vec<(String, btu_shell::watch::Batch)>,
    /// Drives whose saved sizes are behind, and when they were last saved.
    unsaved: std::collections::HashSet<String>,
    saved_at: Option<Instant>,
    /// Folder sizes from Everything's index, by key, for the folders in
    /// the folders shown (see `want_everything`).
    ev: HashMap<String, u64>,
    /// The folders shown whose subfolders' sizes are asked of Everything.
    ev_dirs: HashMap<String, EvDir>,
    ev_worker: bool,
}

/// A folder whose subfolders' sizes are asked of Everything.
struct EvDir {
    path: String,
    /// Last shown (it is dropped a few seconds after it isn't).
    wanted: Instant,
    /// Ask again every couple of seconds (else once, and on F5).
    live: bool,
    asked: Option<Instant>,
    /// Ask now (F5).
    force: bool,
    /// Everything gave sizes for it last time.
    served: bool,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| {
    Mutex::new(Store {
        bars: true,
        ..Store::default()
    })
});

fn store() -> MutexGuard<'static, Store> {
    STORE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn key(p: &str) -> String {
    norm(p).to_lowercase()
}

/// `inner` is `outer` or inside it (both keys).
fn inside(inner: &str, outer: &str) -> bool {
    inner == outer
        || (inner.starts_with(outer) && (outer.ends_with('\\') || inner[outer.len()..].starts_with('\\')))
}

fn now() -> u64 {
    super::now_secs()
}

/// Where the sizes are kept, and the window to wake when they change. Loads
/// what earlier scans found, in the background.
pub fn init(dir: &Path, ctx: &egui::Context) {
    let dir = dir.join("sizes");
    {
        let mut s = store();
        if s.dir.is_some() {
            return;
        }
        s.dir = Some(dir.clone());
        s.ctx = Some(ctx.clone());
        s.loading = true;
        if let Ok(o) = std::fs::read_to_string(dir.join("options.json"))
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&o)
        {
            s.bars = v["bars"].as_bool().unwrap_or(true);
        }
    }
    std::thread::Builder::new()
        .name("sizes-load".into())
        .spawn(move || {
            let (sizes, roots) = load(&dir);
            let mut s = store();
            for (k, v) in sizes {
                s.sizes.entry(k).or_insert(v);
            }
            for r in roots {
                add_root(&mut s.roots, &r);
            }
            s.loading = false;
            s.generation += 1;
            if let Some(c) = &s.ctx {
                c.request_repaint();
            }
        })
        .ok();
}

fn load(dir: &Path) -> (HashMap<String, Size>, Vec<String>) {
    let mut out = HashMap::new();
    let roots = std::fs::read_to_string(dir.join("roots.txt"))
        .map(|t| t.lines().map(str::to_string).filter(|l| !l.is_empty()).collect())
        .unwrap_or_default();
    let Ok(rd) = std::fs::read_dir(dir) else { return (out, roots) };
    for e in rd.flatten() {
        if e.path().extension().is_none_or(|x| x != "tsv") {
            continue;
        }
        let Ok(f) = std::fs::File::open(e.path()) else { continue };
        for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
            let mut it = line.splitn(5, '\t');
            let mut n = || it.next().and_then(|x| x.parse::<u64>().ok());
            let (Some(bytes), Some(files), Some(dirs), Some(at)) = (n(), n(), n(), n()) else { continue };
            if let Some(p) = it.next() {
                out.insert(p.to_string(), Size { bytes, files, dirs, at });
            }
        }
    }
    (out, roots)
}

/// The file a path's sizes are kept in: one per drive letter.
fn drive_file(k: &str) -> Option<String> {
    let b = k.as_bytes();
    (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':').then(|| format!("{}.tsv", b[0] as char))
}

/// Write one drive's sizes (and the list of scanned folders).
fn save(drive: &str) {
    let (dir, rows, roots) = {
        let s = store();
        let Some(dir) = s.dir.clone() else { return };
        let rows: Vec<(String, Size)> = s
            .sizes
            .iter()
            .filter(|(k, _)| drive_file(k).as_deref() == Some(drive))
            .map(|(k, v)| (k.clone(), *v))
            .collect();
        (dir, rows, s.roots.clone())
    };
    let _ = std::fs::create_dir_all(&dir);
    let p = dir.join(drive);
    if rows.is_empty() {
        let _ = std::fs::remove_file(&p);
    } else {
        let tmp = p.with_extension("tmp");
        let ok = std::fs::File::create(&tmp).is_ok_and(|f| {
            let mut w = BufWriter::new(f);
            rows.iter()
                .all(|(k, v)| writeln!(w, "{}\t{}\t{}\t{}\t{k}", v.bytes, v.files, v.dirs, v.at).is_ok())
                && w.flush().is_ok()
        });
        if ok {
            let _ = std::fs::rename(&tmp, &p);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    let _ = std::fs::write(dir.join("roots.txt"), roots.join("\n"));
}

fn save_options(s: &Store) {
    if let Some(dir) = &s.dir {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join("options.json"), serde_json::json!({ "bars": s.bars }).to_string());
    }
}

/// Add `r` to the scanned folders, dropping those inside it.
fn add_root(roots: &mut Vec<String>, r: &str) {
    let k = key(r);
    if roots.iter().any(|x| inside(&k, &key(x))) {
        return;
    }
    roots.retain(|x| !inside(&key(x), &k));
    roots.push(norm(r));
    roots.sort_by_key(|x| key(x));
}

/// The size of the folder at `path` in bytes: Everything's, when it keeps
/// folder sizes and the folder is in one shown, else as scanned.
pub fn bytes(path: &str) -> Option<u64> {
    let k = key(path);
    let s = store();
    s.ev.get(&k).copied().or_else(|| s.sizes.get(&k).map(|z| z.bytes))
}

/// Whether Everything is running and keeps folder sizes (asked every few
/// seconds).
pub fn everything_indexed() -> bool {
    static LAST: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match *last {
        Some((at, on)) if at.elapsed() < Duration::from_secs(5) => on,
        _ => {
            let on = btu_shell::everything::folder_sizes_indexed();
            *last = Some((Instant::now(), on));
            on
        }
    }
}

/// `dir` is shown with its folders' sizes: have Everything asked for them
/// (if it keeps folder sizes), again every couple of seconds while `live`.
/// Call it every frame the folder is shown.
pub fn want_everything(dir: &str, live: bool) {
    let k = key(dir);
    let mut s = store();
    let d = s.ev_dirs.entry(k).or_insert_with(|| EvDir {
        path: dir.to_string(),
        wanted: Instant::now(),
        live,
        asked: None,
        force: false,
        served: false,
    });
    d.wanted = Instant::now();
    d.live = live;
    if !s.ev_worker {
        s.ev_worker = true;
        if std::thread::Builder::new().name("sizes-everything".into()).spawn(ev_work).is_err() {
            s.ev_worker = false;
        }
    }
}

/// F5: ask Everything about `dir` again now.
pub fn ask_everything_again(dir: &str) {
    if let Some(d) = store().ev_dirs.get_mut(&key(dir)) {
        d.force = true;
    }
}

/// Whether Everything gives the sizes of the folders in `dir`, so BTU
/// needn't follow changes there itself.
pub fn everything_serves(dir: &str) -> bool {
    store().ev_dirs.get(&key(dir)).is_some_and(|d| d.served)
}

/// Ask Everything for the sizes of the folders in those shown: at once,
/// then every 2 s while live. The window is woken only when a size changed.
fn ev_work() {
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let due: Vec<(String, String)> = {
            let mut s = store();
            s.ev_dirs.retain(|_, d| d.wanted.elapsed() < Duration::from_secs(5));
            if s.ev_dirs.is_empty() {
                s.ev_worker = false;
                return;
            }
            s.ev_dirs
                .iter()
                .filter(|(_, d)| d.force || d.asked.is_none_or(|t| d.live && t.elapsed() >= Duration::from_secs(2)))
                .map(|(k, d)| (k.clone(), d.path.clone()))
                .collect()
        };
        if due.is_empty() {
            continue;
        }
        let indexed = everything_indexed();
        for (k, path) in due {
            let found = if indexed { btu_shell::everything::folder_sizes(&path, Duration::from_secs(5)) } else { None };
            ev_take(&mut store(), &k, found);
        }
    }
}

/// Everything's answer for the folder `k` (`None`: no answer, or it doesn't
/// keep folder sizes).
fn ev_take(s: &mut Store, k: &str, found: Option<Vec<(String, u64)>>) {
    let Some(d) = s.ev_dirs.get_mut(k) else { return };
    d.asked = Some(Instant::now());
    d.force = false;
    d.served = found.as_ref().is_some_and(|f| !f.is_empty());
    let fresh: HashMap<String, u64> = found.unwrap_or_default().into_iter().map(|(p, b)| (key(&p), b)).collect();
    let before = s.ev.len();
    // What was known in it and isn't any more (deleted, or Everything
    // stopped keeping folder sizes).
    s.ev.retain(|x, _| parent_key(x).as_deref() != Some(k) || fresh.contains_key(x));
    let mut changed = s.ev.len() != before;
    for (x, b) in fresh {
        changed |= s.ev.insert(x, b) != Some(b);
    }
    if changed {
        bump(s);
    }
}

/// The size of the folder at `path`, if it has been scanned.
pub fn get(path: &str) -> Option<Size> {
    store().sizes.get(&key(path)).copied()
}

/// Changes whenever any size does.
pub fn generation() -> u64 {
    store().generation
}

pub fn bars() -> bool {
    store().bars
}

pub fn set_bars(on: bool) {
    let mut s = store();
    s.bars = on;
    save_options(&s);
}

/// Scan `path` (again), after any scan already waiting.
pub fn scan(path: &str) -> Result<String, String> {
    let path = norm(path);
    if path.is_empty() || !btu_shell::disk_path(&path).is_dir() {
        return Err(format!("{path} is not a folder"));
    }
    let k = key(&path);
    let mut s = store();
    if s.running.as_ref().is_some_and(|r| inside(&k, &key(&r.root))) || s.queue.iter().any(|q| inside(&k, &key(q))) {
        return Ok(format!("{path} is being scanned already"));
    }
    // A bigger scan takes in the ones waiting inside it.
    s.queue.retain(|q| !inside(&key(q), &k));
    s.queue.push_back(path.clone());
    if !s.worker {
        s.worker = true;
        std::thread::Builder::new()
            .name("sizes-scan".into())
            .spawn(work)
            .map_err(|e| e.to_string())?;
    }
    if let Some(c) = &s.ctx {
        c.request_repaint();
    }
    Ok(format!("scanning {path}"))
}

/// Scan every folder scanned before again.
pub fn rescan_all() -> Result<String, String> {
    let roots = store().roots.clone();
    if roots.is_empty() {
        return Err("nothing has been scanned yet".into());
    }
    let mut n = 0;
    for r in &roots {
        if scan(r).is_ok() {
            n += 1;
        }
    }
    Ok(format!("scanning {n} folder{} again", if n == 1 { "" } else { "s" }))
}

/// Stop the scan running and drop those waiting.
pub fn stop() {
    let mut s = store();
    s.queue.clear();
    if let Some(r) = &s.running {
        r.progress.cancel.store(true, Ordering::Relaxed);
    }
}

/// Forget every size (and delete the saved ones).
pub fn forget_all() {
    stop();
    let mut s = store();
    s.sizes.clear();
    s.roots.clear();
    s.generation += 1;
    s.last = None;
    if let Some(dir) = &s.dir {
        let _ = std::fs::remove_dir_all(dir);
    }
    save_options(&s);
}

/// The scan thread: one folder after another until none are waiting.
fn work() {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
    loop {
        let (root, progress) = {
            let mut s = store();
            let Some(root) = s.queue.pop_front() else {
                s.worker = false;
                s.running = None;
                return;
            };
            let progress = Arc::new(Progress::default());
            s.running = Some(Running {
                root: root.clone(),
                progress: progress.clone(),
                started: Instant::now(),
            });
            (root, progress)
        };
        let t0 = Instant::now();
        // From `\\?\`, so folders whose names end in a space or a dot are
        // read as they are; the prefix comes off the keys again below.
        let found = sizes::scan(&btu_shell::verbatim(&root), threads, &progress);
        let took = t0.elapsed();
        let mut s = store();
        s.running = None;
        match found {
            None => s.last = Some(format!("Stopped scanning {root}")),
            Some(found) => {
                let at = now();
                let fresh: HashMap<String, Size> = found
                    .into_iter()
                    .map(|(p, t)| {
                        let size = Size { bytes: t.bytes, files: t.files, dirs: t.dirs, at };
                        (key(&plain(&p.to_string_lossy())), size)
                    })
                    .collect();
                merge(&mut s, &root, fresh);
                let errors = progress.errors.load(Ordering::Relaxed);
                let total = get_locked(&s, &root);
                s.last = Some(format!(
                    "Scanned {root}: {} in {} files, {}{}",
                    human_bytes(total.map_or(0, |t| t.bytes)),
                    total.map_or(0, |t| t.files),
                    took_words(took),
                    if errors > 0 { format!(", {errors} folders could not be read") } else { String::new() }
                ));
            }
        }
        s.generation += 1;
        if let Some(c) = &s.ctx {
            c.request_repaint();
        }
        drop(s);
        if let Some(f) = drive_file(&key(&root)) {
            save(&f);
        }
    }
}

/// A path read under a `\\?\` root, as it is shown and kept.
fn plain(p: &str) -> String {
    if let Some(unc) = p.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
    }
}

fn get_locked(s: &Store, path: &str) -> Option<Size> {
    s.sizes.get(&key(path)).copied()
}

fn took_words(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("took {:.1} s", d.as_secs_f32())
    } else {
        format!("took {} min {} s", secs / 60, secs % 60)
    }
}

/// Put a fresh scan of `root` in place of what was known under it, and
/// correct the folders above it by the difference.
fn merge(s: &mut Store, root: &str, fresh: HashMap<String, Size>) {
    let rk = key(root);
    let old = s.sizes.get(&rk).copied();
    let new = fresh.get(&rk).copied();
    s.sizes.retain(|k, _| !inside(k, &rk));
    s.sizes.extend(fresh);
    // A folder not known before under one that is was made since that
    // was scanned: all of it is new to the folders above.
    match (new, old) {
        (Some(new), Some(old)) => adjust_above(s, &rk, new, old),
        (Some(new), None) => adjust_above(s, &rk, whole(new), ZERO),
        _ => {}
    }
    add_root(&mut s.roots, root);
}

/// Correct the folders above `k` (known ones) for it going from `old` to `new`.
fn adjust_above(s: &mut Store, k: &str, new: Size, old: Size) {
    let mut p = Path::new(k).parent();
    while let Some(parent) = p {
        if let Some(up) = s.sizes.get_mut(&key(&parent.to_string_lossy())) {
            up.bytes = (up.bytes + new.bytes).saturating_sub(old.bytes);
            up.files = (up.files + new.files).saturating_sub(old.files);
            up.dirs = (up.dirs + new.dirs).saturating_sub(old.dirs);
        }
        p = parent.parent();
    }
}

const ZERO: Size = Size { bytes: 0, files: 0, dirs: 0, at: 0 };

/// A folder's size as the folders above count it: itself too.
fn whole(z: Size) -> Size {
    Size { dirs: z.dirs + 1, ..z }
}

/// Whether `dir` has a size, or anything above or below it has: changes
/// under it may then alter sizes shown.
pub fn covers(dir: &str) -> bool {
    let k = key(dir);
    let s = store();
    s.roots.iter().any(|r| {
        let r = key(r);
        inside(&k, &r) || inside(&r, &k)
    })
}

/// Whether sizes under `dir` are kept up to date on their own as things
/// change: only on physical disks inside the PC, not on network shares or
/// drives attached over USB and the like (scanning those is left to the
/// user).
pub fn follows(dir: &str) -> bool {
    btu_scan::partitions::internal(dir)
}

/// Whether changes are applied now (the window is in front, or that isn't
/// needed). Changes seen meanwhile wait.
pub fn set_live(on: bool) {
    let held = {
        let mut s = store();
        if s.live == on {
            return;
        }
        s.live = on;
        if on && !s.dirty.is_empty() {
            start_live(&mut s);
        }
        std::mem::take(&mut s.held)
    };
    for (w, b) in held {
        changed(&w, b);
    }
}

fn start_live(s: &mut Store) {
    if !s.live_worker {
        s.live_worker = true;
        if std::thread::Builder::new().name("sizes-live".into()).spawn(live_work).is_err() {
            s.live_worker = false;
        }
    }
}

fn parent_key(k: &str) -> Option<String> {
    Path::new(k).parent().map(|p| key(&p.to_string_lossy())).filter(|p| p != k)
}

/// Changes seen under `watched` (a folder shown): correct the sizes they
/// touch. Folders deleted, renamed or moved are dealt with at once; the
/// folders whose own files changed are counted again shortly (just those
/// folders, not what is under them), and new folders are scanned.
pub fn changed(watched: &str, batch: btu_shell::watch::Batch) {
    use btu_shell::watch::Change;
    if !follows(watched) {
        return;
    }
    let mut scans = Vec::new();
    {
        let mut s = store();
        if s.loading {
            return;
        }
        if !s.live {
            // Kept for when the window is in front; too many and the folder
            // is scanned again then instead.
            let waiting: usize = s.held.iter().map(|(_, b)| b.changes.len()).sum();
            match s.held.iter_mut().find(|(w, _)| w == watched) {
                Some((_, b)) if waiting + batch.changes.len() > 50_000 => {
                    b.changes.clear();
                    b.overflow = true;
                }
                Some((_, b)) => {
                    b.overflow |= batch.overflow;
                    b.changes.extend(batch.changes);
                }
                None => s.held.push((watched.to_string(), batch)),
            }
            return;
        }
        if batch.overflow {
            // Too much changed to follow: scan it again if that is quick.
            if get_locked(&s, watched).is_some_and(|z| z.files < 200_000) {
                scans.push(watched.to_string());
            }
        }
        let mut touched = false;
        for c in batch.changes {
            match c {
                Change::Added(p) => {
                    let k = key(&p);
                    if let Some(pk) = parent_key(&k).filter(|pk| s.sizes.contains_key(pk)) {
                        if !s.sizes.contains_key(&k) && btu_shell::disk_path(&p).is_dir() {
                            scans.push(p);
                        }
                        s.dirty.insert(pk);
                    }
                }
                Change::Removed(p) => {
                    let k = key(&p);
                    touched |= forget(&mut s, &k);
                    if let Some(pk) = parent_key(&k) {
                        s.dirty.insert(pk);
                    }
                }
                Change::Modified(p) => {
                    let k = key(&p);
                    // A folder's own changes come one by one.
                    if !s.sizes.contains_key(&k)
                        && let Some(pk) = parent_key(&k)
                    {
                        s.dirty.insert(pk);
                    }
                }
                Change::Renamed(a, b) => {
                    let (ka, kb) = (key(&a), key(&b));
                    if s.sizes.contains_key(&ka) {
                        rekey(&mut s, &ka, &kb);
                        touched = true;
                    } else if parent_key(&kb).is_some_and(|pk| s.sizes.contains_key(&pk)) && btu_shell::disk_path(&b).is_dir() {
                        scans.push(b);
                    }
                    s.dirty.extend(parent_key(&ka));
                    s.dirty.extend(parent_key(&kb));
                }
            }
        }
        // Only folders with a size are counted again.
        let Store { dirty, sizes, .. } = &mut *s;
        dirty.retain(|d| sizes.contains_key(d));
        if touched {
            bump(&mut s);
        }
        if !s.dirty.is_empty() && s.live {
            start_live(&mut s);
        }
    }
    for p in scans {
        let _ = scan(&p);
    }
}

/// Sizes changed: lists sort again, the window draws them.
fn bump(s: &mut Store) {
    s.generation += 1;
    if let Some(c) = &s.ctx {
        c.request_repaint();
    }
}

/// A folder (`k`) deleted or moved out: take it and what was under it off
/// the folders above. True if it had a size.
fn forget(s: &mut Store, k: &str) -> bool {
    let Some(old) = s.sizes.get(k).copied() else { return false };
    adjust_above(s, k, ZERO, whole(old));
    s.sizes.retain(|x, _| !inside(x, k));
    s.roots.retain(|r| !inside(&key(r), k));
    s.unsaved.extend(drive_file(k));
    true
}

/// A folder renamed or moved from `a` to `b`: its sizes go with it.
fn rekey(s: &mut Store, a: &str, b: &str) {
    let Some(size) = s.sizes.get(a).copied().map(whole) else { return };
    adjust_above(s, a, ZERO, size);
    let moved: Vec<(String, Size)> = s
        .sizes
        .iter()
        .filter(|(x, _)| inside(x, a))
        .map(|(x, v)| (format!("{b}{}", &x[a.len()..]), *v))
        .collect();
    s.sizes.retain(|x, _| !inside(x, a));
    s.sizes.extend(moved);
    adjust_above(s, b, size, ZERO);
    let roots: Vec<String> = s.roots.iter().map(|r| if inside(&key(r), a) { format!("{b}{}", &key(r)[a.len()..]) } else { r.clone() }).collect();
    s.roots = roots;
    s.unsaved.extend(drive_file(a));
    s.unsaved.extend(drive_file(b));
}

/// Count the folders whose own files changed again, while allowed, a
/// little after the changes (they come in bursts).
fn live_work() {
    loop {
        std::thread::sleep(Duration::from_millis(700));
        let todo: Vec<String> = {
            let mut s = store();
            if !s.live || s.dirty.is_empty() {
                s.live_worker = false;
                save_soon(&mut s, true);
                return;
            }
            // Those inside a scan waiting or running are left until it is done.
            let busy: Vec<String> = s.running.iter().map(|r| key(&r.root)).chain(s.queue.iter().map(|q| key(q))).collect();
            let todo: Vec<String> = s.dirty.iter().filter(|d| !busy.iter().any(|b| inside(d, b))).cloned().collect();
            for d in &todo {
                s.dirty.remove(d);
            }
            todo
        };
        let mut counted = Vec::new();
        for d in todo {
            if let Some(c) = sizes::own(&btu_shell::verbatim(&d)) {
                counted.push((d, c));
            }
        }
        let mut s = store();
        if counted.is_empty() {
            continue;
        }
        let at = now();
        for (d, (bytes, files, subdirs)) in counted {
            let Some(cur) = s.sizes.get(&d).copied() else { continue };
            // What the folder held in its subfolders, as known.
            let (mut sb, mut sf) = (0u64, 0u64);
            for sub in &subdirs {
                if let Some(z) = s.sizes.get(&key(&plain(&sub.to_string_lossy()))) {
                    sb += z.bytes;
                    sf += z.files;
                }
            }
            let new = Size { bytes: sb + bytes, files: sf + files, dirs: cur.dirs, at };
            if new.bytes != cur.bytes || new.files != cur.files {
                s.sizes.insert(d.clone(), new);
                adjust_above(&mut s, &d, new, cur);
                s.unsaved.extend(drive_file(&d));
            }
        }
        bump(&mut s);
        save_soon(&mut s, false);
    }
}

/// Write the drives changed since they were last saved: once a minute at
/// most, or now when `now`.
fn save_soon(s: &mut Store, now: bool) {
    if s.unsaved.is_empty() || (!now && s.saved_at.is_some_and(|t| t.elapsed() < Duration::from_secs(60))) {
        return;
    }
    s.saved_at = Some(Instant::now());
    let drives: Vec<String> = s.unsaved.drain().collect();
    std::thread::spawn(move || {
        for d in drives {
            save(&d);
        }
    });
}

/// What is going on, for the status line and the control API.
pub struct Status {
    /// The folder being scanned, files and bytes so far, how long.
    pub running: Option<(String, u64, u64, Duration)>,
    pub queued: Vec<String>,
    pub roots: Vec<String>,
    pub last: Option<String>,
    pub loading: bool,
}

pub fn status() -> Status {
    let s = store();
    Status {
        running: s.running.as_ref().map(|r| {
            (
                r.root.clone(),
                r.progress.files.load(Ordering::Relaxed),
                r.progress.bytes.load(Ordering::Relaxed),
                r.started.elapsed(),
            )
        }),
        queued: s.queue.iter().cloned().collect(),
        roots: s.roots.clone(),
        last: s.last.clone(),
        loading: s.loading,
    }
}

/// The drives, looked up again every 15 s at most (for the menu).
fn drives() -> Vec<btu_scan::drives::Drive> {
    {
        let s = store();
        if let Some((d, at)) = &s.drives
            && at.elapsed() < Duration::from_secs(15)
        {
            return d.clone();
        }
    }
    let d = btu_scan::drives::list();
    store().drives = Some((d.clone(), Instant::now()));
    d
}

/// The colour a size is written in: the big ones stand out.
pub fn color(bytes: u64) -> Color32 {
    const GIB: u64 = 1 << 30;
    if bytes >= 10 * GIB {
        AMBER()
    } else if bytes >= GIB {
        TEXT()
    } else {
        MUTED()
    }
}

/// How big `bytes` is next to `of`, 0 to 1.
pub fn share(bytes: u64, of: Option<u64>) -> Option<f32> {
    of.filter(|&o| o > 0).map(|o| (bytes as f64 / o as f64).clamp(0.0, 1.0) as f32)
}

/// Draw a size right-aligned against `right`, with its share of the parent
/// as a small bar to the left of it (when bars are on and there is room
/// right of `left`). For tree rows.
pub fn paint_right(ui: &egui::Ui, row: egui::Rect, left: f32, right: f32, bytes: u64, of: Option<u64>) {
    const TEXT_W: f32 = 70.0;
    const BAR_W: f32 = 46.0;
    let p = ui.painter();
    let y = row.center().y;
    p.text(
        egui::pos2(right, y),
        egui::Align2::RIGHT_CENTER,
        human_bytes(bytes),
        egui::FontId::proportional(12.0),
        color(bytes),
    );
    let bar_left = right - TEXT_W - BAR_W;
    if bars()
        && bar_left >= left
        && let Some(f) = share(bytes, of)
    {
        let r = egui::Rect::from_min_size(egui::pos2(bar_left, y - 3.0), egui::vec2(BAR_W, 6.0));
        p.rect_filled(r, 2, style::SURFACE2());
        let mut fill = r;
        fill.set_width((BAR_W * f).max(if f > 0.0 { 1.0 } else { 0.0 }));
        p.rect_filled(fill, 2, ACCENT().gamma_multiply(0.85));
    }
}

/// How much room [`paint_right`] takes.
pub fn right_width() -> f32 {
    if bars() { 124.0 } else { 74.0 }
}

/// The parent folder's scanned size (to show a share of).
pub fn parent_bytes(path: &str) -> Option<u64> {
    Path::new(&norm(path)).parent().and_then(|p| get(&p.to_string_lossy())).map(|s| s.bytes)
}

/// "12.3 GiB in 4,012 files and 30 folders, scanned 5 min ago".
pub fn describe(s: &Size) -> String {
    format!("{} {}", human_bytes(s.bytes), detail(s))
}

/// [`describe`] without the size itself.
pub fn detail(s: &Size) -> String {
    format!(
        "in {} files and {} folders, scanned {}",
        thousands(s.files),
        thousands(s.dirs),
        btu_core::time::ago(s.at, now())
    )
}

pub fn thousands(n: u64) -> String {
    let d = n.to_string();
    let mut out = String::new();
    for (i, c) in d.chars().enumerate() {
        if i > 0 && (d.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// The Folder sizes menu and, while scanning, what the scan is up to.
/// `here` is the folder in view (offered for scanning on its own).
pub fn controls(ui: &mut egui::Ui, here: Option<&str>) {
    let st = status();
    let here = here.filter(|h| !h.is_empty() && btu_shell::disk_path(h).is_dir());
    let mut msg: Option<Result<String, String>> = None;
    ui.menu_button(style::label(icon::RULER, "Folder sizes"), |ui| {
        ui.set_min_width(260.0);
        if let Some(h) = here {
            let label = if get(h).is_some() { "Scan this folder again" } else { "Scan this folder" };
            if ui.button(style::label(icon::REFRESH, label)).on_hover_text(h).clicked() {
                msg = Some(scan(h));
                ui.close();
            }
        }
        ui.menu_button(style::label(icon::DRIVE, "Scan a drive"), |ui| {
            ui.set_min_width(240.0);
            for d in drives() {
                let root = norm(&d.root);
                let used = match (d.total, d.free) {
                    (Some(t), Some(f)) => format!("  ({} used)", human_bytes(t.saturating_sub(f))),
                    _ => String::new(),
                };
                let name = if d.label.is_empty() { root.clone() } else { format!("{root}  {}", d.label) };
                let known = get(&root).map(|s| format!(", scanned {}", btu_core::time::ago(s.at, now()))).unwrap_or_default();
                if ui.button(format!("{name}{used}{known}")).clicked() {
                    msg = Some(scan(&root));
                    ui.close();
                }
            }
        });
        if ui
            .add_enabled(!st.roots.is_empty(), egui::Button::new(style::label(icon::SYNC, "Scan everything again")))
            .on_hover_text(if st.roots.is_empty() { "Nothing scanned yet".to_string() } else { st.roots.join("\n") })
            .clicked()
        {
            msg = Some(rescan_all());
            ui.close();
        }
        if ui
            .add_enabled(st.running.is_some() || !st.queued.is_empty(), egui::Button::new(style::label(icon::CLOSE, "Stop scanning")))
            .clicked()
        {
            stop();
            ui.close();
        }
        ui.separator();
        let mut on = bars();
        if ui.checkbox(&mut on, "Show size bars").changed() {
            set_bars(on);
        }
        if ui
            .add_enabled(!st.roots.is_empty(), egui::Button::new(style::label(icon::DELETE, "Forget all sizes")))
            .clicked()
        {
            forget_all();
            ui.close();
        }
        if !st.roots.is_empty() {
            ui.separator();
            ui.label(RichText::new("Scanned").size(11.5).color(MUTED()));
            for r in &st.roots {
                let when = get(r).map(|s| format!("{}, {}", human_bytes(s.bytes), btu_core::time::ago(s.at, now()))).unwrap_or_default();
                ui.label(RichText::new(format!("{r}  ({when})")).size(11.5).color(MUTED()));
            }
        }
    });
    if let Some((root, files, bytes, took)) = &st.running {
        super::busy_marker(ui);
        ui.label(
            RichText::new(format!("Scanning {root}: {} files, {} ({} s)", thousands(*files), human_bytes(*bytes), took.as_secs()))
                .size(11.5)
                .color(MUTED()),
        );
        if !st.queued.is_empty() {
            ui.label(RichText::new(format!("+{} waiting", st.queued.len())).size(11.5).color(MUTED()));
        }
        if style::icon_button(ui, icon::CLOSE, "Stop scanning").clicked() {
            stop();
        }
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    } else if let Some(h) = here.and_then(get) {
        ui.label(RichText::new(describe(&h)).size(11.5).color(MUTED()));
    }
    match msg {
        Some(Err(e)) => {
            ui.ctx().data_mut(|d| d.insert_temp(egui::Id::unique("sizes_msg"), e));
        }
        Some(Ok(_)) => {
            ui.ctx().data_mut(|d| d.remove::<String>(egui::Id::unique("sizes_msg")));
        }
        None => {}
    }
    if let Some(e) = ui.ctx().data(|d| d.get_temp::<String>(egui::Id::unique("sizes_msg"))) {
        ui.colored_label(style::RED(), e);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_respects_folder_boundaries() {
        assert!(inside("c:\\users\\a", "c:\\users"));
        assert!(inside("c:\\users", "c:\\users"));
        assert!(inside("c:\\users", "c:\\"));
        assert!(!inside("c:\\users2", "c:\\users"));
        assert!(!inside("c:\\users", "c:\\users\\a"));
    }

    #[test]
    fn a_rescan_corrects_the_folders_above() {
        let mut s = Store::default();
        let sz = |bytes, files, dirs| Size { bytes, files, dirs, at: 1 };
        s.sizes.insert("c:\\".into(), sz(1000, 10, 3));
        s.sizes.insert("c:\\a".into(), sz(600, 6, 2));
        s.sizes.insert("c:\\a\\b".into(), sz(400, 4, 1));
        s.sizes.insert("c:\\a\\b\\gone".into(), sz(100, 1, 0));
        s.roots = vec!["C:\\".into()];
        let fresh: HashMap<String, Size> = [("c:\\a\\b".to_string(), sz(900, 5, 0))].into();
        merge(&mut s, "C:\\a\\b", fresh);
        assert_eq!(s.sizes["c:\\a\\b"].bytes, 900);
        assert!(!s.sizes.contains_key("c:\\a\\b\\gone"));
        assert_eq!(s.sizes["c:\\a"], sz(1100, 7, 1));
        assert_eq!(s.sizes["c:\\"], sz(1500, 11, 2));
        assert_eq!(s.roots, vec!["C:\\".to_string()]);
    }

    #[test]
    fn roots_keep_only_the_outermost() {
        let mut r = vec!["D:\\x\\y".to_string()];
        add_root(&mut r, "D:\\x");
        add_root(&mut r, "D:\\x\\z");
        add_root(&mut r, "C:\\");
        assert_eq!(r, vec!["C:\\".to_string(), "D:\\x".to_string()]);
    }

    #[test]
    fn saved_sizes_load_back() {
        let dir = std::env::temp_dir().join(format!("btu-sizes-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("c.tsv"), "100\t2\t1\t50\tc:\\a\nbad line\n7\t1\t0\t50\tc:\\a\\b\n").unwrap();
        std::fs::write(dir.join("roots.txt"), "C:\\a\n").unwrap();
        let (sizes, roots) = load(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(sizes.len(), 2);
        assert_eq!(sizes["c:\\a"], Size { bytes: 100, files: 2, dirs: 1, at: 50 });
        assert_eq!(roots, vec!["C:\\a".to_string()]);
        assert_eq!(drive_file("c:\\a").as_deref(), Some("c.tsv"));
        assert_eq!(drive_file("\\\\server\\share"), None);
    }

    #[test]
    fn numbers_get_thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1272763), "1,272,763");
    }

    #[test]
    fn everythings_sizes_replace_those_it_had_for_the_folder() {
        let mut s = Store::default();
        let k = key("X:\\Data");
        let dir = |s: &mut Store| {
            s.ev_dirs.insert(k.clone(), EvDir { path: "X:\\Data".into(), wanted: Instant::now(), live: true, asked: None, force: true, served: false });
        };
        dir(&mut s);
        s.ev.insert(key("X:\\Other\\keep"), 5);
        ev_take(&mut s, &k, Some(vec![("X:\\Data\\a".into(), 10), ("X:\\Data\\b".into(), 20)]));
        assert!(s.ev_dirs[&k].served && !s.ev_dirs[&k].force);
        assert_eq!(s.ev.get(&key("X:\\Data\\a")), Some(&10));
        let g = s.generation;
        // The same again: nothing to redraw.
        ev_take(&mut s, &k, Some(vec![("X:\\Data\\a".into(), 10), ("X:\\Data\\b".into(), 20)]));
        assert_eq!(s.generation, g);
        // b deleted, a grew.
        ev_take(&mut s, &k, Some(vec![("X:\\Data\\a".into(), 11)]));
        assert_eq!((s.ev.get(&key("X:\\Data\\a")), s.ev.get(&key("X:\\Data\\b"))), (Some(&11), None));
        assert!(s.generation > g);
        // Everything closed or stopped keeping folder sizes: back to scans.
        ev_take(&mut s, &k, None);
        assert!(!s.ev_dirs[&k].served);
        assert_eq!(s.ev.get(&key("X:\\Data\\a")), None);
        assert_eq!(s.ev.get(&key("X:\\Other\\keep")), Some(&5));
    }

    /// Wait until `f` holds, failing after 10 s.
    fn until(what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed().as_secs() < 10, "never: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn changes_correct_the_sizes_without_scanning_everything_again() {
        use btu_shell::watch::{Batch, Change};
        let base = std::env::temp_dir().join(format!("btu-live-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a")).unwrap();
        std::fs::create_dir_all(base.join("b")).unwrap();
        std::fs::write(base.join("a").join("f"), [0u8; 100]).unwrap();
        std::fs::write(base.join("b").join("g"), [0u8; 50]).unwrap();
        let p = |rel: &str| if rel.is_empty() { base.to_string_lossy().into_owned() } else { base.join(rel).to_string_lossy().into_owned() };
        let bytes = |rel: &str| get(&p(rel)).map(|z| z.bytes);
        let batch = |c: Change| Batch { changes: vec![c], ..Batch::default() };
        scan(&p("")).unwrap();
        until("scanned", || bytes("") == Some(150));
        set_live(true);

        // A file written: its folder and those above count it.
        std::fs::write(base.join("a").join("h"), [0u8; 30]).unwrap();
        changed(&p(""), batch(Change::Added(p("a\\h"))));
        until("file added", || bytes("") == Some(180) && bytes("a") == Some(130));
        assert_eq!(get(&p("")).map(|z| z.files), Some(3));

        // A folder deleted: taken off at once.
        std::fs::remove_dir_all(base.join("b")).unwrap();
        changed(&p(""), batch(Change::Removed(p("b"))));
        until("folder deleted", || bytes("") == Some(130) && bytes("b").is_none());

        // A folder renamed: its size goes with it.
        std::fs::rename(base.join("a"), base.join("c")).unwrap();
        changed(&p(""), batch(Change::Renamed(p("a"), p("c"))));
        until("folder renamed", || bytes("c") == Some(130) && bytes("a").is_none() && bytes("") == Some(130));

        // A new folder: scanned, and added to the one above.
        std::fs::create_dir_all(base.join("d")).unwrap();
        std::fs::write(base.join("d").join("x"), [0u8; 7]).unwrap();
        changed(&p(""), batch(Change::Added(p("d"))));
        until("folder added", || bytes("d") == Some(7) && bytes("") == Some(137));
        // Folders under it: c and d.
        assert_eq!(get(&p("")).map(|z| z.dirs), Some(2));

        std::fs::remove_dir_all(&base).unwrap();
    }
}
