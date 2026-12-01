//! The import plan: everything the commit transaction needs, derived before it from
//! the media worker's metadata, the client's `client_meta` and the configuration.
//! Serialised into the placement journal, so recovery can finish an import without the
//! worker.

use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use gallery_media::Metadata;
use gallery_media::metadata::CaptureTime;
use gallery_media::video::Playability;
use gallery_types::api::media::TakenAtInput;
use gallery_types::client_meta::{ClientMeta, ResourceRole};
use gallery_types::time::MAX_OFFSET_MIN;
use gallery_types::{
    DeviceId, GeoPoint, LocalDate, LocalDateTime, MediaFormat, MediaId, MediaKind, Orientation,
    Sha256Digest, TakenAt, Timestamp, UploadId, UserId,
};

use super::error::{IngestError, IngestResult};
use super::hash::Digests;
use super::naming;
use crate::settings::resolve_taken;

/// Where an import comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Origin {
    /// A finished upload (`/uploads`), by a device or a browser session.
    Upload {
        /// Upload row.
        upload_id: UploadId,
        /// Uploading user.
        user_id: UserId,
        /// Uploading device (`None` for browser sessions).
        device_id: Option<DeviceId>,
        /// Hash of the upload token that authorised this finish; the commit, also a
        /// replay from the journal after a crash, requires the row to still hold it.
        /// `None` only in a journal entry written before this field existed: then
        /// any live token is accepted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        token_hash: Option<[u8; 32]>,
    },
    /// `gallery import <paths>`.
    Cli,
    /// The reconcile job (a file that appeared in the tree).
    Reconcile,
}

impl Origin {
    /// `import_rolls.source`.
    pub fn roll_source(&self) -> &'static str {
        match self {
            Origin::Upload {
                device_id: Some(_), ..
            } => "device",
            Origin::Upload { .. } => "web",
            Origin::Cli => "cli",
            Origin::Reconcile => "reconcile",
        }
    }

    /// Priority of the follow-up jobs (fresh uploads beat backfill).
    pub fn job_priority(&self) -> i32 {
        use gallery_db::jobs::priority;
        match self {
            Origin::Upload { .. } => priority::INTERACTIVE,
            Origin::Cli => priority::NORMAL,
            Origin::Reconcile => priority::BACKFILL,
        }
    }

    /// The uploading user and device.
    pub fn uploader(&self) -> (Option<UserId>, Option<DeviceId>) {
        match self {
            Origin::Upload {
                user_id, device_id, ..
            } => (Some(*user_id), *device_id),
            _ => (None, None),
        }
    }

    /// The upload row.
    pub fn upload_id(&self) -> Option<UploadId> {
        match self {
            Origin::Upload { upload_id, .. } => Some(*upload_id),
            _ => None,
        }
    }

    /// The token hash that authorised the finish, when known.
    pub fn upload_token_hash(&self) -> Option<[u8; 32]> {
        match self {
            Origin::Upload { token_hash, .. } => *token_hash,
            _ => None,
        }
    }
}

/// Facts of one file to import.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImportPlan {
    /// Origin.
    pub origin: Origin,
    /// Photo or video.
    pub kind: MediaKind,
    /// Format.
    pub format: MediaFormat,
    /// Name to store under (sanitised; collision suffixes are added at placement).
    pub file_name: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256.
    pub sha256: Sha256Digest,
    /// MD5.
    pub md5: [u8; 16],
    /// Stored width.
    pub width: Option<u32>,
    /// Stored height.
    pub height: Option<u32>,
    /// EXIF orientation.
    pub orientation: Orientation,
    /// Video duration.
    pub duration_ms: Option<u64>,
    /// Capture time.
    pub taken: Option<TakenAt>,
    /// Date the target directory is derived from.
    pub dir_date: LocalDate,
    /// File modification time.
    pub file_mtime: Option<Timestamp>,
    /// Camera make.
    pub camera_make: Option<String>,
    /// Camera model.
    pub camera_model: Option<String>,
    /// Lens.
    pub lens: Option<String>,
    /// ISO.
    pub iso: Option<u32>,
    /// f-number.
    pub aperture: Option<f64>,
    /// Exposure time, seconds.
    pub shutter_s: Option<f64>,
    /// Focal length, mm.
    pub focal_mm: Option<f64>,
    /// Position.
    pub location: Option<GeoPoint>,
    /// `exif` or `device`.
    pub location_source: Option<String>,
    /// Title from the file.
    pub title: Option<String>,
    /// Caption from the file.
    pub comment: Option<String>,
    /// Rating from the file (−1…5).
    pub rating: i8,
    /// A browser cannot play the video as is.
    pub needs_transcode: bool,
    /// Resource role of the file within its phone asset.
    pub role: ResourceRole,
    /// Device-local asset id.
    pub local_id: Option<String>,
    /// Cloud asset id.
    pub cloud_id: Option<String>,
    /// Explicit item to attach a non-original resource to (web uploads).
    pub attach_to: Option<MediaId>,
    /// Album names.
    pub albums: Vec<String>,
    /// Album ids parallel to `albums` (empty: none sent).
    #[serde(default)]
    pub album_ids: Vec<String>,
    /// Live Photo pairing id.
    #[serde(default)]
    pub live_photo_id: Option<String>,
    /// Favourite on the device.
    pub favorite: bool,
    /// Hidden on the device.
    pub hidden: bool,
    /// Screenshot.
    pub screenshot: bool,
    /// Burst group.
    pub burst_id: Option<String>,
    /// Picked frame of its burst.
    pub burst_picked: bool,
    /// Whether identical content already in the library makes this a duplicate
    /// (uploads, CLI copies) or a separate item (files found in the tree).
    pub dedupe: bool,
    /// Tag paths (`/`-separated) from the file's XMP keywords, attached to a new item.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Apple content identifier of a Live Photo's still or movie, from the file.
    #[serde(default)]
    pub content_id: Option<String>,
}

/// Inputs of [`build`].
#[derive(Debug)]
pub struct PlanInput<'a> {
    /// Origin.
    pub origin: Origin,
    /// Worker metadata.
    pub metadata: &'a Metadata,
    /// Worker playability decision (videos).
    pub playability: Option<&'a Playability>,
    /// Digests of the bytes.
    pub digests: Digests,
    /// Client or source file name.
    pub file_name: &'a str,
    /// File modification time.
    pub mtime: Option<Timestamp>,
    /// Client facts.
    pub client_meta: &'a ClientMeta,
    /// Library default zone.
    pub default_tz: &'a TimeZone,
    /// Import time.
    pub now: Timestamp,
    /// See [`ImportPlan::dedupe`].
    pub dedupe: bool,
}

/// A video's duration in milliseconds from its probe.
pub fn video_duration_ms(md: &Metadata) -> Option<u64> {
    md.video
        .as_ref()
        .and_then(|v| v.duration_s)
        .filter(|d| d.is_finite() && *d >= 0.0)
        .map(|d| (d * 1000.0).round() as u64)
}

/// Builds the plan; [`IngestError::Unsupported`] for files that are neither a photo
/// nor a video the server can import.
pub fn build(input: PlanInput<'_>) -> IngestResult<ImportPlan> {
    let md = input.metadata;
    let cm = input.client_meta;
    let (Some(kind), Some(format)) = (md.kind, md.format) else {
        return Err(IngestError::Unsupported(
            "not a recognised photo or video".into(),
        ));
    };
    if matches!(
        format,
        MediaFormat::Xmp | MediaFormat::Aae | MediaFormat::Other
    ) {
        return Err(IngestError::Unsupported(format!(
            "{format} files are not media"
        )));
    }
    let tz_hint = ZoneHint::from_meta(cm);
    let taken = md
        .taken
        .and_then(|t| resolve_capture(t, &tz_hint, input.default_tz))
        .or_else(|| {
            cm.taken_at.and_then(|utc| {
                resolve_capture(
                    CaptureTime {
                        local: None,
                        offset_min: None,
                        utc: Some(utc),
                    },
                    &tz_hint,
                    input.default_tz,
                )
            })
        });
    let dir_date = match taken {
        Some(t) => t.local.date(),
        None => local_date_of(input.mtime.unwrap_or(input.now), input.default_tz)
            .or_else(|| local_date_of(input.now, input.default_tz))
            .unwrap_or(LocalDate(time::Date::MIN)),
    };
    let (location, location_source) = match md.gps.filter(|g| g.validate().is_ok()) {
        Some(g) => (Some(g), Some("exif".to_owned())),
        None => match cm.location.filter(|g| g.validate().is_ok()) {
            Some(g) => (Some(g), Some("device".to_owned())),
            None => (None, None),
        },
    };
    let needs_transcode = kind == MediaKind::Video
        && matches!(input.playability, Some(Playability::Transcode { .. }));
    let duration_ms = if kind == MediaKind::Video {
        video_duration_ms(md)
    } else {
        None
    };
    let positive = |v: Option<f64>| v.filter(|x| x.is_finite() && *x > 0.0);
    Ok(ImportPlan {
        origin: input.origin,
        kind,
        format,
        file_name: naming::sanitize_name(input.file_name, format),
        size: input.digests.size,
        sha256: input.digests.sha256,
        md5: input.digests.md5,
        width: md.width.filter(|w| *w > 0),
        height: md.height.filter(|h| *h > 0),
        orientation: md.orientation.unwrap_or_default(),
        duration_ms,
        taken,
        dir_date,
        file_mtime: input.mtime,
        camera_make: clean_text(md.camera_make.as_deref(), 200),
        camera_model: clean_text(md.camera_model.as_deref(), 200),
        lens: clean_text(md.lens.as_deref(), 200),
        iso: md.iso.filter(|i| *i > 0),
        aperture: positive(md.aperture),
        shutter_s: positive(md.shutter_s),
        focal_mm: positive(md.focal_mm),
        location,
        location_source,
        title: crate::media::normalize_title(md.title.as_deref())
            .ok()
            .flatten(),
        comment: crate::media::normalize_comment(md.caption.as_deref())
            .ok()
            .flatten(),
        rating: md.rating.map_or(0, |r| r.get()),
        needs_transcode,
        role: cm.resource_role.unwrap_or(ResourceRole::Original),
        local_id: cm.local_id.clone(),
        cloud_id: cm.cloud_id.clone(),
        attach_to: cm.attach_to,
        albums: cm.albums.clone(),
        album_ids: cm.album_ids.clone(),
        live_photo_id: cm.live_photo_id.clone(),
        favorite: cm.favorite.unwrap_or(false),
        hidden: cm.hidden.unwrap_or(false),
        screenshot: cm.screenshot.unwrap_or(false),
        burst_id: cm.burst_id.clone(),
        burst_picked: cm.burst_picked.unwrap_or(false),
        dedupe: input.dedupe,
        keywords: keyword_paths(md),
        content_id: md.content_id.clone(),
    })
}

/// Most keyword tags taken from one file.
pub const MAX_KEYWORD_TAGS: usize = 100;

/// The tag paths of a file's XMP keywords: each hierarchical keyword (`A|B|C`) is the
/// path `A/B/C`; a flat `dc:subject` keyword is a root tag unless it names a segment of
/// a hierarchical keyword (Lightroom and Shotwell repeat every segment there). A `/`
/// inside a keyword stays part of its segment. Deduplicated by tag key, capped at
/// [`MAX_KEYWORD_TAGS`].
pub fn keyword_paths(md: &Metadata) -> Vec<String> {
    use gallery_types::tags::name_key;
    let mut segments_seen = std::collections::HashSet::new();
    let mut paths: Vec<String> = Vec::new();
    let mut keys = std::collections::HashSet::new();
    let mut push = |path: String, paths: &mut Vec<String>| {
        if paths.len() < MAX_KEYWORD_TAGS && keys.insert(name_key(&path)) {
            paths.push(path);
        }
    };
    for h in &md.hierarchical_keywords {
        let segs: Vec<String> = h
            .split('|')
            .map(crate::sync::albums::tag_segment)
            .filter(|s| !s.is_empty())
            .collect();
        if segs.is_empty() {
            continue;
        }
        for s in &segs {
            segments_seen.insert(name_key(s));
        }
        push(segs.join("/"), &mut paths);
    }
    for k in &md.keywords {
        let seg = crate::sync::albums::tag_segment(k);
        if seg.is_empty() || segments_seen.contains(&name_key(&seg)) {
            continue;
        }
        push(seg, &mut paths);
    }
    paths
}

fn clean_text(s: Option<&str>, max: usize) -> Option<String> {
    let t = s?.trim();
    if t.is_empty() {
        return None;
    }
    Some(t.chars().filter(|c| !c.is_control()).take(max).collect())
}

/// What the client says about the capture zone.
#[derive(Debug, Default)]
pub struct ZoneHint {
    offset_min: Option<i16>,
    zone: Option<TimeZone>,
}

impl ZoneHint {
    /// From `client_meta.utc_offset_min` / `client_meta.time_zone` (invalid values are
    /// ignored).
    pub fn from_meta(cm: &ClientMeta) -> ZoneHint {
        ZoneHint {
            offset_min: cm.utc_offset_min.filter(|o| o.abs() <= MAX_OFFSET_MIN),
            zone: cm
                .time_zone
                .as_deref()
                .filter(|z| !z.is_empty() && z.len() <= 64)
                .and_then(|z| TimeZone::get(z).ok()),
        }
    }

    fn offset_at(&self, utc: Timestamp) -> Option<i16> {
        if let Some(o) = self.offset_min {
            return Some(o);
        }
        let tz = self.zone.as_ref()?;
        let ts = jiff::Timestamp::from_millisecond(utc.as_unix_ms()).ok()?;
        let secs = tz.to_offset(ts).seconds();
        i16::try_from(secs / 60).ok()
    }
}

fn offset_of(min: i16) -> Option<time::UtcOffset> {
    time::UtcOffset::from_whole_seconds(i32::from(min) * 60).ok()
}

fn local_at(utc: Timestamp, offset_min: i16) -> Option<LocalDateTime> {
    let odt = utc
        .to_offset_date_time()
        .ok()?
        .checked_to_offset(offset_of(offset_min)?)?;
    Some(LocalDateTime(time::PrimitiveDateTime::new(
        odt.date(),
        odt.time(),
    )))
}

fn zone_offset_at(tz: &TimeZone, utc: Timestamp) -> Option<i16> {
    let ts = jiff::Timestamp::from_millisecond(utc.as_unix_ms()).ok()?;
    i16::try_from(tz.to_offset(ts).seconds() / 60).ok()
}

fn local_date_of(utc: Timestamp, tz: &TimeZone) -> Option<LocalDate> {
    let off = zone_offset_at(tz, utc)?;
    local_at(utc, off).map(|l| l.date())
}

/// Resolves a recorded capture time into the stored form (DESIGN.md §4.2 "Times"):
///
/// * wall clock + recorded offset → exact;
/// * wall clock only → the client's offset or zone when given (offset known), else the
///   library default zone (offset unknown);
/// * instant only (QuickTime) → local time from the client's offset/zone (known),
///   else from the default zone (unknown).
pub fn resolve_capture(t: CaptureTime, hint: &ZoneHint, default_tz: &TimeZone) -> Option<TakenAt> {
    match (t.local, t.offset_min, t.utc) {
        (Some(local), Some(off), _) => resolve_taken(
            &TakenAtInput {
                local,
                offset_min: Some(off),
            },
            default_tz,
        )
        .ok(),
        (Some(local), None, _) => {
            if let Some(off) = hint.offset_min {
                return resolve_taken(
                    &TakenAtInput {
                        local,
                        offset_min: Some(off),
                    },
                    default_tz,
                )
                .ok();
            }
            if let Some(tz) = &hint.zone {
                let t = resolve_taken(
                    &TakenAtInput {
                        local,
                        offset_min: None,
                    },
                    tz,
                )
                .ok()?;
                return Some(TakenAt {
                    offset_min: zone_offset_at(tz, t.utc),
                    ..t
                });
            }
            resolve_taken(
                &TakenAtInput {
                    local,
                    offset_min: None,
                },
                default_tz,
            )
            .ok()
        }
        (None, _, Some(utc)) => match hint.offset_at(utc) {
            Some(off) => Some(TakenAt {
                utc,
                offset_min: Some(off),
                local: local_at(utc, off)?,
            }),
            None => {
                let off = zone_offset_at(default_tz, utc)?;
                Some(TakenAt {
                    utc,
                    offset_min: None,
                    local: local_at(utc, off)?,
                })
            }
        },
        (None, _, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_journal_keeps_the_token_a_finish_was_started_with() {
        let origin = Origin::Upload {
            upload_id: UploadId(7),
            user_id: UserId(1),
            device_id: None,
            token_hash: Some([9; 32]),
        };
        let json = serde_json::to_string(&origin).unwrap();
        let back: Origin = serde_json::from_str(&json).unwrap();
        assert_eq!(back, origin);
        assert_eq!(back.upload_token_hash(), Some([9; 32]));
        // An entry journaled before the hash was recorded still reads, without one.
        let old: Origin = serde_json::from_str(
            r#"{"source":"upload","upload_id":7,"user_id":1,"device_id":null}"#,
        )
        .unwrap();
        assert_eq!(old.upload_id(), Some(UploadId(7)));
        assert_eq!(old.upload_token_hash(), None);
    }

    #[test]
    fn keywords_become_tag_paths() {
        let md = Metadata {
            keywords: vec![
                "Places".into(),
                "Питер".into(),
                "AC/DC".into(),
                "кот".into(),
                "КОТ".into(),
                " ".into(),
            ],
            hierarchical_keywords: vec!["Places|Россия|Питер".into(), "Music|AC/DC".into()],
            ..Metadata::default()
        };
        assert_eq!(
            keyword_paths(&md),
            vec!["Places/Россия/Питер", "Music/AC∕DC", "кот"]
        );
        let many = Metadata {
            keywords: (0..500).map(|i| format!("k{i}")).collect(),
            ..Metadata::default()
        };
        assert_eq!(keyword_paths(&many).len(), MAX_KEYWORD_TAGS);
    }

    fn ct(local: Option<&str>, off: Option<i16>, utc: Option<&str>) -> CaptureTime {
        CaptureTime {
            local: local.map(|l| l.parse().unwrap()),
            offset_min: off,
            utc: utc.map(|u| u.parse().unwrap()),
        }
    }

    #[test]
    fn capture_time_resolution() {
        let msk = TimeZone::get("Europe/Moscow").unwrap();
        let none = ZoneHint::default();
        let t = resolve_capture(
            ct(Some("2024-05-17T12:30:00"), Some(120), None),
            &none,
            &msk,
        )
        .unwrap();
        assert_eq!(t.utc, "2024-05-17T10:30:00Z".parse().unwrap());
        assert_eq!(t.offset_min, Some(120));

        let t = resolve_capture(ct(Some("2024-05-17T12:30:00"), None, None), &none, &msk).unwrap();
        assert_eq!(t.utc, "2024-05-17T09:30:00Z".parse().unwrap());
        assert_eq!(t.offset_min, None, "default zone: offset unknown");

        let hint = ZoneHint::from_meta(&ClientMeta {
            time_zone: Some("Asia/Tokyo".into()),
            ..ClientMeta::default()
        });
        let t = resolve_capture(ct(Some("2024-05-17T12:30:00"), None, None), &hint, &msk).unwrap();
        assert_eq!(t.utc, "2024-05-17T03:30:00Z".parse().unwrap());
        assert_eq!(t.offset_min, Some(540));

        let t = resolve_capture(ct(None, None, Some("2024-05-17T10:00:00Z")), &hint, &msk).unwrap();
        assert_eq!(t.local.to_string(), "2024-05-17T19:00:00");
        assert_eq!(t.offset_min, Some(540));

        let t = resolve_capture(ct(None, None, Some("2024-05-17T10:00:00Z")), &none, &msk).unwrap();
        assert_eq!(t.local.to_string(), "2024-05-17T13:00:00");
        assert_eq!(t.offset_min, None);
        assert!(resolve_capture(ct(None, None, None), &none, &msk).is_none());
    }
}
