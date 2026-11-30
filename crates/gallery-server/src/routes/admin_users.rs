//! `/admin/users*` and `/admin/audit` — user administration and the audit log (admin
//! role; changes need a recent re-authentication).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};

use gallery_types::UserId;
use gallery_types::api::admin::*;
use gallery_types::api::{Page, PageQuery};

use crate::auth::{RecentAuth, RequireRole, roles::Admin};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath, ApiQuery};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/admin/users", get(list_users).post(create_user))
        .route(
            "/admin/users/{id}",
            get(get_user).patch(update_user).delete(delete_user),
        )
        .route("/admin/audit", get(audit))
}

async fn list_users(
    State(app): State<AppState>,
    _p: RequireRole<Admin>,
    ApiQuery(q): ApiQuery<PageQuery>,
) -> ApiResult<Json<Page<AdminUser>>> {
    Ok(Json(app.auth().service().admin_list_users(q).await?))
}

async fn create_user(
    State(app): State<AppState>,
    p: RequireRole<Admin>,
    c: RecentAuth,
    ApiJson(r): ApiJson<CreateUserRequest>,
) -> ApiResult<(StatusCode, Json<CreateUserResponse>)> {
    let resp = app
        .auth()
        .service()
        .admin_create_user(p.user_id, r, &c.client)
        .await?;
    Ok((StatusCode::CREATED, Json(resp)))
}

async fn get_user(
    State(app): State<AppState>,
    _p: RequireRole<Admin>,
    ApiPath(id): ApiPath<UserId>,
) -> ApiResult<Json<AdminUser>> {
    Ok(Json(app.auth().service().admin_get_user(id).await?))
}

async fn update_user(
    State(app): State<AppState>,
    p: RequireRole<Admin>,
    c: RecentAuth,
    ApiPath(id): ApiPath<UserId>,
    ApiJson(r): ApiJson<UpdateUserRequest>,
) -> ApiResult<Json<AdminUser>> {
    Ok(Json(
        app.auth()
            .service()
            .admin_update_user(p.user_id, id, r, &c.client)
            .await?,
    ))
}

async fn delete_user(
    State(app): State<AppState>,
    p: RequireRole<Admin>,
    c: RecentAuth,
    ApiPath(id): ApiPath<UserId>,
) -> ApiResult<StatusCode> {
    app.auth()
        .service()
        .admin_delete_user(p.user_id, id, &c.client)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn audit(
    State(app): State<AppState>,
    _p: RequireRole<Admin>,
    ApiQuery(q): ApiQuery<AuditQuery>,
) -> ApiResult<Json<Page<AuditEntry>>> {
    Ok(Json(app.auth().service().admin_audit(q).await?))
}
