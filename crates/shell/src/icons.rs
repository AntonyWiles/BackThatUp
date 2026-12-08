//! File and folder icons as the shell draws them, turned into RGBA pixels,
//! and the shell's name for a file type ("Text Document").

use std::ffi::c_void;

use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, SelectObject,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_GetIcon};
use windows_sys::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_TYPENAME,
    SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHGetImageList, SHIL_EXTRALARGE, SHIL_JUMBO,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DI_MASK, DI_NORMAL, DestroyIcon, DrawIconEx, GetSystemMetrics, HICON, SM_CXICON, SM_CXSMICON,
};
use windows_sys::core::GUID;

use crate::{com_init, from_wide, wide};

/// Premultiplied RGBA, row by row.
pub struct Icon {
    pub size: usize,
    pub rgba: Vec<u8>,
    /// Its place in the shell's image list, when known: icons of the same
    /// size and index look the same (most folders share one).
    pub index: Option<i32>,
}

/// Files whose icon is their own, not their type's: these need the file
/// itself read, so they are looked up one by one.
pub fn own_icon(path: &str) -> bool {
    let ext = std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase());
    matches!(
        ext.as_deref(),
        Some("exe" | "lnk" | "ico" | "url" | "cur" | "ani" | "msc" | "appref-ms")
    )
}

fn info(path: &str, dir: bool, by_type: bool, flags: u32) -> Option<SHFILEINFOW> {
    com_init();
    let p = wide(path);
    let attrs = if dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    let flags = flags | if by_type { SHGFI_USEFILEATTRIBUTES } else { 0 };
    // SAFETY: zeroed is a valid SHFILEINFOW for the shell to fill in.
    unsafe {
        let mut sfi: SHFILEINFOW = std::mem::zeroed();
        let ok = SHGetFileInfoW(
            p.as_ptr(),
            attrs,
            &mut sfi,
            std::mem::size_of::<SHFILEINFOW>() as u32,
            flags,
        );
        (ok != 0).then_some(sfi)
    }
}

/// The shell's name for the type of `path` ("Text Document", "File folder").
pub fn type_name(path: &str, dir: bool) -> String {
    info(path, dir, true, SHGFI_TYPENAME)
        .map(|s| from_wide(&s.szTypeName))
        .unwrap_or_default()
}

/// The icon for `path` at `size` pixels. With `by_type` the file isn't
/// read: the icon of its extension (or of any folder) is used.
pub fn icon(path: &str, dir: bool, by_type: bool, size: i32) -> Option<Icon> {
    // SAFETY: plain queries.
    let (small, large) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CXICON)) };
    if size > large
        && let Some(i) = big_icon(path, dir, by_type, size)
    {
        return Some(i);
    }
    let which = if size <= small {
        SHGFI_SMALLICON
    } else {
        SHGFI_LARGEICON
    };
    let sfi = info(path, dir, by_type, SHGFI_ICON | which)?;
    if sfi.hIcon.is_null() {
        return None;
    }
    let out = draw(sfi.hIcon, size.clamp(8, 256)).map(|i| Icon { index: Some(sfi.iIcon), ..i });
    // SAFETY: the shell gave us this icon to destroy.
    unsafe {
        DestroyIcon(sfi.hIcon);
    }
    out
}

/// Icons bigger than the standard large one, from the shell's 48-pixel or
/// 256-pixel image list.
fn big_icon(path: &str, dir: bool, by_type: bool, size: i32) -> Option<Icon> {
    let sfi = info(path, dir, by_type, SHGFI_SYSICONINDEX)?;
    let jumbo = size > 48;
    let i = from_list(if jumbo { SHIL_JUMBO } else { SHIL_EXTRALARGE }, sfi.iIcon, size)?;
    // A type with no 256-pixel image comes back small in the top-left
    // corner: use the 48-pixel one stretched instead.
    let i = if jumbo && !fills(&i) { from_list(SHIL_EXTRALARGE, sfi.iIcon, size).unwrap_or(i) } else { i };
    Some(Icon { index: Some(sfi.iIcon), ..i })
}

/// Whether the drawn pixels reach past the middle of the square.
fn fills(i: &Icon) -> bool {
    let n = i.size;
    i.rgba.as_chunks::<4>().0.iter().enumerate().any(|(k, p)| p[3] > 0 && (k % n > n / 2 || k / n > n / 2))
}

fn from_list(list: u32, index: i32, size: i32) -> Option<Icon> {
    const IID_IIMAGELIST: GUID = GUID::from_u128(0x46eb5926_582e_4017_9fdf_e8998daa0950);
    let mut ppv: *mut c_void = std::ptr::null_mut();
    // SAFETY: SHGetImageList hands back an IImageList, which is documented
    // to be usable as an HIMAGELIST; its reference is released through
    // IUnknown::Release (the third vtable entry) once the icon is taken.
    unsafe {
        if SHGetImageList(list as i32, &IID_IIMAGELIST, &mut ppv) < 0 || ppv.is_null() {
            return None;
        }
        let h = ImageList_GetIcon(ppv as HIMAGELIST, index, ILD_TRANSPARENT);
        let vtbl = *(ppv as *const *const usize);
        let release: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        release(ppv);
        if h.is_null() {
            return None;
        }
        let out = draw(h, size.clamp(8, 256));
        DestroyIcon(h);
        out
    }
}

/// Draw `icon` into a 32-bit bitmap and read the pixels back.
fn draw(icon: HICON, size: i32) -> Option<Icon> {
    let n = size as usize;
    let mut px = paint(icon, size, DI_NORMAL)?;
    // Old icons have no alpha channel: take transparency from the mask.
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        let mask = paint(icon, size, DI_MASK)?;
        for (p, m) in px.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
            p[3] = if m[0] == 0 { 255 } else { 0 };
            if p[3] == 0 {
                p[..3].fill(0);
            }
        }
    }
    // BGRA to RGBA.
    for p in px.chunks_exact_mut(4) {
        p.swap(0, 2);
    }
    Some(Icon { size: n, rgba: px, index: None })
}

fn paint(icon: HICON, size: i32, flags: u32) -> Option<Vec<u8>> {
    let n = size as usize;
    // SAFETY: a memory DC and a top-down 32-bit DIB section of n*n pixels;
    // everything created here is released before returning.
    unsafe {
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return None;
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        std::ptr::write_bytes(bits as *mut u8, 0, n * n * 4);
        let ok = DrawIconEx(dc, 0, 0, icon, size, size, 0, std::ptr::null_mut(), flags);
        let px = std::slice::from_raw_parts(bits as *const u8, n * n * 4).to_vec();
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        (ok != 0).then_some(px)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell can fail an icon asked for on two threads at once (the
    /// program asks from one): the tests take turns.
    static SHELL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn folder_icon_and_type() {
        let _turn = SHELL.lock().unwrap_or_else(|e| e.into_inner());
        let i = icon("C:\\Windows", true, true, 20).expect("folder icon");
        assert_eq!(i.rgba.len(), 20 * 20 * 4);
        assert!(i.rgba.chunks_exact(4).any(|p| p[3] > 0));
        assert!(!type_name("x.txt", false).is_empty());
        let big = icon("C:\\Windows", true, true, 96).expect("big folder icon");
        assert_eq!(big.size, 96);
        assert!(fills(&big));
    }

    #[test]
    fn plain_folders_share_an_icon() {
        let _turn = SHELL.lock().unwrap_or_else(|e| e.into_inner());
        let a = icon("C:\\Windows", true, false, 16).expect("own folder icon");
        let b = icon("C:\\Windows\\System32", true, false, 16).expect("own folder icon");
        assert!(a.index.is_some());
        assert_eq!(a.index, b.index);
        assert_eq!(a.rgba, b.rgba);
    }

    #[test]
    fn own_icons_are_per_file() {
        assert!(own_icon("C:\\a\\b.EXE"));
        assert!(!own_icon("C:\\a\\b.txt"));
    }
}
