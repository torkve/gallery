//! Wire DTOs of `/api/v1` (DESIGN.md §9).
//!
//! Conventions:
//!
//! * JSON, UTF-8. Field names are snake_case. Optional response fields are omitted
//!   when absent unless documented as `null`.
//! * Request DTOs ignore unknown fields (forward compatibility with newer clients).
//! * `PATCH` bodies use "absent = unchanged, `null` = clear, value = set" for
//!   nullable fields ([`common::double_option`]).
//! * Errors are [`error::ErrorEnvelope`]; the HTTP status is a function of the
//!   [`error::ErrorCode`].
//! * Lists are [`common::Page`] with keyset [`common::Cursor`]s.
//! * Every route is described in [`catalog`] (method, path, auth, DTOs, example).

pub mod account;
pub mod admin;
pub mod auth;
pub mod catalog;
pub mod changes;
pub mod common;
pub mod devices;
pub mod error;
pub mod events;
pub mod faces;
pub mod map;
pub mod media;
pub mod people;
pub mod places;
pub mod rolls;
pub mod searches;
pub mod sync;
pub mod tags;
pub mod uploads;

pub use common::{BulkResult, Cursor, Empty, MediaSelection, Page, PageQuery};
pub use error::{ErrorBody, ErrorCode, ErrorEnvelope};

/// Path prefix of every API route.
pub const API_PREFIX: &str = "/api/v1";
