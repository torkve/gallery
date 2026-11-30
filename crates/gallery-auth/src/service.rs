//! [`AuthService`]: the async facade the server wires up. It owns the in-memory state
//! (WebAuthn ceremonies, login tickets, limiters, DPoP nonces and replay cache, the
//! Argon2 hasher) and orchestrates `Db::read` / `Db::write` over the synchronous
//! [`crate::store`] functions. It never reads the system clock: `now` comes from the
//! injected [`Clock`].

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use gallery_db::Db;
use gallery_db::jobs::Clock;
use gallery_db::rusqlite::Connection;
use gallery_types::api::account::{
    AccountResponse, CreatePairingRequest, DeviceInfo, PairingResponse, PasskeyInfo, SessionInfo,
    TotpBeginResponse, UpdateAccountRequest,
};
use gallery_types::api::admin::{
    AdminUser, AuditEntry, AuditQuery, CreateUserRequest, CreateUserResponse, UpdateUserRequest,
};
use gallery_types::api::auth::{
    CeremonyResponse, CodeMethod, EnrollMethod, EnrollProof, LoginResult, SecondFactor,
    SetupBeginRequest, SetupBeginResponse, UserInfo, WebAuthnJson,
};
use gallery_types::api::devices::{DeviceTokenResponse, PairDeviceRequest, PairDeviceResponse};
use gallery_types::api::{Page, PageQuery};
use gallery_types::auth::{DeviceScopes, default_device_scopes};
use gallery_types::{
    DeviceId, DevicePrincipal, DeviceScope, PasskeyId, Principal, Role, SessionId, Timestamp,
    UserId,
};
use url::Url;
use webauthn_rs::prelude::{
    CreationChallengeResponse, DiscoverableAuthentication, PasskeyAuthentication,
    PasskeyRegistration, PublicKeyCredential, RegisterPublicKeyCredential,
    RequestChallengeResponse, Uuid, Webauthn, WebauthnBuilder, WebauthnError,
};

use crate::admin::{self, Actor};
use crate::crypto::{
    b64url, base32, bearer_hash, code_hash, ct_eq, new_bearer_token, random_bytes, sha256,
};
use crate::dpop::{DpopRequest, DpopVerifier, Proof, PublicJwk};
use crate::error::{AuthError, AuthResult};
use crate::password::{Hasher, PasswordParams, StoredPassword, validate_new_password};
use crate::ratelimit::{FailureLimiter, FailurePolicy, InFlight, RequestLimiter};
use crate::secrets::Secrets;
use crate::store::audit::{self, AuditRecord, actions};
use crate::store::users::{self, NewUser, UserRow};
use crate::store::{devices, passkeys, recovery, sessions, setup};
use crate::tickets::{ClaimError, LoginTicket, TicketStore};
use crate::totp::{self, TotpCheck};
use crate::ttl::TtlMap;

/// Ceremony and login-ticket lifetime.
pub const CEREMONY_TTL: Duration = Duration::from_secs(300);
/// Pairing code lifetime.
pub const PAIRING_TTL: Duration = Duration::from_secs(300);
/// Lifetime of the first-run setup token; afterwards a restart issues a new one.
pub const SETUP_TOKEN_TTL: Duration = Duration::from_secs(3600);
/// Second-factor attempts per login ticket (reserved atomically before any work).
pub const TICKET_MAX_ATTEMPTS: u32 = crate::tickets::MAX_ATTEMPTS;
/// Password verifications of one account in flight at once.
const PASSWORD_ATTEMPTS_PER_ACCOUNT: u32 = 1;
/// Password verifications from one client address in flight at once.
const PASSWORD_ATTEMPTS_PER_IP: u32 = 2;
/// Prefix of session cookie values.
pub const SESSION_PREFIX: &str = "gs_";
/// Prefix of device access tokens.
pub const ACCESS_TOKEN_PREFIX: &str = "gat_";
const SESSION_TOUCH_MS: i64 = 60_000;
const DEVICE_TOUCH_MS: i64 = 300_000;
const MAX_CEREMONIES: usize = 10_000;
/// Ceremony-id prefix of passwordless login ceremonies (kept in their own map).
const DISCOVERABLE_PREFIX: &str = "d_";
/// Ceremony starts per minute, per client address for the unauthenticated ones
/// (`/auth/setup/begin`, `/auth/passkey/login/begin`) and per user for passkey and
/// TOTP enrolment: the ceremony maps are bounded, so without this one client could
/// fill them and block every login for the ceremony lifetime.
const CEREMONIES_PER_IP_MINUTE: u32 = 30;
const MAX_USER_AGENT: usize = 256;

/// Settings derived from the server configuration.
#[derive(Debug, Clone)]
pub struct AuthSettings {
    /// Public origin (`https://host[:port]`): WebAuthn RP origin, `htu` base, QR server.
    pub public_url: Url,
    /// Session idle lifetime.
    pub session_idle: Duration,
    /// Session absolute lifetime.
    pub session_absolute: Duration,
    /// Re-authentication window for sensitive operations.
    pub reauth_window: Duration,
    /// Device access-token lifetime.
    pub device_token_ttl: Duration,
    /// Allowed DPoP `iat` skew.
    pub dpop_skew: Duration,
    /// Argon2id parameters.
    pub password_params: PasswordParams,
    /// Concurrent Argon2 computations.
    pub max_concurrent_hashes: usize,
    /// Audit-log entries older than this are deleted by [`AuthService::purge_expired`];
    /// `None` keeps them forever.
    pub audit_retention: Option<Duration>,
    /// Local testing only: a password alone signs in when the account has no second
    /// factor, and setup accepts a password without a TOTP code. Off by default; with
    /// it off a password is never sufficient on its own.
    pub allow_password_only: bool,
}

impl AuthSettings {
    /// The origin without a trailing slash.
    pub fn public_origin(&self) -> String {
        self.public_url.as_str().trim_end_matches('/').to_owned()
    }
}

/// Facts about the client of a request.
#[derive(Debug, Clone, Default)]
pub struct ClientInfo {
    /// Client IP (after trusted-proxy processing).
    pub ip: Option<IpAddr>,
    /// `User-Agent`.
    pub user_agent: Option<String>,
}

impl ClientInfo {
    fn ip_string(&self) -> Option<String> {
        self.ip.map(|ip| ip.to_string())
    }

    /// The limiter key of the client address. IPv6 clients are keyed by their /64
    /// prefix: one subscriber usually holds a whole /64, so per-address keys would let
    /// a single client rotate around every limit. IPv4-mapped addresses count as
    /// IPv4; without an address the key is `ip:unknown`.
    pub fn ip_key(&self) -> String {
        match self.ip {
            Some(IpAddr::V4(ip)) => format!("ip:{ip}"),
            Some(IpAddr::V6(ip)) => match ip.to_ipv4_mapped() {
                Some(v4) => format!("ip:{v4}"),
                None => {
                    let s = ip.segments();
                    format!("ip:{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
                }
            },
            None => "ip:unknown".into(),
        }
    }

    fn user_agent(&self) -> Option<String> {
        self.user_agent
            .as_ref()
            .map(|ua| ua.chars().take(MAX_USER_AGENT).collect())
    }
}

/// A resolved browser session.
#[derive(Debug, Clone)]
pub struct SessionAuth {
    /// Session row.
    pub session_id: SessionId,
    /// User.
    pub user_id: UserId,
    /// Current role.
    pub role: Role,
    /// Last strong authentication.
    pub reauth_at: Timestamp,
}

/// Result of the password step of a login.
#[derive(Debug, Clone)]
pub enum PasswordLogin {
    /// The usual case: a second factor is required next.
    SecondFactor(LoginResult),
    /// Only with [`AuthSettings::allow_password_only`], for an account without a
    /// second factor: the password completed the login.
    LoggedIn(Box<LoginOutcome>),
}

/// A completed login: set `session_token` as the cookie.
#[derive(Debug, Clone)]
pub struct LoginOutcome {
    /// The user.
    pub user: UserInfo,
    /// Cookie value (secret).
    pub session_token: String,
    /// Session row.
    pub session_id: SessionId,
    /// Cookie `Max-Age`.
    pub max_age: Duration,
}

/// Result of `PATCH /account`.
#[derive(Debug, Clone)]
pub struct AccountUpdate {
    /// The account after the change.
    pub account: AccountResponse,
    /// After a password change: the rotated id of the calling session — set it as the
    /// cookie (secret) with this `Max-Age`.
    pub rotated_session: Option<(String, Duration)>,
}

#[derive(Debug, Clone, Copy)]
enum SetupKind {
    Bootstrap,
    Invitation(UserId),
}

enum Ceremony {
    SetupPasskey {
        token_hash: [u8; 32],
        kind: SetupKind,
        username: String,
        display_name: String,
        webauthn_id: Uuid,
        reg: PasskeyRegistration,
    },
    SetupPassword {
        token_hash: [u8; 32],
        kind: SetupKind,
        username: String,
        display_name: String,
        secret: [u8; 20],
    },
    RegisterPasskey {
        user_id: UserId,
        name: String,
        reg: PasskeyRegistration,
    },
    TotpEnroll {
        user_id: UserId,
        secret: [u8; 20],
    },
    DiscoverableLogin {
        auth: DiscoverableAuthentication,
    },
    SecondFactorPasskey {
        user_id: UserId,
        ticket: String,
        auth: PasskeyAuthentication,
    },
}

/// An exclusive claim on a login ticket; released on drop unless taken.
struct TicketClaim<'a> {
    store: &'a TicketStore,
    ticket: String,
    done: bool,
}

impl TicketClaim<'_> {
    /// Consumes the ticket (single use). False when a newer login superseded it.
    fn take(mut self, now: Timestamp) -> bool {
        self.done = true;
        self.store.take(&self.ticket, now)
    }
}

impl Drop for TicketClaim<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.store.release(&self.ticket);
        }
    }
}

/// See the module docs.
pub struct AuthService {
    db: Db,
    clock: Clock,
    settings: AuthSettings,
    secrets: Arc<Secrets>,
    hasher: Hasher,
    webauthn: Webauthn,
    ceremonies: TtlMap<String, Ceremony>,
    /// Passwordless login ceremonies: anyone can start one, so they live in their own
    /// map that evicts the oldest entry when full instead of refusing (a flood then
    /// costs a retry, and cannot block the other ceremonies).
    discoverable: TtlMap<String, DiscoverableAuthentication>,
    /// Login tickets; one live ticket per account (see [`crate::tickets`]).
    tickets: TicketStore,
    account_in_flight: InFlight,
    ip_in_flight: InFlight,
    account_limiter: FailureLimiter,
    ip_limiter: FailureLimiter,
    device_ip_limiter: RequestLimiter,
    ceremony_ip_limiter: RequestLimiter,
    dpop: DpopVerifier,
}

impl std::fmt::Debug for AuthService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthService")
            .field("origin", &self.settings.public_origin())
            .finish_non_exhaustive()
    }
}

fn account_key(username: &str) -> String {
    format!("user:{}", users::username_key(username))
}

fn webauthn_failed(e: &WebauthnError) -> AuthError {
    tracing::debug!(error = ?e, "webauthn ceremony failed");
    AuthError::InvalidCredentials
}

/// Creation options as L3 JSON, requiring a discoverable credential (passwordless
/// login identifies the user from the credential's user handle).
fn creation_options(ccr: CreationChallengeResponse) -> AuthResult<WebAuthnJson> {
    let mut v = serde_json::to_value(&ccr.public_key)?;
    if let Some(obj) = v.as_object_mut() {
        let sel = obj
            .entry("authenticatorSelection")
            .or_insert_with(|| serde_json::json!({"userVerification": "required"}));
        if let Some(sel) = sel.as_object_mut() {
            sel.insert("residentKey".into(), "required".into());
            sel.insert("requireResidentKey".into(), true.into());
        }
    }
    Ok(WebAuthnJson(v))
}

fn request_options(rcr: RequestChallengeResponse) -> AuthResult<WebAuthnJson> {
    Ok(WebAuthnJson(serde_json::to_value(&rcr.public_key)?))
}

fn parse_json<T: serde::de::DeserializeOwned>(v: &WebAuthnJson, what: &str) -> AuthResult<T> {
    serde_json::from_value(v.0.clone())
        .map_err(|_| AuthError::Validation(format!("malformed {what}")))
}

impl AuthService {
    /// Builds the service. Blocking (computes the dummy password hash once).
    pub fn new(
        db: Db,
        clock: Clock,
        settings: AuthSettings,
        secrets: Arc<Secrets>,
    ) -> AuthResult<AuthService> {
        let host = settings
            .public_url
            .host_str()
            .ok_or_else(|| AuthError::internal("public_url has no host"))?
            .to_owned();
        let webauthn = WebauthnBuilder::new(&host, &settings.public_url)
            .and_then(|b| b.rp_name("Gallery").timeout(CEREMONY_TTL).build())
            .map_err(|e| AuthError::internal(format!("webauthn configuration: {e}")))?;
        let hasher = Hasher::new(
            settings.password_params,
            secrets.clone(),
            settings.max_concurrent_hashes,
        )?;
        let hour = Duration::from_secs(3600);
        Ok(AuthService {
            account_limiter: FailureLimiter::new(FailurePolicy {
                free_failures: 5,
                base: Duration::from_secs(2),
                max: Duration::from_secs(15 * 60),
                forget_after: 24 * hour,
            }),
            ip_limiter: FailureLimiter::new(FailurePolicy {
                free_failures: 20,
                base: Duration::from_secs(1),
                max: Duration::from_secs(15 * 60),
                forget_after: 24 * hour,
            }),
            device_ip_limiter: RequestLimiter::new(120, Duration::from_secs(60)),
            ceremony_ip_limiter: RequestLimiter::new(
                CEREMONIES_PER_IP_MINUTE,
                Duration::from_secs(60),
            ),
            dpop: DpopVerifier::new(settings.dpop_skew)?,
            ceremonies: TtlMap::new(MAX_CEREMONIES),
            discoverable: TtlMap::new(MAX_CEREMONIES),
            tickets: TicketStore::new(MAX_CEREMONIES),
            account_in_flight: InFlight::new(PASSWORD_ATTEMPTS_PER_ACCOUNT),
            ip_in_flight: InFlight::new(PASSWORD_ATTEMPTS_PER_IP),
            db,
            clock,
            settings,
            secrets,
            hasher,
            webauthn,
        })
    }

    /// Settings.
    pub fn settings(&self) -> &AuthSettings {
        &self.settings
    }

    fn now(&self) -> Timestamp {
        (self.clock)()
    }

    fn new_ceremony(&self, c: Ceremony) -> AuthResult<String> {
        let id = format!("c_{}", b64url(&random_bytes::<16>()?));
        let now = self.now();
        self.ceremonies
            .insert(id.clone(), c, now.saturating_add(CEREMONY_TTL), now)
            .map_err(|_| AuthError::RateLimited {
                retry_after_secs: 60,
            })?;
        Ok(id)
    }

    fn take_ceremony(&self, id: &str) -> AuthResult<Ceremony> {
        let now = self.now();
        if id.starts_with(DISCOVERABLE_PREFIX) {
            return self
                .discoverable
                .take(&id.to_owned(), now)
                .map(|auth| Ceremony::DiscoverableLogin { auth })
                .ok_or(AuthError::CeremonyExpired);
        }
        self.ceremonies
            .take(&id.to_owned(), now)
            .ok_or(AuthError::CeremonyExpired)
    }

    fn new_discoverable_ceremony(&self, auth: DiscoverableAuthentication) -> AuthResult<String> {
        let id = format!("{DISCOVERABLE_PREFIX}{}", b64url(&random_bytes::<16>()?));
        let now = self.now();
        self.discoverable.insert_evicting_oldest(
            id.clone(),
            auth,
            now.saturating_add(CEREMONY_TTL),
            now,
        );
        Ok(id)
    }

    /// Reserves one second-factor attempt of `ticket` (atomically, before any work).
    /// `CeremonyExpired` when the ticket is unknown, expired or out of attempts.
    fn reserve_ticket_attempt(&self, ticket: &str, now: Timestamp) -> AuthResult<LoginTicket> {
        self.tickets
            .reserve(ticket, now)
            .ok_or(AuthError::CeremonyExpired)
    }

    /// Claims `ticket` exclusively for one second-factor attempt (see
    /// [`crate::tickets`]): `CeremonyExpired` when it is gone, `RateLimited` while
    /// another attempt with it runs.
    fn claim_ticket(
        &self,
        ticket: &str,
        now: Timestamp,
        count: bool,
    ) -> AuthResult<(LoginTicket, TicketClaim<'_>)> {
        match self.tickets.claim(ticket, now, count) {
            Ok(t) => Ok((
                t,
                TicketClaim {
                    store: &self.tickets,
                    ticket: ticket.to_owned(),
                    done: false,
                },
            )),
            Err(ClaimError::Gone) => Err(AuthError::CeremonyExpired),
            Err(ClaimError::Busy) => Err(AuthError::RateLimited {
                retry_after_secs: 1,
            }),
        }
    }

    fn check_ip(&self, client: &ClientInfo) -> AuthResult<()> {
        self.ip_limiter.check(&client.ip_key(), self.now())
    }

    async fn audit(&self, record: AuditRecord) -> AuthResult<()> {
        let now = self.now();
        self.db
            .write(move |tx| audit::record(tx, &record, now))
            .await
    }

    // ----- startup ------------------------------------------------------------------

    /// Refuses to run when stored credentials need secrets that are not loaded
    /// (a pepper version or the TOTP key): those users would be locked out silently.
    pub async fn check_secrets(&self) -> AuthResult<()> {
        let (versions, sealed) = self.db.read(|tx| users::secret_usage(tx)).await?;
        check_secret_usage(&self.secrets, &versions, sealed.as_deref())
    }

    /// While setup is required, stores a fresh setup token, valid for
    /// [`SETUP_TOKEN_TTL`], and returns it (to show the operator once); any previous
    /// token stops working.
    pub async fn ensure_setup_token(&self) -> AuthResult<Option<String>> {
        let now = self.now();
        let (token, hash) = crate::crypto::new_grouped_code(admin::TOKEN_BYTES)?;
        let stored = self
            .db
            .write(move |tx| {
                if users::setup_required(tx)? {
                    setup::store(tx, &hash, now.saturating_add(SETUP_TOKEN_TTL), now)?;
                    Ok::<_, AuthError>(true)
                } else {
                    setup::clear(tx)?;
                    Ok(false)
                }
            })
            .await?;
        Ok(stored.then_some(token))
    }

    /// True until the first admin has enrolled.
    pub async fn setup_required(&self) -> AuthResult<bool> {
        self.db.read(|tx| users::setup_required(tx)).await
    }

    /// A user row.
    pub async fn user(&self, id: UserId) -> AuthResult<Option<UserRow>> {
        self.db.read(move |tx| users::get(tx, id)).await
    }

    /// Deletes expired sessions, tokens and pairings, and audit-log entries past
    /// [`AuthSettings::audit_retention`].
    pub async fn purge_expired(&self) -> AuthResult<usize> {
        let now = self.now();
        let cutoff = now.saturating_sub(Duration::from_secs(24 * 3600));
        let audit_cutoff = self.settings.audit_retention.map(|r| now.saturating_sub(r));
        self.db
            .write(move |tx| {
                let mut n = sessions::purge(tx, cutoff)? + devices::purge(tx, now, cutoff)?;
                if let Some(c) = audit_cutoff {
                    n += audit::purge(tx, c)?;
                }
                Ok::<_, AuthError>(n)
            })
            .await
    }

    // ----- setup and invitations ----------------------------------------------------

    /// `POST /auth/setup/begin`.
    pub async fn setup_begin(
        &self,
        req: SetupBeginRequest,
        client: &ClientInfo,
    ) -> AuthResult<SetupBeginResponse> {
        self.check_ip(client)?;
        let now = self.now();
        self.ceremony_ip_limiter.hit(&client.ip_key(), now)?;
        let Some(token_hash) = code_hash(&req.setup_token) else {
            self.ip_limiter.record_failure(&client.ip_key(), now);
            return Err(AuthError::InvalidSetupToken);
        };
        let found = self
            .db
            .read(move |tx| {
                if users::setup_required(tx)? && setup::matches(tx, &token_hash, now)? {
                    return Ok::<_, AuthError>(Some((SetupKind::Bootstrap, None)));
                }
                Ok(users::by_invitation(tx, &token_hash, now)?
                    .map(|u| (SetupKind::Invitation(u.id), Some(u))))
            })
            .await?;
        let Some((kind, invited)) = found else {
            self.ip_limiter.record_failure(&client.ip_key(), now);
            self.audit(
                AuditRecord::failed(actions::LOGIN_FAILED, None)
                    .ip(client.ip_string())
                    .details(serde_json::json!({"step": "setup_token"})),
            )
            .await?;
            return Err(AuthError::InvalidSetupToken);
        };
        let display_name = users::validate_display_name(&req.display_name)?;
        let (username, webauthn_id) = match &invited {
            Some(u) => (
                u.username.clone(),
                Uuid::from_slice(&u.webauthn_user_id)
                    .map_err(|_| AuthError::internal("bad webauthn user id"))?,
            ),
            None => {
                let username = users::validate_username(&req.username)?;
                let probe = username.clone();
                if self
                    .db
                    .read(move |tx| users::by_username(tx, &probe))
                    .await?
                    .is_some()
                {
                    return Err(AuthError::AlreadyExists("username is already taken".into()));
                }
                (username, Uuid::new_v4())
            }
        };
        match req.method {
            EnrollMethod::Passkey => {
                let (ccr, reg) = self
                    .webauthn
                    .start_passkey_registration(webauthn_id, &username, &display_name, None)
                    .map_err(|e| AuthError::internal(format!("webauthn: {e}")))?;
                let options = creation_options(ccr)?;
                let ceremony_id = self.new_ceremony(Ceremony::SetupPasskey {
                    token_hash,
                    kind,
                    username,
                    display_name,
                    webauthn_id,
                    reg,
                })?;
                Ok(SetupBeginResponse {
                    ceremony_id,
                    passkey: Some(options),
                    totp: None,
                })
            }
            EnrollMethod::Password => {
                let secret = totp::new_secret()?;
                let provisioning = totp::provisioning(&secret, &username)?;
                let ceremony_id = self.new_ceremony(Ceremony::SetupPassword {
                    token_hash,
                    kind,
                    username,
                    display_name,
                    secret,
                })?;
                Ok(SetupBeginResponse {
                    ceremony_id,
                    passkey: None,
                    totp: Some(provisioning),
                })
            }
        }
    }

    /// `POST /auth/setup`: enrols the first credential and logs the user in.
    pub async fn setup_finish(
        &self,
        setup_token: &str,
        ceremony_id: &str,
        proof: EnrollProof,
        client: &ClientInfo,
    ) -> AuthResult<LoginOutcome> {
        self.check_ip(client)?;
        let now = self.now();
        let ceremony = self.take_ceremony(ceremony_id)?;
        let presented = code_hash(setup_token).ok_or(AuthError::InvalidSetupToken)?;
        enum Cred {
            Passkey(webauthn_rs::prelude::Passkey),
            Password(StoredPassword, Vec<u8>, i64),
            /// Only with `allow_password_only`: no TOTP was enrolled.
            PasswordOnly(StoredPassword),
        }
        let (token_hash, kind, username, display_name, webauthn_id, cred) = match (ceremony, proof)
        {
            (
                Ceremony::SetupPasskey {
                    token_hash,
                    kind,
                    username,
                    display_name,
                    webauthn_id,
                    reg,
                },
                EnrollProof::Passkey { credential },
            ) => {
                let rpkc: RegisterPublicKeyCredential = parse_json(&credential, "credential")?;
                let pk = self
                    .webauthn
                    .finish_passkey_registration(&rpkc, &reg)
                    .map_err(|e| webauthn_failed(&e))?;
                (
                    token_hash,
                    kind,
                    username,
                    display_name,
                    webauthn_id,
                    Cred::Passkey(pk),
                )
            }
            (
                Ceremony::SetupPassword {
                    token_hash,
                    kind,
                    username,
                    display_name,
                    secret,
                },
                EnrollProof::Password {
                    password,
                    totp_code,
                },
            ) => {
                validate_new_password(&password)?;
                let cred = if self.settings.allow_password_only && totp_code.trim().is_empty() {
                    Cred::PasswordOnly(self.hasher.hash(&password).await?)
                } else {
                    let step = match totp::check(&secret, &totp_code, now, None)? {
                        TotpCheck::Valid(step) => step,
                        _ => return Err(AuthError::TotpInvalid),
                    };
                    let stored = self.hasher.hash(&password).await?;
                    let sealed = self.secrets.seal_totp(&secret)?;
                    Cred::Password(stored, sealed, step)
                };
                (
                    token_hash,
                    kind,
                    username,
                    display_name,
                    Uuid::new_v4(),
                    cred,
                )
            }
            (Ceremony::SetupPasskey { .. } | Ceremony::SetupPassword { .. }, _) => {
                return Err(AuthError::Validation(
                    "proof does not match the enrolment method".into(),
                ));
            }
            _ => return Err(AuthError::CeremonyExpired),
        };
        if !ct_eq(&token_hash, &presented) {
            return Err(AuthError::InvalidSetupToken);
        }
        let (session_token, session_hash) = new_bearer_token(SESSION_PREFIX)?;
        let client2 = client.clone();
        let settings = self.settings.clone();
        let (user, session_id) = self
            .db
            .write(move |tx| {
                let (user_id, action) = match kind {
                    SetupKind::Bootstrap => {
                        if !users::setup_required(tx)? {
                            return Err(AuthError::SetupComplete);
                        }
                        if !setup::consume(tx, &token_hash, now)? {
                            return Err(AuthError::InvalidSetupToken);
                        }
                        let id = users::insert(
                            tx,
                            &NewUser {
                                username,
                                display_name,
                                role: Role::Admin,
                                webauthn_user_id: webauthn_id.as_bytes().to_vec(),
                                invitation: None,
                                enrolled: true,
                            },
                            now,
                        )?;
                        (id, actions::SETUP_COMPLETED)
                    }
                    SetupKind::Invitation(id) => {
                        if !users::complete_invitation(tx, id, &token_hash, now)? {
                            return Err(AuthError::InvalidSetupToken);
                        }
                        users::set_display_name(tx, id, &display_name, now)?;
                        (id, actions::INVITATION_REDEEMED)
                    }
                };
                match &cred {
                    Cred::Passkey(pk) => {
                        passkeys::insert(tx, user_id, "Passkey", pk, now)?;
                    }
                    Cred::Password(stored, sealed, step) => {
                        users::set_password(tx, user_id, Some(stored), now)?;
                        users::set_totp(tx, user_id, Some((sealed, *step)), now)?;
                    }
                    Cred::PasswordOnly(stored) => {
                        users::set_password(tx, user_id, Some(stored), now)?;
                    }
                }
                let session_id =
                    create_session(tx, user_id, &session_hash, &client2, &settings, now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(action, Some(user_id))
                        .target(format!("user:{user_id}"))
                        .ip(client2.ip_string()),
                    now,
                )?;
                let user = users::get(tx, user_id)?.ok_or(AuthError::NotFound)?;
                Ok((user, session_id))
            })
            .await?;
        Ok(LoginOutcome {
            user: user.info(),
            session_token,
            session_id,
            max_age: self.settings.session_absolute,
        })
    }

    // ----- login --------------------------------------------------------------------

    /// `POST /auth/password/login`: always the same work; answers
    /// `second_factor_required` with a ticket.
    pub async fn password_login(
        &self,
        username: &str,
        password: &str,
        existing_session: Option<&str>,
        client: &ClientInfo,
    ) -> AuthResult<PasswordLogin> {
        let now = self.now();
        let akey = account_key(username);
        // One attempt per account (and few per address) at a time, so each attempt
        // sees the failures recorded by the previous ones.
        let _ip_slot = self.ip_in_flight.begin(&client.ip_key())?;
        let _account_slot = self.account_in_flight.begin(&akey)?;
        self.check_ip(client)?;
        self.account_limiter.check(&akey, now)?;
        let probe = username.to_owned();
        let user = if username.trim().is_empty() || username.len() > 256 {
            None
        } else {
            self.db
                .read(move |tx| users::by_username(tx, &probe))
                .await?
        };
        let stored = user
            .as_ref()
            .filter(|u| u.active())
            .and_then(|u| u.password.clone());
        let verified = self.hasher.verify(password, stored.clone()).await?;
        let Some(user) = user.filter(|_| verified.ok) else {
            self.account_limiter.record_failure(&akey, now);
            self.ip_limiter.record_failure(&client.ip_key(), now);
            self.audit(
                AuditRecord::failed(actions::LOGIN_FAILED, None)
                    .ip(client.ip_string())
                    .details(serde_json::json!({"step": "password"})),
            )
            .await?;
            return Err(AuthError::InvalidCredentials);
        };
        // The ticket is bound to the hash actually stored (see `LoginTicket::credential`).
        let mut verified_hash = stored.as_ref().map(|p| p.hash.clone()).unwrap_or_default();
        if verified.needs_rehash
            && let Some(old) = stored
        {
            let new = self.hasher.hash(password).await?;
            let id = user.id;
            let new_hash = new.hash.clone();
            let upgraded = self
                .db
                .write(move |tx| users::upgrade_password(tx, id, &old.hash, &new, now))
                .await?;
            if upgraded {
                verified_hash = new_hash;
            }
        }
        let id = user.id;
        let counts = self.db.read(move |tx| users::counts(tx, id)).await?;
        let mut factors = Vec::new();
        if user.totp_enabled {
            factors.push(SecondFactor::Totp);
        }
        if counts.passkeys > 0 {
            factors.push(SecondFactor::Passkey);
        }
        if factors.is_empty() && self.settings.allow_password_only {
            self.account_limiter.record_success(&akey);
            return self
                .complete_login(
                    user.id,
                    "password",
                    None,
                    Some(sha256(verified_hash.as_bytes())),
                    existing_session,
                    client,
                )
                .await
                .map(|outcome| PasswordLogin::LoggedIn(Box::new(outcome)));
        }
        if factors.is_empty() {
            tracing::warn!(user = %user.id, "password account without a second factor cannot log in");
            return Err(AuthError::InvalidCredentials);
        }
        if counts.recovery_codes > 0 {
            factors.push(SecondFactor::RecoveryCode);
        }
        let ticket = format!("lt_{}", b64url(&random_bytes::<16>()?));
        let expires = now.saturating_add(CEREMONY_TTL);
        self.tickets
            .issue(
                ticket.clone(),
                LoginTicket {
                    user_id: user.id,
                    account_key: akey,
                    attempts: 0,
                    credential: sha256(verified_hash.as_bytes()),
                },
                expires,
                now,
            )
            .map_err(|_| AuthError::RateLimited {
                retry_after_secs: 60,
            })?;
        Ok(PasswordLogin::SecondFactor(
            LoginResult::SecondFactorRequired {
                second_factor: factors,
                login_ticket: ticket,
                expires,
            },
        ))
    }

    fn ticket_failure(&self, t: &LoginTicket, client: &ClientInfo) {
        let now = self.now();
        self.account_limiter.record_failure(&t.account_key, now);
        self.ip_limiter.record_failure(&client.ip_key(), now);
    }

    /// `POST /auth/totp/verify`: TOTP or recovery code after the password step.
    pub async fn verify_code(
        &self,
        ticket: &str,
        code: &str,
        method: CodeMethod,
        existing_session: Option<&str>,
        client: &ClientInfo,
    ) -> AuthResult<LoginOutcome> {
        let now = self.now();
        self.check_ip(client)?;
        let (t, claim) = self.claim_ticket(ticket, now, true)?;
        self.account_limiter.check(&t.account_key, now)?;
        let id = t.user_id;
        let user = self
            .db
            .read(move |tx| users::get(tx, id))
            .await?
            .filter(|u| u.active() && password_matches_ticket(u, &t))
            .ok_or(AuthError::CeremonyExpired)?;
        let failure_audit = |step: &str| {
            AuditRecord::failed(actions::LOGIN_FAILED, Some(id))
                .target(format!("user:{id}"))
                .ip(client.ip_string())
                .details(serde_json::json!({"step": step}))
        };
        match method {
            CodeMethod::Totp => {
                let secret = match (&user.totp_secret, user.totp_enabled) {
                    (Some(s), true) => self.secrets.open_totp(s)?,
                    _ => {
                        self.ticket_failure(&t, client);
                        self.audit(failure_audit("totp_not_enrolled")).await?;
                        return Err(AuthError::TotpInvalid);
                    }
                };
                let step = match totp::check(&secret, code, now, user.totp_last_step)? {
                    TotpCheck::Valid(step) => step,
                    TotpCheck::Invalid => {
                        self.ticket_failure(&t, client);
                        self.audit(failure_audit("totp")).await?;
                        return Err(AuthError::TotpInvalid);
                    }
                    TotpCheck::Reused => {
                        self.ticket_failure(&t, client);
                        self.audit(failure_audit("totp_reused")).await?;
                        return Err(AuthError::TotpReused);
                    }
                };
                // Consume the ticket before the time step, so a lost race (a newer
                // login superseded the ticket) does not burn the step.
                if !claim.take(now) {
                    return Err(AuthError::CeremonyExpired);
                }
                let consumed = self
                    .db
                    .write(move |tx| users::consume_totp_step(tx, id, step))
                    .await?;
                if !consumed {
                    self.ticket_failure(&t, client);
                    self.audit(failure_audit("totp_reused")).await?;
                    return Err(AuthError::TotpReused);
                }
            }
            CodeMethod::RecoveryCode => {
                let hash = code_hash(code);
                let unused = match hash {
                    Some(h) => {
                        self.db
                            .read(move |tx| recovery::is_unused(tx, id, &h))
                            .await?
                    }
                    None => false,
                };
                let Some(h) = hash.filter(|_| unused) else {
                    self.ticket_failure(&t, client);
                    self.audit(failure_audit("recovery_code")).await?;
                    return Err(AuthError::InvalidCredentials);
                };
                // The ticket first, then the code: a lost race never burns a code.
                if !claim.take(now) {
                    return Err(AuthError::CeremonyExpired);
                }
                let consumed = self
                    .db
                    .write(move |tx| {
                        let ok = recovery::consume(tx, id, &h, now)?;
                        if ok {
                            audit::record(
                                tx,
                                &AuditRecord::ok(actions::RECOVERY_CODE_USED, Some(id)),
                                now,
                            )?;
                        }
                        Ok::<_, AuthError>(ok)
                    })
                    .await?;
                if !consumed {
                    self.ticket_failure(&t, client);
                    self.audit(failure_audit("recovery_code")).await?;
                    return Err(AuthError::InvalidCredentials);
                }
            }
        }
        let method_name = match method {
            CodeMethod::Totp => "password+totp",
            CodeMethod::RecoveryCode => "password+recovery_code",
        };
        self.account_limiter.record_success(&t.account_key);
        self.complete_login(
            id,
            method_name,
            None,
            Some(t.credential),
            existing_session,
            client,
        )
        .await
    }

    /// `POST /auth/passkey/login/begin`.
    pub async fn passkey_login_begin(
        &self,
        login_ticket: Option<&str>,
        client: &ClientInfo,
    ) -> AuthResult<CeremonyResponse> {
        let now = self.now();
        self.check_ip(client)?;
        self.ceremony_ip_limiter.hit(&client.ip_key(), now)?;
        let (rcr, ceremony) = match login_ticket {
            None => {
                let (rcr, auth) = self
                    .webauthn
                    .start_discoverable_authentication()
                    .map_err(|e| AuthError::internal(format!("webauthn: {e}")))?;
                return Ok(CeremonyResponse {
                    options: request_options(rcr)?,
                    ceremony_id: self.new_discoverable_ceremony(auth)?,
                });
            }
            Some(ticket) => {
                let t = self.reserve_ticket_attempt(ticket, now)?;
                self.account_limiter.check(&t.account_key, now)?;
                let id = t.user_id;
                let keys = self.db.read(move |tx| passkeys::list(tx, id)).await?;
                if keys.is_empty() {
                    return Err(AuthError::Validation("this account has no passkey".into()));
                }
                let creds: Vec<_> = keys.into_iter().map(|k| k.passkey).collect();
                let (rcr, auth) = self
                    .webauthn
                    .start_passkey_authentication(&creds)
                    .map_err(|e| AuthError::internal(format!("webauthn: {e}")))?;
                (
                    rcr,
                    Ceremony::SecondFactorPasskey {
                        user_id: id,
                        ticket: ticket.to_owned(),
                        auth,
                    },
                )
            }
        };
        let options = request_options(rcr)?;
        Ok(CeremonyResponse {
            ceremony_id: self.new_ceremony(ceremony)?,
            options,
        })
    }

    /// `POST /auth/passkey/login/finish`.
    pub async fn passkey_login_finish(
        &self,
        ceremony_id: &str,
        credential: &WebAuthnJson,
        existing_session: Option<&str>,
        client: &ClientInfo,
    ) -> AuthResult<LoginOutcome> {
        let now = self.now();
        self.check_ip(client)?;
        let ceremony = self.take_ceremony(ceremony_id)?;
        let cred: PublicKeyCredential = parse_json(credential, "credential")?;
        let fail = |user: Option<UserId>, reason: &'static str| {
            self.ip_limiter.record_failure(&client.ip_key(), now);
            AuditRecord::failed(actions::LOGIN_FAILED, user)
                .ip(client.ip_string())
                .details(serde_json::json!({"step": "passkey", "reason": reason}))
        };
        // Second-factor logins hold their ticket until the assertion is verified.
        let mut ticket_claim = None;
        let (row, result, method) = match ceremony {
            Ceremony::DiscoverableLogin { auth } => {
                let (uuid, cred_id) =
                    match self.webauthn.identify_discoverable_authentication(&cred) {
                        Ok((u, c)) => (u, c.to_vec()),
                        Err(_) => {
                            self.audit(fail(None, "no_user_handle")).await?;
                            return Err(AuthError::InvalidCredentials);
                        }
                    };
                let found = self
                    .db
                    .read(move |tx| {
                        let Some(row) = passkeys::by_credential_id(tx, &cred_id)? else {
                            return Ok::<_, AuthError>(None);
                        };
                        let user = users::get(tx, row.user_id)?;
                        Ok(user.map(|u| (row, u)))
                    })
                    .await?;
                let Some((row, user)) = found
                    .filter(|(_, u)| u.active() && ct_eq(&u.webauthn_user_id, uuid.as_bytes()))
                else {
                    self.audit(fail(None, "unknown_credential")).await?;
                    return Err(AuthError::InvalidCredentials);
                };
                let result =
                    self.webauthn
                        .finish_discoverable_authentication_v2(&cred, auth, &row.passkey);
                (row, result.map(|r| (r, user)), "passkey")
            }
            Ceremony::SecondFactorPasskey {
                user_id,
                ticket,
                auth,
            } => {
                // The attempt was counted when the ceremony started.
                let (t, claim) = self.claim_ticket(&ticket, now, false)?;
                ticket_claim = Some((claim, t.credential));
                let cred_id = cred.get_credential_id().to_vec();
                let found = self
                    .db
                    .read(move |tx| {
                        let row = passkeys::by_credential_id(tx, &cred_id)?;
                        let user = users::get(tx, user_id)?;
                        Ok::<_, AuthError>(row.zip(user))
                    })
                    .await?;
                let Some((row, user)) = found.filter(|(r, u)| {
                    r.user_id == user_id && u.active() && password_matches_ticket(u, &t)
                }) else {
                    self.audit(fail(Some(user_id), "unknown_credential"))
                        .await?;
                    return Err(AuthError::InvalidCredentials);
                };
                let result = self.webauthn.finish_passkey_authentication(&cred, &auth);
                (row, result.map(|r| (r, user)), "password+passkey")
            }
            _ => return Err(AuthError::CeremonyExpired),
        };
        let (result, user) = match result {
            Ok(r) => r,
            Err(e) => {
                let reason = if matches!(e, WebauthnError::CredentialPossibleCompromise) {
                    self.audit(
                        AuditRecord::failed(actions::PASSKEY_COUNTER_REGRESSION, Some(row.user_id))
                            .target(format!("passkey:{}", row.id))
                            .ip(client.ip_string()),
                    )
                    .await?;
                    "counter_regression"
                } else {
                    "assertion"
                };
                tracing::debug!(error = ?e, "passkey assertion rejected");
                self.audit(fail(Some(row.user_id), reason)).await?;
                return Err(AuthError::InvalidCredentials);
            }
        };
        if !result.user_verified() {
            self.audit(fail(Some(row.user_id), "no_user_verification"))
                .await?;
            return Err(AuthError::InvalidCredentials);
        }
        let mut password_credential = None;
        if let Some((claim, credential)) = ticket_claim {
            if !claim.take(now) {
                return Err(AuthError::CeremonyExpired);
            }
            password_credential = Some(credential);
        }
        let mut updated = row.passkey.clone();
        let changed = updated.update_credential(&result) == Some(true);
        self.account_limiter
            .record_success(&account_key(&user.username));
        self.complete_login(
            user.id,
            method,
            Some((row, changed.then_some(updated))),
            password_credential,
            existing_session,
            client,
        )
        .await
    }

    /// Creates the session of a completed login. A valid session cookie of the same
    /// user is rotated in place (new token, `reauth_at = now`); one of another user
    /// is revoked. With `password_credential` (a password + second-factor login), the
    /// account must still have the password the ticket was issued for, checked in the
    /// same transaction that creates the session.
    async fn complete_login(
        &self,
        user_id: UserId,
        method: &'static str,
        passkey_use: Option<(passkeys::PasskeyRow, Option<webauthn_rs::prelude::Passkey>)>,
        password_credential: Option<[u8; 32]>,
        existing_session: Option<&str>,
        client: &ClientInfo,
    ) -> AuthResult<LoginOutcome> {
        let now = self.now();
        let (token, hash) = new_bearer_token(SESSION_PREFIX)?;
        let existing = existing_session.and_then(bearer_hash);
        let settings = self.settings.clone();
        let client = client.clone();
        let (user, session_id, max_age) = self
            .db
            .write(move |tx| {
                if let Some((row, updated)) = &passkey_use
                    && !passkeys::record_use(tx, row, updated.as_ref(), now)?
                {
                    return Err(AuthError::InvalidCredentials);
                }
                let user = users::get(tx, user_id)?
                    .filter(UserRow::active)
                    .ok_or(AuthError::InvalidCredentials)?;
                if let Some(credential) = &password_credential
                    && !password_has_credential(&user, credential)
                {
                    return Err(AuthError::CeremonyExpired);
                }
                // A rotated session keeps its absolute expiry: the cookie gets what is
                // left of it; a new session the full lifetime.
                let mut rotated = None;
                if let Some(old) = existing
                    && let Some((s, _)) = sessions::find_live(tx, &old, now)?
                {
                    let ends = if s.user_id == user_id {
                        sessions::rotate(
                            tx,
                            s.id,
                            &hash,
                            true,
                            now,
                            now.saturating_add(settings.session_idle),
                        )?
                    } else {
                        None
                    };
                    match ends {
                        Some(ends) => rotated = Some((s.id, sessions::remaining(ends, now))),
                        None => {
                            sessions::revoke(tx, s.id, s.user_id, now)?;
                        }
                    }
                }
                let (session_id, max_age) = match rotated {
                    Some(r) => r,
                    None => (
                        create_session(tx, user_id, &hash, &client, &settings, now)?,
                        settings.session_absolute,
                    ),
                };
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::LOGIN, Some(user_id))
                        .target(format!("session:{session_id}"))
                        .ip(client.ip_string())
                        .details(serde_json::json!({"method": method})),
                    now,
                )?;
                Ok((user, session_id, max_age))
            })
            .await?;
        tracing::info!(user = %user_id, session = %session_id, method, "login");
        Ok(LoginOutcome {
            user: user.info(),
            session_token: token,
            session_id,
            max_age,
        })
    }

    // ----- sessions -----------------------------------------------------------------

    /// Resolves a session cookie; `None` when unknown, expired or revoked.
    pub async fn resolve_session(&self, token: &str) -> AuthResult<Option<SessionAuth>> {
        let Some(hash) = token
            .starts_with(SESSION_PREFIX)
            .then(|| bearer_hash(token))
            .flatten()
        else {
            return Ok(None);
        };
        let now = self.now();
        let Some((s, role)) = self
            .db
            .read(move |tx| sessions::find_live(tx, &hash, now))
            .await?
        else {
            return Ok(None);
        };
        if now.as_unix_ms() - s.last_seen_at.as_unix_ms() >= SESSION_TOUCH_MS {
            let idle = now.saturating_add(self.settings.session_idle);
            let id = s.id;
            self.db
                .write(move |tx| sessions::touch(tx, id, now, idle))
                .await?;
        }
        Ok(Some(SessionAuth {
            session_id: s.id,
            user_id: s.user_id,
            role,
            reauth_at: s.reauth_at,
        }))
    }

    /// Whether `reauth_at` is within the re-authentication window.
    pub fn is_recent(&self, reauth_at: Timestamp) -> bool {
        reauth_at.saturating_add(self.settings.reauth_window) > self.now()
    }

    /// `POST /auth/logout` by cookie value: revokes that session even when it already
    /// expired (unknown or revoked cookies change nothing). Audited when a session was
    /// revoked.
    pub async fn logout_cookie(&self, token: &str, client: &ClientInfo) -> AuthResult<()> {
        let Some(hash) = token
            .starts_with(SESSION_PREFIX)
            .then(|| bearer_hash(token))
            .flatten()
        else {
            return Ok(());
        };
        let now = self.now();
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                if let Some((session, user_id)) = sessions::revoke_by_hash(tx, &hash, now)? {
                    audit::record(
                        tx,
                        &AuditRecord::ok(actions::LOGOUT, Some(user_id))
                            .target(format!("session:{session}"))
                            .ip(ip),
                        now,
                    )?;
                }
                Ok(())
            })
            .await
    }

    /// `POST /auth/logout`.
    pub async fn logout(
        &self,
        session: SessionId,
        user_id: UserId,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                sessions::revoke(tx, session, user_id, now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::LOGOUT, Some(user_id))
                        .target(format!("session:{session}"))
                        .ip(ip),
                    now,
                )
            })
            .await
    }

    /// `GET /account/sessions`.
    pub async fn list_sessions(
        &self,
        user_id: UserId,
        current: Option<SessionId>,
    ) -> AuthResult<Vec<SessionInfo>> {
        let now = self.now();
        let rows = self
            .db
            .read(move |tx| sessions::list(tx, user_id, now))
            .await?;
        Ok(rows
            .into_iter()
            .map(|s| SessionInfo {
                current: Some(s.id) == current,
                id: s.id,
                created_at: s.created_at,
                last_seen_at: s.last_seen_at,
                user_agent: s.user_agent,
                ip: s.ip,
            })
            .collect())
    }

    /// `DELETE /account/sessions/{id}`.
    pub async fn revoke_session(
        &self,
        user_id: UserId,
        id: SessionId,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                if !sessions::revoke(tx, id, user_id, now)? {
                    return Err(AuthError::NotFound);
                }
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::SESSION_REVOKED, Some(user_id))
                        .target(format!("session:{id}"))
                        .ip(ip),
                    now,
                )
            })
            .await
    }

    // ----- account ------------------------------------------------------------------

    /// `GET /account`.
    pub async fn account(&self, user_id: UserId) -> AuthResult<AccountResponse> {
        self.db.read(move |tx| account_response(tx, user_id)).await
    }

    /// `PATCH /account`. Password changes require `recent` (a strong authentication
    /// within the re-authentication window); they revoke every other session of the
    /// user and rotate the id of the calling one (DESIGN.md §10 "rotation on privilege
    /// change"), returned in [`AccountUpdate::rotated_session`].
    pub async fn update_account(
        &self,
        user_id: UserId,
        session: Option<SessionId>,
        req: UpdateAccountRequest,
        recent: bool,
        client: &ClientInfo,
    ) -> AuthResult<AccountUpdate> {
        let now = self.now();
        let display = req
            .display_name
            .as_deref()
            .map(users::validate_display_name)
            .transpose()?;
        let remove = req.remove_password == Some(true);
        if remove && req.new_password.is_some() {
            return Err(AuthError::Validation(
                "new_password and remove_password are exclusive".into(),
            ));
        }
        if (remove || req.new_password.is_some()) && !recent {
            return Err(AuthError::ReauthRequired);
        }
        let new_hash = match &req.new_password {
            Some(p) => {
                validate_new_password(p)?;
                Some(self.hasher.hash(p).await?)
            }
            None => None,
        };
        let ip = client.ip_string();
        let changes_password = new_hash.is_some() || remove;
        // With `allow_password_only` a password may stand alone, so such an account can
        // still change (not remove) its password.
        let bare_password_ok = self.settings.allow_password_only && new_hash.is_some();
        let fresh = match (changes_password, session) {
            (true, Some(_)) => Some(new_bearer_token(SESSION_PREFIX)?),
            _ => None,
        };
        let fresh_hash = fresh.as_ref().map(|(_, h)| *h);
        let idle = now.saturating_add(self.settings.session_idle);
        let (account, rotated) = self
            .db
            .write(move |tx| {
                if let Some(name) = &display {
                    users::set_display_name(tx, user_id, name, now)?;
                }
                let mut rotated = None;
                if changes_password {
                    users::set_password(tx, user_id, new_hash.as_ref(), now)?;
                    if !bare_password_ok && !users::has_login_path(tx, user_id)? {
                        return Err(AuthError::Conflict(
                            "a password needs TOTP or a passkey as second factor; removing it needs a passkey".into(),
                        ));
                    }
                    sessions::revoke_all(tx, user_id, session, now)?;
                    if let (Some(id), Some(hash)) = (session, &fresh_hash) {
                        rotated = sessions::rotate(tx, id, hash, false, now, idle)?
                            .map(|ends| sessions::remaining(ends, now));
                    }
                    audit::record(
                        tx,
                        &AuditRecord::ok(actions::PASSWORD_CHANGED, Some(user_id))
                            .ip(ip)
                            .details(serde_json::json!({"removed": remove})),
                        now,
                    )?;
                }
                Ok((account_response(tx, user_id)?, rotated))
            })
            .await?;
        Ok(AccountUpdate {
            account,
            rotated_session: fresh.zip(rotated).map(|((token, _), left)| (token, left)),
        })
    }

    /// `GET /account/passkeys`.
    pub async fn list_passkeys(&self, user_id: UserId) -> AuthResult<Vec<PasskeyInfo>> {
        let rows = self.db.read(move |tx| passkeys::list(tx, user_id)).await?;
        Ok(rows.iter().map(passkey_info).collect())
    }

    /// `POST /account/passkeys/begin`.
    pub async fn passkey_register_begin(
        &self,
        user_id: UserId,
        name: &str,
    ) -> AuthResult<CeremonyResponse> {
        self.ceremony_ip_limiter
            .hit(&format!("user:{user_id}"), self.now())?;
        let name = passkeys::validate_name(name)?;
        let (user, existing) = self
            .db
            .read(move |tx| {
                Ok::<_, AuthError>((users::get(tx, user_id)?, passkeys::list(tx, user_id)?))
            })
            .await?;
        let user = user.ok_or(AuthError::NotFound)?;
        let uuid = Uuid::from_slice(&user.webauthn_user_id)
            .map_err(|_| AuthError::internal("bad webauthn user id"))?;
        let exclude = existing
            .iter()
            .map(|k| k.passkey.cred_id().clone())
            .collect();
        let (ccr, reg) = self
            .webauthn
            .start_passkey_registration(uuid, &user.username, &user.display_name, Some(exclude))
            .map_err(|e| AuthError::internal(format!("webauthn: {e}")))?;
        let options = creation_options(ccr)?;
        Ok(CeremonyResponse {
            ceremony_id: self.new_ceremony(Ceremony::RegisterPasskey { user_id, name, reg })?,
            options,
        })
    }

    /// `POST /account/passkeys`.
    pub async fn passkey_register_finish(
        &self,
        user_id: UserId,
        ceremony_id: &str,
        credential: &WebAuthnJson,
        client: &ClientInfo,
    ) -> AuthResult<PasskeyInfo> {
        let now = self.now();
        let Ceremony::RegisterPasskey {
            user_id: owner,
            name,
            reg,
        } = self.take_ceremony(ceremony_id)?
        else {
            return Err(AuthError::CeremonyExpired);
        };
        if owner != user_id {
            return Err(AuthError::CeremonyExpired);
        }
        let rpkc: RegisterPublicKeyCredential = parse_json(credential, "credential")?;
        let pk = self
            .webauthn
            .finish_passkey_registration(&rpkc, &reg)
            .map_err(|e| webauthn_failed(&e))?;
        let ip = client.ip_string();
        let row = self
            .db
            .write(move |tx| {
                let row = passkeys::insert(tx, user_id, &name, &pk, now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::PASSKEY_ADDED, Some(user_id))
                        .target(format!("passkey:{}", row.id))
                        .ip(ip),
                    now,
                )?;
                Ok::<_, AuthError>(row)
            })
            .await?;
        Ok(passkey_info(&row))
    }

    /// `DELETE /account/passkeys/{id}` (never the last factor).
    pub async fn delete_passkey(
        &self,
        user_id: UserId,
        id: PasskeyId,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                if !passkeys::delete(tx, id, user_id)? {
                    return Err(AuthError::NotFound);
                }
                if !users::has_login_path(tx, user_id)? {
                    return Err(AuthError::Conflict(
                        "cannot remove the last login factor".into(),
                    ));
                }
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::PASSKEY_REMOVED, Some(user_id))
                        .target(format!("passkey:{id}"))
                        .ip(ip),
                    now,
                )
            })
            .await
    }

    /// `POST /account/totp/begin`.
    pub async fn totp_begin(&self, user_id: UserId) -> AuthResult<TotpBeginResponse> {
        self.ceremony_ip_limiter
            .hit(&format!("user:{user_id}"), self.now())?;
        let user = self.user(user_id).await?.ok_or(AuthError::NotFound)?;
        let secret = totp::new_secret()?;
        let totp = totp::provisioning(&secret, &user.username)?;
        Ok(TotpBeginResponse {
            ceremony_id: self.new_ceremony(Ceremony::TotpEnroll { user_id, secret })?,
            totp,
        })
    }

    /// `POST /account/totp/confirm`.
    pub async fn totp_confirm(
        &self,
        user_id: UserId,
        ceremony_id: &str,
        code: &str,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let Ceremony::TotpEnroll {
            user_id: owner,
            secret,
        } = self.take_ceremony(ceremony_id)?
        else {
            return Err(AuthError::CeremonyExpired);
        };
        if owner != user_id {
            return Err(AuthError::CeremonyExpired);
        }
        let TotpCheck::Valid(step) = totp::check(&secret, code, now, None)? else {
            return Err(AuthError::TotpInvalid);
        };
        let sealed = self.secrets.seal_totp(&secret)?;
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                users::get(tx, user_id)?.ok_or(AuthError::NotFound)?;
                users::set_totp(tx, user_id, Some((&sealed, step)), now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::TOTP_ENABLED, Some(user_id)).ip(ip),
                    now,
                )
            })
            .await
    }

    /// `DELETE /account/totp` (never the last factor).
    pub async fn totp_delete(&self, user_id: UserId, client: &ClientInfo) -> AuthResult<()> {
        let now = self.now();
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                users::set_totp(tx, user_id, None, now)?;
                if !users::has_login_path(tx, user_id)? {
                    return Err(AuthError::Conflict(
                        "cannot remove TOTP: it is the password's only second factor".into(),
                    ));
                }
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::TOTP_REMOVED, Some(user_id)).ip(ip),
                    now,
                )
            })
            .await
    }

    /// `POST /account/recovery-codes`.
    pub async fn regenerate_recovery_codes(
        &self,
        user_id: UserId,
        client: &ClientInfo,
    ) -> AuthResult<Vec<String>> {
        let now = self.now();
        let (codes, hashes) = recovery::generate()?;
        let ip = client.ip_string();
        self.db
            .write(move |tx| {
                users::get(tx, user_id)?.ok_or(AuthError::NotFound)?;
                recovery::replace(tx, user_id, &hashes, now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::RECOVERY_CODES_REGENERATED, Some(user_id)).ip(ip),
                    now,
                )
            })
            .await?;
        Ok(codes)
    }

    // ----- devices ------------------------------------------------------------------

    /// `GET /account/devices`.
    pub async fn list_devices(&self, user_id: UserId) -> AuthResult<Vec<DeviceInfo>> {
        let rows = self.db.read(move |tx| devices::list(tx, user_id)).await?;
        Ok(rows
            .into_iter()
            .map(|d| DeviceInfo {
                id: d.id,
                name: d.name,
                platform: d.platform,
                scopes: d.scopes,
                created_at: d.created_at,
                last_seen_at: d.last_seen_at,
                attested: d.attested,
            })
            .collect())
    }

    /// `DELETE /account/devices/{id}`.
    pub async fn revoke_device(
        &self,
        user_id: UserId,
        id: DeviceId,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let actor = Actor {
            user_id: Some(user_id),
            ip: client.ip_string(),
        };
        self.db
            .write(move |tx| admin::revoke_device(tx, &actor, id, Some(user_id), now))
            .await
    }

    /// `POST /account/devices/pairing`. Scopes above the creator's role are refused
    /// (`forbidden`, see [`pairing_scope_min_role`]).
    pub async fn create_pairing(
        &self,
        user_id: UserId,
        req: CreatePairingRequest,
        client: &ClientInfo,
    ) -> AuthResult<PairingResponse> {
        let now = self.now();
        let scopes = req.scopes.unwrap_or_else(default_device_scopes);
        if scopes.is_empty() {
            return Err(AuthError::Validation(
                "a device needs at least one scope".into(),
            ));
        }
        let raw = random_bytes::<16>()?;
        let code = base32(&raw);
        let hash = sha256(code.as_bytes());
        let expires = now.saturating_add(PAIRING_TTL);
        let ip = client.ip_string();
        let scopes2 = scopes.clone();
        self.db
            .write(move |tx| {
                let user = users::get(tx, user_id)?.ok_or(AuthError::NotFound)?;
                // A device never gets more than its creator could grant (see
                // [`pairing_scope_min_role`]); its effective access is still capped by
                // the user's role at request time.
                if let Some(s) = scopes2
                    .iter()
                    .find(|s| user.role < pairing_scope_min_role(**s))
                {
                    return Err(AuthError::Forbidden(format!(
                        "the {s} scope can only be granted by a user with role {}",
                        pairing_scope_min_role(*s)
                    )));
                }
                devices::insert_pairing(tx, user_id, &hash, &scopes2, now, expires)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::PAIRING_CREATED, Some(user_id))
                        .ip(ip)
                        .details(serde_json::json!({"scopes": scopes2})),
                    now,
                )
            })
            .await?;
        let server_url = self.settings.public_origin();
        let server_enc: String =
            url::form_urlencoded::byte_serialize(server_url.as_bytes()).collect();
        let qr_payload = format!("gallery-pair:v1?server={server_enc}&code={code}");
        Ok(PairingResponse {
            qr_svg: crate::qr::svg(&qr_payload)?,
            qr_payload,
            code,
            expires,
            server_url,
        })
    }

    /// Checks the DPoP proof of `/devices/pair` and `/devices/token` (per-IP request
    /// limit first, then the full proof check without an access token). The proof is
    /// recorded in the replay cache by [`AuthService::pair_device`] /
    /// [`AuthService::device_token`] once its key or code is known to be good.
    pub fn verify_device_proof(
        &self,
        proof: &str,
        method: &str,
        htu: &str,
        client: &ClientInfo,
    ) -> AuthResult<Proof> {
        let now = self.now();
        self.device_ip_limiter.hit(&client.ip_key(), now)?;
        self.dpop.check(
            proof,
            &DpopRequest {
                method,
                htu,
                access_token: None,
            },
            now,
        )
    }

    /// The `DPoP-Nonce` to attach to responses of DPoP requests.
    pub fn current_dpop_nonce(&self) -> AuthResult<String> {
        self.dpop.current_nonce(self.now())
    }

    fn issue_access_token(
        &self,
        tx: &Connection,
        device: DeviceId,
        scopes: DeviceScopes,
        now: Timestamp,
    ) -> AuthResult<DeviceTokenResponse> {
        let (token, hash) = new_bearer_token(ACCESS_TOKEN_PREFIX)?;
        devices::insert_token(
            tx,
            device,
            &hash,
            now,
            now.saturating_add(self.settings.device_token_ttl),
        )?;
        Ok(DeviceTokenResponse {
            access_token: token,
            token_type: "DPoP".into(),
            expires_in: u32::try_from(self.settings.device_token_ttl.as_secs()).unwrap_or(u32::MAX),
            scopes,
        })
    }

    /// `POST /devices/pair` with a verified proof.
    pub async fn pair_device(
        self: &Arc<Self>,
        proof: &Proof,
        req: PairDeviceRequest,
        client: &ClientInfo,
    ) -> AuthResult<PairDeviceResponse> {
        let now = self.now();
        let key = PublicJwk::from_wire(&req.public_key_jwk)
            .map_err(|_| AuthError::Validation("public_key_jwk is not a valid P-256 key".into()))?;
        if key != proof.jwk {
            return Err(AuthError::InvalidDpopProof(
                "public_key_jwk differs from the proof key",
            ));
        }
        let name = devices::validate_name(&req.name)?;
        let Some(code) = crate::crypto::normalize_code(&req.code).filter(|c| c.len() == 26) else {
            self.ip_limiter.record_failure(&client.ip_key(), now);
            return Err(AuthError::PairingCodeInvalid);
        };
        self.check_ip(client)?;
        let hash = sha256(code.as_bytes());
        let jkt = proof.jkt.clone();
        let jwk_json = key.canonical_json();
        let ip = client.ip_string();
        let this = self.clone();
        let proof = proof.clone();
        let r = self
            .db
            .write(move |tx| {
                let Some(pairing) = devices::find_pairing(tx, &hash, now)? else {
                    audit::record(
                        tx,
                        &AuditRecord::failed(actions::PAIRING_FAILED, None).ip(ip),
                        now,
                    )?;
                    return Ok(Err(AuthError::PairingCodeInvalid));
                };
                // A code of a disabled (or not enrolled) owner fails like an unknown one:
                // audited here, counted against the client's IP below.
                let Some(user) = users::get(tx, pairing.user_id)?.filter(UserRow::active) else {
                    audit::record(
                        tx,
                        &AuditRecord::failed(actions::PAIRING_FAILED, Some(pairing.user_id)).ip(ip),
                        now,
                    )?;
                    return Ok(Err(AuthError::PairingCodeInvalid));
                };
                this.dpop.commit(&proof, now)?;
                if devices::by_jkt(tx, &jkt)?.is_some() {
                    return Err(AuthError::AlreadyExists(
                        "this device key is already registered".into(),
                    ));
                }
                let device = devices::insert(
                    tx,
                    &devices::NewDevice {
                        user_id: user.id,
                        name: &name,
                        platform: req.platform,
                        jwk_json: &jwk_json,
                        jkt: &jkt,
                        scopes: &pairing.scopes,
                    },
                    now,
                )?;
                if !devices::consume_pairing(tx, pairing.id, device, now)? {
                    return Err(AuthError::PairingCodeInvalid);
                }
                let token = this.issue_access_token(tx, device, pairing.scopes.clone(), now)?;
                audit::record(
                    tx,
                    &AuditRecord::ok(actions::DEVICE_PAIRED, Some(user.id))
                        .device(device)
                        .target(format!("device:{device}"))
                        .ip(ip)
                        .details(
                            serde_json::json!({"platform": req.platform, "scopes": pairing.scopes}),
                        ),
                    now,
                )?;
                Ok(Ok(PairDeviceResponse {
                    device_id: device,
                    user: user.info(),
                    token,
                }))
            })
            .await?;
        match &r {
            Ok(p) => tracing::info!(user = %p.user.id, device = %p.device_id, "device paired"),
            Err(_) => self.ip_limiter.record_failure(&client.ip_key(), now),
        }
        r
    }

    /// `POST /devices/token` with a verified proof.
    pub async fn device_token(self: &Arc<Self>, proof: &Proof) -> AuthResult<DeviceTokenResponse> {
        let now = self.now();
        let jkt = proof.jkt.clone();
        let this = self.clone();
        let proof = proof.clone();
        self.db
            .write(move |tx| {
                let owner = devices::owner_by_jkt(tx, &jkt)?
                    .filter(|o| !o.device.revoked && o.user_active)
                    .ok_or(AuthError::DeviceRevoked)?;
                this.dpop.commit(&proof, now)?;
                devices::touch(tx, owner.device.id, now, 0)?;
                this.issue_access_token(tx, owner.device.id, owner.device.scopes, now)
            })
            .await
    }

    /// Authenticates an API call carrying `Authorization: DPoP <token>` and a proof.
    pub async fn authenticate_device(
        &self,
        access_token: &str,
        proof: &str,
        method: &str,
        htu: &str,
    ) -> AuthResult<Principal> {
        let now = self.now();
        let p = self.dpop.check(
            proof,
            &DpopRequest {
                method,
                htu,
                access_token: Some(access_token),
            },
            now,
        )?;
        let hash = access_token
            .starts_with(ACCESS_TOKEN_PREFIX)
            .then(|| bearer_hash(access_token))
            .flatten()
            .ok_or(AuthError::InvalidToken)?;
        let owner = self
            .db
            .read(move |tx| devices::owner_by_token(tx, &hash, now))
            .await?
            .ok_or(AuthError::InvalidToken)?;
        if owner.device.revoked || !owner.user_active {
            return Err(AuthError::DeviceRevoked);
        }
        if !ct_eq(owner.device.jkt.as_bytes(), p.jkt.as_bytes()) {
            return Err(AuthError::InvalidToken);
        }
        self.dpop.commit(&p, now)?;
        if devices::needs_touch(&owner.device, now, DEVICE_TOUCH_MS) {
            let id = owner.device.id;
            self.db
                .write(move |tx| devices::touch(tx, id, now, DEVICE_TOUCH_MS))
                .await?;
        }
        Ok(Principal {
            user_id: owner.device.user_id,
            role: owner.role,
            device: Some(DevicePrincipal {
                id: owner.device.id,
                scopes: owner.device.scopes,
            }),
        })
    }

    // ----- administration -----------------------------------------------------------

    /// `GET /admin/users`.
    pub async fn admin_list_users(&self, q: PageQuery) -> AuthResult<Page<AdminUser>> {
        self.db.read(move |tx| admin::list_users(tx, &q)).await
    }

    /// `GET /admin/users/{id}`.
    pub async fn admin_get_user(&self, id: UserId) -> AuthResult<AdminUser> {
        self.db
            .read(move |tx| {
                let u = users::get(tx, id)?.ok_or(AuthError::NotFound)?;
                admin::admin_user(tx, &u)
            })
            .await
    }

    /// `POST /admin/users`.
    pub async fn admin_create_user(
        &self,
        actor: UserId,
        req: CreateUserRequest,
        client: &ClientInfo,
    ) -> AuthResult<CreateUserResponse> {
        let now = self.now();
        let actor = Actor {
            user_id: Some(actor),
            ip: client.ip_string(),
        };
        self.db
            .write(move |tx| {
                let (u, inv) = admin::create_user(
                    tx,
                    &actor,
                    &req.username,
                    &req.display_name,
                    req.role,
                    now,
                )?;
                Ok(CreateUserResponse {
                    user: admin::admin_user(tx, &u)?,
                    invitation_token: inv.token,
                    expires: inv.expires,
                })
            })
            .await
    }

    /// `PATCH /admin/users/{id}`.
    pub async fn admin_update_user(
        &self,
        actor: UserId,
        id: UserId,
        req: UpdateUserRequest,
        client: &ClientInfo,
    ) -> AuthResult<AdminUser> {
        let now = self.now();
        let actor = Actor {
            user_id: Some(actor),
            ip: client.ip_string(),
        };
        self.db
            .write(move |tx| {
                let u = admin::update_user(tx, &actor, id, &req, now)?;
                admin::admin_user(tx, &u)
            })
            .await
    }

    /// `DELETE /admin/users/{id}`.
    pub async fn admin_delete_user(
        &self,
        actor: UserId,
        id: UserId,
        client: &ClientInfo,
    ) -> AuthResult<()> {
        let now = self.now();
        let actor = Actor {
            user_id: Some(actor),
            ip: client.ip_string(),
        };
        self.db
            .write(move |tx| admin::delete_user(tx, &actor, id, now))
            .await
    }

    /// `GET /admin/audit`.
    pub async fn admin_audit(&self, q: AuditQuery) -> AuthResult<Page<AuditEntry>> {
        self.db.read(move |tx| audit::list(tx, &q)).await
    }
}

/// Whether the account still has the password a login ticket was issued for.
fn password_matches_ticket(user: &UserRow, t: &LoginTicket) -> bool {
    password_has_credential(user, &t.credential)
}

/// Whether the account's password hash fingerprint is `credential`.
fn password_has_credential(user: &UserRow, credential: &[u8; 32]) -> bool {
    user.password
        .as_ref()
        .is_some_and(|p| ct_eq(&sha256(p.hash.as_bytes()), credential))
}

/// The least role a user needs to create a pairing code granting `scope`:
///
/// | Scope | Least role | Why |
/// |---|---|---|
/// | `people` | viewer | lists people; its link writes still need editor per request |
/// | `upload`, `sync` | editor | they change the library |
/// | `library` | admin | full library access from a phone is an admin decision |
pub fn pairing_scope_min_role(scope: DeviceScope) -> Role {
    match scope {
        DeviceScope::People => Role::Viewer,
        DeviceScope::Upload | DeviceScope::Sync => Role::Editor,
        DeviceScope::Library => Role::Admin,
    }
}

/// See [`AuthService::check_secrets`].
pub fn check_secret_usage(
    secrets: &Secrets,
    pepper_versions: &[u32],
    sealed_totp: Option<&[u8]>,
) -> AuthResult<()> {
    if let Some(v) = pepper_versions
        .iter()
        .find(|v| secrets.pepper(**v).is_none())
    {
        return Err(AuthError::internal(format!(
            "password hashes use pepper version {v}, which is not loaded (auth.pepper_file / credential gallery-pepper)"
        )));
    }
    if let Some(sample) = sealed_totp {
        if !secrets.has_totp_key() {
            return Err(AuthError::internal(
                "TOTP secrets are encrypted but no TOTP key is loaded (auth.totp_key_file / credential gallery-totp-key)",
            ));
        }
        // A key of the right shape but different material would fail every login.
        if secrets.open_totp(sample).is_err() {
            return Err(AuthError::internal(
                "stored TOTP secrets do not decrypt with the loaded TOTP key (auth.totp_key_file / credential gallery-totp-key)",
            ));
        }
    }
    Ok(())
}

fn create_session(
    tx: &Connection,
    user_id: UserId,
    hash: &[u8; 32],
    client: &ClientInfo,
    settings: &AuthSettings,
    now: Timestamp,
) -> AuthResult<SessionId> {
    let ua = client.user_agent();
    let ip = client.ip_string();
    sessions::create(
        tx,
        &sessions::NewSession {
            user_id,
            token_hash: hash,
            user_agent: ua.as_deref(),
            ip: ip.as_deref(),
            idle_expires_at: now.saturating_add(settings.session_idle),
            absolute_expires_at: now.saturating_add(settings.session_absolute),
        },
        now,
    )
}

fn account_response(tx: &Connection, user_id: UserId) -> AuthResult<AccountResponse> {
    let u = users::get(tx, user_id)?.ok_or(AuthError::NotFound)?;
    let c = users::counts(tx, user_id)?;
    Ok(AccountResponse {
        user: u.info(),
        has_password: u.password.is_some(),
        totp_enabled: u.totp_enabled,
        passkey_count: c.passkeys,
        recovery_codes_remaining: c.recovery_codes,
        created_at: u.created_at,
    })
}

fn passkey_info(r: &passkeys::PasskeyRow) -> PasskeyInfo {
    PasskeyInfo {
        id: r.id,
        name: r.name.clone(),
        created_at: r.created_at,
        last_used_at: r.last_used_at,
        backed_up: r.backed_up,
    }
}
