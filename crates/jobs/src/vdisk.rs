//! Virtual disks (`.vhd`, `.vhdx`) as backup sources.
//!
//! A job names what it backs up inside a disk file as a path through it:
//!
//! - `D:\VMs\win.vhdx`: the whole disk (partition jobs);
//! - `D:\VMs\win.vhdx\p3`: partition 3 (`disk` for a file system on the
//!   whole disk, as in WSL's `ext4.vhdx`; `lv-<vg>-<lv>` for an LVM
//!   logical volume);
//! - `D:\VMs\win.vhdx\p3\Users\me`: a folder in it (file jobs).
//!
//! Every run takes a shadow copy of the drives the disk files are on and
//! reads them from it, so it works the same whether the VM is running or
//! not; nothing asks the VM or Hyper-V anything. The checkpoint files
//! built on the disk (`.avhdx` next to it) are followed to the newest, so
//! the backup has what the VM has now.
//!
//! Partition jobs read the partitions straight from the disk files
//! ([`image_part`]). File jobs need the files as a Windows folder: each
//! partition is presented to Windows as a read-only disk through the
//! loopback iSCSI target ([`Mounts`]) and the job reads the drive it gets.
//! Windows reads NTFS, FAT, exFAT and ReFS itself; ext4 is shown to it as
//! an exFAT volume made on the fly from the ext4 files.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use btu_core::Ignore;
use btu_core::partition::ClusterBitmap;
use btu_core::snapshot::PartitionInfo;
use btu_vdisk::{Disk, Fs, Layout, Part, ReadAt};

/// A path into a disk file, split up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VPath {
    /// The disk file.
    pub file: String,
    /// The part (`p3`, `disk`, `lv-vg-root`), or `None` for the whole disk.
    pub part: Option<String>,
    /// The path inside the part, `\` between names, no leading `\`.
    pub inner: String,
}

impl VPath {
    /// The disk file and part, as a source (`D:\VMs\win.vhdx\p3`).
    pub fn part_source(&self) -> String {
        match &self.part {
            Some(p) => format!("{}\\{p}", self.file),
            None => self.file.clone(),
        }
    }
}

fn is_part_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    k == "disk"
        || k.starts_with("lv-")
        || (k.len() > 1 && k.starts_with('p') && k[1..].bytes().all(|b| b.is_ascii_digit()))
}

/// Split a source into disk file, part and inner path, if it goes into a
/// disk file.
pub fn split(s: &str) -> Option<VPath> {
    let s = s.replace('/', "\\");
    let comps: Vec<&str> = s.split('\\').collect();
    for (i, c) in comps.iter().enumerate() {
        if !btu_vdisk::is_disk_file(Path::new(c)) {
            continue;
        }
        let file = comps[..=i].join("\\");
        let rest: Vec<&str> = comps[i + 1..].iter().copied().filter(|c| !c.is_empty()).collect();
        let Some(first) = rest.first() else {
            return Some(VPath { file, part: None, inner: String::new() });
        };
        if !is_part_key(first) {
            // A folder named like a disk file.
            continue;
        }
        return Some(VPath { file, part: Some(first.to_ascii_lowercase()), inner: rest[1..].join("\\") });
    }
    None
}

pub fn is_virtual(s: &str) -> bool {
    split(s).is_some()
}

/// The disk files `sources` reach into, each once.
pub fn disk_files<'a>(sources: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in sources {
        if let Some(v) = split(s)
            && !out.iter().any(|f| f.eq_ignore_ascii_case(&v.file))
        {
            out.push(v.file);
        }
    }
    out
}

/// A disk file opened: its chain and its layout.
pub struct Opened {
    /// The file the job names.
    pub file: PathBuf,
    /// The files read, newest checkpoint first, ending with `file` and its parents.
    pub chain: Vec<PathBuf>,
    pub disk: Arc<Disk>,
    pub layout: Layout,
    holes: Mutex<Option<Holes>>,
}

/// Stretches of a disk stored nowhere, shared.
type Holes = Arc<Vec<(u64, u64)>>;

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

impl Opened {
    /// Open `file` (as named by the job), following checkpoints built on it.
    pub fn open(file: &Path, resolve: btu_vdisk::Resolve) -> Result<Opened, String> {
        let kids = btu_vdisk::newest_child(file, resolve).map_err(|e| e.to_string())?;
        let top = kids.last().cloned().unwrap_or_else(|| file.to_path_buf());
        let disk = Disk::open(&top, resolve).map_err(|e| e.to_string())?;
        let chain = disk.files();
        if !chain.iter().any(|p| same_path(p, file)) {
            return Err(format!("{}: the newest checkpoint next to it doesn't build on it", file.display()));
        }
        let disk = Arc::new(disk);
        let layout = btu_vdisk::parts::layout(disk.clone(), disk.sector_size())
            .map_err(|e| format!("{}: reading its partition table: {e}", file.display()))?;
        Ok(Opened { file: file.to_path_buf(), chain, disk, layout, holes: Mutex::new(None) })
    }

    pub fn part(&self, key: &str) -> Result<&Part, String> {
        self.layout
            .get(key)
            .ok_or_else(|| format!("{}: there is no {key} on this disk (any more)", self.file.display()))
    }

    /// The part's bytes.
    pub fn reader(&self, part: &Part) -> Box<dyn ReadAt> {
        self.layout.open(self.disk.clone(), part)
    }

    /// Stretches of the disk stored nowhere (read as zeroes).
    pub fn holes(&self) -> Arc<Vec<(u64, u64)>> {
        let mut h = self.holes.lock().expect("holes lock");
        h.get_or_insert_with(|| Arc::new(self.disk.holes().unwrap_or_default())).clone()
    }

    /// "win.vhdx" and the like.
    pub fn name(&self) -> String {
        self.file.file_name().map_or_else(|| self.file.display().to_string(), |n| n.to_string_lossy().into_owned())
    }

    /// What the snapshot records about a part.
    pub fn info(&self, part: &Part, cluster_size: u32) -> PartitionInfo {
        let gpt = self.layout.style == "gpt";
        PartitionInfo {
            mount: format!("{}\\{}", self.file.display(), part.key),
            label: part.label.clone(),
            filesystem: part.fs.as_str().to_string(),
            style: self.layout.style.to_string(),
            partition_number: (part.number > 0).then_some(part.number),
            offset: part.start(&self.layout),
            size: part.len,
            sector_size: self.disk.sector_size(),
            cluster_size,
            partition_id: if gpt { part.guid.clone() } else { part.type_id.clone() },
            partition_type: if gpt { part.type_id.clone() } else { String::new() },
            ..Default::default()
        }
    }

    /// The disk's ID as backups record it: the GPT disk GUID, or
    /// `mbr-XXXXXXXX`; for a disk without a table, one made from the file.
    pub fn disk_id(&self) -> String {
        match self.layout.style {
            "gpt" => format!("{{{}}}", self.layout.disk_id.to_lowercase()),
            "mbr" => format!("mbr-{}", self.layout.disk_id.to_lowercase()),
            _ => format!("vdisk-{}", &blake3::hash(self.file.to_string_lossy().to_lowercase().as_bytes()).to_hex()[..16]),
        }
    }
}

/// Paths to shadow-copy so that `files` and every disk file they lead to
/// (parents and checkpoints, which may be on other drives) can be read
/// from the copy. Found by reading the live files; any that can't be read
/// live (Hyper-V has them open) are taken to be on the file's own drive.
pub fn paths_to_copy(files: &[String]) -> Vec<PathBuf> {
    let live = |p: &Path| -> Result<PathBuf, String> { Ok(p.to_path_buf()) };
    let mut out: Vec<PathBuf> = Vec::new();
    for f in files {
        let f = PathBuf::from(f);
        out.push(f.clone());
        if let Ok(o) = Opened::open(&f, &live) {
            out.extend(o.chain);
        }
    }
    out
}

/// Turns paths into paths in the shadow copies.
pub fn resolver(set: &btu_vss::ShadowSet) -> impl Fn(&Path) -> Result<PathBuf, String> + '_ {
    move |p: &Path| set.map(p).ok_or_else(|| format!("{} is on a drive the shadow copy doesn't cover", p.display()))
}

/// Shadow copies of what `files` need, and those disk files opened from them.
pub struct Frozen {
    pub opened: Vec<Opened>,
    pub taken_ns: u64,
    /// What kind of copy it is, in words ("power-cut copy",
    /// "clean copy of VM 'x' (Hyper-V)"), for the run's summary.
    pub copy: String,
    // Last: the copies outlive the files opened from them.
    _set: btu_vss::ShadowSet,
}

impl std::fmt::Debug for Frozen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frozen").field("files", &self.opened.iter().map(|o| &o.file).collect::<Vec<_>>()).finish()
    }
}

impl Frozen {
    /// Shadow-copy `files` and open them. `hyperv`: ask Hyper-V to have
    /// the VMs using them flush their writes first (see
    /// [`btu_vss::ShadowSet::create_with`]).
    pub fn take(files: &[String], hyperv: bool) -> Result<Frozen, String> {
        let want = paths_to_copy(files);
        let vm_disks: &[PathBuf] = if hyperv { &want } else { &[] };
        let set = btu_vss::ShadowSet::create_with(&want, vm_disks)
            .map_err(|e| format!("virtual disks need a shadow copy of their drive: {e}"))?;
        if let Some((p, why)) = set.unsupported.first() {
            return Err(format!("{p}: no shadow copy ({why})"));
        }
        let mut opened = Vec::new();
        {
            let r = resolver(&set);
            for f in files {
                opened.push(Opened::open(Path::new(f), &r)?);
            }
        }
        let copy = copy_words(&set, hyperv);
        Ok(Frozen { opened, taken_ns: set.taken_ns, copy, _set: set })
    }

    pub fn get(&self, file: &str) -> Option<&Opened> {
        self.opened.iter().find(|o| same_path(&o.file, Path::new(file)))
    }
}

/// How the guests' data was caught, in words.
fn copy_words(set: &btu_vss::ShadowSet, hyperv: bool) -> String {
    if !hyperv {
        return "power-cut copy".into();
    }
    if let Some(why) = &set.hyperv_declined {
        return format!("power-cut copy (Hyper-V: {why})");
    }
    if set.vms.is_empty() {
        return "power-cut copy (no Hyper-V VM uses these disks)".into();
    }
    set.vms
        .iter()
        .map(|v| {
            if v.clean {
                format!("clean copy of VM '{}' (Hyper-V)", v.name)
            } else {
                format!("power-cut copy of VM '{}' ({})", v.name, v.why)
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// A part ready for a partition backup.
pub struct ImagePart {
    pub reader: btu_vdisk::Cursor<Box<dyn ReadAt>>,
    pub bitmap: Option<ClusterBitmap>,
    pub excluded: Vec<(u64, u64)>,
    pub excluded_paths: Vec<String>,
    pub info: PartitionInfo,
    /// Problems reading it (kept with the backup).
    pub notes: Vec<String>,
    /// Worth saying, not a problem.
    pub remarks: Vec<String>,
}

/// A bitmap with cluster `c` in use unless it lies wholly in `holes`
/// (relative to the part), ANDed into `base` when there is one.
fn mask_holes(base: Option<ClusterBitmap>, holes: &[(u64, u64)], len: u64, cluster: u64) -> Option<ClusterBitmap> {
    if holes.is_empty() {
        return base;
    }
    let total = len / cluster;
    let mut bm = base.unwrap_or_else(|| ClusterBitmap {
        total_clusters: total,
        cluster_size: cluster,
        file_area_offset: 0,
        bits: vec![0xFF; total.div_ceil(8) as usize],
    });
    for &(a, b) in holes {
        let first = a.div_ceil(cluster);
        let last = (b / cluster).min(bm.total_clusters);
        for c in first..last {
            if let Some(byte) = bm.bits.get_mut((c / 8) as usize) {
                *byte &= !(1 << (c % 8));
            }
        }
    }
    Some(bm)
}

/// Device adapter for the ext4 reader.
pub struct ExtDev(pub Box<dyn ReadAt>);

impl btu_ext4::Device for ExtDev {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
}

/// Open part `key` of `o` for a partition backup: which clusters to read
/// and which to leave out (the job's excluded files, swap contents).
pub fn image_part(o: &Opened, part: &Part, ignore: &Ignore, all_sectors: bool) -> ImagePart {
    let mut notes = Vec::new();
    let mut remarks = Vec::new();
    let reader = o.reader(part);
    let len = part.len;
    let mut cluster = 4096u64;
    let mut bitmap = None;
    let mut excluded = Vec::new();
    let mut excluded_paths = Vec::new();
    let shown = format!("{} {}", o.name(), part.key);
    match part.fs {
        Fs::Ntfs => {
            let mut c = btu_vdisk::Cursor::new(o.reader(part));
            match btu_core::ntfsimg::inspect(&mut c, len, ignore) {
                Ok(i) => {
                    cluster = i.cluster_size;
                    excluded = i.excluded;
                    excluded_paths = i.excluded_paths;
                    notes.extend(i.errors.into_iter().map(|e| format!("{shown}: {e}")));
                    if i.log_clean {
                        bitmap = i.bitmap;
                    } else if i.bitmap.is_some() {
                        remarks.push(format!(
                            "{shown}: NTFS was in use (its log has changes to apply), so its free space was read too"
                        ));
                    }
                }
                Err(e) => notes.push(format!("{shown}: {e}; read in full")),
            }
        }
        Fs::Ext => match btu_ext4::Fs::open(Box::new(ExtDev(o.reader(part)))) {
            Ok(mut fs) => {
                cluster = u64::from(fs.block_size());
                match fs.used_blocks() {
                    Ok(words) => {
                        let total = fs.total_blocks().min(len / cluster);
                        let mut bits = Vec::with_capacity(words.len() * 8);
                        for w in words {
                            bits.extend_from_slice(&w.to_le_bytes());
                        }
                        bits.resize(total.div_ceil(8) as usize, 0);
                        bitmap = Some(ClusterBitmap { total_clusters: total, cluster_size: cluster, file_area_offset: 0, bits });
                    }
                    Err(e) => notes.push(format!("{shown}: its block bitmap can't be read ({e}); read in full")),
                }
            }
            Err(e) => notes.push(format!("{shown}: {e}; read in full")),
        },
        // What's swapped out is no use after a restore: keep only the header.
        Fs::Swap if len > 1 << 20 => excluded.push((1 << 20, len)),
        _ => {}
    }
    if all_sectors {
        bitmap = None;
    } else if let btu_vdisk::parts::Place::Range { start, .. } = part.place {
        let rel: Vec<(u64, u64)> = o
            .holes()
            .iter()
            .filter(|&&(a, b)| b > start && a < start + len)
            .map(|&(a, b)| (a.max(start) - start, b.min(start + len) - start))
            .collect();
        bitmap = mask_holes(bitmap, &rel, len, cluster);
    }
    ImagePart {
        reader: btu_vdisk::Cursor::new(reader),
        bitmap,
        excluded,
        excluded_paths,
        info: o.info(part, cluster as u32),
        notes,
        remarks,
    }
}

/// Raw bytes of a disk region, as a stream (partition tables, gaps).
pub fn region(o: &Opened, start: u64, len: u64) -> btu_vdisk::Cursor<Box<dyn ReadAt>> {
    let s: Box<dyn ReadAt> = Box::new(btu_vdisk::Slice { inner: o.disk.clone(), start, len });
    btu_vdisk::Cursor::new(s)
}

/// A part's bytes for the iSCSI target.
struct Served(Box<dyn ReadAt>);

impl btu_mount::gpt::Source for Served {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
}

/// File-job sources inside disk files, each part presented to Windows as
/// a read-only drive for the run.
pub struct Mounts {
    /// (part source, lowercase, and the drive it got).
    mounts: Vec<(String, btu_mount::Mounted)>,
    pub frozen: Frozen,
}

impl Mounts {
    /// Shadow-copy and mount what `sources` reach into. Sources that
    /// aren't in disk files are left alone.
    pub fn prepare(sources: &[String], hyperv: bool, progress: &mut dyn FnMut(&str)) -> Result<Option<Mounts>, String> {
        let files = disk_files(sources);
        if files.is_empty() {
            return Ok(None);
        }
        progress("making a shadow copy of the virtual disks");
        let frozen = Frozen::take(&files, hyperv)?;
        let mut mounts: Vec<(String, btu_mount::Mounted)> = Vec::new();
        for s in sources {
            let Some(v) = split(s) else { continue };
            let Some(key) = &v.part else {
                return Err(format!("{s}: pick a partition of the disk, or folders in one"));
            };
            let ps = v.part_source().to_lowercase();
            if mounts.iter().any(|(k, _)| *k == ps) {
                continue;
            }
            let o = frozen.get(&v.file).ok_or_else(|| format!("{}: not opened", v.file))?;
            let part = o.part(key)?;
            progress(&format!("opening {} {key}", o.name()));
            let ident = format!("vdisk|{}|{key}|{}", o.file.display().to_string().to_lowercase(), frozen.taken_ns);
            let m = mount_part(o, part, &ident)?;
            mounts.push((ps, m));
        }
        Ok(Some(Mounts { mounts, frozen }))
    }

    /// Where to read `source` from: the folder in the mounted drive, or
    /// `None` if it isn't in a disk file.
    pub fn map(&self, source: &str) -> Option<PathBuf> {
        let v = split(source)?;
        let ps = v.part_source().to_lowercase();
        let (_, m) = self.mounts.iter().find(|(k, _)| *k == ps)?;
        let root = PathBuf::from(format!("{}\\", m.letter.trim_end_matches('\\')));
        Some(if v.inner.is_empty() { root } else { root.join(&v.inner) })
    }

    pub fn taken_ns(&self) -> u64 {
        self.frozen.taken_ns
    }

    /// What kind of copy the files were read from, in words.
    pub fn copy(&self) -> &str {
        &self.frozen.copy
    }
}

/// Most that Windows may write to a mounted NTFS partition (it lives in
/// memory): log replay needs a few MB.
const SCRATCH: usize = 256 << 20;

/// Present `part` to Windows as a read-only drive.
fn mount_part(o: &Opened, part: &Part, ident: &str) -> Result<btu_mount::Mounted, String> {
    let shown = format!("{} {}", o.name(), part.key);
    match part.fs {
        // NTFS caught mid-write has a log to replay: let Windows write (to
        // memory only) as it mounts it, so recent changes are there.
        Fs::Ntfs => btu_mount::mount_source(Served(o.reader(part)), ident, Some(SCRATCH), None),
        f if f.windows_reads() => btu_mount::mount_source(Served(o.reader(part)), ident, None, None),
        Fs::Ext => crate::vext::mount(o.reader(part), ident, &part.label).map_err(|e| format!("{shown}: {e}")),
        Fs::BitLocker => Err(format!(
            "{shown} is BitLocker-encrypted; its files can't be read from outside the VM (a partition backup of it works)"
        )),
        Fs::Unknown => Err(format!("{shown} has no file system this app can read")),
        f => Err(format!("{shown}: {} file systems can't be read yet (a partition backup of it works)", f.as_str())),
    }
}

// ---------------------------------------------------------------- browsing

/// A file or folder inside a disk file, for showing.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Unix seconds.
    pub modified: i64,
    pub hidden: bool,
    pub system: bool,
}

/// An open disk file kept for browsing a while.
struct Session {
    opened: Opened,
    _set: Option<btu_vss::ShadowSet>,
    ntfs: HashMap<String, btu_core::browse::Browser>,
    ext: HashMap<String, btu_ext4::Fs>,
    used: Instant,
}

type Sessions = Mutex<HashMap<String, Arc<Mutex<Session>>>>;

fn sessions() -> &'static Sessions {
    static S: std::sync::OnceLock<Sessions> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Sessions not used for this long are closed (and their shadow copy released).
const IDLE: Duration = Duration::from_secs(300);

fn session(file: &str) -> Result<Arc<Mutex<Session>>, String> {
    let key = file.to_lowercase();
    let mut all = sessions().lock().expect("sessions lock");
    all.retain(|_, s| s.try_lock().map_or(true, |s| s.used.elapsed() < IDLE));
    if let Some(s) = all.get(&key) {
        return Ok(s.clone());
    }
    // The live file first (the VM is off, or doesn't lock it); a shadow
    // copy when it's in use.
    let live = |p: &Path| -> Result<PathBuf, String> { Ok(p.to_path_buf()) };
    let (opened, set) = match Opened::open(Path::new(file), &live) {
        Ok(o) => (o, None),
        Err(e) if !(e.contains("os error 32") || e.contains("os error 33")) => return Err(e),
        Err(_) => {
            let want = paths_to_copy(&[file.to_string()]);
            let set = btu_vss::ShadowSet::create(&want).map_err(|e| format!("{file} is in use and no shadow copy could be made: {e}"))?;
            let o = Opened::open(Path::new(file), &resolver(&set))?;
            (o, Some(set))
        }
    };
    let s = Arc::new(Mutex::new(Session { opened, _set: set, ntfs: HashMap::new(), ext: HashMap::new(), used: Instant::now() }));
    all.insert(key, s.clone());
    Ok(s)
}

/// Forget open disk files, so the next look reads them afresh.
pub fn refresh() {
    sessions().lock().expect("sessions lock").clear();
}

/// The parts of a disk file, for showing (opens it if needed).
pub fn layout(file: &str) -> Result<(String, Layout), String> {
    let s = session(file)?;
    let mut s = s.lock().expect("session lock");
    s.used = Instant::now();
    Ok((s.opened.disk.describe(), s.opened.layout.clone()))
}

/// How a part is named in lists: "p3 · NTFS · Windows · 120 GB".
pub fn part_title(p: &Part) -> String {
    let mut bits = vec![p.key.clone()];
    if !p.fs.as_str().is_empty() {
        bits.push(p.fs.as_str().to_string());
    } else if !p.role().is_empty() {
        bits.push(p.role().to_string());
    }
    let name = if !p.label.is_empty() { &p.label } else { &p.name };
    if !name.is_empty() {
        bits.push(name.clone());
    }
    bits.push(btu_scan::human_bytes(p.len));
    bits.join(" · ")
}

/// Copy a file or folder inside a disk file (NTFS partitions) into the
/// folder `target`, read straight from the disk file.
pub fn copy_out(path: &str, target: &Path) -> Result<u64, String> {
    let v = split(path).ok_or_else(|| format!("{path} is not inside a virtual disk"))?;
    let key = v.part.clone().ok_or("name a partition and a path in it")?;
    let s = session(&v.file)?;
    let s = s.lock().expect("session lock");
    let part = s.opened.part(&key)?.clone();
    if part.fs != Fs::Ntfs {
        return Err(format!("{key}: only NTFS partitions can be copied from"));
    }
    let r = btu_vdisk::Cursor::new(s.opened.reader(&part));
    let mut b = btu_core::browse::Browser::open_reader(Box::new(r)).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(target).map_err(|e| format!("{}: {e}", target.display()))?;
    let st = b.copy_out(&v.inner.replace('\\', "/"), target, false, &mut |_, _| {}).map_err(|e| e.to_string())?;
    if let Some(e) = st.errors.first() {
        return Err(e.clone());
    }
    Ok(st.files)
}

/// The contents of a folder inside a disk file (`file\p3\Users`), or the
/// disk's parts for the disk file itself.
pub fn list(path: &str) -> Result<Vec<Entry>, String> {
    let v = split(path).ok_or_else(|| format!("{path} is not inside a virtual disk"))?;
    let s = session(&v.file)?;
    let mut s = s.lock().expect("session lock");
    s.used = Instant::now();
    let Some(key) = v.part.clone() else {
        return Ok(s
            .opened
            .layout
            .parts
            .iter()
            .filter(|p| p.fs != Fs::Lvm)
            .map(|p| Entry { name: p.key.clone(), dir: true, size: p.len, modified: 0, hidden: false, system: false })
            .collect());
    };
    let part = s.opened.part(&key)?.clone();
    match part.fs {
        Fs::Ntfs => {
            if !s.ntfs.contains_key(&key) {
                let r = btu_vdisk::Cursor::new(s.opened.reader(&part));
                let b = btu_core::browse::Browser::open_reader(Box::new(r)).map_err(|e| e.to_string())?;
                s.ntfs.insert(key.clone(), b);
            }
            let b = s.ntfs.get_mut(&key).expect("just added");
            let inner = v.inner.replace('\\', "/");
            Ok(b.list(&inner)
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|e| Entry { name: e.name, dir: e.dir, size: e.size, modified: e.modified, hidden: e.hidden, system: e.system })
                .collect())
        }
        Fs::Ext => {
            if !s.ext.contains_key(&key) {
                let fs = btu_ext4::Fs::open(Box::new(ExtDev(s.opened.reader(&part)))).map_err(|e| e.to_string())?;
                s.ext.insert(key.clone(), fs);
            }
            let fs = s.ext.get_mut(&key).expect("just added");
            let inner = format!("/{}", v.inner.replace('\\', "/"));
            let ino = fs
                .lookup(&inner)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("{path} is not there"))?;
            let mut out = Vec::new();
            for d in fs.read_dir(ino).map_err(|e| e.to_string())? {
                let name = String::from_utf8_lossy(&d.name).into_owned();
                let (dir, size, modified) = match fs.stat(d.ino) {
                    Ok(st) => (st.kind == btu_ext4::Kind::Dir, st.size, st.mtime_ns / 1_000_000_000),
                    Err(_) => (d.kind == btu_ext4::Kind::Dir, 0, 0),
                };
                // Only folders and files are backed up (links, devices aren't).
                if !matches!(d.kind, btu_ext4::Kind::Dir | btu_ext4::Kind::File | btu_ext4::Kind::Unknown) {
                    continue;
                }
                out.push(Entry { hidden: name.starts_with('.'), name, dir, size, modified, system: false });
            }
            Ok(out)
        }
        f => Err(format!("{} {key}: {} partitions can't be browsed", s.opened.name(), if f.as_str().is_empty() { "these" } else { f.as_str() })),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_split() {
        assert_eq!(split(r"D:\VMs\win.vhdx"), Some(VPath { file: r"D:\VMs\win.vhdx".into(), part: None, inner: String::new() }));
        assert_eq!(
            split(r"D:\VMs\win.vhdx\P3\Users\me"),
            Some(VPath { file: r"D:\VMs\win.vhdx".into(), part: Some("p3".into()), inner: r"Users\me".into() })
        );
        assert_eq!(
            split(r"D:/wsl/ext4.vhdx/disk/home"),
            Some(VPath { file: r"D:\wsl\ext4.vhdx".into(), part: Some("disk".into()), inner: "home".into() })
        );
        assert_eq!(split(r"D:\VMs\a.vhd\lv-vg0-root").unwrap().part.as_deref(), Some("lv-vg0-root"));
        // A folder named like a disk file, with an ordinary folder in it.
        assert_eq!(split(r"D:\odd.vhdx\photos"), None);
        assert_eq!(split(r"D:\VMs\notes.txt"), None);
        assert_eq!(split(r"D:\VMs\win.vhdx\p3").unwrap().part_source(), r"D:\VMs\win.vhdx\p3");
    }

    #[test]
    fn holes_clear_whole_clusters_only() {
        let bm = mask_holes(None, &[(4096, 3 * 4096 + 10)], 8 * 4096, 4096).unwrap();
        assert!(bm.is_allocated(0));
        assert!(!bm.is_allocated(1));
        assert!(!bm.is_allocated(2));
        // Cluster 3 is only partly in the hole.
        assert!(bm.is_allocated(3));
        assert!(bm.is_allocated(7));
    }
}
