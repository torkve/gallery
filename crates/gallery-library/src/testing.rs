//! Fixture helpers for tests of this crate and of crates built on it: insert media
//! rows directly, without the ingest pipeline.

use rusqlite::{Connection, params};

use gallery_types::{
    ChangeEntity, ChangeOp, DeviceId, EventId, ImportRollId, LocalDateTime, MediaFormat, MediaId,
    MediaKind, RootId, Sha256Digest, Timestamp, UserId,
};

use crate::error::Result;

/// A media row to insert. Defaults: a JPEG photo `IMG_<n>.JPG` in the root's top
/// directory, 4000×3000, no capture time.
#[derive(Debug, Clone)]
pub struct MediaFixture {
    /// Root.
    pub root: RootId,
    /// Relative path (also determines `file_name`).
    pub rel_path: String,
    /// Kind.
    pub kind: MediaKind,
    /// Format.
    pub format: MediaFormat,
    /// Size in bytes.
    pub size: i64,
    /// Capture time (local wall clock); the instant is derived as UTC + `offset_min`.
    pub taken_local: Option<LocalDateTime>,
    /// UTC offset of `taken_local`, minutes.
    pub offset_min: i16,
    /// Title.
    pub title: Option<String>,
    /// Comment.
    pub comment: Option<String>,
    /// Rating.
    pub rating: i8,
    /// Flag.
    pub flagged: bool,
    /// Hidden.
    pub hidden: bool,
    /// Trashed at.
    pub trashed_at: Option<Timestamp>,
    /// Event.
    pub event: Option<EventId>,
    /// Import roll.
    pub roll: Option<ImportRollId>,
    /// Location.
    pub location: Option<(f64, f64)>,
    /// SHA-256.
    pub sha256: Option<Sha256Digest>,
    /// MD5 (raw bytes).
    pub md5: Option<[u8; 16]>,
    /// Import time.
    pub imported_at: Timestamp,
}

impl MediaFixture {
    /// A photo at `rel_path` in `root`.
    pub fn new(root: RootId, rel_path: impl Into<String>) -> Self {
        Self {
            root,
            rel_path: rel_path.into(),
            kind: MediaKind::Photo,
            format: MediaFormat::Jpeg,
            size: 1000,
            taken_local: None,
            offset_min: 0,
            title: None,
            comment: None,
            rating: 0,
            flagged: false,
            hidden: false,
            trashed_at: None,
            event: None,
            roll: None,
            location: None,
            sha256: None,
            md5: None,
            imported_at: Timestamp::from_unix_secs(1_700_000_000),
        }
    }

    /// Sets the capture time (`YYYY-MM-DDTHH:MM:SS`, UTC offset 0).
    pub fn taken(mut self, local: &str) -> Self {
        self.taken_local = local.parse().ok();
        self
    }

    /// Inserts the row and returns its id (records a `change_log` insert).
    pub fn insert(&self, conn: &Connection, now: Timestamp) -> Result<MediaId> {
        let file_name = self
            .rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&self.rel_path)
            .to_owned();
        let (utc, local) = match self.taken_local {
            Some(l) => {
                let off = time::UtcOffset::from_whole_seconds(i32::from(self.offset_min) * 60)
                    .unwrap_or(time::UtcOffset::UTC);
                (
                    Some(Timestamp::from_offset_date_time(l.0.assume_offset(off))),
                    Some(l.to_string()),
                )
            }
            None => (None, None),
        };
        let (lat, lon, src) = match self.location {
            Some((lat, lon)) => (Some(lat), Some(lon), Some("exif")),
            None => (None, None, None),
        };
        conn.execute(
            "INSERT INTO media (kind, root_id, rel_path, file_name, size, md5, sha256, format, \
                 width, height, taken_utc, taken_offset_min, taken_local, imported_at, \
                 import_roll_id, event_id, title, comment, rating, flagged, hidden, trashed_at, \
                 lat, lon, location_source, hidden_locked) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 4000, 3000, ?9, ?10, ?11, ?12, ?13, ?14, \
                 ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?19)",
            params![
                self.kind,
                self.root,
                self.rel_path,
                file_name,
                self.size,
                self.md5.map(|m| m.to_vec()),
                self.sha256,
                self.format,
                utc,
                self.taken_local.map(|_| i64::from(self.offset_min)),
                local,
                self.imported_at,
                self.roll,
                self.event,
                self.title,
                self.comment,
                i64::from(self.rating),
                self.flagged,
                self.hidden,
                self.trashed_at,
                lat,
                lon,
                src,
            ],
        )?;
        let id = MediaId(conn.last_insert_rowid());
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Media,
            id.0,
            ChangeOp::Insert,
            gallery_db::changelog::media_scope(conn, id.0)?,
            now,
        )?;
        Ok(id)
    }
}

/// Inserts an import roll and returns its id.
pub fn insert_roll(conn: &Connection, started_at: Timestamp, source: &str) -> Result<ImportRollId> {
    conn.execute(
        "INSERT INTO import_rolls (started_at, source) VALUES (?1, ?2)",
        params![started_at, source],
    )?;
    Ok(ImportRollId(conn.last_insert_rowid()))
}

/// Inserts a phone-upload (`device`) import roll of `user`'s `device` and returns its id.
pub fn insert_device_roll(
    conn: &Connection,
    started_at: Timestamp,
    user: UserId,
    device: DeviceId,
) -> Result<ImportRollId> {
    conn.execute(
        "INSERT INTO import_rolls (started_at, source, user_id, device_id) \
         VALUES (?1, 'device', ?2, ?3)",
        params![started_at, user, device],
    )?;
    Ok(ImportRollId(conn.last_insert_rowid()))
}
