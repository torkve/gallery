//! The complete router: `/api/v1` routes, envelope fallbacks, security headers.

use axum::Router;
use axum::middleware::{from_fn_with_state, map_response};

use gallery_types::api::{API_PREFIX, ErrorCode};

use crate::auth::{csrf_guard, dpop_nonce};
use crate::error::ApiError;
use crate::routes;
use crate::security::add_security_headers;
use crate::state::AppState;

/// Builds the application router.
pub fn build_router(state: AppState) -> Router {
    let api = routes::api_routes()
        .fallback(api_not_found)
        .method_not_allowed_fallback(api_method_not_allowed)
        .layer(from_fn_with_state(state.clone(), csrf_guard))
        .layer(from_fn_with_state(state.clone(), dpop_nonce));
    // Admission (concurrency cap, per-client rate limit, body-size default) runs
    // first, for every path (see `crate::limits`).
    let admit = crate::limits::AdmitState {
        app: state.clone(),
        limits: std::sync::Arc::new(crate::limits::RequestLimits::new(&state.config().limits)),
    };
    Router::new()
        .nest(API_PREFIX, api)
        // The embedded web client (non-API paths; see `crate::web`).
        .fallback(crate::web::serve)
        .layer(from_fn_with_state(admit, crate::limits::admit))
        // Outside admission, so its own answers (429, 503, 413) carry the headers too.
        .layer(map_response(add_security_headers))
        // `limits.max_body_kb` is the body-size policy; axum's built-in 2 MiB default
        // for the JSON/bytes extractors would silently override it.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(state)
}

async fn api_not_found() -> ApiError {
    ApiError::not_found()
}

async fn api_method_not_allowed() -> ApiError {
    ApiError::new(ErrorCode::MethodNotAllowed, "method not allowed")
}
