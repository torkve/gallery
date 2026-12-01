//! `/sync/*` — phone library deltas (phase 7, `docs/PROTOCOL.md` §7).
//!
//! Both routes need the `sync` scope. Deltas are device-scoped (they only reach media
//! linked to the calling device), so `POST /sync/assets` refuses browser sessions;
//! `GET /sync/state` answers a session with the rules and no device or cursor.

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_types::api::ErrorCode;
use gallery_types::api::sync::*;

use crate::auth::RequireScope;
use crate::auth::scopes::Sync;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiJson;
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/sync/assets", post(assets))
        .route("/sync/state", get(state))
}

async fn assets(
    State(app): State<AppState>,
    p: RequireScope<Sync>,
    ApiJson(r): ApiJson<SyncAssetsRequest>,
) -> ApiResult<Json<SyncAssetsResponse>> {
    let Some(device) = p.device_id() else {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            "sync deltas are sent by paired devices only",
        ));
    };
    Ok(Json(
        app.sync()
            .apply(device, r, p.visibility(), app.now())
            .await?,
    ))
}

async fn state(
    State(app): State<AppState>,
    p: RequireScope<Sync>,
) -> ApiResult<Json<SyncStateResponse>> {
    let device = p.device_id();
    let cursor = match device {
        Some(d) => app.sync().cursor(d).await?,
        None => None,
    };
    Ok(Json(SyncStateResponse {
        device_id: device,
        cursor,
        rules: app.sync().rules().wire(),
        server_time: app.now(),
    }))
}
