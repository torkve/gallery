//! Link facts recorded with phone uploads and known-content links (amendment 4), and
//! the per-link state helpers shared with [`super::delta`].

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::api::sync::FavoriteMapping;
use gallery_types::{ChangeEntity, ChangeOp, DeviceId, MediaId, Timestamp};

use super::albums::{self, Album};
use crate::error::Result;
use crate::ingest::ClientMapping;
use crate::settings::EventRules;

/// What a phone upload says about its asset (from `client_meta`).
#[derive(Debug, Clone, Copy, Default)]
pub struct LinkFacts<'a> {
    /// Album names (the complete set for this link).
    pub albums: &'a [String],
    /// Album ids parallel to `albums` (empty: none sent).
    pub album_ids: &'a [String],
    /// Favourite.
    pub favorite: Option<bool>,
    /// Hidden.
    pub hidden: Option<bool>,
    /// Burst id.
    pub burst_id: Option<&'a str>,
    /// Picked frame of its burst.
    pub burst_picked: Option<bool>,
    /// Live Photo pairing id.
    pub live_photo_id: Option<&'a str>,
}

/// How the item came to this link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// The import created the item; the commit already applied favourite, hidden
    /// and the burst flag from `client_meta`, so only the per-link records are kept.
    Created,
    /// A known/duplicate answer, or a further resource attached to an existing item:
    /// favourite and a picked burst frame are applied if not already set, and — only
    /// on an item this device created ([`super::authority`]) — hidden and the burst
    /// group (a link never lowers anything here; later `/sync/assets` deltas do).
    Existing,
}

/// Per-link state row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkState {
    /// Live Photo id.
    pub live_photo_id: Option<String>,
    /// Burst id.
    pub burst_id: Option<String>,
    /// This link raised the favourite mapping.
    pub favorite_set: bool,
    /// This link flagged the picked burst frame.
    pub burst_flagged: bool,
}

/// The state of link `(device, local_id)` (defaults when it has none).
pub fn state(conn: &Connection, device: DeviceId, local_id: &str) -> Result<LinkState> {
    Ok(conn
        .query_row(
            "SELECT live_photo_id, burst_id, favorite_set, burst_flagged FROM asset_link_state \
             WHERE device_id = ?1 AND local_id = ?2",
            params![device, local_id],
            |r| {
                Ok(LinkState {
                    live_photo_id: r.get(0)?,
                    burst_id: r.get(1)?,
                    favorite_set: r.get(2)?,
                    burst_flagged: r.get(3)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// Writes the state of link `(device, local_id)` (keeps `album_event_id`).
pub fn store_state(
    conn: &Connection,
    device: DeviceId,
    local_id: &str,
    s: &LinkState,
    now: Timestamp,
) -> Result<()> {
    conn.execute(
        "INSERT INTO asset_link_state (device_id, local_id, live_photo_id, burst_id, favorite_set, \
             burst_flagged, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT (device_id, local_id) DO UPDATE SET live_photo_id = excluded.live_photo_id, \
             burst_id = excluded.burst_id, favorite_set = excluded.favorite_set, \
             burst_flagged = excluded.burst_flagged, updated_at = excluded.updated_at",
        params![
            device,
            local_id,
            s.live_photo_id,
            s.burst_id,
            s.favorite_set,
            s.burst_flagged,
            now
        ],
    )?;
    Ok(())
}

/// The media item another link of `device` with Live Photo id `live` points to (its
/// original, if it has one). Pairs resources of one Live Photo uploaded under
/// different local ids; never crosses devices.
pub fn live_photo_partner(
    conn: &Connection,
    device: DeviceId,
    live: &str,
    local_id: Option<&str>,
) -> Result<Option<MediaId>> {
    Ok(conn
        .query_row(
            "SELECT al.media_id FROM asset_link_state s \
               JOIN asset_links al ON al.device_id = s.device_id AND al.local_id = s.local_id \
             WHERE s.device_id = ?1 AND s.live_photo_id = ?2 AND s.local_id IS NOT ?3 \
             ORDER BY al.variant = 'original' DESC, al.created_at LIMIT 1",
            params![device, live, local_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// A per-link assertion that sync tracks (see `asset_link_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Assertion {
    /// `favorite_set`.
    Favorite,
    /// `burst_flagged`.
    BurstPicked,
}

/// Whether another link (any device) of the same item holds `what`: then the value
/// is shared and joining it makes this link a co-owner; dropping it lowers the value
/// only when no other link still asserts it.
pub fn others_assert(
    conn: &Connection,
    media: MediaId,
    device: DeviceId,
    local_id: &str,
    what: Assertion,
) -> Result<bool> {
    let col = match what {
        Assertion::Favorite => "favorite_set",
        Assertion::BurstPicked => "burst_flagged",
    };
    Ok(conn
        .query_row(
            &format!(
                "SELECT 1 FROM asset_link_state s JOIN asset_links al \
                   ON al.device_id = s.device_id AND al.local_id = s.local_id \
                 WHERE al.media_id = ?1 AND s.{col} = 1 \
                   AND NOT (s.device_id = ?2 AND s.local_id = ?3) LIMIT 1"
            ),
            params![media, device, local_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether the media value behind `what` is held by an assertion other than this
/// link's own `what`: another link's same assertion, or — with the favourite mapped
/// to the flag — any favourite or picked-frame assertion holding the flag.
pub fn held_elsewhere(
    conn: &Connection,
    fav: FavoriteMapping,
    media: MediaId,
    device: DeviceId,
    local_id: &str,
    own: &LinkState,
    what: Assertion,
) -> Result<bool> {
    if others_assert(conn, media, device, local_id, what)? {
        return Ok(true);
    }
    if fav != FavoriteMapping::Flagged {
        return Ok(false);
    }
    let (own_other, other) = match what {
        Assertion::Favorite => (own.burst_flagged, Assertion::BurstPicked),
        Assertion::BurstPicked => (own.favorite_set, Assertion::Favorite),
    };
    Ok(own_other || others_assert(conn, media, device, local_id, other)?)
}

/// The link `(device, local_id)` was re-pointed from `old` to `new` (call after its
/// `asset_links` rows moved). The link's ownership state moves with it instead of
/// being dropped, once no resource of the link still points to `old`:
///
/// * album memberships stay with the link (they describe the phone asset): their
///   claimed tag attachments are released on `old` and made (claimed) on `new`; in
///   event mode `old` leaves the album event this link had moved it into and `new`
///   is placed by the usual rule (only on an item this device created);
/// * the favourite and picked-frame assertions move: lowered on `old` unless another
///   assertion still holds them, raised on `new` (or joined when another link
///   already holds the value there, else dropped — the value is someone else's);
/// * the Live Photo and burst ids stay in the link's state; the burst group reaches
///   `new` only when this device created it.
///
/// A side out of the device's reach ([`super::authority::frozen_for`]: an item an
/// administrator hid) is not written: the link and its state still move, but the
/// frozen item keeps its tags, event, favourite, flag and burst group as they are.
#[allow(clippy::too_many_arguments)]
pub fn relinked(
    conn: &Connection,
    mapping: &ClientMapping,
    events: &EventRules,
    device: DeviceId,
    local_id: &str,
    old: MediaId,
    new: MediaId,
    now: Timestamp,
) -> Result<()> {
    if old == new {
        return Ok(());
    }
    let still_linked = conn
        .query_row(
            "SELECT 1 FROM asset_links WHERE device_id = ?1 AND local_id = ?2 AND media_id = ?3",
            params![device, local_id, old],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if still_linked {
        // Another resource of the asset still lives on `old` (a provisional item that
        // was not absorbed): its memberships and assertions keep applying there.
        return Ok(());
    }
    let old_frozen = super::authority::frozen_for(conn, device, old)?;
    let new_frozen = super::authority::frozen_for(conn, device, new)?;
    let mut old_changed = false;
    let mut new_changed = false;
    // Album memberships (tag mode: `tag_id` set).
    let memberships: Vec<(String, String, Option<gallery_types::TagId>)> = {
        let mut stmt = conn.prepare_cached(
            "SELECT ala.album_key, sa.name, ala.tag_id FROM asset_link_albums ala \
               JOIN sync_albums sa ON sa.device_id = ala.device_id AND sa.album_key = ala.album_key \
             WHERE ala.device_id = ?1 AND ala.local_id = ?2 ORDER BY ala.created_at, ala.album_key",
        )?;
        stmt.query_map(params![device, local_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    for (_, _, tag) in &memberships {
        if let Some(t) = tag {
            if !new_frozen {
                new_changed |= albums::attach_claimed(conn, new, *t, now)?;
            }
            if !old_frozen {
                old_changed |= albums::release_claim(conn, old, *t, now)?;
            }
        }
    }
    // Event mode: leave the album event this link placed `old` in, then place `new`.
    let placed: Option<gallery_types::EventId> = conn
        .query_row(
            "SELECT album_event_id FROM asset_link_state WHERE device_id = ?1 AND local_id = ?2",
            params![device, local_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(p) = placed {
        let current: Option<gallery_types::EventId> = conn
            .query_row("SELECT event_id FROM media WHERE id = ?1", [old], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        if current == Some(p) && !old_frozen {
            crate::events::move_media(conn, &[old], None, gallery_types::Visibility::All, now)?;
            crate::events::assign_auto_event(conn, old, events, now)?;
            old_changed = true;
        }
        conn.execute(
            "UPDATE asset_link_state SET album_event_id = NULL, updated_at = ?3 \
             WHERE device_id = ?1 AND local_id = ?2",
            params![device, local_id, now],
        )?;
    }
    if mapping.album_mapping == gallery_types::api::sync::AlbumMapping::Event
        && !memberships.is_empty()
        && !new_frozen
    {
        let list: Vec<Album> = memberships
            .iter()
            .map(|(key, name, _)| Album {
                key: key.clone(),
                name: name.clone(),
            })
            .collect();
        new_changed |=
            albums::set_link_albums(conn, mapping, events, device, local_id, new, &list, now)?;
    }
    // Assertions.
    let mut st = state(conn, device, local_id)?;
    let none = LinkState::default();
    let fav = mapping.favorite;
    if st.favorite_set {
        if !old_frozen
            && !held_elsewhere(conn, fav, old, device, local_id, &none, Assertion::Favorite)?
        {
            old_changed |= lower_favorite(conn, fav, old)?;
        }
        if new_frozen {
            // Not asserted on an item out of reach.
            st.favorite_set = false;
        } else if raise_favorite(conn, fav, new)? {
            new_changed = true;
        } else {
            st.favorite_set =
                held_elsewhere(conn, fav, new, device, local_id, &none, Assertion::Favorite)?;
        }
    }
    if st.burst_flagged {
        if !old_frozen
            && !held_elsewhere(
                conn,
                fav,
                old,
                device,
                local_id,
                &none,
                Assertion::BurstPicked,
            )?
        {
            old_changed |= conn.execute(
                "UPDATE media SET flagged = 0 WHERE id = ?1 AND flagged = 1",
                [old],
            )? > 0;
        }
        if new_frozen {
            // Not asserted on an item out of reach.
            st.burst_flagged = false;
        } else if conn.execute(
            "UPDATE media SET flagged = 1 WHERE id = ?1 AND flagged = 0",
            [new],
        )? > 0
        {
            new_changed = true;
        } else {
            // The link's own favourite, just moved, may hold the flag (favourite
            // mapped to the flag): then the picked-frame assertion joins it.
            let own = st.clone();
            st.burst_flagged = held_elsewhere(
                conn,
                fav,
                new,
                device,
                local_id,
                &own,
                Assertion::BurstPicked,
            )?;
        }
    }
    if let Some(b) = st.burst_id.as_deref()
        && !new_frozen
        && super::authority::created_by(conn, device, new)?
    {
        new_changed |= conn.execute(
            "UPDATE media SET burst_id = ?2 WHERE id = ?1 AND burst_id IS NULL",
            params![new, b],
        )? > 0;
    }
    if st != state(conn, device, local_id)? {
        store_state(conn, device, local_id, &st, now)?;
    }
    for (m, changed) in [(old, old_changed), (new, new_changed)] {
        if changed {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Media,
                m.0,
                ChangeOp::Update,
                gallery_db::changelog::media_scope(conn, m.0)?,
                now,
            )?;
        }
    }
    Ok(())
}

/// Merges the per-link state of `old_local` into that of `new_local` before a re-key
/// (amendment 7) moves the link: where both ids have a state row, the new row keeps
/// its values and gains the old row's assertions (`favorite_set`, `burst_flagged`)
/// and any id or album event it lacks, so the re-key drops nothing the old link
/// owned. A link's album memberships merge by themselves (rows of the old id that the
/// new id lacks move; the same album is one row), and so do its resources. Call it
/// inside the re-key's transaction, before the rows move.
pub fn merge_rekeyed_state(
    conn: &Connection,
    device: DeviceId,
    old_local: &str,
    new_local: &str,
    now: Timestamp,
) -> Result<()> {
    conn.execute(
        "UPDATE asset_link_state AS n SET \
             live_photo_id = coalesce(n.live_photo_id, o.live_photo_id), \
             burst_id = coalesce(n.burst_id, o.burst_id), \
             favorite_set = max(n.favorite_set, o.favorite_set), \
             burst_flagged = max(n.burst_flagged, o.burst_flagged), \
             album_event_id = coalesce(n.album_event_id, o.album_event_id), \
             updated_at = ?4 \
         FROM asset_link_state AS o \
         WHERE n.device_id = ?1 AND n.local_id = ?3 AND o.device_id = ?1 AND o.local_id = ?2",
        params![device, old_local, new_local, now],
    )?;
    // Resource rows the new id already has keep their media; a cloud id only the old
    // row knew is kept.
    conn.execute(
        "UPDATE asset_links AS n SET cloud_id = o.cloud_id \
         FROM asset_links AS o \
         WHERE n.device_id = ?1 AND n.local_id = ?3 AND n.cloud_id IS NULL \
           AND o.device_id = ?1 AND o.local_id = ?2 AND o.variant = n.variant \
           AND o.cloud_id IS NOT NULL",
        params![device, old_local, new_local],
    )?;
    Ok(())
}

/// Raises the favourite mapping on `media`. Returns whether the item changed.
pub fn raise_favorite(conn: &Connection, fav: FavoriteMapping, media: MediaId) -> Result<bool> {
    let sql = match fav {
        FavoriteMapping::Rating5 => "UPDATE media SET rating = 5 WHERE id = ?1 AND rating <> 5",
        FavoriteMapping::Flagged => "UPDATE media SET flagged = 1 WHERE id = ?1 AND flagged = 0",
    };
    Ok(conn.execute(sql, [media])? > 0)
}

/// Undoes [`raise_favorite`]. Returns whether the item changed.
pub fn lower_favorite(conn: &Connection, fav: FavoriteMapping, media: MediaId) -> Result<bool> {
    let sql = match fav {
        FavoriteMapping::Rating5 => "UPDATE media SET rating = 0 WHERE id = ?1 AND rating = 5",
        FavoriteMapping::Flagged => "UPDATE media SET flagged = 0 WHERE id = ?1 AND flagged = 1",
    };
    Ok(conn.execute(sql, [media])? > 0)
}

/// Records what a phone upload says about its asset for link `(device, local_id)` →
/// `media`: albums as the link's complete album set, favourite / hidden / burst as
/// described by `kind`, and the Live Photo id for pairing later resources.
#[allow(clippy::too_many_arguments)]
pub fn record_link_facts(
    conn: &Connection,
    mapping: &ClientMapping,
    events: &EventRules,
    device: DeviceId,
    local_id: &str,
    media: MediaId,
    facts: &LinkFacts<'_>,
    kind: LinkKind,
    now: Timestamp,
) -> Result<()> {
    // A hidden item is out of a non-admin device's reach, even one it created: its
    // facts are ignored. (Those of an upload that just created the item, hidden by the
    // `upload_hidden` rule, still apply.)
    if kind != LinkKind::Created && super::authority::frozen_for(conn, device, media)? {
        return Ok(());
    }
    // Hiding by `client_meta` shows in the change feed as that transition.
    let was_hidden = gallery_db::changelog::media_hidden(conn, media.0)?;
    // An upload without albums leaves the link's memberships alone (a further
    // resource may carry less metadata than the original); removal from every album
    // arrives as a `/sync/assets` delta.
    if !facts.albums.is_empty() {
        let ids = (!facts.album_ids.is_empty()).then_some(facts.album_ids);
        match albums::parse(facts.albums, ids) {
            Some(list) => {
                let list: Vec<Album> = list;
                albums::set_link_albums(
                    conn, mapping, events, device, local_id, media, &list, now,
                )?;
            }
            None => {
                tracing::warn!(%media, "client_meta albums are malformed; album membership not recorded");
            }
        }
    }
    let mut st = state(conn, device, local_id)?;
    let mut changed = false;
    if let Some(l) = facts.live_photo_id {
        st.live_photo_id = Some(l.to_owned());
    }
    if let Some(b) = facts.burst_id {
        st.burst_id = Some(b.to_owned());
    }
    let favorite = facts.favorite == Some(true);
    let picked = facts.burst_picked == Some(true);
    match kind {
        LinkKind::Created => {
            st.favorite_set |= favorite;
            st.burst_flagged |= picked;
        }
        LinkKind::Existing => {
            // A link is not ownership (DESIGN.md §10): on an item this device did not
            // create, only the link's own assertions (favourite, picked frame) apply;
            // hidden and the item's burst group are the creator's.
            let owner = super::authority::created_by(conn, device, media)?;
            if favorite {
                if raise_favorite(conn, mapping.favorite, media)? {
                    st.favorite_set = true;
                    changed = true;
                } else if held_elsewhere(
                    conn,
                    mapping.favorite,
                    media,
                    device,
                    local_id,
                    &st,
                    Assertion::Favorite,
                )? {
                    st.favorite_set = true;
                }
            }
            if owner
                && facts.hidden == Some(true)
                && conn.execute(
                    // Hidden by an administrator's device: locked, as in the web UI (also
                    // an item a phone hid already).
                    "UPDATE media SET hidden = 1, hidden_locked = ?2 \
                     WHERE id = ?1 AND (hidden = 0 OR hidden_locked < ?2)",
                    params![media, super::authority::device_is_admin(conn, device)?],
                )? > 0
            {
                changed = true;
            }
            if let Some(b) = facts.burst_id.filter(|_| owner) {
                changed |= conn.execute(
                    "UPDATE media SET burst_id = ?2 WHERE id = ?1 AND burst_id IS NULL",
                    params![media, b],
                )? > 0;
            }
            if picked {
                if conn.execute(
                    "UPDATE media SET flagged = 1 WHERE id = ?1 AND flagged = 0",
                    [media],
                )? > 0
                {
                    st.burst_flagged = true;
                    changed = true;
                } else if held_elsewhere(
                    conn,
                    mapping.favorite,
                    media,
                    device,
                    local_id,
                    &st,
                    Assertion::BurstPicked,
                )? {
                    st.burst_flagged = true;
                }
            }
        }
    }
    store_state(conn, device, local_id, &st, now)?;
    if changed {
        crate::media::record_hidden_updates(conn, &[(media.0, was_hidden)], now)?;
    }
    Ok(())
}
