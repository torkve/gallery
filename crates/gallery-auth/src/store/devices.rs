//! `devices`, `device_tokens`, `pairings`: paired phones, their DPoP-bound access
//! tokens and one-time pairing codes. Secrets are stored only as SHA-256.

use gallery_db::rusqlite::{self, Connection, OptionalExtension, Row, params};
use gallery_types::auth::DeviceScopes;
use gallery_types::{DeviceId, Platform, Role, Timestamp, UserId};

use super::is_unique_violation;
use crate::error::{AuthError, AuthResult};

/// Longest device name, characters.
pub const MAX_NAME_CHARS: usize = 100;

/// A row of `devices`.
#[derive(Debug, Clone)]
pub struct DeviceRow {
    /// Id.
    pub id: DeviceId,
    /// Owner.
    pub user_id: UserId,
    /// Name.
    pub name: String,
    /// Platform.
    pub platform: Platform,
    /// RFC 7638 thumbprint of the device key.
    pub jkt: String,
    /// Granted scopes.
    pub scopes: DeviceScopes,
    /// Key attestation verified.
    pub attested: bool,
    /// Pairing time.
    pub created_at: Timestamp,
    /// Last token refresh or API call.
    pub last_seen_at: Option<Timestamp>,
    /// Revoked.
    pub revoked: bool,
}

const COLS: &str = "d.id, d.user_id, d.name, d.platform, d.jkt, d.scopes_json, \
    d.attestation_json IS NOT NULL, d.created_at, d.last_seen_at, d.revoked_at IS NOT NULL";

fn map(r: &Row<'_>) -> rusqlite::Result<DeviceRow> {
    let scopes: String = r.get(5)?;
    Ok(DeviceRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        name: r.get(2)?,
        platform: r.get(3)?,
        jkt: r.get(4)?,
        scopes: serde_json::from_str(&scopes).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e))
        })?,
        attested: r.get(6)?,
        created_at: r.get(7)?,
        last_seen_at: r.get(8)?,
        revoked: r.get(9)?,
    })
}

/// Validates a device name.
pub fn validate_name(name: &str) -> AuthResult<String> {
    let n = name.trim();
    let len = n.chars().count();
    if len == 0 || len > MAX_NAME_CHARS || n.chars().any(char::is_control) {
        return Err(AuthError::Validation(format!(
            "device name must have 1–{MAX_NAME_CHARS} printable characters"
        )));
    }
    Ok(n.to_owned())
}

/// The device with key thumbprint `jkt` (revoked or not).
pub fn by_jkt(conn: &Connection, jkt: &str) -> AuthResult<Option<DeviceRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM devices d WHERE d.jkt = ?1"),
            [jkt],
            map,
        )
        .optional()?)
}

/// The device and its user's state, for token issuance and token use.
#[derive(Debug, Clone)]
pub struct DeviceOwner {
    /// The device.
    pub device: DeviceRow,
    /// Owner's role.
    pub role: Role,
    /// Owner can log in (enrolled, not disabled).
    pub user_active: bool,
}

fn map_owner(r: &Row<'_>) -> rusqlite::Result<DeviceOwner> {
    Ok(DeviceOwner {
        device: map(r)?,
        role: r.get(10)?,
        user_active: r.get(11)?,
    })
}

const OWNER_COLS: &str = "u.role, (u.disabled_at IS NULL AND u.enrolled_at IS NOT NULL)";

/// Device by thumbprint with its owner's state.
pub fn owner_by_jkt(conn: &Connection, jkt: &str) -> AuthResult<Option<DeviceOwner>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS}, {OWNER_COLS} FROM devices d JOIN users u ON u.id = d.user_id \
                 WHERE d.jkt = ?1"
            ),
            [jkt],
            map_owner,
        )
        .optional()?)
}

/// The device of an unexpired access token, with its owner's state.
pub fn owner_by_token(
    conn: &Connection,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<Option<DeviceOwner>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS}, {OWNER_COLS} FROM device_tokens t \
                 JOIN devices d ON d.id = t.device_id JOIN users u ON u.id = d.user_id \
                 WHERE t.token_hash = ?1 AND t.expires_at > ?2"
            ),
            params![&hash[..], now],
            map_owner,
        )
        .optional()?)
}

/// Live devices of a user, newest first.
pub fn list(conn: &Connection, user_id: UserId) -> AuthResult<Vec<DeviceRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM devices d WHERE d.user_id = ?1 AND d.revoked_at IS NULL \
         ORDER BY d.id DESC LIMIT 500"
    ))?;
    let rows = stmt
        .query_map([user_id], map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A new device.
#[derive(Debug, Clone)]
pub struct NewDevice<'a> {
    /// Owner.
    pub user_id: UserId,
    /// Validated name.
    pub name: &'a str,
    /// Platform.
    pub platform: Platform,
    /// Canonical public JWK JSON.
    pub jwk_json: &'a str,
    /// Thumbprint.
    pub jkt: &'a str,
    /// Scopes.
    pub scopes: &'a DeviceScopes,
}

/// Inserts a device. `AlreadyExists` when the key is registered.
pub fn insert(conn: &Connection, d: &NewDevice<'_>, now: Timestamp) -> AuthResult<DeviceId> {
    let r = conn.execute(
        "INSERT INTO devices (user_id, name, platform, public_key_jwk, jkt, scopes_json, \
         created_at, last_seen_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            d.user_id,
            d.name,
            d.platform,
            d.jwk_json,
            d.jkt,
            serde_json::to_string(d.scopes)?,
            now
        ],
    );
    match r {
        Ok(_) => Ok(DeviceId(conn.last_insert_rowid())),
        Err(e) if is_unique_violation(&e) => Err(AuthError::AlreadyExists(
            "this device key is already registered".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Revokes a device (of `user_id` when given) and deletes its tokens. False when it
/// does not exist (for that user) or is already revoked.
pub fn revoke(
    conn: &Connection,
    id: DeviceId,
    user_id: Option<UserId>,
    now: Timestamp,
) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE devices SET revoked_at = ?3 WHERE id = ?1 AND (?2 IS NULL OR user_id = ?2) \
         AND revoked_at IS NULL",
        params![id, user_id, now],
    )?;
    if n == 0 {
        // Not this user's device (or already revoked): touch nothing.
        return Ok(false);
    }
    conn.execute("DELETE FROM device_tokens WHERE device_id = ?1", [id])?;
    Ok(true)
}

/// Revokes every device of a user, deletes their tokens and the user's unused
/// pairing codes.
pub fn revoke_all(conn: &Connection, user_id: UserId, now: Timestamp) -> AuthResult<usize> {
    conn.execute(
        "DELETE FROM device_tokens WHERE device_id IN (SELECT id FROM devices WHERE user_id = ?1)",
        [user_id],
    )?;
    conn.execute(
        "DELETE FROM pairings WHERE user_id = ?1 AND used_at IS NULL",
        [user_id],
    )?;
    Ok(conn.execute(
        "UPDATE devices SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL",
        params![user_id, now],
    )?)
}

/// Records device activity (at most once per `min_interval_ms`).
pub fn touch(
    conn: &Connection,
    id: DeviceId,
    now: Timestamp,
    min_interval_ms: i64,
) -> AuthResult<()> {
    conn.execute(
        "UPDATE devices SET last_seen_at = ?2 WHERE id = ?1 \
         AND (last_seen_at IS NULL OR last_seen_at < ?2 - ?3)",
        params![id, now, min_interval_ms],
    )?;
    Ok(())
}

/// Whether a device's last-seen time is older than `min_interval_ms`.
pub fn needs_touch(d: &DeviceRow, now: Timestamp, min_interval_ms: i64) -> bool {
    d.last_seen_at
        .is_none_or(|t| t.as_unix_ms() < now.as_unix_ms() - min_interval_ms)
}

/// Stores a new access token and drops the device's expired ones.
pub fn insert_token(
    conn: &Connection,
    device: DeviceId,
    hash: &[u8; 32],
    now: Timestamp,
    expires: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "DELETE FROM device_tokens WHERE device_id = ?1 AND expires_at <= ?2",
        params![device, now],
    )?;
    conn.execute(
        "INSERT INTO device_tokens (device_id, token_hash, issued_at, expires_at) VALUES (?1, ?2, ?3, ?4)",
        params![device, &hash[..], now, expires],
    )?;
    Ok(())
}

/// Stores a pairing code.
pub fn insert_pairing(
    conn: &Connection,
    user_id: UserId,
    hash: &[u8; 32],
    scopes: &DeviceScopes,
    now: Timestamp,
    expires: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "INSERT INTO pairings (user_id, code_hash, scopes_json, created_at, expires_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            user_id,
            &hash[..],
            serde_json::to_string(scopes)?,
            now,
            expires
        ],
    )?;
    Ok(())
}

/// A redeemable pairing code.
#[derive(Debug, Clone)]
pub struct Pairing {
    /// Row id.
    pub id: i64,
    /// The user who created it.
    pub user_id: UserId,
    /// Scopes for the device.
    pub scopes: DeviceScopes,
}

/// The unused, unexpired pairing with this code hash.
pub fn find_pairing(
    conn: &Connection,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<Option<Pairing>> {
    let row = conn
        .query_row(
            "SELECT id, user_id, scopes_json FROM pairings WHERE code_hash = ?1 \
             AND used_at IS NULL AND expires_at > ?2",
            params![&hash[..], now],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, UserId>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    row.map(|(id, user_id, scopes)| {
        Ok(Pairing {
            id,
            user_id,
            scopes: serde_json::from_str(&scopes)?,
        })
    })
    .transpose()
}

/// Atomically consumes a pairing for `device`. False when it was used meanwhile.
pub fn consume_pairing(
    conn: &Connection,
    id: i64,
    device: DeviceId,
    now: Timestamp,
) -> AuthResult<bool> {
    Ok(conn.execute(
        "UPDATE pairings SET used_at = ?3, device_id = ?2 WHERE id = ?1 AND used_at IS NULL \
         AND expires_at > ?3",
        params![id, device, now],
    )? == 1)
}

/// Deletes expired tokens and pairings that expired before `cutoff`.
pub fn purge(conn: &Connection, now: Timestamp, cutoff: Timestamp) -> AuthResult<usize> {
    let a = conn.execute("DELETE FROM device_tokens WHERE expires_at <= ?1", [now])?;
    let b = conn.execute("DELETE FROM pairings WHERE expires_at < ?1", [cutoff])?;
    Ok(a + b)
}
