//! The Windows "Select Folder" dialog (IFileOpenDialog with FOS_PICKFOLDERS),
//! called through raw COM vtables since windows-sys has no interface types.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows_sys::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows_sys::Win32::UI::Shell::SHCreateItemFromParsingName;
use windows_sys::core::{GUID, HRESULT, PCWSTR, PWSTR};

const CLSID_FILE_OPEN_DIALOG: GUID = GUID::from_u128(0xdc1c5a9c_e88a_4dde_a5a1_60f82a20aef7);
const IID_IFILE_DIALOG: GUID = GUID::from_u128(0x42f85136_db7e_439c_85f1_e4075d135fc8);
const IID_ISHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);

const FOS_PICKFOLDERS: u32 = 0x20;
const FOS_FILEMUSTEXIST: u32 = 0x1000;
const FOS_FORCEFILESYSTEM: u32 = 0x40;
const FOS_PATHMUSTEXIST: u32 = 0x800;
const SIGDN_FILESYSPATH: i32 = 0x8005_8000_u32 as i32;

type Unk = *mut c_void;

/// The main window, so the dialog is owned by it: it then always sits in
/// front of the window instead of opening behind it, where the blocked
/// window looked frozen.
static OWNER: AtomicIsize = AtomicIsize::new(0);

pub fn set_owner(hwnd: isize) {
    OWNER.store(hwnd, Ordering::Relaxed);
}

/// The main window, for dialogs shown from other threads.
pub fn owner_hwnd() -> isize {
    OWNER.load(Ordering::Relaxed)
}

fn owner() -> *mut c_void {
    match OWNER.load(Ordering::Relaxed) {
        0 => unsafe { GetActiveWindow() },
        h => h as *mut c_void,
    }
}

/// IFileDialog's vtable, in declaration order (IUnknown, IModalWindow, IFileDialog).
#[repr(C)]
#[allow(dead_code)]
struct FileDialogVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(Unk) -> u32,
    show: unsafe extern "system" fn(Unk, *mut c_void) -> HRESULT,
    set_file_types: unsafe extern "system" fn(Unk, u32, *const FilterSpec) -> HRESULT,
    set_file_type_index: usize,
    get_file_type_index: usize,
    advise: usize,
    unadvise: usize,
    set_options: unsafe extern "system" fn(Unk, u32) -> HRESULT,
    get_options: unsafe extern "system" fn(Unk, *mut u32) -> HRESULT,
    set_default_folder: usize,
    set_folder: unsafe extern "system" fn(Unk, Unk) -> HRESULT,
    get_folder: usize,
    get_current_selection: usize,
    set_file_name: usize,
    get_file_name: usize,
    set_title: unsafe extern "system" fn(Unk, PCWSTR) -> HRESULT,
    set_ok_button_label: usize,
    set_file_name_label: usize,
    get_result: unsafe extern "system" fn(Unk, *mut Unk) -> HRESULT,
}

/// COMDLG_FILTERSPEC: a name and a pattern list (`*.vhd;*.vhdx`).
#[repr(C)]
struct FilterSpec {
    name: PCWSTR,
    spec: PCWSTR,
}

/// IShellItem's vtable, as far as GetDisplayName.
#[repr(C)]
#[allow(dead_code)]
struct ShellItemVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(Unk) -> u32,
    bind_to_handler: usize,
    get_parent: usize,
    get_display_name: unsafe extern "system" fn(Unk, i32, *mut PWSTR) -> HRESULT,
}

unsafe fn vtbl<T>(obj: Unk) -> &'static T {
    unsafe { &**(obj as *const *const T) }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Show the dialog, starting at `start` if it exists. Blocks until the user
/// picks a folder (`Some`) or cancels (`None`).
pub fn pick_folder(title: &str, start: &str) -> Option<PathBuf> {
    unsafe {
        let init = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let result = show(title, start, None);
        if init >= 0 {
            CoUninitialize();
        }
        result
    }
}

/// The same dialog picking a file of the kind `filter` names (a name and
/// `*.a;*.b`).
pub fn pick_file(title: &str, start: &str, filter: (&str, &str)) -> Option<PathBuf> {
    unsafe {
        let init = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        let result = show(title, start, Some(filter));
        if init >= 0 {
            CoUninitialize();
        }
        result
    }
}

unsafe fn show(title: &str, start: &str, filter: Option<(&str, &str)>) -> Option<PathBuf> {
    unsafe {
        let mut dlg: Unk = null_mut();
        if CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_DIALOG,
            &mut dlg,
        ) < 0
            || dlg.is_null()
        {
            return None;
        }
        let v = vtbl::<FileDialogVtbl>(dlg);
        let mut opts = 0u32;
        (v.get_options)(dlg, &mut opts);
        let pick = if filter.is_some() { FOS_FILEMUSTEXIST } else { FOS_PICKFOLDERS };
        (v.set_options)(dlg, opts | pick | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST);
        let (fname, fspec) = filter.map(|(n, s)| (wide(n), wide(s))).unwrap_or_default();
        if filter.is_some() {
            let spec = FilterSpec { name: fname.as_ptr(), spec: fspec.as_ptr() };
            (v.set_file_types)(dlg, 1, &spec);
        }
        let t = wide(title);
        (v.set_title)(dlg, t.as_ptr());

        // Start at the given folder, or the nearest one that exists.
        let mut dir = PathBuf::from(start.trim());
        while !dir.as_os_str().is_empty() && !dir.is_dir() {
            if !dir.pop() {
                break;
            }
        }
        if dir.is_dir() {
            let w = wide(&dir.to_string_lossy());
            let mut item: Unk = null_mut();
            if SHCreateItemFromParsingName(w.as_ptr(), null_mut(), &IID_ISHELL_ITEM, &mut item) >= 0
                && !item.is_null()
            {
                (v.set_folder)(dlg, item);
                (vtbl::<ShellItemVtbl>(item).release)(item);
            }
        }

        let mut out = None;
        if (v.show)(dlg, owner()) >= 0 {
            let mut item: Unk = null_mut();
            if (v.get_result)(dlg, &mut item) >= 0 && !item.is_null() {
                let iv = vtbl::<ShellItemVtbl>(item);
                let mut name: PWSTR = null_mut();
                if (iv.get_display_name)(item, SIGDN_FILESYSPATH, &mut name) >= 0 && !name.is_null()
                {
                    let len = (0..).take_while(|&i| *name.add(i) != 0).count();
                    out = Some(PathBuf::from(String::from_utf16_lossy(
                        std::slice::from_raw_parts(name, len),
                    )));
                    CoTaskMemFree(name as *const c_void);
                }
                (iv.release)(item);
            }
        }
        (v.release)(dlg);
        out
    }
}
