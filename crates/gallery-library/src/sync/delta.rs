//! One `/sync/assets` item applied by the mapping rules (`docs/PROTOCOL.md` §7.2).
//!
//! Every step is idempotent: repeating an item (or a whole call after a chunk failed)
//! answers `unchanged` for what is already in place. A re-key replay (old id gone,
//! new id linked) counts as done.

use jiff::tz::TimeZone;
use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::api::sync::{AssetDelta, AssetOutcome, AssetRejection, AssetResult};
use gallery_types::time::LocalDateTime;
use gallery_types::{ChangeEntity, ChangeOp, DeviceId, MediaId, Timestamp, Visibility};

use super::albums::{self, Album};
use super::authority;
use super::links::{self, Assertion, LinkState};
use super::{Rules, valid_text};
use crate::error::Result;
use crate::settings::EventRules;

/// Audit action of a deletion propagated from a phone.
pub const AUDIT_DELETION: &str = "device_deletion_propagated";

/// What [`apply`] needs besides the item.
#[derive(Debug, Clone, Copy)]
pub struct Ctx<'a> {
    /// Mapping rules.
    pub rules: &'a Rules,
    /// Event rule (album events, moving back to the automatic event).
    pub events: &'a EventRules,
    /// Library default time zone (wall clock of a changed capture time when the
    /// offset is unknown).
    pub tz: &'a TimeZone,
    /// Calling device.
    pub device: DeviceId,
    /// What the device's user may see: only a device of an administrator may unhide.
    pub vis: Visibility,
}

/// Checks an item without touching the database; `Some(Invalid)` when malformed.
pub fn validate(item: &AssetDelta) -> Option<AssetRejection> {
    let bad = !valid_text(&item.local_id)
        || item
            .replaces_local_id
            .as_deref()
            .is_some_and(|r| !valid_text(r))
        || item.cloud_id.as_deref().is_some_and(|r| !valid_text(r))
        || item
            .live_photo_id
            .as_deref()
            .is_some_and(|r| !valid_text(r))
        || item.burst_id.as_deref().is_some_and(|r| !valid_text(r))
        || item.album_ids.is_some() && item.albums.is_none()
        || item
            .albums
            .as_deref()
            .is_some_and(|a| albums::parse(a, item.album_ids.as_deref()).is_none())
        || item.location.is_some_and(|g| g.validate().is_err());
    bad.then_some(AssetRejection::Invalid)
}

fn result(item: &AssetDelta, outcome: AssetOutcome, media: Option<MediaId>) -> AssetResult {
    AssetResult {
        local_id: item.local_id.clone(),
        outcome,
        media_id: media,
        reason: None,
    }
}

/// A rejected item.
pub fn rejected(item: &AssetDelta, reason: AssetRejection) -> AssetResult {
    AssetResult {
        reason: Some(reason),
        ..result(item, AssetOutcome::Rejected, None)
    }
}

/// The media item of link `(device, local_id)`: its original resource's item, else
/// the item of its oldest resource.
pub fn linked_media(
    conn: &Connection,
    device: DeviceId,
    local_id: &str,
) -> Result<Option<MediaId>> {
    Ok(conn
        .query_row(
            "SELECT media_id FROM asset_links WHERE device_id = ?1 AND local_id = ?2 \
             ORDER BY variant = 'original' DESC, created_at LIMIT 1",
            params![device, local_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Outcome of a re-key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rekey {
    /// The links moved.
    Moved,
    /// Nothing to move (already moved, or the old id was never linked).
    Nothing,
    /// Both ids are linked, to different media.
    Conflict,
}

fn link_media(conn: &Connection, device: DeviceId, local_id: &str) -> Result<Vec<MediaId>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT media_id FROM asset_links WHERE device_id = ?1 AND local_id = ?2 ORDER BY media_id",
    )?;
    let v = stmt
        .query_map(params![device, local_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// The media linked under `local_id` that are out of `device`'s reach
/// ([`authority::frozen_for`]): their link rows are not touched by its deltas.
fn frozen_links(conn: &Connection, device: DeviceId, local_id: &str) -> Result<Vec<MediaId>> {
    let mut out = Vec::new();
    for m in link_media(conn, device, local_id)? {
        if authority::frozen_for(conn, device, m)? {
            out.push(m);
        }
    }
    Ok(out)
}

/// Moves every link record of `old` to `new` (amendment 7: a MediaStore rebuild or a
/// library restore gave the asset a new local id) — except the resource links to the
/// media in `stay` (items out of the device's reach), which keep the old id. The link
/// state and album memberships move with the rest.
pub fn rekey(
    conn: &Connection,
    device: DeviceId,
    old: &str,
    new: &str,
    stay: &[MediaId],
    now: Timestamp,
) -> Result<Rekey> {
    if old == new {
        return Ok(Rekey::Nothing);
    }
    let from: Vec<MediaId> = link_media(conn, device, old)?
        .into_iter()
        .filter(|m| !stay.contains(m))
        .collect();
    if from.is_empty() {
        return Ok(Rekey::Nothing);
    }
    let stay = serde_json::to_string(stay)?;
    let to = link_media(conn, device, new)?;
    if !to.is_empty() && to.iter().any(|m| !from.contains(m)) {
        return Ok(Rekey::Conflict);
    }
    // The old id's link state (assertions, ids, album event) is merged into the new
    // id's before the old rows go, so a re-key loses no ownership state.
    super::links::merge_rekeyed_state(conn, device, old, new, now)?;
    // Rows the new id already has win (same media by the check above).
    conn.execute(
        "UPDATE OR IGNORE asset_links SET local_id = ?3, updated_at = ?4 \
         WHERE device_id = ?1 AND local_id = ?2 \
           AND media_id NOT IN (SELECT value FROM json_each(?5))",
        params![device, old, new, now, stay],
    )?;
    conn.execute(
        "DELETE FROM asset_links WHERE device_id = ?1 AND local_id = ?2 \
           AND media_id NOT IN (SELECT value FROM json_each(?3))",
        params![device, old, stay],
    )?;
    conn.execute(
        "UPDATE OR IGNORE asset_link_albums SET local_id = ?3 WHERE device_id = ?1 AND local_id = ?2",
        params![device, old, new],
    )?;
    conn.execute(
        "DELETE FROM asset_link_albums WHERE device_id = ?1 AND local_id = ?2",
        params![device, old],
    )?;
    conn.execute(
        "UPDATE OR IGNORE asset_link_state SET local_id = ?3, updated_at = ?4 WHERE device_id = ?1 AND local_id = ?2",
        params![device, old, new, now],
    )?;
    conn.execute(
        "DELETE FROM asset_link_state WHERE device_id = ?1 AND local_id = ?2",
        params![device, old],
    )?;
    Ok(Rekey::Moved)
}

fn trashed(conn: &Connection, media: MediaId) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT trashed_at IS NOT NULL FROM media WHERE id = ?1",
        [media],
        |r| r.get(0),
    )?)
}

fn audit_deletion(
    conn: &Connection,
    device: DeviceId,
    media: MediaId,
    local_id: &str,
    now: Timestamp,
) -> Result<()> {
    conn.execute(
        "INSERT INTO audit_log (at, user_id, device_id, action, target, success, details_json) \
         VALUES (?1, (SELECT user_id FROM devices WHERE id = ?2), ?2, ?3, ?4, 1, ?5)",
        params![
            now,
            device,
            AUDIT_DELETION,
            format!("media:{media}"),
            serde_json::json!({ "local_id": local_id }).to_string()
        ],
    )?;
    Ok(())
}

/// Applies one validated item. `delete_allowed` is false for deletions past the
/// per-call cap.
///
/// An item an administrator (or the import) hid is out of reach of a device whose user
/// is not an administrator ([`authority::frozen_for`]): checked first, before the
/// deletion cap and the re-key change anything. The device that created it is answered
/// `unchanged` (with its id); any other device gets exactly the answer a visible item
/// would get, but nothing is written (the item is probed in a savepoint that is rolled
/// back), so its answers tell nothing about the item being hidden.
pub fn apply(
    conn: &Connection,
    ctx: &Ctx<'_>,
    item: &AssetDelta,
    delete_allowed: bool,
    now: Timestamp,
) -> Result<AssetResult> {
    let target = match linked_media(conn, ctx.device, &item.local_id)? {
        Some(m) => Some(m),
        None => match item.replaces_local_id.as_deref() {
            Some(old) => linked_media(conn, ctx.device, old)?,
            None => None,
        },
    };
    if let Some(m) = target
        && !ctx.vis.sees_hidden()
        && authority::hidden_locked(conn, m)?
    {
        if authority::created_by(conn, ctx.device, m)? {
            return Ok(result(item, AssetOutcome::Unchanged, Some(m)));
        }
        conn.execute_batch("SAVEPOINT frozen_probe")?;
        let probe = apply_reachable(conn, ctx, item, delete_allowed, now);
        conn.execute_batch("ROLLBACK TO frozen_probe; RELEASE frozen_probe")?;
        return probe;
    }
    apply_reachable(conn, ctx, item, delete_allowed, now)
}

/// [`apply`] for an item within the device's reach.
fn apply_reachable(
    conn: &Connection,
    ctx: &Ctx<'_>,
    item: &AssetDelta,
    delete_allowed: bool,
    now: Timestamp,
) -> Result<AssetResult> {
    let device = ctx.device;
    let mut changed = false;
    // A deletion past the cap is refused before anything of the item (its re-key
    // included) is applied.
    if item.deleted && ctx.rules.propagate_deletions && !delete_allowed {
        let linked = match linked_media(conn, device, &item.local_id)? {
            Some(m) => Some(m),
            None => match item.replaces_local_id.as_deref() {
                Some(old) => linked_media(conn, device, old)?,
                None => None,
            },
        };
        let shown = match linked {
            Some(m) if authority::created_by(conn, device, m)? => Some(m),
            _ => None,
        };
        return Ok(AssetResult {
            media_id: shown,
            ..rejected(item, AssetRejection::DeleteCapExceeded)
        });
    }
    if let Some(old) = item.replaces_local_id.as_deref() {
        // The links to items out of the device's reach keep the old id.
        let stay = frozen_links(conn, device, old)?;
        match rekey(conn, device, old, &item.local_id, &stay, now)? {
            Rekey::Moved => changed = true,
            Rekey::Nothing => {}
            Rekey::Conflict => return Ok(rejected(item, AssetRejection::RekeyConflict)),
        }
    }
    let Some(media) = linked_media(conn, device, &item.local_id)? else {
        return Ok(result(item, AssetOutcome::NotLinked, None));
    };
    // Authority (DESIGN.md §10): full on items this device's import created; on
    // content it merely linked, only what its own link owns — and the item's id is
    // never disclosed.
    let owner = authority::created_by(conn, device, media)?;
    let shown = owner.then_some(media);
    if item.deleted {
        if !ctx.rules.propagate_deletions || !owner {
            return Ok(result(item, AssetOutcome::Ignored, shown));
        }
        if trashed(conn, media)? {
            return Ok(result(item, AssetOutcome::Unchanged, shown));
        }
        if !authority::may_propagate_deletion(conn, device, media)? {
            return Ok(result(item, AssetOutcome::Ignored, shown));
        }
        let out = crate::media::trash(conn, &[media], gallery_types::Visibility::All, now)?;
        if out.changed.is_empty() {
            return Ok(result(item, AssetOutcome::Unchanged, shown));
        }
        audit_deletion(conn, device, media, &item.local_id, now)?;
        return Ok(result(item, AssetOutcome::Applied, shown));
    }
    // Fields only the creator may change; on a mere link they are refused (the
    // link's own fields below still apply).
    let not_owner = !owner && creator_fields(item);

    let mut dirty = false; // direct media column updates (one change_log row)
    let was_hidden = gallery_db::changelog::media_hidden(conn, media.0)?;
    let fav_map = ctx.rules.mapping.favorite;
    let mut st: LinkState = links::state(conn, device, &item.local_id)?;
    let st_before = st.clone();
    if let Some(cid) = item.cloud_id.as_deref() {
        // Not on the resource links to items out of the device's reach.
        let stay = serde_json::to_string(&frozen_links(conn, device, &item.local_id)?)?;
        changed |= conn.execute(
            "UPDATE asset_links SET cloud_id = ?3 WHERE device_id = ?1 AND local_id = ?2 \
               AND cloud_id IS NOT ?3 AND media_id NOT IN (SELECT value FROM json_each(?4))",
            params![device, item.local_id, cid, stay],
        )? > 0;
    }
    match item.favorite {
        Some(true) => {
            if links::raise_favorite(conn, fav_map, media)? {
                st.favorite_set = true;
                dirty = true;
            } else if !st.favorite_set
                && links::held_elsewhere(
                    conn,
                    fav_map,
                    media,
                    device,
                    &item.local_id,
                    &st,
                    Assertion::Favorite,
                )?
            {
                st.favorite_set = true;
            }
        }
        Some(false) if st.favorite_set => {
            // Another assertion holding the same value keeps it.
            let keep = links::held_elsewhere(
                conn,
                fav_map,
                media,
                device,
                &item.local_id,
                &st,
                Assertion::Favorite,
            )?;
            if !keep {
                dirty |= links::lower_favorite(conn, fav_map, media)?;
            }
            st.favorite_set = false;
        }
        Some(false) | None => {}
    }
    // Hiding its own item is the device's call; unhiding is an administrator's (a
    // non-admin's `hidden: false` is not applied — the outcome follows the other fields).
    if let Some(h) = item
        .hidden
        .filter(|h| owner && (*h || ctx.vis.sees_hidden()))
    {
        // An administrator's device hides for good (`hidden_locked`, as in the web UI),
        // also an item a phone hid already; anybody else's phone hiding its own item
        // does not lock it.
        dirty |= conn.execute(
            "UPDATE media SET hidden = ?2, hidden_locked = ?3 \
             WHERE id = ?1 AND (hidden <> ?2 OR hidden_locked <> ?3)",
            params![media, h, h && ctx.vis.sees_hidden()],
        )? > 0;
    }
    if let Some(e) = item.edited.filter(|_| owner) {
        dirty |= set_edited(conn, media, e)?;
    }
    if let Some(b) = item.burst_id.as_deref().filter(|_| owner) {
        st.burst_id = Some(b.to_owned());
        dirty |= conn.execute(
            "UPDATE media SET burst_id = ?2 WHERE id = ?1 AND burst_id IS NOT ?2",
            params![media, b],
        )? > 0;
    }
    match item.burst_picked {
        Some(true) => {
            if conn.execute(
                "UPDATE media SET flagged = 1 WHERE id = ?1 AND flagged = 0",
                [media],
            )? > 0
            {
                st.burst_flagged = true;
                dirty = true;
            } else if !st.burst_flagged
                && links::held_elsewhere(
                    conn,
                    fav_map,
                    media,
                    device,
                    &item.local_id,
                    &st,
                    Assertion::BurstPicked,
                )?
            {
                st.burst_flagged = true;
            }
        }
        Some(false) if st.burst_flagged => {
            // Another assertion holding the flag keeps it.
            let keep = links::held_elsewhere(
                conn,
                fav_map,
                media,
                device,
                &item.local_id,
                &st,
                Assertion::BurstPicked,
            )?;
            if !keep {
                dirty |= conn.execute(
                    "UPDATE media SET flagged = 0 WHERE id = ?1 AND flagged = 1",
                    [media],
                )? > 0;
            }
            st.burst_flagged = false;
        }
        Some(false) | None => {}
    }
    if let Some(l) = item.live_photo_id.as_deref() {
        st.live_photo_id = Some(l.to_owned());
    }
    if let Some(t) = item.taken_at.filter(|_| owner)
        && set_taken(conn, media, t, ctx.tz)?
    {
        dirty = true;
        rederive_auto_event(conn, ctx.events, media, now)?;
    }
    if let Some(g) = item.location.filter(|_| owner) {
        changed |= set_device_location(conn, media, g, now)?;
    }
    if let Some(names) = item.albums.as_deref() {
        let list: Vec<Album> = albums::parse(names, item.album_ids.as_deref()).unwrap_or_default();
        changed |= albums::set_link_albums(
            conn,
            &ctx.rules.mapping,
            ctx.events,
            device,
            &item.local_id,
            media,
            &list,
            now,
        )?;
    }
    if st != st_before {
        links::store_state(conn, device, &item.local_id, &st, now)?;
        changed = true;
    }
    if dirty {
        // Hiding by the phone shows in the change feed as that transition. Places are
        // announced once the whole chunk is applied (`SyncService`), not per item.
        gallery_db::changelog::record_media_updates(conn, &[(media.0, was_hidden)], now)?;
    }
    if not_owner {
        return Ok(AssetResult {
            media_id: None,
            ..rejected(item, AssetRejection::NotOwner)
        });
    }
    let outcome = if changed || dirty {
        AssetOutcome::Applied
    } else {
        AssetOutcome::Unchanged
    };
    Ok(result(item, outcome, shown))
}

/// Whether the item sets a field that only the device that created the media item
/// may change (see [`authority`]).
fn creator_fields(item: &AssetDelta) -> bool {
    item.hidden.is_some()
        || item.edited.is_some()
        || item.burst_id.is_some()
        || item.taken_at.is_some()
        || item.location.is_some()
}

/// `edited: false` renders the original again (the `edited` file is kept);
/// `edited: true` shows the newest `edited` file again.
fn set_edited(conn: &Connection, media: MediaId, edited: bool) -> Result<bool> {
    if edited {
        let newest: Option<i64> = conn
            .query_row(
                "SELECT id FROM media_files WHERE media_id = ?1 AND role = 'edited' ORDER BY id DESC LIMIT 1",
                [media],
                |r| r.get(0),
            )
            .optional()?;
        let Some(f) = newest else {
            return Ok(false);
        };
        Ok(conn.execute(
            "UPDATE media SET current_file_id = ?2, edits_rev = edits_rev + 1 \
             WHERE id = ?1 AND current_file_id IS NOT ?2",
            params![media, f],
        )? > 0)
    } else {
        Ok(conn.execute(
            "UPDATE media SET current_file_id = NULL, edits_rev = edits_rev + 1 \
             WHERE id = ?1 AND current_file_id IN \
                 (SELECT id FROM media_files WHERE media_id = ?1 AND role = 'edited')",
            [media],
        )? > 0)
    }
}

/// A capture time changed on the phone: keeps a known offset, else derives the wall
/// clock in the library's default zone (offset unknown).
fn set_taken(conn: &Connection, media: MediaId, utc: Timestamp, tz: &TimeZone) -> Result<bool> {
    let (cur, off): (Option<Timestamp>, Option<i64>) = conn.query_row(
        "SELECT taken_utc, taken_offset_min FROM media WHERE id = ?1",
        [media],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if cur == Some(utc) {
        return Ok(false);
    }
    let Ok(ts) = jiff::Timestamp::from_millisecond(utc.as_unix_ms()) else {
        return Ok(false);
    };
    let zone = match off.and_then(|o| i32::try_from(o * 60).ok()) {
        Some(secs) => match jiff::tz::Offset::from_seconds(secs) {
            Ok(o) => TimeZone::fixed(o),
            Err(_) => tz.clone(),
        },
        None => tz.clone(),
    };
    let dt = ts.to_zoned_datetime(zone).datetime();
    let Ok(local) = dt
        .strftime("%Y-%m-%dT%H:%M:%S")
        .to_string()
        .parse::<LocalDateTime>()
    else {
        return Ok(false);
    };
    Ok(conn.execute(
        "UPDATE media SET taken_utc = ?2, taken_local = ?3 WHERE id = ?1",
        params![media, utc, local.to_string()],
    )? > 0)
}

/// After a capture-time change: an item in an automatic event (or none) joins the
/// automatic event of its new day, as an attached original's time does at import.
fn rederive_auto_event(
    conn: &Connection,
    rules: &EventRules,
    media: MediaId,
    now: Timestamp,
) -> Result<()> {
    let current: Option<gallery_types::EventId> =
        conn.query_row("SELECT event_id FROM media WHERE id = ?1", [media], |r| {
            r.get(0)
        })?;
    let auto = match current {
        Some(e) => conn
            .query_row("SELECT auto FROM events WHERE id = ?1", [e], |r| {
                r.get::<_, bool>(0)
            })
            .optional()?
            .unwrap_or(false),
        None => true,
    };
    if !auto {
        return Ok(());
    }
    conn.execute("UPDATE media SET event_id = NULL WHERE id = ?1", [media])?;
    crate::events::assign_auto_event(conn, media, rules, now)?;
    if let Some(e) = current {
        let scope = gallery_db::changelog::caused_by_media(conn, &[media.0])?;
        crate::events::delete_if_empty(conn, [e], scope, now)?;
    }
    Ok(())
}

/// A location reported by the phone: fills a missing location or replaces an earlier
/// device location, never one from the file's EXIF or set by the user.
fn set_device_location(
    conn: &Connection,
    media: MediaId,
    g: gallery_types::GeoPoint,
    now: Timestamp,
) -> Result<bool> {
    let n = conn.execute(
        "UPDATE media SET lat = ?2, lon = ?3, alt = ?4, location_source = 'device', place_id = NULL \
         WHERE id = ?1 AND (location_source IS NULL OR location_source = 'device') \
           AND (lat IS NOT ?2 OR lon IS NOT ?3 OR alt IS NOT ?4)",
        params![media, g.lat, g.lon, g.alt],
    )?;
    if n == 0 {
        return Ok(false);
    }
    crate::geo::job::on_location_set(conn, media, now)?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Media,
        media.0,
        ChangeOp::Update,
        gallery_db::changelog::media_scope(conn, media.0)?,
        now,
    )?;
    Ok(true)
}
