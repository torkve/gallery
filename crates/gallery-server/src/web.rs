//! The embedded web client (DESIGN.md §11.1): static files from `web/`, compiled
//! into the binary with rust-embed (read from disk in debug builds, so editing the
//! JavaScript needs no rebuild), served with explicit content types, content-hash
//! ETags and an SPA fallback.
//!
//! Rules:
//!
//! * `GET`/`HEAD` only; other methods answer `405` with the error envelope.
//! * `/api` and `/api/...` never fall back to the client: unknown API paths keep
//!   the JSON `404` (the API router handles `/api/v1/...` itself).
//! * A path naming an embedded file serves it. Every file type has an explicit
//!   `Content-Type` (see [`content_type`]); files of other types are not served.
//! * Otherwise, a browser navigation (`Accept` contains `text/html`) to a path whose
//!   last segment has no file extension gets `index.html` (the client's History-API
//!   router handles it). Everything else is `404`.
//! * Responses carry `ETag: "<first 128 bits of SHA-256, hex>"` and
//!   `Cache-Control: no-cache` (URLs are not content-hashed, so clients revalidate;
//!   matching `If-None-Match` answers `304`). Security headers (CSP etc.) come from
//!   the global layer in [`crate::app`].
//! * Debug builds additionally serve the mock mode: `web/mock/` at `/mock/` and
//!   `docs/api-examples/` at `/mock/api-examples/`. Release builds embed neither.

use std::borrow::Cow;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;

use gallery_types::api::ErrorCode;

use crate::error::ApiError;

/// The web client (`web/` without the development-only parts).
#[derive(Embed)]
#[folder = "../../web/"]
#[exclude = "mock/*"]
#[exclude = "README.md"]
#[exclude = "*.py"]
pub struct WebAssets;

/// Mock-mode client module (debug builds only).
#[cfg(debug_assertions)]
#[derive(Embed)]
#[folder = "../../web/mock/"]
struct MockAssets;

/// Example payloads served to the mock mode (debug builds only).
#[cfg(debug_assertions)]
#[derive(Embed)]
#[folder = "../../docs/api-examples/"]
#[include = "*.json"]
struct ApiExamples;

/// The SPA entry point.
pub const INDEX: &str = "index.html";

/// Cache policy of every web asset.
const CACHE_CONTROL: &str = "no-cache";

/// The `Content-Type` of an asset by extension; `None` for types that are not served.
pub fn content_type(path: &str) -> Option<&'static str> {
    let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
    Some(match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// An asset ready to serve.
struct Asset {
    data: Cow<'static, [u8]>,
    etag: String,
    content_type: &'static str,
}

fn etag_of(hash: &[u8; 32]) -> String {
    let mut s = String::with_capacity(34);
    s.push('"');
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in &hash[..16] {
        s.push(char::from(HEX[usize::from(b >> 4)]));
        s.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    s.push('"');
    s
}

/// Whether `rel` (a path relative to an asset root) is a plain file path: segments of
/// `[A-Za-z0-9._-]` that do not start with a dot. Anything else (`..`, hidden files,
/// percent escapes, backslashes, empty segments) is never looked up.
fn is_plain_path(rel: &str) -> bool {
    !rel.is_empty()
        && rel.split('/').all(|seg| {
            !seg.is_empty()
                && !seg.starts_with('.')
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

fn from_file(rel: &str, file: rust_embed::EmbeddedFile) -> Option<Asset> {
    let content_type = content_type(rel)?;
    Some(Asset {
        etag: etag_of(&file.metadata.sha256_hash()),
        data: file.data,
        content_type,
    })
}

/// Looks up the asset at a URL path (`/js/app.js` → `js/app.js`).
fn lookup(path: &str) -> Option<Asset> {
    let rel = path.strip_prefix('/')?;
    let rel = if rel.is_empty() { INDEX } else { rel };
    if !is_plain_path(rel) {
        return None;
    }
    #[cfg(debug_assertions)]
    if let Some(mock) = rel.strip_prefix("mock/") {
        if let Some(example) = mock.strip_prefix("api-examples/") {
            return ApiExamples::get(example).and_then(|f| from_file(example, f));
        }
        return MockAssets::get(mock).and_then(|f| from_file(mock, f));
    }
    WebAssets::get(rel).and_then(|f| from_file(rel, f))
}

/// Whether `If-None-Match` matches `etag` (strong or weak form, lists, `*`).
fn not_modified(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

fn wants_html(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.to_ascii_lowercase().contains("text/html"))
}

fn last_segment_has_extension(path: &str) -> bool {
    path.rsplit('/').next().is_some_and(|seg| seg.contains('.'))
}

fn respond(asset: Asset, method: &Method, headers: &HeaderMap) -> Response {
    let etag = HeaderValue::from_str(&asset.etag).ok();
    let mut builder = Response::builder()
        .header(header::CACHE_CONTROL, CACHE_CONTROL)
        // Navigations get index.html where other requests get 404 (SPA fallback).
        .header(header::VARY, "Accept")
        .header(header::CONTENT_TYPE, asset.content_type);
    if let Some(etag) = etag {
        builder = builder.header(header::ETAG, etag);
    }
    let response = if not_modified(headers, &asset.etag) {
        builder.status(StatusCode::NOT_MODIFIED).body(Body::empty())
    } else {
        let len = asset.data.len();
        let body = if method == Method::HEAD {
            Body::empty()
        } else {
            Body::from(asset.data)
        };
        builder
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, len)
            .body(body)
    };
    response.unwrap_or_else(|e| ApiError::internal(e).into_response())
}

/// The router fallback: serves the web client (see the module docs).
pub async fn serve(method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path();
    if path == "/api" || path.starts_with("/api/") {
        return ApiError::not_found().into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        let mut r =
            ApiError::new(ErrorCode::MethodNotAllowed, "method not allowed").into_response();
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("GET, HEAD"));
        return r;
    }
    if let Some(asset) = lookup(path) {
        return respond(asset, &method, &headers);
    }
    if wants_html(&headers)
        && !last_segment_has_extension(path)
        && let Some(index) = lookup("/")
    {
        return respond(index, &method, &headers);
    }
    ApiError::not_found().into_response()
}

/// Paths (relative to `web/`) of every embedded web asset, for tests and diagnostics.
pub fn asset_paths() -> Vec<String> {
    WebAssets::iter().map(|p| p.into_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_paths() {
        assert!(is_plain_path("index.html"));
        assert!(is_plain_path("js/core/api.js"));
        assert!(!is_plain_path(""));
        assert!(!is_plain_path("../Cargo.toml"));
        assert!(!is_plain_path("js/../../Cargo.toml"));
        assert!(!is_plain_path(".git/config"));
        assert!(!is_plain_path("js//api.js"));
        assert!(!is_plain_path("js/%2e%2e/x"));
        assert!(!is_plain_path("js\\api.js"));
    }

    #[test]
    fn content_types_are_explicit() {
        assert_eq!(
            content_type("a/b.JS"),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            content_type("manifest.webmanifest"),
            Some("application/manifest+json")
        );
        assert_eq!(content_type("README"), None);
        assert_eq!(content_type("x.md"), None);
        assert_eq!(content_type("x.py"), None);
    }

    #[test]
    fn if_none_match_forms() {
        let etag = "\"abc\"";
        let mut h = HeaderMap::new();
        assert!(!not_modified(&h, etag));
        h.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("\"x\", W/\"abc\""),
        );
        assert!(not_modified(&h, etag));
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        assert!(not_modified(&h, etag));
        h.insert(header::IF_NONE_MATCH, HeaderValue::from_static("\"abcd\""));
        assert!(!not_modified(&h, etag));
    }

    /// The mock mode and the API examples exist only in debug builds.
    #[test]
    fn mock_assets_only_in_debug_builds() {
        let mock = lookup("/mock/mock.js");
        let example = lookup("/mock/api-examples/get_auth_state.response.json");
        if cfg!(debug_assertions) {
            assert!(mock.is_some() && example.is_some());
        } else {
            assert!(mock.is_none() && example.is_none());
        }
        assert!(!asset_paths().iter().any(|p| p.starts_with("mock/")));
        assert!(lookup("/index.html").is_some());
    }

    #[test]
    fn etag_is_quoted_hex() {
        let e = etag_of(&[0xab; 32]);
        assert_eq!(e.len(), 34);
        assert!(e.starts_with("\"abab") && e.ends_with('"'));
    }
}
