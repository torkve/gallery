//! Background jobs of the ingest package (DESIGN.md §7.4), registered through
//! [`register_handlers`]:
//!
//! | kind | key | does |
//! |---|---|---|
//! | `derivatives` | `media:<id>` | thumbnails 256/512 + preview 2048 |
//! | `transcode` | `media:<id>` | cached H.264/AAC MP4 of a video browsers cannot play |
//! | `sha256_backfill` | `all` | SHA-256 of rows imported without one (Shotwell), in batches |
//! | `staging_gc` | `staging` | expires abandoned uploads and deletes their staging files (hourly) |
//! | `reconcile` | `tree` | files that appeared in / vanished from the library tree (daily) |
//! | `trash_retention` | `trash` | purges media trashed longer than the retention, empties the server trash directory (daily) |
//! | `cache_eviction` | `derivatives` | trims the derivative cache to its budget (start-up, then every 10 min) |
//! | `video_probe` | `media:<id>` | dimensions, orientation and duration of a video imported without a probe (Shotwell) |
//! | `enhance` | `media:<id>` | auto-enhance of a photo (`POST /media/bulk` `enhance`): replaces its colour adjustments |
//!
//! `geo` and `faces` rows are enqueued by the pipeline for the packages that handle
//! them; without a registered handler the engine never claims them, so they wait.
//!
//! Every handler is idempotent: derivative and transcode results are content-keyed
//! cache files; database effects go through `complete_with` (one transaction with the
//! completion) or are guarded updates that a re-run repeats harmlessly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use gallery_db::jobs::{
    JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob, enqueue, priority,
};
use gallery_media::derive::Variant;
use gallery_media::video::Playability;
use gallery_types::api::MediaSelection;
use gallery_types::{MediaId, MediaKind, Timestamp, Visibility};

use super::derive::{MediaDerivatives, produce_error};
use super::{Ingest, IngestError, IngestResult, TRANSCODE_MAX_EDGE};
use crate::Library;
use crate::derivatives::DerivativeError;
use crate::media::CurrentFile;

/// Kind strings.
pub mod kinds {
    pub use super::super::commit::kinds::{DERIVATIVES, FACES, GEO, TRANSCODE};
    /// SHA-256 backfill.
    pub const SHA256_BACKFILL: &str = "sha256_backfill";
    /// Staging garbage collection.
    pub const STAGING_GC: &str = "staging_gc";
    /// Library tree reconcile.
    pub const RECONCILE: &str = "reconcile";
    /// Trash retention.
    pub const TRASH_RETENTION: &str = "trash_retention";
    /// Derivative cache eviction.
    pub const CACHE_EVICTION: &str = "cache_eviction";
    /// Probe of a video imported without one.
    pub const VIDEO_PROBE: &str = "video_probe";
    /// Auto-enhance of a photo, queued by the bulk `enhance` operation.
    pub const ENHANCE: &str = "enhance";
}

/// Period of `staging_gc`.
pub const STAGING_GC_EVERY: Duration = Duration::from_secs(3600);
/// Period of `reconcile`.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Period of `cache_eviction` (a backstop: commits trigger eviction themselves when
/// the cache crosses its budget, see [`gallery_media::cache`]).
pub const CACHE_EVICTION_EVERY: Duration = Duration::from_secs(600);
/// Scratch and staging files of the derivative cache older than this are removed by
/// `cache_eviction` (leftovers of crashed renders).
const CACHE_SCRATCH_AGE: Duration = Duration::from_secs(24 * 3600);
/// Period of `trash_retention`.
pub const TRASH_RETENTION_EVERY: Duration = Duration::from_secs(24 * 3600);
/// Rows per `sha256_backfill` batch.
const BACKFILL_BATCH: i64 = 100;
/// A `sha256_backfill` pass that could not hash some rows starts over after this
/// delay (a file that was briefly unreadable, an offline root that came back).
pub const BACKFILL_RETRY: Duration = Duration::from_secs(3600);
/// Media ids purged per `trash_retention` batch.
const PURGE_BATCH: i64 = 1000;
/// Staging files without an upload row are deleted after this age.
const ORPHAN_STAGING_AGE: Duration = Duration::from_secs(24 * 3600);
/// Periodic jobs never give up (failures retry at the backoff cap).
const PERIODIC_ATTEMPTS: u32 = 100_000;

/// Payload of the per-item jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPayload {
    /// Media item.
    pub media_id: MediaId,
}

/// Payload of the periodic jobs (no parameters).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Periodic {}

/// Payload of `sha256_backfill`: resume positions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackfillPayload {
    /// Last media id handled.
    #[serde(default)]
    pub media_after: i64,
    /// Last media_files id handled.
    #[serde(default)]
    pub files_after: i64,
    /// A row of this pass could not be hashed: when the pass ends, a new one starts
    /// from the beginning after [`BACKFILL_RETRY`].
    #[serde(default)]
    pub failed: bool,
}

fn retry(message: impl Into<String>) -> JobError {
    JobError::Retry {
        message: message.into(),
        after: None,
    }
}

fn derivative_job_error(e: DerivativeError) -> Result<(), JobError> {
    match e {
        // A missing file is reported by reconcile; nothing to produce.
        DerivativeError::Offline => Ok(()),
        DerivativeError::Unavailable(m) | DerivativeError::Busy(m) => Err(retry(m)),
        DerivativeError::Failed(m) => Err(JobError::Fatal(m)),
    }
}

fn ingest_job_error(e: IngestError) -> JobError {
    match e {
        IngestError::Db(e) => JobError::Db(e),
        IngestError::Unsupported(m) => JobError::Fatal(m),
        other => retry(other.to_string()),
    }
}

fn periodic_job(kind: &str, key: &str, at: Timestamp) -> NewJob {
    NewJob {
        kind: kind.into(),
        key: key.into(),
        payload: serde_json::json!({}),
        priority: priority::BACKFILL,
        run_after: Some(at),
        max_attempts: PERIODIC_ATTEMPTS,
    }
}

/// Makes sure the periodic jobs are scheduled (now when never run; a queued run is
/// only moved earlier) and queues the SHA-256 backfill when rows lack a hash. The
/// derivative cache eviction always runs at start-up: it measures the cache for the
/// commit-time budget check. Call at start-up inside a write, then `Db::notify_jobs`.
pub fn schedule_periodic(conn: &Connection, now: Timestamp) -> gallery_db::Result<()> {
    enqueue(
        conn,
        &periodic_job(kinds::CACHE_EVICTION, "derivatives", now),
        now,
    )?;
    for (kind, key) in [
        (kinds::STAGING_GC, "staging"),
        (kinds::RECONCILE, "tree"),
        (kinds::TRASH_RETENTION, "trash"),
    ] {
        let state = gallery_db::jobs::job_state(conn, kind, key)?;
        if !matches!(
            state,
            Some(
                gallery_types::api::admin::JobState::Queued
                    | gallery_types::api::admin::JobState::Running
            )
        ) {
            enqueue(conn, &periodic_job(kind, key, now), now)?;
        }
    }
    enqueue_sha256_backfill(conn, now)
}

/// Runs the library-tree reconcile as soon as possible (`POST /admin/reconcile`, `gallery
/// jobs reconcile`): the periodic `reconcile` job is re-armed due now at interactive
/// priority (a running reconcile runs once more after it finishes). Returns its id.
pub fn request_reconcile(
    conn: &Connection,
    now: Timestamp,
) -> gallery_db::Result<gallery_types::JobId> {
    let job = NewJob {
        priority: priority::INTERACTIVE,
        run_after: None,
        ..periodic_job(kinds::RECONCILE, "tree", now)
    };
    enqueue(conn, &job, now)
}

/// Queues `sha256_backfill` when any media or media_files row has no SHA-256 (the
/// Shotwell mapping calls this after an import).
pub fn enqueue_sha256_backfill(conn: &Connection, now: Timestamp) -> gallery_db::Result<()> {
    let missing: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM media WHERE sha256 IS NULL) \
             OR EXISTS (SELECT 1 FROM media_files WHERE sha256 IS NULL)",
        [],
        |r| r.get(0),
    )?;
    if missing {
        let job = NewJob {
            kind: kinds::SHA256_BACKFILL.into(),
            key: "all".into(),
            payload: serde_json::to_value(BackfillPayload::default())?,
            priority: priority::BACKFILL,
            run_after: None,
            max_attempts: PERIODIC_ATTEMPTS,
        };
        enqueue(conn, &job, now)?;
    }
    Ok(())
}

/// Concurrency settings of the ingest kinds.
#[derive(Debug, Clone, Default)]
pub struct JobSettings {
    /// Concurrent `derivatives`/`transcode` jobs (the media worker count).
    pub media_concurrency: usize,
    /// Per-kind overrides (`workers.job_concurrency`).
    pub overrides: BTreeMap<String, usize>,
    /// Size budget of the derivative cache in bytes (`cache.derivatives_mb`); `0`
    /// disables eviction.
    pub cache_budget_bytes: u64,
}

impl JobSettings {
    fn kind(&self, kind: &str, default: usize, lease: Duration) -> KindConfig {
        KindConfig {
            concurrency: self.overrides.get(kind).copied().unwrap_or(default).max(1),
            lease,
            ..KindConfig::default()
        }
    }
}

/// Registers every ingest handler.
pub fn register_handlers(
    engine: &mut JobEngine,
    ingest: &Ingest,
    library: &Library,
    settings: &JobSettings,
) {
    let media = settings.media_concurrency.max(1);
    let derivs = MediaDerivatives::new(ingest.clone());
    let ten_min = Duration::from_secs(600);
    engine.register(
        DerivativesJob {
            derivs: derivs.clone(),
        },
        settings.kind(kinds::DERIVATIVES, media, ten_min),
    );
    engine.register(
        TranscodeJob { derivs },
        settings.kind(kinds::TRANSCODE, 1, Duration::from_secs(1800)),
    );
    engine.register(
        VideoProbeJob {
            ingest: ingest.clone(),
        },
        settings.kind(kinds::VIDEO_PROBE, 1, ten_min),
    );
    engine.register(
        Sha256BackfillJob {
            ingest: ingest.clone(),
        },
        settings.kind(kinds::SHA256_BACKFILL, 1, ten_min),
    );
    engine.register(
        StagingGcJob {
            ingest: ingest.clone(),
        },
        settings.kind(kinds::STAGING_GC, 1, ten_min),
    );
    engine.register(
        ReconcileJob {
            ingest: ingest.clone(),
        },
        settings.kind(kinds::RECONCILE, 1, ten_min),
    );
    engine.register(
        TrashRetentionJob {
            ingest: ingest.clone(),
            library: library.clone(),
        },
        settings.kind(kinds::TRASH_RETENTION, 1, ten_min),
    );
    engine.register(
        EnhanceJob {
            library: library.clone(),
        },
        settings.kind(kinds::ENHANCE, 1, ten_min),
    );
    // Commits now trim the cache themselves when it crosses the budget.
    ingest
        .media()
        .cache()
        .set_budget(settings.cache_budget_bytes);
    engine.register(
        CacheEvictionJob {
            ingest: ingest.clone(),
            budget_bytes: settings.cache_budget_bytes,
        },
        settings.kind(kinds::CACHE_EVICTION, 1, ten_min),
    );
}

/// `cache_eviction` (at start-up, then every [`CACHE_EVICTION_EVERY`]): when the cache
/// is above its budget, deletes the least recently used derivatives down to
/// [`gallery_media::cache::LOW_WATER_PERCENT`] of it (a cache hit refreshes a file's
/// age), measures the cache for the commit-time budget check, removes stale scratch
/// files, and lets the media workers read roots registered since the last run.
pub struct CacheEvictionJob {
    /// Service (its derivative cache).
    pub ingest: Ingest,
    /// Budget in bytes; `0` = unbounded.
    pub budget_bytes: u64,
}

impl JobHandler for CacheEvictionJob {
    const KIND: &'static str = kinds::CACHE_EVICTION;
    type Payload = Periodic;

    async fn run(&self, ctx: JobContext, _p: Periodic) -> Result<(), JobError> {
        super::derive::allow_worker_roots(&self.ingest).await;
        let cache = self.ingest.media().cache().clone();
        let budget = self.budget_bytes;
        let outcome = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let scratch = cache.clean_scratch(CACHE_SCRATCH_AGE)?;
            cache.set_budget(budget);
            let evicted = cache.enforce_budget()?;
            Ok((scratch, evicted))
        })
        .await
        .map_err(|e| retry(format!("eviction task: {e}")))?
        .map_err(|e| retry(format!("derivative cache: {e}")))?;
        let (scratch, evicted) = outcome;
        if evicted.files > 0 || scratch > 0 {
            tracing::info!(
                files = evicted.files,
                bytes = evicted.bytes,
                scratch,
                "derivative cache trimmed"
            );
        }
        reschedule(
            &ctx,
            kinds::CACHE_EVICTION,
            "derivatives",
            CACHE_EVICTION_EVERY,
        )
        .await
    }
}

/// `enhance`: computes a photo's auto-enhance adjustments from its unedited current
/// file and stores them in place of its colour adjustments (geometry is kept; the last
/// writer wins). The result is dropped and the job retried when the current file or RAW
/// developer changed meanwhile; a missing item, a video or an offline file completes
/// without work.
pub struct EnhanceJob {
    /// Library (renders through its derivative producer).
    pub library: Library,
}

fn library_job_error(e: crate::Error) -> JobError {
    match e {
        crate::Error::Db(e) => JobError::Db(e),
        other => retry(other.to_string()),
    }
}

impl JobHandler for EnhanceJob {
    const KIND: &'static str = kinds::ENHANCE;
    type Payload = MediaPayload;

    async fn run(&self, ctx: JobContext, p: MediaPayload) -> Result<(), JobError> {
        let id = p.media_id;
        // `from` is read in the transaction that picked the rendered file, so the
        // write below compares against exactly what was enhanced.
        let (from, adjustments) = match self.library.enhance_raw(id, Visibility::All).await {
            Ok((from, Ok(a))) => (from, a),
            Ok((_, Err(e))) => return derivative_job_error(e),
            Err(
                crate::Error::NotFound(_) | crate::Error::Invalid { .. } | crate::Error::Offline,
            ) => {
                return Ok(());
            }
            Err(e) => return Err(library_job_error(e)),
        };
        let now = ctx.now();
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            match crate::media::apply_enhance(tx, id, &from, adjustments, now) {
                Ok(crate::media::EnhanceApplied::SourceChanged) => {
                    Err(retry("the source changed while enhancing"))
                }
                Ok(_) => Ok(()),
                Err(crate::Error::Invalid { message, .. }) => Err(JobError::Fatal(message)),
                Err(e) => Err(library_job_error(e)),
            }
        })
        .await
    }
}

/// `derivatives`: thumbnails 256/512 and the 2048 preview of an item.
pub struct DerivativesJob {
    /// Producer.
    pub derivs: MediaDerivatives,
}

async fn item_source(
    derivs: &MediaDerivatives,
    ctx: &JobContext,
    id: MediaId,
) -> Result<Option<(gallery_media::Source, crate::media::StoredFile)>, JobError> {
    let read = ctx
        .db()
        .read(move |tx| -> crate::Result<_> {
            Ok((
                crate::media::detail(tx, id)?,
                crate::media::current_file(tx, id)?,
            ))
        })
        .await;
    let (detail, current) = match read {
        Ok(v) => v,
        Err(crate::Error::NotFound(_)) => return Ok(None),
        Err(crate::Error::Db(e)) => return Err(JobError::Db(e)),
        Err(e) => return Err(retry(e.to_string())),
    };
    let (loc, edits) = match current {
        CurrentFile::Stored(s) => (s.location, None),
        CurrentFile::Render { source, edits, .. } => (source.location, Some(edits)),
    };
    match derivs
        .source(
            id,
            detail.summary.kind,
            &loc,
            edits,
            detail.summary.edits_rev,
            ctx.now(),
        )
        .await
    {
        Ok(s) => Ok(Some(s)),
        Err(e) => derivative_job_error(e).map(|()| None),
    }
}

impl JobHandler for DerivativesJob {
    const KIND: &'static str = kinds::DERIVATIVES;
    type Payload = MediaPayload;

    async fn run(&self, ctx: JobContext, p: MediaPayload) -> Result<(), JobError> {
        let Some((src, _)) = item_source(&self.derivs, &ctx, p.media_id).await? else {
            return Ok(());
        };
        let variants = [Variant::Thumb256, Variant::Thumb512, Variant::Preview2048];
        match self.derivs_media().derivatives(&src, &variants).await {
            Ok(_) => Ok(()),
            Err(e) => derivative_job_error(produce_error(e)),
        }
    }
}

impl DerivativesJob {
    fn derivs_media(&self) -> &gallery_media::Derivatives {
        self.derivs.ingest().media()
    }
}

/// `transcode`: the cached browser-playable MP4 of a video that needs one.
pub struct TranscodeJob {
    /// Producer.
    pub derivs: MediaDerivatives,
}

impl JobHandler for TranscodeJob {
    const KIND: &'static str = kinds::TRANSCODE;
    type Payload = MediaPayload;

    async fn run(&self, ctx: JobContext, p: MediaPayload) -> Result<(), JobError> {
        let Some((src, master)) = item_source(&self.derivs, &ctx, p.media_id).await? else {
            return Ok(());
        };
        // A video transcodes its master; a Live Photo its movie.
        let (sha, input) = match src.kind {
            MediaKind::Video => (src.sha256, master.location.display_path()),
            MediaKind::Photo => {
                let id = p.media_id;
                let movie = ctx
                    .db()
                    .read(move |tx| crate::media::live_movie(tx, id))
                    .await
                    .map_err(|e| retry(e.to_string()))?;
                match movie {
                    Some((_, f)) => match f.sha256 {
                        Some(sha) => (sha, f.location.display_path()),
                        // Hashed by the first `/stream` request, which re-queues this.
                        None => return Ok(()),
                    },
                    None => return Ok(()),
                }
            }
        };
        let media = self.derivs.ingest().media();
        let play = match media.metadata(&input).await {
            Ok((_, play)) => play,
            Err(e) => return derivative_job_error(produce_error(e)),
        };
        if matches!(play, Some(Playability::Direct)) {
            return Ok(());
        }
        match media.transcode(&sha, &input, TRANSCODE_MAX_EDGE).await {
            Ok(_) => Ok(()),
            Err(e) => derivative_job_error(produce_error(e)),
        }
    }
}

/// The `video_probe` job of `id` (backfill priority).
pub fn video_probe_job(id: MediaId) -> NewJob {
    NewJob {
        kind: kinds::VIDEO_PROBE.into(),
        key: format!("media:{id}"),
        payload: serde_json::json!({ "media_id": id }),
        priority: priority::BACKFILL,
        run_after: None,
        max_attempts: 5,
    }
}

/// A missing master is looked for again after this delay.
const PROBE_OFFLINE_RETRY: Duration = Duration::from_secs(3600);

/// Measured facts of a video (the columns ingest fills from the probe).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VideoFacts {
    width: Option<i64>,
    height: Option<i64>,
    orientation: gallery_types::Orientation,
    duration_ms: Option<i64>,
}

/// What [`VideoProbeJob`] read before probing: the master's location and the facts.
struct ProbeTarget {
    root: i64,
    rel: String,
    location: crate::files::FileLocation,
    facts: VideoFacts,
}

fn probe_target(conn: &Connection, id: MediaId) -> crate::Result<Option<ProbeTarget>> {
    use rusqlite::OptionalExtension;
    let row = conn
        .query_row(
            "SELECT kind, root_id, rel_path, width, height, orientation, duration_ms \
             FROM media WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, MediaKind>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    VideoFacts {
                        width: r.get(3)?,
                        height: r.get(4)?,
                        orientation: r.get(5)?,
                        duration_ms: r.get(6)?,
                    },
                ))
            },
        )
        .optional()?;
    let Some((kind, root, rel, facts)) = row else {
        return Ok(None);
    };
    if kind != MediaKind::Video {
        return Ok(None);
    }
    let location = crate::media::master_file(conn, id)?.location;
    Ok(Some(ProbeTarget {
        root,
        rel,
        location,
        facts,
    }))
}

/// `video_probe`: reads a video's dimensions, orientation (display rotation) and
/// duration through the media worker and stores them when they differ, with a
/// `change_log` entry, in the transaction that completes the job; a video the browser
/// cannot play gets its `transcode` job. The Shotwell import enqueues it for every video
/// it adds: Shotwell keeps no rotation, so its dimensions of a rotated (portrait)
/// video are the landscape coded ones. Photos keep the values Shotwell recorded.
///
/// Idempotent: a second run finds the stored facts equal to the probe and writes
/// nothing. A probe is discarded when the row's file or facts changed meanwhile.
pub struct VideoProbeJob {
    /// Service (media worker, database).
    pub ingest: Ingest,
}

impl JobHandler for VideoProbeJob {
    const KIND: &'static str = kinds::VIDEO_PROBE;
    type Payload = MediaPayload;

    async fn run(&self, ctx: JobContext, p: MediaPayload) -> Result<(), JobError> {
        use gallery_media::{ErrorKind, ProduceError, WorkerError};
        let id = p.media_id;
        let target = match ctx.db().read(move |tx| probe_target(tx, id)).await {
            Ok(Some(t)) => t,
            Ok(None) | Err(crate::Error::NotFound(_)) => return Ok(()),
            Err(crate::Error::Db(e)) => return Err(JobError::Db(e)),
            Err(e) => return Err(retry(e.to_string())),
        };
        // Resolved beneath the root (no symlink escapes) before the path is handed out.
        let check = target.location.clone();
        let opened = ctx
            .cpu()
            .run(move || crate::files::open_beneath(&check).map(drop))
            .await?;
        let offline = || JobError::Retry {
            message: "the video file is missing".into(),
            after: Some(PROBE_OFFLINE_RETRY),
        };
        match opened {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(offline()),
            Err(e) => return Err(retry(format!("opening the video: {e}"))),
        }
        let media = self.ingest.media();
        let (md, play) = match media.metadata(&target.location.display_path()).await {
            Ok(v) => v,
            Err(ProduceError::Worker(WorkerError::Remote(e))) if e.kind == ErrorKind::NotFound => {
                return Err(offline());
            }
            // Not a video the worker can read: nothing to learn from it.
            Err(ProduceError::Worker(WorkerError::Remote(e)))
                if matches!(
                    e.kind,
                    ErrorKind::Unsupported
                        | ErrorKind::TooLarge
                        | ErrorKind::Decode
                        | ErrorKind::Invalid
                        | ErrorKind::Ffmpeg
                ) =>
            {
                return Err(JobError::Fatal(e.to_string()));
            }
            // ffprobe missing on this host, worker trouble: later.
            Err(e) => return Err(retry(e.to_string())),
        };
        let positive = |v: Option<u32>| v.filter(|x| *x > 0).map(i64::from);
        let old = target.facts;
        let new = VideoFacts {
            width: positive(md.width).or(old.width),
            height: positive(md.height).or(old.height),
            orientation: md.orientation.unwrap_or_default(),
            duration_ms: super::plan::video_duration_ms(&md)
                .and_then(|d| i64::try_from(d).ok())
                .or(old.duration_ms),
        };
        let transcode = matches!(play, Some(Playability::Transcode { .. }));
        let now = ctx.now();
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            if new != old {
                // Only over the row the probe was read for: same file, same facts.
                let changed = tx
                    .execute(
                        "UPDATE media SET width = ?4, height = ?5, orientation = ?6, \
                             duration_ms = ?7 \
                         WHERE id = ?1 AND kind = 'video' AND root_id = ?2 AND rel_path = ?3 \
                           AND width IS ?8 AND height IS ?9 AND orientation = ?10 \
                           AND duration_ms IS ?11",
                        params![
                            id,
                            target.root,
                            target.rel,
                            new.width,
                            new.height,
                            new.orientation,
                            new.duration_ms,
                            old.width,
                            old.height,
                            old.orientation,
                            old.duration_ms,
                        ],
                    )
                    .map_err(gallery_db::Error::from)?;
                if changed > 0 {
                    gallery_db::changelog::record_change(
                        tx,
                        gallery_types::ChangeEntity::Media,
                        id.0,
                        gallery_types::ChangeOp::Update,
                        gallery_db::changelog::media_scope(tx, id.0)?,
                        now,
                    )?;
                }
            }
            if transcode {
                enqueue(
                    tx,
                    &NewJob {
                        kind: kinds::TRANSCODE.into(),
                        key: format!("media:{id}"),
                        payload: serde_json::json!({ "media_id": id }),
                        priority: priority::BACKFILL,
                        run_after: None,
                        max_attempts: 5,
                    },
                    now,
                )?;
            }
            Ok(())
        })
        .await
    }
}

/// `sha256_backfill`: hashes up to a batch of rows without SHA-256 per run and
/// re-queues itself (in the completing transaction) while more remain; each hashed
/// item also gets a low-priority `derivatives` job.
pub struct Sha256BackfillJob {
    /// Service (hashing pool, database).
    pub ingest: Ingest,
}

#[derive(Debug)]
struct HashRow {
    id: i64,
    loc: crate::files::FileLocation,
}

fn rows_without_sha(conn: &Connection, table: &str, after: i64) -> rusqlite::Result<Vec<HashRow>> {
    let sql = format!(
        "SELECT t.id, r.path, t.rel_path FROM {table} t JOIN roots r ON r.id = t.root_id \
         WHERE t.sha256 IS NULL AND t.id > ?1 ORDER BY t.id LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    stmt.query_map(params![after, BACKFILL_BATCH], |r| {
        Ok(HashRow {
            id: r.get(0)?,
            loc: crate::files::FileLocation {
                root: PathBuf::from(r.get::<_, String>(1)?),
                rel_path: r.get(2)?,
            },
        })
    })?
    .collect()
}

impl JobHandler for Sha256BackfillJob {
    const KIND: &'static str = kinds::SHA256_BACKFILL;
    type Payload = BackfillPayload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, p: BackfillPayload) -> Result<(), JobError> {
        let (media_rows, files_rows) = ctx
            .db()
            .read(move |tx| -> gallery_db::Result<_> {
                let m = rows_without_sha(tx, "media", p.media_after)?;
                let f = if (m.len() as i64) < BACKFILL_BATCH {
                    rows_without_sha(tx, "media_files", p.files_after)?
                } else {
                    Vec::new()
                };
                Ok((m, f))
            })
            .await?;
        let mut next = p;
        let more =
            media_rows.len() as i64 == BACKFILL_BATCH || files_rows.len() as i64 == BACKFILL_BATCH;
        let mut media_done = Vec::new();
        let mut files_done = Vec::new();
        for (rows, out, after) in [
            (media_rows, &mut media_done, &mut next.media_after),
            (files_rows, &mut files_done, &mut next.files_after),
        ] {
            for row in rows {
                *after = row.id;
                let loc = row.loc.clone();
                // Hashing runs on the engine's CPU pool, outside any transaction.
                let d = ctx
                    .cpu()
                    .run(move || {
                        crate::files::open_beneath(&loc).and_then(super::hash::hash_reader)
                    })
                    .await?;
                match d {
                    Ok(d) => out.push((row.id, d)),
                    Err(e) => {
                        next.failed = true;
                        tracing::debug!(path = %row.loc.display_path().display(), error = %e, "cannot hash a file for the SHA-256 backfill; retried in a later pass");
                    }
                }
            }
        }
        let now = ctx.now();
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            for (id, d) in &media_done {
                super::derive::store_sha256(tx, MediaId(*id), d, now).map_err(ingest_job_error)?;
                let job = NewJob {
                    kind: kinds::DERIVATIVES.into(),
                    key: format!("media:{id}"),
                    payload: serde_json::json!({ "media_id": id }),
                    priority: priority::BACKFILL,
                    run_after: None,
                    max_attempts: 5,
                };
                enqueue(tx, &job, now)?;
            }
            for (id, d) in &files_done {
                tx.execute(
                    "UPDATE media_files SET sha256 = ?2, md5 = ?3 WHERE id = ?1 AND sha256 IS NULL",
                    params![id, d.sha256, &d.md5[..]],
                )
                .map_err(gallery_db::Error::from)?;
            }
            // More rows: continue after this batch. Done, but some rows failed: start
            // a new pass later (the cursor has moved past them).
            let follow_up = if more {
                Some((next, None))
            } else if next.failed {
                Some((
                    BackfillPayload::default(),
                    Some(now.saturating_add(BACKFILL_RETRY)),
                ))
            } else {
                None
            };
            if let Some((payload, run_after)) = follow_up {
                let job = NewJob {
                    kind: kinds::SHA256_BACKFILL.into(),
                    key: "all".into(),
                    payload: serde_json::to_value(payload).map_err(gallery_db::Error::from)?,
                    priority: priority::BACKFILL,
                    run_after,
                    max_attempts: PERIODIC_ATTEMPTS,
                };
                enqueue(tx, &job, now)?;
            }
            Ok(())
        })
        .await
    }
}

fn reschedule(
    ctx: &JobContext,
    kind: &'static str,
    key: &'static str,
    every: Duration,
) -> impl std::future::Future<Output = Result<(), JobError>> + Send {
    let now = ctx.now();
    let job = periodic_job(kind, key, now.saturating_add(every));
    let ctx = ctx.clone();
    async move {
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            enqueue(tx, &job, now)?;
            Ok(())
        })
        .await
    }
}

/// `staging_gc`: uploads past their expiry become `expired` (their token then answers
/// `410`) and their staging files are deleted; failed uploads lose their files; files
/// in the staging directory that no upload or placement references are deleted after
/// a day.
pub struct StagingGcJob {
    /// Service.
    pub ingest: Ingest,
}

impl JobHandler for StagingGcJob {
    const KIND: &'static str = kinds::STAGING_GC;
    type Payload = Periodic;

    async fn run(&self, ctx: JobContext, _p: Periodic) -> Result<(), JobError> {
        let removed = self
            .ingest
            .collect_staging(ctx.now())
            .await
            .map_err(ingest_job_error)?;
        if removed > 0 {
            tracing::info!(removed, "staging garbage collected");
        }
        reschedule(&ctx, kinds::STAGING_GC, "staging", STAGING_GC_EVERY).await
    }
}

/// `reconcile`: see [`super::reconcile`].
pub struct ReconcileJob {
    /// Service.
    pub ingest: Ingest,
}

impl JobHandler for ReconcileJob {
    const KIND: &'static str = kinds::RECONCILE;
    type Payload = Periodic;

    async fn run(&self, ctx: JobContext, _p: Periodic) -> Result<(), JobError> {
        let report = self
            .ingest
            .reconcile(ctx.cpu(), &|| ctx.now())
            .await
            .map_err(ingest_job_error)?;
        tracing::info!(?report, "library tree reconciled");
        reschedule(&ctx, kinds::RECONCILE, "tree", RECONCILE_EVERY).await
    }
}

/// `trash_retention`: purges media trashed longer than `library.trash_retention_days`
/// through the library's purge path (rows deleted, files unlinked, hashes recorded),
/// in batches, and deletes files older than the retention from the server trash
/// directory (files of removed media).
pub struct TrashRetentionJob {
    /// Service (configuration).
    pub ingest: Ingest,
    /// Library facade (purge).
    pub library: Library,
}

/// Audit action of the automatic trash retention purge.
pub const AUDIT_RETENTION_PURGED: &str = "trash_retention_purged";
/// Most media ids named in one audit entry.
const AUDIT_MAX_IDS: usize = 100;

impl JobHandler for TrashRetentionJob {
    const KIND: &'static str = kinds::TRASH_RETENTION;
    type Payload = Periodic;

    async fn run(&self, ctx: JobContext, _p: Periodic) -> Result<(), JobError> {
        let now = ctx.now();
        let days = self.ingest.config().trash_retention_days;
        let cutoff = now.saturating_sub(Duration::from_secs(u64::from(days) * 86_400));
        let mut purged = 0u64;
        let mut named: Vec<MediaId> = Vec::new();
        loop {
            let ids: Vec<MediaId> = ctx
                .db()
                .read(move |tx| -> IngestResult<Vec<MediaId>> {
                    tx.prepare(
                        "SELECT id FROM media WHERE trashed_at IS NOT NULL AND trashed_at <= ?1 \
                         ORDER BY id LIMIT ?2",
                    )?
                    .query_map(params![cutoff, PURGE_BATCH], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(Into::into)
                })
                .await
                .map_err(ingest_job_error)?;
            if ids.is_empty() {
                break;
            }
            let n = ids.len();
            let room = AUDIT_MAX_IDS.saturating_sub(named.len());
            named.extend(ids.iter().copied().take(room));
            let r = self
                .library
                .purge(MediaSelection { media: ids }, Visibility::All, now)
                .await
                .map_err(|e| retry(e.to_string()))?;
            purged += u64::from(r.affected);
            if r.affected == 0 || n < PURGE_BATCH as usize {
                // Nothing purgeable left (skipped rows stay for the next run).
                break;
            }
        }
        let dir = self.ingest.config().trash_dir.clone();
        let age = Duration::from_secs(u64::from(days) * 86_400);
        let files = ctx.cpu().run(move || empty_trash_dir(&dir, age)).await?;
        if purged > 0 || files > 0 {
            tracing::info!(purged, files, "trash retention applied");
        }
        if purged > 0 {
            // The automatic purge is audited like a manual one (docs/SECURITY.md
            // "Audit log"); no user: the server did it.
            let details = serde_json::json!({
                "affected": purged,
                "retention_days": days,
                "media": named,
            })
            .to_string();
            ctx.db()
                .write(move |tx| -> IngestResult<()> {
                    tx.execute(
                        "INSERT INTO audit_log (at, action, target, success, details_json) \
                         VALUES (?1, ?2, 'trash', 1, ?3)",
                        params![now, AUDIT_RETENTION_PURGED, details],
                    )?;
                    Ok(())
                })
                .await
                .map_err(ingest_job_error)?;
        }
        reschedule(&ctx, kinds::TRASH_RETENTION, "trash", TRASH_RETENTION_EVERY).await
    }
}

/// Deletes regular files in the server trash directory whose status changed (moved
/// there) longer than `age` ago, then empty directories. Returns the files removed.
pub fn empty_trash_dir(dir: &Path, age: Duration) -> u64 {
    use std::os::unix::fs::MetadataExt;
    fn walk(dir: &Path, cutoff: i64, removed: &mut u64) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        let mut empty = true;
        for e in entries.flatten() {
            let path = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                empty = false;
                continue;
            };
            if meta.is_dir() {
                if walk(&path, cutoff, removed) {
                    let _ = std::fs::remove_dir(&path);
                } else {
                    empty = false;
                }
            } else if meta.ctime() <= cutoff {
                match std::fs::remove_file(&path) {
                    Ok(()) => *removed += 1,
                    Err(err) => {
                        tracing::warn!(path = %path.display(), error = %err, "cannot delete an expired trash file");
                        empty = false;
                    }
                }
            } else {
                empty = false;
            }
        }
        empty
    }
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let cutoff = i64::try_from(now.saturating_sub(age.as_secs())).unwrap_or(0);
    let mut removed = 0;
    walk(dir, cutoff, &mut removed);
    removed
}

impl Ingest {
    /// Staging garbage collection (the `staging_gc` job body). Returns the number of
    /// staging files deleted.
    pub async fn collect_staging(&self, now: Timestamp) -> Result<u64, IngestError> {
        // 1. Expire open uploads past their expiry (never one being written right now).
        let expired: Vec<(gallery_types::UploadId, String)> = self
            .db()
            .read(move |tx| -> IngestResult<Vec<_>> {
                tx.prepare(
                    "SELECT id, staging_name FROM uploads \
                     WHERE (state IN ('receiving', 'received') AND expires_at <= ?1) \
                        OR state = 'failed'",
                )?
                .query_map([now], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
            })
            .await?;
        let staging = self.config().staging_dir.clone();
        let mut removed = 0u64;
        for (id, name) in expired {
            // Hold the upload's slot while deciding: a PATCH or finish arriving now
            // waits for it and then finds the upload expired.
            let guard = self.slot_guard(id);
            let Ok(_locked) = guard.slot().lock.try_lock() else {
                continue;
            };
            let gone = self
                .db()
                .write(move |tx| -> IngestResult<bool> {
                    tx.execute(
                        "UPDATE uploads SET state = 'expired', updated_at = ?2 \
                         WHERE id = ?1 AND state IN ('receiving', 'received') AND expires_at <= ?2",
                        params![id, now],
                    )?;
                    let state: String =
                        tx.query_row("SELECT state FROM uploads WHERE id = ?1", [id], |r| {
                            r.get(0)
                        })?;
                    Ok(matches!(state.as_str(), "expired" | "failed"))
                })
                .await?;
            if !gone {
                continue;
            }
            let path = staging.join(&name);
            match tokio::fs::remove_file(&path).await {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "cannot delete a staging file")
                }
            }
        }
        // 2. Orphans: files no open upload or journal row references.
        let referenced: std::collections::HashSet<String> = self
            .db()
            .read(|tx| -> IngestResult<_> {
                let mut set = std::collections::HashSet::new();
                let mut s = tx.prepare(
                    "SELECT staging_name FROM uploads WHERE state IN ('receiving', 'received')",
                )?;
                for n in s.query_map([], |r| r.get::<_, String>(0))? {
                    set.insert(n?);
                }
                let mut j = tx.prepare("SELECT staging_path FROM ingest_journal")?;
                for p in j.query_map([], |r| r.get::<_, String>(0))? {
                    let p = p?;
                    if let Some(n) = Path::new(&p).file_name().and_then(|n| n.to_str()) {
                        set.insert(n.to_owned());
                    }
                }
                Ok(set)
            })
            .await?;
        let dir = staging.clone();
        let orphans = tokio::task::spawn_blocking(move || -> u64 {
            let mut n = 0;
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return 0;
            };
            for e in entries.flatten() {
                let name = e.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.starts_with('.') || referenced.contains(name) {
                    continue;
                }
                let Ok(meta) = e.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                let old = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_some_and(|a| a >= ORPHAN_STAGING_AGE);
                if old && std::fs::remove_file(e.path()).is_ok() {
                    n += 1;
                }
            }
            n
        })
        .await
        .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
        Ok(removed + orphans)
    }
}
