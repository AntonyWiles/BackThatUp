//! LVM2 logical volumes on one physical volume (the usual layout of a
//! Linux VM installed with LVM: one partition, a volume group on it, a
//! root and a swap volume).
//!
//! The physical volume has a label in one of its first four sectors,
//! pointing to a metadata area: a ring buffer holding the volume group's
//! description as text. The newest copy says which extents of the
//! physical volume make up each logical volume. Linear volumes (striped
//! with one stripe) are read; thin, RAID, mirrored and snapshot volumes,
//! and volume groups spanning several disks, are reported and skipped.

use std::io;

use crate::ReadAt;
use crate::file::{le32, le64};

/// Where a logical volume's bytes are on its physical volume.
#[derive(Debug, Clone)]
pub struct Map {
    pub size: u64,
    /// `(offset in the volume, length, offset in the physical volume)`, sorted.
    pub segments: Vec<(u64, u64, u64)>,
}

/// A logical volume found on a physical volume.
#[derive(Debug, Clone)]
pub struct Lv {
    pub vg: String,
    pub name: String,
    pub map: Map,
}

/// A logical volume's bytes: `base` is where its physical volume starts on `inner`.
pub struct Volume<R> {
    pub inner: R,
    pub base: u64,
    pub map: Map,
}

impl<R: ReadAt> ReadAt for Volume<R> {
    fn size(&self) -> u64 {
        self.map.size
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0usize;
        while done < buf.len() {
            let pos = offset + done as u64;
            let i = self.map.segments.partition_point(|s| s.0 + s.1 <= pos);
            match self.map.segments.get(i) {
                Some(&(at, len, pv)) if at <= pos => {
                    let n = ((buf.len() - done) as u64).min(at + len - pos) as usize;
                    self.inner.read_at(self.base + pv + (pos - at), &mut buf[done..done + n])?;
                    done += n;
                }
                next => {
                    // A gap (or past the end) reads as zeroes.
                    let end = next.map_or(u64::MAX, |s| s.0);
                    let n = ((buf.len() - done) as u64).min(end - pos) as usize;
                    buf[done..done + n].fill(0);
                    done += n;
                }
            }
        }
        Ok(())
    }
}

/// The physical volume's label: its UUID and the metadata areas
/// (offset, size) on it.
pub fn label(r: &dyn ReadAt) -> Option<(String, Vec<(u64, u64)>)> {
    let mut b = vec![0u8; 2048];
    r.read_at(0, &mut b).ok()?;
    for s in 0..4 {
        let l = &b[s * 512..(s + 1) * 512];
        if &l[..8] != b"LABELONE" || &l[24..32] != b"LVM2 001" {
            continue;
        }
        let off = le32(l, 20) as usize;
        if off < 32 || off + 40 > 512 {
            return None;
        }
        let pvh = &l[off..];
        let uuid = String::from_utf8_lossy(&pvh[..32]).to_string();
        // Data areas, then metadata areas, each list ending in a zero entry.
        let mut at = 40;
        let mut lists: Vec<Vec<(u64, u64)>> = vec![Vec::new(), Vec::new()];
        for list in &mut lists {
            loop {
                if at + 16 > pvh.len() {
                    return Some((uuid, Vec::new()));
                }
                let (o, n) = (le64(pvh, at), le64(pvh, at + 8));
                at += 16;
                if o == 0 {
                    break;
                }
                list.push((o, n));
            }
        }
        return Some((uuid, lists.pop().unwrap_or_default()));
    }
    None
}

/// The newest volume group text in the metadata area at `(off, size)`.
fn metadata_text(r: &dyn ReadAt, off: u64, size: u64) -> io::Result<Option<String>> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    if !(1024..=1 << 30).contains(&size) {
        return Err(bad("the metadata area has an unlikely size"));
    }
    let mut h = vec![0u8; 512];
    r.read_at(off, &mut h)?;
    if &h[4..20] != b" LVM2 x[5A%r0N*>" {
        return Err(bad("the metadata area has no header"));
    }
    let (start, mda_size) = (le64(&h, 24), le64(&h, 32));
    if start != off || mda_size != size {
        return Err(bad("the metadata area header doesn't match the label"));
    }
    let (loc, len) = (le64(&h, 40), le64(&h, 48));
    if loc == 0 || len == 0 {
        return Ok(None);
    }
    if len > size || loc >= size {
        return Err(bad("the metadata is outside its area"));
    }
    let mut text = vec![0u8; len as usize];
    // A ring buffer after the 512-byte header.
    let first = (size - loc).min(len);
    r.read_at(off + loc, &mut text[..first as usize])?;
    if first < len {
        r.read_at(off + 512, &mut text[first as usize..])?;
    }
    let end = text.iter().position(|&c| c == 0).unwrap_or(text.len());
    Ok(Some(String::from_utf8_lossy(&text[..end]).to_string()))
}

#[derive(Debug, Clone)]
enum Value {
    Num(i64),
    Str(String),
    List(Vec<Value>),
    Section(Vec<(String, Value)>),
}

impl Value {
    fn get(&self, k: &str) -> Option<&Value> {
        match self {
            Value::Section(v) => v.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }
    fn num(&self, k: &str) -> Option<i64> {
        match self.get(k)? {
            Value::Num(n) => Some(*n),
            _ => None,
        }
    }
    fn str(&self, k: &str) -> Option<&str> {
        match self.get(k)? {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    fn entries(&self) -> &[(String, Value)] {
        match self {
            Value::Section(v) => v,
            _ => &[],
        }
    }
}

/// LVM's text format: `name = value`, `name { ... }`, lists `[a, b]`,
/// strings in double quotes, `#` comments.
struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() {
            match self.s[self.i] {
                b' ' | b'\t' | b'\r' | b'\n' => self.i += 1,
                b'#' => {
                    while self.i < self.s.len() && self.s[self.i] != b'\n' {
                        self.i += 1;
                    }
                }
                _ => break,
            }
        }
    }

    fn ident(&mut self) -> Option<String> {
        let st = self.i;
        while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || b"_-.+".contains(&self.s[self.i])) {
            self.i += 1;
        }
        (self.i > st).then(|| String::from_utf8_lossy(&self.s[st..self.i]).to_string())
    }

    fn value(&mut self) -> Option<Value> {
        self.ws();
        match *self.s.get(self.i)? {
            b'"' => {
                self.i += 1;
                let mut out = Vec::new();
                while self.i < self.s.len() && self.s[self.i] != b'"' {
                    if self.s[self.i] == b'\\' {
                        self.i += 1;
                    }
                    if let Some(&c) = self.s.get(self.i) {
                        out.push(c);
                    }
                    self.i += 1;
                }
                self.i += 1;
                Some(Value::Str(String::from_utf8_lossy(&out).to_string()))
            }
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                loop {
                    self.ws();
                    match self.s.get(self.i)? {
                        b']' => {
                            self.i += 1;
                            return Some(Value::List(v));
                        }
                        b',' => self.i += 1,
                        _ => v.push(self.value()?),
                    }
                }
            }
            _ => {
                let st = self.i;
                while self.i < self.s.len() && (self.s[self.i] == b'-' || self.s[self.i].is_ascii_digit()) {
                    self.i += 1;
                }
                // Floats and the like aren't used for anything here.
                while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'.') {
                    self.i += 1;
                }
                let t = String::from_utf8_lossy(&self.s[st..self.i]).to_string();
                if t.is_empty() {
                    return None;
                }
                Some(t.parse().map(Value::Num).unwrap_or(Value::Str(t)))
            }
        }
    }

    fn section(&mut self, top: bool) -> Option<Value> {
        self.depth += 1;
        if self.depth > 32 {
            return None;
        }
        let mut items = Vec::new();
        loop {
            self.ws();
            match self.s.get(self.i) {
                None if top => break,
                None => return None,
                Some(b'}') if !top => {
                    self.i += 1;
                    break;
                }
                _ => {}
            }
            let name = self.ident()?;
            self.ws();
            match self.s.get(self.i)? {
                b'=' => {
                    self.i += 1;
                    let v = self.value()?;
                    items.push((name, v));
                }
                b'{' => {
                    self.i += 1;
                    let v = self.section(false)?;
                    items.push((name, v));
                }
                _ => return None,
            }
        }
        self.depth -= 1;
        Some(Value::Section(items))
    }
}

fn parse(text: &str) -> Option<Value> {
    Parser { s: text.as_bytes(), i: 0, depth: 0 }.section(true)
}

fn strip(u: &str) -> String {
    u.chars().filter(|c| *c != '-').collect()
}

/// The logical volumes on the physical volume `r` that can be read, and
/// notes about any that can't.
pub fn volumes(r: &dyn ReadAt) -> io::Result<(Vec<Lv>, Vec<String>)> {
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    let (uuid, mdas) = label(r).ok_or_else(|| bad("no LVM label"))?;
    let mut text = None;
    for (o, n) in mdas {
        if let Some(t) = metadata_text(r, o, n)? {
            text = Some(t);
            break;
        }
    }
    let text = text.ok_or_else(|| bad("the physical volume has no metadata"))?;
    let top = parse(&text).ok_or_else(|| bad("the volume group description can't be read"))?;
    let mut out = Vec::new();
    let mut notes = Vec::new();
    for (vg_name, vg) in top.entries() {
        let Value::Section(_) = vg else { continue };
        let Some(extent) = vg.num("extent_size").filter(|&n| n > 0).map(|n| n as u64 * 512) else { continue };
        let Some(pvs) = vg.get("physical_volumes") else { continue };
        let ours = pvs
            .entries()
            .iter()
            .find(|(_, pv)| pv.str("id").is_some_and(|id| strip(id) == strip(&uuid)));
        let Some((pv_name, pv)) = ours else { continue };
        let pe_start = pv.num("pe_start").unwrap_or(0).max(0) as u64 * 512;
        let Some(lvs) = vg.get("logical_volumes") else { continue };
        'lv: for (lv_name, lv) in lvs.entries() {
            let visible = matches!(lv.get("status"), Some(Value::List(l)) if l.iter().any(|v| matches!(v, Value::Str(s) if s == "VISIBLE")));
            if !visible {
                continue;
            }
            let mut segs = Vec::new();
            for (k, seg) in lv.entries() {
                if !k.starts_with("segment") || !matches!(seg, Value::Section(_)) {
                    continue;
                }
                let t = seg.str("type").unwrap_or("");
                let stripes = seg.num("stripe_count").unwrap_or(1);
                let (Some(st), Some(n)) = (seg.num("start_extent"), seg.num("extent_count")) else { continue };
                let list = match seg.get("stripes") {
                    Some(Value::List(l)) => l.clone(),
                    _ => Vec::new(),
                };
                let on_us = matches!(list.first(), Some(Value::Str(s)) if s == pv_name);
                if t != "striped" || stripes != 1 || !on_us {
                    let why = if t != "striped" {
                        format!("{t} volumes aren't supported")
                    } else if stripes != 1 {
                        "striped volumes aren't supported".into()
                    } else {
                        "it spans more than one disk".into()
                    };
                    notes.push(format!("{vg_name}/{lv_name}: {why}"));
                    continue 'lv;
                }
                let pe = match list.get(1) {
                    Some(Value::Num(p)) if *p >= 0 => *p as u64,
                    _ => continue 'lv,
                };
                segs.push((st.max(0) as u64 * extent, n.max(0) as u64 * extent, pe_start + pe * extent));
            }
            if segs.is_empty() {
                continue;
            }
            segs.sort_by_key(|s| s.0);
            let size = segs.iter().map(|s| s.0 + s.1).max().unwrap_or(0);
            if segs.iter().any(|s| s.2 + s.1 > r.size()) {
                notes.push(format!("{vg_name}/{lv_name}: it reaches past the end of its physical volume"));
                continue;
            }
            out.push(Lv { vg: vg_name.clone(), name: lv_name.clone(), map: Map { size, segments: segs } });
        }
    }
    Ok((out, notes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_volume_group() {
        let t = r#"vg0 {
id = "abc"
seqno = 4
extent_size = 8192 # 4 Megabytes
physical_volumes {
pv0 {
id = "AAAA-BBBB"
pe_start = 2048
}
}
logical_volumes {
root {
status = ["READ", "WRITE", "VISIBLE"]
segment1 {
start_extent = 0
extent_count = 10
type = "striped"
stripe_count = 1
stripes = [
"pv0", 5
]
}
}
}
}
contents = "Text Format Volume Group"
"#;
        let v = parse(t).unwrap();
        let vg = v.get("vg0").unwrap();
        assert_eq!(vg.num("extent_size"), Some(8192));
        let lv = vg.get("logical_volumes").unwrap().get("root").unwrap();
        let seg = lv.get("segment1").unwrap();
        assert!(matches!(seg.get("stripes"), Some(Value::List(l)) if l.len() == 2));
    }
}
