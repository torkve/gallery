//! Five-point face alignment: a least-squares similarity transform (rotation, uniform
//! scale, translation; no reflection) from the detected landmarks onto the
//! recogniser's canonical template, then a bilinear warp into the canonical crop.
//!
//! The estimate is Umeyama's closed form for 2-D point sets ("Least-squares estimation
//! of transformation parameters between two point patterns", 1991), which for the
//! similarity case reduces to a 2 × 2 problem; OpenCV's `FaceRecognizerSF::alignCrop`
//! solves the same problem.

use image::{Rgb, RgbImage};

use crate::geometry::PixelRect;

/// The ArcFace / SFace reference landmarks for a 112 × 112 crop (left eye, right eye,
/// nose tip, left and right mouth corner, image-left first).
pub const ARCFACE_112: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

/// A 2-D similarity transform `p' = s·R·p + t`, stored as the 2 × 3 matrix
/// `[[a, -b, tx], [b, a, ty]]` with `a = s·cos θ`, `b = s·sin θ`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Similarity {
    /// `s·cos θ`.
    pub a: f64,
    /// `s·sin θ`.
    pub b: f64,
    /// Translation x.
    pub tx: f64,
    /// Translation y.
    pub ty: f64,
}

impl Similarity {
    /// Applies the transform.
    pub fn apply(&self, p: [f64; 2]) -> [f64; 2] {
        [
            self.a * p[0] - self.b * p[1] + self.tx,
            self.b * p[0] + self.a * p[1] + self.ty,
        ]
    }

    /// Uniform scale factor.
    pub fn scale(&self) -> f64 {
        self.a.hypot(self.b)
    }

    /// Rotation angle in radians.
    pub fn angle(&self) -> f64 {
        self.b.atan2(self.a)
    }

    /// The inverse transform; `None` for a degenerate (zero-scale) transform.
    pub fn inverse(&self) -> Option<Similarity> {
        let d = self.a * self.a + self.b * self.b;
        if !(d.is_finite() && d > 1e-12) {
            return None;
        }
        // Inverse of s·R is (1/s)·Rᵀ = [[a, b], [-b, a]] / d.
        let (ia, ib) = (self.a / d, -self.b / d);
        Some(Similarity {
            a: ia,
            b: ib,
            tx: -(ia * self.tx - ib * self.ty),
            ty: -(ib * self.tx + ia * self.ty),
        })
    }
}

/// Least-squares similarity mapping `src[i]` onto `dst[i]`. `None` when the source
/// points are degenerate (all equal) or not finite.
pub fn estimate_similarity(src: &[[f32; 2]], dst: &[[f32; 2]]) -> Option<Similarity> {
    let n = src.len().min(dst.len());
    if n < 2 {
        return None;
    }
    let nf = n as f64;
    let mean = |pts: &[[f32; 2]]| {
        let (sx, sy) = pts[..n].iter().fold((0.0, 0.0), |(x, y), p| {
            (x + f64::from(p[0]), y + f64::from(p[1]))
        });
        (sx / nf, sy / nf)
    };
    let (mx, my) = mean(src);
    let (nx, ny) = mean(dst);
    // With centred points u (src) and v (dst): a = Σ(u·v) / Σ|u|², b = Σ(u × v) / Σ|u|².
    let (mut uu, mut dot, mut cross) = (0.0f64, 0.0f64, 0.0f64);
    for i in 0..n {
        let (ux, uy) = (f64::from(src[i][0]) - mx, f64::from(src[i][1]) - my);
        let (vx, vy) = (f64::from(dst[i][0]) - nx, f64::from(dst[i][1]) - ny);
        uu += ux * ux + uy * uy;
        dot += ux * vx + uy * vy;
        cross += ux * vy - uy * vx;
    }
    if !(uu.is_finite() && uu > 1e-9 && dot.is_finite() && cross.is_finite()) {
        return None;
    }
    let a = dot / uu;
    let b = cross / uu;
    Some(Similarity {
        a,
        b,
        tx: nx - (a * mx - b * my),
        ty: ny - (b * mx + a * my),
    })
}

/// Warps `img` into a `size × size` crop where `to_crop` maps image pixels to crop
/// pixels (bilinear sampling of pixel centres; outside the image is black).
pub fn warp(img: &RgbImage, to_crop: &Similarity, size: u32) -> Option<RgbImage> {
    let inv = to_crop.inverse()?;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let mut out = RgbImage::new(size, size);
    for (x, y, px) in out.enumerate_pixels_mut() {
        let [sx, sy] = inv.apply([f64::from(x), f64::from(y)]);
        *px = sample_bilinear(img, sx as f32, sy as f32);
    }
    Some(out)
}

fn sample_bilinear(img: &RgbImage, x: f32, y: f32) -> Rgb<u8> {
    let (w, h) = (img.width() as i64, img.height() as i64);
    if !(x.is_finite() && y.is_finite()) || x < -1.0 || y < -1.0 || x > w as f32 || y > h as f32 {
        return Rgb([0, 0, 0]);
    }
    let x0 = x.floor();
    let y0 = y.floor();
    let fx = x - x0;
    let fy = y - y0;
    let (x0, y0) = (x0 as i64, y0 as i64);
    let get = |xi: i64, yi: i64| -> [f32; 3] {
        if xi < 0 || yi < 0 || xi >= w || yi >= h {
            [0.0; 3]
        } else {
            let p = img.get_pixel(xi as u32, yi as u32).0;
            [f32::from(p[0]), f32::from(p[1]), f32::from(p[2])]
        }
    };
    let (p00, p10, p01, p11) = (
        get(x0, y0),
        get(x0 + 1, y0),
        get(x0, y0 + 1),
        get(x0 + 1, y0 + 1),
    );
    let mut c = [0u8; 3];
    for i in 0..3 {
        let top = p00[i] + (p10[i] - p00[i]) * fx;
        let bottom = p01[i] + (p11[i] - p01[i]) * fx;
        c[i] = (top + (bottom - top) * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgb(c)
}

/// Aligns a face given its five landmarks (pixels of `img`) onto `template` (pixels of
/// a `size × size` crop).
pub fn align_landmarks(
    img: &RgbImage,
    landmarks: &[[f32; 2]; 5],
    template: &[[f32; 2]; 5],
    size: u32,
) -> Option<RgbImage> {
    let t = estimate_similarity(landmarks, template)?;
    warp(img, &t, size)
}

/// Where the five landmarks typically lie inside a detector box, as fractions of the
/// box (x, y). Used to align faces known only by a rectangle (Shotwell imports, manual
/// boxes the detector did not find). Measured as the mean landmark position relative
/// to YuNet boxes on the evaluation set (see `examples/faces_eval.rs`), rounded.
pub const BOX_LANDMARKS: [[f32; 2]; 5] = [
    [0.26, 0.40],
    [0.72, 0.39],
    [0.49, 0.60],
    [0.30, 0.74],
    [0.71, 0.73],
];

/// Pseudo-landmarks for a face known only by its box.
pub fn landmarks_from_box(r: &PixelRect) -> [[f32; 2]; 5] {
    BOX_LANDMARKS.map(|[fx, fy]| [r.x + fx * r.w, r.y + fy * r.h])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transform(p: [f32; 2], s: f64, theta: f64, t: [f64; 2]) -> [f32; 2] {
        let (c, sn) = (theta.cos(), theta.sin());
        let (x, y) = (f64::from(p[0]), f64::from(p[1]));
        [
            (s * (c * x - sn * y) + t[0]) as f32,
            (s * (sn * x + c * y) + t[1]) as f32,
        ]
    }

    #[test]
    fn recovers_an_exact_similarity() {
        for &(s, theta, t) in &[
            (1.0, 0.0, [0.0, 0.0]),
            (2.5, 0.3, [10.0, -4.0]),
            (0.4, -1.2, [300.0, 17.5]),
            (1.7, 3.0, [-50.0, 80.0]),
        ] {
            let dst: Vec<[f32; 2]> = ARCFACE_112
                .iter()
                .map(|p| transform(*p, s, theta, t))
                .collect();
            let est = estimate_similarity(&ARCFACE_112, &dst).unwrap();
            assert!(
                (est.scale() - s).abs() < 1e-4,
                "scale {} vs {s}",
                est.scale()
            );
            let dang = (est.angle() - theta).rem_euclid(std::f64::consts::TAU);
            assert!(dang < 1e-4 || dang > std::f64::consts::TAU - 1e-4, "angle");
            for (p, q) in ARCFACE_112.iter().zip(&dst) {
                let r = est.apply([f64::from(p[0]), f64::from(p[1])]);
                assert!((r[0] - f64::from(q[0])).abs() < 1e-3);
                assert!((r[1] - f64::from(q[1])).abs() < 1e-3);
            }
            let inv = est.inverse().unwrap();
            let back = inv.apply(est.apply([5.0, 7.0]));
            assert!((back[0] - 5.0).abs() < 1e-9 && (back[1] - 7.0).abs() < 1e-9);
        }
    }

    #[test]
    fn degenerate_points_are_refused() {
        let same = [[1.0, 1.0]; 5];
        assert!(estimate_similarity(&same, &ARCFACE_112).is_none());
        let nan = [[f32::NAN, 1.0]; 5];
        assert!(estimate_similarity(&nan, &ARCFACE_112).is_none());
    }

    #[test]
    fn least_squares_with_noise_is_close() {
        let dst: Vec<[f32; 2]> = ARCFACE_112
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let q = transform(*p, 3.0, 0.5, [100.0, 50.0]);
                let e = if i % 2 == 0 { 0.5 } else { -0.5 };
                [q[0] + e, q[1] - e]
            })
            .collect();
        let est = estimate_similarity(&ARCFACE_112, &dst).unwrap();
        assert!((est.scale() - 3.0).abs() < 0.02);
        assert!((est.angle() - 0.5).abs() < 0.01);
    }

    #[test]
    fn warp_places_landmarks_on_the_template() {
        // Paint a bright dot at each "landmark" of a large image, align, and check the
        // dots land on the template positions.
        let mut img = RgbImage::new(400, 300);
        let lm = ARCFACE_112.map(|p| transform(p, 2.0, 0.2, [120.0, 40.0]));
        for p in &lm {
            for dy in -2i32..=2 {
                for dx in -2i32..=2 {
                    let (x, y) = (p[0].round() as i32 + dx, p[1].round() as i32 + dy);
                    img.put_pixel(x as u32, y as u32, Rgb([255, 255, 255]));
                }
            }
        }
        let crop = align_landmarks(&img, &lm, &ARCFACE_112, 112).unwrap();
        for p in &ARCFACE_112 {
            let px = crop.get_pixel(p[0].round() as u32, p[1].round() as u32);
            assert!(px.0[0] > 128, "dot at {p:?} is {px:?}");
        }
    }
}
