//! Request admission, before routing (DESIGN.md §10 "Abuse resistance";
//! `[limits]` in `gallery.toml`):
//!
//! * a **concurrency cap**: at most `max_concurrent_requests` requests are handled at
//!   once, counted until their response body has been sent (or dropped), and at most
//!   `max_concurrent_per_client` per client address (`429` above it), so one slow
//!   reader cannot hold the global cap; more are refused at once with `503 service_unavailable` + `Retry-After`
//!   (shedding instead of queueing without bound);
//! * a **per-client rate limit**: `requests_per_minute` per client address (IPv6 per
//!   /64, after `tls.trusted_proxies` processing) → `429 rate_limited` +
//!   `Retry-After`. It sits above the narrow login/pairing limiters of
//!   `gallery-auth`, which still apply;
//! * a **body-size default** (0: none): `max_body_kb` for every request body, enforced on
//!   `Content-Length` and while streaming, so it also covers handlers that read a raw
//!   body. Upload chunks (`PATCH /uploads/{id}`) and external version uploads
//!   (`POST /media/{id}/versions`) are exempt: they stream to disk under their own
//!   limits (declared size, `uploads.max_file_mb`, staging quotas, free space).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::Semaphore;

use gallery_auth::AuthError;
use gallery_auth::ratelimit::{InFlight, RequestLimiter};
use gallery_types::api::{API_PREFIX, ErrorCode};

use crate::config::LimitsConfig;
use crate::error::ApiError;
use crate::state::AppState;

/// The admission state of one server.
#[derive(Debug)]
pub struct RequestLimits {
    per_client: Option<RequestLimiter>,
    in_flight: Option<Arc<Semaphore>>,
    in_flight_per_client: Option<InFlight>,
    max_body: u64,
}

impl RequestLimits {
    /// From `[limits]`.
    pub fn new(c: &LimitsConfig) -> RequestLimits {
        RequestLimits {
            per_client: (c.requests_per_minute > 0)
                .then(|| RequestLimiter::new(c.requests_per_minute, Duration::from_secs(60))),
            in_flight: (c.max_concurrent_requests > 0).then(|| {
                Arc::new(Semaphore::new(
                    usize::try_from(c.max_concurrent_requests).unwrap_or(usize::MAX),
                ))
            }),
            in_flight_per_client: (c.max_concurrent_per_client > 0)
                .then(|| InFlight::new(c.max_concurrent_per_client)),
            max_body: u64::from(c.max_body_kb).saturating_mul(1024),
        }
    }
}

/// State of the [`admit`] middleware.
#[derive(Clone)]
pub struct AdmitState {
    /// The application (client address, clock).
    pub app: AppState,
    /// The limits.
    pub limits: Arc<RequestLimits>,
}

/// Whether the route streams its body under its own limits (see the module docs).
fn has_own_body_limit(method: &Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix(API_PREFIX) else {
        return false;
    };
    let segments: Vec<&str> = rest.trim_start_matches('/').split('/').collect();
    match (method, segments.as_slice()) {
        (&Method::PATCH, ["uploads", id]) => !id.is_empty(),
        (&Method::POST, ["media", id, "versions"]) => !id.is_empty(),
        _ => false,
    }
}

fn too_large(max: u64) -> Response {
    ApiError::new(
        ErrorCode::PayloadTooLarge,
        format!("request bodies are limited to {max} bytes"),
    )
    .into_response()
}

/// Middleware: concurrency cap, per-client rate limit and body-size default.
pub async fn admit(State(s): State<AdmitState>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let key = s.app.auth().client(&parts).ip_key();
    // Per client first, so one client (or /64) cannot hold the whole global cap.
    let client_slot = match &s.limits.in_flight_per_client {
        Some(f) => match f.begin(&key) {
            Ok(g) => Some(g),
            Err(_) => {
                return ApiError::new(
                    ErrorCode::RateLimited,
                    "too many requests in progress from this client",
                )
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("1"))
                .into_response();
            }
        },
        None => None,
    };
    let permit = match &s.limits.in_flight {
        Some(sem) => match sem.clone().try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                tracing::warn!("request concurrency cap reached; shedding a request");
                return ApiError::new(ErrorCode::ServiceUnavailable, "the server is busy; retry")
                    .with_header(header::RETRY_AFTER, HeaderValue::from_static("1"))
                    .into_response();
            }
        },
        None => None,
    };
    if let Some(limiter) = &s.limits.per_client
        && let Err(AuthError::RateLimited { retry_after_secs }) = limiter.hit(&key, s.app.now())
    {
        return ApiError::new(ErrorCode::RateLimited, "too many requests")
            .with_header(
                header::RETRY_AFTER,
                HeaderValue::from(retry_after_secs.max(1)),
            )
            .into_response();
    }
    let body = if s.limits.max_body == 0 || has_own_body_limit(&parts.method, parts.uri.path()) {
        body
    } else {
        let max = s.limits.max_body;
        let declared = parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok());
        if declared.is_some_and(|n| n > max) {
            return too_large(max);
        }
        // Chunked or lying bodies are cut while streaming; the extractors turn the
        // length error into `413`.
        Body::new(http_body_util::Limited::new(
            body,
            usize::try_from(max).unwrap_or(usize::MAX),
        ))
    };
    let response = next.run(Request::from_parts(parts, body)).await;
    if permit.is_none() && client_slot.is_none() {
        return response;
    }
    // The slots are held until the response body is finished or dropped, so long
    // streams (originals, video, exports) count against the caps too; the per-client
    // cap keeps one slow reader from holding the global one.
    response.map(|b| {
        Body::new(http_body_util::BodyExt::map_frame(b, move |f| {
            let _held = (&permit, &client_slot);
            f
        }))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_body_limit_routes() {
        assert!(has_own_body_limit(&Method::PATCH, "/api/v1/uploads/901"));
        assert!(has_own_body_limit(
            &Method::POST,
            "/api/v1/media/5/versions"
        ));
        assert!(!has_own_body_limit(&Method::POST, "/api/v1/uploads/901"));
        assert!(!has_own_body_limit(
            &Method::PATCH,
            "/api/v1/uploads/901/finish"
        ));
        assert!(!has_own_body_limit(&Method::PATCH, "/api/v1/uploads/"));
        assert!(!has_own_body_limit(&Method::POST, "/api/v1/media/5"));
        assert!(!has_own_body_limit(&Method::PATCH, "/uploads/901"));
    }
}
