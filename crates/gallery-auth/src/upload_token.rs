//! Upload tokens (DESIGN.md §9.4, `docs/PROTOCOL.md` §6.2): a random single-purpose
//! bearer secret scoped to one upload id, valid about 24 h, stored only as SHA-256 in
//! `uploads.token_hash`. This module only issues and checks tokens; the ingest
//! package stores the hash with its upload row and passes the row's values back to
//! [`verify`]. Lookups by hash go through the table's unique index, so the hash
//! comparison here exists for callers that fetch the row by upload id.

use std::time::Duration;

use gallery_types::Timestamp;

use crate::crypto::{bearer_hash, ct_eq, new_bearer_token};
use crate::error::AuthResult;

/// Prefix of upload tokens (URL-safe, ≤ 128 characters in total).
pub const PREFIX: &str = "gut_";

/// A freshly issued token.
#[derive(Debug, Clone)]
pub struct IssuedUploadToken {
    /// The token for the `Upload-Token` response header (shown once).
    pub token: String,
    /// SHA-256 to store in `uploads.token_hash`.
    pub hash: [u8; 32],
    /// Expiry to store in `uploads.expires_at`.
    pub expires: Timestamp,
}

/// Issues a token valid for `ttl` from `now`.
pub fn issue(now: Timestamp, ttl: Duration) -> AuthResult<IssuedUploadToken> {
    let (token, hash) = new_bearer_token(PREFIX)?;
    Ok(IssuedUploadToken {
        token,
        hash,
        expires: now.saturating_add(ttl),
    })
}

/// The hash to look a presented token up by; `None` for malformed input.
pub fn hash(presented: &str) -> Option<[u8; 32]> {
    presented
        .starts_with(PREFIX)
        .then(|| bearer_hash(presented))
        .flatten()
}

/// Why a presented token is not accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UploadTokenError {
    /// Missing, wrong, re-issued, or for another upload (`401 upload_token_invalid`).
    #[error("upload token invalid")]
    Invalid,
    /// The upload expired (`410 upload_expired`).
    #[error("upload expired")]
    Expired,
}

/// Checks `presented` against the upload row's stored hash (`None` once the token was
/// revoked or re-issued) and expiry.
pub fn verify(
    presented: &str,
    stored_hash: Option<&[u8]>,
    expires: Timestamp,
    now: Timestamp,
) -> Result<(), UploadTokenError> {
    let (Some(h), Some(stored)) = (hash(presented), stored_hash) else {
        return Err(UploadTokenError::Invalid);
    };
    if !ct_eq(&h, stored) {
        return Err(UploadTokenError::Invalid);
    }
    if expires <= now {
        return Err(UploadTokenError::Expired);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_verify() {
        let now = Timestamp::from_unix_secs(1000);
        let t = issue(now, Duration::from_secs(86_400)).unwrap();
        assert!(t.token.starts_with(PREFIX) && t.token.len() <= 128);
        assert_eq!(hash(&t.token), Some(t.hash));
        assert_eq!(verify(&t.token, Some(&t.hash), t.expires, now), Ok(()));
        assert_eq!(
            verify("gut_other", Some(&t.hash), t.expires, now),
            Err(UploadTokenError::Invalid)
        );
        assert_eq!(
            verify(&t.token, None, t.expires, now),
            Err(UploadTokenError::Invalid)
        );
        assert_eq!(
            verify(&t.token, Some(&t.hash), t.expires, t.expires),
            Err(UploadTokenError::Expired)
        );
        assert_eq!(hash("gat_x"), None);
    }
}
