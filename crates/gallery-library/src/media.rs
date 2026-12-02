//! Media detail and mutations. Every mutation runs inside the caller's write
//! transaction and appends `change_log` rows for what it changed.

use std::path::PathBuf;

use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, Row, params};

use gallery_types::api::faces::FaceInfo;
use gallery_types::api::media::{
    BulkOp, DeviceRef, EditsResponse, EventRef, ExifInfo, FlipAxis, MediaDetail, MediaFileInfo,
    MediaOriginInfo, PlaceRef, RotateDirection, TakenAtInput, UpdateMediaRequest,
};
use gallery_types::{
    Adjustments, ChangeEntity, ChangeOp, Edits, EventId, FaceBox, FileRole, GeoPoint, Md5Digest,
    MediaFileId, MediaFormat, MediaId, MediaKind, MediaOrigin, Orientation, PlaceId, Rating,
    RawDeveloper, RootId, Sha256Digest, TakenAt, Timestamp, Visibility,
};

use gallery_db::changelog::ChangeScope;

use crate::error::{Error, Result};
use crate::events;
use crate::files::FileLocation;
use crate::rows::{SUMMARY_COLS, dedup_ids, parse_edits, summary_from_row};
use crate::settings::{resolve_taken, shift_taken};
use crate::tags::{self, TagTree, split_existing};

/// Longest accepted title, in characters.
pub const MAX_TITLE_CHARS: usize = 1000;
/// Longest accepted comment, in characters.
pub const MAX_COMMENT_CHARS: usize = 65_536;
/// Largest accepted capture-time shift (±200 years), in seconds.
pub const MAX_SHIFT_SECS: i64 = 200 * 366 * 86_400;

/// Outcome of a bulk mutation over one chunk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BulkOutcome {
    /// Items actually changed.
    pub changed: Vec<MediaId>,
    /// Items that do not exist or to which the operation does not apply.
    pub skipped: Vec<MediaId>,
}

impl BulkOutcome {
    /// Appends another chunk's outcome.
    pub fn extend(&mut self, other: BulkOutcome) {
        self.changed.extend(other.changed);
        self.skipped.extend(other.skipped);
    }
}

/// Normalises a title: trimmed, empty = none, no control characters.
pub fn normalize_title(raw: Option<&str>) -> Result<Option<String>> {
    let Some(t) = raw.map(str::trim).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if t.chars().count() > MAX_TITLE_CHARS {
        return Err(Error::invalid("title", "too long"));
    }
    if t.chars().any(char::is_control) {
        return Err(Error::invalid("title", "contains control characters"));
    }
    Ok(Some(t.to_owned()))
}

/// Normalises a comment: trimmed, empty = none; newlines and tabs allowed.
pub fn normalize_comment(raw: Option<&str>) -> Result<Option<String>> {
    let Some(c) = raw.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(None);
    };
    if c.chars().count() > MAX_COMMENT_CHARS {
        return Err(Error::invalid("comment", "too long"));
    }
    if c.chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
    {
        return Err(Error::invalid("comment", "contains control characters"));
    }
    Ok(Some(c.to_owned()))
}

const DETAIL_EXTRA: &str = "m.file_name, m.size, m.comment, m.imported_at, m.file_mtime, \
    m.import_roll_id, m.camera_make, m.camera_model, m.lens, m.iso, m.aperture, m.shutter_s, \
    m.focal_mm, m.lat, m.lon, m.alt, m.place_id, m.developer, m.root_id, m.rel_path, m.sha256, \
    m.current_file_id, m.width, m.height";

const B: usize = 20;

struct DetailRow {
    detail: MediaDetail,
    place: Option<PlaceId>,
    master_width: Option<u32>,
    master_height: Option<u32>,
    rel_path: String,
    sha256: Option<Sha256Digest>,
    current_file: Option<MediaFileId>,
}

fn opt_u32(v: Option<i64>) -> Option<u32> {
    v.and_then(|v| u32::try_from(v).ok())
}

fn detail_row(r: &Row<'_>) -> rusqlite::Result<DetailRow> {
    let summary = summary_from_row(r, 0)?;
    let lat: Option<f64> = r.get(B + 13)?;
    let lon: Option<f64> = r.get(B + 14)?;
    let alt: Option<f64> = r.get(B + 15)?;
    let location = lat.zip(lon).map(|(lat, lon)| GeoPoint { lat, lon, alt });
    let detail = MediaDetail {
        file_name: r.get(B)?,
        size: u64::try_from(r.get::<_, i64>(B + 1)?).unwrap_or(0),
        orientation: r.get::<_, Orientation>(8)?,
        comment: r.get(B + 2)?,
        imported_at: r.get(B + 3)?,
        file_mtime: r.get(B + 4)?,
        import_roll_id: r.get(B + 5)?,
        // Filled by `detail` (`origin_of`).
        origin: MediaOriginInfo {
            source: MediaOrigin::Other,
            device: None,
        },
        exif: ExifInfo {
            camera_make: r.get(B + 6)?,
            camera_model: r.get(B + 7)?,
            lens: r.get(B + 8)?,
            iso: opt_u32(r.get(B + 9)?),
            aperture: r.get(B + 10)?,
            shutter_s: r.get(B + 11)?,
            focal_mm: r.get(B + 12)?,
        },
        location,
        place: None,
        event: None,
        tags: Vec::new(),
        faces: Vec::new(),
        files: Vec::new(),
        edits: parse_edits(9, r.get(9)?)?,
        developer: r.get::<_, Option<RawDeveloper>>(B + 17)?,
        summary,
    };
    Ok(DetailRow {
        detail,
        place: r.get(B + 16)?,
        rel_path: r.get(B + 19)?,
        sha256: r.get(B + 20)?,
        current_file: r.get(B + 21)?,
        master_width: opt_u32(r.get(B + 22)?),
        master_height: opt_u32(r.get(B + 23)?),
    })
}

/// Where item `id` was imported from (`crate::query::ORIGIN_CASE`), with its uploading
/// device while that still exists.
fn origin_of(conn: &Connection, id: MediaId) -> Result<MediaOriginInfo> {
    Ok(conn.query_row(
        &format!(
            "SELECT {}, d.id, d.name, d.revoked_at IS NOT NULL \
             FROM media m LEFT JOIN import_rolls ir ON ir.id = m.import_roll_id \
             LEFT JOIN devices d ON d.id = ir.device_id AND ir.source = 'device' \
             WHERE m.id = ?1",
            crate::query::ORIGIN_CASE
        ),
        [id],
        |r| {
            let source: MediaOrigin = r.get(0)?;
            let device = match (r.get(1)?, r.get::<_, Option<String>>(2)?) {
                (Some(id), Some(name)) if source == MediaOrigin::Device => Some(DeviceRef {
                    id,
                    name,
                    revoked: r.get(3)?,
                }),
                _ => None,
            };
            Ok(MediaOriginInfo { source, device })
        },
    )?)
}

fn file_name_of(rel: &str) -> String {
    rel.rsplit('/').next().unwrap_or(rel).to_owned()
}

/// `NotFound("media")` unless item `id` exists and `vis` may see it: to a caller that
/// does not see hidden items, a hidden item is answered exactly like an absent one.
/// Every by-id operation of a caller calls this first, in its own transaction.
pub fn require_visible(conn: &Connection, id: MediaId, vis: Visibility) -> Result<()> {
    if crate::query::media_exists(conn, id, vis)? {
        Ok(())
    } else {
        Err(Error::NotFound("media"))
    }
}

/// `GET /media/{id}`.
pub fn detail(conn: &Connection, id: MediaId) -> Result<MediaDetail> {
    let row = conn
        .query_row(
            &format!("SELECT {SUMMARY_COLS}, {DETAIL_EXTRA} FROM media m WHERE m.id = ?1"),
            [id],
            detail_row,
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    let mut d = row.detail;
    d.origin = origin_of(conn, id)?;
    if let Some(place) = row.place {
        d.place = conn
            .query_row(
                "SELECT id, name, country FROM places WHERE id = ?1",
                [place],
                |r| {
                    Ok(PlaceRef {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        country: r.get(2)?,
                    })
                },
            )
            .optional()?;
    }
    if let Some(event) = d.summary.event_id {
        d.event = conn
            .query_row("SELECT id, name FROM events WHERE id = ?1", [event], |r| {
                Ok(EventRef {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })
            .optional()?;
    }
    let tree = TagTree::load(conn)?;
    d.tags = tags::tags_of(conn, &tree, id)?;
    let mut stmt = conn.prepare_cached(
        "SELECT f.id, f.media_id, f.box_x, f.box_y, f.box_w, f.box_h, f.state, f.source, \
                f.person_id, p.name, f.score, f.quality \
         FROM faces f LEFT JOIN persons p ON p.id = f.person_id WHERE f.media_id = ?1 ORDER BY f.id",
    )?;
    d.faces = stmt
        .query_map([id], |r| {
            Ok(FaceInfo {
                id: r.get(0)?,
                media_id: r.get(1)?,
                bbox: FaceBox {
                    x: r.get::<_, f64>(2)? as f32,
                    y: r.get::<_, f64>(3)? as f32,
                    w: r.get::<_, f64>(4)? as f32,
                    h: r.get::<_, f64>(5)? as f32,
                },
                state: r.get(6)?,
                source: r.get(7)?,
                person_id: r.get(8)?,
                person_name: r.get(9)?,
                score: r.get::<_, Option<f64>>(10)?.map(|v| v as f32),
                quality: r.get::<_, Option<f64>>(11)?.map(|v| v as f32),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    d.files.push(MediaFileInfo {
        id: None,
        role: FileRole::Master,
        file_name: d.file_name.clone(),
        rel_path: row.rel_path,
        size: d.size,
        format: d.summary.format,
        width: row.master_width,
        height: row.master_height,
        sha256: row.sha256,
        developer: None,
        current: row.current_file.is_none(),
    });
    let mut stmt = conn.prepare_cached(
        "SELECT id, role, rel_path, size, format, width, height, sha256, developer \
         FROM media_files WHERE media_id = ?1 ORDER BY id",
    )?;
    let others = stmt
        .query_map([id], |r| {
            let fid: MediaFileId = r.get(0)?;
            let rel: String = r.get(2)?;
            Ok(MediaFileInfo {
                id: Some(fid),
                role: r.get(1)?,
                file_name: file_name_of(&rel),
                rel_path: rel,
                size: u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
                format: r.get(4)?,
                width: opt_u32(r.get(5)?),
                height: opt_u32(r.get(6)?),
                sha256: r.get(7)?,
                developer: r.get(8)?,
                current: row.current_file == Some(fid),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    d.files.extend(others);
    Ok(d)
}

/// Where a media item's bytes are and what they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredFile {
    /// Location beneath its root.
    pub location: FileLocation,
    /// File name for `Content-Disposition` / ZIP entries.
    pub file_name: String,
    /// Format.
    pub format: MediaFormat,
    /// Size in bytes as recorded.
    pub size: u64,
    /// Content hash, when known.
    pub sha256: Option<Sha256Digest>,
    /// Recorded missing on disk.
    pub offline: bool,
}

/// The rendition `GET /media/{id}/download?variant=current` and exports serve.
#[derive(Debug, Clone, PartialEq)]
pub enum CurrentFile {
    /// A stored file is the current rendition (no edits).
    Stored(StoredFile),
    /// Edits must be rendered from `source`.
    Render {
        /// File the edits apply to.
        source: StoredFile,
        /// The edits.
        edits: Edits,
        /// Edit revision.
        edits_rev: u32,
    },
}

fn root_path_of(conn: &Connection, root: RootId) -> Result<PathBuf> {
    crate::roots::root_path(conn, root)
}

/// The master file of a media item.
pub fn master_file(conn: &Connection, id: MediaId) -> Result<StoredFile> {
    type R = (
        RootId,
        String,
        String,
        MediaFormat,
        i64,
        Option<Sha256Digest>,
        bool,
    );
    let (root, rel, name, format, size, sha256, offline): R = conn
        .query_row(
            "SELECT root_id, rel_path, file_name, format, size, sha256, offline FROM media WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    Ok(StoredFile {
        location: FileLocation {
            root: root_path_of(conn, root)?,
            rel_path: rel,
        },
        file_name: name,
        format,
        size: u64::try_from(size).unwrap_or(0),
        sha256,
        offline,
    })
}

/// The current rendition: the selected development/edited file or the master, and
/// whether edits must be rendered on top.
pub fn current_file(conn: &Connection, id: MediaId) -> Result<CurrentFile> {
    let (current, edits_json, rev): (Option<MediaFileId>, Option<String>, i64) = conn
        .query_row(
            "SELECT current_file_id, edits_json, edits_rev FROM media WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    let source = match current {
        None => master_file(conn, id)?,
        Some(fid) => file_row(conn, id, fid)?.ok_or(Error::NotFound("file"))?.1,
    };
    match parse_edits(0, edits_json)? {
        Some(edits) if !edits.is_identity() => Ok(CurrentFile::Render {
            source,
            edits,
            edits_rev: u32::try_from(rev).unwrap_or(u32::MAX),
        }),
        _ => Ok(CurrentFile::Stored(source)),
    }
}

/// What `GET /media/{id}/download?variant=current` and exports of `current` deliver:
/// [`current_file`], except that a video is always its stored file (only photos are
/// rendered; a video's edits orient its poster frame).
pub fn delivered_current(conn: &Connection, id: MediaId) -> Result<CurrentFile> {
    match current_file(conn, id)? {
        CurrentFile::Render { source, .. } if !is_photo(conn, id)? => {
            Ok(CurrentFile::Stored(source))
        }
        f => Ok(f),
    }
}

/// The item's location, as the library records it.
pub fn location(conn: &Connection, id: MediaId) -> Result<Option<GeoPoint>> {
    let (lat, lon, alt): (Option<f64>, Option<f64>, Option<f64>) = conn
        .query_row("SELECT lat, lon, alt FROM media WHERE id = ?1", [id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    Ok(lat.zip(lon).map(|(lat, lon)| GeoPoint { lat, lon, alt }))
}

/// Whether the library's location of an item may differ from what its file records:
/// set by hand or supplied by a device (`location_source` `manual`/`device`), or
/// cleared by hand (no location, and the geo scan records the decision). A location
/// read from the file (`exif`) or a file that never had one does not differ.
pub fn location_differs_from_file(conn: &Connection, id: MediaId) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT ifnull(m.location_source IN ('manual', 'device'), 0) \
             OR (m.lat IS NULL AND EXISTS (SELECT 1 FROM geo_media g \
                 WHERE g.media_id = m.id AND g.scan_result = 'decided')) \
         FROM media m WHERE m.id = ?1",
        [id],
        |r| r.get(0),
    )?)
}

/// The `media_files` row `fid` of item `id`: its role and location.
fn file_row(
    conn: &Connection,
    id: MediaId,
    fid: MediaFileId,
) -> Result<Option<(FileRole, StoredFile)>> {
    type R = (
        FileRole,
        RootId,
        String,
        MediaFormat,
        i64,
        Option<Sha256Digest>,
        bool,
    );
    let row: Option<R> = conn
        .query_row(
            "SELECT role, root_id, rel_path, format, size, sha256, offline FROM media_files \
             WHERE id = ?1 AND media_id = ?2",
            params![fid, id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((role, root, rel, format, size, sha256, offline)) = row else {
        return Ok(None);
    };
    Ok(Some((
        role,
        StoredFile {
            file_name: file_name_of(&rel),
            location: FileLocation {
                root: root_path_of(conn, root)?,
                rel_path: rel,
            },
            format,
            size: u64::try_from(size).unwrap_or(0),
            sha256,
            offline,
        },
    )))
}

/// An attached file of an item (`GET /media/{id}/files/{file_id}`): its role and
/// location. `NotFound` when the item has no such file.
pub fn attached_file(
    conn: &Connection,
    id: MediaId,
    fid: MediaFileId,
    vis: Visibility,
) -> Result<(FileRole, StoredFile)> {
    require_visible(conn, id, vis)?;
    file_row(conn, id, fid)?.ok_or(Error::NotFound("file"))
}

/// The Live Photo movie of a photo (the oldest `live_movie` file), if any.
pub fn live_movie(conn: &Connection, id: MediaId) -> Result<Option<(MediaFileId, StoredFile)>> {
    let fid: Option<MediaFileId> = conn
        .query_row(
            "SELECT id FROM media_files WHERE media_id = ?1 AND role = 'live_movie' \
             ORDER BY id LIMIT 1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    match fid {
        Some(fid) => Ok(file_row(conn, id, fid)?.map(|(_, f)| (fid, f))),
        None => Ok(None),
    }
}

/// Records updates of media items `(id, was_hidden)` that may have been hidden or
/// unhidden ([`gallery_db::changelog::record_media_updates`]) and announces their
/// places ([`crate::geo::places::announce_listed`]). Call it once all of the items'
/// fields are applied.
pub(crate) fn record_hidden_updates(
    conn: &Connection,
    items: &[(i64, bool)],
    now: Timestamp,
) -> Result<()> {
    gallery_db::changelog::record_media_updates(conn, items, now)?;
    let ids: Vec<MediaId> = items.iter().map(|(id, _)| MediaId(*id)).collect();
    crate::geo::places::announce_listed(conn, &ids, now)
}

/// Records updates of `ids` (each restricted to administrators while hidden).
fn record(conn: &Connection, ids: &[MediaId], now: Timestamp) -> Result<()> {
    gallery_db::changelog::record_media_changes(
        conn,
        ids.iter().map(|m| m.0),
        ChangeOp::Update,
        now,
    )?;
    Ok(())
}

fn set_taken(conn: &Connection, id: MediaId, t: Option<TakenAt>) -> Result<bool> {
    let (utc, off, local) = match t {
        Some(t) => (
            Some(t.utc),
            t.offset_min.map(i64::from),
            Some(t.local.to_string()),
        ),
        None => (None, None, None),
    };
    Ok(conn.execute(
        "UPDATE media SET taken_utc = ?2, taken_offset_min = ?3, taken_local = ?4 WHERE id = ?1 \
         AND (taken_utc IS NOT ?2 OR taken_offset_min IS NOT ?3 OR taken_local IS NOT ?4)",
        params![id, utc, off, local],
    )? > 0)
}

fn set_location(
    conn: &Connection,
    id: MediaId,
    loc: Option<GeoPoint>,
    now: Timestamp,
) -> Result<bool> {
    if let Some(p) = &loc {
        p.validate()
            .map_err(|e| Error::invalid("location", e.reason))?;
    }
    let (lat, lon, alt, src) = match loc {
        Some(p) => (Some(p.lat), Some(p.lon), p.alt, Some("manual")),
        None => (None, None, None, None),
    };
    // A changed location invalidates the reverse-geocoded place.
    let changed = conn.execute(
        "UPDATE media SET lat = ?2, lon = ?3, alt = ?4, location_source = ?5, place_id = NULL \
         WHERE id = ?1 AND (lat IS NOT ?2 OR lon IS NOT ?3 OR alt IS NOT ?4 \
             OR location_source IS NOT ?5)",
        params![id, lat, lon, alt, src],
    )? > 0;
    // Geo hook: the place of the new position, and "decided" so the backfill does not
    // refill a cleared location from the file.
    if changed {
        crate::geo::job::on_location_set(conn, id, now)?;
    } else {
        crate::geo::job::on_location_unchanged(conn, id, loc.as_ref(), now)?;
    }
    Ok(changed)
}

/// Selects the RAW developer. Fails with `Invalid` for non-RAW items or when the
/// needed development file is missing.
fn set_developer(conn: &Connection, id: MediaId, dev: RawDeveloper) -> Result<bool> {
    let format: MediaFormat = conn
        .query_row("SELECT format FROM media WHERE id = ?1", [id], |r| r.get(0))
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    if format != MediaFormat::Raw {
        return Err(Error::invalid("developer", "not a RAW photo"));
    }
    let file: Option<MediaFileId> = match dev {
        RawDeveloper::Embedded => None,
        RawDeveloper::Shotwell | RawDeveloper::Camera => Some(
            conn.query_row(
                "SELECT id FROM media_files WHERE media_id = ?1 AND role = 'raw_development' \
                 AND developer = ?2 ORDER BY id LIMIT 1",
                params![id, dev],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::invalid("developer", format!("no {dev} development")))?,
        ),
    };
    Ok(conn.execute(
        "UPDATE media SET developer = ?2, current_file_id = ?3, edits_rev = edits_rev + 1 \
         WHERE id = ?1 AND (developer IS NOT ?2 OR current_file_id IS NOT ?3)",
        params![id, dev, file],
    )? > 0)
}

/// Chooses the rendered file (`PATCH /media/{id}` `current_file`): an `edited` or
/// `raw_development` file of the item, or the master (`None`). A RAW development also
/// selects its developer; the master of a RAW selects `embedded`. Bumps `edits_rev`
/// (derivatives are keyed by it) when something changed.
fn set_current_file(conn: &Connection, id: MediaId, file: Option<MediaFileId>) -> Result<bool> {
    let (format, developer): (MediaFormat, Option<RawDeveloper>) = conn
        .query_row(
            "SELECT format, developer FROM media WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    let developer = match file {
        None => (format == MediaFormat::Raw).then_some(RawDeveloper::Embedded),
        Some(fid) => {
            let (role, dev): (FileRole, Option<RawDeveloper>) = conn
                .query_row(
                    "SELECT role, developer FROM media_files WHERE id = ?1 AND media_id = ?2",
                    params![fid, id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| {
                    Error::invalid("current_file", format!("media {id} has no file {fid}"))
                })?;
            match role {
                FileRole::Edited => developer,
                FileRole::RawDevelopment => Some(dev.unwrap_or(RawDeveloper::Camera)),
                other => {
                    return Err(Error::invalid(
                        "current_file",
                        format!("a {other} file cannot be the rendered file"),
                    ));
                }
            }
        }
    };
    Ok(conn.execute(
        "UPDATE media SET current_file_id = ?2, developer = ?3, edits_rev = edits_rev + 1 \
         WHERE id = ?1 AND (current_file_id IS NOT ?2 OR developer IS NOT ?3)",
        params![id, file, developer],
    )? > 0)
}

/// `PATCH /media/{id}`.
pub fn update(
    conn: &Connection,
    id: MediaId,
    r: &UpdateMediaRequest,
    tz: &TimeZone,
    vis: Visibility,
    now: Timestamp,
) -> Result<()> {
    if r.developer.is_some() && r.current_file.is_some() {
        return Err(Error::invalid(
            "current_file",
            "give either `developer` or `current_file`, not both",
        ));
    }
    require_visible(conn, id, vis)?;
    let was_hidden = gallery_db::changelog::media_hidden(conn, id.0)?;
    let mut changed = false;
    if let Some(title) = &r.title {
        let t = normalize_title(title.as_deref())?;
        changed |= conn.execute(
            "UPDATE media SET title = ?2 WHERE id = ?1 AND title IS NOT ?2",
            params![id, t],
        )? > 0;
    }
    if let Some(comment) = &r.comment {
        let c = normalize_comment(comment.as_deref())?;
        changed |= conn.execute(
            "UPDATE media SET comment = ?2 WHERE id = ?1 AND comment IS NOT ?2",
            params![id, c],
        )? > 0;
    }
    if let Some(rating) = r.rating {
        changed |= conn.execute(
            "UPDATE media SET rating = ?2 WHERE id = ?1 AND rating IS NOT ?2",
            params![id, rating],
        )? > 0;
    }
    if let Some(flagged) = r.flagged {
        changed |= conn.execute(
            "UPDATE media SET flagged = ?2 WHERE id = ?1 AND flagged IS NOT ?2",
            params![id, flagged],
        )? > 0;
    }
    if let Some(hidden) = r.hidden {
        // Only administrators reach this: their hiding locks the item for non-admin
        // devices (`hidden_locked`), also one already hidden by a phone; unhiding
        // unlocks it.
        changed |= set_hidden(conn, id, hidden)?;
    }
    if let Some(t) = &r.taken_at {
        let t = t.as_ref().map(|t| resolve_taken(t, tz)).transpose()?;
        changed |= set_taken(conn, id, t)?;
    }
    if let Some(loc) = r.location {
        changed |= set_location(conn, id, loc, now)?;
    }
    if let Some(dev) = r.developer {
        changed |= set_developer(conn, id, dev)?;
    }
    if let Some(file) = r.current_file {
        changed |= set_current_file(conn, id, file)?;
    }
    if changed {
        record_hidden_updates(conn, &[(id.0, was_hidden)], now)?;
    }
    Ok(())
}

/// Sets `hidden` as an administrator does (PATCH, bulk): hiding locks the item for
/// non-admin devices (`hidden_locked`) — also an item already hidden by a phone, which
/// counts as a change although its visibility stays — and unhiding unlocks it. Returns
/// whether anything changed.
fn set_hidden(conn: &Connection, id: MediaId, hidden: bool) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE media SET hidden = ?2, hidden_locked = ?2 \
         WHERE id = ?1 AND (hidden IS NOT ?2 OR hidden_locked IS NOT ?2)",
        params![id, hidden],
    )? > 0)
}

fn load_edits(conn: &Connection, id: MediaId) -> Result<(Orientation, Option<Edits>, u32)> {
    let (o, json, rev): (Orientation, Option<String>, i64) = conn
        .query_row(
            "SELECT orientation, edits_json, edits_rev FROM media WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    Ok((
        o,
        parse_edits(0, json)?,
        u32::try_from(rev).unwrap_or(u32::MAX),
    ))
}

/// Stores `edits` (identity = NULL) and bumps `edits_rev` when the document changed.
/// Returns the new state.
fn store_edits(
    conn: &Connection,
    id: MediaId,
    edits: Option<Edits>,
) -> Result<(Option<Edits>, u32, bool)> {
    let (_, current, rev) = load_edits(conn, id)?;
    let new = edits.filter(|e| !e.is_identity());
    if new == current {
        return Ok((current, rev, false));
    }
    let json = new.as_ref().map(serde_json::to_string).transpose()?;
    conn.execute(
        "UPDATE media SET edits_json = ?2, edits_rev = edits_rev + 1 WHERE id = ?1",
        params![id, json],
    )?;
    Ok((new, rev.saturating_add(1), true))
}

/// `PUT /media/{id}/edits`.
pub fn put_edits(
    conn: &Connection,
    id: MediaId,
    edits: &Edits,
    expected_rev: Option<u32>,
    vis: Visibility,
    now: Timestamp,
) -> Result<EditsResponse> {
    edits
        .validate()
        .map_err(|e| Error::invalid("edits", e.to_string()))?;
    require_visible(conn, id, vis)?;
    let (_, _, rev) = load_edits(conn, id)?;
    if let Some(expected) = expected_rev
        && expected != rev
    {
        return Err(Error::EditConflict {
            current: rev,
            expected,
        });
    }
    let (edits, edits_rev, changed) = store_edits(conn, id, Some(edits.clone()))?;
    if changed {
        record(conn, &[id], now)?;
    }
    Ok(EditsResponse { edits, edits_rev })
}

/// `DELETE /media/{id}/edits`.
pub fn revert_edits(
    conn: &Connection,
    id: MediaId,
    vis: Visibility,
    now: Timestamp,
) -> Result<EditsResponse> {
    require_visible(conn, id, vis)?;
    let (edits, edits_rev, changed) = store_edits(conn, id, None)?;
    if changed {
        record(conn, &[id], now)?;
    }
    Ok(EditsResponse { edits, edits_rev })
}

fn reorient(
    conn: &Connection,
    id: MediaId,
    f: impl Fn(Orientation) -> Orientation,
) -> Result<bool> {
    let (file_o, edits, _) = load_edits(conn, id)?;
    let mut e = edits.unwrap_or_default();
    let new = f(e.orientation.unwrap_or(file_o));
    e.orientation = (new != file_o).then_some(new);
    let (_, _, changed) = store_edits(conn, id, Some(e))?;
    Ok(changed)
}

/// Replaces the colour adjustments of an item, keeping its geometry (`None` or identity
/// clears them). Bumps `edits_rev` only when the stored edits change; returns whether
/// they did. The caller validates `adjustments` and records the change.
pub fn set_adjustments(
    conn: &Connection,
    id: MediaId,
    adjustments: Option<Adjustments>,
) -> Result<bool> {
    let (_, edits, _) = load_edits(conn, id)?;
    let mut e = edits.unwrap_or_default();
    e.adjustments = adjustments.filter(|a| *a != Adjustments::default());
    let (_, _, changed) = store_edits(conn, id, Some(e))?;
    Ok(changed)
}

/// What an item's auto-enhance is computed from: its master file (location, size,
/// content hash), current file (id and the same facts plus its offline flag) and RAW
/// developer. An `enhance` job applies its result
/// only while these are unchanged (a SHA-256 filled in meanwhile by the backfill also
/// counts as a change; the job then simply runs again).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnhanceSource {
    root_id: i64,
    rel_path: String,
    size: i64,
    sha256: Option<Vec<u8>>,
    current_file_id: Option<i64>,
    developer: Option<String>,
    /// The current file row (RAW development, edited version) when the item has one:
    /// root, path, size, SHA-256 and offline flag, so an in-place update of that row
    /// also counts as a change.
    current_file: Option<FileFingerprint>,
}

/// Facts of a `media_files` row that identify what it renders from.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    root_id: i64,
    rel_path: String,
    size: i64,
    sha256: Option<Vec<u8>>,
    offline: bool,
}

/// The [`EnhanceSource`] of an item, `None` when it does not exist.
pub fn enhance_source(conn: &Connection, id: MediaId) -> Result<Option<EnhanceSource>> {
    Ok(conn
        .query_row(
            "SELECT m.root_id, m.rel_path, m.size, m.sha256, m.current_file_id, m.developer, \
                 f.id, f.root_id, f.rel_path, f.size, f.sha256, f.offline \
             FROM media m LEFT JOIN media_files f ON f.id = m.current_file_id \
             WHERE m.id = ?1",
            [id],
            |r| {
                let current_file = match r.get::<_, Option<i64>>(6)? {
                    Some(_) => Some(FileFingerprint {
                        root_id: r.get(7)?,
                        rel_path: r.get(8)?,
                        size: r.get(9)?,
                        sha256: r.get(10)?,
                        offline: r.get(11)?,
                    }),
                    None => None,
                };
                Ok(EnhanceSource {
                    root_id: r.get(0)?,
                    rel_path: r.get(1)?,
                    size: r.get(2)?,
                    sha256: r.get(3)?,
                    current_file_id: r.get(4)?,
                    developer: r.get(5)?,
                    current_file,
                })
            },
        )
        .optional()?)
}

/// Outcome of [`apply_enhance`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnhanceApplied {
    /// Stored (`true`) or already equal (`false`).
    Applied(bool),
    /// The source changed since the adjustments were computed; nothing was written.
    SourceChanged,
    /// The item no longer exists.
    Gone,
}

/// Write half of the `enhance` job: replaces the item's colour adjustments with
/// `adjustments` computed from `from`, keeping geometry, unless the source changed
/// meanwhile. Records the change.
pub fn apply_enhance(
    conn: &Connection,
    id: MediaId,
    from: &EnhanceSource,
    adjustments: Adjustments,
    now: Timestamp,
) -> Result<EnhanceApplied> {
    match enhance_source(conn, id)? {
        None => return Ok(EnhanceApplied::Gone),
        Some(s) if s != *from => return Ok(EnhanceApplied::SourceChanged),
        Some(_) => {}
    }
    Edits {
        adjustments: Some(adjustments),
        ..Edits::default()
    }
    .validate()
    .map_err(|e| Error::invalid("adjustments", e.to_string()))?;
    let changed = set_adjustments(conn, id, Some(adjustments))?;
    if changed {
        record(conn, &[id], now)?;
    }
    Ok(EnhanceApplied::Applied(changed))
}

/// Queues one `enhance` job per existing photo (a queued job of the item is reused);
/// videos and missing ids are skipped.
fn enqueue_enhance(
    conn: &Connection,
    ids: &[MediaId],
    vis: Visibility,
    now: Timestamp,
) -> Result<BulkOutcome> {
    use crate::ingest::jobs::{MediaPayload, kinds};
    use gallery_db::jobs::{NewJob, enqueue, priority};

    let (present, mut skipped) = split_existing(conn, ids, vis)?;
    let mut changed = Vec::new();
    for id in present {
        if !is_photo(conn, id)? {
            skipped.push(id);
            continue;
        }
        let job = NewJob {
            kind: kinds::ENHANCE.into(),
            key: format!("media:{id}"),
            payload: serde_json::to_value(MediaPayload { media_id: id })?,
            priority: priority::NORMAL,
            run_after: None,
            max_attempts: 3,
        };
        enqueue(conn, &job, now)?;
        changed.push(id);
    }
    skipped.sort_unstable();
    Ok(BulkOutcome { changed, skipped })
}

fn is_photo(conn: &Connection, id: MediaId) -> Result<bool> {
    let kind: MediaKind =
        conn.query_row("SELECT kind FROM media WHERE id = ?1", [id], |r| r.get(0))?;
    Ok(kind == MediaKind::Photo)
}

/// Applies a bulk operation to one chunk of ids. Tag and event operations fail as a
/// whole when a referenced tag/event does not exist. Hidden items are skipped like
/// missing ones unless `vis` sees them.
pub fn bulk(
    conn: &Connection,
    ids: &[MediaId],
    op: &BulkOp,
    tz: &TimeZone,
    vis: Visibility,
    now: Timestamp,
) -> Result<BulkOutcome> {
    match op {
        BulkOp::AddTags { tags } | BulkOp::RemoveTags { tags } => {
            let attach = matches!(op, BulkOp::AddTags { .. });
            let (changed, skipped) = tags::set_attached(conn, tags, ids, attach, vis, now)?;
            return Ok(BulkOutcome { changed, skipped });
        }
        BulkOp::SetEvent { event } => {
            let (changed, skipped) = events::move_media(conn, ids, *event, vis, now)?;
            return Ok(BulkOutcome { changed, skipped });
        }
        // Nothing changes yet: the jobs record their results.
        BulkOp::Enhance => return enqueue_enhance(conn, ids, vis, now),
        _ => {}
    }
    // Values computed once for the whole selection.
    let taken = match op {
        BulkOp::SetTakenAt { taken_at } => Some(resolve_taken(taken_at, tz)?),
        _ => None,
    };
    let text = match op {
        BulkOp::SetTitle { title } => normalize_title(title.as_deref())?,
        BulkOp::SetComment { comment } => normalize_comment(comment.as_deref())?,
        _ => None,
    };
    if let BulkOp::ShiftTakenAt { seconds } = op
        && seconds.unsigned_abs() > MAX_SHIFT_SECS.unsigned_abs()
    {
        return Err(Error::invalid("seconds", "shift is too large"));
    }
    if let BulkOp::SetLocation { location: Some(p) } = op {
        p.validate()
            .map_err(|e| Error::invalid("location", e.reason))?;
    }
    if let BulkOp::SetAdjustments { adjustments } = op {
        Edits {
            adjustments: *adjustments,
            ..Edits::default()
        }
        .validate()
        .map_err(|e| Error::invalid("adjustments", e.to_string()))?;
    }
    let (present, mut skipped) = split_existing(conn, ids, vis)?;
    let mut changed = Vec::new();
    // Items `set_hidden` only locked: hidden already (by a phone), so no transition.
    let mut lock_only = Vec::new();
    for id in present {
        let applied: Option<bool> = match op {
            BulkOp::SetRating { rating } => Some(set_rating(conn, id, *rating)?),
            BulkOp::SetFlagged { flagged } => Some(
                conn.execute(
                    "UPDATE media SET flagged = ?2 WHERE id = ?1 AND flagged IS NOT ?2",
                    params![id, flagged],
                )? > 0,
            ),
            // Only administrators reach this (see `set_hidden`).
            BulkOp::SetHidden { hidden } => {
                if *hidden && gallery_db::changelog::media_hidden(conn, id.0)? {
                    lock_only.push(id);
                }
                Some(set_hidden(conn, id, *hidden)?)
            }
            BulkOp::SetTitle { .. } => Some(
                conn.execute(
                    "UPDATE media SET title = ?2 WHERE id = ?1 AND title IS NOT ?2",
                    params![id, text],
                )? > 0,
            ),
            BulkOp::SetComment { .. } => Some(
                conn.execute(
                    "UPDATE media SET comment = ?2 WHERE id = ?1 AND comment IS NOT ?2",
                    params![id, text],
                )? > 0,
            ),
            BulkOp::SetTakenAt { .. } => Some(set_taken(conn, id, taken)?),
            BulkOp::ShiftTakenAt { seconds } => match current_taken(conn, id)? {
                Some(t) => Some(set_taken(conn, id, Some(shift_taken(t, *seconds)?))?),
                None => None,
            },
            BulkOp::SetLocation { location } => Some(set_location(conn, id, *location, now)?),
            BulkOp::SetDeveloper { developer } => match set_developer(conn, id, *developer) {
                Ok(c) => Some(c),
                Err(Error::Invalid { .. }) => None,
                Err(e) => return Err(e),
            },
            BulkOp::Rotate { .. } | BulkOp::Flip { .. } if !is_photo(conn, id)? => None,
            BulkOp::Rotate { direction } => Some(reorient(conn, id, |o| match direction {
                RotateDirection::Cw => o.rotate_cw(),
                RotateDirection::Ccw => o.rotate_ccw(),
            })?),
            BulkOp::Flip { axis } => Some(reorient(conn, id, |o| match axis {
                FlipAxis::Horizontal => o.flip_horizontal(),
                FlipAxis::Vertical => o.flip_vertical(),
            })?),
            BulkOp::RevertEdits => Some(store_edits(conn, id, None)?.2),
            BulkOp::SetAdjustments { adjustments } => {
                if is_photo(conn, id)? {
                    Some(set_adjustments(conn, id, *adjustments)?)
                } else {
                    None
                }
            }
            BulkOp::AddTags { .. }
            | BulkOp::RemoveTags { .. }
            | BulkOp::SetEvent { .. }
            | BulkOp::Enhance => Some(false),
        };
        match applied {
            Some(true) => changed.push(id),
            Some(false) => {}
            None => skipped.push(id),
        }
    }
    match op {
        // Each changed item went from `!hidden` to `hidden`, except one an
        // administrator locked while it was hidden already (no transition).
        BulkOp::SetHidden { hidden } => {
            let items: Vec<(i64, bool)> = changed
                .iter()
                .map(|id| (id.0, !hidden || lock_only.contains(id)))
                .collect();
            record_hidden_updates(conn, &items, now)?;
        }
        _ => record(conn, &changed, now)?,
    }
    // After every field: a new location may make a place listed.
    crate::geo::places::announce_listed(conn, &changed, now)?;
    skipped.sort_unstable();
    Ok(BulkOutcome { changed, skipped })
}

fn set_rating(conn: &Connection, id: MediaId, rating: Rating) -> Result<bool> {
    Ok(conn.execute(
        "UPDATE media SET rating = ?2 WHERE id = ?1 AND rating IS NOT ?2",
        params![id, rating],
    )? > 0)
}

fn current_taken(conn: &Connection, id: MediaId) -> Result<Option<TakenAt>> {
    Ok(conn.query_row(
        "SELECT taken_utc, taken_offset_min, taken_local FROM media WHERE id = ?1",
        [id],
        |r| crate::rows::taken_from_row(r, 0),
    )?)
}

/// Resolves a capture-time input (exposed for the sync package).
pub fn resolve_taken_input(input: &TakenAtInput, tz: &TimeZone) -> Result<TakenAt> {
    resolve_taken(input, tz)
}

/// Moves items to the trash (`trashed_at = now`). Already trashed items are unchanged.
pub fn trash(
    conn: &Connection,
    ids: &[MediaId],
    vis: Visibility,
    now: Timestamp,
) -> Result<BulkOutcome> {
    set_trashed(conn, ids, Some(now), vis, now)
}

/// Restores items from the trash.
pub fn restore(
    conn: &Connection,
    ids: &[MediaId],
    vis: Visibility,
    now: Timestamp,
) -> Result<BulkOutcome> {
    set_trashed(conn, ids, None, vis, now)
}

fn set_trashed(
    conn: &Connection,
    ids: &[MediaId],
    at: Option<Timestamp>,
    vis: Visibility,
    now: Timestamp,
) -> Result<BulkOutcome> {
    let (present, skipped) = split_existing(conn, ids, vis)?;
    let mut changed = Vec::new();
    let mut stmt = conn.prepare_cached(
        "UPDATE media SET trashed_at = ?2 WHERE id = ?1 AND (trashed_at IS NULL) <> (?2 IS NULL)",
    )?;
    for id in present {
        if stmt.execute(params![id, at])? > 0 {
            changed.push(id);
        }
    }
    record(conn, &changed, now)?;
    if at.is_none() {
        // Restored items may make their places listed again.
        crate::geo::places::announce_listed(conn, &changed, now)?;
    }
    // Event counts and covers change with membership of visible items.
    let mut evs: std::collections::BTreeMap<EventId, Vec<i64>> = Default::default();
    let mut ev_stmt = conn.prepare_cached("SELECT event_id FROM media WHERE id = ?1")?;
    for id in &changed {
        if let Some(e) = ev_stmt.query_row([id], |r| r.get::<_, Option<EventId>>(0))? {
            evs.entry(e).or_default().push(id.0);
        }
    }
    for (e, members) in evs {
        let scope = gallery_db::changelog::caused_by_media(conn, &members)?;
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Event,
            e.0,
            ChangeOp::Update,
            scope,
            now,
        )?;
    }
    Ok(BulkOutcome { changed, skipped })
}

/// Media rows deleted by [`delete_rows`] and the files they referenced.
#[derive(Debug, Clone, Default)]
pub struct Deleted {
    /// Deleted media.
    pub removed: Vec<MediaId>,
    /// Ids that do not exist or were not eligible.
    pub skipped: Vec<MediaId>,
    /// Every file of the deleted items (master first per item).
    pub files: Vec<FileLocation>,
}

fn remember_ignored(
    conn: &Connection,
    sha256: Option<Sha256Digest>,
    md5: Option<Md5Digest>,
    path: &str,
    now: Timestamp,
) -> Result<()> {
    if sha256.is_none() && md5.is_none() {
        return Ok(());
    }
    let known = conn
        .query_row(
            "SELECT 1 FROM ignored_hashes WHERE (?1 IS NOT NULL AND sha256 = ?1) \
             OR (?1 IS NULL AND md5 = ?2)",
            params![sha256, md5],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !known {
        conn.execute(
            "INSERT INTO ignored_hashes (sha256, md5, path, reason, created_at) \
             VALUES (?1, ?2, ?3, 'removed', ?4)",
            params![sha256, md5, path, now],
        )?;
    }
    Ok(())
}

/// Media items a removal (or purge, `only_trashed`) would delete.
#[derive(Debug, Clone, Default)]
pub struct RemovalPlan {
    /// Eligible items with every file they reference (master first).
    pub items: Vec<(MediaId, Vec<FileLocation>)>,
    /// Ids that do not exist or are not eligible.
    pub skipped: Vec<MediaId>,
}

/// Reads what [`delete_rows`] would delete. Callers that dispose of files do so before
/// deleting the rows, and delete only the items whose files were disposed of, so a
/// failed move or unlink leaves the item in the library to be retried.
/// Hidden items are skipped like missing ones unless `vis` sees them.
pub fn removal_plan(
    conn: &Connection,
    ids: &[MediaId],
    only_trashed: bool,
    vis: Visibility,
) -> Result<RemovalPlan> {
    let mut plan = RemovalPlan::default();
    let mut master = conn.prepare_cached(
        "SELECT root_id, rel_path, trashed_at IS NOT NULL FROM media WHERE id = ?1 \
         AND (?2 OR hidden = 0)",
    )?;
    let mut others = conn.prepare_cached(
        "SELECT root_id, rel_path FROM media_files WHERE media_id = ?1 ORDER BY id",
    )?;
    for id in dedup_ids(ids) {
        let row: Option<(RootId, String, bool)> = master
            .query_row(params![id, vis.sees_hidden()], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let Some((root, rel, trashed)) = row else {
            plan.skipped.push(id);
            continue;
        };
        if only_trashed && !trashed {
            plan.skipped.push(id);
            continue;
        }
        let mut files = vec![FileLocation {
            root: root_path_of(conn, root)?,
            rel_path: rel,
        }];
        let rows = others
            .query_map([id], |r| {
                Ok((r.get::<_, RootId>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (root, rel_path) in rows {
            files.push(FileLocation {
                root: root_path_of(conn, root)?,
                rel_path,
            });
        }
        plan.items.push((id, files));
    }
    Ok(plan)
}

/// Deletes media rows (removal from the library, or purge when `only_trashed`),
/// recording their hashes in `ignored_hashes` so the content is not re-imported, and
/// deleting events left empty. File operations are the caller's business after the
/// transaction commits; the returned locations name every file of the deleted items.
/// Hidden items are skipped like missing ones unless `vis` sees them.
pub fn delete_rows(
    conn: &Connection,
    ids: &[MediaId],
    only_trashed: bool,
    vis: Visibility,
    now: Timestamp,
) -> Result<Deleted> {
    let mut out = Deleted::default();
    // Events that lost members, and whether a visible one was among them.
    let mut events_touched: std::collections::BTreeMap<EventId, bool> = Default::default();
    for id in dedup_ids(ids) {
        type R = (
            RootId,
            String,
            Option<Sha256Digest>,
            Option<Md5Digest>,
            Option<EventId>,
            bool,
        );
        let row: Option<R> = conn
            .query_row(
                "SELECT root_id, rel_path, sha256, md5, event_id, trashed_at IS NOT NULL \
                 FROM media WHERE id = ?1 AND (?2 OR hidden = 0)",
                params![id, vis.sees_hidden()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?;
        let Some((root, rel, sha, md5, event, trashed)) = row else {
            out.skipped.push(id);
            continue;
        };
        if only_trashed && !trashed {
            out.skipped.push(id);
            continue;
        }
        let root_path = root_path_of(conn, root)?;
        remember_ignored(conn, sha, md5, &root_path.join(&rel).to_string_lossy(), now)?;
        out.files.push(FileLocation {
            root: root_path,
            rel_path: rel,
        });
        // Read before the row goes: the deletion of a hidden item is restricted.
        let scope = gallery_db::changelog::media_scope(conn, id.0)?;
        let mut stmt = conn.prepare_cached(
            "SELECT root_id, rel_path, sha256, md5 FROM media_files WHERE media_id = ?1 ORDER BY id",
        )?;
        let others = stmt
            .query_map([id], |r| {
                Ok((
                    r.get::<_, RootId>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<Sha256Digest>>(2)?,
                    r.get::<_, Option<Md5Digest>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (froot, frel, fsha, fmd5) in others {
            let fpath = root_path_of(conn, froot)?;
            remember_ignored(conn, fsha, fmd5, &fpath.join(&frel).to_string_lossy(), now)?;
            out.files.push(FileLocation {
                root: fpath,
                rel_path: frel,
            });
        }
        // Its faces go with it (ON DELETE CASCADE): their deletion is logged too, as
        // for an item that becomes hidden, with the item's scope.
        let faces: Vec<i64> = conn
            .prepare_cached("SELECT id FROM faces WHERE media_id = ?1 ORDER BY id")?
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        gallery_db::changelog::record_changes(
            conn,
            ChangeEntity::Face,
            faces,
            ChangeOp::Delete,
            scope,
            now,
        )?;
        conn.execute("DELETE FROM media WHERE id = ?1", [id])?;
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Media,
            id.0,
            ChangeOp::Delete,
            scope,
            now,
        )?;
        if let Some(e) = event {
            *events_touched.entry(e).or_default() |= scope == ChangeScope::Public;
        }
        out.removed.push(id);
    }
    for (e, public) in events_touched {
        let scope = if public {
            ChangeScope::Public
        } else {
            ChangeScope::Restricted
        };
        if events::delete_if_empty(conn, [e], scope, now)?.is_empty() {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Event,
                e.0,
                ChangeOp::Update,
                scope,
                now,
            )?;
        }
    }
    Ok(out)
}

/// Whether a media or media_files row refers to `loc` with content `sha256` (or a
/// hash not computed yet): a row that adopted a copy of that content. A row of other
/// content at the same path (an offline item whose file is gone) does not count.
pub fn location_adopted(
    conn: &Connection,
    loc: &FileLocation,
    sha256: Option<&Sha256Digest>,
) -> Result<bool> {
    let root = loc.root.to_string_lossy();
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM media m JOIN roots r ON r.id = m.root_id \
                 WHERE r.path = ?1 AND m.rel_path = ?2 AND (m.sha256 IS NULL OR m.sha256 IS ?3)) \
             OR EXISTS (SELECT 1 FROM media_files f JOIN roots r ON r.id = f.root_id \
                 WHERE r.path = ?1 AND f.rel_path = ?2 AND (f.sha256 IS NULL OR f.sha256 IS ?3))",
        params![root, loc.rel_path, sha256],
        |r| r.get(0),
    )?)
}

/// Inserts a copy of media `src` whose master is the already copied file `rel_path`
/// (same root): metadata, tags, event and edits are copied; the new item has no extra
/// files, so a RAW copy falls back to the embedded preview.
pub fn insert_duplicate(
    conn: &Connection,
    src: MediaId,
    rel_path: &str,
    now: Timestamp,
) -> Result<MediaId> {
    let file_name = file_name_of(rel_path);
    let n = conn.execute(
        "INSERT INTO media (kind, root_id, rel_path, file_name, size, md5, sha256, format, width, \
             height, orientation, duration_ms, taken_utc, taken_offset_min, taken_local, file_mtime, \
             imported_at, import_roll_id, event_id, title, comment, rating, flagged, hidden, \
             hidden_locked, trashed_at, offline, edits_json, edits_rev, developer, current_file_id, \
             camera_make, camera_model, lens, iso, aperture, shutter_s, focal_mm, lat, lon, alt, \
             location_source, place_id, burst_id) \
         SELECT kind, root_id, ?2, ?3, size, md5, sha256, format, width, height, orientation, \
             duration_ms, taken_utc, taken_offset_min, taken_local, file_mtime, ?4, NULL, \
             event_id, title, comment, rating, flagged, hidden, hidden_locked, NULL, 0, \
             edits_json, 0, \
             CASE WHEN developer IS NULL THEN NULL ELSE 'embedded' END, NULL, camera_make, \
             camera_model, lens, iso, aperture, shutter_s, focal_mm, lat, lon, alt, \
             location_source, place_id, NULL \
         FROM media WHERE id = ?1",
        params![src, rel_path, file_name, now],
    )?;
    if n == 0 {
        return Err(Error::NotFound("media"));
    }
    let id = MediaId(conn.last_insert_rowid());
    conn.execute(
        "INSERT INTO media_tags (media_id, tag_id) SELECT ?2, tag_id FROM media_tags WHERE media_id = ?1",
        params![src, id],
    )?;
    // A copy of a hidden item is hidden too.
    let scope = gallery_db::changelog::media_scope(conn, id.0)?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Media,
        id.0,
        ChangeOp::Insert,
        scope,
        now,
    )?;
    let event: Option<EventId> =
        conn.query_row("SELECT event_id FROM media WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
    if let Some(e) = event {
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Event,
            e.0,
            ChangeOp::Update,
            scope,
            now,
        )?;
    }
    // A visible copy of a trashed item may make its place listed again.
    crate::geo::places::announce_listed(conn, &[id], now)?;
    Ok(id)
}
