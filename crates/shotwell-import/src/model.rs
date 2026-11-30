//! The neutral, fully decoded in-memory model of a Shotwell library.
//!
//! References between rows (`event_id`, backing photos, tag members, face locations…) are
//! only `Some` / present when the target row exists; a dangling reference is dropped from
//! the model and recorded in the [`crate::Report`] together with its raw value.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::faces::FaceRect;
use crate::ids::{
    BackingPhotoId, EventId, FaceId, FaceLocationId, ImportId, MediaRef, PhotoId, TagId,
    TombstoneId, VideoId,
};
use crate::search::SavedSearch;
use crate::tags::{TagRow, TagTree};
use crate::transform::Transformations;

/// A Shotwell `time_t` column. Shotwell writes 0 (schema 20) or NULL (schema 24) for
/// "unset"; the reader maps both to `None`, so a `ShotwellTime` is always a real value.
///
/// `exposure_time` comes from the camera's *local* wall-clock time: Shotwell parses EXIF
/// `DateTimeOriginal` and converts it with `mktime(isdst = -1)` in the zone of the machine
/// Shotwell ran on (`MetadataDateTime.from_exif_date_time`, `MediaMetadata.vala`) and
/// displays it with `localtime`. Recovering the wall clock Shotwell shows therefore needs
/// the time zone the library was kept in. The other columns (`timestamp`,
/// `time_created`, `time_reimported`) are plain Unix times.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct ShotwellTime(pub i64);

/// A file path as stored by Shotwell (`g_file_get_path`, i.e. raw filesystem bytes).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaPath {
    /// The path, byte-exact on Unix even when it is not valid UTF-8.
    pub path: PathBuf,
    /// Whether the stored bytes were valid UTF-8 (non-UTF-8 names are reported).
    pub is_utf8: bool,
}

impl MediaPath {
    /// Builds a path from the raw bytes of a TEXT/BLOB column.
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let is_utf8 = std::str::from_utf8(bytes).is_ok();
        Self {
            path: bytes_to_path(bytes),
            is_utf8,
        }
    }

    /// The path as a (lossy) string, for display and reports.
    pub fn display_lossy(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// The path.
    pub fn as_path(&self) -> &Path {
        &self.path
    }
}

#[cfg(unix)]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// EXIF orientation 1…8 (`Orientation.vala`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    /// 1: as stored.
    TopLeft,
    /// 2: mirrored horizontally.
    TopRight,
    /// 3: rotated 180°.
    BottomRight,
    /// 4: mirrored vertically.
    BottomLeft,
    /// 5: transposed (mirror + 90°).
    LeftTop,
    /// 6: displayed rotated 90° clockwise.
    RightTop,
    /// 7: transverse (mirror + 270°).
    RightBottom,
    /// 8: displayed rotated 90° counter-clockwise.
    LeftBottom,
}

impl Orientation {
    /// All eight orientations in EXIF order.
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

    /// From the EXIF tag value; `None` outside 1…8.
    pub fn from_exif(value: i64) -> Option<Self> {
        let idx = usize::try_from(value.checked_sub(1)?).ok()?;
        Self::ALL.get(idx).copied()
    }

    /// The EXIF tag value 1…8.
    pub fn exif(self) -> u8 {
        match self {
            Self::TopLeft => 1,
            Self::TopRight => 2,
            Self::BottomRight => 3,
            Self::BottomLeft => 4,
            Self::LeftTop => 5,
            Self::RightTop => 6,
            Self::RightBottom => 7,
            Self::LeftBottom => 8,
        }
    }

    /// Whether width and height swap when this orientation is applied.
    pub fn swaps_axes(self) -> bool {
        self.exif() >= 5
    }
}

/// A rating −1 (rejected) … 5. Shotwell clamps stored values into this range
/// (`Rating.unserialize`); so does the reader, reporting the clamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Rating(i8);

impl Rating {
    /// −1.
    pub const REJECTED: Rating = Rating(-1);
    /// 0.
    pub const UNRATED: Rating = Rating(0);
    /// 5.
    pub const FIVE: Rating = Rating(5);

    /// `Rating.unserialize`: clamps into −1…5.
    pub fn clamped(value: i64) -> Self {
        let v = value.clamp(-1, 5);
        Self(i8::try_from(v).unwrap_or(0))
    }

    /// Exact constructor; `None` outside −1…5.
    pub fn new(value: i64) -> Option<Self> {
        (-1..=5).contains(&value).then(|| Self::clamped(value))
    }

    /// The numeric value −1…5.
    pub fn get(self) -> i8 {
        self.0
    }
}

/// `PhotoTable.file_format` / `BackingPhotoTable.file_format` (`PhotoFileFormat.unserialize`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileFormat {
    /// 0 (also what Shotwell reads for NULL).
    Jfif,
    /// 1: camera RAW.
    Raw,
    /// 2.
    Png,
    /// 3.
    Tiff,
    /// 4.
    Bmp,
    /// 5.
    Gif,
    /// Any other stored value (Shotwell's `UNKNOWN`), kept verbatim.
    Unknown(i64),
}

impl FileFormat {
    /// Decodes the stored integer.
    pub fn from_db(value: i64) -> Self {
        match value {
            0 => Self::Jfif,
            1 => Self::Raw,
            2 => Self::Png,
            3 => Self::Tiff,
            4 => Self::Bmp,
            5 => Self::Gif,
            other => Self::Unknown(other),
        }
    }
}

/// `RawDeveloper`: which rendering of a RAW file is current.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RawDeveloper {
    /// `SHOTWELL`: developed by Shotwell itself (`develop_shotwell_id`).
    Shotwell,
    /// `CAMERA`: the camera's JPEG of a RAW+JPEG pair (`develop_camera_id`).
    Camera,
    /// `EMBEDDED`: the largest embedded preview (`develop_embedded_id`).
    Embedded,
}

impl RawDeveloper {
    /// Decodes `PhotoTable.developer`.
    pub fn from_db(text: &str) -> Option<Self> {
        match text {
            "SHOTWELL" => Some(Self::Shotwell),
            "CAMERA" => Some(Self::Camera),
            "EMBEDDED" => Some(Self::Embedded),
            _ => None,
        }
    }
}

/// `LibraryPhoto` flag bits (`Photo.vala`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(transparent)]
pub struct PhotoFlags(pub u64);

impl PhotoFlags {
    /// 0x1, deprecated: Shotwell converts it to rating −1 on load.
    pub const HIDDEN: u64 = 0x1;
    /// 0x2, deprecated: Shotwell converts it to rating 5 on load.
    pub const FAVOURITE: u64 = 0x2;
    /// 0x4.
    pub const TRASH: u64 = 0x4;
    /// 0x8.
    pub const OFFLINE: u64 = 0x8;
    /// 0x10.
    pub const FLAGGED: u64 = 0x10;
    const KNOWN: u64 = 0x1f;

    /// Hidden (legacy bit).
    pub fn hidden(self) -> bool {
        self.0 & Self::HIDDEN != 0
    }
    /// Favourite (legacy bit).
    pub fn favourite(self) -> bool {
        self.0 & Self::FAVOURITE != 0
    }
    /// In the trash.
    pub fn trash(self) -> bool {
        self.0 & Self::TRASH != 0
    }
    /// File missing.
    pub fn offline(self) -> bool {
        self.0 & Self::OFFLINE != 0
    }
    /// Flagged.
    pub fn flagged(self) -> bool {
        self.0 & Self::FLAGGED != 0
    }
    /// Bits Shotwell does not define.
    pub fn unknown_bits(self) -> u64 {
        self.0 & !Self::KNOWN
    }
}

/// `Video` flag bits (`VideoSupport.vala`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(transparent)]
pub struct VideoFlags(pub u64);

impl VideoFlags {
    /// 0x1.
    pub const TRASH: u64 = 0x1;
    /// 0x2.
    pub const OFFLINE: u64 = 0x2;
    /// 0x4.
    pub const FLAGGED: u64 = 0x4;
    const KNOWN: u64 = 0x7;

    /// In the trash.
    pub fn trash(self) -> bool {
        self.0 & Self::TRASH != 0
    }
    /// File missing.
    pub fn offline(self) -> bool {
        self.0 & Self::OFFLINE != 0
    }
    /// Flagged.
    pub fn flagged(self) -> bool {
        self.0 & Self::FLAGGED != 0
    }
    /// Bits Shotwell does not define.
    pub fn unknown_bits(self) -> u64 {
        self.0 & !Self::KNOWN
    }
}

/// Decoded `backlinks` column. Shotwell removes a trashed or offline item from its tags and
/// event and remembers those containers here (`tag=12|15|\nevent=3|\n`) to restore them on
/// untrash; only for such items are they meaningful.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Backlinks {
    /// `tag=` entries that name an existing tag.
    pub tags: Vec<TagId>,
    /// `event=` entries that name an existing event.
    pub events: Vec<EventId>,
    /// Lines with other container type names, verbatim `(name, value)`.
    pub other: Vec<(String, String)>,
}

/// The three `develop_*_id` links of a RAW photo.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Developments {
    /// `develop_shotwell_id`.
    pub shotwell: Option<BackingPhotoId>,
    /// `develop_camera_id`.
    pub camera: Option<BackingPhotoId>,
    /// `develop_embedded_id`.
    pub embedded: Option<BackingPhotoId>,
}

impl Developments {
    /// The backing photo for one developer.
    pub fn get(&self, developer: RawDeveloper) -> Option<BackingPhotoId> {
        match developer {
            RawDeveloper::Shotwell => self.shotwell,
            RawDeveloper::Camera => self.camera,
            RawDeveloper::Embedded => self.embedded,
        }
    }
}

/// GPS columns added in schema 24 (`has_gps`, `gps_lat`, `gps_lon`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Gps {
    /// `has_gps`: −1 unknown (not yet probed), 0 no, 1 yes.
    pub has_gps: Option<i64>,
    /// `gps_lat`.
    pub latitude: Option<f64>,
    /// `gps_lon`.
    pub longitude: Option<f64>,
}

/// A `PhotoTable` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Photo {
    /// `id`.
    pub id: PhotoId,
    /// `filename` (absolute path of the master file).
    pub path: MediaPath,
    /// `width` of the master file in pixels (unrotated).
    pub width: Option<i64>,
    /// `height` of the master file in pixels (unrotated).
    pub height: Option<i64>,
    /// `filesize` in bytes.
    pub filesize: Option<i64>,
    /// `timestamp`: master file mtime.
    pub file_mtime: Option<ShotwellTime>,
    /// `exposure_time` (local wall-clock time, see [`ShotwellTime`]).
    pub exposure_time: Option<ShotwellTime>,
    /// `orientation`: the current orientation including user rotations. Out-of-range
    /// values are reset to top-left, as Shotwell's `validate_orientation` does.
    pub orientation: Orientation,
    /// `original_orientation`: the EXIF orientation of the file at import.
    pub original_orientation: Orientation,
    /// `import_id` (`None` for Shotwell's invalid value 0 or NULL).
    pub import_id: Option<ImportId>,
    /// `event_id` (−1/NULL and dangling ids are `None`).
    pub event_id: Option<EventId>,
    /// `transformations`, decoded; `None` when the column is NULL or empty or the key file
    /// could not be parsed (reported).
    pub transformations: Option<Transformations>,
    /// `transformations` exactly as stored.
    pub transformations_raw: Option<String>,
    /// `md5` of the whole master file.
    pub md5: Option<String>,
    /// `thumbnail_md5`.
    pub thumbnail_md5: Option<String>,
    /// `exif_md5`.
    pub exif_md5: Option<String>,
    /// `time_created`: when Shotwell imported the row.
    pub time_created: Option<ShotwellTime>,
    /// `flags`.
    pub flags: PhotoFlags,
    /// `rating`, clamped to −1…5. See [`Photo::effective_rating`].
    pub rating: Rating,
    /// `file_format`.
    pub file_format: FileFormat,
    /// `title`.
    pub title: Option<String>,
    /// `comment`.
    pub comment: Option<String>,
    /// `backlinks` decoded (only meaningful for trashed/offline photos).
    pub backlinks: Backlinks,
    /// `backlinks` exactly as stored.
    pub backlinks_raw: Option<String>,
    /// `time_reimported`.
    pub time_reimported: Option<ShotwellTime>,
    /// `editable_id`: the externally edited copy (`BackingPhotoTable`).
    pub editable_id: Option<BackingPhotoId>,
    /// `metadata_dirty`.
    pub metadata_dirty: bool,
    /// `developer` as stored; NULL is `None` (Shotwell then uses `CAMERA`).
    pub developer: Option<RawDeveloper>,
    /// `develop_shotwell_id`, `develop_camera_id`, `develop_embedded_id`.
    pub developments: Developments,
    /// Schema 24 GPS columns; `None` when the columns do not exist.
    pub gps: Option<Gps>,
}

impl Photo {
    /// The rating Shotwell displays: the legacy hidden bit turns into "rejected" and the
    /// legacy favourite bit into 5 stars (`LibraryPhoto.upgrade_rating_flags`, applied in
    /// that order on load).
    pub fn effective_rating(&self) -> Rating {
        let mut rating = self.rating;
        if self.flags.hidden() {
            rating = Rating::REJECTED;
        }
        if self.flags.favourite() {
            rating = Rating::FIVE;
        }
        rating
    }

    /// The developer Shotwell uses: the stored one, `CAMERA` when NULL.
    pub fn effective_developer(&self) -> RawDeveloper {
        self.developer.unwrap_or(RawDeveloper::Camera)
    }

    /// Whether Shotwell treats the photo as unlinked (trash or offline), i.e. whether its
    /// tag and event memberships live in [`Photo::backlinks`].
    pub fn is_unlinked(&self) -> bool {
        self.flags.trash() || self.flags.offline()
    }
}

/// A `VideoTable` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    /// `id`.
    pub id: VideoId,
    /// `filename`.
    pub path: MediaPath,
    /// `width`.
    pub width: Option<i64>,
    /// `height`.
    pub height: Option<i64>,
    /// `clip_duration` in seconds.
    pub clip_duration: Option<f64>,
    /// `is_interpretable`: whether GStreamer could decode it.
    pub is_interpretable: bool,
    /// `filesize`.
    pub filesize: Option<i64>,
    /// `timestamp`: file mtime.
    pub file_mtime: Option<ShotwellTime>,
    /// `exposure_time`.
    pub exposure_time: Option<ShotwellTime>,
    /// `import_id`.
    pub import_id: Option<ImportId>,
    /// `event_id`.
    pub event_id: Option<EventId>,
    /// `md5`.
    pub md5: Option<String>,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// `rating`, clamped.
    pub rating: Rating,
    /// `title`.
    pub title: Option<String>,
    /// `comment`.
    pub comment: Option<String>,
    /// `backlinks` decoded.
    pub backlinks: Backlinks,
    /// `backlinks` as stored.
    pub backlinks_raw: Option<String>,
    /// `time_reimported`.
    pub time_reimported: Option<ShotwellTime>,
    /// `flags`.
    pub flags: VideoFlags,
}

impl Video {
    /// Whether Shotwell treats the video as unlinked (trash or offline).
    pub fn is_unlinked(&self) -> bool {
        self.flags.trash() || self.flags.offline()
    }
}

/// What a backing photo is used for, derived from the photos that reference it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BackingRole {
    /// `PhotoTable.editable_id`: an externally edited copy.
    Editable,
    /// One of the `develop_*_id` columns.
    Development(RawDeveloper),
}

/// A `BackingPhotoTable` row: an alternative file backing a photo.
#[derive(Debug, Clone, PartialEq)]
pub struct BackingPhoto {
    /// `id`.
    pub id: BackingPhotoId,
    /// `filepath`.
    pub path: MediaPath,
    /// `timestamp`: file mtime.
    pub file_mtime: Option<ShotwellTime>,
    /// `filesize`.
    pub filesize: Option<i64>,
    /// `width`.
    pub width: Option<i64>,
    /// `height`.
    pub height: Option<i64>,
    /// `original_orientation`; `None` when out of range (reported).
    pub original_orientation: Option<Orientation>,
    /// `file_format`.
    pub file_format: FileFormat,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// Every photo that links to this file and how.
    pub used_by: Vec<(PhotoId, BackingRole)>,
}

/// An `EventTable` row.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `id`.
    pub id: EventId,
    /// `name`; empty is `None`.
    pub name: Option<String>,
    /// The primary (cover) media: `primary_source_id`, or the legacy `primary_photo_id`
    /// when the former is not a valid source id (`EventTable.source_id_upgrade`). Valid
    /// means Shotwell's `is_valid_source_id`, a prefix test only (`thumb…`/`video-…`):
    /// a prefixed but malformed id (`thumbzz`) does not fall back to the legacy column
    /// in Shotwell either, so it gives `None`. `None` when unset, unparseable or
    /// dangling (reported).
    pub primary: Option<MediaRef>,
    /// `primary_source_id` as stored.
    pub primary_source_id_raw: Option<String>,
    /// `primary_photo_id` (legacy) as stored.
    pub primary_photo_id_raw: Option<i64>,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// `comment`.
    pub comment: Option<String>,
}

/// A `FaceTable` row: a named person.
#[derive(Debug, Clone, PartialEq)]
pub struct Face {
    /// `id`.
    pub id: FaceId,
    /// `name`.
    pub name: String,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// Schema 24 `ref` column (reference face location), verbatim.
    pub reference: Option<i64>,
}

/// A `FaceLocationTable` row: one face of a person on one photo.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceLocation {
    /// `id`.
    pub id: FaceLocationId,
    /// `face_id` (always an existing face).
    pub face_id: FaceId,
    /// `photo_id` (always an existing photo).
    pub photo_id: PhotoId,
    /// Decoded `geometry`, in Shotwell's raw-image space.
    pub geometry: FaceRect,
    /// `geometry` as stored.
    pub geometry_raw: String,
    /// Schema 24 `vec` (face embedding as text), verbatim.
    pub vec: Option<String>,
    /// Schema 24 `guess`, verbatim.
    pub guess: Option<i64>,
}

/// `Tombstone.Reason`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TombstoneReason {
    /// 0 (and anything unknown, as `Reason.unserialize` does).
    RemovedByUser,
    /// 1.
    AutoDetectedDuplicate,
}

/// A `TombstoneTable` row: a file the user removed and that must not be re-imported.
#[derive(Debug, Clone, PartialEq)]
pub struct Tombstone {
    /// `id`.
    pub id: TombstoneId,
    /// `filepath`.
    pub path: MediaPath,
    /// `filesize`.
    pub filesize: Option<i64>,
    /// `md5`.
    pub md5: Option<String>,
    /// `time_created`.
    pub time_created: Option<ShotwellTime>,
    /// `reason`.
    pub reason: TombstoneReason,
}

/// `VersionTable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VersionInfo {
    /// `schema_version` (20 for Shotwell 0.30, 24 for 0.32); `None` if the table is
    /// missing or empty.
    pub schema_version: Option<i64>,
    /// `app_version`, e.g. `0.30.14`.
    pub app_version: Option<String>,
    /// `user_data`.
    pub user_data: Option<String>,
}

/// Everything read from a Shotwell database.
#[derive(Debug, Clone, PartialEq)]
pub struct ShotwellLibrary {
    /// Schema and application version.
    pub version: VersionInfo,
    /// `PhotoTable`, by id.
    pub photos: Vec<Photo>,
    /// `VideoTable`, by id.
    pub videos: Vec<Video>,
    /// `BackingPhotoTable`, by id.
    pub backing_photos: Vec<BackingPhoto>,
    /// `EventTable`, by id.
    pub events: Vec<Event>,
    /// `TagTable` rows, raw names and decoded member lists.
    pub tags: Vec<TagRow>,
    /// The tag hierarchy and the deepest attachments per media.
    pub tag_tree: TagTree,
    /// `FaceTable`.
    pub faces: Vec<Face>,
    /// `FaceLocationTable`.
    pub face_locations: Vec<FaceLocation>,
    /// `SavedSearchDBTable` with all its criteria tables.
    pub saved_searches: Vec<SavedSearch>,
    /// `TombstoneTable`.
    pub tombstones: Vec<Tombstone>,
}

impl ShotwellLibrary {
    /// Looks up a photo by id.
    pub fn photo(&self, id: PhotoId) -> Option<&Photo> {
        self.photos
            .binary_search_by_key(&id, |p| p.id)
            .ok()
            .and_then(|i| self.photos.get(i))
    }

    /// Looks up a video by id.
    pub fn video(&self, id: VideoId) -> Option<&Video> {
        self.videos
            .binary_search_by_key(&id, |v| v.id)
            .ok()
            .and_then(|i| self.videos.get(i))
    }

    /// Looks up a backing photo by id.
    pub fn backing_photo(&self, id: BackingPhotoId) -> Option<&BackingPhoto> {
        self.backing_photos
            .binary_search_by_key(&id, |b| b.id)
            .ok()
            .and_then(|i| self.backing_photos.get(i))
    }

    /// Looks up an event by id.
    pub fn event(&self, id: EventId) -> Option<&Event> {
        self.events
            .binary_search_by_key(&id, |e| e.id)
            .ok()
            .and_then(|i| self.events.get(i))
    }
}
