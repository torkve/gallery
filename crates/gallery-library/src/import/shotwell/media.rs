//! Phase 2: photos and videos with their files (backing photos), tag attachments and
//! faces, in chunked transactions.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use gallery_types::media::{MediaFormat, MediaKind, RawDeveloper};
use gallery_types::{
    ChangeEntity, ChangeOp, EventId, FaceId, LocalDateTime, MediaFileId, MediaId, RootId, TagId,
};
use shotwell_import::{
    BackingPhoto, BackingPhotoId, BackingRole, FaceLocation, FileFormat, IssueKind, MediaRef,
    Photo, PhotoId, ShotwellTime, TagNodeId, Video,
};

use super::clock::Clock;
use super::edits::{self, EditInput};
use super::merge::{self, Fields, MapRow, three_way};
use super::paths::{ResolvedPath, RootChoice};
use super::report::Finding;
use super::session::{Mapped, Session, chunked, find, record, sanitize, time_key};
use super::{ImportError, Progress, faces_by_photo, reader_unmapped};

/// Fields merged three-way on re-runs. Everything else in the fingerprint is written
/// once, at insert.
const MERGED: [&str; 14] = [
    "loc",
    "taken",
    "location",
    "roll",
    "event",
    "title",
    "comment",
    "rating",
    "flagged",
    "hidden",
    "trashed",
    "edits",
    "developer",
    "current",
];

/// Shared, read-only inputs of the media phase.
struct Inputs {
    attachments: HashMap<MediaRef, Vec<TagNodeId>>,
    faces: HashMap<PhotoId, Vec<usize>>,
    files: HashMap<PhotoId, Vec<(BackingPhotoId, BackingRole)>>,
    number_quirks: BTreeSet<i64>,
}

pub(crate) fn run(
    s: &mut Session<'_>,
    conn: &mut Connection,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), ImportError> {
    let lib = &s.p.library;
    let c = &s.p.reader_report.counts;
    let counts = &mut s.report.counts;
    counts.photos.read = c.photos.rows;
    counts.photos.unmapped = reader_unmapped(c.photos);
    counts.videos.read = c.videos.rows;
    counts.videos.unmapped = reader_unmapped(c.videos);
    counts.backing_photos.read = c.backing_photos.rows;
    counts.backing_photos.unmapped = reader_unmapped(c.backing_photos);
    counts.faces.read = c.face_locations.rows;
    counts.faces.unmapped = reader_unmapped(c.face_locations);
    counts.tag_attachments.read = lib.tag_tree.attachments.len();

    let mut attachments: HashMap<MediaRef, Vec<TagNodeId>> = HashMap::new();
    for a in &lib.tag_tree.attachments {
        attachments.entry(a.media).or_default().push(a.node);
    }
    let mut files: HashMap<PhotoId, Vec<(BackingPhotoId, BackingRole)>> = HashMap::new();
    let mut owners: Vec<(BackingPhotoId, PhotoId, BackingRole)> =
        s.p.backing_owner
            .iter()
            .map(|(b, (p, r))| (*b, *p, *r))
            .collect();
    owners.sort_by_key(|(b, _, _)| *b);
    for (b, p, r) in owners {
        files.entry(p).or_default().push((b, r));
    }
    let mut unused = Vec::new();
    let mut shared = Vec::new();
    for b in &lib.backing_photos {
        match s.p.backing_owner.get(&b.id) {
            None => unused.push(b.id.0),
            Some((owner, _)) => {
                for (p, _) in &b.used_by {
                    if p != owner {
                        shared.push((b.id.0, p.0, owner.0));
                    }
                }
            }
        }
    }
    for id in unused {
        s.report.counts.backing_photos.skipped += 1;
        s.skipped("BackingPhotoTable", Some(id), "no photo uses this file");
    }
    for (b, p, owner) in shared {
        s.lossy(
            "BackingPhotoTable",
            Some(b),
            format!("file is used by photos {owner} and {p}; attached to photo {owner} only"),
        );
    }
    let number_quirks: BTreeSet<i64> =
        s.p.reader_report
            .of_kind(IssueKind::NumberQuirk)
            .filter(|i| i.table == "PhotoTable")
            .filter_map(|i| i.row_id)
            .collect();
    let inputs = Inputs {
        attachments,
        faces: faces_by_photo(lib).into_iter().collect(),
        files,
        number_quirks,
    };
    let items: Vec<MediaRef> = lib
        .photos
        .iter()
        .map(|p| MediaRef::Photo(p.id))
        .chain(lib.videos.iter().map(|v| MediaRef::Video(v.id)))
        .collect();
    chunked(s, conn, &items, "media", progress, |s, tx, m| {
        one_media(s, tx, &inputs, *m)
    })
}

/// Shotwell format → gallery format; unknown values from the file extension.
fn format_of(f: FileFormat, name: &str) -> (MediaFormat, bool) {
    match f {
        FileFormat::Jfif => (MediaFormat::Jpeg, false),
        FileFormat::Raw => (MediaFormat::Raw, false),
        FileFormat::Png => (MediaFormat::Png, false),
        FileFormat::Tiff => (MediaFormat::Tiff, false),
        FileFormat::Bmp => (MediaFormat::Bmp, false),
        FileFormat::Gif => (MediaFormat::Gif, false),
        FileFormat::Unknown(_) => (ext_format(name).unwrap_or(MediaFormat::Other), true),
    }
}

/// Format by file extension.
pub(crate) fn ext_format(name: &str) -> Option<MediaFormat> {
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => MediaFormat::Jpeg,
        "png" => MediaFormat::Png,
        "tif" | "tiff" => MediaFormat::Tiff,
        "bmp" => MediaFormat::Bmp,
        "gif" => MediaFormat::Gif,
        "webp" => MediaFormat::Webp,
        "heic" | "heif" | "hif" => MediaFormat::Heif,
        "avif" => MediaFormat::Avif,
        "nef" | "nrw" | "cr2" | "cr3" | "crw" | "arw" | "srf" | "sr2" | "rw2" | "raf" | "orf"
        | "pef" | "dng" | "srw" | "3fr" | "erf" | "kdc" | "mrw" | "x3f" | "iiq" | "rwl" => {
            MediaFormat::Raw
        }
        "mp4" | "m4v" => MediaFormat::Mp4,
        "mov" | "qt" => MediaFormat::Mov,
        "avi" => MediaFormat::Avi,
        "mts" | "m2ts" | "ts" => MediaFormat::Mts,
        "mkv" => MediaFormat::Mkv,
        "webm" => MediaFormat::Webm,
        "3gp" | "3g2" => MediaFormat::ThreeGp,
        _ => return None,
    })
}

fn md5_of(text: Option<&str>) -> Option<[u8; 16]> {
    let t = text?.trim();
    if t.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(t.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn positive(v: Option<i64>) -> Option<i64> {
    v.filter(|v| *v > 0)
}

fn developer(d: shotwell_import::RawDeveloper) -> RawDeveloper {
    match d {
        shotwell_import::RawDeveloper::Shotwell => RawDeveloper::Shotwell,
        shotwell_import::RawDeveloper::Camera => RawDeveloper::Camera,
        shotwell_import::RawDeveloper::Embedded => RawDeveloper::Embedded,
    }
}

/// Every column of a new media row, in database encoding.
struct Row {
    kind: MediaKind,
    root: RootId,
    rel: String,
    file_name: String,
    size: i64,
    md5: Option<[u8; 16]>,
    format: MediaFormat,
    width: Option<i64>,
    height: Option<i64>,
    orientation: u8,
    duration_ms: Option<i64>,
    taken: Option<(i64, String)>,
    location: Option<(f64, f64)>,
    file_mtime: Option<i64>,
    imported_at: i64,
    roll: Option<i64>,
    event: Option<EventId>,
    title: Option<String>,
    comment: Option<String>,
    rating: i8,
    flagged: bool,
    /// Rejected in Shotwell (rating −1) at import time.
    hidden: bool,
    trashed: bool,
    offline: bool,
    edits: Option<String>,
    developer: Option<RawDeveloper>,
    current: Option<MediaFileId>,
}

impl Row {
    fn edits_value(&self) -> Value {
        self.edits
            .as_deref()
            .and_then(|t| serde_json::from_str(t).ok())
            .unwrap_or(Value::Null)
    }

    /// The three-way-merged fields.
    fn merged(&self) -> Fields {
        let v = json!({
            "loc": [self.root.0, self.rel],
            "taken": self.taken.as_ref().map(|(u, l)| json!([u, l])),
            "location": self.location.map(|(a, b)| json!([a, b])),
            "imported_at": self.imported_at,
            "roll": self.roll,
            "event": self.event.map(|e| e.0),
            "title": self.title,
            "comment": self.comment,
            "rating": self.rating,
            "flagged": self.flagged,
            "hidden": self.hidden,
            "trashed": self.trashed,
            "edits": self.edits_value(),
            "developer": self.developer.map(|d| d.as_str()),
            "current": self.current.map(|c| c.0),
        });
        match v {
            Value::Object(m) => m,
            _ => Fields::new(),
        }
    }

    /// Fingerprint of a newly inserted row (merged plus write-once fields).
    fn fingerprint(&self, tags: &BTreeSet<TagId>) -> Fields {
        let mut f = self.merged();
        f.insert("size".into(), json!(self.size));
        f.insert("md5".into(), json!(self.md5.map(|m| hex(&m))));
        f.insert("format".into(), json!(self.format.as_str()));
        f.insert("width".into(), json!(self.width));
        f.insert("height".into(), json!(self.height));
        f.insert("orientation".into(), json!(self.orientation));
        f.insert("file_mtime".into(), json!(self.file_mtime));
        f.insert("offline".into(), json!(self.offline));
        f.insert(
            "tags".into(),
            json!(tags.iter().map(|t| t.0).collect::<Vec<_>>()),
        );
        f
    }
}

fn read_current(tx: &Connection, id: MediaId) -> rusqlite::Result<Fields> {
    tx.query_row(
        "SELECT root_id, rel_path, taken_utc, taken_local, lat, lon, imported_at, \
                import_roll_id, event_id, title, comment, rating, flagged, \
                trashed_at IS NOT NULL, edits_json, developer, current_file_id, hidden \
         FROM media WHERE id = ?1",
        [id],
        |r| {
            let taken = match (r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?) {
                (Some(u), Some(l)) => json!([u, l]),
                _ => Value::Null,
            };
            let location = match (r.get::<_, Option<f64>>(4)?, r.get::<_, Option<f64>>(5)?) {
                (Some(a), Some(b)) => json!([a, b]),
                _ => Value::Null,
            };
            let edits = r
                .get::<_, Option<String>>(14)?
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .unwrap_or(Value::Null);
            let v = json!({
                "loc": [r.get::<_, i64>(0)?, r.get::<_, String>(1)?],
                "taken": taken,
                "location": location,
                "imported_at": r.get::<_, i64>(6)?,
                "roll": r.get::<_, Option<i64>>(7)?,
                "event": r.get::<_, Option<i64>>(8)?,
                "title": r.get::<_, Option<String>>(9)?,
                "comment": r.get::<_, Option<String>>(10)?,
                "rating": r.get::<_, i64>(11)?,
                "flagged": r.get::<_, bool>(12)?,
                "trashed": r.get::<_, bool>(13)?,
                "edits": edits,
                "developer": r.get::<_, Option<String>>(15)?,
                "current": r.get::<_, Option<i64>>(16)?,
                "hidden": r.get::<_, bool>(17)?,
            });
            Ok(match v {
                Value::Object(m) => m,
                _ => Fields::new(),
            })
        },
    )
}

/// The baseline of a media row that existed before the import (uploaded or found by
/// the reconcile job): curation fields at their column defaults, so the import fills
/// only what nobody set on the server.
fn adoption_baseline(new: &Fields) -> Fields {
    let mut f = new.clone();
    for (k, v) in [
        ("taken", Value::Null),
        ("location", Value::Null),
        ("roll", Value::Null),
        ("event", Value::Null),
        ("title", Value::Null),
        ("comment", Value::Null),
        ("rating", json!(0)),
        ("flagged", json!(false)),
        ("hidden", json!(false)),
        ("trashed", json!(false)),
        ("edits", Value::Null),
        ("developer", Value::Null),
        ("current", Value::Null),
    ] {
        f.insert(k.into(), v);
    }
    f
}

struct Item<'a> {
    table: &'static str,
    id: i64,
    key: String,
    kind: MediaKind,
    path: &'a ResolvedPath,
    photo: Option<&'a Photo>,
    video: Option<&'a Video>,
}

fn stats<'s>(s: &'s mut Session<'_>, kind: MediaKind) -> &'s mut super::EntityStats {
    match kind {
        MediaKind::Photo => &mut s.report.counts.photos,
        MediaKind::Video => &mut s.report.counts.videos,
    }
}

/// Counts the dependants of a media item that will not be written.
fn drop_dependants(s: &mut Session<'_>, inputs: &Inputs, m: MediaRef, deleted: bool) {
    let n = inputs.attachments.get(&m).map_or(0, Vec::len);
    let (faces, files) = match m {
        MediaRef::Photo(p) => (
            inputs.faces.get(&p).map_or(0, Vec::len),
            inputs.files.get(&p).map_or(0, Vec::len),
        ),
        MediaRef::Video(_) => (0, 0),
    };
    let c = &mut s.report.counts;
    if deleted {
        c.tag_attachments.deleted_on_server += n;
        c.faces.deleted_on_server += faces;
        c.backing_photos.deleted_on_server += files;
    } else {
        c.tag_attachments.skipped += n;
        c.faces.skipped += faces;
        c.backing_photos.skipped += files;
    }
}

fn one_media(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    inputs: &Inputs,
    m: MediaRef,
) -> Result<(), ImportError> {
    let lib = &s.p.library;
    let (table, id, kind, resolved, photo, video, key) = match m {
        MediaRef::Photo(pid) => {
            let Some(p) = lib.photo(pid) else {
                return Ok(());
            };
            (
                "PhotoTable",
                pid.0,
                MediaKind::Photo,
                s.p.photo_paths.get(&pid),
                Some(p),
                None,
                time_key(p.time_created),
            )
        }
        MediaRef::Video(vid) => {
            let Some(v) = lib.video(vid) else {
                return Ok(());
            };
            (
                "VideoTable",
                vid.0,
                MediaKind::Video,
                s.p.video_paths.get(&vid),
                None,
                Some(v),
                time_key(v.time_created),
            )
        }
    };
    let original = photo
        .map(|p| p.path.display_lossy())
        .or_else(|| video.map(|v| v.path.display_lossy()))
        .unwrap_or_default();
    let path = match resolved {
        Some(Ok(p)) if !p.non_utf8 => p,
        Some(Ok(_)) => {
            stats(s, kind).unmapped += 1;
            s.report.unmapped.push(
                Finding::new(
                    table,
                    Some(id),
                    "file name is not valid UTF-8; rename the file (and let Shotwell pick it \
                     up) before importing",
                )
                .with_raw(original),
            );
            drop_dependants(s, inputs, m, false);
            return Ok(());
        }
        Some(Err(reason)) => {
            stats(s, kind).unmapped += 1;
            s.report
                .unmapped
                .push(Finding::new(table, Some(id), reason.clone()).with_raw(original));
            drop_dependants(s, inputs, m, false);
            return Ok(());
        }
        None => return Ok(()),
    };
    let item = Item {
        table,
        id,
        key,
        kind,
        path,
        photo,
        video,
    };
    let Some(media_id) = place(s, tx, inputs, &item, m)? else {
        return Ok(());
    };
    s.add_media(m, media_id);
    Ok(())
}

/// Report entries about the file's location (missing, outside the roots).
fn location_findings(s: &mut Session<'_>, table: &'static str, id: i64, p: &ResolvedPath) {
    let mapped = p.mapped.to_string_lossy().into_owned();
    if !p.exists {
        let why = p.stat_error.as_deref().map_or_else(
            || "file not found".to_owned(),
            |e| format!("file not accessible: {e}"),
        );
        s.report.missing_files.push(
            Finding::new(
                table,
                Some(id),
                format!("{why}: {mapped}; imported offline"),
            )
            .with_raw(p.original.clone()),
        );
    }
    if p.root_choice == RootChoice::Extra {
        s.report.outside_roots.push(
            Finding::new(
                table,
                Some(id),
                format!(
                    "{mapped} is outside the library roots; root {} registered",
                    p.root
                ),
            )
            .with_raw(p.original.clone()),
        );
    }
}

/// What holds a `(root, rel_path)` already.
enum PathUse {
    Free,
    Media(MediaId, Option<i64>),
    File(MediaFileId, MediaId),
    Pending,
}

fn path_use(tx: &Connection, root: RootId, rel: &str) -> rusqlite::Result<PathUse> {
    if let Some((id, sw)) = tx
        .prepare_cached("SELECT id, shotwell_id FROM media WHERE root_id = ?1 AND rel_path = ?2")?
        .query_row(params![root, rel], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
    {
        return Ok(PathUse::Media(id, sw));
    }
    if let Some((id, media)) = tx
        .prepare_cached(
            "SELECT id, media_id FROM media_files WHERE root_id = ?1 AND rel_path = ?2",
        )?
        .query_row(params![root, rel], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?
    {
        return Ok(PathUse::File(id, media));
    }
    let pending = super::session::table_exists(tx, "ingest_journal")?
        && tx
            .prepare_cached("SELECT 1 FROM ingest_journal WHERE root_id = ?1 AND rel_path = ?2")?
            .query_row(params![root, rel], |_| Ok(()))
            .optional()?
            .is_some();
    Ok(if pending {
        PathUse::Pending
    } else {
        PathUse::Free
    })
}

fn build_row(
    s: &mut Session<'_>,
    tx: &Connection,
    item: &Item<'_>,
    root: RootId,
    notes: &mut Vec<String>,
) -> Result<Row, ImportError> {
    let prepared: &super::Prepared = s.p;
    let clock: &Clock = &prepared.clock;
    let p = item.path;
    let (
        format,
        format_lossy,
        width,
        height,
        size,
        md5_text,
        exposure,
        mtime,
        created,
        import_id,
        title,
        comment,
        rating,
        flagged,
        trashed,
        event_sw,
        unlinked_events,
        duration,
        location,
    ) = match (item.photo, item.video) {
        (Some(ph), _) => {
            let (f, l) = format_of(ph.file_format, &p.file_name);
            let location = ph
                .gps
                .and_then(|g| match (g.has_gps, g.latitude, g.longitude) {
                    (Some(1), Some(a), Some(b))
                        if (-90.0..=90.0).contains(&a) && (-180.0..=180.0).contains(&b) =>
                    {
                        Some((a, b))
                    }
                    _ => None,
                });
            (
                f,
                l,
                ph.width,
                ph.height,
                ph.filesize,
                ph.md5.as_deref(),
                ph.exposure_time,
                ph.file_mtime,
                ph.time_created,
                ph.import_id,
                ph.title.as_deref(),
                ph.comment.as_deref(),
                ph.effective_rating().get(),
                ph.flags.flagged(),
                ph.flags.trash(),
                ph.event_id,
                if ph.is_unlinked() {
                    ph.backlinks.events.clone()
                } else {
                    Vec::new()
                },
                None,
                location,
            )
        }
        (None, Some(v)) => {
            let f = ext_format(&p.file_name).unwrap_or(MediaFormat::Other);
            let duration = v
                .clip_duration
                .filter(|d| d.is_finite() && *d >= 0.0 && *d < 1e12)
                .map(|d| (d * 1000.0).round() as i64);
            (
                f,
                f == MediaFormat::Other,
                v.width,
                v.height,
                v.filesize,
                v.md5.as_deref(),
                v.exposure_time,
                v.file_mtime,
                v.time_created,
                v.import_id,
                v.title.as_deref(),
                v.comment.as_deref(),
                v.rating.get(),
                v.flags.flagged(),
                v.flags.trash(),
                v.event_id,
                if v.is_unlinked() {
                    v.backlinks.events.clone()
                } else {
                    Vec::new()
                },
                duration,
                None,
            )
        }
        (None, None) => (
            MediaFormat::Other,
            true,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            0,
            false,
            false,
            None,
            Vec::new(),
            None,
            None,
        ),
    };
    if format_lossy {
        notes.push(format!(
            "file format unknown to Shotwell; {} by extension",
            format.as_str()
        ));
    }
    let md5 = md5_of(md5_text);
    if md5.is_none()
        && let Some(t) = md5_text
    {
        notes.push(format!("md5 {t:?} is not a hex digest; dropped"));
    }
    let taken = exposure.and_then(|t| {
        let r = clock.taken(t);
        if r.is_none() {
            notes.push(format!("exposure time {} is out of range; dropped", t.0));
        }
        let r = r?;
        // Validate through the wire type.
        let local: LocalDateTime = r.local.parse().ok()?;
        Some((r.utc_ms, local.to_string()))
    });
    let imported_at = match created
        .or(import_id.map(|i| ShotwellTime(i.0)))
        .and_then(Clock::instant_ms)
    {
        Some(ms) => ms,
        None => {
            notes.push("no import time recorded; import time set to now".to_owned());
            s.now.as_unix_ms()
        }
    };
    let event = match event_sw {
        Some(e) => s.live_event(tx, e)?,
        None => {
            if unlinked_events.len() > 1 {
                notes.push(format!(
                    "backlinks name {} events; the first one is used",
                    unlinked_events.len()
                ));
            }
            match unlinked_events.first() {
                Some(e) => s.live_event(tx, *e)?,
                None => None,
            }
        }
    };
    let roll = match import_id {
        Some(i) => s.live_roll(tx, i.0)?,
        None => None,
    };
    let (title, t_lossy) = sanitize(title, crate::media::MAX_TITLE_CHARS, false);
    let (comment, c_lossy) = sanitize(comment, crate::media::MAX_COMMENT_CHARS, true);
    if t_lossy || c_lossy {
        notes.push("control characters removed or text truncated in title/comment".to_owned());
    }
    let orientation = item.photo.map_or(1, |ph| ph.original_orientation.exif());
    Ok(Row {
        kind: item.kind,
        root,
        rel: p.rel.clone(),
        file_name: p.file_name.clone(),
        size: size.filter(|v| *v >= 0).unwrap_or(0),
        md5,
        format,
        width: positive(width),
        height: positive(height),
        orientation,
        duration_ms: duration,
        taken,
        location,
        file_mtime: mtime.and_then(Clock::instant_ms),
        imported_at,
        roll: roll.map(|r| r.0),
        event,
        title,
        comment,
        rating,
        flagged,
        // Shotwell's "rejected" (the legacy hidden bit included, through
        // `effective_rating`) is imported as hidden; only the import does this.
        hidden: rating == shotwell_import::Rating::REJECTED.get(),
        trashed,
        offline: !p.exists,
        edits: None,
        developer: None,
        current: None,
    })
}

fn insert_media(
    s: &Session<'_>,
    tx: &Connection,
    r: &Row,
    item: &Item<'_>,
) -> rusqlite::Result<MediaId> {
    let (taken_utc, taken_local) = match &r.taken {
        Some((u, l)) => (Some(*u), Some(l.as_str())),
        None => (None, None),
    };
    let (lat, lon, src) = match r.location {
        Some((a, b)) => (Some(a), Some(b), Some("exif")),
        None => (None, None, None),
    };
    tx.prepare_cached(
        "INSERT INTO media (kind, root_id, rel_path, file_name, size, md5, format, width, height, \
             orientation, duration_ms, taken_utc, taken_local, file_mtime, imported_at, \
             import_roll_id, event_id, title, comment, rating, flagged, trashed_at, offline, \
             lat, lon, location_source, shotwell_kind, shotwell_id, hidden, hidden_locked) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, \
             ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?29)",
    )?
    .execute(params![
        r.kind,
        r.root,
        r.rel,
        r.file_name,
        r.size,
        r.md5.map(|m| m.to_vec()),
        r.format,
        r.width,
        r.height,
        i64::from(r.orientation),
        r.duration_ms,
        taken_utc,
        taken_local,
        r.file_mtime,
        r.imported_at,
        r.roll,
        r.event,
        r.title,
        r.comment,
        i64::from(r.rating),
        r.flagged,
        r.trashed.then_some(s.now),
        r.offline,
        lat,
        lon,
        src,
        r.kind.as_str(),
        item.id,
        r.hidden,
    ])?;
    Ok(MediaId(tx.last_insert_rowid()))
}

/// Reverse-geocodes a row whose location was just written. The importer records the
/// row's single `change_log` entry itself, so the non-recording variant is used.
fn geocode(tx: &Connection, id: MediaId, now: gallery_types::Timestamp) -> Result<(), ImportError> {
    crate::geo::places::geocode_media(tx, crate::geo::geocoder::Geocoder::embedded(), id, now)?;
    Ok(())
}

/// Applies merged fields to an existing media row. Returns the keys that could not be
/// applied (path collisions).
fn apply_fields(
    s: &Session<'_>,
    tx: &Connection,
    id: MediaId,
    keys: &[String],
    new: &Fields,
    r: &Row,
) -> Result<Vec<String>, ImportError> {
    let mut failed = Vec::new();
    let mut bump = false;
    for k in keys {
        match k.as_str() {
            "loc" => match path_use(tx, r.root, &r.rel)? {
                PathUse::Free => {
                    tx.execute(
                        "UPDATE media SET root_id = ?2, rel_path = ?3, file_name = ?4 WHERE id = ?1",
                        params![id, r.root, r.rel, r.file_name],
                    )?;
                }
                _ => failed.push(k.clone()),
            },
            "taken" => {
                let (u, l) = match &r.taken {
                    Some((u, l)) => (Some(*u), Some(l.clone())),
                    None => (None, None),
                };
                tx.execute(
                    "UPDATE media SET taken_utc = ?2, taken_local = ?3, taken_offset_min = NULL \
                     WHERE id = ?1",
                    params![id, u, l],
                )?;
            }
            "location" => {
                let (a, b, src) = match r.location {
                    Some((a, b)) => (Some(a), Some(b), Some("exif")),
                    None => (None, None, None),
                };
                tx.execute(
                    "UPDATE media SET lat = ?2, lon = ?3, alt = NULL, location_source = ?4, \
                     place_id = NULL WHERE id = ?1",
                    params![id, a, b, src],
                )?;
                geocode(tx, id, s.now)?;
            }
            "trashed" => {
                tx.execute(
                    "UPDATE media SET trashed_at = ?2 WHERE id = ?1",
                    params![id, r.trashed.then_some(s.now)],
                )?;
            }
            "edits" => {
                tx.execute(
                    "UPDATE media SET edits_json = ?2 WHERE id = ?1",
                    params![id, r.edits],
                )?;
                bump = true;
            }
            "developer" => {
                tx.execute(
                    "UPDATE media SET developer = ?2 WHERE id = ?1",
                    params![id, r.developer],
                )?;
                bump = true;
            }
            "current" => {
                tx.execute(
                    "UPDATE media SET current_file_id = ?2 WHERE id = ?1",
                    params![id, r.current],
                )?;
                bump = true;
            }
            // Hidden by the import: locked like an administrator's hiding.
            "hidden" => {
                tx.execute(
                    "UPDATE media SET hidden = ?2, hidden_locked = ?2 WHERE id = ?1",
                    params![id, r.hidden],
                )?;
            }
            col @ ("imported_at" | "roll" | "event" | "title" | "comment" | "rating"
            | "flagged") => {
                let column = match col {
                    "roll" => "import_roll_id",
                    "event" => "event_id",
                    other => other,
                };
                let v = new.get(col).cloned().unwrap_or(Value::Null);
                let sql = format!("UPDATE media SET {column} = ?2 WHERE id = ?1");
                match v {
                    Value::Null => tx.execute(&sql, params![id, Option::<i64>::None])?,
                    Value::Bool(b) => tx.execute(&sql, params![id, b])?,
                    Value::Number(n) => tx.execute(&sql, params![id, n.as_i64()])?,
                    Value::String(t) => tx.execute(&sql, params![id, t])?,
                    _ => 0,
                };
            }
            _ => {}
        }
    }
    if bump {
        tx.execute(
            "UPDATE media SET edits_rev = edits_rev + 1 WHERE id = ?1",
            [id],
        )?;
    }
    Ok(failed)
}

/// Finds or creates the media row of `item`, writes its files, edits, tags and faces.
fn place(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    inputs: &Inputs,
    item: &Item<'_>,
    m: MediaRef,
) -> Result<Option<MediaId>, ImportError> {
    let table = item.table;
    let root = s.root_id(tx, item.path)?;
    let mut notes = Vec::new();
    let mut row = build_row(s, tx, item, root, &mut notes)?;
    let mapped = find(tx, table, item.id, &item.key, "media")?;
    // (media id, fingerprint of the last run, whether newly inserted)
    let (media_id, last, inserted): (MediaId, Option<Fields>, bool) = match mapped {
        Mapped::Deleted(_) => {
            stats(s, item.kind).deleted_on_server += 1;
            drop_dependants(s, inputs, m, true);
            return Ok(None);
        }
        Mapped::Existing(r) => (MediaId(r.entity_id), Some(r.fingerprint), false),
        Mapped::New { reused } => match new_or_adopted(s, tx, inputs, item, m, &row, reused)? {
            Some(v) => v,
            None => return Ok(None),
        },
    };
    location_findings(s, table, item.id, item.path);
    if inserted {
        s.needs_backfill = true;
    }

    // Files, current file, edits.
    let mut files: HashMap<BackingPhotoId, MediaFileId> = HashMap::new();
    let mut files_changed = false;
    if let (MediaRef::Photo(pid), Some(ph)) = (m, item.photo) {
        for (b, role) in inputs.files.get(&pid).cloned().unwrap_or_default() {
            let (file, changed) = super::tail::backing_file(s, tx, media_id, b, role)?;
            files_changed |= changed;
            if let Some(f) = file {
                files.insert(b, f);
            }
        }
        current_and_edits(s, ph, &files, &mut row, &mut notes, inputs);
    }
    for n in notes {
        s.lossy(table, Some(item.id), n);
    }
    let tags = attach_tags(s, tx, inputs, m, media_id, last.as_ref())?;

    // Before any merged field is applied: a hide or unhide by this run shows in the
    // change feed as that transition.
    let was_hidden = gallery_db::changelog::media_hidden(tx, media_id.0)?;
    let changed = if inserted {
        tx.execute(
            "UPDATE media SET edits_json = ?2, developer = ?3, current_file_id = ?4 WHERE id = ?1",
            params![media_id, row.edits, row.developer, row.current],
        )?;
        if row.location.is_some() {
            geocode(tx, media_id, s.now)?;
        }
        let fp = row.fingerprint(&tags.now);
        merge::store(tx, table, item.id, &item.key, media_id.0, &fp, s.now)?;
        record(tx, ChangeEntity::Media, media_id.0, ChangeOp::Insert, s.now)?;
        stats(s, item.kind).inserted += 1;
        if row.hidden {
            s.report.rejected_hidden += 1;
        }
        if item.kind == MediaKind::Video && !row.offline {
            // Shotwell keeps no display rotation: the video's dimensions, orientation and
            // duration come from the media worker's probe. Photos keep Shotwell's values.
            gallery_db::jobs::enqueue(tx, &crate::ingest::jobs::video_probe_job(media_id), s.now)
                .map_err(ImportError::from)?;
            s.report.jobs_enqueued += 1;
        }
        false
    } else {
        let mut last = last.unwrap_or_default();
        // Imports before `hidden` became a merged field never wrote it: they left every
        // row visible, so a missing key means `false`.
        last.entry("hidden").or_insert(json!(false));
        let mut new = Fields::new();
        let all = row.merged();
        for k in MERGED {
            if let Some(v) = all.get(k) {
                new.insert(k.to_owned(), v.clone());
            }
        }
        let cur = read_current(tx, media_id)?;
        let mut mg = three_way(&new, &last, &cur);
        hidden_follows_rating(&mut mg, &new, &cur);
        s.kept(table, Some(item.id), &mg.kept);
        let failed = apply_fields(s, tx, media_id, &mg.apply, &new, &row)?;
        if mg.apply.iter().any(|k| k == "hidden") {
            if row.hidden {
                s.report.rejected_hidden += 1;
            } else {
                s.report.rejected_unhidden += 1;
            }
        }
        for k in &failed {
            if let Some(v) = last.get(k) {
                mg.fingerprint.insert(k.clone(), v.clone());
            }
            s.report.kept_server_changes.push(Finding::new(
                table,
                Some(item.id),
                format!("{k} changed in Shotwell but cannot be applied (path in use); retried on the next run"),
            ));
        }
        mg.fingerprint.insert(
            "tags".into(),
            json!(tags.now.iter().map(|t| t.0).collect::<Vec<_>>()),
        );
        merge::store(
            tx,
            table,
            item.id,
            &item.key,
            media_id.0,
            &mg.fingerprint,
            s.now,
        )?;
        mg.apply.len() > failed.len() || tags.changed || files_changed
    };
    if !inserted {
        if changed {
            crate::media::record_hidden_updates(tx, &[(media_id.0, was_hidden)], s.now)?;
            stats(s, item.kind).updated += 1;
        } else {
            stats(s, item.kind).unchanged += 1;
        }
    }
    if let (MediaRef::Photo(pid), Some(ph)) = (m, item.photo) {
        let non_master = ph.editable_id.is_some()
            || (row.format == MediaFormat::Raw
                && ph.developments.get(ph.effective_developer()).is_some());
        for idx in inputs.faces.get(&pid).cloned().unwrap_or_default() {
            if let Some(fl) = s.p.library.face_locations.get(idx) {
                face(s, tx, media_id, ph, fl, non_master)?;
            }
        }
    }
    // Every merged field (location, hidden, trash) is applied: the item's places may be
    // listed now.
    crate::geo::places::announce_listed(tx, &[media_id], s.now)?;
    Ok(Some(media_id))
}

/// Keeps `hidden` in step with the rating the row ends up with: a Shotwell change of
/// `hidden` (which follows Shotwell's "rejected") applies only when the final rating —
/// the new Shotwell rating if that applies too, else the server's — agrees with it.
/// Otherwise the server's `hidden` is kept and reported like any kept server change;
/// the fingerprint still records the Shotwell value.
fn hidden_follows_rating(mg: &mut merge::Merge, new: &Fields, cur: &Fields) {
    let Some(pos) = mg.apply.iter().position(|k| k == "hidden") else {
        return;
    };
    let rating = if mg.apply.iter().any(|k| k == "rating") {
        new.get("rating")
    } else {
        cur.get("rating")
    };
    let rejected = rating.and_then(Value::as_i64) == Some(-1);
    let hidden = new.get("hidden").and_then(Value::as_bool) == Some(true);
    if hidden != rejected {
        let k = mg.apply.remove(pos);
        mg.kept.push(k);
    }
}

/// A Shotwell row with no map row yet: a new media row, an adopted existing one, or
/// nothing (path conflict).
#[allow(clippy::too_many_arguments)]
fn new_or_adopted(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    inputs: &Inputs,
    item: &Item<'_>,
    m: MediaRef,
    row: &Row,
    reused: Vec<MapRow>,
) -> Result<Option<(MediaId, Option<Fields>, bool)>, ImportError> {
    let table = item.table;
    let kind = item.kind.as_str();
    // A row imported under the same id with another key: the same file means the same
    // item (relink), anything else is id reuse.
    for old in &reused {
        let same_path: Option<i64> = tx
            .query_row(
                "SELECT id FROM media WHERE id = ?1 AND root_id = ?2 AND rel_path = ?3",
                params![old.entity_id, row.root, row.rel],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = same_path {
            s.note(
                table,
                Some(item.id),
                format!("time_created changed for the same file; relinked to media {id}"),
            );
            return Ok(Some((MediaId(id), Some(old.fingerprint.clone()), false)));
        }
    }
    if !reused.is_empty() {
        s.reused(table, item.id, &reused, &item.key);
    }
    // Releases the (kind, id) pair from whatever row still carries it.
    let release = || {
        tx.execute(
            "UPDATE media SET shotwell_kind = NULL, shotwell_id = NULL \
             WHERE shotwell_kind = ?1 AND shotwell_id = ?2",
            params![kind, item.id],
        )
    };
    match path_use(tx, row.root, &row.rel)? {
        PathUse::Free => {
            release()?;
            let id = insert_media(s, tx, row, item)?;
            Ok(Some((id, None, true)))
        }
        PathUse::Media(id, None) if !merge::entity_mapped(tx, table, id.0)? => {
            release()?;
            tx.execute(
                "UPDATE media SET shotwell_kind = ?2, shotwell_id = ?3 WHERE id = ?1",
                params![id, kind, item.id],
            )?;
            s.note(
                table,
                Some(item.id),
                format!("media {id} already existed at this path; adopted"),
            );
            let base = adoption_baseline(&row.merged());
            Ok(Some((id, Some(base), false)))
        }
        PathUse::Media(id, _) => {
            stats(s, item.kind).unmapped += 1;
            s.unmapped(
                table,
                Some(item.id),
                format!(
                    "the path is already used by media {id}, imported from another Shotwell row"
                ),
            );
            drop_dependants(s, inputs, m, false);
            Ok(None)
        }
        PathUse::File(f, owner) => {
            stats(s, item.kind).unmapped += 1;
            s.unmapped(
                table,
                Some(item.id),
                format!("the path is already file {f} of media {owner}"),
            );
            drop_dependants(s, inputs, m, false);
            Ok(None)
        }
        PathUse::Pending => {
            stats(s, item.kind).unmapped += 1;
            s.unmapped(
                table,
                Some(item.id),
                "an upload is being placed at this path; run the import again later",
            );
            drop_dependants(s, inputs, m, false);
            Ok(None)
        }
    }
}

/// Sets developer, current file and edits of a photo row.
fn current_and_edits(
    s: &Session<'_>,
    ph: &Photo,
    files: &HashMap<BackingPhotoId, MediaFileId>,
    row: &mut Row,
    notes: &mut Vec<String>,
    inputs: &Inputs,
) {
    let lib = &s.p.library;
    let is_raw = row.format == MediaFormat::Raw;
    let dev = ph.effective_developer();
    if is_raw {
        row.developer = Some(developer(dev));
    }
    let editable = ph.editable_id.and_then(|b| lib.backing_photo(b));
    let development = if is_raw {
        ph.developments.get(dev).and_then(|b| lib.backing_photo(b))
    } else {
        None
    };
    // The backing whose frame the edits are in: the file actually shown. An edited
    // copy or development that was not imported leaves the master shown (the embedded
    // developer renders from its preview, whose frame it keeps).
    let imported = |b: &&BackingPhoto| files.contains_key(&b.id);
    let current_backing: Option<&BackingPhoto> = match (editable, development) {
        (Some(e), _) => Some(e).filter(imported),
        (None, Some(d)) if dev != shotwell_import::RawDeveloper::Embedded => {
            Some(d).filter(imported)
        }
        (None, d) => d,
    };
    row.current = match (editable, development) {
        (Some(e), _) => files.get(&e.id).copied(),
        (None, Some(d)) if dev != shotwell_import::RawDeveloper::Embedded => {
            files.get(&d.id).copied()
        }
        _ => None,
    };
    if is_raw
        && dev != shotwell_import::RawDeveloper::Embedded
        && editable.is_none()
        && row.current.is_none()
    {
        notes.push(format!(
            "developer {} has no development file; the RAW master is shown",
            row.developer.map_or("?", |d| d.as_str())
        ));
    }
    if ph.editable_id.is_some() && editable.is_some() && row.current.is_none() {
        notes.push("the externally edited file was not imported; the master is shown".to_owned());
    }
    let basis = match current_backing {
        Some(b) => b.width.zip(b.height),
        None => ph.width.zip(ph.height),
    };
    let mut edit_notes = Vec::new();
    let e = edits::convert(
        EditInput {
            transformations: ph.transformations.as_ref(),
            orientation: ph.orientation,
            master_orientation: ph.original_orientation,
            backing_orientation: current_backing.and_then(|b| b.original_orientation),
            basis,
        },
        &mut edit_notes,
    );
    notes.extend(edit_notes.into_iter().map(|n| format!("edits: {n}")));
    if inputs.number_quirks.contains(&ph.id.0) {
        notes.push(format!(
            "edits: numbers with a locale comma read as Shotwell reads them (prefix only); \
             original transformations: {}",
            ph.transformations_raw.as_deref().unwrap_or_default()
        ));
    }
    row.edits = e.and_then(|e| serde_json::to_string(&e).ok());
}

struct TagOutcome {
    now: BTreeSet<TagId>,
    changed: bool,
}

/// Three-way merge of the tag set: Shotwell additions are attached unless already
/// there, Shotwell removals are detached when the server still has them, server-side
/// detachments of imported tags stay detached.
fn attach_tags(
    s: &mut Session<'_>,
    tx: &Connection,
    inputs: &Inputs,
    m: MediaRef,
    media: MediaId,
    last: Option<&Fields>,
) -> Result<TagOutcome, ImportError> {
    let nodes = inputs.attachments.get(&m).cloned().unwrap_or_default();
    let mut wanted = BTreeSet::new();
    for n in &nodes {
        match s.live_tag(tx, *n)? {
            Some(t) => {
                if !wanted.insert(t) {
                    s.report.counts.tag_attachments.unchanged += 1;
                }
            }
            None => s.report.counts.tag_attachments.deleted_on_server += 1,
        }
    }
    let last_set: BTreeSet<TagId> = last
        .and_then(|f| f.get("tags"))
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).map(TagId).collect())
        .unwrap_or_default();
    let cur: BTreeSet<TagId> = tx
        .prepare_cached("SELECT tag_id FROM media_tags WHERE media_id = ?1")?
        .query_map([media], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = false;
    for t in &wanted {
        let c = &mut s.report.counts.tag_attachments;
        if cur.contains(t) {
            c.unchanged += 1;
        } else if last_set.contains(t) {
            c.deleted_on_server += 1;
        } else {
            tx.prepare_cached(
                "INSERT OR IGNORE INTO media_tags (media_id, tag_id) VALUES (?1, ?2)",
            )?
            .execute(params![media, t])?;
            c.inserted += 1;
            changed = true;
        }
    }
    for t in last_set.difference(&wanted) {
        if cur.contains(t) {
            tx.prepare_cached("DELETE FROM media_tags WHERE media_id = ?1 AND tag_id = ?2")?
                .execute(params![media, t])?;
            changed = true;
        }
    }
    Ok(TagOutcome {
        now: wanted,
        changed,
    })
}

fn face(
    s: &mut Session<'_>,
    tx: &Connection,
    media: MediaId,
    ph: &Photo,
    fl: &FaceLocation,
    non_master: bool,
) -> Result<(), ImportError> {
    const T: &str = "FaceLocationTable";
    let row = Some(fl.id.0);
    if !s.faces_enabled {
        s.report.counts.faces.skipped += 1;
        return Ok(());
    }
    let was_imported = s.persons.get(&fl.face_id).copied().flatten().is_some();
    let Some(person) = s.live_person(tx, fl.face_id)? else {
        if was_imported {
            s.report.counts.faces.deleted_on_server += 1;
            return Ok(());
        }
        s.report.counts.faces.skipped += 1;
        s.skipped(
            T,
            row,
            "the person was not imported or was deleted on the server",
        );
        return Ok(());
    };
    let Some(b) = fl.geometry.to_oriented(ph.orientation).clamped() else {
        s.report.counts.faces.skipped += 1;
        s.skipped(T, row, "face rectangle lies outside the image");
        return Ok(());
    };
    let unclamped = fl.geometry.to_oriented(ph.orientation);
    if (
        unclamped.left,
        unclamped.top,
        unclamped.width,
        unclamped.height,
    ) != (b.left, b.top, b.width, b.height)
    {
        s.lossy(T, row, "face rectangle clamped to the image");
    }
    if non_master {
        s.lossy(
            T,
            row,
            "face geometry refers to the edited / developed version, stored as fractions",
        );
    }
    let new = match json!({"box": [b.left, b.top, b.width, b.height], "person": person.0}) {
        Value::Object(m) => m,
        _ => Fields::new(),
    };
    let key = fl.photo_id.0.to_string();
    match find(tx, T, fl.id.0, &key, "faces")? {
        Mapped::Deleted(_) => s.report.counts.faces.deleted_on_server += 1,
        Mapped::Existing(m) => {
            let id = FaceId(m.entity_id);
            let cur = tx.query_row(
                "SELECT box_x, box_y, box_w, box_h, person_id FROM faces WHERE id = ?1",
                [id],
                |r| {
                    Ok(json!({
                        "box": [r.get::<_, f64>(0)?, r.get::<_, f64>(1)?, r.get::<_, f64>(2)?, r.get::<_, f64>(3)?],
                        "person": r.get::<_, Option<i64>>(4)?,
                    }))
                },
            )?;
            let cur = match cur {
                Value::Object(m) => m,
                _ => Fields::new(),
            };
            let mg = three_way(&new, &m.fingerprint, &cur);
            s.kept(T, row, &mg.kept);
            for k in &mg.apply {
                if k == "box" {
                    tx.execute(
                        "UPDATE faces SET box_x = ?2, box_y = ?3, box_w = ?4, box_h = ?5 WHERE id = ?1",
                        params![id, b.left, b.top, b.width, b.height],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE faces SET person_id = ?2, state = 'confirmed' WHERE id = ?1",
                        params![id, person],
                    )?;
                }
            }
            if mg.apply.is_empty() {
                s.report.counts.faces.unchanged += 1;
            } else {
                tx.execute(
                    "UPDATE faces SET updated_at = ?2 WHERE id = ?1",
                    params![id, s.now],
                )?;
                record(tx, ChangeEntity::Face, id.0, ChangeOp::Update, s.now)?;
                s.report.counts.faces.updated += 1;
            }
            merge::store(tx, T, fl.id.0, &key, id.0, &mg.fingerprint, s.now)?;
        }
        Mapped::New { reused } => {
            s.reused(T, fl.id.0, &reused, &key);
            tx.prepare_cached(
                "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, \
                     source, created_at, updated_at, shotwell_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'confirmed', 'shotwell', ?7, ?7, ?8)",
            )?
            .execute(params![
                media, b.left, b.top, b.width, b.height, person, s.now, fl.id.0
            ])?;
            let id = FaceId(tx.last_insert_rowid());
            record(tx, ChangeEntity::Face, id.0, ChangeOp::Insert, s.now)?;
            merge::store(tx, T, fl.id.0, &key, id.0, &new, s.now)?;
            s.report.counts.faces.inserted += 1;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_md5() {
        assert_eq!(ext_format("a.NEF"), Some(MediaFormat::Raw));
        assert_eq!(ext_format("clip.MTS"), Some(MediaFormat::Mts));
        assert_eq!(ext_format("noext"), None);
        assert_eq!(
            format_of(FileFormat::Unknown(7), "x.heic"),
            (MediaFormat::Heif, true)
        );
        assert_eq!(
            md5_of(Some("d41d8cd98f00b204e9800998ecf8427e")).map(|m| hex(&m)),
            Some("d41d8cd98f00b204e9800998ecf8427e".to_owned())
        );
        assert_eq!(md5_of(Some("md5-2")), None);
        assert_eq!(md5_of(Some("zz1d8cd98f00b204e9800998ecf8427e")), None);
    }
}
