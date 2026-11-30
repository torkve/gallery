//! `/account/*` — the caller's own security settings (DESIGN.md §9.1). Routes marked
//! `recent_auth` in the catalogue take [`RecentAuth`].

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};

use gallery_types::api::Page;
use gallery_types::api::account::*;
use gallery_types::api::auth::{CeremonyFinishRequest, CeremonyResponse};
use gallery_types::{DeviceId, PasskeyId, SessionId};

use crate::auth::{RecentAuth, SessionCaller, set_session_cookie};
use crate::error::ApiResult;
use crate::extract::{ApiJson, ApiPath};
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/account", get(get_account).patch(update_account))
        .route(
            "/account/passkeys",
            get(list_passkeys).post(register_passkey_finish),
        )
        .route("/account/passkeys/begin", post(register_passkey_begin))
        .route("/account/passkeys/{id}", delete(delete_passkey))
        .route("/account/totp/begin", post(totp_begin))
        .route("/account/totp/confirm", post(totp_confirm))
        .route("/account/totp", delete(totp_delete))
        .route("/account/recovery-codes", post(recovery_codes))
        .route("/account/sessions", get(list_sessions))
        .route("/account/sessions/{id}", delete(delete_session))
        .route("/account/devices", get(list_devices))
        .route("/account/devices/{id}", delete(delete_device))
        .route("/account/devices/pairing", post(create_pairing))
}

async fn get_account(
    State(app): State<AppState>,
    c: SessionCaller,
) -> ApiResult<Json<AccountResponse>> {
    Ok(Json(app.auth().service().account(c.user_id()).await?))
}

async fn update_account(
    State(app): State<AppState>,
    c: SessionCaller,
    ApiJson(r): ApiJson<UpdateAccountRequest>,
) -> ApiResult<Response> {
    let recent = c.is_recent(&app);
    let session = c.session.map(|s| s.id);
    let update = app
        .auth()
        .service()
        .update_account(c.user_id(), session, r, recent, &c.client)
        .await?;
    let mut resp = Json(update.account).into_response();
    // A password change rotates the calling session's id (DESIGN.md §10).
    if let Some((token, max_age)) = update.rotated_session {
        resp.headers_mut()
            .insert(header::SET_COOKIE, set_session_cookie(&token, max_age)?);
    }
    Ok(resp)
}

async fn list_passkeys(
    State(app): State<AppState>,
    c: SessionCaller,
) -> ApiResult<Json<Page<PasskeyInfo>>> {
    Ok(Json(Page::complete(
        app.auth().service().list_passkeys(c.user_id()).await?,
    )))
}

async fn register_passkey_begin(
    State(app): State<AppState>,
    c: RecentAuth,
    ApiJson(r): ApiJson<PasskeyRegisterBeginRequest>,
) -> ApiResult<Json<CeremonyResponse>> {
    Ok(Json(
        app.auth()
            .service()
            .passkey_register_begin(c.user_id(), &r.name)
            .await?,
    ))
}

async fn register_passkey_finish(
    State(app): State<AppState>,
    c: RecentAuth,
    ApiJson(r): ApiJson<CeremonyFinishRequest>,
) -> ApiResult<(StatusCode, Json<PasskeyInfo>)> {
    let info = app
        .auth()
        .service()
        .passkey_register_finish(c.user_id(), &r.ceremony_id, &r.credential, &c.client)
        .await?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn delete_passkey(
    State(app): State<AppState>,
    c: RecentAuth,
    ApiPath(id): ApiPath<PasskeyId>,
) -> ApiResult<StatusCode> {
    app.auth()
        .service()
        .delete_passkey(c.user_id(), id, &c.client)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn totp_begin(
    State(app): State<AppState>,
    c: RecentAuth,
) -> ApiResult<Json<TotpBeginResponse>> {
    Ok(Json(app.auth().service().totp_begin(c.user_id()).await?))
}

async fn totp_confirm(
    State(app): State<AppState>,
    c: RecentAuth,
    ApiJson(r): ApiJson<TotpConfirmRequest>,
) -> ApiResult<StatusCode> {
    app.auth()
        .service()
        .totp_confirm(c.user_id(), &r.ceremony_id, &r.code, &c.client)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn totp_delete(State(app): State<AppState>, c: RecentAuth) -> ApiResult<StatusCode> {
    app.auth()
        .service()
        .totp_delete(c.user_id(), &c.client)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn recovery_codes(
    State(app): State<AppState>,
    c: RecentAuth,
) -> ApiResult<Json<RecoveryCodesResponse>> {
    let codes = app
        .auth()
        .service()
        .regenerate_recovery_codes(c.user_id(), &c.client)
        .await?;
    Ok(Json(RecoveryCodesResponse { codes }))
}

async fn list_sessions(
    State(app): State<AppState>,
    c: SessionCaller,
) -> ApiResult<Json<Page<SessionInfo>>> {
    let current = c.session.map(|s| s.id);
    Ok(Json(Page::complete(
        app.auth()
            .service()
            .list_sessions(c.user_id(), current)
            .await?,
    )))
}

async fn delete_session(
    State(app): State<AppState>,
    c: SessionCaller,
    ApiPath(id): ApiPath<SessionId>,
) -> ApiResult<StatusCode> {
    app.auth()
        .service()
        .revoke_session(c.user_id(), id, &c.client)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_devices(
    State(app): State<AppState>,
    c: SessionCaller,
) -> ApiResult<Json<Page<DeviceInfo>>> {
    Ok(Json(Page::complete(
        app.auth().service().list_devices(c.user_id()).await?,
    )))
}

async fn delete_device(
    State(app): State<AppState>,
    c: SessionCaller,
    ApiPath(id): ApiPath<DeviceId>,
) -> ApiResult<StatusCode> {
    // The revocation and the device's cleanup (reference faces, person links, upload
    // tokens) are one transaction; only the caller's own device can be revoked.
    crate::phone_people::revoke_and_forget(&app, Some(c.user_id()), id, &c.client).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn create_pairing(
    State(app): State<AppState>,
    c: RecentAuth,
    ApiJson(mut r): ApiJson<CreatePairingRequest>,
) -> ApiResult<(StatusCode, Json<PairingResponse>)> {
    // Phase 7: `sync.people_scope_by_default` adds the narrow `people` scope to the
    // default set (only when the request names no scopes).
    if r.scopes.is_none() && app.config().sync.people_scope_by_default {
        let mut s = gallery_types::auth::default_device_scopes();
        s.insert(gallery_types::DeviceScope::People);
        r.scopes = Some(s);
    }
    let p = app
        .auth()
        .service()
        .create_pairing(c.user_id(), r, &c.client)
        .await?;
    Ok((StatusCode::CREATED, Json(p)))
}
