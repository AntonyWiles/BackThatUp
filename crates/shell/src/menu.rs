//! Windows' own right-click menu (the classic one, with every shell
//! extension in it: antivirus, editors, archivers...), shown at the
//! pointer for files of one folder or for a folder's background. What is
//! picked there runs through the extension that added it, as in Explorer.

use std::cell::Cell;
use std::ffi::c_void;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{
    CMF_EXTENDEDVERBS, CMF_NORMAL, CMIC_MASK_CONTROL_DOWN, CMIC_MASK_PTINVOKE, CMIC_MASK_SHIFT_DOWN,
    CMINVOKECOMMANDINFOEX, DefSubclassProc, ILFindLastID, ILFree, RemoveWindowSubclass, SHBindToObject, SHBindToParent, SHParseDisplayName,
    SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, GetCursorPos, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM,
    WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR, WM_MENUSELECT, WM_UNINITMENUPOPUP,
};
use windows_sys::core::{GUID, HRESULT};

/// CMIC_MASK_UNICODE (lpVerbW is read).
const CMIC_MASK_UNICODE: u32 = 0x4000;
const IID_ISHELLFOLDER: GUID = GUID::from_u128(0x000214e6_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU: GUID = GUID::from_u128(0x000214e4_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU2: GUID = GUID::from_u128(0x000214f4_0000_0000_c000_000000000046);
const IID_ICONTEXTMENU3: GUID = GUID::from_u128(0xbcfce0a0_ec17_11d0_8d10_00a0c90f2719);

/// First command id handed to the menu; 0 means "nothing picked".
const FIRST: u32 = 1;
const LAST: u32 = 0x7FFF;

#[repr(C)]
struct UnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    _add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct ShellFolderVtbl {
    base: UnknownVtbl,
    _parse_display_name: usize,
    _enum_objects: usize,
    _bind_to_object: usize,
    _bind_to_storage: usize,
    _compare_ids: usize,
    create_view_object: unsafe extern "system" fn(*mut c_void, HWND, *const GUID, *mut *mut c_void) -> HRESULT,
    _get_attributes_of: usize,
    get_ui_object_of: unsafe extern "system" fn(
        *mut c_void,
        HWND,
        u32,
        *const *const ITEMIDLIST,
        *const GUID,
        *mut u32,
        *mut *mut c_void,
    ) -> HRESULT,
}

#[repr(C)]
struct ContextMenuVtbl {
    base: UnknownVtbl,
    query_context_menu: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32) -> HRESULT,
    invoke_command: unsafe extern "system" fn(*mut c_void, *const CMINVOKECOMMANDINFOEX) -> HRESULT,
    _get_command_string: usize,
    handle_menu_msg: unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM) -> HRESULT,
    handle_menu_msg2: unsafe extern "system" fn(*mut c_void, u32, WPARAM, LPARAM, *mut LRESULT) -> HRESULT,
}

/// A COM interface pointer, released on drop.
struct Com(*mut c_void);

impl Com {
    fn vtbl<T>(&self) -> &T {
        // SAFETY: a live interface pointer starts with its vtable pointer;
        // callers pick the vtable type of the interface they asked for.
        unsafe { &**(self.0 as *const *const T) }
    }

    fn query(&self, iid: &GUID) -> Option<Com> {
        let mut out = std::ptr::null_mut();
        // SAFETY: plain QueryInterface on a live object.
        let hr = unsafe { (self.vtbl::<UnknownVtbl>().query_interface)(self.0, iid, &mut out) };
        (hr >= 0 && !out.is_null()).then_some(Com(out))
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: we own one reference to a live object.
        unsafe { (self.vtbl::<UnknownVtbl>().release)(self.0) };
    }
}

/// Owned absolute item ids, freed on drop.
struct Pidls(Vec<*mut ITEMIDLIST>);

impl Drop for Pidls {
    fn drop(&mut self) {
        for &p in &self.0 {
            // SAFETY: each came from SHParseDisplayName and is freed once.
            unsafe { ILFree(p) };
        }
    }
}

fn pidl(path: &str) -> Result<*mut ITEMIDLIST, String> {
    let plain = path.strip_prefix(r"\\?\UNC\").map(|u| format!(r"\\{u}")).unwrap_or_else(|| path.trim_start_matches(r"\\?\").to_string());
    let w = crate::wide(&plain);
    let mut id = std::ptr::null_mut();
    // SAFETY: `w` is NUL-terminated; `id` receives an owned pidl.
    let hr = unsafe { SHParseDisplayName(w.as_ptr(), std::ptr::null_mut(), &mut id, 0, std::ptr::null_mut()) };
    if hr < 0 || id.is_null() {
        return Err(format!("{plain}: Windows can't find it (0x{hr:08X})"));
    }
    Ok(id)
}

/// Windows' menu for `paths`, which must all be in one folder.
pub fn show_for_items(paths: &[String]) -> Result<(), String> {
    if paths.is_empty() {
        return Ok(());
    }
    run(items_menu(paths)?)
}

/// Windows' menu for the empty space of folder `dir` (New, Paste, ...).
pub fn show_for_background(dir: &str) -> Result<(), String> {
    run(background_menu(dir)?)
}

/// Windows' own Paste into folder `dir`, as Explorer does it: it can write
/// out files that are on the clipboard only as contents (copied from a
/// remote desktop or Hyper-V session), with its own progress window.
pub fn paste_into(dir: &str) -> Result<(), String> {
    let cm = background_menu(dir)?;
    // SAFETY: the menu is filled once (some handlers need that before a
    // verb is invoked) and destroyed before returning; `cm` outlives it.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return Err("can't make the menu".into());
        }
        (cm.vtbl::<ContextMenuVtbl>().query_context_menu)(cm.0, menu, 0, FIRST, LAST, CMF_NORMAL);
        let verb = b"paste\0";
        let verb_w = crate::wide("paste");
        let mut info: CMINVOKECOMMANDINFOEX = std::mem::zeroed();
        info.cbSize = size_of::<CMINVOKECOMMANDINFOEX>() as u32;
        info.fMask = CMIC_MASK_UNICODE;
        info.hwnd = crate::owner();
        info.lpVerb = verb.as_ptr();
        info.lpVerbW = verb_w.as_ptr();
        info.nShow = 1; // SW_SHOWNORMAL
        let hr = (cm.vtbl::<ContextMenuVtbl>().invoke_command)(cm.0, &info);
        DestroyMenu(menu);
        if hr < 0 && hr != 0x800704C7u32 as i32 {
            return Err(format!("Windows couldn't paste here (0x{hr:08X})"));
        }
    }
    Ok(())
}

fn items_menu(paths: &[String]) -> Result<Com, String> {
    let parent = |p: &str| std::path::Path::new(p).parent().map(|x| x.to_string_lossy().to_lowercase());
    if !paths.iter().all(|p| parent(p) == parent(&paths[0])) {
        return Err("Windows' menu needs items from one folder".into());
    }
    init();
    let mut ids = Pidls(Vec::new());
    for p in paths {
        ids.0.push(pidl(p)?);
    }
    let mut f: *mut c_void = std::ptr::null_mut();
    let mut first = std::ptr::null_mut();
    // SAFETY: `ids.0[0]` is a live absolute pidl; `first` points into it.
    let hr = unsafe { SHBindToParent(ids.0[0], &IID_ISHELLFOLDER, &mut f, &mut first) };
    if hr < 0 || f.is_null() {
        return Err(format!("Windows has no menu for these items (0x{hr:08X})"));
    }
    let folder = Com(f);
    // The rest share the folder: their last id is the child part.
    let mut kids: Vec<*const ITEMIDLIST> = vec![first];
    // SAFETY: each is a live absolute pidl; the result points into it.
    kids.extend(ids.0[1..].iter().map(|&id| unsafe { ILFindLastID(id) } as *const ITEMIDLIST));
    let mut cm = std::ptr::null_mut();
    // SAFETY: the child pidls live in `ids` until after the call.
    let hr = unsafe {
        (folder.vtbl::<ShellFolderVtbl>().get_ui_object_of)(
            folder.0,
            crate::owner(),
            kids.len() as u32,
            kids.as_ptr(),
            &IID_ICONTEXTMENU,
            std::ptr::null_mut(),
            &mut cm,
        )
    };
    if hr < 0 || cm.is_null() {
        return Err(format!("Windows has no menu for these items (0x{hr:08X})"));
    }
    Ok(Com(cm))
}

fn background_menu(dir: &str) -> Result<Com, String> {
    init();
    let ids = Pidls(vec![pidl(dir)?]);
    let mut f = std::ptr::null_mut();
    // SAFETY: `ids.0[0]` is a live absolute pidl.
    let hr = unsafe { SHBindToObject(std::ptr::null_mut(), ids.0[0], std::ptr::null_mut(), &IID_ISHELLFOLDER, &mut f) };
    if hr < 0 || f.is_null() {
        return Err(format!("{dir}: Windows has no menu for it (0x{hr:08X})"));
    }
    let folder = Com(f);
    let mut cm = std::ptr::null_mut();
    // SAFETY: plain call on a live folder.
    let hr = unsafe { (folder.vtbl::<ShellFolderVtbl>().create_view_object)(folder.0, crate::owner(), &IID_ICONTEXTMENU, &mut cm) };
    if hr < 0 || cm.is_null() {
        return Err(format!("{dir}: Windows has no menu for it (0x{hr:08X})"));
    }
    Ok(Com(cm))
}

fn init() {
    // SAFETY: OLE setup on the UI thread; a second call is counted and harmless.
    unsafe { OleInitialize(std::ptr::null()) };
}

fn key_down(vk: u16) -> bool {
    // SAFETY: plain keyboard state query.
    unsafe { GetKeyState(vk as i32) < 0 }
}

thread_local! {
    /// The menu being shown: its IContextMenu2/3 gets the owner-drawn and
    /// submenu messages while it is up (extensions draw their own icons and
    /// fill their submenus only as they open).
    static ACTIVE: Cell<(*mut c_void, bool)> = const { Cell::new((std::ptr::null_mut(), false)) };
}

const SUBCLASS_ID: usize = 0xB7C1;

unsafe extern "system" fn forward(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, _data: usize) -> LRESULT {
    let (cm, three) = ACTIVE.with(|a| a.get());
    if !cm.is_null() && matches!(msg, WM_INITMENUPOPUP | WM_UNINITMENUPOPUP | WM_DRAWITEM | WM_MEASUREITEM | WM_MENUCHAR | WM_MENUSELECT) {
        // SAFETY: `cm` is live for as long as ACTIVE holds it (cleared
        // before release); the vtable has the methods its IID promises.
        unsafe {
            let v = &**(cm as *const *const ContextMenuVtbl);
            if three {
                let mut r: LRESULT = 0;
                if (v.handle_menu_msg2)(cm, msg, wp, lp, &mut r) >= 0 && msg == WM_MENUCHAR {
                    return r;
                }
            } else if msg != WM_MENUCHAR {
                (v.handle_menu_msg)(cm, msg, wp, lp);
            }
            if matches!(msg, WM_DRAWITEM | WM_MEASUREITEM) {
                return 1;
            }
        }
    }
    // SAFETY: passing the message on to the window's own procedure.
    unsafe { DefSubclassProc(h, msg, wp, lp) }
}

fn run(cm: Com) -> Result<(), String> {
    let owner = crate::owner();
    // SAFETY: Win32 menu calls on the UI thread; the menu is destroyed and
    // the subclass removed before returning, and `cm` outlives both.
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return Err("can't make the menu".into());
        }
        let mut flags = CMF_NORMAL;
        if key_down(VK_SHIFT) {
            flags |= CMF_EXTENDEDVERBS;
        }
        let hr = (cm.vtbl::<ContextMenuVtbl>().query_context_menu)(cm.0, menu, 0, FIRST, LAST, flags);
        if hr < 0 {
            DestroyMenu(menu);
            return Err(format!("Windows couldn't build the menu (0x{hr:08X})"));
        }
        let (extra, three) = match cm.query(&IID_ICONTEXTMENU3) {
            Some(c) => (Some(c), true),
            None => (cm.query(&IID_ICONTEXTMENU2), false),
        };
        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        if let Some(c) = &extra {
            ACTIVE.with(|a| a.set((c.0, three)));
            SetWindowSubclass(owner, Some(forward), SUBCLASS_ID, 0);
        }
        let cmd = TrackPopupMenuEx(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, owner, std::ptr::null()) as u32;
        if extra.is_some() {
            RemoveWindowSubclass(owner, Some(forward), SUBCLASS_ID);
            ACTIVE.with(|a| a.set((std::ptr::null_mut(), false)));
        }
        let result = if cmd >= FIRST {
            let verb = (cmd - FIRST) as usize;
            let mut info: CMINVOKECOMMANDINFOEX = std::mem::zeroed();
            info.cbSize = size_of::<CMINVOKECOMMANDINFOEX>() as u32;
            info.fMask = CMIC_MASK_UNICODE | CMIC_MASK_PTINVOKE;
            if key_down(VK_SHIFT) {
                info.fMask |= CMIC_MASK_SHIFT_DOWN;
            }
            if key_down(VK_CONTROL) {
                info.fMask |= CMIC_MASK_CONTROL_DOWN;
            }
            info.hwnd = owner;
            // MAKEINTRESOURCE: the command's offset as a pointer.
            info.lpVerb = verb as *const u8;
            info.lpVerbW = verb as *const u16;
            info.nShow = 1; // SW_SHOWNORMAL
            info.ptInvoke = pt;
            let hr = (cm.vtbl::<ContextMenuVtbl>().invoke_command)(cm.0, &info);
            // Cancelled by the user (ERROR_CANCELLED) is not a failure.
            if hr < 0 && hr != 0x800704C7u32 as i32 { Err(format!("that menu command failed (0x{hr:08X})")) } else { Ok(()) }
        } else {
            Ok(())
        };
        drop(extra);
        DestroyMenu(menu);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetMenuItemCount;

    /// How many entries Windows puts in its menu, without showing it.
    fn entries(cm: &Com) -> i32 {
        // SAFETY: a throwaway menu filled by a live IContextMenu, then destroyed.
        unsafe {
            let menu = CreatePopupMenu();
            let hr = (cm.vtbl::<ContextMenuVtbl>().query_context_menu)(cm.0, menu, 0, FIRST, LAST, CMF_NORMAL);
            assert!(hr >= 0, "QueryContextMenu 0x{hr:08X}");
            let n = GetMenuItemCount(menu);
            DestroyMenu(menu);
            n
        }
    }

    #[test]
    fn windows_builds_its_menus() {
        let base = std::env::temp_dir().join(format!("btu-shell-menu-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let a = base.join("a.txt");
        let b = base.join("b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let one = items_menu(&[s(&a)]).expect("menu for one file");
        assert!(entries(&one) > 0);
        let two = items_menu(&[s(&a), s(&b)]).expect("menu for two files");
        assert!(entries(&two) > 0);
        let bg = background_menu(&s(&base)).expect("background menu");
        assert!(entries(&bg) > 0);
        assert!(items_menu(&[s(&a), s(&std::env::temp_dir())]).is_err(), "different folders");
        drop((one, two, bg));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
