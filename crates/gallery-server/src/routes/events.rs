//! `/events*` (phase 3a).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_types::EventId;
use gallery_types::api::Page;
use gallery_types::api::common::effective_limit;
use gallery_types::api::events::*;
use gallery_types::api::media::SortOrder;

use crate::auth::RequireRole;
use crate::auth::roles::{Editor, Viewer};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/events", get(list).post(create))
        .route("/events/merge", post(merge))
        .route(
            "/events/{id}",
            get(detail).patch(update).delete(delete_event),
        )
        .route("/events/{id}/split", post(split))
        .route("/events/{id}/primary", post(set_primary))
}

async fn list(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<EventListQuery>,
) -> ApiResult<Json<Page<EventInfo>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(
        state
            .library()
            .list_events(q.q, q.order.unwrap_or(SortOrder::Desc), limit, q.cursor)
            .await?,
    ))
}

async fn create(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiJson(r): ApiJson<CreateEventRequest>,
) -> ApiResult<(StatusCode, Json<EventInfo>)> {
    let now = state.now();
    let e = state
        .library()
        .create_event(r.name, r.comment, r.media, p.visibility(), now)
        .await?;
    Ok((StatusCode::CREATED, Json(e)))
}

async fn detail(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<EventId>,
) -> ApiResult<Json<EventInfo>> {
    Ok(Json(state.library().event(id).await?))
}

async fn update(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<EventId>,
    ApiJson(r): ApiJson<UpdateEventRequest>,
) -> ApiResult<Json<EventInfo>> {
    Ok(Json(
        state.library().update_event(id, r, state.now()).await?,
    ))
}

async fn delete_event(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<EventId>,
) -> ApiResult<StatusCode> {
    state.library().delete_event(id, state.now()).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn merge(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiJson(r): ApiJson<MergeEventsRequest>,
) -> ApiResult<Json<EventInfo>> {
    let now = state.now();
    Ok(Json(
        state.library().merge_events(r.events, r.into, now).await?,
    ))
}

async fn split(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<EventId>,
    ApiJson(r): ApiJson<SplitEventRequest>,
) -> ApiResult<(StatusCode, Json<EventInfo>)> {
    let now = state.now();
    let e = state
        .library()
        .split_event(id, r.media, r.name, p.visibility(), now)
        .await?;
    Ok((StatusCode::CREATED, Json(e)))
}

async fn set_primary(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<EventId>,
    ApiJson(r): ApiJson<SetPrimaryRequest>,
) -> ApiResult<Json<EventInfo>> {
    let now = state.now();
    Ok(Json(
        state
            .library()
            .set_event_primary(id, r.media_id, p.visibility(), now)
            .await?,
    ))
}
