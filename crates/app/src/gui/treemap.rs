//! Squarified treemap layout (Bruls, Huizing, van Wijk).

use eframe::egui::{Rect, pos2, vec2};

/// Lay out `values` (largest first, all > 0) inside `r`. Returns one
/// rectangle per value, in the same order.
pub fn squarify(values: &[f64], r: Rect) -> Vec<Rect> {
    let n = values.len();
    let mut out = vec![Rect::NOTHING; n];
    let total: f64 = values.iter().sum();
    if n == 0 || total <= 0.0 || r.width() <= 0.0 || r.height() <= 0.0 {
        return out;
    }
    let scale = (r.width() as f64 * r.height() as f64) / total;
    let areas: Vec<f64> = values.iter().map(|v| v * scale).collect();

    let mut rect = r;
    let mut i = 0;
    while i < n {
        let short = rect.width().min(rect.height()) as f64;
        let mut j = i + 1;
        let mut best = worst(&areas[i..j], short);
        while j < n {
            let w = worst(&areas[i..=j], short);
            if w > best {
                break;
            }
            best = w;
            j += 1;
        }
        let sum: f64 = areas[i..j].iter().sum();
        if rect.width() >= rect.height() {
            // A column on the left.
            let w = (sum / rect.height() as f64) as f32;
            let mut y = rect.top();
            for k in i..j {
                let h = (areas[k] / w as f64) as f32;
                out[k] = Rect::from_min_size(pos2(rect.left(), y), vec2(w, h));
                y += h;
            }
            rect.min.x += w;
        } else {
            // A row along the top.
            let h = (sum / rect.width() as f64) as f32;
            let mut x = rect.left();
            for k in i..j {
                let w = (areas[k] / h as f64) as f32;
                out[k] = Rect::from_min_size(pos2(x, rect.top()), vec2(w, h));
                x += w;
            }
            rect.min.y += h;
        }
        i = j;
    }
    out
}

/// Worst aspect ratio in a row of `row` areas laid along a side of `short`.
fn worst(row: &[f64], short: f64) -> f64 {
    let sum: f64 = row.iter().sum();
    let max = row.iter().cloned().fold(f64::MIN, f64::max);
    let min = row.iter().cloned().fold(f64::MAX, f64::min);
    let s2 = short * short;
    (s2 * max / (sum * sum)).max(sum * sum / (s2 * min))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_the_rectangle() {
        let r = Rect::from_min_size(pos2(0.0, 0.0), vec2(600.0, 400.0));
        let vals = [6.0, 6.0, 4.0, 3.0, 2.0, 2.0, 1.0];
        let rects = squarify(&vals, r);
        let area: f32 = rects.iter().map(|x| x.area()).sum();
        assert!((area - r.area()).abs() < 1.0, "{area}");
        for (x, v) in rects.iter().zip(vals) {
            let expect = v as f32 / 24.0 * r.area();
            assert!((x.area() - expect).abs() < 1.0);
            assert!(r.expand(0.01).contains_rect(*x));
        }
    }
}
