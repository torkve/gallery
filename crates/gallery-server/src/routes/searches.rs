//! `/searches*` (phase 3a). Evaluating a saved search is `GET /media?search={id}`.

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::SavedSearchId;
use gallery_types::api::Page;
use gallery_types::api::searches::*;

use crate::auth::RequireRole;
use crate::auth::roles::{Editor, Viewer};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/searches", get(list).post(create))
        .route(
            "/searches/{id}",
            get(detail).patch(update).delete(delete_search),
        )
}

async fn list(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
) -> ApiResult<Json<Page<SavedSearch>>> {
    Ok(Json(Page::complete(state.library().list_searches().await?)))
}

async fn create(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiJson(r): ApiJson<CreateSearchRequest>,
) -> ApiResult<(StatusCode, Json<SavedSearch>)> {
    let s = state.library().create_search(r, state.now()).await?;
    Ok((StatusCode::CREATED, Json(s)))
}

async fn detail(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<SavedSearchId>,
) -> ApiResult<Json<SavedSearch>> {
    Ok(Json(state.library().search(id).await?))
}

async fn update(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<SavedSearchId>,
    ApiJson(r): ApiJson<UpdateSearchRequest>,
) -> ApiResult<Json<SavedSearch>> {
    Ok(Json(
        state.library().update_search(id, r, state.now()).await?,
    ))
}

async fn delete_search(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<SavedSearchId>,
) -> ApiResult<StatusCode> {
    state.library().delete_search(id, state.now()).await?;
    Ok(StatusCode::NO_CONTENT)
}
