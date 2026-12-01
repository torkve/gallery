//! `/tags*` (phase 3a).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};

use gallery_types::TagId;
use gallery_types::api::tags::*;
use gallery_types::api::{BulkResult, MediaSelection, Page};

use crate::auth::RequireRole;
use crate::auth::roles::{Editor, Viewer};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/tags", get(list).post(create))
        .route("/tags/merge", post(merge))
        .route("/tags/{id}", patch(update).delete(delete_tag))
        .route("/tags/{id}/attach", post(attach))
        .route("/tags/{id}/detach", post(detach))
}

async fn list(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
) -> ApiResult<Json<Page<TagInfo>>> {
    Ok(Json(Page::complete(state.library().list_tags().await?)))
}

async fn create(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiJson(r): ApiJson<CreateTagRequest>,
) -> ApiResult<(StatusCode, Json<TagInfo>)> {
    let (tag, created) = state.library().create_tag(r, state.now()).await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(tag)))
}

async fn update(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<TagId>,
    ApiJson(r): ApiJson<UpdateTagRequest>,
) -> ApiResult<Json<TagInfo>> {
    Ok(Json(state.library().update_tag(id, r, state.now()).await?))
}

async fn delete_tag(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<TagId>,
) -> ApiResult<StatusCode> {
    state.library().delete_tag(id, state.now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn merge(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiJson(r): ApiJson<MergeTagsRequest>,
) -> ApiResult<Json<TagInfo>> {
    Ok(Json(
        state
            .library()
            .merge_tags(r.tags, r.into, state.now())
            .await?,
    ))
}

async fn attach(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<TagId>,
    ApiJson(r): ApiJson<MediaSelection>,
) -> ApiResult<Json<BulkResult>> {
    Ok(Json(
        state
            .library()
            .attach_tag(id, r, true, p.visibility(), state.now())
            .await?,
    ))
}

async fn detach(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<TagId>,
    ApiJson(r): ApiJson<MediaSelection>,
) -> ApiResult<Json<BulkResult>> {
    Ok(Json(
        state
            .library()
            .attach_tag(id, r, false, p.visibility(), state.now())
            .await?,
    ))
}
