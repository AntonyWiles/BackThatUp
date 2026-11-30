//! Volume Shadow Copy (VSS) snapshots.
//!
//! [`ShadowSet::create`] takes a point-in-time, read-only copy of every
//! volume the given folders live on. Files are then read from the copy,
//! so files that are open, locked or changing are captured whole and
//! consistent with each other. Dropping the set deletes the copies.
//!
//! The snapshots are non-persistent: if the process dies, Windows deletes
//! them, so nothing is ever left behind.
//!
//! Neither `windows` nor `windows-sys` has `IVssBackupComponents` (it is a
//! C++ interface without metadata), so it is called through its vtable,
//! in the order `vsbackup.h` declares it. The whole COM conversation runs
//! on one thread of its own, which also keeps the snapshots alive until
//! the set is dropped. That way it works the same from the CLI and from
//! the GUI, whose threads may already be in another COM apartment.
//!
//! Needs administrator rights.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::mpsc;
use std::thread::JoinHandle;

use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
use windows_sys::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoInitializeSecurity, CoUninitialize,
    EOAC_DYNAMIC_CLOAKING, RPC_C_AUTHN_LEVEL_PKT_PRIVACY, RPC_C_IMP_LEVEL_IDENTIFY,
};
use windows_sys::core::GUID;

type Hresult = i32;

const VSS_S_ASYNC_FINISHED: Hresult = 0x0004_230A;
const VSS_CTX_BACKUP: i32 = 0;
const VSS_BT_COPY: i32 = 5;
const INFINITE: u32 = u32::MAX;
const GUID_NULL: GUID = GUID::from_u128(0);

#[repr(C)]
struct SnapshotProp {
    snapshot_id: GUID,
    snapshot_set_id: GUID,
    snapshots_count: i32,
    snapshot_device_object: *mut u16,
    original_volume_name: *mut u16,
    originating_machine: *mut u16,
    service_machine: *mut u16,
    exposed_name: *mut u16,
    exposed_path: *mut u16,
    provider_id: GUID,
    snapshot_attributes: i32,
    creation_timestamp: i64,
    status: i32,
}

#[link(name = "vssapi.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn CreateVssBackupComponentsInternal(out: *mut *mut c_void) -> Hresult;
    fn VssFreeSnapshotPropertiesInternal(prop: *mut SnapshotProp);
}

/// One shadow copy: the volume it is of and where to read it.
#[derive(Debug, Clone)]
pub struct Shadow {
    /// Mount point of the original volume, with a trailing `\` (`C:\`).
    pub volume: String,
    /// The copy's device path, `\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopyN`.
    pub device: String,
}

/// What Hyper-V did for a VM whose disks were in the copy.
#[derive(Debug, Clone)]
pub struct VmCopy {
    /// The VM's name, as Hyper-V gives it.
    pub name: String,
    /// The guest flushed its writes for the copy (a clean copy), rather
    /// than the copy being taken under it (as after a power cut).
    pub clean: bool,
    /// Why not, when not.
    pub why: String,
}

/// Shadow copies of the volumes some folders are on. Deleted on drop.
pub struct ShadowSet {
    shadows: Vec<Shadow>,
    /// VMs Hyper-V was asked about ([`ShadowSet::create_with`]).
    pub vms: Vec<VmCopy>,
    /// Hyper-V was asked and couldn't (no Hyper-V writer, or it failed):
    /// the copy was taken without it.
    pub hyperv_declined: Option<String>,
    /// Folders whose volume can't be shadow-copied (network shares, FAT
    /// drives), with the reason. [`ShadowSet::map`] returns `None` for them.
    pub unsupported: Vec<(String, String)>,
    /// Unix nanoseconds just before the copies were taken.
    pub taken_ns: u64,
    stop: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl ShadowSet {
    /// Take shadow copies of the volumes `paths` are on, one per volume,
    /// all at the same instant. Fails if none of them can be copied.
    pub fn create<P: AsRef<Path>>(paths: &[P]) -> Result<ShadowSet, String> {
        Self::create_with(paths, &[])
    }

    /// [`ShadowSet::create`], also asking Hyper-V to have the guests whose
    /// disk files are among `vm_disks` flush their writes for the copy.
    ///
    /// Only VMs Hyper-V can copy while they run ("Online" in its
    /// metadata) are asked: the others would be put in a saved state for
    /// a moment, so they are left alone and copied as they are. If Hyper-V
    /// can't do it (no Hyper-V, a VM with a GPU partition that can't have
    /// checkpoints), the copy is taken without it.
    pub fn create_with<P: AsRef<Path>>(paths: &[P], vm_disks: &[PathBuf]) -> Result<ShadowSet, String> {
        let vm_disks: Vec<String> = vm_disks.iter().map(|p| plain(p).to_string_lossy().to_lowercase()).collect();
        let mut volumes: Vec<String> = Vec::new();
        let mut by_path: Vec<(String, String)> = Vec::new();
        let mut unsupported = Vec::new();
        for p in paths {
            let p = plain(p.as_ref());
            let shown = p.display().to_string();
            match volume_of(&p) {
                Ok(v) => {
                    if !volumes.iter().any(|x| x.eq_ignore_ascii_case(&v)) {
                        volumes.push(v.clone());
                    }
                    by_path.push((shown, v));
                }
                Err(e) => unsupported.push((shown, e)),
            }
        }
        if volumes.is_empty() {
            return Err(match unsupported.first() {
                Some((p, e)) => format!("{p}: {e}"),
                None => "nothing to shadow-copy".into(),
            });
        }

        let (res_tx, res_rx) = mpsc::channel();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let worker = std::thread::Builder::new()
            .name("vss".into())
            .spawn(move || worker(volumes, vm_disks, res_tx, stop_rx))
            .map_err(|e| format!("could not start the shadow copy thread: {e}"))?;
        let created = match res_rx.recv() {
            Ok(r) => r,
            Err(_) => Err("the shadow copy thread stopped unexpectedly".into()),
        };
        let (shadows, refused, taken_ns, vms, hyperv_declined) = match created {
            Ok(c) => c,
            Err(e) => {
                drop(stop_tx);
                let _ = worker.join();
                return Err(e);
            }
        };
        for (path, vol) in by_path {
            if let Some((_, why)) = refused.iter().find(|(v, _)| v.eq_ignore_ascii_case(&vol)) {
                unsupported.push((path, why.clone()));
            }
        }
        Ok(ShadowSet {
            shadows,
            vms,
            hyperv_declined,
            unsupported,
            taken_ns,
            stop: Some(stop_tx),
            worker: Some(worker),
        })
    }

    pub fn shadows(&self) -> &[Shadow] {
        &self.shadows
    }

    /// Where to read `path` from in the shadow copies, or `None` if its
    /// volume was not copied.
    pub fn map(&self, path: &Path) -> Option<PathBuf> {
        let p = plain(path);
        let s = p.to_str()?;
        let shadow = self
            .shadows
            .iter()
            .filter(|sh| starts_with_ignore_case(s, &sh.volume))
            .max_by_key(|sh| sh.volume.len())?;
        let rest = &s[shadow.volume.len()..];
        Some(PathBuf::from(format!("{}\\{}", shadow.device, rest)))
    }
}

impl Drop for ShadowSet {
    fn drop(&mut self) {
        // Closing the channel tells the worker to finish and release the
        // copies; joining waits until they are gone.
        self.stop.take();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

type Created = (Vec<Shadow>, Vec<(String, String)>, u64, Vec<VmCopy>, Option<String>);

fn worker(volumes: Vec<String>, vm_disks: Vec<String>, res: mpsc::Sender<Result<Created, String>>, stop: mpsc::Receiver<()>) {
    unsafe {
        let hr = CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32);
        if hr < 0 {
            let _ = res.send(Err(format!("COM could not start: {}", describe(hr))));
            return;
        }
        // VSS writers call back into this process; they need to be allowed
        // to. Fails harmlessly if the process already set its security.
        let _ = CoInitializeSecurity(
            null_mut(),
            -1,
            std::ptr::null(),
            std::ptr::null(),
            RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            RPC_C_IMP_LEVEL_IDENTIFY,
            std::ptr::null(),
            EOAC_DYNAMIC_CLOAKING as u32,
            std::ptr::null(),
        );
        // With Hyper-V first, if asked; without it if that fails.
        let mut declined: Option<String> = None;
        let tries: &[bool] = if vm_disks.is_empty() { &[false] } else { &[true, false] };
        for &with_vms in tries {
            let bc = match Backup::create() {
                Ok(bc) => bc,
                Err(e) => {
                    let _ = res.send(Err(e));
                    break;
                }
            };
            let disks: &[String] = if with_vms { &vm_disks } else { &[] };
            match bc.snapshot(&volumes, disks) {
                Ok((sh, refused, t, vms, _)) => {
                    let _ = res.send(Ok((sh, refused, t, vms, declined.take())));
                    // Hold the copies until the set is dropped.
                    let _ = stop.recv();
                    bc.complete();
                    // Releasing the object deletes the (non-persistent) copies.
                    drop(bc);
                    break;
                }
                Err(e) if with_vms => {
                    bc.abort();
                    drop(bc);
                    declined = Some(e);
                }
                Err(e) => {
                    bc.abort();
                    let _ = res.send(Err(e));
                    break;
                }
            }
        }
        CoUninitialize();
    }
}

/// An `IVssBackupComponents` pointer, and the Hyper-V components added
/// to it (to report as backed up when done).
struct Backup(*mut c_void, std::cell::RefCell<Vec<Component>>);

/// A writer component to back up.
struct Component {
    instance: GUID,
    writer: GUID,
    kind: i32,
    logical: Vec<u16>,
    name: Vec<u16>,
}

fn same_guid(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

/// The Hyper-V VSS writer.
const HYPERV_WRITER: GUID = GUID::from_u128(0x66841cd4_6ded_4f4b_8f17_fd23f8ddc3de);

/// `VSS_COMPONENTINFO`.
#[repr(C)]
struct ComponentInfo {
    kind: i32,
    logical_path: *mut u16,
    component_name: *mut u16,
    caption: *mut u16,
    icon: *mut u8,
    icon_len: u32,
    restore_metadata: u8,
    notify_on_backup_complete: u8,
    selectable: u8,
    selectable_for_restore: u8,
    flags: u32,
    files: u32,
    databases: u32,
    log_files: u32,
    dependencies: u32,
}

#[link(name = "oleaut32")]
unsafe extern "system" {
    fn SysFreeString(s: *mut u16);
}

/// Vtable slots of `IVssBackupComponents` (after IUnknown's 0-2).
mod slot {
    pub const RELEASE: usize = 2;
    pub const INITIALIZE_FOR_BACKUP: usize = 5;
    pub const SET_BACKUP_STATE: usize = 6;
    pub const GATHER_WRITER_METADATA: usize = 9;
    pub const GET_WRITER_METADATA_COUNT: usize = 10;
    pub const GET_WRITER_METADATA: usize = 11;
    pub const FREE_WRITER_METADATA: usize = 12;
    pub const ADD_COMPONENT: usize = 13;
    pub const SET_BACKUP_SUCCEEDED: usize = 20;
    // IVssExamineWriterMetadata
    pub const WM_GET_IDENTITY: usize = 3;
    pub const WM_GET_FILE_COUNTS: usize = 4;
    pub const WM_GET_COMPONENT: usize = 7;
    // IVssWMComponent
    pub const C_GET_INFO: usize = 3;
    pub const C_FREE_INFO: usize = 4;
    pub const C_GET_FILE: usize = 5;
    // IVssWMFiledesc
    pub const F_GET_PATH: usize = 3;
    pub const F_GET_FILESPEC: usize = 4;
    pub const PREPARE_FOR_BACKUP: usize = 14;
    pub const ABORT_BACKUP: usize = 15;
    pub const BACKUP_COMPLETE: usize = 27;
    pub const SET_CONTEXT: usize = 35;
    pub const START_SNAPSHOT_SET: usize = 36;
    pub const ADD_TO_SNAPSHOT_SET: usize = 37;
    pub const DO_SNAPSHOT_SET: usize = 38;
    pub const GET_SNAPSHOT_PROPERTIES: usize = 42;
    pub const IS_VOLUME_SUPPORTED: usize = 44;
    // IVssAsync
    pub const ASYNC_WAIT: usize = 4;
    pub const ASYNC_QUERY_STATUS: usize = 5;
}

/// The function pointer in slot `i` of a COM object's vtable.
unsafe fn method<F: Copy>(obj: *mut c_void, i: usize) -> F {
    unsafe {
        let vtable = *(obj as *const *const *const c_void);
        let f = *vtable.add(i);
        std::mem::transmute_copy::<*const c_void, F>(&f)
    }
}

type FnThis = unsafe extern "system" fn(*mut c_void) -> Hresult;
type FnAsync = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult;

impl Backup {
    unsafe fn create() -> Result<Backup, String> {
        let mut p = null_mut();
        let hr = unsafe { CreateVssBackupComponentsInternal(&mut p) };
        if hr < 0 || p.is_null() {
            return Err(format!("could not start a shadow copy: {}", describe(hr)));
        }
        Ok(Backup(p, std::cell::RefCell::new(Vec::new())))
    }

    /// Add the Hyper-V components (VMs) whose files include one of
    /// `disks` (lowercase paths). Only VMs it can copy while running
    /// ("Online\\..." captions) are added; the rest are listed as not.
    unsafe fn add_vms(&self, disks: &[String]) -> Result<Vec<VmCopy>, String> {
        unsafe {
            let p = self.0;
            let mut out = Vec::new();
            let mut count: u32 = 0;
            let hr = method::<unsafe extern "system" fn(*mut c_void, *mut u32) -> Hresult>(p, slot::GET_WRITER_METADATA_COUNT)(p, &mut count);
            self.check("count writers", hr)?;
            let mut found = false;
            for i in 0..count {
                let mut instance = GUID_NULL;
                let mut wm: *mut c_void = null_mut();
                let hr = method::<unsafe extern "system" fn(*mut c_void, u32, *mut GUID, *mut *mut c_void) -> Hresult>(
                    p,
                    slot::GET_WRITER_METADATA,
                )(p, i, &mut instance, &mut wm);
                if hr < 0 || wm.is_null() {
                    continue;
                }
                let mut inst2 = GUID_NULL;
                let mut writer = GUID_NULL;
                let mut wname: *mut u16 = null_mut();
                let (mut usage, mut source) = (0i32, 0i32);
                let hr = method::<
                    unsafe extern "system" fn(*mut c_void, *mut GUID, *mut GUID, *mut *mut u16, *mut i32, *mut i32) -> Hresult,
                >(wm, slot::WM_GET_IDENTITY)(wm, &mut inst2, &mut writer, &mut wname, &mut usage, &mut source);
                if !wname.is_null() {
                    SysFreeString(wname);
                }
                if hr < 0 || !same_guid(&writer, &HYPERV_WRITER) {
                    method::<FnThis>(wm, slot::RELEASE)(wm);
                    continue;
                }
                found = true;
                let (mut inc, mut exc, mut comps) = (0u32, 0u32, 0u32);
                let hr = method::<unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32, *mut u32) -> Hresult>(
                    wm,
                    slot::WM_GET_FILE_COUNTS,
                )(wm, &mut inc, &mut exc, &mut comps);
                if hr >= 0 {
                    for c in 0..comps {
                        let mut comp: *mut c_void = null_mut();
                        let hr = method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hresult>(
                            wm,
                            slot::WM_GET_COMPONENT,
                        )(wm, c, &mut comp);
                        if hr < 0 || comp.is_null() {
                            continue;
                        }
                        if let Some(v) = self.consider(comp, instance, writer, disks) {
                            out.push(v);
                        }
                        method::<FnThis>(comp, slot::RELEASE)(comp);
                    }
                }
                method::<FnThis>(wm, slot::RELEASE)(wm);
            }
            method::<FnThis>(p, slot::FREE_WRITER_METADATA)(p);
            if !found {
                return Err("Hyper-V isn't running on this PC".into());
            }
            Ok(out)
        }
    }

    /// One Hyper-V component: does it hold one of `disks`? Add it if it
    /// can be copied online.
    unsafe fn consider(&self, comp: *mut c_void, instance: GUID, writer: GUID, disks: &[String]) -> Option<VmCopy> {
        unsafe {
            let mut info: *mut ComponentInfo = null_mut();
            let hr = method::<unsafe extern "system" fn(*mut c_void, *mut *mut ComponentInfo) -> Hresult>(comp, slot::C_GET_INFO)(comp, &mut info);
            if hr < 0 || info.is_null() {
                return None;
            }
            let ci = &*info;
            let caption = from_wide(ci.caption);
            let logical = from_wide(ci.logical_path);
            let name = from_wide(ci.component_name);
            let kind = ci.kind;
            let nfiles = ci.files;
            method::<unsafe extern "system" fn(*mut c_void, *mut ComponentInfo) -> Hresult>(comp, slot::C_FREE_INFO)(comp, info);
            let mut ours = false;
            for f in 0..nfiles {
                let mut fd: *mut c_void = null_mut();
                let hr = method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hresult>(comp, slot::C_GET_FILE)(comp, f, &mut fd);
                if hr < 0 || fd.is_null() {
                    continue;
                }
                let mut path: *mut u16 = null_mut();
                let mut spec: *mut u16 = null_mut();
                method::<unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> Hresult>(fd, slot::F_GET_PATH)(fd, &mut path);
                method::<unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> Hresult>(fd, slot::F_GET_FILESPEC)(fd, &mut spec);
                let full = format!("{}\\{}", from_wide(path).trim_end_matches('\\'), from_wide(spec)).to_lowercase();
                if !path.is_null() {
                    SysFreeString(path);
                }
                if !spec.is_null() {
                    SysFreeString(spec);
                }
                method::<FnThis>(fd, slot::RELEASE)(fd);
                if disks.contains(&full) {
                    ours = true;
                }
            }
            if !ours {
                return None;
            }
            let (online, vm) = match caption.split_once('\\') {
                Some((how, vm)) => (
                    how.eq_ignore_ascii_case("Online") || how.eq_ignore_ascii_case("Backup Using Child Partition Snapshot"),
                    vm.to_string(),
                ),
                None => (false, caption.clone()),
            };
            if !online {
                return Some(VmCopy {
                    name: vm,
                    clean: false,
                    why: "Hyper-V would have to pause it (saved state), so it wasn't asked".into(),
                });
            }
            let logical_w = wide(&logical);
            let name_w = wide(&name);
            let hr = method::<unsafe extern "system" fn(*mut c_void, GUID, GUID, i32, *const u16, *const u16) -> Hresult>(
                self.0,
                slot::ADD_COMPONENT,
            )(
                self.0,
                instance,
                writer,
                kind,
                if logical.is_empty() { std::ptr::null() } else { logical_w.as_ptr() },
                name_w.as_ptr(),
            );
            if hr < 0 {
                return Some(VmCopy { name: vm, clean: false, why: format!("Hyper-V refused it ({})", describe(hr)) });
            }
            self.1.borrow_mut().push(Component { instance, writer, kind, logical: logical_w, name: name_w });
            Some(VmCopy { name: vm, clean: true, why: String::new() })
        }
    }

    unsafe fn check(&self, what: &str, hr: Hresult) -> Result<(), String> {
        if hr < 0 {
            Err(format!("shadow copy failed ({what}): {}", describe(hr)))
        } else {
            Ok(())
        }
    }

    /// Run an asynchronous step (one that returns an `IVssAsync`) to the end.
    unsafe fn run_async(&self, what: &str, i: usize) -> Result<(), String> {
        unsafe {
            let mut a = null_mut();
            let hr = method::<FnAsync>(self.0, i)(self.0, &mut a);
            self.check(what, hr)?;
            if a.is_null() {
                return Ok(());
            }
            let hr = method::<unsafe extern "system" fn(*mut c_void, u32) -> Hresult>(
                a,
                slot::ASYNC_WAIT,
            )(a, INFINITE);
            let mut status: Hresult = 0;
            let hr2 = if hr >= 0 {
                method::<unsafe extern "system" fn(*mut c_void, *mut Hresult, *mut i32) -> Hresult>(
                    a,
                    slot::ASYNC_QUERY_STATUS,
                )(a, &mut status, null_mut())
            } else {
                hr
            };
            method::<FnThis>(a, slot::RELEASE)(a);
            self.check(what, hr2)?;
            if status == VSS_S_ASYNC_FINISHED {
                Ok(())
            } else if status < 0 {
                self.check(what, status)
            } else {
                Err(format!("shadow copy failed ({what}): did not finish (0x{status:08X})"))
            }
        }
    }

    unsafe fn snapshot(&self, volumes: &[String], vm_disks: &[String]) -> Result<Created, String> {
        unsafe {
            let p = self.0;
            let hr = method::<unsafe extern "system" fn(*mut c_void, *const u16) -> Hresult>(
                p,
                slot::INITIALIZE_FOR_BACKUP,
            )(p, std::ptr::null());
            self.check("initialise", hr)?;
            let hr = method::<unsafe extern "system" fn(*mut c_void, i32) -> Hresult>(
                p,
                slot::SET_CONTEXT,
            )(p, VSS_CTX_BACKUP);
            self.check("set context", hr)?;
            // A copy backup: other backup programs' history (and things
            // like SQL Server log truncation) are left alone.
            let hr = method::<unsafe extern "system" fn(*mut c_void, u8, u8, i32, u8) -> Hresult>(
                p,
                slot::SET_BACKUP_STATE,
            )(p, u8::from(!vm_disks.is_empty()), 0, VSS_BT_COPY, 0);
            self.check("set backup state", hr)?;
            self.run_async("ask writers", slot::GATHER_WRITER_METADATA)?;
            let vms = if vm_disks.is_empty() { Vec::new() } else { self.add_vms(vm_disks)? };

            let mut set_id = GUID_NULL;
            let hr = method::<unsafe extern "system" fn(*mut c_void, *mut GUID) -> Hresult>(
                p,
                slot::START_SNAPSHOT_SET,
            )(p, &mut set_id);
            self.check("start", hr)?;

            let mut added: Vec<(String, GUID)> = Vec::new();
            let mut refused: Vec<(String, String)> = Vec::new();
            for v in volumes {
                let w = wide(v);
                let mut ok: i32 = 0;
                let hr = method::<
                    unsafe extern "system" fn(*mut c_void, GUID, *const u16, *mut i32) -> Hresult,
                >(p, slot::IS_VOLUME_SUPPORTED)(p, GUID_NULL, w.as_ptr(), &mut ok);
                if hr < 0 || ok == 0 {
                    refused.push((
                        v.clone(),
                        if hr < 0 {
                            describe(hr)
                        } else {
                            "this drive does not support shadow copies".into()
                        },
                    ));
                    continue;
                }
                let mut id = GUID_NULL;
                let hr = method::<
                    unsafe extern "system" fn(*mut c_void, *const u16, GUID, *mut GUID) -> Hresult,
                >(p, slot::ADD_TO_SNAPSHOT_SET)(p, w.as_ptr(), GUID_NULL, &mut id);
                if hr < 0 {
                    refused.push((v.clone(), describe(hr)));
                    continue;
                }
                added.push((v.clone(), id));
            }
            if added.is_empty() {
                let (v, e) = &refused[0];
                return Err(format!("{v}: {e}"));
            }

            self.run_async("prepare", slot::PREPARE_FOR_BACKUP)?;
            let taken_ns = now_ns();
            self.run_async("take snapshot", slot::DO_SNAPSHOT_SET)?;

            let mut shadows = Vec::new();
            for (volume, id) in added {
                let mut prop: SnapshotProp = std::mem::zeroed();
                let hr = method::<
                    unsafe extern "system" fn(*mut c_void, GUID, *mut SnapshotProp) -> Hresult,
                >(p, slot::GET_SNAPSHOT_PROPERTIES)(p, id, &mut prop);
                self.check("read snapshot properties", hr)?;
                let device = from_wide(prop.snapshot_device_object);
                VssFreeSnapshotPropertiesInternal(&mut prop);
                if device.is_empty() {
                    return Err(format!("shadow copy of {volume} has no device path"));
                }
                shadows.push(Shadow { volume, device });
            }
            Ok((shadows, refused, taken_ns, vms, None))
        }
    }

    unsafe fn complete(&self) {
        unsafe {
            for c in self.1.borrow().iter() {
                method::<unsafe extern "system" fn(*mut c_void, GUID, GUID, i32, *const u16, *const u16, u8) -> Hresult>(
                    self.0,
                    slot::SET_BACKUP_SUCCEEDED,
                )(
                    self.0,
                    c.instance,
                    c.writer,
                    c.kind,
                    if c.logical.len() <= 1 { std::ptr::null() } else { c.logical.as_ptr() },
                    c.name.as_ptr(),
                    1,
                );
            }
            let _ = self.run_async("complete", slot::BACKUP_COMPLETE);
        }
    }

    unsafe fn abort(&self) {
        unsafe {
            method::<FnThis>(self.0, slot::ABORT_BACKUP)(self.0);
        }
    }
}

impl Drop for Backup {
    fn drop(&mut self) {
        unsafe {
            method::<FnThis>(self.0, slot::RELEASE)(self.0);
        }
    }
}

/// The mount point of the volume `path` is on, with a trailing `\`.
fn volume_of(path: &Path) -> Result<String, String> {
    let s = path
        .to_str()
        .ok_or_else(|| "path is not valid Unicode".to_string())?;
    // A volume without a drive letter, addressed by its GUID path.
    if s.len() >= 11 && s[..11].eq_ignore_ascii_case(r"\\?\Volume{") {
        let end = s.find('}').ok_or_else(|| "bad volume path".to_string())?;
        return Ok(format!("{}\\", &s[..=end]));
    }
    if s.starts_with(r"\\") {
        return Err("network folders can't be shadow-copied".into());
    }
    let w = wide(s);
    let mut buf = vec![0u16; 1024];
    let ok = unsafe { GetVolumePathNameW(w.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        return Err(format!(
            "could not find its drive: {}",
            std::io::Error::last_os_error()
        ));
    }
    let mut v = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
    if !v.ends_with('\\') {
        v.push('\\');
    }
    Ok(v)
}

/// `path` made absolute, without a `\\?\` prefix.
fn plain(path: &Path) -> PathBuf {
    let p = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match p.to_str() {
        Some(s) if s.starts_with(r"\\?\UNC\") => PathBuf::from(format!(r"\\{}", &s[8..])),
        Some(s) if s.starts_with(r"\\?\") && s.as_bytes().get(5) == Some(&b':') => {
            PathBuf::from(&s[4..])
        }
        _ => p,
    }
}

fn starts_with_ignore_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

unsafe fn from_wide(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// A short, readable reason for a failed HRESULT.
fn describe(hr: Hresult) -> String {
    let name = match hr as u32 {
        0x8007_0005 => "access denied (shadow copies need administrator rights)",
        0x8004_230C => "this drive does not support shadow copies",
        0x8004_231F => "not enough free space on the drive for a shadow copy",
        0x8004_2316 => "another shadow copy is being made; try again shortly",
        _ => "",
    };
    if name.is_empty() {
        format!("error 0x{:08X}", hr as u32)
    } else {
        format!("{name} (0x{:08X})", hr as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(shadows: &[(&str, &str)]) -> ShadowSet {
        ShadowSet {
            shadows: shadows
                .iter()
                .map(|(v, d)| Shadow {
                    volume: v.to_string(),
                    device: d.to_string(),
                })
                .collect(),
            vms: Vec::new(),
            hyperv_declined: None,
            unsupported: Vec::new(),
            taken_ns: 0,
            stop: None,
            worker: None,
        }
    }

    #[test]
    fn maps_paths_into_the_copy() {
        let s = set(&[
            (r"C:\", r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3"),
            (r"C:\mnt\data\", r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy4"),
        ]);
        assert_eq!(
            s.map(Path::new(r"c:\Users\me")).unwrap(),
            PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3\Users\me")
        );
        assert_eq!(
            s.map(Path::new(r"C:\")).unwrap(),
            PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3\")
        );
        assert_eq!(
            s.map(Path::new(r"C:\mnt\data\x")).unwrap(),
            PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy4\x")
        );
        assert_eq!(
            s.map(Path::new(r"\\?\C:\Users")).unwrap(),
            PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolumeShadowCopy3\Users")
        );
        assert!(s.map(Path::new(r"D:\x")).is_none());
    }

    #[test]
    fn network_folders_are_refused() {
        assert!(volume_of(Path::new(r"\\server\share\x")).is_err());
    }
}
