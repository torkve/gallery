//! The seam to the media package: thumbnails, previews, browser-playable video and
//! full-resolution renders with edits applied.
//!
//! The HTTP layer resolves the media row, then asks a [`DerivativeSource`] for the
//! file. Until the media package is wired in, [`NoDerivatives`] answers every request
//! with [`DerivativeError::Unavailable`] (HTTP 503 `derivative_unavailable`).

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use gallery_types::api::media::MediaDetail;
use gallery_types::edits::Adjustments;
use gallery_types::{Edits, MediaId};

use crate::files::FileLocation;

/// What to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivativeKind {
    /// Square-bounded JPEG thumbnail, long edge 256 or 512 px.
    Thumbnail(u32),
    /// 2048 px preview; WebP when the client accepts it.
    Preview {
        /// Client accepts `image/webp`.
        webp: bool,
    },
    /// Browser-playable video (original or cached H.264/AAC MP4); for a photo with a
    /// Live Photo movie, that movie (the request's `source` is the movie file).
    Stream,
    /// Full-resolution JPEG with edits applied (downloads and exports of `current`).
    Full {
        /// Long-edge limit.
        max_dimension: Option<u32>,
        /// JPEG quality 1…100.
        quality: Option<u8>,
        /// Embed title/comment/tags/rating.
        include_metadata: bool,
    },
}

/// Everything a producer needs to know about the source item.
#[derive(Debug, Clone)]
pub struct DerivativeRequest {
    /// Media item.
    pub media_id: MediaId,
    /// Requested rendition.
    pub kind: DerivativeKind,
    /// Edit revision (part of the cache key).
    pub edits_rev: u32,
    /// Edits to apply.
    pub edits: Option<Edits>,
    /// Render the current file without the saved edits (`edits` is `None`); cached
    /// under a key distinct from every edited revision.
    pub unedited: bool,
    /// The file currently rendered (master or the selected development/edited file).
    pub source: FileLocation,
    /// Metadata (orientation, title, tags, …) of the item.
    pub detail: Box<MediaDetail>,
}

/// A produced derivative: a file in the cache directory, or a library file served as
/// is (a browser-playable video master).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Derivative {
    /// Absolute path of the cached file.
    pub path: PathBuf,
    /// Media type of the file.
    pub content_type: String,
    /// Strong validator of the content, if known.
    pub etag: Option<String>,
    /// Set when `path` is a library file rather than a cache file: it is then opened
    /// beneath this location's root, never by its absolute path, so that a symlink
    /// swapped in after the producer's check cannot redirect the read.
    pub library_file: Option<FileLocation>,
}

impl Derivative {
    /// Opens the file to serve (blocking): a library file beneath its root, a cache
    /// file by its path.
    pub fn open(&self) -> std::io::Result<std::fs::File> {
        match &self.library_file {
            Some(loc) => crate::files::open_beneath(loc),
            None => std::fs::File::open(&self.path),
        }
    }
}

/// Why no derivative was produced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DerivativeError {
    /// No producer is configured or it is temporarily unable to serve.
    #[error("derivative unavailable: {0}")]
    Unavailable(String),
    /// The source file is missing.
    #[error("source file is offline")]
    Offline,
    /// Producing failed (corrupt or unsupported source).
    #[error("derivative failed: {0}")]
    Failed(String),
    /// Too many interactive renders are running; retry in a moment.
    #[error("busy: {0}")]
    Busy(String),
}

/// Boxed future returned by [`DerivativeSource::derive`].
pub type DeriveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Derivative, DerivativeError>> + Send + 'a>>;

/// Boxed future returned by [`DerivativeSource::enhance`].
pub type EnhanceFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Adjustments, DerivativeError>> + Send + 'a>>;

/// Boxed future returned by [`DerivativeSource::render_unsaved`]: JPEG bytes.
pub type RenderFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Arc<[u8]>, DerivativeError>> + Send + 'a>>;

/// Produces (or finds cached) derivatives. Implemented by the media package.
pub trait DerivativeSource: Send + Sync + 'static {
    /// Returns the derivative described by `req`.
    fn derive(&self, req: DerivativeRequest) -> DeriveFuture<'_>;

    /// Shotwell's auto-enhance adjustments for the photo of `req`, computed from its
    /// current file without edits (`req.kind` and `req.edits` are ignored).
    fn enhance(&self, req: DerivativeRequest) -> EnhanceFuture<'_> {
        Box::pin(async move {
            Err(DerivativeError::Unavailable(format!(
                "auto-enhance of media {} is not available",
                req.media_id
            )))
        })
    }

    /// Renders `req.edits` (an unsaved edit state) as a JPEG of at most `max_edge` px.
    /// Never cached (`req.kind` is ignored).
    fn render_unsaved(&self, req: DerivativeRequest, max_edge: u32) -> RenderFuture<'_> {
        let _ = max_edge;
        Box::pin(async move {
            Err(DerivativeError::Unavailable(format!(
                "rendering media {} is not available",
                req.media_id
            )))
        })
    }
}

/// The stub used until the media package is wired in: nothing is available.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoDerivatives;

impl DerivativeSource for NoDerivatives {
    fn derive(&self, req: DerivativeRequest) -> DeriveFuture<'_> {
        Box::pin(async move {
            Err(DerivativeError::Unavailable(format!(
                "{:?} of media {} cannot be produced yet",
                req.kind, req.media_id
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn library_file_is_opened_beneath_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("lib");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(dir.path().join("secret"), b"outside").unwrap();
        std::fs::write(root.join("clip.mp4"), b"inside").unwrap();
        let d = |rel: &str, library: bool| {
            let loc = FileLocation {
                root: root.clone(),
                rel_path: rel.into(),
            };
            Derivative {
                path: loc.display_path(),
                content_type: "video/mp4".into(),
                etag: None,
                library_file: library.then_some(loc),
            }
        };
        assert_eq!(
            std::io::read_to_string(d("clip.mp4", true).open().unwrap()).unwrap(),
            "inside"
        );
        // The checked file is swapped for a symlink that leaves the root: opening by
        // absolute path would follow it, opening beneath the root refuses.
        std::fs::remove_file(root.join("clip.mp4")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("secret"), root.join("clip.mp4")).unwrap();
        assert!(d("clip.mp4", true).open().is_err());
        assert!(d("clip.mp4", false).open().is_ok());
    }
}
