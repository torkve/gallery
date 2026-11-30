//! Reading every table of the snapshot into the model, with column discovery
//! (`PRAGMA table_info`) so that schema 20 and schema 24 databases both work.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path};

use rusqlite::Connection;
use rusqlite::types::ValueRef;

use crate::cnum::ascii_strtoll;
use crate::error::Error;
use crate::faces::parse_geometry;
use crate::ids::{
    BackingPhotoId, EventId, FaceId, FaceLocationId, ImportId, MediaRef, PhotoId, SavedSearchId,
    TagId, TombstoneId, VideoId, parse_source_id,
};
use crate::model::{
    BackingPhoto, BackingRole, Backlinks, Developments, Event, Face, FaceLocation, FileFormat, Gps,
    MediaPath, Orientation, Photo, PhotoFlags, Rating, RawDeveloper, ShotwellLibrary, ShotwellTime,
    Tombstone, TombstoneReason, VersionInfo, Video, VideoFlags,
};
use crate::report::{EntityCount, IssueBuilder, IssueKind, Report, Severity};
use crate::search::{
    DateContext, FlagState, MediaTypeContext, ModifiedContext, ModifiedState, RatingContext,
    SavedSearch, SearchCondition, SearchMediaType, SearchOperator, SearchType, TextContext,
};
use crate::tags::{TagRow, TreeNote, build_tree, decode_id_list};
use crate::transform::{TransformNote, decode_transformations};
use crate::{ReadOptions, ReadOutcome};

/// Schema versions this reader was written against.
const SUPPORTED_SCHEMAS: [i64; 2] = [20, 24];

#[derive(Debug, Clone)]
enum Cell {
    Null,
    Int(i64),
    Real(f64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}

impl Cell {
    fn from_ref(v: ValueRef<'_>) -> Self {
        match v {
            ValueRef::Null => Cell::Null,
            ValueRef::Integer(i) => Cell::Int(i),
            ValueRef::Real(f) => Cell::Real(f),
            ValueRef::Text(t) => Cell::Text(t.to_vec()),
            ValueRef::Blob(b) => Cell::Blob(b.to_vec()),
        }
    }

    fn describe(&self) -> String {
        match self {
            Cell::Null => "NULL".to_owned(),
            Cell::Int(i) => i.to_string(),
            Cell::Real(f) => f.to_string(),
            Cell::Text(t) => String::from_utf8_lossy(t).into_owned(),
            Cell::Blob(b) => format!("<blob of {} bytes>", b.len()),
        }
    }
}

/// Column layout of one table.
struct TableSpec {
    name: &'static str,
    /// Columns without which a row is useless.
    required: &'static [&'static str],
    /// Columns of the schema-20 DDL (a missing one is reported).
    known: &'static [&'static str],
    /// Columns of later schemas (absence is normal).
    optional: &'static [&'static str],
}

const PHOTO: TableSpec = TableSpec {
    name: "PhotoTable",
    required: &["id", "filename"],
    known: &[
        "width",
        "height",
        "filesize",
        "timestamp",
        "exposure_time",
        "orientation",
        "original_orientation",
        "import_id",
        "event_id",
        "transformations",
        "md5",
        "thumbnail_md5",
        "exif_md5",
        "time_created",
        "flags",
        "rating",
        "file_format",
        "title",
        "backlinks",
        "time_reimported",
        "editable_id",
        "metadata_dirty",
        "developer",
        "develop_shotwell_id",
        "develop_camera_id",
        "develop_embedded_id",
        "comment",
    ],
    optional: &["has_gps", "gps_lat", "gps_lon"],
};

const VIDEO: TableSpec = TableSpec {
    name: "VideoTable",
    required: &["id", "filename"],
    known: &[
        "width",
        "height",
        "clip_duration",
        "is_interpretable",
        "filesize",
        "timestamp",
        "exposure_time",
        "import_id",
        "event_id",
        "md5",
        "time_created",
        "rating",
        "title",
        "backlinks",
        "time_reimported",
        "flags",
        "comment",
    ],
    optional: &[],
};

const BACKING: TableSpec = TableSpec {
    name: "BackingPhotoTable",
    required: &["id", "filepath"],
    known: &[
        "timestamp",
        "filesize",
        "width",
        "height",
        "original_orientation",
        "file_format",
        "time_created",
    ],
    optional: &[],
};

const EVENT: TableSpec = TableSpec {
    name: "EventTable",
    required: &["id"],
    known: &[
        "name",
        "primary_photo_id",
        "time_created",
        "primary_source_id",
        "comment",
    ],
    optional: &[],
};

const TAG: TableSpec = TableSpec {
    name: "TagTable",
    required: &["id", "name"],
    known: &["photo_id_list", "time_created"],
    optional: &[],
};

const FACE: TableSpec = TableSpec {
    name: "FaceTable",
    required: &["id", "name"],
    known: &["time_created"],
    optional: &["ref"],
};

const FACE_LOCATION: TableSpec = TableSpec {
    name: "FaceLocationTable",
    required: &["id", "face_id", "photo_id", "geometry"],
    known: &[],
    optional: &["vec", "guess"],
};

const SEARCH: TableSpec = TableSpec {
    name: "SavedSearchDBTable",
    required: &["id", "name", "operator"],
    known: &[],
    optional: &[],
};

const SEARCH_TEXT: TableSpec = TableSpec {
    name: "SavedSearchDBTable_Text",
    required: &["id", "search_id", "search_type", "context"],
    known: &["text"],
    optional: &[],
};

const SEARCH_MEDIA: TableSpec = TableSpec {
    name: "SavedSearchDBTable_MediaType",
    required: &["id", "search_id", "search_type", "context", "type"],
    known: &[],
    optional: &[],
};

const SEARCH_FLAGGED: TableSpec = TableSpec {
    name: "SavedSearchDBTable_Flagged",
    required: &["id", "search_id", "search_type", "flag_state"],
    known: &[],
    optional: &[],
};

const SEARCH_MODIFIED: TableSpec = TableSpec {
    name: "SavedSearchDBTable_Modified",
    required: &[
        "id",
        "search_id",
        "search_type",
        "context",
        "modified_state",
    ],
    known: &[],
    optional: &[],
};

const SEARCH_RATING: TableSpec = TableSpec {
    name: "SavedSearchDBTable_Rating",
    required: &["id", "search_id", "search_type", "rating", "context"],
    known: &[],
    optional: &[],
};

const SEARCH_DATE: TableSpec = TableSpec {
    name: "SavedSearchDBTable_Date",
    required: &[
        "id",
        "search_id",
        "search_type",
        "context",
        "date_one",
        "date_two",
    ],
    known: &[],
    optional: &[],
};

const TOMBSTONE: TableSpec = TableSpec {
    name: "TombstoneTable",
    required: &["id", "filepath"],
    known: &["filesize", "md5", "time_created", "reason"],
    optional: &[],
};

const VERSION: TableSpec = TableSpec {
    name: "VersionTable",
    required: &["schema_version"],
    known: &["id", "app_version", "user_data"],
    optional: &[],
};

/// Rows of one table, cells addressed by column name.
struct RawTable {
    name: &'static str,
    columns: Vec<&'static str>,
    rows: Vec<Vec<Cell>>,
}

/// One row being decoded; collects issues into the report.
struct Row<'a> {
    table: &'static str,
    id: Option<i64>,
    columns: &'a [&'static str],
    cells: &'a [Cell],
}

impl<'a> Row<'a> {
    fn cell(&self, col: &str) -> &'a Cell {
        const NULL: &Cell = &Cell::Null;
        self.columns
            .iter()
            .position(|c| *c == col)
            .and_then(|i| self.cells.get(i))
            .unwrap_or(NULL)
    }

    /// Whether the table has this column at all.
    fn has(&self, col: &str) -> bool {
        self.columns.contains(&col)
    }

    fn issue(&self, severity: Severity, kind: IssueKind) -> IssueBuilder {
        IssueBuilder::new(severity, kind, self.table).row(self.id)
    }
}

struct Reader<'c> {
    conn: &'c Connection,
    tables: HashSet<String>,
    report: Report,
}

/// Reads a whole library from an open (snapshot) connection.
pub(crate) fn read_connection(conn: &Connection, opts: &ReadOptions) -> Result<ReadOutcome, Error> {
    let mut rd = Reader::new(conn)?;
    if !rd.tables.contains("PhotoTable") {
        return Err(Error::NotShotwell(
            "the database has no PhotoTable".to_owned(),
        ));
    }
    let version = rd.read_version()?;
    rd.report.schema_version = version.schema_version;
    rd.report.app_version = version.app_version.clone();

    let mut photos = rd.read_photos()?;
    let mut videos = rd.read_videos()?;
    let mut backing_photos = rd.read_backing()?;
    let mut events = rd.read_events()?;
    let mut tags = rd.read_tags()?;
    let faces = rd.read_faces()?;
    let tombstones = rd.read_tombstones()?;

    let photo_ids: HashSet<PhotoId> = photos.iter().map(|p| p.id).collect();
    let video_ids: HashSet<VideoId> = videos.iter().map(|v| v.id).collect();
    let event_ids: HashSet<EventId> = events.iter().map(|e| e.id).collect();
    let tag_ids: HashSet<TagId> = tags.iter().map(|t| t.id).collect();
    let face_ids: HashSet<FaceId> = faces.iter().map(|f| f.id).collect();
    let backing_ids: HashSet<BackingPhotoId> = backing_photos.iter().map(|b| b.id).collect();
    let media_exists = |m: MediaRef| match m {
        MediaRef::Photo(id) => photo_ids.contains(&id),
        MediaRef::Video(id) => video_ids.contains(&id),
    };

    let face_locations = rd.read_face_locations(&photo_ids, &face_ids)?;
    let saved_searches = rd.read_saved_searches()?;

    // Cross references of media rows.
    let mut backlink_attachments: Vec<(MediaRef, TagId)> = Vec::new();
    for p in &mut photos {
        let media = MediaRef::Photo(p.id);
        p.event_id = rd.check_event(PHOTO.name, p.id.0, p.event_id, &event_ids);
        p.editable_id = rd.check_backing(p.id.0, "editable_id", p.editable_id, &backing_ids);
        p.developments = Developments {
            shotwell: rd.check_backing(
                p.id.0,
                "develop_shotwell_id",
                p.developments.shotwell,
                &backing_ids,
            ),
            camera: rd.check_backing(
                p.id.0,
                "develop_camera_id",
                p.developments.camera,
                &backing_ids,
            ),
            embedded: rd.check_backing(
                p.id.0,
                "develop_embedded_id",
                p.developments.embedded,
                &backing_ids,
            ),
        };
        p.backlinks = rd.decode_backlinks(
            PHOTO.name,
            p.id.0,
            p.backlinks_raw.as_deref(),
            p.is_unlinked(),
            &tag_ids,
            &event_ids,
        );
        if p.is_unlinked() {
            backlink_attachments.extend(p.backlinks.tags.iter().map(|&t| (media, t)));
        }
        rd.check_path(
            PHOTO.name,
            p.id.0,
            "filename",
            &p.path,
            opts.library_root.as_deref(),
        );
    }
    for v in &mut videos {
        let media = MediaRef::Video(v.id);
        v.event_id = rd.check_event(VIDEO.name, v.id.0, v.event_id, &event_ids);
        v.backlinks = rd.decode_backlinks(
            VIDEO.name,
            v.id.0,
            v.backlinks_raw.as_deref(),
            v.is_unlinked(),
            &tag_ids,
            &event_ids,
        );
        if v.is_unlinked() {
            backlink_attachments.extend(v.backlinks.tags.iter().map(|&t| (media, t)));
        }
        rd.check_path(
            VIDEO.name,
            v.id.0,
            "filename",
            &v.path,
            opts.library_root.as_deref(),
        );
    }

    // Backing photo usage.
    let mut used_by: HashMap<BackingPhotoId, Vec<(PhotoId, BackingRole)>> = HashMap::new();
    for p in &photos {
        let links = [
            (p.editable_id, BackingRole::Editable),
            (
                p.developments.shotwell,
                BackingRole::Development(RawDeveloper::Shotwell),
            ),
            (
                p.developments.camera,
                BackingRole::Development(RawDeveloper::Camera),
            ),
            (
                p.developments.embedded,
                BackingRole::Development(RawDeveloper::Embedded),
            ),
        ];
        for (id, role) in links {
            if let Some(id) = id {
                used_by.entry(id).or_default().push((p.id, role));
            }
        }
    }
    for b in &mut backing_photos {
        b.used_by = used_by.remove(&b.id).unwrap_or_default();
        let distinct: HashSet<PhotoId> = b.used_by.iter().map(|(p, _)| *p).collect();
        if b.used_by.is_empty() {
            rd.report.push(
                IssueBuilder::new(Severity::Info, IssueKind::BackingPhotoUsage, BACKING.name)
                    .row(Some(b.id.0))
                    .raw(b.path.display_lossy())
                    .message("no photo refers to this backing photo"),
            );
        } else if distinct.len() > 1 {
            rd.report.push(
                IssueBuilder::new(Severity::Info, IssueKind::BackingPhotoUsage, BACKING.name)
                    .row(Some(b.id.0))
                    .message(format!(
                        "backing photo is shared by {} photos",
                        distinct.len()
                    )),
            );
        }
        rd.check_path(
            BACKING.name,
            b.id.0,
            "filepath",
            &b.path,
            opts.library_root.as_deref(),
        );
    }

    // Event primaries.
    for e in &mut events {
        if let Some(primary) = e.primary
            && !media_exists(primary)
        {
            rd.report.push(
                IssueBuilder::new(Severity::Warning, IssueKind::DanglingReference, EVENT.name)
                    .row(Some(e.id.0))
                    .column("primary_source_id")
                    .raw(primary.source_id())
                    .message(format!("primary media {primary} does not exist")),
            );
            e.primary = None;
        }
    }

    // Tag members.
    for t in &mut tags {
        let before = std::mem::take(&mut t.members);
        for m in before {
            if media_exists(m) {
                t.members.push(m);
            } else {
                rd.report.push(
                    IssueBuilder::new(Severity::Warning, IssueKind::DanglingReference, TAG.name)
                        .row(Some(t.id.0))
                        .column("photo_id_list")
                        .raw(m.source_id())
                        .message(format!("tagged media {m} does not exist")),
                );
            }
        }
    }
    let (tag_tree, notes) = build_tree(&mut tags, &backlink_attachments);
    for note in notes {
        rd.report_tree_note(note);
    }

    let counts = &mut rd.report.counts;
    counts.tags.decoded = tags.iter().filter(|t| t.node.is_some()).count();
    counts.tag_nodes = tag_tree.nodes.len();
    counts.tag_attachments = tag_tree.attachments.len();

    let library = ShotwellLibrary {
        version,
        photos,
        videos,
        backing_photos,
        events,
        tags,
        tag_tree,
        faces,
        face_locations,
        saved_searches,
        tombstones,
    };
    Ok(ReadOutcome {
        library,
        report: rd.report,
    })
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl<'c> Reader<'c> {
    fn new(conn: &'c Connection) -> Result<Self, Error> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
            .map_err(Error::sqlite("listing tables"))?;
        let tables = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .and_then(|rows| rows.collect::<Result<HashSet<_>, _>>())
            .map_err(Error::sqlite("listing tables"))?;
        Ok(Self {
            conn,
            tables,
            report: Report::default(),
        })
    }

    fn table_columns(&self, table: &str) -> Result<Vec<String>, Error> {
        let mut stmt = self
            .conn
            .prepare(&format!("PRAGMA table_info({})", quote_ident(table)))
            .map_err(Error::sqlite("reading table_info"))?;
        stmt.query_map([], |r| r.get::<_, String>(1))
            .and_then(|rows| rows.collect())
            .map_err(Error::sqlite("reading table_info"))
    }

    /// Reads all rows of a table; `None` when the table or a required column is missing
    /// (reported).
    fn load(&mut self, spec: &TableSpec) -> Result<Option<RawTable>, Error> {
        if !self.tables.contains(spec.name) {
            self.report.push(
                IssueBuilder::new(Severity::Info, IssueKind::MissingTable, spec.name)
                    .message(format!("table {} does not exist", spec.name)),
            );
            return Ok(None);
        }
        let present = self.table_columns(spec.name)?;
        let has = |c: &str| present.iter().any(|p| p == c);
        for &col in spec.required {
            if !has(col) {
                self.report.push(
                    IssueBuilder::new(Severity::Error, IssueKind::MissingColumn, spec.name)
                        .column(col)
                        .message(format!(
                            "required column {col} is missing; table {} skipped",
                            spec.name
                        )),
                );
                return Ok(None);
            }
        }
        for &col in spec.known {
            if !has(col) {
                self.report.push(
                    IssueBuilder::new(Severity::Info, IssueKind::MissingColumn, spec.name)
                        .column(col)
                        .message(format!("column {col} is missing; read as NULL")),
                );
            }
        }
        let all_known: Vec<&'static str> = spec
            .required
            .iter()
            .chain(spec.known)
            .chain(spec.optional)
            .copied()
            .collect();
        for col in &present {
            if !all_known.contains(&col.as_str()) {
                self.report.push(
                    IssueBuilder::new(Severity::Info, IssueKind::UnknownColumn, spec.name)
                        .column(col)
                        .message(format!("unknown column {col} ignored")),
                );
            }
        }
        let columns: Vec<&'static str> = all_known.into_iter().filter(|c| has(c)).collect();
        let select = columns
            .iter()
            .map(|c| quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let order = if columns.contains(&"id") {
            "\"id\""
        } else {
            "rowid"
        };
        let sql = format!(
            "SELECT {select} FROM {} ORDER BY {order}",
            quote_ident(spec.name)
        );
        let mut stmt = self
            .conn
            .prepare(&sql)
            .map_err(Error::sqlite("preparing a table read"))?;
        let n = columns.len();
        let rows = stmt
            .query_map([], |r| {
                (0..n)
                    .map(|i| r.get_ref(i).map(Cell::from_ref))
                    .collect::<Result<Vec<_>, _>>()
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            .map_err(Error::sqlite("reading a table"))?;
        Ok(Some(RawTable {
            name: spec.name,
            columns,
            rows,
        }))
    }

    fn rows<'t>(table: &'t RawTable) -> impl Iterator<Item = Row<'t>> {
        table.rows.iter().map(|cells| {
            let mut row = Row {
                table: table.name,
                id: None,
                columns: &table.columns,
                cells,
            };
            if let Cell::Int(id) = row.cell("id") {
                row.id = Some(*id);
            }
            row
        })
    }

    // ----- typed cell access -------------------------------------------------------------

    fn int(&mut self, row: &Row<'_>, col: &str) -> Option<i64> {
        match row.cell(col) {
            Cell::Null => None,
            Cell::Int(i) => Some(*i),
            Cell::Real(f) => {
                if f.fract() != 0.0 || !f.is_finite() {
                    self.report.push(
                        row.issue(Severity::Warning, IssueKind::InvalidValue)
                            .column(col)
                            .raw(f.to_string())
                            .message("non-integral number in an integer column; truncated"),
                    );
                }
                // Truncation is what sqlite3_column_int64 does.
                #[allow(clippy::cast_possible_truncation)]
                Some(*f as i64)
            }
            other => {
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::InvalidValue)
                        .column(col)
                        .raw(other.describe())
                        .message("non-numeric value in an integer column; ignored"),
                );
                None
            }
        }
    }

    fn real(&mut self, row: &Row<'_>, col: &str) -> Option<f64> {
        match row.cell(col) {
            Cell::Null => None,
            #[allow(clippy::cast_precision_loss)]
            Cell::Int(i) => Some(*i as f64),
            Cell::Real(f) => Some(*f),
            other => {
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::InvalidValue)
                        .column(col)
                        .raw(other.describe())
                        .message("non-numeric value in a real column; ignored"),
                );
                None
            }
        }
    }

    fn bytes(row: &Row<'_>, col: &str) -> Option<Vec<u8>> {
        match row.cell(col) {
            Cell::Null => None,
            Cell::Int(i) => Some(i.to_string().into_bytes()),
            Cell::Real(f) => Some(f.to_string().into_bytes()),
            Cell::Text(b) | Cell::Blob(b) => Some(b.clone()),
        }
    }

    fn text(&mut self, row: &Row<'_>, col: &str) -> Option<String> {
        let bytes = Self::bytes(row, col)?;
        match String::from_utf8(bytes) {
            Ok(s) => Some(s),
            Err(err) => {
                let lossy = String::from_utf8_lossy(err.as_bytes()).into_owned();
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::NonUtf8Text)
                        .column(col)
                        .raw(lossy.clone())
                        .message("text is not valid UTF-8; invalid bytes replaced"),
                );
                Some(lossy)
            }
        }
    }

    /// A `time_t` column: 0 and NULL are "unset".
    fn time(&mut self, row: &Row<'_>, col: &str) -> Option<ShotwellTime> {
        self.int(row, col).filter(|&t| t != 0).map(ShotwellTime)
    }

    /// An id column where −1 (and NULL) mean "none".
    fn ref_id(&mut self, row: &Row<'_>, col: &str) -> Option<i64> {
        self.int(row, col).filter(|&v| v != -1)
    }

    fn path(&mut self, row: &Row<'_>, col: &str) -> Option<MediaPath> {
        let bytes = Self::bytes(row, col).filter(|b| !b.is_empty());
        if bytes.is_none() {
            self.report.push(
                row.issue(Severity::Error, IssueKind::InvalidValue)
                    .column(col)
                    .message(format!("{col} is NULL or empty; row skipped")),
            );
        }
        bytes.map(|b| MediaPath::from_bytes(&b))
    }

    fn orientation(&mut self, row: &Row<'_>, col: &str) -> Option<Orientation> {
        let value = self.int(row, col);
        let o = value.and_then(Orientation::from_exif);
        if o.is_none() && row.has(col) {
            self.report.push(
                row.issue(Severity::Warning, IssueKind::OrientationOutOfRange)
                    .column(col)
                    .raw(value.map_or_else(|| "NULL".to_owned(), |v| v.to_string()))
                    .message("orientation outside 1..8; top-left assumed"),
            );
        }
        o
    }

    fn rating(&mut self, row: &Row<'_>, col: &str) -> Rating {
        let value = self.int(row, col).unwrap_or(0);
        let rating = Rating::clamped(value);
        if i64::from(rating.get()) != value {
            self.report.push(
                row.issue(Severity::Warning, IssueKind::RatingOutOfRange)
                    .column(col)
                    .raw(value.to_string())
                    .message(format!("rating clamped to {}", rating.get())),
            );
        }
        rating
    }

    fn file_format(&mut self, row: &Row<'_>, col: &str) -> FileFormat {
        let value = self.int(row, col);
        let format = FileFormat::from_db(value.unwrap_or(0));
        if value.is_none() && row.has(col) {
            self.report.push(
                row.issue(Severity::Warning, IssueKind::UnknownFileFormat)
                    .column(col)
                    .message("file_format is NULL; read as JFIF like Shotwell"),
            );
        } else if let FileFormat::Unknown(v) = format {
            self.report.push(
                row.issue(Severity::Warning, IssueKind::UnknownFileFormat)
                    .column(col)
                    .raw(v.to_string())
                    .message("unknown file format"),
            );
        }
        format
    }

    fn flags(&mut self, row: &Row<'_>, col: &str, unknown: impl Fn(u64) -> u64) -> u64 {
        let bits = self.int(row, col).unwrap_or(0).cast_unsigned();
        let extra = unknown(bits);
        if extra != 0 {
            self.report.push(
                row.issue(Severity::Warning, IssueKind::UnknownFlags)
                    .column(col)
                    .raw(format!("{bits:#x}"))
                    .message(format!("unknown flag bits {extra:#x} ignored")),
            );
        }
        bits
    }

    fn transformations(
        &mut self,
        row: &Row<'_>,
    ) -> (Option<crate::Transformations>, Option<String>) {
        let Some(raw) = self.text(row, "transformations") else {
            return (None, None);
        };
        match decode_transformations(&raw) {
            Ok(None) => (None, Some(raw)),
            Ok(Some((t, notes))) => {
                for note in notes {
                    let issue = match note {
                        TransformNote::PartialNumber { group, key, text } => row
                            .issue(Severity::Warning, IssueKind::NumberQuirk)
                            .column("transformations")
                            .raw(text.clone())
                            .message(format!(
                                "[{group}] {key}={text} is only partially numeric; read as Shotwell does"
                            )),
                        TransformNote::GroupNotDecoded { group, reason } => row
                            .issue(Severity::Warning, IssueKind::TransformationDecode)
                            .column("transformations")
                            .message(format!("[{group}] not applied: {reason}")),
                        TransformNote::BadValue { group, key, reason } => row
                            .issue(Severity::Warning, IssueKind::TransformationDecode)
                            .column("transformations")
                            .message(format!("[{group}] {key}: {reason}")),
                        TransformNote::UnknownGroup(group) => row
                            .issue(Severity::Info, IssueKind::UnknownTransformation)
                            .column("transformations")
                            .message(format!("unknown transformation group [{group}] kept verbatim")),
                    };
                    self.report.push(issue);
                }
                (Some(t), Some(raw))
            }
            Err(err) => {
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::KeyFileParse)
                        .column("transformations")
                        .raw(raw.clone())
                        .message(format!("transformations cannot be parsed: {err}")),
                );
                (None, Some(raw))
            }
        }
    }

    // ----- tables -------------------------------------------------------------------------

    fn read_version(&mut self) -> Result<VersionInfo, Error> {
        let mut info = VersionInfo {
            schema_version: None,
            app_version: None,
            user_data: None,
        };
        if let Some(table) = self.load(&VERSION)? {
            // Shotwell: ORDER BY schema_version DESC LIMIT 1.
            let mut best: Option<(i64, Option<String>, Option<String>)> = None;
            for row in Self::rows(&table) {
                let Some(v) = self.int(&row, "schema_version") else {
                    continue;
                };
                let app = self.text(&row, "app_version");
                let user = self.text(&row, "user_data");
                if best.as_ref().is_none_or(|(b, _, _)| v > *b) {
                    best = Some((v, app, user));
                }
            }
            if let Some((v, app, user)) = best {
                info = VersionInfo {
                    schema_version: Some(v),
                    app_version: app,
                    user_data: user,
                };
            }
        }
        match info.schema_version {
            Some(v) if SUPPORTED_SCHEMAS.contains(&v) => {}
            other => self.report.push(
                IssueBuilder::new(
                    Severity::Warning,
                    IssueKind::UnsupportedSchema,
                    VERSION.name,
                )
                .raw(other.map_or_else(|| "none".to_owned(), |v| v.to_string()))
                .message(
                    "schema version is not 20 or 24; columns are discovered and read best-effort",
                ),
            ),
        }
        Ok(info)
    }

    fn read_photos(&mut self) -> Result<Vec<Photo>, Error> {
        let Some(table) = self.load(&PHOTO)? else {
            return Ok(Vec::new());
        };
        let has_gps = table.columns.iter().any(|c| PHOTO.optional.contains(c));
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(path) = self.path(&row, "filename") else {
                continue;
            };
            let (transformations, transformations_raw) = self.transformations(&row);
            let developer_text = self.text(&row, "developer");
            let developer = developer_text.as_deref().and_then(|t| {
                let d = RawDeveloper::from_db(t);
                if d.is_none() {
                    self.report.push(
                        row.issue(Severity::Warning, IssueKind::UnknownDeveloper)
                            .column("developer")
                            .raw(t)
                            .message("unknown RAW developer ignored"),
                    );
                }
                d
            });
            let gps = if has_gps {
                Some(Gps {
                    has_gps: self.int(&row, "has_gps"),
                    latitude: self.real(&row, "gps_lat"),
                    longitude: self.real(&row, "gps_lon"),
                })
            } else {
                None
            };
            let photo = Photo {
                id: PhotoId(id),
                width: self.int(&row, "width"),
                height: self.int(&row, "height"),
                filesize: self.int(&row, "filesize"),
                file_mtime: self.time(&row, "timestamp"),
                exposure_time: self.time(&row, "exposure_time"),
                orientation: self
                    .orientation(&row, "orientation")
                    .unwrap_or(Orientation::TopLeft),
                original_orientation: self
                    .orientation(&row, "original_orientation")
                    .unwrap_or(Orientation::TopLeft),
                import_id: self
                    .int(&row, "import_id")
                    .filter(|&v| v != 0)
                    .map(ImportId),
                event_id: self.ref_id(&row, "event_id").map(EventId),
                transformations,
                transformations_raw,
                md5: self.text(&row, "md5"),
                thumbnail_md5: self.text(&row, "thumbnail_md5"),
                exif_md5: self.text(&row, "exif_md5"),
                time_created: self.time(&row, "time_created"),
                flags: PhotoFlags(self.flags(&row, "flags", |b| PhotoFlags(b).unknown_bits())),
                rating: self.rating(&row, "rating"),
                file_format: self.file_format(&row, "file_format"),
                title: self.text(&row, "title"),
                comment: self.text(&row, "comment"),
                backlinks: Backlinks::default(),
                backlinks_raw: self.text(&row, "backlinks").filter(|s| !s.is_empty()),
                time_reimported: self.time(&row, "time_reimported"),
                editable_id: self.ref_id(&row, "editable_id").map(BackingPhotoId),
                metadata_dirty: self.int(&row, "metadata_dirty").is_some_and(|v| v != 0),
                developer,
                developments: Developments {
                    shotwell: self.ref_id(&row, "develop_shotwell_id").map(BackingPhotoId),
                    camera: self.ref_id(&row, "develop_camera_id").map(BackingPhotoId),
                    embedded: self.ref_id(&row, "develop_embedded_id").map(BackingPhotoId),
                },
                gps,
                path,
            };
            out.push(photo);
        }
        self.report.counts.photos = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_videos(&mut self) -> Result<Vec<Video>, Error> {
        let Some(table) = self.load(&VIDEO)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(path) = self.path(&row, "filename") else {
                continue;
            };
            out.push(Video {
                id: VideoId(id),
                width: self.int(&row, "width"),
                height: self.int(&row, "height"),
                clip_duration: self.real(&row, "clip_duration"),
                is_interpretable: self.int(&row, "is_interpretable").is_some_and(|v| v != 0),
                filesize: self.int(&row, "filesize"),
                file_mtime: self.time(&row, "timestamp"),
                exposure_time: self.time(&row, "exposure_time"),
                import_id: self
                    .int(&row, "import_id")
                    .filter(|&v| v != 0)
                    .map(ImportId),
                event_id: self.ref_id(&row, "event_id").map(EventId),
                md5: self.text(&row, "md5"),
                time_created: self.time(&row, "time_created"),
                rating: self.rating(&row, "rating"),
                title: self.text(&row, "title"),
                comment: self.text(&row, "comment"),
                backlinks: Backlinks::default(),
                backlinks_raw: self.text(&row, "backlinks").filter(|s| !s.is_empty()),
                time_reimported: self.time(&row, "time_reimported"),
                flags: VideoFlags(self.flags(&row, "flags", |b| VideoFlags(b).unknown_bits())),
                path,
            });
        }
        self.report.counts.videos = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_backing(&mut self) -> Result<Vec<BackingPhoto>, Error> {
        let Some(table) = self.load(&BACKING)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(path) = self.path(&row, "filepath") else {
                continue;
            };
            let original_orientation = if matches!(row.cell("original_orientation"), Cell::Null) {
                None
            } else {
                self.orientation(&row, "original_orientation")
            };
            out.push(BackingPhoto {
                id: BackingPhotoId(id),
                file_mtime: self.time(&row, "timestamp"),
                filesize: self.int(&row, "filesize"),
                width: self.int(&row, "width"),
                height: self.int(&row, "height"),
                original_orientation,
                file_format: self.file_format(&row, "file_format"),
                time_created: self.time(&row, "time_created"),
                used_by: Vec::new(),
                path,
            });
        }
        self.report.counts.backing_photos = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_events(&mut self) -> Result<Vec<Event>, Error> {
        let Some(table) = self.load(&EVENT)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let source_raw = self.text(&row, "primary_source_id");
            let legacy = self.int(&row, "primary_photo_id");
            // EventTable.source_id_upgrade + MediaCollectionRegistry.is_valid_source_id.
            let source = source_raw.as_deref().filter(|s| !s.is_empty());
            let looks_valid =
                source.is_some_and(|s| s.starts_with("thumb") || s.starts_with("video-"));
            let primary = match source {
                Some(s) if looks_valid => match parse_source_id(s) {
                    Ok(m) => Some(m),
                    Err(err) => {
                        self.report.push(
                            row.issue(Severity::Warning, IssueKind::InvalidSourceId)
                                .column("primary_source_id")
                                .raw(s)
                                .message(err.to_string()),
                        );
                        None
                    }
                },
                _ => {
                    if let Some(s) = source {
                        self.report.push(
                            row.issue(Severity::Warning, IssueKind::InvalidSourceId)
                                .column("primary_source_id")
                                .raw(s)
                                .message("not a media source id; legacy primary_photo_id used"),
                        );
                    }
                    legacy
                        .filter(|&v| v != -1)
                        .map(|v| MediaRef::Photo(PhotoId(v)))
                }
            };
            out.push(Event {
                id: EventId(id),
                name: self.text(&row, "name").filter(|s| !s.is_empty()),
                primary,
                primary_source_id_raw: source_raw,
                primary_photo_id_raw: legacy,
                time_created: self.time(&row, "time_created"),
                comment: self.text(&row, "comment"),
            });
        }
        self.report.counts.events = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_tags(&mut self) -> Result<Vec<TagRow>, Error> {
        let Some(table) = self.load(&TAG)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(name_raw) = self.text(&row, "name") else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidTagName)
                        .column("name")
                        .message("tag name is NULL; row skipped"),
                );
                continue;
            };
            let list = self.text(&row, "photo_id_list");
            let mut members = Vec::new();
            if let Some(list) = list.as_deref() {
                let (refs, bad) = decode_id_list(list);
                members = refs;
                for b in bad {
                    self.report.push(
                        row.issue(Severity::Warning, IssueKind::InvalidIdListToken)
                            .column("photo_id_list")
                            .raw(b.token)
                            .message(b.reason),
                    );
                }
            }
            out.push(TagRow {
                id: TagId(id),
                name_raw,
                name: None,
                time_created: self.time(&row, "time_created"),
                members,
                photo_id_list_raw: list,
                node: None,
            });
        }
        self.report.counts.tags.rows = table.rows.len();
        Ok(out)
    }

    fn read_faces(&mut self) -> Result<Vec<Face>, Error> {
        let Some(table) = self.load(&FACE)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(name) = self.text(&row, "name") else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("name")
                        .message("face name is NULL; row skipped"),
                );
                continue;
            };
            out.push(Face {
                id: FaceId(id),
                name,
                time_created: self.time(&row, "time_created"),
                reference: self.int(&row, "ref"),
            });
        }
        self.report.counts.faces = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_face_locations(
        &mut self,
        photos: &HashSet<PhotoId>,
        faces: &HashSet<FaceId>,
    ) -> Result<Vec<FaceLocation>, Error> {
        let Some(table) = self.load(&FACE_LOCATION)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let face_id = self.int(&row, "face_id").map(FaceId);
            let photo_id = self.int(&row, "photo_id").map(PhotoId);
            let Some(face_id) = face_id.filter(|f| faces.contains(f)) else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::DanglingReference)
                        .column("face_id")
                        .raw(face_id.map_or_else(|| "NULL".to_owned(), |f| f.to_string()))
                        .message("face does not exist; face location skipped"),
                );
                continue;
            };
            let Some(photo_id) = photo_id.filter(|p| photos.contains(p)) else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::DanglingReference)
                        .column("photo_id")
                        .raw(photo_id.map_or_else(|| "NULL".to_owned(), |p| p.to_string()))
                        .message("photo does not exist; face location skipped"),
                );
                continue;
            };
            let Some(geometry_raw) = self.text(&row, "geometry") else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::FaceGeometry)
                        .column("geometry")
                        .message("geometry is NULL; face location skipped"),
                );
                continue;
            };
            let parsed = match parse_geometry(&geometry_raw) {
                Ok(p) => p,
                Err(err) => {
                    self.report.push(
                        row.issue(Severity::Error, IssueKind::FaceGeometry)
                            .column("geometry")
                            .raw(geometry_raw)
                            .message(format!("{err}; face location skipped")),
                    );
                    continue;
                }
            };
            for field in &parsed.partial_fields {
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::NumberQuirk)
                        .column("geometry")
                        .raw(field.clone())
                        .message("geometry number only partially numeric; read as Shotwell does"),
                );
            }
            out.push(FaceLocation {
                id: FaceLocationId(id),
                face_id,
                photo_id,
                geometry: parsed.rect,
                geometry_raw,
                vec: self.text(&row, "vec"),
                guess: self.int(&row, "guess"),
            });
        }
        self.report.counts.face_locations = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_tombstones(&mut self) -> Result<Vec<Tombstone>, Error> {
        let Some(table) = self.load(&TOMBSTONE)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for row in Self::rows(&table) {
            let Some(id) = row.id else {
                self.report.push(
                    row.issue(Severity::Error, IssueKind::InvalidValue)
                        .column("id")
                        .message("row without an integer id skipped"),
                );
                continue;
            };
            let Some(path) = self.path(&row, "filepath") else {
                continue;
            };
            if !path.is_utf8 {
                self.report.push(
                    row.issue(Severity::Warning, IssueKind::NonUtf8Path)
                        .column("filepath")
                        .raw(path.display_lossy())
                        .message("file name is not valid UTF-8"),
                );
            }
            let reason_value = self.int(&row, "reason").unwrap_or(0);
            let reason = match reason_value {
                1 => TombstoneReason::AutoDetectedDuplicate,
                0 => TombstoneReason::RemovedByUser,
                other => {
                    self.report.push(
                        row.issue(Severity::Warning, IssueKind::InvalidValue)
                            .column("reason")
                            .raw(other.to_string())
                            .message("unknown tombstone reason; removed-by-user assumed"),
                    );
                    TombstoneReason::RemovedByUser
                }
            };
            out.push(Tombstone {
                id: TombstoneId(id),
                filesize: self.int(&row, "filesize"),
                md5: self.text(&row, "md5"),
                time_created: self.time(&row, "time_created"),
                reason,
                path,
            });
        }
        self.report.counts.tombstones = EntityCount {
            rows: table.rows.len(),
            decoded: out.len(),
        };
        Ok(out)
    }

    fn read_saved_searches(&mut self) -> Result<Vec<SavedSearch>, Error> {
        let mut searches: BTreeMap<SavedSearchId, SavedSearch> = BTreeMap::new();
        if let Some(table) = self.load(&SEARCH)? {
            for row in Self::rows(&table) {
                let Some(id) = row.id else {
                    self.report.push(
                        row.issue(Severity::Error, IssueKind::InvalidValue)
                            .column("id")
                            .message("row without an integer id skipped"),
                    );
                    continue;
                };
                let name = self.text(&row, "name");
                let operator_text = self.text(&row, "operator");
                let operator = operator_text.as_deref().and_then(SearchOperator::from_db);
                let (Some(name), Some(operator)) = (name, operator) else {
                    self.report.push(
                        row.issue(Severity::Error, IssueKind::SavedSearch)
                            .column("operator")
                            .raw(operator_text.unwrap_or_else(|| "NULL".to_owned()))
                            .message(
                                "saved search without a name or with an unknown operator skipped",
                            ),
                    );
                    continue;
                };
                searches.insert(
                    SavedSearchId(id),
                    SavedSearch {
                        id: SavedSearchId(id),
                        name,
                        operator,
                        conditions: Vec::new(),
                    },
                );
            }
            self.report.counts.saved_searches.rows = table.rows.len();
        }
        let specs = [
            &SEARCH_TEXT,
            &SEARCH_MEDIA,
            &SEARCH_FLAGGED,
            &SEARCH_MODIFIED,
            &SEARCH_RATING,
            &SEARCH_DATE,
        ];
        let mut total_rows = 0;
        let mut decoded = 0;
        for spec in specs {
            let Some(table) = self.load(spec)? else {
                continue;
            };
            total_rows += table.rows.len();
            for row in Self::rows(&table) {
                let Some(row_id) = row.id else {
                    self.report.push(
                        row.issue(Severity::Error, IssueKind::InvalidValue)
                            .column("id")
                            .message("row without an integer id skipped"),
                    );
                    continue;
                };
                let search_id = self.int(&row, "search_id").map(SavedSearchId);
                let Some(search) = search_id.and_then(|id| searches.get_mut(&id)) else {
                    self.report.push(
                        row.issue(Severity::Error, IssueKind::DanglingReference)
                            .column("search_id")
                            .raw(search_id.map_or_else(|| "NULL".to_owned(), |s| s.0.to_string()))
                            .message("criterion of a missing or skipped saved search"),
                    );
                    continue;
                };
                // Decode with a fresh borrow of the report.
                let condition = decode_condition(spec.name, row_id, &row, &mut self.report);
                if let Some(c) = condition {
                    search.conditions.push(c);
                    decoded += 1;
                }
            }
        }
        self.report.counts.saved_search_conditions = EntityCount {
            rows: total_rows,
            decoded,
        };
        self.report.counts.saved_searches.decoded = searches.len();
        Ok(searches.into_values().collect())
    }

    // ----- cross references ---------------------------------------------------------------

    fn check_event(
        &mut self,
        table: &'static str,
        row_id: i64,
        event: Option<EventId>,
        events: &HashSet<EventId>,
    ) -> Option<EventId> {
        let event = event?;
        if events.contains(&event) {
            return Some(event);
        }
        self.report.push(
            IssueBuilder::new(Severity::Warning, IssueKind::DanglingReference, table)
                .row(Some(row_id))
                .column("event_id")
                .raw(event.to_string())
                .message("event does not exist"),
        );
        None
    }

    fn check_backing(
        &mut self,
        photo_id: i64,
        column: &str,
        id: Option<BackingPhotoId>,
        backing: &HashSet<BackingPhotoId>,
    ) -> Option<BackingPhotoId> {
        let id = id?;
        if backing.contains(&id) {
            return Some(id);
        }
        self.report.push(
            IssueBuilder::new(Severity::Warning, IssueKind::DanglingReference, PHOTO.name)
                .row(Some(photo_id))
                .column(column)
                .raw(id.to_string())
                .message("backing photo does not exist"),
        );
        None
    }

    fn decode_backlinks(
        &mut self,
        table: &'static str,
        row_id: i64,
        raw: Option<&str>,
        unlinked: bool,
        tags: &HashSet<TagId>,
        events: &HashSet<EventId>,
    ) -> Backlinks {
        let mut out = Backlinks::default();
        let Some(raw) = raw else {
            return out;
        };
        let issue = |severity, message: String| {
            IssueBuilder::new(severity, IssueKind::Backlinks, table)
                .row(Some(row_id))
                .column("backlinks")
                .raw(raw)
                .message(message)
        };
        if !unlinked {
            self.report.push(issue(
                Severity::Info,
                "backlinks on an item that is neither trashed nor offline; Shotwell ignores them"
                    .to_owned(),
            ));
        }
        // DataSource.rehydrate_backlinks.
        for line in raw.split('\n').filter(|l| !l.is_empty()) {
            let Some((name, values)) = line.split_once('=') else {
                self.report.push(issue(
                    Severity::Warning,
                    format!("backlink line {line:?} has no '='"),
                ));
                continue;
            };
            let name = name.trim();
            for value in values.split('|').map(str::trim).filter(|v| !v.is_empty()) {
                let id = ascii_strtoll(value).value;
                match name {
                    "tag" if tags.contains(&TagId(id)) => out.tags.push(TagId(id)),
                    "event" if events.contains(&EventId(id)) => out.events.push(EventId(id)),
                    "tag" | "event" => self.report.push(
                        IssueBuilder::new(Severity::Warning, IssueKind::DanglingReference, table)
                            .row(Some(row_id))
                            .column("backlinks")
                            .raw(format!("{name}={value}"))
                            .message(format!("backlinked {name} does not exist")),
                    ),
                    _ => out.other.push((name.to_owned(), value.to_owned())),
                }
            }
        }
        out
    }

    fn check_path(
        &mut self,
        table: &'static str,
        row_id: i64,
        column: &str,
        path: &MediaPath,
        root: Option<&Path>,
    ) {
        let issue = |severity, kind, message: &str| {
            IssueBuilder::new(severity, kind, table)
                .row(Some(row_id))
                .column(column)
                .raw(path.display_lossy())
                .message(message)
        };
        if !path.is_utf8 {
            self.report.push(issue(
                Severity::Warning,
                IssueKind::NonUtf8Path,
                "file name is not valid UTF-8",
            ));
        }
        let p = path.as_path();
        if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            self.report.push(issue(
                Severity::Warning,
                IssueKind::SuspiciousPath,
                "path is not absolute or contains '..'",
            ));
        } else if let Some(root) = root
            && !p.starts_with(root)
        {
            self.report.push(issue(
                Severity::Warning,
                IssueKind::OutsideLibraryRoot,
                "file is outside the library root",
            ));
        }
    }

    fn report_tree_note(&mut self, note: TreeNote) {
        let issue = match note {
            TreeNote::InvalidName { tag } => {
                IssueBuilder::new(Severity::Error, IssueKind::InvalidTagName, TAG.name)
                    .row(Some(tag.0))
                    .message("tag name is empty after preparation; Shotwell deletes such tags")
            }
            TreeNote::NoComponents { tag } => {
                IssueBuilder::new(Severity::Error, IssueKind::InvalidTagName, TAG.name)
                    .row(Some(tag.0))
                    .message("hierarchical tag path has no components")
            }
            TreeNote::Normalized { tag, prepped } => {
                IssueBuilder::new(Severity::Warning, IssueKind::TagNameNormalized, TAG.name)
                    .row(Some(tag.0))
                    .raw(prepped)
                    .message("tag name NFC-normalised / stripped / CR-LF replaced as Shotwell does")
            }
            TreeNote::FlatWithSeparator { tag } => {
                IssueBuilder::new(Severity::Warning, IssueKind::InvalidTagName, TAG.name)
                    .row(Some(tag.0))
                    .message("flat tag name contains '/'; kept as one component")
            }
            TreeNote::SynthesizedParent { path, child } => {
                IssueBuilder::new(Severity::Warning, IssueKind::SynthesizedTagParent, TAG.name)
                    .row(Some(child.0))
                    .raw(path)
                    .message(
                        "parent tag has no row; synthesised (Shotwell would delete the child on load)",
                    )
            }
            TreeNote::Merged { path, tags } => {
                IssueBuilder::new(Severity::Warning, IssueKind::MergedTagRows, TAG.name)
                    .row(tags.first().map(|t| t.0))
                    .raw(path)
                    .message(format!(
                        "tag rows {:?} map to the same path and were merged",
                        tags.iter().map(|t| t.0).collect::<Vec<_>>()
                    ))
            }
            TreeNote::ChildHasMore { path, extra } => {
                IssueBuilder::new(Severity::Warning, IssueKind::TagInconsistency, TAG.name)
                    .raw(path)
                    .message(format!(
                        "child tag has {extra} media its parent lacks (Shotwell would delete the child on load)"
                    ))
            }
        };
        self.report.push(issue);
    }
}

/// Decodes one criteria row; `None` (with an issue) if it cannot be decoded.
fn decode_condition(
    table: &'static str,
    row_id: i64,
    row: &Row<'_>,
    report: &mut Report,
) -> Option<SearchCondition> {
    let text = |col: &str| -> Option<String> {
        match row.cell(col) {
            Cell::Text(b) | Cell::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
            Cell::Int(i) => Some(i.to_string()),
            Cell::Real(f) => Some(f.to_string()),
            Cell::Null => None,
        }
    };
    let int = |col: &str| -> i64 {
        match row.cell(col) {
            Cell::Int(i) => *i,
            #[allow(clippy::cast_possible_truncation)]
            Cell::Real(f) => *f as i64,
            _ => 0,
        }
    };
    let mut fail = |col: &str, what: &str| {
        report.push(
            row.issue(Severity::Error, IssueKind::SavedSearch)
                .column(col)
                .raw(text(col).unwrap_or_else(|| "NULL".to_owned()))
                .message(format!("unknown {what}; criterion skipped")),
        );
    };
    macro_rules! decode {
        ($ty:ty, $col:literal, $what:literal) => {
            match text($col).as_deref().and_then(<$ty>::from_db) {
                Some(v) => v,
                None => {
                    fail($col, $what);
                    return None;
                }
            }
        };
    }
    let search_type = decode!(SearchType, "search_type", "search type");
    let condition = match table {
        "SavedSearchDBTable_Text" => SearchCondition::Text {
            row_id,
            search_type,
            context: decode!(TextContext, "context", "text context"),
            text: text("text"),
        },
        "SavedSearchDBTable_MediaType" => SearchCondition::MediaType {
            row_id,
            search_type,
            context: decode!(MediaTypeContext, "context", "media type context"),
            media_type: decode!(SearchMediaType, "type", "media type"),
        },
        "SavedSearchDBTable_Flagged" => SearchCondition::Flagged {
            row_id,
            search_type,
            state: decode!(FlagState, "flag_state", "flag state"),
        },
        "SavedSearchDBTable_Modified" => SearchCondition::Modified {
            row_id,
            search_type,
            context: decode!(ModifiedContext, "context", "modified context"),
            state: decode!(ModifiedState, "modified_state", "modified state"),
        },
        "SavedSearchDBTable_Rating" => SearchCondition::Rating {
            row_id,
            search_type,
            rating: Rating::clamped(int("rating")),
            context: decode!(RatingContext, "context", "rating context"),
        },
        _ => SearchCondition::Date {
            row_id,
            search_type,
            context: decode!(DateContext, "context", "date context"),
            date_one: ShotwellTime(int("date_one")),
            date_two: ShotwellTime(int("date_two")),
        },
    };
    let expected_ok = match &condition {
        SearchCondition::Text { search_type, .. } => matches!(
            search_type,
            SearchType::AnyText
                | SearchType::Title
                | SearchType::Tag
                | SearchType::Comment
                | SearchType::EventName
                | SearchType::FileName
                | SearchType::Face
        ),
        SearchCondition::MediaType { search_type, .. } => *search_type == SearchType::MediaType,
        SearchCondition::Flagged { search_type, .. } => *search_type == SearchType::FlagState,
        SearchCondition::Modified { search_type, .. } => *search_type == SearchType::ModifiedState,
        SearchCondition::Rating { search_type, .. } => *search_type == SearchType::Rating,
        SearchCondition::Date { search_type, .. } => *search_type == SearchType::Date,
    };
    if !expected_ok {
        report.push(
            IssueBuilder::new(Severity::Warning, IssueKind::SavedSearch, table)
                .row(Some(row_id))
                .column("search_type")
                .raw(search_type.as_db())
                .message("search type does not match its criteria table"),
        );
    }
    Some(condition)
}
