//! Face quality score (DESIGN.md §8: size, blur, pose), 0…1.
//!
//! The score is the geometric mean of four factors, each clamped to 0…1:
//!
//! * **size** — the shorter side of the box in the analysed (≤ 2048 px) image, ramping
//!   from [`QualityParams::min_side`] (0) to [`QualityParams::good_side`] (1);
//! * **detection** — the detector's confidence (1 for boxes drawn by people);
//! * **sharpness** — variance of the 4-neighbour Laplacian over the centre of the
//!   aligned grey crop (a scale-normalised blur measure), on a log scale between
//!   [`QualityParams::blur_low`] and [`QualityParams::blur_high`];
//! * **pose** — from the landmarks: horizontal offset of the nose from the eye
//!   midpoint relative to the eye distance (yaw), and the nose's vertical position
//!   between the eye line and the mouth line (pitch). Frontal faces score 1.
//!
//! Faces below the configured `min_quality` are stored but neither clustered nor used
//! for recognition. The default ramps were calibrated on the evaluation set
//! (`examples/faces_eval.rs`).

use image::RgbImage;

/// Tunables of [`quality`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QualityParams {
    /// Shorter box side (pixels) at which the size factor is 0.
    pub min_side: f32,
    /// Shorter box side (pixels) at which the size factor reaches 1.
    pub good_side: f32,
    /// Laplacian variance at which the sharpness factor is 0.
    pub blur_low: f32,
    /// Laplacian variance at which the sharpness factor reaches 1.
    pub blur_high: f32,
    /// Yaw ratio (|nose − eye midpoint| / eye distance) at which the pose factor is 0.
    pub max_yaw: f32,
}

impl Default for QualityParams {
    fn default() -> Self {
        Self {
            min_side: 20.0,
            good_side: 80.0,
            blur_low: 15.0,
            blur_high: 250.0,
            max_yaw: 0.65,
        }
    }
}

/// The individual factors and their combination.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Quality {
    /// Size factor.
    pub size: f32,
    /// Detection factor.
    pub detection: f32,
    /// Sharpness factor.
    pub sharpness: f32,
    /// Pose factor.
    pub pose: f32,
    /// Combined score (geometric mean).
    pub score: f32,
    /// The raw Laplacian variance.
    pub laplacian_var: f32,
}

fn ramp(v: f32, lo: f32, hi: f32) -> f32 {
    if !v.is_finite() || hi <= lo {
        return 0.0;
    }
    ((v - lo) / (hi - lo)).clamp(0.0, 1.0)
}

/// Variance of the 4-neighbour Laplacian of the grey image over its central 70 %
/// (excludes the black borders alignment may introduce).
pub fn laplacian_variance(img: &RgbImage) -> f32 {
    let (w, h) = img.dimensions();
    if w < 5 || h < 5 {
        return 0.0;
    }
    let grey = |x: u32, y: u32| -> f32 {
        let p = img.get_pixel(x, y).0;
        0.299 * f32::from(p[0]) + 0.587 * f32::from(p[1]) + 0.114 * f32::from(p[2])
    };
    let (x0, x1) = ((w * 15 / 100).max(1), (w * 85 / 100).min(w - 1));
    let (y0, y1) = ((h * 15 / 100).max(1), (h * 85 / 100).min(h - 1));
    let (mut sum, mut sum2, mut n) = (0.0f64, 0.0f64, 0u64);
    for y in y0..y1 {
        for x in x0..x1 {
            let l = grey(x - 1, y) + grey(x + 1, y) + grey(x, y - 1) + grey(x, y + 1)
                - 4.0 * grey(x, y);
            sum += f64::from(l);
            sum2 += f64::from(l) * f64::from(l);
            n += 1;
        }
    }
    if n == 0 {
        return 0.0;
    }
    let mean = sum / n as f64;
    ((sum2 / n as f64) - mean * mean).max(0.0) as f32
}

/// Pose factor from five landmarks (image-left eye first); 1 when they are degenerate
/// or absent information would otherwise punish the face.
pub fn pose_factor(lm: &[[f32; 2]; 5], max_yaw: f32) -> f32 {
    let [le, re, nose, lm_, rm] = *lm;
    let eye_mid = [(le[0] + re[0]) / 2.0, (le[1] + re[1]) / 2.0];
    let mouth_mid = [(lm_[0] + rm[0]) / 2.0, (lm_[1] + rm[1]) / 2.0];
    let eye_dist = ((re[0] - le[0]).powi(2) + (re[1] - le[1]).powi(2)).sqrt();
    if !(eye_dist.is_finite() && eye_dist > 1e-3) {
        return 0.0;
    }
    // Rotate into the eye-line frame so in-plane roll does not count as yaw.
    let (c, s) = ((re[0] - le[0]) / eye_dist, (re[1] - le[1]) / eye_dist);
    let to_frame = |p: [f32; 2]| {
        let (dx, dy) = (p[0] - eye_mid[0], p[1] - eye_mid[1]);
        [dx * c + dy * s, -dx * s + dy * c]
    };
    let n = to_frame(nose);
    let m = to_frame(mouth_mid);
    let yaw = (n[0] / eye_dist).abs();
    let yaw_f = 1.0 - ramp(yaw, 0.0, max_yaw.max(1e-3));
    // Nose height between eye line (0) and mouth line (1); frontal ≈ 0.45…0.6.
    let pitch_f = if m[1] > 1e-3 {
        let t = n[1] / m[1];
        1.0 - ramp((t - 0.52).abs(), 0.12, 0.40)
    } else {
        0.0
    };
    yaw_f.min(pitch_f)
}

/// Combined quality of a face.
///
/// `side` is the shorter box side in pixels of the analysed image; `detection` the
/// detector score (`None` for drawn boxes); `aligned` the canonical crop;
/// `landmarks` the five points (`None` when they were synthesised from the box).
pub fn quality(
    p: &QualityParams,
    side: f32,
    detection: Option<f32>,
    aligned: &RgbImage,
    landmarks: Option<&[[f32; 2]; 5]>,
) -> Quality {
    let size = ramp(side, p.min_side, p.good_side);
    let detection = detection.map_or(1.0, |d| {
        if d.is_finite() {
            d.clamp(0.0, 1.0)
        } else {
            0.0
        }
    });
    let laplacian_var = laplacian_variance(aligned);
    let sharpness = ramp(
        laplacian_var.max(1e-6).ln(),
        p.blur_low.max(1e-6).ln(),
        p.blur_high.max(1e-6).ln(),
    );
    let pose = landmarks.map_or(1.0, |l| pose_factor(l, p.max_yaw));
    let score = (size * detection * sharpness * pose).max(0.0).powf(0.25);
    Quality {
        size,
        detection,
        sharpness,
        pose,
        score: if score.is_finite() {
            score.clamp(0.0, 1.0)
        } else {
            0.0
        },
        laplacian_var,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::align::ARCFACE_112;
    use image::Rgb;

    fn textured(n: u32, amp: u8) -> RgbImage {
        RgbImage::from_fn(n, n, |x, y| {
            let v = 128u8.wrapping_add(if (x / 2 + y / 2) % 2 == 0 { amp } else { 0 });
            Rgb([v, v, v])
        })
    }

    #[test]
    fn blur_measure_orders_sharp_over_flat() {
        let flat = RgbImage::from_pixel(112, 112, Rgb([120, 120, 120]));
        assert_eq!(laplacian_variance(&flat), 0.0);
        assert!(laplacian_variance(&textured(112, 60)) > laplacian_variance(&textured(112, 5)));
    }

    #[test]
    fn frontal_template_has_full_pose() {
        assert!(pose_factor(&ARCFACE_112, 0.65) > 0.99);
        // Nose shifted sideways by most of the eye distance: profile.
        let mut side = ARCFACE_112;
        side[2][0] += 30.0;
        assert!(pose_factor(&side, 0.65) < 0.2);
        // Roll alone does not change the factor.
        let rolled = ARCFACE_112.map(|[x, y]| {
            let (c, s) = (0.5f32.cos(), 0.5f32.sin());
            [x * c - y * s, x * s + y * c]
        });
        assert!((pose_factor(&rolled, 0.65) - pose_factor(&ARCFACE_112, 0.65)).abs() < 1e-3);
    }

    #[test]
    fn combined_score_is_bounded_and_monotone_in_size() {
        let p = QualityParams::default();
        let img = textured(112, 60);
        let small = quality(&p, 25.0, Some(0.9), &img, Some(&ARCFACE_112));
        let big = quality(&p, 200.0, Some(0.9), &img, Some(&ARCFACE_112));
        assert!(small.score < big.score);
        assert!((0.0..=1.0).contains(&small.score) && (0.0..=1.0).contains(&big.score));
        let tiny = quality(&p, 5.0, Some(0.9), &img, None);
        assert_eq!(tiny.score, 0.0);
    }
}
