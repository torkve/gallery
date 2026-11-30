//! Wiring of the faces package (phase 6): the [`gallery_faces::Faces`] service from the
//! configuration, the [`MediaPixels`] source (pixels and face crops from the media
//! worker through the derivatives layer), job registration, start-up backfill, the
//! model watcher (models installed while the server runs are loaded without a
//! restart, [`watch_models`]), the `gallery models …` command and the experimental
//! `gallery apple-people import` command.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use gallery_db::Db;
use gallery_db::jobs::{Clock, JobEngine, JobHandler};
use gallery_faces::engine::yunet::YuNetParams;
use gallery_faces::engine::{Backend, FaceEngine};
use gallery_faces::models::{self, FileState, ModelSpec};
use gallery_faces::pipeline::{PixelError, PixelFuture, PixelSource};
use gallery_faces::{Faces, FacesSettings};
use gallery_library::derivatives::DerivativeError;
use gallery_library::ingest::derive::{MediaDerivatives, produce_error};
use gallery_library::media::CurrentFile;
use gallery_media::{ErrorKind, ProduceError, Variant, WorkerError};
use gallery_types::{FaceBox, MediaId, MediaKind};

use crate::cli::ModelsCommand;
use crate::config::{Config, FaceEngineKind};

/// The models directory: `faces.models_dir`, else `<data_dir>/models`.
pub fn models_dir(config: &Config) -> PathBuf {
    config
        .faces
        .models_dir
        .clone()
        .unwrap_or_else(|| config.paths.data_dir.join("models"))
}

/// Domain settings from `[faces]`.
pub fn settings(config: &Config) -> FacesSettings {
    let f = &config.faces;
    FacesSettings {
        thresholds: f.thresholds(),
        min_quality: f.min_quality,
        min_cluster_size: f.min_cluster_size,
        ..FacesSettings::default()
    }
}

/// Loads the configured engine, or `None` (logged) when faces are disabled or the
/// models are missing/invalid. Blocking.
pub fn load_engine(config: &Config) -> Option<Arc<dyn FaceEngine>> {
    let f = &config.faces;
    if !f.enabled {
        return None;
    }
    let dir = models_dir(config);
    let backend = match f.engine {
        FaceEngineKind::Tract => Backend::Tract,
        FaceEngineKind::Ort => Backend::Ort,
    };
    let params = YuNetParams {
        input_edge: f.detect_edge,
        score_threshold: f.detect_score,
        ..YuNetParams::default()
    };
    match gallery_faces::engine::load(
        backend,
        &dir,
        &f.detector,
        &f.recognizer,
        params,
        f.ort_library.as_deref(),
    ) {
        Ok(e) => {
            tracing::info!(detector = %f.detector, recognizer = %f.recognizer, "face models loaded");
            Some(e)
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                dir = %dir.display(),
                "face recognition is inactive until the models are available (`gallery models fetch`)"
            );
            None
        }
    }
}

/// The faces service. `derivatives` is the media-worker producer (`None` in contexts
/// without one: crops and scans then answer "unavailable").
pub fn faces_service(
    config: &Config,
    db: Db,
    derivatives: Option<MediaDerivatives>,
    clock: Clock,
) -> Faces {
    let pixels: Arc<dyn PixelSource> = match derivatives {
        Some(d) => Arc::new(MediaPixels {
            derivatives: d,
            clock,
        }),
        None => Arc::new(gallery_faces::pipeline::NoPixels),
    };
    Faces::new(
        db,
        settings(config),
        load_engine(config),
        pixels,
        config.faces.detector.clone(),
        config.faces.recognizer.clone(),
    )
    // Album-linked people are seeded right after a photo's faces are detected.
    .with_detected_hook(crate::phone_people::album_seeds_hook())
}

/// Registers the faces job handlers (see `gallery_faces::jobs`).
pub fn register_handlers(engine: &mut JobEngine, config: &Config, faces: &Faces) {
    if !config.faces.enabled {
        return;
    }
    let concurrency = config
        .workers
        .job_concurrency
        .get(gallery_faces::jobs::FacesJob::KIND)
        .copied()
        .unwrap_or(2);
    faces.register_jobs(engine, concurrency);
}

/// Start-up: schedule a recognition/clustering pass and the backfill of photos without
/// a current scan.
pub async fn startup(config: &Config, faces: &Faces, now: gallery_types::Timestamp) {
    if !config.faces.enabled {
        return;
    }
    if let Err(e) = faces.schedule_index(now).await {
        tracing::warn!(error = %e, "scheduling the face index pass failed");
    }
    if faces.engine().is_none() {
        return;
    }
    if let Err(e) = faces.schedule_backfill(now).await {
        tracing::warn!(error = %e, "scheduling the face backfill failed");
    }
}

/// Pixels and crops through the media worker (`gallery_media::Derivatives`), for the
/// item's current rendition (RAW development or edited version when selected).
pub struct MediaPixels {
    derivatives: MediaDerivatives,
    clock: Clock,
}

impl MediaPixels {
    /// A source over `derivatives` (`clock` stamps lazily computed content hashes).
    pub fn new(derivatives: MediaDerivatives, clock: Clock) -> Self {
        Self { derivatives, clock }
    }

    async fn source(&self, media: MediaId) -> Result<gallery_media::Source, PixelError> {
        let ingest = self.derivatives.ingest().clone();
        let (kind, current) = ingest
            .db()
            .read(move |tx| {
                let kind: MediaKind = tx
                    .query_row("SELECT kind FROM media WHERE id = ?1", [media], |r| {
                        r.get(0)
                    })
                    .map_err(|e| match e {
                        gallery_db::rusqlite::Error::QueryReturnedNoRows => {
                            gallery_library::Error::NotFound("media")
                        }
                        other => gallery_library::Error::from(gallery_db::Error::from(other)),
                    })?;
                Ok::<_, gallery_library::Error>((
                    kind,
                    gallery_library::media::current_file(tx, media)?,
                ))
            })
            .await
            .map_err(|e| match e {
                gallery_library::Error::NotFound(_) => PixelError::NotFound,
                other => PixelError::Failed(other.to_string()),
            })?;
        let (file, edits, rev) = match current {
            CurrentFile::Stored(s) => (s, None, 0),
            CurrentFile::Render {
                source,
                edits,
                edits_rev,
            } => (source, Some(edits), edits_rev),
        };
        if file.offline {
            return Err(PixelError::Offline);
        }
        let now = (self.clock)();
        let (src, master) = self
            .derivatives
            .source(media, kind, &file.location, edits, rev, now)
            .await
            .map_err(derivative_error)?;
        if master.offline {
            return Err(PixelError::Offline);
        }
        Ok(src)
    }
}

fn derivative_error(e: DerivativeError) -> PixelError {
    match e {
        DerivativeError::Offline => PixelError::Offline,
        DerivativeError::Unavailable(m) | DerivativeError::Busy(m) => PixelError::Unavailable(m),
        DerivativeError::Failed(m) => PixelError::Failed(m),
    }
}

fn pixel_error(e: ProduceError) -> PixelError {
    if let ProduceError::Worker(WorkerError::Remote(r)) = &e
        && matches!(
            r.kind,
            ErrorKind::Unsupported | ErrorKind::Decode | ErrorKind::TooLarge | ErrorKind::Invalid
        )
    {
        return PixelError::Undecodable(r.message.clone());
    }
    derivative_error(produce_error(e))
}

impl PixelSource for MediaPixels {
    fn oriented(
        &self,
        media: MediaId,
        max_edge: u32,
    ) -> PixelFuture<'_, gallery_faces::image::RgbImage> {
        Box::pin(async move {
            let src = self.source(media).await?;
            self.derivatives
                .ingest()
                .media()
                .oriented_pixels(&src, max_edge)
                .await
                .map_err(pixel_error)
        })
    }

    fn face_crop(&self, media: MediaId, rect: FaceBox, size: u32) -> PixelFuture<'_, PathBuf> {
        Box::pin(async move {
            let src = self.source(media).await?;
            self.derivatives
                .ingest()
                .media()
                .derivative(&src, Variant::FaceCrop { rect, size })
                .await
                .map(|p| p.path)
                .map_err(pixel_error)
        })
    }
}

/// Largest model accepted by `gallery models fetch` (bytes).
const MAX_MODEL: u64 = 512 << 20;

/// `gallery models list|verify|fetch`. `fetch` is the only network access of the faces
/// feature: it downloads the pinned URLs over HTTPS and installs a file only when its
/// SHA-256 matches.
pub fn run_models(
    config: &Config,
    command: ModelsCommand,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    match command {
        ModelsCommand::List { dir } => {
            let dir = dir.unwrap_or_else(|| models_dir(config));
            writeln!(out, "models directory: {}", dir.display())?;
            for m in models::CATALOGUE {
                let state = match models::verify_file(&dir, m) {
                    Ok(FileState::Ok) => "ok",
                    Ok(FileState::Missing) => "missing",
                    Ok(FileState::Mismatch { .. }) => "CHECKSUM MISMATCH",
                    Err(_) => "unreadable",
                };
                let active = m.id == config.faces.detector || m.id == config.faces.recognizer;
                writeln!(
                    out,
                    "{} {:<20} {:<10} {:>9} B  {:<9} engines: {}\n    licence: {} <{}>\n    {}",
                    if active { "*" } else { " " },
                    m.id,
                    format!("{:?}", m.kind).to_lowercase(),
                    m.size,
                    state,
                    m.engines.join(","),
                    m.licence,
                    m.licence_url,
                    m.note
                )?;
            }
            Ok(())
        }
        ModelsCommand::Verify { dir } => {
            let dir = dir.unwrap_or_else(|| models_dir(config));
            let mut bad = 0;
            for id in [&config.faces.detector, &config.faces.recognizer] {
                let m = models::find(id).with_context(|| format!("unknown model {id}"))?;
                let state = models::verify_file(&dir, m)
                    .with_context(|| format!("reading {}", models::path_in(&dir, m).display()))?;
                writeln!(out, "{}: {state:?}", m.id)?;
                bad += usize::from(state != FileState::Ok);
            }
            anyhow::ensure!(bad == 0, "{bad} configured model(s) missing or corrupt");
            Ok(())
        }
        ModelsCommand::Fetch { dir, model } => {
            let dir = dir.unwrap_or_else(|| models_dir(config));
            let ids: Vec<String> = if model.is_empty() {
                vec![
                    config.faces.detector.clone(),
                    config.faces.recognizer.clone(),
                ]
            } else {
                model
            };
            for id in ids {
                let m = models::find(&id).with_context(|| format!("unknown model {id}"))?;
                if models::verify_file(&dir, m)? == FileState::Ok {
                    writeln!(out, "{}: already present", m.id)?;
                    continue;
                }
                writeln!(
                    out,
                    "{}: downloading {} ({} bytes, {})",
                    m.id, m.url, m.size, m.licence
                )?;
                download(&dir, m)?;
                writeln!(
                    out,
                    "{}: installed {}",
                    m.id,
                    models::path_in(&dir, m).display()
                )?;
            }
            Ok(())
        }
    }
}

fn download(dir: &Path, m: &ModelSpec) -> anyhow::Result<()> {
    use rustls_platform_verifier::BuilderVerifierExt;

    anyhow::ensure!(
        m.size <= MAX_MODEL,
        "{} is larger than the download limit",
        m.id
    );
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth();
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::limited(5))
        .user_agent("gallery-models/0.1")
        .timeout(std::time::Duration::from_secs(1800))
        .build()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let bytes = runtime.block_on(async {
        let mut resp = client
            .get(m.url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .with_context(|| format!("downloading {}", m.url))?;
        let mut buf = Vec::with_capacity(usize::try_from(m.size).unwrap_or(0));
        while let Some(chunk) = resp.chunk().await? {
            buf.extend_from_slice(&chunk);
            anyhow::ensure!(
                buf.len() as u64 <= m.size,
                "{}: more data than the pinned size",
                m.id
            );
        }
        Ok::<_, anyhow::Error>(buf)
    })?;
    models::install(dir, m, &bytes[..]).with_context(|| format!("installing {}", m.id))?;
    Ok(())
}

/// How often [`watch_models`] looks at the model files.
pub const MODEL_POLL: std::time::Duration = std::time::Duration::from_secs(30);

/// Identity of a model file as the watcher sees it (cheap: no hashing).
type FileStamp = Option<(u64, std::time::SystemTime)>;

fn stamp(path: &Path) -> FileStamp {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Starts [`watch_models`] when faces are enabled and no engine is loaded yet.
pub fn spawn_model_watcher(state: &crate::state::AppState) -> Option<tokio::task::JoinHandle<()>> {
    if !state.config().faces.enabled || state.faces().engine().is_some() {
        return None;
    }
    Some(tokio::spawn(watch_models(state.clone(), MODEL_POLL)))
}

/// Waits for the configured model files to appear (`gallery models fetch`, or placed
/// by hand) and loads them into the running server; returns once loaded.
///
/// Every `every` the files' size and modification time are looked at; when both files
/// are present, they are verified against their pinned SHA-256
/// ([`models::verify_file`]) and the engine is loaded on a blocking thread and swapped
/// into the shared slot ([`Faces::set_engine`]) — jobs pick it up from their next run.
/// Then the backfill (photos without a current scan, kept faces without an embedding)
/// and a recognition pass are scheduled, and the reference faces waiting for models
/// are re-enqueued. A failed attempt (files still being written, a load error) is
/// retried: at once when the files change, otherwise after a back-off that doubles up
/// to [`MODEL_RETRY_MAX`]. A loaded engine stays loaded: model files are pinned by
/// SHA-256, so the watcher only acts while the slot is empty.
pub async fn watch_models(state: crate::state::AppState, every: std::time::Duration) {
    let config = state.config().clone();
    let dir = models_dir(&config);
    let specs: Vec<&'static ModelSpec> = [&config.faces.detector, &config.faces.recognizer]
        .into_iter()
        .filter_map(|id| models::find(id))
        .collect();
    if specs.len() != 2 {
        tracing::warn!("unknown face model ids in the configuration; not watching for models");
        return;
    }
    let paths: Vec<PathBuf> = specs.iter().map(|m| models::path_in(&dir, m)).collect();
    let load = move || {
        let verified = specs
            .iter()
            .all(|m| matches!(models::verify_file(&dir, m), Ok(FileState::Ok)));
        if !verified {
            return ModelLoad::Unverified;
        }
        match load_engine(&config) {
            Some(engine) => ModelLoad::Loaded(engine),
            None => ModelLoad::Failed,
        }
    };
    watch_models_with(state, every, paths, load).await;
}

/// Longest wait between two load attempts of unchanged model files.
pub const MODEL_RETRY_MAX: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Outcome of one attempt of [`watch_models_with`]'s loader.
pub enum ModelLoad {
    /// The files do not match their pinned hashes (yet).
    Unverified,
    /// Verified, but the engine did not load.
    Failed,
    /// Loaded.
    Loaded(Arc<dyn FaceEngine>),
}

/// [`watch_models`] over the files `paths` with the blocking loader `load`.
pub async fn watch_models_with<F>(
    state: crate::state::AppState,
    every: std::time::Duration,
    paths: Vec<PathBuf>,
    load: F,
) where
    F: Fn() -> ModelLoad + Clone + Send + 'static,
{
    // The files of the last failed attempt, when to retry them and the back-off. Only
    // a successful load ends the watch; failures are never final.
    let mut failed: Option<(Vec<FileStamp>, tokio::time::Instant, std::time::Duration)> = None;
    loop {
        if state.faces().engine().is_some() {
            return;
        }
        let stamps: Vec<FileStamp> = paths.iter().map(|p| stamp(p)).collect();
        let present = stamps.iter().all(Option::is_some);
        let now = tokio::time::Instant::now();
        let due = match &failed {
            Some((s, at, _)) if *s == stamps => now >= *at,
            _ => true,
        };
        if present && due {
            let outcome = tokio::task::spawn_blocking(load.clone()).await;
            match outcome {
                Ok(ModelLoad::Loaded(engine)) => {
                    activate_engine(&state, engine).await;
                    return;
                }
                other => {
                    let backoff = match &failed {
                        Some((s, _, b)) if *s == stamps => (*b * 2).min(MODEL_RETRY_MAX),
                        _ => every,
                    };
                    let reason = match other {
                        Ok(ModelLoad::Unverified) => "the files do not match their pinned hashes",
                        _ => "loading failed",
                    };
                    tracing::debug!(dir = ?paths.first().and_then(|p| p.parent()), reason, retry_in = ?backoff, "face model files present but not loadable yet");
                    failed = Some((stamps, now + backoff, backoff));
                }
            }
        }
        tokio::time::sleep(every).await;
    }
}

/// Swaps `engine` into the running service and schedules what waited for it (see
/// [`watch_models`]).
pub async fn activate_engine(state: &crate::state::AppState, engine: Arc<dyn FaceEngine>) {
    let now = state.now();
    if let Err(e) = state.faces().set_engine(engine, now) {
        tracing::warn!(error = %e, "loaded face models do not match the configuration");
        return;
    }
    tracing::info!(
        detector = %state.faces().detector_id(),
        recognizer = %state.faces().recognizer_id(),
        "face models loaded while running"
    );
    // The work that waited for the models is scheduled until it succeeds.
    let mut delay = std::time::Duration::from_secs(5);
    let (mut faces_done, mut refs_done) = (false, false);
    loop {
        if !faces_done {
            match state.faces().engine_loaded(state.now()).await {
                Ok(()) => faces_done = true,
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?delay, "scheduling the face backfill failed")
                }
            }
        }
        if !refs_done {
            match crate::phone_people::models_loaded(state.db(), state.now()).await {
                Ok(()) => refs_done = true,
                Err(e) => {
                    tracing::warn!(error = %e, retry_in = ?delay, "re-enqueueing reference faces failed")
                }
            }
        }
        if faces_done && refs_done {
            return;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(std::time::Duration::from_secs(600));
    }
}

/// `gallery apple-people import` (experimental; see `docs/APPLE-PEOPLE.md` and
/// [`gallery_faces::apple`]). Opens `gallery.db` directly like the other maintenance
/// commands; `faces` jobs it enqueues are run by the server's engine.
pub fn run_apple_people(
    config: &Config,
    command: crate::cli::ApplePeopleCommand,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    use gallery_faces::apple;

    let crate::cli::ApplePeopleCommand::Import {
        export,
        dry_run,
        match_filename,
        y_origin_top,
    } = command;
    let len = std::fs::metadata(&export)
        .with_context(|| format!("reading {}", export.display()))?
        .len();
    anyhow::ensure!(
        len <= apple::MAX_EXPORT_BYTES as u64,
        "{} is larger than {} bytes",
        export.display(),
        apple::MAX_EXPORT_BYTES
    );
    let bytes = std::fs::read(&export).with_context(|| format!("reading {}", export.display()))?;
    let doc = apple::parse(&bytes).map_err(|e| anyhow::anyhow!("{e}"))?;
    let now = gallery_types::Timestamp::now();
    // Never migrate beneath a running server (see `crate::instance`).
    let _migration_guard = crate::instance::ensure_no_migration_under_server(config)?;
    ensure_current_schema(&config.paths.database())?;
    let mut options = gallery_db::DbOptions::new(config.paths.database());
    options.readers = 1;
    // The schema is current (checked above): opening applies no migration.
    let db = Db::open(&options, &crate::migrations(), now).context("opening the database")?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the runtime")?;
    let opts = apple::Options {
        dry_run,
        match_filename,
        y_origin_top,
    };
    let report = runtime
        .block_on(apple::import(&db, doc, opts, now))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    write_apple_report(&report, out)
}

/// Refuses a missing database or one that needs migrations: the import never creates
/// or migrates `gallery.db` (the server does that).
fn ensure_current_schema(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(path.is_file(), "no database at {}", path.display());
    let conn = gallery_db::open_connection(
        path,
        gallery_db::Access::QueryOnly,
        std::time::Duration::from_secs(5),
    )
    .with_context(|| format!("opening {}", path.display()))?;
    let applied: std::collections::HashMap<String, u32> =
        gallery_db::migrate::applied_versions(&conn)
            .context("reading the schema version")?
            .into_iter()
            .collect();
    for set in crate::migrations() {
        let want = set.migrations.iter().map(|m| m.version).max().unwrap_or(0);
        let have = applied.get(set.namespace).copied().unwrap_or(0);
        anyhow::ensure!(
            have >= want,
            "gallery.db needs migrations ({} {have} < {want}); start the upgraded server once first",
            set.namespace
        );
    }
    Ok(())
}

/// Prints an import report.
pub fn write_apple_report(
    r: &gallery_faces::apple::Report,
    out: &mut dyn Write,
) -> anyhow::Result<()> {
    use gallery_faces::apple::PersonOutcome;

    writeln!(
        out,
        "EXPERIMENTAL Apple People import{}",
        if r.dry_run {
            " (dry run: nothing written)"
        } else {
            ""
        }
    )?;
    for p in &r.persons {
        let outcome = match p.outcome {
            PersonOutcome::Linked => "linked (apple link)",
            PersonOutcome::LinkedByName => "linked by name",
            PersonOutcome::Created if r.dry_run => "would be created",
            PersonOutcome::Created => "created",
            PersonOutcome::AmbiguousName => "SKIPPED: several people have this name",
            PersonOutcome::Invalid => "SKIPPED: invalid name or uuid",
        };
        let id = p
            .person_id
            .map_or_else(|| "-".to_owned(), |i| i.to_string());
        write!(
            out,
            "  {} [{}] person {id}: {outcome}; snapped {}, inserted {}, unchanged {}",
            p.name, p.uuid, p.snapped, p.inserted, p.unchanged
        )?;
        for (why, n) in &p.skipped {
            write!(out, ", skipped {why:?} {n}")?;
        }
        writeln!(out)?;
    }
    let (snapped, inserted) = (r.total(|p| p.snapped), r.total(|p| p.inserted));
    writeln!(out, "faces in export: {}", r.faces)?;
    for (k, n) in &r.matched_by {
        writeln!(out, "  matched by {k:?}: {n}")?;
    }
    writeln!(
        out,
        "  snapped to an existing face: {snapped}; inserted without an overlapping face: {inserted}"
    )?;
    if snapped + inserted > 0 {
        writeln!(
            out,
            "  snap rate {:.0}% (a low rate on scanned photos suggests misread face coordinates)",
            100.0 * snapped as f64 / (snapped + inserted) as f64
        )?;
    }
    writeln!(out, "unmatched assets: {}", r.unmatched.len())?;
    for a in &r.unmatched {
        writeln!(
            out,
            "  {} cloud={} file={}{}",
            a.asset_uuid,
            a.cloud_guid.as_deref().unwrap_or("-"),
            a.original_filename.as_deref().unwrap_or("-"),
            match a.ambiguous {
                Some(k) => format!(" (ambiguous by {k:?})"),
                None => String::new(),
            }
        )?;
    }
    Ok(())
}
