//! Draws egui's triangles into a plain pixel buffer on the CPU, for the
//! software renderer (`soft.rs`).
//!
//! egui hands over meshes: triangles whose vertices carry a position, a
//! texture coordinate and a premultiplied sRGB colour. A pixel's colour is
//! the interpolated vertex colour times the texture sample, blended over
//! what is already there with premultiplied alpha, all in sRGB space, as
//! egui's own GPU shader does for a non-sRGB framebuffer.
//!
//! Most of a UI is flat-coloured rectangles, so triangles with one colour
//! and one texture coordinate are filled without per-pixel maths. The
//! window is split into bands drawn on separate threads.
//!
//! Most frames change little or nothing (the pointer moved within a row, or
//! from one row to the next): `changed` finds the rectangle where they
//! differ from the last one, and `render_area` draws only that.

use std::collections::HashMap;

use egui::epaint::textures::TexturesDelta;
use egui::epaint::{self, ClippedPrimitive, ImageData, Primitive, TextureId};
use egui::{Color32, ColorImage, TextureFilter};

/// An image egui uploaded (fonts, icons), as premultiplied RGBA.
struct Texture {
    w: usize,
    h: usize,
    px: Vec<[u8; 4]>,
    linear: bool,
}

#[derive(Default)]
pub struct Textures(HashMap<TextureId, Texture>);

impl Textures {
    /// Apply new and changed textures. Call before drawing a frame.
    pub fn update(&mut self, delta: &TexturesDelta) {
        for (id, d) in delta.set.iter().flat_map(|(id, ds)| ds.iter().map(move |d| (id, d))) {
            let ImageData::Color(img) = &d.image;
            let px: Vec<[u8; 4]> = img.pixels.iter().map(|c| c.to_array()).collect();
            let [w, h] = img.size;
            let linear = d.options.magnification == TextureFilter::Linear;
            match d.pos {
                None => {
                    self.0.insert(*id, Texture { w, h, px, linear });
                }
                Some([x, y]) => {
                    let Some(t) = self.0.get_mut(id) else { continue };
                    for row in 0..h {
                        let dst = (y + row) * t.w + x;
                        if y + row < t.h && x + w <= t.w {
                            t.px[dst..dst + w].copy_from_slice(&px[row * w..(row + 1) * w]);
                        }
                    }
                }
            }
        }
    }

    /// Drop freed textures. Call after drawing a frame.
    pub fn free(&mut self, delta: &TexturesDelta) {
        for id in &delta.free {
            self.0.remove(id);
        }
    }
}

/// The window's pixels, 0x00RRGGBB, row by row (what softbuffer shows).
#[derive(Default)]
pub struct Canvas {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u32>,
}

impl Canvas {
    pub fn resize(&mut self, w: usize, h: usize) {
        self.w = w;
        self.h = h;
        self.px.resize(w * h, 0);
    }

    pub fn to_image(&self) -> ColorImage {
        let pixels = self
            .px
            .iter()
            .map(|&p| Color32::from_rgb((p >> 16) as u8, (p >> 8) as u8, p as u8))
            .collect();
        ColorImage::new([self.w, self.h], pixels)
    }
}

/// Pixel rectangle `[x0, x1) x [y0, y1)` of the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub x0: usize,
    pub y0: usize,
    pub x1: usize,
    pub y1: usize,
}

impl Area {
    /// The whole of a `w` x `h` canvas.
    pub fn all(w: usize, h: usize) -> Self {
        Area { x0: 0, y0: 0, x1: w, y1: h }
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    /// The smallest area holding both.
    pub fn union(self, o: Area) -> Area {
        if self.is_empty() {
            return o;
        }
        if o.is_empty() {
            return self;
        }
        Area {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }

    /// The part inside a `w` x `h` canvas.
    pub fn within(self, w: usize, h: usize) -> Area {
        Area { x0: self.x0.min(w), y0: self.y0.min(h), x1: self.x1.min(w), y1: self.y1.min(h) }
    }
}

/// One triangle as drawn: where it is clipped, what it samples, its corners.
#[derive(Clone, Copy, PartialEq)]
struct Tri {
    clip: epaint::Rect,
    tex: TextureId,
    v: [epaint::Vertex; 3],
}

/// Every triangle of `prims`, in drawing order.
fn tris(prims: &[ClippedPrimitive]) -> impl DoubleEndedIterator<Item = Tri> + '_ {
    prims.iter().flat_map(|p| {
        let mesh = match &p.primitive {
            Primitive::Mesh(m) => Some(m),
            Primitive::Callback(_) => None,
        };
        mesh.into_iter().flat_map(move |m| {
            m.indices.as_chunks::<3>().0.iter().map(move |t| Tri {
                clip: p.clip_rect,
                tex: m.texture_id,
                v: t.map(|i| m.vertices.get(i as usize).copied().unwrap_or_default()),
            })
        })
    })
}

/// Where a frame drawing `new` differs from one that drew `old`, on a
/// `w` x `h` canvas: `None` when every pixel would come out the same.
///
/// Triangles the two have in common at the start and at the end are the
/// same and drawn in the same order, so pixels that only they cover are
/// unchanged. The rest (the ones removed, added or changed in between)
/// bound the area to draw again.
pub fn changed(old: &[ClippedPrimitive], new: &[ClippedPrimitive], ppp: f32, w: usize, h: usize) -> Option<Area> {
    let count = |p: &[ClippedPrimitive]| -> usize {
        p.iter()
            .map(|p| match &p.primitive {
                Primitive::Mesh(m) => m.indices.len() / 3,
                Primitive::Callback(_) => 0,
            })
            .sum()
    };
    let (n_old, n_new) = (count(old), count(new));
    let same_start = tris(old).zip(tris(new)).take_while(|(a, b)| a == b).count();
    let room = n_old.min(n_new) - same_start;
    let same_end = tris(old).rev().zip(tris(new).rev()).take(room).take_while(|(a, b)| a == b).count();
    let differ = |n: usize| n - same_start - same_end;
    let mut area: Option<Area> = None;
    let gone = tris(old).skip(same_start).take(differ(n_old));
    let added = tris(new).skip(same_start).take(differ(n_new));
    for t in gone.chain(added) {
        let (mut x0, mut y0, mut x1, mut y1) = (f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        for v in &t.v {
            x0 = x0.min(v.pos.x);
            y0 = y0.min(v.pos.y);
            x1 = x1.max(v.pos.x);
            y1 = y1.max(v.pos.y);
        }
        let (x0, y0) = (x0.max(t.clip.min.x) * ppp, y0.max(t.clip.min.y) * ppp);
        let (x1, y1) = (x1.min(t.clip.max.x) * ppp, y1.min(t.clip.max.y) * ppp);
        if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
            return Some(Area::all(w, h)); // no telling where it lands
        }
        if x0 >= x1 || y0 >= y1 {
            continue; // clipped away entirely
        }
        // A pixel to spare each way, for rounding.
        let px = |v: f32| v.max(0.0) as usize;
        let a = Area {
            x0: px(x0.floor() - 1.0),
            y0: px(y0.floor() - 1.0),
            x1: px(x1.ceil() + 1.0),
            y1: px(y1.ceil() + 1.0),
        }
        .within(w, h);
        area = Some(area.map_or(a, |b| b.union(a)));
    }
    area.filter(|a| !a.is_empty())
}

/// Clear the canvas to `clear` and draw `prims`, using up to `threads`
/// threads (each draws a horizontal band).
#[cfg(test)]
pub fn render(
    canvas: &mut Canvas,
    prims: &[ClippedPrimitive],
    textures: &Textures,
    pixels_per_point: f32,
    clear: Color32,
    threads: usize,
) {
    let all = Area::all(canvas.w, canvas.h);
    render_area(canvas, prims, textures, pixels_per_point, clear, threads, all);
}

/// `render`, for the pixels in `area` only; the rest of the canvas is kept.
pub fn render_area(
    canvas: &mut Canvas,
    prims: &[ClippedPrimitive],
    textures: &Textures,
    pixels_per_point: f32,
    clear: Color32,
    threads: usize,
    area: Area,
) {
    let w = canvas.w;
    let area = area.within(canvas.w, canvas.h);
    if area.is_empty() {
        return;
    }
    let clear = pack(clear.r(), clear.g(), clear.b());
    // Bands of at least 32 rows: thinner ones cost more in set-up than they save.
    let h = area.y1 - area.y0;
    let bands = threads.clamp(1, (h / 32).max(1));
    let rows = h.div_ceil(bands);
    let draw = |y0: usize, px: &mut [u32]| {
        let mut band = Band {
            w,
            x0: area.x0,
            x1: area.x1,
            y0,
            y1: y0 + px.len() / w,
            px,
        };
        band.clear(clear);
        for p in prims {
            if let Primitive::Mesh(mesh) = &p.primitive {
                band.mesh(mesh, p.clip_rect, textures, pixels_per_point);
            }
        }
    };
    let px = &mut canvas.px[area.y0 * w..area.y1 * w];
    if bands == 1 {
        draw(area.y0, px);
        return;
    }
    std::thread::scope(|s| {
        for (i, px) in px.chunks_mut(rows * w).enumerate() {
            let draw = &draw;
            s.spawn(move || draw(area.y0 + i * rows, px));
        }
    });
}

fn pack(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// Premultiplied `src` over the opaque pixel `dst`.
#[inline]
fn blend(dst: u32, src: [u8; 4]) -> u32 {
    let a = src[3] as u32;
    if a == 255 {
        return pack(src[0], src[1], src[2]);
    }
    let ia = 255 - a;
    let ch = |s: u8, d: u32| (s as u32 + (d * ia + 127) / 255).min(255);
    ch(src[0], dst >> 16 & 255) << 16 | ch(src[1], dst >> 8 & 255) << 8 | ch(src[2], dst & 255)
}

/// Vertex colour (premultiplied, 0-255 floats) times a texel.
#[inline]
fn modulate(c: [f32; 4], t: [u8; 4]) -> [u8; 4] {
    let m = |i: usize| (c[i] * t[i] as f32 * (1.0 / 255.0) + 0.5).clamp(0.0, 255.0) as u8;
    [m(0), m(1), m(2), m(3)]
}

impl Texture {
    fn sample(&self, u: f32, v: f32) -> [u8; 4] {
        if !self.linear {
            let x = ((u * self.w as f32) as isize).clamp(0, self.w as isize - 1) as usize;
            let y = ((v * self.h as f32) as isize).clamp(0, self.h as isize - 1) as usize;
            return self.px[y * self.w + x];
        }
        // Bilinear, texel centres at (i + 0.5) / size, clamped at the edges.
        let fx = u * self.w as f32 - 0.5;
        let fy = v * self.h as f32 - 0.5;
        let (x0, y0) = (fx.floor(), fy.floor());
        let (tx, ty) = (fx - x0, fy - y0);
        let cx = |x: f32| (x as isize).clamp(0, self.w as isize - 1) as usize;
        let cy = |y: f32| (y as isize).clamp(0, self.h as isize - 1) as usize;
        let (xa, xb, ya, yb) = (cx(x0), cx(x0 + 1.0), cy(y0), cy(y0 + 1.0));
        let p = |x: usize, y: usize| self.px[y * self.w + x];
        let (a, b, c, d) = (p(xa, ya), p(xb, ya), p(xa, yb), p(xb, yb));
        let mut out = [0u8; 4];
        for i in 0..4 {
            let top = a[i] as f32 + (b[i] as f32 - a[i] as f32) * tx;
            let bot = c[i] as f32 + (d[i] as f32 - c[i] as f32) * tx;
            out[i] = (top + (bot - top) * ty + 0.5) as u8;
        }
        out
    }
}

/// Rows `y0..y1` of the canvas, drawn between columns `x0..x1`.
struct Band<'a> {
    w: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
    px: &'a mut [u32],
}

/// Pixel rectangle `[x0, x1) x [y0, y1)`.
#[derive(Clone, Copy)]
struct Clip {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Band<'_> {
    fn clear(&mut self, clear: u32) {
        if self.x0 == 0 && self.x1 == self.w {
            self.px.fill(clear);
        } else {
            for row in self.px.chunks_mut(self.w) {
                row[self.x0..self.x1].fill(clear);
            }
        }
    }

    fn mesh(
        &mut self,
        mesh: &epaint::Mesh,
        clip: epaint::Rect,
        textures: &Textures,
        ppp: f32,
    ) {
        let Some(tex) = textures.0.get(&mesh.texture_id) else {
            return;
        };
        // Rounded the way egui's GPU renderers round their scissor rectangle.
        let r = |v: f32| (v * ppp).round() as i32;
        let clip = Clip {
            x0: r(clip.min.x).max(self.x0 as i32),
            y0: r(clip.min.y).max(self.y0 as i32),
            x1: r(clip.max.x).min(self.x1 as i32),
            y1: r(clip.max.y).min(self.y1 as i32),
        };
        if clip.x0 >= clip.x1 || clip.y0 >= clip.y1 {
            return;
        }
        for t in mesh.indices.as_chunks::<3>().0 {
            let v = |i: u32| &mesh.vertices[i as usize];
            self.triangle([v(t[0]), v(t[1]), v(t[2])], clip, tex, ppp);
        }
    }

    fn triangle(&mut self, v: [&epaint::Vertex; 3], clip: Clip, tex: &Texture, ppp: f32) {
        let mut p = v.map(|v| [v.pos.x * ppp, v.pos.y * ppp]);
        let mut v = v;
        let cross = |a: [f32; 2], b: [f32; 2], c: [f32; 2]| {
            (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
        };
        let mut area = cross(p[0], p[1], p[2]);
        if area == 0.0 || !area.is_finite() {
            return;
        }
        if area < 0.0 {
            p.swap(1, 2);
            v.swap(1, 2);
            area = -area;
        }
        let min_y = p[0][1].min(p[1][1]).min(p[2][1]);
        let max_y = p[0][1].max(p[1][1]).max(p[2][1]);
        // Rows whose centre (y + 0.5) can be inside.
        let ys = ((min_y - 0.5).ceil() as i32).max(clip.y0);
        let ye = ((max_y - 0.5).ceil() as i32).min(clip.y1);
        if ys >= ye {
            return;
        }

        // Edge k is opposite vertex k; its function, divided by `area`, is
        // vertex k's barycentric weight. E(x, y) = a * (x - ox) + b * (y - oy),
        // non-negative inside.
        let edges = [(1, 2), (2, 0), (0, 1)].map(|(i, j)| {
            let (o, e) = (p[i], p[j]);
            (o[1] - e[1], e[0] - o[0], o[0], o[1])
        });

        let cols = v.map(|v| {
            let c = v.color.to_array();
            [c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32]
        });
        let flat_color = v[0].color == v[1].color && v[1].color == v[2].color;
        let flat_uv = v[0].uv == v[1].uv && v[1].uv == v[2].uv;
        let flat = (flat_color && flat_uv).then(|| modulate(cols[0], tex.sample(v[0].uv.x, v[0].uv.y)));
        if flat.is_some_and(|c| c[3] == 0 && c[0] == 0 && c[1] == 0 && c[2] == 0) {
            return;
        }
        let inv_area = 1.0 / area;

        for y in ys..ye {
            let yc = y as f32 + 0.5;
            let (mut lo, mut hi) = (clip.x0, clip.x1);
            for &(a, b, ox, oy) in &edges {
                let c = b * (yc - oy);
                if a > 0.0 {
                    // Inside where x >= x0; a pixel centre exactly on the
                    // edge counts here and not in the neighbour sharing it.
                    let x0 = ox - c / a;
                    lo = lo.max((x0 - 0.5).ceil() as i32);
                } else if a < 0.0 {
                    let x0 = ox - c / a;
                    hi = hi.min((x0 - 0.5).ceil() as i32);
                } else if !(c > 0.0 || (c == 0.0 && b > 0.0)) {
                    lo = hi;
                }
            }
            if lo >= hi {
                continue;
            }
            let row = (y as usize - self.y0) * self.w;
            let span = &mut self.px[row + lo as usize..row + hi as usize];
            if let Some(src) = flat {
                if src[3] == 255 {
                    span.fill(pack(src[0], src[1], src[2]));
                } else {
                    for d in span {
                        *d = blend(*d, src);
                    }
                }
                continue;
            }
            // Barycentric weights at each pixel centre, worked out afresh
            // rather than stepped from the span's start: a pixel comes out
            // the same whether the whole span is drawn or part of it.
            let row_w = edges.map(|(_, b, _, oy)| b * (yc - oy));
            for (x, d) in (lo..hi).zip(span) {
                let xc = x as f32 + 0.5;
                let w: [f32; 3] = std::array::from_fn(|k| (edges[k].0 * (xc - edges[k].2) + row_w[k]) * inv_area);
                let c = if flat_color {
                    cols[0]
                } else {
                    let mut c = [0.0; 4];
                    for (i, ch) in c.iter_mut().enumerate() {
                        *ch = w[0] * cols[0][i] + w[1] * cols[1][i] + w[2] * cols[2][i];
                    }
                    c
                };
                let t = if flat_uv {
                    tex.sample(v[0].uv.x, v[0].uv.y)
                } else {
                    let u = w[0] * v[0].uv.x + w[1] * v[1].uv.x + w[2] * v[2].uv.x;
                    let vv = w[0] * v[0].uv.y + w[1] * v[1].uv.y + w[2] * v[2].uv.y;
                    tex.sample(u, vv)
                };
                let src = modulate(c, t);
                if src[3] != 0 || src[0] != 0 || src[1] != 0 || src[2] != 0 {
                    *d = blend(*d, src);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{Mesh, Rect, pos2};

    /// A canvas with one white 1x1 texture (id Managed(0)), like egui's
    /// font atlas corner that flat shapes sample.
    fn setup(w: usize, h: usize) -> (Canvas, Textures) {
        let mut t = Textures::default();
        t.0.insert(
            TextureId::Managed(0),
            Texture { w: 1, h: 1, px: vec![[255; 4]], linear: true },
        );
        let mut c = Canvas::default();
        c.resize(w, h);
        (c, t)
    }

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32, color: Color32) -> ClippedPrimitive {
        let mut mesh = Mesh::default();
        mesh.add_colored_rect(Rect::from_min_max(pos2(x0, y0), pos2(x1, y1)), color);
        ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }
    }

    #[test]
    fn fills_exactly_the_covered_pixels() {
        for threads in [1, 4] {
            let (mut c, t) = setup(64, 64);
            let prims = [rect(2.0, 3.0, 10.0, 40.0, Color32::RED)];
            render(&mut c, &prims, &t, 1.0, Color32::BLACK, threads);
            for y in 0..64 {
                for x in 0..64 {
                    let inside = (2..10).contains(&x) && (3..40).contains(&y);
                    let want = if inside { 0xff0000 } else { 0 };
                    assert_eq!(c.px[y * 64 + x], want, "({x},{y}) with {threads} threads");
                }
            }
        }
    }

    #[test]
    fn shared_edges_are_blended_once() {
        // A half-transparent square: its two triangles meet on the diagonal,
        // where pixel centres sit exactly on the edge.
        let (mut c, t) = setup(16, 16);
        let half = Color32::from_rgba_premultiplied(128, 0, 0, 128);
        render(&mut c, &[rect(0.0, 0.0, 16.0, 16.0, half)], &t, 1.0, Color32::BLACK, 1);
        assert!(c.px.iter().all(|&p| p == 0x800000), "no seams or doubled pixels");
    }

    #[test]
    fn clip_rects_and_scaling_apply() {
        let (mut c, t) = setup(40, 40);
        let mut p = rect(0.0, 0.0, 20.0, 20.0, Color32::WHITE);
        p.clip_rect = Rect::from_min_max(pos2(5.0, 5.0), pos2(10.0, 10.0));
        // At 2 pixels per point the clip covers pixels 10..20.
        render(&mut c, &[p], &t, 2.0, Color32::BLACK, 1);
        let lit: usize = c.px.iter().filter(|&&p| p != 0).count();
        assert_eq!(lit, 100);
        assert_eq!(c.px[10 * 40 + 10], 0xffffff);
        assert_eq!(c.px[9 * 40 + 10], 0);
    }

    #[test]
    fn colours_and_textures_interpolate() {
        let (mut c, mut t) = setup(8, 1);
        // A 2x1 texture, black then white, sampled nearest.
        t.0.insert(
            TextureId::Managed(1),
            Texture { w: 2, h: 1, px: vec![[0, 0, 0, 255], [255; 4]], linear: false },
        );
        let mut mesh = Mesh::with_texture(TextureId::Managed(1));
        let r = Rect::from_min_max(pos2(0.0, 0.0), pos2(8.0, 1.0));
        mesh.add_rect_with_uv(r, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        let p = ClippedPrimitive { clip_rect: Rect::EVERYTHING, primitive: Primitive::Mesh(mesh) };
        render(&mut c, &[p], &t, 1.0, Color32::BLUE, 1);
        assert_eq!(&c.px[..4], &[0; 4], "left half samples the black texel");
        assert_eq!(&c.px[4..], &[0xffffff; 4], "right half the white one");
    }

    /// A list as egui batches it: one mesh of row backgrounds, the hovered
    /// row lit, with a shaded, textured strip across all the rows (like
    /// text), and a scroll area's clip; `tip` adds a tooltip on top.
    fn list(hovered: usize, tip: bool) -> Vec<ClippedPrimitive> {
        let mut mesh = Mesh::default();
        for row in 0..10 {
            let y = 4.0 + row as f32 * 7.5;
            let c = if row == hovered { Color32::from_rgb(40, 60, 120) } else { Color32::from_rgb(20, 20, 24) };
            mesh.add_colored_rect(Rect::from_min_max(pos2(2.0, y), pos2(90.0, y + 7.0)), c);
            let half = Color32::from_rgba_premultiplied(30, 30, 30, 128);
            mesh.add_colored_rect(Rect::from_min_max(pos2(10.3, y + 1.2), pos2(50.7, y + 5.9)), half);
        }
        let mut text = Mesh::with_texture(TextureId::Managed(1));
        let r = Rect::from_min_max(pos2(5.5, 3.0), pos2(80.25, 70.0));
        text.add_rect_with_uv(r, Rect::from_min_max(pos2(0.1, 0.0), pos2(0.9, 1.0)), Color32::from_rgba_premultiplied(200, 180, 90, 200));
        let mut shaded = Mesh::default();
        let base = shaded.vertices.len() as u32;
        for (p, c) in [((3.0, 60.0), Color32::RED), ((95.0, 62.0), Color32::GREEN), ((40.0, 79.0), Color32::BLUE)] {
            shaded.vertices.push(epaint::Vertex { pos: pos2(p.0, p.1), uv: epaint::WHITE_UV, color: c });
        }
        shaded.add_triangle(base, base + 1, base + 2);
        let clip = Rect::from_min_max(pos2(0.0, 2.0), pos2(100.0, 78.0));
        let mut prims: Vec<ClippedPrimitive> = [mesh, text, shaded]
            .into_iter()
            .map(|m| ClippedPrimitive { clip_rect: clip, primitive: Primitive::Mesh(m) })
            .collect();
        if tip {
            prims.push(rect(60.0, 30.0, 85.0, 40.0, Color32::from_rgb(250, 250, 200)));
        }
        prims
    }

    fn list_setup() -> (Canvas, Textures) {
        let (c, mut t) = setup(150, 125);
        t.0.insert(
            TextureId::Managed(1),
            Texture { w: 2, h: 1, px: vec![[0, 0, 0, 255], [255; 4]], linear: true },
        );
        (c, t)
    }

    #[test]
    fn unchanged_frames_need_no_drawing() {
        assert_eq!(changed(&list(3, false), &list(3, false), 1.5, 150, 125), None);
        assert_eq!(changed(&[], &[], 1.0, 10, 10), None);
    }

    #[test]
    fn drawing_what_changed_matches_drawing_everything() {
        let ppp = 1.5;
        let cases = [((2, false), (3, false)), ((3, false), (7, false)), ((3, false), (3, true)), ((5, true), (1, false))];
        for (a, b) in cases {
            let (mut part, t) = list_setup();
            let (mut whole, _) = list_setup();
            let (a, b) = (list(a.0, a.1), list(b.0, b.1));
            render(&mut part, &a, &t, ppp, Color32::BLACK, 4);
            let area = changed(&a, &b, ppp, 150, 125).expect("something changed");
            assert_ne!(area, Area::all(150, 125), "only part of it");
            render_area(&mut part, &b, &t, ppp, Color32::BLACK, 4, area);
            render(&mut whole, &b, &t, ppp, Color32::BLACK, 4);
            assert!(part.px == whole.px, "frame drawn in part differs, area {area:?}");
        }
    }

    #[test]
    fn hovering_the_next_row_redraws_about_two_rows() {
        let area = changed(&list(3, false), &list(4, false), 1.0, 150, 125).expect("changed");
        // Rows 3 and 4 span y 26.5..41.5 (points = pixels here).
        assert!(area.y0 >= 24 && area.y1 <= 44, "{area:?}");
    }
}
