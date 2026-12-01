//! `GET /changes` — change-log feed.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::api::changes::{ChangesHead, ChangesQuery, ChangesResponse};
use gallery_types::api::common::effective_limit;

use crate::auth::RequireRole;
use crate::auth::roles::Viewer;
use crate::error::{ApiError, ApiResult};
use crate::extract::ApiQuery;
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/changes", get(changes))
        .route("/changes/head", get(head))
}

async fn changes(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<ChangesQuery>,
) -> ApiResult<Json<ChangesResponse>> {
    let limit = effective_limit(q.limit);
    let vis = p.visibility();
    let page = state
        .db()
        .read(move |tx| gallery_db::changelog::changes_since(tx, q.since, limit, vis))
        .await
        .map_err(ApiError::from)?;
    Ok(Json(page))
}

async fn head(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
) -> ApiResult<Json<ChangesHead>> {
    let cursor = state
        .db()
        .read(|tx| gallery_db::changelog::latest_seq(tx))
        .await
        .map_err(ApiError::from)?;
    Ok(Json(ChangesHead { cursor }))
}
