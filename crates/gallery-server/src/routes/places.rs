//! `/places*` (phase 5): reverse-geocoded places with the country → division →
//! locality hierarchy.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::PlaceId;
use gallery_types::api::Page;
use gallery_types::api::places::*;

use crate::auth::RequireRole;
use crate::auth::roles::Viewer;
use crate::error::ApiResult;
use crate::extract::{ApiPath, ApiQuery};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/places", get(list))
        .route("/places/search", get(search))
        .route("/places/{id}", get(detail))
}

async fn list(
    _p: RequireRole<Viewer>,
    State(state): State<AppState>,
    ApiQuery(q): ApiQuery<PlacesQuery>,
) -> ApiResult<Json<Page<PlaceInfo>>> {
    let db = state.library().db();
    Ok(Json(gallery_library::geo::list_places(db, q).await?))
}

async fn search(
    _p: RequireRole<Viewer>,
    State(state): State<AppState>,
    ApiQuery(q): ApiQuery<PlaceSearchQuery>,
) -> ApiResult<Json<PlaceSearchResponse>> {
    let db = state.library().db();
    let items = gallery_library::geo::search_places(db, q.q, q.limit).await?;
    Ok(Json(PlaceSearchResponse { items }))
}

async fn detail(
    _p: RequireRole<Viewer>,
    State(state): State<AppState>,
    ApiPath(id): ApiPath<PlaceId>,
) -> ApiResult<Json<PlaceInfo>> {
    let db = state.library().db();
    Ok(Json(gallery_library::geo::get_place(db, id).await?))
}
