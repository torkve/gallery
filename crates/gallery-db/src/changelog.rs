//! The change log (`change_log(seq, entity, entity_id, op, at)`).
//!
//! Every mutation calls [`record_change`] inside its own write transaction, so the log
//! and the data never disagree. Clients read it through `GET /changes?since=`.

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::api::changes::{Change, ChangesResponse};
use gallery_types::{ChangeEntity, ChangeOp, ChangeSeq, Timestamp, Visibility};

use crate::Result;

/// `settings` key holding the highest pruned sequence number.
const PRUNED_THROUGH_KEY: &str = "change_log.pruned_through";

/// Who may see a change (hidden media exist only for administrators).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeScope {
    /// Everybody.
    Public,
    /// The change concerns only hidden media: administrators only.
    Restricted,
    /// A media item (or a face on one) became hidden: administrators see the change,
    /// everybody else a `delete` of the entity.
    BecameHidden,
    /// A media item (or a face on one) became visible: administrators see the change,
    /// everybody else an `insert` of the entity (as for a new item).
    BecameVisible,
}

impl ChangeScope {
    /// The `change_log.vis` code.
    fn code(self) -> i64 {
        match self {
            ChangeScope::Public => 0,
            ChangeScope::Restricted => 1,
            ChangeScope::BecameHidden => 2,
            ChangeScope::BecameVisible => 3,
        }
    }

    /// The scope of a change of a media item whose `hidden` went from `was` to `is`:
    /// hiding is [`ChangeScope::BecameHidden`], unhiding [`ChangeScope::BecameVisible`],
    /// anything else on a hidden item [`ChangeScope::Restricted`] and on a visible one
    /// [`ChangeScope::Public`].
    pub fn hidden_transition(was: bool, is: bool) -> ChangeScope {
        match (was, is) {
            (false, true) => ChangeScope::BecameHidden,
            (true, false) => ChangeScope::BecameVisible,
            (true, true) => ChangeScope::Restricted,
            (false, false) => ChangeScope::Public,
        }
    }
}

/// Appends one change and returns its sequence number. Call it in the same
/// transaction as the mutation it describes.
pub fn record_change(
    conn: &Connection,
    entity: ChangeEntity,
    entity_id: i64,
    op: ChangeOp,
    scope: ChangeScope,
    now: Timestamp,
) -> Result<ChangeSeq> {
    conn.prepare_cached(
        "INSERT INTO change_log (entity, entity_id, op, at, vis) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![entity, entity_id, op, now, scope.code()])?;
    Ok(ChangeSeq(conn.last_insert_rowid()))
}

/// Appends the same change for many entities (bulk operations).
pub fn record_changes(
    conn: &Connection,
    entity: ChangeEntity,
    entity_ids: impl IntoIterator<Item = i64>,
    op: ChangeOp,
    scope: ChangeScope,
    now: Timestamp,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO change_log (entity, entity_id, op, at, vis) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for id in entity_ids {
        stmt.execute(params![entity, id, op, now, scope.code()])?;
    }
    Ok(())
}

/// The scope of a change of media item `id` as it is now: [`ChangeScope::Public`] only
/// when it exists and is not hidden (fail closed: a missing row is restricted). For a
/// deletion, ask before deleting. (Uses the `media` table.)
pub fn media_scope(conn: &Connection, id: i64) -> Result<ChangeScope> {
    Ok(scope_of_hidden(
        conn.prepare_cached("SELECT hidden FROM media WHERE id = ?1")?
            .query_row([id], |r| r.get(0))
            .optional()?,
    ))
}

/// The scope of a change of face `id`: [`ChangeScope::Public`] only when the face and
/// its media exist and the media is not hidden. For a deletion, ask before deleting.
/// (Uses the `faces` and `media` tables.)
pub fn face_scope(conn: &Connection, id: i64) -> Result<ChangeScope> {
    Ok(scope_of_hidden(
        conn.prepare_cached(
            "SELECT m.hidden FROM faces f JOIN media m ON m.id = f.media_id WHERE f.id = ?1",
        )?
        .query_row([id], |r| r.get(0))
        .optional()?,
    ))
}

fn scope_of_hidden(hidden: Option<bool>) -> ChangeScope {
    if hidden == Some(false) {
        ChangeScope::Public
    } else {
        ChangeScope::Restricted
    }
}

/// The scope of a change of another entity (event, tag, person, place…) caused only by
/// changes of `media`: [`ChangeScope::Restricted`] when there is at least one and every
/// one is hidden (as it is now), else [`ChangeScope::Public`].
pub fn caused_by_media(conn: &Connection, media: &[i64]) -> Result<ChangeScope> {
    if media.is_empty() {
        return Ok(ChangeScope::Public);
    }
    for id in media {
        if media_scope(conn, *id)? == ChangeScope::Public {
            return Ok(ChangeScope::Public);
        }
    }
    Ok(ChangeScope::Restricted)
}

/// Records an `update` of media item `id` whose `hidden` was `was_hidden` before the
/// change: [`record_media_updates`] for one item.
pub fn record_media_update(
    conn: &Connection,
    id: i64,
    was_hidden: bool,
    now: Timestamp,
) -> Result<()> {
    record_media_updates(conn, &[(id, was_hidden)], now)
}

/// Records an `update` of each media item `(id, was_hidden)` (`hidden` before the
/// change), with the scope of its transition ([`ChangeScope::hidden_transition`]).
///
/// An item that became hidden reads, for callers who do not see hidden media, exactly
/// as `media::delete_rows` writes the deletion of a visible item: per item its faces'
/// entries, then its own; then one public `update` per distinct event of those items,
/// in event-id order (their counts and covers changed for everybody). One that
/// became visible again gets the same entries, read as `insert`s.
pub fn record_media_updates(
    conn: &Connection,
    items: &[(i64, bool)],
    now: Timestamp,
) -> Result<()> {
    let mut events = std::collections::BTreeSet::new();
    for &(id, was_hidden) in items {
        let is_hidden = media_hidden(conn, id)?;
        let scope = ChangeScope::hidden_transition(was_hidden, is_hidden);
        if was_hidden != is_hidden {
            let faces: Vec<i64> = conn
                .prepare_cached("SELECT id FROM faces WHERE media_id = ?1 ORDER BY id")?
                .query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            record_changes(
                conn,
                ChangeEntity::Face,
                faces,
                ChangeOp::Update,
                scope,
                now,
            )?;
            let event: Option<i64> = conn
                .prepare_cached("SELECT event_id FROM media WHERE id = ?1")?
                .query_row([id], |r| r.get(0))
                .optional()?
                .flatten();
            events.extend(event);
        }
        record_change(conn, ChangeEntity::Media, id, ChangeOp::Update, scope, now)?;
    }
    record_changes(
        conn,
        ChangeEntity::Event,
        events,
        ChangeOp::Update,
        ChangeScope::Public,
        now,
    )
}

/// Whether media item `id` is hidden now (`false` when it does not exist).
pub fn media_hidden(conn: &Connection, id: i64) -> Result<bool> {
    let hidden: Option<bool> = conn
        .prepare_cached("SELECT hidden FROM media WHERE id = ?1")?
        .query_row([id], |r| r.get(0))
        .optional()?;
    Ok(hidden == Some(true))
}

/// Records `op` for each media item with its own scope ([`media_scope`]).
pub fn record_media_changes(
    conn: &Connection,
    ids: impl IntoIterator<Item = i64>,
    op: ChangeOp,
    now: Timestamp,
) -> Result<()> {
    for id in ids {
        let scope = media_scope(conn, id)?;
        record_change(conn, ChangeEntity::Media, id, op, scope, now)?;
    }
    Ok(())
}

/// The highest sequence number written so far: the log's head, or the pruned
/// boundary when the whole log was pruned (0 for a log that never had a change).
pub fn latest_seq(conn: &Connection) -> Result<ChangeSeq> {
    Ok(head_seq(conn)?.max(pruned_through(conn)?))
}

/// The highest sequence number still in the log (0 when it is empty).
fn head_seq(conn: &Connection) -> Result<ChangeSeq> {
    let seq: Option<i64> = conn.query_row("SELECT max(seq) FROM change_log", [], |r| r.get(0))?;
    Ok(ChangeSeq(seq.unwrap_or(0)))
}

/// The highest pruned sequence number (0 before the first prune).
fn pruned_through(conn: &Connection) -> Result<ChangeSeq> {
    Ok(conn
        .query_row(
            "SELECT CAST(value_json AS INTEGER) FROM settings WHERE key = ?1",
            [PRUNED_THROUGH_KEY],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// Up to `limit` changes with `seq > since`, oldest first, as the `/changes` response.
///
/// Under [`Visibility::NotHidden`] the feed tells nothing about hidden media: entries
/// recorded as [`ChangeScope::Restricted`] are left out, [`ChangeScope::BecameHidden`]
/// ones read as a `delete` and [`ChangeScope::BecameVisible`] ones as an `insert` of the
/// entity; an unknown code is left out (fail closed). The `cursor` is the last row
/// scanned, so a page whose tail is dropped still advances.
pub fn changes_since(
    conn: &Connection,
    since: ChangeSeq,
    limit: u32,
    vis: Visibility,
) -> Result<ChangesResponse> {
    let pruned = pruned_through(conn)?;
    let latest = head_seq(conn)?;
    // Behind the pruned boundary, or ahead of the log (database restored from a
    // backup): the client must reload.
    let reset = since < pruned || since > latest.max(pruned);
    let from = if reset { pruned } else { since };
    let limit = limit.max(1);
    let mut stmt = conn.prepare_cached(
        "SELECT seq, entity, entity_id, op, at, vis FROM change_log \
         WHERE seq > ?1 ORDER BY seq LIMIT ?2",
    )?;
    let mut rows = stmt
        .query_map(params![from, i64::from(limit) + 1], |r| {
            Ok((
                Change {
                    seq: r.get(0)?,
                    entity: r.get(1)?,
                    id: r.get(2)?,
                    op: r.get(3)?,
                    at: r.get(4)?,
                },
                r.get::<_, i64>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let cursor = rows.last().map_or(from, |(c, _)| c.seq);
    let items = rows
        .into_iter()
        .filter_map(|(mut c, code)| match code {
            _ if vis.sees_hidden() => Some(c),
            0 => Some(c),
            2 => {
                c.op = ChangeOp::Delete;
                Some(c)
            }
            3 => {
                c.op = ChangeOp::Insert;
                Some(c)
            }
            _ => None,
        })
        .collect();
    Ok(ChangesResponse {
        items,
        cursor,
        more,
        reset,
    })
}

/// Deletes changes with `seq <= through` and remembers the boundary so that clients
/// positioned before it get `reset: true`. A boundary ahead of the log is clamped to
/// its head: recorded as is, it would hide the changes still to come below it.
pub fn prune_through(conn: &Connection, through: ChangeSeq, now: Timestamp) -> Result<usize> {
    let through = through.min(head_seq(conn)?);
    let n = conn.execute("DELETE FROM change_log WHERE seq <= ?1", [through])?;
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET
             value_json = max(CAST(value_json AS INTEGER), CAST(excluded.value_json AS INTEGER)),
             updated_at = excluded.updated_at",
        params![PRUNED_THROUGH_KEY, through.0.to_string(), now],
    )?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CORE_MIGRATIONS, migrate};

    fn db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, &[CORE_MIGRATIONS], Timestamp::from_unix_secs(1)).unwrap();
        conn
    }

    #[test]
    fn feed_pages_and_resets() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(0));
        for id in 1..=5 {
            record_change(
                &conn,
                ChangeEntity::Media,
                id,
                ChangeOp::Insert,
                ChangeScope::Public,
                now,
            )
            .unwrap();
        }
        record_changes(
            &conn,
            ChangeEntity::Tag,
            [7, 8],
            ChangeOp::Update,
            ChangeScope::Public,
            now,
        )
        .unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(7));

        let p1 = changes_since(&conn, ChangeSeq(0), 3, Visibility::All).unwrap();
        assert_eq!(p1.items.len(), 3);
        assert!(p1.more && !p1.reset);
        assert_eq!(p1.cursor, ChangeSeq(3));
        let p2 = changes_since(&conn, p1.cursor, 10, Visibility::All).unwrap();
        assert_eq!(p2.items.len(), 4);
        assert!(!p2.more);
        assert_eq!(p2.items[3].entity, ChangeEntity::Tag);
        let empty = changes_since(&conn, p2.cursor, 10, Visibility::All).unwrap();
        assert!(empty.items.is_empty());
        assert_eq!(empty.cursor, p2.cursor);

        prune_through(&conn, ChangeSeq(4), now).unwrap();
        let stale = changes_since(&conn, ChangeSeq(2), 10, Visibility::All).unwrap();
        assert!(stale.reset);
        assert_eq!(stale.items.first().map(|c| c.seq), Some(ChangeSeq(5)));
        assert!(
            !changes_since(&conn, ChangeSeq(4), 10, Visibility::All)
                .unwrap()
                .reset
        );
        let ahead = changes_since(&conn, ChangeSeq(99), 10, Visibility::All).unwrap();
        assert!(ahead.reset);
        assert_eq!(ahead.items.first().map(|c| c.seq), Some(ChangeSeq(5)));
    }

    #[test]
    fn scopes_decide_what_non_admins_see_and_the_cursor_passes_dropped_rows() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        use ChangeScope::{BecameHidden, BecameVisible, Public, Restricted};
        let log = [
            (ChangeEntity::Media, 1, ChangeOp::Insert, Public),
            (ChangeEntity::Media, 2, ChangeOp::Insert, Restricted),
            (ChangeEntity::Media, 1, ChangeOp::Update, BecameHidden),
            (ChangeEntity::Face, 10, ChangeOp::Update, BecameHidden),
            (ChangeEntity::Event, 5, ChangeOp::Update, Restricted),
            (ChangeEntity::Media, 2, ChangeOp::Update, BecameVisible),
            (ChangeEntity::Tag, 2, ChangeOp::Insert, Public),
            (ChangeEntity::Media, 3, ChangeOp::Delete, Restricted),
        ];
        for (e, id, op, scope) in log {
            record_change(&conn, e, id, op, scope, now).unwrap();
        }
        let ops = |r: &ChangesResponse| -> Vec<(ChangeEntity, i64, ChangeOp)> {
            r.items.iter().map(|c| (c.entity, c.id, c.op)).collect()
        };
        let all = changes_since(&conn, ChangeSeq(0), 100, Visibility::All).unwrap();
        assert_eq!(
            ops(&all),
            log.iter()
                .map(|(e, id, op, _)| (*e, *id, *op))
                .collect::<Vec<_>>(),
            "administrators see the true operations"
        );
        let r = changes_since(&conn, ChangeSeq(0), 100, Visibility::NotHidden).unwrap();
        assert_eq!(
            ops(&r),
            [
                (ChangeEntity::Media, 1, ChangeOp::Insert),
                (ChangeEntity::Media, 1, ChangeOp::Delete),
                (ChangeEntity::Face, 10, ChangeOp::Delete),
                (ChangeEntity::Media, 2, ChangeOp::Insert),
                (ChangeEntity::Tag, 2, ChangeOp::Insert),
            ]
        );
        assert_eq!(r.cursor, ChangeSeq(8), "the dropped tail is passed");
        // Page by page: a page made only of dropped rows still advances.
        let p = changes_since(&conn, ChangeSeq(1), 1, Visibility::NotHidden).unwrap();
        assert!(p.items.is_empty() && p.more);
        assert_eq!(p.cursor, ChangeSeq(2));
        let last = changes_since(&conn, ChangeSeq(7), 1, Visibility::NotHidden).unwrap();
        assert!(last.items.is_empty() && !last.more);
        assert_eq!(last.cursor, ChangeSeq(8));
    }

    #[test]
    fn scope_helpers_follow_the_media() {
        let conn = db();
        conn.execute_batch(
            "CREATE TABLE media (id INTEGER PRIMARY KEY, hidden INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE faces (id INTEGER PRIMARY KEY, media_id INTEGER NOT NULL);
             INSERT INTO media (id, hidden) VALUES (1, 0), (2, 1), (3, 1);
             INSERT INTO faces (id, media_id) VALUES (10, 2), (11, 1);",
        )
        .unwrap();
        use ChangeScope::{BecameHidden, BecameVisible, Public, Restricted};
        assert_eq!(media_scope(&conn, 1).unwrap(), Public);
        assert_eq!(media_scope(&conn, 2).unwrap(), Restricted);
        assert_eq!(media_scope(&conn, 99).unwrap(), Restricted, "fail closed");
        assert_eq!(face_scope(&conn, 99).unwrap(), Restricted, "fail closed");
        assert_eq!(face_scope(&conn, 10).unwrap(), Restricted);
        assert_eq!(face_scope(&conn, 11).unwrap(), Public);
        assert_eq!(caused_by_media(&conn, &[2, 3]).unwrap(), Restricted);
        assert_eq!(caused_by_media(&conn, &[2, 1]).unwrap(), Public);
        assert_eq!(caused_by_media(&conn, &[]).unwrap(), Public);
        assert_eq!(ChangeScope::hidden_transition(false, true), BecameHidden);
        assert_eq!(ChangeScope::hidden_transition(true, true), Restricted);
        assert_eq!(ChangeScope::hidden_transition(true, false), BecameVisible);
        assert_eq!(ChangeScope::hidden_transition(false, false), Public);
    }

    #[test]
    fn pruning_past_the_head_hides_no_later_change() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        record_changes(
            &conn,
            ChangeEntity::Media,
            [1, 2],
            ChangeOp::Insert,
            ChangeScope::Public,
            now,
        )
        .unwrap();
        prune_through(&conn, ChangeSeq(50), now).unwrap();
        record_change(
            &conn,
            ChangeEntity::Media,
            3,
            ChangeOp::Insert,
            ChangeScope::Public,
            now,
        )
        .unwrap();
        // A client that reloads starts at the boundary and must see the new change.
        let r = changes_since(&conn, ChangeSeq(0), 10, Visibility::All).unwrap();
        assert!(r.reset);
        assert_eq!(r.items.iter().map(|c| c.id).collect::<Vec<_>>(), vec![3]);
        assert_eq!(r.items[0].seq, ChangeSeq(3));
    }

    #[test]
    fn latest_seq_after_the_whole_log_is_pruned_is_the_boundary() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        record_changes(
            &conn,
            ChangeEntity::Media,
            [1, 2, 3],
            ChangeOp::Insert,
            ChangeScope::Public,
            now,
        )
        .unwrap();
        prune_through(&conn, ChangeSeq(3), now).unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(3));
        // A new client starting from it is not reset.
        let r = changes_since(&conn, latest_seq(&conn).unwrap(), 10, Visibility::All).unwrap();
        assert!(!r.reset && r.items.is_empty());
        assert_eq!(r.cursor, ChangeSeq(3));
        record_change(
            &conn,
            ChangeEntity::Media,
            4,
            ChangeOp::Insert,
            ChangeScope::Public,
            now,
        )
        .unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(4));
    }
}
