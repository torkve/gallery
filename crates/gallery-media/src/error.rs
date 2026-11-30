//! Errors of the in-process media API (used inside the worker and by tests).

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Result alias for the in-process API.
pub type Result<T, E = MediaError> = std::result::Result<T, E>;

/// Why a media operation failed.
#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    /// Reading or writing a file failed.
    #[error("{path}: {source}")]
    Io {
        /// The file involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The file is not in a format this build can handle.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The file exceeds the byte cap (checked before decoding).
    #[error("file is {size} bytes, limit is {limit}")]
    FileTooLarge {
        /// File size.
        size: u64,
        /// Configured cap.
        limit: u64,
    },
    /// The image exceeds the pixel cap (checked from the header, before decoding).
    #[error("image is {width}x{height}, limit is {limit} pixels")]
    TooManyPixels {
        /// Width from the header.
        width: u64,
        /// Height from the header.
        height: u64,
        /// Configured cap.
        limit: u64,
    },
    /// The data is malformed.
    #[error("cannot decode: {0}")]
    Decode(String),
    /// Producing output failed.
    #[error("cannot encode: {0}")]
    Encode(String),
    /// ffmpeg/ffprobe failed or produced unusable output.
    #[error("ffmpeg: {0}")]
    Ffmpeg(String),
    /// ffmpeg/ffprobe is not installed or cannot be started on this host (a host
    /// problem, not one of the file: retried once the tools are there).
    #[error("ffmpeg unavailable: {0}")]
    FfmpegUnavailable(String),
    /// An external tool exceeded its time limit.
    #[error("timed out after {0:?}")]
    Timeout(std::time::Duration),
    /// The request itself is invalid (bad edits, output outside the output dir, …).
    #[error("invalid request: {0}")]
    Invalid(String),
}

impl MediaError {
    /// `Io` with the path attached.
    pub fn io(path: impl AsRef<Path>, source: io::Error) -> Self {
        Self::Io {
            path: path.as_ref().to_path_buf(),
            source,
        }
    }

    /// The wire classification of this error.
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => {
                ErrorKind::NotFound
            }
            Self::Io { .. } => ErrorKind::Io,
            Self::Unsupported(_) => ErrorKind::Unsupported,
            Self::FileTooLarge { .. } | Self::TooManyPixels { .. } => ErrorKind::TooLarge,
            Self::Decode(_) => ErrorKind::Decode,
            Self::Encode(_) => ErrorKind::Encode,
            Self::Ffmpeg(_) => ErrorKind::Ffmpeg,
            Self::FfmpegUnavailable(_) => ErrorKind::FfmpegUnavailable,
            Self::Timeout(_) => ErrorKind::Timeout,
            Self::Invalid(_) => ErrorKind::Invalid,
        }
    }
}

/// Classification of a failure as carried over the worker protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Input file does not exist.
    NotFound,
    /// Other I/O failure.
    Io,
    /// Unsupported format.
    Unsupported,
    /// File-size or pixel cap exceeded.
    TooLarge,
    /// Malformed data.
    Decode,
    /// Output could not be produced.
    Encode,
    /// ffmpeg/ffprobe failure.
    Ffmpeg,
    /// ffmpeg/ffprobe not installed or not startable.
    FfmpegUnavailable,
    /// An external tool (inside the worker) timed out.
    Timeout,
    /// Invalid request.
    Invalid,
    /// The worker panicked while handling the request (it retires afterwards).
    Panic,
}
