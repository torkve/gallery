//! `/auth/*` — first-run setup, invitations, login, logout (DESIGN.md §9.1, §10).

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};

use gallery_auth::{LoginOutcome, PasswordLogin};
use gallery_types::api::auth::*;

use crate::auth::{
    Client, MaybePrincipal, browser_session_cookie, clear_session_cookie, set_session_cookie,
};
use crate::error::ApiResult;
use crate::extract::ApiJson;
use crate::state::AppState;

/// Routes of this feature.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/auth/state", get(state))
        .route("/auth/setup/begin", post(setup_begin))
        .route("/auth/setup", post(setup_finish))
        .route("/auth/passkey/login/begin", post(passkey_begin))
        .route("/auth/passkey/login/finish", post(passkey_finish))
        .route("/auth/password/login", post(password_login))
        .route("/auth/totp/verify", post(totp_verify))
        .route("/auth/logout", post(logout))
}

/// `logged_in` with the session cookie.
fn logged_in(outcome: LoginOutcome) -> ApiResult<Response> {
    let cookie = set_session_cookie(&outcome.session_token, outcome.max_age)?;
    let mut r = Json(LoginResult::LoggedIn { user: outcome.user }).into_response();
    r.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(r)
}

async fn state(
    axum::extract::State(app): axum::extract::State<AppState>,
    MaybePrincipal(p): MaybePrincipal,
) -> ApiResult<Json<AuthStateResponse>> {
    let service = app.auth().service();
    let setup_required = service.setup_required().await?;
    let user = match p {
        None => None,
        Some(p) => match service.user(p.user_id).await? {
            Some(u) => Some(u.info()),
            // Dev-stub principals have no user row.
            None if app.auth().is_dev_stub() => Some(UserInfo {
                id: p.user_id,
                username: "dev".into(),
                display_name: "Developer".into(),
                role: p.role,
            }),
            None => None,
        },
    };
    Ok(Json(AuthStateResponse {
        setup_required,
        user,
        methods: vec![LoginMethod::Passkey, LoginMethod::Password],
    }))
}

async fn setup_begin(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    ApiJson(req): ApiJson<SetupBeginRequest>,
) -> ApiResult<Json<SetupBeginResponse>> {
    Ok(Json(app.auth().service().setup_begin(req, &client).await?))
}

async fn setup_finish(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    ApiJson(req): ApiJson<SetupFinishRequest>,
) -> ApiResult<Response> {
    let outcome = app
        .auth()
        .service()
        .setup_finish(&req.setup_token, &req.ceremony_id, req.proof, &client)
        .await?;
    logged_in(outcome)
}

async fn passkey_begin(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    ApiJson(req): ApiJson<PasskeyLoginBeginRequest>,
) -> ApiResult<Json<CeremonyResponse>> {
    Ok(Json(
        app.auth()
            .service()
            .passkey_login_begin(req.login_ticket.as_deref(), &client)
            .await?,
    ))
}

async fn passkey_finish(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    headers: HeaderMap,
    ApiJson(req): ApiJson<CeremonyFinishRequest>,
) -> ApiResult<Response> {
    let existing = browser_session_cookie(&headers);
    let outcome = app
        .auth()
        .service()
        .passkey_login_finish(
            &req.ceremony_id,
            &req.credential,
            existing.as_deref(),
            &client,
        )
        .await?;
    logged_in(outcome)
}

async fn password_login(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    headers: HeaderMap,
    ApiJson(req): ApiJson<PasswordLoginRequest>,
) -> ApiResult<Response> {
    let existing = browser_session_cookie(&headers);
    let outcome = app
        .auth()
        .service()
        .password_login(&req.username, &req.password, existing.as_deref(), &client)
        .await?;
    match outcome {
        PasswordLogin::SecondFactor(result) => Ok(Json(result).into_response()),
        // Only with `auth.allow_password_only`, for an account without a second factor.
        PasswordLogin::LoggedIn(outcome) => logged_in(*outcome),
    }
}

async fn totp_verify(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    headers: HeaderMap,
    ApiJson(req): ApiJson<TotpVerifyRequest>,
) -> ApiResult<Response> {
    let existing = browser_session_cookie(&headers);
    let outcome = app
        .auth()
        .service()
        .verify_code(
            &req.login_ticket,
            &req.code,
            req.method,
            existing.as_deref(),
            &client,
        )
        .await?;
    logged_in(outcome)
}

/// `POST /auth/logout`: revokes the cookie's session — even one that already expired —
/// and always clears the cookie and the site data (`Clear-Site-Data: "cache",
/// "storage"`), so the browser drops cached private images on every logout path.
/// A request carrying device credentials is never cookie-authenticated ("one
/// credential per request"), so it is `401 unauthenticated` and changes nothing.
async fn logout(
    axum::extract::State(app): axum::extract::State<AppState>,
    Client(client): Client,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if crate::auth::has_device_credential(&headers) {
        return Err(crate::error::ApiError::unauthenticated());
    }
    if let Some(token) = browser_session_cookie(&headers) {
        app.auth().service().logout_cookie(&token, &client).await?;
    }
    let mut r = StatusCode::NO_CONTENT.into_response();
    let h = r.headers_mut();
    h.insert(header::SET_COOKIE, clear_session_cookie());
    h.insert(
        HeaderName::from_static("clear-site-data"),
        HeaderValue::from_static("\"cache\", \"storage\""),
    );
    Ok(r)
}
