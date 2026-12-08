//! The shell's file and folder icons as egui textures, and the shell's names
//! for file types. Icons are drawn on a worker thread and appear as they
//! arrive; most files share their extension's icon, so a folder of
//! thousands of files needs only a handful.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};

use egui::{Color32, Rect, TextureHandle, TextureOptions, pos2};

use super::style::{self, icon};

enum Slot {
    Pending,
    Ready(TextureHandle),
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
    shared: HashMap<(usize, i32), TextureHandle>,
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
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            btu_shell::com_init();
            while let Ok(r) = req_rx.recv() {
                let icon = btu_shell::icons::icon(&r.path, r.dir, r.by_type, r.size);
                if done_tx.send((r.key, icon)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Icons {
            tex: HashMap::new(),
            shared: HashMap::new(),
            types: HashMap::new(),
            tx,
            rx,
            ppp: 0.0,
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        while let Ok((key, icon)) = self.rx.try_recv() {
            // Asked for before the scale changed: no longer wanted.
            if !self.tex.contains_key(&key) {
                continue;
            }
            let slot = match icon {
                Some(i) => {
                    let same = i.index.map(|n| (i.size, n));
                    let t = match same.and_then(|s| self.shared.get(&s)) {
                        Some(t) => t.clone(),
                        None => {
                            let img = egui::ColorImage::from_rgba_premultiplied([i.size, i.size], &i.rgba);
                            let t = ctx.load_texture(format!("icon:{key}"), img, TextureOptions::LINEAR);
                            if let Some(s) = same {
                                self.shared.insert(s, t.clone());
                            }
                            t
                        }
                    };
                    Slot::Ready(t)
                }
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
            self.ppp = ppp;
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
        if !self.tex.contains_key(&key) {
            self.tex.insert(key.clone(), Slot::Pending);
            let _ = self.tx.send(Req {
                key: key.clone(),
                path: path.to_string(),
                dir,
                by_type,
                size: px,
            });
        }
        match self.tex.get(&key) {
            Some(Slot::Ready(t)) => Some(t),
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
