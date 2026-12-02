//! [`Library`]: the async facade the HTTP layer calls. Reads run on the reader pool,
//! mutations on the writer (bulk selections in chunks of [`crate::WRITE_CHUNK`] ids,
//! one transaction each), file operations on blocking threads after the database
//! transaction committed.

use std::sync::Arc;

use gallery_db::Db;
use gallery_types::api::common::{BulkResult, Cursor, MAX_SELECTION};
use gallery_types::api::events::{EventInfo, UpdateEventRequest};
use gallery_types::api::media::{
    BucketsQuery, BucketsResponse, BulkOp, DownloadVariant, DuplicateGroup, EditsResponse,
    ExportOptions, FoldersQuery, FoldersResponse, MEDIA_TAGS_MAX_IDS, MediaDetail, MediaListQuery,
    MediaSummary, MediaTags, OriginsQuery, OriginsResponse, SortOrder, UpdateMediaRequest,
};
use gallery_types::api::rolls::ImportRoll;
use gallery_types::api::searches::{CreateSearchRequest, SavedSearch, UpdateSearchRequest};
use gallery_types::api::tags::{CreateTagRequest, TagInfo, UpdateTagRequest};
use gallery_types::api::{MediaSelection, Page};
use gallery_types::edits::Adjustments;
use gallery_types::{
    Edits, EventId, MediaFormat, MediaId, MediaKind, SavedSearchId, TagId, Timestamp, Visibility,
};
use gallery_types::{FileRole, MediaFileId};

use crate::derivatives::{
    Derivative, DerivativeError, DerivativeKind, DerivativeRequest, DerivativeSource, ExportRender,
};
use crate::error::{Error, Result};
use crate::export::{EntrySource, RenderEntry, RenderFuture, ZipEntry, unique_names, zip_stream};
use crate::files::{FileLocation, LibraryFiles, split_name};
use crate::media::{self, BulkOutcome, CurrentFile, StoredFile};
use crate::settings::LibrarySettings;
use crate::{WRITE_CHUNK, duplicates, events, query, rolls, searches, tags};

/// The library domain bound to a database, settings, file operations and a
/// derivative producer. Cheap to clone.
#[derive(Clone)]
pub struct Library {
    db: Db,
    settings: Arc<LibrarySettings>,
    files: Arc<dyn LibraryFiles>,
    derivatives: Arc<dyn DerivativeSource>,
    on_deleted: Option<DeleteHook>,
}

/// Runs inside the transaction that deletes media rows (purge, removal, the trash
/// retention), after the rows (and the rows that cascade from them) are gone, with the
/// ids deleted. An error rolls the deletion back.
pub type DeleteHook =
    Arc<dyn Fn(&rusqlite::Connection, &[MediaId], Timestamp) -> Result<()> + Send + Sync>;

impl std::fmt::Debug for Library {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Library")
            .field("db", &self.db)
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

fn check_selection(ids: &[MediaId]) -> Result<()> {
    if ids.len() > MAX_SELECTION {
        return Err(Error::invalid(
            "media",
            format!("at most {MAX_SELECTION} items per request"),
        ));
    }
    Ok(())
}

fn bulk_result(o: BulkOutcome) -> BulkResult {
    let mut skipped = o.skipped;
    skipped.sort_unstable();
    skipped.dedup();
    BulkResult {
        affected: u32::try_from(o.changed.len()).unwrap_or(u32::MAX),
        skipped,
    }
}

fn map_open_error(e: std::io::Error) -> Error {
    if e.kind() == std::io::ErrorKind::NotFound {
        Error::Offline
    } else {
        Error::Io(e)
    }
}

impl Library {
    /// Assembles the facade.
    pub fn new(
        db: Db,
        settings: LibrarySettings,
        files: Arc<dyn LibraryFiles>,
        derivatives: Arc<dyn DerivativeSource>,
    ) -> Library {
        Library {
            db,
            settings: Arc::new(settings),
            files,
            derivatives,
            on_deleted: None,
        }
    }

    /// Installs the [`DeleteHook`] (before the facade is cloned).
    pub fn with_delete_hook(mut self, hook: DeleteHook) -> Library {
        self.on_deleted = Some(hook);
        self
    }

    /// Database.
    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Settings.
    pub fn settings(&self) -> &LibrarySettings {
        &self.settings
    }

    /// File operations.
    pub fn files(&self) -> &Arc<dyn LibraryFiles> {
        &self.files
    }

    // --- media queries ---

    /// `GET /media`.
    pub async fn list_media(
        &self,
        q: MediaListQuery,
        vis: Visibility,
    ) -> Result<Page<MediaSummary>> {
        self.db.read(move |tx| query::list_media(tx, &q, vis)).await
    }

    /// `GET /media/buckets`.
    pub async fn buckets(&self, q: BucketsQuery, vis: Visibility) -> Result<BucketsResponse> {
        self.db.read(move |tx| query::buckets(tx, &q, vis)).await
    }

    /// `GET /media/folders`.
    pub async fn folders(&self, q: FoldersQuery, vis: Visibility) -> Result<FoldersResponse> {
        self.db.read(move |tx| query::folders(tx, &q, vis)).await
    }

    /// `GET /media/origins`.
    pub async fn origins(&self, q: OriginsQuery, vis: Visibility) -> Result<OriginsResponse> {
        self.db.read(move |tx| query::origins(tx, &q, vis)).await
    }

    /// `GET /media/{id}`.
    pub async fn detail(&self, id: MediaId, vis: Visibility) -> Result<MediaDetail> {
        self.db
            .read(move |tx| {
                media::require_visible(tx, id, vis)?;
                media::detail(tx, id)
            })
            .await
    }

    // --- media mutations ---

    /// `PATCH /media/{id}`. Changing `hidden` is [`Error::Forbidden`] unless `vis`
    /// sees hidden items (checked before anything is read).
    pub async fn update_media(
        &self,
        id: MediaId,
        r: UpdateMediaRequest,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<MediaDetail> {
        if r.hidden.is_some() && !vis.sees_hidden() {
            return Err(Error::Forbidden("hidden"));
        }
        let tz = self.settings.default_tz.clone();
        self.db
            .write(move |tx| {
                media::update(tx, id, &r, &tz, vis, now)?;
                media::detail(tx, id)
            })
            .await
    }

    /// `POST /media/bulk`, written in chunks. `set_hidden` is [`Error::Forbidden`]
    /// unless `vis` sees hidden items (checked before anything is read).
    pub async fn bulk(
        &self,
        ids: Vec<MediaId>,
        op: BulkOp,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        if matches!(op, BulkOp::SetHidden { .. }) && !vis.sees_hidden() {
            return Err(Error::Forbidden("op"));
        }
        check_selection(&ids)?;
        let ids = dedup_preserving(&ids);
        let mut total = BulkOutcome::default();
        let queues_jobs = matches!(op, BulkOp::Enhance);
        let op = Arc::new(op);
        for chunk in ids.chunks(WRITE_CHUNK) {
            let chunk = chunk.to_vec();
            let op = op.clone();
            let tz = self.settings.default_tz.clone();
            let o = self
                .db
                .write(move |tx| media::bulk(tx, &chunk, &op, &tz, vis, now))
                .await?;
            total.extend(o);
        }
        if queues_jobs {
            self.db.notify_jobs();
        }
        Ok(bulk_result(total))
    }

    /// `PUT /media/{id}/edits`.
    pub async fn put_edits(
        &self,
        id: MediaId,
        edits: Edits,
        expected_rev: Option<u32>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<EditsResponse> {
        self.db
            .write(move |tx| media::put_edits(tx, id, &edits, expected_rev, vis, now))
            .await
    }

    /// `DELETE /media/{id}/edits`.
    pub async fn revert_edits(
        &self,
        id: MediaId,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<EditsResponse> {
        self.db
            .write(move |tx| media::revert_edits(tx, id, vis, now))
            .await
    }

    async fn chunked<F>(&self, ids: Vec<MediaId>, f: F) -> Result<BulkOutcome>
    where
        F: Fn(&rusqlite::Connection, &[MediaId]) -> Result<BulkOutcome> + Send + Sync + 'static,
    {
        check_selection(&ids)?;
        let ids = dedup_preserving(&ids);
        let f = Arc::new(f);
        let mut total = BulkOutcome::default();
        for chunk in ids.chunks(WRITE_CHUNK) {
            let chunk = chunk.to_vec();
            let f = f.clone();
            total.extend(self.db.write(move |tx| f(tx, &chunk)).await?);
        }
        Ok(total)
    }

    /// `POST /media/trash`.
    pub async fn trash(
        &self,
        sel: MediaSelection,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        self.chunked(sel.media, move |tx, c| media::trash(tx, c, vis, now))
            .await
            .map(bulk_result)
    }

    /// `POST /media/restore`.
    pub async fn restore(
        &self,
        sel: MediaSelection,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        self.chunked(sel.media, move |tx, c| media::restore(tx, c, vis, now))
            .await
            .map(bulk_result)
    }

    async fn delete_and_dispose(
        &self,
        ids: Vec<MediaId>,
        only_trashed: bool,
        dispose: Option<Dispose>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        check_selection(&ids)?;
        let ids = dedup_preserving(&ids);
        let mut total = BulkOutcome::default();
        for chunk in ids.chunks(WRITE_CHUNK) {
            let chunk = chunk.to_vec();
            // Removal moves files first: an item whose files cannot be moved stays in the
            // library (reported as skipped) instead of leaving an orphaned file behind a
            // deleted row; a moved file is recoverable from the trash directory, and a
            // file already gone counts as moved, so a retry finishes the job.
            //
            // Purge deletes the rows first and unlinks afterwards: unlinking is final,
            // and only the row deletion checks atomically that the item is still in the
            // trash (a concurrent restore must not lose its files). An unlink failure
            // leaves an orphaned file whose hash is in `ignored_hashes`; it is logged.
            let mut planned = std::collections::HashSet::new();
            let mut moved: Vec<(MediaId, Moved)> = Vec::new();
            // `delete_vis`: who decides what may be deleted. With a removal plan, the
            // plan did (with `vis`) and its moved items are deleted as planned — an item
            // hidden meanwhile must not be skipped with its files already moved.
            let (to_delete, mut skipped, delete_vis) = match dispose {
                None | Some(Dispose::Unlink) => (chunk, Vec::new(), vis),
                Some(Dispose::MoveToTrash) => {
                    let plan = self
                        .db
                        .read(move |tx| media::removal_plan(tx, &chunk, only_trashed, vis))
                        .await?;
                    let files = self.files.clone();
                    let items = plan.items;
                    planned.extend(items.iter().flat_map(|(_, l)| l.iter().cloned()));
                    let (done, failed) =
                        tokio::task::spawn_blocking(move || move_files_to_trash(&*files, items))
                            .await
                            .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                    let mut skipped = plan.skipped;
                    skipped.extend(failed);
                    let ids = done.iter().map(|(id, _)| *id).collect();
                    moved = done;
                    (ids, skipped, Visibility::All)
                }
            };
            let hook = self.on_deleted.clone();
            let deleted = match self
                .db
                .write(move |tx| {
                    let deleted =
                        media::delete_rows(tx, &to_delete, only_trashed, delete_vis, now)?;
                    if let Some(hook) = &hook
                        && !deleted.removed.is_empty()
                    {
                        hook(tx, &deleted.removed, now)?;
                    }
                    Ok(deleted)
                })
                .await
            {
                Ok(d) => d,
                Err(e) => {
                    // The rows stay: put their files back where they reference them.
                    let files = self.files.clone();
                    tokio::task::spawn_blocking(move || {
                        for (id, m) in moved {
                            put_back(&*files, id, m);
                        }
                    })
                    .await
                    .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                    return Err(e);
                }
            };
            skipped.extend(deleted.skipped);
            match dispose {
                Some(Dispose::Unlink) => {
                    let files = self.files.clone();
                    let locations = deleted.files;
                    tokio::task::spawn_blocking(move || unlink_files(&*files, &locations))
                        .await
                        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                }
                Some(Dispose::MoveToTrash) => {
                    // Files attached between the plan and the deletion (a concurrent new
                    // version) are moved now; their rows are gone, so this is best effort.
                    let late: Vec<FileLocation> = deleted
                        .files
                        .into_iter()
                        .filter(|l| !planned.contains(l))
                        .collect();
                    if !late.is_empty() {
                        let files = self.files.clone();
                        tokio::task::spawn_blocking(move || {
                            for loc in &late {
                                if let Err(e) = files.move_to_trash(loc)
                                    && e.kind() != std::io::ErrorKind::NotFound
                                {
                                    tracing::warn!(path = %loc.display_path().display(), error = %e, "cannot move a late file of removed media to the trash; it is orphaned");
                                }
                            }
                        })
                        .await
                        .map_err(|e| Error::Io(std::io::Error::other(e)))?;
                    }
                }
                None => {}
            }
            total.extend(BulkOutcome {
                changed: deleted.removed,
                skipped,
            });
        }
        Ok(bulk_result(total))
    }

    /// `POST /media/remove`: with `delete_files`, moves each item's files to the server
    /// trash directory (all or nothing per item), then deletes the rows of the moved
    /// items; hashes go to `ignored_hashes` either way.
    pub async fn remove(
        &self,
        ids: Vec<MediaId>,
        delete_files: bool,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        let dispose = delete_files.then_some(Dispose::MoveToTrash);
        self.delete_and_dispose(ids, false, dispose, vis, now).await
    }

    /// `POST /media/purge`: permanently deletes trashed items and unlinks their files.
    /// Items not in the trash are skipped.
    pub async fn purge(
        &self,
        sel: MediaSelection,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        self.delete_and_dispose(sel.media, true, Some(Dispose::Unlink), vis, now)
            .await
    }

    /// `POST /media/{id}/duplicate`: copies the master file next to itself and inserts
    /// a media row for the copy.
    pub async fn duplicate(
        &self,
        id: MediaId,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<MediaDetail> {
        let master = self
            .db
            .read(move |tx| {
                media::require_visible(tx, id, vis)?;
                media::master_file(tx, id)
            })
            .await?;
        let files = self.files.clone();
        let loc = master.location.clone();
        let rel = tokio::task::spawn_blocking(move || files.copy_beside(&loc))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?
            .map_err(map_open_error)?;
        let rel_for_tx = rel.clone();
        let inserted = self
            .db
            .write(move |tx| {
                let new = media::insert_duplicate(tx, id, &rel_for_tx, now)?;
                media::detail(tx, new)
            })
            .await;
        if inserted.is_err() {
            // A reconcile or Shotwell import may have adopted the copy in the meantime
            // (the insert then failed on its path): its row owns the file now. The
            // check and the unlink share one write so no adopter commits in between.
            let files = self.files.clone();
            let copy = FileLocation {
                root: master.location.root.clone(),
                rel_path: rel,
            };
            let sha = master.sha256;
            let cleanup = self
                .db
                .write(move |tx| -> Result<()> {
                    let adopted = media::location_adopted(tx, &copy, sha.as_ref())?;
                    if !adopted
                        && let Err(e) = files.remove(&copy)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        tracing::warn!(path = %copy.display_path().display(), error = %e, "cannot remove the copy of a failed duplicate; it is orphaned");
                    }
                    Ok(())
                })
                .await;
            if let Err(e) = cleanup {
                tracing::warn!(error = %e, "cannot clean up after a failed duplicate");
            }
        }
        inserted
    }

    // --- file access ---

    /// Opens a stored file (blocking open on a blocking thread). A missing file is
    /// [`Error::Offline`].
    pub async fn open(&self, file: &StoredFile) -> Result<std::fs::File> {
        let files = self.files.clone();
        let loc = file.location.clone();
        tokio::task::spawn_blocking(move || files.open(&loc))
            .await
            .map_err(|e| Error::Io(std::io::Error::other(e)))?
            .map_err(map_open_error)
    }

    /// The master file of an item.
    pub async fn master(&self, id: MediaId, vis: Visibility) -> Result<StoredFile> {
        self.db
            .read(move |tx| {
                media::require_visible(tx, id, vis)?;
                media::master_file(tx, id)
            })
            .await
    }

    /// The current rendition of an item as downloads deliver it
    /// ([`media::delivered_current`]: a video is always its stored file).
    pub async fn current(&self, id: MediaId, vis: Visibility) -> Result<CurrentFile> {
        self.db
            .read(move |tx| {
                media::require_visible(tx, id, vis)?;
                media::delivered_current(tx, id)
            })
            .await
    }

    /// The producer request for `kind` of item `id` (`unedited`: without the saved
    /// edits). [`DerivativeKind::Stream`] of a photo addresses its Live Photo movie and
    /// is `Invalid` for a photo without one.
    async fn derivative_request(
        &self,
        id: MediaId,
        kind: DerivativeKind,
        unedited: bool,
        vis: Visibility,
    ) -> Result<DerivativeRequest> {
        Ok(self
            .derivative_request_with(id, kind, unedited, vis, |_| Ok(()))
            .await?
            .0)
    }

    /// Like [`Library::derivative_request`], also returning what `extra` reads in the
    /// same read transaction.
    async fn derivative_request_with<T: Send + 'static>(
        &self,
        id: MediaId,
        kind: DerivativeKind,
        unedited: bool,
        vis: Visibility,
        extra: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T> + Send + 'static,
    ) -> Result<(DerivativeRequest, T)> {
        let (detail, current, live, extra) = self
            .db
            .read(move |tx| {
                media::require_visible(tx, id, vis)?;
                Ok::<_, Error>((
                    media::detail(tx, id)?,
                    media::current_file(tx, id)?,
                    media::live_movie(tx, id)?,
                    extra(tx)?,
                ))
            })
            .await?;
        let (mut source, edits) = match current {
            CurrentFile::Stored(s) => (s, None),
            CurrentFile::Render { source, edits, .. } => (source, Some(edits)),
        };
        if kind == DerivativeKind::Stream && detail.summary.kind != MediaKind::Video {
            match live {
                Some((_, movie)) => source = movie,
                None => return Err(Error::invalid("id", "not a video or Live Photo")),
            }
        }
        let req = DerivativeRequest {
            media_id: id,
            kind,
            edits_rev: detail.summary.edits_rev,
            edits: if unedited { None } else { edits },
            unedited,
            source: source.location,
            detail: Box::new(detail),
        };
        Ok((req, extra))
    }

    /// Asks the derivative producer for `kind` of item `id`; also returns the item's
    /// current `edits_rev` (cache validator). [`DerivativeKind::Stream`] of a photo
    /// serves its Live Photo movie and is `Invalid` without one.
    pub async fn derive(
        &self,
        id: MediaId,
        kind: DerivativeKind,
        vis: Visibility,
    ) -> Result<(Derivative, u32)> {
        self.derive_with(id, kind, false, vis).await
    }

    /// Like [`Library::derive`]; `unedited` renders the current file without the saved
    /// edits (the editor's starting point).
    pub async fn derive_with(
        &self,
        id: MediaId,
        kind: DerivativeKind,
        unedited: bool,
        vis: Visibility,
    ) -> Result<(Derivative, u32)> {
        let req = self.derivative_request(id, kind, unedited, vis).await?;
        let edits_rev = req.edits_rev;
        let d = self
            .derivatives
            .derive(req)
            .await
            .map_err(derivative_error)?;
        Ok((d, edits_rev))
    }

    /// `POST /media/{id}/edits/enhance`: Shotwell's auto-enhance adjustments computed
    /// from the unedited current file (photos only).
    pub async fn enhance(&self, id: MediaId, vis: Visibility) -> Result<Adjustments> {
        let (_, adjustments) = self.enhance_raw(id, vis).await?;
        adjustments.map_err(derivative_error)
    }

    /// Like [`Library::enhance`], also returning the source the request was built from
    /// (read in the same transaction) and keeping the producer's error apart (the
    /// `enhance` job tells a permanent failure from a transient one).
    pub(crate) async fn enhance_raw(
        &self,
        id: MediaId,
        vis: Visibility,
    ) -> Result<(
        media::EnhanceSource,
        std::result::Result<Adjustments, DerivativeError>,
    )> {
        let (req, from) = self
            .derivative_request_with(
                id,
                DerivativeKind::Preview { webp: false },
                true,
                vis,
                move |tx| media::enhance_source(tx, id)?.ok_or(Error::NotFound("media")),
            )
            .await?;
        if req.detail.summary.kind != MediaKind::Photo {
            return Err(Error::invalid("id", "not a photo"));
        }
        Ok((from, self.derivatives.enhance(req).await))
    }

    /// `POST /media/{id}/render-preview`: renders an unsaved edit state (photos only),
    /// JPEG bytes, never cached.
    pub async fn render_unsaved(
        &self,
        id: MediaId,
        edits: Edits,
        max_edge: u32,
        vis: Visibility,
    ) -> Result<Arc<[u8]>> {
        edits
            .validate()
            .map_err(|e| Error::invalid("edits", e.to_string()))?;
        let mut req = self
            .derivative_request(id, DerivativeKind::Preview { webp: false }, true, vis)
            .await?;
        if req.detail.summary.kind != MediaKind::Photo {
            return Err(Error::invalid("id", "not a photo"));
        }
        req.edits = (!edits.is_identity()).then_some(edits);
        self.derivatives
            .render_unsaved(req, max_edge)
            .await
            .map_err(derivative_error)
    }

    /// An attached file of an item and its role (`GET /media/{id}/files/{file_id}`).
    pub async fn attached_file(
        &self,
        id: MediaId,
        file: MediaFileId,
        vis: Visibility,
    ) -> Result<(FileRole, StoredFile)> {
        self.db
            .read(move |tx| media::attached_file(tx, id, file, vis))
            .await
    }

    /// `GET /media/tags`: the explicit tags of each existing item (visible to `vis`),
    /// in request order.
    pub async fn media_tags(&self, ids: Vec<MediaId>, vis: Visibility) -> Result<Vec<MediaTags>> {
        if ids.len() > MEDIA_TAGS_MAX_IDS {
            return Err(Error::invalid(
                "ids",
                format!("at most {MEDIA_TAGS_MAX_IDS} ids per request"),
            ));
        }
        let ids = dedup_preserving(&ids);
        self.db
            .read(move |tx| {
                let tree = tags::TagTree::load(tx)?;
                let mut out = Vec::with_capacity(ids.len());
                for id in ids {
                    if crate::query::media_exists(tx, id, vis)? {
                        out.push(MediaTags {
                            media_id: id,
                            tags: tags::tags_of(tx, &tree, id)?,
                        });
                    }
                }
                Ok(out)
            })
            .await
    }

    /// Resolves the archive members of an export. Unknown ids and missing files of
    /// entries to render fail here, before anything is streamed; the renders
    /// themselves are produced by [`Library::export_stream`] while streaming, one
    /// entry at a time.
    ///
    /// `original` sends every master as stored. `current` sends a photo's current
    /// file as stored unless it must be rendered: when it is edited, when any of
    /// `format`, `max_dimension`, `max_width`, `max_height` or `quality` is given, when
    /// `include_metadata` is off, when the current file is a camera RAW, or when the
    /// library's location differs from the file's
    /// ([`media::location_differs_from_file`]). Videos are always sent as stored.
    pub async fn export_entries(
        &self,
        ids: Vec<MediaId>,
        options: ExportOptions,
        vis: Visibility,
    ) -> Result<Vec<ZipEntry>> {
        check_selection(&ids)?;
        let ids = dedup_preserving(&ids);
        let render = DerivativeKind::export(&options);
        let ext = crate::ingest::derive::output_format(options.format).extension();
        let convert = options.format.is_some()
            || options.max_dimension.is_some()
            || options.max_width.is_some()
            || options.max_height.is_some()
            || options.quality.is_some()
            || !options.include_metadata;
        let mut names = Vec::with_capacity(ids.len());
        let mut sources = Vec::with_capacity(ids.len());
        let mut times = Vec::with_capacity(ids.len());
        let mut to_check = Vec::new();
        for chunk in ids.chunks(WRITE_CHUNK) {
            let chunk = chunk.to_vec();
            let variant = options.variant;
            let rows = self
                .db
                .read(move |tx| {
                    let mut out = Vec::with_capacity(chunk.len());
                    for id in chunk {
                        let summary = crate::rows::summaries_by_ids(tx, &[id])?;
                        // A hidden item does not exist for a caller that does not see it.
                        let Some(s) = summary
                            .into_iter()
                            .next()
                            .filter(|s| vis.sees_hidden() || !s.hidden)
                        else {
                            return Err(Error::invalid("media", format!("no media {id}")));
                        };
                        let file = match variant {
                            DownloadVariant::Original => {
                                CurrentFile::Stored(media::master_file(tx, id)?)
                            }
                            DownloadVariant::Current => media::delivered_current(tx, id)?,
                        };
                        let rendered = match &file {
                            CurrentFile::Render { .. } => true,
                            CurrentFile::Stored(f) => {
                                variant == DownloadVariant::Current
                                    && s.kind == MediaKind::Photo
                                    && (convert
                                        || f.format == MediaFormat::Raw
                                        || media::location_differs_from_file(tx, id)?)
                            }
                        };
                        let master = if rendered {
                            Some((media::master_file(tx, id)?, media::location(tx, id)?))
                        } else {
                            None
                        };
                        out.push((id, s, file, master));
                    }
                    Ok(out)
                })
                .await?;
            for (id, summary, file, master) in rows {
                let (stored, edits) = match file {
                    CurrentFile::Stored(s) => (s, None),
                    CurrentFile::Render { source, edits, .. } => (source, Some(edits)),
                };
                match master {
                    None => {
                        names.push(stored.file_name.clone());
                        sources.push(EntrySource::Library(stored.location));
                    }
                    Some((master, location)) => {
                        let (stem, _) = split_name(&stored.file_name);
                        names.push(format!("{stem}.{ext}"));
                        if master.location != stored.location {
                            to_check.push(master.location.clone());
                        }
                        to_check.push(stored.location.clone());
                        // The rendition as resolved now, whatever changes while the
                        // archive streams.
                        sources.push(EntrySource::Render(Box::new(ExportRender {
                            media_id: id,
                            kind: render,
                            master,
                            source: stored.location,
                            edits,
                            edits_rev: summary.edits_rev,
                            taken: summary.taken_at,
                            location,
                        })));
                    }
                }
                times.push(summary.taken_at.map(|t| t.local));
            }
        }
        self.check_present(to_check).await?;
        Ok(unique_names(names)
            .into_iter()
            .zip(sources)
            .zip(times)
            .map(|((name, source), modified)| ZipEntry {
                name,
                modified,
                source,
            })
            .collect())
    }

    /// Fails with [`Error::Offline`] unless every file in `locations` can be opened.
    async fn check_present(&self, locations: Vec<FileLocation>) -> Result<()> {
        if locations.is_empty() {
            return Ok(());
        }
        let files = self.files.clone();
        tokio::task::spawn_blocking(move || {
            locations
                .iter()
                .try_for_each(|loc| files.open(loc).map(drop))
        })
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
        .map_err(map_open_error)
    }

    /// The ZIP archive of `entries` ([`Library::export_entries`]) as a byte stream;
    /// rendered entries are produced from their resolved requests when the stream
    /// reaches them. An entry that cannot be produced or read ends the stream with that
    /// error ([`zip_stream`]).
    pub fn export_stream(
        &self,
        entries: Vec<ZipEntry>,
    ) -> impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>> + Send + 'static {
        let derivatives = self.derivatives.clone();
        let render: RenderEntry = Arc::new(move |req| {
            let derivatives = derivatives.clone();
            Box::pin(async move {
                derivatives
                    .render_export(req)
                    .await
                    .map(|d| d.path)
                    .map_err(|e| std::io::Error::other(derivative_error(e)))
            }) as RenderFuture
        });
        zip_stream(entries, self.files.clone(), Some(render))
    }

    // --- events ---

    /// `GET /events`.
    pub async fn list_events(
        &self,
        q: Option<String>,
        order: SortOrder,
        limit: u32,
        cursor: Option<Cursor>,
    ) -> Result<Page<EventInfo>> {
        self.db
            .read(move |tx| events::list(tx, q.as_deref(), order, limit, cursor.as_ref()))
            .await
    }

    /// `GET /events/{id}`.
    pub async fn event(&self, id: EventId) -> Result<EventInfo> {
        self.db.read(move |tx| events::get(tx, id)).await
    }

    /// `POST /events`.
    pub async fn create_event(
        &self,
        name: Option<String>,
        comment: Option<String>,
        media: Vec<MediaId>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<EventInfo> {
        check_selection(&media)?;
        self.db
            .write(move |tx| {
                let id = events::create(tx, name.as_deref(), comment.as_deref(), &media, vis, now)?;
                events::get(tx, id)
            })
            .await
    }

    /// `PATCH /events/{id}`.
    pub async fn update_event(
        &self,
        id: EventId,
        r: UpdateEventRequest,
        now: Timestamp,
    ) -> Result<EventInfo> {
        self.db
            .write(move |tx| {
                events::update(tx, id, &r, now)?;
                events::get(tx, id)
            })
            .await
    }

    /// `DELETE /events/{id}`.
    pub async fn delete_event(&self, id: EventId, now: Timestamp) -> Result<()> {
        self.db.write(move |tx| events::delete(tx, id, now)).await
    }

    /// `POST /events/merge`.
    pub async fn merge_events(
        &self,
        ids: Vec<EventId>,
        into: EventId,
        now: Timestamp,
    ) -> Result<EventInfo> {
        self.db
            .write(move |tx| {
                events::merge(tx, &ids, into, now)?;
                events::get(tx, into)
            })
            .await
    }

    /// `POST /events/{id}/split`.
    pub async fn split_event(
        &self,
        id: EventId,
        media: Vec<MediaId>,
        name: Option<String>,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<EventInfo> {
        check_selection(&media)?;
        self.db
            .write(move |tx| {
                let new = events::split(tx, id, &media, name.as_deref(), vis, now)?;
                events::get(tx, new)
            })
            .await
    }

    /// `POST /events/{id}/primary`.
    pub async fn set_event_primary(
        &self,
        id: EventId,
        media: MediaId,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<EventInfo> {
        self.db
            .write(move |tx| {
                events::set_primary(tx, id, media, vis, now)?;
                events::get(tx, id)
            })
            .await
    }

    // --- tags ---

    /// `GET /tags`.
    pub async fn list_tags(&self) -> Result<Vec<TagInfo>> {
        self.db.read(|tx| tags::list(tx)).await
    }

    /// `POST /tags`: the tag and whether it was created.
    pub async fn create_tag(&self, r: CreateTagRequest, now: Timestamp) -> Result<(TagInfo, bool)> {
        self.db.write(move |tx| tags::create(tx, &r, now)).await
    }

    /// `PATCH /tags/{id}`.
    pub async fn update_tag(
        &self,
        id: TagId,
        r: UpdateTagRequest,
        now: Timestamp,
    ) -> Result<TagInfo> {
        self.db.write(move |tx| tags::update(tx, id, &r, now)).await
    }

    /// `DELETE /tags/{id}`.
    pub async fn delete_tag(&self, id: TagId, now: Timestamp) -> Result<()> {
        self.db.write(move |tx| tags::delete(tx, id, now)).await
    }

    /// `POST /tags/merge`.
    pub async fn merge_tags(
        &self,
        ids: Vec<TagId>,
        into: TagId,
        now: Timestamp,
    ) -> Result<TagInfo> {
        self.db
            .write(move |tx| tags::merge(tx, &ids, into, now))
            .await
    }

    /// `POST /tags/{id}/attach|detach`, written in chunks.
    pub async fn attach_tag(
        &self,
        tag: TagId,
        sel: MediaSelection,
        attach: bool,
        vis: Visibility,
        now: Timestamp,
    ) -> Result<BulkResult> {
        self.chunked(sel.media, move |tx, c| {
            let (changed, skipped) = tags::attach_one(tx, tag, c, attach, vis, now)?;
            Ok(BulkOutcome { changed, skipped })
        })
        .await
        .map(bulk_result)
    }

    // --- saved searches ---

    /// `GET /searches`.
    pub async fn list_searches(&self) -> Result<Vec<SavedSearch>> {
        self.db.read(|tx| searches::list(tx)).await
    }

    /// `GET /searches/{id}`.
    pub async fn search(&self, id: SavedSearchId) -> Result<SavedSearch> {
        self.db.read(move |tx| searches::get(tx, id)).await
    }

    /// `POST /searches`.
    pub async fn create_search(
        &self,
        r: CreateSearchRequest,
        now: Timestamp,
    ) -> Result<SavedSearch> {
        self.db.write(move |tx| searches::create(tx, &r, now)).await
    }

    /// `PATCH /searches/{id}`.
    pub async fn update_search(
        &self,
        id: SavedSearchId,
        r: UpdateSearchRequest,
        now: Timestamp,
    ) -> Result<SavedSearch> {
        self.db
            .write(move |tx| searches::update(tx, id, &r, now))
            .await
    }

    /// `DELETE /searches/{id}`.
    pub async fn delete_search(&self, id: SavedSearchId, now: Timestamp) -> Result<()> {
        self.db.write(move |tx| searches::delete(tx, id, now)).await
    }

    // --- rolls, duplicates ---

    /// `GET /rolls`.
    pub async fn list_rolls(&self, limit: u32, cursor: Option<Cursor>) -> Result<Page<ImportRoll>> {
        self.db
            .read(move |tx| rolls::list(tx, limit, cursor.as_ref()))
            .await
    }

    /// `GET /duplicates`.
    pub async fn list_duplicates(
        &self,
        limit: u32,
        cursor: Option<Cursor>,
        vis: Visibility,
    ) -> Result<Page<DuplicateGroup>> {
        self.db
            .read(move |tx| duplicates::list(tx, limit, cursor.as_ref(), vis))
            .await
    }
}

fn derivative_error(e: DerivativeError) -> Error {
    match e {
        DerivativeError::Unavailable(m) | DerivativeError::Failed(m) => {
            Error::DerivativeUnavailable(m)
        }
        DerivativeError::Busy(m) => Error::DerivativeUnavailable(format!("busy: {m}")),
        DerivativeError::Offline => Error::Offline,
    }
}

/// What happens to the files of deleted media.
#[derive(Debug, Clone, Copy)]
enum Dispose {
    MoveToTrash,
    Unlink,
}

/// Moves the files of each item to the trash directory; returns the items whose files
/// are all gone from the library and those with a file that could not be moved. An
/// item is moved all or nothing: after a failure its files already moved are put
/// back (best effort, logged), so a skipped item keeps its file set.
fn move_files_to_trash(
    files: &dyn LibraryFiles,
    items: Vec<(MediaId, Vec<FileLocation>)>,
) -> (Vec<(MediaId, Moved)>, Vec<MediaId>) {
    let mut done = Vec::with_capacity(items.len());
    let mut failed = Vec::new();
    for (id, locations) in items {
        let mut moved: Moved = Vec::new();
        let mut ok = true;
        for loc in locations {
            match files.move_to_trash(&loc) {
                Ok(trash_rel) => moved.push((trash_rel, loc)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    tracing::debug!(path = %loc.display_path().display(), "file of removed media already gone");
                }
                Err(e) => {
                    tracing::warn!(media = %id, path = %loc.display_path().display(), error = %e, "cannot move a file to the trash; the item stays in the library");
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            done.push((id, moved));
        } else {
            put_back(files, id, moved);
            failed.push(id);
        }
    }
    (done, failed)
}

/// Files moved to the trash directory: `(path in the trash, original location)`.
type Moved = Vec<(String, FileLocation)>;

/// Undoes moves to the trash directory, newest first (best effort, logged).
fn put_back(files: &dyn LibraryFiles, id: MediaId, moved: Moved) {
    for (trash_rel, loc) in moved.into_iter().rev() {
        if let Err(e) = files.restore_from_trash(&trash_rel, &loc) {
            tracing::error!(media = %id, path = %loc.display_path().display(), trash_path = %trash_rel, error = %e, "cannot put a file back from the trash directory");
        }
    }
}

/// Unlinks the files of purged media (rows already deleted); failures are logged.
fn unlink_files(files: &dyn LibraryFiles, locations: &[FileLocation]) {
    for loc in locations {
        match files.remove(loc) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(path = %loc.display_path().display(), "file of purged media already gone");
            }
            Err(e) => {
                tracing::warn!(path = %loc.display_path().display(), error = %e, "cannot unlink a file of purged media; it is orphaned");
            }
        }
    }
}

/// Removes repeated ids, keeping the first occurrence's position.
fn dedup_preserving(ids: &[MediaId]) -> Vec<MediaId> {
    let mut seen = std::collections::HashSet::with_capacity(ids.len());
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}
