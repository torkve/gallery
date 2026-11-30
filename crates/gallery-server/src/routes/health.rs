//! `GET /health`.

use axum::routing::get;
use axum::{Json, Router};

use gallery_types::api::common::Health;

use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new().route("/health", get(health))
}

async fn health() -> Json<Health> {
    Json(Health {
        status: "ok".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        api: 1,
    })
}
