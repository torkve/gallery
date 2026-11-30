//! `passkeys`: registered WebAuthn credentials (serialised webauthn-rs `Passkey`).

use gallery_db::rusqlite::{self, Connection, OptionalExtension, Row, params};
use gallery_types::{PasskeyId, Timestamp, UserId};
use webauthn_rs::prelude::Passkey;

use super::is_unique_violation;
use crate::error::{AuthError, AuthResult};

/// Longest passkey label, characters.
pub const MAX_NAME_CHARS: usize = 100;

/// A row of `passkeys`.
#[derive(Debug, Clone)]
pub struct PasskeyRow {
    /// Id.
    pub id: PasskeyId,
    /// Owner.
    pub user_id: UserId,
    /// Label.
    pub name: String,
    /// Stored JSON (for compare-and-swap updates).
    pub json: String,
    /// The credential.
    pub passkey: Passkey,
    /// Backed up / synced.
    pub backed_up: bool,
    /// Registration time.
    pub created_at: Timestamp,
    /// Last use.
    pub last_used_at: Option<Timestamp>,
}

const COLS: &str = "id, user_id, name, passkey_json, backed_up, created_at, last_used_at";

fn map(r: &Row<'_>) -> rusqlite::Result<PasskeyRow> {
    let json: String = r.get(3)?;
    let passkey: Passkey = serde_json::from_str(&json).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(PasskeyRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        name: r.get(2)?,
        json,
        passkey,
        backed_up: r.get(4)?,
        created_at: r.get(5)?,
        last_used_at: r.get(6)?,
    })
}

/// Validates a passkey label.
pub fn validate_name(name: &str) -> AuthResult<String> {
    let n = name.trim();
    let len = n.chars().count();
    if len == 0 || len > MAX_NAME_CHARS || n.chars().any(char::is_control) {
        return Err(AuthError::Validation(format!(
            "passkey name must have 1–{MAX_NAME_CHARS} printable characters"
        )));
    }
    Ok(n.to_owned())
}

/// Backup state of a credential, read from its serialised form (`cred.backup_state`).
pub fn backed_up(passkey: &Passkey) -> bool {
    serde_json::to_value(passkey)
        .ok()
        .and_then(|v| {
            v.pointer("/cred/backup_state")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or(false)
}

/// Passkeys of a user, oldest first.
pub fn list(conn: &Connection, user_id: UserId) -> AuthResult<Vec<PasskeyRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM passkeys WHERE user_id = ?1 ORDER BY id"
    ))?;
    let rows = stmt
        .query_map([user_id], map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The passkey with this credential id.
pub fn by_credential_id(conn: &Connection, cred_id: &[u8]) -> AuthResult<Option<PasskeyRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM passkeys WHERE credential_id = ?1"),
            [cred_id],
            map,
        )
        .optional()?)
}

/// Stores a newly registered passkey. `AlreadyExists` when the credential id is
/// registered already (to anyone).
pub fn insert(
    conn: &Connection,
    user_id: UserId,
    name: &str,
    passkey: &Passkey,
    now: Timestamp,
) -> AuthResult<PasskeyRow> {
    let json = serde_json::to_string(passkey)?;
    let backed_up = backed_up(passkey);
    let r = conn.execute(
        "INSERT INTO passkeys (user_id, credential_id, name, passkey_json, backed_up, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            user_id,
            passkey.cred_id().as_slice(),
            name,
            json,
            backed_up,
            now
        ],
    );
    match r {
        Ok(_) => Ok(PasskeyRow {
            id: PasskeyId(conn.last_insert_rowid()),
            user_id,
            name: name.to_owned(),
            json,
            passkey: passkey.clone(),
            backed_up,
            created_at: now,
            last_used_at: None,
        }),
        Err(e) if is_unique_violation(&e) => Err(AuthError::AlreadyExists(
            "this passkey is already registered".into(),
        )),
        Err(e) => Err(e.into()),
    }
}

/// Records a successful assertion. With `updated` (new counter / backup state) the
/// stored credential is replaced only if it is still `old_json`; false means a
/// concurrent assertion changed it first (the caller rejects the login).
pub fn record_use(
    conn: &Connection,
    row: &PasskeyRow,
    updated: Option<&Passkey>,
    now: Timestamp,
) -> AuthResult<bool> {
    let n = match updated {
        Some(p) => conn.execute(
            "UPDATE passkeys SET passkey_json = ?3, backed_up = ?4, last_used_at = ?5 \
             WHERE id = ?1 AND passkey_json = ?2",
            params![
                row.id,
                row.json,
                serde_json::to_string(p)?,
                backed_up(p),
                now
            ],
        )?,
        None => conn.execute(
            "UPDATE passkeys SET last_used_at = ?2 WHERE id = ?1",
            params![row.id, now],
        )?,
    };
    Ok(n == 1)
}

/// Deletes a passkey of `user_id`.
pub fn delete(conn: &Connection, id: PasskeyId, user_id: UserId) -> AuthResult<bool> {
    Ok(conn.execute(
        "DELETE FROM passkeys WHERE id = ?1 AND user_id = ?2",
        params![id, user_id],
    )? == 1)
}
