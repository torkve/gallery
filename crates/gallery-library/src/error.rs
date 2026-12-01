//! Errors of the library domain. The HTTP layer maps each variant to one API error
//! code.

/// A library operation failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The addressed entity does not exist.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// Semantically invalid input (`validation_failed`).
    #[error("{field}: {message}")]
    Invalid {
        /// Offending request field.
        field: &'static str,
        /// Explanation.
        message: String,
    },
    /// A name is already taken (`already_exists`).
    #[error("{0}")]
    AlreadyExists(String),
    /// A request field or value only administrators may use (`forbidden`, with the
    /// field in the error details).
    #[error("{0}: administrators only")]
    Forbidden(&'static str),
    /// The operation conflicts with the current state (`conflict`).
    #[error("{0}")]
    Conflict(String),
    /// `expected_rev` did not match (`edit_conflict`).
    #[error("edit revision is {current}, expected {expected}")]
    EditConflict {
        /// Current revision.
        current: u32,
        /// Revision the client expected.
        expected: u32,
    },
    /// The pagination cursor was not issued for this query (`invalid_cursor`).
    #[error("invalid cursor")]
    InvalidCursor,
    /// The media file is missing on disk (`media_offline`).
    #[error("media file is offline")]
    Offline,
    /// A derivative (thumbnail, preview, playable video, render) cannot be produced
    /// right now (`derivative_unavailable`).
    #[error("derivative unavailable: {0}")]
    DerivativeUnavailable(String),
    /// Database failure.
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
    /// File system failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Result alias of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

impl Error {
    /// Shorthand for [`Error::Invalid`].
    pub fn invalid(field: &'static str, message: impl Into<String>) -> Error {
        Error::Invalid {
            field,
            message: message.into(),
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::Db(gallery_db::Error::Sqlite(e))
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Error {
        Error::Db(gallery_db::Error::Json(e))
    }
}
