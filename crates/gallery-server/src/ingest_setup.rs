//! Wiring of the ingest package (phase 3b) into the server: configuration mapping, the
//! media worker pool and derivative cache, the job handlers and the start-up work
//! (crash recovery, periodic job scheduling, backups).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;

use gallery_db::Db;
use gallery_db::jobs::JobEngine;
use gallery_library::ingest::jobs::JobSettings;
use gallery_library::ingest::{ClientMapping, CommitConfig, Ingest, IngestConfig, UploadLimits};
use gallery_library::{EventMode, EventRules};
use gallery_media::ffmpeg::FfmpegConfig;
use gallery_media::{DerivativeCache, Derivatives, MediaWorkerPool, SandboxPolicy, WorkerConfig};
use gallery_types::Timestamp;

use crate::config::{Config, EventMode as ConfigEventMode};

const MIB: u64 = 1 << 20;

/// The event rule of the configuration.
pub fn event_rules(config: &Config) -> EventRules {
    let e = &config.events;
    EventRules {
        mode: match e.mode {
            ConfigEventMode::Day => EventMode::Day,
            ConfigEventMode::Smart => EventMode::Smart,
        },
        smart_gap_ms: (e.smart_gap_hours * 3_600_000.0).round() as i64,
        smart_distance_km: e.smart_distance_km,
    }
}

/// The staging directory: `paths.staging_dir`, else `<first root>/.gallery-staging`.
pub fn staging_dir(config: &Config) -> PathBuf {
    config.paths.staging_dir.clone().unwrap_or_else(|| {
        config
            .library
            .roots
            .first()
            .map(|r| r.join(".gallery-staging"))
            .unwrap_or_else(|| config.paths.data_dir.join("staging"))
    })
}

/// Directory of the derivative cache.
pub fn derivative_cache_dir(config: &Config) -> PathBuf {
    config.paths.cache_dir.join("derivatives")
}

/// The ffmpeg settings of the configuration (`workers.ffmpeg_*`), with the binaries
/// resolved on `PATH`.
pub fn ffmpeg_config(config: &Config) -> FfmpegConfig {
    let w = &config.workers;
    let d = FfmpegConfig::default();
    FfmpegConfig {
        ffmpeg: w.ffmpeg_path.clone().unwrap_or(d.ffmpeg),
        ffprobe: w.ffprobe_path.clone().unwrap_or(d.ffprobe),
        threads: w.ffmpeg_threads.clamp(1, 16),
        timeout_secs: w.ffmpeg_timeout_secs.max(1),
    }
    .resolved()
}

/// The pool configuration of transcoding workers: the regular sandbox with
/// `workers.transcode_cpu_secs` of CPU time, ffmpeg's wall-clock limit
/// `workers.transcode_timeout_secs`, `workers.transcode_workers` processes. Long videos
/// finish; a runaway ffmpeg is still killed at either limit.
pub fn transcode_worker_config(config: &Config, scratch: PathBuf) -> WorkerConfig {
    let w = &config.workers;
    let mut cfg = worker_config(config, scratch);
    cfg.policy.cpu_secs = Some(w.transcode_cpu_limit().max(1));
    cfg.ffmpeg.timeout_secs = w.transcode_timeout_secs.max(1);
    cfg.workers = w.transcode_workers.max(1);
    cfg.request_timeout = cfg.ffmpeg.timeout() + Duration::from_secs(30);
    cfg
}

/// The media worker pool configuration: the `gallery` binary itself (or
/// `workers.media_worker_program`) running `media-worker`, sandboxed to read the
/// library roots and staging and to write only the cache's scratch directory. Roots
/// registered in the database (Shotwell companion roots) are added at start and
/// whenever new ones appear ([`gallery_library::ingest::derive::allow_worker_roots`]).
pub fn worker_config(config: &Config, scratch: PathBuf) -> WorkerConfig {
    let w = &config.workers;
    let mut read_paths = config.library.roots.clone();
    let staging = staging_dir(config);
    if !read_paths.iter().any(|r| staging.starts_with(r)) {
        read_paths.push(staging);
    }
    // Phase 7: companion files the worker decodes (phone reference faces).
    read_paths.push(companions_dir(config));
    let policy = SandboxPolicy::new(
        read_paths,
        scratch,
        w.media_worker_memory_mb,
        w.media_worker_cpu_secs,
    );
    let mut cfg = WorkerConfig::new(policy);
    if let Some(p) = &w.media_worker_program {
        cfg.program = p.clone();
    }
    cfg.workers = w.media_workers.max(1);
    cfg.request_timeout = Duration::from_secs(w.media_worker_timeout_secs.max(1));
    cfg.ffmpeg = ffmpeg_config(config);
    cfg
}

/// Directory of server-owned companion files (`<data_dir>/companions`; phone
/// reference faces), readable by the media worker.
pub fn companions_dir(config: &Config) -> PathBuf {
    config.paths.data_dir.join("companions")
}

/// Builds the ingest service (media worker pool, derivative cache, staging). Blocking
/// (directory creation); spawns no process.
pub fn ingest_service(config: &Config, db: Db) -> anyhow::Result<Ingest> {
    let companions = companions_dir(config);
    std::fs::create_dir_all(&companions)
        .with_context(|| format!("creating {}", companions.display()))?;
    let roots = &config.library.roots;
    if let Some(first) = roots.first()
        && !first.exists()
    {
        tracing::warn!(root = %first.display(), "the first library root does not exist; creating it");
        std::fs::create_dir_all(first).with_context(|| format!("creating {}", first.display()))?;
    }
    let cache = DerivativeCache::open(derivative_cache_dir(config))
        .context("opening the derivative cache")?;
    let pool = MediaWorkerPool::new(worker_config(config, cache.scratch_dir()));
    let transcodes = MediaWorkerPool::new(transcode_worker_config(config, cache.scratch_dir()));
    let media = Derivatives::with_transcode_pool(pool, Some(transcodes), cache)
        .context("setting up derivatives")?;
    let default_tz =
        jiff::tz::TimeZone::get(&config.library.default_timezone).with_context(|| {
            format!(
                "library.default_timezone {:?}",
                config.library.default_timezone
            )
        })?;
    let u = &config.uploads;
    let cfg = IngestConfig {
        roots: roots.clone(),
        staging_dir: staging_dir(config),
        trash_dir: config.paths.trash_dir.clone(),
        directory_pattern: config.library.directory_pattern.clone(),
        default_tz,
        commit: CommitConfig {
            events: event_rules(config),
            mapping: ClientMapping {
                album_tag_root: config.sync.album_tag_root.clone(),
                album_mapping: config.sync.album_mapping,
                favorite: config.sync.favorite,
                screenshots: config.sync.screenshots,
            },
            faces_enabled: config.faces.enabled,
        },
        limits: UploadLimits {
            max_file_bytes: u.max_file_mb.saturating_mul(MIB),
            min_free_bytes: u.min_free_mb.saturating_mul(MIB),
            staging_quota_bytes: u.device_staging_quota_mb.saturating_mul(MIB),
            ttl: Duration::from_secs(u64::from(u.token_ttl_hours) * 3600),
        },
        hash_threads: config
            .workers
            .cpu_threads
            .unwrap_or_else(|| {
                std::thread::available_parallelism()
                    .map_or(2, usize::from)
                    .div_ceil(2)
            })
            .max(1),
        trash_retention_days: config.library.trash_retention_days,
    };
    Ingest::new(db, cfg, media).context("setting up ingest")
}

/// The scheduled backup job of the configuration. `backup.daily_at` is read in
/// `library.default_timezone`, re-evaluated at every scheduling (daylight-saving
/// aware).
pub fn backup_job(
    config: &Config,
    _now: Timestamp,
) -> anyhow::Result<gallery_db::backup::BackupJob> {
    let tz = jiff::tz::TimeZone::get(&config.library.default_timezone).with_context(|| {
        format!(
            "library.default_timezone {:?}",
            config.library.default_timezone
        )
    })?;
    let daily = gallery_db::backup::DailyAt::parse_in(&config.backup.daily_at, tz)
        .with_context(|| format!("backup.daily_at {:?} is not HH:MM", config.backup.daily_at))?;
    Ok(gallery_db::backup::BackupJob {
        dir: backup_dir(config),
        interval: Duration::from_secs(24 * 3600),
        retention_days: config.backup.retention_days,
        daily_at: Some(daily),
    })
}

/// Backup directory: `backup.dir`, else `<data_dir>/backups`.
pub fn backup_dir(config: &Config) -> PathBuf {
    config
        .backup
        .dir
        .clone()
        .unwrap_or_else(|| config.paths.data_dir.join("backups"))
}

/// Registers the ingest and backup handlers (the 3b part of
/// `serve::register_job_handlers`).
pub fn register_handlers(
    engine: &mut JobEngine,
    config: &Config,
    ingest: &Ingest,
    library: &gallery_library::Library,
    now: Timestamp,
) -> anyhow::Result<()> {
    let settings = JobSettings {
        media_concurrency: config.workers.media_workers.max(1),
        overrides: config.workers.job_concurrency.clone(),
        cache_budget_bytes: config.cache.derivatives_mb.saturating_mul(MIB),
    };
    gallery_library::ingest::jobs::register_handlers(engine, ingest, library, &settings);
    let backup = backup_job(config, now)?;
    engine.register(
        backup,
        gallery_db::jobs::KindConfig {
            lease: Duration::from_secs(1800),
            ..gallery_db::jobs::KindConfig::default()
        },
    );
    Ok(())
}

/// Start-up work before requests are served: interrupted imports are repaired, the
/// periodic jobs and the backup are scheduled.
pub async fn startup(
    config: &Config,
    db: &Db,
    ingest: &Ingest,
    now: Timestamp,
) -> anyhow::Result<()> {
    warn_moved_roots(config, db).await;
    gallery_library::ingest::derive::allow_worker_roots(ingest).await;
    let recovered = ingest
        .recover(now)
        .await
        .context("recovering interrupted imports")?;
    if recovered > 0 {
        tracing::info!(recovered, "repaired interrupted imports");
    }
    let backup = Arc::new(backup_job(config, now)?);
    db.write(move |tx| -> gallery_db::Result<()> {
        gallery_library::ingest::jobs::schedule_periodic(tx, now)?;
        gallery_db::backup::schedule_backup_job(tx, &backup, now)
    })
    .await
    .context("scheduling background jobs")?;
    db.notify_jobs();
    Ok(())
}

/// Logs a hint when the library looks moved without `gallery root move`: a registered
/// root that holds media is gone from disk and from the configuration while a
/// configured root is new. Reconcile would otherwise mark the old items offline and
/// import the files again as new items.
async fn warn_moved_roots(config: &Config, db: &Db) {
    let configured = config.library.roots.clone();
    match db
        .read(move |tx| gallery_library::roots::moved_root_hints(tx, &configured))
        .await
    {
        Ok(hints) => {
            for (old, new) in hints {
                tracing::warn!(
                    old = %old.display(),
                    new = %new.display(),
                    "a library root with media no longer exists and a new root is configured; if the library was moved, stop the server and run `gallery root move {} {}` before the next reconcile re-imports everything",
                    old.display(),
                    new.display()
                );
            }
        }
        Err(e) => tracing::warn!(error = %e, "cannot check library roots for a move"),
    }
}
