//! `gallery serve`.
//!
//! **Background jobs — registration convention.** [`register_job_handlers`] is the one
//! place where job handlers are registered with the [`JobEngine`]. Each feature package
//! exposes a hook in its own crate,
//! `pub fn register_handlers(engine: &mut JobEngine, /* its dependencies */)`, and adds
//! exactly one call to it there, taking what it needs from [`AppState`] (database,
//! configuration, `state.library()`, `state.ingest()`, …). Periodic or start-up
//! scheduling goes into [`start_background`] the same way (one call per feature,
//! inside the start-up write or right after it). Job kinds are plain strings
//! (DESIGN.md §3.1); rows of a kind without a registered handler simply wait.
//! Shutdown: SIGINT/SIGTERM stops accepting connections and, at the same time, the
//! engine stops claiming; in-flight jobs get `EngineConfig::shutdown_grace`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::net::{TcpListener, UnixListener};

use gallery_db::jobs::{EngineConfig, JobEngine};
use gallery_db::{Db, DbOptions};
use tokio::sync::watch;

use crate::app::build_router;
use crate::auth::PeerAddr;
use crate::config::{Config, Listen, TlsConfig};
use crate::migrations;
use crate::state::{AppState, system_clock};
use crate::tls::{CertStore, RELOAD_POLL, TlsListener, server_config, spawn_reloader};

/// Opens the database (applying migrations) and serves HTTP until SIGINT/SIGTERM.
pub async fn serve(config: Config) -> anyhow::Result<()> {
    for dir in [&config.paths.data_dir, &config.paths.cache_dir] {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    // Held for the whole run, from before the database is opened (and migrated): no
    // second server, and no CLI migration beneath this one (see `crate::instance`).
    let _server_lock = crate::instance::lock_server(&config)?;
    let options = DbOptions::new(config.paths.database());
    let clock = system_clock();
    let now = clock();
    let db = tokio::task::spawn_blocking(move || Db::open(&options, &migrations(), now))
        .await
        .context("database open task")?
        .context("opening the database")?;

    let certs = match &config.tls {
        TlsConfig::Files { cert, key } => Some(CertStore::load(cert, key)?),
        TlsConfig::Proxy { .. } => None,
    };
    let listen = config.listen.clone();
    let state = tokio::task::spawn_blocking(move || AppState::try_new(config, db, clock))
        .await
        .context("state setup task")??;
    let auth = state.auth().service().clone();
    auth.check_secrets()
        .await
        .context("checking secret key material")?;
    match auth
        .ensure_setup_token()
        .await
        .context("creating the setup token")?
    {
        Some(token) => crate::setup_token::deliver(&token, &state.config().paths.data_dir),
        None => crate::setup_token::clear(&state.config().paths.data_dir),
    }
    let housekeeping = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(600));
        loop {
            tick.tick().await;
            if let Err(e) = auth.purge_expired().await {
                tracing::warn!(error = %e, "purging expired sessions and tokens failed");
            }
        }
    });
    let (stop_tx, stop_rx) = watch::channel(false);
    let jobs = start_background(&state).await?;
    let engine_stop = stop_rx.clone();
    // An engine that fails on its own (a dispatcher died) stops the server too: serving
    // without background jobs would go unnoticed (the service manager restarts it).
    let engine_failed = stop_tx.clone();
    let engine = tokio::spawn(async move {
        // A panic of the engine counts as a failure too.
        let r = match tokio::spawn(jobs.run(wait_stop(engine_stop))).await {
            Ok(r) => r,
            Err(e) => Err(gallery_db::Error::Io(std::io::Error::other(format!(
                "job engine task failed: {e}"
            )))),
        };
        if r.is_err() {
            let _ = engine_failed.send(true);
        }
        r
    });
    let signal_tx = stop_tx.clone();
    let signals = tokio::spawn(async move {
        shutdown_signal().await;
        let _ = signal_tx.send(true);
    });
    let sock_mode = socket_mode(state.config());
    let app = build_router(state).into_make_service_with_connect_info::<PeerAddr>();
    let result = match (listen, certs) {
        (Listen::Tcp(addr), Some(store)) => {
            let tcp = TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            let reloader = spawn_reloader(store.clone(), RELOAD_POLL);
            let listener = TlsListener::new(tcp, server_config(store)?)?;
            tracing::info!(%addr, "listening (TLS)");
            let r = axum::serve(listener, app)
                .with_graceful_shutdown(wait_stop(stop_rx.clone()))
                .await;
            reloader.abort();
            r.map_err(Into::into)
        }
        (Listen::Unix(_), Some(_)) => Err(anyhow::anyhow!(
            "tls.mode = \"files\" needs a TCP listen address"
        )),
        (Listen::Tcp(addr), None) => {
            let listener = TcpListener::bind(addr)
                .await
                .with_context(|| format!("binding {addr}"))?;
            tracing::info!(%addr, "listening");
            axum::serve(listener, app)
                .with_graceful_shutdown(wait_stop(stop_rx.clone()))
                .await
                .map_err(Into::into)
        }
        (Listen::Unix(path), None) => {
            remove_stale_socket(&path)?;
            let listener =
                UnixListener::bind(&path).with_context(|| format!("binding {}", path.display()))?;
            // The configured mode, whatever the umask: the proxy's group must connect.
            set_socket_mode(&path, sock_mode)?;
            tracing::info!(path = %path.display(), "listening");
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(wait_stop(stop_rx.clone()))
                .await;
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::warn!(path = %path.display(), error = %e, "cannot remove socket");
            }
            result.map_err(Into::into)
        }
    };
    housekeeping.abort();
    signals.abort();
    // The listener is closed (or failed): stop the job engine and wait for in-flight
    // jobs (the engine itself bounds this by its shutdown grace).
    let _ = stop_tx.send(true);
    match tokio::time::timeout(ENGINE_SHUTDOWN_WAIT, engine).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => {
            tracing::error!(error = %e, "job engine failed");
            return result.and(Err(anyhow::anyhow!("job engine failed: {e}")));
        }
        Ok(Err(e)) => tracing::error!(error = %e, "job engine task failed"),
        Err(_) => tracing::warn!("job engine did not stop in time"),
    }
    result
}

/// Upper bound on waiting for the job engine at shutdown (its grace plus a margin).
const ENGINE_SHUTDOWN_WAIT: Duration = Duration::from_secs(45);

/// Resolves once the stop flag is set.
pub async fn wait_stop(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Builds the job engine with every feature's handlers (see the module docs).
pub fn register_job_handlers(state: &AppState) -> anyhow::Result<JobEngine> {
    let config = state.config();
    let cpu_slots = config
        .workers
        .cpu_threads
        .unwrap_or_else(|| EngineConfig::default().cpu_slots)
        .max(1);
    let mut engine = JobEngine::new(
        state.db().clone(),
        format!("serve:{}", std::process::id()),
        state.clock(),
    )
    .with_config(EngineConfig {
        cpu_slots,
        ..EngineConfig::default()
    });
    // Phase 3b: ingest (derivatives, transcode, sha256_backfill, staging_gc,
    // reconcile, trash_retention) and the scheduled backup.
    crate::ingest_setup::register_handlers(
        &mut engine,
        config,
        state.ingest(),
        state.library(),
        state.now(),
    )?;
    // Phase 5: geo (position from the media worker's metadata, reverse geocoding).
    let mut geo = gallery_library::geo::job::default_kind_config();
    if let Some(&n) = config
        .workers
        .job_concurrency
        .get(gallery_library::geo::KIND)
    {
        geo.concurrency = n.max(1);
    }
    gallery_library::geo::register_handlers(&mut engine, state.ingest().media().clone(), geo);
    // Phase 6: faces (per-photo pipeline, recognition + clustering, backfill).
    crate::faces_setup::register_handlers(&mut engine, config, state.faces());
    // Phase 7: phone sync (reference faces, album → person seeds, daily geo sweep).
    crate::sync_setup::register_handlers(&mut engine, state);
    // Optional: XMP sidecars (`library.xmp_sidecars`), event names (`events.auto_name`).
    gallery_library::xmp::register_handlers(&mut engine, config.library.xmp_sidecars);
    gallery_library::geo::naming::register_handlers(&mut engine, config.events.auto_name);
    apply_job_concurrency(state, &mut engine)?;
    Ok(engine)
}

/// Applies `workers.job_concurrency` to every registered kind and rejects names that
/// are not job kinds of this server. Kinds of features that are switched off (faces,
/// XMP sidecars, event naming) are accepted and have no effect.
pub fn apply_job_concurrency(state: &AppState, engine: &mut JobEngine) -> anyhow::Result<()> {
    let overrides = &state.config().workers.job_concurrency;
    if overrides.is_empty() {
        return Ok(());
    }
    // Kinds the optional features would register.
    let mut optional = JobEngine::new(state.db().clone(), "config-check", state.clock());
    state.faces().register_jobs(&mut optional, 1);
    gallery_library::xmp::register_handlers(&mut optional, true);
    gallery_library::geo::naming::register_handlers(&mut optional, true);
    let optional: Vec<&str> = optional.kinds().collect();
    for (kind, &n) in overrides {
        if !engine.set_concurrency(kind, n) && !optional.contains(&kind.as_str()) {
            let known: Vec<&str> = engine.kinds().chain(optional.iter().copied()).collect();
            bail!(
                "workers.job_concurrency: unknown job kind {kind:?} (known kinds: {})",
                known.join(", ")
            );
        }
    }
    Ok(())
}

/// Start-up work before requests are served (crash recovery, periodic schedules) and
/// the job engine ready to run.
pub async fn start_background(state: &AppState) -> anyhow::Result<JobEngine> {
    // Phase 3b: repair interrupted imports, schedule periodic jobs and the backup.
    crate::ingest_setup::startup(state.config(), state.db(), state.ingest(), state.now()).await?;
    // Phase 5: enqueue `geo` for never-scanned items and repair stale places, in the
    // background, retried with backoff until one pass succeeds.
    let (db, clock) = (state.db().clone(), state.clock());
    tokio::spawn(async move {
        let mut delay = Duration::from_secs(30);
        loop {
            match gallery_library::geo::backfill(&db, clock()).await {
                Ok(r) => {
                    tracing::info!(enqueued = r.enqueued, geocoded = r.geocoded, "geo backfill");
                    break;
                }
                Err(e) => tracing::warn!(error = %e, retry_in = ?delay, "geo backfill failed"),
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(3600));
        }
    });
    // Phase 6: enqueue `faces` for photos not scanned by the configured models.
    crate::faces_setup::startup(state.config(), state.faces(), state.now()).await;
    // Face models installed while the server runs are loaded without a restart.
    let _model_watcher = crate::faces_setup::spawn_model_watcher(state);
    // Phase 7: schedule the daily geo sweep and the album seed sweep.
    crate::sync_setup::startup(state, state.now()).await?;
    // Optional sweeps: XMP sidecars and event names.
    let (xmp, names, now) = (
        state.config().library.xmp_sidecars,
        state.config().events.auto_name,
        state.now(),
    );
    state
        .db()
        .write(move |tx| -> gallery_library::Result<()> {
            gallery_library::xmp::schedule(tx, xmp, now)?;
            gallery_library::geo::naming::schedule(tx, names, now)
        })
        .await
        .context("scheduling the XMP and event-name sweeps")?;
    register_job_handlers(state)
}

/// `tls.socket_mode` (the default outside proxy mode).
fn socket_mode(config: &Config) -> u32 {
    match &config.tls {
        TlsConfig::Proxy { socket_mode, .. } => *socket_mode,
        TlsConfig::Files { .. } => crate::config::DEFAULT_SOCKET_MODE,
    }
}

/// Sets the permission bits of the listening socket file (independent of the umask).
fn set_socket_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("setting mode {mode:o} on {}", path.display()))
}

/// Removes a socket file left by a previous run. Refuses when the path is not a socket
/// or another process is still accepting connections on it.
fn remove_stale_socket(path: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("inspecting {}", path.display())),
    };
    if !meta.file_type().is_socket() {
        bail!("{} exists and is not a unix socket", path.display());
    }
    if std::os::unix::net::UnixStream::connect(path).is_ok() {
        bail!("{} is in use by another process", path.display());
    }
    std::fs::remove_file(path).with_context(|| format!("removing stale socket {}", path.display()))
}

async fn shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "cannot install SIGTERM handler");
            let _ = ctrl_c.await;
            return;
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = term.recv() => {}
    }
    tracing::info!("shutting down");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_concurrency_kinds_are_checked() {
        let app = crate::testing::TestApp::with_config(|c| {
            c.workers.job_concurrency.insert("bogus".into(), 2);
        });
        let err = register_job_handlers(app.state())
            .err()
            .expect("unknown kind");
        let msg = err.to_string();
        assert!(
            msg.contains("\"bogus\"") && msg.contains("derivatives"),
            "{msg}"
        );
        // Registered kinds of every package, and kinds of switched-off features.
        let app = crate::testing::TestApp::with_config(|c| {
            c.faces.enabled = false;
            for kind in ["geo", "db_backup", "reconcile", "faces", "xmp_sidecar"] {
                c.workers.job_concurrency.insert(kind.into(), 1);
            }
        });
        register_job_handlers(app.state()).unwrap();
    }

    #[test]
    fn socket_mode_ignores_the_umask() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("http.sock");
        let _l = std::os::unix::net::UnixListener::bind(&path).unwrap();
        set_socket_mode(&path, 0o660).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
    }

    #[test]
    fn stale_socket_handling() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("http.sock");
        remove_stale_socket(&path).unwrap();
        let live = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(remove_stale_socket(&path).is_err(), "socket in use");
        drop(live);
        remove_stale_socket(&path).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, b"x").unwrap();
        assert!(remove_stale_socket(&path).is_err(), "regular file");
    }
}
