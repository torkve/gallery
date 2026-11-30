//! `/devices/*` — pairing and DPoP-bound tokens (`docs/PROTOCOL.md` §3–4).

use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{delete, post};
use axum::{Json, Router};

use gallery_types::api::Empty;
use gallery_types::api::devices::*;

use crate::auth::{Client, DeviceProof, RequireDevice};
use crate::error::ApiResult;
use crate::extract::ApiJson;
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/devices/pair", post(pair))
        .route("/devices/token", post(token))
        .route("/devices/self", delete(revoke_self))
}

/// `DELETE /devices/self` (amendment 8): the device revokes itself ("unpair" in the
/// app). Audited like a revocation from the browser; its reference faces and open
/// upload tokens go with it.
async fn revoke_self(
    State(app): State<AppState>,
    caller: RequireDevice,
    Client(client): Client,
) -> ApiResult<StatusCode> {
    // The revocation and the cleanup are one transaction: a failure leaves the device
    // paired, so the call can simply be repeated.
    crate::phone_people::revoke_and_forget(
        &app,
        Some(caller.principal.user_id),
        caller.device,
        &client,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn pair(
    State(app): State<AppState>,
    proof: DeviceProof,
    ApiJson(r): ApiJson<PairDeviceRequest>,
) -> ApiResult<(StatusCode, Json<PairDeviceResponse>)> {
    let resp = app
        .auth()
        .service()
        .pair_device(&proof.verified, r, &proof.client)
        .await?;
    Ok((StatusCode::CREATED, Json(resp)))
}

async fn token(
    State(app): State<AppState>,
    proof: DeviceProof,
    ApiJson(_r): ApiJson<Empty>,
) -> ApiResult<Json<DeviceTokenResponse>> {
    Ok(Json(
        app.auth().service().device_token(&proof.verified).await?,
    ))
}
