//! A minimal iSCSI target (RFC 7143): one LUN, no authentication, no
//! digests, error recovery level 0. Enough for the Windows initiator to log
//! in over loopback and read the disk. Writes are refused as
//! write-protected, so Windows mounts the volume read-only, unless the
//! device takes writes ([`Scratch`]: they go to memory, never to the
//! source), which lets Windows replay an NTFS log while mounting.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::gpt::{SECTOR, Source, VirtualDisk};

/// The disk the target serves.
pub trait Device: Send + Sync {
    fn sectors(&self) -> u64;
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Whether [`Device::write`] works; otherwise the disk is write-protected.
    fn writable(&self) -> bool {
        false
    }
    fn write(&self, _lba: u64, _data: &[u8]) -> io::Result<()> {
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "write-protected"))
    }
}

/// A device whose writes are kept in memory, a sector at a time, and read
/// back over it; the device itself is never written. Refuses writes past
/// `limit` bytes of them.
pub struct Scratch<D> {
    inner: D,
    sectors: std::sync::Mutex<HashMap<u64, Box<[u8]>>>,
    limit: usize,
}

impl<D: Device> Scratch<D> {
    pub fn new(inner: D, limit: usize) -> Scratch<D> {
        Scratch { inner, sectors: std::sync::Mutex::new(HashMap::new()), limit }
    }
}

impl<D: Device> Device for Scratch<D> {
    fn sectors(&self) -> u64 {
        self.inner.sectors()
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.inner.read(lba, buf)?;
        let map = self.sectors.lock().expect("scratch lock");
        if !map.is_empty() {
            for (i, chunk) in buf.chunks_mut(SECTOR as usize).enumerate() {
                if let Some(d) = map.get(&(lba + i as u64)) {
                    chunk.copy_from_slice(&d[..chunk.len()]);
                }
            }
        }
        Ok(())
    }
    fn writable(&self) -> bool {
        true
    }
    fn write(&self, lba: u64, data: &[u8]) -> io::Result<()> {
        let mut map = self.sectors.lock().expect("scratch lock");
        let n = data.len().div_ceil(SECTOR as usize);
        if (map.len() + n) * SECTOR as usize > self.limit {
            return Err(io::Error::new(io::ErrorKind::OutOfMemory, "scratch space is full"));
        }
        for (i, chunk) in data.chunks(SECTOR as usize).enumerate() {
            let mut b = vec![0u8; SECTOR as usize];
            b[..chunk.len()].copy_from_slice(chunk);
            map.insert(lba + i as u64, b.into_boxed_slice());
        }
        Ok(())
    }
}

impl<S: Source> Device for Mutex<VirtualDisk<S>> {
    fn sectors(&self) -> u64 {
        self.lock().expect("disk lock").sectors()
    }
    fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
        self.lock().expect("disk lock").read(lba, buf)
    }
}

/// What the target says about itself.
#[derive(Clone)]
pub struct Info {
    /// iSCSI qualified name, e.g. `iqn.2026-11.org.backthatup:mount-1a2b`.
    pub name: String,
    /// Unit serial number (INQUIRY page 80h), up to 32 ASCII characters.
    pub serial: String,
    /// Where to write a line per request, for debugging.
    pub trace: Option<Arc<Mutex<std::fs::File>>>,
}

impl Info {
    fn trace(&self, line: impl FnOnce() -> String) {
        if let Some(f) = &self.trace {
            let mut f = f.lock().expect("trace lock");
            let _ = writeln!(f, "{}", line());
        }
    }
}

/// Our receive limit per PDU, declared at login.
const OUR_MAX_RECV: usize = 256 * 1024;
/// Commands the initiator may have outstanding beyond ExpCmdSN.
const WINDOW: u32 = 64;
/// No single read larger than this.
const MAX_READ: u64 = 32 << 20;

/// Accept connections until `stop` is set. Each runs on its own thread.
pub fn serve(listener: TcpListener, info: Info, dev: Arc<dyn Device>, stop: Arc<AtomicBool>) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((s, _)) => {
                let (info, dev, stop) = (info.clone(), dev.clone(), stop.clone());
                std::thread::spawn(move || {
                    let _ = Conn::new(s, info, dev, stop).and_then(|mut c| c.run());
                });
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn be16(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[..4].try_into().expect("4 bytes"))
}
fn be64(b: &[u8]) -> u64 {
    u64::from_be_bytes(b[..8].try_into().expect("8 bytes"))
}

/// One PDU: the 48-byte basic header and the data segment.
struct Pdu {
    bhs: [u8; 48],
    data: Vec<u8>,
}

impl Pdu {
    fn op(&self) -> u8 {
        self.bhs[0] & 0x3F
    }
    fn immediate(&self) -> bool {
        self.bhs[0] & 0x40 != 0
    }
    fn itt(&self) -> [u8; 4] {
        self.bhs[16..20].try_into().expect("4 bytes")
    }
}

/// How a SCSI command ends.
enum Outcome {
    Data(Vec<u8>),
    Good,
    /// Sense key, additional sense code, qualifier.
    Check(u8, u8, u8),
}

const ILLEGAL: u8 = 0x05;

fn invalid_opcode() -> Outcome {
    Outcome::Check(ILLEGAL, 0x20, 0x00)
}
fn invalid_field() -> Outcome {
    Outcome::Check(ILLEGAL, 0x24, 0x00)
}

struct Conn {
    s: TcpStream,
    info: Info,
    dev: Arc<dyn Device>,
    stop: Arc<AtomicBool>,
    stat_sn: u32,
    exp_cmd_sn: u32,
    /// The initiator's MaxRecvDataSegmentLength: our Data-In PDUs fit it.
    max_send: usize,
    max_burst: usize,
    logged_in: bool,
    discovery: bool,
    declared: bool,
    /// Text of a login request continued over several PDUs.
    pending: Vec<u8>,
    first: bool,
    /// PDUs that came in while waiting for a write's data.
    queued: VecDeque<Pdu>,
    /// The next R2T's target transfer tag.
    ttt: u32,
}

/// Key=value pairs, NUL-separated, in order.
fn parse_keys(data: &[u8]) -> Vec<(String, String)> {
    data.split(|&b| b == 0)
        .filter(|k| !k.is_empty())
        .filter_map(|kv| {
            let s = String::from_utf8_lossy(kv);
            let (k, v) = s.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        })
        .collect()
}

fn put_keys(out: &mut Vec<u8>, keys: &[(String, String)]) {
    for (k, v) in keys {
        out.extend_from_slice(k.as_bytes());
        out.push(b'=');
        out.extend_from_slice(v.as_bytes());
        out.push(0);
    }
}

impl Conn {
    fn new(s: TcpStream, info: Info, dev: Arc<dyn Device>, stop: Arc<AtomicBool>) -> io::Result<Conn> {
        s.set_nonblocking(false)?;
        s.set_nodelay(true)?;
        s.set_read_timeout(Some(Duration::from_millis(500)))?;
        Ok(Conn {
            s,
            info,
            dev,
            stop,
            stat_sn: 0,
            exp_cmd_sn: 0,
            max_send: 8192,
            max_burst: 256 * 1024,
            logged_in: false,
            discovery: false,
            declared: false,
            pending: Vec::new(),
            first: true,
            queued: VecDeque::new(),
            ttt: 1,
        })
    }

    /// Read exactly `buf`, waking now and then to see whether to stop.
    /// Ok(false): the connection closed (or we are stopping) before any byte.
    fn fill(&mut self, buf: &mut [u8]) -> io::Result<bool> {
        let mut done = 0;
        while done < buf.len() {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            match self.s.read(&mut buf[done..]) {
                Ok(0) => {
                    return if done == 0 { Ok(false) } else { Err(io::ErrorKind::UnexpectedEof.into()) };
                }
                Ok(n) => done += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn recv(&mut self) -> io::Result<Option<Pdu>> {
        let mut bhs = [0u8; 48];
        if !self.fill(&mut bhs)? {
            return Ok(None);
        }
        let ahs = usize::from(bhs[4]) * 4;
        let len = (usize::from(bhs[5]) << 16) | (usize::from(bhs[6]) << 8) | usize::from(bhs[7]);
        if len > OUR_MAX_RECV * 4 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "data segment too long"));
        }
        let mut rest = vec![0u8; ahs + len.div_ceil(4) * 4];
        if !rest.is_empty() && !self.fill(&mut rest)? {
            return Ok(None);
        }
        let data = rest[ahs..ahs + len].to_vec();
        Ok(Some(Pdu { bhs, data }))
    }

    fn send(&mut self, mut bhs: [u8; 48], data: &[u8]) -> io::Result<()> {
        let n = data.len();
        bhs[4] = 0;
        bhs[5] = (n >> 16) as u8;
        bhs[6] = (n >> 8) as u8;
        bhs[7] = n as u8;
        let mut out = Vec::with_capacity(48 + n + 3);
        out.extend_from_slice(&bhs);
        out.extend_from_slice(data);
        out.resize(48 + n.div_ceil(4) * 4, 0);
        self.s.write_all(&out)
    }

    /// StatSN, ExpCmdSN and MaxCmdSN at bytes 24..36; StatSN advances.
    fn seq(&mut self, bhs: &mut [u8; 48], advance: bool) {
        bhs[24..28].copy_from_slice(&self.stat_sn.to_be_bytes());
        bhs[28..32].copy_from_slice(&self.exp_cmd_sn.to_be_bytes());
        bhs[32..36].copy_from_slice(&self.exp_cmd_sn.wrapping_add(WINDOW).to_be_bytes());
        if advance {
            self.stat_sn = self.stat_sn.wrapping_add(1);
        }
    }

    fn run(&mut self) -> io::Result<()> {
        loop {
            let p = match self.queued.pop_front() {
                Some(p) => p,
                None => match self.recv()? {
                    Some(p) => p,
                    None => break,
                },
            };
            if !p.immediate() && matches!(p.op(), 0x00 | 0x01 | 0x04 | 0x06) && self.logged_in {
                let sn = be32(&p.bhs[24..28]);
                // Serial-number arithmetic: only move forward.
                if sn.wrapping_sub(self.exp_cmd_sn) < 1 << 31 {
                    self.exp_cmd_sn = sn.wrapping_add(1);
                }
            }
            match p.op() {
                0x03 => {
                    if !self.login(&p)? {
                        return Ok(());
                    }
                }
                _ if !self.logged_in => return Ok(()),
                0x00 => self.nop(&p)?,
                0x01 => self.command(&p)?,
                0x02 => self.task_mgmt(&p)?,
                0x04 => self.text(&p)?,
                0x05 => {} // Data-Out for a write already given up on.
                0x06 => {
                    self.info.trace(|| "logout".into());
                    let mut b = [0u8; 48];
                    b[0] = 0x26;
                    b[1] = 0x80;
                    b[16..20].copy_from_slice(&p.itt());
                    self.seq(&mut b, true);
                    self.send(b, &[])?;
                    return Ok(());
                }
                op => {
                    self.info.trace(|| format!("reject opcode {op:#04x}"));
                    self.reject(&p, 0x04)?
                }
            }
        }
        Ok(())
    }

    fn reject(&mut self, p: &Pdu, reason: u8) -> io::Result<()> {
        let mut b = [0u8; 48];
        b[0] = 0x3F;
        b[1] = 0x80;
        b[2] = reason;
        b[16..20].copy_from_slice(&[0xFF; 4]);
        self.seq(&mut b, true);
        self.send(b, &p.bhs.clone())
    }

    /// Answer the initiator's login keys. Ok(false): refuse and close.
    fn login(&mut self, p: &Pdu) -> io::Result<bool> {
        let flags = p.bhs[1];
        let transit = flags & 0x80 != 0;
        let cont = flags & 0x40 != 0;
        let csg = (flags >> 2) & 3;
        let nsg = flags & 3;
        if self.first {
            self.first = false;
            self.stat_sn = be32(&p.bhs[28..32]);
            self.exp_cmd_sn = be32(&p.bhs[24..28]);
        }
        let mut resp = [0u8; 48];
        resp[0] = 0x23;
        resp[8..16].copy_from_slice(&p.bhs[8..16]);
        resp[16..20].copy_from_slice(&p.itt());
        self.pending.extend_from_slice(&p.data);
        if cont {
            // More text to come: acknowledge and wait for the rest.
            resp[1] = csg << 2;
            self.seq(&mut resp, true);
            self.send(resp, &[])?;
            return Ok(true);
        }
        let keys = parse_keys(&std::mem::take(&mut self.pending));
        self.info.trace(|| format!("login csg={csg} nsg={nsg} t={transit} {keys:?}"));
        let mut out: Vec<(String, String)> = Vec::new();
        let mut fail: Option<(u8, u8)> = None;
        let mut theirs: HashMap<String, String> = HashMap::new();
        for (k, v) in &keys {
            theirs.insert(k.clone(), v.clone());
            let reply = match k.as_str() {
                "InitiatorName" | "InitiatorAlias" | "TargetName" => None,
                "SessionType" => {
                    self.discovery = v == "Discovery";
                    None
                }
                "AuthMethod" => {
                    if v.split(',').any(|m| m == "None") {
                        Some("None".to_string())
                    } else {
                        fail = Some((0x02, 0x01));
                        Some("Reject".to_string())
                    }
                }
                "HeaderDigest" | "DataDigest" => Some("None".into()),
                "MaxConnections" | "MaxOutstandingR2T" => Some("1".into()),
                "ErrorRecoveryLevel" => Some("0".into()),
                "InitialR2T" | "DataPDUInOrder" | "DataSequenceInOrder" => Some("Yes".into()),
                "ImmediateData" | "IFMarker" | "OFMarker" => Some("No".into()),
                "OFMarkInt" | "IFMarkInt" => Some("Irrelevant".into()),
                "MaxRecvDataSegmentLength" => {
                    if let Ok(n) = v.parse::<usize>() {
                        self.max_send = n.clamp(512, 1 << 24);
                    }
                    None
                }
                "MaxBurstLength" => {
                    let n = v.parse::<usize>().unwrap_or(256 * 1024).clamp(512, 1 << 24);
                    self.max_burst = n;
                    Some(n.to_string())
                }
                "FirstBurstLength" | "DefaultTime2Wait" | "DefaultTime2Retain" => Some(v.clone()),
                "TaskReporting" => Some("RFC3720".into()),
                _ => Some("NotUnderstood".into()),
            };
            if let Some(r) = reply {
                out.push((k.clone(), r));
            }
        }
        if !self.discovery {
            if theirs.get("TargetName").is_some_and(|t| t != &self.info.name) {
                fail = Some((0x02, 0x03));
            }
            if theirs.contains_key("InitiatorName") {
                out.push(("TargetPortalGroupTag".into(), "1".into()));
            }
        }
        if !self.declared && (csg == 1 || (transit && nsg == 3)) {
            self.declared = true;
            out.push(("MaxRecvDataSegmentLength".into(), OUR_MAX_RECV.to_string()));
        }
        self.info.trace(|| format!("  -> {out:?} fail={fail:?}"));
        let mut data = Vec::new();
        put_keys(&mut data, &out);
        if let Some((class, detail)) = fail {
            resp[1] = csg << 2;
            resp[36] = class;
            resp[37] = detail;
            self.seq(&mut resp, true);
            self.send(resp, &data)?;
            return Ok(false);
        }
        resp[1] = (csg << 2) | if transit { 0x80 | nsg } else { 0 };
        if transit && nsg == 3 {
            // TSIH: our session handle, any non-zero value.
            if resp[14..16] == [0, 0] {
                resp[14..16].copy_from_slice(&1u16.to_be_bytes());
            }
            self.logged_in = true;
        }
        self.seq(&mut resp, true);
        self.send(resp, &data)?;
        Ok(true)
    }

    fn nop(&mut self, p: &Pdu) -> io::Result<()> {
        if p.itt() == [0xFF; 4] {
            return Ok(()); // A reply to a ping of ours (we send none).
        }
        let mut b = [0u8; 48];
        b[0] = 0x20;
        b[1] = 0x80;
        b[8..16].copy_from_slice(&p.bhs[8..16]);
        b[16..20].copy_from_slice(&p.itt());
        b[20..24].copy_from_slice(&[0xFF; 4]);
        self.seq(&mut b, true);
        let data = p.data.clone();
        self.send(b, &data)
    }

    fn task_mgmt(&mut self, p: &Pdu) -> io::Result<()> {
        // Every command has already finished: nothing to abort or reset.
        let mut b = [0u8; 48];
        b[0] = 0x22;
        b[1] = 0x80;
        b[2] = if p.bhs[1] & 0x7F == 1 { 0x01 } else { 0x00 };
        b[16..20].copy_from_slice(&p.itt());
        self.seq(&mut b, true);
        self.send(b, &[])
    }

    fn text(&mut self, p: &Pdu) -> io::Result<()> {
        let mut out = Vec::new();
        self.info.trace(|| format!("text {:?}", parse_keys(&p.data)));
        for (k, v) in parse_keys(&p.data) {
            if k == "SendTargets" && (v == "All" || v == self.info.name || v.is_empty()) {
                let addr = self.s.local_addr()?;
                put_keys(
                    &mut out,
                    &[
                        ("TargetName".into(), self.info.name.clone()),
                        ("TargetAddress".into(), format!("{addr},1")),
                    ],
                );
            } else if k != "SendTargets" {
                put_keys(&mut out, &[(k, "NotUnderstood".into())]);
            }
        }
        let mut b = [0u8; 48];
        b[0] = 0x24;
        b[1] = 0x80;
        b[16..20].copy_from_slice(&p.itt());
        b[20..24].copy_from_slice(&[0xFF; 4]);
        self.seq(&mut b, true);
        self.send(b, &out)
    }

    /// Take a write's data: ask for it a burst at a time (R2T), gather the
    /// Data-Out PDUs, then write it all.
    fn take_write(&mut self, p: &Pdu, lba: u64, blocks: u64) -> io::Result<Outcome> {
        let want = (blocks * SECTOR) as usize;
        if blocks == 0 {
            return Ok(Outcome::Good);
        }
        if lba.checked_add(blocks).is_none_or(|e| e > self.dev.sectors()) || want > MAX_READ as usize {
            return Ok(Outcome::Check(ILLEGAL, 0x21, 0x00));
        }
        let mut buf = vec![0u8; want];
        let mut got = p.data.len().min(want);
        buf[..got].copy_from_slice(&p.data[..got]);
        let lun: [u8; 8] = p.bhs[8..16].try_into().expect("8 bytes");
        let mut r2tsn = 0u32;
        while got < want {
            let len = (want - got).min(self.max_burst);
            let ttt = self.ttt;
            self.ttt = self.ttt.wrapping_add(1).max(1);
            let mut b = [0u8; 48];
            b[0] = 0x31;
            b[1] = 0x80;
            b[8..16].copy_from_slice(&lun);
            b[16..20].copy_from_slice(&p.itt());
            b[20..24].copy_from_slice(&ttt.to_be_bytes());
            self.seq(&mut b, false);
            b[36..40].copy_from_slice(&r2tsn.to_be_bytes());
            b[40..44].copy_from_slice(&(got as u32).to_be_bytes());
            b[44..48].copy_from_slice(&(len as u32).to_be_bytes());
            self.send(b, &[])?;
            r2tsn += 1;
            let end = got + len;
            // Data-Out PDUs for this burst; anything else waits its turn.
            loop {
                let Some(d) = self.recv()? else {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                };
                if d.op() != 0x05 || d.itt() != p.itt() {
                    self.queued.push_back(d);
                    continue;
                }
                let off = be32(&d.bhs[40..44]) as usize;
                let n = d.data.len();
                if off < got || off + n > end {
                    return Ok(Outcome::Check(ILLEGAL, 0x24, 0x00));
                }
                buf[off..off + n].copy_from_slice(&d.data);
                got = got.max(off + n);
                if d.bhs[1] & 0x80 != 0 {
                    break;
                }
            }
            got = end;
        }
        Ok(match self.dev.write(lba, &buf) {
            Ok(()) => Outcome::Good,
            // MEDIUM ERROR, write error.
            Err(_) => Outcome::Check(0x03, 0x0C, 0x00),
        })
    }

    fn command(&mut self, p: &Pdu) -> io::Result<()> {
        let edtl = be32(&p.bhs[20..24]) as usize;
        let cdb: [u8; 16] = p.bhs[32..48].try_into().expect("16 bytes");
        let write = match cdb[0] {
            0x2A | 0x2E => Some((u64::from(be32(&cdb[2..6])), u64::from(be16(&cdb[7..9])))),
            0xAA => Some((u64::from(be32(&cdb[2..6])), u64::from(be32(&cdb[6..10])))),
            0x8A | 0x8E => Some((be64(&cdb[2..10]), u64::from(be32(&cdb[10..14])))),
            _ => None,
        };
        let outcome = match write {
            Some((lba, n)) if self.dev.writable() => self.take_write(p, lba, n)?,
            _ => self.scsi(&cdb, edtl),
        };
        self.info.trace(|| {
            let what = match &outcome {
                Outcome::Data(d) => format!("data {}", d.len()),
                Outcome::Good => "good".into(),
                Outcome::Check(k, a, q) => format!("check {k:02x}/{a:02x}/{q:02x}"),
            };
            format!("scsi {:02x?} edtl={edtl} -> {what}", &cdb[..10])
        });
        let itt = p.itt();
        let lun: [u8; 8] = p.bhs[8..16].try_into().expect("8 bytes");
        match outcome {
            Outcome::Data(mut data) if !data.is_empty() && edtl > 0 => {
                let (flag, residual) = if data.len() > edtl {
                    let r = data.len() - edtl;
                    data.truncate(edtl);
                    (0x04, r)
                } else if data.len() < edtl {
                    (0x02, edtl - data.len())
                } else {
                    (0, 0)
                };
                let mut off = 0usize;
                let mut sn = 0u32;
                let mut burst = 0usize;
                while off < data.len() {
                    let n = (data.len() - off).min(self.max_send).min(self.max_burst - burst);
                    let last = off + n == data.len();
                    burst += n;
                    let end_burst = burst == self.max_burst;
                    let mut b = [0u8; 48];
                    b[0] = 0x25;
                    b[1] = if last {
                        0x80 | 0x01 | flag
                    } else if end_burst {
                        0x80
                    } else {
                        0
                    };
                    b[8..16].copy_from_slice(&lun);
                    b[16..20].copy_from_slice(&itt);
                    b[20..24].copy_from_slice(&[0xFF; 4]);
                    self.seq(&mut b, last);
                    if !last {
                        b[24..28].fill(0);
                    }
                    b[36..40].copy_from_slice(&sn.to_be_bytes());
                    b[40..44].copy_from_slice(&(off as u32).to_be_bytes());
                    if last {
                        b[44..48].copy_from_slice(&(residual as u32).to_be_bytes());
                    }
                    self.send(b, &data[off..off + n])?;
                    if end_burst {
                        burst = 0;
                    }
                    off += n;
                    sn += 1;
                }
                Ok(())
            }
            Outcome::Data(data) => {
                // Nothing to send, or nowhere to put it.
                let mut b = [0u8; 48];
                b[0] = 0x21;
                b[1] = 0x80;
                if data.len() > edtl {
                    b[1] |= 0x04;
                    b[44..48].copy_from_slice(&((data.len() - edtl) as u32).to_be_bytes());
                } else if edtl > 0 {
                    b[1] |= 0x02;
                    b[44..48].copy_from_slice(&(edtl as u32).to_be_bytes());
                }
                b[16..20].copy_from_slice(&itt);
                self.seq(&mut b, true);
                self.send(b, &[])
            }
            Outcome::Good => {
                let mut b = [0u8; 48];
                b[0] = 0x21;
                b[1] = 0x80;
                b[16..20].copy_from_slice(&itt);
                self.seq(&mut b, true);
                self.send(b, &[])
            }
            Outcome::Check(key, asc, ascq) => {
                let mut b = [0u8; 48];
                b[0] = 0x21;
                b[1] = 0x80;
                b[3] = 0x02; // CHECK CONDITION
                if edtl > 0 {
                    b[1] |= 0x02;
                    b[44..48].copy_from_slice(&(edtl as u32).to_be_bytes());
                }
                b[16..20].copy_from_slice(&itt);
                self.seq(&mut b, true);
                let mut sense = vec![0u8; 20];
                sense[..2].copy_from_slice(&18u16.to_be_bytes());
                sense[2] = 0x70;
                sense[4] = key;
                sense[9] = 10;
                sense[14] = asc;
                sense[15] = ascq;
                self.send(b, &sense)
            }
        }
    }

    fn read(&self, lba: u64, blocks: u64) -> Outcome {
        if blocks == 0 {
            return Outcome::Good;
        }
        if lba.checked_add(blocks).is_none_or(|e| e > self.dev.sectors()) {
            return Outcome::Check(ILLEGAL, 0x21, 0x00);
        }
        if blocks * SECTOR > MAX_READ {
            return invalid_field();
        }
        let mut buf = vec![0u8; (blocks * SECTOR) as usize];
        match self.dev.read(lba, &mut buf) {
            Ok(()) => Outcome::Data(buf),
            // MEDIUM ERROR, unrecovered read error.
            Err(_) => Outcome::Check(0x03, 0x11, 0x00),
        }
    }

    fn scsi(&self, cdb: &[u8; 16], _edtl: usize) -> Outcome {
        let sectors = self.dev.sectors();
        let trunc = |mut d: Vec<u8>, alloc: usize| {
            d.truncate(alloc);
            Outcome::Data(d)
        };
        match cdb[0] {
            // TEST UNIT READY, START STOP UNIT, PREVENT ALLOW MEDIUM REMOVAL,
            // VERIFY(10/16), SYNCHRONIZE CACHE(10/16): nothing to do.
            0x00 | 0x1B | 0x1E | 0x2F | 0x8F | 0x35 | 0x91 => Outcome::Good,
            0x03 => {
                let mut d = vec![0u8; 18];
                d[0] = 0x70;
                d[7] = 10;
                trunc(d, usize::from(cdb[4]))
            }
            0x12 => self.inquiry(cdb),
            0x1A | 0x5A => {
                let ten = cdb[0] == 0x5A;
                let page = cdb[2] & 0x3F;
                let changeable = cdb[2] >> 6 == 1;
                let mut pages = Vec::new();
                let mut add = |code: u8, len: usize, body: &[u8]| {
                    let mut p = vec![0u8; len + 2];
                    p[0] = code;
                    p[1] = len as u8;
                    if !changeable {
                        p[2..2 + body.len()].copy_from_slice(body);
                    }
                    pages.extend_from_slice(&p);
                };
                match page {
                    0x08 => add(0x08, 18, &[]),
                    0x0A => add(0x0A, 10, &[]),
                    0x1C => add(0x1C, 10, &[]),
                    0x3F => {
                        add(0x08, 18, &[]);
                        add(0x0A, 10, &[]);
                        add(0x1C, 10, &[]);
                    }
                    _ => return invalid_field(),
                }
                // Device-specific parameter 80h: write-protected.
                let wp = if self.dev.writable() { 0 } else { 0x80 };
                let d = if ten {
                    let mut h = vec![0u8; 8];
                    h[..2].copy_from_slice(&((6 + pages.len()) as u16).to_be_bytes());
                    h[3] = wp;
                    h.extend_from_slice(&pages);
                    h
                } else {
                    let mut h = vec![(3 + pages.len()) as u8, 0, wp, 0];
                    h.extend_from_slice(&pages);
                    h
                };
                let alloc = if ten { usize::from(be16(&cdb[7..9])) } else { usize::from(cdb[4]) };
                trunc(d, alloc)
            }
            0x25 => {
                let last = (sectors - 1).min(u64::from(u32::MAX)) as u32;
                let mut d = last.to_be_bytes().to_vec();
                d.extend_from_slice(&(SECTOR as u32).to_be_bytes());
                Outcome::Data(d)
            }
            0x9E if cdb[1] & 0x1F == 0x10 => {
                let mut d = vec![0u8; 32];
                d[..8].copy_from_slice(&(sectors - 1).to_be_bytes());
                d[8..12].copy_from_slice(&(SECTOR as u32).to_be_bytes());
                trunc(d, be32(&cdb[10..14]) as usize)
            }
            0xA0 => {
                let mut d = vec![0u8; 16];
                d[..4].copy_from_slice(&8u32.to_be_bytes());
                trunc(d, be32(&cdb[6..10]) as usize)
            }
            0x08 => {
                let lba = (u64::from(cdb[1] & 0x1F) << 16) | (u64::from(cdb[2]) << 8) | u64::from(cdb[3]);
                let n = if cdb[4] == 0 { 256 } else { u64::from(cdb[4]) };
                self.read(lba, n)
            }
            0x28 => self.read(u64::from(be32(&cdb[2..6])), u64::from(be16(&cdb[7..9]))),
            0xA8 => self.read(u64::from(be32(&cdb[2..6])), u64::from(be32(&cdb[6..10]))),
            0x88 => self.read(be64(&cdb[2..10]), u64::from(be32(&cdb[10..14]))),
            // Writes of any kind: DATA PROTECT, write protected (writes to
            // a writable device are taken before this).
            0x0A | 0x2A | 0xAA | 0x8A | 0x2E | 0x8E | 0x41 | 0x93 | 0x42 | 0x89 if !self.dev.writable() => {
                Outcome::Check(0x07, 0x27, 0x00)
            }
            _ => invalid_opcode(),
        }
    }

    fn inquiry(&self, cdb: &[u8; 16]) -> Outcome {
        let alloc = usize::from(be16(&cdb[3..5]));
        let serial = self.info.serial.as_bytes();
        let d = if cdb[1] & 1 != 0 {
            match cdb[2] {
                0x00 => vec![0, 0x00, 0, 3, 0x00, 0x80, 0x83],
                0x80 => {
                    let mut d = vec![0, 0x80, 0, serial.len() as u8];
                    d.extend_from_slice(serial);
                    d
                }
                0x83 => {
                    // One designator: T10 vendor ID, ASCII, of the logical unit.
                    let mut id = b"BTU     ".to_vec();
                    id.extend_from_slice(serial);
                    let mut d = vec![0, 0x83, 0, 0, 0x02, 0x01, 0, id.len() as u8];
                    d.extend_from_slice(&id);
                    let n = (d.len() - 4) as u16;
                    d[2..4].copy_from_slice(&n.to_be_bytes());
                    d
                }
                _ => return invalid_field(),
            }
        } else {
            if cdb[2] != 0 {
                return invalid_field();
            }
            let mut d = vec![0u8; 36];
            d[2] = 0x06; // SPC-4
            d[3] = 0x02;
            d[4] = 31;
            d[7] = 0x02; // CmdQue
            d[8..16].copy_from_slice(b"BTU     ");
            d[16..32].copy_from_slice(b"Backup (read)   ");
            d[32..36].copy_from_slice(b"0001");
            d
        };
        let mut d = d;
        d.truncate(alloc);
        Outcome::Data(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    struct Ram(Vec<u8>);
    impl Device for Ram {
        fn sectors(&self) -> u64 {
            self.0.len() as u64 / SECTOR
        }
        fn read(&self, lba: u64, buf: &mut [u8]) -> io::Result<()> {
            let s = (lba * SECTOR) as usize;
            buf.copy_from_slice(&self.0[s..s + buf.len()]);
            Ok(())
        }
    }

    /// Just enough of an initiator to drive the target.
    struct Client {
        s: TcpStream,
        cmd_sn: u32,
        itt: u32,
    }

    fn keys(list: &[(&str, &str)]) -> Vec<u8> {
        let mut d = Vec::new();
        put_keys(&mut d, &list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>());
        d
    }

    impl Client {
        fn send(&mut self, mut bhs: [u8; 48], data: &[u8]) {
            let n = data.len();
            bhs[5] = (n >> 16) as u8;
            bhs[6] = (n >> 8) as u8;
            bhs[7] = n as u8;
            let mut out = bhs.to_vec();
            out.extend_from_slice(data);
            out.resize(48 + n.div_ceil(4) * 4, 0);
            self.s.write_all(&out).unwrap();
        }
        fn recv(&mut self) -> ([u8; 48], Vec<u8>) {
            let mut b = [0u8; 48];
            self.s.read_exact(&mut b).unwrap();
            let n = (usize::from(b[5]) << 16) | (usize::from(b[6]) << 8) | usize::from(b[7]);
            let mut d = vec![0u8; n.div_ceil(4) * 4];
            self.s.read_exact(&mut d).unwrap();
            d.truncate(n);
            (b, d)
        }
        fn login(&mut self, flags: u8, data: &[u8]) -> ([u8; 48], Vec<u8>) {
            let mut b = [0u8; 48];
            b[0] = 0x43;
            b[1] = flags;
            b[8] = 0x40;
            b[16..20].copy_from_slice(&self.itt.to_be_bytes());
            b[24..28].copy_from_slice(&self.cmd_sn.to_be_bytes());
            self.send(b, data);
            self.recv()
        }
        /// A SCSI read command; returns (status, data) gathered from Data-In.
        fn scsi(&mut self, cdb: &[u8], edtl: u32) -> (u8, Vec<u8>, u8) {
            self.itt += 1;
            let mut b = [0u8; 48];
            b[0] = 0x01;
            b[1] = 0x80 | 0x40;
            b[16..20].copy_from_slice(&self.itt.to_be_bytes());
            b[20..24].copy_from_slice(&edtl.to_be_bytes());
            b[24..28].copy_from_slice(&self.cmd_sn.to_be_bytes());
            self.cmd_sn += 1;
            b[32..32 + cdb.len()].copy_from_slice(cdb);
            self.send(b, &[]);
            let mut data = vec![0u8; edtl as usize];
            let mut got = 0usize;
            let mut expect_sn = 0u32;
            loop {
                let (h, d) = self.recv();
                assert_eq!(be32(&h[16..20]), self.itt);
                match h[0] & 0x3F {
                    0x25 => {
                        assert_eq!(be32(&h[36..40]), expect_sn);
                        expect_sn += 1;
                        let off = be32(&h[40..44]) as usize;
                        data[off..off + d.len()].copy_from_slice(&d);
                        got = got.max(off + d.len());
                        if h[1] & 0x01 != 0 {
                            data.truncate(got);
                            return (h[3], data, h[1]);
                        }
                    }
                    0x21 => {
                        data.truncate(got);
                        let key = if h[3] == 2 { d[4] & 0x0F } else { 0 };
                        return (h[3], data, key);
                    }
                    op => panic!("unexpected opcode {op:#x}"),
                }
            }
        }
    }

    fn start(disk: Vec<u8>) -> (Client, Arc<AtomicBool>) {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let info = Info { name: "iqn.2026-11.org.backthatup:test".into(), serial: "SERIAL1".into(), trace: None };
        let st = stop.clone();
        std::thread::spawn(move || serve(l, info, Arc::new(Ram(disk)), st));
        let s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        (Client { s, cmd_sn: 1, itt: 1 }, stop)
    }

    #[test]
    fn discovery_lists_the_target() {
        let (mut c, stop) = start(vec![0u8; 512 * 64]);
        let (h, d) = c.login(
            0x80 | 0x04 | 0x03,
            &keys(&[("InitiatorName", "iqn.test:init"), ("SessionType", "Discovery"), ("AuthMethod", "None")]),
        );
        assert_eq!(h[0], 0x23);
        assert_eq!(h[36], 0, "login status");
        assert_eq!(h[1] & 0x83, 0x83);
        let k = parse_keys(&d);
        assert!(k.iter().any(|(k, v)| k == "AuthMethod" && v == "None"));
        let mut b = [0u8; 48];
        b[0] = 0x04;
        b[1] = 0x80;
        b[16..20].copy_from_slice(&7u32.to_be_bytes());
        b[20..24].copy_from_slice(&[0xFF; 4]);
        b[24..28].copy_from_slice(&c.cmd_sn.to_be_bytes());
        c.send(b, &keys(&[("SendTargets", "All")]));
        let (h, d) = c.recv();
        assert_eq!(h[0], 0x24);
        let k = parse_keys(&d);
        assert_eq!(k[0], ("TargetName".to_string(), "iqn.2026-11.org.backthatup:test".to_string()));
        assert!(k[1].1.starts_with("127.0.0.1:") && k[1].1.ends_with(",1"));
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn a_normal_session_reads_the_disk() {
        let disk: Vec<u8> = (0..512 * 2000u32).map(|i| (i % 253) as u8).collect();
        let (mut c, stop) = start(disk.clone());
        // Security stage, then operational, as the Windows initiator does.
        let (h, d) = c.login(
            0x80 | 0x01,
            &keys(&[
                ("InitiatorName", "iqn.test:init"),
                ("SessionType", "Normal"),
                ("TargetName", "iqn.2026-11.org.backthatup:test"),
                ("AuthMethod", "None"),
            ]),
        );
        assert_eq!(h[36], 0);
        assert!(parse_keys(&d).iter().any(|(k, _)| k == "TargetPortalGroupTag"));
        let (h, d) = c.login(
            0x80 | 0x04 | 0x03,
            &keys(&[
                ("HeaderDigest", "None,CRC32C"),
                ("DataDigest", "None"),
                ("MaxRecvDataSegmentLength", "65536"),
                ("MaxBurstLength", "131072"),
                ("FirstBurstLength", "65536"),
                ("ImmediateData", "Yes"),
                ("X-com.example.thing", "1"),
            ]),
        );
        assert_eq!(h[36], 0);
        assert_eq!(h[1], 0x80 | 0x04 | 0x03);
        assert_ne!(be16(&h[14..16]), 0, "TSIH");
        let k = parse_keys(&d);
        let get = |n: &str| k.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        assert_eq!(get("HeaderDigest").as_deref(), Some("None"));
        assert_eq!(get("ImmediateData").as_deref(), Some("No"));
        assert_eq!(get("MaxBurstLength").as_deref(), Some("131072"));
        assert_eq!(get("X-com.example.thing").as_deref(), Some("NotUnderstood"));

        let (st, d, _) = c.scsi(&[0x12, 0, 0, 0, 96, 0], 96);
        assert_eq!(st, 0);
        assert_eq!(d.len(), 36);
        assert_eq!(&d[8..11], b"BTU");
        let (st, d, _) = c.scsi(&[0x12, 1, 0x80, 0, 255, 0], 255);
        assert_eq!(st, 0);
        assert_eq!(&d[4..], b"SERIAL1");
        let (_, d, _) = c.scsi(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8);
        assert_eq!(be32(&d[..4]), 1999);
        assert_eq!(be32(&d[4..8]), 512);
        let (_, d, _) = c.scsi(&[0x9E, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0], 32);
        assert_eq!(be64(&d[..8]), 1999);
        // Write-protected in MODE SENSE.
        let (_, d, _) = c.scsi(&[0x1A, 0, 0x3F, 0, 255, 0], 255);
        assert_eq!(d[2], 0x80);
        assert_eq!(usize::from(d[0]) + 1, d.len());
        // A read bigger than a burst and a PDU: Data-In split and reassembled.
        let mut cdb = [0u8; 10];
        cdb[0] = 0x28;
        cdb[2..6].copy_from_slice(&5u32.to_be_bytes());
        cdb[7..9].copy_from_slice(&700u16.to_be_bytes());
        let (st, d, _) = c.scsi(&cdb, 700 * 512);
        assert_eq!(st, 0);
        assert_eq!(d, disk[5 * 512..705 * 512]);
        // READ(16) at the end, then past it.
        let mut cdb = [0u8; 16];
        cdb[0] = 0x88;
        cdb[2..10].copy_from_slice(&1990u64.to_be_bytes());
        cdb[10..14].copy_from_slice(&10u32.to_be_bytes());
        let (st, d, _) = c.scsi(&cdb, 10 * 512);
        assert_eq!(st, 0);
        assert_eq!(d, disk[1990 * 512..]);
        cdb[10..14].copy_from_slice(&11u32.to_be_bytes());
        let (st, _, key) = c.scsi(&cdb, 11 * 512);
        assert_eq!((st, key), (2, ILLEGAL));
        // Writes are refused: DATA PROTECT.
        let mut w = [0u8; 10];
        w[0] = 0x2A;
        w[7..9].copy_from_slice(&1u16.to_be_bytes());
        let (st, _, key) = c.scsi(&w, 512);
        assert_eq!((st, key), (2, 0x07));
        // Unknown commands: ILLEGAL REQUEST.
        let (st, _, key) = c.scsi(&[0x4D, 0, 0, 0, 0, 0, 0, 0, 0, 0], 0);
        assert_eq!((st, key), (2, ILLEGAL));
        // Logout.
        let mut b = [0u8; 48];
        b[0] = 0x46;
        b[1] = 0x80;
        b[16..20].copy_from_slice(&99u32.to_be_bytes());
        c.send(b, &[]);
        let (h, _) = c.recv();
        assert_eq!(h[0], 0x26);
        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn a_wrong_target_name_is_refused() {
        let (mut c, stop) = start(vec![0u8; 512 * 64]);
        let (h, _) = c.login(
            0x80 | 0x01,
            &keys(&[("InitiatorName", "i"), ("SessionType", "Normal"), ("TargetName", "iqn.other"), ("AuthMethod", "None")]),
        );
        assert_eq!((h[36], h[37]), (0x02, 0x03));
        stop.store(true, Ordering::Relaxed);
    }

    fn login_normal(c: &mut Client) {
        let (h, _) = c.login(
            0x80 | 0x01,
            &keys(&[
                ("InitiatorName", "iqn.test:init"),
                ("SessionType", "Normal"),
                ("TargetName", "iqn.2026-11.org.backthatup:test"),
                ("AuthMethod", "None"),
            ]),
        );
        assert_eq!(h[36], 0);
        let (h, _) = c.login(
            0x80 | 0x04 | 0x03,
            &keys(&[("MaxRecvDataSegmentLength", "65536"), ("MaxBurstLength", "131072"), ("ImmediateData", "Yes")]),
        );
        assert_eq!(h[36], 0);
    }

    #[test]
    fn a_scratch_disk_takes_writes_in_memory() {
        let disk: Vec<u8> = (0..512 * 2000u32).map(|i| (i % 251) as u8).collect();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let info = Info { name: "iqn.2026-11.org.backthatup:test".into(), serial: "SERIAL1".into(), trace: None };
        let st = stop.clone();
        let dev: Arc<dyn Device> = Arc::new(Scratch::new(Ram(disk.clone()), 1 << 20));
        std::thread::spawn(move || serve(l, info, dev, st));
        let s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut c = Client { s, cmd_sn: 1, itt: 1 };
        login_normal(&mut c);

        // Not write-protected.
        let (st0, d, _) = c.scsi(&[0x1A, 0, 0x3F, 0, 255, 0], 255);
        assert_eq!(st0, 0);
        assert_eq!(d[2] & 0x80, 0);

        // WRITE(10) of 300 sectors at LBA 100: more than one burst.
        let n = 300u32;
        let data: Vec<u8> = (0..512 * n).map(|i| (i % 7) as u8 ^ 0x5A).collect();
        c.itt += 1;
        let mut b = [0u8; 48];
        b[0] = 0x01;
        b[1] = 0x80 | 0x20;
        b[16..20].copy_from_slice(&c.itt.to_be_bytes());
        b[20..24].copy_from_slice(&(512 * n).to_be_bytes());
        b[24..28].copy_from_slice(&c.cmd_sn.to_be_bytes());
        c.cmd_sn += 1;
        let mut cdb = [0u8; 10];
        cdb[0] = 0x2A;
        cdb[2..6].copy_from_slice(&100u32.to_be_bytes());
        cdb[7..9].copy_from_slice(&(n as u16).to_be_bytes());
        b[32..42].copy_from_slice(&cdb);
        c.send(b, &[]);
        let mut r2ts = 0;
        loop {
            let (h, _) = c.recv();
            match h[0] & 0x3F {
                0x31 => {
                    r2ts += 1;
                    let (off, len) = (be32(&h[40..44]) as usize, be32(&h[44..48]) as usize);
                    let mut sent = 0;
                    let mut sn = 0u32;
                    while sent < len {
                        let k = (len - sent).min(65536);
                        let mut o = [0u8; 48];
                        o[0] = 0x05;
                        o[1] = if sent + k == len { 0x80 } else { 0 };
                        o[16..20].copy_from_slice(&h[16..20]);
                        o[20..24].copy_from_slice(&h[20..24]);
                        o[36..40].copy_from_slice(&sn.to_be_bytes());
                        o[40..44].copy_from_slice(&((off + sent) as u32).to_be_bytes());
                        c.send(o, &data[off + sent..off + sent + k]);
                        sent += k;
                        sn += 1;
                    }
                }
                0x21 => {
                    assert_eq!(h[3], 0, "write status");
                    break;
                }
                op => panic!("unexpected opcode {op:#x}"),
            }
        }
        assert_eq!(r2ts, 2);

        // Read back across the written stretch and its edges.
        let mut rd = [0u8; 10];
        rd[0] = 0x28;
        rd[2..6].copy_from_slice(&99u32.to_be_bytes());
        rd[7..9].copy_from_slice(&302u16.to_be_bytes());
        let (st1, got, _) = c.scsi(&rd, 512 * 302);
        assert_eq!(st1, 0);
        assert_eq!(&got[..512], &disk[99 * 512..100 * 512]);
        assert_eq!(&got[512..512 + data.len()], &data[..]);
        assert_eq!(&got[512 + data.len()..], &disk[400 * 512..401 * 512]);
        stop.store(true, Ordering::Relaxed);
    }
}
