//! Mount a version of a partition backup (`.btu`) as a read-only drive.
//!
//! Windows has no user-mode way to add a disk, but it ships an iSCSI
//! initiator. So the backup is served as a disk by a small iSCSI target on
//! 127.0.0.1 ([`iscsi`]), wrapped in a made-up GPT ([`gpt`]), and the
//! initiator is asked to log in to it ([`initiator`]). Windows then sees an
//! ordinary write-protected disk, mounts its file system read-only and
//! gives it a drive letter. Logging in needs administrator rights.

pub mod gpt;
pub mod initiator;
pub mod iscsi;

use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use btu_core::archive::{Archive, VersionReader};

/// A backup version as the partition the disk holds.
struct Partition(VersionReader);

impl gpt::Source for Partition {
    fn size(&self) -> u64 {
        self.0.version.total_bytes
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.seek(SeekFrom::Start(offset))?;
        self.0.read_exact(buf)
    }
}

/// A mounted backup. Dropping it without [`Mounted::unmount`] leaves the
/// disk attached until this process ends.
pub struct Mounted {
    pub letter: String,
    pub disk: u32,
    session: Option<initiator::Session>,
    stop: Arc<AtomicBool>,
    server: Option<JoinHandle<std::io::Result<()>>>,
}

/// Names made from the backup, so the same version always gets the same
/// disk and partition IDs (and Windows gives it the same letter again).
fn ident(path: &Path, version: u32, time: u64, part: usize) -> String {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut s = format!("{}|{version}|{time}", p.display().to_string().to_lowercase());
    if part > 0 {
        s.push_str(&format!("|{part}"));
    }
    s
}

/// Mount version `id` of the backup file `path`: part `part`, or its
/// first volume. Needs administrator rights. `trace`: a file to log every
/// iSCSI request to.
pub fn mount(path: &Path, id: u32, part: Option<usize>, trace: Option<&Path>) -> Result<Mounted, String> {
    let archive = Archive::open(path).map_err(|e| e.to_string())?;
    let part = match part {
        Some(p) => p,
        None => archive.version(id).map_err(|e| e.to_string())?.primary(),
    };
    let reader = archive.part_reader(id, part).map_err(|e| e.to_string())?;
    if reader.part.kind != btu_core::archive::PartKind::Volume {
        return Err(format!("{} is not a partition with files", reader.part.name()));
    }
    let ident = ident(path, id, reader.version.time_ns, part);
    mount_source(Partition(reader), &ident, None, trace)
}

/// Serve `source` (one partition's bytes) as a read-only disk and mount
/// it. `ident` makes the disk's IDs: the same `ident` gets the same disk
/// and partition IDs (and so usually the same letter). With `scratch`,
/// Windows may write to the disk: up to that many bytes, kept in memory and
/// never written to `source` (so it can replay a file system's log as it
/// mounts it). Needs administrator rights.
pub fn mount_source<S: gpt::Source + 'static>(
    source: S,
    ident: &str,
    scratch: Option<usize>,
    trace: Option<&Path>,
) -> Result<Mounted, String> {
    let hash = blake3::hash(ident.as_bytes()).to_hex();
    let disk = gpt::VirtualDisk::new(source, ident, "BackThatUp");
    let info = iscsi::Info {
        name: format!("iqn.2026-11.org.backthatup:mount-{}-{}", &hash[..12], std::process::id()),
        serial: hash[..20].to_uppercase(),
        trace: match trace {
            Some(t) => Some(Arc::new(Mutex::new(
                std::fs::File::create(t).map_err(|e| format!("{}: {e}", t.display()))?,
            ))),
            None => None,
        },
    };
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|e| format!("listening on 127.0.0.1: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let stop = Arc::new(AtomicBool::new(false));
    let dev: Arc<dyn iscsi::Device> = match scratch {
        Some(limit) => Arc::new(iscsi::Scratch::new(Mutex::new(disk), limit)),
        None => Arc::new(Mutex::new(disk)),
    };
    let server = {
        let (info, stop) = (info.clone(), stop.clone());
        std::thread::spawn(move || iscsi::serve(listener, info, dev, stop))
    };
    let mut m = Mounted { letter: String::new(), disk: 0, session: None, stop, server: Some(server) };
    initiator::start_service()?;
    m.session = Some(initiator::login(&info.name, port)?);
    let (disk, letter) = initiator::wait_for_letter(m.session.as_mut().expect("logged in"), Duration::from_secs(45))?;
    m.disk = disk;
    m.letter = letter;
    Ok(m)
}

impl Mounted {
    /// Detach the disk and stop serving it. If Windows won't let go of the
    /// disk (a program has a file on it open), it stays mounted and served.
    pub fn unmount(&mut self) -> Result<(), String> {
        if let Some(s) = self.session.as_mut() {
            s.logout((!self.letter.is_empty()).then_some(self.disk))?;
            self.session = None;
        }
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.server.take() {
            let _ = t.join();
        }
        Ok(())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = self.unmount();
        self.stop.store(true, Ordering::Relaxed);
    }
}
