//! The reader pool: a fixed set of threads, each owning a `query_only` connection,
//! pulling read jobs from a shared queue.
//!
//! * The queue is bounded. A caller waits (asynchronously, FIFO) for one of
//!   `threads` permits; holding one means a reader thread is free for its read, and
//!   the permit is released on the reader thread when the read has finished or been
//!   skipped. At most `queue` callers may wait at once — beyond that, or after
//!   `queue_timeout` without a permit, the read fails with [`Error::Overloaded`]
//!   instead of queueing without limit. A caller that goes away while waiting leaves
//!   the queue at once.
//! * A job whose caller went away is skipped, or interrupted through the SQLite
//!   progress handler if it is already running.
//! * Every read has a deadline (`read_timeout`): a statement still running past it is
//!   interrupted and the read fails with [`Error::ReadTimeout`], so one slow query
//!   cannot hold a reader thread indefinitely and starve the pool. The deadline and
//!   the caller's cancellation are checked both by the progress handler (while SQL
//!   runs) and by the busy handler (while waiting for a lock, up to `busy_timeout`).
//!   Time spent in the caller's own Rust code inside the closure is not interruptible.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::{Error, Result};

/// VM instructions between progress-handler checks.
const PROGRESS_OPS: i32 = 1000;

type ReadFn = Box<dyn FnOnce(&mut Connection, &AtomicBool) + Send>;

struct ReadJob {
    cancelled: Arc<AtomicBool>,
    /// Time limit, counted from when the job starts running.
    timeout: Duration,
    /// Runs the read; the flag tells whether the deadline interrupted it.
    run: ReadFn,
    /// Thread permit, released when the job is dropped (run or skipped).
    _permit: OwnedSemaphorePermit,
}

/// Settings of the pool.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ReaderConfig {
    /// Callers that may wait for a free reader at once.
    pub(crate) queue: usize,
    /// How long a caller waits for a free reader.
    pub(crate) queue_timeout: Duration,
    /// Deadline of one read, from when it starts running.
    pub(crate) read_timeout: Duration,
    /// Longest wait for a lock held by another connection (as `busy_timeout`).
    pub(crate) busy_timeout: Duration,
}

#[derive(Debug, Default)]
pub(crate) struct ReaderMetrics {
    pub(crate) completed: AtomicU64,
    pub(crate) rejected: AtomicU64,
    pub(crate) timed_out: AtomicU64,
    pub(crate) interrupted: AtomicU64,
}

pub(crate) struct ReaderPool {
    tx: crossbeam_channel::Sender<ReadJob>,
    /// One permit per reader thread.
    permits: Arc<Semaphore>,
    /// Callers currently waiting for a permit.
    waiting: AtomicUsize,
    config: ReaderConfig,
    threads: usize,
    metrics: Arc<ReaderMetrics>,
}

/// Decrements the waiter count when dropped (also when the caller goes away).
struct Waiting<'a>(&'a AtomicUsize);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Sets the cancellation flag when the caller's future is dropped before completion.
struct CancelOnDrop(Option<Arc<AtomicBool>>);

impl CancelOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if let Some(flag) = self.0.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl ReaderPool {
    /// Starts one thread per connection. Threads exit when the pool is dropped.
    pub(crate) fn spawn(conns: Vec<Connection>, config: ReaderConfig) -> Result<ReaderPool> {
        let (tx, rx) = crossbeam_channel::unbounded::<ReadJob>();
        let metrics = Arc::new(ReaderMetrics::default());
        let threads = conns.len();
        for (i, mut conn) in conns.into_iter().enumerate() {
            let rx = rx.clone();
            let metrics = metrics.clone();
            std::thread::Builder::new()
                .name(format!("gallery-db-reader-{i}"))
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        run_job(&mut conn, job, &metrics, config.busy_timeout);
                    }
                })?;
        }
        let queue = config.queue.max(1);
        Ok(ReaderPool {
            tx,
            permits: Arc::new(Semaphore::new(threads.max(1))),
            waiting: AtomicUsize::new(0),
            config: ReaderConfig { queue, ..config },
            threads,
            metrics,
        })
    }

    pub(crate) async fn execute<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let permit = match self.permits.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::Closed) => return Err(E::from(Error::Closed)),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                if self.waiting.fetch_add(1, Ordering::AcqRel) >= self.config.queue {
                    self.waiting.fetch_sub(1, Ordering::AcqRel);
                    self.metrics.rejected.fetch_add(1, Ordering::Relaxed);
                    return Err(E::from(Error::Overloaded("reader")));
                }
                let _waiting = Waiting(&self.waiting);
                match tokio::time::timeout(
                    self.config.queue_timeout,
                    self.permits.clone().acquire_owned(),
                )
                .await
                {
                    Ok(Ok(permit)) => permit,
                    Ok(Err(_closed)) => return Err(E::from(Error::Closed)),
                    Err(_elapsed) => {
                        self.metrics.rejected.fetch_add(1, Ordering::Relaxed);
                        return Err(E::from(Error::Overloaded("reader")));
                    }
                }
            }
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = CancelOnDrop(Some(cancelled.clone()));
        let (otx, orx) = oneshot::channel();
        let job = ReadJob {
            cancelled,
            timeout: self.config.read_timeout,
            run: Box::new(move |conn: &mut Connection, deadline_hit: &AtomicBool| {
                let _ = otx.send(run_read(conn, deadline_hit, f));
            }),
            _permit: permit,
        };
        self.tx.send(job).map_err(|_| E::from(Error::Closed))?;
        let result = orx.await.map_err(|_| E::from(Error::Panicked));
        guard.disarm();
        result?
    }

    /// Reads running or handed to a thread.
    pub(crate) fn busy(&self) -> usize {
        self.threads
            .saturating_sub(self.permits.available_permits())
    }

    /// Callers waiting for a free reader.
    pub(crate) fn waiting(&self) -> usize {
        self.waiting.load(Ordering::Acquire)
    }

    pub(crate) fn queue_capacity(&self) -> usize {
        self.config.queue
    }

    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    pub(crate) fn metrics(&self) -> &ReaderMetrics {
        &self.metrics
    }
}

/// Sleeps between busy-handler retries (as SQLite's default handler), in ms.
const BUSY_DELAYS_MS: [u64; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];

fn run_job(conn: &mut Connection, job: ReadJob, metrics: &ReaderMetrics, busy_timeout: Duration) {
    if job.cancelled.load(Ordering::Relaxed) {
        return;
    }
    // `None`: a timeout too large to represent means no deadline.
    let deadline = Instant::now().checked_add(job.timeout);
    let deadline_hit = Arc::new(AtomicBool::new(false));
    let flag = job.cancelled.clone();
    let hit = deadline_hit.clone();
    if let Err(e) = conn.progress_handler(
        PROGRESS_OPS,
        Some(move || {
            if flag.load(Ordering::Relaxed) {
                return true;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                hit.store(true, Ordering::Relaxed);
                return true;
            }
            false
        }),
    ) {
        tracing::error!(error = %e, "cannot install progress handler");
    }
    let flag = job.cancelled.clone();
    let hit = deadline_hit.clone();
    let mut waiting_since = Instant::now();
    if let Err(e) = conn.busy_handler(Some(move |count: i32| {
        let now = Instant::now();
        if count == 0 {
            waiting_since = now;
        }
        if flag.load(Ordering::Relaxed) {
            return false;
        }
        if deadline.is_some_and(|d| now >= d) {
            hit.store(true, Ordering::Relaxed);
            return false;
        }
        let waited = now.duration_since(waiting_since);
        if waited >= busy_timeout {
            return false;
        }
        let step = usize::try_from(count)
            .unwrap_or(0)
            .min(BUSY_DELAYS_MS.len() - 1);
        let mut pause = Duration::from_millis(BUSY_DELAYS_MS[step]).min(busy_timeout - waited);
        if let Some(d) = deadline {
            pause = pause.min(d.saturating_duration_since(now));
        }
        std::thread::sleep(pause);
        true
    })) {
        tracing::error!(error = %e, "cannot install busy handler");
    }
    let run = job.run;
    if catch_unwind(AssertUnwindSafe(|| run(conn, &deadline_hit))).is_err() {
        tracing::error!("database read command panicked");
        if !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
    }
    let _ = conn.progress_handler(0, None::<fn() -> bool>);
    // Replaces the per-read busy handler with the plain timeout.
    if let Err(e) = conn.busy_timeout(busy_timeout) {
        tracing::error!(error = %e, "cannot reset busy timeout");
    }
    if deadline_hit.load(Ordering::Relaxed) {
        metrics.timed_out.fetch_add(1, Ordering::Relaxed);
    } else if job.cancelled.load(Ordering::Relaxed) {
        metrics.interrupted.fetch_add(1, Ordering::Relaxed);
    } else {
        metrics.completed.fetch_add(1, Ordering::Relaxed);
    }
}

fn run_read<T, E, F>(conn: &mut Connection, deadline_hit: &AtomicBool, f: F) -> Result<T, E>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, E>,
    E: From<Error>,
{
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|e| E::from(Error::from(e)))?;
    let value = f(&tx);
    // Ending a read-only transaction cannot lose data; a failure here is reported.
    tx.rollback().map_err(|e| E::from(Error::from(e)))?;
    match value {
        Err(_) if deadline_hit.load(Ordering::Relaxed) => Err(E::from(Error::ReadTimeout)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(path: &std::path::Path, read_timeout: Duration) -> ReaderPool {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA query_only = ON").unwrap();
        ReaderPool::spawn(
            vec![conn],
            ReaderConfig {
                queue: 4,
                queue_timeout: Duration::from_secs(1),
                read_timeout,
                busy_timeout: Duration::from_secs(10),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn deadline_applies_while_waiting_for_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollback.db");
        // Rollback-journal mode: an exclusive writer blocks readers.
        let mut writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1);")
            .unwrap();
        let pool = pool(&path, Duration::from_millis(300));
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Exclusive)
            .unwrap();
        tx.execute("INSERT INTO t VALUES (2)", []).unwrap();

        let started = Instant::now();
        let r = pool
            .execute(|tx| -> Result<i64> {
                Ok(tx.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?)
            })
            .await;
        assert!(matches!(r, Err(Error::ReadTimeout)), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(pool.metrics().timed_out.load(Ordering::Relaxed), 1);

        tx.rollback().unwrap();
        let n = pool
            .execute(|tx| -> Result<i64> {
                Ok(tx.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?)
            })
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
