//! Synchronous storage functions over a `rusqlite` connection or transaction. The
//! server calls them inside `Db::read` / `Db::write`; the CLI calls them on its own
//! connection. Every single-use consume (TOTP step, recovery code, pairing code,
//! setup/invitation token) is one conditional `UPDATE`/`DELETE` checked with the
//! number of changed rows, so concurrent requests cannot both succeed.

pub mod audit;
pub mod devices;
pub mod passkeys;
pub mod recovery;
pub mod sessions;
pub mod setup;
pub mod users;

use gallery_db::rusqlite;

/// Whether `e` is a UNIQUE (or PRIMARY KEY) constraint violation.
pub fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
    )
}

/// Page size bound for listings.
pub fn clamp_limit(limit: Option<u32>) -> u32 {
    gallery_types::api::common::effective_limit(limit)
}
