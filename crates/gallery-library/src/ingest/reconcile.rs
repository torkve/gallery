//! Reconcile (DESIGN.md §7.1): compares the library trees with the database.
//!
//! * a media file in the tree without a row is hashed; if it is the content of a row
//!   whose file is missing, that row is **rebound** to the new path (a moved file);
//!   otherwise it is imported in place (a second copy is its own item; ignored
//!   content and unsupported files are remembered in `reconcile_skips`);
//! * rows whose file is missing are marked `offline`; rows whose file is back are
//!   marked online again;
//! * a root that is missing or empty is skipped entirely (an unmounted disk must not
//!   take the whole library offline); dot-directories (staging, `.gallery-*`) and the
//!   server trash directory are never scanned; files with a pending placement
//!   (`ingest_journal`) are left to the importer.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};

use gallery_db::jobs::CpuPool;
use gallery_types::{ChangeEntity, ChangeOp, RootId, Timestamp};

use super::error::{IngestError, IngestResult};
use super::{Committed, Ingest, Origin};
use crate::files::FileLocation;

/// Extensions of files the reconcile walk considers media.
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "tif", "tiff", "bmp", "gif", "webp", "heic", "heif", "avif",
    "nef", "nrw", "rw2", "cr2", "cr3", "arw", "srf", "sr2", "dng", "orf", "raf", "pef", "srw",
    "3fr", "erf", "kdc", "dcr", "mos", "mef", "iiq", "rwl", "mp4", "m4v", "mov", "avi", "mts",
    "m2ts", "mkv", "webm", "3gp",
];

/// Whether a file name has a media extension.
pub fn is_media_name(name: &str) -> bool {
    let ext = crate::files::split_name(name).1;
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    MEDIA_EXTENSIONS.contains(&ext.as_str())
}

/// Extensions of video files (a subset of [`MEDIA_EXTENSIONS`]).
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "mov", "avi", "mts", "m2ts", "mkv", "webm", "3gp",
];

/// Whether a file name has a video extension. Importers handle such files after the
/// others of a batch, so that a Live Photo movie finds its still already imported.
pub fn is_video_name(name: &str) -> bool {
    let ext = crate::files::split_name(name).1;
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    VIDEO_EXTENSIONS.contains(&ext.as_str())
}

/// Counts of one pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    /// Media files found in the trees.
    pub scanned: u64,
    /// New items imported.
    pub imported: u64,
    /// Rows rebound to a moved file.
    pub rebound: u64,
    /// Rows newly marked offline.
    pub offline: u64,
    /// Rows back online.
    pub online: u64,
    /// Files skipped (ignored content, unsupported, unchanged skip entries).
    pub skipped: u64,
    /// Files that could not be handled this time.
    pub failed: u64,
    /// Roots skipped because they are missing or empty.
    pub roots_skipped: u64,
}

#[derive(Debug, Clone)]
struct FsEntry {
    rel: String,
    size: u64,
    mtime: Option<Timestamp>,
}

/// A walked root.
struct Walk {
    entries: Vec<FsEntry>,
    /// Every directory could be read (otherwise nothing below the root is marked
    /// offline in this pass).
    complete: bool,
}

/// Walks a root: regular files with media extensions, `/`-separated relative paths.
/// `None` when the root is missing or holds nothing but dot-entries and excluded
/// paths (an unmounted disk).
fn walk_root(root: &Path, exclude: &[PathBuf]) -> std::io::Result<Option<Walk>> {
    let meta = match std::fs::metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_dir() {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut any = false;
    let mut complete = true;
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(dir = %dir.display(), error = %e, "cannot read a library directory");
                complete = false;
                continue;
            }
        };
        for e in entries {
            let Ok(e) = e else {
                complete = false;
                continue;
            };
            let name = e.file_name();
            let Some(name) = name.to_str() else {
                tracing::warn!(dir = %dir.display(), name = ?name, "file name is not valid UTF-8; not imported");
                continue;
            };
            if name.starts_with('.') {
                // Temporaries of an interrupted cross-file-system placement.
                if is_placement_temp(name) {
                    sweep_stale_temp(&e.path());
                }
                continue;
            }
            let path = e.path();
            if exclude.iter().any(|x| x == &path) {
                continue;
            }
            any = true;
            let Ok(ft) = e.file_type() else {
                complete = false;
                continue;
            };
            let rel = if prefix.is_empty() {
                name.to_owned()
            } else {
                format!("{prefix}/{name}")
            };
            if ft.is_dir() {
                stack.push((path, rel));
            } else if ft.is_file() && is_media_name(name) {
                let Ok(m) = e.metadata() else {
                    complete = false;
                    continue;
                };
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|d| i64::try_from(d.as_millis()).ok())
                    .map(Timestamp::from_unix_ms);
                out.push(FsEntry {
                    rel,
                    size: m.len(),
                    mtime,
                });
            }
        }
    }
    Ok(any.then_some(Walk {
        entries: out,
        complete,
    }))
}

/// Placement temporaries older than this are leftovers of a crash.
const STALE_TEMP_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// Whether `name` is exactly a placement temporary: `.gallery-tmp-` + 16 lowercase
/// hex digits (as `place::copy_new` names them).
pub fn is_placement_temp(name: &str) -> bool {
    name.strip_prefix(".gallery-tmp-").is_some_and(|h| {
        h.len() == 16
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Removes a placement temporary left by a placement interrupted long ago.
fn sweep_stale_temp(path: &Path) {
    let old = std::fs::symlink_metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok()?.elapsed().ok());
    if old.is_some_and(|age| age >= STALE_TEMP_AGE) {
        match std::fs::remove_file(path) {
            Ok(()) => tracing::info!(path = %path.display(), "removed a stale placement temporary"),
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "cannot remove a stale placement temporary")
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum RowRef {
    Media(i64),
    File(i64),
}

impl RowRef {
    fn table(self) -> (&'static str, i64) {
        match self {
            RowRef::Media(id) => ("media", id),
            RowRef::File(id) => ("media_files", id),
        }
    }
}

struct DbState {
    rows: HashMap<(RootId, String), (RowRef, bool)>,
    journal: HashSet<(RootId, String)>,
    skips: HashMap<(RootId, String), (i64, Option<Timestamp>)>,
}

impl Ingest {
    /// Before missing ffmpeg became a transient error, videos seen without it were
    /// recorded as unsupported and skipped for good. Once ffmpeg is available, those
    /// rows are dropped (once; marked in `settings`) so the videos are imported.
    async fn clear_stale_video_skips(&self, now: Timestamp) {
        const DONE: &str = "reconcile.video_skips_cleared";
        let ffmpeg = match self.media().pool().ready().await {
            Ok(r) => r.ffmpeg,
            Err(e) => {
                tracing::debug!(error = %e, "cannot ask the media worker about ffmpeg");
                false
            }
        };
        if !ffmpeg {
            return;
        }
        let cleared = self
            .db()
            .write(move |tx| -> IngestResult<usize> {
                let done = tx
                    .query_row("SELECT 1 FROM settings WHERE key = ?1", [DONE], |_| Ok(()))
                    .optional()?
                    .is_some();
                if done {
                    return Ok(0);
                }
                let n = tx.execute(
                    "DELETE FROM reconcile_skips WHERE reason = 'unsupported' AND ( \
                         lower(rel_path) GLOB '*.mp4' OR lower(rel_path) GLOB '*.mov' OR \
                         lower(rel_path) GLOB '*.m4v' OR lower(rel_path) GLOB '*.avi' OR \
                         lower(rel_path) GLOB '*.mts' OR lower(rel_path) GLOB '*.m2ts' OR \
                         lower(rel_path) GLOB '*.mkv' OR lower(rel_path) GLOB '*.webm' OR \
                         lower(rel_path) GLOB '*.3gp' OR lower(rel_path) GLOB '*.mpg' OR \
                         lower(rel_path) GLOB '*.mpeg' OR lower(rel_path) GLOB '*.wmv')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, 'true', ?2) \
                     ON CONFLICT (key) DO NOTHING",
                    params![DONE, now],
                )?;
                Ok(n)
            })
            .await;
        match cleared {
            Ok(0) => {}
            Ok(n) => tracing::info!(
                n,
                "ffmpeg is available: re-trying videos skipped without it"
            ),
            Err(e) => tracing::warn!(error = %e, "cannot clear video skips"),
        }
    }

    /// One reconcile pass (the `reconcile` job body). Hashing runs on `cpu`.
    pub async fn reconcile(
        &self,
        cpu: &CpuPool,
        now: &(dyn Fn() -> Timestamp + Sync),
    ) -> IngestResult<ReconcileReport> {
        let roots = self.roots().await?.to_vec();
        let mut report = ReconcileReport::default();
        super::derive::allow_worker_roots(self).await;
        self.clear_stale_video_skips(now()).await;
        let exclude = vec![
            self.config().staging_dir.clone(),
            self.config().trash_dir.clone(),
        ];
        let mut fs: Vec<(RootId, PathBuf, Vec<FsEntry>)> = Vec::new();
        let mut incomplete: HashSet<RootId> = HashSet::new();
        for (id, path) in &roots {
            let (p, x) = (path.clone(), exclude.clone());
            let walked = tokio::task::spawn_blocking(move || walk_root(&p, &x))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
            match walked {
                Some(w) => {
                    if !w.complete {
                        tracing::warn!(root = %path.display(), "library tree only partly readable; nothing in it is marked offline this time");
                        incomplete.insert(*id);
                    }
                    fs.push((*id, path.clone(), w.entries));
                }
                None => {
                    tracing::warn!(root = %path.display(), "library root is missing or empty; not reconciled");
                    report.roots_skipped += 1;
                }
            }
        }
        let root_ids: Vec<RootId> = fs.iter().map(|(id, _, _)| *id).collect();
        let root_paths: HashMap<RootId, PathBuf> =
            fs.iter().map(|(id, p, _)| (*id, p.clone())).collect();
        let state = self
            .db()
            .read(move |tx| -> IngestResult<DbState> {
                let mut rows = HashMap::new();
                let mut journal = HashSet::new();
                let mut skips = HashMap::new();
                for root in &root_ids {
                    let mut s = tx.prepare(
                        "SELECT id, rel_path, offline, 0 FROM media WHERE root_id = ?1 \
                         UNION ALL SELECT id, rel_path, offline, 1 FROM media_files WHERE root_id = ?1",
                    )?;
                    for r in s.query_map([root], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, bool>(2)?,
                            r.get::<_, bool>(3)?,
                        ))
                    })? {
                        let (id, rel, offline, file) = r?;
                        let rr = if file { RowRef::File(id) } else { RowRef::Media(id) };
                        rows.insert((*root, rel), (rr, offline));
                    }
                    let mut j = tx.prepare("SELECT rel_path FROM ingest_journal WHERE root_id = ?1")?;
                    for r in j.query_map([root], |r| r.get::<_, String>(0))? {
                        journal.insert((*root, r?));
                    }
                    let mut k = tx.prepare(
                        "SELECT rel_path, size, mtime FROM reconcile_skips WHERE root_id = ?1",
                    )?;
                    for r in k.query_map([root], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get(2)?))
                    })? {
                        let (rel, size, mtime) = r?;
                        skips.insert((*root, rel), (size, mtime));
                    }
                }
                Ok(DbState {
                    rows,
                    journal,
                    skips,
                })
            })
            .await?;

        let mut present: HashSet<(RootId, String)> = HashSet::new();
        let mut new_files: Vec<(RootId, PathBuf, FsEntry)> = Vec::new();
        for (root_id, root, entries) in fs {
            for e in entries {
                report.scanned += 1;
                let key = (root_id, e.rel.clone());
                if state.journal.contains(&key) {
                    continue;
                }
                if state.rows.contains_key(&key) {
                    present.insert(key);
                    continue;
                }
                if let Some((size, mtime)) = state.skips.get(&key)
                    && *size == i64::try_from(e.size).unwrap_or(-1)
                    && *mtime == e.mtime
                {
                    report.skipped += 1;
                    continue;
                }
                new_files.push((root_id, root.clone(), e));
            }
        }
        // Stills first: a Live Photo movie then joins its still (stable: walk order
        // otherwise).
        new_files.sort_by_key(|(_, _, e)| is_video_name(&e.rel));
        // Rows whose file is gone (candidates for rebinding first).
        let mut missing: HashMap<RowRef, (RootId, String)> = state
            .rows
            .iter()
            .filter(|(k, _)| !present.contains(*k))
            .map(|(k, (r, _))| (*r, k.clone()))
            .collect();
        let back_online: Vec<RowRef> = state
            .rows
            .iter()
            .filter(|(k, (_, offline))| *offline && present.contains(*k))
            .map(|(_, (r, _))| *r)
            .collect();

        for (root_id, root, e) in new_files {
            let loc = FileLocation {
                root: root.clone(),
                rel_path: e.rel.clone(),
            };
            let l = loc.clone();
            let digests = match cpu
                .run(move || crate::files::open_beneath(&l).and_then(super::hash::hash_reader))
                .await?
            {
                Ok(d) => d,
                Err(err) => {
                    tracing::debug!(path = %loc.display_path().display(), error = %err, "cannot hash a new file");
                    report.failed += 1;
                    continue;
                }
            };
            // Rebind a moved file.
            let candidates: Vec<RowRef> = {
                let d = digests;
                self.db()
                    .read(move |tx| -> IngestResult<Vec<RowRef>> {
                        let size = i64::try_from(d.size).unwrap_or(i64::MAX);
                        let mut out = Vec::new();
                        let mut s = tx.prepare(
                            "SELECT id, 0 FROM media WHERE sha256 = ?1 \
                                OR (sha256 IS NULL AND md5 = ?2 AND size = ?3) \
                             UNION ALL SELECT id, 1 FROM media_files WHERE sha256 = ?1 \
                                OR (sha256 IS NULL AND md5 = ?2 AND size = ?3)",
                        )?;
                        for r in s.query_map(params![d.sha256, &d.md5[..], size], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))
                        })? {
                            let (id, file) = r?;
                            out.push(if file {
                                RowRef::File(id)
                            } else {
                                RowRef::Media(id)
                            });
                        }
                        Ok(out)
                    })
                    .await?
            };
            // Only a row whose file is verifiably gone may follow the new file.
            let gone_rows: Vec<(RowRef, PathBuf, String)> = candidates
                .into_iter()
                .filter_map(|r| {
                    let (root, rel) = missing.get(&r)?;
                    if incomplete.contains(root) {
                        return None;
                    }
                    root_paths.get(root).map(|p| (r, p.clone(), rel.clone()))
                })
                .collect();
            let row = tokio::task::spawn_blocking(move || {
                gone_rows
                    .into_iter()
                    .find(|(_, root, rel)| {
                        matches!(super::place::exists_beneath(root, rel), Ok(false))
                    })
                    .map(|(r, _, _)| r)
            })
            .await
            .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
            if let Some(row) = row {
                let rel = e.rel.clone();
                let t = now();
                let d = digests;
                self.db()
                    .write(move |tx| -> IngestResult<()> {
                        let (table, id) = row.table();
                        tx.execute(
                            &format!(
                                "UPDATE {table} SET root_id = ?2, rel_path = ?3, offline = 0, \
                                 sha256 = coalesce(sha256, ?4) WHERE id = ?1"
                            ),
                            params![id, root_id, rel, d.sha256],
                        )?;
                        let media = match row {
                            RowRef::Media(id) => {
                                let name = rel.rsplit('/').next().unwrap_or(&rel).to_owned();
                                tx.execute(
                                    "UPDATE media SET file_name = ?2 WHERE id = ?1",
                                    params![id, name],
                                )?;
                                id
                            }
                            RowRef::File(id) => tx.query_row(
                                "SELECT media_id FROM media_files WHERE id = ?1",
                                [id],
                                |r| r.get(0),
                            )?,
                        };
                        gallery_db::changelog::record_change(
                            tx,
                            ChangeEntity::Media,
                            media,
                            ChangeOp::Update,
                            gallery_db::changelog::media_scope(tx, media)?,
                            t,
                        )?;
                        Ok(())
                    })
                    .await?;
                missing.remove(&row);
                report.rebound += 1;
                continue;
            }
            match self
                .import_in_place(root_id, &loc, digests, e.mtime, Origin::Reconcile, now())
                .await
            {
                Ok(Committed::Imported(_)) => report.imported += 1,
                Ok(Committed::Duplicate(_)) => report.skipped += 1,
                Err(err @ (IngestError::Ignored | IngestError::Unsupported(_))) => {
                    let reason = match err {
                        IngestError::Ignored => "ignored",
                        _ => "unsupported",
                    };
                    let (rel, size, mtime, t) = (e.rel.clone(), e.size, e.mtime, now());
                    self.db()
                        .write(move |tx| -> IngestResult<usize> {
                            Ok(tx.execute(
                                "INSERT INTO reconcile_skips (root_id, rel_path, size, mtime, reason, updated_at) \
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
                                 ON CONFLICT (root_id, rel_path) DO UPDATE SET size = excluded.size, \
                                     mtime = excluded.mtime, reason = excluded.reason, updated_at = excluded.updated_at",
                                params![root_id, rel, i64::try_from(size).unwrap_or(i64::MAX), mtime, reason, t],
                            )?)
                        })
                        .await?;
                    report.skipped += 1;
                }
                Err(err) => {
                    tracing::warn!(path = %loc.display_path().display(), error = %err, "cannot import a new file");
                    report.failed += 1;
                }
            }
        }

        // Offline / online flags, in chunks. A row counts as gone only when its root
        // was walked completely and its file is still missing now (it may have been
        // imported while the walk ran).
        let candidates: Vec<(RowRef, PathBuf, String)> = missing
            .into_iter()
            .filter(|(_, (root, _))| !incomplete.contains(root))
            .filter_map(|(r, (root, rel))| root_paths.get(&root).map(|p| (r, p.clone(), rel)))
            .collect();
        let gone: Vec<RowRef> = tokio::task::spawn_blocking(move || {
            candidates
                .into_iter()
                .filter(|(_, root, rel)| {
                    matches!(super::place::exists_beneath(root, rel), Ok(false))
                })
                .map(|(r, _, _)| r)
                .collect()
        })
        .await
        .map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
        report.offline = self.set_offline(gone, true, now()).await?;
        report.online = self.set_offline(back_online, false, now()).await?;
        Ok(report)
    }

    async fn set_offline(
        &self,
        rows: Vec<RowRef>,
        offline: bool,
        now: Timestamp,
    ) -> IngestResult<u64> {
        let mut changed = 0u64;
        for chunk in rows.chunks(crate::WRITE_CHUNK) {
            let chunk = chunk.to_vec();
            changed += self
                .db()
                .write(move |tx| -> IngestResult<u64> {
                    let mut n = 0;
                    for row in chunk {
                        let (table, id) = row.table();
                        let c = tx.execute(
                            &format!(
                                "UPDATE {table} SET offline = ?2 WHERE id = ?1 AND offline <> ?2"
                            ),
                            params![id, offline],
                        )?;
                        if c > 0 {
                            n += 1;
                            let media: i64 = match row {
                                RowRef::Media(id) => id,
                                RowRef::File(id) => tx.query_row(
                                    "SELECT media_id FROM media_files WHERE id = ?1",
                                    [id],
                                    |r| r.get(0),
                                )?,
                            };
                            gallery_db::changelog::record_change(
                                tx,
                                ChangeEntity::Media,
                                media,
                                ChangeOp::Update,
                                gallery_db::changelog::media_scope(tx, media)?,
                                now,
                            )?;
                        }
                    }
                    Ok(n)
                })
                .await?;
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_temp_names() {
        assert!(is_placement_temp(".gallery-tmp-0123456789abcdef"));
        assert!(!is_placement_temp(".gallery-tmp-notes"));
        assert!(!is_placement_temp(".gallery-tmp-0123456789ABCDEF"));
        assert!(!is_placement_temp(".gallery-tmp-0123456789abcdef0"));
    }

    #[test]
    fn video_names() {
        assert!(is_video_name("2021/IMG_1.MOV") && is_video_name("a.mp4"));
        assert!(!is_video_name("IMG_1.HEIC") && !is_video_name("mov"));
        assert!(
            VIDEO_EXTENSIONS
                .iter()
                .all(|e| MEDIA_EXTENSIONS.contains(e))
        );
    }

    #[test]
    fn media_names() {
        assert!(is_media_name("IMG.JPG"));
        assert!(is_media_name("clip.MTS"));
        assert!(!is_media_name("notes.txt"));
        assert!(!is_media_name("IMG.JPG.xmp"));
        assert!(!is_media_name("noext"));
    }
}
