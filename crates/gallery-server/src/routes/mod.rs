//! Route composition. Each feature owns one module exposing
//! `pub fn routes() -> Router<AppState>`; paths are relative to `/api/v1` and must
//! match `gallery_types::api::catalog::routes()` (checked by tests).

use axum::Router;

use crate::state::AppState;

pub mod account;
pub mod admin;
pub mod admin_users;
pub mod auth;
pub mod changes;
pub mod devices;
pub mod events;
pub mod faces;
pub mod health;
pub mod library_support;
pub mod map;
pub mod media;
pub mod people;
pub mod phone_people;
pub mod places;
pub mod rolls;
pub mod searches;
pub mod sync;
pub mod tags;
pub mod uploads;

/// All API routes (without the `/api/v1` prefix and without fallbacks).
pub fn api_routes() -> Router<AppState> {
    Router::new()
        .merge(health::routes())
        .merge(auth::routes())
        .merge(account::routes())
        .merge(devices::routes())
        .merge(admin::routes())
        .merge(admin_users::routes())
        .merge(media::routes())
        .merge(events::routes())
        .merge(tags::routes())
        .merge(searches::routes())
        .merge(rolls::routes())
        .merge(people::routes())
        .merge(phone_people::routes())
        .merge(faces::routes())
        .merge(map::routes())
        .merge(places::routes())
        .merge(uploads::routes())
        .merge(sync::routes())
        .merge(changes::routes())
}
