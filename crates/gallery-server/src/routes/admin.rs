//! `/admin/jobs`, `/admin/status`. User administration and the audit log are in
//! [`super::admin_users`].

use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_types::api::ErrorCode;
use gallery_types::api::admin::*;
use gallery_types::{JobId, Timestamp};

use crate::auth::{RequireRole, roles::Admin};
use crate::error::{ApiError, ApiResult};
use crate::extract::{ApiPath, ApiQuery};
use crate::jobs_admin::{self, ListError};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/jobs", get(jobs))
        .route("/admin/jobs/{id}/retry", post(retry_job))
        .route("/admin/jobs/{id}/cancel", post(cancel_job))
        .route("/admin/reconcile", post(reconcile))
        .route("/admin/import-report", get(import_report))
        .route("/admin/status", get(status))
}

/// Applies a guarded state change to job `id` and returns the row: `404` for an
/// unknown job, `409` when it is not in a state the change applies to.
async fn change_job(
    state: &AppState,
    id: JobId,
    change: fn(
        &gallery_db::rusqlite::Connection,
        JobId,
        Timestamp,
    ) -> gallery_db::rusqlite::Result<bool>,
    refused: &'static str,
) -> ApiResult<JobInfo> {
    let now = state.now();
    let (changed, row) = state
        .db()
        .write(move |tx| -> gallery_db::Result<(bool, Option<JobInfo>)> {
            let changed = change(tx, id, now)?;
            Ok((changed, jobs_admin::get(tx, id)?))
        })
        .await?;
    let row = row.ok_or_else(|| ApiError::new(ErrorCode::NotFound, "job not found"))?;
    if !changed {
        return Err(ApiError::new(
            ErrorCode::Conflict,
            format!("{refused} (the job is {})", row.state),
        ));
    }
    state.db().notify_jobs();
    Ok(row)
}

async fn retry_job(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
    ApiPath(id): ApiPath<JobId>,
) -> ApiResult<Json<JobInfo>> {
    Ok(Json(
        change_job(
            &state,
            id,
            jobs_admin::retry_one,
            "only failed or cancelled jobs can be retried",
        )
        .await?,
    ))
}

async fn cancel_job(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
    ApiPath(id): ApiPath<JobId>,
) -> ApiResult<Json<JobInfo>> {
    Ok(Json(
        change_job(
            &state,
            id,
            jobs_admin::cancel,
            "only queued jobs can be cancelled",
        )
        .await?,
    ))
}

async fn reconcile(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
) -> ApiResult<Json<ReconcileResponse>> {
    let now = state.now();
    let job = state
        .db()
        .write(move |tx| -> gallery_db::Result<Option<JobInfo>> {
            let id = gallery_library::ingest::jobs::request_reconcile(tx, now)?;
            Ok(jobs_admin::get(tx, id)?)
        })
        .await?
        .ok_or_else(|| ApiError::internal("the reconcile job vanished"))?;
    state.db().notify_jobs();
    Ok(Json(ReconcileResponse { job }))
}

async fn import_report(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
) -> ApiResult<Json<ImportReportResponse>> {
    let report = state
        .db()
        .read(|tx| crate::shotwell_cli::stored_report(tx))
        .await?
        .ok_or_else(|| {
            ApiError::new(
                ErrorCode::NotFound,
                "no Shotwell import has been run on this library",
            )
        })?;
    Ok(Json(report))
}

async fn jobs(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
    ApiQuery(q): ApiQuery<JobsQuery>,
) -> ApiResult<Json<JobsResponse>> {
    let r = state
        .db()
        .read(move |tx| jobs_admin::list(tx, &q))
        .await
        .map_err(|e| match e {
            ListError::Cursor => ApiError::new(
                ErrorCode::InvalidCursor,
                "the cursor was not issued for this query",
            ),
            ListError::Db(e) => ApiError::from(e),
        })?;
    Ok(Json(r))
}

/// Counts of the library behind `/admin/status`.
struct Counts {
    media: u64,
    offline: u64,
    trash: u64,
    staging: u64,
    schema: Vec<SchemaVersion>,
}

async fn status(
    State(state): State<AppState>,
    _p: RequireRole<Admin>,
) -> ApiResult<Json<ServerStatus>> {
    let stats = state.db().stats().await?;
    let counts = state
        .db()
        .read(|tx| -> gallery_db::Result<Counts> {
            let (media, offline, trash): (i64, i64, i64) = tx.query_row(
                "SELECT count(*), coalesce(sum(offline), 0), count(trashed_at) FROM media",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let staging: i64 = tx.query_row(
                "SELECT coalesce(sum(received), 0) FROM uploads WHERE state IN ('receiving', 'received')",
                [],
                |r| r.get(0),
            )?;
            let schema = gallery_db::migrate::applied_versions(tx)?
                .into_iter()
                .map(|(namespace, version)| SchemaVersion { namespace, version })
                .collect();
            let u = |v: i64| u64::try_from(v).unwrap_or(0);
            Ok(Counts {
                media: u(media),
                offline: u(offline),
                trash: u(trash),
                staging: u(staging),
                schema,
            })
        })
        .await?;
    let root = state.config().library.roots.first().cloned();
    let free = match root {
        Some(r) => tokio::task::spawn_blocking(move || {
            gallery_library::ingest::space::free_bytes(&r).unwrap_or(0)
        })
        .await
        .unwrap_or(0),
        None => 0,
    };
    Ok(Json(ServerStatus {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        uptime_s: state.uptime_secs(),
        db_size_bytes: stats.db_size_bytes,
        wal_size_bytes: stats.wal_size_bytes,
        schema: counts.schema,
        media_count: counts.media,
        offline_count: counts.offline,
        trash_count: counts.trash,
        library_free_bytes: free,
        staging_bytes: counts.staging,
        last_backup_at: stats.last_backup.map(|b| b.at),
        jobs_queued: stats.jobs_queued,
        faces: if state.config().faces.enabled {
            Some(state.faces().status().await?)
        } else {
            None
        },
    }))
}
