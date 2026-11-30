//! `/devices/*` — device pairing and DPoP-bound access tokens (DESIGN.md §10,
//! `docs/PROTOCOL.md`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::api::auth::UserInfo;
use crate::auth::{DeviceScope, DeviceScopes, Platform};
use crate::example::Example;
use crate::ids::DeviceId;

/// A P-256 public key as a JWK (RFC 7517/7518). Only `kty: "EC"`, `crv: "P-256"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EcPublicJwk {
    /// Always `"EC"`.
    pub kty: String,
    /// Always `"P-256"`.
    pub crv: String,
    /// base64url (no padding) of the 32-byte X coordinate.
    pub x: String,
    /// base64url (no padding) of the 32-byte Y coordinate.
    pub y: String,
}

impl Example for EcPublicJwk {
    fn example() -> Self {
        Self {
            kty: "EC".into(),
            crv: "P-256".into(),
            x: "l8tFrhx-34tV3hRICRDY9zCkDlpBhF42UQUfWVAWBFs".into(),
            y: "9VE4jf_Ok_o64zbTTlcuNJajHmt6v9TDVrU0CdvGRDA".into(),
        }
    }
}

/// `POST /devices/pair` (unauthenticated; the pairing code is the credential and a
/// DPoP proof signed by `public_key_jwk` is required). A device does not request
/// scopes: it gets the ones fixed when the code was created in the browser
/// ([`crate::api::account::CreatePairingRequest`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PairDeviceRequest {
    /// Code from the QR payload.
    pub code: String,
    /// Device name shown in the account's device list.
    pub name: String,
    /// Platform.
    pub platform: Platform,
    /// The device key; must equal the `jwk` header of the DPoP proof.
    pub public_key_jwk: EcPublicJwk,
}

impl Example for PairDeviceRequest {
    fn example() -> Self {
        Self {
            code: "M3T7Q2KXW9ZB4RFD8YHN6CPA5E".into(),
            name: "Anna's iPhone".into(),
            platform: Platform::Ios,
            public_key_jwk: EcPublicJwk::example(),
        }
    }
}

/// An access token bound to the device key (`token_type` is always `"DPoP"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeviceTokenResponse {
    /// Opaque access token for `Authorization: DPoP <token>`.
    pub access_token: String,
    /// Always `"DPoP"`.
    pub token_type: String,
    /// Lifetime in seconds.
    pub expires_in: u32,
    /// Scopes of the device.
    pub scopes: DeviceScopes,
}

impl Example for DeviceTokenResponse {
    fn example() -> Self {
        Self {
            access_token: "gat_Zq0yX2m4K8uQ1vW7sR3tB6nP9cL5dF0hJ".into(),
            token_type: "DPoP".into(),
            expires_in: 600,
            scopes: [DeviceScope::Upload, DeviceScope::Sync]
                .into_iter()
                .collect(),
        }
    }
}

/// `POST /devices/pair` response (201).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PairDeviceResponse {
    /// The new device.
    pub device_id: DeviceId,
    /// The owning user.
    pub user: UserInfo,
    /// First access token.
    pub token: DeviceTokenResponse,
}

impl Example for PairDeviceResponse {
    fn example() -> Self {
        Self {
            device_id: DeviceId(3),
            user: UserInfo::example(),
            token: DeviceTokenResponse::example(),
        }
    }
}
