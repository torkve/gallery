//! The writer actor: one thread owns the read-write connection and executes commands
//! received over a bounded channel, each in its own `BEGIN IMMEDIATE` transaction.
//!
//! WAL maintenance also runs here: a ticker thread periodically asks the writer to
//! checkpoint, and the writer does so (`wal_checkpoint(TRUNCATE)`) only when its queue
//! is empty and something was written since the last successful checkpoint. The
//! checkpoint waits for readers on old snapshots only briefly
//! ([`CHECKPOINT_BUSY_TIMEOUT`]) so it never stalls writes for a full busy timeout;
//! a checkpoint that could not finish is retried on the next tick.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tokio::sync::{mpsc, oneshot};

use crate::{CheckpointResult, Error, Result};

/// How long a checkpoint waits for readers on an old snapshot.
const CHECKPOINT_BUSY_TIMEOUT: Duration = Duration::from_millis(100);

type Command = Box<dyn FnOnce(&mut Connection) + Send>;

enum Msg {
    /// A command; `Instant` is when it was queued.
    Run(Command, Instant),
    /// Periodic maintenance (idle checkpoint).
    Tick,
    /// Explicit checkpoint request.
    Checkpoint(oneshot::Sender<Result<CheckpointResult>>),
}

/// Settings of the writer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WriterConfig {
    pub(crate) queue: usize,
    pub(crate) busy_timeout: Duration,
    /// Idle checkpoint period; zero disables it.
    pub(crate) checkpoint_interval: Duration,
}

/// Counters updated by the writer thread (single writer: plain load/store suffices).
#[derive(Debug)]
pub(crate) struct WriterMetrics {
    /// Reference point of `last_checkpoint_ms`.
    pub(crate) started: Instant,
    pub(crate) commands: AtomicU64,
    pub(crate) last_exec_us: AtomicU64,
    pub(crate) ewma_exec_us: AtomicU64,
    pub(crate) max_exec_us: AtomicU64,
    pub(crate) ewma_wait_us: AtomicU64,
    pub(crate) checkpoints: AtomicU64,
    pub(crate) checkpoints_busy: AtomicU64,
    /// Milliseconds after `started` of the last complete checkpoint (-1 = none yet).
    pub(crate) last_checkpoint_ms: AtomicI64,
}

impl Default for WriterMetrics {
    fn default() -> Self {
        WriterMetrics {
            started: Instant::now(),
            commands: AtomicU64::new(0),
            last_exec_us: AtomicU64::new(0),
            ewma_exec_us: AtomicU64::new(0),
            max_exec_us: AtomicU64::new(0),
            ewma_wait_us: AtomicU64::new(0),
            checkpoints: AtomicU64::new(0),
            checkpoints_busy: AtomicU64::new(0),
            last_checkpoint_ms: AtomicI64::new(-1),
        }
    }
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

/// Exponentially weighted moving average with weight 1/8 for the new sample.
fn ewma(old: u64, sample: u64) -> u64 {
    if old == 0 {
        sample
    } else {
        old - old / 8 + sample / 8
    }
}

impl WriterMetrics {
    fn record(&self, wait: Duration, exec: Duration) {
        let exec = micros(exec);
        let wait = micros(wait);
        self.commands.fetch_add(1, Ordering::Relaxed);
        self.last_exec_us.store(exec, Ordering::Relaxed);
        self.max_exec_us.fetch_max(exec, Ordering::Relaxed);
        let e = self.ewma_exec_us.load(Ordering::Relaxed);
        self.ewma_exec_us.store(ewma(e, exec), Ordering::Relaxed);
        let w = self.ewma_wait_us.load(Ordering::Relaxed);
        self.ewma_wait_us.store(ewma(w, wait), Ordering::Relaxed);
    }
}

pub(crate) struct Writer {
    tx: mpsc::Sender<Msg>,
    queue: usize,
    metrics: Arc<WriterMetrics>,
    /// Dropping this stops the ticker thread.
    _stop_ticker: Option<crossbeam_channel::Sender<()>>,
}

struct WriterThread {
    conn: Connection,
    config: WriterConfig,
    metrics: Arc<WriterMetrics>,
    /// Something was written since the last complete checkpoint.
    dirty: bool,
}

impl Writer {
    /// Starts the writer thread (and the checkpoint ticker). They exit when every
    /// handle is dropped.
    pub(crate) fn spawn(conn: Connection, config: WriterConfig) -> Result<Writer> {
        let queue = config.queue.max(1);
        let (tx, mut rx) = mpsc::channel::<Msg>(queue);
        let metrics = Arc::new(WriterMetrics::default());
        let mut state = WriterThread {
            conn,
            config,
            metrics: metrics.clone(),
            dirty: true,
        };
        std::thread::Builder::new()
            .name("gallery-db-writer".into())
            .spawn(move || {
                while let Some(msg) = rx.blocking_recv() {
                    match msg {
                        Msg::Run(cmd, queued) => state.run(cmd, queued),
                        Msg::Tick => {
                            if rx.is_empty() && state.dirty {
                                let _ = state.checkpoint();
                            }
                        }
                        Msg::Checkpoint(reply) => {
                            let _ = reply.send(state.checkpoint());
                        }
                    }
                }
            })?;
        let stop_ticker = if config.checkpoint_interval.is_zero() {
            None
        } else {
            let (stop_tx, stop_rx) = crossbeam_channel::bounded::<()>(0);
            let weak = tx.downgrade();
            let interval = config.checkpoint_interval;
            std::thread::Builder::new()
                .name("gallery-db-ticker".into())
                .spawn(move || {
                    while let Err(crossbeam_channel::RecvTimeoutError::Timeout) =
                        stop_rx.recv_timeout(interval)
                    {
                        let Some(tx) = weak.upgrade() else { break };
                        // A full queue means the writer is busy: skip this tick.
                        if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Msg::Tick) {
                            break;
                        }
                    }
                })?;
            Some(stop_tx)
        };
        Ok(Writer {
            tx,
            queue,
            metrics,
            _stop_ticker: stop_ticker,
        })
    }

    fn command<T, E, F>(f: F) -> (Msg, oneshot::Receiver<Result<T, E>>)
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let (otx, orx) = oneshot::channel();
        let cmd: Command = Box::new(move |conn: &mut Connection| {
            let _ = otx.send(run_in_transaction(conn, f));
        });
        (Msg::Run(cmd, Instant::now()), orx)
    }

    pub(crate) async fn execute<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let (msg, orx) = Self::command(f);
        self.tx
            .send(msg)
            .await
            .map_err(|_| E::from(Error::Closed))?;
        orx.await.map_err(|_| E::from(Error::Panicked))?
    }

    pub(crate) fn execute_blocking<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let (msg, orx) = Self::command(f);
        self.tx
            .blocking_send(msg)
            .map_err(|_| E::from(Error::Closed))?;
        orx.blocking_recv().map_err(|_| E::from(Error::Panicked))?
    }

    /// Runs `wal_checkpoint(TRUNCATE)` now (outside any transaction), queued behind
    /// the commands already submitted.
    pub(crate) async fn checkpoint(&self) -> Result<CheckpointResult> {
        let (otx, orx) = oneshot::channel();
        self.tx
            .send(Msg::Checkpoint(otx))
            .await
            .map_err(|_| Error::Closed)?;
        orx.await.map_err(|_| Error::Panicked)?
    }

    pub(crate) fn queue_depth(&self) -> usize {
        self.queue.saturating_sub(self.tx.capacity())
    }

    pub(crate) fn queue_capacity(&self) -> usize {
        self.queue
    }

    pub(crate) fn metrics(&self) -> &WriterMetrics {
        &self.metrics
    }
}

impl WriterThread {
    fn run(&mut self, cmd: Command, queued: Instant) {
        let started = Instant::now();
        if catch_unwind(AssertUnwindSafe(|| cmd(&mut self.conn))).is_err() {
            tracing::error!("database write command panicked; transaction rolled back");
            if !self.conn.is_autocommit() {
                let _ = self.conn.execute_batch("ROLLBACK");
            }
        }
        self.dirty = true;
        self.metrics
            .record(started.duration_since(queued), started.elapsed());
    }

    /// Checkpoint with a short busy timeout; updates `dirty` and the metrics.
    fn checkpoint(&mut self) -> Result<CheckpointResult> {
        let result = self.checkpoint_inner();
        match &result {
            Ok(r) if !r.busy => {
                self.dirty = false;
                self.metrics.checkpoints.fetch_add(1, Ordering::Relaxed);
                let since = self.metrics.started.elapsed().as_millis();
                self.metrics
                    .last_checkpoint_ms
                    .store(i64::try_from(since).unwrap_or(i64::MAX), Ordering::Relaxed);
            }
            Ok(r) => {
                self.metrics
                    .checkpoints_busy
                    .fetch_add(1, Ordering::Relaxed);
                tracing::debug!(
                    log = r.log_frames,
                    checkpointed = r.checkpointed_frames,
                    "WAL checkpoint incomplete: readers on an old snapshot"
                );
            }
            Err(e) => tracing::warn!(error = %e, "WAL checkpoint failed"),
        }
        result
    }

    fn checkpoint_inner(&mut self) -> Result<CheckpointResult> {
        self.conn.busy_timeout(CHECKPOINT_BUSY_TIMEOUT)?;
        let result = checkpoint_truncate(&self.conn);
        // Restore before reporting, whatever the checkpoint returned.
        self.conn.busy_timeout(self.config.busy_timeout)?;
        result
    }
}

/// `PRAGMA wal_checkpoint(TRUNCATE)` on `conn` with its current busy timeout.
fn checkpoint_truncate(conn: &Connection) -> Result<CheckpointResult> {
    let (busy, log, done): (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
    Ok(CheckpointResult {
        busy: busy != 0,
        log_frames: log,
        checkpointed_frames: done,
    })
}

fn run_in_transaction<T, E, F>(conn: &mut Connection, f: F) -> Result<T, E>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, E>,
    E: From<Error>,
{
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| E::from(Error::from(e)))?;
    let value = f(&tx)?;
    tx.commit().map_err(|e| E::from(Error::from(e)))?;
    Ok(value)
}
