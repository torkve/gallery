//! `users`: accounts, credentials state, invitations.

use gallery_db::rusqlite::{self, Connection, OptionalExtension, Row, params};
use gallery_types::api::auth::UserInfo;
use gallery_types::{Role, Timestamp, UserId};

use super::is_unique_violation;
use crate::error::{AuthError, AuthResult};
use crate::password::StoredPassword;

/// Longest username, characters.
pub const MAX_USERNAME_CHARS: usize = 64;
/// Longest display name, characters.
pub const MAX_DISPLAY_NAME_CHARS: usize = 100;

/// A row of `users`.
#[derive(Debug, Clone)]
pub struct UserRow {
    /// Id.
    pub id: UserId,
    /// Login name as entered.
    pub username: String,
    /// Display name.
    pub display_name: String,
    /// Role.
    pub role: Role,
    /// WebAuthn user handle (16-byte UUID).
    pub webauthn_user_id: Vec<u8>,
    /// Password hash, if a password is set.
    pub password: Option<StoredPassword>,
    /// Stored (possibly sealed) TOTP secret.
    pub totp_secret: Option<Vec<u8>>,
    /// TOTP enrolment confirmed.
    pub totp_enabled: bool,
    /// Last accepted TOTP step.
    pub totp_last_step: Option<i64>,
    /// Enrolment completed.
    pub enrolled: bool,
    /// Disabled.
    pub disabled: bool,
    /// Creation time.
    pub created_at: Timestamp,
}

impl UserRow {
    /// The wire form.
    pub fn info(&self) -> UserInfo {
        UserInfo {
            id: self.id,
            username: self.username.clone(),
            display_name: self.display_name.clone(),
            role: self.role,
        }
    }

    /// Whether the account may log in at all.
    pub fn active(&self) -> bool {
        self.enrolled && !self.disabled
    }
}

const COLS: &str = "id, username, display_name, role, webauthn_user_id, password_hash, \
    pepper_version, totp_secret, totp_enabled_at IS NOT NULL, totp_last_step, \
    enrolled_at IS NOT NULL, disabled_at IS NOT NULL, created_at";

fn map(r: &Row<'_>) -> rusqlite::Result<UserRow> {
    let hash: Option<String> = r.get(5)?;
    let version: Option<u32> = r.get(6)?;
    Ok(UserRow {
        id: r.get(0)?,
        username: r.get(1)?,
        display_name: r.get(2)?,
        role: r.get(3)?,
        webauthn_user_id: r.get(4)?,
        password: hash.map(|hash| StoredPassword {
            hash,
            pepper_version: version.unwrap_or(0),
        }),
        totp_secret: r.get(7)?,
        totp_enabled: r.get(8)?,
        totp_last_step: r.get(9)?,
        enrolled: r.get(10)?,
        disabled: r.get(11)?,
        created_at: r.get(12)?,
    })
}

/// The key a username is unique by (NFC, Unicode lower case).
pub fn username_key(username: &str) -> String {
    gallery_types::tags::name_key(username.trim())
}

/// Validates and trims a username.
pub fn validate_username(username: &str) -> AuthResult<String> {
    let u = username.trim();
    let n = u.chars().count();
    if n == 0 || n > MAX_USERNAME_CHARS {
        return Err(AuthError::Validation(format!(
            "username must have 1–{MAX_USERNAME_CHARS} characters"
        )));
    }
    if u.chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == ':' || c == '/')
    {
        return Err(AuthError::Validation(
            "username must not contain whitespace, control characters, ':' or '/'".into(),
        ));
    }
    Ok(u.to_owned())
}

/// Validates and trims a display name.
pub fn validate_display_name(name: &str) -> AuthResult<String> {
    let d = name.trim();
    let n = d.chars().count();
    if n == 0 || n > MAX_DISPLAY_NAME_CHARS || d.chars().any(char::is_control) {
        return Err(AuthError::Validation(format!(
            "display name must have 1–{MAX_DISPLAY_NAME_CHARS} printable characters"
        )));
    }
    Ok(d.to_owned())
}

/// User by id.
pub fn get(conn: &Connection, id: UserId) -> AuthResult<Option<UserRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM users WHERE id = ?1"),
            [id],
            map,
        )
        .optional()?)
}

/// User by login name (case-insensitive by [`username_key`]).
pub fn by_username(conn: &Connection, username: &str) -> AuthResult<Option<UserRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM users WHERE username_key = ?1"),
            [username_key(username)],
            map,
        )
        .optional()?)
}

/// User by WebAuthn user handle.
pub fn by_webauthn_id(conn: &Connection, handle: &[u8]) -> AuthResult<Option<UserRow>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COLS} FROM users WHERE webauthn_user_id = ?1"),
            [handle],
            map,
        )
        .optional()?)
}

/// A pending invitation's user, if `hash` names one that has not expired.
pub fn by_invitation(
    conn: &Connection,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<Option<UserRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS} FROM users WHERE invitation_hash = ?1 AND invitation_expires > ?2 \
                 AND enrolled_at IS NULL AND disabled_at IS NULL"
            ),
            params![&hash[..], now],
            map,
        )
        .optional()?)
}

/// A new user.
#[derive(Debug, Clone)]
pub struct NewUser {
    /// Validated username.
    pub username: String,
    /// Validated display name.
    pub display_name: String,
    /// Role.
    pub role: Role,
    /// WebAuthn user handle (16 bytes).
    pub webauthn_user_id: Vec<u8>,
    /// Invitation token hash and expiry (pending users).
    pub invitation: Option<([u8; 32], Timestamp)>,
    /// Created already enrolled (first-run setup).
    pub enrolled: bool,
}

/// Inserts a user. `AlreadyExists` when the username is taken.
pub fn insert(conn: &Connection, u: &NewUser, now: Timestamp) -> AuthResult<UserId> {
    let (inv_hash, inv_exp) = match &u.invitation {
        Some((h, e)) => (Some(h.to_vec()), Some(*e)),
        None => (None, None),
    };
    let r = conn.execute(
        "INSERT INTO users (username, username_key, display_name, role, webauthn_user_id, \
         invitation_hash, invitation_expires, enrolled_at, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            u.username,
            username_key(&u.username),
            u.display_name,
            u.role,
            u.webauthn_user_id,
            inv_hash,
            inv_exp,
            u.enrolled.then_some(now),
            now
        ],
    );
    match r {
        Ok(_) => Ok(UserId(conn.last_insert_rowid())),
        Err(e) if is_unique_violation(&e) => {
            Err(AuthError::AlreadyExists("username is already taken".into()))
        }
        Err(e) => Err(e.into()),
    }
}

/// True until an enrolled admin exists.
pub fn setup_required(conn: &Connection) -> AuthResult<bool> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM users WHERE role = 'admin' AND enrolled_at IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    Ok(n == 0)
}

/// Enrolled, enabled admins.
pub fn active_admin_count(conn: &Connection) -> AuthResult<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM users WHERE role = 'admin' AND enrolled_at IS NOT NULL \
         AND disabled_at IS NULL",
        [],
        |r| r.get(0),
    )?)
}

/// Completes enrolment: clears the invitation. Returns false when the invitation is no
/// longer pending (already redeemed concurrently).
pub fn complete_invitation(
    conn: &Connection,
    id: UserId,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE users SET enrolled_at = ?3, invitation_hash = NULL, invitation_expires = NULL, \
         updated_at = ?3 WHERE id = ?1 AND invitation_hash = ?2 AND invitation_expires > ?3 \
         AND enrolled_at IS NULL AND disabled_at IS NULL",
        params![id, &hash[..], now],
    )?;
    Ok(n == 1)
}

/// Sets or clears the password.
pub fn set_password(
    conn: &Connection,
    id: UserId,
    pw: Option<&StoredPassword>,
    now: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "UPDATE users SET password_hash = ?2, pepper_version = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, pw.map(|p| &p.hash), pw.map(|p| p.pepper_version), now],
    )?;
    Ok(())
}

/// Replaces the password hash only if it is still `old` (re-hash after login).
/// Returns whether it was replaced.
pub fn upgrade_password(
    conn: &Connection,
    id: UserId,
    old: &str,
    new: &StoredPassword,
    now: Timestamp,
) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE users SET password_hash = ?3, pepper_version = ?4, updated_at = ?5 \
         WHERE id = ?1 AND password_hash = ?2",
        params![id, old, new.hash, new.pepper_version, now],
    )?;
    Ok(n == 1)
}

/// Enables TOTP with a sealed secret (`last_step` is the step used to confirm), or
/// disables it.
pub fn set_totp(
    conn: &Connection,
    id: UserId,
    totp: Option<(&[u8], i64)>,
    now: Timestamp,
) -> AuthResult<()> {
    match totp {
        Some((secret, step)) => conn.execute(
            "UPDATE users SET totp_secret = ?2, totp_enabled_at = ?4, totp_last_step = ?3, \
             updated_at = ?4 WHERE id = ?1",
            params![id, secret, step, now],
        )?,
        None => conn.execute(
            "UPDATE users SET totp_secret = NULL, totp_enabled_at = NULL, totp_last_step = NULL, \
             updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )?,
    };
    Ok(())
}

/// Atomically records `step` as used. False when it (or a later step) was already
/// used: the code is being replayed.
pub fn consume_totp_step(conn: &Connection, id: UserId, step: i64) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE users SET totp_last_step = ?2 WHERE id = ?1 AND totp_enabled_at IS NOT NULL \
         AND (totp_last_step IS NULL OR totp_last_step < ?2)",
        params![id, step],
    )?;
    Ok(n == 1)
}

/// Changes the display name.
pub fn set_display_name(
    conn: &Connection,
    id: UserId,
    name: &str,
    now: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "UPDATE users SET display_name = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, name, now],
    )?;
    Ok(())
}

/// Changes the role.
pub fn set_role(conn: &Connection, id: UserId, role: Role, now: Timestamp) -> AuthResult<()> {
    conn.execute(
        "UPDATE users SET role = ?2, updated_at = ?3 WHERE id = ?1",
        params![id, role, now],
    )?;
    Ok(())
}

/// Disables or re-enables.
pub fn set_disabled(
    conn: &Connection,
    id: UserId,
    disabled: bool,
    now: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "UPDATE users SET disabled_at = CASE WHEN ?2 THEN coalesce(disabled_at, ?3) END, \
         updated_at = ?3 WHERE id = ?1",
        params![id, disabled, now],
    )?;
    Ok(())
}

/// Deletes a user (credentials, sessions and devices cascade).
pub fn delete(conn: &Connection, id: UserId) -> AuthResult<bool> {
    Ok(conn.execute("DELETE FROM users WHERE id = ?1", [id])? == 1)
}

/// Wipes every credential and starts a new invitation (credential reset). Sessions and
/// devices are revoked.
pub fn reset_credentials(
    conn: &Connection,
    id: UserId,
    invitation: &[u8; 32],
    expires: Timestamp,
    now: Timestamp,
) -> AuthResult<()> {
    conn.execute("DELETE FROM passkeys WHERE user_id = ?1", [id])?;
    conn.execute("DELETE FROM recovery_codes WHERE user_id = ?1", [id])?;
    conn.execute(
        "UPDATE users SET password_hash = NULL, pepper_version = NULL, totp_secret = NULL, \
         totp_enabled_at = NULL, totp_last_step = NULL, enrolled_at = NULL, \
         invitation_hash = ?2, invitation_expires = ?3, updated_at = ?4 WHERE id = ?1",
        params![id, &invitation[..], expires, now],
    )?;
    super::sessions::revoke_all(conn, id, None, now)?;
    super::devices::revoke_all(conn, id, now)?;
    Ok(())
}

/// Replaces a pending user's invitation. False when the user is already enrolled.
pub fn reissue_invitation(
    conn: &Connection,
    id: UserId,
    invitation: &[u8; 32],
    expires: Timestamp,
    now: Timestamp,
) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE users SET invitation_hash = ?2, invitation_expires = ?3, updated_at = ?4 \
         WHERE id = ?1 AND enrolled_at IS NULL",
        params![id, &invitation[..], expires, now],
    )?;
    Ok(n == 1)
}

/// Users with `id > after`, ascending.
pub fn list(conn: &Connection, after: Option<UserId>, limit: u32) -> AuthResult<Vec<UserRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM users WHERE id > ?1 ORDER BY id LIMIT ?2"
    ))?;
    let rows = stmt
        .query_map(params![after.map_or(0, |u| u.0), limit], map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Credential and device counts of a user.
#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    /// Passkeys.
    pub passkeys: u32,
    /// Live (not revoked) devices.
    pub devices: u32,
    /// Unused recovery codes.
    pub recovery_codes: u32,
}

/// See [`Counts`].
pub fn counts(conn: &Connection, id: UserId) -> AuthResult<Counts> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM passkeys WHERE user_id = ?1), \
                (SELECT count(*) FROM devices WHERE user_id = ?1 AND revoked_at IS NULL), \
                (SELECT count(*) FROM recovery_codes WHERE user_id = ?1 AND used_at IS NULL)",
        [id],
        |r| {
            Ok(Counts {
                passkeys: r.get(0)?,
                devices: r.get(1)?,
                recovery_codes: r.get(2)?,
            })
        },
    )?)
}

/// Whether the account keeps a complete login path: a passkey, or a password with
/// TOTP. Every credential removal checks this afterwards ("never the last factor").
pub fn has_login_path(conn: &Connection, id: UserId) -> AuthResult<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM passkeys WHERE user_id = ?1) \
             OR EXISTS (SELECT 1 FROM users WHERE id = ?1 AND password_hash IS NOT NULL \
                        AND totp_enabled_at IS NOT NULL)",
        [id],
        |r| r.get(0),
    )?)
}

/// Pepper versions in use and one sealed TOTP secret, if any (startup check that the
/// loaded secrets can serve every account: the sample must decrypt).
pub fn secret_usage(conn: &Connection) -> AuthResult<(Vec<u32>, Option<Vec<u8>>)> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT pepper_version FROM users WHERE pepper_version IS NOT NULL")?;
    let versions = stmt
        .query_map([], |r| r.get::<_, u32>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let sealed: Option<Vec<u8>> = conn
        .query_row(
            "SELECT totp_secret FROM users WHERE totp_secret IS NOT NULL \
             AND substr(totp_secret, 1, 1) = x'01' LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok((versions, sealed))
}
