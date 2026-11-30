//! A deterministic, model-free engine for tests.
//!
//! Test images are dark (every channel < 48) except for "faces": axis-aligned squares
//! painted with [`paint_face`] in one colour per identity. The fake detector reports
//! one face per colour (pixels grouped by the top four bits of each channel) with
//! landmarks at [`crate::align::BOX_LANDMARKS`]; the fake recogniser embeds the mean
//! colour of the centre of the aligned crop, centred on grey. Similar colours
//! therefore give cosine similarity near 1, distinct primaries near −0.3, so tests
//! control recognition and clustering through colours.

use std::collections::BTreeMap;

use image::{Rgb, RgbImage};

use super::{Detection, EngineError, FaceEngine, RecognizerInfo, finish_embedding};
use crate::align::{ARCFACE_112, landmarks_from_box};
use crate::geometry::PixelRect;

/// Detector id of the fake engine.
pub const FAKE_DETECTOR: &str = "fake-detector";
/// Recogniser id of the fake engine.
pub const FAKE_RECOGNIZER: &str = "fake-recognizer";

/// See the module docs.
#[derive(Debug, Clone)]
pub struct FakeEngine {
    info: RecognizerInfo,
    detector: String,
    /// Minimum square side (pixels) reported as a face.
    pub min_side: u32,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeEngine {
    /// The fake engine with its default model ids.
    pub fn new() -> Self {
        Self::with_ids(FAKE_DETECTOR, FAKE_RECOGNIZER)
    }

    /// The fake engine reporting other model ids (model-change tests).
    pub fn with_ids(detector: &str, recognizer: &str) -> Self {
        Self {
            info: RecognizerInfo {
                id: recognizer.to_owned(),
                dim: 3,
                crop_size: 112,
                template: ARCFACE_112,
            },
            detector: detector.to_owned(),
            min_side: 8,
        }
    }
}

fn key(p: &Rgb<u8>) -> Option<(u8, u8, u8)> {
    let [r, g, b] = p.0;
    (r.max(g).max(b) >= 48).then_some((r >> 4, g >> 4, b >> 4))
}

/// Paints a textured square "face" of `colour` with top-left `(x, y)` and side `side`.
/// Colours are snapped so the texture stays within one detector colour bucket.
pub fn paint_face(img: &mut RgbImage, x: u32, y: u32, side: u32, colour: [u8; 3]) {
    let base = colour.map(|c| (c & 0xF0).max(0x30) + 3);
    for yy in y..(y + side).min(img.height()) {
        for xx in x..(x + side).min(img.width()) {
            let d = if (xx + yy) % 2 == 0 { 0 } else { 9 };
            img.put_pixel(xx, yy, Rgb(base.map(|c| c + d)));
        }
    }
}

impl FaceEngine for FakeEngine {
    fn detector_id(&self) -> &str {
        &self.detector
    }

    fn recognizer(&self) -> &RecognizerInfo {
        &self.info
    }

    fn detect(&self, img: &RgbImage) -> Result<Vec<Detection>, EngineError> {
        if img.width() == 0 || img.height() == 0 {
            return Err(EngineError::Input("empty image".into()));
        }
        // Per colour bucket: min x, min y, max x, max y, pixel count.
        type Extent = (u32, u32, u32, u32, u64);
        let mut boxes: BTreeMap<(u8, u8, u8), Extent> = BTreeMap::new();
        for (x, y, p) in img.enumerate_pixels() {
            if let Some(k) = key(p) {
                let e = boxes.entry(k).or_insert((x, y, x, y, 0));
                e.0 = e.0.min(x);
                e.1 = e.1.min(y);
                e.2 = e.2.max(x);
                e.3 = e.3.max(y);
                e.4 += 1;
            }
        }
        let mut out: Vec<Detection> = boxes
            .into_values()
            .filter(|&(x0, y0, x1, y1, n)| {
                let (w, h) = (x1 - x0 + 1, y1 - y0 + 1);
                w.min(h) >= self.min_side && n * 2 >= u64::from(w) * u64::from(h)
            })
            .map(|(x0, y0, x1, y1, _)| {
                let rect = PixelRect {
                    x: x0 as f32,
                    y: y0 as f32,
                    w: (x1 - x0 + 1) as f32,
                    h: (y1 - y0 + 1) as f32,
                };
                Detection {
                    rect,
                    landmarks: landmarks_from_box(&rect),
                    score: 0.95,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            a.rect
                .x
                .total_cmp(&b.rect.x)
                .then(a.rect.y.total_cmp(&b.rect.y))
        });
        Ok(out)
    }

    fn embed(&self, aligned: &RgbImage) -> Result<Vec<f32>, EngineError> {
        let n = self.info.crop_size;
        if aligned.dimensions() != (n, n) {
            return Err(EngineError::Input(format!(
                "crop is {:?}, expected {n}×{n}",
                aligned.dimensions()
            )));
        }
        let (lo, hi) = (n * 3 / 8, n * 5 / 8);
        let mut sum = [0.0f64; 3];
        let mut count = 0.0f64;
        for y in lo..hi {
            for x in lo..hi {
                let p = aligned.get_pixel(x, y).0;
                for i in 0..3 {
                    sum[i] += f64::from(p[i]);
                }
                count += 1.0;
            }
        }
        let v: Vec<f32> = sum
            .iter()
            .map(|s| ((s / count) / 255.0 - 0.5) as f32)
            .collect();
        finish_embedding(v, self.info.dim)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::align::align_landmarks;
    use crate::vectors::dot;

    #[test]
    fn detects_painted_faces_and_embeds_by_colour() {
        let mut img = RgbImage::new(400, 300);
        paint_face(&mut img, 20, 30, 60, [250, 20, 20]);
        paint_face(&mut img, 200, 100, 80, [20, 250, 20]);
        paint_face(&mut img, 300, 200, 50, [240, 30, 30]);
        let e = FakeEngine::new();
        let d = e.detect(&img).unwrap();
        // Both reds snap to the same bucket (250 & 0xF0 == 240 & 0xF0): their joint
        // bounding box is mostly empty and is not reported. One identity colour per
        // image is the fake's contract.
        assert_eq!(d.len(), 1, "{d:?}");
        let mut img = RgbImage::new(400, 300);
        paint_face(&mut img, 20, 30, 60, [250, 20, 20]);
        paint_face(&mut img, 200, 100, 80, [20, 250, 20]);
        let d = e.detect(&img).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].rect.w, 60.0);
        let emb: Vec<Vec<f32>> = d
            .iter()
            .map(|f| {
                let crop = align_landmarks(&img, &f.landmarks, &ARCFACE_112, 112).unwrap();
                e.embed(&crop).unwrap()
            })
            .collect();
        assert!(dot(&emb[0], &emb[1]) < 0.0);
        assert!((dot(&emb[0], &emb[0]) - 1.0).abs() < 1e-5);
    }
}
