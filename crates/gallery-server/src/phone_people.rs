//! People links from phones (DESIGN.md §11.3 "People"), on top of the faces crate:
//!
//! * **Reference faces** (Contacts link): a phone uploads a contact photo for a person
//!   (`POST /people/{id}/reference-faces`). The JPEG is stored as a companion file,
//!   decoded only by the media worker and embedded by the face engine in the
//!   `phone_reference_face` job. Reference faces are not library faces — a face row
//!   needs a media item — so they live in `reference_faces` with their own embedding.
//!   Once embedded, each one is also registered as a person-level reference
//!   embedding of its person (`gallery_faces::references`, in the same transaction),
//!   which makes it a recognition seed that can suggest but never auto-confirm. A new
//!   upload for the contact withdraws the old seed until the new image is embedded;
//!   revoking the device withdraws all of its seeds; a model change re-embeds the
//!   stored image ([`startup`] / [`models_loaded`]).
//! * **Contact matches** (`GET /people/contact-matches`): each embedded reference face
//!   of the caller is scored against the recognition seeds (confirmed faces and other
//!   references, `gallery_faces::references::score_with`); the best person above the
//!   match threshold that has no contact link on that device is proposed.
//! * **Album is person X** (`person_links` source `album`): the `phone_album_seeds` job
//!   turns the single face of each photo in that phone album (as reported by the
//!   linking device through `/sync/assets`) into a confirmed seed of the person via
//!   [`gallery_faces::ops::assign_face`]. Photos with several faces, faces already
//!   confirmed for someone, and faces rejected for the person are left alone. It runs
//!   per photo right after its faces are detected ([`album_seeds_hook`], the faces
//!   pipeline's "faces detected" hook), shortly after a link changes, and as a 6-hourly
//!   full sweep (safety net, also for album membership changes of scanned photos).

use std::path::PathBuf;
use std::time::Duration;

use gallery_db::rusqlite::{self, Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use gallery_db::jobs::{self, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob};
use gallery_db::{Db, Migration, MigrationSet};
use gallery_faces::Faces;
use gallery_library::ingest::Ingest;
use gallery_library::roots::{RootKind, ensure_root};
use gallery_types::api::ErrorCode;
use gallery_types::api::people::PersonLinkSource;
use gallery_types::api::sync::ContactMatch;
use gallery_types::tags::name_key;
use gallery_types::{DeviceId, FaceId, MediaKind, PersonId, Sha256Digest, Timestamp};

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

/// Migrations of the `phone_people` namespace (after `faces`).
pub const MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "phone_people",
    migrations: &[
        Migration {
            version: 1,
            name: "init",
            sql: include_str!("../migrations/phone_people/0001_init.sql"),
        },
        // Security hardening: upload tokens die with their authority; no writes for
        // a revoked device (docs/SECURITY.md "Credential lifecycle").
        Migration {
            version: 2,
            name: "credential_lifecycle",
            sql: include_str!("../migrations/phone_people/0002_credential_lifecycle.sql"),
        },
    ],
};

/// Largest reference image (bytes).
pub const MAX_REFERENCE_BYTES: usize = 1 << 20;
/// Largest reference image (pixels).
pub const MAX_REFERENCE_PIXELS: u64 = 16_000_000;
/// Most reference faces per device.
pub const MAX_REFERENCE_FACES_PER_DEVICE: i64 = 2000;
/// Longest edge the reference image is analysed at.
const ANALYSIS_EDGE: u32 = 1024;
/// Job kind: embed one reference face.
pub const REFERENCE_FACE_KIND: &str = "phone_reference_face";
/// Job kind: album → person seeds.
pub const ALBUM_SEEDS_KIND: &str = "phone_album_seeds";
/// Period of the album seed sweep.
const ALBUM_SEEDS_EVERY: Duration = Duration::from_secs(6 * 3600);
/// Delay of a sweep requested by a change (lets a burst of changes coalesce).
const ALBUM_SEEDS_DELAY: Duration = Duration::from_secs(60);
/// Photos confirmed per album link and sweep (only photos with exactly one
/// unreviewed face qualify, so every sweep makes progress).
const MAX_SEED_MEDIA: i64 = 5000;

/// Directory of companion files (`<data_dir>/companions`).
pub fn companions_dir(state: &AppState) -> PathBuf {
    crate::ingest_setup::companions_dir(state.config())
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(ErrorCode::ValidationFailed, message.into())
}

fn job_db(e: impl std::fmt::Display) -> JobError {
    JobError::Retry {
        message: e.to_string(),
        after: None,
    }
}

// ----- reference faces --------------------------------------------------------------

/// `POST /people/{id}/reference-faces` for `device`: validates and stores the JPEG,
/// (re)places the device's reference face for `external_id` and enqueues embedding.
/// Returns the reference face id.
pub async fn store_reference_face(
    state: &AppState,
    device: DeviceId,
    person: PersonId,
    source: PersonLinkSource,
    external_id: &str,
    body: &[u8],
) -> ApiResult<i64> {
    if source != PersonLinkSource::Contact {
        return Err(invalid(
            "source: only `contact` reference faces are accepted",
        ));
    }
    let external_id = external_id.trim().to_owned();
    if !gallery_library::sync::valid_text(&external_id) {
        return Err(invalid("external_id: 1..=512 bytes, no control characters"));
    }
    if body.len() > MAX_REFERENCE_BYTES {
        return Err(ApiError::new(
            ErrorCode::UploadSizeExceeded,
            format!("reference images are at most {MAX_REFERENCE_BYTES} bytes"),
        ));
    }
    let frame = gallery_media::jpeg::scan(body)
        .and_then(|i| i.frame)
        .filter(|f| f.is_displayable())
        .ok_or_else(|| ApiError::new(ErrorCode::UnsupportedFormat, "not a JPEG image"))?;
    if u64::from(frame.width) * u64::from(frame.height) > MAX_REFERENCE_PIXELS {
        return Err(invalid(format!(
            "reference images are at most {MAX_REFERENCE_PIXELS} pixels"
        )));
    }
    let sha: [u8; 32] = Sha256::digest(body).into();
    let dir = companions_dir(state);
    // One file per (device, contact) and content: no two rows share a file, so
    // removing a replaced image can never race another row's creation.
    let ext_key: [u8; 32] = Sha256::digest(external_id.as_bytes()).into();
    let rel = format!(
        "{REFERENCE_DIR}/{device}/{}-{}.jpg",
        hex(&ext_key[..12]),
        hex(&sha[..12])
    );
    let path = dir.join(&rel);
    // Cheap checks before any file is written (repeated in the write transaction).
    {
        let ext = external_id.clone();
        state
            .db()
            .read(move |tx| -> ApiResult<()> { admit(tx, device, person, &ext) })
            .await?;
    }
    // Held until the replaced file is gone (see [`REFERENCE_FILES`]).
    let _files = REFERENCE_FILES.lock().await;
    let created = {
        let (path, data) = (path.clone(), body.to_vec());
        tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
            if path.exists() {
                return Ok(false);
            }
            let parent = path
                .parent()
                .ok_or_else(|| std::io::Error::other("no parent directory"))?;
            std::fs::create_dir_all(parent)?;
            let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
            std::io::Write::write_all(&mut tmp, &data)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&path).map_err(|e| e.error)?;
            Ok(true)
        })
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?
    };
    let now = state.now();
    let size = i64::try_from(body.len()).unwrap_or(i64::MAX);
    let digest = Sha256Digest(sha);
    let written = {
        let rel = rel.clone();
        state
            .db()
            .write(move |tx| -> ApiResult<(i64, Option<String>)> {
                admit(tx, device, person, &external_id)?;
                let root = ensure_root(tx, &dir, RootKind::Companion, now)?;
                let old: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT id, rel_path FROM reference_faces \
                     WHERE device_id = ?1 AND source = 'contact' AND external_id = ?2",
                        params![device, external_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(gallery_db::Error::from)?;
                tx.execute(
                "INSERT INTO reference_faces (device_id, source, external_id, person_id, root_id, \
                     rel_path, sha256, size, state, created_at, updated_at) \
                 VALUES (?1, 'contact', ?2, ?3, ?4, ?5, ?6, ?7, 'pending', ?8, ?8) \
                 ON CONFLICT (device_id, source, external_id) DO UPDATE SET \
                     person_id = excluded.person_id, root_id = excluded.root_id, \
                     rel_path = excluded.rel_path, sha256 = excluded.sha256, size = excluded.size, \
                     state = 'pending', model_id = NULL, dim = NULL, vec = NULL, quality = NULL, \
                     error = NULL, updated_at = excluded.updated_at",
                params![device, external_id, person, root, rel, digest, size, now],
            )
            .map_err(gallery_db::Error::from)?;
                let id: i64 = tx
                    .query_row(
                        "SELECT id FROM reference_faces \
                     WHERE device_id = ?1 AND source = 'contact' AND external_id = ?2",
                        params![device, external_id],
                        |r| r.get(0),
                    )
                    .map_err(gallery_db::Error::from)?;
                jobs::enqueue(tx, &reference_job(id), now)?;
                // The new image (possibly for another person) is not a seed until it
                // is embedded: withdraw the old one now.
                gallery_faces::references::remove(
                    tx,
                    &gallery_faces::references::ReferenceKey::contact(device, external_id.clone()),
                    now,
                )?;
                let stale = old
                    .map(|(_, p)| p)
                    .filter(|p| *p != rel)
                    .filter(|p| !rel_in_use(tx, p).unwrap_or(true));
                Ok((id, stale))
            })
            .await
    };
    let (id, stale) = match written {
        Ok(v) => v,
        Err(e) => {
            // Never leave a file behind that no row references.
            if created {
                let still_used = {
                    let rel = rel.clone();
                    state
                        .db()
                        .read(move |tx| rel_in_use(tx, &rel).map_err(gallery_db::Error::from))
                        .await
                        .unwrap_or(true)
                };
                if !still_used {
                    remove_companion(path).await;
                }
            }
            return Err(e);
        }
    };
    state.db().notify_jobs();
    if let Some(p) = stale {
        remove_companion(companions_dir(state).join(p)).await;
    }
    Ok(id)
}

/// The person exists and the device may store one more reference face for
/// `external_id` (replacing its own is always allowed).
fn admit(
    conn: &Connection,
    device: DeviceId,
    person: PersonId,
    external_id: &str,
) -> ApiResult<()> {
    let db = |e: rusqlite::Error| ApiError::from(gallery_db::Error::from(e));
    // In the writing transaction: a request authenticated just before the device was
    // unpaired must not recreate a row after the revocation cleanup.
    gallery_library::sync::authority::ensure_device_live(conn, device)?;
    let exists = conn
        .query_row("SELECT 1 FROM persons WHERE id = ?1", [person], |_| Ok(()))
        .optional()
        .map_err(db)?
        .is_some();
    if !exists {
        return Err(ApiError::new(ErrorCode::NotFound, "person not found"));
    }
    let (own, total): (bool, i64) = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM reference_faces WHERE device_id = ?1 \
                     AND source = 'contact' AND external_id = ?2), \
                    (SELECT count(*) FROM reference_faces WHERE device_id = ?1)",
            params![device, external_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db)?;
    if !own && total >= MAX_REFERENCE_FACES_PER_DEVICE {
        return Err(ApiError::new(
            ErrorCode::QuotaExceeded,
            "too many reference faces for this device",
        ));
    }
    Ok(())
}

fn rel_in_use(conn: &Connection, rel: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM reference_faces WHERE rel_path = ?1 LIMIT 1",
            [rel],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

async fn remove_companion(path: PathBuf) {
    if let Err(e) = tokio::fs::remove_file(&path).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %path.display(), error = %e, "removing a reference image failed");
    }
}

fn reference_job(id: i64) -> NewJob {
    NewJob {
        kind: REFERENCE_FACE_KIND.into(),
        key: format!("ref:{id}"),
        payload: serde_json::json!({ "id": id }),
        priority: jobs::priority::NORMAL,
        run_after: None,
        max_attempts: 5,
    }
}

/// Whether `device` belongs to `user`.
pub async fn device_owned_by(
    state: &AppState,
    device: DeviceId,
    user: gallery_types::UserId,
) -> ApiResult<bool> {
    Ok(state
        .db()
        .read(move |tx| -> Result<bool, gallery_db::Error> {
            Ok(tx
                .query_row(
                    "SELECT 1 FROM devices WHERE id = ?1 AND user_id = ?2",
                    params![device, user],
                    |_| Ok(()),
                )
                .optional()?
                .is_some())
        })
        .await?)
}

/// Serialises every change to reference-face companion files in this process: storing
/// (file write → row → removal of the replaced file), device cleanup and the orphan
/// sweep. Without it a replace racing a restore of the same contact photo could delete
/// the file the current row points to.
static REFERENCE_FILES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Directory of reference images below the companions directory.
const REFERENCE_DIR: &str = "reference-faces";

/// A reference file younger than this is never swept: it may belong to a write of
/// another process (the CLI) that has not committed its row yet.
const SWEEP_GRACE: Duration = Duration::from_secs(600);

/// A faces-domain error inside a `gallery_db` transaction closure (only database
/// errors are possible there).
fn faces_db(e: gallery_faces::Error) -> gallery_db::Error {
    match e {
        gallery_faces::Error::Db(d) => d,
        other => {
            gallery_db::Error::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(other)))
        }
    }
}

fn forget_rows(
    tx: &Connection,
    device: DeviceId,
    now: Timestamp,
) -> Result<Vec<String>, gallery_db::Error> {
    let mut stmt = tx.prepare("SELECT rel_path FROM reference_faces WHERE device_id = ?1")?;
    let paths = stmt
        .query_map([device], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    tx.execute("DELETE FROM reference_faces WHERE device_id = ?1", [device])?;
    // Their person-level seeds too (withdrawing the suggestions resting on them).
    gallery_faces::references::remove_device(tx, device, now).map_err(faces_db)?;
    // The device's own person links (contacts, albums) go with it.
    let people: Vec<i64> = tx
        .prepare("SELECT DISTINCT person_id FROM person_links WHERE device_id = ?1")?
        .query_map([device], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    tx.execute("DELETE FROM person_links WHERE device_id = ?1", [device])?;
    for p in people {
        gallery_db::changelog::record_change(
            tx,
            gallery_types::ChangeEntity::Person,
            p,
            gallery_types::ChangeOp::Update,
            gallery_db::changelog::ChangeScope::Public,
            now,
        )?;
    }
    // Also done by the revocation itself (trigger `upload_tokens_device_revoked`);
    // here for the cleanup that runs before it.
    tx.execute(
        "UPDATE uploads SET token_hash = NULL WHERE device_id = ?1 AND token_hash IS NOT NULL",
        [device],
    )?;
    Ok(paths)
}

/// Revokes `device` of `owner` (`None`: any owner) and removes everything it left in
/// the phone-people tables — reference faces and their seeds, its person links, its
/// upload tokens — **in the same transaction** as the revocation, then deletes the
/// reference images. A write the device sends concurrently either commits before
/// (and is cleaned up here) or fails afterwards (the revocation guard triggers), so
/// nothing of the device survives. Used by `DELETE /account/devices/{id}` and
/// `DELETE /devices/self`; `gallery user reset` does the same through
/// [`forget_device_rows`].
pub async fn revoke_and_forget(
    state: &AppState,
    owner: Option<gallery_types::UserId>,
    device: DeviceId,
    client: &gallery_auth::ClientInfo,
) -> ApiResult<()> {
    let now = state.now();
    let actor = gallery_auth::admin::Actor {
        user_id: owner,
        ip: client.ip.map(|ip| ip.to_string()),
    };
    let _files = REFERENCE_FILES.lock().await;
    let paths = state
        .db()
        .write(move |tx| -> ApiResult<Vec<String>> {
            let paths = forget_rows(tx, device, now)?;
            gallery_auth::admin::revoke_device(tx, &actor, device, owner, now)?;
            Ok(paths)
        })
        .await?;
    let dir = companions_dir(state);
    for p in paths {
        remove_companion(dir.join(p)).await;
    }
    Ok(())
}

/// The cleanup of [`revoke_and_forget`] without the revocation (tests, repairs).
pub async fn forget_device(state: &AppState, device: DeviceId) -> ApiResult<()> {
    let now = state.now();
    let _files = REFERENCE_FILES.lock().await;
    let paths = state
        .db()
        .write(move |tx| forget_rows(tx, device, now))
        .await?;
    let dir = companions_dir(state);
    for p in paths {
        remove_companion(dir.join(p)).await;
    }
    Ok(())
}

/// The database half of a device cleanup (see [`revoke_and_forget`]) for a caller
/// that revokes in its own transaction (`gallery user reset`). Returns the reference
/// images (relative to the companions directory) to delete after the commit, with
/// [`remove_reference_files`].
pub fn forget_device_rows(
    tx: &Connection,
    device: DeviceId,
    now: Timestamp,
) -> Result<Vec<String>, gallery_db::Error> {
    forget_rows(tx, device, now)
}

/// Deletes reference images returned by [`forget_device_rows`] (blocking; the CLI).
pub fn remove_reference_files(companions: &std::path::Path, paths: &[String]) {
    for p in paths {
        let path = companions.join(p);
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), error = %e, "removing a reference image failed");
        }
    }
}

/// Deletes reference images that no `reference_faces` row points to — left behind
/// when a person was deleted or merged (the rows cascade, the files stay), or by a
/// crash between a file write and its row. Files younger than [`SWEEP_GRACE`] are
/// kept. Returns the number removed.
pub async fn sweep_reference_files(db: &Db, companions: PathBuf) -> anyhow::Result<usize> {
    let _files = REFERENCE_FILES.lock().await;
    let used: std::collections::HashSet<String> = db
        .read(|tx| -> Result<_, gallery_db::Error> {
            let mut stmt = tx.prepare("SELECT rel_path FROM reference_faces")?;
            let v = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(v)
        })
        .await?;
    let removed = tokio::task::spawn_blocking(move || -> std::io::Result<usize> {
        let base = companions.join(REFERENCE_DIR);
        let devices = match std::fs::read_dir(&base) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let mut removed = 0;
        for dev in devices.flatten() {
            let Ok(ft) = dev.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let Some(dev_name) = dev.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            for f in std::fs::read_dir(dev.path())?.flatten() {
                let Some(name) = f.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let rel = format!("{REFERENCE_DIR}/{dev_name}/{name}");
                let Ok(meta) = f.metadata() else { continue };
                let young = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.elapsed().ok())
                    .is_none_or(|age| age < SWEEP_GRACE);
                if !meta.is_file() || used.contains(&rel) || young {
                    continue;
                }
                match std::fs::remove_file(f.path()) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => tracing::warn!(path = %rel, error = %e, "removing an orphaned reference image failed"),
                }
            }
        }
        Ok(removed)
    })
    .await??;
    if removed > 0 {
        tracing::info!(removed, "removed orphaned reference images");
    }
    Ok(removed)
}

/// Job kind: the reference image orphan sweep.
pub const REFERENCE_SWEEP_KIND: &str = "phone_reference_sweep";
/// Period of the sweep.
const REFERENCE_SWEEP_EVERY: Duration = Duration::from_secs(24 * 3600);

fn reference_sweep_job(at: Timestamp) -> NewJob {
    NewJob {
        kind: REFERENCE_SWEEP_KIND.into(),
        key: "all".into(),
        payload: serde_json::json!({}),
        priority: jobs::priority::BACKFILL,
        run_after: Some(at),
        max_attempts: 1000,
    }
}

/// Payload of [`ReferenceSweepJob`] (none).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ReferenceSweepPayload {}

/// `phone_reference_sweep`: [`sweep_reference_files`], then again a day later.
pub struct ReferenceSweepJob {
    db: Db,
    companions: PathBuf,
}

impl JobHandler for ReferenceSweepJob {
    const KIND: &'static str = REFERENCE_SWEEP_KIND;
    type Payload = ReferenceSweepPayload;

    async fn run(&self, ctx: JobContext, _p: ReferenceSweepPayload) -> Result<(), JobError> {
        let now = ctx.now();
        sweep_reference_files(&self.db, self.companions.clone())
            .await
            .map_err(job_db)?;
        let next = reference_sweep_job(now.saturating_add(REFERENCE_SWEEP_EVERY));
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            jobs::enqueue(tx, &next, now)?;
            Ok(())
        })
        .await
    }
}

/// Payload of [`ReferenceFaceJob`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ReferencePayload {
    /// `reference_faces.id`.
    pub id: i64,
}

/// `phone_reference_face`: decodes the reference image in the media worker, detects
/// and embeds its largest good face with the configured engine.
pub struct ReferenceFaceJob {
    faces: Faces,
    ingest: Ingest,
}

impl ReferenceFaceJob {
    /// The handler with this faces service (engine, settings) and ingest service
    /// (media worker, database).
    pub fn new(faces: Faces, ingest: Ingest) -> Self {
        Self { faces, ingest }
    }
}

struct RefRow {
    path: PathBuf,
    sha: Sha256Digest,
}

impl JobHandler for ReferenceFaceJob {
    const KIND: &'static str = REFERENCE_FACE_KIND;
    type Payload = ReferencePayload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, p: ReferencePayload) -> Result<(), JobError> {
        let id = p.id;
        let row: Option<RefRow> = self
            .ingest
            .db()
            .read(move |tx| -> Result<Option<RefRow>, gallery_db::Error> {
                Ok(tx
                    .query_row(
                        "SELECT r.path, f.rel_path, f.sha256 FROM reference_faces f \
                         JOIN roots r ON r.id = f.root_id WHERE f.id = ?1 AND f.state = 'pending'",
                        [id],
                        |r| {
                            Ok(RefRow {
                                path: PathBuf::from(r.get::<_, String>(0)?)
                                    .join(r.get::<_, String>(1)?),
                                sha: r.get(2)?,
                            })
                        },
                    )
                    .optional()?)
            })
            .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let Some(engine) = self.faces.engine() else {
            // No models yet: the row stays `pending`; when the models are loaded the
            // server re-enqueues every pending row ([`models_loaded`]). Never fails.
            tracing::debug!(id, "reference face: no engine loaded, waiting for models");
            return Ok(());
        };
        let src = gallery_media::Source {
            sha256: row.sha,
            edits_rev: 0,
            kind: MediaKind::Photo,
            input: row.path,
            development: None,
            edits: None,
        };
        let outcome = match self
            .ingest
            .media()
            .oriented_pixels(&src, ANALYSIS_EDGE)
            .await
        {
            Ok(img) => {
                let settings = self.faces.settings().clone();
                let analysis = ctx
                    .cpu()
                    .run(move || {
                        gallery_faces::pipeline::analyze(engine.as_ref(), &img, &[], &settings)
                    })
                    .await
                    .map_err(job_db)?;
                match analysis {
                    Ok(a) => {
                        let best = a
                            .detections
                            .into_iter()
                            .filter(|d| d.quality >= self.faces.settings().min_quality)
                            .max_by(|x, y| (x.bbox.w * x.bbox.h).total_cmp(&(y.bbox.w * y.bbox.h)));
                        match best {
                            Some(d) => Embedded::Face(d.embedding, d.quality),
                            None => Embedded::NoFace,
                        }
                    }
                    Err(gallery_faces::engine::EngineError::Input(m)) => Embedded::Failed(m),
                    // Inference failures may be transient: retry with backoff.
                    Err(e) => return Err(job_db(e)),
                }
            }
            // Undecodable input is permanent; an unavailable or crashed worker is not.
            Err(e) if undecodable(&e) => Embedded::Failed(e.to_string()),
            Err(e) => return Err(job_db(e)),
        };
        let model = self.faces.recognizer_id().to_owned();
        let sha = row.sha;
        let now = ctx.now();
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            let seed = match &outcome {
                Embedded::Face(v, q) => Some((v.clone(), *q)),
                _ => None,
            };
            let n = match outcome {
                Embedded::Face(v, q) => tx.execute(
                    "UPDATE reference_faces SET state = 'embedded', model_id = ?3, dim = ?4, vec = ?5, \
                         quality = ?6, error = NULL WHERE id = ?1 AND sha256 = ?2 AND state = 'pending'",
                    params![
                        id,
                        sha,
                        model,
                        i64::try_from(v.len()).unwrap_or(0),
                        gallery_faces::vectors::encode(&v),
                        f64::from(q.clamp(0.0, 1.0))
                    ],
                ),
                Embedded::NoFace => tx.execute(
                    "UPDATE reference_faces SET state = 'no_face', model_id = ?3, error = NULL \
                     WHERE id = ?1 AND sha256 = ?2 AND state = 'pending'",
                    params![id, sha, model],
                ),
                Embedded::Failed(m) => tx.execute(
                    "UPDATE reference_faces SET state = 'failed', error = ?3 \
                     WHERE id = ?1 AND sha256 = ?2 AND state = 'pending'",
                    params![id, sha, m],
                ),
            }
            .map_err(gallery_db::Error::from)?;
            if n == 1 {
                // The person-level seed follows the row (same transaction).
                sync_reference(tx, id, &model, seed, now).map_err(job_db)?;
            }
            Ok(())
        })
        .await
    }
}

/// Makes the person-level reference of `reference_faces` row `id` match it: registered
/// with `seed` (embedding, quality) of recogniser `model`, or removed when the image
/// has no usable face (see `gallery_faces::references`).
fn sync_reference(
    tx: &Connection,
    id: i64,
    model: &str,
    seed: Option<(Vec<f32>, f32)>,
    now: Timestamp,
) -> Result<(), gallery_faces::Error> {
    let row: Option<(PersonId, DeviceId, String)> = tx
        .query_row(
            "SELECT person_id, device_id, external_id FROM reference_faces WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((person, device, external_id)) = row else {
        return Ok(());
    };
    let key = gallery_faces::references::ReferenceKey::contact(device, external_id);
    match seed {
        Some((embedding, quality)) => {
            gallery_faces::references::register(
                tx,
                &gallery_faces::references::NewReference {
                    person,
                    key,
                    model_id: model.to_owned(),
                    embedding,
                    quality: Some(quality),
                },
                now,
            )?;
        }
        None => {
            gallery_faces::references::remove(tx, &key, now)?;
        }
    }
    Ok(())
}

fn undecodable(e: &gallery_media::ProduceError) -> bool {
    use gallery_media::{ErrorKind, ProduceError, WorkerError};
    matches!(
        e,
        ProduceError::Worker(WorkerError::Remote(r))
            if matches!(
                r.kind,
                ErrorKind::Unsupported | ErrorKind::Decode | ErrorKind::TooLarge | ErrorKind::Invalid
            )
    )
}

enum Embedded {
    Face(Vec<f32>, f32),
    NoFace,
    Failed(String),
}

/// Which reference faces [`contact_matches`] looks at.
#[derive(Debug, Clone, Copy)]
pub enum Scope {
    /// Those of one device.
    Device(DeviceId),
    /// Those of every device of a user (browser sessions).
    User(gallery_types::UserId),
}

/// `GET /people/contact-matches`.
pub async fn contact_matches(state: &AppState, scope: Scope) -> ApiResult<Vec<ContactMatch>> {
    let model = state.faces().recognizer_id().to_owned();
    let threshold = state.faces().settings().thresholds.match_threshold;
    let items = state
        .db()
        .read(move |tx| -> Result<Vec<ContactMatch>, gallery_db::Error> {
            matches_in(tx, scope, &model, threshold).map_err(Into::into)
        })
        .await?;
    Ok(items)
}

/// [`contact_matches`] on a connection, for recogniser `model` and similarity
/// `threshold`.
pub fn matches_in(
    conn: &Connection,
    scope: Scope,
    model: &str,
    threshold: f32,
) -> rusqlite::Result<Vec<ContactMatch>> {
    let (device, user) = match scope {
        Scope::Device(d) => (Some(d), None),
        Scope::User(u) => (None, Some(u)),
    };
    let mut stmt = conn.prepare(
        "SELECT f.device_id, f.external_id, f.vec FROM reference_faces f \
           JOIN devices d ON d.id = f.device_id \
         WHERE f.state = 'embedded' AND f.model_id = ?1 \
           AND (?2 IS NULL OR f.device_id = ?2) AND (?3 IS NULL OR d.user_id = ?3) \
           AND d.revoked_at IS NULL",
    )?;
    let refs = stmt
        .query_map(params![model, device, user], |r| {
            Ok((
                r.get::<_, DeviceId>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if refs.is_empty() {
        return Ok(Vec::new());
    }
    // The seeds recognition uses (confirmed non-automatic faces and person-level
    // references), of visible people; each reference is scored without itself.
    let seeds = gallery_faces::references::scoring_seeds(conn, model, true).map_err(sqlite)?;
    if seeds.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (dev, ext, blob) in refs {
        let Some(v) = gallery_faces::vectors::decode(&blob) else {
            continue;
        };
        let options = gallery_faces::references::ScoreOptions {
            skip_hidden: true,
            exclude: Some(gallery_faces::references::ReferenceKey::contact(
                dev,
                ext.clone(),
            )),
            min_similarity: threshold,
            limit: 1,
        };
        let Some(&(person, sim)) =
            gallery_faces::references::score_with(&seeds, &v, &options).first()
        else {
            continue;
        };
        // Only people not yet linked to a contact on that device.
        let linked = conn
            .query_row(
                "SELECT 1 FROM person_links WHERE person_id = ?1 AND source = 'contact' AND device_id = ?2",
                params![person, dev],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if linked {
            continue;
        }
        out.push(ContactMatch {
            person_id: person,
            external_id: ext,
            score: gallery_faces::vectors::score(sim),
        });
    }
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    Ok(out)
}

/// A faces-domain error as a SQLite error (for [`matches_in`]'s signature).
fn sqlite(e: gallery_faces::Error) -> rusqlite::Error {
    match e {
        gallery_faces::Error::Db(gallery_db::Error::Sqlite(e)) => e,
        other => rusqlite::Error::ToSqlConversionFailure(Box::new(other)),
    }
}

// ----- album → person seeds ----------------------------------------------------------

/// Requests an album seed sweep soon (after a link or album membership changed).
pub fn request_album_seeds(conn: &Connection, now: Timestamp) -> gallery_db::Result<()> {
    jobs::enqueue(
        conn,
        &album_seeds_job(now.saturating_add(ALBUM_SEEDS_DELAY)),
        now,
    )?;
    Ok(())
}

fn album_seeds_job(at: Timestamp) -> NewJob {
    NewJob {
        kind: ALBUM_SEEDS_KIND.into(),
        key: "all".into(),
        payload: serde_json::json!({}),
        priority: jobs::priority::BACKFILL,
        run_after: Some(at),
        // A periodic job re-schedules itself on success only: keep retrying (with
        // capped backoff) rather than stopping for good after a few failures.
        max_attempts: 1000,
    }
}

/// The album seeding of one photo whose faces were just detected (key `media:<id>`).
fn album_media_job(media: gallery_types::MediaId) -> NewJob {
    NewJob {
        kind: ALBUM_SEEDS_KIND.into(),
        key: format!("media:{media}"),
        payload: serde_json::json!({ "media_id": media }),
        priority: jobs::priority::NORMAL,
        run_after: None,
        max_attempts: 5,
    }
}

/// The "faces detected" hook of the faces pipeline
/// ([`gallery_faces::service::DetectedHook`]): when the photo is in an album of a device
/// that has album person links, enqueues its album seeding (the job does the exact
/// album ↔ link matching). Runs inside the scan's transaction, so seeding follows
/// detection without polling; the periodic sweep stays as a safety net.
pub fn album_seeds_hook() -> gallery_faces::service::DetectedHook {
    std::sync::Arc::new(|conn, media, now| {
        let linked: bool = conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM asset_links al \
                   JOIN asset_link_albums ala ON ala.device_id = al.device_id AND ala.local_id = al.local_id \
                   JOIN devices d ON d.id = al.device_id AND d.revoked_at IS NULL \
                  WHERE al.media_id = ?1 \
                    AND EXISTS (SELECT 1 FROM person_links pl \
                                 WHERE pl.source = 'album' AND pl.device_id = al.device_id))",
            )?
            .query_row([media], |r| r.get(0))?;
        if linked {
            jobs::enqueue(conn, &album_media_job(media), now)?;
        }
        Ok(())
    })
}

/// Payload of [`AlbumSeedsJob`] (none: the full sweep).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct NoPayload {}

/// Payload of [`AlbumSeedsJob`]: one photo, or (absent, the stored `{}` of earlier
/// versions) the full sweep.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct AlbumSeedsPayload {
    /// Only this photo.
    #[serde(default)]
    pub media_id: Option<gallery_types::MediaId>,
}

/// `phone_album_seeds`: see the module docs. The full sweep (key `all`) re-schedules
/// itself; a per-photo run (key `media:<id>`, from [`album_seeds_hook`]) does not.
pub struct AlbumSeedsJob;

impl JobHandler for AlbumSeedsJob {
    const KIND: &'static str = ALBUM_SEEDS_KIND;
    type Payload = AlbumSeedsPayload;

    async fn run(&self, ctx: JobContext, p: AlbumSeedsPayload) -> Result<(), JobError> {
        let now = ctx.now();
        let next = album_seeds_job(now.saturating_add(ALBUM_SEEDS_EVERY));
        ctx.complete_with(move |tx| -> Result<(), JobError> {
            let n = seed_albums_in(tx, p.media_id, now).map_err(job_db)?;
            if n > 0 {
                tracing::info!(faces = n, "album links confirmed faces");
            }
            if p.media_id.is_none() {
                jobs::enqueue(tx, &next, now)?;
            }
            Ok(())
        })
        .await
    }
}

/// One sweep over every album link; returns the faces confirmed. Hidden photos are
/// left out, as by the contact matches (`skip_hidden`).
pub fn seed_albums(conn: &Connection, now: Timestamp) -> Result<usize, gallery_faces::Error> {
    seed_albums_in(conn, None, now)
}

/// [`seed_albums`], limited to one photo when `only` is given.
pub fn seed_albums_in(
    conn: &Connection,
    only: Option<gallery_types::MediaId>,
    now: Timestamp,
) -> Result<usize, gallery_faces::Error> {
    let links: Vec<(PersonId, String, DeviceId, Option<String>)> = {
        let mut stmt = conn.prepare(
            "SELECT person_id, external_id, device_id, label FROM person_links \
             WHERE source = 'album' AND device_id IS NOT NULL \
               AND device_id IN (SELECT id FROM devices WHERE revoked_at IS NULL)",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut confirmed = 0;
    for (person, ext, device, label) in links {
        let by_id = gallery_library::sync::albums::album_key("", Some(&ext));
        let by_name = label
            .as_deref()
            .map(|l| format!("name:{}", name_key(l.trim())));
        let media: Vec<gallery_types::MediaId> = {
            let mut stmt = conn.prepare_cached(
                "SELECT DISTINCT al.media_id FROM asset_link_albums ala \
                   JOIN asset_links al ON al.device_id = ala.device_id AND al.local_id = ala.local_id \
                   JOIN media m ON m.id = al.media_id \
                 WHERE ala.device_id = ?1 AND (ala.album_key = ?2 OR ala.album_key IS ?3) \
                   AND m.kind = 'photo' AND m.trashed_at IS NULL AND m.hidden = 0 \
                   AND (SELECT count(*) FROM faces f WHERE f.media_id = m.id AND f.state <> 'rejected') = 1 \
                   AND EXISTS (SELECT 1 FROM faces f WHERE f.media_id = m.id \
                                 AND f.state IN ('detected', 'suggested') \
                                 AND NOT EXISTS (SELECT 1 FROM face_rejections r \
                                                  WHERE r.face_id = f.id AND r.person_id = ?5)) \
                   AND (?6 IS NULL OR al.media_id = ?6) \
                 ORDER BY al.media_id LIMIT ?4",
            )?;
            stmt.query_map(
                params![device, by_id, by_name, MAX_SEED_MEDIA, person, only],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<_>>()?
        };
        for m in media {
            let faces: Vec<(FaceId, Option<PersonId>, String)> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, person_id, state FROM faces WHERE media_id = ?1 AND state <> 'rejected'",
                )?;
                stmt.query_map([m], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let [(face, _owner, state)] = faces.as_slice() else {
                continue;
            };
            let reviewed = matches!(state.as_str(), "confirmed" | "manual");
            if reviewed {
                // Already decided by a user, an importer or an earlier sweep.
                continue;
            }
            // A suggestion for someone else is overridden: the album says who it is.
            let rejected = conn
                .query_row(
                    "SELECT 1 FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
                    params![face, person],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if rejected {
                continue;
            }
            gallery_faces::ops::assign_face(
                conn,
                *face,
                person,
                gallery_types::Visibility::All,
                now,
            )?;
            confirmed += 1;
        }
    }
    Ok(confirmed)
}

// ----- registration -------------------------------------------------------------------

/// Registers the phone-people jobs.
pub fn register_handlers(engine: &mut JobEngine, state: &AppState) {
    engine.register(
        ReferenceFaceJob {
            faces: state.faces().clone(),
            ingest: state.ingest().clone(),
        },
        KindConfig::default(),
    );
    engine.register(AlbumSeedsJob, KindConfig::default());
    engine.register(
        ReferenceSweepJob {
            db: state.db().clone(),
            companions: companions_dir(state),
        },
        KindConfig::default(),
    );
}

/// The face models were loaded while the server runs: re-enqueue the embedding of
/// every reference face still waiting for them (their jobs completed without work).
pub async fn models_loaded(db: &Db, now: Timestamp) -> anyhow::Result<()> {
    db.write(move |tx| -> gallery_db::Result<()> {
        let pending: Vec<i64> = tx
            .prepare("SELECT id FROM reference_faces WHERE state = 'pending'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in pending {
            jobs::enqueue(tx, &reference_job(id), now)?;
        }
        Ok(())
    })
    .await?;
    db.notify_jobs();
    Ok(())
}

/// Start-up: makes sure the periodic album seed sweep is scheduled, and re-embeds
/// reference faces embedded by another recogniser than `recognizer` (a model change).
pub async fn startup(db: &Db, recognizer: &str, now: Timestamp) -> anyhow::Result<()> {
    let recognizer = recognizer.to_owned();
    db.write(move |tx| -> gallery_db::Result<()> {
        jobs::enqueue(
            tx,
            &album_seeds_job(now.saturating_add(ALBUM_SEEDS_DELAY)),
            now,
        )?;
        // Orphaned reference images: shortly after start, then daily.
        jobs::enqueue(
            tx,
            &reference_sweep_job(now.saturating_add(ALBUM_SEEDS_DELAY)),
            now,
        )?;
        tx.execute(
            "UPDATE reference_faces SET state = 'pending', model_id = NULL, dim = NULL, \
                 vec = NULL, quality = NULL, error = NULL, updated_at = ?2 \
             WHERE state IN ('embedded', 'no_face') AND model_id IS NOT ?1",
            params![recognizer, now],
        )?;
        let pending: Vec<i64> = tx
            .prepare("SELECT id FROM reference_faces WHERE state = 'pending'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in pending {
            jobs::enqueue(tx, &reference_job(id), now)?;
        }
        // Embedded rows whose person-level seed is missing (embedded before seeds
        // existed) are registered now.
        let unseeded: Vec<(i64, Vec<u8>, Option<f64>)> = tx
            .prepare(
                "SELECT f.id, f.vec, f.quality FROM reference_faces f \
                  WHERE f.state = 'embedded' AND f.model_id = ?1 \
                    AND NOT EXISTS (SELECT 1 FROM person_references r \
                                     WHERE r.source = f.source AND r.external_id = f.external_id \
                                       AND r.device_id = f.device_id AND r.model_id = f.model_id)",
            )?
            .query_map([&recognizer], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (id, blob, quality) in unseeded {
            if let Some(v) = gallery_faces::vectors::decode(&blob) {
                let seed = Some((v, quality.unwrap_or(1.0) as f32));
                sync_reference(tx, id, &recognizer, seed, now).map_err(faces_db)?;
            }
        }
        Ok(())
    })
    .await?;
    db.notify_jobs();
    Ok(())
}

// ----- device-scoped person links -------------------------------------------------------

/// A link a caller may create: a session's link as given; a device's link only with
/// source `contact`/`album` and its own `device_id` (filled in when absent).
pub fn scope_link(
    p: &gallery_types::Principal,
    mut link: gallery_types::api::people::PersonLink,
) -> ApiResult<gallery_types::api::people::PersonLink> {
    let Some(device) = p.device_id() else {
        return Ok(link);
    };
    if p.allows_role(gallery_types::Role::Editor) {
        // A device with the broad `library` scope acts like a session.
        return Ok(link);
    }
    link.device_id = Some(own_device(device, link.source)?);
    Ok(link)
}

/// The identity of a link a caller may remove (see [`scope_link`]).
pub fn scope_link_query(
    p: &gallery_types::Principal,
    mut q: gallery_types::api::people::PersonLinkQuery,
) -> ApiResult<gallery_types::api::people::PersonLinkQuery> {
    let Some(device) = p.device_id() else {
        return Ok(q);
    };
    if p.allows_role(gallery_types::Role::Editor) {
        return Ok(q);
    }
    q.device_id = Some(own_device(device, q.source)?);
    Ok(q)
}

/// The device of a link a device creates or removes: always its own (another
/// `device_id` in the request is replaced, never honoured).
fn own_device(device: DeviceId, source: PersonLinkSource) -> ApiResult<DeviceId> {
    if source == PersonLinkSource::Apple {
        return Err(ApiError::forbidden(
            "devices link only their own contacts and albums",
        ));
    }
    Ok(device)
}

/// What a caller sees of a person: devices with the narrow `people` scope only see
/// their own links.
pub fn visible_detail(
    p: &gallery_types::Principal,
    mut d: gallery_types::api::people::PersonDetail,
) -> gallery_types::api::people::PersonDetail {
    if let Some(device) = p.device_id()
        && !p.allows_role(gallery_types::Role::Viewer)
    {
        d.links.retain(|l| l.device_id == Some(device));
    }
    d
}

/// Schedules an album seed sweep after album links changed (best effort).
pub async fn album_links_changed(state: &AppState) {
    let now = state.now();
    let r = state
        .db()
        .write(move |tx| request_album_seeds(tx, now))
        .await;
    match r {
        Ok(()) => state.db().notify_jobs(),
        Err(e) => tracing::warn!(error = %e, "scheduling the album seed sweep failed"),
    }
}
