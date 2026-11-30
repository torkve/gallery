//! `/auth/*` — login, first-run setup and invitations (DESIGN.md §9.1, §10).
//!
//! WebAuthn options and credentials are carried as [`WebAuthnJson`]: the W3C
//! WebAuthn Level 3 JSON forms (`PublicKeyCredentialCreationOptionsJSON`,
//! `PublicKeyCredentialRequestOptionsJSON`, `RegistrationResponseJSON`,
//! `AuthenticationResponseJSON`), which browsers produce with
//! `PublicKeyCredential.parseCreationOptionsFromJSON` / `credential.toJSON()`.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Serialize};

use crate::auth::Role;
use crate::example::{Example, example_time};
use crate::ids::UserId;
use crate::time::Timestamp;

/// A WebAuthn JSON document passed through unchanged (see module docs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WebAuthnJson(pub serde_json::Value);

impl JsonSchema for WebAuthnJson {
    fn schema_name() -> Cow<'static, str> {
        "WebAuthnJson".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "object",
            "description": "WebAuthn L3 JSON (options or credential), passed through unchanged",
        })
    }
}

impl Example for WebAuthnJson {
    fn example() -> Self {
        Self(serde_json::json!({
            "challenge": "q8jK3pZ7m9Q0nC4xY1v2bW5tR6sE8uI0oP3aS7dF9gH",
            "timeout": 300000,
            "rpId": "photos.example.org",
            "userVerification": "required",
            "allowCredentials": []
        }))
    }
}

/// The current user as shown to themselves.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct UserInfo {
    /// User id.
    pub id: UserId,
    /// Login name.
    pub username: String,
    /// Display name.
    pub display_name: String,
    /// Role.
    pub role: Role,
}

impl Example for UserInfo {
    fn example() -> Self {
        Self {
            id: UserId(1),
            username: "anna".into(),
            display_name: "Анна".into(),
            role: Role::Admin,
        }
    }
}

string_enum! {
    /// A primary login method the server offers.
    pub enum LoginMethod {
        /// Passkey (discoverable credential).
        Passkey => "passkey",
        /// Password followed by a second factor.
        Password => "password",
    }
}

string_enum! {
    /// A second factor accepted after a password.
    pub enum SecondFactor {
        /// 6-digit TOTP code (`/auth/totp/verify`).
        Totp => "totp",
        /// Passkey assertion (`/auth/passkey/login/*` with `login_ticket`).
        Passkey => "passkey",
        /// One-time recovery code (`/auth/totp/verify` with `method: recovery_code`).
        RecoveryCode => "recovery_code",
    }
}

/// `GET /auth/state`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct AuthStateResponse {
    /// True until the first admin has been created; the UI then shows setup.
    pub setup_required: bool,
    /// The logged-in user, `null` when not logged in.
    pub user: Option<UserInfo>,
    /// Primary login methods offered.
    pub methods: Vec<LoginMethod>,
}

impl Example for AuthStateResponse {
    fn example() -> Self {
        Self {
            setup_required: false,
            user: Some(UserInfo::example()),
            methods: vec![LoginMethod::Passkey, LoginMethod::Password],
        }
    }
}

string_enum! {
    /// How a new account secures itself.
    pub enum EnrollMethod {
        /// Register a passkey.
        Passkey => "passkey",
        /// Set a password and enrol TOTP.
        Password => "password",
    }
}

/// `POST /auth/setup/begin`. `setup_token` is the one-time token printed at first
/// start, or an invitation token from `POST /admin/users`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SetupBeginRequest {
    /// Setup or invitation token.
    pub setup_token: String,
    /// Login name (ignored for invitations, which fix it).
    pub username: String,
    /// Display name.
    pub display_name: String,
    /// Credential to enrol.
    pub method: EnrollMethod,
}

impl Example for SetupBeginRequest {
    fn example() -> Self {
        Self {
            setup_token: "K7Q2-M9XD-4TPA-W3ZR".into(),
            username: "anna".into(),
            display_name: "Анна".into(),
            method: EnrollMethod::Passkey,
        }
    }
}

/// TOTP enrolment material.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TotpProvisioning {
    /// Base32 secret for manual entry.
    pub secret: String,
    /// `otpauth://totp/...` URI.
    pub otpauth_uri: String,
    /// The URI as an SVG QR code.
    pub qr_svg: String,
}

impl Example for TotpProvisioning {
    fn example() -> Self {
        Self {
            secret: "JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP".into(),
            otpauth_uri: "otpauth://totp/Gallery:anna?secret=JBSWY3DPEHPK3PXPJBSWY3DPEHPK3PXP&issuer=Gallery&algorithm=SHA1&digits=6&period=30".into(),
            qr_svg: "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 33 33\">…</svg>".into(),
        }
    }
}

/// `POST /auth/setup/begin` response: one of `passkey` / `totp` is set, matching the
/// requested method.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SetupBeginResponse {
    /// Ceremony id to pass to `POST /auth/setup` (single use, 5 minutes).
    pub ceremony_id: String,
    /// Passkey creation options (method `passkey`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passkey: Option<WebAuthnJson>,
    /// TOTP enrolment (method `password`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub totp: Option<TotpProvisioning>,
}

impl Example for SetupBeginResponse {
    fn example() -> Self {
        Self {
            ceremony_id: "c_5JvJ0r3f2aQx".into(),
            passkey: Some(WebAuthnJson::example()),
            totp: None,
        }
    }
}

/// The credential completing an enrolment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum EnrollProof {
    /// Passkey registration response.
    Passkey {
        /// `RegistrationResponseJSON`.
        credential: WebAuthnJson,
    },
    /// Password plus a TOTP code proving the authenticator app was set up.
    Password {
        /// New password (at least 12 characters).
        password: String,
        /// Current TOTP code.
        totp_code: String,
    },
}

/// `POST /auth/setup`: completes setup or an invitation; logs the new user in
/// (sets the session cookie).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SetupFinishRequest {
    /// Same token as in `begin`.
    pub setup_token: String,
    /// From `begin`.
    pub ceremony_id: String,
    /// The enrolled credential.
    pub proof: EnrollProof,
}

impl Example for SetupFinishRequest {
    fn example() -> Self {
        Self {
            setup_token: "K7Q2-M9XD-4TPA-W3ZR".into(),
            ceremony_id: "c_5JvJ0r3f2aQx".into(),
            proof: EnrollProof::Password {
                password: "correct horse battery staple".into(),
                totp_code: "492039".into(),
            },
        }
    }
}

/// Outcome of a login step. `logged_in` sets the `__Host-gallery` session cookie.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum LoginResult {
    /// Login complete.
    LoggedIn {
        /// The user.
        user: UserInfo,
    },
    /// The password was right; complete one of `second_factor` with `login_ticket`.
    SecondFactorRequired {
        /// Acceptable second factors for this user.
        second_factor: Vec<SecondFactor>,
        /// Single-use ticket for the second step.
        login_ticket: String,
        /// Ticket expiry (5 minutes).
        expires: Timestamp,
    },
}

impl Example for LoginResult {
    fn example() -> Self {
        LoginResult::SecondFactorRequired {
            second_factor: vec![
                SecondFactor::Totp,
                SecondFactor::Passkey,
                SecondFactor::RecoveryCode,
            ],
            login_ticket: "lt_9wQ0cTzN1rKp".into(),
            expires: example_time(300),
        }
    }
}

/// `POST /auth/passkey/login/begin`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PasskeyLoginBeginRequest {
    /// Second-factor use: the ticket from a password login. Absent for passwordless
    /// (discoverable-credential) login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_ticket: Option<String>,
}

impl Example for PasskeyLoginBeginRequest {
    fn example() -> Self {
        Self { login_ticket: None }
    }
}

/// A WebAuthn ceremony started by the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CeremonyResponse {
    /// Ceremony id (single use, 5 minutes).
    pub ceremony_id: String,
    /// Options for `navigator.credentials.create/get`.
    pub options: WebAuthnJson,
}

impl Example for CeremonyResponse {
    fn example() -> Self {
        Self {
            ceremony_id: "c_8sLq2VbN0yHw".into(),
            options: WebAuthnJson::example(),
        }
    }
}

/// Completes a WebAuthn ceremony.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CeremonyFinishRequest {
    /// From the begin response.
    pub ceremony_id: String,
    /// `AuthenticationResponseJSON` / `RegistrationResponseJSON`.
    pub credential: WebAuthnJson,
}

impl Example for CeremonyFinishRequest {
    fn example() -> Self {
        Self {
            ceremony_id: "c_8sLq2VbN0yHw".into(),
            credential: WebAuthnJson(serde_json::json!({
                "id": "AaFdkcD4SuPjF-jwUoRwH8-ZHuY5RW46fsZmEvBX6RNKHaGtVzpATs06KQVheIOjYz-YneG4cmQOedzl0e0jF951ukx17Hl9jeGgWz5_DKZCO12p2-2LlzjK",
                "rawId": "AaFdkcD4SuPjF-jwUoRwH8-ZHuY5RW46fsZmEvBX6RNKHaGtVzpATs06KQVheIOjYz-YneG4cmQOedzl0e0jF951ukx17Hl9jeGgWz5_DKZCO12p2-2LlzjK",
                "type": "public-key",
                "response": {"clientDataJSON": "…", "authenticatorData": "…", "signature": "…", "userHandle": "…"}
            })),
        }
    }
}

/// `POST /auth/password/login`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct PasswordLoginRequest {
    /// Login name.
    pub username: String,
    /// Password.
    pub password: String,
}

impl Example for PasswordLoginRequest {
    fn example() -> Self {
        Self {
            username: "anna".into(),
            password: "correct horse battery staple".into(),
        }
    }
}

string_enum! {
    /// Which code `/auth/totp/verify` receives.
    pub enum CodeMethod {
        /// TOTP code.
        Totp => "totp",
        /// Recovery code (consumed).
        RecoveryCode => "recovery_code",
    }
}

/// `POST /auth/totp/verify`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TotpVerifyRequest {
    /// From the password step.
    pub login_ticket: String,
    /// The code.
    pub code: String,
    /// Code kind (default `totp`).
    #[serde(default = "default_code_method")]
    pub method: CodeMethod,
}

fn default_code_method() -> CodeMethod {
    CodeMethod::Totp
}

impl Example for TotpVerifyRequest {
    fn example() -> Self {
        Self {
            login_ticket: "lt_9wQ0cTzN1rKp".into(),
            code: "492039".into(),
            method: CodeMethod::Totp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_result_is_tagged_by_status() {
        let v = serde_json::to_value(LoginResult::example()).unwrap();
        assert_eq!(v["status"], "second_factor_required");
        assert_eq!(
            v["second_factor"],
            serde_json::json!(["totp", "passkey", "recovery_code"])
        );
        let ok = LoginResult::LoggedIn {
            user: UserInfo::example(),
        };
        let v = serde_json::to_value(&ok).unwrap();
        assert_eq!(v["status"], "logged_in");
        assert_eq!(serde_json::from_value::<LoginResult>(v).unwrap(), ok);
    }

    #[test]
    fn enroll_proof_is_tagged_by_method() {
        let r = SetupFinishRequest::example();
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["proof"]["method"], "password");
        assert_eq!(serde_json::from_value::<SetupFinishRequest>(v).unwrap(), r);
    }

    #[test]
    fn totp_method_defaults() {
        let r: TotpVerifyRequest =
            serde_json::from_str(r#"{"login_ticket":"t","code":"123456"}"#).unwrap();
        assert_eq!(r.method, CodeMethod::Totp);
    }
}
