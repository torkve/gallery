//! Straighten: Shotwell 0.30.14's `rotate_arb` (`src/util/image.vala`), including the
//! exact arithmetic of the libraries it draws with on its reference platform (cairo
//! 1.16.0, pixman 0.40.0).
//!
//! Shotwell does not crop here: it rotates the whole image about its centre onto a
//! black canvas the size of the rotated bounding box (`round(w·cos|θ| + h·sin|θ|)` ×
//! `round(h·cos|θ| + w·sin|θ|)`), and the crop that follows is expressed on that
//! canvas. The drawing is
//!
//! ```text
//! translate(W/2, H/2); rotate(θ); translate(-w/2, -h/2)   // integer halves
//! set_source_pixbuf(src, 0, 0); filter BEST; paint (OVER onto opaque black)
//! ```
//!
//! which cairo turns into a pixman composite with a 16.16 fixed-point inverse transform
//! (`_cairo_matrix_to_pixman_matrix_offset`, including its offset split and the
//! correction that pins the centre of the composite extents) and a separable
//! Catmull–Rom convolution filter (`create_separable_convolution`: 4 taps and 256
//! phases at unit scale, weights normalised in 16.16). pixman samples it with
//! `bits_image_fetch_separable_convolution_affine` (`REPEAT_NONE`: outside pixels are
//! transparent black), and OVER onto black leaves exactly the filtered colour. All of
//! that is reproduced here in the same order of operations, so the output is
//! bit-identical to what Shotwell draws (checked against the system cairo in the
//! tests).
//!
//! Only a window of the canvas needs to be produced (the crop that follows): every
//! output pixel depends on its canvas coordinates alone.

use image::RgbImage;

/// `cairo_matrix_t` (`x' = xx·x + xy·y + x0`, `y' = yx·x + yy·y + y0`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct Matrix {
    xx: f64,
    yx: f64,
    xy: f64,
    yy: f64,
    x0: f64,
    y0: f64,
}

impl Matrix {
    /// `cairo_matrix_init (xx, yx, xy, yy, x0, y0)`.
    const fn new(xx: f64, yx: f64, xy: f64, yy: f64, x0: f64, y0: f64) -> Self {
        Self {
            xx,
            yx,
            xy,
            yy,
            x0,
            y0,
        }
    }

    const IDENTITY: Self = Self::new(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);

    /// `cairo_matrix_init_translate`.
    fn translate(tx: f64, ty: f64) -> Self {
        Self::new(1.0, 0.0, 0.0, 1.0, tx, ty)
    }

    /// `cairo_matrix_init_rotate`.
    fn rotate(radians: f64) -> Self {
        let s = radians.sin();
        let c = radians.cos();
        Self::new(c, s, -s, c, 0.0, 0.0)
    }

    /// `cairo_matrix_multiply (&r, a, b)`: `a` then `b`.
    fn multiply(a: &Self, b: &Self) -> Self {
        Self {
            xx: a.xx * b.xx + a.yx * b.xy,
            yx: a.xx * b.yx + a.yx * b.yy,
            xy: a.xy * b.xx + a.yy * b.xy,
            yy: a.xy * b.yx + a.yy * b.yy,
            x0: a.x0 * b.xx + a.y0 * b.xy + b.x0,
            y0: a.x0 * b.yx + a.y0 * b.yy + b.y0,
        }
    }

    /// `cairo_matrix_translate (m, tx, ty)`: translation first, then `m`.
    fn pre_translate(&mut self, tx: f64, ty: f64) {
        *self = Self::multiply(&Self::translate(tx, ty), self);
    }

    /// `cairo_matrix_transform_distance`.
    fn transform_distance(&self, dx: f64, dy: f64) -> (f64, f64) {
        (self.xx * dx + self.xy * dy, self.yx * dx + self.yy * dy)
    }

    /// `cairo_matrix_transform_point`.
    fn transform_point(&self, x: f64, y: f64) -> (f64, f64) {
        let (nx, ny) = self.transform_distance(x, y);
        (nx + self.x0, ny + self.y0)
    }

    /// `_cairo_matrix_compute_determinant`.
    fn determinant(&self) -> f64 {
        self.xx * self.yy - self.yx * self.xy
    }

    /// `cairo_matrix_invert`; `None` for a singular or non-finite matrix.
    fn invert(&self) -> Option<Self> {
        let mut m = *self;
        if m.xy == 0.0 && m.yx == 0.0 {
            m.x0 = -m.x0;
            m.y0 = -m.y0;
            if m.xx != 1.0 {
                if m.xx == 0.0 {
                    return None;
                }
                m.xx = 1.0 / m.xx;
                m.x0 *= m.xx;
            }
            if m.yy != 1.0 {
                if m.yy == 0.0 {
                    return None;
                }
                m.yy = 1.0 / m.yy;
                m.y0 *= m.yy;
            }
            return Some(m);
        }
        let det = m.determinant();
        if !det.is_finite() || det == 0.0 {
            return None;
        }
        // _cairo_matrix_compute_adjoint
        let (a, b, c, d, tx, ty) = (m.xx, m.yx, m.xy, m.yy, m.x0, m.y0);
        m = Self::new(d, -b, -c, a, c * ty - d * tx, b * tx - a * ty);
        // _cairo_matrix_scalar_multiply (m, 1 / det)
        let s = 1.0 / det;
        m.xx *= s;
        m.yx *= s;
        m.xy *= s;
        m.yy *= s;
        m.x0 *= s;
        m.y0 *= s;
        Some(m)
    }

    /// `_cairo_matrix_has_unity_scale`.
    fn has_unity_scale(&self) -> bool {
        // SCALING_EPSILON = _cairo_fixed_to_double (1) with 24.8 fixed point.
        const EPS: f64 = 1.0 / 256.0;
        let det = self.determinant();
        if (det * det - 1.0).abs() < EPS {
            if self.xy.abs() < EPS && self.yx.abs() < EPS {
                return true;
            }
            if self.xx.abs() < EPS && self.yy.abs() < EPS {
                return true;
            }
        }
        false
    }

    /// `_cairo_matrix_transform_bounding_box` (without `is_tight`).
    fn transform_bounding_box(&self, x1: f64, y1: f64, x2: f64, y2: f64) -> [f64; 4] {
        if self.xy == 0.0 && self.yx == 0.0 {
            let (mut x1, mut y1, mut x2, mut y2) = (x1, y1, x2, y2);
            if self.xx != 1.0 {
                let (a, b) = (x1 * self.xx, x2 * self.xx);
                (x1, x2) = if a < b { (a, b) } else { (b, a) };
            }
            if self.x0 != 0.0 {
                x1 += self.x0;
                x2 += self.x0;
            }
            if self.yy != 1.0 {
                let (a, b) = (y1 * self.yy, y2 * self.yy);
                (y1, y2) = if a < b { (a, b) } else { (b, a) };
            }
            if self.y0 != 0.0 {
                y1 += self.y0;
                y2 += self.y0;
            }
            return [x1, y1, x2, y2];
        }
        let quad = [
            self.transform_point(x1, y1),
            self.transform_point(x2, y1),
            self.transform_point(x1, y2),
            self.transform_point(x2, y2),
        ];
        let (mut min_x, mut min_y) = quad[0];
        let (mut max_x, mut max_y) = quad[0];
        for &(qx, qy) in &quad[1..] {
            if qx < min_x {
                min_x = qx;
            }
            if qx > max_x {
                max_x = qx;
            }
            if qy < min_y {
                min_y = qy;
            }
            if qy > max_y {
                max_y = qy;
            }
        }
        [min_x, min_y, max_x, max_y]
    }
}

/// `_cairo_fixed_16_16_from_double`: round-half-even through the magic-number trick,
/// keeping the low 32 bits.
fn fixed_16_16_from_double(d: f64) -> i32 {
    const MAGIC: f64 = 103_079_215_104.0;
    ((d + MAGIC).to_bits() as u32) as i32
}

/// `pixman_fixed_to_double`.
fn fixed_to_double(f: i64) -> f64 {
    f as f64 / 65536.0
}

/// `pixman_double_to_fixed`: truncation toward zero.
fn double_to_fixed(d: f64) -> i32 {
    (d * 65536.0) as i32
}

/// `_cairo_lround` (`floor (r + .5)`).
fn lround(r: f64) -> i64 {
    (r + 0.5).floor() as i64
}

/// `pixman_transform_point_31_16_3d` on a `pixman_vector_t`; `None` when the result
/// does not fit 16.16 (`pixman_transform_point_3d` returning FALSE).
fn transform_point_3d(t: &[[i64; 3]; 3], v: [i64; 3]) -> Option<[i64; 3]> {
    let mut out = [0i64; 3];
    for (i, o) in out.iter_mut().enumerate() {
        let mut hi = 0i64;
        let mut lo = 0i64;
        for (j, &vj) in v.iter().enumerate() {
            hi = hi.wrapping_add(t[i][j].wrapping_mul(vj >> 16));
            lo = lo.wrapping_add(t[i][j].wrapping_mul(vj & 0xFFFF));
        }
        *o = hi.wrapping_add((lo.wrapping_add(0x8000)) >> 16);
    }
    out.iter().all(|&x| i64::from(x as i32) == x).then_some(out)
}

/// `_cairo_matrix_to_pixman_matrix` (with the correction that keeps cairo and pixman
/// in agreement at `(xc, yc)`); `None` for `CAIRO_STATUS_INVALID_MATRIX`.
fn to_pixman_matrix(m: &Matrix, xc: f64, yc: f64) -> Option<[[i64; 3]; 3]> {
    let mut t = [
        [
            i64::from(fixed_16_16_from_double(m.xx)),
            i64::from(fixed_16_16_from_double(m.xy)),
            i64::from(fixed_16_16_from_double(m.x0)),
        ],
        [
            i64::from(fixed_16_16_from_double(m.yx)),
            i64::from(fixed_16_16_from_double(m.yy)),
            i64::from(fixed_16_16_from_double(m.y0)),
        ],
        [0, 0, 1 << 16],
    ];
    if m.has_unity_scale() {
        return Some(t);
    }
    // PIXMAN_MAX_INT = (pixman_fixed_1 >> 1) - pixman_fixed_e
    const PIXMAN_MAX_INT: f64 = 32767.0;
    if [m.xx, m.xy, m.x0, m.yx, m.yy, m.y0]
        .iter()
        .any(|v| v.abs() > PIXMAN_MAX_INT)
    {
        return None;
    }
    let Some(inv) = m.invert() else {
        return Some(t);
    };
    for _ in 0..5 {
        let v = [
            i64::from(fixed_16_16_from_double(xc)),
            i64::from(fixed_16_16_from_double(yc)),
            1 << 16,
        ];
        let Some(v) = transform_point_3d(&t, v) else {
            return Some(t);
        };
        let (x, y) = inv.transform_point(fixed_to_double(v[0]), fixed_to_double(v[1]));
        let (x, y) = m.transform_distance(x - xc, y - yc);
        let dx = i64::from(fixed_16_16_from_double(x));
        let dy = i64::from(fixed_16_16_from_double(y));
        t[0][2] = i64::from((t[0][2] - dx) as i32);
        t[1][2] = i64::from((t[1][2] - dy) as i32);
        if dx == 0 && dy == 0 {
            break;
        }
    }
    Some(t)
}

/// `_cairo_matrix_to_pixman_matrix_offset` for a matrix that is not a translation:
/// the pixman transform plus the integer source offset of the composite.
fn to_pixman_matrix_offset(matrix: &Matrix, xc: f64, yc: f64) -> Option<([[i64; 3]; 3], i64, i64)> {
    let mut m = *matrix;
    m.pre_translate(0.0, 0.0);
    let (mut x_offset, mut y_offset) = (0i64, 0i64);
    if m.x0 != 0.0 || m.y0 != 0.0 {
        let mut tx = m.x0;
        let mut ty = m.y0;
        let mut norm = tx.abs().max(ty.abs());
        for i in [-1.0f64, 1.0] {
            for j in [-1.0f64, 1.0] {
                let den = (m.xx + i) * (m.yy + j) - m.xy * m.yx;
                if den.abs() < f64::EPSILON {
                    continue;
                }
                let mut x = m.y0 * m.xy - m.x0 * (m.yy + j);
                let mut y = m.x0 * m.yx - m.y0 * (m.xx + i);
                let den = 1.0 / den;
                x *= den;
                y *= den;
                // C MAX (fabs (x), fabs (y)).
                let new_norm = if x.abs() > y.abs() { x.abs() } else { y.abs() };
                if norm > new_norm {
                    norm = new_norm;
                    tx = x;
                    ty = y;
                }
            }
        }
        let tx = tx.floor();
        let ty = ty.floor();
        if !(tx.abs() < 1e15 && ty.abs() < 1e15) {
            return None;
        }
        x_offset = -tx as i64;
        y_offset = -ty as i64;
        m.pre_translate(tx, ty);
    }
    let t = to_pixman_matrix(&m, xc, yc)?;
    Some((t, x_offset, y_offset))
}

/// `general_cubic (x, r, B = 0, C = 0.5)` — Catmull–Rom (`cubic_kernel`).
fn cubic_kernel(x: f64, r: f64) -> f64 {
    general_cubic(x, r, 0.0, 0.5)
}

fn general_cubic(x: f64, r: f64, b: f64, c: f64) -> f64 {
    if r < 1.0 {
        return general_cubic(x * 2.0 - 0.5, r * 2.0, b, c)
            + general_cubic(x * 2.0 + 0.5, r * 2.0, b, c);
    }
    let ax = (x / r).abs();
    if ax < 1.0 {
        (((12.0 - 9.0 * b - 6.0 * c) * ax + (-18.0 + 12.0 * b + 6.0 * c)) * ax * ax
            + (6.0 - 2.0 * b))
            / 6.0
    } else if ax < 2.0 {
        ((((-b - 6.0 * c) * ax + (6.0 * b + 30.0 * c)) * ax + (-12.0 * b - 48.0 * c)) * ax
            + (8.0 * b + 24.0 * c))
            / 6.0
    } else {
        0.0
    }
}

/// One axis of `create_separable_convolution`: taps per output pixel, phase bits and
/// the 16.16 weights (`get_filter`), phase-major.
#[derive(Debug, Clone, PartialEq)]
struct AxisFilter {
    width: i64,
    phase_bits: u32,
    weights: Vec<i64>,
}

impl AxisFilter {
    /// Catmull–Rom at scale `r` (`cubic_width`, the subsample loop, `get_filter`).
    fn catmull_rom(r: f64) -> Self {
        // cubic_width: MAX (2, ceil (r * 4)).
        let width = (r * 4.0).ceil().max(2.0) as i64;
        let mut phase_bits = 0u32;
        if width > 1 {
            while phase_bits < 16 && r * f64::from(1u32 << phase_bits) <= 128.0 {
                phase_bits += 1;
            }
        }
        let n_phases = 1usize << phase_bits;
        let step = 1.0 / n_phases as f64;
        let w = width as usize;
        let mut weights = vec![0i64; n_phases * w];
        for (i, p) in weights.chunks_exact_mut(w).enumerate() {
            let frac = (i as f64 + 0.5) * step;
            let x1 = (frac - width as f64 / 2.0 - 0.5).ceil() - frac + 0.5;
            let mut total = 0.0f64;
            let mut fixed = vec![0i32; w];
            for (j, f) in fixed.iter_mut().enumerate() {
                let v = cubic_kernel(x1 + j as f64, r);
                total += v;
                *f = double_to_fixed(v);
            }
            let total = 1.0 / total;
            let mut new_total = 0i32;
            for f in fixed.iter_mut() {
                // `p[j] *= total`: pixman_fixed_t × double, truncated back.
                *f = (f64::from(*f) * total) as i32;
                new_total = new_total.wrapping_add(*f);
            }
            fixed[w / 2] = fixed[w / 2].wrapping_add(65536i32.wrapping_sub(new_total));
            for (dst, src) in p.iter_mut().zip(&fixed) {
                *dst = i64::from(*src);
            }
        }
        Self {
            width,
            phase_bits,
            weights,
        }
    }

    /// `_pixman_image_set_properties`, `CAIRO_FILTER_BEST`: the scale clamp (scales
    /// above 16 would switch to a box filter, unreachable for a rotation).
    fn for_scale(d: f64) -> Self {
        let d = if d.is_nan() || d >= 32767.0 {
            32767.0
        } else {
            d
        };
        let d = if d > 16.0 {
            16.0
        } else if d < 1.0 {
            if d < 1.0 / 128.0 {
                1.0 / 127.0
            } else if d < 0.5 {
                1.0 / (1.0 / d - 1.0)
            } else {
                1.0
            }
        } else {
            d
        };
        Self::catmull_rom(d)
    }
}

/// A rectangle of canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    /// Left column.
    pub x: u32,
    /// Top row.
    pub y: u32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

/// Largest source side cairo can draw (`MAX_IMAGE_SIZE`).
pub(crate) const MAX_SIDE: u32 = 32767;

/// A prepared straighten of a `src_w × src_h` image.
#[derive(Debug, Clone)]
pub(crate) struct Straighten {
    canvas_w: u32,
    canvas_h: u32,
    /// pixman 16.16 transform, canvas → source.
    t: [[i64; 3]; 3],
    /// Composite source offset added to canvas coordinates before transforming.
    ix: i64,
    iy: i64,
    /// Canvas region cairo composites (the rest stays black).
    bounded: (i64, i64, i64, i64),
    fx: AxisFilter,
    fy: AxisFilter,
}

impl Straighten {
    /// Prepares the rotation of a `src_w × src_h` image by `angle_deg` (positive =
    /// clockwise). `None` for a zero, non-finite or beyond-±90° angle, an empty source
    /// or a source larger than cairo can draw (32767 pixels per side).
    pub(crate) fn new(src_w: u32, src_h: u32, angle_deg: f64) -> Option<Self> {
        if angle_deg == 0.0
            || !angle_deg.is_finite()
            || angle_deg.abs() > 90.0
            || src_w == 0
            || src_h == 0
            || src_w > MAX_SIDE
            || src_h > MAX_SIDE
        {
            return None;
        }
        let canvas = gallery_types::edits::Dimensions {
            width: src_w,
            height: src_h,
        }
        .straightened(angle_deg);
        let (cw, ch) = (canvas.width.max(1), canvas.height.max(1));

        // ctm_inverse, built the way cairo_translate / cairo_rotate update it.
        let rad = angle_deg * (std::f64::consts::PI / 180.0);
        let tx1 = f64::from((cw / 2) as i32);
        let ty1 = f64::from((ch / 2) as i32);
        let tx2 = f64::from(-(src_w as i32) / 2);
        let ty2 = f64::from(-(src_h as i32) / 2);
        let mut inv = Matrix::IDENTITY;
        inv = Matrix::multiply(&inv, &Matrix::translate(-tx1, -ty1));
        inv = Matrix::multiply(&inv, &Matrix::rotate(-rad));
        inv = Matrix::multiply(&inv, &Matrix::translate(-tx2, -ty2));
        // cairo_set_source_surface (…, 0, 0) then _cairo_pattern_transform.
        let pattern = Matrix::multiply(&inv, &Matrix::translate(-0.0, -0.0));

        // _cairo_pattern_get_extents (BEST: ±0.5, _cairo_lround), ∩ the canvas.
        let imatrix = pattern.invert()?;
        let [x1, y1, x2, y2] =
            imatrix.transform_bounding_box(0.0, 0.0, f64::from(src_w), f64::from(src_h));
        const RECT_INT_MIN: f64 = -8_388_608.0;
        const RECT_INT_MAX: f64 = 8_388_607.0;
        let round_lo = |v: f64| {
            if v < RECT_INT_MIN {
                RECT_INT_MIN as i64
            } else {
                lround(v)
            }
        };
        let round_hi = |v: f64| {
            if v > RECT_INT_MAX {
                RECT_INT_MAX as i64
            } else {
                lround(v)
            }
        };
        let (ex1, ex2) = (round_lo(x1 - 0.5), round_hi(x2 + 0.5));
        let (ey1, ey2) = (round_lo(y1 - 0.5), round_hi(y2 + 0.5));
        let bx1 = ex1.max(0);
        let by1 = ey1.max(0);
        let bx2 = ex2.min(i64::from(cw));
        let by2 = ey2.min(i64::from(ch));
        let bounded = (bx1, by1, (bx2 - bx1).max(0), (by2 - by1).max(0));

        let xc = bounded.0 as f64 + bounded.2 as f64 / 2.0;
        let yc = bounded.1 as f64 + bounded.3 as f64 / 2.0;
        let (t, ix, iy) = to_pixman_matrix_offset(&pattern, xc, yc)?;

        let dx = pattern.xx.hypot(pattern.xy);
        let dy = pattern.yx.hypot(pattern.yy);
        Some(Self {
            canvas_w: cw,
            canvas_h: ch,
            t,
            ix,
            iy,
            bounded,
            fx: AxisFilter::for_scale(dx),
            fy: AxisFilter::for_scale(dy),
        })
    }

    /// Canvas size.
    #[cfg(test)]
    pub(crate) fn canvas(&self) -> (u32, u32) {
        (self.canvas_w, self.canvas_h)
    }

    /// Renders `win` (clipped to the canvas) of the straightened `src`.
    pub(crate) fn render(&self, src: &RgbImage, win: Window) -> RgbImage {
        let x = win.x.min(self.canvas_w);
        let y = win.y.min(self.canvas_h);
        let win = Window {
            x,
            y,
            w: win.w.min(self.canvas_w - x),
            h: win.h.min(self.canvas_h - y),
        };
        let mut out = RgbImage::new(win.w, win.h);
        if win.w == 0 || win.h == 0 {
            return out;
        }
        let row_bytes = win.w as usize * 3;
        super::par_rows_indexed(&mut out, row_bytes, |y, row| {
            self.render_row(src, win.x, win.y + y as u32, row);
        });
        out
    }

    fn render_row(&self, src: &RgbImage, x0: u32, y: u32, row: &mut [u8]) {
        let (bx, by, bw, bh) = self.bounded;
        let yy = i64::from(y);
        if yy < by || yy >= by + bh {
            return; // stays black
        }
        // Source position of the first pixel's centre (pixman: offset + ½, line + ½).
        let line = yy + self.iy;
        let first = i64::from(x0) + self.ix;
        let Some(v) = transform_point_3d(
            &self.t,
            [(first << 16) + 0x8000, (line << 16) + 0x8000, 1 << 16],
        ) else {
            return;
        };
        let (ux, uy) = (self.t[0][0], self.t[1][0]);
        let (sw, sh) = (i64::from(src.width()), i64::from(src.height()));
        let raw: &[u8] = src.as_raw();
        let stride = sw as usize * 3;
        let fx = &self.fx;
        let fy = &self.fy;
        let x_shift = 16 - fx.phase_bits;
        let y_shift = 16 - fy.phase_bits;
        let x_off = ((fx.width << 16) - 65536) >> 1;
        let y_off = ((fy.width << 16) - 65536) >> 1;
        let (cw, chh) = (fx.width as usize, fy.width as usize);
        for (k, px_out) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            let xx = i64::from(x0) + k as i64;
            if xx < bx || xx >= bx + bw {
                continue;
            }
            let vx = v[0] + k as i64 * ux;
            let vy = v[1] + k as i64 * uy;
            let x = ((vx >> x_shift) << x_shift) + ((1i64 << x_shift) >> 1);
            let y = ((vy >> y_shift) << y_shift) + ((1i64 << y_shift) >> 1);
            let px = ((x & 0xffff) >> x_shift) as usize;
            let py = ((y & 0xffff) >> y_shift) as usize;
            let x1 = (x - 1 - x_off) >> 16;
            let y1 = (y - 1 - y_off) >> 16;
            let xw = &fx.weights[px * cw..(px + 1) * cw];
            let yw = &fy.weights[py * chh..(py + 1) * chh];
            let (mut sr, mut sg, mut sb) = (0i64, 0i64, 0i64);
            let inside = x1 >= 0 && y1 >= 0 && x1 + fx.width <= sw && y1 + fy.width <= sh;
            for (i, &wy) in yw.iter().enumerate() {
                if wy == 0 {
                    continue;
                }
                let ry = y1 + i as i64;
                if !inside && (ry < 0 || ry >= sh) {
                    continue;
                }
                let row_base = ry as usize * stride;
                for (j, &wx) in xw.iter().enumerate() {
                    if wx == 0 {
                        continue;
                    }
                    let rx = x1 + j as i64;
                    if !inside && (rx < 0 || rx >= sw) {
                        continue;
                    }
                    let f = (wx * wy + 0x8000) >> 16;
                    let o = row_base + rx as usize * 3;
                    sr += i64::from(raw[o]) * f;
                    sg += i64::from(raw[o + 1]) * f;
                    sb += i64::from(raw[o + 2]) * f;
                }
            }
            let clip = |t: i64| ((t + 0x8000) >> 16).clamp(0, 255) as u8;
            px_out[0] = clip(sr);
            px_out[1] = clip(sg);
            px_out[2] = clip(sb);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The test images: bytes of an LCG (`s = s·1664525 + 1013904223`, byte = `s >> 24`).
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

    fn full(st: &Straighten, src: &RgbImage) -> RgbImage {
        let (w, h) = st.canvas();
        st.render(src, Window { x: 0, y: 0, w, h })
    }

    /// Goldens produced by the system cairo 1.16.0 / pixman 0.40.0 (Ubuntu 22.04, the
    /// libraries Shotwell 0.30.14 runs on there) executing `rotate_arb` step by step
    /// through pycairo: `translate (W/2, H/2)`, `rotate`, `translate (-w/2, -h/2)`,
    /// `set_source_surface` of an RGB24 copy, `FILTER_BEST`, `paint` over black. The
    /// FNV-1a hash covers the RGB bytes of the whole canvas. The same harness compared
    /// 1600 random cases (1…260 px, ±90°, angles down to 1e-9°) bit for bit.
    #[test]
    fn matches_cairo_goldens() {
        // (width, height, angle, LCG seed, canvas, FNV-1a of the canvas)
        type Case = (u32, u32, f64, u32, (u32, u32), u64);
        let cases: &[Case] = &[
            (64, 48, 2.5, 1, (66, 51), 0xfd32e1c368aa0669),
            (48, 64, -7.3, 2, (56, 70), 0x4202aa6083d22da9),
            (33, 17, 45.0, 3, (35, 35), 0x291b27d3f916d3e1),
            (17, 33, -0.05, 4, (17, 33), 0xab5e66143478ff55),
            (40, 40, 15.0, 5, (49, 49), 0x97147889767e14e1),
            (5, 3, -30.0, 6, (6, 5), 0x93848cf4826ae442),
            (1, 1, 10.0, 7, (1, 1), 0x99b1ff1847315fa8),
            (2, 9, 89.0, 8, (9, 2), 0x12ffeb3c1b3b92d0),
            (101, 67, 0.1, 9, (101, 67), 0x8ea57e2794792a4b),
            (120, 80, -15.0, 10, (137, 108), 0x6266dc6520557108),
            (31, 32, 1e-06, 11, (31, 32), 0x133b8695a612a1b5),
            (64, 48, -44.9, 12, (79, 79), 0x3728a25aa8b830bb),
        ];
        for &(w, h, angle, seed, canvas, hash) in cases {
            let st = Straighten::new(w, h, angle).unwrap();
            assert_eq!(st.canvas(), canvas, "{w}x{h} {angle}");
            let out = full(&st, &lcg_image(w, h, seed));
            assert_eq!(fnv1a(out.as_raw()), hash, "{w}x{h} {angle}");
        }
    }

    #[test]
    fn small_case_pixel_values() {
        let src = RgbImage::from_raw(
            3,
            2,
            vec![
                255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 128, 64, 32,
            ],
        )
        .unwrap();
        let st = Straighten::new(3, 2, 30.0).unwrap();
        assert_eq!(st.canvas(), (4, 3));
        let expected: [u8; 36] = [
            0, 0, 0, 255, 62, 74, 70, 183, 0, 0, 39, 50, //
            35, 40, 40, 171, 181, 187, 0, 69, 3, 19, 4, 240, //
            0, 0, 0, 0, 0, 0, 46, 16, 0, 63, 32, 13,
        ];
        assert_eq!(full(&st, &src).as_raw().as_slice(), expected);
    }

    #[test]
    fn filter_at_unit_scale_is_four_taps_256_phases_summing_to_one() {
        let f = AxisFilter::for_scale(1.0);
        assert_eq!((f.width, f.phase_bits), (4, 8));
        for p in f.weights.as_chunks::<4>().0 {
            assert_eq!(p.iter().sum::<i64>(), 65536);
        }
        // Catmull-Rom interpolates: at a whole-pixel offset only the centre tap is
        // non-zero (phase 128 is offset ½, phases 0 and 255 are closest to 0 and 1).
        assert_eq!(cubic_kernel(0.0, 1.0), 1.0);
        assert_eq!(cubic_kernel(1.0, 1.0), 0.0);
        assert_eq!(cubic_kernel(2.0, 1.0), 0.0);
    }

    #[test]
    fn windows_are_cut_from_the_same_canvas() {
        let src = lcg_image(50, 30, 99);
        let st = Straighten::new(50, 30, -3.7).unwrap();
        let whole = full(&st, &src);
        let win = Window {
            x: 7,
            y: 4,
            w: 20,
            h: 11,
        };
        let part = st.render(&src, win);
        let cut = image::imageops::crop_imm(&whole, win.x, win.y, win.w, win.h).to_image();
        assert_eq!(part, cut);
        // A window reaching past the canvas is clipped to it.
        let (cw, ch) = st.canvas();
        let past = st.render(
            &src,
            Window {
                x: cw - 3,
                y: ch - 2,
                w: 10,
                h: 10,
            },
        );
        assert_eq!(past.dimensions(), (3, 2));
    }

    #[test]
    fn rejects_what_cairo_cannot_draw() {
        assert!(Straighten::new(10, 10, 0.0).is_none());
        assert!(Straighten::new(10, 10, f64::NAN).is_none());
        assert!(Straighten::new(10, 10, f64::INFINITY).is_none());
        assert!(Straighten::new(10, 10, 90.5).is_none());
        assert!(Straighten::new(0, 10, 1.0).is_none());
        assert!(Straighten::new(MAX_SIDE + 1, 10, 1.0).is_none());
        assert!(Straighten::new(MAX_SIDE, 2, 45.0).is_some());
    }
}
