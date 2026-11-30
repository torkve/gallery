//! Job queue administration shared by `GET /admin/jobs` and `gallery jobs …`: listing
//! with filters and keyset pagination, retrying failed jobs, cancelling queued ones.
//!
//! The CLI runs these directly against `gallery.db` while `serve` may be running (as
//! `gallery user …` does): every operation is a single guarded `UPDATE`, so it races
//! safely with the engine's claims, and the engine picks re-queued jobs up at its next
//! poll (`EngineConfig::idle_poll`, 60 s) because its in-process notifier cannot be
//! reached from another process.

use gallery_db::rusqlite::{self, Connection, params};

use gallery_types::api::admin::{JobInfo, JobState, JobsQuery, JobsResponse};
use gallery_types::api::common::{Cursor, effective_limit};
use gallery_types::{JobId, Timestamp};

/// `GET /admin/jobs` (newest first).
pub fn list(conn: &Connection, q: &JobsQuery) -> Result<JobsResponse, ListError> {
    let summary = gallery_db::jobs::job_counts(conn)?;
    let limit = effective_limit(q.limit);
    let before: Option<i64> = match &q.cursor {
        Some(c) => Some(c.decode::<i64>().map_err(|_| ListError::Cursor)?),
        None => None,
    };
    let mut stmt = conn.prepare(
        "SELECT id, kind, key, state, priority, attempts, run_after, error, updated_at FROM jobs \
         WHERE (?1 IS NULL OR state = ?1) AND (?2 IS NULL OR kind = ?2) \
           AND (?3 IS NULL OR id < ?3) \
         ORDER BY id DESC LIMIT ?4",
    )?;
    let mut items = stmt
        .query_map(
            params![q.state, q.kind, before, i64::from(limit) + 1],
            |r| {
                Ok(JobInfo {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    key: r.get(2)?,
                    state: r.get(3)?,
                    priority: r.get(4)?,
                    attempts: r.get(5)?,
                    run_after: r.get(6)?,
                    error: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = if items.len() > limit as usize {
        items.truncate(limit as usize);
        items.last().map(|j| Cursor::encode(&j.id.0))
    } else {
        None
    };
    Ok(JobsResponse {
        summary,
        items,
        next,
    })
}

/// Why listing failed.
#[derive(Debug, thiserror::Error)]
pub enum ListError {
    /// The cursor was not issued by this listing.
    #[error("invalid cursor")]
    Cursor,
    /// Database failure.
    #[error(transparent)]
    Db(#[from] gallery_db::Error),
}

impl From<rusqlite::Error> for ListError {
    fn from(e: rusqlite::Error) -> Self {
        ListError::Db(gallery_db::Error::Sqlite(e))
    }
}

/// Re-queues failed jobs (one id, or all of a kind, or all), due now with a fresh
/// attempt budget. Returns the number re-queued.
pub fn retry(
    conn: &Connection,
    id: Option<JobId>,
    kind: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE jobs SET state = 'queued', attempts = 0, run_after = ?3, finished_at = NULL, \
             error = NULL, updated_at = ?3 \
         WHERE state = 'failed' AND (?1 IS NULL OR id = ?1) AND (?2 IS NULL OR kind = ?2)",
        params![id, kind, now],
    )
}

/// One job row.
pub fn get(conn: &Connection, id: JobId) -> rusqlite::Result<Option<JobInfo>> {
    use rusqlite::OptionalExtension;
    conn.query_row(
        "SELECT id, kind, key, state, priority, attempts, run_after, error, updated_at \
         FROM jobs WHERE id = ?1",
        [id],
        |r| {
            Ok(JobInfo {
                id: r.get(0)?,
                kind: r.get(1)?,
                key: r.get(2)?,
                state: r.get(3)?,
                priority: r.get(4)?,
                attempts: r.get(5)?,
                run_after: r.get(6)?,
                error: r.get(7)?,
                updated_at: r.get(8)?,
            })
        },
    )
    .optional()
}

/// Re-queues one failed or cancelled job (`POST /admin/jobs/{id}/retry`), due now with
/// a fresh attempt budget. Returns whether it was in one of those states.
pub fn retry_one(conn: &Connection, id: JobId, now: Timestamp) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'queued', attempts = 0, run_after = ?2, finished_at = NULL, \
             error = NULL, updated_at = ?2 \
         WHERE id = ?1 AND state IN ('failed', 'cancelled')",
        params![id, now],
    )? == 1)
}

/// Cancels a queued job. Returns whether it was queued.
pub fn cancel(conn: &Connection, id: JobId, now: Timestamp) -> rusqlite::Result<bool> {
    Ok(conn.execute(
        "UPDATE jobs SET state = 'cancelled', finished_at = ?2, updated_at = ?2 \
         WHERE id = ?1 AND state = 'queued'",
        params![id, now],
    )? == 1)
}

/// Parses a `--state` value.
pub fn parse_state(s: &str) -> Option<JobState> {
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_cancel_and_paging() {
        let mut c = Connection::open_in_memory().unwrap();
        gallery_db::migrate(
            &mut c,
            &[gallery_db::CORE_MIGRATIONS],
            Timestamp::from_unix_secs(1),
        )
        .unwrap();
        let now = Timestamp::from_unix_secs(10);
        for i in 0..5 {
            let job = gallery_db::jobs::NewJob {
                kind: "k".into(),
                key: format!("{i}"),
                payload: serde_json::json!({}),
                priority: 0,
                run_after: None,
                max_attempts: 1,
            };
            gallery_db::jobs::enqueue(&c, &job, now).unwrap();
        }
        c.execute(
            "UPDATE jobs SET state = 'failed', finished_at = 1, error = 'boom' WHERE key = '0'",
            [],
        )
        .unwrap();
        assert_eq!(retry(&c, None, Some("other"), now).unwrap(), 0);
        assert_eq!(retry(&c, None, Some("k"), now).unwrap(), 1);
        // The re-queued job no longer shows the error of its failed run.
        let error: Option<String> = c
            .query_row("SELECT error FROM jobs WHERE key = '0'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(error, None);
        assert!(cancel(&c, JobId(2), now).unwrap());
        assert!(!cancel(&c, JobId(2), now).unwrap());
        let q = JobsQuery {
            limit: Some(2),
            ..JobsQuery::default()
        };
        let p1 = list(&c, &q).unwrap();
        assert_eq!(p1.items.len(), 2);
        assert_eq!(p1.items[0].id, JobId(5));
        let p2 = list(
            &c,
            &JobsQuery {
                cursor: p1.next.clone(),
                ..q.clone()
            },
        )
        .unwrap();
        assert_eq!(p2.items[0].id, JobId(3));
        let cancelled = list(
            &c,
            &JobsQuery {
                state: Some(JobState::Cancelled),
                ..JobsQuery::default()
            },
        )
        .unwrap();
        assert_eq!(cancelled.items.len(), 1);
        assert_eq!(parse_state("failed"), Some(JobState::Failed));
    }
}
