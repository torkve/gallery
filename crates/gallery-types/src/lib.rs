//! Domain types and wire DTOs shared by every Gallery crate (DESIGN.md §3.1).
//!
//! This crate is the frozen phase-0 contract:
//!
//! * domain newtypes and enums ([`ids`], [`media`], [`edits`], [`faces`], [`geo`],
//!   [`auth`], [`time`], [`hash`], [`search`], [`client_meta`], [`changes`], [`tags`]);
//! * the [`api`] module: request/response DTOs for every route of §9, the error-code
//!   enum and envelope, keyset cursors and the route [`api::catalog`] from which
//!   `docs/API.md` is generated.
//!
//! Every type derives `serde` and `schemars::JsonSchema`. With the `sqlite` feature the
//! value types also implement `rusqlite::ToSql`/`FromSql` using the column
//! representation documented on each type.

#[macro_use]
mod macros;

pub mod api;
pub mod auth;
pub mod changes;
pub mod client_meta;
pub mod edits;
pub mod example;
pub mod faces;
pub mod geo;
pub mod hash;
pub mod ids;
pub mod media;
pub mod search;
pub mod tags;
pub mod time;

pub use auth::{DevicePrincipal, DeviceScope, Platform, Principal, Role, Visibility};
pub use changes::{ChangeEntity, ChangeOp, ChangeSeq};
pub use client_meta::{ClientMeta, ResourceRole};
pub use edits::{Adjustments, CropBox, Dimensions, Edits, EditsError, RedEye, ToneExpansion};
pub use example::Example;
pub use faces::{FaceBox, FaceLandmarks, FaceSource, FaceState, NormPoint};
pub use geo::{BBox, GeoPoint};
pub use hash::{Md5Digest, Sha256Digest};
pub use ids::*;
pub use media::{FileRole, MediaFormat, MediaKind, MediaOrigin, Orientation, Rating, RawDeveloper};
pub use search::SearchQuery;
pub use time::{LocalDate, LocalDateTime, TakenAt, Timestamp};

/// A string did not name any variant of a string-backed enum.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown {type_name} value {value:?}")]
pub struct UnknownVariant {
    /// Rust name of the enum.
    pub type_name: &'static str,
    /// The rejected input.
    pub value: String,
}

/// A value was outside the range its type allows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {type_name}: {reason}")]
pub struct InvalidValue {
    /// Rust name of the type.
    pub type_name: &'static str,
    /// Human-readable explanation.
    pub reason: String,
}

impl InvalidValue {
    pub(crate) fn new(type_name: &'static str, reason: impl Into<String>) -> Self {
        Self {
            type_name,
            reason: reason.into(),
        }
    }
}
