//! User-defined SQL functions.
//!
//! SQLite's `lower()`, `LIKE` and `NOCASE` fold ASCII only, and the library has
//! Cyrillic titles, tags and file names. `gallery_fold(text)` applies
//! [`gallery_types::tags::name_key`] (NFC + Unicode lowercase) so text criteria compare
//! case-insensitively in every script. Connections are owned by `gallery-db`, so every
//! query function that uses it calls [`register`] first (cheap; idempotent).

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

/// Name of the folding function.
pub const FOLD: &str = "gallery_fold";

/// Registers the library's SQL functions on `conn`. Must be called while no statement
/// of `conn` is running (i.e. at the start of a read or write closure).
pub fn register(conn: &Connection) -> rusqlite::Result<()> {
    // (Re-)defining a function expires every prepared statement of the connection, so
    // it is defined only once per connection.
    if conn
        .query_row("SELECT gallery_fold(NULL)", [], |_| Ok(()))
        .is_ok()
    {
        return Ok(());
    }
    conn.create_scalar_function(
        FOLD,
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let value: Option<String> = ctx.get(0)?;
            Ok(value.map(|v| gallery_types::tags::name_key(&v)))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_cyrillic_and_null() {
        let conn = Connection::open_in_memory().unwrap();
        register(&conn).unwrap();
        // Registering twice is harmless.
        register(&conn).unwrap();
        let (a, b): (String, Option<String>) = conn
            .query_row(
                "SELECT gallery_fold('ДаЧа Ёлка'), gallery_fold(NULL)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(a, "дача ёлка");
        assert_eq!(b, None);
    }
}
