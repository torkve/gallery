//! Browser hardening headers (DESIGN.md §10 "Browser hardening"), added to every
//! response unless the handler already set them.

use axum::http::{HeaderName, HeaderValue, header};
use axum::response::Response;

/// `Content-Security-Policy`: same-origin everything, no inline script or style, no
/// framing. Map tiles and media come from the server itself (tile proxy).
pub const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; \
img-src 'self' blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self'; \
worker-src 'self'; manifest-src 'self'; object-src 'none'; base-uri 'none'; \
form-action 'self'; frame-ancestors 'none'";

/// `Strict-Transport-Security` (the public URL is always https).
pub const HSTS: &str = "max-age=63072000; includeSubDomains";

/// `Permissions-Policy`: no powerful features.
pub const PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=(), payment=(), usb=()";

const HEADERS: [(HeaderName, &str); 9] = [
    (header::CONTENT_SECURITY_POLICY, CSP),
    (header::STRICT_TRANSPORT_SECURITY, HSTS),
    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (header::REFERRER_POLICY, "no-referrer"),
    (header::X_FRAME_OPTIONS, "DENY"),
    (
        HeaderName::from_static("cross-origin-opener-policy"),
        "same-origin",
    ),
    (
        HeaderName::from_static("cross-origin-resource-policy"),
        "same-origin",
    ),
    (
        HeaderName::from_static("permissions-policy"),
        PERMISSIONS_POLICY,
    ),
    // API responses are private and uncacheable unless a handler says otherwise
    // (media endpoints set `private` caching themselves).
    (header::CACHE_CONTROL, "no-store"),
];

/// Middleware body for `axum::middleware::map_response`.
pub async fn add_security_headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    for (name, value) in HEADERS {
        if !headers.contains_key(&name) {
            headers.insert(name, HeaderValue::from_static(value));
        }
    }
    response
}
