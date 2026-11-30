//! Non-destructive edit state (`media.edits_json`, DESIGN.md §4.3).
//!
//! The document carries exactly Shotwell's operation set. Rendering applies the
//! operations in a fixed order — red-eye → straighten → crop → orientation → colour
//! adjustments — so the document is a set of optional operations rather than a list.
//!
//! Geometry (red-eye points, crop) is expressed in **pixels of the unrotated master**
//! (Shotwell's "raw" coordinate system) and the document records those master
//! dimensions in [`Edits::basis`]; a renderer working from a source of a different
//! resolution (e.g. an embedded RAW preview) scales by `source / basis`.
//!
//! The JSON is stored verbatim in the database, so unknown fields are rejected and
//! [`Edits::version`] must equal [`EDITS_VERSION`].

use serde::{Deserialize, Serialize};

use schemars::JsonSchema;

use crate::media::Orientation;

/// The only document version this build reads and writes.
pub const EDITS_VERSION: u32 = 1;

/// Edit state of one media item. `Edits::default()` (no operations) is equivalent to
/// "no edits" and is stored as `NULL`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Edits {
    /// Document version, always [`EDITS_VERSION`].
    pub version: u32,
    /// Unrotated master dimensions the geometry refers to. Required when `redeye`
    /// or `crop` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<Dimensions>,
    /// Red-eye corrections, applied first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub redeye: Vec<RedEye>,
    /// Straighten angle in degrees, positive = clockwise (Shotwell `straighten.angle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub straighten_deg: Option<f64>,
    /// Crop in unrotated master pixels. When `straighten_deg` is non-zero the crop
    /// refers to the straightened canvas, as in Shotwell: the master rotated about its
    /// centre onto its bounding box, `round(w·cos|θ| + h·sin|θ|)` ×
    /// `round(h·cos|θ| + w·sin|θ|)` for a `basis` of `w × h`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crop: Option<CropBox>,
    /// Display orientation replacing the file's own EXIF orientation; `None` keeps
    /// the file's orientation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<Orientation>,
    /// Colour adjustments, applied last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjustments: Option<Adjustments>,
}

impl Default for Edits {
    fn default() -> Self {
        Self {
            version: EDITS_VERSION,
            basis: None,
            redeye: Vec::new(),
            straighten_deg: None,
            crop: None,
            orientation: None,
            adjustments: None,
        }
    }
}

/// Width and height in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dimensions {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Dimensions {
    /// The canvas Shotwell's straighten renders onto (`rotate_arb` in
    /// `util/image.vala`): the bounding box of these dimensions rotated by `angle_deg`,
    /// each side rounded to whole pixels. A zero or non-finite angle returns `self`.
    pub fn straightened(self, angle_deg: f64) -> Dimensions {
        if angle_deg == 0.0 || !angle_deg.is_finite() {
            return self;
        }
        // compute_arb_rotated_size: w·cos + h·sin of |angle|. Shotwell only passes
        // |angle| ≤ 45°; |sin| and |cos| keep the bounding box right for any angle.
        let a = angle_deg * (std::f64::consts::PI / 180.0);
        let (w, h) = (f64::from(self.width), f64::from(self.height));
        let (s, c) = (a.sin().abs(), a.cos().abs());
        let side = |v: f64| {
            let r = v.round();
            if r >= f64::from(u32::MAX) {
                u32::MAX
            } else if r > 0.0 {
                r as u32
            } else {
                0
            }
        };
        Dimensions {
            width: side(w * c + h * s),
            height: side(h * c + w * s),
        }
    }
}

/// A red-eye correction circle (Shotwell `redeye.center<i>` / `radius<i>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RedEye {
    /// Centre x in unrotated master pixels.
    pub x: i32,
    /// Centre y in unrotated master pixels.
    pub y: i32,
    /// Radius in pixels.
    pub radius: u32,
}

/// Crop rectangle with **inclusive** bounds, like Shotwell's `Box`
/// (width = `right - left + 1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CropBox {
    /// Leftmost kept column.
    pub left: u32,
    /// Topmost kept row.
    pub top: u32,
    /// Rightmost kept column (inclusive).
    pub right: u32,
    /// Bottom kept row (inclusive).
    pub bottom: u32,
}

/// Colour adjustments (Shotwell `PixelTransformationBundle`). Ranges are Shotwell's
/// slider ranges; `0` is identity for every slider.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Adjustments {
    /// −16…16.
    #[serde(default)]
    pub exposure: f32,
    /// −16…16.
    #[serde(default)]
    pub contrast: f32,
    /// −16…16.
    #[serde(default)]
    pub saturation: f32,
    /// −16…16.
    #[serde(default)]
    pub tint: f32,
    /// −16…16.
    #[serde(default)]
    pub temperature: f32,
    /// 0…32.
    #[serde(default)]
    pub shadows: f32,
    /// −32…0.
    #[serde(default)]
    pub highlights: f32,
    /// Tone expansion (levels); identity is `{black: 0, white: 255}`.
    #[serde(default)]
    pub expansion: ToneExpansion,
}

impl Default for Adjustments {
    fn default() -> Self {
        Self {
            exposure: 0.0,
            contrast: 0.0,
            saturation: 0.0,
            tint: 0.0,
            temperature: 0.0,
            shadows: 0.0,
            highlights: 0.0,
            expansion: ToneExpansion::default(),
        }
    }
}

/// Tone expansion black and white points (Shotwell `expansion = { low, high }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToneExpansion {
    /// Input level mapped to black, 0…254.
    pub black: u8,
    /// Input level mapped to white, 1…255, greater than `black`.
    pub white: u8,
}

impl Default for ToneExpansion {
    fn default() -> Self {
        Self {
            black: 0,
            white: 255,
        }
    }
}

/// Why an [`Edits`] document was rejected.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum EditsError {
    /// `version` is not [`EDITS_VERSION`].
    #[error("unsupported edits version {0}")]
    UnsupportedVersion(u32),
    /// Geometry present without `basis`.
    #[error("redeye/crop require basis dimensions")]
    MissingBasis,
    /// Crop empty or outside the basis (the straightened canvas when straightened).
    #[error("crop {0:?} is empty or outside the basis")]
    BadCrop(CropBox),
    /// A red-eye circle lies outside the basis or has radius 0.
    #[error("redeye {0:?} is outside the basis")]
    BadRedEye(RedEye),
    /// Straighten angle not finite or beyond ±45°.
    #[error("straighten angle {0} is out of range")]
    BadStraighten(f64),
    /// A colour slider is out of range or not finite.
    #[error("adjustment {name} = {value} is out of range")]
    BadAdjustment {
        /// Field name.
        name: &'static str,
        /// Offending value.
        value: f32,
    },
}

impl Edits {
    /// Whether the document has no operations (equivalent to no edits).
    pub fn is_identity(&self) -> bool {
        self.redeye.is_empty()
            && self.straighten_deg.is_none_or(|a| a == 0.0)
            && self.crop.is_none()
            && self.orientation.is_none()
            && self.adjustments.is_none_or(|a| a == Adjustments::default())
    }

    /// Checks version, ranges and that geometry lies within `basis`.
    pub fn validate(&self) -> Result<(), EditsError> {
        if self.version != EDITS_VERSION {
            return Err(EditsError::UnsupportedVersion(self.version));
        }
        let needs_basis = !self.redeye.is_empty() || self.crop.is_some();
        let basis = match (self.basis, needs_basis) {
            (None, true) => return Err(EditsError::MissingBasis),
            (b, _) => b,
        };
        if let (Some(c), Some(b)) = (self.crop, basis) {
            // Shotwell crops after straightening, on the enlarged canvas.
            let space = match self.straighten_deg {
                Some(a) if a.is_finite() && (-45.0..=45.0).contains(&a) => b.straightened(a),
                _ => b,
            };
            if c.left > c.right
                || c.top > c.bottom
                || c.right >= space.width
                || c.bottom >= space.height
            {
                return Err(EditsError::BadCrop(c));
            }
        }
        if let Some(b) = basis {
            for r in &self.redeye {
                let inside = r.x >= 0
                    && r.y >= 0
                    && (r.x as u32) < b.width
                    && (r.y as u32) < b.height
                    && r.radius > 0;
                if !inside {
                    return Err(EditsError::BadRedEye(*r));
                }
            }
        }
        if let Some(a) = self.straighten_deg
            && !(a.is_finite() && (-45.0..=45.0).contains(&a))
        {
            return Err(EditsError::BadStraighten(a));
        }
        if let Some(adj) = &self.adjustments {
            let sliders: [(&'static str, f32, f32, f32); 7] = [
                ("exposure", adj.exposure, -16.0, 16.0),
                ("contrast", adj.contrast, -16.0, 16.0),
                ("saturation", adj.saturation, -16.0, 16.0),
                ("tint", adj.tint, -16.0, 16.0),
                ("temperature", adj.temperature, -16.0, 16.0),
                ("shadows", adj.shadows, 0.0, 32.0),
                ("highlights", adj.highlights, -32.0, 0.0),
            ];
            for (name, value, lo, hi) in sliders {
                if !(value.is_finite() && (lo..=hi).contains(&value)) {
                    return Err(EditsError::BadAdjustment { name, value });
                }
            }
            if adj.expansion.black >= adj.expansion.white {
                return Err(EditsError::BadAdjustment {
                    name: "expansion",
                    value: f32::from(adj.expansion.black),
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full() -> Edits {
        Edits {
            version: EDITS_VERSION,
            basis: Some(Dimensions {
                width: 6000,
                height: 4000,
            }),
            redeye: vec![RedEye {
                x: 2100,
                y: 1300,
                radius: 18,
            }],
            straighten_deg: Some(-2.5),
            crop: Some(CropBox {
                left: 100,
                top: 50,
                right: 5899,
                bottom: 3949,
            }),
            orientation: Some(Orientation::RightTop),
            adjustments: Some(Adjustments {
                exposure: 1.5,
                shadows: 4.0,
                highlights: -3.0,
                expansion: ToneExpansion {
                    black: 6,
                    white: 250,
                },
                ..Adjustments::default()
            }),
        }
    }

    #[test]
    fn round_trip_and_validate() {
        let e = full();
        e.validate().unwrap();
        let json = serde_json::to_string(&e).unwrap();
        let back: Edits = serde_json::from_str(&json).unwrap();
        assert_eq!(back, e);
        assert!(!e.is_identity());
    }

    #[test]
    fn straightened_crop_lives_on_the_enlarged_canvas() {
        let b = Dimensions {
            width: 1000,
            height: 1000,
        };
        // 1000·cos 15° + 1000·sin 15° = 1224.74 → 1225.
        assert_eq!(
            b.straightened(15.0),
            Dimensions {
                width: 1225,
                height: 1225
            }
        );
        assert_eq!(b.straightened(-15.0), b.straightened(15.0));
        assert_eq!(b.straightened(0.0), b);
        // Any angle gives the bounding box, not only Shotwell's ±45°.
        let r = Dimensions {
            width: 100,
            height: 50,
        };
        assert_eq!(r.straightened(180.0), r);
        assert_eq!(r.straightened(-180.0), r);
        let quarter = Dimensions {
            width: 50,
            height: 100,
        };
        assert_eq!(r.straightened(90.0), quarter);
        assert_eq!(r.straightened(270.0), quarter);
        assert_eq!(r.straightened(135.0), r.straightened(45.0));
        assert_eq!(r.straightened(-135.0), r.straightened(45.0));
        assert_eq!(b.straightened(f64::NAN), b);
        // What Shotwell's straighten tool stores at 15° on a square: right > basis.
        let mut e = Edits {
            basis: Some(b),
            straighten_deg: Some(15.0),
            crop: Some(CropBox {
                left: 204,
                top: 204,
                right: 1019,
                bottom: 1019,
            }),
            ..Edits::default()
        };
        e.validate().unwrap();
        e.crop = Some(CropBox {
            left: 0,
            top: 0,
            right: 1225,
            bottom: 10,
        });
        assert!(matches!(e.validate(), Err(EditsError::BadCrop(_))));
        e.straighten_deg = None;
        e.crop = Some(CropBox {
            left: 204,
            top: 204,
            right: 1019,
            bottom: 1019,
        });
        assert!(matches!(e.validate(), Err(EditsError::BadCrop(_))));
    }

    #[test]
    fn default_is_identity_and_compact() {
        let e = Edits::default();
        assert!(e.is_identity());
        assert_eq!(serde_json::to_string(&e).unwrap(), r#"{"version":1}"#);
    }

    #[test]
    fn rejects_unknown_fields_and_bad_values() {
        assert!(serde_json::from_str::<Edits>(r#"{"version":1,"sharpen":3}"#).is_err());
        let mut e = full();
        e.basis = None;
        assert_eq!(e.validate(), Err(EditsError::MissingBasis));
        let mut e = full();
        e.crop = Some(CropBox {
            left: 0,
            top: 0,
            // Beyond the straightened canvas (6169 × 4257 at −2.5°).
            right: 6169,
            bottom: 10,
        });
        assert!(matches!(e.validate(), Err(EditsError::BadCrop(_))));
        let mut e = full();
        e.version = 2;
        assert_eq!(e.validate(), Err(EditsError::UnsupportedVersion(2)));
        let mut e = full();
        e.adjustments = Some(Adjustments {
            shadows: -1.0,
            ..Adjustments::default()
        });
        assert!(matches!(
            e.validate(),
            Err(EditsError::BadAdjustment {
                name: "shadows",
                ..
            })
        ));
    }
}
