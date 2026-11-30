//! The first-run setup token, kept hashed in the core `settings` table until the first
//! admin enrols.

use gallery_db::rusqlite::{Connection, OptionalExtension, params};
use gallery_types::Timestamp;

use crate::crypto::{ct_eq, hex};
use crate::error::AuthResult;

const KEY: &str = "auth.setup_token";

/// Stores (replaces) the setup token hash; it is valid until `expires`.
pub fn store(
    conn: &Connection,
    hash: &[u8; 32],
    expires: Timestamp,
    now: Timestamp,
) -> AuthResult<()> {
    let value =
        serde_json::json!({ "sha256": hex(hash), "expires": expires.as_unix_ms() }).to_string();
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3) \
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, \
         updated_at = excluded.updated_at",
        params![KEY, value, now],
    )?;
    Ok(())
}

/// The stored hash, if the token has not expired at `now` (a token without an
/// expiry, stored by an older version, counts as expired).
fn stored(conn: &Connection, now: Timestamp) -> AuthResult<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT json_extract(value_json, '$.sha256') FROM settings WHERE key = ?1 \
             AND json_extract(value_json, '$.expires') > ?2",
            params![KEY, now.as_unix_ms()],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Whether `hash` is the current, unexpired setup token (constant-time).
pub fn matches(conn: &Connection, hash: &[u8; 32], now: Timestamp) -> AuthResult<bool> {
    Ok(stored(conn, now)?.is_some_and(|s| ct_eq(s.as_bytes(), hex(hash).as_bytes())))
}

/// Atomically deletes the token if it is `hash` and unexpired. False when it was not
/// (anymore).
pub fn consume(conn: &Connection, hash: &[u8; 32], now: Timestamp) -> AuthResult<bool> {
    if !matches(conn, hash, now)? {
        return Ok(false);
    }
    Ok(conn.execute(
        "DELETE FROM settings WHERE key = ?1 AND json_extract(value_json, '$.sha256') = ?2",
        params![KEY, hex(hash)],
    )? == 1)
}

/// Removes any setup token.
pub fn clear(conn: &Connection) -> AuthResult<()> {
    conn.execute("DELETE FROM settings WHERE key = ?1", [KEY])?;
    Ok(())
}
