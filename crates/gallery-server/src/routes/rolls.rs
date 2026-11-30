//! `/rolls` (phase 3a).

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::api::common::effective_limit;
use gallery_types::api::rolls::ImportRoll;
use gallery_types::api::{Page, PageQuery};

use crate::auth::RequireRole;
use crate::auth::roles::Viewer;
use crate::error::ApiResult;
use crate::extract::ApiQuery;
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new().route("/rolls", get(list))
}

async fn list(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<PageQuery>,
) -> ApiResult<Json<Page<ImportRoll>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(state.library().list_rolls(limit, q.cursor).await?))
}
