//! Events (DESIGN.md §7.2): listing, manual operations and automatic assignment.
//!
//! Invariants kept by every function here:
//!
//! * an event that loses its last media item through an operation is deleted; an
//!   event created without media is kept;
//! * `primary_media_id` is a member of the event or NULL;
//! * automatic events carry the `day_key` of their capture day (04:00 boundary).

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde::{Deserialize, Serialize};
use time::Duration;

use gallery_types::api::Page;
use gallery_types::api::common::Cursor;
use gallery_types::api::events::{EventInfo, UpdateEventRequest};
use gallery_types::api::media::SortOrder;
use gallery_types::tags::name_key;
use gallery_types::{
    ChangeEntity, ChangeOp, EventId, LocalDate, LocalDateTime, MediaId, Timestamp, Visibility,
};

use gallery_db::changelog::ChangeScope;

use crate::error::{Error, Result};
use crate::rows::{dedup_ids, placeholders};
use crate::settings::{EventMode, EventRules};
use crate::sqlfn;
use crate::tags::split_existing;

/// Shotwell's `EVENT_BOUNDARY_HOUR`: a capture day runs from 04:00 to 04:00.
pub const EVENT_BOUNDARY_HOUR: i64 = 4;

/// Longest accepted event name / comment, in characters.
pub const MAX_NAME_CHARS: usize = 500;
/// Longest accepted comment, in characters.
pub const MAX_COMMENT_CHARS: usize = 65_536;

/// The event day of a wall-clock capture time (04:00 boundary).
pub fn event_day(local: LocalDateTime) -> Option<LocalDate> {
    local
        .0
        .checked_sub(Duration::hours(EVENT_BOUNDARY_HOUR))
        .map(|t| LocalDate(t.date()))
}

/// Event columns. Hidden media never count, for administrators too: they are left out
/// of the counts, the time span and the cover (an explicit cover that is hidden gives
/// way to the automatic choice).
const INFO_COLS: &str = "e.id, e.name, e.comment, \
    coalesce((SELECT p.id FROM media p WHERE p.id = e.primary_media_id AND p.hidden = 0), \
        (SELECT c.id FROM media c WHERE c.event_id = e.id AND c.trashed_at IS NULL \
        AND c.hidden = 0 ORDER BY c.taken_utc IS NULL, c.taken_utc, c.id LIMIT 1)), \
    (SELECT min(s.taken_utc) FROM media s WHERE s.event_id = e.id AND s.trashed_at IS NULL \
        AND s.hidden = 0), \
    (SELECT max(s.taken_utc) FROM media s WHERE s.event_id = e.id AND s.trashed_at IS NULL \
        AND s.hidden = 0), \
    (SELECT count(*) FROM media s WHERE s.event_id = e.id AND s.trashed_at IS NULL \
        AND s.hidden = 0), \
    e.auto, e.created_at";

fn info_from_row(r: &Row<'_>) -> rusqlite::Result<EventInfo> {
    Ok(EventInfo {
        id: r.get(0)?,
        name: r.get(1)?,
        comment: r.get(2)?,
        primary_media_id: r.get(3)?,
        start: r.get(4)?,
        end: r.get(5)?,
        media_count: u64::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        auto: r.get(7)?,
        created_at: r.get(8)?,
    })
}

/// One event.
pub fn get(conn: &Connection, id: EventId) -> Result<EventInfo> {
    conn.query_row(
        &format!("SELECT {INFO_COLS} FROM events e WHERE e.id = ?1"),
        [id],
        info_from_row,
    )
    .optional()?
    .ok_or(Error::NotFound("event"))
}

fn exists(conn: &Connection, id: EventId) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM events WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

#[derive(Debug, Serialize, Deserialize)]
struct EventPosition {
    k: Option<i64>,
    id: i64,
    /// Direction the cursor was issued for; absent in cursors issued before `order`
    /// existed, which were all descending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    o: Option<SortOrder>,
}

/// Events by earliest capture time (`order`; events without dated media last in both
/// directions), optionally filtered by a case-insensitive name substring.
pub fn list(
    conn: &Connection,
    q: Option<&str>,
    order: SortOrder,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<EventInfo>> {
    sqlfn::register(conn)?;
    let after = cursor
        .map(|c| {
            c.decode::<EventPosition>()
                .map_err(|_| Error::InvalidCursor)
        })
        .transpose()?;
    if after
        .as_ref()
        .is_some_and(|p| p.o.unwrap_or(SortOrder::Desc) != order)
    {
        return Err(Error::InvalidCursor);
    }
    let (cmp, dir) = match order {
        SortOrder::Asc => (">", "ASC"),
        SortOrder::Desc => ("<", "DESC"),
    };
    let mut sql = String::from(
        "WITH ev AS (SELECT e.id AS id, (SELECT min(s.taken_utc) FROM media s \
             WHERE s.event_id = e.id AND s.trashed_at IS NULL AND s.hidden = 0) AS start \
             FROM events e WHERE 1",
    );
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    if let Some(q) = q.map(str::trim).filter(|q| !q.is_empty()) {
        if q.chars().count() > MAX_NAME_CHARS {
            return Err(Error::invalid("q", "too long"));
        }
        sql.push_str(" AND instr(gallery_fold(e.name), ?) > 0");
        params.push(name_key(q).into());
    }
    sql.push_str(") SELECT ");
    sql.push_str(INFO_COLS);
    sql.push_str(", ev.start FROM ev JOIN events e ON e.id = ev.id WHERE 1");
    match after {
        Some(EventPosition { k: Some(k), id, .. }) => {
            sql.push_str(&format!(
                " AND (ev.start {cmp} ? OR (ev.start = ? AND ev.id {cmp} ?) OR ev.start IS NULL)"
            ));
            params.extend([k.into(), k.into(), id.into()]);
        }
        Some(EventPosition { k: None, id, .. }) => {
            sql.push_str(&format!(" AND ev.start IS NULL AND ev.id {cmp} ?"));
            params.push(id.into());
        }
        None => {}
    }
    sql.push_str(&format!(
        " ORDER BY ev.start IS NULL, ev.start {dir}, ev.id {dir} LIMIT ?"
    ));
    params.push((i64::from(limit) + 1).into());
    let mut stmt = conn.prepare(&sql)?;
    let mut items = stmt
        .query_map(params_from_iter(params.iter()), info_from_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items.last().map(|e| {
            Cursor::encode(&EventPosition {
                k: e.start.map(Timestamp::as_unix_ms),
                id: e.id.get(),
                o: Some(order),
            })
        })
    } else {
        None
    };
    Ok(Page { items, next })
}

fn normalize_text(field: &'static str, raw: Option<&str>, max: usize) -> Result<Option<String>> {
    let Some(v) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if v.chars().count() > max {
        return Err(Error::invalid(field, "too long"));
    }
    Ok(Some(v.to_owned()))
}

/// Normalised event name (trimmed; empty = unnamed).
pub fn normalize_name(raw: Option<&str>) -> Result<Option<String>> {
    let name = normalize_text("name", raw, MAX_NAME_CHARS)?;
    if name
        .as_deref()
        .is_some_and(|n| n.chars().any(char::is_control))
    {
        return Err(Error::invalid("name", "contains control characters"));
    }
    Ok(name)
}

fn insert_event(
    conn: &Connection,
    name: Option<&str>,
    comment: Option<&str>,
    auto_day: Option<LocalDate>,
    scope: ChangeScope,
    now: Timestamp,
) -> Result<EventId> {
    conn.execute(
        "INSERT INTO events (name, comment, auto, day_key, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![name, comment, auto_day.is_some(), auto_day, now],
    )?;
    let id = EventId(conn.last_insert_rowid());
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Event,
        id.0,
        ChangeOp::Insert,
        scope,
        now,
    )?;
    Ok(id)
}

fn touch(conn: &Connection, id: EventId, scope: ChangeScope, now: Timestamp) -> Result<()> {
    conn.execute(
        "UPDATE events SET updated_at = ?2 WHERE id = ?1",
        params![id, now],
    )?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Event,
        id.0,
        ChangeOp::Update,
        scope,
        now,
    )?;
    Ok(())
}

/// Deletes those of `candidates` that have no media rows left (trashed members count
/// as members). Returns the deleted ids. `scope`: of the change that emptied them.
pub fn delete_if_empty(
    conn: &Connection,
    candidates: impl IntoIterator<Item = EventId>,
    scope: ChangeScope,
    now: Timestamp,
) -> Result<Vec<EventId>> {
    let mut deleted = Vec::new();
    let mut del = conn.prepare_cached(
        "DELETE FROM events WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM media WHERE event_id = ?1)",
    )?;
    for id in candidates.into_iter().collect::<BTreeSet<_>>() {
        if del.execute([id])? > 0 {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Event,
                id.0,
                ChangeOp::Delete,
                scope,
                now,
            )?;
            deleted.push(id);
        }
    }
    Ok(deleted)
}

/// Moves media into `event` (or out of any event). Events left empty are deleted and a
/// primary that left its event is cleared. Returns `(moved, missing)`; hidden items
/// count as missing unless `vis` sees them. The events' change entries are restricted
/// to administrators when only hidden media moved.
pub fn move_media(
    conn: &Connection,
    media: &[MediaId],
    event: Option<EventId>,
    vis: Visibility,
    now: Timestamp,
) -> Result<(Vec<MediaId>, Vec<MediaId>)> {
    move_media_as(conn, media, event, vis, None, now)
}

/// [`move_media`], recording the events' changes with `scope` when given.
fn move_media_as(
    conn: &Connection,
    media: &[MediaId],
    event: Option<EventId>,
    vis: Visibility,
    scope: Option<ChangeScope>,
    now: Timestamp,
) -> Result<(Vec<MediaId>, Vec<MediaId>)> {
    if let Some(e) = event
        && !exists(conn, e)?
    {
        return Err(Error::invalid("event", format!("no event {e}")));
    }
    let (present, missing) = split_existing(conn, media, vis)?;
    // Source events and the moved items that left each.
    let mut sources: std::collections::BTreeMap<EventId, Vec<i64>> = Default::default();
    let mut moved = Vec::new();
    {
        let mut old_stmt = conn.prepare_cached("SELECT event_id FROM media WHERE id = ?1")?;
        let mut upd = conn.prepare_cached(
            "UPDATE media SET event_id = ?2 WHERE id = ?1 AND event_id IS NOT ?2",
        )?;
        for m in &present {
            let old: Option<EventId> = old_stmt.query_row([m], |r| r.get(0))?;
            if upd.execute(params![m, event])? > 0 {
                moved.push(*m);
                if let Some(o) = old {
                    sources.entry(o).or_default().push(m.0);
                }
            }
        }
    }
    if moved.is_empty() {
        return Ok((moved, missing));
    }
    gallery_db::changelog::record_media_changes(
        conn,
        moved.iter().map(|m| m.0),
        ChangeOp::Update,
        now,
    )?;
    // Clear primaries that are no longer members of their event.
    for chunk in moved.chunks(500) {
        let sql = format!(
            "SELECT id, primary_media_id FROM events WHERE primary_media_id IN ({}) AND \
             (SELECT event_id FROM media WHERE media.id = events.primary_media_id) IS NOT id",
            placeholders(chunk.len())
        );
        let mut stmt = conn.prepare(&sql)?;
        let stale = stmt
            .query_map(params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, EventId>(0)?, r.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (e, primary) in stale {
            conn.execute(
                "UPDATE events SET primary_media_id = NULL WHERE id = ?1",
                [e],
            )?;
            sources.entry(e).or_default().push(primary);
        }
    }
    // Each event's entry is restricted to administrators when only hidden media
    // caused it: a source by what left it, the destination by everything moved.
    let scope_of = |ids: &[i64]| match scope {
        Some(s) => Ok(s),
        None => gallery_db::changelog::caused_by_media(conn, ids),
    };
    for (e, left) in sources {
        let s = scope_of(&left)?;
        if delete_if_empty(conn, [e], s, now)?.is_empty() {
            touch(conn, e, s, now)?;
        }
    }
    if let Some(e) = event {
        let ids: Vec<i64> = moved.iter().map(|m| m.0).collect();
        touch(conn, e, scope_of(&ids)?, now)?;
    }
    Ok((moved, missing))
}

/// `POST /events`: a manual event, optionally taking `media` from their events.
pub fn create(
    conn: &Connection,
    name: Option<&str>,
    comment: Option<&str>,
    media: &[MediaId],
    vis: Visibility,
    now: Timestamp,
) -> Result<EventId> {
    let name = normalize_name(name)?;
    let comment = normalize_text("comment", comment, MAX_COMMENT_CHARS)?;
    let (_, missing) = split_existing(conn, media, vis)?;
    if let Some(m) = missing.first() {
        return Err(Error::invalid("media", format!("no media {m}")));
    }
    let id = insert_event(
        conn,
        name.as_deref(),
        comment.as_deref(),
        None,
        ChangeScope::Public,
        now,
    )?;
    move_media(conn, media, Some(id), vis, now)?;
    Ok(id)
}

/// `PATCH /events/{id}`.
pub fn update(
    conn: &Connection,
    id: EventId,
    r: &UpdateEventRequest,
    now: Timestamp,
) -> Result<()> {
    if !exists(conn, id)? {
        return Err(Error::NotFound("event"));
    }
    if let Some(name) = &r.name {
        let name = normalize_name(name.as_deref())?;
        conn.execute(
            "UPDATE events SET name = ?2 WHERE id = ?1",
            params![id, name],
        )?;
    }
    if let Some(comment) = &r.comment {
        let comment = normalize_text("comment", comment.as_deref(), MAX_COMMENT_CHARS)?;
        conn.execute(
            "UPDATE events SET comment = ?2 WHERE id = ?1",
            params![id, comment],
        )?;
    }
    touch(conn, id, ChangeScope::Public, now)
}

/// `DELETE /events/{id}`: its media become event-less.
pub fn delete(conn: &Connection, id: EventId, now: Timestamp) -> Result<()> {
    if !exists(conn, id)? {
        return Err(Error::NotFound("event"));
    }
    let mut stmt = conn.prepare_cached("SELECT id FROM media WHERE event_id = ?1")?;
    let members = stmt
        .query_map([id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // `media.event_id` is `ON DELETE SET NULL`.
    conn.execute("DELETE FROM events WHERE id = ?1", [id])?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Event,
        id.0,
        ChangeOp::Delete,
        ChangeScope::Public,
        now,
    )?;
    gallery_db::changelog::record_media_changes(conn, members, ChangeOp::Update, now)?;
    Ok(())
}

fn members(conn: &Connection, id: EventId) -> Result<Vec<MediaId>> {
    let mut stmt = conn.prepare_cached("SELECT id FROM media WHERE event_id = ?1")?;
    let v = stmt
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

/// `POST /events/merge`: all media of `events` move into `into`; the others are
/// deleted.
pub fn merge(conn: &Connection, events: &[EventId], into: EventId, now: Timestamp) -> Result<()> {
    if !exists(conn, into)? {
        return Err(Error::NotFound("event"));
    }
    let events = dedup_ids(events);
    for e in &events {
        if !exists(conn, *e)? {
            return Err(Error::invalid("events", format!("no event {e}")));
        }
    }
    for e in events.into_iter().filter(|e| *e != into) {
        // Hidden members go along with their event, whoever merges it.
        // The merge is a change of the events themselves: everybody sees it.
        let m = members(conn, e)?;
        move_media_as(
            conn,
            &m,
            Some(into),
            Visibility::All,
            Some(ChangeScope::Public),
            now,
        )?;
        // `move_media` deletes only events that lost members; a source without media is
        // deleted here.
        if exists(conn, e)? {
            conn.execute("DELETE FROM events WHERE id = ?1", [e])?;
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Event,
                e.0,
                ChangeOp::Delete,
                ChangeScope::Public,
                now,
            )?;
        }
    }
    Ok(())
}

/// `POST /events/{id}/split`: moves members `media` into a new manual event. A hidden
/// member is no member unless `vis` sees hidden items.
pub fn split(
    conn: &Connection,
    id: EventId,
    media: &[MediaId],
    name: Option<&str>,
    vis: Visibility,
    now: Timestamp,
) -> Result<EventId> {
    if !exists(conn, id)? {
        return Err(Error::NotFound("event"));
    }
    if media.is_empty() {
        return Err(Error::invalid("media", "select at least one member"));
    }
    let (visible, _) = split_existing(conn, &members(conn, id)?, vis)?;
    let current: BTreeSet<MediaId> = visible.into_iter().collect();
    if let Some(m) = media.iter().find(|m| !current.contains(m)) {
        return Err(Error::invalid(
            "media",
            format!("media {m} is not in event {id}"),
        ));
    }
    let name = normalize_name(name)?;
    let new = insert_event(conn, name.as_deref(), None, None, ChangeScope::Public, now)?;
    move_media(conn, media, Some(new), vis, now)?;
    Ok(new)
}

/// `POST /events/{id}/primary`. A hidden item is no member unless `vis` sees hidden
/// items.
pub fn set_primary(
    conn: &Connection,
    id: EventId,
    media: MediaId,
    vis: Visibility,
    now: Timestamp,
) -> Result<()> {
    if !exists(conn, id)? {
        return Err(Error::NotFound("event"));
    }
    let member: Option<Option<EventId>> = conn
        .query_row(
            "SELECT event_id FROM media WHERE id = ?1 AND (?2 OR hidden = 0)",
            params![media, vis.sees_hidden()],
            |r| r.get(0),
        )
        .optional()?;
    if member != Some(Some(id)) {
        return Err(Error::invalid(
            "media_id",
            format!("media {media} is not in event {id}"),
        ));
    }
    conn.execute(
        "UPDATE events SET primary_media_id = ?2 WHERE id = ?1",
        params![id, media],
    )?;
    // The event's own field: the shown cover may change (a hidden one gives way to the
    // automatic choice).
    touch(conn, id, ChangeScope::Public, now)
}

/// Great-circle distance in km.
pub fn haversine_km(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (lat1, lon1) = (a.0.to_radians(), a.1.to_radians());
    let (lat2, lon2) = (b.0.to_radians(), b.1.to_radians());
    let h = ((lat2 - lat1) / 2.0).sin().powi(2)
        + lat1.cos() * lat2.cos() * ((lon2 - lon1) / 2.0).sin().powi(2);
    2.0 * 6371.0 * h.sqrt().clamp(0.0, 1.0).asin()
}

/// Whether a capture at `utc`/`loc` belongs with the members of an automatic event
/// under the `smart` rule: within the time gap of some member, and — when both it and
/// the member nearest in time have a location — within the distance limit.
fn fits_smart(
    conn: &Connection,
    event: EventId,
    utc: i64,
    loc: Option<(f64, f64)>,
    rules: &EventRules,
) -> Result<bool> {
    let nearest: Option<(i64, Option<f64>, Option<f64>)> = conn
        .query_row(
            "SELECT taken_utc, lat, lon FROM media WHERE event_id = ?1 AND taken_utc IS NOT NULL \
             ORDER BY abs(taken_utc - ?2) LIMIT 1",
            params![event, utc],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((t, lat, lon)) = nearest else {
        return Ok(true);
    };
    if (t - utc).abs() > rules.smart_gap_ms {
        return Ok(false);
    }
    if let (Some(here), Some(lat), Some(lon)) = (loc, lat, lon) {
        return Ok(haversine_km(here, (lat, lon)) <= rules.smart_distance_km);
    }
    Ok(true)
}

/// Automatic event assignment for a newly imported item (DESIGN.md §7.2): joins any
/// automatic event of the same capture day (04:00 boundary), else creates one. With
/// [`EventMode::Smart`] a day may hold several automatic events, split by time gaps
/// and location jumps. Items without capture time or already in an event are left
/// alone. Returns the item's event.
///
/// Intended for the ingest package; call inside the import transaction.
pub fn assign_auto_event(
    conn: &Connection,
    media: MediaId,
    rules: &EventRules,
    now: Timestamp,
) -> Result<Option<EventId>> {
    type Row = (
        Option<EventId>,
        Option<i64>,
        Option<LocalDateTime>,
        Option<f64>,
        Option<f64>,
    );
    let (current, utc, local, lat, lon): Row = conn
        .query_row(
            "SELECT event_id, taken_utc, taken_local, lat, lon FROM media WHERE id = ?1",
            [media],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    if current.is_some() {
        return Ok(current);
    }
    let (Some(utc), Some(local)) = (utc, local) else {
        return Ok(None);
    };
    let Some(day) = event_day(local) else {
        return Ok(None);
    };
    let mut stmt =
        conn.prepare_cached("SELECT id FROM events WHERE auto = 1 AND day_key = ?1 ORDER BY id")?;
    let candidates = stmt
        .query_map([day], |r| r.get::<_, EventId>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let loc = lat.zip(lon);
    let mut chosen = None;
    for e in candidates {
        let ok = match rules.mode {
            EventMode::Day => true,
            EventMode::Smart => fits_smart(conn, e, utc, loc, rules)?,
        };
        if ok {
            chosen = Some(e);
            break;
        }
    }
    // The automatic event of a hidden item alone is the administrators' business.
    let scope = gallery_db::changelog::caused_by_media(conn, &[media.0])?;
    let event = match chosen {
        Some(e) => e,
        None => insert_event(conn, None, None, Some(day), scope, now)?,
    };
    conn.execute(
        "UPDATE media SET event_id = ?2 WHERE id = ?1",
        params![media, event],
    )?;
    gallery_db::changelog::record_change(
        conn,
        ChangeEntity::Media,
        media.0,
        ChangeOp::Update,
        scope,
        now,
    )?;
    touch(conn, event, scope, now)?;
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_boundary_is_four_am() {
        let d = |s: &str| event_day(s.parse().unwrap()).unwrap().to_string();
        assert_eq!(d("2024-05-17T03:59:59"), "2024-05-16");
        assert_eq!(d("2024-05-17T04:00:00"), "2024-05-17");
        assert_eq!(d("2024-05-17T23:59:59"), "2024-05-17");
    }

    #[test]
    fn haversine_is_sane() {
        let spb = (59.9386, 30.3141);
        let msk = (55.7558, 37.6173);
        let d = haversine_km(spb, msk);
        assert!((630.0..640.0).contains(&d), "{d}");
        assert!(haversine_km(spb, spb) < 1e-9);
    }
}
