//! `audit_log`: security-relevant events (DESIGN.md §10 "Audit log").

use gallery_db::rusqlite::{self, Connection, params};
use gallery_types::api::admin::{AuditEntry, AuditQuery};
use gallery_types::api::{Cursor, Page};
use gallery_types::{AuditId, DeviceId, Timestamp, UserId};

use crate::error::{AuthError, AuthResult};

/// Action names written by this crate.
pub mod actions {
    /// Successful login (any method).
    pub const LOGIN: &str = "login";
    /// Failed login step.
    pub const LOGIN_FAILED: &str = "login_failed";
    /// Logout.
    pub const LOGOUT: &str = "logout";
    /// First-run setup completed.
    pub const SETUP_COMPLETED: &str = "setup_completed";
    /// An invitation was redeemed.
    pub const INVITATION_REDEEMED: &str = "invitation_redeemed";
    /// Passkey registered.
    pub const PASSKEY_ADDED: &str = "passkey_added";
    /// Passkey removed.
    pub const PASSKEY_REMOVED: &str = "passkey_removed";
    /// Password set, changed or removed.
    pub const PASSWORD_CHANGED: &str = "password_changed";
    /// TOTP enabled.
    pub const TOTP_ENABLED: &str = "totp_enabled";
    /// TOTP removed.
    pub const TOTP_REMOVED: &str = "totp_removed";
    /// Recovery codes regenerated.
    pub const RECOVERY_CODES_REGENERATED: &str = "recovery_codes_regenerated";
    /// A recovery code was used.
    pub const RECOVERY_CODE_USED: &str = "recovery_code_used";
    /// Session revoked.
    pub const SESSION_REVOKED: &str = "session_revoked";
    /// Pairing code created.
    pub const PAIRING_CREATED: &str = "pairing_created";
    /// Device paired.
    pub const DEVICE_PAIRED: &str = "device_paired";
    /// Failed pairing attempt.
    pub const PAIRING_FAILED: &str = "pairing_failed";
    /// Device revoked.
    pub const DEVICE_REVOKED: &str = "device_revoked";
    /// User created.
    pub const USER_CREATED: &str = "user_created";
    /// Role changed.
    pub const ROLE_CHANGED: &str = "role_changed";
    /// User disabled.
    pub const USER_DISABLED: &str = "user_disabled";
    /// User re-enabled.
    pub const USER_ENABLED: &str = "user_enabled";
    /// User deleted.
    pub const USER_DELETED: &str = "user_deleted";
    /// A pending user's invitation token was replaced.
    pub const INVITATION_REISSUED: &str = "invitation_reissued";
    /// Credentials reset and a new invitation issued.
    pub const USER_RESET: &str = "user_reset";
    /// A passkey assertion with a regressed signature counter (possible clone).
    pub const PASSKEY_COUNTER_REGRESSION: &str = "passkey_counter_regression";
}

/// An entry to write.
#[derive(Debug, Clone, Default)]
pub struct AuditRecord {
    /// Action name ([`actions`]).
    pub action: &'static str,
    /// Acting user.
    pub user_id: Option<UserId>,
    /// Acting device.
    pub device_id: Option<DeviceId>,
    /// Target (`user:2`, `device:3`, …).
    pub target: Option<String>,
    /// Client IP.
    pub ip: Option<String>,
    /// Outcome.
    pub success: bool,
    /// Extra data (never secrets).
    pub details: Option<serde_json::Value>,
}

impl AuditRecord {
    /// A successful action of `user`.
    pub fn ok(action: &'static str, user: Option<UserId>) -> Self {
        Self {
            action,
            user_id: user,
            success: true,
            ..Self::default()
        }
    }

    /// A failed action of `user`.
    pub fn failed(action: &'static str, user: Option<UserId>) -> Self {
        Self {
            action,
            user_id: user,
            success: false,
            ..Self::default()
        }
    }

    /// Sets the target.
    pub fn target(mut self, target: impl Into<String>) -> Self {
        self.target = Some(target.into());
        self
    }

    /// Sets the client IP.
    pub fn ip(mut self, ip: Option<String>) -> Self {
        self.ip = ip;
        self
    }

    /// Sets the device.
    pub fn device(mut self, device: DeviceId) -> Self {
        self.device_id = Some(device);
        self
    }

    /// Sets the details.
    pub fn details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }
}

/// Deletes entries recorded before `cutoff` (audit retention). Returns how many.
pub fn purge(conn: &Connection, cutoff: Timestamp) -> AuthResult<usize> {
    Ok(conn.execute("DELETE FROM audit_log WHERE at < ?1", [cutoff])?)
}

/// Appends an entry.
pub fn record(conn: &Connection, r: &AuditRecord, now: Timestamp) -> AuthResult<()> {
    conn.execute(
        "INSERT INTO audit_log (at, user_id, device_id, action, target, ip, success, details_json) \
         VALUES (?1, (SELECT id FROM users WHERE id = ?2), (SELECT id FROM devices WHERE id = ?3), \
         ?4, ?5, ?6, ?7, ?8)",
        params![
            now,
            r.user_id,
            r.device_id,
            r.action,
            r.target,
            r.ip,
            r.success,
            r.details.as_ref().map(serde_json::Value::to_string)
        ],
    )?;
    Ok(())
}

/// Entries newest first, filtered and paged by id.
pub fn list(conn: &Connection, q: &AuditQuery) -> AuthResult<Page<AuditEntry>> {
    let before: Option<i64> = match &q.cursor {
        Some(c) => Some(
            c.decode::<i64>()
                .map_err(|_| AuthError::Validation("invalid cursor".into()))?,
        ),
        None => None,
    };
    let limit = super::clamp_limit(q.limit);
    let mut stmt = conn.prepare(
        "SELECT id, at, user_id, device_id, action, target, ip, success, details_json \
         FROM audit_log WHERE (?1 IS NULL OR user_id = ?1) AND (?2 IS NULL OR action = ?2) \
         AND (?3 IS NULL OR id < ?3) ORDER BY id DESC LIMIT ?4",
    )?;
    let mut items = stmt
        .query_map(
            params![q.user, q.action, before, i64::from(limit) + 1],
            |r| {
                let details: Option<String> = r.get(8)?;
                Ok(AuditEntry {
                    id: r.get::<_, AuditId>(0)?,
                    at: r.get(1)?,
                    user_id: r.get(2)?,
                    device_id: r.get(3)?,
                    action: r.get(4)?,
                    target: r.get(5)?,
                    ip: r.get(6)?,
                    success: r.get(7)?,
                    details: details.and_then(|d| serde_json::from_str(&d).ok()),
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items.last().map(|e| Cursor::encode(&e.id.0))
    } else {
        None
    };
    Ok(Page { items, next })
}
