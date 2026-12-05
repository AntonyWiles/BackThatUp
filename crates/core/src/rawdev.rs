//! A disk or partition opened for overlapped I/O, so a restore keeps
//! several writes in flight at once: a disk given one request at a time
//! waits between them, and SSDs only reach full speed with a queue.
//!
//! Writes are copied into aligned buffers (unbuffered handles need them)
//! and queued; [`Device::write_at`] returns once a write is under way. An
//! error is reported by a later call. Reads and [`Device::flush`] wait for
//! every write first.

use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_IO_PENDING, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers,
    OPEN_EXISTING, ReadFile, WriteFile,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::CreateEventW;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
/// Bytes per write; larger writes are split.
const SLOT: usize = 1 << 20;
/// Writes in flight at once.
const DEPTH: usize = 16;
const ALIGN: usize = 4096;

struct Slot {
    buf: *mut u8,
    /// Boxed: Windows keeps a pointer to it while the write runs.
    ov: Box<OVERLAPPED>,
    event: HANDLE,
    pos: u64,
    len: usize,
}

/// A device open for reading and writing, with overlapped I/O.
pub struct Device {
    h: HANDLE,
    slots: Vec<Slot>,
    free: Vec<usize>,
    /// Slots being written, oldest first.
    busy: VecDeque<usize>,
    /// The first write that failed, not reported yet.
    failed: Option<io::Error>,
    ctl_event: HANDLE,
}

fn layout() -> Layout {
    Layout::from_size_align(SLOT, ALIGN).expect("valid layout")
}

fn ov_at(pos: u64, event: HANDLE) -> OVERLAPPED {
    let mut ov = OVERLAPPED::default();
    ov.Anonymous.Anonymous.Offset = pos as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (pos >> 32) as u32;
    ov.hEvent = event;
    ov
}

fn new_event() -> io::Result<HANDLE> {
    let e = unsafe { CreateEventW(null(), 1, 0, null()) };
    if e.is_null() { Err(io::Error::last_os_error()) } else { Ok(e) }
}

impl Device {
    /// Open `path` (`\\.\PhysicalDrive1`, `\\.\F:`) for reading and
    /// writing, with `flags` (such as `FILE_FLAG_NO_BUFFERING`) besides
    /// overlapped I/O.
    pub fn open(path: &str, flags: u32) -> io::Result<Device> {
        let w: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let h = unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                flags | FILE_FLAG_OVERLAPPED,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut d = Device { h, slots: Vec::new(), free: Vec::new(), busy: VecDeque::new(), failed: None, ctl_event: null_mut() };
        d.ctl_event = new_event()?;
        for i in 0..DEPTH {
            let event = new_event()?;
            let buf = unsafe { alloc_zeroed(layout()) };
            if buf.is_null() {
                unsafe { CloseHandle(event) };
                return Err(io::Error::new(io::ErrorKind::OutOfMemory, "no memory for disk buffers"));
            }
            d.slots.push(Slot { buf, ov: Box::new(OVERLAPPED::default()), event, pos: 0, len: 0 });
            d.free.push(i);
        }
        Ok(d)
    }

    /// The raw handle, for calls that are not I/O.
    pub fn handle(&self) -> HANDLE {
        self.h
    }

    /// A device control call, waited for. Returns the bytes put in `out`.
    pub fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<u32> {
        let mut ov = ov_at(0, self.ctl_event);
        let mut n = 0u32;
        let ok = unsafe {
            DeviceIoControl(
                self.h,
                code,
                if input.is_empty() { null() } else { input.as_ptr().cast::<c_void>() },
                input.len() as u32,
                if out.is_empty() { null_mut() } else { out.as_mut_ptr().cast::<c_void>() },
                out.len() as u32,
                &mut n,
                &mut ov,
            )
        };
        if ok == 0 {
            if unsafe { GetLastError() } != ERROR_IO_PENDING {
                return Err(io::Error::last_os_error());
            }
            if unsafe { GetOverlappedResult(self.h, &ov, &mut n, 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(n)
    }

    /// Wait for slot `s`'s write to finish.
    fn complete(&mut self, s: usize) -> io::Result<()> {
        let slot = &self.slots[s];
        let mut n = 0u32;
        if unsafe { GetOverlappedResult(self.h, &*slot.ov, &mut n, 1) } == 0 {
            let e = io::Error::last_os_error();
            return Err(io::Error::new(e.kind(), format!("writing at {:#x}: {e}", slot.pos)));
        }
        if n as usize != slot.len {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                format!("writing at {:#x}: {n} of {} bytes written", slot.pos, slot.len),
            ));
        }
        Ok(())
    }

    /// Wait for the oldest write; keep its error for later.
    fn retire_oldest(&mut self) {
        if let Some(s) = self.busy.pop_front() {
            if let Err(e) = self.complete(s)
                && self.failed.is_none()
            {
                self.failed = Some(e);
            }
            self.free.push(s);
        }
    }

    /// Queue `data` to be written at `pos`. With an unbuffered handle both
    /// must be whole sectors.
    pub fn write_at(&mut self, pos: u64, data: &[u8]) -> io::Result<()> {
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        for (k, chunk) in data.chunks(SLOT).enumerate() {
            while self.free.is_empty() {
                self.retire_oldest();
            }
            if let Some(e) = self.failed.take() {
                return Err(e);
            }
            let s = self.free.pop().expect("a free slot");
            let at = pos + (k * SLOT) as u64;
            let slot = &mut self.slots[s];
            // SAFETY: the buffer is SLOT bytes and not in use (slot is free).
            unsafe { std::ptr::copy_nonoverlapping(chunk.as_ptr(), slot.buf, chunk.len()) };
            slot.pos = at;
            slot.len = chunk.len();
            *slot.ov = ov_at(at, slot.event);
            let ok = unsafe { WriteFile(self.h, slot.buf, chunk.len() as u32, null_mut(), &mut *slot.ov) };
            if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
                let e = io::Error::last_os_error();
                self.free.push(s);
                return Err(io::Error::new(e.kind(), format!("writing at {at:#x}: {e}")));
            }
            self.busy.push_back(s);
        }
        Ok(())
    }

    /// Wait for every write; the first error, if any.
    pub fn wait_all(&mut self) -> io::Result<()> {
        while !self.busy.is_empty() {
            self.retire_oldest();
        }
        match self.failed.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Wait for every write and have the device keep them.
    pub fn flush(&mut self) -> io::Result<()> {
        self.wait_all()?;
        if unsafe { FlushFileBuffers(self.h) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Read into `out` from `pos`, after every write has finished. Returns
    /// the bytes read: fewer at the end of the device.
    pub fn read_at(&mut self, pos: u64, out: &mut [u8]) -> io::Result<usize> {
        self.wait_all()?;
        let s = self.free[0];
        let mut done = 0usize;
        while done < out.len() {
            let want = (out.len() - done).min(SLOT);
            let at = pos + done as u64;
            let slot = &mut self.slots[s];
            *slot.ov = ov_at(at, slot.event);
            let mut n = 0u32;
            let ok = unsafe { ReadFile(self.h, slot.buf, want as u32, null_mut(), &mut *slot.ov) };
            let ok = if ok == 0 {
                match unsafe { GetLastError() } {
                    ERROR_IO_PENDING => unsafe { GetOverlappedResult(self.h, &*slot.ov, &mut n, 1) },
                    _ => 0,
                }
            } else {
                unsafe { GetOverlappedResult(self.h, &*slot.ov, &mut n, 1) }
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
                    break;
                }
                return Err(io::Error::new(e.kind(), format!("reading at {at:#x}: {e}")));
            }
            let n = n as usize;
            // SAFETY: the read put n <= want bytes in the buffer.
            unsafe { std::ptr::copy_nonoverlapping(slot.buf, out[done..].as_mut_ptr(), n) };
            done += n;
            if n < want {
                break;
            }
        }
        Ok(done)
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        // Buffers stay until Windows is done with them.
        let _ = self.wait_all();
        for s in self.slots.drain(..) {
            unsafe {
                dealloc(s.buf, layout());
                CloseHandle(s.event);
            }
        }
        unsafe {
            if !self.ctl_event.is_null() {
                CloseHandle(self.ctl_event);
            }
            CloseHandle(self.h);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_queue_and_read_back() {
        let dir = std::env::temp_dir().join(format!("btu-rawdev-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("dev.bin");
        std::fs::write(&path, vec![0u8; 24 << 20]).unwrap();
        {
            let mut d = Device::open(path.to_str().unwrap(), 0).unwrap();
            // Out of order, larger than a slot, and more than DEPTH writes.
            for i in (0..20u64).rev() {
                d.write_at(i << 20, &vec![i as u8 + 1; 1 << 20]).unwrap();
            }
            d.write_at(20 << 20, &vec![0xAB; 3 << 20]).unwrap();
            d.flush().unwrap();
            let mut buf = vec![0u8; 24 << 20];
            assert_eq!(d.read_at(0, &mut buf).unwrap(), 24 << 20);
            for i in 0..20usize {
                assert!(buf[i << 20..(i + 1) << 20].iter().all(|&b| b == i as u8 + 1), "block {i}");
            }
            assert!(buf[20 << 20..23 << 20].iter().all(|&b| b == 0xAB));
            assert!(buf[23 << 20..].iter().all(|&b| b == 0));
            // Past the end.
            let mut tail = vec![0u8; 2 << 20];
            assert_eq!(d.read_at(23 << 20, &mut tail).unwrap(), 1 << 20);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
