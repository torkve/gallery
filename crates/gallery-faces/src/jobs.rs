//! Job kinds of the faces domain and their registration.
//!
//! | kind | key | payload | what |
//! |---|---|---|---|
//! | `faces` | `media:<id>` | `{"media_id": id}` | [`crate::pipeline`] for one photo (enqueued by ingest, the backfill and manual boxes) |
//! | `faces-index` | `all` | `{}` | [`crate::index`]: recognition + clustering, after scans and user decisions |
//! | `faces-backfill` | `all` | `{}` | enqueues `faces` for every photo without a scan by the configured models |
//!
//! [`register`] adds the handlers to the server's job engine. The engine is read from
//! the service's slot at the start of every `faces` job, so models loaded while the
//! server runs are used from the next job on. While no engine is loaded, `faces` jobs
//! complete without work (nothing fails) and the backfill does not reschedule itself;
//! once an engine is loaded, [`crate::Faces::engine_loaded`] schedules the backfill,
//! which finds every photo without a current scan and every kept face without an
//! embedding — including those whose job completed without work.
//! [`schedule_backfill`] runs at start-up.

use std::sync::Arc;
use std::time::Duration;

use rusqlite::params;
use serde::{Deserialize, Serialize};

use gallery_db::Db;
use gallery_db::jobs::{
    self, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob, priority,
};
use gallery_types::{MediaId, Timestamp};

use crate::Faces;
use crate::pipeline::{Pipeline, job_error};
use crate::service::EngineSlot;
use crate::settings::FacesSettings;

/// Payload of per-media jobs (the ingest convention).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPayload {
    /// Media item.
    pub media_id: MediaId,
}

/// A per-media job of kind `H` (key `media:<id>`), normal priority.
pub fn media_job<H: JobHandler<Payload = MediaPayload>>(media: MediaId) -> NewJob {
    NewJob {
        kind: H::KIND.to_owned(),
        key: format!("media:{media}"),
        payload: serde_json::json!({ "media_id": media }),
        priority: priority::NORMAL,
        run_after: None,
        max_attempts: 5,
    }
}

/// `faces`: the per-photo pipeline.
#[derive(Debug, Clone)]
pub struct FacesJob {
    source: PipelineSource,
}

#[derive(Debug, Clone)]
enum PipelineSource {
    Fixed(Box<Pipeline>),
    Service(Box<Faces>),
}

impl FacesJob {
    /// The handler with a fixed pipeline (tests).
    pub fn new(pipeline: Pipeline) -> Self {
        Self {
            source: PipelineSource::Fixed(Box::new(pipeline)),
        }
    }

    /// The handler reading the service's engine slot at every run.
    pub fn from_service(faces: Faces) -> Self {
        Self {
            source: PipelineSource::Service(Box::new(faces)),
        }
    }
}

impl JobHandler for FacesJob {
    const KIND: &'static str = "faces";
    type Payload = MediaPayload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, payload: MediaPayload) -> Result<(), JobError> {
        let pipeline = match &self.source {
            PipelineSource::Fixed(p) => Some((**p).clone()),
            PipelineSource::Service(f) => f.pipeline(),
        };
        match pipeline {
            Some(p) => p.run(&ctx, payload.media_id).await,
            None => {
                // No models yet: the backfill finds this photo once they are loaded.
                tracing::debug!(media = %payload.media_id, "faces: no engine loaded, skipped");
                Ok(())
            }
        }
    }
}

/// Empty payload of the singleton jobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPayload {}

/// `faces-index`: recognition + clustering.
#[derive(Debug, Clone)]
pub struct IndexJob {
    settings: Arc<FacesSettings>,
    model: String,
}

impl IndexJob {
    /// The only key.
    pub const KEY: &'static str = "all";

    /// The handler for embeddings of recogniser `model`.
    pub fn new(settings: Arc<FacesSettings>, model: impl Into<String>) -> Self {
        Self {
            settings,
            model: model.into(),
        }
    }
}

impl JobHandler for IndexJob {
    const KIND: &'static str = "faces-index";
    type Payload = IndexPayload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, _payload: IndexPayload) -> Result<(), JobError> {
        crate::index::run(&ctx, &self.settings, &self.model).await
    }
}

/// `faces-backfill`: enqueues `faces` jobs for unscanned photos.
#[derive(Debug, Clone)]
pub struct BackfillJob {
    detector: String,
    recognizer: String,
    slot: Option<Arc<EngineSlot>>,
}

impl BackfillJob {
    /// The only key.
    pub const KEY: &'static str = "all";

    /// The handler for these models.
    pub fn new(detector: impl Into<String>, recognizer: impl Into<String>) -> Self {
        Self {
            detector: detector.into(),
            recognizer: recognizer.into(),
            slot: None,
        }
    }

    /// Runs only while `slot` holds an engine (otherwise completes without work and
    /// without rescheduling; loading an engine schedules it again).
    pub fn with_slot(mut self, slot: Arc<EngineSlot>) -> Self {
        self.slot = Some(slot);
        self
    }
}

/// Photos enqueued per transaction.
const BACKFILL_CHUNK: i64 = 500;

/// One backfill step: enqueues up to [`BACKFILL_CHUNK`] photos with id > `after` that
/// lack a current scan (these models, this rendition) or have a kept face (anything but
/// unreviewed detector output and rejected faces: confirmed, manual, imported) without
/// an embedding of this recogniser, and whose `faces` job did not fail within
/// [`FAILED_RETRY_AFTER`]; returns the last id seen (`None` when done). Photos that
/// already have people on them go first (priority above the rest), so a model change
/// re-embeds the recognition seeds before everything else.
pub fn backfill_step(
    conn: &rusqlite::Connection,
    after: i64,
    detector: &str,
    recognizer: &str,
    now: Timestamp,
) -> crate::Result<Option<i64>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT m.id, EXISTS (SELECT 1 FROM faces f WHERE f.media_id = m.id AND f.person_id IS NOT NULL)
           FROM media m LEFT JOIN face_scans s ON s.media_id = m.id
          WHERE m.id > ?1 AND m.kind = 'photo' AND m.trashed_at IS NULL AND m.offline = 0
            AND (s.media_id IS NULL OR s.detector <> ?2 OR s.recognizer <> ?3
                 OR s.rendition <> {rendition}
                 OR EXISTS (SELECT 1 FROM faces k WHERE k.media_id = m.id AND k.state <> 'rejected'
                               AND NOT (k.source = 'detector' AND k.state IN ('detected', 'suggested'))
                               AND NOT EXISTS (SELECT 1 FROM face_embeddings e
                                                WHERE e.face_id = k.id AND e.model_id = ?3)))
            AND NOT EXISTS (SELECT 1 FROM jobs j WHERE j.kind = 'faces' AND j.key = 'media:' || m.id
                                AND j.state = 'failed' AND j.updated_at > ?5)
          ORDER BY m.id LIMIT ?4",
        rendition = crate::store::RENDITION_SQL
    ))?;
    let rows: Vec<(MediaId, bool)> = stmt
        .query_map(
            params![
                after,
                detector,
                recognizer,
                BACKFILL_CHUNK,
                now.saturating_sub(FAILED_RETRY_AFTER)
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?
        .collect::<rusqlite::Result<_>>()?;
    let Some(last) = rows.last().map(|r| r.0.0) else {
        return Ok(None);
    };
    for (id, seeds) in rows {
        let prio = if seeds {
            priority::BACKFILL + 10
        } else {
            priority::BACKFILL
        };
        jobs::enqueue(conn, &media_job::<FacesJob>(id).with_priority(prio), now)?;
    }
    Ok(Some(last))
}

impl JobHandler for BackfillJob {
    const KIND: &'static str = "faces-backfill";
    type Payload = IndexPayload;

    async fn run(&self, ctx: JobContext, _payload: IndexPayload) -> Result<(), JobError> {
        if self.slot.as_ref().is_some_and(|s| !s.is_loaded()) {
            tracing::debug!("faces-backfill: no engine loaded, waiting for models");
            return Ok(());
        }
        let mut after = 0i64;
        loop {
            let (d, r) = (self.detector.clone(), self.recognizer.clone());
            let now = ctx.now();
            let step = ctx
                .db()
                .write(move |tx| backfill_step(tx, after, &d, &r, now))
                .await
                .map_err(job_error)?;
            ctx.db().notify_jobs();
            match step {
                Some(last) => after = last,
                None => break,
            }
            // Leave room for interactive writes between chunks.
            tokio::task::yield_now().await;
        }
        // Sweep again later: catches renditions changed without a `faces` job (RAW
        // developer, selected version) and items that came back online.
        let next = Timestamp::from_unix_ms(
            ctx.now()
                .as_unix_ms()
                .saturating_add(BACKFILL_SWEEP.as_millis() as i64),
        );
        let job = NewJob::new::<BackfillJob>(Self::KEY, &IndexPayload {})?
            .with_priority(priority::BACKFILL)
            .with_run_after(next);
        let now = ctx.now();
        ctx.db()
            .write(move |tx| jobs::enqueue(tx, &job, now))
            .await?;
        Ok(())
    }
}

/// A photo whose `faces` job failed is not enqueued again by the sweep for this long.
pub const FAILED_RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Period of the backfill sweep.
pub const BACKFILL_SWEEP: Duration = Duration::from_secs(3600);

/// Enqueues the backfill (start-up; also safe to call any time).
pub async fn schedule_backfill(db: &Db, now: Timestamp) -> crate::Result<()> {
    let job = NewJob::new::<BackfillJob>(BackfillJob::KEY, &IndexPayload {})?
        .with_priority(priority::BACKFILL);
    db.enqueue(job, now).await?;
    Ok(())
}

/// Registers the handlers of `faces` (see the module docs: the engine is read from the
/// service at every run). `concurrency` is the number of concurrent `faces` jobs.
pub fn register(engine: &mut JobEngine, faces: &Faces, concurrency: usize) {
    engine.register(
        IndexJob::new(faces.settings().clone(), faces.recognizer_id()),
        KindConfig {
            concurrency: 1,
            lease: Duration::from_secs(3600),
            ..KindConfig::default()
        },
    );
    engine.register(
        FacesJob::from_service(faces.clone()),
        KindConfig {
            concurrency: concurrency.max(1),
            lease: Duration::from_secs(900),
            backoff_base: Duration::from_secs(60),
            ..KindConfig::default()
        },
    );
    engine.register(
        BackfillJob::new(faces.detector_id(), faces.recognizer_id())
            .with_slot(faces.engine_slot().clone()),
        KindConfig::default(),
    );
}
