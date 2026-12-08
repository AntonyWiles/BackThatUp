//! File and folder icons as the shell draws them, turned into RGBA pixels,
//! and the shell's name for a file type ("Text Document").

use std::ffi::c_void;

use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GetDIBits, GetObjectW, HBITMAP, SelectObject,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_GetIcon};
use windows_sys::Win32::UI::Shell::{
    SHCreateItemFromParsingName, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_SMALLICON, SHGFI_SYSICONINDEX,
    SHGFI_TYPENAME, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW, SHGetImageList, SHIL_EXTRALARGE, SHIL_JUMBO,
    SIIGBF_THUMBNAILONLY,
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

/// A file's thumbnail: `w` x `h` premultiplied RGBA, row by row.
pub struct Thumbnail {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

/// The shell's thumbnail of the file at `path` (a photo, a video's frame,
/// a document's first page), fitted within `size` x `size` pixels with its
/// shape kept; a small picture stays small. None for a file the shell has
/// no thumbnail for (it shows an icon instead). Can be slow: it may read
/// and decode the whole file.
pub fn thumbnail(path: &str, size: i32) -> Option<Thumbnail> {
    const IID_ISHELLITEMIMAGEFACTORY: GUID = GUID::from_u128(0xbcc18b79_ba16_442f_80c4_8a59c30c463b);
    #[repr(C)]
    struct Size {
        cx: i32,
        cy: i32,
    }
    #[repr(C)]
    struct FactoryVtbl {
        _qi: usize,
        _add_ref: usize,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_image: unsafe extern "system" fn(*mut c_void, Size, i32, *mut HBITMAP) -> i32,
    }
    com_init();
    let size = size.clamp(8, 1024);
    let p = wide(path);
    let mut f: *mut c_void = std::ptr::null_mut();
    // SAFETY: SHCreateItemFromParsingName hands back an
    // IShellItemImageFactory, called through its vtable and released once;
    // the bitmap it makes is ours to delete.
    unsafe {
        if SHCreateItemFromParsingName(p.as_ptr(), std::ptr::null_mut(), &IID_ISHELLITEMIMAGEFACTORY, &mut f) < 0
            || f.is_null()
        {
            return None;
        }
        let vt = &**(f as *const *const FactoryVtbl);
        let mut bmp: HBITMAP = std::ptr::null_mut();
        let hr = (vt.get_image)(f, Size { cx: size, cy: size }, SIIGBF_THUMBNAILONLY, &mut bmp);
        (vt.release)(f);
        if hr < 0 || bmp.is_null() {
            return None;
        }
        let out = read_bitmap(bmp);
        DeleteObject(bmp);
        out
    }
}

/// The pixels of a bitmap the shell made, as premultiplied RGBA.
fn read_bitmap(bmp: HBITMAP) -> Option<Thumbnail> {
    // SAFETY: GetObjectW fills a BITMAP for a live bitmap; GetDIBits copies
    // its pixels into a buffer of exactly w*h 32-bit pixels, top row first.
    unsafe {
        let mut b: BITMAP = std::mem::zeroed();
        if GetObjectW(bmp, std::mem::size_of::<BITMAP>() as i32, (&raw mut b).cast()) == 0 {
            return None;
        }
        let (w, h) = (b.bmWidth, b.bmHeight.abs());
        if !(1..=4096).contains(&w) || !(1..=4096).contains(&h) {
            return None;
        }
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            ..std::mem::zeroed()
        };
        let mut px = vec![0u8; w as usize * h as usize * 4];
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        if dc.is_null() {
            return None;
        }
        let lines = GetDIBits(dc, bmp, 0, h as u32, px.as_mut_ptr().cast(), &mut bmi, DIB_RGB_COLORS);
        DeleteDC(dc);
        if lines != h {
            return None;
        }
        Some(Thumbnail { w: w as usize, h: h as usize, rgba: to_rgba(px) })
    }
}

/// BGRA as the shell gives it to premultiplied RGBA. A picture with no
/// alpha at all (most photos) comes with it all zero: that is opaque.
fn to_rgba(mut px: Vec<u8>) -> Vec<u8> {
    let opaque = px.as_chunks::<4>().0.iter().all(|p| p[3] == 0);
    for p in px.as_chunks_mut::<4>().0 {
        p.swap(0, 2);
        if opaque {
            p[3] = 255;
        } else {
            // Premultiplied already; a colour above its alpha is not.
            let a = p[3];
            for c in &mut p[..3] {
                *c = (*c).min(a);
            }
        }
    }
    px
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

    /// A made-up 64x32 picture: the left half opaque red, the right half
    /// red at half alpha. Its thumbnail keeps its shape and comes back
    /// premultiplied; a text file has none.
    #[test]
    fn picture_thumbnail() {
        let dir = std::env::temp_dir().join(format!("btu-thumb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pic.png");
        let mut enc = png::Encoder::new(std::fs::File::create(&file).unwrap(), 64, 32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let px: Vec<u8> = (0..64 * 32).flat_map(|i| [255, 0, 0, if i % 64 < 32 { 255 } else { 128 }]).collect();
        enc.write_header().unwrap().write_image_data(&px).unwrap();
        let text = dir.join("note.txt");
        std::fs::write(&text, "hello").unwrap();

        let t = thumbnail(file.to_str().unwrap(), 32).expect("png thumbnail");
        assert_eq!((t.w, t.h), (32, 16), "fitted, shape kept");
        assert_eq!(t.rgba.len(), 32 * 16 * 4);
        let at = |x: usize, y: usize| &t.rgba[(y * 32 + x) * 4..][..4];
        let left = at(4, 8);
        assert!(left[0] > 240 && left[1] < 16 && left[3] == 255, "opaque red: {left:?}");
        let right = at(28, 8);
        assert!((110..=145).contains(&right[3]), "half alpha: {right:?}");
        assert!(right[0] <= right[3] && right[0] >= right[3] - 16, "premultiplied: {right:?}");
        assert!(thumbnail(text.to_str().unwrap(), 32).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opaque_pictures_without_alpha() {
        assert_eq!(to_rgba(vec![1, 2, 3, 0]), vec![3, 2, 1, 255]);
        assert_eq!(to_rgba(vec![200, 50, 90, 100, 0, 0, 0, 0]), vec![90, 50, 100, 100, 0, 0, 0, 0]);
    }

    #[test]
    fn own_icons_are_per_file() {
        assert!(own_icon("C:\\a\\b.EXE"));
        assert!(!own_icon("C:\\a\\b.txt"));
    }
}
