//! `/map/*` (phase 5): clusters of located media, the web map's configuration and the
//! caching tile proxy ([`tiles`]).

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::api::map::*;
use gallery_types::api::{API_PREFIX, ErrorCode};

use crate::auth::RequireRole;
use crate::auth::roles::Viewer;
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiPath, ApiQuery};
use crate::state::AppState;

pub mod tiles;

use tiles::{TileError, TileProxy, TileSettings};

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/map/clusters", get(clusters))
        .route("/map/config", get(map_config))
        .route("/map/tiles/{z}/{x}/{y}", get(tile))
}

/// The tile proxy for `config` (blocking: scans the tile cache).
pub fn tile_proxy(config: &Config) -> anyhow::Result<TileProxy> {
    let settings = TileSettings::from_config(&config.map, &config.paths.cache_dir)
        .map_err(anyhow::Error::msg)?;
    TileProxy::new(settings).map_err(anyhow::Error::msg)
}

async fn clusters(
    p: RequireRole<Viewer>,
    State(state): State<AppState>,
    ApiQuery(q): ApiQuery<MapClustersQuery>,
) -> ApiResult<Json<Vec<MapCluster>>> {
    let db = state.library().db();
    Ok(Json(
        gallery_library::geo::map_clusters(db, q, p.visibility()).await?,
    ))
}

async fn map_config(
    _p: RequireRole<Viewer>,
    State(state): State<AppState>,
) -> ApiResult<Json<MapConfig>> {
    Ok(Json(MapConfig {
        tile_url: format!("{API_PREFIX}/map/tiles/{{z}}/{{x}}/{{y}}"),
        max_zoom: state.tiles().max_zoom(),
        tile_attribution: state.config().map.attribution.clone(),
        places_attribution: gallery_library::geo::ATTRIBUTION.to_owned(),
    }))
}

impl From<TileError> for ApiError {
    fn from(e: TileError) -> ApiError {
        match e {
            TileError::OutOfRange(m) => ApiError::new(ErrorCode::ValidationFailed, m),
            TileError::NotFound => ApiError::not_found(),
            TileError::Unavailable(m) => {
                tracing::debug!(reason = %m, "tile unavailable");
                ApiError::new(
                    ErrorCode::ServiceUnavailable,
                    "the map tile provider is unavailable",
                )
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("10"))
            }
        }
    }
}

async fn tile(
    _p: RequireRole<Viewer>,
    State(state): State<AppState>,
    ApiPath((z, x, y)): ApiPath<(u8, u32, u32)>,
) -> ApiResult<Response> {
    let tile = state.tiles().tile(z, x, y).await?;
    let max_age = tile.browser_max_age(tiles::unix_now());
    Response::builder()
        .header(header::CONTENT_TYPE, tile.content_type)
        .header(header::CACHE_CONTROL, format!("private, max-age={max_age}"))
        .body(Body::from(tile.bytes))
        .map_err(ApiError::internal)
}
