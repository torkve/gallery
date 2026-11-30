//! Errors of the authentication domain. `gallery-server` maps each variant to an API
//! error code; the messages here are safe to show to clients.

/// An authentication or authorisation failure, or an internal error.
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// Unknown user or wrong password / code (uniform for both).
    #[error("invalid credentials")]
    InvalidCredentials,
    /// The ceremony or login ticket is unknown, used or expired.
    #[error("the ceremony or login ticket is unknown, used or expired")]
    CeremonyExpired,
    /// Wrong TOTP code.
    #[error("invalid TOTP code")]
    TotpInvalid,
    /// TOTP code of an already used time step.
    #[error("TOTP code already used")]
    TotpReused,
    /// A sensitive operation needs a recent re-authentication.
    #[error("recent re-authentication required")]
    ReauthRequired,
    /// First-run setup was already completed.
    #[error("setup was already completed")]
    SetupComplete,
    /// Setup or invitation token wrong or expired.
    #[error("invalid or expired setup token")]
    InvalidSetupToken,
    /// Device access token unknown, expired, revoked or bound to another key.
    #[error("invalid access token")]
    InvalidToken,
    /// DPoP proof missing or invalid.
    #[error("invalid DPoP proof: {0}")]
    InvalidDpopProof(&'static str),
    /// The proof lacks a valid server nonce; retry with `nonce`.
    #[error("use the DPoP nonce from the DPoP-Nonce header")]
    UseDpopNonce {
        /// A fresh nonce for the retry.
        nonce: String,
    },
    /// The device is revoked, unknown or its user is disabled.
    #[error("device revoked")]
    DeviceRevoked,
    /// Pairing code unknown, used or expired (uniform).
    #[error("invalid pairing code")]
    PairingCodeInvalid,
    /// No such resource (or not visible to the caller).
    #[error("not found")]
    NotFound,
    /// A name or key is already taken.
    #[error("{0}")]
    AlreadyExists(String),
    /// Semantically invalid input.
    #[error("{0}")]
    Validation(String),
    /// The operation conflicts with the current state (e.g. removing the last factor).
    #[error("{0}")]
    Conflict(String),
    /// Authenticated, but not allowed.
    #[error("{0}")]
    Forbidden(String),
    /// Too many attempts; retry after the given number of seconds.
    #[error("too many attempts")]
    RateLimited {
        /// Seconds to wait.
        retry_after_secs: u64,
    },
    /// The server is overloaded (password hashing queue full).
    #[error("server busy")]
    Busy,
    /// Database error.
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
    /// Unexpected internal failure (details are logged, never sent).
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<gallery_db::rusqlite::Error> for AuthError {
    fn from(e: gallery_db::rusqlite::Error) -> Self {
        AuthError::Db(gallery_db::Error::Sqlite(e))
    }
}

impl From<serde_json::Error> for AuthError {
    fn from(e: serde_json::Error) -> Self {
        AuthError::Db(gallery_db::Error::Json(e))
    }
}

impl AuthError {
    /// An internal error with a message for the log.
    pub fn internal(msg: impl std::fmt::Display) -> AuthError {
        AuthError::Internal(msg.to_string())
    }
}

/// Result alias of this crate.
pub type AuthResult<T> = Result<T, AuthError>;
