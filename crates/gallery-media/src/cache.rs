//! Content-addressed derivative cache (DESIGN.md §4.1, §6).
//!
//! Layout under the cache root:
//!
//! ```text
//! d/<sha[0..2]>/<sha256 hex>/<edits_rev>-<variant>.<ext>   committed derivatives
//! tmp/                                                    worker output dir (scratch)
//! stage/                                                  server-private staging
//! ```
//!
//! A derivative is keyed by the **content hash** of the source file, the media's
//! `edits_rev` and the variant name, so a changed file or a new edit revision simply
//! misses. Files are only ever published by `rename` (same file system), after
//! `fsync`, so readers never see partial files. A worker's output is first moved
//! out of its reach into `stage/` and checked there (regular file, one link), so a
//! compromised worker cannot swap in a symlink to a server-readable file. Eviction deletes files in order
//! of oldest mtime ([`DerivativeCache::touch`] marks a hit) until under a byte budget.
//!
//! **Budget** ([`DerivativeCache::set_budget`]): commits add their size to a tracked
//! total (set exactly by every eviction pass); when it crosses the budget, one
//! background pass ([`DerivativeCache::enforce_budget`]) trims the cache to
//! [`LOW_WATER_PERCENT`] of it. At most one pass runs at a time, and a new one starts
//! no sooner than [`EVICTION_MIN_INTERVAL`] after the last.
//!
//! **Eviction vs. readers and writers**: a lookup ([`DerivativeCache::get`]) refreshes
//! a hit's mtime and a commit stamps the new file with the current time, both under a
//! shared lock that eviction takes exclusively around each deletion (re-checking the
//! file's age under it). Eviction never deletes a file younger than [`EVICTION_GRACE`],
//! so whoever obtained a path from a lookup or commit has that long to open it, and a
//! commit never loses the directory it just created to a concurrent eviction.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use gallery_types::hash::Sha256Digest;

/// Server-private staging directory (never writable by the worker).
const STAGE: &str = "stage";

/// Largest output [`DerivativeCache::read_scratch`] reads into memory.
pub const MAX_SCRATCH_READ: u64 = 64 << 20;

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.to_string())
}

/// Opens `path` without following a final symlink and checks it is a regular file
/// with a single link.
fn open_private_regular(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // Checked by name first (the staging dir is private, so this cannot race), and
    // opened non-blocking so a FIFO can never hang the open.
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(invalid("not a regular file"));
    }
    let f = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 {
        return Err(invalid("not a regular single-link file"));
    }
    Ok(f)
}

/// Identifies one derivative.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// Content hash of the source file.
    pub sha256: Sha256Digest,
    /// `media.edits_rev` the derivative was rendered with.
    pub edits_rev: i64,
    /// Variant name ([`crate::derive::Variant::cache_name`], `stream`, …); ASCII
    /// letters, digits, `.`, `-`, `_` only.
    pub variant: String,
    /// File extension (`jpg`, `mp4`).
    pub ext: &'static str,
}

impl CacheKey {
    /// A stable string for single-flight coalescing.
    pub fn flight_key(&self) -> String {
        format!(
            "{}/{}-{}.{}",
            self.sha256, self.edits_rev, self.variant, self.ext
        )
    }
}

/// Size of the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheUsage {
    /// Number of committed files.
    pub files: u64,
    /// Their total size in bytes.
    pub bytes: u64,
}

/// What an eviction pass removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Evicted {
    /// Files removed.
    pub files: u64,
    /// Bytes freed.
    pub bytes: u64,
}

/// A file younger than this (just committed, or just returned by a lookup) is never
/// evicted.
pub const EVICTION_GRACE: Duration = Duration::from_secs(30);

/// Least time between the end of one budget pass and the start of the next one that a
/// commit triggers.
pub const EVICTION_MIN_INTERVAL: Duration = Duration::from_secs(10);

/// A budget pass trims the cache to this share of the budget, so that it does not run
/// again at the next commit.
pub const LOW_WATER_PERCENT: u64 = 90;

/// State shared by the clones of one cache.
#[derive(Debug, Default)]
struct Shared {
    /// Held shared by lookups and commits, exclusively by eviction around each
    /// deletion.
    files: RwLock<()>,
    /// One eviction pass at a time; holds when the last pass ended.
    pass: Mutex<Option<Instant>>,
    /// Bytes believed to be committed: set by each eviction pass, raised by commits.
    tracked: AtomicU64,
    /// Budget in bytes; `0` = unbounded.
    budget: AtomicU64,
    /// A background budget pass is scheduled or running.
    pending: AtomicBool,
}

/// The derivative cache rooted at a directory. Clones share the budget and the
/// eviction state.
#[derive(Debug, Clone)]
pub struct DerivativeCache {
    root: PathBuf,
    shared: Arc<Shared>,
}

/// Sets `path`'s modification time to now (a commit or a lookup: protected from
/// eviction for [`EVICTION_GRACE`]).
fn stamp_now(path: &Path) -> io::Result<()> {
    File::options()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn valid_variant(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !v.starts_with('.')
}

impl DerivativeCache {
    /// Opens (creating directories as needed) a cache at `root`.
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("d"))?;
        fs::create_dir_all(root.join("tmp"))?;
        fs::create_dir_all(root.join(STAGE))?;
        Ok(Self {
            root,
            shared: Arc::default(),
        })
    }

    /// Sets the size budget (`0` = unbounded): a commit that takes the tracked size
    /// above it starts a background pass ([`DerivativeCache::enforce_budget`]).
    pub fn set_budget(&self, max_bytes: u64) {
        self.shared.budget.store(max_bytes, Ordering::Relaxed);
    }

    /// The size budget in bytes (`0` = unbounded).
    pub fn budget(&self) -> u64 {
        self.shared.budget.load(Ordering::Relaxed)
    }

    /// The tracked size in bytes: exact after an eviction pass, raised by every commit
    /// since (files removed otherwise are not subtracted until the next pass).
    pub fn tracked_bytes(&self) -> u64 {
        self.shared.tracked.load(Ordering::Relaxed)
    }

    fn read_lock(&self) -> std::sync::RwLockReadGuard<'_, ()> {
        self.shared
            .files
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds `bytes` just committed to the tracked size and starts a background pass
    /// when that crosses the budget.
    fn account(&self, bytes: u64) {
        let total = self
            .shared
            .tracked
            .fetch_add(bytes, Ordering::Relaxed)
            .saturating_add(bytes);
        let budget = self.budget();
        if budget > 0 && total > budget {
            self.request_eviction();
        }
    }

    /// Starts a background budget pass unless one is pending or running; it begins no
    /// sooner than [`EVICTION_MIN_INTERVAL`] after the last pass ended. Does not wait
    /// for it.
    pub fn request_eviction(&self) {
        if self.shared.pending.swap(true, Ordering::AcqRel) {
            return;
        }
        let cache = self.clone();
        let spawned = std::thread::Builder::new()
            .name("cache-evict".into())
            .spawn(move || {
                let last = *cache
                    .shared
                    .pass
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(wait) =
                    last.and_then(|t| EVICTION_MIN_INTERVAL.checked_sub(t.elapsed()))
                {
                    std::thread::sleep(wait);
                }
                // Commits from here on may schedule the next pass.
                cache.shared.pending.store(false, Ordering::Release);
                match cache.enforce_budget() {
                    Ok(ev) if ev.files > 0 => tracing::info!(
                        files = ev.files,
                        bytes = ev.bytes,
                        "derivative cache trimmed to its budget"
                    ),
                    Ok(_) => {}
                    Err(e) => tracing::warn!(error = %e, "derivative cache eviction failed"),
                }
            });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "cannot start the derivative cache eviction");
            self.shared.pending.store(false, Ordering::Release);
        }
    }

    /// When the cache is above its budget, deletes the least recently used files until
    /// it holds at most [`LOW_WATER_PERCENT`] of it (files younger than
    /// [`EVICTION_GRACE`] stay). Measures the cache either way, setting the tracked
    /// size; without a budget it does nothing. Waits for a pass already running.
    /// Blocking.
    pub fn enforce_budget(&self) -> io::Result<Evicted> {
        let budget = self.budget();
        if budget == 0 {
            return Ok(Evicted::default());
        }
        let low_water = u64::try_from(u128::from(budget) * u128::from(LOW_WATER_PERCENT) / 100)
            .unwrap_or(budget);
        self.evict_pass(|total| (total > budget).then_some(low_water))
    }

    /// The cache root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The scratch directory: the media worker's output dir.
    pub fn scratch_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    /// Where `key` lives (whether or not it exists).
    pub fn path(&self, key: &CacheKey) -> io::Result<PathBuf> {
        if !valid_variant(&key.variant) || !valid_variant(key.ext) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad cache variant {:?}.{:?}", key.variant, key.ext),
            ));
        }
        let hex = key.sha256.to_string();
        Ok(self
            .root
            .join("d")
            .join(&hex[..2])
            .join(&hex)
            .join(format!("{}-{}.{}", key.edits_rev, key.variant, key.ext)))
    }

    /// The committed file for `key`, if present. A hit refreshes its age: it is then
    /// safe from eviction for [`EVICTION_GRACE`].
    pub fn get(&self, key: &CacheKey) -> io::Result<Option<PathBuf>> {
        let p = self.path(key)?;
        let _files = self.read_lock();
        // Only a missing entry is a miss; any other failure (permissions, I/O) is
        // reported rather than answered with a needless render.
        let present = match fs::symlink_metadata(&p) {
            Ok(m) => m.is_file(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if present && let Err(e) = stamp_now(&p) {
            tracing::debug!(path = %p.display(), error = %e, "cannot refresh a cache hit");
        }
        Ok(present.then_some(p))
    }

    /// Marks a hit for LRU eviction ([`DerivativeCache::get`] does it already).
    pub fn touch(&self, path: &Path) -> io::Result<()> {
        stamp_now(path)
    }

    /// A fresh, unique, not-yet-existing path in the scratch dir for the worker to
    /// create (`ext` without dot).
    pub fn scratch_path(&self, ext: &str) -> io::Result<PathBuf> {
        let f = tempfile::Builder::new()
            .prefix("w-")
            .suffix(&format!(".{ext}"))
            .tempfile_in(self.scratch_dir())?;
        // Reserve a unique name, then free it: the worker creates it with O_EXCL.
        let path = f.path().to_path_buf();
        f.close()?;
        Ok(path)
    }

    /// Publishes a finished scratch file (created by the worker) under `key`: moves
    /// it into the private staging dir, verifies it there, `fsync`s it and renames it
    /// into place atomically. An existing entry is replaced. Blocking; async callers
    /// run it on a blocking thread.
    pub fn commit(&self, scratch: &Path, key: &CacheKey) -> io::Result<PathBuf> {
        let dest = self.path(key)?;
        let scratch_dir = fs::canonicalize(self.scratch_dir())?;
        let parent = scratch
            .parent()
            .map(fs::canonicalize)
            .transpose()?
            .unwrap_or_default();
        if parent != scratch_dir || scratch.file_name().is_none() {
            return Err(invalid("commit source must be in the scratch dir"));
        }
        let staged = tempfile::Builder::new()
            .prefix("s-")
            .tempfile_in(self.root.join(STAGE))?
            .into_temp_path();
        // Whatever the worker left under that name (file or symlink) is moved, not
        // followed; from here on only the server can touch it.
        fs::rename(scratch, &staged)?;
        let f = open_private_regular(&staged)?;
        let size = f.metadata()?.len();
        // Aged from now, not from when the worker started writing it (a long
        // transcode), so the caller has the grace period to open it.
        f.set_modified(SystemTime::now())?;
        f.sync_all()?;
        drop(f);
        {
            let _files = self.read_lock();
            if let Some(dir) = dest.parent() {
                fs::create_dir_all(dir)?;
            }
            fs::rename(&staged, &dest)?;
        }
        self.account(size);
        Ok(dest)
    }

    /// Reads a worker output from the scratch dir without committing it (one-off
    /// renders): it is moved out of the worker's reach into the private staging dir,
    /// checked to be a regular single-link file, read (at most [`MAX_SCRATCH_READ`]
    /// bytes) and deleted.
    pub fn read_scratch(&self, scratch: &Path) -> io::Result<Vec<u8>> {
        self.read_scratch_max(scratch, MAX_SCRATCH_READ)
    }

    /// [`DerivativeCache::read_scratch`] with an own size limit (raw pixel outputs,
    /// whose exact size is known).
    pub fn read_scratch_max(&self, scratch: &Path, max: u64) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let scratch_dir = fs::canonicalize(self.scratch_dir())?;
        let parent = scratch
            .parent()
            .map(fs::canonicalize)
            .transpose()?
            .unwrap_or_default();
        if parent != scratch_dir || scratch.file_name().is_none() {
            return Err(invalid("scratch source must be in the scratch dir"));
        }
        let staged = tempfile::Builder::new()
            .prefix("r-")
            .tempfile_in(self.root.join(STAGE))?
            .into_temp_path();
        fs::rename(scratch, &staged)?;
        let f = open_private_regular(&staged)?;
        let mut out = Vec::new();
        f.take(max.saturating_add(1)).read_to_end(&mut out)?;
        if out.len() as u64 > max {
            return Err(invalid("render output too large"));
        }
        Ok(out)
    }

    /// Writes `bytes` under `key` atomically (temp file in the staging dir + rename).
    pub fn write(&self, key: &CacheKey, bytes: &[u8]) -> io::Result<PathBuf> {
        let mut f = tempfile::Builder::new()
            .prefix("c-")
            .tempfile_in(self.root.join(STAGE))?;
        f.write_all(bytes)?;
        f.as_file().sync_all()?;
        let dest = self.path(key)?;
        {
            let _files = self.read_lock();
            if let Some(dir) = dest.parent() {
                fs::create_dir_all(dir)?;
            }
            f.persist(&dest).map_err(|e| e.error)?;
        }
        self.account(bytes.len() as u64);
        Ok(dest)
    }

    /// Removes every derivative of `sha256` (all revisions).
    pub fn remove_media(&self, sha256: &Sha256Digest) -> io::Result<()> {
        let hex = sha256.to_string();
        match fs::remove_dir_all(self.root.join("d").join(&hex[..2]).join(&hex)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Removes derivatives of `sha256` rendered with a revision other than `keep_rev`.
    pub fn remove_stale_revisions(&self, sha256: &Sha256Digest, keep_rev: i64) -> io::Result<u64> {
        let hex = sha256.to_string();
        let dir = self.root.join("d").join(&hex[..2]).join(&hex);
        let prefix = format!("{keep_rev}-");
        let mut n = 0;
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        for e in entries {
            let e = e?;
            if !e.file_name().to_string_lossy().starts_with(&prefix) {
                fs::remove_file(e.path())?;
                n += 1;
            }
        }
        Ok(n)
    }

    fn files(&self) -> io::Result<Vec<(PathBuf, u64, SystemTime)>> {
        let mut out = Vec::new();
        let d = self.root.join("d");
        for shard in read_dir_opt(&d)? {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            for media in read_dir_opt(&shard.path())? {
                let media = media?;
                if !media.file_type()?.is_dir() {
                    continue;
                }
                for f in read_dir_opt(&media.path())? {
                    let f = f?;
                    let m = f.metadata()?;
                    if m.is_file() {
                        out.push((
                            f.path(),
                            m.len(),
                            m.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                        ));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Counts committed files and bytes.
    pub fn usage(&self) -> io::Result<CacheUsage> {
        let files = self.files()?;
        Ok(CacheUsage {
            files: files.len() as u64,
            bytes: files.iter().map(|(_, b, _)| b).sum(),
        })
    }

    /// Deletes files, oldest mtime first, until the cache holds at most `max_bytes`
    /// (files younger than [`EVICTION_GRACE`] stay); empty media directories are
    /// removed. Sets the tracked size. Waits for a pass already running. Blocking.
    pub fn evict_to(&self, max_bytes: u64) -> io::Result<Evicted> {
        self.evict_pass(|total| (total > max_bytes).then_some(max_bytes))
    }

    /// One eviction pass: measures the cache, asks `target` for the size to trim to
    /// (`None`: nothing to do) and deletes the oldest files until it is reached.
    fn evict_pass(&self, target: impl FnOnce(u64) -> Option<u64>) -> io::Result<Evicted> {
        let mut last = self
            .shared
            .pass
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        // Commits during the pass add to the counter on top of the measured total
        // (one committed while the directory walk ran may count twice: a later pass
        // corrects that).
        let before = self.shared.tracked.swap(0, Ordering::Relaxed);
        let outcome = self.evict_measured(target);
        let remaining = match &outcome {
            Ok((_, remaining)) => *remaining,
            Err(_) => before,
        };
        self.shared.tracked.fetch_add(remaining, Ordering::Relaxed);
        *last = Some(Instant::now());
        outcome.map(|(ev, _)| ev)
    }

    fn evict_measured(
        &self,
        target: impl FnOnce(u64) -> Option<u64>,
    ) -> io::Result<(Evicted, u64)> {
        let mut files = self.files()?;
        let mut total: u64 = files.iter().map(|(_, b, _)| b).sum();
        let mut ev = Evicted::default();
        let Some(max_bytes) = target(total) else {
            return Ok((ev, total));
        };
        let cutoff = SystemTime::now()
            .checked_sub(EVICTION_GRACE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        files.sort_by_key(|(_, _, t)| *t);
        for (path, size, mtime) in files {
            if total <= max_bytes || mtime > cutoff {
                // Sorted by age: everything after a recent file is recent too.
                break;
            }
            let _files = self
                .shared
                .files
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            // Re-checked under the lock: a lookup may have refreshed it meanwhile.
            match fs::symlink_metadata(&path) {
                Ok(m)
                    if m.is_file() && m.modified().unwrap_or(SystemTime::UNIX_EPOCH) <= cutoff => {}
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(size);
                    continue;
                }
                Err(e) => return Err(e),
            }
            match fs::remove_file(&path) {
                Ok(()) => {
                    total = total.saturating_sub(size);
                    ev.files += 1;
                    ev.bytes += size;
                    if let Some(dir) = path.parent() {
                        // Fails (harmlessly) while other variants remain.
                        let _ = fs::remove_dir(dir);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    total = total.saturating_sub(size);
                }
                Err(e) => return Err(e),
            }
        }
        Ok((ev, total))
    }

    /// Removes scratch and staging files older than `age` (left behind by crashes).
    pub fn clean_scratch(&self, age: Duration) -> io::Result<u64> {
        let cutoff = SystemTime::now()
            .checked_sub(age)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut n = 0;
        for dir in [self.scratch_dir(), self.root.join(STAGE)] {
            for e in read_dir_opt(&dir)? {
                let e = e?;
                // Not followed: a symlink is removed itself.
                let m = fs::symlink_metadata(e.path())?;
                if !m.is_dir() && m.modified().unwrap_or(SystemTime::UNIX_EPOCH) < cutoff {
                    fs::remove_file(e.path())?;
                    n += 1;
                }
            }
        }
        Ok(n)
    }
}

fn read_dir_opt(p: &Path) -> io::Result<Box<dyn Iterator<Item = io::Result<fs::DirEntry>>>> {
    match fs::read_dir(p) {
        Ok(rd) => Ok(Box::new(rd)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Box::new(std::iter::empty())),
        Err(e) => Err(e),
    }
}
