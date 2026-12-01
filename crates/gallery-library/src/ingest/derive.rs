//! [`MediaDerivatives`]: the [`DerivativeSource`] behind `thumb`/`preview`/`stream`/
//! `download?variant=current`, on top of [`gallery_media::Derivatives`] (cache lookup,
//! single-flight per cache key, sandboxed worker). Items imported from Shotwell have no
//! SHA-256 until the backfill reaches them; the first derivative request computes and
//! stores it (single-flight per item).

use std::sync::Arc;

use gallery_db::jobs::{self, NewJob, priority};
use gallery_media::derive::{OutputFormat, Variant};
use gallery_media::metadata::exif_out::ExifFacts;
use gallery_media::singleflight::SingleFlight;
use gallery_media::video::Playability;
use gallery_media::{ErrorKind, ProduceError, Source, WorkerError};
use gallery_types::GeoPoint;
use gallery_types::api::media::ExportFormat;
use gallery_types::time::TakenAt;
use gallery_types::{
    ChangeEntity, ChangeOp, MediaFormat, MediaId, MediaKind, Sha256Digest, Timestamp,
};
use rusqlite::params;

use super::commit::kinds;
use super::{Ingest, IngestError, TRANSCODE_MAX_EDGE};
use crate::derivatives::{
    Derivative, DerivativeError, DerivativeKind, DerivativeRequest, DerivativeSource, DeriveFuture,
    EnhanceFuture, ExportRender, RenderFuture,
};
use crate::files::FileLocation;
use crate::media::StoredFile;

/// Default JPEG quality of full renders.
const FULL_QUALITY: u8 = 92;

/// The derivative producer installed in the library facade.
#[derive(Clone)]
pub struct MediaDerivatives {
    ingest: Ingest,
    sha_flights: Arc<SingleFlight<Result<Sha256Digest, String>>>,
}

impl std::fmt::Debug for MediaDerivatives {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaDerivatives").finish_non_exhaustive()
    }
}

/// Maps a producer failure (the media agent's contract): a missing source is offline,
/// worker trouble is temporary, everything else failed.
pub fn produce_error(e: ProduceError) -> DerivativeError {
    match e {
        ProduceError::Worker(WorkerError::Remote(r)) if r.kind == ErrorKind::NotFound => {
            DerivativeError::Offline
        }
        ProduceError::Worker(WorkerError::Spawn(m)) => DerivativeError::Unavailable(m),
        ProduceError::Worker(e @ WorkerError::Timeout(_)) => {
            DerivativeError::Unavailable(e.to_string())
        }
        ProduceError::Busy => DerivativeError::Busy("too many renders in progress".into()),
        other => DerivativeError::Failed(other.to_string()),
    }
}

/// Media type of a stored video for direct streaming.
fn video_type(format: MediaFormat) -> &'static str {
    match format {
        MediaFormat::Webm => "video/webm",
        MediaFormat::Mov => "video/quicktime",
        _ => "video/mp4",
    }
}

impl MediaDerivatives {
    /// A producer over the ingest service's worker pool and cache.
    pub fn new(ingest: Ingest) -> Self {
        Self {
            ingest,
            sha_flights: Arc::new(SingleFlight::new()),
        }
    }

    /// The ingest service behind it.
    pub fn ingest(&self) -> &Ingest {
        &self.ingest
    }

    /// The master file's SHA-256, computing and storing it when missing.
    pub async fn master_sha256(
        &self,
        id: MediaId,
        master: &StoredFile,
        now: Timestamp,
    ) -> Result<Sha256Digest, DerivativeError> {
        if let Some(s) = master.sha256 {
            return Ok(s);
        }
        let loc = master.location.clone();
        let ingest = self.ingest.clone();
        self.sha_flights
            .run(&format!("media:{id}"), || async move {
                let file = loc.clone();
                let d = ingest
                    .cpu()
                    .run(move || -> std::io::Result<super::Digests> {
                        super::hash::hash_reader(crate::files::open_beneath(&file)?)
                    })
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| {
                        if e.kind() == std::io::ErrorKind::NotFound {
                            "offline".to_owned()
                        } else {
                            e.to_string()
                        }
                    })?;
                let sha = d.sha256;
                ingest
                    .db()
                    .write(move |tx| store_sha256(tx, id, &d, now))
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(sha)
            })
            .await
            .map_err(|m| {
                if m == "offline" {
                    DerivativeError::Offline
                } else {
                    DerivativeError::Failed(m)
                }
            })
    }

    async fn master(&self, id: MediaId) -> Result<StoredFile, DerivativeError> {
        self.ingest
            .db()
            .read(move |tx| crate::media::master_file(tx, id))
            .await
            .map_err(|e| match e {
                crate::Error::NotFound(_) => DerivativeError::Failed("media not found".into()),
                other => DerivativeError::Unavailable(other.to_string()),
            })
    }

    /// The media-crate source of an item rendered from `current` with `edits`.
    pub async fn source(
        &self,
        id: MediaId,
        kind: MediaKind,
        current: &FileLocation,
        edits: Option<gallery_types::Edits>,
        edits_rev: u32,
        now: Timestamp,
    ) -> Result<(Source, StoredFile), DerivativeError> {
        let master = self.master(id).await?;
        // Files may live in roots registered after start (Shotwell companion roots).
        self.ingest
            .media()
            .allow_read_paths(&[master.location.root.clone(), current.root.clone()]);
        let sha256 = self.master_sha256(id, &master, now).await?;
        let development = (current != &master.location).then(|| current.display_path());
        Ok((
            Source {
                sha256,
                edits_rev: i64::from(edits_rev),
                kind,
                input: master.location.display_path(),
                development,
                edits,
            },
            master,
        ))
    }

    /// The browser-playable form of `file` (a video master or a Live Photo movie)
    /// whose content hash is `sha256`: the cached transcode, the file itself when
    /// browsers play it, else the item's `transcode` job is queued and the answer is
    /// `Unavailable`.
    async fn stream(
        &self,
        sha256: &Sha256Digest,
        file: &StoredFile,
        id: MediaId,
    ) -> Result<Derivative, DerivativeError> {
        let media = self.ingest.media();
        if let Some(p) = media
            .cached_transcode(sha256, TRANSCODE_MAX_EDGE)
            .map_err(produce_error)?
        {
            return Ok(Derivative {
                path: p,
                content_type: "video/mp4".into(),
                etag: Some(format!("\"stream-{sha256}\"")),
                library_file: None,
            });
        }
        self.ingest
            .media()
            .allow_read_paths(std::slice::from_ref(&file.location.root));
        let direct = match file.format {
            MediaFormat::Mp4 | MediaFormat::Mov | MediaFormat::Webm => {
                let (_, play) = media
                    .metadata(&file.location.display_path())
                    .await
                    .map_err(produce_error)?;
                matches!(play, Some(Playability::Direct))
            }
            _ => false,
        };
        if direct {
            // Re-check beneath the root (no symlink escapes) before handing out a path.
            let loc = file.location.clone();
            tokio::task::spawn_blocking(move || crate::files::open_beneath(&loc).map(drop))
                .await
                .map_err(|e| DerivativeError::Unavailable(e.to_string()))?
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        DerivativeError::Offline
                    } else {
                        DerivativeError::Failed(e.to_string())
                    }
                })?;
            return Ok(Derivative {
                path: file.location.display_path(),
                content_type: video_type(file.format).into(),
                etag: Some(format!("\"sha256-{sha256}\"")),
                library_file: Some(file.location.clone()),
            });
        }
        // Not playable and not transcoded yet: make sure the job runs soon.
        let job = NewJob {
            kind: kinds::TRANSCODE.into(),
            key: format!("media:{id}"),
            payload: serde_json::json!({ "media_id": id }),
            priority: priority::INTERACTIVE,
            run_after: None,
            max_attempts: 5,
        };
        let db = self.ingest.db().clone();
        let now = Timestamp::now();
        if let Err(e) = db.write(move |tx| jobs::enqueue(tx, &job, now)).await {
            tracing::warn!(error = %e, "cannot enqueue a transcode");
        }
        db.notify_jobs();
        Err(DerivativeError::Unavailable(
            "the browser-playable version is being prepared".into(),
        ))
    }

    /// The Live Photo movie of a photo, with its content hash (computed and stored
    /// when missing).
    async fn live_movie(&self, id: MediaId) -> Result<(Sha256Digest, StoredFile), DerivativeError> {
        let found = self
            .ingest
            .db()
            .read(move |tx| crate::media::live_movie(tx, id))
            .await
            .map_err(|e| DerivativeError::Unavailable(e.to_string()))?;
        let Some((fid, movie)) = found else {
            return Err(DerivativeError::Failed("no Live Photo movie".into()));
        };
        if let Some(sha) = movie.sha256 {
            return Ok((sha, movie));
        }
        let loc = movie.location.clone();
        let d = self
            .ingest
            .cpu()
            .run(move || super::hash::hash_reader(crate::files::open_beneath(&loc)?))
            .await
            .map_err(|e| DerivativeError::Unavailable(e.to_string()))?
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    DerivativeError::Offline
                } else {
                    DerivativeError::Failed(e.to_string())
                }
            })?;
        let sha = d.sha256;
        self.ingest
            .db()
            .write(move |tx| -> Result<usize, IngestError> {
                Ok(tx.execute(
                    "UPDATE media_files SET sha256 = ?2 WHERE id = ?1 AND sha256 IS NULL",
                    params![fid, sha],
                )?)
            })
            .await
            .map_err(|e| DerivativeError::Unavailable(e.to_string()))?;
        Ok((sha, movie))
    }

    async fn produce(&self, req: DerivativeRequest) -> Result<Derivative, DerivativeError> {
        let now = Timestamp::now();
        let kind = req.detail.summary.kind;
        if req.kind == DerivativeKind::Stream && kind == MediaKind::Photo {
            let (sha, movie) = self.live_movie(req.media_id).await?;
            return self.stream(&sha, &movie, req.media_id).await;
        }
        let (mut src, master) = self
            .source(
                req.media_id,
                kind,
                &req.source,
                req.edits,
                req.edits_rev,
                now,
            )
            .await?;
        if req.unedited {
            // A key no edited revision uses (revisions are ≥ 0), still distinct per
            // revision because `edits_rev` also moves when the current file changes.
            src.edits = None;
            src.edits_rev = -1 - src.edits_rev;
        }
        let variant = match req.kind {
            DerivativeKind::Thumbnail(256) => Variant::Thumb256,
            DerivativeKind::Thumbnail(512) => Variant::Thumb512,
            DerivativeKind::Thumbnail(n) => {
                return Err(DerivativeError::Failed(format!("no {n} px thumbnail")));
            }
            DerivativeKind::Preview { .. } => Variant::Preview2048,
            k @ DerivativeKind::Full { .. } => {
                full_variant(k, req.detail.summary.taken_at, req.detail.location)?
            }
            DerivativeKind::Stream => {
                return self.stream(&src.sha256, &master, req.media_id).await;
            }
        };
        self.finish(&src, variant).await
    }

    /// Renders an export entry from its snapshot ([`ExportRender`]): no database read
    /// beyond storing a missing content hash.
    async fn produce_export(&self, req: ExportRender) -> Result<Derivative, DerivativeError> {
        let variant = full_variant(req.kind, req.taken, req.location)?;
        let master = &req.master;
        self.ingest
            .media()
            .allow_read_paths(&[master.location.root.clone(), req.source.root.clone()]);
        let sha256 = self
            .master_sha256(req.media_id, master, Timestamp::now())
            .await?;
        let src = Source {
            sha256,
            edits_rev: i64::from(req.edits_rev),
            kind: MediaKind::Photo,
            input: master.location.display_path(),
            development: (req.source != master.location).then(|| req.source.display_path()),
            edits: req.edits,
        };
        self.finish(&src, variant).await
    }

    /// Produces (or finds cached) `variant` of `src`.
    async fn finish(&self, src: &Source, variant: Variant) -> Result<Derivative, DerivativeError> {
        let p = self
            .ingest
            .media()
            .derivative(src, variant)
            .await
            .map_err(produce_error)?;
        let content_type = match variant {
            Variant::Full { format, .. } => format.content_type(),
            _ => "image/jpeg",
        };
        Ok(Derivative {
            path: p.path,
            content_type: content_type.into(),
            etag: Some(format!(
                "\"{}-{}-{}\"",
                src.sha256,
                src.edits_rev,
                variant.cache_name()
            )),
            library_file: None,
        })
    }
}

impl DerivativeSource for MediaDerivatives {
    fn derive(&self, req: DerivativeRequest) -> DeriveFuture<'_> {
        Box::pin(self.produce(req))
    }

    fn render_export(&self, req: ExportRender) -> DeriveFuture<'_> {
        Box::pin(self.produce_export(req))
    }

    fn enhance(&self, req: DerivativeRequest) -> EnhanceFuture<'_> {
        Box::pin(async move {
            let (src, _) = self
                .source(
                    req.media_id,
                    req.detail.summary.kind,
                    &req.source,
                    None,
                    req.edits_rev,
                    Timestamp::now(),
                )
                .await?;
            self.ingest
                .media()
                .enhance(&src)
                .await
                .map_err(produce_error)
        })
    }

    fn render_unsaved(&self, req: DerivativeRequest, max_edge: u32) -> RenderFuture<'_> {
        Box::pin(async move {
            let (src, _) = self
                .source(
                    req.media_id,
                    req.detail.summary.kind,
                    &req.source,
                    req.edits,
                    req.edits_rev,
                    Timestamp::now(),
                )
                .await?;
            self.ingest
                .media()
                .render_unsaved(&src, max_edge, PREVIEW_QUALITY)
                .await
                .map_err(produce_error)
        })
    }
}

/// The worker variant of a [`DerivativeKind::Full`]; with `include_metadata` the
/// item's capture time and location replace the file's in the copied EXIF.
fn full_variant(
    kind: DerivativeKind,
    taken: Option<TakenAt>,
    location: Option<GeoPoint>,
) -> Result<Variant, DerivativeError> {
    let DerivativeKind::Full {
        max_dimension,
        max_width,
        max_height,
        format,
        quality,
        include_metadata,
    } = kind
    else {
        return Err(DerivativeError::Failed(format!(
            "{kind:?} is not a full render"
        )));
    };
    Ok(Variant::Full {
        max_edge: max_dimension,
        max_width,
        max_height,
        quality: quality.unwrap_or(FULL_QUALITY),
        format: output_format(format),
        exif: include_metadata.then(|| ExifFacts {
            taken: taken.map(|t| t.local),
            offset_min: taken.and_then(|t| t.offset_min),
            location,
        }),
    })
}

/// The media worker's encoding of an export format (`None`: JPEG).
pub fn output_format(format: Option<ExportFormat>) -> OutputFormat {
    match format {
        None | Some(ExportFormat::Jpeg) => OutputFormat::Jpeg,
        Some(ExportFormat::Png) => OutputFormat::Png,
        Some(ExportFormat::Tiff) => OutputFormat::Tiff,
        Some(ExportFormat::Bmp) => OutputFormat::Bmp,
    }
}

/// JPEG quality of unsaved-edit previews.
const PREVIEW_QUALITY: u8 = 85;

/// Lets the media workers read every registered root except the trash (library roots
/// and Shotwell companion roots, which may be registered while the server runs: the
/// worker's Landlock policy is fixed at its start). Failures are logged.
pub async fn allow_worker_roots(ingest: &Ingest) {
    let roots = ingest
        .db()
        .read(|tx| -> Result<Vec<String>, IngestError> {
            let mut s = tx.prepare("SELECT path FROM roots WHERE kind <> 'trash'")?;
            let v = s
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(v)
        })
        .await;
    match roots {
        Ok(paths) => {
            let paths: Vec<std::path::PathBuf> = paths.into_iter().map(Into::into).collect();
            if ingest.media().allow_read_paths(&paths) {
                tracing::info!("media workers may now read newly registered roots");
            }
        }
        Err(e) => tracing::warn!(error = %e, "cannot list library roots for the media workers"),
    }
}

/// Stores a computed SHA-256 (and the MD5 of the same pass) for an item that had none.
pub fn store_sha256(
    tx: &rusqlite::Connection,
    id: MediaId,
    d: &super::Digests,
    now: Timestamp,
) -> Result<(), IngestError> {
    let n = tx.execute(
        "UPDATE media SET sha256 = ?2, md5 = ?3 WHERE id = ?1 AND sha256 IS NULL",
        params![id, d.sha256, &d.md5[..]],
    )?;
    if n > 0 {
        gallery_db::changelog::record_change(
            tx,
            ChangeEntity::Media,
            id.0,
            ChangeOp::Update,
            gallery_db::changelog::media_scope(tx, id.0)?,
            now,
        )?;
    }
    Ok(())
}
