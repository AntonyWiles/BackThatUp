//! The shell's file and folder icons as egui textures, and the shell's names
//! for file types. Icons are drawn on worker threads and appear as they
//! arrive; most files share their extension's icon, so a folder of
//! thousands of files needs only a handful.
//!
//! The icons shown are remembered for next time (`remember`): the window
//! opens with them, and each is asked of the shell again when first drawn,
//! replacing the remembered one only if it changed.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Color32, Rect, TextureHandle, TextureOptions, pos2};

use super::style::{self, icon};

/// Threads drawing icons: one slow icon (a folder on a busy drive, one
/// with its own picture) no longer holds up the rest.
const WORKERS: usize = 4;

/// Most icons remembered for next time.
const KEEP: usize = 4096;

/// First bytes of the remembered icons file.
const MAGIC: &[u8; 8] = b"BTUICO01";

/// An icon's pixels: `size` x `size`, premultiplied RGBA.
#[derive(PartialEq, Debug)]
struct Px {
    size: usize,
    rgba: Vec<u8>,
}

enum Slot {
    Pending,
    Ready(TextureHandle, Arc<Px>),
    Missing,
}

struct Req {
    key: String,
    path: String,
    dir: bool,
    by_type: bool,
    size: i32,
}

pub struct Icons {
    tex: HashMap<String, Slot>,
    /// One texture per distinct icon, by size and the shell's image index:
    /// thousands of folders asked for one by one share the folder icon.
    shared: HashMap<(usize, i32), (TextureHandle, Arc<Px>)>,
    /// Remembered icons not yet asked of the shell again.
    unchecked: HashSet<String>,
    /// Where the icons are remembered, and whether they are still to be read.
    file: Option<(PathBuf, bool)>,
    types: HashMap<String, String>,
    tx: Sender<Req>,
    rx: Receiver<(String, Option<btu_shell::icons::Icon>)>,
    /// Pixels per point the cache was made for; it is emptied when the
    /// scale changes. Every key starts with the icon's size in pixels.
    ppp: f32,
}

impl Icons {
    pub fn new(ctx: &egui::Context) -> Icons {
        let (tx, req_rx) = mpsc::channel::<Req>();
        let (done_tx, rx) = mpsc::channel();
        let req_rx = Arc::new(std::sync::Mutex::new(req_rx));
        // The shell can fail an icon asked for on two threads at once (seen
        // with the first few, as it sets up): a failed one is asked for
        // again with the other threads held off.
        let alone = Arc::new(std::sync::RwLock::new(()));
        for _ in 0..WORKERS {
            let (req_rx, done_tx, ctx, alone) = (req_rx.clone(), done_tx.clone(), ctx.clone(), alone.clone());
            std::thread::spawn(move || {
                btu_shell::com_init();
                loop {
                    let r = match req_rx.lock() {
                        Ok(rx) => rx.recv(),
                        Err(_) => break,
                    };
                    let Ok(r) = r else { break };
                    let get = || btu_shell::icons::icon(&r.path, r.dir, r.by_type, r.size);
                    let icon = {
                        let _shared = alone.read().unwrap_or_else(|e| e.into_inner());
                        get()
                    };
                    let icon = icon.or_else(|| {
                        let _only = alone.write().unwrap_or_else(|e| e.into_inner());
                        get()
                    });
                    if done_tx.send((r.key, icon)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Icons {
            tex: HashMap::new(),
            shared: HashMap::new(),
            unchecked: HashSet::new(),
            file: None,
            types: HashMap::new(),
            tx,
            rx,
            ppp: 0.0,
        }
    }

    /// Open with the icons remembered in `file`, and remember them there
    /// when `save` is called.
    pub fn remember(&mut self, file: PathBuf) {
        self.file = Some((file, true));
    }

    /// Remember the icons shown for next time (see `remember`).
    pub fn save(&self) {
        let Some((file, _)) = &self.file else { return };
        // Those used this time; remembered ones never drawn are let go.
        let ready = self.tex.iter().filter_map(|(k, s)| match s {
            Slot::Ready(_, px) if !self.unchecked.contains(k) => Some((k, px)),
            _ => None,
        });
        if let Err(e) = write_file(file, ready.take(KEEP)) {
            crate::applog::log(&format!("couldn't remember the icons: {e}"));
        }
    }

    /// Read the remembered icons, for this scale's sizes.
    fn load(&mut self, ctx: &egui::Context, file: &Path) {
        let Ok(list) = read_file(file) else { return };
        for (n, (px, keys)) in list.into_iter().enumerate() {
            let img = egui::ColorImage::from_rgba_premultiplied([px.size, px.size], &px.rgba);
            let t = ctx.load_texture(format!("icon:kept{n}"), img, TextureOptions::LINEAR);
            let px = Arc::new(px);
            for k in keys {
                self.unchecked.insert(k.clone());
                self.tex.insert(k, Slot::Ready(t.clone(), px.clone()));
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((key, icon)) = self.rx.try_recv() {
            // Asked for before the scale changed: no longer wanted.
            let Some(old) = self.tex.get(&key) else { continue };
            let slot = match icon {
                Some(i) => {
                    let same = i.index.map(|n| (i.size, n));
                    // As remembered: keep it (nothing to draw again).
                    if let Slot::Ready(t, px) = old
                        && px.size == i.size
                        && px.rgba == i.rgba
                    {
                        if let Some(s) = same {
                            self.shared.entry(s).or_insert_with(|| (t.clone(), px.clone()));
                        }
                        continue;
                    }
                    match same.and_then(|s| self.shared.get(&s)) {
                        Some((t, px)) => Slot::Ready(t.clone(), px.clone()),
                        None => {
                            let img = egui::ColorImage::from_rgba_premultiplied([i.size, i.size], &i.rgba);
                            let t = ctx.load_texture(format!("icon:{key}"), img, TextureOptions::LINEAR);
                            let px = Arc::new(Px { size: i.size, rgba: i.rgba });
                            if let Some(s) = same {
                                self.shared.insert(s, (t.clone(), px.clone()));
                            }
                            Slot::Ready(t, px)
                        }
                    }
                }
                // The remembered one rather than none.
                None if matches!(old, Slot::Ready(..)) => continue,
                None => Slot::Missing,
            };
            self.tex.insert(key, slot);
        }
    }

    /// Start of a frame: take finished icons, and start over if the scale
    /// changed.
    pub fn frame(&mut self, ctx: &egui::Context) {
        let ppp = ctx.pixels_per_point();
        if ppp != self.ppp {
            self.tex.clear();
            self.shared.clear();
            self.unchecked.clear();
            self.ppp = ppp;
        }
        // On the first frame, once the scale is known.
        let first = match &mut self.file {
            Some((file, todo)) if *todo => {
                *todo = false;
                Some(file.clone())
            }
            _ => None,
        };
        if let Some(file) = first {
            self.load(ctx, &file);
        }
        self.poll(ctx);
    }

    /// The icon for `path`. `own` asks for the item's own icon even for a
    /// folder (a pinned or known folder, a drive).
    fn get(&mut self, path: &str, dir: bool, own: bool, px: i32) -> Option<&TextureHandle> {
        let by_type = !own && !(!dir && btu_shell::icons::own_icon(path));
        let what = if !by_type {
            path.to_lowercase()
        } else if dir {
            "<folder>".to_string()
        } else {
            match std::path::Path::new(path).extension() {
                Some(e) => format!(".{}", e.to_string_lossy().to_lowercase()),
                None => "<file>".to_string(),
            }
        };
        let key = format!("{px}|{what}");
        // New, or remembered from last time and not asked again yet.
        let new = !self.tex.contains_key(&key);
        if new || self.unchecked.remove(&key) {
            if new {
                self.tex.insert(key.clone(), Slot::Pending);
            }
            let _ = self.tx.send(Req {
                key: key.clone(),
                path: path.to_string(),
                dir,
                by_type,
                size: px,
            });
        }
        match self.tex.get(&key) {
            Some(Slot::Ready(t, _)) => Some(t),
            _ => None,
        }
    }

    /// Paint the icon for `path` in `rect`, or a Fluent glyph until it is
    /// ready (or if the shell has none).
    pub fn paint(&mut self, painter: &egui::Painter, rect: Rect, path: &str, dir: bool, own: bool) {
        let px = (rect.height() * self.ppp.max(1.0)).round() as i32;
        if let Some(t) = self.get(path, dir, own, px) {
            let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
            painter.image(t.id(), rect, uv, Color32::WHITE);
        } else {
            let (g, c) = if dir {
                (icon::FOLDER, Color32::from_rgb(240, 196, 80))
            } else {
                (icon::FILE, style::MUTED())
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                g,
                egui::FontId::proportional(rect.height() * 0.9),
                c,
            );
        }
    }

    /// The shell's name for the type of a file ("Text Document").
    pub fn type_name(&mut self, name: &str, dir: bool) -> &str {
        let key = if dir {
            "<folder>".to_string()
        } else {
            match std::path::Path::new(name).extension() {
                Some(e) => format!(".{}", e.to_string_lossy().to_lowercase()),
                None => "<file>".to_string(),
            }
        };
        self.types.entry(key).or_insert_with(|| {
            let t = btu_shell::icons::type_name(name, dir);
            if !t.is_empty() {
                t
            } else if dir {
                "File folder".into()
            } else {
                "File".into()
            }
        })
    }
}

/// Write remembered icons: each distinct picture once, then the keys that
/// use it. Written aside and moved into place, so a half-written file is
/// never read.
fn write_file<'a>(file: &Path, icons: impl Iterator<Item = (&'a String, &'a Arc<Px>)>) -> std::io::Result<()> {
    let mut pics: Vec<(&Arc<Px>, Vec<&String>)> = Vec::new();
    let mut at: HashMap<*const Px, usize> = HashMap::new();
    for (k, px) in icons {
        let n = *at.entry(Arc::as_ptr(px)).or_insert_with(|| {
            pics.push((px, Vec::new()));
            pics.len() - 1
        });
        pics[n].1.push(k);
    }
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    let num = |out: &mut Vec<u8>, n: usize| out.extend_from_slice(&(n as u32).to_le_bytes());
    num(&mut out, pics.len());
    for (px, keys) in &pics {
        num(&mut out, px.size);
        out.extend_from_slice(&px.rgba);
        num(&mut out, keys.len());
        for k in keys {
            num(&mut out, k.len());
            out.extend_from_slice(k.as_bytes());
        }
    }
    let tmp = file.with_extension("tmp");
    std::fs::File::create(&tmp)?.write_all(&out)?;
    std::fs::rename(&tmp, file)
}

/// Read what `write_file` wrote: each picture with its keys. Anything
/// amiss (another version, cut short) reads as an error.
fn read_file(file: &Path) -> std::io::Result<Vec<(Px, Vec<String>)>> {
    let bad = || std::io::Error::new(std::io::ErrorKind::InvalidData, "not a remembered icons file");
    let mut data = Vec::new();
    std::fs::File::open(file)?.read_to_end(&mut data)?;
    let mut rest = data.strip_prefix(MAGIC.as_slice()).ok_or_else(bad)?;
    let mut take = |n: usize| -> std::io::Result<&[u8]> {
        let (a, b) = rest.split_at_checked(n).ok_or_else(bad)?;
        rest = b;
        Ok(a)
    };
    let mut out = Vec::new();
    let pics = u32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?) as usize;
    for _ in 0..pics {
        let size = u32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?) as usize;
        if !(1..=256).contains(&size) {
            return Err(bad());
        }
        let rgba = take(size * size * 4)?.to_vec();
        let n = u32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?) as usize;
        let mut keys = Vec::new();
        for _ in 0..n.min(KEEP) {
            let len = u32::from_le_bytes(take(4)?.try_into().map_err(|_| bad())?) as usize;
            keys.push(String::from_utf8(take(len)?.to_vec()).map_err(|_| bad())?);
        }
        out.push((Px { size, rgba }, keys));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_icons_read_back() {
        let dir = std::env::temp_dir().join(format!("btu-icons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("icons.cache");
        let a = Arc::new(Px { size: 2, rgba: (0..16).collect() });
        let b = Arc::new(Px { size: 1, rgba: vec![9, 8, 7, 6] });
        let (k1, k2, k3) = ("16|<folder>".to_string(), "16|c:\\a".to_string(), "16|.txt".to_string());
        write_file(&file, [(&k1, &a), (&k2, &a), (&k3, &b)].into_iter()).unwrap();
        let mut got = read_file(&file).unwrap();
        got.sort_by_key(|(p, _)| p.size);
        assert_eq!(got.len(), 2, "each picture once");
        assert_eq!(got[0].0, *b);
        assert_eq!(got[0].1, vec![k3]);
        assert_eq!(got[1].0, *a);
        assert_eq!(got[1].1, vec![k1, k2]);
        // Cut short: an error, not a panic.
        let data = std::fs::read(&file).unwrap();
        std::fs::write(&file, &data[..data.len() - 3]).unwrap();
        assert!(read_file(&file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
