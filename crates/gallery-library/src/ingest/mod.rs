//! Ingest (DESIGN.md §7.1, §7.4, §9.4; `docs/PROTOCOL.md` §6): resumable uploads, the
//! import pipeline shared by uploads, `gallery import` and reconcile, crash recovery,
//! the derivative producer and the background jobs.
//!
//! Pipeline of one file:
//!
//! 1. bytes land in the staging directory on the library file system (uploads stream
//!    there; `gallery import` copies there), hashed in a streaming pass (SHA-256 is
//!    verified against the client's claim, MD5 computed alongside);
//! 2. metadata comes from the sandboxed media worker (never decoded in process);
//! 3. dedupe against `media`, `media_files`, `ignored_hashes` (a duplicate only records
//!    the asset link);
//! 4. **txn A** records the target in `ingest_journal` (`UNIQUE(sha256)` and
//!    `UNIQUE(root_id, rel_path)` exclude concurrent imports across processes); the
//!    file is moved with a no-replace rename ([`place`]); the directory is flushed;
//! 5. **txn B** ([`commit::commit`]) inserts the media row (or attaches the file to an
//!    existing item), roll, event, client metadata, asset link, upload state, change
//!    log and follow-up jobs, and deletes the journal row.
//!
//! A crash between 4 and 5 leaves a journal row; [`Ingest::recover`] (run at start-up)
//! rolls it forward once its process is gone, accepting the target only when it is the
//! staged inode (or hashes to the planned content). Recovery is idempotent.

pub mod cli;
pub mod commit;
pub mod derive;
pub mod error;
pub mod hash;
pub mod jobs;
pub mod naming;
pub mod place;
pub mod plan;
pub mod reconcile;
pub mod space;
pub mod uploads;
pub mod versions;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use jiff::tz::TimeZone;
use rusqlite::{OptionalExtension, params};

use gallery_db::jobs::CpuPool;
use gallery_db::{Db, Migration, MigrationSet};
use gallery_media::video::Playability;
use gallery_media::{Derivatives, ErrorKind, Metadata, ProduceError, WorkerError};
use gallery_types::client_meta::ClientMeta;
use gallery_types::{RootId, Timestamp, UploadId};

use crate::files::{FileLocation, suffixed_name};
use crate::roots::{RootKind, ensure_root};

pub use commit::{ClientMapping, CommitConfig, Committed, Known};
pub use error::{IngestError, IngestResult};
pub use hash::Digests;
pub use plan::{ImportPlan, Origin};

/// Migrations of the `ingest` namespace (after `library`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "ingest",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../migrations/ingest/0001_init.sql"),
    }],
};

/// Longest edge of browser-playable transcodes.
pub const TRANSCODE_MAX_EDGE: u32 = 1920;

/// Placement attempts before giving up on finding a free name.
const MAX_SUFFIX: u32 = 100_000;

/// Upload limits (`[uploads]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadLimits {
    /// Largest accepted file.
    pub max_file_bytes: u64,
    /// Uploads are refused when the staging file system has less free space.
    pub min_free_bytes: u64,
    /// Open uploads per device (or per user for browser sessions), declared bytes.
    pub staging_quota_bytes: u64,
    /// Upload (and token) lifetime.
    pub ttl: Duration,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            max_file_bytes: 16 << 30,
            min_free_bytes: 4 << 30,
            staging_quota_bytes: 8 << 30,
            ttl: Duration::from_secs(24 * 3600),
        }
    }
}

/// Configuration of the ingest service.
#[derive(Debug, Clone)]
pub struct IngestConfig {
    /// Library roots (absolute); new files go into the first one.
    pub roots: Vec<PathBuf>,
    /// Staging directory (on the first root's file system).
    pub staging_dir: PathBuf,
    /// Server trash directory (skipped by reconcile when it lies inside a root).
    pub trash_dir: PathBuf,
    /// Directory pattern below the first root (`%Y/%m/%d`).
    pub directory_pattern: String,
    /// Zone for capture times without offset.
    pub default_tz: TimeZone,
    /// Commit settings (events, client metadata mapping, faces).
    pub commit: CommitConfig,
    /// Upload limits.
    pub limits: UploadLimits,
    /// Threads hashing uploads and imports.
    pub hash_threads: usize,
    /// Days trashed media stay before `trash_retention` purges them.
    pub trash_retention_days: u32,
}

/// Per-upload coordination: one writer at a time, and a newer `PATCH` supersedes an
/// older one that is still waiting for body bytes (a half-open connection must not
/// block the client's retry).
#[derive(Debug)]
struct UploadSlot {
    lock: tokio::sync::Mutex<()>,
    generation: tokio::sync::watch::Sender<u64>,
}

struct Inner {
    db: Db,
    cfg: IngestConfig,
    media: Derivatives,
    cpu: CpuPool,
    place_lock: tokio::sync::Mutex<()>,
    uploads: Mutex<HashMap<UploadId, Arc<UploadSlot>>>,
    roots: tokio::sync::OnceCell<Vec<(RootId, PathBuf)>>,
    instance: space::InstanceLock,
    /// Test hook: stop right after placement, as if the process died there.
    crash_after_place: std::sync::atomic::AtomicBool,
    /// Bytes promised to cross-file-system placements in progress.
    reservations: Arc<space::Reservations>,
    /// Test hook: free bytes reported for the library file system at placement
    /// (`u64::MAX` = measure).
    placement_free_override: std::sync::atomic::AtomicU64,
}

/// The ingest service. Cheap to clone.
#[derive(Clone)]
pub struct Ingest {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Ingest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ingest")
            .field("roots", &self.inner.cfg.roots)
            .field("staging", &self.inner.cfg.staging_dir)
            .finish_non_exhaustive()
    }
}

/// Maps a media-worker failure: undecodable/unsupported files are permanent, worker
/// trouble is transient.
pub fn worker_error(e: ProduceError) -> IngestError {
    match e {
        ProduceError::Worker(WorkerError::Remote(r)) => match r.kind {
            ErrorKind::Unsupported
            | ErrorKind::Decode
            | ErrorKind::TooLarge
            | ErrorKind::Invalid => IngestError::Unsupported(r.message),
            ErrorKind::NotFound => {
                IngestError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, r.message))
            }
            _ => IngestError::Unavailable(r.message),
        },
        other => IngestError::Unavailable(other.to_string()),
    }
}

/// A file in staging with its digests.
#[derive(Debug, Clone)]
pub struct StagedFile {
    /// Absolute path in the staging directory.
    pub path: PathBuf,
    /// Digests (verified).
    pub digests: Digests,
    /// Name to import under.
    pub file_name: String,
    /// File modification time.
    pub mtime: Option<Timestamp>,
    /// Client facts.
    pub client_meta: ClientMeta,
}

impl Ingest {
    /// Creates the service: the staging directory (mode 0700) and this process's
    /// instance lock. Blocking (directory creation); cheap.
    pub fn new(db: Db, cfg: IngestConfig, media: Derivatives) -> IngestResult<Ingest> {
        if cfg.roots.is_empty() {
            return Err(IngestError::invalid("library.roots", "no library root"));
        }
        naming::validate_pattern(&cfg.directory_pattern)?;
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&cfg.staging_dir)?;
        }
        let instance = space::InstanceLock::acquire(&cfg.staging_dir)?;
        space::prune_dead_locks(&cfg.staging_dir, instance.id());
        let cpu = CpuPool::new(cfg.hash_threads.max(1));
        Ok(Ingest {
            inner: Arc::new(Inner {
                db,
                cfg,
                media,
                cpu,
                place_lock: tokio::sync::Mutex::new(()),
                uploads: Mutex::new(HashMap::new()),
                roots: tokio::sync::OnceCell::new(),
                instance,
                crash_after_place: std::sync::atomic::AtomicBool::new(false),
                reservations: Arc::new(space::Reservations::default()),
                placement_free_override: std::sync::atomic::AtomicU64::new(u64::MAX),
            }),
        })
    }

    /// Test hook for crash-recovery tests: when set, imports stop right after the file
    /// was placed and before the commit, leaving exactly the state a killed process
    /// leaves (journal row + placed file, no media row).
    #[doc(hidden)]
    pub fn testing_crash_after_place(&self, on: bool) {
        self.inner
            .crash_after_place
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test hook for the placement room check: report `free` bytes on the library file
    /// system instead of measuring (`None` = measure).
    #[doc(hidden)]
    pub fn testing_placement_free_bytes(&self, free: Option<u64>) {
        self.inner.placement_free_override.store(
            free.unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    /// Admits placing `size` bytes from `staged` into `rel_dir` beneath `root`. A
    /// rename or hard link needs no room; a copy to another file system must leave
    /// `min_free_bytes` free there beyond what concurrent copies of this process hold,
    /// and holds its bytes in the returned reservation until it is dropped.
    async fn placement_room(
        &self,
        staged: &Path,
        root: &Path,
        rel_dir: &str,
        size: u64,
    ) -> IngestResult<Option<space::Reservation>> {
        let staging_dir = staged
            .parent()
            .ok_or_else(|| IngestError::invalid("staging_dir", "staged path has no parent"))?
            .to_path_buf();
        let (r, d) = (root.to_path_buf(), rel_dir.to_owned());
        let forced = self
            .inner
            .placement_free_override
            .load(std::sync::atomic::Ordering::SeqCst);
        let free = tokio::task::spawn_blocking(move || -> std::io::Result<Option<u64>> {
            if place::rename_capable(&staging_dir, &r, &d)? {
                return Ok(None);
            }
            if forced != u64::MAX {
                return Ok(Some(forced));
            }
            space::free_bytes(&r.join(&d)).map(Some)
        })
        .await
        .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
        let Some(free) = free else {
            return Ok(None);
        };
        self.inner
            .reservations
            .try_reserve(free, self.inner.cfg.limits.min_free_bytes, size)
            .map(Some)
            .ok_or(IngestError::InsufficientStorage)
    }

    /// Database.
    pub fn db(&self) -> &Db {
        &self.inner.db
    }

    /// Configuration.
    pub fn config(&self) -> &IngestConfig {
        &self.inner.cfg
    }

    /// The derivative producer (media worker pool + cache).
    pub fn media(&self) -> &Derivatives {
        &self.inner.media
    }

    /// The hashing pool.
    pub fn cpu(&self) -> &CpuPool {
        &self.inner.cpu
    }

    /// Library roots with their ids (registered in `roots` on first use).
    pub async fn roots(&self) -> IngestResult<&[(RootId, PathBuf)]> {
        let db = self.inner.db.clone();
        let paths = self.inner.cfg.roots.clone();
        let now = Timestamp::now();
        let v = self
            .inner
            .roots
            .get_or_try_init(|| async move {
                db.write(move |tx| -> IngestResult<Vec<(RootId, PathBuf)>> {
                    paths
                        .iter()
                        .map(|p| Ok((ensure_root(tx, p, RootKind::Library, now)?, p.clone())))
                        .collect()
                })
                .await
            })
            .await?;
        Ok(v)
    }

    /// The root new files go into.
    pub async fn primary_root(&self) -> IngestResult<(RootId, PathBuf)> {
        let roots = self.roots().await?;
        roots
            .first()
            .cloned()
            .ok_or_else(|| IngestError::invalid("library.roots", "no library root"))
    }

    fn slot(&self, id: UploadId) -> Arc<UploadSlot> {
        let mut map = self
            .inner
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.entry(id)
            .or_insert_with(|| {
                Arc::new(UploadSlot {
                    lock: tokio::sync::Mutex::new(()),
                    generation: tokio::sync::watch::channel(0).0,
                })
            })
            .clone()
    }

    /// The slot of upload `id`, released (removed from the map when unused) when the
    /// guard drops, also when the operation's future is dropped.
    fn slot_guard(&self, id: UploadId) -> SlotGuard {
        SlotGuard {
            ingest: self.clone(),
            id,
            slot: self.slot(id),
        }
    }

    /// Whether an upload is being written or finished in this process right now.
    pub fn upload_active(&self, id: UploadId) -> bool {
        self.inner
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&id)
    }

    /// Hashes a file on the hashing pool.
    pub async fn hash(&self, path: PathBuf) -> IngestResult<Digests> {
        Ok(self.inner.cpu.run(move || hash::hash_file(&path)).await??)
    }

    /// Metadata (and playability) of a file through the media worker.
    pub async fn metadata(&self, path: &Path) -> IngestResult<(Metadata, Option<Playability>)> {
        self.inner.media.metadata(path).await.map_err(worker_error)
    }

    /// Builds the plan of `file` (metadata through the worker).
    #[allow(clippy::too_many_arguments)]
    async fn plan_for(
        &self,
        path: &Path,
        digests: Digests,
        file_name: &str,
        mtime: Option<Timestamp>,
        client_meta: &ClientMeta,
        origin: Origin,
        dedupe: bool,
        now: Timestamp,
    ) -> IngestResult<ImportPlan> {
        let (md, play) = self.metadata(path).await?;
        plan::build(plan::PlanInput {
            origin,
            metadata: &md,
            playability: play.as_ref(),
            digests,
            file_name,
            mtime,
            client_meta,
            default_tz: &self.inner.cfg.default_tz,
            now,
            dedupe,
        })
    }

    /// Imports a staged file (steps 2–5). On success the staged file is consumed (moved
    /// into the tree, or deleted for a duplicate); on error it is left in place.
    pub async fn import_staged(
        &self,
        file: &StagedFile,
        origin: Origin,
        now: Timestamp,
    ) -> IngestResult<Committed> {
        let plan = self
            .plan_for(
                &file.path,
                file.digests,
                &file.file_name,
                file.mtime,
                &file.client_meta,
                origin,
                true,
                now,
            )
            .await?;
        self.import_plan(&file.path, plan, now).await
    }

    /// Steps 3–5 for a staged file with its plan.
    async fn import_plan(
        &self,
        staged: &Path,
        plan: ImportPlan,
        now: Timestamp,
    ) -> IngestResult<Committed> {
        let db = &self.inner.db;
        if let Some(done) = self.duplicate_of_known(staged, &plan, now).await? {
            return Ok(done);
        }
        let _placing = self.inner.place_lock.lock().await;
        // Again under the placement lock: an identical import that held it may have
        // committed meanwhile, and a duplicate must not be refused for lack of room.
        if let Some(done) = self.duplicate_of_known(staged, &plan, now).await? {
            return Ok(done);
        }
        let (root_id, root) = self.primary_root().await?;
        let dir = naming::expand_pattern(&self.inner.cfg.directory_pattern, plan.dir_date)?;
        // After the duplicate lookup above: a duplicate never needs room.
        let _room = self.placement_room(staged, &root, &dir, plan.size).await?;
        let inode = {
            let s = staged.to_path_buf();
            tokio::task::spawn_blocking(move || place::inode_of(&s))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))??
        };
        let staging_path = staged
            .to_str()
            .ok_or_else(|| IngestError::invalid("staging_dir", "not UTF-8"))?
            .to_owned();
        let plan_json = serde_json::to_string(&plan)?;
        let mut n = 0u32;
        loop {
            if n >= MAX_SUFFIX {
                return Err(IngestError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "no free file name",
                )));
            }
            let rel = naming::join_rel(&dir, &suffixed_name(&plan.file_name, n));
            n += 1;
            // Skip names taken on disk (cheap stat, outside any transaction).
            let (r, rr) = (root.clone(), rel.clone());
            let on_disk = tokio::task::spawn_blocking(move || place::exists_beneath(&r, &rr))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
            if on_disk {
                continue;
            }
            // Txn A: dedupe again and claim the name in the journal.
            let reserved = {
                let cfg = self.inner.cfg.commit.clone();
                let (p, rel, inst, sp, pj) = (
                    plan.clone(),
                    rel.clone(),
                    self.inner.instance.id().to_owned(),
                    staging_path.clone(),
                    plan_json.clone(),
                );
                db.write(move |tx| -> IngestResult<Reservation> {
                    match commit::lookup_content(tx, &p.sha256, &p.md5, p.size)? {
                        Some(Known::Ignored) => return Ok(Reservation::Ignored),
                        Some(Known::Media(m)) => {
                            commit::commit_duplicate(tx, &cfg, &p, m, now)?;
                            return Ok(Reservation::Duplicate(m));
                        }
                        None => {}
                    }
                    let busy = tx
                        .query_row(
                            "SELECT 1 FROM ingest_journal WHERE sha256 = ?1",
                            [p.sha256],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    if busy {
                        return Ok(Reservation::Busy);
                    }
                    if commit::path_taken(tx, root_id, &rel)? {
                        return Ok(Reservation::Taken);
                    }
                    tx.execute(
                        "INSERT INTO ingest_journal (instance, root_id, rel_path, sha256, \
                             staging_path, staging_dev, staging_ino, upload_id, plan_json, created_at) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                        params![
                            inst,
                            root_id,
                            rel,
                            p.sha256,
                            sp,
                            i64::try_from(inode.dev).unwrap_or(i64::MAX),
                            i64::try_from(inode.ino).unwrap_or(i64::MAX),
                            p.origin.upload_id(),
                            pj,
                            now
                        ],
                    )?;
                    Ok(Reservation::Reserved)
                })
                .await?
            };
            match reserved {
                Reservation::Ignored => return Err(IngestError::Ignored),
                Reservation::Duplicate(m) => {
                    place::remove_staged(staged)?;
                    return Ok(Committed::Duplicate(m));
                }
                Reservation::Busy => {
                    return Err(IngestError::Unavailable(
                        "identical content is being imported right now".into(),
                    ));
                }
                Reservation::Taken => continue,
                Reservation::Reserved => {}
            }
            let (s, r, rr) = (staged.to_path_buf(), root.clone(), rel.clone());
            let placed = tokio::task::spawn_blocking(move || place::place(&s, &r, &rr))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)));
            let mode = match placed.and_then(|r| r.map_err(IngestError::Io)) {
                Ok(m) => m,
                Err(e) => {
                    self.drop_journal(root_id, &rel).await;
                    match e {
                        IngestError::Io(ref io)
                            if io.kind() == std::io::ErrorKind::AlreadyExists =>
                        {
                            continue;
                        }
                        _ => return Err(e),
                    }
                }
            };
            if self
                .inner
                .crash_after_place
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(IngestError::Unavailable(
                    "simulated crash after placement".into(),
                ));
            }
            // Txn B.
            let target = commit::Target {
                root_id,
                rel_path: rel.clone(),
            };
            let (cfg, p, t) = (self.inner.cfg.commit.clone(), plan.clone(), target.clone());
            let result = db
                .write(move |tx| commit::commit(tx, &cfg, &p, &t, now))
                .await;
            let undo = |mode| {
                let (s, r, rr) = (staged.to_path_buf(), root.clone(), rel.clone());
                let shown = rel.clone();
                async move {
                    let res =
                        tokio::task::spawn_blocking(move || place::unplace(&s, &r, &rr, mode))
                            .await;
                    match res {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::error!(path = %shown, error = %e, "cannot undo a placement; the file stays in the tree");
                        }
                        Err(e) => tracing::error!(error = %e, "placement undo task failed"),
                    }
                }
            };
            return match result {
                // Committed: a staged name that cannot be removed now is left to the
                // staging GC instead of turning the import into an error.
                Ok(Committed::Imported(m)) => {
                    if mode != place::PlaceMode::Renamed
                        && let Err(e) = place::remove_staged(staged)
                    {
                        tracing::warn!(path = %staged.display(), error = %e, "cannot remove a staged file after its import");
                    }
                    db.notify_jobs();
                    Ok(Committed::Imported(m))
                }
                Ok(Committed::Duplicate(m)) => {
                    undo(mode).await;
                    if let Err(e) = place::remove_staged(staged) {
                        tracing::warn!(path = %staged.display(), error = %e, "cannot remove a staged duplicate");
                    }
                    Ok(Committed::Duplicate(m))
                }
                Err(e) => {
                    undo(mode).await;
                    self.drop_journal(root_id, &rel).await;
                    Err(e)
                }
            };
        }
    }

    /// Records `plan` as a duplicate (and consumes the staged file) when its content
    /// is already in the library; [`IngestError::Ignored`] for removed content.
    async fn duplicate_of_known(
        &self,
        staged: &Path,
        plan: &ImportPlan,
        now: Timestamp,
    ) -> IngestResult<Option<Committed>> {
        let db = &self.inner.db;
        let p = plan.clone();
        let known = db
            .read(move |tx| commit::lookup_content(tx, &p.sha256, &p.md5, p.size))
            .await?;
        match known {
            Some(Known::Ignored) => Err(IngestError::Ignored),
            Some(Known::Media(m)) => {
                let (cfg, p) = (self.inner.cfg.commit.clone(), plan.clone());
                db.write(move |tx| commit::commit_duplicate(tx, &cfg, &p, m, now))
                    .await?;
                place::remove_staged(staged)?;
                Ok(Some(Committed::Duplicate(m)))
            }
            None => Ok(None),
        }
    }

    async fn drop_journal(&self, root: RootId, rel: &str) {
        let rel = rel.to_owned();
        if let Err(e) = self
            .inner
            .db
            .write(move |tx| -> IngestResult<usize> {
                Ok(tx.execute(
                    "DELETE FROM ingest_journal WHERE root_id = ?1 AND rel_path = ?2",
                    params![root, rel],
                )?)
            })
            .await
        {
            tracing::warn!(error = %e, "cannot delete a placement journal row");
        }
    }

    /// Imports a file that already lies in a library tree (reconcile, `gallery import`
    /// of a path inside a root): no placement, no dedupe (a second copy in the tree is
    /// its own item).
    pub async fn import_in_place(
        &self,
        root_id: RootId,
        loc: &FileLocation,
        digests: Digests,
        mtime: Option<Timestamp>,
        origin: Origin,
        now: Timestamp,
    ) -> IngestResult<Committed> {
        let name = loc
            .rel_path
            .rsplit('/')
            .next()
            .unwrap_or(&loc.rel_path)
            .to_owned();
        let plan = self
            .plan_for(
                &loc.display_path(),
                digests,
                &name,
                mtime,
                &ClientMeta::default(),
                origin,
                false,
                now,
            )
            .await?;
        let target = commit::Target {
            root_id,
            rel_path: loc.rel_path.clone(),
        };
        let cfg = self.inner.cfg.commit.clone();
        let c = self
            .inner
            .db
            .write(move |tx| commit::commit(tx, &cfg, &plan, &target, now))
            .await?;
        self.inner.db.notify_jobs();
        Ok(c)
    }

    /// Start-up repair of interrupted placements (see the module docs). Rows of live
    /// processes are left alone. Returns the number of journal rows resolved.
    pub async fn recover(&self, now: Timestamp) -> IngestResult<usize> {
        let rows: Vec<JournalRow> = self
            .inner
            .db
            .read(|tx| -> IngestResult<Vec<JournalRow>> {
                let mut stmt = tx.prepare(
                    "SELECT j.id, j.instance, j.root_id, r.path, j.rel_path, j.sha256, \
                         j.staging_path, j.staging_dev, j.staging_ino, j.upload_id, j.plan_json \
                     FROM ingest_journal j JOIN roots r ON r.id = j.root_id ORDER BY j.id",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok(JournalRow {
                            id: r.get(0)?,
                            instance: r.get(1)?,
                            root_id: r.get(2)?,
                            root: PathBuf::from(r.get::<_, String>(3)?),
                            rel_path: r.get(4)?,
                            sha256: r.get(5)?,
                            staging_path: PathBuf::from(r.get::<_, String>(6)?),
                            dev: r.get(7)?,
                            ino: r.get(8)?,
                            upload_id: r.get(9)?,
                            plan_json: r.get(10)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await?;
        let mut resolved = 0;
        for row in rows {
            if row.instance == self.inner.instance.id()
                || space::instance_alive(&self.inner.cfg.staging_dir, &row.instance)
            {
                continue;
            }
            // Claim the abandoned row for this process (atomically: a concurrent
            // recovery in another process then sees a live owner and skips it).
            let (id, dead, own) = (
                row.id,
                row.instance.clone(),
                self.inner.instance.id().to_owned(),
            );
            let claimed = self
                .inner
                .db
                .write(move |tx| -> IngestResult<usize> {
                    Ok(tx.execute(
                        "UPDATE ingest_journal SET instance = ?3 WHERE id = ?1 AND instance = ?2",
                        params![id, dead, own],
                    )?)
                })
                .await?;
            if claimed != 1 {
                continue;
            }
            match self.recover_row(&row, now).await {
                Ok(()) => resolved += 1,
                Err(e) => {
                    tracing::warn!(journal = row.id, path = %row.rel_path, error = %e, "cannot recover an interrupted import");
                    self.bump_attempts(&row, now).await;
                }
            }
        }
        Ok(resolved)
    }

    async fn bump_attempts(&self, row: &JournalRow, now: Timestamp) {
        let (id, upload) = (row.id, row.upload_id);
        let res = self
            .inner
            .db
            .write(move |tx| -> IngestResult<()> {
                let attempts: i64 = tx.query_row(
                    "UPDATE ingest_journal SET attempts = attempts + 1 WHERE id = ?1 RETURNING attempts",
                    [id],
                    |r| r.get(0),
                )?;
                if attempts >= RECOVERY_ATTEMPTS {
                    // Give up: the file stays in the tree for reconcile to pick up.
                    tx.execute("DELETE FROM ingest_journal WHERE id = ?1", [id])?;
                    if let Some(u) = upload {
                        fail_upload(tx, u, "import could not be recovered", now)?;
                    }
                }
                Ok(())
            })
            .await;
        if let Err(e) = res {
            tracing::warn!(error = %e, "cannot record a recovery attempt");
        }
    }

    async fn recover_row(&self, row: &JournalRow, now: Timestamp) -> IngestResult<()> {
        let loc = FileLocation {
            root: row.root.clone(),
            rel_path: row.rel_path.clone(),
        };
        let expected = place::Inode {
            dev: u64::try_from(row.dev).unwrap_or(0),
            ino: u64::try_from(row.ino).unwrap_or(0),
        };
        let l = loc.clone();
        let staged = row.staging_path.clone();
        let (target_inode, staged_exists) =
            tokio::task::spawn_blocking(move || (place::inode_beneath(&l), staged.exists()))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
        let ours = match target_inode {
            Ok(i) if i == expected => true,
            Ok(_) => {
                // Copied across file systems (another inode): accept identical content.
                let l = loc.clone();
                let d = self
                    .inner
                    .cpu
                    .run(move || crate::files::open_beneath(&l).and_then(hash::hash_reader))
                    .await??;
                d.sha256 == row.sha256
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        let (id, upload) = (row.id, row.upload_id);
        if !ours {
            // The file never moved (or the name holds someone else's file): forget the
            // reservation; a staged upload can simply be finished again.
            self.inner
                .db
                .write(move |tx| -> IngestResult<()> {
                    tx.execute("DELETE FROM ingest_journal WHERE id = ?1", [id])?;
                    if !staged_exists && let Some(u) = upload {
                        fail_upload(tx, u, "staged file lost", now)?;
                    }
                    Ok(())
                })
                .await?;
            return Ok(());
        }
        let plan: ImportPlan = serde_json::from_str(&row.plan_json)?;
        if let (Some(u), Some(authorised)) = (upload, plan.origin.upload_token_hash()) {
            let superseded = self
                .inner
                .db
                .read(move |tx| commit::upload_token_superseded(tx, u, authorised))
                .await?;
            if superseded {
                // The upload was resumed with a new token (and maybe new client
                // metadata) after this finish placed the file: that request finishes
                // it. The file goes back to staging and the upload stays as received.
                let mode = if staged_exists {
                    place::PlaceMode::Copied
                } else {
                    place::PlaceMode::Renamed
                };
                let (root, rel, staged) = (
                    loc.root.clone(),
                    loc.rel_path.clone(),
                    row.staging_path.clone(),
                );
                tokio::task::spawn_blocking(move || place::unplace(&staged, &root, &rel, mode))
                    .await
                    .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
                self.inner
                    .db
                    .write(move |tx| -> IngestResult<()> {
                        tx.execute("DELETE FROM ingest_journal WHERE id = ?1", [id])?;
                        Ok(())
                    })
                    .await?;
                tracing::info!(upload = %u, path = %row.rel_path, "interrupted finish was superseded by a resumed upload; file returned to staging");
                return Ok(());
            }
        }
        let target = commit::Target {
            root_id: row.root_id,
            rel_path: row.rel_path.clone(),
        };
        let cfg = self.inner.cfg.commit.clone();
        let result = self
            .inner
            .db
            .write(move |tx| commit::commit(tx, &cfg, &plan, &target, now))
            .await;
        let staged = row.staging_path.clone();
        match result {
            Ok(Committed::Imported(m)) => {
                tracing::info!(media = %m, path = %row.rel_path, "recovered an interrupted import");
                place::remove_staged(&staged)?;
            }
            Ok(Committed::Duplicate(m)) => {
                tracing::info!(media = %m, path = %row.rel_path, "interrupted import was a duplicate; removing its file");
                let (root, rel) = (loc.root.clone(), loc.rel_path.clone());
                tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                    place::remove_staged(&staged)?;
                    // Ours by inode/content: remove it from the tree.
                    place::unplace(&staged, &root, &rel, place::PlaceMode::Copied)
                })
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
            }
            Err(e) if matches!(e, IngestError::Ignored) || lost_authority(&e) => {
                // A user removed this content meanwhile, or the authority behind the
                // upload ended (device revoked, token cleared): the placed file (ours by
                // inode or content) and the staged name go, then the reservation —
                // never left for reconcile to import without that authority.
                let why = if matches!(e, IngestError::Ignored) {
                    "content was removed by a user"
                } else {
                    "the upload's authority was revoked"
                };
                let (root, rel, staged) = (
                    loc.root.clone(),
                    loc.rel_path.clone(),
                    row.staging_path.clone(),
                );
                tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                    place::remove_staged(&staged)?;
                    match place::unplace(&staged, &root, &rel, place::PlaceMode::Copied) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                        _ => Ok(()),
                    }
                })
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
                self.inner
                    .db
                    .write(move |tx| -> IngestResult<()> {
                        tx.execute("DELETE FROM ingest_journal WHERE id = ?1", [id])?;
                        if let Some(u) = upload {
                            fail_upload(tx, u, why, now)?;
                        }
                        Ok(())
                    })
                    .await?;
            }
            Err(e) => return Err(e),
        }
        self.inner.db.notify_jobs();
        Ok(())
    }
}

/// Whether an import failed because the authority behind its upload ended (see
/// `commit::ensure_upload_authority`).
fn lost_authority(e: &IngestError) -> bool {
    match e {
        IngestError::TokenInvalid => true,
        IngestError::Library(crate::Error::Db(gallery_db::Error::Sqlite(s)))
        | IngestError::Db(gallery_db::Error::Sqlite(s)) => {
            crate::sync::authority::is_device_revoked(s)
        }
        _ => false,
    }
}

/// Holds an upload slot; see [`Ingest::slot_guard`].
struct SlotGuard {
    ingest: Ingest,
    id: UploadId,
    slot: Arc<UploadSlot>,
}

impl SlotGuard {
    fn slot(&self) -> &UploadSlot {
        &self.slot
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let slot = &self.slot;
        let mut map = self
            .ingest
            .inner
            .uploads
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // The map's reference plus ours: nobody else is using it.
        if Arc::strong_count(slot) <= 2 {
            map.remove(&self.id);
        }
    }
}

/// Recovery attempts of one journal row before it is given up.
const RECOVERY_ATTEMPTS: i64 = 3;

enum Reservation {
    Reserved,
    Taken,
    Busy,
    Ignored,
    Duplicate(gallery_types::MediaId),
}

struct JournalRow {
    id: i64,
    instance: String,
    root_id: RootId,
    root: PathBuf,
    rel_path: String,
    sha256: gallery_types::Sha256Digest,
    staging_path: PathBuf,
    dev: i64,
    ino: i64,
    upload_id: Option<UploadId>,
    plan_json: String,
}

/// Marks an upload failed (discarded) with its error. The token hash stays, so the
/// token still identifies the upload and its holder gets `410 upload_expired`.
pub(crate) fn fail_upload(
    tx: &rusqlite::Connection,
    id: UploadId,
    error: &str,
    now: Timestamp,
) -> IngestResult<()> {
    tx.execute(
        "UPDATE uploads SET state = 'failed', error = ?2, updated_at = ?3 \
         WHERE id = ?1 AND state IN ('receiving', 'received')",
        params![id, error, now],
    )?;
    Ok(())
}
