//! Authentication domain (DESIGN.md §10): users, passkeys, TOTP, recovery codes,
//! sessions, devices, pairing, DPoP verification, upload tokens and the audit log. Has
//! no HTTP framework dependency; `gallery-server` adapts [`AuthService`] to axum and
//! produces [`gallery_types::Principal`]s from it.
//!
//! * [`store`]: synchronous SQL over a connection/transaction (shared with the CLI);
//! * [`admin`]: user administration on top of the store;
//! * [`service::AuthService`]: the async facade holding the in-memory state;
//! * [`dpop`], [`totp`], [`password`], [`secrets`], [`crypto`]: pure building blocks;
//! * [`upload_token`]: issue/verify helpers for the ingest package.

use gallery_db::{Migration, MigrationSet};

pub mod admin;
pub mod crypto;
pub mod dpop;
pub mod error;
pub mod password;
pub mod qr;
pub mod ratelimit;
pub mod secrets;
pub mod service;
pub mod store;
pub mod tickets;
pub mod totp;
pub mod ttl;
pub mod upload_token;

pub use error::{AuthError, AuthResult};
pub use service::{
    AccountUpdate, AuthService, AuthSettings, ClientInfo, LoginOutcome, PasswordLogin, SessionAuth,
};

/// Migrations of the `auth` namespace. Applied after `core`.
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "auth",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../migrations/auth/0001_init.sql"),
    }],
};
