//! An ext4 partition shown to Windows as a read-only exFAT drive, made on
//! the fly from its files (see `btu_exfat`), so file jobs back up a Linux
//! guest's files with the same code as any folder. Folders and regular
//! files are shown; symbolic links, devices, sockets and pipes are not.

use std::io;

use btu_ext4::Kind;
use btu_vdisk::ReadAt;

struct ExtTree {
    fs: btu_ext4::Fs,
}

fn io_err(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

impl btu_exfat::Tree for ExtTree {
    fn root(&self) -> u64 {
        u64::from(btu_ext4::Fs::ROOT)
    }

    fn list(&mut self, dir: u64) -> io::Result<Vec<btu_exfat::Node>> {
        let ents = self.fs.read_dir(dir as u32).map_err(io_err)?;
        let mut out = Vec::with_capacity(ents.len());
        for e in ents {
            if !matches!(e.kind, Kind::Dir | Kind::File | Kind::Unknown) {
                continue;
            }
            let Ok(st) = self.fs.stat(e.ino) else { continue };
            let dir = match st.kind {
                Kind::Dir => true,
                Kind::File => false,
                _ => continue,
            };
            out.push(btu_exfat::Node {
                id: u64::from(e.ino),
                hidden: e.name.first() == Some(&b'.'),
                name: e.name,
                dir,
                size: if dir { 0 } else { st.size },
                mtime_ns: st.mtime_ns,
                atime_ns: st.atime_ns,
                crtime_ns: st.crtime_ns.unwrap_or(st.ctime_ns),
                read_only: st.mode & 0o222 == 0,
            });
        }
        Ok(out)
    }

    fn read(&mut self, file: u64, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = self.fs.read(file as u32, offset + done as u64, &mut buf[done..]).map_err(io_err)?;
            if n == 0 {
                // Shorter than listed (it can't change here, but be safe).
                buf[done..].fill(0);
                break;
            }
            done += n;
        }
        Ok(())
    }
}

struct Served(btu_exfat::Volume<ExtTree>);

impl btu_mount::gpt::Source for Served {
    fn size(&self) -> u64 {
        self.0.size()
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0.read_at(offset, buf)
    }
}

/// Mount the ext4 file system in `part` as a read-only exFAT drive.
pub fn mount(part: Box<dyn ReadAt>, ident: &str, label: &str) -> Result<btu_mount::Mounted, String> {
    let fs = btu_ext4::Fs::open(Box::new(crate::vdisk::ExtDev(part))).map_err(|e| e.to_string())?;
    let label = if label.is_empty() { "Linux" } else { label };
    let vol = btu_exfat::Volume::build(ExtTree { fs }, label, &mut |_| {}).map_err(|e| e.to_string())?;
    btu_mount::mount_source(Served(vol), ident, None, None)
}
