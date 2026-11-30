//! `sessions`: browser sessions. Only the SHA-256 of the cookie value is stored.

use gallery_db::rusqlite::{self, Connection, OptionalExtension, Row, params};
use gallery_types::{Role, SessionId, Timestamp, UserId};

use crate::error::AuthResult;

/// A row of `sessions`.
#[derive(Debug, Clone)]
pub struct SessionRow {
    /// Id.
    pub id: SessionId,
    /// Owner.
    pub user_id: UserId,
    /// Login time.
    pub created_at: Timestamp,
    /// Last request.
    pub last_seen_at: Timestamp,
    /// Idle expiry.
    pub idle_expires_at: Timestamp,
    /// Absolute expiry.
    pub absolute_expires_at: Timestamp,
    /// Last strong authentication.
    pub reauth_at: Timestamp,
    /// `User-Agent` at login.
    pub user_agent: Option<String>,
    /// Client IP at login.
    pub ip: Option<String>,
}

const COLS: &str = "s.id, s.user_id, s.created_at, s.last_seen_at, s.idle_expires_at, \
    s.absolute_expires_at, s.reauth_at, s.user_agent, s.ip";

fn map(r: &Row<'_>) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        created_at: r.get(2)?,
        last_seen_at: r.get(3)?,
        idle_expires_at: r.get(4)?,
        absolute_expires_at: r.get(5)?,
        reauth_at: r.get(6)?,
        user_agent: r.get(7)?,
        ip: r.get(8)?,
    })
}

/// Parameters of a new session.
#[derive(Debug, Clone)]
pub struct NewSession<'a> {
    /// Owner.
    pub user_id: UserId,
    /// SHA-256 of the cookie value.
    pub token_hash: &'a [u8; 32],
    /// `User-Agent`.
    pub user_agent: Option<&'a str>,
    /// Client IP.
    pub ip: Option<&'a str>,
    /// Idle expiry.
    pub idle_expires_at: Timestamp,
    /// Absolute expiry.
    pub absolute_expires_at: Timestamp,
}

/// Inserts a session (fresh login: `reauth_at = now`).
pub fn create(conn: &Connection, s: &NewSession<'_>, now: Timestamp) -> AuthResult<SessionId> {
    conn.execute(
        "INSERT INTO sessions (user_id, token_hash, created_at, last_seen_at, idle_expires_at, \
         absolute_expires_at, reauth_at, user_agent, ip) VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?3, ?6, ?7)",
        params![
            s.user_id,
            &s.token_hash[..],
            now,
            s.idle_expires_at.min(s.absolute_expires_at),
            s.absolute_expires_at,
            s.user_agent,
            s.ip
        ],
    )?;
    Ok(SessionId(conn.last_insert_rowid()))
}

/// The live session with this token hash and its user's current role. Sessions of
/// disabled or not-enrolled users are not live.
pub fn find_live(
    conn: &Connection,
    hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<Option<(SessionRow, Role)>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {COLS}, u.role FROM sessions s JOIN users u ON u.id = s.user_id \
                 WHERE s.token_hash = ?1 AND s.revoked_at IS NULL AND s.idle_expires_at > ?2 \
                 AND s.absolute_expires_at > ?2 AND u.disabled_at IS NULL \
                 AND u.enrolled_at IS NOT NULL"
            ),
            params![&hash[..], now],
            |r| Ok((map(r)?, r.get::<_, Role>(9)?)),
        )
        .optional()?)
}

/// Records activity and extends the idle expiry (never past the absolute one).
/// Monotonic: a touch older than the recorded activity (requests committing out of
/// order) changes nothing.
pub fn touch(
    conn: &Connection,
    id: SessionId,
    now: Timestamp,
    idle_expires_at: Timestamp,
) -> AuthResult<()> {
    conn.execute(
        "UPDATE sessions SET last_seen_at = ?2, \
         idle_expires_at = max(idle_expires_at, min(?3, absolute_expires_at)) \
         WHERE id = ?1 AND revoked_at IS NULL AND last_seen_at < ?2",
        params![id, now, idle_expires_at],
    )?;
    Ok(())
}

/// Replaces the token of a live session (rotation) and renews its idle expiry to
/// `idle_expires_at` (never past the absolute one); with `reauth` also records a strong
/// authentication now. Timestamps only move forward (see [`touch`]). Returns the
/// session's (unchanged) absolute expiry, `None` when the session is gone.
pub fn rotate(
    conn: &Connection,
    id: SessionId,
    new_hash: &[u8; 32],
    reauth: bool,
    now: Timestamp,
    idle_expires_at: Timestamp,
) -> AuthResult<Option<Timestamp>> {
    Ok(conn
        .query_row(
            "UPDATE sessions SET token_hash = ?2, last_seen_at = max(last_seen_at, ?3), \
             reauth_at = CASE WHEN ?4 THEN max(reauth_at, ?3) ELSE reauth_at END, \
             idle_expires_at = max(idle_expires_at, min(?5, absolute_expires_at)) \
             WHERE id = ?1 AND revoked_at IS NULL AND absolute_expires_at > ?3 \
             RETURNING absolute_expires_at",
            params![id, &new_hash[..], now, reauth, idle_expires_at],
            |r| r.get(0),
        )
        .optional()?)
}

/// Cookie lifetime of a session that ends at `absolute_expires_at`: what is left of it.
pub fn remaining(absolute_expires_at: Timestamp, now: Timestamp) -> std::time::Duration {
    let ms = absolute_expires_at
        .as_unix_ms()
        .saturating_sub(now.as_unix_ms());
    std::time::Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Revokes a session of `user_id`. False when it does not exist or is already revoked.
pub fn revoke(
    conn: &Connection,
    id: SessionId,
    user_id: UserId,
    now: Timestamp,
) -> AuthResult<bool> {
    let n = conn.execute(
        "UPDATE sessions SET revoked_at = ?3 WHERE id = ?1 AND user_id = ?2 AND revoked_at IS NULL",
        params![id, user_id, now],
    )?;
    Ok(n == 1)
}

/// Revokes the session whose cookie hashes to `token_hash`, live or expired (logout
/// must work after the idle expiry too). Returns the session and its user, `None`
/// when unknown or already revoked.
pub fn revoke_by_hash(
    conn: &Connection,
    token_hash: &[u8; 32],
    now: Timestamp,
) -> AuthResult<Option<(SessionId, UserId)>> {
    Ok(conn
        .query_row(
            "UPDATE sessions SET revoked_at = ?2 WHERE token_hash = ?1 AND revoked_at IS NULL \
             RETURNING id, user_id",
            params![&token_hash[..], now],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Revokes every live session of `user_id` except `keep`.
pub fn revoke_all(
    conn: &Connection,
    user_id: UserId,
    keep: Option<SessionId>,
    now: Timestamp,
) -> AuthResult<usize> {
    Ok(conn.execute(
        "UPDATE sessions SET revoked_at = ?2 WHERE user_id = ?1 AND revoked_at IS NULL \
         AND id IS NOT ?3",
        params![user_id, now, keep],
    )?)
}

/// Live sessions of `user_id`, newest first.
pub fn list(conn: &Connection, user_id: UserId, now: Timestamp) -> AuthResult<Vec<SessionRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLS} FROM sessions s WHERE s.user_id = ?1 AND s.revoked_at IS NULL \
         AND s.idle_expires_at > ?2 AND s.absolute_expires_at > ?2 ORDER BY s.id DESC LIMIT 500"
    ))?;
    let rows = stmt
        .query_map(params![user_id, now], map)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Deletes sessions that expired or were revoked before `cutoff`.
pub fn purge(conn: &Connection, cutoff: Timestamp) -> AuthResult<usize> {
    Ok(conn.execute(
        "DELETE FROM sessions WHERE absolute_expires_at < ?1 OR idle_expires_at < ?1 \
         OR revoked_at < ?1",
        [cutoff],
    )?)
}

#[cfg(test)]
mod tests {
    use gallery_db::rusqlite::Connection;

    use super::*;
    use crate::store::users::{self, NewUser};

    fn t(secs: i64) -> Timestamp {
        Timestamp::from_unix_secs(secs)
    }

    #[test]
    fn touches_are_monotonic() {
        let mut conn = Connection::open_in_memory().unwrap();
        gallery_db::migrate(
            &mut conn,
            &[gallery_db::CORE_MIGRATIONS, crate::MIGRATIONS],
            t(0),
        )
        .unwrap();
        let user = users::insert(
            &conn,
            &NewUser {
                username: "anna".into(),
                display_name: "Anna".into(),
                role: Role::Admin,
                webauthn_user_id: vec![7; 16],
                invitation: None,
                enrolled: true,
            },
            t(0),
        )
        .unwrap();
        let id = create(
            &conn,
            &NewSession {
                user_id: user,
                token_hash: &[1; 32],
                user_agent: None,
                ip: None,
                idle_expires_at: t(100),
                absolute_expires_at: t(10_000),
            },
            t(0),
        )
        .unwrap();
        touch(&conn, id, t(50), t(150)).unwrap();
        // An older request committing late must not move activity backwards.
        touch(&conn, id, t(40), t(140)).unwrap();
        let (s, _) = find_live(&conn, &[1; 32], t(145))
            .unwrap()
            .expect("still live");
        assert_eq!(s.last_seen_at, t(50));
        assert_eq!(s.idle_expires_at, t(150));
        // Nor may a rotation that started earlier but commits later.
        assert_eq!(
            rotate(&conn, id, &[2; 32], true, t(45), t(145)).unwrap(),
            Some(t(10_000)),
            "the absolute expiry stays"
        );
        let (s, _) = find_live(&conn, &[2; 32], t(146))
            .unwrap()
            .expect("rotated");
        assert_eq!(
            (s.last_seen_at, s.idle_expires_at, s.reauth_at),
            (t(50), t(150), t(45))
        );
    }
}
