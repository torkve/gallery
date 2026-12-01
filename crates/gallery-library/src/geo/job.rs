//! The `geo` job and the geolocation backfill.
//!
//! `geo` (key `media:<id>`, payload `{"media_id": <id>}`): for an item without a
//! location that was never scanned, reads the master file's metadata through the media
//! worker (EXIF GPS for images, QuickTime/ISO 6709 location for videos) and stores the
//! position; then (re)assigns the place whenever the stored coordinates differ from the
//! ones the place was computed from. All effects are written in the transaction that
//! completes the job. A position is only ever written into a row that has none, so
//! manual and device locations always win.
//!
//! A file the worker cannot read for good (unsupported, too large, undecodable,
//! rejected by ffprobe) is recorded as `unreadable` and not scanned again; any other
//! failure, including ffprobe missing on the host, is retried and leaves the item
//! unscanned.
//!
//! The backfill ([`backfill`]) enqueues `geo` for items never scanned and re-geocodes
//! in place the rows whose place is stale (coordinates changed by a writer outside
//! this module, or a newer dataset).

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use gallery_db::jobs::{JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob, priority};
use gallery_db::{Db, jobs};
use gallery_media::{Derivatives, ErrorKind, ProduceError, WorkerError};
use gallery_types::{ChangeEntity, ChangeOp, GeoPoint, MediaId, Timestamp};

use super::geocoder::Geocoder;
use super::places::geocode_media;
use crate::error::{Error, Result};
use crate::files::FileLocation;

/// Job kind.
pub const KIND: &str = "geo";

/// Payload of `geo` jobs (the same shape as the ingest pipeline's per-item jobs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeoPayload {
    /// Media item.
    pub media_id: MediaId,
}

/// The `geo` job for `id` at `priority`.
pub fn geo_job(id: MediaId, priority: i32) -> NewJob {
    NewJob {
        kind: KIND.to_owned(),
        key: format!("media:{id}"),
        payload: serde_json::json!({ "media_id": id }),
        priority,
        run_after: None,
        max_attempts: 5,
    }
}

/// Default worker settings of the kind (metadata reads are short).
pub fn default_kind_config() -> KindConfig {
    KindConfig {
        concurrency: 2,
        lease: Duration::from_secs(300),
        ..KindConfig::default()
    }
}

/// Registers the `geo` handler. `media` is the media-worker front end (the same
/// [`Derivatives`] the ingest package uses); `config` usually
/// [`default_kind_config`] with the configured concurrency.
pub fn register_handlers(engine: &mut JobEngine, media: Derivatives, config: KindConfig) {
    engine.register(GeoJob { media }, config);
}

/// Parses and indexes the embedded dataset (≈ 30 ms) on a dedicated thread, so the
/// first geocoding inside a write transaction does not pay for it. Idempotent.
pub async fn warm_up() {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("geo-warm-up".into())
        .spawn(move || {
            Geocoder::embedded();
            let _ = tx.send(());
        });
    if spawned.is_err() || rx.await.is_err() {
        tracing::warn!("loading the geocoding dataset failed");
    }
}

/// Outcome of reading a file's position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scan {
    /// The file has a valid position.
    Gps(GeoPoint),
    /// The file has no (valid) position.
    NoGps,
    /// The worker could not read the file.
    Unreadable,
}

impl Scan {
    fn result(&self) -> &'static str {
        match self {
            Scan::Gps(_) => "gps",
            Scan::NoGps => "none",
            Scan::Unreadable => "unreadable",
        }
    }
}

/// The `geo` handler.
pub struct GeoJob {
    media: Derivatives,
}

impl GeoJob {
    /// A handler using `media` for metadata.
    pub fn new(media: Derivatives) -> GeoJob {
        GeoJob { media }
    }
}

struct ItemState {
    location: FileLocation,
    needs_scan: bool,
    /// `geo_media.scan_seq` before the file is read.
    seq: i64,
}

fn item_state(conn: &Connection, id: MediaId) -> Result<Option<ItemState>> {
    let row: Option<(bool, bool, bool, i64)> = conn
        .query_row(
            "SELECT m.lat IS NOT NULL, m.offline, g.scanned_at IS NOT NULL, \
                 coalesce(g.scan_seq, 0) \
             FROM media m LEFT JOIN geo_media g ON g.media_id = m.id WHERE m.id = ?1",
            [id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<bool>>(2)?.unwrap_or(false),
                    r.get(3)?,
                ))
            },
        )
        .optional()?;
    let Some((located, offline, scanned, seq)) = row else {
        return Ok(None);
    };
    let master = crate::media::master_file(conn, id)?;
    Ok(Some(ItemState {
        location: master.location,
        needs_scan: !located && !scanned && !offline,
        seq,
    }))
}

fn job_error(e: Error) -> JobError {
    match e {
        Error::Db(e) => JobError::Db(e),
        other => JobError::Retry {
            message: other.to_string(),
            after: None,
        },
    }
}

impl GeoJob {
    async fn scan(&self, loc: FileLocation) -> Result<Option<Scan>, JobError> {
        // Resolve beneath the root (no symlink escapes) before handing the path out.
        let check = loc.clone();
        let opened =
            tokio::task::spawn_blocking(move || crate::files::open_beneath(&check).map(drop))
                .await
                .map_err(|e| JobError::Retry {
                    message: e.to_string(),
                    after: None,
                })?;
        match opened {
            Ok(()) => {}
            // Offline: leave it unscanned; the backfill retries once the file is back.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(JobError::Retry {
                    message: format!("opening the master file: {e}"),
                    after: None,
                });
            }
        }
        match self.media.metadata(&loc.display_path()).await {
            Ok((md, _)) => Ok(Some(match md.gps.filter(|g| g.validate().is_ok()) {
                Some(p) => Scan::Gps(p),
                None => Scan::NoGps,
            })),
            // Permanent failures of this file (ffprobe rejecting it included): never
            // scanned again automatically. ffprobe missing or not startable on this host
            // (`FfmpegUnavailable`) is no fault of the file: it is retried, and after
            // the last attempt the item stays unscanned, so the start-up backfill
            // enqueues it again.
            Err(ProduceError::Worker(WorkerError::Remote(e)))
                if matches!(
                    e.kind,
                    ErrorKind::Unsupported
                        | ErrorKind::TooLarge
                        | ErrorKind::Decode
                        | ErrorKind::Invalid
                        | ErrorKind::Ffmpeg
                ) =>
            {
                tracing::debug!(error = %e, "geo: master file unreadable");
                Ok(Some(Scan::Unreadable))
            }
            Err(ProduceError::Worker(WorkerError::Remote(e))) if e.kind == ErrorKind::NotFound => {
                Ok(None)
            }
            Err(e) => Err(JobError::Retry {
                message: e.to_string(),
                after: None,
            }),
        }
    }
}

impl JobHandler for GeoJob {
    const KIND: &'static str = KIND;
    type Payload = GeoPayload;

    async fn run(&self, ctx: JobContext, p: GeoPayload) -> Result<(), JobError> {
        let id = p.media_id;
        let state = match ctx.db().read(move |tx| item_state(tx, id)).await {
            Ok(Some(s)) => s,
            Ok(None) | Err(Error::NotFound(_)) => return Ok(()),
            Err(e) => return Err(job_error(e)),
        };
        let scan = if state.needs_scan {
            self.scan(state.location).await?.map(|s| (s, state.seq))
        } else {
            None
        };
        let now = ctx.now();
        ctx.complete_with(move |tx| apply(tx, Geocoder::embedded(), id, scan, now))
            .await
            .map(drop)
            .map_err(job_error)
    }
}

/// Writes a scan result and brings the place up to date, recording a `change_log`
/// row when the item changed. Returns whether it changed. `scan` carries the item's
/// [`scan_seq`] read before the file was: a scan is discarded when a decision or a
/// rescan request happened meanwhile.
pub fn apply(
    conn: &Connection,
    geocoder: &Geocoder<'_>,
    id: MediaId,
    scan: Option<(Scan, i64)>,
    now: Timestamp,
) -> Result<bool> {
    if !crate::query::media_exists(conn, id, gallery_types::Visibility::All)? {
        return Ok(false);
    }
    let mut changed = false;
    // A scan read outside this transaction is stale when the position was decided or
    // a rescan was requested in the meantime (both advance `scan_seq`).
    let scan = match scan {
        Some((scan, seq)) if scan_seq(conn, id)? == seq => Some(scan),
        _ => None,
    };
    if let Some(scan) = scan {
        if let Scan::Gps(p) = scan {
            changed |= conn.execute(
                "UPDATE media SET lat = ?2, lon = ?3, alt = ?4, location_source = 'exif' \
                 WHERE id = ?1 AND lat IS NULL",
                params![id, p.lat, p.lon, p.alt],
            )? > 0;
        }
        mark_scanned(conn, id, scan.result(), now)?;
    }
    if place_is_stale(conn, geocoder, id)? {
        changed |= geocode_media(conn, geocoder, id, now)?;
    }
    super::places::announce_listed(conn, &[id], now)?;
    if changed {
        gallery_db::changelog::record_change(
            conn,
            ChangeEntity::Media,
            id.0,
            ChangeOp::Update,
            gallery_db::changelog::media_scope(conn, id.0)?,
            now,
        )?;
    }
    Ok(changed)
}

/// Records that the item's position was decided (`result`: `gps`, `none`,
/// `unreadable`, `decided`).
pub(crate) fn mark_scanned(
    conn: &Connection,
    id: MediaId,
    result: &str,
    now: Timestamp,
) -> Result<()> {
    conn.execute(
        "INSERT INTO geo_media (media_id, scanned_at, scan_result, scan_seq, updated_at) \
         VALUES (?1, ?2, ?3, 1, ?2) \
         ON CONFLICT (media_id) DO UPDATE SET scanned_at = excluded.scanned_at, \
             scan_result = excluded.scan_result, scan_seq = scan_seq + 1, \
             updated_at = excluded.updated_at",
        params![id, now, result],
    )?;
    Ok(())
}

/// The item's scan sequence: advanced by every decision ([`mark_scanned`]) and rescan
/// request; 0 when the item has no `geo_media` row.
pub fn scan_seq(conn: &Connection, id: MediaId) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT scan_seq FROM geo_media WHERE media_id = ?1",
            [id],
            |r| r.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Whether the place was computed from other coordinates (or another dataset) than
/// the row's current ones.
fn place_is_stale(conn: &Connection, geocoder: &Geocoder<'_>, id: MediaId) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT g.media_id IS NULL OR g.geocoded_lat IS NOT m.lat \
             OR g.geocoded_lon IS NOT m.lon OR (m.lat IS NOT NULL AND g.dataset IS NOT ?2) \
         FROM media m LEFT JOIN geo_media g ON g.media_id = m.id WHERE m.id = ?1",
        params![id, geocoder.dataset().version],
        |r| r.get(0),
    )?)
}

/// Marks `id` for a fresh read of its file and enqueues `geo` (an item that already
/// has a location keeps it; see the module docs).
pub fn request_rescan(conn: &Connection, id: MediaId, now: Timestamp) -> Result<()> {
    // Advances the sequence even when the item has no row yet, so a first scan in
    // flight is discarded too.
    conn.execute(
        "INSERT INTO geo_media (media_id, scan_seq, updated_at) VALUES (?1, 1, ?2) \
         ON CONFLICT (media_id) DO UPDATE SET scanned_at = NULL, scan_result = NULL, \
             scan_seq = scan_seq + 1, updated_at = excluded.updated_at",
        params![id, now],
    )?;
    jobs::enqueue(conn, &geo_job(id, priority::NORMAL), now)?;
    Ok(())
}

/// Hook of the manual location mutation when nothing changed: an explicit clear of an
/// item without a location still records the decision.
pub(crate) fn on_location_unchanged(
    conn: &Connection,
    id: MediaId,
    loc: Option<&GeoPoint>,
    now: Timestamp,
) -> Result<()> {
    if loc.is_none() {
        mark_scanned(conn, id, "decided", now)?;
    }
    Ok(())
}

/// Hook of the manual location mutation (`media::set_location`), in its transaction:
/// assigns the place of the new position (or clears it) and marks the item decided,
/// so a cleared location is not refilled from the file by the backfill.
pub(crate) fn on_location_set(conn: &Connection, id: MediaId, now: Timestamp) -> Result<()> {
    mark_scanned(conn, id, "decided", now)?;
    geocode_media(conn, Geocoder::embedded(), id, now)?;
    Ok(())
}

/// What one [`backfill`] pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillReport {
    /// `geo` jobs enqueued for items never scanned.
    pub enqueued: u64,
    /// Items whose stale place was recomputed in place.
    pub geocoded: u64,
    /// `places` rows refreshed from a new GeoNames snapshot.
    pub places_refreshed: u64,
}

/// Items without a location that were never scanned. Items imported by the ingest
/// pipeline (rolls other than `shotwell`) count as scanned: ingest stores the file's
/// position when it has one.
const UNSCANNED: &str = "SELECT m.id FROM media m \
    LEFT JOIN geo_media g ON g.media_id = m.id \
    LEFT JOIN import_rolls r ON r.id = m.import_roll_id \
    WHERE m.id > ?1 AND m.lat IS NULL AND m.offline = 0 AND g.scanned_at IS NULL \
      AND (r.id IS NULL OR r.source = 'shotwell') \
    ORDER BY m.id LIMIT ?2";

/// Located items whose place is stale.
const STALE: &str = "SELECT m.id FROM media m \
    LEFT JOIN geo_media g ON g.media_id = m.id \
    WHERE m.id > ?1 AND m.lat IS NOT NULL AND (g.media_id IS NULL \
      OR g.geocoded_lat IS NOT m.lat OR g.geocoded_lon IS NOT m.lon OR g.dataset IS NOT ?3) \
    ORDER BY m.id LIMIT ?2";

fn ids_of(conn: &Connection, sql: &str, params: impl rusqlite::Params) -> Result<Vec<MediaId>> {
    let mut stmt = conn.prepare(sql)?;
    let ids = stmt
        .query_map(params, |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids)
}

fn chunk_limit(limit: usize) -> i64 {
    i64::try_from(limit).unwrap_or(i64::MAX)
}

/// One chunk of the backfill: enqueues `geo` for up to `limit` unscanned items after
/// `after`, at backfill priority. Returns the ids handled (empty = done).
pub fn enqueue_unscanned(
    conn: &Connection,
    after: MediaId,
    limit: usize,
    now: Timestamp,
) -> Result<Vec<MediaId>> {
    let ids = ids_of(conn, UNSCANNED, params![after, chunk_limit(limit)])?;
    for &id in &ids {
        jobs::enqueue(conn, &geo_job(id, priority::BACKFILL), now)?;
    }
    Ok(ids)
}

/// One chunk of the place sweep: recomputes the place of up to `limit` stale items
/// after `after`. Returns the ids handled (empty = done).
pub fn geocode_stale(
    conn: &Connection,
    geocoder: &Geocoder<'_>,
    after: MediaId,
    limit: usize,
    now: Timestamp,
) -> Result<Vec<MediaId>> {
    let ids = ids_of(
        conn,
        STALE,
        params![after, chunk_limit(limit), geocoder.dataset().version],
    )?;
    for &id in &ids {
        apply(conn, geocoder, id, None, now)?;
    }
    Ok(ids)
}

/// The whole backfill, in write chunks of [`crate::WRITE_CHUNK`] items: enqueues
/// `geo` for every unscanned item and recomputes every stale place. `gallery serve`
/// runs it at start-up; cheap when there is nothing to do.
pub async fn backfill(db: &Db, now: Timestamp) -> Result<BackfillReport> {
    warm_up().await;
    let mut report = BackfillReport::default();
    // A new embedded snapshot: existing places get its names and coordinates first,
    // then the stale sweep below recomputes the media places.
    let refreshed = db
        .write(move |tx| {
            super::places::refresh_places(tx, super::dataset::Dataset::embedded(), now)
        })
        .await?;
    report.places_refreshed = refreshed.updated;
    for stale in [false, true] {
        let mut after = MediaId(0);
        loop {
            let ids = db
                .write(move |tx| {
                    if stale {
                        geocode_stale(tx, Geocoder::embedded(), after, crate::WRITE_CHUNK, now)
                    } else {
                        enqueue_unscanned(tx, after, crate::WRITE_CHUNK, now)
                    }
                })
                .await?;
            let Some(&last) = ids.last() else { break };
            let n = ids.len() as u64;
            if stale {
                report.geocoded += n;
            } else {
                report.enqueued += n;
            }
            after = last;
        }
    }
    if report.enqueued > 0 {
        db.notify_jobs();
    }
    Ok(report)
}
