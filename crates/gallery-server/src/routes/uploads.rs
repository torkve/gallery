//! `/uploads*` — resumable uploads (phase 3b, `docs/PROTOCOL.md` §6).
//!
//! `check` and create authenticate normally (device scope `upload`, or a browser
//! session ≥ editor). `HEAD`/`PATCH`/`finish` accept the `Upload-Token` alone: it is
//! verified here against the upload in the path ([`gallery_auth::upload_token::verify`]:
//! hash, constant-time comparison, expiry); the ingest service checks the verified
//! hash again when it starts the operation and whenever a `PATCH` records progress.
//! The same routes serve browser uploads (the token comes from the create response).

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{head, post};
use axum::{Json, Router};

use gallery_auth::upload_token::{self, UploadTokenError};
use gallery_library::ingest::IngestError;
use gallery_library::ingest::uploads::{Created, TokenGrant, Uploader};
use gallery_types::UploadId;
use gallery_types::api::ErrorCode;
use gallery_types::api::uploads::*;

use crate::auth::scopes::Upload;
use crate::auth::{RequireScope, UploadTokenAuth};
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiJson, ApiPath};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/uploads/check", post(check))
        .route("/uploads", post(create))
        .route(
            "/uploads/{id}",
            head(offset)
                .patch(append)
                .delete(discard)
                .options(resumable_draft_probe),
        )
        .route("/uploads/{id}/finish", post(finish))
}

fn offset_header(offset: u64) -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static("upload-offset"),
        HeaderValue::from(offset),
    )
}

/// `OPTIONS /uploads/{id}`: `501`. The iOS background upload extension probes for the
/// IETF resumable-upload draft this way and falls back to plain `PATCH` + `finish`
/// (PROTOCOL.md §6.7). Its extra request headers (`Upload-Complete`,
/// `Upload-Draft-Interop-Version`, `X-Gallery-Job`) are ignored by every upload route.
async fn resumable_draft_probe() -> ApiError {
    ApiError::new(
        ErrorCode::NotImplemented,
        "the resumable-upload draft is not supported; use PATCH with Upload-Offset",
    )
}

/// Maps ingest failures to the PROTOCOL.md §6 error codes.
pub fn ingest_error(e: IngestError) -> ApiError {
    match e {
        IngestError::TokenInvalid => {
            ApiError::new(ErrorCode::UploadTokenInvalid, "upload token invalid")
        }
        IngestError::Expired => ApiError::new(
            ErrorCode::UploadExpired,
            "the upload expired or was discarded; start over",
        ),
        IngestError::OffsetMismatch { offset } => {
            let (n, v) = offset_header(offset);
            ApiError::new(
                ErrorCode::UploadOffsetMismatch,
                format!("the upload offset is {offset}"),
            )
            .with_details(serde_json::json!({ "offset": offset }))
            .with_header(n, v)
        }
        IngestError::SizeExceeded { offset } => {
            let (n, v) = offset_header(offset);
            ApiError::new(
                ErrorCode::UploadSizeExceeded,
                "the body goes past the declared size",
            )
            .with_details(serde_json::json!({ "offset": offset }))
            .with_header(n, v)
        }
        IngestError::TooLarge { max } => ApiError::new(
            ErrorCode::UploadSizeExceeded,
            format!("files above {max} bytes are not accepted"),
        )
        .with_details(serde_json::json!({ "max_bytes": max })),
        IngestError::HashMismatch => ApiError::new(
            ErrorCode::UploadHashMismatch,
            "the received bytes do not match the declared SHA-256; the upload was discarded",
        ),
        IngestError::Incomplete { offset } => ApiError::new(
            ErrorCode::UploadIncomplete,
            format!("only {offset} bytes received"),
        )
        .with_details(serde_json::json!({ "offset": offset })),
        IngestError::Unsupported(m) => ApiError::new(
            ErrorCode::UnsupportedFormat,
            format!("not a photo or video the server can import: {m}"),
        ),
        IngestError::Ignored => ApiError::new(
            ErrorCode::ContentIgnored,
            "this content was removed by a user and is not imported again",
        ),
        IngestError::InsufficientStorage => ApiError::new(
            ErrorCode::InsufficientStorage,
            "the library is below its free-space threshold",
        ),
        IngestError::QuotaExceeded => {
            ApiError::new(ErrorCode::QuotaExceeded, "staging quota exceeded")
        }
        IngestError::Invalid { field, message } => {
            ApiError::new(ErrorCode::ValidationFailed, format!("{field}: {message}"))
                .with_details(serde_json::json!({ "field": field }))
        }
        IngestError::Unavailable(m) => {
            tracing::warn!(reason = %m, "ingest temporarily unavailable");
            ApiError::new(ErrorCode::ServiceUnavailable, "try again later").with_header(
                axum::http::header::RETRY_AFTER,
                HeaderValue::from_static("30"),
            )
        }
        IngestError::Library(e) => ApiError::from(e),
        IngestError::Db(e) => ApiError::from(e),
        IngestError::Io(e) => ApiError::internal(e),
    }
}

fn uploader(p: &gallery_types::Principal) -> Uploader {
    Uploader {
        user_id: p.user_id,
        device_id: p.device.as_ref().map(|d| d.id),
    }
}

/// Verifies the `Upload-Token` against upload `id`; returns the verified hash.
async fn verify_token(
    state: &AppState,
    id: UploadId,
    token: &UploadTokenAuth,
) -> ApiResult<[u8; 32]> {
    let invalid = || ingest_error(IngestError::TokenInvalid);
    let auth = state
        .ingest()
        .upload_auth(id)
        .await
        .map_err(ingest_error)?
        .ok_or_else(invalid)?;
    match upload_token::verify(
        &token.token,
        auth.token_hash.as_deref(),
        auth.expires,
        state.now(),
    ) {
        Ok(()) => upload_token::hash(&token.token).ok_or_else(invalid),
        Err(UploadTokenError::Invalid) => Err(invalid()),
        Err(UploadTokenError::Expired) => Err(ingest_error(IngestError::Expired)),
    }
}

async fn check(
    State(state): State<AppState>,
    p: RequireScope<Upload>,
    ApiJson(r): ApiJson<UploadCheckRequest>,
) -> ApiResult<Json<UploadCheckResponse>> {
    let mut items = state
        .ingest()
        .check_uploads(uploader(&p.principal), r.items, state.now())
        .await
        .map_err(ingest_error)?;
    // A device without `library` learns only that content is known (DESIGN.md §10), and
    // nobody but an administrator learns the id of a hidden item.
    let audience = crate::disclosure::Audience::of(&p.principal);
    if audience.restricted() {
        items = crate::disclosure::check_results(&state, audience, items).await?;
    }
    Ok(Json(UploadCheckResponse { items }))
}

async fn create(
    State(state): State<AppState>,
    p: RequireScope<Upload>,
    session: Option<axum::Extension<crate::auth::SessionContext>>,
    ApiJson(r): ApiJson<CreateUploadRequest>,
) -> ApiResult<Response> {
    let now = state.now();
    let local_id = r.client_meta.local_id.clone();
    let sha256 = r.sha256;
    let issued = upload_token::issue(now, state.ingest().config().limits.ttl)
        .map_err(|e| ApiError::internal(format!("issuing an upload token: {e}")))?;
    let grant = TokenGrant {
        hash: issued.hash,
        expires: issued.expires,
    };
    match state
        .ingest()
        .create_upload(uploader(&p.principal), r, grant, now)
        .await
        .map_err(ingest_error)?
    {
        Created::Upload {
            id,
            offset,
            expires,
        } => {
            // The request was authenticated before the token was stored; a logout,
            // revocation, disable or demotion that committed meanwhile cleared only the
            // tokens that existed then (docs/SECURITY.md "Credential lifecycle").
            if !upload_authority_live(&state, &p.principal, session.map(|s| s.0.id)).await? {
                state
                    .db()
                    .write(move |tx| {
                        tx.execute(
                            "UPDATE uploads SET token_hash = NULL WHERE id = ?1 AND token_hash = ?2",
                            gallery_db::rusqlite::params![id, &issued.hash[..]],
                        )
                        .map_err(gallery_db::Error::from)
                    })
                    .await?;
                return Err(ApiError::unauthenticated());
            }
            let token = HeaderValue::from_str(&issued.token)
                .map_err(|e| ApiError::internal(format!("upload token header: {e}")))?;
            let mut resp = (
                StatusCode::CREATED,
                Json(CreateUploadResponse::Created {
                    id,
                    offset,
                    expires,
                }),
            )
                .into_response();
            let h = resp.headers_mut();
            h.insert(HeaderName::from_static("upload-token"), token);
            h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(resp)
        }
        Created::Known(mut media_id) => {
            // Not the id of an item this device did not create (DESIGN.md §10), nor of
            // a hidden item for anybody but an administrator.
            media_id = crate::disclosure::known_id(
                &state,
                crate::disclosure::Audience::of(&p.principal),
                media_id,
                local_id.as_deref(),
                &sha256,
            )
            .await?;
            Ok(Json(CreateUploadResponse::Known { media_id }).into_response())
        }
    }
}

/// Whether the authority a fresh upload token was issued under still stands, read
/// after the token was stored: the user is enabled, enrolled and at least an editor;
/// the device is not revoked; the browser session is not revoked. (Dev-stub
/// principals have no rows and are not checked.)
async fn upload_authority_live(
    state: &AppState,
    p: &gallery_types::Principal,
    session: Option<gallery_types::SessionId>,
) -> ApiResult<bool> {
    if state.auth().is_dev_stub() {
        return Ok(true);
    }
    let (user, device) = (p.user_id, p.device_id());
    Ok(state
        .db()
        .read(move |tx| -> Result<bool, gallery_db::Error> {
            Ok(tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM users WHERE id = ?1 AND disabled_at IS NULL \
                         AND enrolled_at IS NOT NULL AND role <> 'viewer') \
                    AND (?2 IS NULL OR EXISTS (SELECT 1 FROM devices \
                         WHERE id = ?2 AND revoked_at IS NULL)) \
                    AND (?3 IS NULL OR EXISTS (SELECT 1 FROM sessions \
                         WHERE id = ?3 AND revoked_at IS NULL))",
                gallery_db::rusqlite::params![user, device, session],
                |r| r.get(0),
            )?)
        })
        .await?)
}

async fn offset(
    State(state): State<AppState>,
    t: UploadTokenAuth,
    ApiPath(id): ApiPath<UploadId>,
) -> ApiResult<Response> {
    let hash = verify_token(&state, id, &t).await?;
    let (offset, size) = state
        .ingest()
        .upload_offset(id, hash, state.now())
        .await
        .map_err(ingest_error)?;
    let mut resp = StatusCode::OK.into_response();
    let h = resp.headers_mut();
    let (n, v) = offset_header(offset);
    h.insert(n, v);
    h.insert(
        HeaderName::from_static("upload-length"),
        HeaderValue::from(size),
    );
    h.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn append(
    State(state): State<AppState>,
    t: UploadTokenAuth,
    ApiPath(id): ApiPath<UploadId>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    let hash = verify_token(&state, id, &t).await?;
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase());
    if content_type.as_deref() != Some(UPLOAD_CHUNK_CONTENT_TYPE) {
        return Err(ApiError::new(
            ErrorCode::UnsupportedMediaType,
            format!("PATCH bodies must be {UPLOAD_CHUNK_CONTENT_TYPE}"),
        ));
    }
    let offset: u64 = headers
        .get(UPLOAD_OFFSET_HEADER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::ValidationFailed,
                "Upload-Offset header missing or malformed",
            )
            .with_details(serde_json::json!({ "field": "Upload-Offset" }))
        })?;
    let new_offset = state
        .ingest()
        .append_upload(id, hash, offset, body.into_data_stream(), state.now())
        .await
        .map_err(ingest_error)?;
    let mut resp = StatusCode::NO_CONTENT.into_response();
    let (n, v) = offset_header(new_offset);
    resp.headers_mut().insert(n, v);
    Ok(resp)
}

/// `DELETE /uploads/{id}`: discard an unfinished upload.
async fn discard(
    State(state): State<AppState>,
    t: UploadTokenAuth,
    ApiPath(id): ApiPath<UploadId>,
) -> ApiResult<StatusCode> {
    let hash = verify_token(&state, id, &t).await?;
    state
        .ingest()
        .discard_upload(id, hash, state.now())
        .await
        .map_err(ingest_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn finish(
    State(state): State<AppState>,
    t: UploadTokenAuth,
    ApiPath(id): ApiPath<UploadId>,
) -> ApiResult<Json<FinishUploadResponse>> {
    let hash = verify_token(&state, id, &t).await?;
    let (st, media_id) = state
        .ingest()
        .finish_upload(id, hash, state.now())
        .await
        .map_err(ingest_error)?;
    let media_id = crate::disclosure::finish_id(&state, id, media_id).await?;
    Ok(Json(FinishUploadResponse {
        state: st,
        media_id,
    }))
}
