//! `recovery_codes`: one-time codes, stored as SHA-256 of the normalised code.

use gallery_db::rusqlite::{Connection, params};
use gallery_types::{Timestamp, UserId};

use crate::crypto::new_grouped_code;
use crate::error::AuthResult;

/// Codes per set.
pub const COUNT: usize = 10;
/// Random bytes per code (80 bits: 16 base32 characters, `XXXX-XXXX-XXXX-XXXX`).
pub const CODE_BYTES: usize = 10;

/// A fresh set of codes and their hashes.
pub fn generate() -> AuthResult<(Vec<String>, Vec<[u8; 32]>)> {
    let mut codes = Vec::with_capacity(COUNT);
    let mut hashes = Vec::with_capacity(COUNT);
    for _ in 0..COUNT {
        let (code, hash) = new_grouped_code(CODE_BYTES)?;
        codes.push(code);
        hashes.push(hash);
    }
    Ok((codes, hashes))
}

/// Replaces all codes of a user.
pub fn replace(
    conn: &Connection,
    user_id: UserId,
    hashes: &[[u8; 32]],
    now: Timestamp,
) -> AuthResult<()> {
    conn.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [user_id])?;
    let mut stmt = conn.prepare(
        "INSERT OR IGNORE INTO recovery_codes (user_id, code_hash, created_at) VALUES (?1, ?2, ?3)",
    )?;
    for h in hashes {
        stmt.execute(params![user_id, &h[..], now])?;
    }
    Ok(())
}

/// Whether `hash` is an unused code of the user (checked before the login ticket is
/// consumed; [`consume`] stays the atomic step).
pub fn is_unused(conn: &Connection, user_id: UserId, hash: &[u8; 32]) -> AuthResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM recovery_codes WHERE user_id = ?1 AND code_hash = ?2 \
         AND used_at IS NULL)",
        params![user_id, &hash[..]],
        |r| r.get(0),
    )?)
}

/// Atomically marks an unused code as used. False when there is no such unused code.
pub fn consume(
    conn: &Connection,
    user_id: UserId,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<bool> {
    Ok(conn.execute(
        "UPDATE recovery_codes SET used_at = ?3 WHERE user_id = ?1 AND code_hash = ?2 \
         AND used_at IS NULL",
        params![user_id, &hash[..], now],
    )? == 1)
}
