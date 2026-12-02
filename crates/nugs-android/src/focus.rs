//! Lens blur from a depth map: what is behind or in front of the focus plane
//! is blurred by a disc whose size grows with the distance from it, and
//! bright points bloom into discs, as through a wide-open lens.
use rayon::prelude::*;
use spektrafilm_math::{image::ImageBuf, precision};

/// Where and how: `x`, `y` are fractions of the picture, `aperture` an f-number.
#[derive(Clone, Copy)]
pub struct Focus {
    pub x: f64,
    pub y: f64,
    pub aperture: f64,
}

/// Bilinear resize of a one-channel map.
pub fn resize(map: &[f32], (w, h): (usize, usize), (nw, nh): (usize, usize)) -> Vec<f32> {
    let mut out = Vec::with_capacity(nw * nh);
    for y in 0..nh {
        let fy = ((y as f32 + 0.5) * h as f32 / nh as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let (y0, ty) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(h - 1);
        for x in 0..nw {
            let fx = ((x as f32 + 0.5) * w as f32 / nw as f32 - 0.5).clamp(0.0, (w - 1) as f32);
            let (x0, tx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(w - 1);
            let top = map[y0 * w + x0] + (map[y0 * w + x1] - map[y0 * w + x0]) * tx;
            let bottom = map[y1 * w + x0] + (map[y1 * w + x1] - map[y1 * w + x0]) * tx;
            out.push(top + (bottom - top) * ty);
        }
    }
    out
}

/// The depth at a tap: the median of a small patch, so a speck doesn't decide.
pub fn depth_at(depth: &[f32], (w, h): (usize, usize), x: f64, y: f64) -> f32 {
    let (cx, cy) = ((x * w as f64) as isize, (y * h as f64) as isize);
    let reach = (w.max(h) as isize / 40).max(1);
    let mut patch = Vec::new();
    for py in (cy - reach).max(0)..=(cy + reach).min(h as isize - 1) {
        for px in (cx - reach).max(0)..=(cx + reach).min(w as isize - 1) {
            patch.push(depth[py as usize * w + px as usize]);
        }
    }
    patch.sort_by(|a, b| a.total_cmp(b));
    patch.get(patch.len() / 2).copied().unwrap_or(0.5)
}

/// Blur `image` by `depth` (0 far, 1 near, the image's size) around the tapped plane.
pub fn blur(image: &ImageBuf, depth: &[f32], focus: Focus) -> ImageBuf {
    let (w, h) = (image.width as usize, image.height as usize);
    let plane = depth_at(depth, (w, h), focus.x, focus.y);
    // The widest blur, in pixels, for something as far from the plane as
    // can be: a wide aperture over a long side of 3% at f/2.8.
    let widest = w.max(h) as f32 * 0.03 * (2.8 / focus.aperture.max(0.7) as f32);
    // Size of each pixel's disc; a dead zone around the plane stays sharp.
    let coc: Vec<f32> = depth.iter()
        .map(|d| {
            let away = ((d - plane).abs() - 0.04).max(0.0) / 0.96;
            (away * widest).min(widest)
        })
        .collect();
    if widest < 0.8 {
        return ImageBuf::from_data(image.width, image.height, image.data.clone());
    }
    let rgb: Vec<f32> = image.data.iter().map(|&v| precision::to_f32(v)).collect();
    // Discs of growing size; each pixel blends the two nearest.
    let levels: Vec<f32> = (0..=8).map(|i| widest * (i as f32 / 8.0).powf(1.6)).collect();
    let blurred: Vec<Vec<f32>> = levels.iter().enumerate()
        .map(|(i, &radius)| if i == 0 { Vec::new() } else { disc(&rgb, &coc, (w, h), radius) })
        .collect();
    let mut out = vec![0.0f32; rgb.len()];
    out.par_chunks_mut(3).enumerate().for_each(|(i, px)| {
        let c = coc[i];
        let at = levels.iter().position(|&r| r >= c).unwrap_or(levels.len() - 1);
        if at == 0 {
            px.copy_from_slice(&rgb[i * 3..i * 3 + 3]);
            return;
        }
        let (lo, hi) = (levels[at - 1], levels[at]);
        let t = ((c - lo) / (hi - lo).max(1e-6)).clamp(0.0, 1.0);
        for ch in 0..3 {
            let a = if at == 1 { rgb[i * 3 + ch] } else { blurred[at - 1][i * 3 + ch] };
            px[ch] = a + (blurred[at][i * 3 + ch] - a) * t;
        }
    });
    ImageBuf::from_data(image.width, image.height, out.into_iter().map(precision::from_f32).collect())
}

/// Every pixel's average over a disc of `radius`, taken at a lower size so it
/// stays quick. Samples that are sharper than half the radius are left out,
/// so a sharp subject doesn't smear into a blurred background; bright samples
/// weigh more, which makes highlights bloom.
fn disc(rgb: &[f32], coc: &[f32], (w, h): (usize, usize), radius: f32) -> Vec<f32> {
    let shrink = (radius / 7.0).max(1.0);
    let (sw, sh) = (((w as f32 / shrink).round() as usize).max(1), ((h as f32 / shrink).round() as usize).max(1));
    let small = |data: &[f32], channels: usize| -> Vec<f32> {
        // Average blocks, so that thin bright points survive the shrinking.
        let mut out = vec![0.0f32; sw * sh * channels];
        let mut count = vec![0.0f32; sw * sh];
        for y in 0..h {
            let sy = (y * sh / h).min(sh - 1);
            for x in 0..w {
                let sx = (x * sw / w).min(sw - 1);
                count[sy * sw + sx] += 1.0;
                for c in 0..channels {
                    out[(sy * sw + sx) * channels + c] += data[(y * w + x) * channels + c];
                }
            }
        }
        for (i, n) in count.iter().enumerate() {
            for c in 0..channels {
                out[i * channels + c] /= n.max(1.0);
            }
        }
        out
    };
    let (colour, sharp) = (small(rgb, 3), small(coc, 1));
    let r = (radius / shrink).max(0.5);
    let reach = r.ceil() as isize;
    let keep = radius * 0.5;
    let blurred: Vec<f32> = (0..sw * sh).into_par_iter().flat_map_iter(|i| {
        let (x, y) = ((i % sw) as isize, (i / sw) as isize);
        let (mut sum, mut total) = ([0.0f32; 3], 0.0f32);
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                if (dx * dx + dy * dy) as f32 > r * r {
                    continue;
                }
                let (nx, ny) = ((x + dx).clamp(0, sw as isize - 1) as usize, (y + dy).clamp(0, sh as isize - 1) as usize);
                let j = ny * sw + nx;
                if sharp[j] < keep && (dx != 0 || dy != 0) {
                    continue;
                }
                let p = &colour[j * 3..j * 3 + 3];
                let light = (0.3 * p[0] + 0.6 * p[1] + 0.1 * p[2]).max(0.0);
                let weight = 1.0 + 6.0 * ((light - 0.6) / 0.4).clamp(0.0, 1.0).powi(2);
                for c in 0..3 {
                    sum[c] += p[c] * weight;
                }
                total += weight;
            }
        }
        let total = total.max(1e-6);
        [sum[0] / total, sum[1] / total, sum[2] / total]
    }).collect();
    // Back to full size, smoothly.
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        let fy = ((y as f32 + 0.5) * sh as f32 / h as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let (y0, ty) = (fy as usize, fy.fract());
        let y1 = (y0 + 1).min(sh - 1);
        for x in 0..w {
            let fx = ((x as f32 + 0.5) * sw as f32 / w as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let (x0, tx) = (fx as usize, fx.fract());
            let x1 = (x0 + 1).min(sw - 1);
            for c in 0..3 {
                let top = blurred[(y0 * sw + x0) * 3 + c] * (1.0 - tx) + blurred[(y0 * sw + x1) * 3 + c] * tx;
                let bottom = blurred[(y1 * sw + x0) * 3 + c] * (1.0 - tx) + blurred[(y1 * sw + x1) * 3 + c] * tx;
                out.push(top * (1.0 - ty) + bottom * ty);
            }
        }
    }
    out
}
