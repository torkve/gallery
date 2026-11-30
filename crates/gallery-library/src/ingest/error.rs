//! Errors of the ingest package. The HTTP layer maps each variant to one API error
//! code (`docs/PROTOCOL.md` §6).

/// An ingest operation failed.
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// Unknown upload id, wrong or re-issued token, or a token that does not authorise
    /// this operation (`401 upload_token_invalid`).
    #[error("upload token invalid")]
    TokenInvalid,
    /// The upload expired or was discarded (`410 upload_expired`).
    #[error("upload expired or discarded")]
    Expired,
    /// `Upload-Offset` differs from the server offset, or another request is appending
    /// right now (`409 upload_offset_mismatch`).
    #[error("upload offset is {offset}")]
    OffsetMismatch {
        /// Server offset.
        offset: u64,
    },
    /// The body went past the declared size (`413 upload_size_exceeded`); bytes up to
    /// the declared size were kept.
    #[error("body goes past the declared size")]
    SizeExceeded {
        /// Server offset after the request.
        offset: u64,
    },
    /// The declared size is above `uploads.max_file_mb` (`413 upload_size_exceeded`).
    #[error("file is larger than {max} bytes")]
    TooLarge {
        /// Limit in bytes.
        max: u64,
    },
    /// The received bytes do not hash to the declared SHA-256; the upload was
    /// discarded (`422 upload_hash_mismatch`).
    #[error("content does not match the declared SHA-256")]
    HashMismatch,
    /// `finish` before all bytes arrived (`409 upload_incomplete`).
    #[error("upload incomplete at {offset}")]
    Incomplete {
        /// Server offset.
        offset: u64,
    },
    /// Not a photo or video the server can import (`422 unsupported_format`).
    #[error("unsupported format: {0}")]
    Unsupported(String),
    /// A user removed this content; it is never re-imported (`409 content_ignored`).
    #[error("content was removed by a user and is not re-imported")]
    Ignored,
    /// The library file system is below the free-space threshold
    /// (`507 insufficient_storage`).
    #[error("library file system is below the free-space threshold")]
    InsufficientStorage,
    /// The device's staging quota is used up (`507 quota_exceeded`).
    #[error("staging quota exceeded")]
    QuotaExceeded,
    /// Semantically invalid input (`422 validation_failed`).
    #[error("{field}: {message}")]
    Invalid {
        /// Offending field.
        field: &'static str,
        /// Explanation.
        message: String,
    },
    /// The media worker cannot serve right now (start failure, timeout); retry later
    /// (`503 service_unavailable`).
    #[error("media worker unavailable: {0}")]
    Unavailable(String),
    /// Library domain failure.
    #[error(transparent)]
    Library(#[from] crate::Error),
    /// Database failure.
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
    /// File system failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Result alias of the ingest package.
pub type IngestResult<T, E = IngestError> = std::result::Result<T, E>;

impl IngestError {
    /// Shorthand for [`IngestError::Invalid`].
    pub fn invalid(field: &'static str, message: impl Into<String>) -> IngestError {
        IngestError::Invalid {
            field,
            message: message.into(),
        }
    }
}

impl From<rusqlite::Error> for IngestError {
    fn from(e: rusqlite::Error) -> IngestError {
        IngestError::Db(gallery_db::Error::Sqlite(e))
    }
}

impl From<serde_json::Error> for IngestError {
    fn from(e: serde_json::Error) -> IngestError {
        IngestError::Db(gallery_db::Error::Json(e))
    }
}
