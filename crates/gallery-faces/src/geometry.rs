//! Face geometry: pixel and normalised rectangles, orientation re-projection and
//! overlap measures.
//!
//! Stored boxes are normalised to the **oriented, uncropped** original
//! (DESIGN.md §4.2). When the display orientation of an item changes (an orientation
//! edit), every stored box and landmark is re-projected from the old frame into the new
//! one with [`reorient_box`] / [`reorient_point`]: undo the old orientation (back to the
//! stored, unrotated pixels), then apply the new one. Normalised coordinates make this
//! independent of the image size.

use gallery_types::{FaceBox, FaceLandmarks, NormPoint, Orientation};

/// A rectangle in pixels of a concrete image (top-left corner, size).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelRect {
    /// Left edge.
    pub x: f32,
    /// Top edge.
    pub y: f32,
    /// Width.
    pub w: f32,
    /// Height.
    pub h: f32,
}

impl PixelRect {
    /// Centre point.
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }

    /// Intersection with the image `[0, width] × [0, height]`; `None` when empty.
    pub fn clamp_to(&self, width: u32, height: u32) -> Option<PixelRect> {
        let (iw, ih) = (width as f32, height as f32);
        let x0 = self.x.max(0.0);
        let y0 = self.y.max(0.0);
        let x1 = (self.x + self.w).min(iw);
        let y1 = (self.y + self.h).min(ih);
        (x1 > x0 && y1 > y0 && x0.is_finite() && y0.is_finite()).then_some(PixelRect {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        })
    }

    /// The rectangle as a fraction of a `width × height` image, clamped into the unit
    /// square; `None` when it does not overlap the image.
    pub fn normalize(&self, width: u32, height: u32) -> Option<FaceBox> {
        let r = self.clamp_to(width, height)?;
        let (iw, ih) = (width as f32, height as f32);
        let b = FaceBox {
            x: (r.x / iw).clamp(0.0, 1.0),
            y: (r.y / ih).clamp(0.0, 1.0),
            w: (r.w / iw).clamp(f32::MIN_POSITIVE, 1.0),
            h: (r.h / ih).clamp(f32::MIN_POSITIVE, 1.0),
        };
        b.validate().ok().map(|()| b)
    }

    /// A normalised box in pixels of a `width × height` image.
    pub fn from_norm(b: &FaceBox, width: u32, height: u32) -> PixelRect {
        let (iw, ih) = (width as f32, height as f32);
        PixelRect {
            x: b.x * iw,
            y: b.y * ih,
            w: b.w * iw,
            h: b.h * ih,
        }
    }
}

/// Normalises a pixel point of a `width × height` image (clamped into the unit square).
pub fn norm_point(p: [f32; 2], width: u32, height: u32) -> NormPoint {
    NormPoint {
        x: (p[0] / width as f32).clamp(0.0, 1.0),
        y: (p[1] / height as f32).clamp(0.0, 1.0),
    }
}

/// A normalised point in pixels of a `width × height` image.
pub fn pixel_point(p: NormPoint, width: u32, height: u32) -> [f32; 2] {
    [p.x * width as f32, p.y * height as f32]
}

/// Maps a normalised point of the stored (unrotated) image into the frame displayed
/// with orientation `o`: mirror first, then quarter turns clockwise — the order of
/// `gallery_media::render::apply_orientation`.
pub fn orient_point(p: NormPoint, o: Orientation) -> NormPoint {
    let (mirrored, turns) = o.decompose();
    let (mut x, mut y) = (p.x, p.y);
    if mirrored {
        x = 1.0 - x;
    }
    for _ in 0..turns % 4 {
        // One clockwise quarter turn: (x, y) → (1 − y, x).
        (x, y) = (1.0 - y, x);
    }
    NormPoint { x, y }
}

/// Inverse of [`orient_point`]: from the frame displayed with `o` back to the stored
/// image.
pub fn unorient_point(p: NormPoint, o: Orientation) -> NormPoint {
    let (mirrored, turns) = o.decompose();
    let (mut x, mut y) = (p.x, p.y);
    for _ in 0..turns % 4 {
        // One counter-clockwise quarter turn: (x, y) → (y, 1 − x).
        (x, y) = (y, 1.0 - x);
    }
    if mirrored {
        x = 1.0 - x;
    }
    NormPoint { x, y }
}

/// Re-projects a point displayed with orientation `from` into the frame of `to`.
pub fn reorient_point(p: NormPoint, from: Orientation, to: Orientation) -> NormPoint {
    if from == to {
        return p;
    }
    orient_point(unorient_point(p, from), to)
}

/// Re-projects a box displayed with orientation `from` into the frame of `to`.
pub fn reorient_box(b: &FaceBox, from: Orientation, to: Orientation) -> FaceBox {
    if from == to {
        return *b;
    }
    let a = reorient_point(NormPoint { x: b.x, y: b.y }, from, to);
    let c = reorient_point(
        NormPoint {
            x: b.x + b.w,
            y: b.y + b.h,
        },
        from,
        to,
    );
    let (x0, x1) = (a.x.min(c.x).clamp(0.0, 1.0), a.x.max(c.x).clamp(0.0, 1.0));
    let (y0, y1) = (a.y.min(c.y).clamp(0.0, 1.0), a.y.max(c.y).clamp(0.0, 1.0));
    FaceBox {
        x: x0,
        y: y0,
        w: (x1 - x0).max(f32::MIN_POSITIVE),
        h: (y1 - y0).max(f32::MIN_POSITIVE),
    }
}

/// Re-projects landmarks like [`reorient_point`]. Landmarks are ordered as the
/// detector reports them on an upright face (eye on the image's left first, as in the
/// alignment template); rotations keep that handedness, but a change of mirroring
/// flips it, so the left/right pairs are swapped to keep the order consistent.
pub fn reorient_landmarks(l: &FaceLandmarks, from: Orientation, to: Orientation) -> FaceLandmarks {
    if from == to {
        return *l;
    }
    let mut pts = l.0.map(|p| reorient_point(p, from, to));
    if from.decompose().0 != to.decompose().0 {
        pts.swap(0, 1);
        pts.swap(3, 4);
    }
    FaceLandmarks(pts)
}

/// Intersection over union of two normalised boxes (0 when disjoint).
pub fn iou(a: &FaceBox, b: &FaceBox) -> f32 {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    let inter = (x1 - x0).max(0.0) * (y1 - y0).max(0.0);
    let union = a.w * a.h + b.w * b.h - inter;
    if union > 0.0 { inter / union } else { 0.0 }
}

/// Whether a detection `det` plausibly is the face drawn as `given` (a user's or an
/// importer's box, whose framing differs from the detector's): enough overlap, or the
/// detection's centre inside the given box with a comparable size.
pub fn plausibly_same(given: &FaceBox, det: &FaceBox) -> bool {
    if iou(given, det) >= 0.3 {
        return true;
    }
    let (cx, cy) = (det.x + det.w / 2.0, det.y + det.h / 2.0);
    let inside =
        cx >= given.x && cx <= given.x + given.w && cy >= given.y && cy <= given.y + given.h;
    let ratio = (det.w * det.h) / (given.w * given.h).max(f32::MIN_POSITIVE);
    inside && (0.25..=4.0).contains(&ratio)
}

/// A square box around `b` (normalised to an image of `aspect = width / height`)
/// enlarged by `scale`, kept inside the image: the framing of avatar crops. A square
/// crossing an edge is shifted back inside, and one larger than the image's short side
/// is shrunk to it, so the result stays square in pixels.
pub fn crop_box(b: &FaceBox, aspect: f32, scale: f32) -> FaceBox {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        1.0
    };
    // Work in units of image height: the image is `aspect` wide and 1 high.
    let (cx, cy) = ((b.x + b.w / 2.0) * aspect, b.y + b.h / 2.0);
    let side = ((b.w * aspect).max(b.h) * scale).min(aspect.min(1.0));
    if !(side.is_finite() && side > 0.0) {
        return *b;
    }
    let half = side / 2.0;
    let x0 = (cx - half).clamp(0.0, aspect - side);
    let y0 = (cy - half).clamp(0.0, 1.0 - side);
    let out = FaceBox {
        x: x0 / aspect,
        y: y0,
        w: side / aspect,
        h: side,
    };
    if out.validate().is_ok() { out } else { *b }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: NormPoint, b: NormPoint) -> bool {
        (a.x - b.x).abs() < 1e-6 && (a.y - b.y).abs() < 1e-6
    }

    #[test]
    fn orientation_round_trips() {
        let p = NormPoint { x: 0.2, y: 0.7 };
        for o in Orientation::ALL {
            assert!(close(unorient_point(orient_point(p, o), o), p), "{o:?}");
            for t in Orientation::ALL {
                let q = reorient_point(reorient_point(p, o, t), t, o);
                assert!(close(q, p), "{o:?} → {t:?}");
            }
        }
    }

    #[test]
    fn quarter_turn_matches_pixel_rotation() {
        // A point near the top-left of a landscape image ends up near the top-right
        // after one clockwise turn (orientation 6, RightTop).
        let p = orient_point(NormPoint { x: 0.1, y: 0.2 }, Orientation::RightTop);
        assert!(close(p, NormPoint { x: 0.8, y: 0.1 }));
        let m = orient_point(NormPoint { x: 0.1, y: 0.2 }, Orientation::TopRight);
        assert!(close(m, NormPoint { x: 0.9, y: 0.2 }));
    }

    #[test]
    fn boxes_reorient_and_stay_valid() {
        let b = FaceBox {
            x: 0.1,
            y: 0.2,
            w: 0.3,
            h: 0.1,
        };
        let r = reorient_box(&b, Orientation::TopLeft, Orientation::RightTop);
        assert!(r.validate().is_ok());
        assert!((r.w - 0.1).abs() < 1e-6 && (r.h - 0.3).abs() < 1e-6);
        let back = reorient_box(&r, Orientation::RightTop, Orientation::TopLeft);
        assert!((back.x - b.x).abs() < 1e-6 && (back.y - b.y).abs() < 1e-6);
    }

    #[test]
    fn iou_basics() {
        let a = FaceBox {
            x: 0.0,
            y: 0.0,
            w: 0.5,
            h: 0.5,
        };
        assert!((iou(&a, &a) - 1.0).abs() < 1e-6);
        let b = FaceBox { x: 0.25, ..a };
        assert!((iou(&a, &b) - 1.0 / 3.0).abs() < 1e-6);
        assert_eq!(iou(&a, &FaceBox { x: 0.6, ..a }), 0.0);
    }

    #[test]
    fn crop_box_is_square_in_pixels() {
        let b = FaceBox {
            x: 0.4,
            y: 0.4,
            w: 0.1,
            h: 0.2,
        };
        let c = crop_box(&b, 2.0, 1.5);
        assert!(c.validate().is_ok());
        // Square in pixels: w · aspect == h.
        assert!((c.w * 2.0 - c.h).abs() < 1e-5);
    }

    #[test]
    fn crop_box_stays_square_at_edges() {
        let square = |c: &FaceBox, aspect: f32| {
            assert!(c.validate().is_ok(), "{c:?}");
            assert!(
                (c.w * aspect - c.h).abs() < 1e-5,
                "{c:?} not square at {aspect}"
            );
        };
        // Near the left and top edges: shifted inside, same size as in the middle.
        for aspect in [0.5f32, 1.0, 1.5, 4.0] {
            let corner = FaceBox {
                x: 0.0,
                y: 0.0,
                w: 0.05 / aspect,
                h: 0.05,
            };
            let c = crop_box(&corner, aspect, 1.6);
            square(&c, aspect);
            assert_eq!((c.x, c.y), (0.0, 0.0));
            assert!((c.h - 0.08).abs() < 1e-5, "{c:?}");
            // Near the right and bottom edges.
            let far = FaceBox {
                x: 1.0 - corner.w,
                y: 0.95,
                ..corner
            };
            let c = crop_box(&far, aspect, 1.6);
            square(&c, aspect);
            assert!((c.x + c.w - 1.0).abs() < 1e-5 && (c.y + c.h - 1.0).abs() < 1e-5);
            // Larger than the image's short side: shrunk to it, still square.
            let huge = FaceBox {
                x: 0.1,
                y: 0.1,
                w: 0.8,
                h: 0.8,
            };
            let c = crop_box(&huge, aspect, 1.6);
            square(&c, aspect);
            assert!((c.w.max(c.h) - 1.0).abs() < 1e-5, "{c:?}");
        }
    }

    #[test]
    fn mirroring_swaps_landmark_sides() {
        let l = FaceLandmarks([
            NormPoint { x: 0.3, y: 0.4 },
            NormPoint { x: 0.7, y: 0.4 },
            NormPoint { x: 0.5, y: 0.6 },
            NormPoint { x: 0.35, y: 0.8 },
            NormPoint { x: 0.65, y: 0.8 },
        ]);
        let m = reorient_landmarks(&l, Orientation::TopLeft, Orientation::TopRight);
        // The subject's left eye stays left of the right eye in the mirrored frame.
        assert!(m.0[0].x < m.0[1].x);
        assert!(m.0[3].x < m.0[4].x);
    }
}
