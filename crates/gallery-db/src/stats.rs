//! The observability snapshot ([`Db::stats`]) behind `/admin/status`.

use std::path::Path;
use std::sync::atomic::Ordering;

use serde::Serialize;

use gallery_types::api::admin::JobKindSummary;

use crate::backup::{BackupInfo, last_backup};
use crate::jobs::job_counts;
use crate::{Db, Result};

/// Everything the database layer can tell about its health. Plain data: the server
/// serialises it or maps fields into `ServerStatus`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DbStats {
    /// Size of `gallery.db` (bytes).
    pub db_size_bytes: u64,
    /// Size of `gallery.db-wal` (bytes; 0 when absent).
    pub wal_size_bytes: u64,
    /// Writer actor.
    pub writer: WriterStats,
    /// Reader pool.
    pub readers: ReaderStats,
    /// Job counts per kind.
    pub jobs: Vec<JobKindSummary>,
    /// Queued jobs of all kinds.
    pub jobs_queued: u64,
    /// The last successful backup.
    pub last_backup: Option<BackupInfo>,
}

/// Writer and reader counters, without touching the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolStats {
    /// Writer actor.
    pub writer: WriterStats,
    /// Reader pool.
    pub readers: ReaderStats,
}

/// Writer queue and latency.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WriterStats {
    /// Commands waiting in the writer queue.
    pub queue_depth: usize,
    /// Capacity of the writer queue.
    pub queue_capacity: usize,
    /// Commands executed since start.
    pub commands: u64,
    /// Execution time of the last command (µs).
    pub last_exec_us: u64,
    /// Moving average of execution time (µs).
    pub avg_exec_us: u64,
    /// Longest execution since start (µs).
    pub max_exec_us: u64,
    /// Moving average of the time a command waited in the queue (µs).
    pub avg_queue_wait_us: u64,
    /// Completed WAL checkpoints (`TRUNCATE`).
    pub checkpoints: u64,
    /// Checkpoints that could not finish because of readers on old snapshots.
    pub checkpoints_busy: u64,
    /// Milliseconds since the last completed checkpoint (`None`: none yet).
    pub last_checkpoint_age_ms: Option<u64>,
}

/// Reader pool load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReaderStats {
    /// Reader threads.
    pub threads: usize,
    /// Reads running (or handed to a thread).
    pub busy: usize,
    /// Callers waiting for a free reader.
    pub waiting: usize,
    /// Most callers allowed to wait.
    pub queue_capacity: usize,
    /// Reads completed since start.
    pub completed: u64,
    /// Reads refused with `Overloaded`.
    pub rejected: u64,
    /// Reads interrupted by the read deadline.
    pub timed_out: u64,
    /// Reads interrupted because the caller went away.
    pub interrupted: u64,
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

impl Db {
    /// Collects [`DbStats`]. Job counts and the last backup are read through the
    /// reader pool; everything else comes from counters and file sizes.
    pub async fn stats(&self) -> Result<DbStats> {
        let (jobs, last_backup) = self
            .read(|tx| Ok::<_, crate::Error>((job_counts(tx)?, last_backup(tx)?)))
            .await?;
        let PoolStats { writer, readers } = self.pool_stats();
        let mut wal = self.path().as_os_str().to_owned();
        wal.push("-wal");
        Ok(DbStats {
            db_size_bytes: file_size(self.path()),
            wal_size_bytes: file_size(Path::new(&wal)),
            writer,
            readers,
            jobs_queued: jobs.iter().map(|k| k.queued).sum(),
            jobs,
            last_backup,
        })
    }

    /// Writer and reader counters only (no database access; never blocks).
    pub fn pool_stats(&self) -> PoolStats {
        let w = self.inner.writer.metrics();
        let r = self.inner.readers.metrics();
        let last_checkpoint = w.last_checkpoint_ms.load(Ordering::Relaxed);
        let age_ms = u64::try_from(w.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        PoolStats {
            writer: WriterStats {
                queue_depth: self.inner.writer.queue_depth(),
                queue_capacity: self.inner.writer.queue_capacity(),
                commands: w.commands.load(Ordering::Relaxed),
                last_exec_us: w.last_exec_us.load(Ordering::Relaxed),
                avg_exec_us: w.ewma_exec_us.load(Ordering::Relaxed),
                max_exec_us: w.max_exec_us.load(Ordering::Relaxed),
                avg_queue_wait_us: w.ewma_wait_us.load(Ordering::Relaxed),
                checkpoints: w.checkpoints.load(Ordering::Relaxed),
                checkpoints_busy: w.checkpoints_busy.load(Ordering::Relaxed),
                last_checkpoint_age_ms: u64::try_from(last_checkpoint)
                    .ok()
                    .map(|at| age_ms.saturating_sub(at)),
            },
            readers: ReaderStats {
                threads: self.inner.readers.threads(),
                busy: self.inner.readers.busy(),
                waiting: self.inner.readers.waiting(),
                queue_capacity: self.inner.readers.queue_capacity(),
                completed: r.completed.load(Ordering::Relaxed),
                rejected: r.rejected.load(Ordering::Relaxed),
                timed_out: r.timed_out.load(Ordering::Relaxed),
                interrupted: r.interrupted.load(Ordering::Relaxed),
            },
        }
    }
}
