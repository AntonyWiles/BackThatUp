//! Dragging files out of the window into Explorer or any other program,
//! through the shell's own drag loop (the same data object, drag image and
//! copy/move rules as dragging from Explorer).

use std::ffi::c_void;

use windows_sys::Win32::System::Ole::{DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE, OleInitialize};
use windows_sys::Win32::UI::Shell::Common::ITEMIDLIST;
use windows_sys::Win32::UI::Shell::{ILClone, ILFindLastID, ILFree, ILRemoveLastID, SHCreateDataObject, SHDoDragDrop, SHParseDisplayName};
use windows_sys::core::GUID;

const IID_IDATAOBJECT: GUID = GUID::from_u128(0x0000010e_0000_0000_c000_000000000046);

/// What the program the files were dropped on did with them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dropped {
    Nothing,
    Copied,
    Moved,
    Linked,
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

/// Release a COM object through its IUnknown vtable.
unsafe fn release(p: *mut c_void) {
    #[repr(C)]
    struct Vtbl {
        _qi: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
    }
    // SAFETY: `p` is a live COM interface pointer; its first field is the vtable.
    unsafe { ((**(p as *mut *const Vtbl)).release)(p) };
}

/// Drag `paths` out of the window. Blocks in the shell's drag loop until
/// the mouse button is let go, so call it outside any frame being drawn.
/// The caller must be the window's (STA) thread.
pub fn drag_out(paths: &[String]) -> Result<Dropped, String> {
    if paths.is_empty() {
        return Ok(Dropped::Nothing);
    }
    // SAFETY: OLE setup on the UI thread; a second call is counted and harmless.
    unsafe { OleInitialize(std::ptr::null()) };
    let mut ids = Pidls(Vec::new());
    for p in paths {
        let w = crate::wide(p);
        let mut id = std::ptr::null_mut();
        // SAFETY: `w` is NUL-terminated; `id` receives an owned pidl.
        let hr = unsafe { SHParseDisplayName(w.as_ptr(), std::ptr::null_mut(), &mut id, 0, std::ptr::null_mut()) };
        if hr < 0 || id.is_null() {
            return Err(format!("{p}: can't drag it (0x{hr:08X})"));
        }
        ids.0.push(id);
    }
    let parent = |p: &str| std::path::Path::new(p).parent().map(|x| x.to_string_lossy().to_lowercase());
    let same_parent = paths.iter().all(|p| parent(p) == parent(&paths[0]));
    let mut obj: *mut c_void = std::ptr::null_mut();
    // SAFETY: the pidls stay alive (owned by `ids`/`folder`) until after the call.
    let hr = unsafe {
        if same_parent {
            // The usual case: items of one folder, given relative to it.
            let kids: Vec<*const ITEMIDLIST> = ids.0.iter().map(|&p| ILFindLastID(p) as *const ITEMIDLIST).collect();
            let folder = Pidls(vec![ILClone(ids.0[0])]);
            ILRemoveLastID(folder.0[0]);
            SHCreateDataObject(folder.0[0], kids.len() as u32, kids.as_ptr(), std::ptr::null_mut(), &IID_IDATAOBJECT, &mut obj)
        } else {
            let all: Vec<*const ITEMIDLIST> = ids.0.iter().map(|&p| p as *const ITEMIDLIST).collect();
            SHCreateDataObject(std::ptr::null(), all.len() as u32, all.as_ptr(), std::ptr::null_mut(), &IID_IDATAOBJECT, &mut obj)
        }
    };
    if hr < 0 || obj.is_null() {
        return Err(format!("can't start the drag (0x{hr:08X})"));
    }
    let mut effect: DROPEFFECT = 0;
    // SAFETY: `obj` is a live IDataObject; a null drop source makes the
    // shell supply its own.
    let hr = unsafe {
        let hr = SHDoDragDrop(crate::owner(), obj, std::ptr::null_mut(), DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
        release(obj);
        hr
    };
    if hr < 0 {
        return Err(format!("the drag failed (0x{hr:08X})"));
    }
    // DRAGDROP_S_DROP is 0x40100; DRAGDROP_S_CANCEL 0x40101.
    if hr != 0x40100 {
        return Ok(Dropped::Nothing);
    }
    Ok(if effect & DROPEFFECT_MOVE != 0 {
        Dropped::Moved
    } else if effect & DROPEFFECT_COPY != 0 {
        Dropped::Copied
    } else if effect & DROPEFFECT_LINK != 0 {
        Dropped::Linked
    } else {
        Dropped::Nothing
    })
}
