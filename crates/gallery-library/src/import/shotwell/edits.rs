//! Shotwell `transformations` + orientation → [`gallery_types::Edits`].
//!
//! Geometry is copied 1:1 (both systems use pixels of the unrotated backing image and
//! inclusive crop bounds); `basis` records the dimensions of the photo's current backing
//! file (externally edited copy, RAW development or master), which is the image Shotwell
//! applied the geometry to. Values outside the gallery's validated ranges are clamped or
//! dropped, and every such change is returned as a note.

use gallery_types::edits::{
    Adjustments, CropBox, Dimensions, EDITS_VERSION, Edits, RedEye, ToneExpansion,
};
use gallery_types::media::Orientation;
use shotwell_import::Transformations;

/// Inputs of one conversion.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EditInput<'a> {
    /// Decoded `transformations`, if any.
    pub transformations: Option<&'a Transformations>,
    /// `PhotoTable.orientation` (current, including user rotations).
    pub orientation: shotwell_import::Orientation,
    /// The master's `original_orientation` (stored as `media.orientation`).
    pub master_orientation: shotwell_import::Orientation,
    /// `original_orientation` of the current backing file when it is not the master.
    pub backing_orientation: Option<shotwell_import::Orientation>,
    /// Width × height of the current backing file.
    pub basis: Option<(i64, i64)>,
}

/// Converts the orientation enum (same EXIF numbering on both sides).
pub(crate) fn orientation(o: shotwell_import::Orientation) -> Orientation {
    Orientation::try_from(o.exif()).unwrap_or_default()
}

/// Builds the edit document; `None` when it would be the identity. Lossy changes are
/// appended to `notes`.
pub(crate) fn convert(input: EditInput<'_>, notes: &mut Vec<String>) -> Option<Edits> {
    let mut e = Edits {
        version: EDITS_VERSION,
        ..Edits::default()
    };
    let basis = input.basis.and_then(|(w, h)| {
        Some(Dimensions {
            width: u32::try_from(w).ok().filter(|v| *v > 0)?,
            height: u32::try_from(h).ok().filter(|v| *v > 0)?,
        })
    });
    let backing_differs = input
        .backing_orientation
        .is_some_and(|o| o != input.master_orientation);
    if input.orientation != input.master_orientation || backing_differs {
        e.orientation = Some(orientation(input.orientation));
    }
    if let Some(t) = input.transformations {
        if let Some(angle) = t.straighten {
            if !angle.is_finite() {
                notes.push(format!("straighten angle {angle} is not a number; dropped"));
            } else if angle != 0.0 {
                let clamped = angle.clamp(-45.0, 45.0);
                if clamped != angle {
                    notes.push(format!("straighten angle {angle} clamped to {clamped}"));
                }
                e.straighten_deg = Some(clamped);
            }
        }
        if let Some(points) = &t.redeye {
            match basis {
                None => notes.push(format!(
                    "{} red-eye point(s) dropped: dimensions of the current file unknown",
                    points.len()
                )),
                Some(b) => {
                    for p in points {
                        let r = RedEye {
                            x: p.center.0,
                            y: p.center.1,
                            radius: u32::try_from(p.radius).unwrap_or(0),
                        };
                        let inside = r.radius > 0
                            && u32::try_from(r.x).is_ok_and(|x| x < b.width)
                            && u32::try_from(r.y).is_ok_and(|y| y < b.height);
                        if inside {
                            e.redeye.push(r);
                        } else {
                            notes.push(format!(
                                "red-eye point ({}, {}) radius {} outside the {}×{} image; dropped",
                                p.center.0, p.center.1, p.radius, b.width, b.height
                            ));
                        }
                    }
                }
            }
        }
        if let Some(c) = t.crop {
            match basis {
                None => {
                    notes.push("crop dropped: dimensions of the current file unknown".to_owned())
                }
                Some(b) => {
                    let space = match e.straighten_deg {
                        Some(a) => b.straightened(a),
                        None => b,
                    };
                    match clamp_crop(c, space) {
                        Some((cb, exact)) => {
                            if !exact {
                                notes.push(format!(
                                    "crop ({}, {}, {}, {}) clamped to the {}×{} canvas",
                                    c.left, c.top, c.right, c.bottom, space.width, space.height
                                ));
                            }
                            e.crop = Some(cb);
                        }
                        None => notes.push(format!(
                            "crop ({}, {}, {}, {}) is empty or outside the {}×{} canvas; dropped",
                            c.left, c.top, c.right, c.bottom, space.width, space.height
                        )),
                    }
                }
            }
        }
        if let Some(a) = t.adjustments {
            let adj = adjustments(&a, notes);
            if adj != Adjustments::default() {
                e.adjustments = Some(adj);
            }
        }
        for g in t.unknown_groups() {
            notes.push(format!("unknown transformation group [{g}] not imported"));
        }
    }
    if !e.redeye.is_empty() || e.crop.is_some() {
        e.basis = basis;
    }
    if let Err(err) = e.validate() {
        notes.push(format!("edits could not be validated ({err}); dropped"));
        return None;
    }
    (!e.is_identity()).then_some(e)
}

/// Clamps a Shotwell crop into `space`; the flag says whether it was already inside.
fn clamp_crop(c: shotwell_import::Crop, space: Dimensions) -> Option<(CropBox, bool)> {
    if space.width == 0 || space.height == 0 {
        return None;
    }
    let max_x = i64::from(space.width) - 1;
    let max_y = i64::from(space.height) - 1;
    let (l, t, r, b) = (
        i64::from(c.left),
        i64::from(c.top),
        i64::from(c.right),
        i64::from(c.bottom),
    );
    let cl = l.clamp(0, max_x);
    let ct = t.clamp(0, max_y);
    let cr = r.clamp(0, max_x);
    let cb = b.clamp(0, max_y);
    if cl > cr || ct > cb {
        return None;
    }
    let exact = (cl, ct, cr, cb) == (l, t, r, b);
    Some((
        CropBox {
            left: u32::try_from(cl).ok()?,
            top: u32::try_from(ct).ok()?,
            right: u32::try_from(cr).ok()?,
            bottom: u32::try_from(cb).ok()?,
        },
        exact,
    ))
}

fn slider(name: &str, v: f32, lo: f32, hi: f32, notes: &mut Vec<String>) -> f32 {
    if !v.is_finite() {
        notes.push(format!(
            "adjustment {name} = {v} is not a number; reset to 0"
        ));
        return 0.0;
    }
    let c = v.clamp(lo, hi);
    if c != v {
        notes.push(format!("adjustment {name} = {v} clamped to {c}"));
    }
    c
}

fn adjustments(a: &shotwell_import::Adjustments, notes: &mut Vec<String>) -> Adjustments {
    let expansion = {
        let (lo, hi) = a.expansion;
        match (u8::try_from(lo), u8::try_from(hi)) {
            (Ok(black), Ok(white)) if black < white => ToneExpansion { black, white },
            _ => {
                notes.push(format!(
                    "tone expansion {{ {lo}, {hi} }} is invalid; reset to {{ 0, 255 }}"
                ));
                ToneExpansion::default()
            }
        }
    };
    Adjustments {
        exposure: slider("exposure", a.exposure, -16.0, 16.0, notes),
        contrast: slider("contrast", a.contrast, -16.0, 16.0, notes),
        saturation: slider("saturation", a.saturation, -16.0, 16.0, notes),
        tint: slider("tint", a.tint, -16.0, 16.0, notes),
        temperature: slider("temperature", a.temperature, -16.0, 16.0, notes),
        shadows: slider("shadows", a.shadows, 0.0, 32.0, notes),
        highlights: slider("highlights", a.highlights, -32.0, 0.0, notes),
        expansion,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shotwell_import::{Orientation as SwO, decode_transformations};

    fn decode(text: &str) -> Transformations {
        match decode_transformations(text) {
            Ok(Some((t, _))) => t,
            other => panic!("{other:?}"),
        }
    }

    fn input(t: Option<&Transformations>) -> EditInput<'_> {
        EditInput {
            transformations: t,
            orientation: SwO::TopLeft,
            master_orientation: SwO::TopLeft,
            backing_orientation: None,
            basis: Some((4000, 3000)),
        }
    }

    #[test]
    fn identity_is_none() {
        let mut notes = Vec::new();
        assert_eq!(convert(input(None), &mut notes), None);
        let t = decode("[adjustments]\nexposure=0\n[straighten]\nangle=0\n");
        assert_eq!(convert(input(Some(&t)), &mut notes), None);
        assert!(notes.is_empty());
    }

    #[test]
    fn full_document() {
        let t = decode(
            "[adjustments]\ncontrast=1\nexposure=0,5\nexpansion={ 0, 225 }\nhighlights=-4,3\n\
             shadows=4,77\ntemperature=0\ntint=-2\nsaturation=1.5\n\
             [crop]\nbottom=2385\nleft=0\nright=3196\ntop=191\n\
             [redeye]\nnum_points=1\ncenter0=(1735, 1201)\nradius0=12\n\
             [straighten]\nangle=2.25\n",
        );
        let mut notes = Vec::new();
        let mut i = input(Some(&t));
        i.orientation = SwO::RightTop;
        let e = convert(i, &mut notes).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        assert_eq!(e.orientation, Some(Orientation::RightTop));
        assert_eq!(e.straighten_deg, Some(2.25));
        assert_eq!(
            e.crop,
            Some(CropBox {
                left: 0,
                top: 191,
                right: 3196,
                bottom: 2385
            })
        );
        assert_eq!(
            e.redeye,
            vec![RedEye {
                x: 1735,
                y: 1201,
                radius: 12
            }]
        );
        assert_eq!(
            e.basis,
            Some(Dimensions {
                width: 4000,
                height: 3000
            })
        );
        let a = e.adjustments.unwrap();
        // g_ascii_strtod semantics: the comma ends the number.
        assert_eq!((a.exposure, a.highlights, a.shadows), (0.0, -4.0, 4.0));
        assert_eq!((a.contrast, a.tint, a.saturation), (1.0, -2.0, 1.5));
        assert_eq!(
            a.expansion,
            ToneExpansion {
                black: 0,
                white: 225
            }
        );
    }

    #[test]
    fn out_of_range_values_are_clamped_or_dropped() {
        let t = decode(
            "[adjustments]\nshadows=-3\nhighlights=5\nexposure=20\nexpansion={ 200, 100 }\n\
             [crop]\nleft=10\ntop=10\nright=5000\nbottom=20\n\
             [redeye]\nnum_points=1\ncenter0=(4500, 10)\nradius0=3\n\
             [straighten]\nangle=60\n[future]\nx=1\n",
        );
        let mut notes = Vec::new();
        let e = convert(input(Some(&t)), &mut notes).unwrap();
        assert_eq!(e.straighten_deg, Some(45.0));
        assert!(e.redeye.is_empty());
        let a = e.adjustments.unwrap();
        assert_eq!((a.shadows, a.highlights, a.exposure), (0.0, 0.0, 16.0));
        assert_eq!(a.expansion, ToneExpansion::default());
        let c = e.crop.unwrap();
        assert_eq!((c.left, c.top, c.bottom), (10, 10, 20));
        assert!(c.right > 3999, "crop lives on the straightened canvas");
        assert_eq!(notes.len(), 8, "{notes:?}");
        e.validate().unwrap();
    }

    #[test]
    fn geometry_without_basis_and_backing_orientation() {
        let t = decode("[crop]\nleft=1\ntop=1\nright=5\nbottom=5\n");
        let mut notes = Vec::new();
        let mut i = input(Some(&t));
        i.basis = None;
        assert_eq!(convert(i, &mut notes), None);
        assert_eq!(notes.len(), 1);
        let mut i = input(None);
        i.backing_orientation = Some(SwO::RightTop);
        let e = convert(i, &mut notes).unwrap();
        assert_eq!(e.orientation, Some(Orientation::TopLeft));
    }
}
