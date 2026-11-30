//! The job queue (DESIGN.md §4.1 "Jobs", §7.4).
//!
//! Jobs are rows of `jobs`, unique per `(kind, key)`. Feature crates define job kinds by
//! implementing [`JobHandler`] (no central enum) and register them with a
//! [`JobEngine`]. Queue operations are plain functions over a connection so that a
//! producer can enqueue inside the same transaction as the data that needs the job
//! (e.g. ingest inserts media and enqueues `derivatives` atomically), and a handler can
//! write its results and complete its job in one transaction
//! ([`JobContext::complete_with`]).
//!
//! State machine: `queued → running → done | failed | queued (retry)`. Enqueueing a key
//! that is `done`/`failed`/`cancelled` re-arms it; enqueueing a `running` key sets
//! `rerun`, so it runs again after the current attempt. Enqueueing a key that is
//! already pending (queued, or running with `rerun` set) only ever moves it earlier
//! and raises its priority.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde::de::DeserializeOwned;

use gallery_types::api::admin::{JobKindSummary, JobState};
use gallery_types::{JobId, Timestamp};

use crate::{Db, Error, Result};

mod cpu;
mod engine;

pub use cpu::CpuPool;

/// Conventional priorities (higher runs first).
pub mod priority {
    /// Work a user is waiting for (thumbnails of a fresh upload).
    pub const INTERACTIVE: i32 = 100;
    /// Ordinary follow-up work.
    pub const NORMAL: i32 = 0;
    /// Library-wide backfill.
    pub const BACKFILL: i32 = -100;
}

/// Source of the current time for the engine and job contexts.
pub type Clock = Arc<dyn Fn() -> Timestamp + Send + Sync>;

/// A job to enqueue.
#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    /// Job kind ([`JobHandler::KIND`]).
    pub kind: String,
    /// Idempotency key, unique per kind (e.g. `media:1201`).
    pub key: String,
    /// JSON payload ([`JobHandler::Payload`]).
    pub payload: serde_json::Value,
    /// Priority (see [`priority`]).
    pub priority: i32,
    /// Not before this time (`None` = now).
    pub run_after: Option<Timestamp>,
    /// Attempts before the job is marked failed.
    pub max_attempts: u32,
}

impl NewJob {
    /// A job for handler `H` with normal priority and 5 attempts.
    pub fn new<H: JobHandler>(key: impl Into<String>, payload: &H::Payload) -> Result<NewJob> {
        Ok(NewJob {
            kind: H::KIND.to_owned(),
            key: key.into(),
            payload: serde_json::to_value(payload)?,
            priority: priority::NORMAL,
            run_after: None,
            max_attempts: 5,
        })
    }

    /// Sets the priority.
    pub fn with_priority(mut self, priority: i32) -> NewJob {
        self.priority = priority;
        self
    }

    /// Delays the job.
    pub fn with_run_after(mut self, at: Timestamp) -> NewJob {
        self.run_after = Some(at);
        self
    }

    /// Sets the attempt limit (≥ 1).
    pub fn with_max_attempts(mut self, n: u32) -> NewJob {
        self.max_attempts = n.max(1);
        self
    }
}

/// A job claimed by a worker. Identity for lease checks is `(id, claim_seq)`:
/// `claim_seq` increases on every claim and is never reset.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedJob {
    /// Row id.
    pub id: JobId,
    /// Kind.
    pub kind: String,
    /// Key.
    pub key: String,
    /// Payload.
    pub payload: serde_json::Value,
    /// Attempt number, starting at 1.
    pub attempt: u32,
    /// Claim sequence number of this claim.
    pub claim_seq: i64,
    /// Maximum attempts.
    pub max_attempts: u32,
    /// Worker identity holding the lease.
    pub lease_owner: String,
    /// Lease expiry.
    pub lease_until: Timestamp,
}

/// How a handler failed.
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    /// Transient failure: retry with backoff (or after `after`) until `max_attempts`.
    #[error("retryable: {message}")]
    Retry {
        /// Message stored in `jobs.error`.
        message: String,
        /// Explicit delay instead of exponential backoff.
        after: Option<Duration>,
    },
    /// Permanent failure: mark failed now.
    #[error("fatal: {0}")]
    Fatal(String),
    /// Database error (treated as retryable).
    #[error(transparent)]
    Db(#[from] Error),
}

/// A job kind. Implemented by feature crates; registered with [`JobEngine::register`].
pub trait JobHandler: Send + Sync + 'static {
    /// Kind string stored in `jobs.kind` (e.g. `"derivatives"`). Unique per process.
    const KIND: &'static str;
    /// Payload type stored as `jobs.payload_json`.
    type Payload: Serialize + DeserializeOwned + Send + 'static;
    /// Whether jobs of this kind are CPU-bound. All CPU-heavy kinds share
    /// [`EngineConfig::cpu_slots`] concurrent jobs (highest priority first across those
    /// kinds), on top of each kind's own [`KindConfig::concurrency`].
    const CPU_HEAVY: bool = false;

    /// Runs one attempt. CPU-heavy sections go to [`JobContext::cpu`] (a bounded
    /// pool of dedicated threads, or a pool owned by the handler), never tokio's
    /// blocking pool and never inline on the async runtime. The future may be
    /// dropped at any `.await` (lease lost, shutdown). To make effects exactly-once,
    /// write them through
    /// [`JobContext::complete_with`]; if the handler returns `Ok` without calling it,
    /// the engine completes the job with no further effects.
    fn run(
        &self,
        ctx: JobContext,
        payload: Self::Payload,
    ) -> impl Future<Output = Result<(), JobError>> + Send;
}

/// What a running handler gets.
#[derive(Clone)]
pub struct JobContext {
    db: Db,
    job: ClaimedJob,
    clock: Clock,
    completed: Arc<AtomicBool>,
    cpu: Arc<OnceLock<CpuPool>>,
}

impl std::fmt::Debug for JobContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JobContext")
            .field("job", &self.job)
            .finish()
    }
}

impl JobContext {
    /// Creates a context (used by the engine and by handler tests).
    pub fn new(db: Db, job: ClaimedJob, clock: Clock) -> JobContext {
        JobContext {
            db,
            job,
            clock,
            completed: Arc::new(AtomicBool::new(false)),
            cpu: Arc::new(OnceLock::new()),
        }
    }

    /// Uses `pool` for [`JobContext::cpu`] (the engine passes its shared pool).
    pub fn with_cpu_pool(self, pool: CpuPool) -> JobContext {
        let cell = OnceLock::new();
        let _ = cell.set(pool);
        JobContext {
            cpu: Arc::new(cell),
            ..self
        }
    }

    /// The pool for CPU-bound sections of a handler. A context made with
    /// [`JobContext::new`] alone (handler tests) gets a one-thread pool on first use.
    pub fn cpu(&self) -> &CpuPool {
        self.cpu.get_or_init(|| CpuPool::new(1))
    }

    /// The claimed job.
    pub fn job(&self) -> &ClaimedJob {
        &self.job
    }

    /// The database.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Current time.
    pub fn now(&self) -> Timestamp {
        (self.clock)()
    }

    /// Runs `f` and marks the job done in one write transaction. Fails with
    /// [`Error::LeaseLost`] (rolling back `f`'s effects) if the lease was lost.
    /// Wakes the job workers afterwards, so follow-up jobs enqueued by `f` start
    /// promptly. `f` runs before the completion: a job that re-enqueues its own
    /// `(kind, key)` inside `f` is therefore re-queued (`rerun`) for the `run_after`
    /// it gives.
    pub async fn complete_with<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let job = self.job.clone();
        let now = self.now();
        let value = self
            .db
            .write(move |tx| -> Result<T, E> {
                let v = f(tx)?;
                complete(tx, &job, now).map_err(E::from)?;
                Ok(v)
            })
            .await?;
        self.completed.store(true, Ordering::Release);
        self.db.notify_jobs();
        Ok(value)
    }

    /// Whether [`JobContext::complete_with`] succeeded.
    pub fn is_completed(&self) -> bool {
        self.completed.load(Ordering::Acquire)
    }
}

/// Per-kind worker settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KindConfig {
    /// Concurrent jobs of this kind.
    pub concurrency: usize,
    /// Lease length; a job running longer is re-queued.
    pub lease: Duration,
    /// First retry delay; doubles per attempt.
    pub backoff_base: Duration,
    /// Retry delay cap.
    pub backoff_max: Duration,
}

impl Default for KindConfig {
    fn default() -> Self {
        KindConfig {
            concurrency: 1,
            lease: Duration::from_secs(600),
            backoff_base: Duration::from_secs(30),
            backoff_max: Duration::from_secs(6 * 3600),
        }
    }
}

/// Engine-wide settings of [`JobEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// Concurrent jobs of all CPU-heavy kinds together ([`JobHandler::CPU_HEAVY`]),
    /// and the thread count of the engine's [`CpuPool`].
    pub cpu_slots: usize,
    /// Safety-net re-poll period while idle, for jobs enqueued without
    /// [`Db::notify_jobs`] (at least 100 ms). Wake-ups normally come from the notifier
    /// and from the earliest `run_after`.
    pub idle_poll: Duration,
    /// Period of the expired-lease sweep (capped at half the shortest lease).
    pub lease_check: Duration,
    /// On shutdown, how long in-flight jobs may run before they are aborted and their
    /// leases released.
    pub shutdown_grace: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(2, usize::from);
        EngineConfig {
            cpu_slots: (cores / 2).max(1),
            idle_poll: Duration::from_secs(60),
            lease_check: Duration::from_secs(60),
            shutdown_grace: Duration::from_secs(30),
        }
    }
}

/// Exponential backoff for `attempt` (1-based): `base · 2^(attempt-1)`, capped.
pub fn backoff(attempt: u32, base: Duration, max: Duration) -> Duration {
    let factor = 1u32
        .checked_shl(attempt.saturating_sub(1))
        .unwrap_or(u32::MAX);
    base.checked_mul(factor).map_or(max, |d| d.min(max))
}

type BoxFuture<'a> = Pin<Box<dyn Future<Output = Result<(), JobError>> + Send + 'a>>;

/// Object-safe view of a [`JobHandler`].
trait ErasedHandler: Send + Sync {
    fn dispatch(&self, ctx: JobContext, payload: serde_json::Value) -> BoxFuture<'_>;
}

struct Erased<H>(H);

impl<H: JobHandler> ErasedHandler for Erased<H> {
    fn dispatch(&self, ctx: JobContext, payload: serde_json::Value) -> BoxFuture<'_> {
        Box::pin(async move {
            let payload: H::Payload = serde_json::from_value(payload)
                .map_err(|e| JobError::Fatal(format!("bad payload for {}: {e}", H::KIND)))?;
            self.0.run(ctx, payload).await
        })
    }
}

/// Runs registered handlers: bounded workers per kind, claims through the writer,
/// wake-ups via [`Db::jobs_notify`], lease expiry and re-queue at start.
pub struct JobEngine {
    db: Db,
    owner: String,
    clock: Clock,
    handlers: BTreeMap<&'static str, (Arc<dyn ErasedHandler>, KindConfig)>,
    cpu_heavy: std::collections::BTreeSet<&'static str>,
    config: EngineConfig,
}

impl JobEngine {
    /// An engine with no handlers. `owner` identifies this process in leases.
    pub fn new(db: Db, owner: impl Into<String>, clock: Clock) -> JobEngine {
        JobEngine {
            db,
            owner: owner.into(),
            clock,
            handlers: BTreeMap::new(),
            cpu_heavy: std::collections::BTreeSet::new(),
            config: EngineConfig::default(),
        }
    }

    /// Overrides the concurrency of a registered kind (`workers.job_concurrency`);
    /// returns whether the kind is registered.
    pub fn set_concurrency(&mut self, kind: &str, concurrency: usize) -> bool {
        match self.handlers.get_mut(kind) {
            Some((_, config)) => {
                config.concurrency = concurrency.max(1);
                true
            }
            None => false,
        }
    }

    /// Replaces the engine-wide settings.
    pub fn with_config(mut self, config: EngineConfig) -> JobEngine {
        self.config = config;
        self
    }

    /// Registers a handler. Panics if the kind is already registered (a programming
    /// error caught at startup).
    pub fn register<H: JobHandler>(&mut self, handler: H, config: KindConfig) -> &mut JobEngine {
        let previous = self
            .handlers
            .insert(H::KIND, (Arc::new(Erased(handler)), config));
        assert!(
            previous.is_none(),
            "job kind {:?} registered twice",
            H::KIND
        );
        if H::CPU_HEAVY {
            self.cpu_heavy.insert(H::KIND);
        }
        self
    }

    /// Registered kinds.
    pub fn kinds(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.handlers.keys().copied()
    }

    /// Runs one claimed job through its handler (no lease bookkeeping). Used by the
    /// worker loop and by tests.
    pub async fn dispatch(&self, job: ClaimedJob) -> Result<(), JobError> {
        let Some((handler, _)) = self.handlers.get(job.kind.as_str()) else {
            return Err(JobError::Fatal(format!(
                "no handler for job kind {:?}",
                job.kind
            )));
        };
        let payload = job.payload.clone();
        let ctx = JobContext::new(self.db.clone(), job, self.clock.clone());
        handler.dispatch(ctx, payload).await
    }

    /// Worker loop until `shutdown` resolves: re-queues `running` rows left by a
    /// previous process, then per kind keeps up to `concurrency` jobs running, claiming
    /// through the writer, completing/failing with backoff, and sleeping on
    /// [`Db::jobs_notify`] (or the earliest `run_after`) when idle.
    ///
    /// Details:
    /// * Only one engine may run per database: it holds an exclusive lock on
    ///   `<db>-jobs.lock` (the start-up re-queue assumes no other worker is alive).
    /// * Every kind is its own dispatch group; all CPU-heavy kinds share one group of
    ///   [`EngineConfig::cpu_slots`], where the highest-priority due job across those
    ///   kinds is claimed first.
    /// * A running job's lease is renewed every third of its lease; if renewal finds
    ///   the lease lost, the handler is dropped. Expired leases are swept every
    ///   [`EngineConfig::lease_check`].
    /// * A handler panic counts as a retryable failure.
    /// * On shutdown no new jobs are claimed; in-flight jobs get
    ///   [`EngineConfig::shutdown_grace`] to finish, then they are dropped and their
    ///   leases released ([`release`]) without consuming an attempt.
    pub async fn run(self, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
        engine::run(self, shutdown).await
    }
}

/// Inserts or re-arms a job (see module docs). Returns its id.
pub fn enqueue(conn: &Connection, job: &NewJob, now: Timestamp) -> Result<JobId> {
    let run_after = job.run_after.unwrap_or(now);
    let payload = serde_json::to_string(&job.payload)?;
    let id = conn.query_row(
        "INSERT INTO jobs (kind, key, priority, max_attempts, run_after, payload_json, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
         ON CONFLICT (kind, key) DO UPDATE SET
             payload_json = excluded.payload_json,
             max_attempts = CASE WHEN jobs.state IN ('queued', 'running')
                                 THEN max(jobs.max_attempts, excluded.max_attempts)
                                 ELSE excluded.max_attempts END,
             priority     = CASE WHEN jobs.state = 'queued' OR (jobs.state = 'running' AND jobs.rerun = 1)
                                 THEN max(jobs.priority, excluded.priority)
                                 ELSE excluded.priority END,
             run_after    = CASE WHEN jobs.state = 'queued' OR (jobs.state = 'running' AND jobs.rerun = 1)
                                 THEN min(jobs.run_after, excluded.run_after)
                                 ELSE excluded.run_after END,
             attempts     = CASE WHEN jobs.state IN ('queued', 'running') THEN jobs.attempts ELSE 0 END,
             rerun        = CASE WHEN jobs.state = 'running' THEN 1 ELSE 0 END,
             error        = CASE WHEN jobs.state = 'running' THEN jobs.error ELSE NULL END,
             finished_at  = NULL,
             state        = CASE WHEN jobs.state = 'running' THEN 'running' ELSE 'queued' END,
             updated_at   = excluded.updated_at
         RETURNING id",
        params![job.kind, job.key, job.priority, job.max_attempts, run_after, payload, now],
        |r| r.get(0),
    )?;
    Ok(id)
}

/// Claims the next due job of `kind` (highest priority, then oldest `run_after`), sets
/// a lease and increments `attempts`. Must run in a write transaction.
pub fn claim(
    conn: &Connection,
    kind: &str,
    owner: &str,
    lease: Duration,
    now: Timestamp,
) -> Result<Option<ClaimedJob>> {
    let lease_until = now.saturating_add(lease);
    let row = conn
        .query_row(
            "UPDATE jobs
                SET state = 'running', attempts = attempts + 1, claim_seq = claim_seq + 1, lease_owner = ?2,
                    lease_until = ?3, updated_at = ?4
              WHERE id = (SELECT id FROM jobs
                           WHERE state = 'queued' AND kind = ?1 AND run_after <= ?4
                           ORDER BY priority DESC, run_after, id
                           LIMIT 1)
             RETURNING id, kind, key, payload_json, attempts, max_attempts, claim_seq",
            params![kind, owner, lease_until, now],
            |r| {
                Ok((
                    r.get::<_, JobId>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, u32>(4)?,
                    r.get::<_, u32>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((id, kind, key, payload, attempt, max_attempts, claim_seq)) = row else {
        return Ok(None);
    };
    Ok(Some(ClaimedJob {
        id,
        kind,
        key,
        payload: serde_json::from_str(&payload)?,
        attempt,
        claim_seq,
        max_attempts,
        lease_owner: owner.to_owned(),
        lease_until,
    }))
}

/// Marks a claimed job done (or re-queues it when `rerun` was requested). Fails with
/// [`Error::LeaseLost`] when this claim does not hold an unexpired lease (expired,
/// re-claimed or finished); the caller's transaction must then roll back.
pub fn complete(conn: &Connection, job: &ClaimedJob, now: Timestamp) -> Result<()> {
    let n = conn.execute(
        "UPDATE jobs
            SET state       = CASE WHEN rerun = 1 THEN 'queued' ELSE 'done' END,
                attempts    = CASE WHEN rerun = 1 THEN 0 ELSE attempts END,
                run_after   = CASE WHEN rerun = 1 THEN max(run_after, ?4) ELSE run_after END,
                finished_at = CASE WHEN rerun = 1 THEN NULL ELSE ?4 END,
                rerun = 0, lease_owner = NULL, lease_until = NULL, error = NULL, updated_at = ?4
          WHERE id = ?1 AND state = 'running' AND lease_owner = ?2 AND claim_seq = ?3
            AND lease_until > ?4",
        params![job.id, job.lease_owner, job.claim_seq, now],
    )?;
    if n == 1 {
        Ok(())
    } else {
        Err(Error::LeaseLost)
    }
}

/// Extends the lease of a running claim to at least `until` (long jobs call this
/// periodically); a lease is never shortened. Fails with [`Error::LeaseLost`] like
/// [`complete`]. On success `job.lease_until` holds the effective expiry.
pub fn renew_lease(
    conn: &Connection,
    job: &mut ClaimedJob,
    until: Timestamp,
    now: Timestamp,
) -> Result<()> {
    let lease_until: Option<Timestamp> = conn
        .query_row(
            "UPDATE jobs SET lease_until = max(lease_until, ?4), updated_at = ?5
              WHERE id = ?1 AND state = 'running' AND lease_owner = ?2 AND claim_seq = ?3
                AND lease_until > ?5
             RETURNING lease_until",
            params![job.id, job.lease_owner, job.claim_seq, until, now],
            |r| r.get(0),
        )
        .optional()?;
    job.lease_until = lease_until.ok_or(Error::LeaseLost)?;
    Ok(())
}

/// Records a failed attempt. With `retry_at` and attempts left the job is re-queued
/// for that time; otherwise it becomes `failed`. A pending `rerun` re-queues it
/// with a fresh attempt budget. Returns the resulting state, or [`Error::LeaseLost`]
/// like [`complete`].
pub fn fail(
    conn: &Connection,
    job: &ClaimedJob,
    error: &str,
    retry_at: Option<Timestamp>,
    now: Timestamp,
) -> Result<JobState> {
    let state: Option<JobState> = conn
        .query_row(
            "UPDATE jobs
                SET state       = CASE WHEN rerun = 1 THEN 'queued'
                                       WHEN ?5 IS NOT NULL AND attempts < max_attempts THEN 'queued'
                                       ELSE 'failed' END,
                    run_after   = CASE WHEN rerun = 1 THEN max(run_after, ?6)
                                       WHEN ?5 IS NOT NULL AND attempts < max_attempts THEN ?5
                                       ELSE run_after END,
                    finished_at = CASE WHEN rerun = 1 THEN NULL
                                       WHEN ?5 IS NOT NULL AND attempts < max_attempts THEN NULL
                                       ELSE ?6 END,
                    attempts    = CASE WHEN rerun = 1 THEN 0 ELSE attempts END,
                    rerun = 0, lease_owner = NULL, lease_until = NULL, error = ?4, updated_at = ?6
              WHERE id = ?1 AND state = 'running' AND lease_owner = ?2 AND claim_seq = ?3
                AND lease_until > ?6
             RETURNING state",
            params![job.id, job.lease_owner, job.claim_seq, error, retry_at, now],
            |r| r.get(0),
        )
        .optional()?;
    state.ok_or(Error::LeaseLost)
}

/// Re-queues `running` jobs: all of them when `all` (process start: nothing can be
/// running), else only those whose lease expired. Jobs out of attempts become
/// `failed`. A pending `rerun` keeps its `run_after` (as in [`complete`]); other jobs
/// are due now. Returns the number of rows changed.
pub fn requeue_running(conn: &Connection, all: bool, now: Timestamp) -> Result<usize> {
    let n = conn.execute(
        "UPDATE jobs
            SET state       = CASE WHEN rerun = 1 OR attempts < max_attempts THEN 'queued' ELSE 'failed' END,
                error       = CASE WHEN rerun = 1 OR attempts < max_attempts THEN error
                                   ELSE 'lease expired' END,
                finished_at = CASE WHEN rerun = 1 OR attempts < max_attempts THEN NULL ELSE ?1 END,
                attempts    = CASE WHEN rerun = 1 THEN 0 ELSE attempts END,
                run_after   = CASE WHEN rerun = 1 THEN max(run_after, ?1) ELSE ?1 END,
                rerun = 0, lease_owner = NULL, lease_until = NULL, updated_at = ?1
          WHERE state = 'running' AND (?2 OR lease_until <= ?1)",
        params![now, all],
    )?;
    Ok(n)
}

/// Gives a claim back without counting the attempt (graceful shutdown): the job is
/// queued again, due now. A pending `rerun` resets the attempt budget as in
/// [`complete`]. Fails with [`Error::LeaseLost`] like [`complete`].
pub fn release(conn: &Connection, job: &ClaimedJob, now: Timestamp) -> Result<()> {
    let n = conn.execute(
        "UPDATE jobs
            SET state = 'queued',
                attempts = CASE WHEN rerun = 1 THEN 0 ELSE max(attempts - 1, 0) END,
                run_after = CASE WHEN rerun = 1 THEN max(run_after, ?4) ELSE ?4 END,
                rerun = 0, lease_owner = NULL, lease_until = NULL, updated_at = ?4
          WHERE id = ?1 AND state = 'running' AND lease_owner = ?2 AND claim_seq = ?3
            AND lease_until > ?4",
        params![job.id, job.lease_owner, job.claim_seq, now],
    )?;
    if n == 1 {
        Ok(())
    } else {
        Err(Error::LeaseLost)
    }
}

/// Claims the best due job among `kinds` — highest priority, then oldest `run_after`,
/// then lowest id, across all of them — with that kind's lease. Must run in a write
/// transaction.
pub fn claim_next(
    conn: &Connection,
    kinds: &[(&str, Duration)],
    owner: &str,
    now: Timestamp,
) -> Result<Option<ClaimedJob>> {
    use std::cmp::Reverse;
    /// Sort key: higher priority, then earlier `run_after`, then lower id wins.
    type Rank = (i32, Reverse<Timestamp>, Reverse<JobId>);
    let mut best: Option<(Rank, usize)> = None;
    // Cheap per-kind check through `jobs_due`: the ordered scan below, which walks by
    // priority first, runs only for kinds that have a due job and then stops at once.
    let mut earliest = conn
        .prepare_cached("SELECT min(run_after) FROM jobs WHERE state = 'queued' AND kind = ?1")?;
    let mut stmt = conn.prepare_cached(
        "SELECT priority, run_after, id FROM jobs
          WHERE state = 'queued' AND kind = ?1 AND run_after <= ?2
          ORDER BY priority DESC, run_after, id
          LIMIT 1",
    )?;
    for (i, (kind, _)) in kinds.iter().enumerate() {
        let due: Option<Timestamp> = earliest.query_row([kind], |r| r.get(0))?;
        if due.is_none_or(|at| at > now) {
            continue;
        }
        let row = stmt
            .query_row(params![kind, now], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, Timestamp>(1)?,
                    r.get::<_, JobId>(2)?,
                ))
            })
            .optional()?;
        if let Some((p, at, id)) = row {
            let rank = (p, Reverse(at), Reverse(id));
            if best.as_ref().is_none_or(|(b, _)| rank > *b) {
                best = Some((rank, i));
            }
        }
    }
    let Some((_, i)) = best else {
        return Ok(None);
    };
    let (kind, lease) = kinds[i];
    // `claim` selects the same row: same filter and order within one transaction.
    claim(conn, kind, owner, lease, now)
}

/// The earliest `run_after` of a queued job among `kinds` (`None`: nothing queued).
pub fn next_due(conn: &Connection, kinds: &[&str]) -> Result<Option<Timestamp>> {
    let mut stmt = conn
        .prepare_cached("SELECT min(run_after) FROM jobs WHERE state = 'queued' AND kind = ?1")?;
    let mut earliest: Option<Timestamp> = None;
    for kind in kinds {
        let at: Option<Timestamp> = stmt.query_row([kind], |r| r.get(0))?;
        earliest = match (earliest, at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }
    Ok(earliest)
}

/// Job counts per kind (`queued`, `running`, `failed`, `done`), ordered by kind —
/// the `/admin/jobs` summary and part of [`crate::stats::DbStats`].
pub fn job_counts(conn: &Connection) -> Result<Vec<JobKindSummary>> {
    let mut stmt = conn.prepare_cached(
        "SELECT kind, state, count(*) FROM jobs GROUP BY kind, state ORDER BY kind",
    )?;
    let mut rows = stmt.query([])?;
    let mut out: Vec<JobKindSummary> = Vec::new();
    while let Some(r) = rows.next()? {
        let kind: String = r.get(0)?;
        let state: JobState = r.get(1)?;
        let n = u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
        if out.last().is_none_or(|s| s.kind != kind) {
            out.push(JobKindSummary {
                kind,
                queued: 0,
                running: 0,
                failed: 0,
                done: 0,
            });
        }
        if let Some(s) = out.last_mut() {
            match state {
                JobState::Queued => s.queued += n,
                JobState::Running => s.running += n,
                JobState::Failed => s.failed += n,
                JobState::Done => s.done += n,
                JobState::Cancelled => {}
            }
        }
    }
    Ok(out)
}

/// Current state of a job.
pub fn job_state(conn: &Connection, kind: &str, key: &str) -> Result<Option<JobState>> {
    Ok(conn
        .query_row(
            "SELECT state FROM jobs WHERE kind = ?1 AND key = ?2",
            params![kind, key],
            |r| r.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;
    use crate::{CORE_MIGRATIONS, migrate};

    fn conn() -> Connection {
        let mut c = Connection::open_in_memory().unwrap();
        migrate(&mut c, &[CORE_MIGRATIONS], Timestamp::from_unix_secs(1)).unwrap();
        c
    }

    fn t(s: i64) -> Timestamp {
        Timestamp::from_unix_secs(s)
    }

    struct Thumbs;

    #[derive(Serialize, Deserialize)]
    struct ThumbPayload {
        media: i64,
    }

    impl JobHandler for Thumbs {
        const KIND: &'static str = "test_thumbs";
        type Payload = ThumbPayload;

        async fn run(&self, _ctx: JobContext, payload: ThumbPayload) -> Result<(), JobError> {
            if payload.media < 0 {
                return Err(JobError::Fatal("negative".into()));
            }
            Ok(())
        }
    }

    const LEASE: Duration = Duration::from_secs(60);

    #[test]
    fn claim_priority_and_complete() {
        let c = conn();
        let low = NewJob::new::<Thumbs>("media:1", &ThumbPayload { media: 1 })
            .unwrap()
            .with_priority(priority::BACKFILL);
        let high = NewJob::new::<Thumbs>("media:2", &ThumbPayload { media: 2 })
            .unwrap()
            .with_priority(priority::INTERACTIVE);
        let later = NewJob::new::<Thumbs>("media:3", &ThumbPayload { media: 3 })
            .unwrap()
            .with_run_after(t(1000));
        enqueue(&c, &low, t(10)).unwrap();
        enqueue(&c, &high, t(11)).unwrap();
        enqueue(&c, &later, t(12)).unwrap();

        let j = claim(&c, Thumbs::KIND, "w1", LEASE, t(20))
            .unwrap()
            .unwrap();
        assert_eq!(j.key, "media:2");
        assert_eq!(j.attempt, 1);
        assert_eq!(j.payload, serde_json::json!({"media": 2}));
        let j2 = claim(&c, Thumbs::KIND, "w1", LEASE, t(20))
            .unwrap()
            .unwrap();
        assert_eq!(j2.key, "media:1");
        assert!(
            claim(&c, Thumbs::KIND, "w1", LEASE, t(20))
                .unwrap()
                .is_none(),
            "media:3 not due"
        );
        assert!(claim(&c, "other", "w1", LEASE, t(2000)).unwrap().is_none());

        complete(&c, &j, t(21)).unwrap();
        assert_eq!(
            job_state(&c, Thumbs::KIND, "media:2").unwrap(),
            Some(JobState::Done)
        );
        assert!(matches!(complete(&c, &j, t(22)), Err(Error::LeaseLost)));
    }

    #[test]
    fn enqueue_is_idempotent_and_rearms() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("media:1", &ThumbPayload { media: 1 }).unwrap();
        let id = enqueue(&c, &job, t(1)).unwrap();
        assert_eq!(enqueue(&c, &job, t(2)).unwrap(), id);
        let count: i64 = c
            .query_row("SELECT count(*) FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);

        let claimed = claim(&c, Thumbs::KIND, "w", LEASE, t(3)).unwrap().unwrap();
        // Re-enqueued while running: runs again after this attempt.
        enqueue(&c, &job, t(4)).unwrap();
        assert_eq!(
            job_state(&c, Thumbs::KIND, "media:1").unwrap(),
            Some(JobState::Running)
        );
        complete(&c, &claimed, t(5)).unwrap();
        assert_eq!(
            job_state(&c, Thumbs::KIND, "media:1").unwrap(),
            Some(JobState::Queued)
        );
        let again = claim(&c, Thumbs::KIND, "w", LEASE, t(6)).unwrap().unwrap();
        assert_eq!(again.attempt, 1);
        complete(&c, &again, t(7)).unwrap();
        // Re-enqueued after done: queued again with a fresh budget.
        assert_eq!(enqueue(&c, &job, t(8)).unwrap(), id);
        assert_eq!(
            job_state(&c, Thumbs::KIND, "media:1").unwrap(),
            Some(JobState::Queued)
        );
    }

    #[test]
    fn retries_then_fails() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 })
            .unwrap()
            .with_max_attempts(2);
        enqueue(&c, &job, t(1)).unwrap();
        let a1 = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        assert_eq!(
            fail(&c, &a1, "boom", Some(t(100)), t(3)).unwrap(),
            JobState::Queued
        );
        assert!(
            claim(&c, Thumbs::KIND, "w", LEASE, t(50))
                .unwrap()
                .is_none()
        );
        let a2 = claim(&c, Thumbs::KIND, "w", LEASE, t(100))
            .unwrap()
            .unwrap();
        assert_eq!(a2.attempt, 2);
        assert_eq!(
            fail(&c, &a2, "boom", Some(t(200)), t(101)).unwrap(),
            JobState::Failed
        );
        let err: Option<String> = c
            .query_row("SELECT error FROM jobs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(err.as_deref(), Some("boom"));
    }

    #[test]
    fn expired_leases_are_requeued() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let a1 = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        assert_eq!(requeue_running(&c, false, t(10)).unwrap(), 0);
        assert_eq!(requeue_running(&c, false, t(2 + 60)).unwrap(), 1);
        assert!(matches!(complete(&c, &a1, t(63)), Err(Error::LeaseLost)));
        let a2 = claim(&c, Thumbs::KIND, "w2", LEASE, t(64))
            .unwrap()
            .unwrap();
        assert_eq!(a2.attempt, 2);
        assert_eq!(requeue_running(&c, true, t(65)).unwrap(), 1);
    }

    #[test]
    fn expired_lease_cannot_complete_or_fail() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let a = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        assert!(matches!(complete(&c, &a, t(2 + 60)), Err(Error::LeaseLost)));
        assert!(matches!(
            fail(&c, &a, "x", None, t(2 + 61)),
            Err(Error::LeaseLost)
        ));
        complete(&c, &a, t(2 + 59)).unwrap();
    }

    #[test]
    fn renewed_lease_survives_its_original_expiry() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let mut a = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        renew_lease(&c, &mut a, t(200), t(50)).unwrap();
        let mut stale = a.clone();
        renew_lease(&c, &mut stale, t(10), t(51)).unwrap();
        assert_eq!(stale.lease_until, t(200), "a lease is never shortened");
        assert_eq!(requeue_running(&c, false, t(100)).unwrap(), 0);
        complete(&c, &a, t(150)).unwrap();
        assert!(matches!(
            renew_lease(&c, &mut a, t(300), t(151)),
            Err(Error::LeaseLost)
        ));
    }

    #[test]
    fn stale_claim_cannot_complete_a_newer_claim() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let a = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        enqueue(&c, &job, t(3)).unwrap(); // rerun requested
        requeue_running(&c, false, t(2 + 60)).unwrap(); // lease expired, attempts reset
        let b = claim(&c, Thumbs::KIND, "w", LEASE, t(63)).unwrap().unwrap();
        assert_eq!(b.attempt, a.attempt, "same owner and attempt number");
        assert!(matches!(complete(&c, &a, t(64)), Err(Error::LeaseLost)));
        complete(&c, &b, t(65)).unwrap();
    }

    #[test]
    fn repeated_reenqueue_while_running_keeps_the_earliest_rerun() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let a = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        enqueue(&c, &job.clone().with_run_after(t(300)), t(3)).unwrap();
        enqueue(&c, &job.clone().with_run_after(t(900)), t(4)).unwrap();
        complete(&c, &a, t(5)).unwrap();
        assert!(
            claim(&c, Thumbs::KIND, "w", LEASE, t(299))
                .unwrap()
                .is_none()
        );
        assert!(
            claim(&c, Thumbs::KIND, "w", LEASE, t(300))
                .unwrap()
                .is_some(),
            "the later re-enqueue did not postpone the first one"
        );
    }

    #[test]
    fn delayed_reenqueue_while_running_keeps_its_delay() {
        let c = conn();
        let job = NewJob::new::<Thumbs>("k", &ThumbPayload { media: 1 }).unwrap();
        enqueue(&c, &job, t(1)).unwrap();
        let a = claim(&c, Thumbs::KIND, "w", LEASE, t(2)).unwrap().unwrap();
        enqueue(&c, &job.clone().with_run_after(t(500)), t(3)).unwrap();
        complete(&c, &a, t(4)).unwrap();
        assert!(
            claim(&c, Thumbs::KIND, "w", LEASE, t(100))
                .unwrap()
                .is_none()
        );
        assert!(
            claim(&c, Thumbs::KIND, "w", LEASE, t(500))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let base = Duration::from_secs(30);
        let max = Duration::from_secs(600);
        assert_eq!(backoff(1, base, max), base);
        assert_eq!(backoff(3, base, max), Duration::from_secs(120));
        assert_eq!(backoff(40, base, max), max);
    }

    #[tokio::test]
    async fn engine_dispatches_by_kind() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(
            &crate::DbOptions::new(dir.path().join("g.db")),
            &[CORE_MIGRATIONS],
            t(1),
        )
        .unwrap();
        let clock: Clock = Arc::new(|| Timestamp::from_unix_secs(5));
        let mut engine = JobEngine::new(db, "test", clock);
        engine.register(Thumbs, KindConfig::default());
        assert_eq!(engine.kinds().collect::<Vec<_>>(), vec![Thumbs::KIND]);
        let job = |kind: &str, payload| ClaimedJob {
            id: JobId(1),
            kind: kind.into(),
            key: "k".into(),
            payload,
            attempt: 1,
            claim_seq: 1,
            max_attempts: 1,
            lease_owner: "test".into(),
            lease_until: t(100),
        };
        engine
            .dispatch(job(Thumbs::KIND, serde_json::json!({"media": 1})))
            .await
            .unwrap();
        assert!(matches!(
            engine
                .dispatch(job(Thumbs::KIND, serde_json::json!({"media": -1})))
                .await,
            Err(JobError::Fatal(_))
        ));
        assert!(matches!(
            engine
                .dispatch(job(Thumbs::KIND, serde_json::json!({"bogus": true})))
                .await,
            Err(JobError::Fatal(_))
        ));
        assert!(matches!(
            engine.dispatch(job("unknown", serde_json::json!({}))).await,
            Err(JobError::Fatal(_))
        ));
    }
}
