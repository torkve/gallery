//! `events.auto_name`: unnamed automatic events are named after their dominant place
//! (DESIGN.md §7.2 "proposes names from the dominant place; names are applied only on
//! confirmation unless `auto_name_events = true`"). There is no confirmation flow, so
//! with the flag off nothing is named; with it on, the `event_auto_name` job (hourly)
//! names every automatic event that has no name, has at least one located item, and
//! was never named before (`geo_event_names`), once — a later rename or clearing by the
//! owner sticks.

use std::time::Duration;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use gallery_db::jobs::{
    self, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob, priority,
};
use gallery_types::{ChangeEntity, ChangeOp, EventId, MediaId, Timestamp};

use crate::error::Result;

/// Job kind.
pub const KIND: &str = "event_auto_name";
/// Period of the job.
pub const EVERY: Duration = Duration::from_secs(3600);
/// Events named per transaction.
const BATCH: i64 = 200;

/// Names up to `limit` eligible events (see the module docs); returns their ids.
pub fn name_events(conn: &Connection, limit: i64, now: Timestamp) -> Result<Vec<EventId>> {
    let candidates: Vec<EventId> = conn
        .prepare(
            "SELECT e.id FROM events e \
             WHERE e.auto = 1 AND e.name IS NULL \
               AND NOT EXISTS (SELECT 1 FROM geo_event_names n WHERE n.event_id = e.id) \
               AND EXISTS (SELECT 1 FROM media m WHERE m.event_id = e.id \
                           AND m.place_id IS NOT NULL AND m.trashed_at IS NULL \
                           AND m.hidden = 0) \
             ORDER BY e.id LIMIT ?1",
        )?
        .query_map([limit], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut named = Vec::with_capacity(candidates.len());
    for event in candidates {
        let media: Vec<MediaId> = conn
            .prepare_cached(
                "SELECT id FROM media WHERE event_id = ?1 AND trashed_at IS NULL AND hidden = 0",
            )?
            .query_map([event], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let Some(place) = super::places::dominant_place(conn, &media)? else {
            continue;
        };
        let n = conn.execute(
            "UPDATE events SET name = ?2, updated_at = ?3 WHERE id = ?1 AND name IS NULL",
            params![event, place.place.name, now],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO geo_event_names (event_id, place_id, named_at) \
             VALUES (?1, ?2, ?3)",
            params![event, place.place.id, now],
        )?;
        if n > 0 {
            gallery_db::changelog::record_change(
                conn,
                ChangeEntity::Event,
                event.0,
                ChangeOp::Update,
                gallery_db::changelog::ChangeScope::Public,
                now,
            )?;
            named.push(event);
        }
    }
    Ok(named)
}

/// Payload of the job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingPayload {}

fn job(at: Timestamp) -> NewJob {
    NewJob {
        kind: KIND.into(),
        key: "events".into(),
        payload: serde_json::json!({}),
        priority: priority::BACKFILL,
        run_after: Some(at),
        max_attempts: 100_000,
    }
}

/// The `event_auto_name` job.
#[derive(Debug, Clone, Copy, Default)]
pub struct NamingJob;

impl JobHandler for NamingJob {
    const KIND: &'static str = KIND;
    type Payload = NamingPayload;

    async fn run(
        &self,
        ctx: JobContext,
        _payload: NamingPayload,
    ) -> std::result::Result<(), JobError> {
        let retry = |e: crate::Error| JobError::Retry {
            message: e.to_string(),
            after: None,
        };
        loop {
            let now = ctx.now();
            let named = ctx
                .db()
                .write(move |tx| name_events(tx, BATCH, now))
                .await
                .map_err(retry)?;
            if (named.len() as i64) < BATCH {
                if !named.is_empty() {
                    tracing::info!(count = named.len(), "named events after their place");
                }
                break;
            }
        }
        let now = ctx.now();
        ctx.complete_with(move |tx| -> std::result::Result<(), crate::Error> {
            jobs::enqueue(tx, &job(now.saturating_add(EVERY)), now)?;
            Ok(())
        })
        .await
        .map_err(retry)?;
        Ok(())
    }
}

/// Registers the job when `events.auto_name` is on.
pub fn register_handlers(engine: &mut JobEngine, enabled: bool) {
    if enabled {
        engine.register(NamingJob, KindConfig::default());
    }
}

/// Schedules the job (start-up, inside a write) when enabled.
pub fn schedule(conn: &Connection, enabled: bool, now: Timestamp) -> Result<()> {
    if enabled {
        jobs::enqueue(conn, &job(now), now)?;
    }
    Ok(())
}
