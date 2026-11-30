//! Request authentication and the authorisation extractors (DESIGN.md §3.1, §10).
//!
//! Handlers declare who may call them through their first extractor:
//!
//! | Extractor | Passes when |
//! |---|---|
//! | [`RequireRole<R>`] | [`Principal::allows_role`]`(R::ROLE)` |
//! | [`RequireScope<S>`] | [`Principal::allows_scope`]`(S::SCOPE)` |
//! | [`RequireSession`] | a browser session (no device token) |
//! | [`SessionCaller`] | a browser session; carries the session row when there is one |
//! | [`RecentAuth`] | a browser session that re-authenticated within `auth.reauth_minutes` |
//! | [`MaybePrincipal`] | always (public routes that adapt to the caller) |
//! | [`UploadTokenAuth`] | an `Upload-Token` header is present (the handler verifies it) |
//! | [`DeviceProof`] | a valid DPoP proof of the device key (no access token) |
//!
//! Failures map to `unauthenticated` (401), `forbidden` / `scope_missing` /
//! `reauth_required` (403), and for device credentials to the RFC 9449 codes with
//! `WWW-Authenticate: DPoP …`.
//!
//! **One credential per request.** A request with an `Authorization` header is
//! authenticated by it alone (`DPoP <token>` plus the `DPoP` proof; other schemes are
//! anonymous); a request with a `DPoP` or `Upload-Token` header but no `Authorization`
//! is anonymous to the principal resolver. Only requests without any of these headers
//! are authenticated by the `__Host-gallery` session cookie. This is what lets the
//! CSRF guard ([`csrf_guard`]) exempt requests carrying those headers.
//!
//! The **dev stub** authenticator (`[dev] insecure_stub_auth = true`, debug builds
//! only, refuses requests carrying proxy forwarding headers) replaces all of this with
//! the `X-Gallery-Dev-Principal` header; its principals always pass the
//! re-authentication check.

use std::marker::PhantomData;
use std::net::IpAddr;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::connect_info::{ConnectInfo, Connected};
use axum::extract::{FromRequestParts, OriginalUri, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::serve::IncomingStream;

use gallery_auth::{AuthError, AuthService, ClientInfo};
use gallery_types::api::ErrorCode;
use gallery_types::api::uploads::UPLOAD_TOKEN_HEADER;
use gallery_types::{DevicePrincipal, DeviceScope, Principal, Role, SessionId, Timestamp, UserId};

use crate::config::{Config, TlsConfig};
use crate::error::ApiError;
use crate::state::AppState;

/// Header understood by the dev stub: `anonymous`, `viewer`, `editor`, `admin`, or
/// `device:<scope>[,<scope>…][@<role>]` (role defaults to `editor`).
pub const DEV_PRINCIPAL_HEADER: &str = "x-gallery-dev-principal";

/// Header carrying the DPoP proof JWT (RFC 9449).
pub const DPOP_HEADER: &str = "dpop";

/// Response header with the server's current DPoP nonce.
pub const DPOP_NONCE_HEADER: &str = "dpop-nonce";

/// Session cookie name.
pub const SESSION_COOKIE: &str = "__Host-gallery";

/// Required value of `X-Requested-With` on browser state changes.
pub const CSRF_HEADER_VALUE: &str = "gallery";

/// Longest accepted `Upload-Token` / `DPoP` header value.
const MAX_CREDENTIAL_LEN: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Sessions and device tokens.
    Real,
    /// Development stub (see [`DEV_PRINCIPAL_HEADER`]).
    DevStub,
}

/// Which peers' `X-Forwarded-For` is honoured (DESIGN.md §10 "Transport": "only for
/// proxies on an explicit list").
#[derive(Debug, Clone, Default)]
pub struct ProxyTrust {
    trusted: Vec<IpAddr>,
    trust_unix: bool,
}

impl ProxyTrust {
    /// From the configuration: only in `tls.mode = "proxy"`, only from the listed
    /// proxy addresses (loopback is not trusted implicitly) and, with
    /// `trust_unix_socket`, from peers of the unix listener. IPv4-mapped IPv6 peers
    /// match their IPv4 entry.
    pub fn from_config(config: &Config) -> ProxyTrust {
        match &config.tls {
            TlsConfig::Files { .. } => ProxyTrust::default(),
            TlsConfig::Proxy {
                trusted_proxies,
                trust_unix_socket,
                ..
            } => ProxyTrust {
                trusted: trusted_proxies.iter().map(|ip| ip.to_canonical()).collect(),
                trust_unix: *trust_unix_socket,
            },
        }
    }

    /// Whether no peer's forwarding headers are trusted (every client then appears
    /// with the proxy's address).
    pub fn trusts_nobody(&self) -> bool {
        self.trusted.is_empty() && !self.trust_unix
    }

    fn trusts(&self, ip: IpAddr) -> bool {
        self.trusted.contains(&ip.to_canonical())
    }
}

/// The transport peer of a connection, recorded as `ConnectInfo<PeerAddr>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerAddr {
    /// TCP (plain or TLS).
    Tcp(std::net::SocketAddr),
    /// Unix domain socket.
    Unix,
}

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        PeerAddr::Tcp(*stream.remote_addr())
    }
}

impl Connected<IncomingStream<'_, tokio::net::UnixListener>> for PeerAddr {
    fn connect_info(_stream: IncomingStream<'_, tokio::net::UnixListener>) -> Self {
        PeerAddr::Unix
    }
}

impl Connected<IncomingStream<'_, crate::tls::TlsListener>> for PeerAddr {
    fn connect_info(stream: IncomingStream<'_, crate::tls::TlsListener>) -> Self {
        PeerAddr::Tcp(*stream.remote_addr())
    }
}

/// The client IP: the peer, or — when the peer is a trusted proxy — the rightmost
/// `X-Forwarded-For` entry that is not itself a trusted proxy.
pub fn client_ip(parts: &Parts, trust: &ProxyTrust) -> Option<IpAddr> {
    let peer = parts.extensions.get::<ConnectInfo<PeerAddr>>().map(|c| c.0);
    let (peer_ip, peer_trusted) = match peer {
        Some(PeerAddr::Tcp(a)) => (Some(a.ip()), trust.trusts(a.ip())),
        Some(PeerAddr::Unix) => (None, trust.trust_unix),
        None => (None, false),
    };
    if !peer_trusted {
        return peer_ip;
    }
    // Entries in order; an unparsable entry (or header value) is `None`.
    let mut hops: Vec<Option<IpAddr>> = Vec::new();
    for v in parts.headers.get_all("x-forwarded-for") {
        match v.to_str() {
            Ok(s) => hops.extend(s.split(',').map(|item| item.trim().parse::<IpAddr>().ok())),
            Err(_) => hops.push(None),
        }
    }
    // Right to left: skip our own proxies; the first other address is the client.
    // Entries left of it were written by the client and are ignored, so garbage there
    // cannot hide the real address. Garbage written by (or right of) a trusted proxy
    // stops the walk at the last trusted hop.
    let mut last_trusted = peer_ip;
    for hop in hops.iter().rev() {
        match hop {
            Some(ip) if trust.trusts(*ip) => last_trusted = Some(*ip),
            Some(ip) => return Some(*ip),
            None => return last_trusted,
        }
    }
    last_trusted
}

/// Resolves the [`Principal`] of a request.
#[derive(Debug, Clone)]
pub struct Authenticator {
    mode: Mode,
    service: Arc<AuthService>,
    proxies: ProxyTrust,
    origin: String,
}

/// The session behind a cookie-authenticated principal.
#[derive(Debug, Clone, Copy)]
pub struct SessionContext {
    /// Session row.
    pub id: SessionId,
    /// Last strong authentication.
    pub reauth_at: Timestamp,
}

/// Principal resolved for a request (or the error), cached in the request extensions:
/// a DPoP proof is single use, so the request must not be verified twice.
#[derive(Debug, Clone)]
struct Resolved(Result<Option<Principal>, ApiError>);

impl Authenticator {
    /// Chooses the backend from the configuration.
    pub fn new(config: &Config, service: Arc<AuthService>) -> Authenticator {
        let mode = if config.dev.insecure_stub_auth {
            tracing::warn!(
                "dev.insecure_stub_auth is ON: every request is authenticated as a stub user"
            );
            Mode::DevStub
        } else {
            Mode::Real
        };
        let proxies = ProxyTrust::from_config(config);
        // Warn when the configured listener can never see a trusted peer: every client
        // would share the proxy's address (or `ip:unknown` on a unix socket).
        let blind = matches!(config.tls, TlsConfig::Proxy { .. })
            && match &config.listen {
                crate::config::Listen::Unix(_) => !proxies.trust_unix,
                crate::config::Listen::Tcp(_) => proxies.trusted.is_empty(),
            };
        if blind {
            tracing::warn!(
                "no trusted proxy can reach this listener: X-Forwarded-For is ignored and \
                 every client appears with the proxy's address (rate limits, audit log, \
                 session list); list the proxy in tls.trusted_proxies (TCP) or set \
                 tls.trust_unix_socket = true (unix listener)"
            );
        }
        Authenticator {
            mode,
            service,
            proxies,
            origin: config.public_origin(),
        }
    }

    /// Whether the dev stub is active.
    pub fn is_dev_stub(&self) -> bool {
        self.mode == Mode::DevStub
    }

    /// The authentication service.
    pub fn service(&self) -> &Arc<AuthService> {
        &self.service
    }

    /// Client facts (IP after proxy processing, `User-Agent`).
    pub fn client(&self, parts: &Parts) -> ClientInfo {
        ClientInfo {
            ip: client_ip(parts, &self.proxies),
            user_agent: parts
                .headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }

    /// The expected DPoP `htu` of this request.
    pub fn htu(&self, parts: &Parts) -> String {
        let path = parts
            .extensions
            .get::<OriginalUri>()
            .map_or_else(|| parts.uri.path().to_owned(), |u| u.0.path().to_owned());
        gallery_auth::dpop::expected_htu(&self.origin, &path)
    }

    /// The principal of the request, `None` when anonymous. Cached per request.
    pub async fn authenticate(&self, parts: &mut Parts) -> Result<Option<Principal>, ApiError> {
        if let Some(Resolved(r)) = parts.extensions.get::<Resolved>() {
            return r.clone();
        }
        let r = match self.mode {
            Mode::DevStub => dev_principal(parts),
            Mode::Real => self.real_principal(parts).await,
        };
        parts.extensions.insert(Resolved(r.clone()));
        r
    }

    async fn real_principal(&self, parts: &mut Parts) -> Result<Option<Principal>, ApiError> {
        if let Some(auth) = parts.headers.get(header::AUTHORIZATION) {
            // The scheme name is case-insensitive (RFC 9110 §11.1).
            let Some(token) = auth
                .to_str()
                .ok()
                .and_then(|s| s.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("DPoP"))
                .map(|(_, token)| token.trim())
                .filter(|t| !t.is_empty())
            else {
                return Ok(None);
            };
            let proof = dpop_header(parts)?;
            let htu = self.htu(parts);
            let principal = self
                .service
                .authenticate_device(token, &proof, parts.method.as_str(), &htu)
                .await?;
            return Ok(Some(principal));
        }
        let Some(token) = browser_session_cookie(&parts.headers) else {
            return Ok(None);
        };
        let Some(s) = self.service.resolve_session(&token).await? else {
            return Ok(None);
        };
        parts.extensions.insert(SessionContext {
            id: s.session_id,
            reauth_at: s.reauth_at,
        });
        Ok(Some(Principal {
            user_id: s.user_id,
            role: s.role,
            device: None,
        }))
    }
}

/// The value of the `__Host-gallery` cookie, if present.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .find(|(k, _)| *k == SESSION_COOKIE)
        .map(|(_, v)| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Whether the request carries a device credential (`Authorization`, `DPoP` or
/// `Upload-Token`). Such requests are never authenticated by the session cookie.
pub fn has_device_credential(headers: &HeaderMap) -> bool {
    headers.contains_key(header::AUTHORIZATION)
        || headers.contains_key(DPOP_HEADER)
        || headers.contains_key(UPLOAD_TOKEN_HEADER)
}

/// The session cookie of a browser request: `None` when the request also carries a
/// device credential (one credential per request, see the module docs).
pub fn browser_session_cookie(headers: &HeaderMap) -> Option<String> {
    if has_device_credential(headers) {
        return None;
    }
    session_cookie(headers)
}

/// `Set-Cookie` for a new session.
pub fn set_session_cookie(token: &str, max_age: Duration) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; Max-Age={}; Path=/; Secure; HttpOnly; SameSite=Lax",
        max_age.as_secs()
    ))
    .map_err(ApiError::internal)
}

/// `Set-Cookie` expiring the session cookie.
pub fn clear_session_cookie() -> HeaderValue {
    HeaderValue::from_static("__Host-gallery=; Max-Age=0; Path=/; Secure; HttpOnly; SameSite=Lax")
}

/// Whether the request carries headers that a reverse proxy adds (`Forwarded`, any
/// `X-Forwarded-*`, `X-Real-IP`).
fn is_proxied(parts: &Parts) -> bool {
    parts.headers.keys().any(|name| {
        let name = name.as_str();
        name == "forwarded" || name == "x-real-ip" || name.starts_with("x-forwarded-")
    })
}

fn dev_principal(parts: &Parts) -> Result<Option<Principal>, ApiError> {
    if is_proxied(parts) {
        return Err(ApiError::forbidden(
            "the dev stub authenticator refuses requests forwarded by a proxy",
        ));
    }
    let Some(value) = parts.headers.get(DEV_PRINCIPAL_HEADER) else {
        return Ok(Some(session(Role::Admin)));
    };
    let value = value
        .to_str()
        .map_err(|_| ApiError::bad_request("invalid dev principal header"))?
        .trim();
    parse_dev_principal(value)
        .map_err(|e| ApiError::bad_request(format!("invalid dev principal {value:?}: {e}")))
}

fn session(role: Role) -> Principal {
    Principal {
        user_id: UserId(1),
        role,
        device: None,
    }
}

fn parse_dev_principal(value: &str) -> Result<Option<Principal>, String> {
    if value == "anonymous" {
        return Ok(None);
    }
    if let Some(rest) = value.strip_prefix("device:") {
        let (scopes, role) = match rest.split_once('@') {
            Some((s, r)) => (s, r.parse::<Role>().map_err(|e| e.to_string())?),
            None => (rest, Role::Editor),
        };
        let scopes = scopes
            .split(',')
            .filter(|s| !s.is_empty())
            .map(|s| s.trim().parse::<DeviceScope>().map_err(|e| e.to_string()))
            .collect::<Result<_, _>>()?;
        return Ok(Some(Principal {
            user_id: UserId(1),
            role,
            device: Some(DevicePrincipal {
                id: gallery_types::DeviceId(1),
                scopes,
            }),
        }));
    }
    value
        .parse::<Role>()
        .map(|r| Some(session(r)))
        .map_err(|e| e.to_string())
}

async fn require_principal(parts: &mut Parts, state: &AppState) -> Result<Principal, ApiError> {
    state
        .auth()
        .authenticate(parts)
        .await?
        .ok_or_else(ApiError::unauthenticated)
}

/// A role a route requires.
pub trait RoleMarker: Send + Sync + 'static {
    /// The minimum role.
    const ROLE: Role;
}

/// A device scope a route requires.
pub trait ScopeMarker: Send + Sync + 'static {
    /// The scope.
    const SCOPE: DeviceScope;
}

/// Role markers for [`RequireRole`].
pub mod roles {
    use super::RoleMarker;
    use gallery_types::Role;

    /// Any user.
    #[derive(Debug)]
    pub struct Viewer;
    /// Editors and admins.
    #[derive(Debug)]
    pub struct Editor;
    /// Admins.
    #[derive(Debug)]
    pub struct Admin;

    impl RoleMarker for Viewer {
        const ROLE: Role = Role::Viewer;
    }
    impl RoleMarker for Editor {
        const ROLE: Role = Role::Editor;
    }
    impl RoleMarker for Admin {
        const ROLE: Role = Role::Admin;
    }
}

/// Scope markers for [`RequireScope`].
pub mod scopes {
    use super::ScopeMarker;
    use gallery_types::DeviceScope;

    /// `upload`.
    #[derive(Debug)]
    pub struct Upload;
    /// `sync`.
    #[derive(Debug)]
    pub struct Sync;

    impl ScopeMarker for Upload {
        const SCOPE: DeviceScope = DeviceScope::Upload;
    }
    impl ScopeMarker for Sync {
        const SCOPE: DeviceScope = DeviceScope::Sync;
    }

    /// `people`.
    #[derive(Debug)]
    pub struct People;

    impl ScopeMarker for People {
        const SCOPE: DeviceScope = DeviceScope::People;
    }
}

/// Extractor: the caller has at least role `R` (device tokens need the `library`
/// scope).
#[derive(Debug)]
pub struct RequireRole<R: RoleMarker> {
    /// The authenticated principal.
    pub principal: Principal,
    _role: PhantomData<fn() -> R>,
}

impl<R: RoleMarker> Deref for RequireRole<R> {
    type Target = Principal;

    fn deref(&self) -> &Principal {
        &self.principal
    }
}

impl<R: RoleMarker> FromRequestParts<AppState> for RequireRole<R> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let principal = require_principal(parts, state).await?;
        if principal.allows_role(R::ROLE) {
            return Ok(RequireRole {
                principal,
                _role: PhantomData,
            });
        }
        if principal.device.is_some() && principal.role >= R::ROLE {
            Err(ApiError::new(
                ErrorCode::ScopeMissing,
                "device token lacks the library scope",
            ))
        } else {
            Err(ApiError::forbidden(format!("requires role {}", R::ROLE)))
        }
    }
}

/// Extractor: at least role `R` (like [`RequireRole`]), or a device holding the
/// narrow scope `S` whose user has role `R` (catalogue `RoleOrScope`).
#[derive(Debug)]
pub struct RequireRoleOrScope<R: RoleMarker, S: ScopeMarker> {
    /// The authenticated principal.
    pub principal: Principal,
    _marker: PhantomData<fn() -> (R, S)>,
}

impl<R: RoleMarker, S: ScopeMarker> Deref for RequireRoleOrScope<R, S> {
    type Target = Principal;

    fn deref(&self) -> &Principal {
        &self.principal
    }
}

impl<R: RoleMarker, S: ScopeMarker> FromRequestParts<AppState> for RequireRoleOrScope<R, S> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let principal = require_principal(parts, state).await?;
        if principal.allows_role_or_scope(R::ROLE, S::SCOPE) {
            return Ok(RequireRoleOrScope {
                principal,
                _marker: PhantomData,
            });
        }
        if principal.device.is_some() && principal.role >= R::ROLE {
            Err(ApiError::new(
                ErrorCode::ScopeMissing,
                format!("device token lacks the {} scope", S::SCOPE),
            ))
        } else {
            Err(ApiError::forbidden(format!("requires role {}", R::ROLE)))
        }
    }
}

/// Extractor: any device access token (catalogue `DeviceToken`); browser sessions are
/// rejected.
#[derive(Debug)]
pub struct RequireDevice {
    /// The authenticated principal (`device` is set).
    pub principal: Principal,
    /// The calling device.
    pub device: gallery_types::DeviceId,
}

impl FromRequestParts<AppState> for RequireDevice {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let principal = require_principal(parts, state).await?;
        match principal.device_id() {
            Some(device) => Ok(RequireDevice { principal, device }),
            None => Err(ApiError::forbidden("requires a device access token")),
        }
    }
}

/// Extractor: a device holding scope `S`, or a browser session of an editor/admin.
#[derive(Debug)]
pub struct RequireScope<S: ScopeMarker> {
    /// The authenticated principal.
    pub principal: Principal,
    _scope: PhantomData<fn() -> S>,
}

impl<S: ScopeMarker> Deref for RequireScope<S> {
    type Target = Principal;

    fn deref(&self) -> &Principal {
        &self.principal
    }
}

impl<S: ScopeMarker> FromRequestParts<AppState> for RequireScope<S> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let principal = require_principal(parts, state).await?;
        if principal.allows_scope(S::SCOPE) {
            return Ok(RequireScope {
                principal,
                _scope: PhantomData,
            });
        }
        match &principal.device {
            Some(d) if !d.scopes.contains(&S::SCOPE) => Err(ApiError::new(
                ErrorCode::ScopeMissing,
                format!("device token lacks the {} scope", S::SCOPE),
            )),
            _ => Err(ApiError::forbidden("requires role editor")),
        }
    }
}

/// Extractor: an interactive browser session (any role); device tokens are refused.
#[derive(Debug)]
pub struct RequireSession(pub Principal);

impl FromRequestParts<AppState> for RequireSession {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let principal = require_principal(parts, state).await?;
        if principal.is_session() {
            Ok(RequireSession(principal))
        } else {
            Err(ApiError::forbidden("requires a browser session"))
        }
    }
}

/// Extractor: a browser session with its session row (`None` under the dev stub) and
/// client facts.
#[derive(Debug)]
pub struct SessionCaller {
    /// The principal.
    pub principal: Principal,
    /// The session (absent for dev-stub principals).
    pub session: Option<SessionContext>,
    /// Client facts.
    pub client: ClientInfo,
}

impl SessionCaller {
    /// The user.
    pub fn user_id(&self) -> UserId {
        self.principal.user_id
    }

    /// Whether the last strong authentication is within the window (always true for
    /// the dev stub).
    pub fn is_recent(&self, state: &AppState) -> bool {
        match &self.session {
            Some(s) => state.auth().service().is_recent(s.reauth_at),
            None => state.auth().is_dev_stub(),
        }
    }
}

impl FromRequestParts<AppState> for SessionCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let RequireSession(principal) = RequireSession::from_request_parts(parts, state).await?;
        Ok(SessionCaller {
            principal,
            session: parts.extensions.get::<SessionContext>().copied(),
            client: state.auth().client(parts),
        })
    }
}

/// Extractor: a browser session that authenticated strongly within the
/// re-authentication window (`403 reauth_required` otherwise). Routes marked
/// `recent_auth` in the API catalogue use it.
#[derive(Debug)]
pub struct RecentAuth(pub SessionCaller);

impl Deref for RecentAuth {
    type Target = SessionCaller;

    fn deref(&self) -> &SessionCaller {
        &self.0
    }
}

impl FromRequestParts<AppState> for RecentAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let caller = SessionCaller::from_request_parts(parts, state).await?;
        if caller.is_recent(state) {
            Ok(RecentAuth(caller))
        } else {
            Err(AuthError::ReauthRequired.into())
        }
    }
}

/// Extractor: the caller, if authenticated.
#[derive(Debug)]
pub struct MaybePrincipal(pub Option<Principal>);

impl FromRequestParts<AppState> for MaybePrincipal {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        state.auth().authenticate(parts).await.map(MaybePrincipal)
    }
}

/// Extractor: client facts (IP, `User-Agent`) of the request.
#[derive(Debug, Clone)]
pub struct Client(pub ClientInfo);

impl FromRequestParts<AppState> for Client {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        Ok(Client(state.auth().client(parts)))
    }
}

fn credential_header(parts: &Parts, name: &str, missing: ErrorCode) -> Result<String, ApiError> {
    let value = parts
        .headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= MAX_CREDENTIAL_LEN)
        .ok_or_else(|| ApiError::new(missing, format!("missing or malformed {name} header")))?;
    Ok(value.to_owned())
}

/// The `DPoP` proof header; a missing or malformed one is `401 invalid_dpop_proof`
/// with `WWW-Authenticate: DPoP …`.
fn dpop_header(parts: &Parts) -> Result<String, ApiError> {
    parts
        .headers
        .get(DPOP_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= MAX_CREDENTIAL_LEN)
        .map(str::to_owned)
        .ok_or_else(|| AuthError::InvalidDpopProof("missing or malformed DPoP header").into())
}

/// Extractor: the `Upload-Token` credential of `HEAD`/`PATCH`/`finish` on
/// `/uploads/{id}`. The handler verifies it against the upload in the path with
/// [`gallery_auth::upload_token::verify`]; the extractor only requires its presence.
#[derive(Debug)]
pub struct UploadTokenAuth {
    /// The raw token.
    pub token: String,
}

impl FromRequestParts<AppState> for UploadTokenAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &AppState) -> Result<Self, ApiError> {
        credential_header(parts, UPLOAD_TOKEN_HEADER, ErrorCode::UploadTokenInvalid)
            .map(|token| UploadTokenAuth { token })
    }
}

/// Extractor: the verified DPoP proof of `/devices/pair` and `/devices/token`
/// (nonce, signature, `htm`/`htu`, `iat`, `jti` replay; `docs/PROTOCOL.md` §2).
#[derive(Debug)]
pub struct DeviceProof {
    /// The compact JWS of the proof.
    pub proof: String,
    /// The verified proof.
    pub verified: gallery_auth::dpop::Proof,
    /// Client facts.
    pub client: ClientInfo,
}

impl FromRequestParts<AppState> for DeviceProof {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let proof = dpop_header(parts)?;
        let auth = state.auth();
        let client = auth.client(parts);
        let htu = auth.htu(parts);
        let verified =
            auth.service()
                .verify_device_proof(&proof, parts.method.as_str(), &htu, &client)?;
        Ok(DeviceProof {
            proof,
            verified,
            client,
        })
    }
}

fn dpop_www_authenticate(code: &str) -> (HeaderName, HeaderValue) {
    let value = format!("DPoP error=\"{code}\", algs=\"ES256\"");
    (
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("DPoP")),
    )
}

impl From<AuthError> for ApiError {
    fn from(e: AuthError) -> ApiError {
        let www = |err: ApiError, code: &str| {
            let (n, v) = dpop_www_authenticate(code);
            err.with_header(n, v)
        };
        match e {
            AuthError::InvalidCredentials => {
                ApiError::new(ErrorCode::InvalidCredentials, "invalid credentials")
            }
            AuthError::CeremonyExpired => ApiError::new(ErrorCode::CeremonyExpired, e.to_string()),
            AuthError::TotpInvalid => ApiError::new(ErrorCode::TotpInvalid, e.to_string()),
            AuthError::TotpReused => ApiError::new(ErrorCode::TotpReused, e.to_string()),
            AuthError::ReauthRequired => ApiError::new(ErrorCode::ReauthRequired, e.to_string()),
            AuthError::SetupComplete => ApiError::new(ErrorCode::SetupComplete, e.to_string()),
            AuthError::InvalidSetupToken => {
                ApiError::new(ErrorCode::InvalidSetupToken, e.to_string())
            }
            AuthError::InvalidToken => www(
                ApiError::new(ErrorCode::InvalidToken, e.to_string()),
                "invalid_token",
            ),
            AuthError::InvalidDpopProof(_) => www(
                ApiError::new(ErrorCode::InvalidDpopProof, e.to_string()),
                "invalid_dpop_proof",
            ),
            AuthError::UseDpopNonce { nonce } => {
                let err = www(
                    ApiError::new(ErrorCode::UseDpopNonce, "retry with the DPoP-Nonce value"),
                    "use_dpop_nonce",
                );
                match HeaderValue::from_str(&nonce) {
                    Ok(v) => err.with_header(HeaderName::from_static(DPOP_NONCE_HEADER), v),
                    Err(_) => err,
                }
            }
            AuthError::DeviceRevoked => ApiError::new(ErrorCode::DeviceRevoked, e.to_string()),
            AuthError::PairingCodeInvalid => {
                ApiError::new(ErrorCode::PairingCodeInvalid, e.to_string())
            }
            AuthError::NotFound => ApiError::not_found(),
            AuthError::AlreadyExists(m) => ApiError::new(ErrorCode::AlreadyExists, m),
            AuthError::Validation(m) => ApiError::new(ErrorCode::ValidationFailed, m),
            AuthError::Conflict(m) => ApiError::new(ErrorCode::Conflict, m),
            AuthError::Forbidden(m) => ApiError::forbidden(m),
            AuthError::RateLimited { retry_after_secs } => {
                ApiError::new(ErrorCode::RateLimited, "too many attempts").with_header(
                    header::RETRY_AFTER,
                    HeaderValue::from(retry_after_secs.max(1)),
                )
            }
            AuthError::Busy => ApiError::new(ErrorCode::ServiceUnavailable, "server busy, retry")
                .with_header(header::RETRY_AFTER, HeaderValue::from_static("5")),
            AuthError::Db(e) => ApiError::from(e),
            AuthError::Internal(m) => ApiError::internal(m),
        }
    }
}

fn is_safe_method(m: &Method) -> bool {
    matches!(*m, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Middleware: CSRF protection for browser state changes (DESIGN.md §10 "CSRF").
///
/// Every request with an unsafe method needs `X-Requested-With: gallery` and an
/// `Origin` equal to the configured public origin, unless it carries device
/// credentials (`Authorization`, `DPoP` or `Upload-Token`): those are never
/// authenticated by the cookie, and a cross-site page cannot send such headers
/// without a CORS preflight, which this server never approves.
pub async fn csrf_guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let exempt = is_safe_method(request.method()) || has_device_credential(headers);
    if !exempt {
        let header_ok = headers
            .get("x-requested-with")
            .is_some_and(|v| v.as_bytes() == CSRF_HEADER_VALUE.as_bytes());
        let origin = state.config().public_origin();
        let origin_ok = headers
            .get(header::ORIGIN)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(origin.as_bytes()));
        if !header_ok || !origin_ok {
            return ApiError::new(
                ErrorCode::CsrfRejected,
                "state-changing browser requests need X-Requested-With: gallery and a same-origin Origin",
            )
            .into_response();
        }
    }
    next.run(request).await
}

/// Middleware: adds the current `DPoP-Nonce` to every response of a request that
/// carried a `DPoP` header (`docs/PROTOCOL.md` §2.2).
pub async fn dpop_nonce(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let dpop = request.headers().contains_key(DPOP_HEADER);
    let mut response = next.run(request).await;
    let name = HeaderName::from_static(DPOP_NONCE_HEADER);
    if dpop && !response.headers().contains_key(&name) {
        match state.auth().service().current_dpop_nonce() {
            Ok(nonce) => {
                if let Ok(v) = HeaderValue::from_str(&nonce) {
                    response.headers_mut().insert(name, v);
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot compute a DPoP nonce"),
        }
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dev_principal_forms() {
        assert_eq!(parse_dev_principal("anonymous").unwrap(), None);
        assert_eq!(
            parse_dev_principal("viewer").unwrap().unwrap().role,
            Role::Viewer
        );
        let d = parse_dev_principal("device:upload,sync").unwrap().unwrap();
        assert_eq!(d.role, Role::Editor);
        let dev = d.device.unwrap();
        assert!(
            dev.scopes.contains(&DeviceScope::Upload) && dev.scopes.contains(&DeviceScope::Sync)
        );
        let lib = parse_dev_principal("device:library@admin")
            .unwrap()
            .unwrap();
        assert_eq!(lib.role, Role::Admin);
        assert!(parse_dev_principal("root").is_err());
        assert!(parse_dev_principal("device:teleport").is_err());
    }

    #[test]
    fn dev_stub_refuses_proxied_requests() {
        let (mut parts, ()) = axum::http::Request::builder()
            .header("x-forwarded-for", "203.0.113.7")
            .body(())
            .unwrap()
            .into_parts();
        assert_eq!(
            dev_principal(&parts).unwrap_err().code(),
            ErrorCode::Forbidden
        );
        parts.headers.clear();
        assert_eq!(dev_principal(&parts).unwrap().unwrap().role, Role::Admin);
    }

    fn parts_from(peer: Option<PeerAddr>, xff: &[&str]) -> Parts {
        let mut b = axum::http::Request::builder();
        for v in xff {
            b = b.header("x-forwarded-for", *v);
        }
        let (mut parts, ()) = b.body(()).unwrap().into_parts();
        if let Some(p) = peer {
            parts.extensions.insert(ConnectInfo(p));
        }
        parts
    }

    #[test]
    fn client_ip_honours_only_trusted_proxies() {
        let proxy: IpAddr = "10.0.0.1".parse().unwrap();
        let trust = ProxyTrust {
            trusted: vec![proxy],
            trust_unix: true,
        };
        let from_proxy = PeerAddr::Tcp((proxy, 4000).into());
        let stranger = PeerAddr::Tcp(("198.51.100.9".parse::<IpAddr>().unwrap(), 4000).into());
        let ip = |p, x: &[&str]| client_ip(&parts_from(p, x), &trust).map(|i| i.to_string());

        assert_eq!(
            ip(Some(stranger), &["203.0.113.7"]).as_deref(),
            Some("198.51.100.9")
        );
        assert_eq!(
            ip(Some(from_proxy), &["203.0.113.7"]).as_deref(),
            Some("203.0.113.7")
        );
        assert_eq!(
            ip(Some(from_proxy), &["1.1.1.1, 203.0.113.7", "10.0.0.1"]).as_deref(),
            Some("203.0.113.7"),
            "rightmost untrusted hop; spoofed left entries are ignored"
        );
        assert_eq!(ip(Some(from_proxy), &[]).as_deref(), Some("10.0.0.1"));
        assert_eq!(
            ip(Some(from_proxy), &["garbage"]).as_deref(),
            Some("10.0.0.1")
        );
        assert_eq!(
            ip(Some(from_proxy), &["garbage, 203.0.113.7"]).as_deref(),
            Some("203.0.113.7"),
            "client-written garbage left of the real address is ignored"
        );
        assert_eq!(
            ip(Some(from_proxy), &["203.0.113.7, garbage"]).as_deref(),
            Some("10.0.0.1"),
            "garbage at the trusted end stops the walk"
        );
        assert_eq!(
            ip(Some(PeerAddr::Unix), &["203.0.113.7"]).as_deref(),
            Some("203.0.113.7")
        );
        assert_eq!(ip(None, &["203.0.113.7"]), None);

        let mapped = PeerAddr::Tcp(("::ffff:10.0.0.1".parse::<IpAddr>().unwrap(), 4000).into());
        assert_eq!(
            ip(Some(mapped), &["203.0.113.7"]).as_deref(),
            Some("203.0.113.7"),
            "an IPv4-mapped peer matches its IPv4 entry"
        );

        // Nothing is trusted implicitly: not loopback, not the unix socket.
        let explicit = ProxyTrust::default();
        let local = PeerAddr::Tcp(("127.0.0.1".parse::<IpAddr>().unwrap(), 4000).into());
        assert_eq!(
            client_ip(&parts_from(Some(local), &["203.0.113.7"]), &explicit)
                .map(|i| i.to_string())
                .as_deref(),
            Some("127.0.0.1"),
            "loopback is trusted only when listed"
        );
        assert_eq!(
            client_ip(
                &parts_from(Some(PeerAddr::Unix), &["203.0.113.7"]),
                &explicit
            ),
            None,
            "unix-socket peers only with trust_unix_socket"
        );
        assert!(explicit.trusts_nobody());

        let files = ProxyTrust::default();
        assert_eq!(
            client_ip(&parts_from(Some(from_proxy), &["203.0.113.7"]), &files)
                .map(|i| i.to_string())
                .as_deref(),
            Some("10.0.0.1"),
            "files mode never trusts forwarding headers"
        );
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.append(
            header::COOKIE,
            HeaderValue::from_static("a=1; __Host-gallery=gs_abc ; b=2"),
        );
        assert_eq!(session_cookie(&h).as_deref(), Some("gs_abc"));
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("gallery=x"));
        assert_eq!(session_cookie(&h), None);
    }
}
