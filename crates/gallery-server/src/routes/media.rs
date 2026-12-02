//! `/media*`, `/export`, `/export/tickets*`, `/duplicates`.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use futures_util::TryStreamExt;

use gallery_library::derivatives::DerivativeKind;
use gallery_library::files::split_name;
use gallery_library::media::{CurrentFile, StoredFile};
use gallery_types::api::common::effective_limit;
use gallery_types::api::media::*;
use gallery_types::api::{BulkResult, ErrorCode, MediaSelection, Page, PageQuery};
use gallery_types::{MediaFileId, MediaId, Visibility};

use super::library_support::{
    FileResponse, IMMUTABLE_CACHE, PRIVATE_CACHE, content_disposition, content_type,
    open_derivative, serve_file,
};
use gallery_auth::store::audit::AuditRecord;
use gallery_types::Principal;

use crate::auth::roles::{Admin, Editor, Viewer};
use crate::auth::{Client, RecentAuth, RequireRole, SessionContext};
use crate::error::{ApiError, ApiResult};
use crate::export_tickets::{TicketError, TicketOwner};
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/media", get(list))
        .route("/media/buckets", get(buckets))
        .route("/media/folders", get(folders))
        .route("/media/origins", get(origins))
        .route("/media/tags", get(media_tags))
        .route("/media/bulk", post(bulk))
        .route("/media/trash", post(trash))
        .route("/media/restore", post(restore))
        .route("/media/remove", post(remove))
        .route("/media/purge", post(purge))
        .route("/media/{id}", get(detail).patch(update))
        .route("/media/{id}/edits", put(put_edits).delete(revert_edits))
        .route("/media/{id}/edits/enhance", post(enhance))
        .route("/media/{id}/render-preview", post(render_preview))
        .route("/media/{id}/versions", post(add_version))
        .route("/media/{id}/duplicate", post(duplicate))
        .route("/media/{id}/thumb/{size}", get(thumb))
        .route("/media/{id}/preview", get(preview))
        .route("/media/{id}/original", get(original))
        .route("/media/{id}/stream", get(stream))
        .route("/media/{id}/files/{file_id}", get(attached_file))
        .route("/media/{id}/download", get(download))
        .route("/export", post(export))
        .route("/export/tickets", post(create_export_ticket))
        .route("/export/tickets/{ticket}", get(redeem_export_ticket))
        .route("/duplicates", get(duplicates))
}

async fn list(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<MediaListQuery>,
) -> ApiResult<Json<Page<MediaSummary>>> {
    Ok(Json(state.library().list_media(q, p.visibility()).await?))
}

async fn buckets(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<BucketsQuery>,
) -> ApiResult<Json<BucketsResponse>> {
    Ok(Json(state.library().buckets(q, p.visibility()).await?))
}

async fn folders(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<FoldersQuery>,
) -> ApiResult<Json<FoldersResponse>> {
    Ok(Json(state.library().folders(q, p.visibility()).await?))
}

async fn origins(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<OriginsQuery>,
) -> ApiResult<Json<OriginsResponse>> {
    Ok(Json(state.library().origins(q, p.visibility()).await?))
}

async fn detail(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<Json<MediaDetail>> {
    Ok(Json(state.library().detail(id, p.visibility()).await?))
}

async fn update(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
    ApiJson(r): ApiJson<UpdateMediaRequest>,
) -> ApiResult<Json<MediaDetail>> {
    Ok(Json(
        state
            .library()
            .update_media(id, r, p.visibility(), state.now())
            .await?,
    ))
}

async fn bulk(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiJson(r): ApiJson<BulkRequest>,
) -> ApiResult<Json<BulkResult>> {
    Ok(Json(
        state
            .library()
            .bulk(r.media, r.op, p.visibility(), state.now())
            .await?,
    ))
}

async fn put_edits(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
    ApiJson(r): ApiJson<PutEditsRequest>,
) -> ApiResult<Json<EditsResponse>> {
    let now = state.now();
    Ok(Json(
        state
            .library()
            .put_edits(id, r.edits, r.expected_rev, p.visibility(), now)
            .await?,
    ))
}

async fn revert_edits(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<Json<EditsResponse>> {
    Ok(Json(
        state
            .library()
            .revert_edits(id, p.visibility(), state.now())
            .await?,
    ))
}

async fn media_tags(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<MediaTagsQuery>,
) -> ApiResult<Json<MediaTagsResponse>> {
    let invalid = |m: String| {
        ApiError::new(ErrorCode::ValidationFailed, format!("ids: {m}"))
            .with_details(serde_json::json!({ "field": "ids" }))
    };
    let mut ids = Vec::new();
    for part in q.ids.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        if ids.len() >= MEDIA_TAGS_MAX_IDS {
            return Err(invalid(format!("at most {MEDIA_TAGS_MAX_IDS} ids")));
        }
        let id: i64 = part
            .parse()
            .map_err(|_| invalid(format!("{part:?} is not a media id")))?;
        ids.push(MediaId(id));
    }
    if ids.is_empty() {
        return Err(invalid("give at least one id".into()));
    }
    let items = state.library().media_tags(ids, p.visibility()).await?;
    Ok(Json(MediaTagsResponse { items }))
}

async fn enhance(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<Json<EnhanceResponse>> {
    let adjustments = state.library().enhance(id, p.visibility()).await?;
    Ok(Json(EnhanceResponse { adjustments }))
}

/// Smallest `max_edge` of a render preview.
const RENDER_PREVIEW_MIN_EDGE: u32 = 64;

async fn render_preview(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
    ApiJson(r): ApiJson<RenderPreviewRequest>,
) -> ApiResult<Response> {
    let max_edge = r.max_edge.unwrap_or(RENDER_PREVIEW_MAX_EDGE);
    if !(RENDER_PREVIEW_MIN_EDGE..=RENDER_PREVIEW_MAX_EDGE).contains(&max_edge) {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            format!("max_edge: {RENDER_PREVIEW_MIN_EDGE}…{RENDER_PREVIEW_MAX_EDGE}"),
        )
        .with_details(serde_json::json!({ "field": "max_edge" })));
    }
    let bytes = match state
        .library()
        .render_unsaved(id, r.edits, max_edge, p.visibility())
        .await
    {
        Ok(b) => b,
        Err(gallery_library::Error::DerivativeUnavailable(m)) if m.starts_with("busy:") => {
            return Err(ApiError::new(
                ErrorCode::DerivativeUnavailable,
                "too many previews are being rendered; retry shortly",
            )
            .with_header(header::RETRY_AFTER, HeaderValue::from_static("1")));
        }
        Err(e) => return Err(e.into()),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"))
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .body(Body::from(bytes::Bytes::from_owner(bytes)))
        .map_err(ApiError::internal)
}

async fn add_version(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
    ApiQuery(q): ApiQuery<AddVersionQuery>,
    body: Body,
) -> ApiResult<(StatusCode, Json<MediaFileInfo>)> {
    let now = state.now();
    let fid = state
        .ingest()
        .add_version(
            id,
            &q.file_name,
            body.into_data_stream(),
            p.visibility(),
            now,
        )
        .await
        .map_err(super::uploads::ingest_error)?;
    let detail = state.library().detail(id, p.visibility()).await?;
    let info = detail
        .files
        .into_iter()
        .find(|f| f.id == Some(fid))
        .ok_or_else(|| ApiError::internal("the new version is not listed"))?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn duplicate(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<(StatusCode, Json<MediaDetail>)> {
    let d = state
        .library()
        .duplicate(id, p.visibility(), state.now())
        .await?;
    Ok((StatusCode::CREATED, Json(d)))
}

async fn trash(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    Client(client): Client,
    ApiJson(r): ApiJson<MediaSelection>,
) -> ApiResult<Json<BulkResult>> {
    let requested = r.media.clone();
    let result = state
        .library()
        .trash(r, p.visibility(), state.now())
        .await?;
    // Audited like removals (docs/SECURITY.md "Audit log").
    audit_deletion(
        &state,
        "media_trashed",
        &p,
        client.ip,
        &requested,
        &result,
        false,
    )
    .await;
    Ok(Json(result))
}

async fn restore(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    Client(client): Client,
    ApiJson(r): ApiJson<MediaSelection>,
) -> ApiResult<Json<BulkResult>> {
    let requested = r.media.clone();
    let result = state
        .library()
        .restore(r, p.visibility(), state.now())
        .await?;
    // Restored faces were left out of recognition while trashed (a schema trigger
    // marks them unindexed): a pass re-evaluates them.
    if result.affected > 0
        && state.config().faces.enabled
        && let Err(e) = state.faces().schedule_index(state.now()).await
    {
        tracing::warn!(error = %e, "scheduling the face index pass after a restore failed");
    }
    audit_deletion(
        &state,
        "media_restored",
        &p,
        client.ip,
        &requested,
        &result,
        false,
    )
    .await;
    Ok(Json(result))
}

/// Most media ids named in one audit entry.
const AUDIT_MAX_IDS: usize = 100;

/// Records a trash move, restore, removal or purge in the audit log (DESIGN.md §10
/// "Audit log"). The change has committed already, so a failure here is logged, not
/// returned.
async fn audit_deletion(
    state: &AppState,
    action: &'static str,
    principal: &Principal,
    ip: Option<std::net::IpAddr>,
    requested: &[MediaId],
    result: &BulkResult,
    delete_files: bool,
) {
    let mut record = AuditRecord::ok(action, Some(principal.user_id))
        .ip(ip.map(|ip| ip.to_string()))
        .details(serde_json::json!({
            "requested": requested.len(),
            "affected": result.affected,
            "delete_files": delete_files,
            "media": requested.iter().take(AUDIT_MAX_IDS).collect::<Vec<_>>(),
        }));
    if let Some(d) = &principal.device {
        record = record.device(d.id);
    }
    let now = state.now();
    let written = state
        .db()
        .write(move |tx| gallery_auth::store::audit::record(tx, &record, now))
        .await;
    if let Err(e) = written {
        tracing::warn!(error = %e, action, "cannot write the audit log entry");
    }
}

async fn remove(
    State(state): State<AppState>,
    p: RequireRole<Editor>,
    Client(client): Client,
    ApiJson(r): ApiJson<RemoveMediaRequest>,
) -> ApiResult<Json<BulkResult>> {
    let now = state.now();
    let requested = r.media.clone();
    let result = state
        .library()
        .remove(r.media, r.delete_files, p.visibility(), now)
        .await?;
    audit_deletion(
        &state,
        "media_removed",
        &p,
        client.ip,
        &requested,
        &result,
        r.delete_files,
    )
    .await;
    Ok(Json(result))
}

async fn purge(
    State(state): State<AppState>,
    p: RequireRole<Admin>,
    recent: RecentAuth,
    ApiJson(r): ApiJson<MediaSelection>,
) -> ApiResult<Json<BulkResult>> {
    let requested = r.media.clone();
    let result = state
        .library()
        .purge(r, p.visibility(), state.now())
        .await?;
    audit_deletion(
        &state,
        "media_purged",
        &p,
        recent.client.ip,
        &requested,
        &result,
        true,
    )
    .await;
    Ok(Json(result))
}

/// Serves a derivative file; `immutable` when the client's `v` matches `edits_rev`.
/// `unedited`: rendered without the saved edits (`?edits=none`).
#[allow(clippy::too_many_arguments)]
async fn serve_derivative(
    state: &AppState,
    headers: &HeaderMap,
    id: MediaId,
    kind: DerivativeKind,
    v: Option<u32>,
    unedited: bool,
    vis: Visibility,
) -> ApiResult<Response> {
    let (d, rev) = state.library().derive_with(id, kind, unedited, vis).await?;
    let file = open_derivative(&d).await?;
    serve_file(
        headers,
        file,
        FileResponse {
            content_type: d.content_type,
            etag: d.etag,
            disposition: None,
            cache_control: if v == Some(rev) {
                IMMUTABLE_CACHE
            } else {
                PRIVATE_CACHE
            },
        },
    )
    .await
}

async fn thumb(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath((id, size)): ApiPath<(MediaId, u32)>,
    ApiQuery(q): ApiQuery<DerivativeQuery>,
) -> ApiResult<Response> {
    if !THUMB_SIZES.contains(&size) {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            format!("thumbnail size must be one of {THUMB_SIZES:?}"),
        )
        .with_details(serde_json::json!({ "field": "size" })));
    }
    let unedited = q.edits == Some(PreviewEdits::None);
    serve_derivative(
        &state,
        &headers,
        id,
        DerivativeKind::Thumbnail(size),
        q.v,
        unedited,
        p.visibility(),
    )
    .await
}

async fn preview(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<MediaId>,
    ApiQuery(q): ApiQuery<DerivativeQuery>,
) -> ApiResult<Response> {
    let webp = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| v.contains("image/webp"));
    let unedited = q.edits == Some(PreviewEdits::None);
    serve_derivative(
        &state,
        &headers,
        id,
        DerivativeKind::Preview { webp },
        q.v,
        unedited,
        p.visibility(),
    )
    .await
}

async fn stream(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<Response> {
    serve_derivative(
        &state,
        &headers,
        id,
        DerivativeKind::Stream,
        None,
        false,
        p.visibility(),
    )
    .await
}

async fn attached_file(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath((id, file_id)): ApiPath<(MediaId, MediaFileId)>,
) -> ApiResult<Response> {
    let (_, f) = state
        .library()
        .attached_file(id, file_id, p.visibility())
        .await?;
    serve_stored(&state, &headers, f, "inline").await
}

fn stored_etag(f: &StoredFile, meta: &std::fs::Metadata) -> String {
    match f.sha256 {
        Some(h) => format!("\"sha256-{h}\""),
        None => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            format!("\"{}-{mtime}\"", meta.len())
        }
    }
}

async fn serve_stored(
    state: &AppState,
    headers: &HeaderMap,
    f: StoredFile,
    disposition: &str,
) -> ApiResult<Response> {
    let file = state.library().open(&f).await?;
    let meta = file.metadata().map_err(ApiError::internal)?;
    serve_file(
        headers,
        file,
        FileResponse {
            content_type: content_type(f.format, &f.file_name).to_owned(),
            etag: Some(stored_etag(&f, &meta)),
            disposition: Some(content_disposition(disposition, &f.file_name)),
            cache_control: PRIVATE_CACHE,
        },
    )
    .await
}

async fn original(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<MediaId>,
) -> ApiResult<Response> {
    let f = state.library().master(id, p.visibility()).await?;
    serve_stored(&state, &headers, f, "inline").await
}

async fn download(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<MediaId>,
    ApiQuery(q): ApiQuery<DownloadQuery>,
) -> ApiResult<Response> {
    let lib = state.library();
    let vis = p.visibility();
    match q.variant.unwrap_or(DownloadVariant::Original) {
        DownloadVariant::Original => {
            let f = lib.master(id, vis).await?;
            serve_stored(&state, &headers, f, "attachment").await
        }
        DownloadVariant::Current => match lib.current(id, vis).await? {
            CurrentFile::Stored(f) => serve_stored(&state, &headers, f, "attachment").await,
            CurrentFile::Render { source, .. } => {
                let (d, _) = lib.derive(id, DerivativeKind::FULL, vis).await?;
                let file = open_derivative(&d).await?;
                let (stem, _) = split_name(&source.file_name);
                serve_file(
                    &headers,
                    file,
                    FileResponse {
                        content_type: d.content_type,
                        etag: d.etag,
                        disposition: Some(content_disposition(
                            "attachment",
                            &format!("{stem}.jpg"),
                        )),
                        cache_control: PRIVATE_CACHE,
                    },
                )
                .await
            }
        },
    }
}

/// Largest export size bound (pixels per side; the JPEG limit).
const MAX_EXPORT_BOUND: u32 = 65_535;

fn validate_export(r: &ExportRequest) -> ApiResult<()> {
    if r.media.is_empty() {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            "media: select at least one item",
        )
        .with_details(serde_json::json!({ "field": "media" })));
    }
    if r.options.quality.is_some_and(|q| !(1..=100).contains(&q)) {
        return Err(
            ApiError::new(ErrorCode::ValidationFailed, "options.quality: 1…100")
                .with_details(serde_json::json!({ "field": "options.quality" })),
        );
    }
    let bounds = [
        ("max_dimension", r.options.max_dimension),
        ("max_width", r.options.max_width),
        ("max_height", r.options.max_height),
    ];
    for (name, bound) in bounds {
        if bound.is_some_and(|b| !(1..=MAX_EXPORT_BOUND).contains(&b)) {
            return Err(ApiError::new(
                ErrorCode::ValidationFailed,
                format!("options.{name}: 1…{MAX_EXPORT_BOUND}"),
            )
            .with_details(serde_json::json!({ "field": format!("options.{name}") })));
        }
    }
    if r.media.len() > gallery_types::api::common::MAX_SELECTION {
        return Err(ApiError::new(
            ErrorCode::ValidationFailed,
            format!(
                "media: at most {} items per request",
                gallery_types::api::common::MAX_SELECTION
            ),
        )
        .with_details(serde_json::json!({ "field": "media" })));
    }
    Ok(())
}

async fn export(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiJson(r): ApiJson<ExportRequest>,
) -> ApiResult<Response> {
    validate_export(&r)?;
    zip_response(&state, r, p.visibility()).await
}

/// Resolves the members of an export and streams them as a ZIP, with the visibility of
/// the caller streaming it (for a ticket: whoever redeems it).
async fn zip_response(state: &AppState, r: ExportRequest, vis: Visibility) -> ApiResult<Response> {
    let lib = state.library();
    let entries = lib.export_entries(r.media, r.options, vis).await?;
    let stream = lib.export_stream(entries).inspect_err(|e| {
        tracing::warn!(error = %e, "export stream aborted");
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/zip"),
        )
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"gallery-export.zip\""),
        )
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        )
        .body(Body::from_stream(stream))
        .map_err(ApiError::internal)
}

/// The caller a ticket is bound to: its browser session, device, or (dev stub) user.
fn ticket_owner(p: &Principal, session: Option<&SessionContext>) -> TicketOwner {
    TicketOwner {
        user: p.user_id,
        session: session.map(|s| s.id),
        device: p.device.as_ref().map(|d| d.id),
    }
}

async fn create_export_ticket(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    session: Option<axum::Extension<SessionContext>>,
    ApiJson(r): ApiJson<ExportRequest>,
) -> ApiResult<(StatusCode, Json<ExportTicketResponse>)> {
    validate_export(&r)?;
    let owner = ticket_owner(&p, session.as_deref());
    let (ticket, expires_at) =
        state
            .exports()
            .issue(owner, r, state.now())
            .map_err(|e| match e {
                TicketError::TooMany => ApiError::new(
                    ErrorCode::ServiceUnavailable,
                    "too many exports are pending; try again in a minute",
                )
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("60")),
                TicketError::Random => ApiError::internal(e),
            })?;
    let url = format!("{}/export/tickets/{ticket}", gallery_types::api::API_PREFIX);
    Ok((
        StatusCode::CREATED,
        Json(ExportTicketResponse {
            ticket,
            url,
            expires_at,
        }),
    ))
}

async fn redeem_export_ticket(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    session: Option<axum::Extension<SessionContext>>,
    ApiPath(ticket): ApiPath<String>,
) -> ApiResult<Response> {
    let owner = ticket_owner(&p, session.as_deref());
    let r = state
        .exports()
        .redeem(&ticket, owner, state.now())
        .ok_or_else(|| ApiError::new(ErrorCode::NotFound, "unknown or expired export ticket"))?;
    zip_response(&state, r, p.visibility()).await
}

async fn duplicates(
    State(state): State<AppState>,
    p: RequireRole<Viewer>,
    ApiQuery(q): ApiQuery<PageQuery>,
) -> ApiResult<Json<Page<DuplicateGroup>>> {
    // Groups carry up to `duplicates::MAX_GROUP` items each.
    let limit = effective_limit(q.limit).min(100);
    Ok(Json(
        state
            .library()
            .list_duplicates(limit, q.cursor, p.visibility())
            .await?,
    ))
}
