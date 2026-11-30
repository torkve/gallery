//! Read-only reader for a Shotwell `photo.db` (schema 20, Shotwell 0.30; schema 24,
//! Shotwell 0.32, is tolerated through column discovery).
//!
//! [`read_library`] snapshots the database into a private temporary file (SQLite backup
//! API from a `mode=ro` connection, or a plain copy of a quiescent file), opens the copy
//! with `mode=ro&immutable=1`, and decodes every table into a neutral, fully typed
//! [`ShotwellLibrary`] plus a [`Report`]. A row that cannot be decoded never fails the
//! whole read: it is left out of the model (or the offending value is dropped) and the
//! report says what and why.
//!
//! The given database is never opened read-write, and no media file is touched.
//!
//! Helpers for the later mapping step are public too: the GLib-exact number parsers in
//! [`cnum`], the key-file parser in [`keyfile`], and face-geometry conversion in [`faces`].

pub mod cnum;
mod error;
pub mod faces;
mod ids;
pub mod keyfile;
mod model;
mod reader;
mod report;
mod search;
mod snapshot;
mod tags;
mod transform;

use std::path::{Path, PathBuf};

pub use error::Error;
pub use faces::{FaceRect, GeometryError, NormalizedBox, orient_point, parse_geometry};
pub use ids::{
    BackingPhotoId, EventId, FaceId, FaceLocationId, ImportId, MediaRef, PhotoId, SavedSearchId,
    SourceIdError, TagId, TombstoneId, VideoId, parse_source_id,
};
pub use model::{
    BackingPhoto, BackingRole, Backlinks, Developments, Event, Face, FaceLocation, FileFormat, Gps,
    MediaPath, Orientation, Photo, PhotoFlags, Rating, RawDeveloper, ShotwellLibrary, ShotwellTime,
    Tombstone, TombstoneReason, VersionInfo, Video, VideoFlags,
};
pub use report::{Counts, EntityCount, Issue, IssueKind, Report, Severity};
pub use search::{
    DateContext, FlagState, MediaTypeContext, ModifiedContext, ModifiedState, RatingContext,
    SavedSearch, SearchCondition, SearchMediaType, SearchOperator, SearchType, TextContext,
};
pub use snapshot::SnapshotMethod;
pub use tags::{
    AttachmentSource, TagAttachment, TagNode, TagNodeId, TagRow, TagTree, prep_tag_name,
    tag_path_components,
};
pub use transform::{
    Adjustments, Crop, RedEyeInstance, TransformNote, Transformations, decode_transformations,
};

/// Options for [`read_library`].
#[derive(Debug, Clone, Default)]
pub struct ReadOptions {
    /// Library root: media and backing files outside it are reported. `None` skips the
    /// check.
    pub library_root: Option<PathBuf>,
    /// Where the snapshot copy is created; the system temp directory by default. It should
    /// be on a local filesystem with room for a full copy of `photo.db`.
    pub temp_dir: Option<PathBuf>,
    /// How the snapshot is made.
    pub snapshot: SnapshotMethod,
}

/// The decoded library and its validation report.
#[derive(Debug, Clone)]
pub struct ReadOutcome {
    /// The model.
    pub library: ShotwellLibrary,
    /// Counts and every finding.
    pub report: Report,
}

/// Snapshots `db_path` and reads it.
///
/// Fails only when the database cannot be snapshotted or opened, is corrupt, or is not a
/// Shotwell database; everything row-level is in [`ReadOutcome::report`]. The snapshot is
/// deleted before this returns.
pub fn read_library(db_path: &Path, options: &ReadOptions) -> Result<ReadOutcome, Error> {
    let temp_dir = options.temp_dir.clone().unwrap_or_else(std::env::temp_dir);
    let snapshot = snapshot::make_snapshot(db_path, &temp_dir, options.snapshot)?;
    let conn = snapshot::open_snapshot(&snapshot)?;
    let outcome = reader::read_connection(&conn, options);
    // Close before the snapshot file is removed.
    drop(conn);
    drop(snapshot);
    outcome
}
