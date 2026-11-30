//! Derivative production for the server: cache lookup → single-flight per cache key →
//! media worker → atomic commit into the [`DerivativeCache`].
//!
//! This is the API the library's `DerivativeSource` implementation wraps:
//!
//! * thumbnails / previews / face crops / full renders of photos and videos:
//!   [`Derivatives::derivative`] (one variant) and [`Derivatives::derivatives`]
//!   (several variants from one decode, e.g. the ingest job's 256/512/2048 set);
//! * browser-playable video: [`Derivatives::cached_transcode`] (lookup only, for
//!   request handlers) and [`Derivatives::transcode`] (produces it; for the
//!   `transcode` job — it can take minutes);
//! * metadata and the playability decision: [`Derivatives::metadata`].
//!
//! The worker pool's sandbox must allow reading the source files
//! ([`SandboxPolicy::read_paths`](crate::SandboxPolicy::read_paths): the library roots)
//! and its `write_dir` must be the cache's [`scratch_dir`](DerivativeCache::scratch_dir).

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gallery_types::edits::{Adjustments, Edits};
use gallery_types::hash::Sha256Digest;
use gallery_types::media::MediaKind;

use crate::cache::{CacheKey, DerivativeCache};
use crate::client::{MediaWorkerPool, WorkerError};
use crate::derive::{OutputSpec, Variant};
use crate::metadata::Metadata;
use crate::protocol::{Request, Response};
use crate::singleflight::SingleFlight;
use crate::video::Playability;

/// Why a derivative could not be produced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProduceError {
    /// The worker failed (see [`WorkerError::Remote`] for decode/format errors).
    #[error(transparent)]
    Worker(#[from] WorkerError),
    /// Cache I/O failed.
    #[error("derivative cache: {0}")]
    Cache(String),
    /// The worker answered with something other than what was asked for.
    #[error("unexpected worker response: {0}")]
    Unexpected(String),
    /// Too many interactive renders are running; retry shortly.
    #[error("too many renders in progress")]
    Busy,
}

impl ProduceError {
    fn cache(e: io::Error) -> Self {
        Self::Cache(e.to_string())
    }
}

/// The source of a photo or video derivative.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    /// Content hash of the master file (cache key).
    pub sha256: Sha256Digest,
    /// `media.edits_rev` (cache key).
    pub edits_rev: i64,
    /// Photo (decoded and rendered) or video (poster frame).
    pub kind: MediaKind,
    /// Absolute path of the master file.
    pub input: PathBuf,
    /// Absolute path of a rendition to use instead of the master's pixels (RAW
    /// development, externally edited version).
    pub development: Option<PathBuf>,
    /// Edits to render (ignored for videos).
    pub edits: Option<Edits>,
}

/// A derivative in the cache.
#[derive(Debug, Clone, PartialEq)]
pub struct Produced {
    /// What it is.
    pub variant: Variant,
    /// Absolute path of the cached file.
    pub path: PathBuf,
}

type FlightResult = Result<Vec<Produced>, ProduceError>;

struct Inner {
    pool: MediaWorkerPool,
    /// Pool for transcodes (longer CPU and wall limits); `pool` when not set.
    transcode_pool: Option<MediaWorkerPool>,
    cache: DerivativeCache,
    flights: SingleFlight<FlightResult>,
    transcode_flights: SingleFlight<Result<PathBuf, ProduceError>>,
    unsaved_flights: SingleFlight<Result<Arc<[u8]>, ProduceError>>,
    /// Bounds concurrent [`Derivatives::render_unsaved`] renders.
    unsaved_slots: tokio::sync::Semaphore,
}

/// Concurrent renders of unsaved edits ([`Derivatives::render_unsaved`]); further
/// requests fail with [`ProduceError::Busy`] instead of queueing behind them.
pub const UNSAVED_RENDER_SLOTS: usize = 2;

/// Produces and caches derivatives through the media worker pool. Cheap to clone.
#[derive(Clone)]
pub struct Derivatives {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Derivatives {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Derivatives")
            .field("pool", &self.inner.pool)
            .field("cache", &self.inner.cache)
            .finish_non_exhaustive()
    }
}

fn variant_ext(v: &Variant) -> &'static str {
    match v {
        Variant::Thumb256
        | Variant::Thumb512
        | Variant::Preview2048
        | Variant::FaceCrop { .. }
        | Variant::Full { .. } => "jpg",
        Variant::Rgb { .. } => "rgb",
    }
}

impl Derivatives {
    /// Combines a pool and a cache. Fails unless the pool's sandbox `write_dir` is the
    /// cache's scratch dir (the worker can write nowhere else).
    pub fn new(pool: MediaWorkerPool, cache: DerivativeCache) -> io::Result<Self> {
        Self::with_transcode_pool(pool, None, cache)
    }

    /// Like [`Derivatives::new`], with a separate pool for [`Derivatives::transcode`]
    /// (its sandbox CPU limit and ffmpeg wall-clock limit sized for long videos).
    pub fn with_transcode_pool(
        pool: MediaWorkerPool,
        transcode_pool: Option<MediaWorkerPool>,
        cache: DerivativeCache,
    ) -> io::Result<Self> {
        let scratch = std::fs::canonicalize(cache.scratch_dir())?;
        for p in std::iter::once(&pool).chain(transcode_pool.as_ref()) {
            let write_dir = std::fs::canonicalize(&p.config().policy.write_dir)?;
            if write_dir != scratch {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "media worker write_dir {} is not the cache scratch dir {}",
                        write_dir.display(),
                        scratch.display()
                    ),
                ));
            }
        }
        Ok(Self {
            inner: Arc::new(Inner {
                pool,
                transcode_pool,
                cache,
                flights: SingleFlight::new(),
                transcode_flights: SingleFlight::new(),
                unsaved_flights: SingleFlight::new(),
                unsaved_slots: tokio::sync::Semaphore::new(UNSAVED_RENDER_SLOTS),
            }),
        })
    }

    /// The worker pool.
    pub fn pool(&self) -> &MediaWorkerPool {
        &self.inner.pool
    }

    /// The cache.
    pub fn cache(&self) -> &DerivativeCache {
        &self.inner.cache
    }

    /// Lets the workers of both pools read below `paths`
    /// ([`MediaWorkerPool::allow_read_paths`]). Returns whether anything was added.
    pub fn allow_read_paths(&self, paths: &[PathBuf]) -> bool {
        let mut added = self.inner.pool.allow_read_paths(paths.iter().cloned());
        if let Some(t) = &self.inner.transcode_pool {
            added |= t.allow_read_paths(paths.iter().cloned());
        }
        added
    }

    fn key(src: &Source, variant: &Variant) -> CacheKey {
        CacheKey {
            sha256: src.sha256,
            edits_rev: src.edits_rev,
            variant: variant.cache_name(),
            ext: variant_ext(variant),
        }
    }

    /// The cached file for `variant` of `src`, if present (a hit refreshes its age for
    /// eviction).
    pub fn cached(
        &self,
        src: &Source,
        variant: &Variant,
    ) -> Result<Option<Produced>, ProduceError> {
        let cache = &self.inner.cache;
        if let Some(path) = cache
            .get(&Self::key(src, variant))
            .map_err(ProduceError::cache)?
        {
            return Ok(Some(Produced {
                variant: *variant,
                path,
            }));
        }
        Ok(None)
    }

    /// Returns `variant` of `src`, rendering it unless cached.
    pub async fn derivative(
        &self,
        src: &Source,
        variant: Variant,
    ) -> Result<Produced, ProduceError> {
        let mut v = self.derivatives(src, &[variant]).await?;
        v.pop()
            .ok_or_else(|| ProduceError::Unexpected("no output".into()))
    }

    /// Returns every requested variant of `src` (in order), rendering the missing ones
    /// from a single decode. Concurrent requests for the same set coalesce.
    pub async fn derivatives(
        &self,
        src: &Source,
        variants: &[Variant],
    ) -> Result<Vec<Produced>, ProduceError> {
        if variants.iter().any(|v| matches!(v, Variant::Rgb { .. })) {
            return Err(ProduceError::Unexpected(
                "raw pixels are never cached: use Derivatives::oriented_pixels".into(),
            ));
        }
        if let Some(all) = self.all_cached(src, variants)? {
            return Ok(all);
        }
        let flight_key = {
            let mut k = Self::key(src, &Variant::Thumb256).flight_key();
            for v in variants {
                k.push('|');
                k.push_str(&v.cache_name());
            }
            k
        };
        self.inner
            .flights
            .run(&flight_key, || self.render_missing(src, variants))
            .await
    }

    fn all_cached(
        &self,
        src: &Source,
        variants: &[Variant],
    ) -> Result<Option<Vec<Produced>>, ProduceError> {
        let mut out = Vec::with_capacity(variants.len());
        for v in variants {
            match self.cached(src, v)? {
                Some(p) => out.push(p),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }

    async fn render_missing(&self, src: &Source, variants: &[Variant]) -> FlightResult {
        let cache = &self.inner.cache;
        let mut found: Vec<Option<Produced>> = Vec::with_capacity(variants.len());
        let mut outputs = Vec::new();
        for v in variants {
            // Re-check: another flight may have produced it meanwhile.
            let hit = self.cached(src, v)?;
            if hit.is_none() && !outputs.iter().any(|o: &OutputSpec| o.variant == *v) {
                outputs.push(OutputSpec {
                    variant: *v,
                    path: cache
                        .scratch_path(variant_ext(v))
                        .map_err(ProduceError::cache)?,
                });
            }
            found.push(hit);
        }
        if !outputs.is_empty() {
            // Removes leftovers of a failed, partial or cancelled run (committed files
            // were renamed away), also when this future is dropped mid-render.
            let _scratch = ScratchGuard(outputs.iter().map(|o| o.path.clone()).collect());
            let committed = self.render(src, &outputs).await?;
            for (slot, v) in found.iter_mut().zip(variants) {
                if slot.is_none() {
                    *slot = committed.iter().find(|p| p.variant == *v).cloned();
                }
            }
        }
        found
            .into_iter()
            .map(|p| p.ok_or_else(|| ProduceError::Unexpected("missing output".into())))
            .collect()
    }

    async fn render(&self, src: &Source, outputs: &[OutputSpec]) -> FlightResult {
        let req = match src.kind {
            MediaKind::Video => Request::VideoFrames {
                input: src.input.clone(),
                at_s: None,
                outputs: outputs.to_vec(),
            },
            MediaKind::Photo => Request::Render {
                input: src.input.clone(),
                development: src.development.clone(),
                edits: src.edits.clone(),
                outputs: outputs.to_vec(),
            },
        };
        let report = match self.inner.pool.call(req).await? {
            Response::Rendered(r) => r,
            other => return Err(ProduceError::Unexpected(format!("{other:?}"))),
        };
        let mut jobs = Vec::with_capacity(report.outputs.len());
        for o in &report.outputs {
            let spec = outputs.iter().find(|s| s.path == o.path).ok_or_else(|| {
                ProduceError::Unexpected(format!("unrequested output {}", o.path.display()))
            })?;
            jobs.push((spec.variant, o.path.clone(), Self::key(src, &spec.variant)));
        }
        self.blocking(move |cache| {
            jobs.into_iter()
                .map(|(variant, scratch, key)| {
                    Ok(Produced {
                        variant,
                        path: cache.commit(&scratch, &key)?,
                    })
                })
                .collect::<io::Result<Vec<_>>>()
        })
        .await
    }

    /// Runs blocking cache I/O (fsync, rename) off the async runtime threads.
    async fn blocking<T, F>(&self, f: F) -> Result<T, ProduceError>
    where
        T: Send + 'static,
        F: FnOnce(&DerivativeCache) -> io::Result<T> + Send + 'static,
    {
        let cache = self.inner.cache.clone();
        tokio::task::spawn_blocking(move || f(&cache))
            .await
            .map_err(|e| ProduceError::Cache(format!("cache task: {e}")))?
            .map_err(ProduceError::cache)
    }

    fn stream_key(sha256: &Sha256Digest, max_edge: u32) -> CacheKey {
        CacheKey {
            sha256: *sha256,
            edits_rev: 0,
            variant: format!("stream{max_edge}"),
            ext: "mp4",
        }
    }

    /// The cached browser-playable transcode of a video, if present.
    pub fn cached_transcode(
        &self,
        sha256: &Sha256Digest,
        max_edge: u32,
    ) -> Result<Option<PathBuf>, ProduceError> {
        // A hit refreshes its age for eviction.
        self.inner
            .cache
            .get(&Self::stream_key(sha256, max_edge))
            .map_err(ProduceError::cache)
    }

    /// Transcodes `input` to H.264/AAC MP4 (longest edge ≤ `max_edge`) unless cached.
    /// The wall-clock limit is the ffmpeg timeout plus a margin, not the pool default.
    pub async fn transcode(
        &self,
        sha256: &Sha256Digest,
        input: &Path,
        max_edge: u32,
    ) -> Result<PathBuf, ProduceError> {
        if let Some(p) = self.cached_transcode(sha256, max_edge)? {
            return Ok(p);
        }
        let key = Self::stream_key(sha256, max_edge);
        self.inner
            .transcode_flights
            .run(&key.flight_key(), || async {
                if let Some(p) = self.cached_transcode(sha256, max_edge)? {
                    return Ok(p);
                }
                let cache = &self.inner.cache;
                let scratch = cache.scratch_path("mp4").map_err(ProduceError::cache)?;
                let _scratch = ScratchGuard(vec![scratch.clone()]);
                let pool = self
                    .inner
                    .transcode_pool
                    .as_ref()
                    .unwrap_or(&self.inner.pool);
                let timeout = pool.config().ffmpeg.timeout() + Duration::from_secs(30);
                let res = pool
                    .call_with_timeout(
                        Request::Transcode {
                            input: input.to_path_buf(),
                            output: scratch.clone(),
                            max_edge,
                        },
                        timeout,
                    )
                    .await;
                match res {
                    Ok(Response::Transcoded(_)) => {
                        let (scratch, key) = (scratch.clone(), key.clone());
                        self.blocking(move |c| c.commit(&scratch, &key)).await
                    }
                    Ok(other) => Err(ProduceError::Unexpected(format!("{other:?}"))),
                    Err(e) => Err(e.into()),
                }
            })
            .await
    }

    /// Shotwell's auto-enhance adjustments for a photo, computed from its unedited
    /// pixels (`src.edits` is ignored); the result replaces all colour adjustments.
    pub async fn enhance(&self, src: &Source) -> Result<Adjustments, ProduceError> {
        match self
            .inner
            .pool
            .call(Request::Enhance {
                input: src.input.clone(),
                development: src.development.clone(),
            })
            .await?
        {
            Response::Enhanced { adjustments } => Ok(adjustments),
            other => Err(ProduceError::Unexpected(format!("{other:?}"))),
        }
    }

    /// Renders `src` with its (unsaved) `edits` as a JPEG of at most `max_edge` px and
    /// returns the bytes. Nothing is cached: the output goes to a scratch file that is
    /// read and removed at once, so an editor's trial state never lands under a saved
    /// revision. Identical concurrent requests share one render; at most
    /// [`UNSAVED_RENDER_SLOTS`] different renders run at once, more fail with
    /// [`ProduceError::Busy`].
    pub async fn render_unsaved(
        &self,
        src: &Source,
        max_edge: u32,
        quality: u8,
    ) -> Result<Arc<[u8]>, ProduceError> {
        if src.kind != MediaKind::Photo {
            return Err(ProduceError::Unexpected(
                "only photos can be rendered".into(),
            ));
        }
        let edits = serde_json::to_string(&src.edits)
            .map_err(|e| ProduceError::Unexpected(e.to_string()))?;
        let key = format!(
            "{}|{:?}|{max_edge}|{quality}|{edits}",
            src.sha256, src.development
        );
        self.inner
            .unsaved_flights
            .run(&key, || async {
                let _slot = self
                    .inner
                    .unsaved_slots
                    .try_acquire()
                    .map_err(|_| ProduceError::Busy)?;
                let variant = Variant::Full {
                    max_edge: Some(max_edge),
                    quality,
                };
                let path = self
                    .inner
                    .cache
                    .scratch_path(variant_ext(&variant))
                    .map_err(ProduceError::cache)?;
                let _scratch = ScratchGuard(vec![path.clone()]);
                let req = Request::Render {
                    input: src.input.clone(),
                    development: src.development.clone(),
                    edits: src.edits.clone(),
                    outputs: vec![OutputSpec {
                        variant,
                        path: path.clone(),
                    }],
                };
                let report = match self.inner.pool.call(req).await? {
                    Response::Rendered(r) => r,
                    other => return Err(ProduceError::Unexpected(format!("{other:?}"))),
                };
                if !report.outputs.iter().any(|o| o.path == path) {
                    return Err(ProduceError::Unexpected("missing render output".into()));
                }
                let cache = self.inner.cache.clone();
                tokio::task::spawn_blocking(move || cache.read_scratch(&path))
                    .await
                    .map_err(|e| ProduceError::Cache(format!("render read task: {e}")))?
                    .map(Arc::from)
                    .map_err(ProduceError::cache)
            })
            .await
    }

    /// The pixels of `src` with only its display orientation applied (no crop,
    /// straighten or colour edits: the frame face boxes are stored in), longest edge
    /// at most `max_edge`; for videos the poster frame. Decoded by the worker into a
    /// raw scratch file that is read and removed at once (not cached).
    pub async fn oriented_pixels(
        &self,
        src: &Source,
        max_edge: u32,
    ) -> Result<image::RgbImage, ProduceError> {
        let variant = Variant::Rgb { max_edge };
        let max_edge = variant.max_edge();
        let path = self
            .inner
            .cache
            .scratch_path(variant_ext(&variant))
            .map_err(ProduceError::cache)?;
        let _scratch = ScratchGuard(vec![path.clone()]);
        let outputs = vec![OutputSpec {
            variant,
            path: path.clone(),
        }];
        let req = match src.kind {
            MediaKind::Video => Request::VideoFrames {
                input: src.input.clone(),
                at_s: None,
                outputs,
            },
            MediaKind::Photo => Request::Render {
                input: src.input.clone(),
                development: src.development.clone(),
                edits: src.edits.as_ref().and_then(|e| {
                    e.orientation.map(|o| Edits {
                        orientation: Some(o),
                        ..Edits::default()
                    })
                }),
                outputs,
            },
        };
        let report = match self.inner.pool.call(req).await? {
            Response::Rendered(r) => r,
            other => return Err(ProduceError::Unexpected(format!("{other:?}"))),
        };
        let info = report
            .outputs
            .into_iter()
            .find(|o| o.path == path)
            .ok_or_else(|| ProduceError::Unexpected("missing raw output".into()))?;
        // Read like every other worker output: moved out of the worker's reach and
        // checked to be a regular single-link file first (never followed by name).
        let (width, height) = (info.width, info.height);
        let len = crate::derive::raw_len(width, height, max_edge)
            .map_err(|e| ProduceError::Cache(e.to_string()))?;
        let cache = self.inner.cache.clone();
        tokio::task::spawn_blocking(move || {
            let data = cache
                .read_scratch_max(&path, len)
                .map_err(ProduceError::cache)?;
            crate::derive::raw_image(data, width, height, max_edge)
                .map_err(|e| ProduceError::Cache(e.to_string()))
        })
        .await
        .map_err(|e| ProduceError::Cache(format!("raw read task: {e}")))?
    }

    /// Metadata of a photo or video, plus (for videos) whether browsers can play it.
    pub async fn metadata(
        &self,
        input: &Path,
    ) -> Result<(Metadata, Option<Playability>), ProduceError> {
        match self
            .inner
            .pool
            .call(Request::Metadata {
                input: input.to_path_buf(),
            })
            .await?
        {
            Response::Metadata {
                metadata,
                playability,
            } => Ok((*metadata, playability)),
            other => Err(ProduceError::Unexpected(format!("{other:?}"))),
        }
    }
}

/// Deletes scratch files on drop (cancellation-safe cleanup).
struct ScratchGuard(Vec<PathBuf>);

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}
