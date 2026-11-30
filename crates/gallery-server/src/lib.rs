//! Gallery HTTP server and CLI (DESIGN.md §9, §10, §12).
//!
//! * [`config`] reads `gallery.toml`.
//! * [`state::AppState`] holds configuration, database, authenticator and clock.
//! * [`auth`] resolves the `Principal` and provides the `RequireRole` /
//!   `RequireScope` / `RequireSession` / `UploadTokenAuth` / `DeviceProof` extractors.
//! * [`routes`] has one module per feature, each with `fn routes() -> Router<AppState>`.
//! * [`error::ApiError`] maps errors to HTTP with the error envelope.
//! * [`security`] adds browser hardening headers.
//! * [`docs`] generates `docs/API.md` from the route catalogue.
//! * [`testing`] is the in-process test harness.
//! * [`user_cli`] implements `gallery user …`.
//! * [`web`] serves the embedded web client (`web/`).

pub mod app;
pub mod auth;
pub mod cli;
pub mod config;
pub mod disclosure;
pub mod docs;
pub mod error;
pub mod export_tickets;
pub mod extract;
pub mod faces_setup;
pub mod ingest_setup;
pub mod instance;
pub mod jobs_admin;
pub mod limits;
pub mod ops_cli;
pub mod phone_people;
pub mod routes;
pub mod security;
pub mod serve;
pub mod setup_token;
pub mod shotwell_cli;
pub mod state;
pub mod sync_setup;
pub mod testing;
pub mod tls;
pub mod user_cli;
pub mod web;

use gallery_db::MigrationSet;

/// Every migration namespace, in application order: `core`, `auth`, `library`,
/// `ingest`, `geo`, `faces`, `sync`, `phone_people`. A namespace may reference tables
/// of the namespaces before it.
pub fn migrations() -> [MigrationSet; 8] {
    [
        gallery_db::CORE_MIGRATIONS,
        gallery_auth::MIGRATIONS,
        gallery_library::MIGRATIONS,
        gallery_library::ingest::MIGRATIONS,
        gallery_library::geo::MIGRATIONS,
        gallery_faces::MIGRATIONS,
        gallery_library::sync::MIGRATIONS,
        phone_people::MIGRATIONS,
    ]
}
