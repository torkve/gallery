//! `gdk_pixbuf_scale_simple (…, GDK_INTERP_BILINEAR)` for 3-channel images: a port of
//! gdk-pixbuf 2.42's generic pixops path (`gdk-pixbuf/pixops/pixops.c`:
//! `_pixops_scale_real`, the two-step `prescale`, `bilinear_magnify_make_weights`,
//! `make_filter_table` + `correct_total`, `pixops_process`, `scale_line_22_33`,
//! `scale_line`, `process_pixel` + `scale_pixel`), integer arithmetic included.
//!
//! Shotwell builds its auto-enhance histogram from such a scaled copy.

use image::RgbImage;

const SUBSAMPLE_BITS: i64 = 4;
const SUBSAMPLE: usize = 1 << SUBSAMPLE_BITS;
const SUBSAMPLE_MASK: i64 = (1 << SUBSAMPLE_BITS) - 1;
const SCALE_SHIFT: i64 = 16;
const MAX_FILTERS: i64 = 1000;

/// One axis of a `PixopsFilter`.
struct FilterDim {
    n: usize,
    offset: f64,
    weights: Vec<f64>,
}

/// `bilinear_magnify_make_weights`.
fn bilinear_magnify_make_weights(scale: f64) -> FilterDim {
    let (n, offset) = if scale > 1.0 {
        (2usize, 0.5 * (1.0 / scale - 1.0))
    } else {
        ((1.0 + 1.0 / scale).ceil() as usize, 0.0)
    };
    let mut weights = Vec::with_capacity(SUBSAMPLE * n);
    for off in 0..SUBSAMPLE {
        let x = off as f64 / SUBSAMPLE as f64;
        if scale > 1.0 {
            for i in 0..n {
                let v = if i == 0 { 1.0 - x } else { x };
                weights.push((v / scale) * scale);
            }
        } else {
            let a = x + 1.0 / scale;
            for i in 0..n {
                let fi = i as f64;
                let min = |p: f64, q: f64| if p < q { p } else { q };
                let w = if fi < x {
                    if fi + 1.0 > x {
                        (min(fi + 1.0, a) - x) * scale
                    } else {
                        0.0
                    }
                } else if a > fi {
                    (min(fi + 1.0, a) - fi) * scale
                } else {
                    0.0
                };
                weights.push(w);
            }
        }
    }
    FilterDim { n, offset, weights }
}

/// `correct_total`.
fn correct_total(weights: &mut [i32], total: i32) {
    let correction = (0.5 + 65536.0f64) as i32 - total;
    if correction == 0 {
        return;
    }
    let mut remaining = correction;
    let mut d = 1;
    let mut c = correction;
    while c != 0 && remaining != 0 {
        let mut i = weights.len() as i64 - 1;
        while i >= 0 && c != 0 && remaining != 0 {
            let w = &mut weights[i as usize];
            if *w + c >= 0 {
                *w += c;
                remaining -= c;
                if (0 < remaining && remaining < c) || (0 > remaining && remaining > c) {
                    c = remaining;
                }
            }
            i -= 1;
        }
        d += 1;
        c = correction / d;
    }
}

/// `make_filter_table` (overall alpha 1).
fn make_filter_table(x: &FilterDim, y: &FilterDim) -> Vec<i32> {
    let (nx, ny) = (x.n, y.n);
    let mut table = vec![0i32; SUBSAMPLE * SUBSAMPLE * nx * ny];
    for i_offset in 0..SUBSAMPLE {
        for j_offset in 0..SUBSAMPLE {
            let base = ((i_offset * SUBSAMPLE) + j_offset) * nx * ny;
            let pixel_weights = &mut table[base..base + nx * ny];
            let mut total = 0i32;
            for i in 0..ny {
                for j in 0..nx {
                    let weight =
                        x.weights[j_offset * nx + j] * y.weights[i_offset * ny + i] * 1.0 * 65536.0
                            + 0.5;
                    total = total.wrapping_add(weight as i32);
                    pixel_weights[nx * i + j] = weight as i32;
                }
            }
            correct_total(pixel_weights, total);
        }
    }
    table
}

/// `need_to_prescale` for BILINEAR.
fn need_to_prescale(scale_x: f64, scale_y: f64) -> bool {
    let n_x = (1.0 / scale_x + 1.0).ceil() as i64;
    let n_y = (1.0 / scale_y + 1.0).ceil() as i64;
    n_x.saturating_mul(n_y) > MAX_FILTERS
}

/// `gdk_pixbuf_scale_simple (src, dest_width, dest_height, GDK_INTERP_BILINEAR)`.
pub(crate) fn scale_simple_bilinear(src: &RgbImage, dest_width: u32, dest_height: u32) -> RgbImage {
    let (sw, sh) = src.dimensions();
    if (dest_width, dest_height) == (sw, sh) || sw == 0 || sh == 0 {
        return src.clone();
    }
    let dw = dest_width.max(1);
    let dh = dest_height.max(1);
    let scale_x = f64::from(dw) / f64::from(sw);
    let scale_y = f64::from(dh) / f64::from(sh);
    let mut dest = RgbImage::new(dw, dh);
    scale_real(&mut dest, src, scale_x, scale_y);
    dest
}

/// `_pixops_scale_real` for render rectangle `(0, 0, dest)`, BILINEAR, 3 channels.
fn scale_real(dest: &mut RgbImage, src: &RgbImage, scale_x: f64, scale_y: f64) {
    if scale_x == 0.0 || scale_y == 0.0 {
        return;
    }
    let mut src_owned: Option<RgbImage> = None;
    let (mut scale_x, mut scale_y) = (scale_x, scale_y);
    if need_to_prescale(scale_x, scale_y) {
        let prescale_x = scale_x.sqrt();
        let prescale_y = scale_y.sqrt();
        // lrint: round half to even.
        let tw = (f64::from(src.width()) * prescale_x).round_ties_even();
        let th = (f64::from(src.height()) * prescale_y).round_ties_even();
        if tw >= 1.0 && th >= 1.0 && tw <= f64::from(u32::MAX) && th <= f64::from(u32::MAX) {
            let mut tmp = RgbImage::new(tw as u32, th as u32);
            scale_real(&mut tmp, src, prescale_x, prescale_y);
            src_owned = Some(tmp);
            scale_x /= prescale_x;
            scale_y /= prescale_y;
        }
    }
    let src = src_owned.as_ref().unwrap_or(src);
    let fx = bilinear_magnify_make_weights(scale_x);
    let fy = bilinear_magnify_make_weights(scale_y);
    process(dest, src, scale_x, scale_y, &fx, &fy);
}

/// `pixops_process` with `scale_line_22_33` / `scale_line` and `process_pixel` +
/// `scale_pixel` (no alpha, no checkerboard).
fn process(
    dest: &mut RgbImage,
    src: &RgbImage,
    scale_x: f64,
    scale_y: f64,
    fx: &FilterDim,
    fy: &FilterDim,
) {
    let x_step = (65536.0 / scale_x) as i64;
    let y_step = (65536.0 / scale_y) as i64;
    if x_step == 0 || y_step == 0 {
        return;
    }
    let weights = make_filter_table(fx, fy);
    let (nx, ny) = (fx.n, fy.n);
    let n_xy = nx * ny;
    let sw = i64::from(src.width());
    let sh = i64::from(src.height());
    let dw = i64::from(dest.width());
    let dh = i64::from(dest.height());
    let src_raw: &[u8] = src.as_raw();
    let src_stride = sw as usize * 3;
    let use_22 = nx == 2 && ny == 2;

    let scaled_x_offset = (fx.offset * 65536.0).floor() as i64;
    let mydiv = |a: i64, b: i64| if a > 0 { a / b } else { (a - b + 1) / b };
    let run_end_x = ((sw - nx as i64 + 1) << SCALE_SHIFT) - scaled_x_offset;
    let run_end_index = mydiv(run_end_x + x_step - 1, x_step).min(dw);

    // render_y0 = 0: y = 0 · y_step + floor (offset · 2^16).
    let mut y = (fy.offset * 65536.0).floor() as i64;
    let dest_stride = dw as usize * 3;
    let dest_raw: &mut [u8] = dest;
    let mut rows: Vec<usize> = vec![0; ny];
    for i in 0..dh {
        let run_weights =
            ((y >> (SCALE_SHIFT - SUBSAMPLE_BITS)) & SUBSAMPLE_MASK) as usize * n_xy * SUBSAMPLE;
        for (y_start, r) in ((y >> SCALE_SHIFT)..).zip(rows.iter_mut()) {
            *r = y_start.clamp(0, sh - 1) as usize * src_stride;
        }
        let out = &mut dest_raw[i as usize * dest_stride..(i as usize + 1) * dest_stride];
        let mut dest_x: i64 = 0;
        let mut x = scaled_x_offset;
        let mut x_start = x >> SCALE_SHIFT;

        let edge = |out: &mut [u8], dest_x: i64, x: i64| {
            let pw = run_weights
                + ((x >> (SCALE_SHIFT - SUBSAMPLE_BITS)) & SUBSAMPLE_MASK) as usize * n_xy;
            let xs = x >> SCALE_SHIFT;
            let (mut r, mut g, mut b) = (0u64, 0u64, 0u64);
            for (ii, &row) in rows.iter().enumerate() {
                for j in 0..nx {
                    let col = (xs + j as i64).clamp(0, sw - 1) as usize;
                    let q = &src_raw[row + col * 3..row + col * 3 + 3];
                    let ta = 0xffu64 * weights[pw + nx * ii + j] as u32 as u64;
                    r += ta * u64::from(q[0]);
                    g += ta * u64::from(q[1]);
                    b += ta * u64::from(q[2]);
                }
            }
            let o = dest_x as usize * 3;
            out[o] = ((r + 0xff_ffff) >> 24) as u8;
            out[o + 1] = ((g + 0xff_ffff) >> 24) as u8;
            out[o + 2] = ((b + 0xff_ffff) >> 24) as u8;
        };

        while x_start < 0 && dest_x < dw {
            edge(out, dest_x, x);
            x += x_step;
            x_start = x >> SCALE_SHIFT;
            dest_x += 1;
        }

        // line_func over [dest_x, run_end_index).
        let mut lx = x;
        while dest_x < run_end_index {
            if lx < 0 || (lx >> SCALE_SHIFT) + nx as i64 > sw {
                // Never reached for the sizes pixops computes run_end_index for.
                edge(out, dest_x, lx);
                lx += x_step;
                dest_x += 1;
                continue;
            }
            let xs = (lx >> SCALE_SHIFT) as usize;
            let pw = run_weights
                + ((lx >> (SCALE_SHIFT - SUBSAMPLE_BITS)) & SUBSAMPLE_MASK) as usize * n_xy;
            let o = dest_x as usize * 3;
            if use_22 {
                let q0 = &src_raw[rows[0] + xs * 3..rows[0] + xs * 3 + 6];
                let q1 = &src_raw[rows[1] + xs * 3..rows[1] + xs * 3 + 6];
                let w = &weights[pw..pw + 4];
                let (w1, w2, w3, w4) = (w[0] as u32, w[1] as u32, w[2] as u32, w[3] as u32);
                for c in 0..3 {
                    let v = w1
                        .wrapping_mul(u32::from(q0[c]))
                        .wrapping_add(w2.wrapping_mul(u32::from(q0[3 + c])))
                        .wrapping_add(w3.wrapping_mul(u32::from(q1[c])))
                        .wrapping_add(w4.wrapping_mul(u32::from(q1[3 + c])));
                    out[o + c] = (v.wrapping_add(0x8000) >> 16) as u8;
                }
            } else {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for (ii, &row) in rows.iter().enumerate() {
                    for j in 0..nx {
                        let q = &src_raw[row + (xs + j) * 3..row + (xs + j) * 3 + 3];
                        let ta = weights[pw + nx * ii + j] as u32;
                        r = r.wrapping_add(ta.wrapping_mul(u32::from(q[0])));
                        g = g.wrapping_add(ta.wrapping_mul(u32::from(q[1])));
                        b = b.wrapping_add(ta.wrapping_mul(u32::from(q[2])));
                    }
                }
                out[o] = (r.wrapping_add(0xffff) >> 16) as u8;
                out[o + 1] = (g.wrapping_add(0xffff) >> 16) as u8;
                out[o + 2] = (b.wrapping_add(0xffff) >> 16) as u8;
            }
            lx += x_step;
            dest_x += 1;
        }

        let mut x = dest_x * x_step + scaled_x_offset;
        while dest_x < dw {
            edge(out, dest_x, x);
            x += x_step;
            dest_x += 1;
        }
        y += y_step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg_image(w: u32, h: u32, seed: u32) -> RgbImage {
        let mut s = seed;
        let data = (0..w * h * 3)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 24) as u8
            })
            .collect();
        RgbImage::from_raw(w, h, data).unwrap()
    }

    fn fnv1a(b: &[u8]) -> u64 {
        b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &x| {
            (h ^ u64::from(x)).wrapping_mul(0x0100_0000_01b3)
        })
    }

    /// Goldens from the system gdk-pixbuf 2.42.8 (`Pixbuf.scale_simple (…, BILINEAR)`
    /// through PyGObject) on LCG images; FNV-1a of the RGB bytes. Covers enlarging,
    /// one-step reduction, the two-step prescaler and the 2×2 line function. The same
    /// harness compared 150 random cases (1…2400 px) bit for bit.
    #[test]
    fn matches_gdk_pixbuf_goldens() {
        let cases: &[(u32, u32, u32, u32, u32, u64)] = &[
            (40, 30, 360, 270, 21, 0xb4729eb82824ce22),
            (500, 333, 360, 240, 22, 0xa0c5c1d55c30e2fe),
            (2000, 40, 25, 1, 23, 0x9b885ed94f214a79),
            (7, 5, 3, 2, 24, 0x5c2d1f7dbc2e3323),
            (333, 500, 240, 360, 25, 0xe90eacbe8b765509),
        ];
        for &(w, h, dw, dh, seed, hash) in cases {
            let out = scale_simple_bilinear(&lcg_image(w, h, seed), dw, dh);
            assert_eq!(out.dimensions(), (dw, dh));
            assert_eq!(fnv1a(out.as_raw()), hash, "{w}x{h} -> {dw}x{dh}");
        }
        let out = scale_simple_bilinear(&lcg_image(7, 5, 24), 3, 2);
        assert_eq!(
            out.as_raw().as_slice(),
            [
                91, 136, 142, 136, 154, 139, 96, 167, 126, 81, 112, 122, 134, 94, 155, 112, 128,
                119
            ]
        );
    }

    #[test]
    fn same_size_is_a_copy_and_tiny_targets_work() {
        let img = lcg_image(9, 4, 1);
        assert_eq!(scale_simple_bilinear(&img, 9, 4), img);
        assert_eq!(scale_simple_bilinear(&img, 1, 1).dimensions(), (1, 1));
        assert_eq!(scale_simple_bilinear(&img, 0, 0).dimensions(), (1, 1));
    }
}
