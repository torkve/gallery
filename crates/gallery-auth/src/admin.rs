//! User administration, shared by the `/admin/users` routes and the `gallery user` CLI.
//! Every function runs inside the caller's write transaction and writes the audit log.

use std::time::Duration;

use gallery_db::rusqlite::Connection;
use gallery_types::api::admin::{AdminUser, UpdateUserRequest};
use gallery_types::api::{Cursor, Page, PageQuery};
use gallery_types::{Role, Timestamp, UserId};
use webauthn_rs::prelude::Uuid;

use crate::crypto::new_grouped_code;
use crate::error::{AuthError, AuthResult};
use crate::store::audit::{self, AuditRecord, actions};
use crate::store::users::{self, NewUser, UserRow};
use crate::store::{clamp_limit, devices, sessions};

/// Invitation lifetime.
pub const INVITATION_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
/// Random bytes of setup and invitation tokens (160 bits, `XXXX-…` in 8 groups).
pub const TOKEN_BYTES: usize = 20;

/// An invitation token (shown once).
#[derive(Debug, Clone)]
pub struct Invitation {
    /// The token.
    pub token: String,
    /// Expiry.
    pub expires: Timestamp,
}

/// Who performs an administrative action.
#[derive(Debug, Clone, Default)]
pub struct Actor {
    /// Acting user (`None` for the CLI).
    pub user_id: Option<UserId>,
    /// Client IP.
    pub ip: Option<String>,
}

fn new_invitation(now: Timestamp) -> AuthResult<(Invitation, [u8; 32])> {
    let (token, hash) = new_grouped_code(TOKEN_BYTES)?;
    Ok((
        Invitation {
            token,
            expires: now.saturating_add(INVITATION_TTL),
        },
        hash,
    ))
}

/// The admin view of a user.
pub fn admin_user(conn: &Connection, u: &UserRow) -> AuthResult<AdminUser> {
    let c = users::counts(conn, u.id)?;
    Ok(AdminUser {
        user: u.info(),
        disabled: u.disabled,
        enrolled: u.enrolled,
        has_password: u.password.is_some(),
        totp_enabled: u.totp_enabled,
        passkey_count: c.passkeys,
        device_count: c.devices,
        created_at: u.created_at,
    })
}

/// Users ordered by id.
pub fn list_users(conn: &Connection, q: &PageQuery) -> AuthResult<Page<AdminUser>> {
    let after = match &q.cursor {
        Some(c) => {
            Some(UserId(c.decode::<i64>().map_err(|_| {
                AuthError::Validation("invalid cursor".into())
            })?))
        }
        None => None,
    };
    let limit = clamp_limit(q.limit);
    let mut rows = users::list(conn, after, limit + 1)?;
    let next = if rows.len() > limit as usize {
        rows.truncate(limit as usize);
        rows.last().map(|u| Cursor::encode(&u.id.0))
    } else {
        None
    };
    let items = rows
        .iter()
        .map(|u| admin_user(conn, u))
        .collect::<AuthResult<Vec<_>>>()?;
    Ok(Page { items, next })
}

fn get(conn: &Connection, id: UserId) -> AuthResult<UserRow> {
    users::get(conn, id)?.ok_or(AuthError::NotFound)
}

/// User by login name (CLI).
pub fn find(conn: &Connection, username: &str) -> AuthResult<UserRow> {
    users::by_username(conn, username)?.ok_or(AuthError::NotFound)
}

/// Creates a pending user with an invitation.
pub fn create_user(
    conn: &Connection,
    actor: &Actor,
    username: &str,
    display_name: &str,
    role: Role,
    now: Timestamp,
) -> AuthResult<(UserRow, Invitation)> {
    let username = users::validate_username(username)?;
    let display_name = users::validate_display_name(display_name)?;
    let (inv, hash) = new_invitation(now)?;
    let id = users::insert(
        conn,
        &NewUser {
            username,
            display_name,
            role,
            webauthn_user_id: Uuid::new_v4().as_bytes().to_vec(),
            invitation: Some((hash, inv.expires)),
            enrolled: false,
        },
        now,
    )?;
    audit::record(
        conn,
        &AuditRecord::ok(actions::USER_CREATED, actor.user_id)
            .target(format!("user:{id}"))
            .ip(actor.ip.clone())
            .details(serde_json::json!({ "role": role })),
        now,
    )?;
    Ok((get(conn, id)?, inv))
}

fn guard_last_admin(conn: &Connection, u: &UserRow) -> AuthResult<()> {
    if u.role == Role::Admin && u.active() && users::active_admin_count(conn)? <= 1 {
        return Err(AuthError::Conflict(
            "the last enabled admin cannot be demoted, disabled or deleted".into(),
        ));
    }
    Ok(())
}

/// Applies an admin update. A role change or disabling revokes the user's sessions;
/// the last enabled admin cannot be demoted or disabled.
pub fn update_user(
    conn: &Connection,
    actor: &Actor,
    id: UserId,
    req: &UpdateUserRequest,
    now: Timestamp,
) -> AuthResult<UserRow> {
    let u = get(conn, id)?;
    if let Some(name) = &req.display_name {
        users::set_display_name(conn, id, &users::validate_display_name(name)?, now)?;
    }
    if let Some(role) = req.role.filter(|r| *r != u.role) {
        if u.role == Role::Admin {
            guard_last_admin(conn, &u)?;
        }
        users::set_role(conn, id, role, now)?;
        sessions::revoke_all(conn, id, None, now)?;
        audit::record(
            conn,
            &AuditRecord::ok(actions::ROLE_CHANGED, actor.user_id)
                .target(format!("user:{id}"))
                .ip(actor.ip.clone())
                .details(serde_json::json!({ "from": u.role, "to": role })),
            now,
        )?;
    }
    if let Some(disabled) = req.disabled.filter(|d| *d != u.disabled) {
        if disabled {
            let current = get(conn, id)?;
            guard_last_admin(conn, &current)?;
            sessions::revoke_all(conn, id, None, now)?;
        }
        users::set_disabled(conn, id, disabled, now)?;
        let action = if disabled {
            actions::USER_DISABLED
        } else {
            actions::USER_ENABLED
        };
        audit::record(
            conn,
            &AuditRecord::ok(action, actor.user_id)
                .target(format!("user:{id}"))
                .ip(actor.ip.clone()),
            now,
        )?;
    }
    get(conn, id)
}

/// Deletes a user and everything they own in the auth tables.
pub fn delete_user(conn: &Connection, actor: &Actor, id: UserId, now: Timestamp) -> AuthResult<()> {
    let u = get(conn, id)?;
    guard_last_admin(conn, &u)?;
    users::delete(conn, id)?;
    audit::record(
        conn,
        &AuditRecord::ok(actions::USER_DELETED, actor.user_id)
            .target(format!("user:{id}"))
            .ip(actor.ip.clone())
            .details(serde_json::json!({ "username": u.username })),
        now,
    )?;
    Ok(())
}

/// Credential reset: wipes passkeys, password, TOTP and recovery codes, revokes
/// sessions and devices, and issues a new invitation (the recovery path for a user who
/// lost every factor, including the only admin).
pub fn reset_user(
    conn: &Connection,
    actor: &Actor,
    id: UserId,
    now: Timestamp,
) -> AuthResult<Invitation> {
    get(conn, id)?;
    let (inv, hash) = new_invitation(now)?;
    users::reset_credentials(conn, id, &hash, inv.expires, now)?;
    audit::record(
        conn,
        &AuditRecord::ok(actions::USER_RESET, actor.user_id)
            .target(format!("user:{id}"))
            .ip(actor.ip.clone()),
        now,
    )?;
    Ok(inv)
}

/// A new invitation for a user who has not enrolled yet.
pub fn reinvite(
    conn: &Connection,
    actor: &Actor,
    id: UserId,
    now: Timestamp,
) -> AuthResult<Invitation> {
    get(conn, id)?;
    let (inv, hash) = new_invitation(now)?;
    if !users::reissue_invitation(conn, id, &hash, inv.expires, now)? {
        return Err(AuthError::Conflict(
            "the user has already enrolled; use reset to replace their credentials".into(),
        ));
    }
    audit::record(
        conn,
        &AuditRecord::ok(actions::INVITATION_REISSUED, actor.user_id)
            .target(format!("user:{id}"))
            .ip(actor.ip.clone()),
        now,
    )?;
    Ok(inv)
}

/// Revokes a device of any user (admin/CLI) or of `owner`.
pub fn revoke_device(
    conn: &Connection,
    actor: &Actor,
    id: gallery_types::DeviceId,
    owner: Option<UserId>,
    now: Timestamp,
) -> AuthResult<()> {
    if !devices::revoke(conn, id, owner, now)? {
        return Err(AuthError::NotFound);
    }
    audit::record(
        conn,
        &AuditRecord::ok(actions::DEVICE_REVOKED, actor.user_id)
            .target(format!("device:{id}"))
            .ip(actor.ip.clone()),
        now,
    )?;
    Ok(())
}
