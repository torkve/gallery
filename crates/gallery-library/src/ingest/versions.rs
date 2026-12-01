//! `POST /media/{id}/versions`: an externally edited version of a photo (Shotwell's
//! "external editor" result, DESIGN.md §4.1: externally edited versions are separate
//! files; media files are never modified in place).
//!
//! The bytes stream into the staging directory (bounded by `uploads.max_file_mb`, and
//! refused below the free-space threshold), are hashed and probed by the sandboxed
//! media worker (it must be a photo), and are placed with a no-replace rename next to
//! the master (in the master's directory when the master lies in a library root,
//! otherwise in the first root under the directory pattern of the capture date). One
//! transaction then adds the `edited` file, makes it the rendered file (bumping
//! `edits_rev`) and queues the derivative jobs. When that transaction fails the
//! placement is undone. A crash between placement and commit leaves the file in the
//! tree, where the next reconcile imports it as an item of its own (nothing is lost).

use std::path::PathBuf;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use rusqlite::{OptionalExtension, params};
use tokio::io::AsyncWriteExt;

use gallery_db::changelog::record_change;
use gallery_db::jobs::priority;
use gallery_types::{
    ChangeEntity, ChangeOp, LocalDate, MediaFileId, MediaFormat, MediaId, MediaKind, RootId,
    Timestamp, Visibility,
};

use super::error::{IngestError, IngestResult};
use super::{Ingest, MAX_SUFFIX, commit, naming, place, space};
use crate::files::suffixed_name;
use crate::roots::RootKind;

/// Free space of the staging file system is re-checked after this many bytes.
const SPACE_CHECK_BYTES: u64 = 8 << 20;

/// Where a new version goes, from the master's row.
struct MasterPlace {
    kind: MediaKind,
    root_id: RootId,
    root: PathBuf,
    root_kind: String,
    rel_path: String,
    taken_local: Option<String>,
}

/// The calendar day of `now` in `tz`.
fn local_date(now: Timestamp, tz: &jiff::tz::TimeZone) -> Option<LocalDate> {
    let ts = jiff::Timestamp::from_millisecond(now.as_unix_ms()).ok()?;
    let d = tz.to_datetime(ts).date();
    let month = time::Month::try_from(u8::try_from(d.month()).ok()?).ok()?;
    let day = u8::try_from(d.day()).ok()?;
    time::Date::from_calendar_date(i32::from(d.year()), month, day)
        .ok()
        .map(LocalDate)
}

fn i64_of(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

impl Ingest {
    /// Adds an externally edited version of photo `media` from `body`, named after
    /// `file_name`, and makes it the rendered file. Returns the new file's id. A hidden
    /// item is `NotFound` unless `vis` sees it.
    pub async fn add_version<S, E>(
        &self,
        media: MediaId,
        file_name: &str,
        mut body: S,
        vis: Visibility,
        now: Timestamp,
    ) -> IngestResult<MediaFileId>
    where
        S: Stream<Item = Result<Bytes, E>> + Send + Unpin,
        E: std::fmt::Display,
    {
        naming::check_client_name(file_name)?;
        let master = self
            .db()
            .read(move |tx| -> IngestResult<Option<MasterPlace>> {
                Ok(tx
                    .query_row(
                        "SELECT m.kind, m.root_id, r.path, r.kind, m.rel_path, m.taken_local \
                         FROM media m JOIN roots r ON r.id = m.root_id \
                         WHERE m.id = ?1 AND (?2 OR m.hidden = 0)",
                        params![media, vis.sees_hidden()],
                        |r| {
                            Ok(MasterPlace {
                                kind: r.get(0)?,
                                root_id: r.get(1)?,
                                root: PathBuf::from(r.get::<_, String>(2)?),
                                root_kind: r.get(3)?,
                                rel_path: r.get(4)?,
                                taken_local: r.get(5)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await?
            .ok_or(IngestError::Library(crate::Error::NotFound("media")))?;
        if master.kind != MediaKind::Photo {
            return Err(IngestError::invalid(
                "id",
                "only photos have edited versions",
            ));
        }
        let limits = self.config().limits;
        let staging = self.config().staging_dir.clone();
        let s = staging.clone();
        let free = tokio::task::spawn_blocking(move || space::free_bytes(&s))
            .await
            .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
        if free < limits.min_free_bytes {
            return Err(IngestError::InsufficientStorage);
        }

        // 1. Stream into staging (removed again unless placed).
        let mut raw = [0u8; 8];
        getrandom::fill(&mut raw).map_err(|e| IngestError::Io(std::io::Error::other(e)))?;
        let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        let staged = staging.join(format!("ver-{hex}.part"));
        let guard = StagedGuard(Some(staged.clone()));
        {
            let mut opts = tokio::fs::OpenOptions::new();
            opts.write(true).create_new(true).mode(0o600);
            let mut file = opts.open(&staged).await?;
            let mut written: u64 = 0;
            let mut checked: u64 = 0;
            while let Some(chunk) = body.next().await {
                let chunk = chunk
                    .map_err(|e| IngestError::invalid("body", format!("upload broke off: {e}")))?;
                written = written.saturating_add(chunk.len() as u64);
                if written > limits.max_file_bytes {
                    return Err(IngestError::TooLarge {
                        max: limits.max_file_bytes,
                    });
                }
                // Keep the staging file system above its free-space floor while the
                // body streams in (as resumable uploads do at their checkpoints).
                if written - checked >= SPACE_CHECK_BYTES {
                    checked = written;
                    let s = staging.clone();
                    let free = tokio::task::spawn_blocking(move || space::free_bytes(&s))
                        .await
                        .map_err(|e| IngestError::Io(std::io::Error::other(e)))??;
                    if free < limits.min_free_bytes.saturating_add(chunk.len() as u64) {
                        return Err(IngestError::InsufficientStorage);
                    }
                }
                file.write_all(&chunk).await?;
            }
            if written == 0 {
                return Err(IngestError::invalid("body", "empty file"));
            }
            file.sync_all().await?;
        }

        // 2. Hash and probe (in the sandboxed worker).
        let digests = self.hash(staged.clone()).await?;
        let (md, _) = self.metadata(&staged).await?;
        let format = match (md.kind, md.format) {
            (Some(MediaKind::Photo), Some(f))
                if !matches!(f, MediaFormat::Xmp | MediaFormat::Aae | MediaFormat::Other) =>
            {
                f
            }
            _ => {
                return Err(IngestError::Unsupported(
                    "an edited version must be a photo".into(),
                ));
            }
        };
        let name = naming::sanitize_name(file_name, format);

        // 3. Place next to the master (no-replace, suffixing on collision).
        let (root_id, root, dir) = if master.root_kind == RootKind::Library.as_str() {
            let dir = master
                .rel_path
                .rsplit_once('/')
                .map_or(String::new(), |(d, _)| d.to_owned());
            (master.root_id, master.root.clone(), dir)
        } else {
            let (id, root) = self.primary_root().await?;
            let date = master
                .taken_local
                .as_deref()
                .and_then(|t| t.get(..10))
                .and_then(|d| d.parse::<LocalDate>().ok())
                .or_else(|| local_date(now, &self.config().default_tz))
                .unwrap_or(LocalDate(time::Date::MIN));
            let dir = naming::expand_pattern(&self.config().directory_pattern, date)?;
            (id, root, dir)
        };
        let _placing = self.inner.place_lock.lock().await;
        // A copy to another file system needs room there (shared with concurrent
        // placements); held until the commit is done.
        let _room = self
            .placement_room(&staged, &root, &dir, digests.size)
            .await?;
        let mut n = 0u32;
        let (rel, mode) = loop {
            if n >= MAX_SUFFIX {
                return Err(IngestError::Io(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "no free file name",
                )));
            }
            let rel = naming::join_rel(&dir, &suffixed_name(&name, n));
            n += 1;
            let taken = {
                let rr = rel.clone();
                self.db()
                    .read(move |tx| commit::path_taken(tx, root_id, &rr))
                    .await?
            };
            if taken {
                continue;
            }
            let (s, r, rr) = (staged.clone(), root.clone(), rel.clone());
            match tokio::task::spawn_blocking(move || place::place(&s, &r, &rr))
                .await
                .map_err(|e| IngestError::Io(std::io::Error::other(e)))?
            {
                Ok(mode) => break (rel, mode),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        };

        // 4. Commit.
        let cfg = self.config().commit.clone();
        let r = rel.clone();
        let committed = self
            .db()
            .write(move |tx| -> IngestResult<MediaFileId> {
                let ignored = tx
                    .query_row(
                        "SELECT 1 FROM ignored_hashes WHERE sha256 = ?1 LIMIT 1",
                        [digests.sha256],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some();
                if ignored {
                    return Err(IngestError::Ignored);
                }
                if !crate::query::media_exists(tx, media, vis)? {
                    return Err(IngestError::Library(crate::Error::NotFound("media")));
                }
                tx.execute(
                    "INSERT INTO media_files (media_id, role, root_id, rel_path, size, md5, \
                         sha256, format, width, height, developer, created_at) \
                     VALUES (?1, 'edited', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, ?10)",
                    params![
                        media,
                        root_id,
                        r,
                        i64_of(digests.size),
                        &digests.md5[..],
                        digests.sha256,
                        format,
                        md.width.filter(|w| *w > 0),
                        md.height.filter(|h| *h > 0),
                        now
                    ],
                )?;
                let fid = MediaFileId(tx.last_insert_rowid());
                tx.execute(
                    "UPDATE media SET current_file_id = ?2, edits_rev = edits_rev + 1 \
                     WHERE id = ?1",
                    params![media, fid],
                )?;
                record_change(
                    tx,
                    ChangeEntity::Media,
                    media.0,
                    ChangeOp::Update,
                    gallery_db::changelog::media_scope(tx, media.0)?,
                    now,
                )?;
                commit::enqueue_followups(tx, &cfg, priority::INTERACTIVE, media, now)?;
                Ok(fid)
            })
            .await;
        match committed {
            Ok(fid) => {
                drop(guard.disarm(mode));
                self.db().notify_jobs();
                Ok(fid)
            }
            Err(e) => {
                let (s, r, rr) = (staged.clone(), root.clone(), rel.clone());
                match tokio::task::spawn_blocking(move || place::unplace(&s, &r, &rr, mode)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::error!(path = %rel, error = %err, "cannot undo the placement of an edited version; the file stays in the tree")
                    }
                    Err(err) => tracing::error!(error = %err, "placement undo task failed"),
                }
                Err(e)
            }
        }
    }
}

/// Removes the staged file on drop unless it was moved into the tree by a rename.
struct StagedGuard(Option<PathBuf>);

impl StagedGuard {
    /// After a committed placement: a renamed file is gone from staging; a linked or
    /// copied one is removed now (by the drop).
    fn disarm(mut self, mode: place::PlaceMode) -> Self {
        if mode == place::PlaceMode::Renamed {
            self.0 = None;
        }
        self
    }
}

impl Drop for StagedGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take()
            && let Err(e) = std::fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %p.display(), error = %e, "cannot remove a staged edited version");
        }
    }
}
