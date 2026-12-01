//! Album membership per asset link and the album → tag / event mapping (amendment 4).
//!
//! `albums` of a link is the complete set **for that link**. Tag mode: a newly reported
//! album attaches its tag unless the item already has it; only attachments created by
//! sync are claimed (`sync_tag_claims`), and a claimed attachment is detached once no
//! membership of any link (any device) still resolves to the same (media, tag).
//! Attachments made in the web UI or by the Shotwell import are never claimed, so a
//! phone never removes them; a web detach removes the claim, and a membership the
//! phone keeps reporting does not re-attach it (server-side changes win).

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::api::sync::AlbumMapping;
use gallery_types::tags::name_key;
use gallery_types::{DeviceId, EventId, MediaId, TagId, Timestamp, Visibility};

use crate::error::{Error, Result};
use crate::ingest::ClientMapping;
use crate::settings::EventRules;
use crate::{events, tags};

/// One album as reported by a client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Album {
    /// `id:<album id>` or `name:<name_key>`.
    pub key: String,
    /// Display name (trimmed).
    pub name: String,
}

/// The key of an album: its stable id when the client sent one, else its name.
pub fn album_key(name: &str, id: Option<&str>) -> String {
    match id {
        Some(id) => format!("id:{}", id.trim()),
        None => format!("name:{}", name_key(name.trim())),
    }
}

/// Builds the album list from parallel `names` / `ids`. `None` when the input is
/// malformed (`ids` not parallel to `names`, empty or overlong entries).
pub fn parse(names: &[String], ids: Option<&[String]>) -> Option<Vec<Album>> {
    if names.len() > super::MAX_ALBUMS_PER_ASSET {
        return None;
    }
    if let Some(ids) = ids
        && ids.len() != names.len()
    {
        return None;
    }
    let mut out: Vec<Album> = Vec::with_capacity(names.len());
    for (i, n) in names.iter().enumerate() {
        let id = ids.map(|ids| ids[i].as_str());
        if !super::valid_text(n) || id.is_some_and(|i| !super::valid_text(i)) {
            return None;
        }
        let key = album_key(n, id);
        if out.iter().any(|a| a.key == key) {
            continue;
        }
        out.push(Album {
            key,
            name: n.trim().to_owned(),
        });
    }
    Some(out)
}

/// An album name as one tag segment: `/` would nest tags, so it becomes `∕`; control
/// characters are dropped.
pub fn tag_segment(name: &str) -> String {
    name.trim()
        .chars()
        .map(|c| if c == '/' { '∕' } else { c })
        .filter(|c| !c.is_control())
        .collect()
}

/// The tag path of an album below the configured root.
pub fn tag_path(root: &str, name: &str) -> Option<String> {
    let seg = tag_segment(name);
    if seg.is_empty() {
        return None;
    }
    let root = root.trim_matches('/');
    Some(if root.is_empty() {
        seg
    } else {
        format!("{root}/{seg}")
    })
}

type AlbumRow = (Option<TagId>, Option<EventId>, String);

fn album_row(conn: &Connection, device: DeviceId, key: &str) -> Result<Option<AlbumRow>> {
    Ok(conn
        .query_row(
            "SELECT tag_id, event_id, name FROM sync_albums WHERE device_id = ?1 AND album_key = ?2",
            params![device, key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?)
}

fn rename_album(
    conn: &Connection,
    device: DeviceId,
    a: &Album,
    old: &str,
    now: Timestamp,
) -> Result<()> {
    if old != a.name {
        conn.execute(
            "UPDATE sync_albums SET name = ?3, updated_at = ?4 WHERE device_id = ?1 AND album_key = ?2",
            params![device, a.key, a.name, now],
        )?;
    }
    Ok(())
}

/// The tag of album `a` of `device`: the stored one, `None` for a tombstone (the user
/// deleted the tag), or a tag created/found at `<root>/<name>` the first time.
fn resolve_tag(
    conn: &Connection,
    root: &str,
    device: DeviceId,
    a: &Album,
    now: Timestamp,
) -> Result<Option<TagId>> {
    if let Some((tag, _, old)) = album_row(conn, device, &a.key)? {
        rename_album(conn, device, a, &old, now)?;
        return Ok(tag);
    }
    let Some(path) = tag_path(root, &a.name) else {
        return Ok(None);
    };
    let tag = match tags::ensure_path(conn, &path, now) {
        Ok((t, _)) => t,
        Err(Error::Invalid { message, .. }) => {
            tracing::warn!(path = %path, reason = %message, "album name cannot become a tag; skipped");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    conn.execute(
        "INSERT INTO sync_albums (device_id, album_key, name, tag_id, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![device, a.key, a.name, tag, now],
    )?;
    Ok(Some(tag))
}

/// The album event of `a`, created (manual, named after the album) when missing.
fn resolve_event(
    conn: &Connection,
    device: DeviceId,
    a: &Album,
    now: Timestamp,
) -> Result<Option<EventId>> {
    let row = album_row(conn, device, &a.key)?;
    if let Some((_, Some(e), old)) = &row {
        rename_album(conn, device, a, old, now)?;
        return Ok(Some(*e));
    }
    let event = match events::create(conn, Some(&a.name), None, &[], Visibility::All, now) {
        Ok(e) => e,
        Err(Error::Invalid { message, .. }) => {
            tracing::warn!(album = %a.name, reason = %message, "album cannot become an event; skipped");
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    conn.execute(
        "INSERT INTO sync_albums (device_id, album_key, name, event_id, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (device_id, album_key) DO UPDATE SET event_id = excluded.event_id, \
             name = excluded.name, updated_at = excluded.updated_at",
        params![device, a.key, a.name, event, now],
    )?;
    Ok(Some(event))
}

fn memberships(
    conn: &Connection,
    device: DeviceId,
    local_id: &str,
) -> Result<Vec<(String, Option<TagId>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT album_key, tag_id FROM asset_link_albums WHERE device_id = ?1 AND local_id = ?2",
    )?;
    let rows = stmt
        .query_map(params![device, local_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn has_tag(conn: &Connection, media: MediaId, tag: TagId) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media_tags WHERE media_id = ?1 AND tag_id = ?2",
            params![media, tag],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Attaches `tag` to `media` and claims the attachment, unless it already exists
/// (then it belongs to whoever made it). Returns whether the item changed.
pub(crate) fn attach_claimed(
    conn: &Connection,
    media: MediaId,
    tag: TagId,
    now: Timestamp,
) -> Result<bool> {
    if has_tag(conn, media, tag)? {
        return Ok(false);
    }
    tags::set_attached(conn, &[tag], &[media], true, Visibility::All, now)?;
    conn.execute(
        "INSERT OR IGNORE INTO sync_tag_claims (media_id, tag_id, created_at) VALUES (?1, ?2, ?3)",
        params![media, tag, now],
    )?;
    Ok(true)
}

/// Detaches a sync-claimed attachment once no membership of any link still resolves to
/// it. Returns whether the item changed.
pub fn release_claim(
    conn: &Connection,
    media: MediaId,
    tag: TagId,
    now: Timestamp,
) -> Result<bool> {
    let claimed = conn
        .query_row(
            "SELECT 1 FROM sync_tag_claims WHERE media_id = ?1 AND tag_id = ?2",
            params![media, tag],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !claimed {
        return Ok(false);
    }
    let wanted = conn
        .query_row(
            "SELECT 1 FROM asset_link_albums ala JOIN asset_links al \
               ON al.device_id = ala.device_id AND al.local_id = ala.local_id \
             WHERE al.media_id = ?1 AND ala.tag_id = ?2 LIMIT 1",
            params![media, tag],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if wanted {
        return Ok(false);
    }
    let (changed, _) = tags::set_attached(conn, &[tag], &[media], false, Visibility::All, now)?;
    Ok(!changed.is_empty())
}

/// Replaces the album set of link `(device, local_id)` on `media`. Returns whether
/// anything changed (membership rows or the item).
#[allow(clippy::too_many_arguments)]
pub fn set_link_albums(
    conn: &Connection,
    mapping: &ClientMapping,
    events_rules: &EventRules,
    device: DeviceId,
    local_id: &str,
    media: MediaId,
    albums: &[Album],
    now: Timestamp,
) -> Result<bool> {
    let existing = memberships(conn, device, local_id)?;
    let mut changed = false;
    // Additions first, so a membership that only changed its key (names → ids)
    // still holds the attachment when the old row is released.
    for a in albums {
        if existing.iter().any(|(k, _)| *k == a.key) {
            if let Some((_, _, old)) = album_row(conn, device, &a.key)? {
                rename_album(conn, device, a, &old, now)?;
            }
            continue;
        }
        let tag = match mapping.album_mapping {
            AlbumMapping::Tag => {
                match resolve_tag(conn, &mapping.album_tag_root, device, a, now)? {
                    Some(t) => Some(t),
                    None => continue,
                }
            }
            AlbumMapping::Event => {
                // The event is decided below; the sync_albums row must exist for the FK.
                conn.execute(
                    "INSERT INTO sync_albums (device_id, album_key, name, updated_at) \
                     VALUES (?1, ?2, ?3, ?4) ON CONFLICT (device_id, album_key) DO NOTHING",
                    params![device, a.key, a.name, now],
                )?;
                None
            }
        };
        conn.execute(
            "INSERT INTO asset_link_albums (device_id, local_id, album_key, tag_id, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![device, local_id, a.key, tag, now],
        )?;
        changed = true;
        if let Some(t) = tag {
            attach_claimed(conn, media, t, now)?;
        }
    }
    for (key, tag) in &existing {
        if albums.iter().any(|a| a.key == *key) {
            continue;
        }
        conn.execute(
            "DELETE FROM asset_link_albums WHERE device_id = ?1 AND local_id = ?2 AND album_key = ?3",
            params![device, local_id, key],
        )?;
        changed = true;
        if let Some(t) = tag {
            release_claim(conn, media, *t, now)?;
        }
    }
    if mapping.album_mapping == AlbumMapping::Event {
        changed |= place_in_album_event(conn, events_rules, device, local_id, media, albums, now)?;
    }
    Ok(changed)
}

/// Event mode: the item goes into the event of its first album — but only when this
/// device created the item, and only out of an automatic event, no event, or an album
/// event of this device; leaving every album moves it back to its automatic event
/// only if this link had moved it and no other link of the device still holds it there.
fn place_in_album_event(
    conn: &Connection,
    rules: &EventRules,
    device: DeviceId,
    local_id: &str,
    media: MediaId,
    albums: &[Album],
    now: Timestamp,
) -> Result<bool> {
    // Moving an item between events changes the item: only its creator may
    // (DESIGN.md §10; a `known` link keeps just its memberships).
    if !super::authority::created_by(conn, device, media)? {
        return Ok(false);
    }
    let current: Option<EventId> =
        conn.query_row("SELECT event_id FROM media WHERE id = ?1", [media], |r| {
            r.get(0)
        })?;
    let placed: Option<EventId> = conn
        .query_row(
            "SELECT album_event_id FROM asset_link_state WHERE device_id = ?1 AND local_id = ?2",
            params![device, local_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let Some(first) = albums.first() else {
        // Another link of this device to the same item (duplicate content under a
        // second local id) may still hold the item in that album event.
        let still_claimed = match placed {
            Some(p) if current == placed => conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM asset_link_state s \
                     JOIN asset_links l ON l.device_id = s.device_id AND l.local_id = s.local_id \
                     WHERE s.device_id = ?1 AND s.local_id <> ?2 AND l.media_id = ?3 \
                       AND s.album_event_id = ?4)",
                params![device, local_id, media, p],
                |r| r.get::<_, bool>(0),
            )?,
            _ => false,
        };
        if placed.is_some() && current == placed && !still_claimed {
            events::move_media(conn, &[media], None, Visibility::All, now)?;
            events::assign_auto_event(conn, media, rules, now)?;
            set_placed(conn, device, local_id, None, now)?;
            return Ok(true);
        }
        if placed.is_some() {
            set_placed(conn, device, local_id, None, now)?;
        }
        return Ok(false);
    };
    let movable = match current {
        None => true,
        Some(e) if Some(e) == placed => true,
        Some(e) => conn.query_row(
            "SELECT (SELECT auto FROM events WHERE id = ?1) = 1 \
                     OR EXISTS (SELECT 1 FROM sync_albums WHERE device_id = ?2 AND event_id = ?1)",
            params![e, device],
            |r| r.get::<_, bool>(0),
        )?,
    };
    if !movable {
        return Ok(false);
    }
    let Some(target) = resolve_event(conn, device, first, now)? else {
        return Ok(false);
    };
    if current == Some(target) {
        if placed != Some(target) {
            set_placed(conn, device, local_id, Some(target), now)?;
        }
        return Ok(false);
    }
    events::move_media(conn, &[media], Some(target), Visibility::All, now)?;
    set_placed(conn, device, local_id, Some(target), now)?;
    Ok(true)
}

fn set_placed(
    conn: &Connection,
    device: DeviceId,
    local_id: &str,
    event: Option<EventId>,
    now: Timestamp,
) -> Result<()> {
    conn.execute(
        "INSERT INTO asset_link_state (device_id, local_id, album_event_id, updated_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (device_id, local_id) DO UPDATE SET album_event_id = excluded.album_event_id, \
             updated_at = excluded.updated_at",
        params![device, local_id, event, now],
    )?;
    Ok(())
}
