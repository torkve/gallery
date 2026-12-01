//! Helpers shared by the library route modules (media, events, tags, searches, rolls):
//! the [`gallery_library::Error`] → API error mapping and file responses with HTTP
//! Range, validators and `Content-Disposition`.

use std::io::SeekFrom;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use gallery_library::Error as LibraryError;
use gallery_library::derivatives::Derivative;
use gallery_types::MediaFormat;
use gallery_types::api::ErrorCode;

use crate::error::{ApiError, ApiResult};

impl From<LibraryError> for ApiError {
    fn from(e: LibraryError) -> ApiError {
        match e {
            LibraryError::NotFound(what) => {
                ApiError::new(ErrorCode::NotFound, format!("{what} not found"))
            }
            LibraryError::Invalid { field, message } => {
                ApiError::new(ErrorCode::ValidationFailed, format!("{field}: {message}"))
                    .with_details(serde_json::json!({ "field": field }))
            }
            LibraryError::Forbidden(field) => ApiError::new(
                ErrorCode::Forbidden,
                format!("{field}: administrators only"),
            )
            .with_details(serde_json::json!({ "field": field })),
            LibraryError::AlreadyExists(m) => ApiError::new(ErrorCode::AlreadyExists, m),
            LibraryError::Conflict(m) => ApiError::new(ErrorCode::Conflict, m),
            LibraryError::EditConflict { current, expected } => ApiError::new(
                ErrorCode::EditConflict,
                format!("edit revision is {current}, not {expected}"),
            )
            .with_details(serde_json::json!({ "edits_rev": current })),
            LibraryError::InvalidCursor => ApiError::new(
                ErrorCode::InvalidCursor,
                "the cursor was not issued for this query",
            ),
            LibraryError::Offline => {
                ApiError::new(ErrorCode::MediaOffline, "the media file is missing on disk")
            }
            LibraryError::DerivativeUnavailable(m) => {
                tracing::debug!(reason = %m, "derivative unavailable");
                ApiError::new(
                    ErrorCode::DerivativeUnavailable,
                    "this rendition cannot be produced right now",
                )
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("60"))
            }
            LibraryError::Db(e) => ApiError::from(e),
            LibraryError::Io(e) => ApiError::internal(e),
        }
    }
}

/// `Cache-Control` of original media bytes (never shared caches).
pub const PRIVATE_CACHE: &str = "private, max-age=3600";
/// `Cache-Control` of derivatives whose URL carries the matching `edits_rev`.
pub const IMMUTABLE_CACHE: &str = "private, max-age=31536000, immutable";

/// Media type of a stored file from its format and, for RAW and other formats, its
/// extension.
pub fn content_type(format: MediaFormat, file_name: &str) -> &'static str {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match format {
        MediaFormat::Jpeg => "image/jpeg",
        MediaFormat::Png => "image/png",
        MediaFormat::Tiff => "image/tiff",
        MediaFormat::Bmp => "image/bmp",
        MediaFormat::Gif => "image/gif",
        MediaFormat::Webp => "image/webp",
        MediaFormat::Heif => {
            if ext == "heic" {
                "image/heic"
            } else {
                "image/heif"
            }
        }
        MediaFormat::Avif => "image/avif",
        MediaFormat::Mp4 => "video/mp4",
        MediaFormat::Mov => "video/quicktime",
        MediaFormat::Avi => "video/x-msvideo",
        MediaFormat::Mts => "video/mp2t",
        MediaFormat::Mkv => "video/x-matroska",
        MediaFormat::Webm => "video/webm",
        MediaFormat::ThreeGp => "video/3gpp",
        MediaFormat::Xmp => "application/rdf+xml",
        MediaFormat::Aae => "application/xml",
        MediaFormat::Raw => match ext.as_str() {
            "nef" | "nrw" => "image/x-nikon-nef",
            "rw2" => "image/x-panasonic-rw2",
            "cr2" => "image/x-canon-cr2",
            "cr3" => "image/x-canon-cr3",
            "arw" => "image/x-sony-arw",
            "dng" => "image/x-adobe-dng",
            "orf" => "image/x-olympus-orf",
            "raf" => "image/x-fuji-raf",
            "pef" => "image/x-pentax-pef",
            _ => "application/octet-stream",
        },
        MediaFormat::Other => "application/octet-stream",
    }
}

/// `Content-Disposition` with an ASCII fallback and the RFC 6266/8187 UTF-8 name.
pub fn content_disposition(kind: &str, file_name: &str) -> String {
    let fallback: String = file_name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut encoded = String::with_capacity(file_name.len() * 3);
    for b in file_name.bytes() {
        let attr_char = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            );
        if attr_char {
            encoded.push(char::from(b));
        } else {
            encoded.push_str(&format!("%{b:02X}"));
        }
    }
    format!("{kind}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// A single byte range `[start, end]` (inclusive) requested by `Range`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeRequest {
    /// No usable range: send the whole file.
    Full,
    /// Send `start..=end`.
    Partial(u64, u64),
    /// The range does not overlap the file (`416`).
    Unsatisfiable,
}

/// Parses a `Range` header against a file of `len` bytes. Multiple ranges and
/// malformed values are ignored (the whole file is sent), as RFC 9110 allows.
pub fn parse_range(value: &str, len: u64) -> RangeRequest {
    let Some(spec) = value.trim().strip_prefix("bytes=") else {
        return RangeRequest::Full;
    };
    if spec.contains(',') {
        return RangeRequest::Full;
    }
    let Some((a, b)) = spec.trim().split_once('-') else {
        return RangeRequest::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let num = |s: &str| {
        if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
            None
        } else {
            s.parse::<u64>().ok()
        }
    };
    match (a.is_empty(), num(a), num(b)) {
        // Suffix range: the last `n` bytes.
        (true, _, Some(n)) => {
            if n == 0 || len == 0 {
                RangeRequest::Unsatisfiable
            } else {
                RangeRequest::Partial(len - n.min(len), len - 1)
            }
        }
        (false, Some(start), end) if b.is_empty() || end.is_some() => {
            if start >= len {
                return RangeRequest::Unsatisfiable;
            }
            match end {
                Some(e) if e < start => RangeRequest::Full,
                Some(e) => RangeRequest::Partial(start, e.min(len - 1)),
                None => RangeRequest::Partial(start, len - 1),
            }
        }
        _ => RangeRequest::Full,
    }
}

/// How to present a file.
#[derive(Debug, Clone)]
pub struct FileResponse {
    /// `Content-Type`.
    pub content_type: String,
    /// Strong validator (quoted) for `ETag`, `If-None-Match` and `If-Range`.
    pub etag: Option<String>,
    /// `Content-Disposition`.
    pub disposition: Option<String>,
    /// `Cache-Control`.
    pub cache_control: &'static str,
}

fn header_value(v: &str) -> ApiResult<HeaderValue> {
    HeaderValue::from_str(v).map_err(ApiError::internal)
}

fn etag_matches(list: &str, etag: &str) -> bool {
    list.split(',')
        .map(str::trim)
        .any(|t| t == "*" || t == etag || t.strip_prefix("W/").is_some_and(|w| w == etag))
}

/// Streams `file` honouring `Range`, `If-Range` and `If-None-Match`.
pub async fn serve_file(
    request: &HeaderMap,
    file: std::fs::File,
    spec: FileResponse,
) -> ApiResult<Response> {
    let mut file = tokio::fs::File::from_std(file);
    let len = file.metadata().await.map_err(ApiError::internal)?.len();
    let mut base = Response::builder()
        .header(header::CONTENT_TYPE, header_value(&spec.content_type)?)
        .header(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"))
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static(spec.cache_control),
        );
    if let Some(etag) = &spec.etag {
        base = base.header(header::ETAG, header_value(etag)?);
        if let Some(inm) = request
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            && etag_matches(inm, etag)
        {
            return base
                .status(StatusCode::NOT_MODIFIED)
                .body(Body::empty())
                .map_err(ApiError::internal);
        }
    }
    if let Some(d) = &spec.disposition {
        base = base.header(header::CONTENT_DISPOSITION, header_value(d)?);
    }
    let if_range_ok = match request.get(header::IF_RANGE).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(v) => spec.etag.as_deref() == Some(v.trim()),
    };
    let range = match request.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        Some(r) if if_range_ok => parse_range(r, len),
        _ => RangeRequest::Full,
    };
    let (status, start, count) = match range {
        RangeRequest::Full => (StatusCode::OK, 0, len),
        RangeRequest::Partial(s, e) => {
            base = base.header(
                header::CONTENT_RANGE,
                header_value(&format!("bytes {s}-{e}/{len}"))?,
            );
            (StatusCode::PARTIAL_CONTENT, s, e - s + 1)
        }
        RangeRequest::Unsatisfiable => {
            return Err(ApiError::new(
                ErrorCode::RangeNotSatisfiable,
                "the requested range is outside the file",
            )
            .with_header(
                header::CONTENT_RANGE,
                header_value(&format!("bytes */{len}"))?,
            ));
        }
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))
            .await
            .map_err(ApiError::internal)?;
    }
    let body = Body::from_stream(ReaderStream::with_capacity(file.take(count), 64 * 1024));
    base.status(status)
        .header(header::CONTENT_LENGTH, HeaderValue::from(count))
        .body(body)
        .map_err(ApiError::internal)
}

/// Opens a derivative on a blocking thread: a cache file by path, a library file
/// (a directly playable video) beneath its root ([`Derivative::open`]).
pub async fn open_derivative(d: &Derivative) -> ApiResult<std::fs::File> {
    let d = d.clone();
    let library_file = d.library_file.is_some();
    tokio::task::spawn_blocking(move || d.open())
        .await
        .map_err(ApiError::internal)?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound && library_file {
                ApiError::from(LibraryError::Offline)
            } else if e.kind() == std::io::ErrorKind::NotFound {
                ApiError::from(LibraryError::DerivativeUnavailable(
                    "derivative vanished from the cache".into(),
                ))
            } else {
                ApiError::internal(e)
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        use RangeRequest::*;
        assert_eq!(parse_range("bytes=0-9", 100), Partial(0, 9));
        assert_eq!(parse_range("bytes=90-", 100), Partial(90, 99));
        assert_eq!(parse_range("bytes=90-500", 100), Partial(90, 99));
        assert_eq!(parse_range("bytes=-10", 100), Partial(90, 99));
        assert_eq!(parse_range("bytes=-500", 100), Partial(0, 99));
        assert_eq!(parse_range("bytes=100-", 100), Unsatisfiable);
        assert_eq!(parse_range("bytes=-0", 100), Unsatisfiable);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), Full);
        assert_eq!(parse_range("bytes=5-1", 100), Full);
        assert_eq!(parse_range("items=0-1", 100), Full);
        assert_eq!(parse_range("bytes=a-b", 100), Full);
        assert_eq!(parse_range("bytes=+1-2", 100), Full);
        assert_eq!(parse_range("bytes=0-0", 0), Unsatisfiable);
    }

    #[test]
    fn disposition_encodes_utf8() {
        assert_eq!(
            content_disposition("attachment", "Лето 1.jpg"),
            "attachment; filename=\"____ 1.jpg\"; filename*=UTF-8''%D0%9B%D0%B5%D1%82%D0%BE%201.jpg"
        );
        assert_eq!(
            content_disposition("inline", "a\"b\\c.jpg"),
            "inline; filename=\"a_b_c.jpg\"; filename*=UTF-8''a%22b%5Cc.jpg"
        );
    }

    #[test]
    fn content_types() {
        assert_eq!(
            content_type(MediaFormat::Raw, "DSC.NEF"),
            "image/x-nikon-nef"
        );
        assert_eq!(content_type(MediaFormat::Heif, "IMG.HEIC"), "image/heic");
        assert_eq!(content_type(MediaFormat::Mov, "x.mov"), "video/quicktime");
    }
}
