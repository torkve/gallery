//! `/media*`, `/export`, `/duplicates` (DESIGN.md §9.2).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::common::{Cursor, MediaSelection, double_option};
use crate::api::faces::FaceInfo;
use crate::edits::{Adjustments, Edits};
use crate::example::{Example, example_sha256, example_time};
use crate::geo::{BBox, GeoPoint};
use crate::hash::Sha256Digest;
use crate::ids::*;
use crate::media::{
    FileRole, MediaFormat, MediaKind, MediaOrigin, Orientation, Rating, RawDeveloper,
};
use crate::search::KindFilter;
use crate::time::{LocalDateTime, TakenAt, Timestamp};

string_enum! {
    /// Sort key of `/media`.
    pub enum MediaSort {
        /// Capture time (`taken_utc`, items without one last). Default.
        Taken => "taken",
        /// Import time.
        Imported => "imported",
        /// Title, then file name.
        Title => "title",
        /// Rating.
        Rating => "rating",
        /// File name.
        FileName => "file_name",
    }
}

string_enum! {
    /// Sort direction.
    pub enum SortOrder {
        /// Ascending.
        Asc => "asc",
        /// Descending (default for `taken` and `imported`).
        Desc => "desc",
    }
}

/// Defines a query struct with the common media filter fields plus extra fields.
macro_rules! media_filter_query {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $(
                $(#[$fmeta:meta])*
                pub $field:ident : $ty:ty,
            )*
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
        pub struct $name {
            $(
                $(#[$fmeta])*
                pub $field: $ty,
            )*
            /// Only media of this event.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub event: Option<EventId>,
            /// Only media with this tag or any of its descendants.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub tag: Option<TagId>,
            /// Only media showing this person (confirmed faces).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub person: Option<PersonId>,
            /// Minimum rating (−1…5).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub rating_min: Option<Rating>,
            /// Flag state.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub flagged: Option<bool>,
            /// Kind (`photo`, `video`, `raw`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub kind: Option<KindFilter>,
            /// Captured at or after (RFC 3339).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub from: Option<Timestamp>,
            /// Captured before (RFC 3339).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub to: Option<Timestamp>,
            /// Located inside `min_lon,min_lat,max_lon,max_lat`.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub bbox: Option<BBox>,
            /// Reverse-geocoded to this place.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub place: Option<PlaceId>,
            /// Free text (title, comment, tags, event, file name, people, place).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub q: Option<String>,
            /// Apply a saved search.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub search: Option<SavedSearchId>,
            /// `true` lists only trashed items; default lists only non-trashed.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub trash: Option<bool>,
            /// `true` includes hidden items, `only` lists only hidden items; default
            /// (`false`) excludes them. `true` and `only` are for administrators: anybody
            /// else gets `403 forbidden` (`details.field = "hidden"`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub hidden: Option<$crate::api::media::HiddenFilter>,
            /// Only media of this import roll.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub roll: Option<ImportRollId>,
            /// Only media imported from this origin (see `MediaOrigin`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub origin: Option<$crate::media::MediaOrigin>,
            /// Only media uploaded by this paired device; implies `origin=device` (any
            /// other `origin` is `422 validation_failed`, `details.field =
            /// "origin_device"`). An unknown device lists nothing.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub origin_device: Option<$crate::ids::DeviceId>,
            /// `true` lists only items without capture time, `false` only items with one.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub undated: Option<bool>,
            /// `true` lists only items whose master file is missing from disk, `false`
            /// only items whose file is present.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub offline: Option<bool>,
            /// Only media in a directory of this library root (see `folder`; alone it means
            /// the root's top directory).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub folder_root: Option<$crate::ids::RootId>,
            /// Directory relative to `folder_root` (`2024/05`, no leading or trailing `/`;
            /// requires `folder_root`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub folder: Option<String>,
            /// With `folder_root`: include subdirectories (default `false`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub subfolders: Option<bool>,
            /// Captured on or after this local calendar day (`YYYY-MM-DD` of the wall-clock
            /// capture time, the day `/media/buckets` counts by).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub local_from: Option<$crate::time::LocalDate>,
            /// Captured before this local calendar day (exclusive; `local_from=2024-05-01&
            /// local_to=2024-06-01` is the bucket `2024-05`).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub local_to: Option<$crate::time::LocalDate>,
            /// Further criteria: a saved-search AST (`SearchQuery`, see `/searches`) as JSON
            /// text, ANDed with the other filters (`query={"op":"no_event"}`, URL-encoded).
            #[serde(default, skip_serializing_if = "Option::is_none")]
            pub query: Option<String>,
        }
    };
}

pub(crate) use media_filter_query;

media_filter_query! {
    /// `GET /media` query. All filters combine with AND.
    pub struct MediaListQuery {
        /// Sort key (default `taken`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub sort: Option<MediaSort>,
        /// Direction (default `desc` for time sorts, `asc` otherwise).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub order: Option<SortOrder>,
        /// Page size (1…500, default 100).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limit: Option<u32>,
        /// Cursor from `next`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cursor: Option<Cursor>,
    }
}

impl Example for MediaListQuery {
    fn example() -> Self {
        Self {
            sort: Some(MediaSort::Taken),
            order: Some(SortOrder::Desc),
            limit: Some(200),
            tag: Some(TagId(12)),
            rating_min: Some(Rating::new(3).expect("valid literal")),
            ..Self::default()
        }
    }
}

string_enum! {
    /// Visibility of hidden items in `/media` listings (`hidden=`). Hidden items exist
    /// only for administrators: `true` and `only` are `403 forbidden` for anybody else.
    pub enum HiddenFilter {
        /// Exclude hidden items (default).
        Exclude => "false",
        /// Include hidden items (administrators only).
        Include => "true",
        /// Only hidden items (administrators only).
        Only => "only",
    }
}

string_enum! {
    /// Bucket granularity for the timeline scrubber.
    pub enum BucketBy {
        /// Calendar month of `taken_local`.
        Month => "month",
        /// Calendar day of `taken_local`.
        Day => "day",
    }
}

media_filter_query! {
    /// `GET /media/buckets` query.
    pub struct BucketsQuery {
        /// Granularity (default `month`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub by: Option<BucketBy>,
    }
}

impl Example for BucketsQuery {
    fn example() -> Self {
        Self {
            by: Some(BucketBy::Month),
            ..Self::default()
        }
    }
}

media_filter_query! {
    /// `GET /media/folders` query: the filters restrict which media are counted.
    pub struct FoldersQuery {}
}

impl Example for FoldersQuery {
    fn example() -> Self {
        Self {
            kind: Some(KindFilter::Photo),
            ..Self::default()
        }
    }
}

/// A directory of a library root that holds matching media (directly or below it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FolderEntry {
    /// Library root.
    pub root: RootId,
    /// Directory relative to the root (`""` = the root itself).
    pub path: String,
    /// Matching media directly in this directory.
    pub count: u64,
    /// Matching media in this directory and all its subdirectories.
    pub total: u64,
}

/// `GET /media/folders` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FoldersResponse {
    /// Every directory with matching media, plus its ancestors and one `""` entry per
    /// root, in tree pre-order (by root, then path segment by segment).
    pub folders: Vec<FolderEntry>,
}

impl Example for FoldersResponse {
    fn example() -> Self {
        let e = |path: &str, count, total| FolderEntry {
            root: RootId(1),
            path: path.into(),
            count,
            total,
        };
        Self {
            folders: vec![
                e("", 0, 440),
                e("2024", 0, 440),
                e("2024/04", 128, 128),
                e("2024/05", 312, 312),
            ],
        }
    }
}

media_filter_query! {
    /// `GET /media/origins` query: the filters restrict which media are counted.
    pub struct OriginsQuery {}
}

impl Example for OriginsQuery {
    fn example() -> Self {
        Self {
            kind: Some(KindFilter::Photo),
            ..Self::default()
        }
    }
}

/// Matching media of one origin (one row per uploading device for `device`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OriginCount {
    /// The origin (`GET /media?origin=`).
    pub origin: MediaOrigin,
    /// The uploading device (`origin = device`; `null` for uploads of phones whose owner
    /// was deleted). Filter with `origin_device=`.
    pub device: Option<DeviceRef>,
    /// Matching media.
    pub count: u64,
}

/// `GET /media/origins` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct OriginsResponse {
    /// Origins with at least one matching item, in `MediaOrigin` order (devices by id).
    pub origins: Vec<OriginCount>,
}

impl Example for OriginsResponse {
    fn example() -> Self {
        Self {
            origins: vec![
                OriginCount {
                    origin: MediaOrigin::Shotwell,
                    device: None,
                    count: 41_210,
                },
                OriginCount {
                    origin: MediaOrigin::Device,
                    device: Some(DeviceRef {
                        id: DeviceId(3),
                        name: "Pixel 8".into(),
                        revoked: false,
                    }),
                    count: 1_532,
                },
                OriginCount {
                    origin: MediaOrigin::Web,
                    device: None,
                    count: 87,
                },
            ],
        }
    }
}

/// One timeline bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Bucket {
    /// `YYYY-MM` or `YYYY-MM-DD`; `null` for items without capture time.
    pub key: Option<String>,
    /// Matching items.
    pub count: u64,
}

/// `GET /media/buckets` response, newest bucket first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BucketsResponse {
    /// Granularity used.
    pub by: BucketBy,
    /// Buckets.
    pub buckets: Vec<Bucket>,
}

impl Example for BucketsResponse {
    fn example() -> Self {
        Self {
            by: BucketBy::Month,
            buckets: vec![
                Bucket {
                    key: Some("2024-05".into()),
                    count: 312,
                },
                Bucket {
                    key: Some("2024-04".into()),
                    count: 128,
                },
            ],
        }
    }
}

/// A media item in lists and grids.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaSummary {
    /// Id.
    pub id: MediaId,
    /// Photo or video.
    pub kind: MediaKind,
    /// Master format.
    pub format: MediaFormat,
    /// Capture time, `null` when unknown.
    pub taken_at: Option<TakenAt>,
    /// Displayed width after orientation and crop (pixels), when known.
    pub width: Option<u32>,
    /// Displayed height after orientation and crop (pixels), when known.
    pub height: Option<u32>,
    /// Rating.
    pub rating: Rating,
    /// Flagged.
    pub flagged: bool,
    /// Hidden.
    pub hidden: bool,
    /// Moved to trash at, `null` when not trashed.
    pub trashed_at: Option<Timestamp>,
    /// File missing on disk.
    pub offline: bool,
    /// Title.
    pub title: Option<String>,
    /// Event.
    pub event_id: Option<EventId>,
    /// Video duration in milliseconds.
    pub duration_ms: Option<u64>,
    /// Edit revision; derivative URLs should carry `?v=<edits_rev>` for caching.
    pub edits_rev: u32,
    /// Has a Live Photo movie.
    pub live: bool,
}

impl Example for MediaSummary {
    fn example() -> Self {
        Self {
            id: MediaId(1201),
            kind: MediaKind::Photo,
            format: MediaFormat::Jpeg,
            taken_at: Some(TakenAt::example()),
            width: Some(4000),
            height: Some(6000),
            rating: Rating::example(),
            flagged: false,
            hidden: false,
            trashed_at: None,
            offline: false,
            title: Some("Белые ночи".into()),
            event_id: Some(EventId(77)),
            duration_ms: None,
            edits_rev: 2,
            live: false,
        }
    }
}

/// Camera and exposure facts.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ExifInfo {
    /// Camera maker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// Lens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    /// ISO speed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    /// f-number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aperture: Option<f64>,
    /// Exposure time in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutter_s: Option<f64>,
    /// Focal length in mm.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal_mm: Option<f64>,
}

/// A file of a media item (the master is listed with role `master`, `id: null`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaFileInfo {
    /// `media_files` id; `null` for the master.
    pub id: Option<MediaFileId>,
    /// Role.
    pub role: FileRole,
    /// File name.
    pub file_name: String,
    /// Path relative to its root (shown to admins and editors).
    pub rel_path: String,
    /// Size in bytes.
    pub size: u64,
    /// Format.
    pub format: MediaFormat,
    /// Stored (unrotated) width.
    pub width: Option<u32>,
    /// Stored (unrotated) height.
    pub height: Option<u32>,
    /// SHA-256 when computed.
    pub sha256: Option<Sha256Digest>,
    /// Developer that produced a `raw_development` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<RawDeveloper>,
    /// This file is what is currently rendered.
    pub current: bool,
}

impl Example for MediaFileInfo {
    fn example() -> Self {
        Self {
            id: None,
            role: FileRole::Master,
            file_name: "DSC_4211.NEF".into(),
            rel_path: "2024/05/17/DSC_4211.NEF".into(),
            size: 25_811_002,
            format: MediaFormat::Raw,
            width: Some(6000),
            height: Some(4000),
            sha256: Some(example_sha256()),
            developer: None,
            current: false,
        }
    }
}

/// Short reference to an event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EventRef {
    /// Id.
    pub id: EventId,
    /// Name (`null` = unnamed; the UI shows the date).
    pub name: Option<String>,
}

/// Short reference to a tag.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TagRef {
    /// Id.
    pub id: TagId,
    /// Name.
    pub name: String,
    /// Full path, `/`-separated (`Albums/Дача`).
    pub path: String,
}

/// Short reference to a place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PlaceRef {
    /// Id.
    pub id: PlaceId,
    /// Locality name.
    pub name: String,
    /// ISO 3166-1 alpha-2 country code.
    pub country: String,
}

/// A paired device an item was uploaded from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeviceRef {
    /// Device id.
    pub id: DeviceId,
    /// Name given at pairing.
    pub name: String,
    /// The device was unpaired (its uploads keep naming it).
    pub revoked: bool,
}

/// Where an item was imported from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaOriginInfo {
    /// The origin (`GET /media?origin=`).
    pub source: MediaOrigin,
    /// The uploading device (`source = device`; `null` once its owner was deleted).
    pub device: Option<DeviceRef>,
}

/// `GET /media/{id}` and mutation responses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaDetail {
    /// Summary fields.
    #[serde(flatten)]
    pub summary: MediaSummary,
    /// Master file name.
    pub file_name: String,
    /// Master size in bytes.
    pub size: u64,
    /// EXIF orientation of the master file.
    pub orientation: Orientation,
    /// Comment.
    pub comment: Option<String>,
    /// Import time.
    pub imported_at: Timestamp,
    /// File modification time at import.
    pub file_mtime: Option<Timestamp>,
    /// Import roll.
    pub import_roll_id: Option<ImportRollId>,
    /// Where the item was imported from.
    pub origin: MediaOriginInfo,
    /// Camera facts.
    pub exif: ExifInfo,
    /// Location.
    pub location: Option<GeoPoint>,
    /// Reverse-geocoded place.
    pub place: Option<PlaceRef>,
    /// Event.
    pub event: Option<EventRef>,
    /// Explicitly attached tags (ancestors are implied).
    pub tags: Vec<TagRef>,
    /// Faces.
    pub faces: Vec<FaceInfo>,
    /// All files, master first.
    pub files: Vec<MediaFileInfo>,
    /// Edit state, `null` when unedited.
    pub edits: Option<Edits>,
    /// RAW developer in use (RAW masters only).
    pub developer: Option<RawDeveloper>,
}

impl Example for MediaDetail {
    fn example() -> Self {
        Self {
            summary: MediaSummary::example(),
            file_name: "DSC_4211.NEF".into(),
            size: 25_811_002,
            orientation: Orientation::TopLeft,
            comment: Some("С крыши".into()),
            imported_at: example_time(3600),
            file_mtime: Some(example_time(60)),
            import_roll_id: Some(ImportRollId(5)),
            origin: MediaOriginInfo {
                source: MediaOrigin::Device,
                device: Some(DeviceRef {
                    id: DeviceId(3),
                    name: "Pixel 8".into(),
                    revoked: false,
                }),
            },
            exif: ExifInfo {
                camera_make: Some("NIKON CORPORATION".into()),
                camera_model: Some("NIKON D750".into()),
                lens: Some("24.0-120.0 mm f/4.0".into()),
                iso: Some(200),
                aperture: Some(8.0),
                shutter_s: Some(0.004),
                focal_mm: Some(35.0),
            },
            location: Some(GeoPoint::example()),
            place: Some(PlaceRef {
                id: PlaceId(498_817),
                name: "Saint Petersburg".into(),
                country: "RU".into(),
            }),
            event: Some(EventRef {
                id: EventId(77),
                name: Some("Белые ночи".into()),
            }),
            tags: vec![TagRef {
                id: TagId(12),
                name: "Дача".into(),
                path: "Albums/Дача".into(),
            }],
            faces: vec![FaceInfo::example()],
            files: vec![
                MediaFileInfo::example(),
                MediaFileInfo {
                    id: Some(MediaFileId(88)),
                    role: FileRole::RawDevelopment,
                    file_name: "DSC_4211.JPG".into(),
                    rel_path: "2024/05/17/DSC_4211.JPG".into(),
                    size: 8_200_113,
                    format: MediaFormat::Jpeg,
                    width: Some(6000),
                    height: Some(4000),
                    sha256: None,
                    developer: Some(RawDeveloper::Camera),
                    current: true,
                },
            ],
            edits: Some(Edits::example()),
            developer: Some(RawDeveloper::Camera),
        }
    }
}

/// New capture time (Shotwell "adjust date and time").
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TakenAtInput {
    /// Wall-clock time.
    pub local: LocalDateTime,
    /// UTC offset in minutes; absent = unknown (the library default zone is used to
    /// derive the UTC instant).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_min: Option<i16>,
}

impl Example for TakenAtInput {
    fn example() -> Self {
        Self {
            local: LocalDateTime::example(),
            offset_min: Some(180),
        }
    }
}

/// `PATCH /media/{id}`: absent = unchanged, `null` = clear.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateMediaRequest {
    /// Title.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub title: Option<Option<String>>,
    /// Comment.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub comment: Option<Option<String>>,
    /// Rating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<Rating>,
    /// Flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flagged: Option<bool>,
    /// Hidden. Administrators only: the request is `403 forbidden`
    /// (`details.field = "hidden"`) for anybody else, whatever else it changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Capture time; `null` makes it unknown.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub taken_at: Option<Option<TakenAtInput>>,
    /// Location (manual; overrides EXIF and survives re-extraction).
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub location: Option<Option<GeoPoint>>,
    /// RAW developer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer: Option<RawDeveloper>,
    /// The file rendered as the item: the id of one of its `edited` or
    /// `raw_development` files (`files[].id`), or `null` for the master. Choosing a RAW
    /// development also sets `developer`; choosing the master of a RAW sets `embedded`.
    #[serde(
        default,
        deserialize_with = "double_option::deserialize",
        skip_serializing_if = "Option::is_none"
    )]
    pub current_file: Option<Option<MediaFileId>>,
}

impl Example for UpdateMediaRequest {
    fn example() -> Self {
        Self {
            title: Some(Some("Белые ночи".into())),
            comment: Some(None),
            rating: Some(Rating::MAX),
            ..Self::default()
        }
    }
}

string_enum! {
    /// Quarter-turn direction.
    pub enum RotateDirection {
        /// Clockwise.
        Cw => "cw",
        /// Counter-clockwise.
        Ccw => "ccw",
    }
}

string_enum! {
    /// Mirror axis.
    pub enum FlipAxis {
        /// Mirror left-right.
        Horizontal => "horizontal",
        /// Mirror top-bottom.
        Vertical => "vertical",
    }
}

/// A bulk operation: `"op"` names it and `"args"` carries its arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", content = "args", rename_all = "snake_case")]
pub enum BulkOp {
    /// Set rating.
    SetRating {
        /// Rating.
        rating: Rating,
    },
    /// Set flag.
    SetFlagged {
        /// Flag.
        flagged: bool,
    },
    /// Set hidden. Administrators only: `403 forbidden` (`details.field = "op"`) for
    /// anybody else, before anything is read.
    SetHidden {
        /// Hidden.
        hidden: bool,
    },
    /// Set or clear title.
    SetTitle {
        /// Title (`null` clears).
        title: Option<String>,
    },
    /// Set or clear comment.
    SetComment {
        /// Comment (`null` clears).
        comment: Option<String>,
    },
    /// Set the same capture time on all items.
    SetTakenAt {
        /// New time.
        taken_at: TakenAtInput,
    },
    /// Shift capture times by a number of seconds (Shotwell "shift by").
    ShiftTakenAt {
        /// Seconds, may be negative.
        seconds: i64,
    },
    /// Set or clear a manual location.
    SetLocation {
        /// Location (`null` clears).
        location: Option<GeoPoint>,
    },
    /// Set RAW developer (non-RAW items are skipped).
    SetDeveloper {
        /// Developer.
        developer: RawDeveloper,
    },
    /// Attach tags.
    AddTags {
        /// Tags.
        tags: Vec<TagId>,
    },
    /// Detach tags.
    RemoveTags {
        /// Tags.
        tags: Vec<TagId>,
    },
    /// Move to an existing event, or out of any event (`null`).
    SetEvent {
        /// Event.
        event: Option<EventId>,
    },
    /// Rotate by a quarter turn (updates the orientation edit; videos are skipped).
    Rotate {
        /// Direction.
        direction: RotateDirection,
    },
    /// Mirror (updates the orientation edit; videos are skipped).
    Flip {
        /// Axis.
        axis: FlipAxis,
    },
    /// Remove all edits.
    RevertEdits,
    /// Replace colour adjustments, keeping geometry; `null` clears (videos are skipped).
    SetAdjustments {
        /// Adjustments (`null` clears).
        adjustments: Option<Adjustments>,
    },
    /// Queues auto-enhance per photo (videos are skipped); `affected` = queued. Each
    /// photo's computed adjustments replace its colour adjustments, keeping geometry;
    /// results arrive via `/changes`.
    Enhance,
}

/// `POST /media/bulk`: `{"media": [...], "op": "...", "args": {...}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BulkRequest {
    /// Selected media.
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
    /// The operation.
    #[serde(flatten)]
    pub op: BulkOp,
}

impl Example for BulkRequest {
    fn example() -> Self {
        Self {
            media: MediaSelection::example().media,
            op: BulkOp::AddTags {
                tags: vec![TagId(12)],
            },
        }
    }
}

/// `PUT /media/{id}/edits`: the complete edit state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PutEditsRequest {
    /// New edit state (`Edits` with no operations reverts).
    pub edits: Edits,
    /// Optimistic concurrency: fail with `edit_conflict` unless the current
    /// `edits_rev` equals this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_rev: Option<u32>,
}

impl Example for PutEditsRequest {
    fn example() -> Self {
        Self {
            edits: Edits::example(),
            expected_rev: Some(2),
        }
    }
}

/// Edit state after `PUT`/`DELETE /media/{id}/edits`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EditsResponse {
    /// Current edits, `null` when unedited.
    pub edits: Option<Edits>,
    /// New revision (keys the derivative cache).
    pub edits_rev: u32,
}

impl Example for EditsResponse {
    fn example() -> Self {
        Self {
            edits: Some(Edits::example()),
            edits_rev: 3,
        }
    }
}

/// `POST /media/{id}/edits/enhance`: suggested adjustments (not applied).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct EnhanceResponse {
    /// Shotwell auto-enhance result.
    pub adjustments: Adjustments,
}

impl Example for EnhanceResponse {
    fn example() -> Self {
        Self {
            adjustments: Adjustments::example(),
        }
    }
}

/// `POST /media/{id}/versions?file_name=…` (body: the file bytes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AddVersionQuery {
    /// File name of the edited version.
    pub file_name: String,
}

impl Example for AddVersionQuery {
    fn example() -> Self {
        Self {
            file_name: "DSC_4211_edited.tif".into(),
        }
    }
}

/// `POST /media/remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RemoveMediaRequest {
    /// Media to remove from the library.
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
    /// Also move the files to the server trash directory (purged after retention).
    /// Removed hashes are recorded in `ignored_hashes` either way.
    pub delete_files: bool,
}

impl Example for RemoveMediaRequest {
    fn example() -> Self {
        Self {
            media: vec![MediaId(1203)],
            delete_files: false,
        }
    }
}

/// `{size}` of `/media/{id}/thumb/{size}`: `256` or `512`.
pub const THUMB_SIZES: [u32; 2] = [256, 512];

string_enum! {
    /// Which edit state a thumbnail or preview shows.
    pub enum PreviewEdits {
        /// The saved edits applied (default).
        Current => "current",
        /// The current file (master, RAW development or edited version) without the
        /// edit document: where the editor starts from.
        None => "none",
    }
}

/// `GET /media/{id}/thumb/{size}` and `/preview` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DerivativeQuery {
    /// Cache buster; the server ignores the value (send `edits_rev`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v: Option<u32>,
    /// `none` renders without the saved edits (default `current`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits: Option<PreviewEdits>,
}

impl Example for DerivativeQuery {
    fn example() -> Self {
        Self {
            v: Some(2),
            edits: None,
        }
    }
}

/// Longest edge (and default) of `POST /media/{id}/render-preview`.
pub const RENDER_PREVIEW_MAX_EDGE: u32 = 2048;

/// `POST /media/{id}/render-preview`: renders an unsaved edit document (JPEG, not
/// cached, nothing stored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RenderPreviewRequest {
    /// The edit state to render (`Edits` with no operations renders the unedited file).
    pub edits: Edits,
    /// Long-edge limit in pixels, 64…2048 (default 2048).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_edge: Option<u32>,
}

impl Example for RenderPreviewRequest {
    fn example() -> Self {
        Self {
            edits: Edits::example(),
            max_edge: Some(1024),
        }
    }
}

/// Most ids of one `GET /media/tags` request.
pub const MEDIA_TAGS_MAX_IDS: usize = 500;

/// `GET /media/tags?ids=1,2,3`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct MediaTagsQuery {
    /// Comma-separated media ids (at most 500).
    pub ids: String,
}

impl Example for MediaTagsQuery {
    fn example() -> Self {
        Self {
            ids: "1201,1202".into(),
        }
    }
}

/// The explicitly attached tags of one item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaTags {
    /// Media item.
    pub media_id: MediaId,
    /// Explicitly attached tags (ancestors are implied), sorted by path.
    pub tags: Vec<TagRef>,
}

/// `GET /media/tags` response: one entry per existing requested item, in request order
/// (unknown ids are left out).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct MediaTagsResponse {
    /// Items.
    pub items: Vec<MediaTags>,
}

impl Example for MediaTagsResponse {
    fn example() -> Self {
        Self {
            items: vec![MediaTags {
                media_id: MediaId(1201),
                tags: vec![TagRef {
                    id: TagId(12),
                    name: "Дача".into(),
                    path: "Albums/Дача".into(),
                }],
            }],
        }
    }
}

string_enum! {
    /// Which rendition to download or export.
    pub enum DownloadVariant {
        /// The master file, byte for byte.
        Original => "original",
        /// The current rendition. A download renders an edited photo as JPEG and sends
        /// anything else as stored (an unedited RAW as the RAW; videos always). An
        /// export renders more photos: see [`ExportOptions`].
        Current => "current",
    }
}

/// `GET /media/{id}/download` query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DownloadQuery {
    /// Variant (default `original`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<DownloadVariant>,
}

impl Example for DownloadQuery {
    fn example() -> Self {
        Self {
            variant: Some(DownloadVariant::Current),
        }
    }
}

string_enum! {
    /// File format of rendered export entries.
    pub enum ExportFormat {
        /// JPEG (`.jpg`).
        Jpeg => "jpeg",
        /// PNG, 8-bit RGB (`.png`).
        Png => "png",
        /// Uncompressed TIFF, 8-bit RGB (`.tif`).
        Tiff => "tiff",
        /// 24-bit BMP (`.bmp`).
        Bmp => "bmp",
    }
}

/// Export options. Everything but `variant` applies to `current` only and is ignored
/// for `original`.
///
/// A `current` photo is rendered (edits applied, then fitted and encoded) when it is
/// edited, when any of `format`, `max_dimension`, `max_width`, `max_height` or
/// `quality` is given, when `include_metadata` is `false`, when its current file is a
/// camera RAW (rendered from its embedded preview), or when its location in the
/// library may differ from the file's (set or cleared by hand, or supplied by a
/// device); otherwise its current file is sent as stored. A capture time changed in
/// the library does not by itself cause a render: the library does not record where
/// the time came from. Videos, and every file of an `original` export, are always sent as
/// stored with whatever metadata they contain. The size bounds apply together, as one
/// box, and never enlarge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExportOptions {
    /// Variant (default `original`).
    #[serde(default = "default_variant")]
    pub variant: DownloadVariant,
    /// File format of rendered entries (default `jpeg`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<ExportFormat>,
    /// Scale rendered entries so that neither side exceeds this many pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_dimension: Option<u32>,
    /// Scale rendered entries so the width is at most this many pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<u32>,
    /// Scale rendered entries so the height is at most this many pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<u32>,
    /// JPEG quality 1…100 (default 92); ignored by the other formats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<u8>,
    /// Metadata of `current` photos (default `true`). `true`: rendered JPEG and PNG
    /// entries get the photo file's EXIF (camera, exposure, …) with the library's
    /// capture time and location (no location: no GPS tags), `Orientation` reset to 1,
    /// the pixel dimensions set to the output's and the embedded thumbnail and maker
    /// note left out; nothing when the file has no EXIF, or when a JPEG's block would
    /// exceed one APP1 segment (64 KiB). `false`: every photo is rendered, without
    /// metadata. Rendered TIFF and BMP entries never carry metadata. Title, comment,
    /// tags and rating are not written.
    #[serde(default = "default_include_metadata")]
    pub include_metadata: bool,
}

fn default_variant() -> DownloadVariant {
    DownloadVariant::Original
}

fn default_include_metadata() -> bool {
    true
}

/// `POST /export`: streams `application/zip`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExportRequest {
    /// Media to export.
    #[schemars(length(max = 10000))]
    pub media: Vec<MediaId>,
    /// Options.
    pub options: ExportOptions,
}

impl Example for ExportRequest {
    fn example() -> Self {
        Self {
            media: MediaSelection::example().media,
            options: ExportOptions {
                variant: DownloadVariant::Current,
                format: Some(ExportFormat::Jpeg),
                max_dimension: Some(2048),
                max_width: None,
                max_height: None,
                quality: Some(90),
                include_metadata: true,
            },
        }
    }
}

/// `POST /export/tickets`: a short-lived, single-use download ticket for a ZIP export.
/// The browser then navigates to `url` (a plain `GET`, so the download streams to disk);
/// only the session that created the ticket can redeem it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ExportTicketResponse {
    /// The ticket (256 random bits, lowercase hex).
    pub ticket: String,
    /// Path to fetch, relative to the origin (`/api/v1/export/tickets/{ticket}`).
    pub url: String,
    /// The ticket is refused after this time.
    pub expires_at: Timestamp,
}

impl Example for ExportTicketResponse {
    fn example() -> Self {
        Self {
            ticket: "9f2c4e1a7b3d5f60819a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f70".into(),
            url: "/api/v1/export/tickets/9f2c4e1a7b3d5f60819a2b3c4d5e6f708192a3b4c5d6e7f8091a2b3c4d5e6f70"
                .into(),
            expires_at: example_time(60),
        }
    }
}

/// A set of media items with identical content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DuplicateGroup {
    /// The shared SHA-256 (or MD5 hex for items without SHA-256 yet).
    pub hash: String,
    /// The duplicates.
    pub media: Vec<MediaSummary>,
}

impl Example for DuplicateGroup {
    fn example() -> Self {
        let a = MediaSummary::example();
        let b = MediaSummary {
            id: MediaId(1305),
            ..MediaSummary::example()
        };
        Self {
            hash: example_sha256().to_string(),
            media: vec![a, b],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_request_wire_shape() {
        let r = BulkRequest::example();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"media": [1201, 1202, 1203], "op": "add_tags", "args": {"tags": [12]}})
        );
        assert_eq!(serde_json::from_value::<BulkRequest>(v).unwrap(), r);
        let revert: BulkRequest =
            serde_json::from_str(r#"{"media":[1],"op":"revert_edits"}"#).unwrap();
        assert_eq!(revert.op, BulkOp::RevertEdits);
        let paste = BulkRequest {
            media: vec![MediaId(1)],
            op: BulkOp::SetAdjustments {
                adjustments: Some(Adjustments {
                    exposure: 1.5,
                    ..Adjustments::default()
                }),
            },
        };
        let v = serde_json::to_value(&paste).unwrap();
        assert_eq!(v["op"], "set_adjustments");
        assert_eq!(v["args"]["adjustments"]["exposure"], 1.5);
        assert_eq!(serde_json::from_value::<BulkRequest>(v).unwrap(), paste);
        let clear: BulkRequest = serde_json::from_str(
            r#"{"media":[1],"op":"set_adjustments","args":{"adjustments":null}}"#,
        )
        .unwrap();
        assert_eq!(clear.op, BulkOp::SetAdjustments { adjustments: None });
        let enhance: BulkRequest = serde_json::from_str(r#"{"media":[1],"op":"enhance"}"#).unwrap();
        assert_eq!(enhance.op, BulkOp::Enhance);
        assert_eq!(
            serde_json::to_value(&enhance).unwrap(),
            serde_json::json!({"media": [1], "op": "enhance"})
        );
    }

    #[test]
    fn patch_taken_at_null_differs_from_absent() {
        let absent: UpdateMediaRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.taken_at, None);
        let null: UpdateMediaRequest = serde_json::from_str(r#"{"taken_at":null}"#).unwrap();
        assert_eq!(null.taken_at, Some(None));
        let set: UpdateMediaRequest =
            serde_json::from_str(r#"{"taken_at":{"local":"2024-05-17T15:00:00"}}"#).unwrap();
        assert!(matches!(set.taken_at, Some(Some(_))));
    }

    #[test]
    fn media_detail_flattens_summary() {
        let d = MediaDetail::example();
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["id"], 1201);
        assert_eq!(v["files"][0]["role"], "master");
        assert_eq!(serde_json::from_value::<MediaDetail>(v).unwrap(), d);
    }

    #[test]
    fn patch_null_clears() {
        let r: UpdateMediaRequest =
            serde_json::from_str(r#"{"title":null,"location":{"lat":1,"lon":2}}"#).unwrap();
        assert_eq!(r.title, Some(None));
        assert_eq!(r.comment, None);
        assert!(matches!(r.location, Some(Some(_))));
        let v = serde_json::to_value(UpdateMediaRequest::example()).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"title": "Белые ночи", "comment": null, "rating": 5})
        );
    }

    #[test]
    fn export_defaults() {
        let r: ExportRequest = serde_json::from_str(r#"{"media":[1],"options":{}}"#).unwrap();
        assert_eq!(r.options.variant, DownloadVariant::Original);
        assert!(r.options.include_metadata);
        assert_eq!(r.options.format, None);
        assert_eq!((r.options.max_width, r.options.max_height), (None, None));
        let r: ExportRequest = serde_json::from_str(
            r#"{"media":[1],"options":{"variant":"current","format":"png","max_width":800,"max_height":600}}"#,
        )
        .unwrap();
        assert_eq!(r.options.format, Some(ExportFormat::Png));
        assert_eq!(
            (r.options.max_width, r.options.max_height),
            (Some(800), Some(600))
        );
        assert!(
            serde_json::from_str::<ExportRequest>(r#"{"media":[1],"options":{"format":"gif"}}"#)
                .is_err()
        );
    }
}
