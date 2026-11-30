//! Face geometry and state.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::InvalidValue;

/// Tolerance for rounding when checking that a box lies inside the unit square.
const EPS: f32 = 1e-4;

/// A face rectangle normalised to the **oriented, uncropped** original
/// (DESIGN.md §4.2): `x`, `y` are the top-left corner and `w`, `h` the size, all as
/// fractions 0…1 of the displayed (orientation-applied) image width/height.
///
/// Database: columns `box_x`, `box_y`, `box_w`, `box_h` (`REAL`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FaceBox {
    /// Left edge, fraction of width.
    pub x: f32,
    /// Top edge, fraction of height.
    pub y: f32,
    /// Width, fraction of width.
    pub w: f32,
    /// Height, fraction of height.
    pub h: f32,
}

impl FaceBox {
    /// Checks that the box is non-empty and inside the unit square.
    pub fn validate(&self) -> Result<(), InvalidValue> {
        let finite = [self.x, self.y, self.w, self.h]
            .iter()
            .all(|v| v.is_finite());
        let ok = finite
            && self.x >= 0.0
            && self.y >= 0.0
            && self.w > 0.0
            && self.h > 0.0
            && self.x + self.w <= 1.0 + EPS
            && self.y + self.h <= 1.0 + EPS;
        if ok {
            Ok(())
        } else {
            Err(InvalidValue::new(
                "FaceBox",
                format!("{self:?} is not inside [0,1]²"),
            ))
        }
    }
}

/// A point normalised like [`FaceBox`].
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct NormPoint {
    /// Fraction of width.
    pub x: f32,
    /// Fraction of height.
    pub y: f32,
}

/// The five alignment landmarks (left eye, right eye, nose tip, left and right mouth
/// corner), as produced by the detector. Database: `faces.landmarks_json`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct FaceLandmarks(pub [NormPoint; 5]);

string_enum! {
    /// Recognition state of a face (`faces.state`).
    pub enum FaceState {
        /// Found by the detector, not assigned to a person (`person_id` is NULL).
        Detected => "detected",
        /// Proposed for `person_id` by recognition, awaiting review.
        Suggested => "suggested",
        /// Assigned to `person_id` by a user, by import, or by auto-confirmation.
        Confirmed => "confirmed",
        /// Dismissed by a user (not a face, or a face to ignore).
        Rejected => "rejected",
        /// Box drawn by a user; assigned to `person_id` when set.
        Manual => "manual",
    }
}

string_enum! {
    /// Where a face row came from (`faces.source`).
    pub enum FaceSource {
        /// The face detector.
        Detector => "detector",
        /// Drawn by a user.
        Manual => "manual",
        /// Imported from Shotwell's `FaceLocationTable`.
        Shotwell => "shotwell",
        /// Imported from a macOS Photos library (`gallery apple-people import`).
        Apple => "apple",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn face_box_validation_and_serde() {
        let b = FaceBox {
            x: 0.25,
            y: 0.1,
            w: 0.2,
            h: 0.3,
        };
        b.validate().unwrap();
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<FaceBox>(&json).unwrap(), b);
        assert!(FaceBox { x: 0.9, ..b }.validate().is_err());
        assert!(FaceBox { w: 0.0, ..b }.validate().is_err());
        assert!(FaceBox { x: f32::NAN, ..b }.validate().is_err());
    }

    #[test]
    fn landmarks_are_an_array_of_points() {
        let p = NormPoint { x: 0.5, y: 0.5 };
        let l = FaceLandmarks([p; 5]);
        let v = serde_json::to_value(l).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 5);
        assert_eq!(serde_json::from_value::<FaceLandmarks>(v).unwrap(), l);
    }
}
