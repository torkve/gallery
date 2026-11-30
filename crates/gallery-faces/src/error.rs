//! Errors of the faces domain.

/// Errors of the faces domain.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The named entity does not exist.
    #[error("{0} not found")]
    NotFound(&'static str),
    /// A request field is invalid.
    #[error("{field}: {message}")]
    Invalid {
        /// Field name.
        field: &'static str,
        /// What is wrong.
        message: String,
    },
    /// The request conflicts with the current state.
    #[error("{0}")]
    Conflict(String),
    /// The media file is offline.
    #[error("media file is offline")]
    Offline,
    /// Pixels or crops cannot be produced right now (no media worker, no models).
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// Inference failed.
    #[error("face engine: {0}")]
    Engine(String),
    /// Database error.
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
    /// I/O error (model files).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Db(gallery_db::Error::Sqlite(e))
    }
}

impl Error {
    /// An [`Error::Invalid`].
    pub fn invalid(field: &'static str, message: impl Into<String>) -> Self {
        Error::Invalid {
            field,
            message: message.into(),
        }
    }
}

/// Result alias of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;
