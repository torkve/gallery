//! Typed decoding of `PhotoTable.transformations` with Shotwell's exact semantics
//! (`Photo.vala`, `ColorTransformation.vala`, `util/KeyValueMap.vala`).
//!
//! Geometry (crop rectangle, red-eye centres) is in the coordinate system of the raw,
//! unrotated backing image. Shotwell renders red-eye → straighten → crop → orientation →
//! colour adjustments.

use crate::cnum::{ascii_strtod, c_atoi, scan_expansion, scan_point};
use crate::keyfile::{KeyFile, KeyFileError, KeyFileGroup};

/// Most red-eye instances read from one photo; Shotwell's tool adds them one click at a
/// time, so real libraries hold a handful.
const MAX_REDEYE_POINTS: i32 = 256;

/// `[crop]`: `left`, `top`, `right`, `bottom` in raw-image pixels (`Photo.get_raw_crop`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// `left`.
    pub left: i32,
    /// `top`.
    pub top: i32,
    /// `right`.
    pub right: i32,
    /// `bottom`.
    pub bottom: i32,
}

/// One red-eye circle (`EditingTools.RedeyeInstance`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedEyeInstance {
    /// `centerN = (x, y)` in raw-image pixels.
    pub center: (i32, i32),
    /// `radiusN` in pixels.
    pub radius: i32,
}

/// `[adjustments]` as `PixelTransformationBundle.load` reads it. Missing keys take
/// Shotwell's defaults (0.0; expansion 0…255).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Adjustments {
    /// `expansion = { low, high }` tone expansion; `(0, 255)` when absent or `-`.
    pub expansion: (i32, i32),
    /// `shadows`.
    pub shadows: f32,
    /// `highlights`.
    pub highlights: f32,
    /// `temperature`.
    pub temperature: f32,
    /// `tint`.
    pub tint: f32,
    /// `saturation`.
    pub saturation: f32,
    /// `exposure`.
    pub exposure: f32,
    /// `contrast`.
    pub contrast: f32,
}

impl Default for Adjustments {
    fn default() -> Self {
        Self {
            expansion: (0, 255),
            shadows: 0.0,
            highlights: 0.0,
            temperature: 0.0,
            tint: 0.0,
            saturation: 0.0,
            exposure: 0.0,
            contrast: 0.0,
        }
    }
}

/// Decoded transformations. Every group, recognised or not, is also kept verbatim in
/// [`Transformations::groups`].
#[derive(Debug, Clone, PartialEq)]
pub struct Transformations {
    /// `[crop]`, when present and complete (Shotwell ignores a crop with any side −1 or
    /// missing).
    pub crop: Option<Crop>,
    /// `[redeye]`, when present and decodable.
    pub redeye: Option<Vec<RedEyeInstance>>,
    /// `[adjustments]`, when present.
    pub adjustments: Option<Adjustments>,
    /// `[straighten] angle` in degrees, when present.
    pub straighten: Option<f64>,
    /// All groups that have at least one key, verbatim, in file order (Shotwell drops
    /// empty groups when it loads the key file).
    pub groups: Vec<KeyFileGroup>,
}

impl Transformations {
    /// Names of groups other than `crop`, `redeye`, `adjustments` and `straighten`.
    pub fn unknown_groups(&self) -> impl Iterator<Item = &str> {
        self.groups
            .iter()
            .map(|g| g.name.as_str())
            .filter(|n| !matches!(*n, "crop" | "redeye" | "adjustments" | "straighten"))
    }
}

/// A non-fatal finding while decoding transformations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransformNote {
    /// A number whose text was not consumed completely; Shotwell (and this decoder) used
    /// the numeric prefix, e.g. `shadows=4,77419` read as `4`.
    PartialNumber {
        /// Group name.
        group: String,
        /// Key.
        key: String,
        /// Original text.
        text: String,
    },
    /// A group that Shotwell would fail on (it asserts) or ignore; the typed field is
    /// `None` but the group stays in `groups`.
    GroupNotDecoded {
        /// Group name.
        group: String,
        /// Why.
        reason: String,
    },
    /// A value with an invalid escape sequence (Shotwell aborts on load); the key is
    /// treated as absent.
    BadValue {
        /// Group name.
        group: String,
        /// Key.
        key: String,
        /// Error.
        reason: String,
    },
    /// A group Shotwell does not know; kept verbatim.
    UnknownGroup(String),
}

/// Parses the key file and decodes the known groups.
///
/// Returns `Ok(None)` for an empty column (Shotwell's "no transformations"), `Err` when the
/// key file itself cannot be parsed (Shotwell aborts in that case), otherwise the decoded
/// transformations and notes about anything lossy.
pub fn decode_transformations(
    text: &str,
) -> Result<Option<(Transformations, Vec<TransformNote>)>, KeyFileError> {
    if text.is_empty() {
        return Ok(None);
    }
    let kf = KeyFile::parse(text)?;
    let groups: Vec<KeyFileGroup> = kf
        .groups
        .into_iter()
        .filter(|g| !g.entries.is_empty())
        .collect();
    if groups.is_empty() {
        return Ok(None);
    }
    let mut notes = Vec::new();
    let mut out = Transformations {
        crop: None,
        redeye: None,
        adjustments: None,
        straighten: None,
        groups: Vec::new(),
    };
    for group in &groups {
        let mut ctx = GroupCtx {
            group,
            notes: &mut notes,
        };
        match group.name.as_str() {
            "crop" => out.crop = ctx.crop(),
            "redeye" => out.redeye = ctx.redeye(),
            "adjustments" => out.adjustments = Some(ctx.adjustments()),
            "straighten" => out.straighten = Some(ctx.double("angle").unwrap_or(0.0)),
            other => notes.push(TransformNote::UnknownGroup(other.to_owned())),
        }
    }
    out.groups = groups;
    Ok(Some((out, notes)))
}

struct GroupCtx<'a> {
    group: &'a KeyFileGroup,
    notes: &'a mut Vec<TransformNote>,
}

impl GroupCtx<'_> {
    fn string(&mut self, key: &str) -> Option<String> {
        match self.group.get_string(key)? {
            Ok(v) => Some(v),
            Err(err) => {
                self.notes.push(TransformNote::BadValue {
                    group: self.group.name.clone(),
                    key: key.to_owned(),
                    reason: err.to_string(),
                });
                None
            }
        }
    }

    fn partial(&mut self, key: &str, text: &str) {
        self.notes.push(TransformNote::PartialNumber {
            group: self.group.name.clone(),
            key: key.to_owned(),
            text: text.to_owned(),
        });
    }

    /// `KeyValueMap.get_int` (`atoi`).
    fn int(&mut self, key: &str) -> Option<i32> {
        let text = self.string(key)?;
        let parsed = c_atoi(&text);
        if !parsed.is_complete(&text) {
            self.partial(key, &text);
        }
        Some(parsed.value)
    }

    /// `KeyValueMap.get_double` (`g_ascii_strtod`).
    fn double(&mut self, key: &str) -> Option<f64> {
        let text = self.string(key)?;
        let parsed = ascii_strtod(&text);
        if !parsed.is_complete(&text) {
            self.partial(key, &text);
        }
        Some(parsed.value)
    }

    /// `KeyValueMap.get_float`: `(float) double.parse(value)`. The narrowing is exactly
    /// Shotwell's cast.
    #[allow(clippy::cast_possible_truncation)]
    fn float(&mut self, key: &str) -> Option<f32> {
        self.double(key).map(|v| v as f32)
    }

    fn not_decoded(&mut self, reason: String) {
        self.notes.push(TransformNote::GroupNotDecoded {
            group: self.group.name.clone(),
            reason,
        });
    }

    fn crop(&mut self) -> Option<Crop> {
        let left = self.int("left").unwrap_or(-1);
        let top = self.int("top").unwrap_or(-1);
        let right = self.int("right").unwrap_or(-1);
        let bottom = self.int("bottom").unwrap_or(-1);
        if [left, top, right, bottom].contains(&-1) {
            self.not_decoded(format!(
                "crop has a missing or -1 side ({left}, {top}, {right}, {bottom}); Shotwell ignores it"
            ));
            return None;
        }
        Some(Crop {
            left,
            top,
            right,
            bottom,
        })
    }

    fn redeye(&mut self) -> Option<Vec<RedEyeInstance>> {
        let num_points = self.int("num_points").unwrap_or(-1);
        if num_points <= 0 {
            self.not_decoded(format!("num_points is {num_points}"));
            return None;
        }
        if num_points > MAX_REDEYE_POINTS {
            // The count comes straight from the database and every instance costs two
            // key lookups, so an absurd value must not be iterated.
            self.not_decoded(format!(
                "num_points is {num_points}, more than the {MAX_REDEYE_POINTS} red-eye instances read"
            ));
            return None;
        }
        let mut points = Vec::new();
        for i in 0..num_points {
            let center_key = format!("center{i}");
            let radius_key = format!("radius{i}");
            let center = self
                .string(&center_key)
                .and_then(|text| scan_point(&text))
                .unwrap_or((-1, -1));
            let radius = self.int(&radius_key).unwrap_or(-1);
            if center.0 == -1 || center.1 == -1 || radius == -1 {
                self.not_decoded(format!(
                    "red-eye instance {i} is missing or invalid (center {center:?}, radius {radius})"
                ));
                return None;
            }
            points.push(RedEyeInstance { center, radius });
        }
        Some(points)
    }

    fn adjustments(&mut self) -> Adjustments {
        let mut adj = Adjustments::default();
        if let Some(text) = self.string("expansion")
            && text != "-"
        {
            match scan_expansion(&text) {
                Some(pair) => adj.expansion = pair,
                None => self.not_decoded(format!(
                    "expansion {text:?} is not two integers; using 0..255"
                )),
            }
        }
        let fields: [(&str, &mut f32); 7] = [
            ("shadows", &mut adj.shadows),
            ("highlights", &mut adj.highlights),
            ("temperature", &mut adj.temperature),
            ("tint", &mut adj.tint),
            ("saturation", &mut adj.saturation),
            ("exposure", &mut adj.exposure),
            ("contrast", &mut adj.contrast),
        ];
        for (key, slot) in fields {
            if let Some(v) = self.float(key) {
                *slot = v;
            }
        }
        adj
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(text: &str) -> (Transformations, Vec<TransformNote>) {
        match decode_transformations(text) {
            Ok(Some(v)) => v,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn all_groups() {
        let text = "[crop]\nleft=10\ntop=20\nright=1010\nbottom=820\n\n\
                    [redeye]\nnum_points=2\ncenter0=(1735, 1201)\nradius0=12\ncenter1=(1800, 1190)\nradius1=11\n\n\
                    [adjustments]\nexpansion={ 0, 225 }\nshadows=4,77419\nhighlights=-10.5\n\
                    temperature=1.25\ntint=0\nsaturation=-3\nexposure=0.5\ncontrast=2\n\n\
                    [straighten]\nangle=-2.75\n\n[future]\nthing=1\n";
        let (t, notes) = decode(text);
        assert_eq!(
            t.crop,
            Some(Crop {
                left: 10,
                top: 20,
                right: 1010,
                bottom: 820
            })
        );
        assert_eq!(
            t.redeye,
            Some(vec![
                RedEyeInstance {
                    center: (1735, 1201),
                    radius: 12
                },
                RedEyeInstance {
                    center: (1800, 1190),
                    radius: 11
                }
            ])
        );
        let adj = t.adjustments.unwrap_or_default();
        assert_eq!(adj.expansion, (0, 225));
        assert_eq!(adj.shadows, 4.0);
        assert_eq!(adj.highlights, -10.5);
        assert_eq!(adj.temperature, 1.25);
        assert_eq!(adj.saturation, -3.0);
        assert_eq!(adj.contrast, 2.0);
        assert_eq!(t.straighten, Some(-2.75));
        assert_eq!(t.unknown_groups().collect::<Vec<_>>(), vec!["future"]);
        assert_eq!(t.groups.len(), 5);
        assert!(notes.contains(&TransformNote::PartialNumber {
            group: "adjustments".into(),
            key: "shadows".into(),
            text: "4,77419".into()
        }));
        assert!(notes.contains(&TransformNote::UnknownGroup("future".into())));
        assert_eq!(notes.len(), 2);
    }

    #[test]
    fn defaults_and_shotwell_failures() {
        let (t, notes) = decode("[adjustments]\nexposure=1\n[straighten]\nother=1\n");
        assert_eq!(
            t.adjustments,
            Some(Adjustments {
                exposure: 1.0,
                ..Adjustments::default()
            })
        );
        assert_eq!(t.straighten, Some(0.0));
        assert!(notes.is_empty());

        let (t, notes) = decode("[crop]\nleft=1\ntop=2\nright=3\n[redeye]\nnum_points=0\n");
        assert_eq!(t.crop, None);
        assert_eq!(t.redeye, None);
        assert_eq!(notes.len(), 2);

        let (t, _) = decode("[redeye]\nnum_points=1\ncenter0=(1 , 2)\nradius0=3\n");
        assert_eq!(t.redeye, None);

        let (t, notes) = decode("[adjustments]\nexpansion=-\ntint=bad\\q\n");
        assert_eq!(t.adjustments, Some(Adjustments::default()));
        assert!(matches!(
            notes.first(),
            Some(TransformNote::BadValue { .. })
        ));
    }

    #[test]
    fn more_red_eye_instances_than_the_limit_are_refused() {
        let group = |claimed: i32, present: i32| {
            let mut text = format!("[redeye]\nnum_points={claimed}\n");
            for i in 0..present {
                text.push_str(&format!("center{i}=(1, 2)\nradius{i}=3\n"));
            }
            text
        };
        let refused = |text: &str| {
            let (t, notes) = decode(text);
            assert!(t.redeye.is_none());
            assert!(
                matches!(notes.as_slice(), [TransformNote::GroupNotDecoded { reason, .. }]
                    if reason.contains("more than")),
                "{notes:?}"
            );
        };
        // One over the limit with every instance present: without the limit this decodes.
        refused(&group(MAX_REDEYE_POINTS + 1, MAX_REDEYE_POINTS + 1));
        // A count far beyond what the group holds is refused for the same reason, before
        // any instance is looked up.
        refused(&group(2_000_000_000, 4));
        // The limit itself is still read.
        let (t, notes) = decode(&group(MAX_REDEYE_POINTS, MAX_REDEYE_POINTS));
        assert_eq!(t.redeye.map(|v| v.len()), Some(MAX_REDEYE_POINTS as usize));
        assert!(notes.is_empty());
    }

    #[test]
    fn empty_and_invalid() {
        assert!(matches!(decode_transformations(""), Ok(None)));
        assert!(matches!(decode_transformations("[crop]\n"), Ok(None)));
        assert!(decode_transformations("garbage").is_err());
    }
}
