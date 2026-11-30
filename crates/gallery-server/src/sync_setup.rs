//! Phone-sync wiring (phase 7): the [`SyncService`] from `[sync]`, the job handlers
//! of the package (phone people jobs, the periodic `geo_sweep`) and their start-up
//! scheduling.

use std::time::Duration;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use gallery_db::Db;
use gallery_db::jobs::{self, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob};
use gallery_library::ingest::ClientMapping;
use gallery_library::sync::{Rules, SyncService};
use gallery_types::Timestamp;

use crate::config::Config;
use crate::state::AppState;

/// The mapping rules from `[sync]`.
pub fn rules(config: &Config) -> Rules {
    let s = &config.sync;
    Rules {
        mapping: ClientMapping {
            album_tag_root: s.album_tag_root.clone(),
            album_mapping: s.album_mapping,
            favorite: s.favorite,
            screenshots: s.screenshots,
        },
        upload_hidden: s.upload_hidden,
        bursts: s.bursts,
        propagate_deletions: s.propagate_deletions,
        max_deletions_per_call: s.max_deletions_per_call,
    }
}

/// The sync service from the configuration.
pub fn sync_service(config: &Config, db: Db) -> anyhow::Result<SyncService> {
    let tz = jiff::tz::TimeZone::get(&config.library.default_timezone).with_context(|| {
        format!(
            "library.default_timezone {:?}",
            config.library.default_timezone
        )
    })?;
    Ok(SyncService::new(
        db,
        rules(config),
        crate::ingest_setup::event_rules(config),
        tz,
    ))
}

/// Job kind of the periodic geolocation sweep.
pub const GEO_SWEEP_KIND: &str = "geo_sweep";
/// Period of the sweep.
pub const GEO_SWEEP_EVERY: Duration = Duration::from_secs(24 * 3600);

fn geo_sweep_job(at: Timestamp) -> NewJob {
    NewJob {
        kind: GEO_SWEEP_KIND.into(),
        key: "all".into(),
        payload: serde_json::json!({}),
        priority: jobs::priority::BACKFILL,
        run_after: Some(at),
        // A periodic job re-schedules itself on success only: keep retrying (with
        // capped backoff) rather than stopping for good after a few failures.
        max_attempts: 1000,
    }
}

/// Payload of [`GeoSweepJob`] (none).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct GeoSweepPayload {}

/// `geo_sweep`: runs the geo module's backfill enqueuer (items never scanned — e.g.
/// coordinates written by sync, files that reappeared — get a `geo` job; stale places
/// are re-geocoded) and schedules itself again a day later.
pub struct GeoSweepJob {
    db: Db,
}

impl JobHandler for GeoSweepJob {
    const KIND: &'static str = GEO_SWEEP_KIND;
    type Payload = GeoSweepPayload;

    async fn run(&self, ctx: JobContext, _p: GeoSweepPayload) -> Result<(), JobError> {
        let now = ctx.now();
        let report = gallery_library::geo::backfill(&self.db, now)
            .await
            .map_err(|e| JobError::Retry {
                message: e.to_string(),
                after: None,
            })?;
        tracing::info!(
            enqueued = report.enqueued,
            geocoded = report.geocoded,
            "geo sweep"
        );
        let next = geo_sweep_job(now.saturating_add(GEO_SWEEP_EVERY));
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            jobs::enqueue(tx, &next, now)?;
            Ok(())
        })
        .await
    }
}

/// Registers the package's job handlers.
pub fn register_handlers(engine: &mut JobEngine, state: &AppState) {
    engine.register(
        GeoSweepJob {
            db: state.db().clone(),
        },
        KindConfig::default(),
    );
    crate::phone_people::register_handlers(engine, state);
}

/// Start-up scheduling: the daily geo sweep (a day from now — the start-up backfill
/// covers the present; enqueueing only ever moves a queued run earlier, so a pending
/// run is kept) and the album seed sweep.
pub async fn startup(state: &AppState, now: Timestamp) -> anyhow::Result<()> {
    let db = state.db();
    db.write(move |tx| -> gallery_db::Result<()> {
        jobs::enqueue(tx, &geo_sweep_job(now.saturating_add(GEO_SWEEP_EVERY)), now)?;
        Ok(())
    })
    .await?;
    crate::phone_people::startup(db, state.faces().recognizer_id(), now).await
}
