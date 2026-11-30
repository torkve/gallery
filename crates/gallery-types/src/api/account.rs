//! `/account/*` — the logged-in user's own security settings (DESIGN.md §9.1).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::auth::UserInfo;
use crate::auth::{DeviceScope, DeviceScopes, Platform};
use crate::example::{Example, example_time};
use crate::ids::{DeviceId, PasskeyId, SessionId};
use crate::time::Timestamp;

/// `GET /account`, `PATCH /account`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AccountResponse {
    /// The user.
    pub user: UserInfo,
    /// A password is set.
    pub has_password: bool,
    /// TOTP is enrolled.
    pub totp_enabled: bool,
    /// Number of registered passkeys.
    pub passkey_count: u32,
    /// Unused recovery codes left.
    pub recovery_codes_remaining: u32,
    /// Account creation time.
    pub created_at: Timestamp,
}

impl Example for AccountResponse {
    fn example() -> Self {
        Self {
            user: UserInfo::example(),
            has_password: true,
            totp_enabled: true,
            passkey_count: 2,
            recovery_codes_remaining: 8,
            created_at: example_time(-86_400 * 30),
        }
    }
}

/// `PATCH /account`. Changing or removing the password requires recent
/// re-authentication; removing it requires at least one passkey.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UpdateAccountRequest {
    /// New display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// New password (≥ 12 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_password: Option<String>,
    /// Remove the password (passkey-only account).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_password: Option<bool>,
}

impl Example for UpdateAccountRequest {
    fn example() -> Self {
        Self {
            display_name: Some("Анна К.".into()),
            new_password: None,
            remove_password: None,
        }
    }
}

/// A registered passkey.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PasskeyInfo {
    /// Passkey id.
    pub id: PasskeyId,
    /// User-chosen label.
    pub name: String,
    /// Registration time.
    pub created_at: Timestamp,
    /// Last successful use.
    pub last_used_at: Option<Timestamp>,
    /// The credential is backed up / synced by its provider.
    pub backed_up: bool,
}

impl Example for PasskeyInfo {
    fn example() -> Self {
        Self {
            id: PasskeyId(2),
            name: "Pixel 8".into(),
            created_at: example_time(-86_400 * 20),
            last_used_at: Some(example_time(-3600)),
            backed_up: true,
        }
    }
}

/// `POST /account/passkeys/begin`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PasskeyRegisterBeginRequest {
    /// Label for the new passkey.
    pub name: String,
}

impl Example for PasskeyRegisterBeginRequest {
    fn example() -> Self {
        Self {
            name: "YubiKey 5C".into(),
        }
    }
}

/// `POST /account/totp/begin` response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TotpBeginResponse {
    /// Ceremony id for `confirm` (5 minutes).
    pub ceremony_id: String,
    /// Enrolment material.
    pub totp: crate::api::auth::TotpProvisioning,
}

impl Example for TotpBeginResponse {
    fn example() -> Self {
        Self {
            ceremony_id: "c_t0TpX2nQ".into(),
            totp: crate::api::auth::TotpProvisioning::example(),
        }
    }
}

/// `POST /account/totp/confirm`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TotpConfirmRequest {
    /// From `begin`.
    pub ceremony_id: String,
    /// Current code from the authenticator app.
    pub code: String,
}

impl Example for TotpConfirmRequest {
    fn example() -> Self {
        Self {
            ceremony_id: "c_t0TpX2nQ".into(),
            code: "492039".into(),
        }
    }
}

/// `POST /account/recovery-codes`: a fresh set; all previous codes are invalidated.
/// The codes are shown once and stored only hashed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct RecoveryCodesResponse {
    /// The new codes.
    pub codes: Vec<String>,
}

impl Example for RecoveryCodesResponse {
    fn example() -> Self {
        Self {
            codes: vec!["7GQK-2M4P-XR9D".into(), "T3LW-8NZC-5HVB".into()],
        }
    }
}

/// A login session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SessionInfo {
    /// Session row id (never the secret).
    pub id: SessionId,
    /// Login time.
    pub created_at: Timestamp,
    /// Last request.
    pub last_seen_at: Timestamp,
    /// `User-Agent` at login.
    pub user_agent: Option<String>,
    /// Client IP at login.
    pub ip: Option<String>,
    /// This is the session making the request.
    pub current: bool,
}

impl Example for SessionInfo {
    fn example() -> Self {
        Self {
            id: SessionId(41),
            created_at: example_time(-7200),
            last_seen_at: example_time(-5),
            user_agent: Some("Mozilla/5.0 (X11; Linux x86_64) Firefox/140.0".into()),
            ip: Some("192.0.2.10".into()),
            current: true,
        }
    }
}

/// A paired device.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DeviceInfo {
    /// Device id.
    pub id: DeviceId,
    /// Name given at pairing.
    pub name: String,
    /// Platform.
    pub platform: Platform,
    /// Granted scopes.
    pub scopes: DeviceScopes,
    /// Pairing time.
    pub created_at: Timestamp,
    /// Last token refresh or API call.
    pub last_seen_at: Option<Timestamp>,
    /// Key attestation verified (hardware-backed key proven).
    pub attested: bool,
}

impl Example for DeviceInfo {
    fn example() -> Self {
        Self {
            id: crate::ids::DeviceId(3),
            name: "Anna's iPhone".into(),
            platform: Platform::Ios,
            scopes: [DeviceScope::Upload, DeviceScope::Sync]
                .into_iter()
                .collect(),
            created_at: example_time(-86_400 * 10),
            last_seen_at: Some(example_time(-60)),
            attested: false,
        }
    }
}

/// `POST /account/devices/pairing` (requires recent re-authentication).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CreatePairingRequest {
    /// Scopes for the device. Default `["upload","sync"]`, plus `people` when the
    /// server sets `sync.people_scope_by_default`. A scope above the creator's role
    /// (`upload`/`sync` need editor, `library` admin, `people` viewer) answers
    /// `403 forbidden`; an empty list `422 validation_failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<DeviceScopes>,
}

impl Example for CreatePairingRequest {
    fn example() -> Self {
        Self { scopes: None }
    }
}

/// `POST /account/devices/pairing` response (see `docs/PROTOCOL.md` §Pairing).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PairingResponse {
    /// One-time pairing code (128 bits, base32, 26 characters), single use.
    pub code: String,
    /// QR code (SVG) encoding `qr_payload`.
    pub qr_svg: String,
    /// The string encoded in the QR code:
    /// `gallery-pair:v1?server=<urlencoded server_url>&code=<code>`.
    pub qr_payload: String,
    /// Expiry (5 minutes after creation).
    pub expires: Timestamp,
    /// The server's public URL (origin).
    pub server_url: String,
}

impl Example for PairingResponse {
    fn example() -> Self {
        Self {
            code: "M3T7Q2KXW9ZB4RFD8YHN6CPA5E".into(),
            qr_svg: "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 41 41\">…</svg>".into(),
            qr_payload: "gallery-pair:v1?server=https%3A%2F%2Fphotos.example.org&code=M3T7Q2KXW9ZB4RFD8YHN6CPA5E".into(),
            expires: example_time(300),
            server_url: "https://photos.example.org".into(),
        }
    }
}
