//! YuNet pre- and post-processing, shared by the inference back-ends.
//!
//! As in OpenCV's `FaceDetectorYN` (`modules/objdetect/src/face_detect.cpp`):
//!
//! * input: NCHW `f32`, **BGR**, raw 0…255, no mean/scale; the (scaled) image is
//!   padded with zeros at the bottom/right to a multiple of 32;
//! * outputs: `cls_{8,16,32}` and `obj_{8,16,32}` `[1, N, 1]` (sigmoid applied),
//!   `bbox_*` `[1, N, 4]`, `kps_*` `[1, N, 10]`, anchor `idx = row · cols + col` with
//!   `cols = W / stride`;
//! * decoding: `score = √(clamp(cls)·clamp(obj))`; `cx = (col + b₀)·s`,
//!   `cy = (row + b₁)·s`, `w = e^{b₂}·s`, `h = e^{b₃}·s`; landmark `n` is
//!   `((k₂ₙ + col)·s, (k₂ₙ₊₁ + row)·s)`; then non-maximum suppression.
//!
//! Landmark order is the model's: right eye, left eye (of the subject), nose tip,
//! right and left mouth corner — image-left first for an upright face, matching
//! [`crate::align::ARCFACE_112`].

use image::RgbImage;
use image::imageops::{self, FilterType};

use super::{Detection, EngineError};
use crate::geometry::{PixelRect, iou};

/// Output head names in the order [`decode`] expects them.
pub const OUTPUTS: [&str; 12] = [
    "cls_8", "cls_16", "cls_32", "obj_8", "obj_16", "obj_32", "bbox_8", "bbox_16", "bbox_32",
    "kps_8", "kps_16", "kps_32",
];

/// Strides of the three heads.
pub const STRIDES: [u32; 3] = [8, 16, 32];

/// Detection parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct YuNetParams {
    /// Longest side the image is scaled to (never up) before padding; for a
    /// fixed-input model the fixed side.
    pub input_edge: u32,
    /// Minimum score.
    pub score_threshold: f32,
    /// IoU above which the weaker of two boxes is suppressed.
    pub nms_threshold: f32,
    /// Most faces kept.
    pub top_k: usize,
}

impl Default for YuNetParams {
    fn default() -> Self {
        Self {
            input_edge: 1280,
            score_threshold: 0.7,
            nms_threshold: 0.3,
            top_k: 500,
        }
    }
}

/// A prepared input tensor.
#[derive(Debug, Clone, PartialEq)]
pub struct Input {
    /// NCHW BGR data, `3 · height · width` values.
    pub data: Vec<f32>,
    /// Tensor width (multiple of 32).
    pub width: u32,
    /// Tensor height (multiple of 32).
    pub height: u32,
    /// Original pixels per tensor pixel horizontally (`w / scaled w`).
    pub inv_scale_x: f32,
    /// Original pixels per tensor pixel vertically (`h / scaled h`); differs from
    /// `inv_scale_x` because each scaled side is rounded on its own.
    pub inv_scale_y: f32,
}

fn round_up32(v: u32) -> u32 {
    v.div_ceil(32).max(1) * 32
}

/// Scales `img` so its longest side is at most `edge` (or exactly `fixed` for a
/// fixed-input model, letterboxed into `fixed × fixed`) and builds the tensor.
pub fn prepare(img: &RgbImage, edge: u32, fixed: Option<u32>) -> Result<Input, EngineError> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(EngineError::Input("empty image".into()));
    }
    let longest = w.max(h) as f32;
    let target = fixed.unwrap_or(edge).max(32) as f32;
    let scale = if fixed.is_some() {
        target / longest
    } else {
        (target / longest).min(1.0)
    };
    let sw = ((w as f32 * scale).round() as u32).max(1);
    let sh = ((h as f32 * scale).round() as u32).max(1);
    let scaled;
    let src = if (sw, sh) == (w, h) {
        img
    } else {
        scaled = imageops::resize(img, sw, sh, FilterType::Triangle);
        &scaled
    };
    let (tw, th) = match fixed {
        Some(f) => (f, f),
        None => (round_up32(sw), round_up32(sh)),
    };
    let plane = (tw * th) as usize;
    let mut data = vec![0.0f32; 3 * plane];
    for (x, y, p) in src.enumerate_pixels() {
        if x >= tw || y >= th {
            continue;
        }
        let i = (y * tw + x) as usize;
        // BGR planes.
        data[i] = f32::from(p.0[2]);
        data[plane + i] = f32::from(p.0[1]);
        data[2 * plane + i] = f32::from(p.0[0]);
    }
    Ok(Input {
        data,
        width: tw,
        height: th,
        inv_scale_x: w as f32 / sw as f32,
        inv_scale_y: h as f32 / sh as f32,
    })
}

/// Decodes the twelve heads (in [`OUTPUTS`] order, flattened) into detections in
/// pixels of the original image.
pub fn decode(
    heads: &[&[f32]; 12],
    input: &Input,
    p: &YuNetParams,
) -> Result<Vec<Detection>, EngineError> {
    let mut cand: Vec<Detection> = Vec::new();
    for (si, &s) in STRIDES.iter().enumerate() {
        let cols = (input.width / s) as usize;
        let rows = (input.height / s) as usize;
        let n = cols * rows;
        let (cls, obj, bbox, kps) = (heads[si], heads[3 + si], heads[6 + si], heads[9 + si]);
        if cls.len() != n || obj.len() != n || bbox.len() != 4 * n || kps.len() != 10 * n {
            return Err(EngineError::Inference(format!(
                "stride {s}: head sizes {}/{}/{}/{} do not match {cols}×{rows} anchors",
                cls.len(),
                obj.len(),
                bbox.len(),
                kps.len()
            )));
        }
        let sf = s as f32;
        for idx in 0..n {
            let score = (cls[idx].clamp(0.0, 1.0) * obj[idx].clamp(0.0, 1.0)).sqrt();
            if score.is_nan() || score < p.score_threshold {
                continue;
            }
            let (r, c) = ((idx / cols) as f32, (idx % cols) as f32);
            let b = &bbox[idx * 4..idx * 4 + 4];
            let cx = (c + b[0]) * sf;
            let cy = (r + b[1]) * sf;
            let bw = b[2].min(20.0).exp() * sf;
            let bh = b[3].min(20.0).exp() * sf;
            let k = &kps[idx * 10..idx * 10 + 10];
            let mut lm = [[0.0f32; 2]; 5];
            for (j, l) in lm.iter_mut().enumerate() {
                *l = [
                    (k[2 * j] + c) * sf * input.inv_scale_x,
                    (k[2 * j + 1] + r) * sf * input.inv_scale_y,
                ];
            }
            let rect = PixelRect {
                x: (cx - bw / 2.0) * input.inv_scale_x,
                y: (cy - bh / 2.0) * input.inv_scale_y,
                w: bw * input.inv_scale_x,
                h: bh * input.inv_scale_y,
            };
            let finite = [rect.x, rect.y, rect.w, rect.h]
                .iter()
                .all(|v| v.is_finite())
                && lm.iter().flatten().all(|v| v.is_finite());
            if finite && rect.w > 0.0 && rect.h > 0.0 {
                cand.push(Detection {
                    rect,
                    landmarks: lm,
                    score,
                });
            }
        }
    }
    Ok(nms(cand, p.nms_threshold, p.top_k))
}

/// Greedy non-maximum suppression, highest score first.
pub fn nms(mut cand: Vec<Detection>, threshold: f32, top_k: usize) -> Vec<Detection> {
    cand.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<Detection> = Vec::new();
    let norm = |d: &Detection| gallery_types::FaceBox {
        x: d.rect.x,
        y: d.rect.y,
        w: d.rect.w,
        h: d.rect.h,
    };
    for d in cand {
        if keep.len() >= top_k {
            break;
        }
        let nd = norm(&d);
        if keep.iter().all(|k| iou(&norm(k), &nd) <= threshold) {
            keep.push(d);
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    #[test]
    fn prepare_pads_and_orders_bgr() {
        let img = RgbImage::from_pixel(100, 50, Rgb([10, 20, 30]));
        let t = prepare(&img, 1280, None).unwrap();
        assert_eq!((t.width, t.height), (128, 64));
        assert_eq!((t.inv_scale_x, t.inv_scale_y), (1.0, 1.0));
        let plane = (128 * 64) as usize;
        assert_eq!(
            (t.data[0], t.data[plane], t.data[2 * plane]),
            (30.0, 20.0, 10.0)
        );
        // Padding is zero.
        assert_eq!(t.data[127], 0.0);
        let big = RgbImage::new(2048, 1536);
        let t = prepare(&big, 1280, None).unwrap();
        assert_eq!((t.width, t.height), (1280, 960));
        assert!((t.inv_scale_x - 1.6).abs() < 1e-6 && (t.inv_scale_y - 1.6).abs() < 1e-6);
        let t = prepare(&big, 1280, Some(640)).unwrap();
        assert_eq!((t.width, t.height), (640, 640));
        // A narrow panorama: the short side rounds far from the exact scale, so each
        // axis keeps its own factor (3000 → 64 exactly; 70 → 1.49… → 1).
        let pano = RgbImage::new(3000, 70);
        let t = prepare(&pano, 64, None).unwrap();
        assert!(
            (t.inv_scale_x - 3000.0 / 64.0).abs() < 1e-3,
            "{}",
            t.inv_scale_x
        );
        assert!((t.inv_scale_y - 70.0).abs() < 1e-3, "{}", t.inv_scale_y);
    }

    #[test]
    fn decode_maps_each_axis_with_its_own_scale() {
        // 3000×70 scaled to 64×1 (tensor 64×32): a detection at tensor (40, 24) lies at
        // x = 40·3000/64 and y = 24·70 in the original.
        let img = RgbImage::new(3000, 70);
        let input = prepare(&img, 64, None).unwrap();
        assert_eq!((input.width, input.height), (64, 32));
        let sizes = [8usize * 4, 4 * 2, 2];
        let mut cls: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.0; *n]).collect();
        let mut obj = cls.clone();
        let mut bbox: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.0; 4 * n]).collect();
        let kps: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.5; 10 * n]).collect();
        // Stride 16 grid is 4×2: row 1, col 2 → idx 6.
        cls[1][6] = 0.9;
        obj[1][6] = 0.9;
        bbox[1][6 * 4..6 * 4 + 4].copy_from_slice(&[0.5, 0.5, 0.0, 0.0]);
        let heads: [&[f32]; 12] = [
            &cls[0], &cls[1], &cls[2], &obj[0], &obj[1], &obj[2], &bbox[0], &bbox[1], &bbox[2],
            &kps[0], &kps[1], &kps[2],
        ];
        let d = decode(&heads, &input, &YuNetParams::default()).unwrap();
        assert_eq!(d.len(), 1);
        let (sx, sy) = (3000.0f32 / 64.0, 70.0f32);
        let f = d[0];
        assert!((f.rect.x - 32.0 * sx).abs() < 1e-2, "{:?}", f.rect);
        assert!((f.rect.y - 16.0 * sy).abs() < 1e-2, "{:?}", f.rect);
        assert!((f.rect.w - 16.0 * sx).abs() < 1e-2 && (f.rect.h - 16.0 * sy).abs() < 1e-2);
        assert!((f.landmarks[0][0] - 40.0 * sx).abs() < 1e-2);
        assert!((f.landmarks[0][1] - 24.0 * sy).abs() < 1e-2);
    }

    #[test]
    fn decodes_a_synthetic_anchor() {
        let img = RgbImage::new(64, 64);
        let input = prepare(&img, 64, None).unwrap();
        let sizes = [64usize, 16, 4];
        let mut cls: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.0; *n]).collect();
        let mut obj = cls.clone();
        let mut bbox: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.0; 4 * n]).collect();
        let kps: Vec<Vec<f32>> = sizes.iter().map(|n| vec![0.5; 10 * n]).collect();
        // Stride 16, row 1, col 2 → idx 6.
        cls[1][6] = 0.9;
        obj[1][6] = 0.9;
        bbox[1][6 * 4..6 * 4 + 4].copy_from_slice(&[0.5, 0.5, 0.0, 0.0]);
        let heads: [&[f32]; 12] = [
            &cls[0], &cls[1], &cls[2], &obj[0], &obj[1], &obj[2], &bbox[0], &bbox[1], &bbox[2],
            &kps[0], &kps[1], &kps[2],
        ];
        let d = decode(&heads, &input, &YuNetParams::default()).unwrap();
        assert_eq!(d.len(), 1);
        let f = d[0];
        assert!((f.score - 0.9).abs() < 1e-6);
        // cx = (2 + .5)·16 = 40, cy = (1 + .5)·16 = 24, w = h = 16.
        assert_eq!(
            (f.rect.x, f.rect.y, f.rect.w, f.rect.h),
            (32.0, 16.0, 16.0, 16.0)
        );
        assert_eq!(f.landmarks[0], [40.0, 24.0]);
        let short: [&[f32]; 12] = [&cls[1]; 12];
        assert!(decode(&short, &input, &YuNetParams::default()).is_err());
    }

    #[test]
    fn nms_keeps_the_best_of_overlaps() {
        let d = |x: f32, s: f32| Detection {
            rect: PixelRect {
                x,
                y: 0.0,
                w: 10.0,
                h: 10.0,
            },
            landmarks: [[0.0; 2]; 5],
            score: s,
        };
        let kept = nms(vec![d(0.0, 0.8), d(1.0, 0.9), d(50.0, 0.7)], 0.3, 10);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].score, 0.9);
        assert_eq!(nms(vec![d(0.0, 0.8), d(50.0, 0.7)], 0.3, 1).len(), 1);
    }
}
