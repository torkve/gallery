//! The Gallery database layer (DESIGN.md §4.1).
//!
//! * [`connection`]: opening `gallery.db` with the mandated pragmas.
//! * [`migrate`]: namespaced, checksummed migrations (`schema_migrations`).
//! * [`Db`]: one writer thread (commands over a channel, `BEGIN IMMEDIATE`) plus a fixed
//!   pool of `query_only` reader threads. No statement is ever held across `.await`.
//! * [`jobs`]: the SQLite-backed job queue and the [`jobs::JobHandler`] trait.
//! * [`changelog`]: the change-log append helper and feed query.
//! * [`backup`]: online snapshots, retention, and the daily backup job.
//! * [`stats`]: the observability snapshot behind `/admin/status`.
//!
//! Library code never reads the clock; `now` is passed in.

pub mod backup;
pub mod changelog;
pub mod connection;
pub mod jobs;
pub mod migrate;
mod reader;
pub mod stats;
mod writer;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

pub use rusqlite;
use rusqlite::Transaction;
use tokio::sync::Notify;

pub use connection::{Access, open_connection};
pub use migrate::{Migration, MigrationSet, migrate};

/// The `core` namespace migrations owned by this crate (settings, jobs, change log).
pub const CORE_MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "core",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/core/0001_init.sql"),
        },
        Migration {
            version: 2,
            name: "jobs_due_index",
            sql: include_str!("../migrations/core/0002_jobs_due_index.sql"),
        },
        Migration {
            version: 3,
            name: "change_scope",
            sql: include_str!("../migrations/core/0003_change_scope.sql"),
        },
    ],
};

/// Errors of the database layer.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SQLite error.
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    /// JSON (de)serialisation of a stored document failed.
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    /// A migration failed or the applied history is inconsistent.
    #[error("migration {namespace}/{version:04}: {message}")]
    Migration {
        /// Namespace.
        namespace: String,
        /// Version.
        version: u32,
        /// What went wrong.
        message: String,
    },
    /// The writer or reader threads have stopped.
    #[error("database is closed")]
    Closed,
    /// A command panicked on a database thread; its transaction was rolled back.
    #[error("database command panicked")]
    Panicked,
    /// A read was interrupted because its caller went away.
    #[error("query interrupted")]
    Interrupted,
    /// A job's lease was lost (expired and re-claimed) before it completed.
    #[error("job lease lost")]
    LeaseLost,
    /// A bounded queue is overloaded (`"reader"`): either its waiting room was already
    /// full, so the call failed at once, or it waited for its wait limit without
    /// getting a slot. Callers should shed load (HTTP 503) rather than retry
    /// immediately.
    #[error("database {0} queue is full")]
    Overloaded(&'static str),
    /// A read ran past [`DbOptions::read_timeout`] and was interrupted.
    #[error("database read timed out")]
    ReadTimeout,
    /// I/O error (backups, directories).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Result alias of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Options of [`Db::open`].
#[derive(Debug, Clone)]
pub struct DbOptions {
    /// Path of `gallery.db`.
    pub path: PathBuf,
    /// Number of reader threads/connections (≥ 1).
    pub readers: usize,
    /// `busy_timeout` of every connection.
    pub busy_timeout: Duration,
    /// Capacity of the writer command queue (senders wait for space).
    pub writer_queue: usize,
    /// Callers that may wait for a free reader at once (running reads are bounded by
    /// `readers`); beyond that a read fails at once with [`Error::Overloaded`].
    pub reader_queue: usize,
    /// How long a waiting read waits for a free reader before failing with
    /// [`Error::Overloaded`].
    pub reader_queue_timeout: Duration,
    /// Time limit of one read once it runs; past it the statement is interrupted and
    /// the read fails with [`Error::ReadTimeout`].
    pub read_timeout: Duration,
    /// Period of the idle WAL checkpoint (`wal_checkpoint(TRUNCATE)` when the writer
    /// queue is empty); zero disables it.
    pub checkpoint_interval: Duration,
}

impl DbOptions {
    /// Defaults: 4 readers, 5 s busy timeout, writer queue of 1024 commands, reader
    /// queue of 256 reads with a 2 s wait, 30 s read limit, checkpoint every 60 s.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            readers: 4,
            busy_timeout: Duration::from_secs(5),
            writer_queue: 1024,
            reader_queue: 256,
            reader_queue_timeout: Duration::from_secs(2),
            read_timeout: Duration::from_secs(30),
            checkpoint_interval: Duration::from_secs(60),
        }
    }
}

/// Result of a WAL checkpoint (`PRAGMA wal_checkpoint(TRUNCATE)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CheckpointResult {
    /// The checkpoint could not finish (readers on an old snapshot); retried later.
    pub busy: bool,
    /// Frames in the WAL before the checkpoint (-1 when not in WAL mode).
    pub log_frames: i64,
    /// Frames copied back into the database (-1 when not in WAL mode).
    pub checkpointed_frames: i64,
}

/// Handle to the database: cheap to clone, shared by the whole server.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Inner>,
}

struct Inner {
    writer: writer::Writer,
    readers: reader::ReaderPool,
    jobs_notify: Notify,
    path: PathBuf,
    busy_timeout: Duration,
    /// Serialises [`Db::backup`] calls; held by the backup thread until it exits.
    backup_lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db")
            .field("path", &self.inner.path)
            .finish()
    }
}

impl Db {
    /// Opens (creating if needed) the database, applies `migrations` in order on the
    /// writer connection, then starts the writer thread and the reader pool.
    ///
    /// Blocking: call before the async runtime serves requests, or via
    /// `spawn_blocking`.
    pub fn open(
        options: &DbOptions,
        migrations: &[MigrationSet],
        now: gallery_types::Timestamp,
    ) -> Result<Db> {
        let mut conn = open_connection(&options.path, Access::ReadWrite, options.busy_timeout)?;
        migrate(&mut conn, migrations, now)?;
        let writer = writer::Writer::spawn(
            conn,
            writer::WriterConfig {
                queue: options.writer_queue.max(1),
                busy_timeout: options.busy_timeout,
                checkpoint_interval: options.checkpoint_interval,
            },
        )?;
        let mut reader_conns = Vec::with_capacity(options.readers.max(1));
        for _ in 0..options.readers.max(1) {
            reader_conns.push(open_connection(
                &options.path,
                Access::QueryOnly,
                options.busy_timeout,
            )?);
        }
        let readers = reader::ReaderPool::spawn(
            reader_conns,
            reader::ReaderConfig {
                queue: options.reader_queue.max(1),
                queue_timeout: options.reader_queue_timeout,
                read_timeout: options.read_timeout,
                busy_timeout: options.busy_timeout,
            },
        )?;
        Ok(Db {
            inner: Arc::new(Inner {
                writer,
                readers,
                jobs_notify: Notify::new(),
                path: options.path.clone(),
                busy_timeout: options.busy_timeout,
                backup_lock: Arc::new(tokio::sync::Mutex::new(())),
            }),
        })
    }

    /// Path of the database file.
    pub fn path(&self) -> &std::path::Path {
        &self.inner.path
    }

    /// Runs `f` in a `BEGIN IMMEDIATE` transaction on the writer thread and commits
    /// when it returns `Ok`; `Err` (or a panic) rolls back.
    ///
    /// Once queued, the command runs to completion even if the returned future is
    /// dropped (a write commits even if the client disconnected), so `f` must be
    /// idempotent at the request level. A future dropped while still waiting for room
    /// in a full writer queue never runs `f`. `f` must not do file I/O or other slow work: everything is
    /// prepared before calling `write`.
    pub async fn write<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.inner.writer.execute(f).await
    }

    /// Blocking variant of [`Db::write`] for non-async callers (CLI, tests). Panics if
    /// called from within an async runtime thread.
    pub fn write_blocking<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.inner.writer.execute_blocking(f)
    }

    /// Writes `items` in chunks of `chunk` (≥ 1), each chunk in its own writer
    /// transaction, and returns the per-chunk results in order.
    ///
    /// Chunks are separate commands on the writer queue, so interactive writes and job
    /// claims submitted meanwhile run between them instead of waiting for the whole
    /// bulk operation (DESIGN.md §4.1). The operation is **not atomic**: on error the
    /// chunks before the failing one stay committed and the rest are not attempted, so
    /// `f` must be idempotent per chunk (re-running the whole call must be safe).
    pub async fn write_chunked<I, T, E, F>(
        &self,
        items: impl IntoIterator<Item = I>,
        chunk: usize,
        f: F,
    ) -> Result<Vec<T>, E>
    where
        I: Send + 'static,
        F: Fn(&Transaction<'_>, Vec<I>) -> Result<T, E> + Send + Sync + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        let chunk = chunk.max(1);
        let f = Arc::new(f);
        let mut results = Vec::new();
        let mut items = items.into_iter().peekable();
        while items.peek().is_some() {
            let batch: Vec<I> = items.by_ref().take(chunk).collect();
            let f = f.clone();
            results.push(self.write(move |tx| f(tx, batch)).await?);
        }
        Ok(results)
    }

    /// Runs `f` in a read transaction on a reader thread (one consistent snapshot).
    ///
    /// Dropping the returned future interrupts the query (SQLite progress handler) and
    /// releases the reader. Keep reads short: page with keyset cursors. Fails with
    /// [`Error::Overloaded`] at once when [`DbOptions::reader_queue`] callers are
    /// already waiting, or after waiting [`DbOptions::reader_queue_timeout`] without a
    /// free reader; and with [`Error::ReadTimeout`] when the read runs past
    /// [`DbOptions::read_timeout`].
    pub async fn read<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, E> + Send + 'static,
        T: Send + 'static,
        E: From<Error> + Send + 'static,
    {
        self.inner.readers.execute(f).await
    }

    /// Wakes job workers after a transaction that enqueued jobs has committed.
    pub fn notify_jobs(&self) {
        self.inner.jobs_notify.notify_waiters();
    }

    /// The notifier job workers wait on.
    pub fn jobs_notify(&self) -> &Notify {
        &self.inner.jobs_notify
    }

    /// Enqueues (or re-arms) one job in its own transaction and wakes the workers.
    /// To enqueue atomically with other effects, call [`jobs::enqueue`] inside
    /// [`Db::write`] and [`Db::notify_jobs`] after it returns.
    pub async fn enqueue(
        &self,
        job: jobs::NewJob,
        now: gallery_types::Timestamp,
    ) -> Result<gallery_types::JobId> {
        let id = self.write(move |tx| jobs::enqueue(tx, &job, now)).await?;
        self.notify_jobs();
        Ok(id)
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` on the writer now. It waits only
    /// briefly for readers on old snapshots; `busy` in the result says it could not
    /// finish. The writer also does this by itself when idle
    /// ([`DbOptions::checkpoint_interval`]).
    pub async fn checkpoint(&self) -> Result<CheckpointResult> {
        self.inner.writer.checkpoint().await
    }

    /// `busy_timeout` the database was opened with.
    pub(crate) fn busy_timeout(&self) -> Duration {
        self.inner.busy_timeout
    }
}
