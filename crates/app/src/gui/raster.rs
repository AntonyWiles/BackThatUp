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

use std::collections::HashMap;

use eframe::egui::epaint::textures::TexturesDelta;
use eframe::egui::epaint::{self, ClippedPrimitive, ImageData, Primitive, TextureId};
use eframe::egui::{Color32, ColorImage, TextureFilter};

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

/// Clear the canvas to `clear` and draw `prims`, using up to `threads`
/// threads (each draws a horizontal band).
pub fn render(
    canvas: &mut Canvas,
    prims: &[ClippedPrimitive],
    textures: &Textures,
    pixels_per_point: f32,
    clear: Color32,
    threads: usize,
) {
    let (w, h) = (canvas.w, canvas.h);
    if w == 0 || h == 0 {
        return;
    }
    let clear = pack(clear.r(), clear.g(), clear.b());
    // Bands of at least 32 rows: thinner ones cost more in set-up than they save.
    let bands = threads.clamp(1, (h / 32).max(1));
    let rows = h.div_ceil(bands);
    let draw = |y0: usize, px: &mut [u32]| {
        px.fill(clear);
        let mut band = Band {
            w,
            y0,
            y1: y0 + px.len() / w,
            px,
        };
        for p in prims {
            if let Primitive::Mesh(mesh) = &p.primitive {
                band.mesh(mesh, p.clip_rect, textures, pixels_per_point);
            }
        }
    };
    if bands == 1 {
        draw(0, &mut canvas.px);
        return;
    }
    std::thread::scope(|s| {
        for (i, px) in canvas.px.chunks_mut(rows * w).enumerate() {
            let draw = &draw;
            s.spawn(move || draw(i * rows, px));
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

/// Rows `y0..y1` of the canvas.
struct Band<'a> {
    w: usize,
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
        // Rounded like egui's wgpu renderer does for its scissor rectangle.
        let r = |v: f32| (v * ppp).round() as i32;
        let clip = Clip {
            x0: r(clip.min.x).max(0),
            y0: r(clip.min.y).max(self.y0 as i32),
            x1: r(clip.max.x).min(self.w as i32),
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
            // Barycentric weights at the first pixel centre, then per step.
            let xc = lo as f32 + 0.5;
            let mut w = edges.map(|(a, b, ox, oy)| (a * (xc - ox) + b * (yc - oy)) / area);
            let dw = edges.map(|(a, ..)| a / area);
            for d in span {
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
                for k in 0..3 {
                    w[k] += dw[k];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::epaint::{Mesh, Rect, pos2};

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
}
