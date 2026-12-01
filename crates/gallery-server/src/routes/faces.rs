//! `/faces*` and `POST /media/{id}/faces` (phase 6), plus the
//! [`gallery_faces::Error`] → API error mapping shared with [`super::people`].

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post};
use axum::{Json, Router};

use gallery_types::api::common::effective_limit;
use gallery_types::api::faces::*;
use gallery_types::api::{ErrorCode, Page};
use gallery_types::{FaceClusterId, FaceId, MediaId};

use super::library_support::{FileResponse, PRIVATE_CACHE, serve_file};
use crate::auth::RequireRole;
use crate::auth::roles::{Editor, Viewer};
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::state::AppState;

impl From<gallery_faces::Error> for ApiError {
    fn from(e: gallery_faces::Error) -> ApiError {
        use gallery_faces::Error as E;
        match e {
            E::NotFound(what) => ApiError::new(ErrorCode::NotFound, format!("{what} not found")),
            E::Invalid { field, message } => {
                ApiError::new(ErrorCode::ValidationFailed, format!("{field}: {message}"))
                    .with_details(serde_json::json!({ "field": field }))
            }
            E::Conflict(m) => ApiError::new(ErrorCode::Conflict, m),
            E::Offline => {
                ApiError::new(ErrorCode::MediaOffline, "the media file is missing on disk")
            }
            E::Unavailable(m) => {
                tracing::debug!(reason = %m, "face crop unavailable");
                ApiError::new(
                    ErrorCode::DerivativeUnavailable,
                    "this rendition cannot be produced right now",
                )
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("60"))
            }
            E::Db(d) => ApiError::from(d),
            E::Engine(m) => ApiError::internal(m),
            E::Io(e) => ApiError::internal(e),
        }
    }
}

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/faces/clusters", get(clusters))
        .route("/faces/clusters/{id}/faces", get(cluster_faces))
        .route("/faces/clusters/{id}/assign", post(assign_cluster))
        .route("/faces/clusters/{id}/dismiss", post(dismiss_cluster))
        .route("/faces/clusters/{id}/restore", post(restore_cluster))
        .route("/faces/suggestions", get(suggestions))
        .route("/faces/{id}", delete(delete_face))
        .route("/faces/{id}/confirm", post(confirm))
        .route("/faces/{id}/reject", post(reject))
        .route("/faces/{id}/assign", post(assign))
        .route("/faces/{id}/crop", get(crop))
        .route("/media/{id}/faces", post(create))
}

async fn clusters(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<FacesQuery>,
) -> ApiResult<Json<Page<FaceCluster>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(state.faces().clusters(limit, q.cursor).await?))
}

async fn cluster_faces(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<FaceClusterId>,
    ApiQuery(q): ApiQuery<ClusterFacesQuery>,
) -> ApiResult<Json<Page<FaceInfo>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(
        state.faces().cluster_faces(id, limit, q.cursor).await?,
    ))
}

async fn assign_cluster(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceClusterId>,
    ApiJson(r): ApiJson<AssignClusterRequest>,
) -> ApiResult<Json<AssignClusterResponse>> {
    Ok(Json(
        state
            .faces()
            .assign_cluster(id, r.person_id, state.now())
            .await?,
    ))
}

async fn dismiss_cluster(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceClusterId>,
) -> ApiResult<Json<ClusterDismissResponse>> {
    Ok(Json(state.faces().dismiss_cluster(id, state.now()).await?))
}

async fn restore_cluster(
    State(state): State<AppState>,
    _p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceClusterId>,
) -> ApiResult<Json<ClusterDismissResponse>> {
    Ok(Json(state.faces().restore_cluster(id, state.now()).await?))
}

async fn suggestions(
    State(state): State<AppState>,
    _p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<FacesQuery>,
) -> ApiResult<Json<Page<FaceInfo>>> {
    let limit = effective_limit(q.limit);
    Ok(Json(
        state.faces().suggestions(q.person, limit, q.cursor).await?,
    ))
}

async fn confirm(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceId>,
    ApiJson(r): ApiJson<ConfirmFaceRequest>,
) -> ApiResult<Json<FaceInfo>> {
    Ok(Json(
        state
            .faces()
            .confirm(id, r.person_id, p.visibility(), state.now())
            .await?,
    ))
}

async fn reject(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceId>,
) -> ApiResult<Json<FaceInfo>> {
    Ok(Json(
        state
            .faces()
            .reject(id, p.visibility(), state.now())
            .await?,
    ))
}

async fn assign(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceId>,
    ApiJson(r): ApiJson<AssignFaceRequest>,
) -> ApiResult<Json<FaceInfo>> {
    Ok(Json(
        state
            .faces()
            .assign(id, r.person_id, p.visibility(), state.now())
            .await?,
    ))
}

async fn delete_face(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<FaceId>,
) -> ApiResult<StatusCode> {
    state
        .faces()
        .delete_face(id, p.visibility(), state.now())
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn crop(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<FaceId>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let path = state.faces().crop(id, p.visibility()).await?;
    // The cache path names the content (hash, edit revision, rectangle, size).
    let etag = format!(
        "\"{}-{}\"",
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("x"),
        path.file_stem().and_then(|n| n.to_str()).unwrap_or("x")
    );
    let file = tokio::fs::File::open(&path)
        .await
        .map_err(crop_open_error)?
        .into_std()
        .await;
    serve_file(
        &headers,
        file,
        FileResponse {
            content_type: "image/jpeg".into(),
            etag: Some(etag),
            disposition: None,
            cache_control: PRIVATE_CACHE,
        },
    )
    .await
}

/// An error opening a face crop the cache just returned: a crop evicted between its
/// generation and the open is unavailable (the client retries), not a server error.
fn crop_open_error(e: std::io::Error) -> ApiError {
    if e.kind() == std::io::ErrorKind::NotFound {
        ApiError::from(gallery_faces::Error::Unavailable(
            "face crop vanished from the cache".into(),
        ))
    } else {
        ApiError::internal(e)
    }
}

async fn create(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
    ApiJson(r): ApiJson<CreateFaceRequest>,
) -> ApiResult<(StatusCode, Json<FaceInfo>)> {
    let f = state
        .faces()
        .create_manual(id, r.bbox, r.person_id, p.visibility(), state.now())
        .await?;
    Ok((StatusCode::CREATED, Json(f)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_evicted_crop_is_unavailable_not_an_internal_error() {
        let gone = crop_open_error(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(gone.code(), ErrorCode::DerivativeUnavailable);
        let denied = crop_open_error(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(denied.code(), ErrorCode::Internal);
    }
}
