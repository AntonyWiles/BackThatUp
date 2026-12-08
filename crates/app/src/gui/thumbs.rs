//! Files' thumbnails (photos, videos, documents) as the shell makes them,
//! for the medium, large and extra large icon views.
//!
//! Unlike icons, every file has its own, and they are big: those in view
//! are always kept, and those scrolled past only up to `BUDGET`, the least
//! recently seen let go first. They are made on their own threads, so a
//! slow one (a long video) never holds up the icons, and asking for one
//! that has scrolled out of view before it was started is called off.
//! Until a file's thumbnail is ready, or if it has none, its icon is shown.

use std::collections::{HashMap, VecDeque};
use std::hash::Hash;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};

use egui::{Color32, Rect, TextureHandle, TextureOptions, pos2, vec2};

/// Threads making thumbnails.
const WORKERS: usize = 3;

/// Bytes of pixels kept for thumbnails out of view.
const BUDGET: usize = 64 << 20;

/// Files found to have no thumbnail, remembered so as not to ask again.
const KEEP_MISSING: usize = 20_000;

/// A file as it was when its thumbnail was made: a changed file (another
/// size or time) is asked for again.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Key {
    /// Lower case.
    path: String,
    px: i32,
    modified: u64,
    size: u64,
}

enum State<T> {
    Pending,
    Ready(T, [usize; 2]),
    Missing,
}

struct Slot<T> {
    state: State<T>,
    /// The frame it was last drawn in.
    used: u64,
}

struct Req {
    key: Key,
    path: String,
}

type Queue = Arc<(Mutex<VecDeque<Req>>, Condvar)>;

pub struct Thumbs {
    slots: HashMap<Key, Slot<TextureHandle>>,
    queue: Queue,
    rx: Receiver<(Key, Option<btu_shell::icons::Thumbnail>)>,
    frame: u64,
    ppp: f32,
    made: u64,
}

impl Thumbs {
    pub fn new(ctx: &egui::Context) -> Thumbs {
        let queue: Queue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        let (done_tx, rx) = mpsc::channel();
        for _ in 0..WORKERS {
            let (queue, done_tx, ctx) = (queue.clone(), done_tx.clone(), ctx.clone());
            std::thread::spawn(move || {
                btu_shell::com_init();
                loop {
                    let r = {
                        let (lock, ready) = &*queue;
                        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            match q.pop_front() {
                                Some(r) => break r,
                                None => q = ready.wait(q).unwrap_or_else(|e| e.into_inner()),
                            }
                        }
                    };
                    let t = btu_shell::icons::thumbnail(&r.path, r.key.px);
                    if done_tx.send((r.key, t)).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                }
            });
        }
        Thumbs { slots: HashMap::new(), queue, rx, frame: 0, ppp: 1.0, made: 0 }
    }

    /// Start of a frame: call off what went out of view before it was
    /// started, take finished thumbnails, and let go of the oldest unseen.
    pub fn frame(&mut self, ctx: &egui::Context) {
        self.ppp = ctx.pixels_per_point().max(0.5);
        self.frame += 1;
        let seen = self.frame - 1;
        {
            let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
            let slots = &mut self.slots;
            q.retain(|r| {
                let keep = slots.get(&r.key).is_some_and(|s| s.used >= seen);
                if !keep {
                    slots.remove(&r.key);
                }
                keep
            });
        }
        while let Ok((key, t)) = self.rx.try_recv() {
            // Called off while it was being made: drop it.
            let Some(slot) = self.slots.get_mut(&key) else { continue };
            slot.state = match t {
                Some(t) => {
                    let img = egui::ColorImage::from_rgba_premultiplied([t.w, t.h], &t.rgba);
                    self.made += 1;
                    let tex = ctx.load_texture(format!("thumb:{}", self.made), img, TextureOptions::LINEAR);
                    State::Ready(tex, [t.w, t.h])
                }
                None => State::Missing,
            };
        }
        evict(&mut self.slots, seen, BUDGET, KEEP_MISSING);
    }

    /// Paint the thumbnail of the file at `path` in `rect`, at its own size
    /// (never stretched), centred and sitting on the bottom edge, as
    /// Explorer does. False if there is none to paint yet: paint its icon.
    pub fn paint(&mut self, painter: &egui::Painter, rect: Rect, path: &str, modified: u64, size: u64) -> bool {
        let px = (rect.width().min(rect.height()) * self.ppp).round() as i32;
        if px < 8 {
            return false;
        }
        let key = Key { path: path.to_lowercase(), px, modified, size };
        let frame = self.frame;
        let slot = match self.slots.get_mut(&key) {
            Some(s) => s,
            None => {
                let (lock, ready) = &*self.queue;
                lock.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push_back(Req { key: key.clone(), path: path.to_string() });
                ready.notify_one();
                self.slots.entry(key).or_insert(Slot { state: State::Pending, used: frame })
            }
        };
        slot.used = frame;
        let State::Ready(tex, [w, h]) = &slot.state else { return false };
        let s = vec2(*w as f32, *h as f32) / self.ppp;
        // On whole pixels, so it is drawn sharp.
        let snap = |v: f32| (v * self.ppp).round() / self.ppp;
        let min = pos2(snap(rect.center().x - s.x / 2.0), snap(rect.bottom() - s.y));
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        painter.image(tex.id(), Rect::from_min_size(min, s), uv, Color32::WHITE);
        true
    }
}

/// Let go of thumbnails not drawn since frame `seen`, least recently drawn
/// first, until those left out of view take at most `budget` bytes; and of
/// the oldest "has none" answers beyond `keep_missing`. Those in view are
/// always kept. Pending ones are left alone (`frame` calls them off).
fn evict<K: Clone + Eq + Hash, T>(slots: &mut HashMap<K, Slot<T>>, seen: u64, budget: usize, keep_missing: usize) {
    let mut unseen = 0;
    let mut missing = 0;
    for s in slots.values() {
        match s.state {
            State::Ready(_, [w, h]) if s.used < seen => unseen += w * h * 4,
            State::Missing => missing += 1,
            _ => {}
        }
    }
    if unseen > budget {
        let mut old: Vec<(u64, K, usize)> = slots
            .iter()
            .filter_map(|(k, s)| match s.state {
                State::Ready(_, [w, h]) if s.used < seen => Some((s.used, k.clone(), w * h * 4)),
                _ => None,
            })
            .collect();
        old.sort_unstable_by_key(|o| o.0);
        for (_, k, bytes) in old {
            if unseen <= budget {
                break;
            }
            slots.remove(&k);
            unseen -= bytes;
        }
    }
    if missing > keep_missing {
        let mut old: Vec<(u64, K)> = slots
            .iter()
            .filter(|(_, s)| matches!(s.state, State::Missing))
            .map(|(k, s)| (s.used, k.clone()))
            .collect();
        old.sort_unstable_by_key(|o| o.0);
        for (_, k) in old.into_iter().take(missing - keep_missing) {
            slots.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(used: u64, side: usize) -> Slot<()> {
        Slot { state: State::Ready((), [side, side]), used }
    }

    #[test]
    fn keeps_what_is_in_view_and_the_newest_within_budget() {
        let mut s: HashMap<u32, Slot<()>> = HashMap::new();
        // 10 x 10 pixels: 400 bytes each.
        s.insert(1, ready(1, 10));
        s.insert(2, ready(2, 10));
        s.insert(3, ready(3, 10));
        s.insert(4, ready(9, 10));
        s.insert(5, ready(9, 10));
        s.insert(6, Slot { state: State::Pending, used: 0 });
        // In view: drawn in frame 9. Room for two unseen.
        evict(&mut s, 9, 800, 10);
        let mut left: Vec<u32> = s.keys().copied().collect();
        left.sort();
        assert_eq!(left, vec![2, 3, 4, 5, 6], "the oldest unseen let go");
        // No room at all: only those in view (and pending) stay, however big.
        s.insert(7, ready(9, 1000));
        evict(&mut s, 9, 0, 10);
        let mut left: Vec<u32> = s.keys().copied().collect();
        left.sort();
        assert_eq!(left, vec![4, 5, 6, 7]);
    }

    #[test]
    fn remembers_only_so_many_without_a_thumbnail() {
        let mut s: HashMap<u32, Slot<()>> = HashMap::new();
        for i in 0..5 {
            s.insert(i, Slot { state: State::Missing, used: i as u64 });
        }
        evict(&mut s, 10, 0, 3);
        let mut left: Vec<u32> = s.keys().copied().collect();
        left.sort();
        assert_eq!(left, vec![2, 3, 4]);
    }
}
