//! Shared application state handed to every handler.

use std::sync::Arc;
use std::time::Instant;

use gallery_db::Db;
use gallery_db::jobs::Clock;
use gallery_types::Timestamp;

use crate::auth::Authenticator;
use crate::config::{Config, EventMode};

/// Builds the authentication service from the configuration: secrets from
/// `$CREDENTIALS_DIRECTORY` / configured files, lifetimes from `[auth]`. Blocking.
pub fn auth_service(
    config: &Config,
    db: Db,
    clock: Clock,
) -> anyhow::Result<Arc<gallery_auth::AuthService>> {
    use std::time::Duration;

    use anyhow::Context;
    use gallery_auth::password::PasswordParams;
    use gallery_auth::secrets::{SecretSources, Secrets};

    let a = &config.auth;
    let sources = SecretSources::from_env(a.pepper_file.clone(), a.totp_key_file.clone());
    let secrets = Secrets::load(&sources).context("loading secret key material")?;
    if secrets.current_pepper_version() == 0 {
        tracing::warn!(
            "no password pepper configured (auth.pepper_file or credential gallery-pepper)"
        );
    }
    if !secrets.has_totp_key() {
        tracing::warn!("no TOTP key configured; TOTP secrets are stored unencrypted");
    }
    let minutes = |m: u32| Duration::from_secs(u64::from(m) * 60);
    let settings = gallery_auth::AuthSettings {
        public_url: config.public_url.clone(),
        session_idle: minutes(a.session_idle_minutes),
        session_absolute: Duration::from_secs(u64::from(a.session_absolute_days) * 86_400),
        reauth_window: minutes(a.reauth_minutes),
        device_token_ttl: minutes(a.device_token_minutes),
        dpop_skew: Duration::from_secs(u64::from(a.dpop_skew_secs)),
        password_params: if config.dev.weak_password_hashing {
            PasswordParams::WEAK
        } else {
            PasswordParams::STRONG
        },
        max_concurrent_hashes: 2,
        audit_retention: (a.audit_retention_days > 0)
            .then(|| Duration::from_secs(u64::from(a.audit_retention_days) * 86_400)),
        allow_password_only: a.allow_password_only,
    };
    if a.allow_password_only {
        tracing::warn!(
            "auth.allow_password_only is ON: a password alone signs in; for local testing only"
        );
    }
    let service = gallery_auth::AuthService::new(db, clock, settings, Arc::new(secrets))
        .context("setting up authentication")?;
    Ok(Arc::new(service))
}

/// The library domain service from the configuration: default time zone, event rule,
/// trash directory, and the derivative producer (the media worker through
/// [`gallery_library::ingest::derive::MediaDerivatives`] in the server).
pub fn library_service(
    config: &Config,
    db: Db,
    derivatives: Arc<dyn gallery_library::derivatives::DerivativeSource>,
) -> anyhow::Result<gallery_library::Library> {
    use gallery_library::files::LocalFiles;
    use gallery_library::{EventRules, LibrarySettings};

    let e = &config.events;
    let rules = EventRules {
        mode: match e.mode {
            EventMode::Day => gallery_library::EventMode::Day,
            EventMode::Smart => gallery_library::EventMode::Smart,
        },
        smart_gap_ms: (e.smart_gap_hours * 3_600_000.0).round() as i64,
        smart_distance_km: e.smart_distance_km,
    };
    let trash = config.paths.trash_dir.clone();
    let settings = LibrarySettings::new(&config.library.default_timezone, rules, trash.clone())?;
    let library =
        gallery_library::Library::new(db, settings, Arc::new(LocalFiles::new(trash)), derivatives);
    if !config.faces.enabled {
        return Ok(library);
    }
    // Deleting media can take seed faces with it (the schema marks their people dirty):
    // the recognition pass withdraws what rested on them.
    Ok(library.with_delete_hook(Arc::new(|tx, _deleted, now| {
        gallery_faces::ops::schedule_index_if_dirty(tx, now)
            .map(drop)
            .map_err(|e| match e {
                gallery_faces::Error::Db(e) => gallery_library::Error::Db(e),
                other => gallery_library::Error::Io(std::io::Error::other(other.to_string())),
            })
    })))
}

/// Cheaply clonable state: configuration, database, authenticator and clock.
#[derive(Clone)]
pub struct AppState {
    inner: Arc<Inner>,
}

struct Inner {
    config: Arc<Config>,
    db: Db,
    auth: Authenticator,
    clock: Clock,
    started: Instant,
    library: gallery_library::Library,
    ingest: gallery_library::ingest::Ingest,
    tiles: Arc<crate::routes::map::tiles::TileProxy>,
    faces: gallery_faces::Faces,
    sync: gallery_library::sync::SyncService,
    exports: crate::export_tickets::ExportTickets,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("db", &self.inner.db)
            .finish_non_exhaustive()
    }
}

/// The system clock as a [`Clock`].
pub fn system_clock() -> Clock {
    Arc::new(Timestamp::now)
}

impl AppState {
    /// Assembles the state (tests and examples).
    ///
    /// # Panics
    /// When the authentication service cannot be built from `config`; servers use
    /// [`AppState::try_new`].
    pub fn new(config: Config, db: Db, clock: Clock) -> AppState {
        match AppState::try_new(config, db, clock) {
            Ok(s) => s,
            Err(e) => panic!("building the application state: {e:#}"),
        }
    }

    /// Assembles the state. The authenticator is derived from the configuration.
    /// Blocking (secret files, the Argon2 dummy hash).
    pub fn try_new(config: Config, db: Db, clock: Clock) -> anyhow::Result<AppState> {
        let service = auth_service(&config, db.clone(), clock.clone())?;
        let auth = Authenticator::new(&config, service);
        let ingest = crate::ingest_setup::ingest_service(&config, db.clone())?;
        let derivatives = Arc::new(gallery_library::ingest::derive::MediaDerivatives::new(
            ingest.clone(),
        ));
        let library = library_service(&config, db.clone(), derivatives)?;
        let tiles = Arc::new(crate::routes::map::tile_proxy(&config)?);
        let faces = crate::faces_setup::faces_service(
            &config,
            db.clone(),
            Some(gallery_library::ingest::derive::MediaDerivatives::new(
                ingest.clone(),
            )),
            clock.clone(),
        );
        let sync = crate::sync_setup::sync_service(&config, db.clone())?;
        Ok(AppState {
            inner: Arc::new(Inner {
                config: Arc::new(config),
                db,
                auth,
                clock,
                started: Instant::now(),
                library,
                ingest,
                tiles,
                faces,
                sync,
                exports: crate::export_tickets::ExportTickets::default(),
            }),
        })
    }

    /// Configuration.
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// Database.
    pub fn db(&self) -> &Db {
        &self.inner.db
    }

    /// Authenticator.
    pub fn auth(&self) -> &Authenticator {
        &self.inner.auth
    }

    /// Current time (the only clock read in request handling).
    pub fn now(&self) -> Timestamp {
        (self.inner.clock)()
    }

    /// Clock, for components that need their own handle.
    pub fn clock(&self) -> Clock {
        self.inner.clock.clone()
    }

    /// Library domain service (media, events, tags, searches, files).
    pub fn library(&self) -> &gallery_library::Library {
        &self.inner.library
    }

    /// Map tile proxy.
    pub fn tiles(&self) -> &crate::routes::map::tiles::TileProxy {
        &self.inner.tiles
    }

    /// Ingest service (uploads, imports, background media work).
    pub fn ingest(&self) -> &gallery_library::ingest::Ingest {
        &self.inner.ingest
    }

    /// Faces and people (phase 6).
    pub fn faces(&self) -> &gallery_faces::Faces {
        &self.inner.faces
    }

    /// Phone sync (phase 7).
    pub fn sync(&self) -> &gallery_library::sync::SyncService {
        &self.inner.sync
    }

    /// Outstanding export download tickets.
    pub fn exports(&self) -> &crate::export_tickets::ExportTickets {
        &self.inner.exports
    }

    /// Seconds since the state was created.
    pub fn uptime_secs(&self) -> u64 {
        self.inner.started.elapsed().as_secs()
    }
}
