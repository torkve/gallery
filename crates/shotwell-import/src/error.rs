//! Fatal errors. Anything about individual rows goes into the [`crate::Report`] instead.

use std::path::PathBuf;

/// A failure that prevents reading the database at all.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The database file (or the temp directory) cannot be accessed.
    #[error("cannot access {}: {source}", .path.display())]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
    /// SQLite failed while snapshotting or reading.
    #[error("SQLite error while {context}: {source}")]
    Sqlite {
        /// What was being done.
        context: &'static str,
        /// The underlying error.
        #[source]
        source: rusqlite::Error,
    },
    /// A plain file copy was requested but the database is not quiescent (a journal or WAL
    /// file exists, or the file changed while it was copied).
    #[error("database {} is not quiescent: {reason}", .path.display())]
    NotQuiescent {
        /// The database path.
        path: PathBuf,
        /// What was detected.
        reason: String,
    },
    /// The backup kept being blocked or restarted by writers and was abandoned.
    #[error("database {} stayed busy for {waited:?}; snapshot abandoned", .path.display())]
    Busy {
        /// The database path.
        path: PathBuf,
        /// How long the backup tried.
        waited: std::time::Duration,
    },
    /// `PRAGMA quick_check` on the snapshot did not return `ok`.
    #[error("snapshot integrity check failed: {0}")]
    Integrity(String),
    /// The file is a SQLite database but not a Shotwell library (no `PhotoTable`).
    #[error("not a Shotwell database: {0}")]
    NotShotwell(String),
}

impl Error {
    pub(crate) fn sqlite(context: &'static str) -> impl FnOnce(rusqlite::Error) -> Error {
        move |source| Error::Sqlite { context, source }
    }

    pub(crate) fn io(path: impl Into<PathBuf>) -> impl FnOnce(std::io::Error) -> Error {
        let path = path.into();
        move |source| Error::Io { path, source }
    }
}
