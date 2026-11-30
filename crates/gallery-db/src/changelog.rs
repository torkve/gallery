//! The change log (`change_log(seq, entity, entity_id, op, at)`).
//!
//! Every mutation calls [`record_change`] inside its own write transaction, so the log
//! and the data never disagree. Clients read it through `GET /changes?since=`.

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::api::changes::{Change, ChangesResponse};
use gallery_types::{ChangeEntity, ChangeOp, ChangeSeq, Timestamp};

use crate::Result;

/// `settings` key holding the highest pruned sequence number.
const PRUNED_THROUGH_KEY: &str = "change_log.pruned_through";

/// Appends one change and returns its sequence number. Call it in the same
/// transaction as the mutation it describes.
pub fn record_change(
    conn: &Connection,
    entity: ChangeEntity,
    entity_id: i64,
    op: ChangeOp,
    now: Timestamp,
) -> Result<ChangeSeq> {
    conn.execute(
        "INSERT INTO change_log (entity, entity_id, op, at) VALUES (?1, ?2, ?3, ?4)",
        params![entity, entity_id, op, now],
    )?;
    Ok(ChangeSeq(conn.last_insert_rowid()))
}

/// Appends the same change for many entities (bulk operations).
pub fn record_changes(
    conn: &Connection,
    entity: ChangeEntity,
    entity_ids: impl IntoIterator<Item = i64>,
    op: ChangeOp,
    now: Timestamp,
) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO change_log (entity, entity_id, op, at) VALUES (?1, ?2, ?3, ?4)",
    )?;
    for id in entity_ids {
        stmt.execute(params![entity, id, op, now])?;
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
pub fn changes_since(conn: &Connection, since: ChangeSeq, limit: u32) -> Result<ChangesResponse> {
    let pruned = pruned_through(conn)?;
    let latest = head_seq(conn)?;
    // Behind the pruned boundary, or ahead of the log (database restored from a
    // backup): the client must reload.
    let reset = since < pruned || since > latest.max(pruned);
    let from = if reset { pruned } else { since };
    let limit = limit.max(1);
    let mut stmt = conn.prepare_cached(
        "SELECT seq, entity, entity_id, op, at FROM change_log WHERE seq > ?1 ORDER BY seq LIMIT ?2",
    )?;
    let mut items = stmt
        .query_map(params![from, i64::from(limit) + 1], |r| {
            Ok(Change {
                seq: r.get(0)?,
                entity: r.get(1)?,
                id: r.get(2)?,
                op: r.get(3)?,
                at: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let cursor = items.last().map_or(from, |c| c.seq);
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
            record_change(&conn, ChangeEntity::Media, id, ChangeOp::Insert, now).unwrap();
        }
        record_changes(&conn, ChangeEntity::Tag, [7, 8], ChangeOp::Update, now).unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(7));

        let p1 = changes_since(&conn, ChangeSeq(0), 3).unwrap();
        assert_eq!(p1.items.len(), 3);
        assert!(p1.more && !p1.reset);
        assert_eq!(p1.cursor, ChangeSeq(3));
        let p2 = changes_since(&conn, p1.cursor, 10).unwrap();
        assert_eq!(p2.items.len(), 4);
        assert!(!p2.more);
        assert_eq!(p2.items[3].entity, ChangeEntity::Tag);
        let empty = changes_since(&conn, p2.cursor, 10).unwrap();
        assert!(empty.items.is_empty());
        assert_eq!(empty.cursor, p2.cursor);

        prune_through(&conn, ChangeSeq(4), now).unwrap();
        let stale = changes_since(&conn, ChangeSeq(2), 10).unwrap();
        assert!(stale.reset);
        assert_eq!(stale.items.first().map(|c| c.seq), Some(ChangeSeq(5)));
        assert!(!changes_since(&conn, ChangeSeq(4), 10).unwrap().reset);
        let ahead = changes_since(&conn, ChangeSeq(99), 10).unwrap();
        assert!(ahead.reset);
        assert_eq!(ahead.items.first().map(|c| c.seq), Some(ChangeSeq(5)));
    }

    #[test]
    fn pruning_past_the_head_hides_no_later_change() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        record_changes(&conn, ChangeEntity::Media, [1, 2], ChangeOp::Insert, now).unwrap();
        prune_through(&conn, ChangeSeq(50), now).unwrap();
        record_change(&conn, ChangeEntity::Media, 3, ChangeOp::Insert, now).unwrap();
        // A client that reloads starts at the boundary and must see the new change.
        let r = changes_since(&conn, ChangeSeq(0), 10).unwrap();
        assert!(r.reset);
        assert_eq!(r.items.iter().map(|c| c.id).collect::<Vec<_>>(), vec![3]);
        assert_eq!(r.items[0].seq, ChangeSeq(3));
    }

    #[test]
    fn latest_seq_after_the_whole_log_is_pruned_is_the_boundary() {
        let conn = db();
        let now = Timestamp::from_unix_secs(100);
        record_changes(&conn, ChangeEntity::Media, [1, 2, 3], ChangeOp::Insert, now).unwrap();
        prune_through(&conn, ChangeSeq(3), now).unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(3));
        // A new client starting from it is not reset.
        let r = changes_since(&conn, latest_seq(&conn).unwrap(), 10).unwrap();
        assert!(!r.reset && r.items.is_empty());
        assert_eq!(r.cursor, ChangeSeq(3));
        record_change(&conn, ChangeEntity::Media, 4, ChangeOp::Insert, now).unwrap();
        assert_eq!(latest_seq(&conn).unwrap(), ChangeSeq(4));
    }
}
