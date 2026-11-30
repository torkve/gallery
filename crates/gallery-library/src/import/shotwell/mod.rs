//! Shotwell library import (DESIGN.md §5): maps a Shotwell `photo.db`, read by the
//! [`shotwell_import`] reader, into `gallery.db`.
//!
//! Three steps:
//!
//! 1. [`prepare`] reads a snapshot of `photo.db`, rewrites paths through the path map,
//!    splits them into library root + relative path and checks which files exist. All
//!    file-system access happens here, before any database transaction.
//! 2. [`apply`] writes in short `BEGIN IMMEDIATE` transactions of at most
//!    [`ImportConfig::chunk_size`] rows: import rolls, events, tags, persons; then
//!    media in chunks (each with its files, tag attachments and faces); then event
//!    covers, saved searches and tombstones. Every entity and its `shotwell_map` row are
//!    written in the same transaction, so an interrupted run leaves a consistent
//!    database and a re-run resumes where it stopped.
//! 3. [`dry_run`] runs [`apply`] against a private copy of `gallery.db` (or an empty
//!    database) and deletes the copy: the report is exactly what a real run would do,
//!    and `gallery.db` is only read.
//!
//! Re-runs are idempotent and three-way (module `merge`): new Shotwell rows are added;
//! a field changes only when its Shotwell value changed since the last run *and* its
//! server value is still the one last imported. Measured file properties (size, MD5,
//! format, dimensions, master orientation, mtime, offline) are written when a row is
//! first imported and afterwards belong to the server's reconcile and backfill jobs.
//!
//! `apply` writes through its own connection rather than the server's writer actor.
//! That is safe while `gallery serve` runs: the database is in WAL mode with a busy
//! timeout, every transaction is short, and the server keeps no library data in memory
//! that these writes could contradict (DESIGN.md §4.1). The runbook nevertheless asks
//! for the first import to happen before the first `serve` (docs/IMPORT.md).

mod clock;
mod edits;
mod media;
mod merge;
mod paths;
mod report;
mod search;
mod session;
mod structure;
mod tail;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use gallery_db::MigrationSet;
use gallery_types::Timestamp;
use shotwell_import::{
    BackingPhotoId, BackingRole, PhotoId, ReadOptions, ShotwellLibrary, VideoId,
};

pub use paths::PathMapping;
pub use report::{EntityStats, Finding, ImportCounts, ImportReport};

use clock::Clock;
use paths::{ResolvedPath, Resolver};

/// Settings of one import.
#[derive(Debug, Clone)]
pub struct ImportConfig {
    /// Configured library roots (`library.roots`): absolute, clean, UTF-8.
    pub library_roots: Vec<PathBuf>,
    /// Prefix rewrites, most specific first after sorting.
    pub path_map: Vec<PathMapping>,
    /// IANA zone the Shotwell library was kept in (`import.shotwell_timezone` or
    /// `--timezone`). Required: there is no fallback to the server's zone.
    pub timezone: Option<String>,
    /// Rows per write transaction (≥ 1).
    pub chunk_size: usize,
    /// Directory for the reader's snapshot of `photo.db` (system temp dir by default).
    pub temp_dir: Option<PathBuf>,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            library_roots: Vec::new(),
            path_map: Vec::new(),
            timezone: None,
            chunk_size: 250,
            temp_dir: None,
        }
    }
}

/// Why an import could not run at all (row-level problems are in the report).
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// Invalid settings (missing time zone, bad root, bad path map…).
    #[error("{0}")]
    Config(String),
    /// The Shotwell database cannot be read.
    #[error("reading the Shotwell database: {0}")]
    Reader(#[from] shotwell_import::Error),
    /// A library operation failed.
    #[error(transparent)]
    Library(#[from] crate::Error),
    /// SQLite failure on `gallery.db`.
    #[error("gallery database: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Database layer failure (migrations of the dry-run copy).
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
    /// File system failure (dry-run copy).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Progress of [`apply`]: `done` of `total` rows of `phase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// `structure`, `media`, `finish`.
    pub phase: &'static str,
    /// Rows processed so far in this phase.
    pub done: usize,
    /// Rows of this phase.
    pub total: usize,
}

/// A read and path-resolved Shotwell library, ready to be applied.
#[derive(Debug, Clone)]
pub struct Prepared {
    library: ShotwellLibrary,
    reader_report: shotwell_import::Report,
    clock: Clock,
    chunk_size: usize,
    photo_paths: HashMap<PhotoId, Result<ResolvedPath, String>>,
    video_paths: HashMap<VideoId, Result<ResolvedPath, String>>,
    backing_paths: HashMap<BackingPhotoId, Result<ResolvedPath, String>>,
    /// Owner photo and role of each backing photo that is imported.
    backing_owner: HashMap<BackingPhotoId, (PhotoId, BackingRole)>,
    extra_roots: Vec<String>,
}

impl Prepared {
    /// The decoded Shotwell library.
    pub fn library(&self) -> &ShotwellLibrary {
        &self.library
    }

    /// The reader's validation report.
    pub fn reader_report(&self) -> &shotwell_import::Report {
        &self.reader_report
    }
}

fn clean_root(p: &Path) -> Result<PathBuf, ImportError> {
    let ok = p.is_absolute()
        && p.to_str().is_some()
        && p.components().all(|c| {
            matches!(
                c,
                std::path::Component::RootDir | std::path::Component::Normal(_)
            )
        });
    if !ok {
        return Err(ImportError::Config(format!(
            "library root {} must be an absolute UTF-8 path without '.' or '..'",
            p.display()
        )));
    }
    // Registered with exactly the configured text, as the server registers it.
    Ok(p.to_path_buf())
}

/// Reads `photo_db` (through a private snapshot; the file itself is never opened for
/// writing) and resolves every file path. Fails when the time zone is not configured.
pub fn prepare(photo_db: &Path, config: &ImportConfig) -> Result<Prepared, ImportError> {
    let tz_name = config.timezone.as_deref().ok_or_else(|| {
        ImportError::Config(
            "the time zone the Shotwell library was kept in is not configured: set \
             [import] shotwell_timezone in gallery.toml or pass --timezone (an IANA name \
             such as Europe/Moscow); the server's own zone is never assumed"
                .to_owned(),
        )
    })?;
    let clock = Clock::new(tz_name).map_err(ImportError::Config)?;
    if config.library_roots.is_empty() {
        return Err(ImportError::Config(
            "no library root is configured".to_owned(),
        ));
    }
    let roots = config
        .library_roots
        .iter()
        .map(|r| clean_root(r))
        .collect::<Result<Vec<_>, _>>()?;
    for m in &config.path_map {
        m.validate().map_err(ImportError::Config)?;
    }
    if let Some(t) = &config.temp_dir {
        std::fs::create_dir_all(t)?;
    }
    let outcome = shotwell_import::read_library(
        photo_db,
        &ReadOptions {
            library_root: None,
            temp_dir: config.temp_dir.clone(),
            ..ReadOptions::default()
        },
    )?;
    let library = outcome.library;
    let resolver = Resolver::new(&roots, &config.path_map);
    let photo_paths: HashMap<_, _> = library
        .photos
        .iter()
        .map(|p| (p.id, resolver.resolve(&p.path)))
        .collect();
    let video_paths: HashMap<_, _> = library
        .videos
        .iter()
        .map(|v| (v.id, resolver.resolve(&v.path)))
        .collect();

    // Each backing file belongs to at most one photo (media_files rows are unique per
    // path): the lowest photo id among its users wins.
    let mut backing_owner: HashMap<BackingPhotoId, (PhotoId, BackingRole)> = HashMap::new();
    for b in &library.backing_photos {
        if let Some(&(photo, role)) = b.used_by.iter().min_by_key(|(p, _)| *p) {
            backing_owner.insert(b.id, (photo, role));
        }
    }
    let backing_paths: HashMap<_, _> = library
        .backing_photos
        .iter()
        .filter(|b| backing_owner.contains_key(&b.id))
        .map(|b| (b.id, resolver.resolve(&b.path)))
        .collect();
    let mut photo_paths = photo_paths;
    let mut video_paths = video_paths;
    let mut backing_paths = backing_paths;
    let extra_roots = paths::minimal_roots(paths::extra_roots(
        photo_paths
            .values()
            .chain(video_paths.values())
            .chain(backing_paths.values())
            .filter_map(|r| r.as_ref().ok())
            .filter(|r| !r.non_utf8),
    ));
    for r in photo_paths
        .values_mut()
        .chain(video_paths.values_mut())
        .chain(backing_paths.values_mut())
        .filter_map(|r| r.as_mut().ok())
    {
        paths::rebase_extra(r, &extra_roots);
    }
    Ok(Prepared {
        library,
        reader_report: outcome.report,
        clock,
        chunk_size: config.chunk_size.max(1),
        photo_paths,
        video_paths,
        backing_paths,
        backing_owner,
        extra_roots,
    })
}

/// Applies a prepared library to `gallery.db` (already migrated). See the module docs
/// for the transaction structure; `progress` is called after every chunk.
pub fn apply(
    conn: &mut Connection,
    prepared: &Prepared,
    now: Timestamp,
    progress: &mut dyn FnMut(Progress),
) -> Result<ImportReport, ImportError> {
    let mut s = session::Session::new(prepared, now);
    s.check_schema(conn)?;
    structure::run(&mut s, conn, progress)?;
    media::run(&mut s, conn, progress)?;
    tail::run(&mut s, conn, progress)?;
    Ok(s.finish())
}

/// Runs [`apply`] on a private copy of `gallery_db` (or on a new empty database when it
/// does not exist yet) in `temp_dir`, then deletes the copy. `migrations` is the full
/// migration list of the server (every namespace), applied to the copy.
pub fn dry_run(
    prepared: &Prepared,
    gallery_db: &Path,
    migrations: &[MigrationSet],
    temp_dir: &Path,
    now: Timestamp,
    progress: &mut dyn FnMut(Progress),
) -> Result<ImportReport, ImportError> {
    let copy = TempDb::new(temp_dir)?;
    {
        let mut dst = gallery_db::open_connection(
            &copy.path,
            gallery_db::Access::ReadWrite,
            Duration::from_secs(5),
        )?;
        if gallery_db.exists() {
            let src = Connection::open_with_flags(
                gallery_db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            src.busy_timeout(Duration::from_secs(5))?;
            let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
            backup.run_to_completion(1024, Duration::ZERO, None)?;
        }
        gallery_db::migrate(&mut dst, migrations, now)?;
        let mut report = apply(&mut dst, prepared, now, progress)?;
        report.dry_run = true;
        drop(dst);
        Ok(report)
    }
}

/// A database file in a private (mode 0700) temporary directory, removed with the
/// directory (and SQLite's WAL files) on drop. The copy holds the whole `gallery.db`,
/// including account data, so no other local user may read it.
struct TempDb {
    dir: PathBuf,
    path: PathBuf,
}

impl TempDb {
    fn new(parent: &Path) -> Result<Self, ImportError> {
        std::fs::create_dir_all(parent)?;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        for attempt in 0..100u32 {
            let dir = parent.join(format!(
                "gallery-dry-run-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&dir) {
                Ok(()) => {
                    let path = dir.join("gallery.db");
                    return Ok(Self { dir, path });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(ImportError::Config(format!(
            "cannot create a temporary directory in {}",
            parent.display()
        )))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Rows of a Shotwell table the reader could not decode: `rows - decoded`.
fn reader_unmapped(c: shotwell_import::EntityCount) -> usize {
    c.rows.saturating_sub(c.decoded)
}

/// Every distinct import id of photos and videos.
fn import_ids(lib: &ShotwellLibrary) -> BTreeSet<i64> {
    lib.photos
        .iter()
        .filter_map(|p| p.import_id)
        .chain(lib.videos.iter().filter_map(|v| v.import_id))
        .map(|i| i.0)
        .collect()
}

/// Face locations grouped by photo.
fn faces_by_photo(lib: &ShotwellLibrary) -> BTreeMap<PhotoId, Vec<usize>> {
    let mut out: BTreeMap<PhotoId, Vec<usize>> = BTreeMap::new();
    for (i, f) in lib.face_locations.iter().enumerate() {
        out.entry(f.photo_id).or_default().push(i);
    }
    out
}
