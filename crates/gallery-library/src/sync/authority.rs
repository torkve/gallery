//! Device authority over media items (DESIGN.md §10 "Device scope").
//!
//! A paired device holding only `upload`/`sync` must not be able to read the library
//! or touch anything it did not upload. Presenting the SHA-256 and size of content
//! that is already in the library gets it a `known`/`duplicate` link, but a link is
//! not ownership. The rules, used by every per-item decision of phone sync and ingest:
//!
//! | The device … | may change |
//! |---|---|
//! | created the item ([`created_by`]: the item's import roll is the device's) | every sync field of the item (hidden, edited, burst, capture time, location, album events), attach further resources, and — when no other device links it — propagate a deletion ([`may_propagate_deletion`]) |
//! | only linked it (`known` / `duplicate`) | only what its own link owns: its album memberships and the tag attachments they claimed, its favourite and picked-frame assertions (raised only by it, lowered only if no other assertion holds them), its link records (`cloud_id`, Live Photo id, re-keys) |
//!
//! Answers to a device without the `library` scope disclose a media id only for items
//! the device created ([`disclosed_media_id`]); elsewhere they carry an opaque
//! per-link handle ([`link_handle`]) derived only from what the client sent. A browser
//! session that may not know an item (a hidden one, for a user who is not an
//! administrator) gets the user's equivalent, [`user_handle`].

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use gallery_types::{DeviceId, MediaId, UserId};

use crate::error::Result;

/// Message of the error a write for a revoked device fails with: raised by the guard
/// triggers on device-keyed tables and by [`ensure_device_live`].
pub const DEVICE_REVOKED: &str = "device_revoked";

/// Whether `e` is the failure of a write for a revoked device.
pub fn is_device_revoked(e: &rusqlite::Error) -> bool {
    matches!(e, rusqlite::Error::SqliteFailure(_, Some(m)) if m == DEVICE_REVOKED)
}

/// Fails with the [`DEVICE_REVOKED`] error when `device` is revoked (or gone). Run it
/// inside the writing transaction of a device request, so a request authenticated
/// just before the device was unpaired changes nothing afterwards.
pub fn ensure_device_live(conn: &Connection, device: DeviceId) -> Result<()> {
    let live = conn
        .query_row(
            "SELECT revoked_at IS NULL FROM devices WHERE id = ?1",
            [device],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false);
    if live {
        return Ok(());
    }
    Err(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER),
        Some(DEVICE_REVOKED.to_owned()),
    )
    .into())
}

/// Whether the item was created by an import of `device`: its import roll belongs to
/// the device. Known content it linked, or an item it only added a resource to
/// before this rule existed, does not count.
pub fn created_by(conn: &Connection, device: DeviceId, media: MediaId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media m JOIN import_rolls r ON r.id = m.import_roll_id \
             WHERE m.id = ?1 AND r.device_id = ?2",
            params![media, device],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether the user of `device` is an administrator (a device whose user is gone is
/// not).
pub fn device_is_admin(conn: &Connection, device: DeviceId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM devices d JOIN users u ON u.id = d.user_id \
             WHERE d.id = ?1 AND u.role = 'admin'",
            [device],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `media` was hidden by an administrator or the Shotwell import
/// (`hidden_locked`), not by a non-admin's own phone.
pub fn hidden_locked(conn: &Connection, media: MediaId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT hidden AND hidden_locked FROM media WHERE id = ?1",
            [media],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether `media` is out of `device`'s reach (frozen): an administrator (or the
/// Shotwell import) hid it ([`hidden_locked`]) and the device's user is not an
/// administrator. Such a device changes none of the item's metadata or state — not
/// even of one it created — and its changes are ignored silently (as changes that need
/// no update); bytes it uploads for the item are still stored and attached. An item a
/// non-admin's own phone hid is not frozen.
pub fn frozen_for(conn: &Connection, device: DeviceId, media: MediaId) -> Result<bool> {
    Ok(hidden_locked(conn, media)? && !device_is_admin(conn, device)?)
}

/// Whether `device` may propagate a phone deletion of `media` (move it to the trash):
/// it created the item and no other device links it.
pub fn may_propagate_deletion(conn: &Connection, device: DeviceId, media: MediaId) -> Result<bool> {
    if !created_by(conn, device, media)? {
        return Ok(false);
    }
    Ok(conn
        .query_row(
            "SELECT 1 FROM asset_links WHERE media_id = ?1 AND device_id <> ?2 LIMIT 1",
            params![media, device],
            |_| Ok(()),
        )
        .optional()?
        .is_none())
}

/// The opaque handle a device gets instead of the media id of an item it did not
/// create. It is derived from the device id and `key` — the link's `local_id`, or
/// another value the client itself sent (`sha:<hex>`, `upload:<id>`) — so it reveals
/// nothing about the server's item, is stable for the link, and is negative, so it
/// never collides with a real media id (which are positive).
pub fn link_handle(device: DeviceId, key: &str) -> MediaId {
    handle(b"gallery-link-handle\0", device.0, key)
}

/// [`link_handle`] for a browser session of `user` (no device): what an upload answer
/// carries instead of the id of an item the user may not know (a hidden one, for a user
/// who is not an administrator).
pub fn user_handle(user: UserId, key: &str) -> MediaId {
    handle(b"gallery-user-handle\0", user.0, key)
}

fn handle(domain: &[u8], owner: i64, key: &str) -> MediaId {
    let mut h = Sha256::new();
    h.update(domain);
    h.update(owner.to_le_bytes());
    h.update(key.as_bytes());
    let d = h.finalize();
    let mut b = [0u8; 8];
    b.copy_from_slice(&d[..8]);
    // 52 bits: exact in a JavaScript number.
    let v = u64::from_le_bytes(b) & ((1u64 << 52) - 1);
    MediaId(-1 - i64::try_from(v).unwrap_or(0))
}

/// The id a device without the `library` scope is told for `media`: the media id when
/// it created the item, else [`link_handle`]`(device, key)`.
pub fn disclosed_media_id(
    conn: &Connection,
    device: DeviceId,
    media: MediaId,
    key: &str,
) -> Result<MediaId> {
    Ok(if created_by(conn, device, media)? {
        media
    } else {
        link_handle(device, key)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_are_negative_stable_and_per_device() {
        let a = link_handle(DeviceId(1), "L1");
        assert!(a.0 < 0);
        assert_eq!(a, link_handle(DeviceId(1), "L1"));
        assert_ne!(a, link_handle(DeviceId(2), "L1"));
        assert_ne!(a, link_handle(DeviceId(1), "L2"));
        assert!(a.0 >= -(1i64 << 52));
        let u = user_handle(UserId(1), "L1");
        assert!(u.0 < 0 && u.0 >= -(1i64 << 52));
        assert_eq!(u, user_handle(UserId(1), "L1"));
        assert_ne!(u, a, "users and devices have separate handles");
        assert_ne!(u, user_handle(UserId(2), "L1"));
    }
}
