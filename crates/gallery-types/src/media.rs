//! Media-level value types.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::InvalidValue;

string_enum! {
    /// Photo or video. One `media` table holds both (DESIGN.md §4.2).
    pub enum MediaKind {
        /// Still image (including RAW and HEIC; a Live Photo is a photo with a
        /// `live_movie` file).
        Photo => "photo",
        /// Video clip.
        Video => "video",
    }
}

string_enum! {
    /// Where an item was imported from, derived from its import roll
    /// (`import_rolls.source`) and its Shotwell id. An uploader's roll wins over a later
    /// Shotwell adoption; a Shotwell id wins over a reconcile roll.
    pub enum MediaOrigin {
        /// Imported from (or adopted by) the Shotwell library.
        Shotwell => "shotwell",
        /// Uploaded by a paired phone.
        Device => "device",
        /// Uploaded in the browser.
        Web => "web",
        /// `gallery import`.
        Cli => "cli",
        /// Found by the filesystem reconcile / watcher.
        Reconcile => "reconcile",
        /// No import record (e.g. a "Duplicate" copy).
        Other => "other",
    }
}

string_enum! {
    /// Role of a file belonging to a media item.
    ///
    /// The master file is described by the `media` row itself; `media_files` stores
    /// only the other roles (the database rejects `master` there). The API lists the
    /// master as a file with role `master`.
    pub enum FileRole {
        /// The primary file the item was imported from (RAW for RAW+JPEG pairs).
        Master => "master",
        /// A developed rendition of a RAW master (Shotwell developer output or the
        /// camera JPEG of a RAW+JPEG pair).
        RawDevelopment => "raw_development",
        /// An externally edited version (Shotwell `_modified` copy, iOS edited rendition).
        Edited => "edited",
        /// The movie half of a Live Photo.
        LiveMovie => "live_movie",
        /// An original kept beside a master that is not the camera original.
        Original => "original",
        /// A sidecar (XMP, AAE…).
        Sidecar => "sidecar",
    }
}

string_enum! {
    /// Container / codec family of a file. Shotwell's `file_format` 0…5 maps to
    /// `jpeg`, `raw`, `png`, `tiff`, `bmp`, `gif`.
    pub enum MediaFormat {
        /// JPEG/JFIF.
        Jpeg => "jpeg",
        /// Camera RAW (NEF, RW2, CR2, ARW, DNG…).
        Raw => "raw",
        /// PNG.
        Png => "png",
        /// TIFF.
        Tiff => "tiff",
        /// BMP.
        Bmp => "bmp",
        /// GIF.
        Gif => "gif",
        /// WebP.
        Webp => "webp",
        /// HEIF/HEIC.
        Heif => "heif",
        /// AVIF.
        Avif => "avif",
        /// MP4 container (`.mp4`, `.m4v`).
        Mp4 => "mp4",
        /// QuickTime.
        Mov => "mov",
        /// AVI.
        Avi => "avi",
        /// AVCHD transport stream (`.mts`, `.m2ts`).
        Mts => "mts",
        /// Matroska.
        Mkv => "mkv",
        /// WebM.
        Webm => "webm",
        /// 3GPP.
        ThreeGp => "3gp",
        /// XMP sidecar.
        Xmp => "xmp",
        /// Apple AAE adjustment sidecar.
        Aae => "aae",
        /// Recognised by the importer but not one of the above.
        Other => "other",
    }
}

string_enum! {
    /// Which rendition of a RAW photo is shown (Shotwell's `RawDeveloper`).
    pub enum RawDeveloper {
        /// Developed by Shotwell (the stored `raw_development` file).
        Shotwell => "shotwell",
        /// The camera JPEG of a RAW+JPEG pair.
        Camera => "camera",
        /// The largest JPEG preview embedded in the RAW file.
        Embedded => "embedded",
    }
}

/// Star rating: −1 = rejected, 0 = unrated, 1…5 stars.
///
/// Wire: integer. Database: `INTEGER CHECK (rating BETWEEN -1 AND 5)`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(try_from = "i8", into = "i8")]
pub struct Rating(i8);

impl Rating {
    /// Rejected (−1).
    pub const REJECTED: Rating = Rating(-1);
    /// Unrated (0).
    pub const UNRATED: Rating = Rating(0);
    /// Five stars.
    pub const MAX: Rating = Rating(5);

    /// Validates −1…5.
    pub fn new(value: i8) -> Result<Self, InvalidValue> {
        if (-1..=5).contains(&value) {
            Ok(Self(value))
        } else {
            Err(InvalidValue::new(
                "Rating",
                format!("{value} is outside -1..=5"),
            ))
        }
    }

    /// The numeric rating.
    pub const fn get(self) -> i8 {
        self.0
    }

    /// Whether this is the "rejected" rating.
    pub const fn is_rejected(self) -> bool {
        self.0 < 0
    }
}

impl TryFrom<i8> for Rating {
    type Error = InvalidValue;

    fn try_from(v: i8) -> Result<Self, Self::Error> {
        Self::new(v)
    }
}

impl From<Rating> for i8 {
    fn from(r: Rating) -> i8 {
        r.0
    }
}

impl JsonSchema for Rating {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Rating".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "minimum": -1,
            "maximum": 5,
            "description": "-1 = rejected, 0 = unrated, 1..5 stars",
        })
    }
}

/// EXIF orientation 1…8 (wire: integer; database: `INTEGER CHECK (… BETWEEN 1 AND 8)`).
///
/// The variant names say where the stored image's first row and column end up.
/// Internally an orientation is "optionally mirror horizontally, then rotate
/// clockwise by `n` quarter turns", which makes composition exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
#[repr(u8)]
pub enum Orientation {
    /// 1: normal.
    #[default]
    TopLeft = 1,
    /// 2: mirrored horizontally.
    TopRight = 2,
    /// 3: rotated 180°.
    BottomRight = 3,
    /// 4: mirrored vertically.
    BottomLeft = 4,
    /// 5: transposed (mirror + 270° clockwise).
    LeftTop = 5,
    /// 6: rotated 90° clockwise.
    RightTop = 6,
    /// 7: transversed (mirror + 90° clockwise).
    RightBottom = 7,
    /// 8: rotated 270° clockwise.
    LeftBottom = 8,
}

impl Orientation {
    /// All orientations, EXIF order.
    pub const ALL: [Orientation; 8] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomRight,
        Self::BottomLeft,
        Self::LeftTop,
        Self::RightTop,
        Self::RightBottom,
        Self::LeftBottom,
    ];

    /// From the EXIF tag value.
    pub fn from_exif(v: u8) -> Result<Self, InvalidValue> {
        Self::try_from(v)
    }

    /// The EXIF tag value.
    pub const fn exif(self) -> u8 {
        self as u8
    }

    /// Whether displaying swaps width and height (5…8).
    pub const fn swaps_dimensions(self) -> bool {
        (self as u8) >= 5
    }

    /// `(mirrored, quarter_turns_cw)` decomposition.
    pub const fn decompose(self) -> (bool, u8) {
        match self {
            Self::TopLeft => (false, 0),
            Self::TopRight => (true, 0),
            Self::BottomRight => (false, 2),
            Self::BottomLeft => (true, 2),
            Self::LeftTop => (true, 3),
            Self::RightTop => (false, 1),
            Self::RightBottom => (true, 1),
            Self::LeftBottom => (false, 3),
        }
    }

    /// Inverse of [`Orientation::decompose`].
    pub const fn compose(mirrored: bool, quarter_turns_cw: u8) -> Self {
        match (mirrored, quarter_turns_cw % 4) {
            (false, 0) => Self::TopLeft,
            (false, 1) => Self::RightTop,
            (false, 2) => Self::BottomRight,
            (false, _) => Self::LeftBottom,
            (true, 0) => Self::TopRight,
            (true, 1) => Self::RightBottom,
            (true, 2) => Self::BottomLeft,
            (true, _) => Self::LeftTop,
        }
    }

    /// The displayed image rotated a further 90° clockwise.
    pub const fn rotate_cw(self) -> Self {
        let (m, r) = self.decompose();
        Self::compose(m, r + 1)
    }

    /// The displayed image rotated a further 90° counter-clockwise.
    pub const fn rotate_ccw(self) -> Self {
        let (m, r) = self.decompose();
        Self::compose(m, r + 3)
    }

    /// The displayed image mirrored left-right.
    pub const fn flip_horizontal(self) -> Self {
        let (m, r) = self.decompose();
        Self::compose(!m, (4 - r) % 4)
    }

    /// The displayed image mirrored top-bottom.
    pub const fn flip_vertical(self) -> Self {
        let (m, r) = self.decompose();
        Self::compose(!m, (6 - r) % 4)
    }
}

impl TryFrom<u8> for Orientation {
    type Error = InvalidValue;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        Self::ALL
            .get(usize::from(v).wrapping_sub(1))
            .copied()
            .ok_or_else(|| InvalidValue::new("Orientation", format!("{v} is outside 1..=8")))
    }
}

impl From<Orientation> for u8 {
    fn from(o: Orientation) -> u8 {
        o as u8
    }
}

impl JsonSchema for Orientation {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Orientation".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "integer",
            "minimum": 1,
            "maximum": 8,
            "description": "EXIF orientation (1 = normal, 6 = rotate 90° CW, 8 = rotate 270° CW, …)",
        })
    }
}

#[cfg(feature = "sqlite")]
mod sql {
    use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};

    use super::{Orientation, Rating};

    impl ToSql for Rating {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(i64::from(self.0)))
        }
    }

    impl FromSql for Rating {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            let v = value.as_i64()?;
            i8::try_from(v)
                .map_err(|_| FromSqlError::OutOfRange(v))
                .and_then(|v| Rating::new(v).map_err(|e| FromSqlError::Other(Box::new(e))))
        }
    }

    impl ToSql for Orientation {
        fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
            Ok(ToSqlOutput::from(i64::from(self.exif())))
        }
    }

    impl FromSql for Orientation {
        fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
            let v = value.as_i64()?;
            u8::try_from(v)
                .map_err(|_| FromSqlError::OutOfRange(v))
                .and_then(|v| {
                    Orientation::try_from(v).map_err(|e| FromSqlError::Other(Box::new(e)))
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rating_bounds_and_serde() {
        assert!(Rating::new(-2).is_err());
        assert!(Rating::new(6).is_err());
        assert_eq!(serde_json::to_string(&Rating::REJECTED).unwrap(), "-1");
        assert_eq!(serde_json::from_str::<Rating>("5").unwrap(), Rating::MAX);
        assert!(serde_json::from_str::<Rating>("7").is_err());
    }

    #[test]
    fn orientation_serde_and_decomposition() {
        for o in Orientation::ALL {
            let (m, r) = o.decompose();
            assert_eq!(Orientation::compose(m, r), o);
            let json = serde_json::to_string(&o).unwrap();
            assert_eq!(json, o.exif().to_string());
            assert_eq!(serde_json::from_str::<Orientation>(&json).unwrap(), o);
        }
        assert!(serde_json::from_str::<Orientation>("0").is_err());
        assert!(serde_json::from_str::<Orientation>("9").is_err());
    }

    #[test]
    fn orientation_group_laws() {
        use Orientation::*;
        assert_eq!(TopLeft.rotate_cw(), RightTop);
        assert_eq!(RightTop.rotate_cw(), BottomRight);
        assert_eq!(BottomRight.rotate_cw(), LeftBottom);
        assert_eq!(TopLeft.flip_horizontal(), TopRight);
        assert_eq!(TopLeft.flip_vertical(), BottomLeft);
        // Rotating 90° CW and then mirroring left-right is a transpose.
        assert_eq!(TopLeft.rotate_cw().flip_horizontal(), LeftTop);
        // Mirroring then rotating 90° CW is a transverse.
        assert_eq!(TopLeft.flip_horizontal().rotate_cw(), RightBottom);
        for o in Orientation::ALL {
            assert_eq!(o.rotate_cw().rotate_ccw(), o);
            assert_eq!(o.flip_horizontal().flip_horizontal(), o);
            assert_eq!(o.flip_vertical().flip_vertical(), o);
            assert_eq!(o.rotate_cw().rotate_cw().rotate_cw().rotate_cw(), o);
            assert_eq!(o.rotate_cw().swaps_dimensions(), !o.swaps_dimensions());
        }
    }

    #[test]
    fn string_enums_round_trip() {
        for f in MediaFormat::ALL {
            assert_eq!(f.as_str().parse::<MediaFormat>().unwrap(), *f);
            let json = serde_json::to_string(f).unwrap();
            assert_eq!(json, format!("\"{}\"", f.as_str()));
        }
        assert_eq!(FileRole::RawDevelopment.as_str(), "raw_development");
        assert!("nope".parse::<MediaKind>().is_err());
    }
}
