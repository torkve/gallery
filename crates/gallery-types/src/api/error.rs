//! Error codes and the error envelope: `{"error": {"code": "snake_case", "message": "…"}}`.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::example::Example;

string_enum! {
    /// Machine-readable error code. Each code has exactly one HTTP status
    /// ([`ErrorCode::http_status`]); clients switch on the code, not on the status.
    pub enum ErrorCode {
        /// 400: malformed request (syntax, missing field, wrong type).
        BadRequest => "bad_request",
        /// 422: well-formed but semantically invalid input.
        ValidationFailed => "validation_failed",
        /// 400: the `cursor` parameter is not one the server issued.
        InvalidCursor => "invalid_cursor",
        /// 401: no valid session or access token.
        Unauthenticated => "unauthenticated",
        /// 401: unknown user or wrong password/code (uniform for both).
        InvalidCredentials => "invalid_credentials",
        /// 401: the login ticket or WebAuthn ceremony is unknown, used or expired.
        CeremonyExpired => "ceremony_expired",
        /// 401: TOTP code wrong.
        TotpInvalid => "totp_invalid",
        /// 401: TOTP code for an already used time step.
        TotpReused => "totp_reused",
        /// 403: the operation needs a recent re-authentication.
        ReauthRequired => "reauth_required",
        /// 409: first-run setup has not been completed yet.
        SetupRequired => "setup_required",
        /// 409: setup was already completed.
        SetupComplete => "setup_complete",
        /// 401: setup or invitation token wrong or expired.
        InvalidSetupToken => "invalid_setup_token",
        /// 403: `Origin` / `X-Requested-With` check failed.
        CsrfRejected => "csrf_rejected",
        /// 403: authenticated, but the role is insufficient.
        Forbidden => "forbidden",
        /// 403: device token lacks the required scope.
        ScopeMissing => "scope_missing",
        /// 401: access token unknown, expired or revoked (`WWW-Authenticate: DPoP error="invalid_token"`).
        InvalidToken => "invalid_token",
        /// 401: DPoP proof missing or invalid (RFC 9449 `invalid_dpop_proof`).
        InvalidDpopProof => "invalid_dpop_proof",
        /// 401: retry with the nonce from the `DPoP-Nonce` response header (RFC 9449).
        UseDpopNonce => "use_dpop_nonce",
        /// 401: the device was revoked; pair again.
        DeviceRevoked => "device_revoked",
        /// 401: pairing code unknown, used or expired (uniform).
        PairingCodeInvalid => "pairing_code_invalid",
        /// 401: `Upload-Token` missing, wrong, or not for this upload.
        UploadTokenInvalid => "upload_token_invalid",
        /// 409: `Upload-Offset` differs from the server's offset (body `details.offset`).
        UploadOffsetMismatch => "upload_offset_mismatch",
        /// 409: `finish` before all bytes arrived (body `details.offset`).
        UploadIncomplete => "upload_incomplete",
        /// 422: received bytes do not hash to the declared SHA-256; the upload is discarded.
        UploadHashMismatch => "upload_hash_mismatch",
        /// 413: bytes beyond the declared size, or the declared size exceeds the limit.
        UploadSizeExceeded => "upload_size_exceeded",
        /// 410: the upload expired or was discarded; start a new one.
        UploadExpired => "upload_expired",
        /// 404: no such resource (or not visible to the caller).
        NotFound => "not_found",
        /// 405: the path exists but not with this method.
        MethodNotAllowed => "method_not_allowed",
        /// 409: generic state conflict.
        Conflict => "conflict",
        /// 409: a name is already taken (tag under the same parent, username, …).
        AlreadyExists => "already_exists",
        /// 412: `expected_rev` does not match the current edit revision.
        EditConflict => "edit_conflict",
        /// 409: the media file is offline (missing on disk).
        MediaOffline => "media_offline",
        /// 409: a user removed this content from the library; it is not re-imported.
        ContentIgnored => "content_ignored",
        /// 413: request body too large.
        PayloadTooLarge => "payload_too_large",
        /// 415: unsupported `Content-Type`.
        UnsupportedMediaType => "unsupported_media_type",
        /// 422: the file is not a supported photo or video format.
        UnsupportedFormat => "unsupported_format",
        /// 416: unsatisfiable `Range`.
        RangeNotSatisfiable => "range_not_satisfiable",
        /// 422: reserved — the server never answers a request with it. Deletions past
        /// `max_deletions_per_call` are rejected **per item** in the `/sync/assets`
        /// response (outcome `rejected`, reason `delete_cap_exceeded`), not as a
        /// whole-call error.
        DeleteCapExceeded => "delete_cap_exceeded",
        /// 429: too many attempts or requests (`Retry-After` is set).
        RateLimited => "rate_limited",
        /// 507: free space on the library filesystem is below the threshold.
        InsufficientStorage => "insufficient_storage",
        /// 507: the device's staging quota is used up.
        QuotaExceeded => "quota_exceeded",
        /// 501: route exists but is not implemented yet.
        NotImplemented => "not_implemented",
        /// 503: temporarily unavailable, e.g. the global request concurrency cap
        /// (`limits.max_concurrent_requests`), an overloaded or shutting-down database,
        /// or a busy password-hashing, ingest or tile-fetch queue. Usually with
        /// `Retry-After`; retry after it.
        ServiceUnavailable => "service_unavailable",
        /// 503: a thumbnail, preview, playable video or render cannot be produced right
        /// now (no media worker yet, or the worker is busy); retry later.
        DerivativeUnavailable => "derivative_unavailable",
        /// 500: unexpected server error (details are only logged).
        Internal => "internal",
    }
}

impl ErrorCode {
    /// The HTTP status code sent with this error.
    pub const fn http_status(self) -> u16 {
        use ErrorCode::*;
        match self {
            BadRequest | InvalidCursor => 400,
            Unauthenticated | InvalidCredentials | CeremonyExpired | TotpInvalid | TotpReused
            | InvalidSetupToken | InvalidToken | InvalidDpopProof | UseDpopNonce
            | DeviceRevoked | PairingCodeInvalid | UploadTokenInvalid => 401,
            ReauthRequired | CsrfRejected | Forbidden | ScopeMissing => 403,
            NotFound => 404,
            MethodNotAllowed => 405,
            SetupRequired | SetupComplete | UploadOffsetMismatch | UploadIncomplete | Conflict
            | AlreadyExists | MediaOffline | ContentIgnored => 409,
            UploadExpired => 410,
            EditConflict => 412,
            UploadSizeExceeded | PayloadTooLarge => 413,
            UnsupportedMediaType => 415,
            RangeNotSatisfiable => 416,
            ValidationFailed | UploadHashMismatch | UnsupportedFormat | DeleteCapExceeded => 422,
            RateLimited => 429,
            Internal => 500,
            NotImplemented => 501,
            ServiceUnavailable | DerivativeUnavailable => 503,
            InsufficientStorage | QuotaExceeded => 507,
        }
    }
}

/// The error object inside the envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorBody {
    /// Machine-readable code.
    pub code: ErrorCode,
    /// Human-readable message (English; not for display logic).
    pub message: String,
    /// Code-specific structured data, e.g. `{"offset": 1048576}` for
    /// `upload_offset_mismatch`, or `{"field": "rating"}` for `validation_failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

/// Every error response body: `{"error": {...}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ErrorEnvelope {
    /// The error.
    pub error: ErrorBody,
}

impl ErrorEnvelope {
    /// Envelope with no details.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code,
                message: message.into(),
                details: None,
            },
        }
    }
}

impl Example for ErrorEnvelope {
    fn example() -> Self {
        Self {
            error: ErrorBody {
                code: ErrorCode::UploadOffsetMismatch,
                message: "Upload-Offset 0 does not match the server offset 1048576".into(),
                details: Some(serde_json::json!({"offset": 1_048_576})),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_shape() {
        let e = ErrorEnvelope::new(ErrorCode::NotImplemented, "later");
        assert_eq!(
            serde_json::to_value(&e).unwrap(),
            serde_json::json!({"error": {"code": "not_implemented", "message": "later"}})
        );
        let back: ErrorEnvelope =
            serde_json::from_value(serde_json::to_value(ErrorEnvelope::example()).unwrap())
                .unwrap();
        assert_eq!(back, ErrorEnvelope::example());
    }

    #[test]
    fn every_code_has_an_error_status() {
        for c in ErrorCode::ALL {
            let s = c.http_status();
            assert!((400..600).contains(&s), "{c} -> {s}");
        }
    }
}
