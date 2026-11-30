//! Shotwell face geometry and its conversion into the oriented image space.
//!
//! `FaceLocationTable.geometry` is `Rectangle;cx;cy;half_w;half_h` (`FaceShape.vala`),
//! every number a fraction of the *raw* image: the pixels of the current backing file
//! before orientation, crop or straighten are applied. Shotwell writes the numbers with
//! `g_ascii_dtostr` and reads them with `double.parse` (= `g_ascii_strtod`).

use crate::cnum::ascii_strtod;
use crate::model::Orientation;

/// A face rectangle in Shotwell's raw-image space (fractions of the unrotated, uncropped
/// image; centre plus half extents).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceRect {
    /// Centre x as a fraction of the raw width.
    pub center_x: f64,
    /// Centre y as a fraction of the raw height.
    pub center_y: f64,
    /// Half the width as a fraction of the raw width.
    pub half_width: f64,
    /// Half the height as a fraction of the raw height.
    pub half_height: f64,
}

/// An axis-aligned box normalised to an image (fractions of its width and height).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedBox {
    /// Left edge.
    pub left: f64,
    /// Top edge.
    pub top: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

/// Why a geometry string could not be decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GeometryError {
    /// The shape type is not `Rectangle` (Shotwell asserts on anything else).
    #[error("unsupported face shape {0:?}")]
    UnknownShape(String),
    /// Fewer than four numbers after the shape type.
    #[error("face geometry has {0} fields, expected 5")]
    TooFewFields(usize),
    /// A number is not finite or a half extent is negative.
    #[error("face geometry field {index} is invalid: {text:?}")]
    InvalidNumber {
        /// 1-based field index.
        index: usize,
        /// Field text.
        text: String,
    },
}

/// Result of [`parse_geometry`]: the rectangle and the fields that `g_ascii_strtod` did not
/// consume completely (Shotwell silently uses their numeric prefix).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedGeometry {
    /// The rectangle.
    pub rect: FaceRect,
    /// Texts of fields that were parsed only partially (e.g. a locale comma).
    pub partial_fields: Vec<String>,
}

/// Decodes `Rectangle;cx;cy;half_w;half_h`. Extra fields are ignored, as in Shotwell.
pub fn parse_geometry(text: &str) -> Result<ParsedGeometry, GeometryError> {
    let fields: Vec<&str> = text.split(';').collect();
    let shape = fields.first().copied().unwrap_or_default();
    if shape != "Rectangle" {
        return Err(GeometryError::UnknownShape(shape.to_owned()));
    }
    if fields.len() < 5 {
        return Err(GeometryError::TooFewFields(fields.len()));
    }
    let mut values = [0.0f64; 4];
    let mut partial_fields = Vec::new();
    for (i, slot) in values.iter_mut().enumerate() {
        let field = fields.get(i + 1).copied().unwrap_or_default();
        let parsed = ascii_strtod(field);
        let ok = parsed.value.is_finite() && (i < 2 || parsed.value >= 0.0);
        if !ok {
            return Err(GeometryError::InvalidNumber {
                index: i + 1,
                text: field.to_owned(),
            });
        }
        if !parsed.is_complete(field) {
            partial_fields.push(field.to_owned());
        }
        *slot = parsed.value;
    }
    let [center_x, center_y, half_width, half_height] = values;
    Ok(ParsedGeometry {
        rect: FaceRect {
            center_x,
            center_y,
            half_width,
            half_height,
        },
        partial_fields,
    })
}

/// Maps a point given as fractions of the raw image into fractions of the image displayed
/// with `orientation` — the continuous form of Shotwell's `Orientation.rotate_point`.
pub fn orient_point(orientation: Orientation, x: f64, y: f64) -> (f64, f64) {
    match orientation {
        Orientation::TopLeft => (x, y),
        Orientation::TopRight => (1.0 - x, y),
        Orientation::BottomRight => (1.0 - x, 1.0 - y),
        Orientation::BottomLeft => (x, 1.0 - y),
        Orientation::LeftTop => (y, x),
        Orientation::RightTop => (1.0 - y, x),
        Orientation::RightBottom => (1.0 - y, 1.0 - x),
        Orientation::LeftBottom => (y, 1.0 - x),
    }
}

impl FaceRect {
    /// The rectangle as a box in raw-image fractions.
    pub fn raw_box(&self) -> NormalizedBox {
        NormalizedBox {
            left: self.center_x - self.half_width,
            top: self.center_y - self.half_height,
            width: 2.0 * self.half_width,
            height: 2.0 * self.half_height,
        }
    }

    /// Converts the rectangle into a box normalised to the image as displayed with
    /// `orientation` (uncropped). Pass the photo's *current* `PhotoTable.orientation`,
    /// which is what Shotwell derotates with when it stores the geometry. The result is not
    /// clamped; see [`NormalizedBox::clamped`].
    pub fn to_oriented(&self, orientation: Orientation) -> NormalizedBox {
        let (cx, cy) = orient_point(orientation, self.center_x, self.center_y);
        let (hw, hh) = if orientation.swaps_axes() {
            (self.half_height, self.half_width)
        } else {
            (self.half_width, self.half_height)
        };
        NormalizedBox {
            left: cx - hw,
            top: cy - hh,
            width: 2.0 * hw,
            height: 2.0 * hh,
        }
    }
}

impl NormalizedBox {
    /// Intersects the box with the unit square; `None` if nothing (no area) remains.
    pub fn clamped(&self) -> Option<NormalizedBox> {
        let left = self.left.clamp(0.0, 1.0);
        let top = self.top.clamp(0.0, 1.0);
        let right = (self.left + self.width).clamp(0.0, 1.0);
        let bottom = (self.top + self.height).clamp(0.0, 1.0);
        (right > left && bottom > top).then_some(NormalizedBox {
            left,
            top,
            width: right - left,
            height: bottom - top,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    fn assert_box(actual: NormalizedBox, expected: (f64, f64, f64, f64), eps: f64) {
        let (l, t, w, h) = expected;
        assert!(
            close(actual.left, l, eps)
                && close(actual.top, t, eps)
                && close(actual.width, w, eps)
                && close(actual.height, h, eps),
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn parses_geometry() {
        let g = parse_geometry("Rectangle;0.25;0.5;0.1;0.2");
        assert_eq!(
            g,
            Ok(ParsedGeometry {
                rect: FaceRect {
                    center_x: 0.25,
                    center_y: 0.5,
                    half_width: 0.1,
                    half_height: 0.2
                },
                partial_fields: vec![]
            })
        );
        let g = parse_geometry("Rectangle;0,25;0.5;0.1;0.2;extra");
        assert_eq!(
            g.map(|g| (g.rect.center_x, g.partial_fields)),
            Ok((0.0, vec!["0,25".to_owned()]))
        );
        assert!(matches!(
            parse_geometry("Circle;1;2;3"),
            Err(GeometryError::UnknownShape(_))
        ));
        assert!(matches!(
            parse_geometry("Rectangle;1;2;3"),
            Err(GeometryError::TooFewFields(4))
        ));
        assert!(matches!(
            parse_geometry("Rectangle;nan;0;0.1;0.1"),
            Err(GeometryError::InvalidNumber { index: 1, .. })
        ));
        assert!(matches!(
            parse_geometry("Rectangle;0;0;-0.1;0.1"),
            Err(GeometryError::InvalidNumber { index: 3, .. })
        ));
    }

    /// Hand-computed expectations for a face in the upper-left area of a raw image:
    /// raw box left 0.1, top 0.2, width 0.2, height 0.4.
    #[test]
    fn all_orientations_by_hand() {
        let rect = FaceRect {
            center_x: 0.2,
            center_y: 0.4,
            half_width: 0.1,
            half_height: 0.2,
        };
        let expected = [
            (Orientation::TopLeft, (0.1, 0.2, 0.2, 0.4)),
            (Orientation::TopRight, (0.7, 0.2, 0.2, 0.4)),
            (Orientation::BottomRight, (0.7, 0.4, 0.2, 0.4)),
            (Orientation::BottomLeft, (0.1, 0.4, 0.2, 0.4)),
            (Orientation::LeftTop, (0.2, 0.1, 0.4, 0.2)),
            (Orientation::RightTop, (0.4, 0.1, 0.4, 0.2)),
            (Orientation::RightBottom, (0.4, 0.7, 0.4, 0.2)),
            (Orientation::LeftBottom, (0.2, 0.7, 0.4, 0.2)),
        ];
        for (orientation, exp) in expected {
            assert_box(rect.to_oriented(orientation), exp, 1e-12);
        }
    }

    /// Shotwell's discrete `Orientation.rotate_point` (Orientation.vala:297), verbatim.
    fn shotwell_rotate_point(o: Orientation, w: i64, h: i64, x: i64, y: i64) -> (i64, i64) {
        match o {
            Orientation::TopLeft => (x, y),
            Orientation::TopRight => (w - x - 1, y),
            Orientation::BottomRight => (w - x - 1, h - y - 1),
            Orientation::BottomLeft => (x, h - y - 1),
            Orientation::LeftTop => (y, x),
            Orientation::RightTop => (h - y - 1, x),
            Orientation::RightBottom => (h - y - 1, w - x - 1),
            Orientation::LeftBottom => (y, w - x - 1),
        }
    }

    /// Independent check: rasterise the face on a raw pixel grid, rotate every pixel with
    /// Shotwell's own point mapping, take the bounding box in the oriented image and compare
    /// it with the continuous conversion.
    #[test]
    fn all_orientations_match_shotwell_pixel_mapping() {
        let (w, h) = (600i64, 400i64);
        let rect = FaceRect {
            center_x: 0.3,
            center_y: 0.6,
            half_width: 0.05,
            half_height: 0.125,
        };
        let raw = rect.raw_box();
        // Pixel indices covered by the raw box.
        let px0 = (raw.left * 600.0).round() as i64;
        let px1 = ((raw.left + raw.width) * 600.0).round() as i64;
        let py0 = (raw.top * 400.0).round() as i64;
        let py1 = ((raw.top + raw.height) * 400.0).round() as i64;
        for o in Orientation::ALL {
            let (ow, oh) = if o.swaps_axes() { (h, w) } else { (w, h) };
            let (mut min_x, mut min_y, mut max_x, mut max_y) =
                (i64::MAX, i64::MAX, i64::MIN, i64::MIN);
            for x in px0..px1 {
                for y in py0..py1 {
                    let (rx, ry) = shotwell_rotate_point(o, w, h, x, y);
                    assert!((0..ow).contains(&rx) && (0..oh).contains(&ry));
                    min_x = min_x.min(rx);
                    max_x = max_x.max(rx);
                    min_y = min_y.min(ry);
                    max_y = max_y.max(ry);
                }
            }
            let ow_f = ow as f64;
            let oh_f = oh as f64;
            let reference = (
                min_x as f64 / ow_f,
                min_y as f64 / oh_f,
                (max_x + 1 - min_x) as f64 / ow_f,
                (max_y + 1 - min_y) as f64 / oh_f,
            );
            assert_box(rect.to_oriented(o), reference, 1e-9);
        }
    }

    #[test]
    fn clamping() {
        let b = NormalizedBox {
            left: -0.1,
            top: 0.5,
            width: 0.3,
            height: 0.7,
        };
        assert_box(b.clamped().unwrap_or(b), (0.0, 0.5, 0.2, 0.5), 1e-12);
        let outside = NormalizedBox {
            left: 1.2,
            top: 0.0,
            width: 0.1,
            height: 0.1,
        };
        assert_eq!(outside.clamped(), None);
    }
}
