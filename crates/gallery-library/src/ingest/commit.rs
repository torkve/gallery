//! The import transaction (DESIGN.md §7.1 step 5–6): one writer transaction inserting
//! the media row (or attaching the file to an existing item), its import roll, event,
//! client metadata, asset link, upload state, change-log rows and follow-up jobs.
//!
//! Every decision that depends on database state (dedupe, attach target) is taken
//! again inside the transaction, so a commit replayed by recovery is correct even when
//! the database moved on since the file was placed. Steps that cannot be applied (a
//! malformed album name, a vanished attach target) are logged and skipped; they never
//! fail the import.

use rusqlite::{Connection, OptionalExtension, params};

use gallery_db::changelog::record_change;
use gallery_db::jobs::{self, NewJob};
use gallery_types::api::sync::{AlbumMapping, FavoriteMapping, ScreenshotPolicy};
use gallery_types::client_meta::ResourceRole;
use gallery_types::{
    ChangeEntity, ChangeOp, DeviceId, EventId, ImportRollId, MediaFileId, MediaFormat, MediaId,
    MediaKind, RootId, Sha256Digest, Timestamp, UploadId, UserId, Visibility,
};

use super::error::{IngestError, IngestResult};
use super::plan::{ImportPlan, Origin};
use crate::settings::EventRules;
use crate::sync::links::{LinkFacts, LinkKind};

/// A new import roll is started after this much time since the last one of the same
/// source, user and device.
const ROLL_REUSE_MS: i64 = 3_600_000;

/// Job kinds enqueued by the pipeline.
pub mod kinds {
    /// Thumbnails 256/512 + preview 2048.
    pub const DERIVATIVES: &str = "derivatives";
    /// Browser-playable video.
    pub const TRANSCODE: &str = "transcode";
    /// Reverse geocoding (phase 5; no handler yet).
    pub const GEO: &str = "geo";
    /// Face detection (phase 6; no handler yet).
    pub const FACES: &str = "faces";
}

/// Mapping rules for client metadata (from `[sync]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMapping {
    /// Albums become tags below this root tag.
    pub album_tag_root: String,
    /// Albums become tags (default) or events.
    pub album_mapping: AlbumMapping,
    /// What a favourite becomes.
    pub favorite: FavoriteMapping,
    /// Screenshot handling (`tag` attaches `Screenshots`).
    pub screenshots: ScreenshotPolicy,
}

impl Default for ClientMapping {
    fn default() -> Self {
        Self {
            album_tag_root: "Albums".into(),
            album_mapping: AlbumMapping::Tag,
            favorite: FavoriteMapping::Rating5,
            screenshots: ScreenshotPolicy::Include,
        }
    }
}

/// Settings the commit needs.
#[derive(Debug, Clone)]
pub struct CommitConfig {
    /// Event rule.
    pub events: EventRules,
    /// Client metadata mapping.
    pub mapping: ClientMapping,
    /// Enqueue `faces` jobs.
    pub faces_enabled: bool,
}

/// What content the library already has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// A user removed it (`ignored_hashes`).
    Ignored,
    /// It is a file of this media item.
    Media(MediaId),
}

/// Looks content up by SHA-256, and by MD5 + size among rows that have no SHA-256 yet
/// (Shotwell imports before the backfill).
pub fn lookup_content(
    conn: &Connection,
    sha256: &Sha256Digest,
    md5: &[u8; 16],
    size: u64,
) -> IngestResult<Option<Known>> {
    let md5 = &md5[..];
    let ignored = conn
        .query_row(
            "SELECT 1 FROM ignored_hashes WHERE sha256 = ?1 \
             OR (sha256 IS NULL AND md5 = ?2) LIMIT 1",
            params![sha256, md5],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if ignored {
        return Ok(Some(Known::Ignored));
    }
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    let found: Option<MediaId> = conn
        .query_row(
            "SELECT id FROM media WHERE sha256 = ?1 \
             UNION ALL SELECT media_id FROM media_files WHERE sha256 = ?1 \
             UNION ALL SELECT id FROM media WHERE sha256 IS NULL AND md5 = ?2 AND size = ?3 \
             UNION ALL SELECT media_id FROM media_files WHERE sha256 IS NULL AND md5 = ?2 AND size = ?3 \
             LIMIT 1",
            params![sha256, md5, size],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.map(Known::Media))
}

/// Whether `(root, rel_path)` is used by a media or media_files row or a pending
/// placement.
pub fn path_taken(conn: &Connection, root: RootId, rel: &str) -> IngestResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media WHERE root_id = ?1 AND rel_path = ?2 \
             UNION ALL SELECT 1 FROM media_files WHERE root_id = ?1 AND rel_path = ?2 \
             UNION ALL SELECT 1 FROM ingest_journal WHERE root_id = ?1 AND rel_path = ?2 \
             LIMIT 1",
            params![root, rel],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Outcome of a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Committed {
    /// A new item, or a new file of an existing item.
    Imported(MediaId),
    /// Identical content was present; only the asset link was recorded. The placed
    /// file (if any) is not referenced and must be removed by the caller.
    Duplicate(MediaId),
}

impl Committed {
    /// The media item.
    pub fn media_id(self) -> MediaId {
        match self {
            Committed::Imported(m) | Committed::Duplicate(m) => m,
        }
    }
}

/// Where the file is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Root.
    pub root_id: RootId,
    /// Path below the root.
    pub rel_path: String,
}

/// Runs the import transaction for a placed (or in-place) file. Fails with
/// [`IngestError::Ignored`] when a user removed the content meanwhile.
pub fn commit(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    target: &Target,
    now: Timestamp,
) -> IngestResult<Committed> {
    crate::sqlfn::register(conn)?;
    // A finish authorised before the device was unpaired imports nothing afterwards
    // (also without a `local_id`, when no device-keyed row would be written).
    ensure_upload_authority(conn, plan)?;
    let known = lookup_content(conn, &plan.sha256, &plan.md5, plan.size)?;
    if known == Some(Known::Ignored) {
        return Err(IngestError::Ignored);
    }
    if plan.dedupe
        && let Some(Known::Media(m)) = known
    {
        record_link(conn, cfg, plan, m, now)?;
        // Absorb first: the provisional item's link state moves to `m` before this
        // resource's facts are applied, so the link keeps owning what it asserts.
        absorb_after_original(conn, cfg, plan, m, now)?;
        record_facts(conn, cfg, plan, m, LinkKind::Existing, now)?;
        crate::geo::places::announce_listed(conn, &[m], now)?;
        finish_upload(conn, plan, "duplicate", m, now)?;
        delete_journal(conn, target)?;
        return Ok(Committed::Duplicate(m));
    }
    if media_path_used(conn, target)? {
        return Err(IngestError::Library(crate::Error::Conflict(format!(
            "{} is already a library file",
            target.rel_path
        ))));
    }
    // A Live Photo movie that is no phone resource joins its still.
    let paired;
    let plan = match live_photo_still(conn, plan)? {
        Some(still) => {
            paired = ImportPlan {
                role: ResourceRole::LiveMovie,
                attach_to: Some(still),
                ..plan.clone()
            };
            &paired
        }
        None => plan,
    };
    // A further resource of an item an administrator hid attaches as for any item of
    // the device: its bytes are kept. Only the item's metadata is out of a non-admin
    // device's reach (`record_link_facts` ignores this upload's facts).
    let (media, kind) = match attach_target(conn, plan)? {
        Some(m) => {
            attach(conn, cfg, plan, target, m, now)?;
            (m, LinkKind::Existing)
        }
        None => (insert_new(conn, cfg, plan, target, now)?, LinkKind::Created),
    };
    record_link(conn, cfg, plan, media, now)?;
    record_facts(conn, cfg, plan, media, kind, now)?;
    // After every fact: the item's places may be listed now.
    crate::geo::places::announce_listed(conn, &[media], now)?;
    finish_upload(conn, plan, "imported", media, now)?;
    delete_journal(conn, target)?;
    Ok(Committed::Imported(media))
}

fn media_path_used(conn: &Connection, t: &Target) -> IngestResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM media WHERE root_id = ?1 AND rel_path = ?2 \
             UNION ALL SELECT 1 FROM media_files WHERE root_id = ?1 AND rel_path = ?2 LIMIT 1",
            params![t.root_id, t.rel_path],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Deletes the placement journal row of `target` (none for in-place imports).
fn delete_journal(conn: &Connection, target: &Target) -> IngestResult<()> {
    conn.execute(
        "DELETE FROM ingest_journal WHERE root_id = ?1 AND rel_path = ?2",
        params![target.root_id, target.rel_path],
    )?;
    Ok(())
}

/// The finish was authorised before the long work (hashing, placement); in the
/// import transaction itself, the authority behind it must still stand: the
/// uploading device is not revoked (also without a `local_id`, when no device-keyed
/// row would be written), and the upload's token was not cleared by a revocation,
/// logout, user disable, demotion or reset (docs/SECURITY.md "Credential lifecycle")
/// nor replaced by a resumed `POST /uploads`, which reissues the token and may carry
/// new client metadata: only the finish holding the current token commits.
fn ensure_upload_authority(conn: &Connection, plan: &ImportPlan) -> IngestResult<()> {
    if let Some(device) = device_of(plan) {
        crate::sync::authority::ensure_device_live(conn, device)?;
    }
    if let Some(id) = plan.origin.upload_id()
        && !upload_token_live(conn, id, plan.origin.upload_token_hash())?
    {
        return Err(IngestError::TokenInvalid);
    }
    Ok(())
}

/// Whether a resumed `POST /uploads` replaced the token `authorised` on upload `id`:
/// the row still holds a token, another one. That later request owns the upload now.
pub(super) fn upload_token_superseded(
    conn: &Connection,
    id: UploadId,
    authorised: [u8; 32],
) -> IngestResult<bool> {
    let current: Option<Vec<u8>> = conn
        .query_row("SELECT token_hash FROM uploads WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    Ok(current.is_some_and(|c| c != authorised))
}

/// Whether upload `id` still holds a token, and the `authorised` one when the finish
/// recorded which token it was started with.
fn upload_token_live(
    conn: &Connection,
    id: UploadId,
    authorised: Option<[u8; 32]>,
) -> IngestResult<bool> {
    let current: Option<Vec<u8>> = conn
        .query_row("SELECT token_hash FROM uploads WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    Ok(match (current, authorised) {
        (Some(current), Some(authorised)) => current == authorised,
        (Some(_), None) => true,
        (None, _) => false,
    })
}

/// Records a duplicate without any file: the asset link with the upload's client
/// metadata (amendment 4) and the upload outcome.
pub fn commit_duplicate(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    media: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    ensure_upload_authority(conn, plan)?;
    record_link(conn, cfg, plan, media, now)?;
    absorb_after_original(conn, cfg, plan, media, now)?;
    record_facts(conn, cfg, plan, media, LinkKind::Existing, now)?;
    finish_upload(conn, plan, "duplicate", media, now)
}

/// Records the phone link's facts (albums as the link's complete set, favourite,
/// hidden, burst, Live Photo id) for device uploads carrying a `local_id`.
fn record_facts(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    media: MediaId,
    kind: LinkKind,
    now: Timestamp,
) -> IngestResult<()> {
    let (Some(device), Some(local)) = (device_of(plan), plan.local_id.as_deref()) else {
        return Ok(());
    };
    let facts = LinkFacts {
        albums: &plan.albums,
        album_ids: &plan.album_ids,
        favorite: Some(plan.favorite),
        hidden: Some(plan.hidden),
        burst_id: plan.burst_id.as_deref(),
        burst_picked: Some(plan.burst_picked),
        live_photo_id: plan.live_photo_id.as_deref(),
    };
    crate::sync::links::record_link_facts(
        conn,
        &cfg.mapping,
        &cfg.events,
        device,
        local,
        media,
        &facts,
        kind,
        now,
    )?;
    Ok(())
}

fn finish_upload(
    conn: &Connection,
    plan: &ImportPlan,
    state: &str,
    media: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    if let Some(id) = plan.origin.upload_id() {
        conn.execute(
            "UPDATE uploads SET state = ?2, media_id = ?3, error = NULL, updated_at = ?4 \
             WHERE id = ?1",
            params![id, state, media, now],
        )?;
    }
    Ok(())
}

fn device_of(plan: &ImportPlan) -> Option<DeviceId> {
    plan.origin.uploader().1
}

/// Records `asset_links(device, local_id, role) → media` (upsert) for device uploads
/// carrying a `local_id`.
pub fn record_link(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    media: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    let (Some(device), Some(local)) = (device_of(plan), plan.local_id.as_deref()) else {
        return Ok(());
    };
    upsert_link(
        conn,
        cfg,
        device,
        local,
        plan.role,
        plan.cloud_id.as_deref(),
        media,
        now,
    )
}

/// Upserts one asset link. A link re-pointed to another item takes its ownership
/// state along ([`crate::sync::links::relinked`]).
#[allow(clippy::too_many_arguments)]
pub fn upsert_link(
    conn: &Connection,
    cfg: &CommitConfig,
    device: DeviceId,
    local_id: &str,
    role: ResourceRole,
    cloud_id: Option<&str>,
    media: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    let old: Option<MediaId> = conn
        .query_row(
            "SELECT media_id FROM asset_links WHERE device_id = ?1 AND local_id = ?2 AND variant = ?3",
            params![device, local_id, role],
            |r| r.get(0),
        )
        .optional()?;
    conn.execute(
        "INSERT INTO asset_links (device_id, local_id, variant, cloud_id, media_id, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6) \
         ON CONFLICT (device_id, local_id, variant) DO UPDATE SET \
             media_id = excluded.media_id, cloud_id = coalesce(excluded.cloud_id, asset_links.cloud_id), \
             updated_at = excluded.updated_at",
        params![device, local_id, role, cloud_id, media, now],
    )?;
    if let Some(old) = old
        && old != media
    {
        crate::sync::links::relinked(
            conn,
            &cfg.mapping,
            &cfg.events,
            device,
            local_id,
            old,
            media,
            now,
        )?;
    }
    Ok(())
}

/// After an `original` resource of a device upload was answered with known content
/// `known` (a duplicate), absorbs the provisional items of the same phone asset
/// ([`absorb_provisional`]).
fn absorb_after_original(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    known: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    if plan.role != ResourceRole::Original {
        return Ok(());
    }
    let (Some(device), Some(local)) = (device_of(plan), plan.local_id.as_deref()) else {
        return Ok(());
    };
    absorb_provisional(
        conn,
        cfg,
        device,
        local,
        plan.live_photo_id.as_deref(),
        known,
        now,
    )?;
    Ok(())
}

/// The original of phone asset `(device, local_id)` turned out to be `known`, content
/// already in the library (`POST /uploads` answered `known`, or the finish found a
/// duplicate), while an earlier `edited`/`live_movie`/`alternate` resource of the asset
/// had made a provisional item of its own (PROTOCOL.md §6.6). The provisional item is
/// merged into `known` as if the original had arrived first: its file (and any further
/// files) become secondary files of `known` (`edited` → the shown version), the
/// device's links and their state move to `known`, title/comment/rating/flag/tags the
/// provisional item has and `known` lacks are kept, and the empty provisional item is
/// deleted (change log `delete`; its hashes are not "removed by the user", so nothing
/// goes to `ignored_hashes`).
///
/// Device authority (DESIGN.md §10): this happens only when this device created both
/// items and no other device links the provisional one. When `known` is someone else's
/// item, attaching a version to it would change an item the device does not own, so
/// the provisional item stays as it is and only the `known` link is recorded. A
/// trashed provisional item is left alone too. Resources of one Live Photo uploaded
/// under different local ids pair by `live_photo_id` (same device), as at import.
/// Returns the absorbed items.
#[allow(clippy::too_many_arguments)]
pub fn absorb_provisional(
    conn: &Connection,
    cfg: &CommitConfig,
    device: DeviceId,
    local_id: &str,
    live_photo_id: Option<&str>,
    known: MediaId,
    now: Timestamp,
) -> IngestResult<Vec<MediaId>> {
    use crate::sync::authority::{created_by, frozen_for};
    // A hidden original is out of reach of a non-admin device: nothing joins it.
    if !created_by(conn, device, known)? || frozen_for(conn, device, known)? {
        return Ok(Vec::new());
    }
    let candidates: Vec<MediaId> = conn
        .prepare_cached(
            "SELECT DISTINCT media_id FROM asset_links WHERE device_id = ?1 AND media_id <> ?3 \
               AND (local_id = ?2 OR (?4 IS NOT NULL AND local_id IN \
                    (SELECT local_id FROM asset_link_state WHERE device_id = ?1 \
                       AND live_photo_id = ?4))) \
             ORDER BY media_id",
        )?
        .query_map(params![device, local_id, known, live_photo_id], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut absorbed = Vec::new();
    for p in candidates {
        if absorb_one(conn, cfg, device, p, known, now)? {
            absorbed.push(p);
        }
    }
    Ok(absorbed)
}

/// Merges provisional item `p` into `known` when the rules of [`absorb_provisional`]
/// allow it. Returns whether it did.
fn absorb_one(
    conn: &Connection,
    cfg: &CommitConfig,
    device: DeviceId,
    p: MediaId,
    known: MediaId,
    now: Timestamp,
) -> IngestResult<bool> {
    if !crate::sync::authority::created_by(conn, device, p)? {
        return Ok(false);
    }
    let (trashed, foreign_or_original, across_hidden): (bool, bool, bool) = conn.query_row(
        "SELECT (SELECT trashed_at IS NOT NULL FROM media WHERE id = ?1), \
                EXISTS (SELECT 1 FROM asset_links WHERE media_id = ?1 \
                        AND (device_id <> ?2 OR variant = 'original')), \
                (SELECT hidden FROM media WHERE id = ?1) \
                    IS NOT (SELECT hidden FROM media WHERE id = ?3)",
        params![p, device, known],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    // Never merged across the visibility boundary (a hidden item's content must not
    // become visible, nor a visible item's disappear), nor out of the device's reach.
    if trashed
        || foreign_or_original
        || across_hidden
        || crate::sync::authority::frozen_for(conn, device, p)?
    {
        return Ok(false);
    }
    let Some(variant) = provisional_variant(conn, device, p)? else {
        return Ok(false);
    };
    let pm = master_row(conn, p)?;
    let km = master_row(conn, known)?;
    let compatible = match variant {
        ResourceRole::Edited => pm.kind == km.kind,
        ResourceRole::LiveMovie => pm.kind == MediaKind::Video && km.kind == MediaKind::Photo,
        // The RAW of a pair must be the master; a RAW provisional item cannot become
        // the development of a non-RAW original.
        ResourceRole::Alternate => {
            pm.kind == MediaKind::Photo
                && km.kind == MediaKind::Photo
                && !(pm.format == MediaFormat::Raw && km.format != MediaFormat::Raw)
        }
        ResourceRole::Original => false,
    };
    if !compatible {
        return Ok(false);
    }
    let p_current: Option<MediaFileId> = conn.query_row(
        "SELECT current_file_id FROM media WHERE id = ?1",
        [p],
        |r| r.get(0),
    )?;
    let (role, developer) = secondary_role(variant, pm.format, km.format);
    let fid = insert_file(
        conn,
        known,
        role,
        developer,
        pm.root,
        &pm.rel,
        pm.size,
        pm.md5.as_deref(),
        pm.sha256.as_ref(),
        pm.format,
        pm.width,
        pm.height,
        now,
    )?;
    conn.execute(
        "UPDATE media_files SET media_id = ?2 WHERE media_id = ?1",
        params![p, known],
    )?;
    // What the provisional item showed is what the item shows now.
    let current = p_current.or_else(|| matches!(role, "edited" | "raw_development").then_some(fid));
    if let Some(c) = current {
        conn.execute(
            "UPDATE media SET current_file_id = ?2, edits_rev = edits_rev + 1, \
                 developer = CASE WHEN ?3 = 'raw_development' THEN 'camera' ELSE developer END \
             WHERE id = ?1",
            params![known, c, role],
        )?;
    }
    // The device's links follow, with their ownership state.
    let locals: Vec<String> = conn
        .prepare_cached(
            "SELECT DISTINCT local_id FROM asset_links WHERE device_id = ?1 AND media_id = ?2",
        )?
        .query_map(params![device, p], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.execute(
        "UPDATE asset_links SET media_id = ?3, updated_at = ?4 WHERE device_id = ?1 AND media_id = ?2",
        params![device, p, known, now],
    )?;
    for local in &locals {
        crate::sync::links::relinked(
            conn,
            &cfg.mapping,
            &cfg.events,
            device,
            local,
            p,
            known,
            now,
        )?;
    }
    // Curation made on the provisional item that the known item lacks — after the
    // links moved, so values a link asserted travel as that link's (owned) assertion,
    // and only what remains (the user's) is copied.
    conn.execute(
        "UPDATE media SET \
             title = coalesce(title, (SELECT title FROM media WHERE id = ?2)), \
             comment = coalesce(comment, (SELECT comment FROM media WHERE id = ?2)), \
             rating = CASE WHEN rating = 0 THEN (SELECT rating FROM media WHERE id = ?2) \
                           ELSE rating END, \
             flagged = max(flagged, (SELECT flagged FROM media WHERE id = ?2)) \
         WHERE id = ?1",
        params![known, p],
    )?;
    let p_tags: Vec<(gallery_types::TagId, bool)> = conn
        .prepare_cached(
            "SELECT mt.tag_id, EXISTS (SELECT 1 FROM sync_tag_claims c \
                 WHERE c.media_id = mt.media_id AND c.tag_id = mt.tag_id) \
             FROM media_tags mt WHERE mt.media_id = ?1 \
               AND NOT EXISTS (SELECT 1 FROM media_tags k WHERE k.media_id = ?2 AND k.tag_id = mt.tag_id)",
        )?
        .query_map(params![p, known], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (t, claimed) in p_tags {
        crate::tags::set_attached(conn, &[t], &[known], true, Visibility::All, now)?;
        if claimed {
            conn.execute(
                "INSERT OR IGNORE INTO sync_tag_claims (media_id, tag_id, created_at) VALUES (?1, ?2, ?3)",
                params![known, t, now],
            )?;
        }
    }
    conn.execute(
        "UPDATE uploads SET media_id = ?2 WHERE media_id = ?1",
        params![p, known],
    )?;
    // Moving the links may have moved the item between events (out of an album
    // event into an automatic one): every event it was in is cleaned up.
    let last_event: Option<EventId> =
        conn.query_row("SELECT event_id FROM media WHERE id = ?1", [p], |r| {
            r.get(0)
        })?;
    let p_scope = gallery_db::changelog::media_scope(conn, p.0)?;
    conn.execute("DELETE FROM media WHERE id = ?1", [p])?;
    record_change(
        conn,
        ChangeEntity::Media,
        p.0,
        ChangeOp::Delete,
        p_scope,
        now,
    )?;
    let events: Vec<EventId> = pm.event.into_iter().chain(last_event).collect();
    crate::events::delete_if_empty(conn, events, p_scope, now)?;
    let scope = gallery_db::changelog::media_scope(conn, known.0)?;
    record_change(
        conn,
        ChangeEntity::Media,
        known.0,
        ChangeOp::Update,
        scope,
        now,
    )?;
    enqueue_followups(conn, cfg, jobs::priority::INTERACTIVE, known, now)?;
    tracing::info!(provisional = %p, media = %known, "provisional item absorbed into its known original");
    Ok(true)
}

/// The resource role that created provisional item `p` of `device`: the variant of a
/// device link to `p` that is not already one of its secondary files.
fn provisional_variant(
    conn: &Connection,
    device: DeviceId,
    p: MediaId,
) -> IngestResult<Option<ResourceRole>> {
    let variants: Vec<ResourceRole> = conn
        .prepare_cached(
            "SELECT variant FROM asset_links WHERE device_id = ?1 AND media_id = ?2 ORDER BY created_at",
        )?
        .query_map(params![device, p], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for v in variants {
        let role = match v {
            ResourceRole::Edited => "edited",
            ResourceRole::LiveMovie => "live_movie",
            ResourceRole::Alternate => "raw_development",
            ResourceRole::Original => continue,
        };
        let secondary = conn
            .query_row(
                "SELECT 1 FROM media_files WHERE media_id = ?1 AND role = ?2 LIMIT 1",
                params![p, role],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !secondary {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// The photo a movie belongs to as its Live Photo movie, for a file that is no phone
/// resource (found in the tree, `gallery import`, a browser upload): a photo not in the
/// trash with the same Apple content identifier and no movie yet. Phone uploads pair
/// through the protocol (`live_movie` resources, `live_photo_id`) instead. Only a
/// movie imported after its still is paired; one imported first stays an item of its
/// own (importers handle stills first).
fn live_photo_still(conn: &Connection, plan: &ImportPlan) -> IngestResult<Option<MediaId>> {
    let Some(cid) = plan.content_id.as_deref() else {
        return Ok(None);
    };
    if plan.kind != MediaKind::Video
        || plan.role != ResourceRole::Original
        || plan.attach_to.is_some()
        || plan.local_id.is_some()
    {
        return Ok(None);
    }
    // A hidden still does not exist for an uploader who is not an administrator.
    Ok(conn
        .query_row(
            "SELECT id FROM media m WHERE content_id = ?1 AND kind = 'photo' \
               AND trashed_at IS NULL AND (?2 OR hidden = 0) \
               AND NOT EXISTS (SELECT 1 FROM media_files f \
                    WHERE f.media_id = m.id AND f.role = 'live_movie') \
             ORDER BY id LIMIT 1",
            params![cid, uploader_sees_hidden(conn, plan)?],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether the uploader of `plan` sees hidden items: an administrator, or the CLI and
/// the reconcile job. A user who is gone does not.
fn uploader_sees_hidden(conn: &Connection, plan: &ImportPlan) -> IngestResult<bool> {
    Ok(match &plan.origin {
        crate::ingest::plan::Origin::Upload { user_id, .. } => conn
            .query_row(
                "SELECT 1 FROM users WHERE id = ?1 AND role = 'admin'",
                [user_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some(),
        _ => true,
    })
}

/// The existing item a resource belongs to: `attach_to` (web), or another resource of
/// the same phone asset (`(device, local_id)`). An `original` only attaches to an
/// item that has no original yet (a provisional item made from an earlier resource).
fn attach_target(conn: &Connection, plan: &ImportPlan) -> IngestResult<Option<MediaId>> {
    let found = attach_candidate(conn, plan)?;
    // A device adds resources only to items its own import created (DESIGN.md §10):
    // an `edited`/`alternate`/`live_movie` resource (or an `attach_to`) aimed at an
    // item it merely linked as known content becomes an item of its own instead of
    // replacing someone else's rendition or master.
    if let (Some(m), Some(device)) = (found, device_of(plan))
        && !crate::sync::authority::created_by(conn, device, m)?
    {
        return Ok(None);
    }
    Ok(found)
}

fn attach_candidate(conn: &Connection, plan: &ImportPlan) -> IngestResult<Option<MediaId>> {
    if plan.role != ResourceRole::Original
        && let Some(m) = plan.attach_to
    {
        // For a browser upload of a user who is not an administrator a hidden item does
        // not exist. A device's own items, hidden or not, are its to attach to
        // (`attach_target` checks that it created them).
        let reaches_hidden = device_of(plan).is_some() || uploader_sees_hidden(conn, plan)?;
        let exists = conn
            .query_row(
                "SELECT 1 FROM media WHERE id = ?1 AND (?2 OR hidden = 0)",
                params![m, reaches_hidden],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if exists {
            return Ok(Some(m));
        }
        tracing::warn!(media = %m, "attach_to names a missing media item; importing as a new item");
    }
    let (Some(device), Some(local)) = (device_of(plan), plan.local_id.as_deref()) else {
        return Ok(None);
    };
    let found: Option<MediaId> = conn
        .query_row(
            "SELECT media_id FROM asset_links WHERE device_id = ?1 AND local_id = ?2 \
               AND (?3 <> 'original' OR NOT EXISTS (SELECT 1 FROM asset_links o \
                    WHERE o.device_id = ?1 AND o.local_id = ?2 AND o.variant = 'original' \
                      AND o.media_id = asset_links.media_id)) \
             ORDER BY variant = 'original' DESC, created_at LIMIT 1",
            params![device, local, plan.role],
            |r| r.get(0),
        )
        .optional()?;
    if found.is_some() {
        return Ok(found);
    }
    // Resources of one Live Photo uploaded under different local ids pair by the
    // Live Photo id (same device only).
    if matches!(plan.role, ResourceRole::LiveMovie | ResourceRole::Original)
        && let Some(live) = plan.live_photo_id.as_deref()
        && let Some(m) = crate::sync::links::live_photo_partner(conn, device, live, Some(local))?
    {
        let partner_kind: Option<MediaKind> = conn
            .query_row("SELECT kind FROM media WHERE id = ?1", [m], |r| r.get(0))
            .optional()?;
        // A movie joins a photo; a photo joins a provisional item made from a movie.
        let pairs = match plan.role {
            ResourceRole::LiveMovie => partner_kind == Some(MediaKind::Photo),
            _ => plan.kind == MediaKind::Photo && partner_kind == Some(MediaKind::Video),
        };
        if pairs {
            return Ok(Some(m));
        }
    }
    Ok(None)
}

fn roll_for(conn: &Connection, origin: &Origin, now: Timestamp) -> IngestResult<ImportRollId> {
    let source = origin.roll_source();
    let (user, device): (Option<UserId>, Option<DeviceId>) = origin.uploader();
    let since = Timestamp::from_unix_ms(now.as_unix_ms().saturating_sub(ROLL_REUSE_MS));
    if let Some(id) = conn
        .query_row(
            "SELECT id FROM import_rolls WHERE source = ?1 AND user_id IS ?2 AND device_id IS ?3 \
             AND started_at > ?4 ORDER BY id DESC LIMIT 1",
            params![source, user, device, since],
            |r| r.get(0),
        )
        .optional()?
    {
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO import_rolls (started_at, source, user_id, device_id) VALUES (?1, ?2, ?3, ?4)",
        params![now, source, user, device],
    )?;
    Ok(ImportRollId(conn.last_insert_rowid()))
}

fn i64_of(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn file_name_of(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn insert_new(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    target: &Target,
    now: Timestamp,
) -> IngestResult<MediaId> {
    let roll = roll_for(conn, &plan.origin, now)?;
    let (utc, off, local) = match plan.taken {
        Some(t) => (
            Some(t.utc),
            t.offset_min.map(i64::from),
            Some(t.local.to_string()),
        ),
        None => (None, None, None),
    };
    let (lat, lon, alt) = match plan.location {
        Some(g) => (Some(g.lat), Some(g.lon), g.alt),
        None => (None, None, None),
    };
    let mut rating = plan.rating;
    let mut flagged = plan.burst_picked;
    if plan.favorite {
        match cfg.mapping.favorite {
            FavoriteMapping::Rating5 => rating = 5,
            FavoriteMapping::Flagged => flagged = true,
        }
    }
    conn.execute(
        "INSERT INTO media (kind, root_id, rel_path, file_name, size, md5, sha256, format, width, \
             height, orientation, duration_ms, taken_utc, taken_offset_min, taken_local, file_mtime, \
             imported_at, import_roll_id, title, comment, rating, flagged, hidden, camera_make, \
             camera_model, lens, iso, aperture, shutter_s, focal_mm, lat, lon, alt, \
             location_source, burst_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
             ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?34, ?35)",
        params![
            plan.kind,
            target.root_id,
            target.rel_path,
            file_name_of(&target.rel_path),
            i64_of(plan.size),
            &plan.md5[..],
            plan.sha256,
            plan.format,
            plan.width,
            plan.height,
            plan.orientation,
            plan.duration_ms.map(i64_of),
            utc,
            off,
            local,
            plan.file_mtime,
            now,
            roll,
            plan.title,
            plan.comment,
            i64::from(rating),
            flagged,
            plan.hidden,
            plan.camera_make,
            plan.camera_model,
            plan.lens,
            plan.iso,
            plan.aperture,
            plan.shutter_s,
            plan.focal_mm,
            lat,
            lon,
            alt,
            plan.location_source,
            plan.burst_id,
        ],
    )?;
    let id = MediaId(conn.last_insert_rowid());
    if let Some(cid) = &plan.content_id {
        conn.execute(
            "UPDATE media SET content_id = ?2 WHERE id = ?1",
            params![id, cid],
        )?;
    }
    // Arriving hidden from an administrator (or the CLI): locked, as if hidden in the
    // web UI. A non-admin's phone does not lock its own upload.
    if plan.hidden && uploader_sees_hidden(conn, plan)? {
        conn.execute("UPDATE media SET hidden_locked = 1 WHERE id = ?1", [id])?;
    }
    // An upload that arrives hidden is the administrators' business.
    let scope = gallery_db::changelog::media_scope(conn, id.0)?;
    record_change(
        conn,
        ChangeEntity::Media,
        id.0,
        ChangeOp::Insert,
        scope,
        now,
    )?;
    apply_tags(conn, cfg, plan, id, now)?;
    crate::events::assign_auto_event(conn, id, &cfg.events, now)?;
    enqueue_followups(conn, cfg, plan.origin.job_priority(), id, now)?;
    Ok(id)
}

/// Album → tag, screenshot and XMP keyword tags; a name that cannot be a tag is
/// skipped.
fn apply_tags(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    id: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    let mut paths: Vec<String> = Vec::new();
    // Albums of a phone link go through the sync rules (`record_facts`), which track
    // what the link attached so that later deltas can detach exactly that.
    let linked = device_of(plan).is_some() && plan.local_id.is_some();
    if !linked && cfg.mapping.album_mapping == AlbumMapping::Tag {
        for album in &plan.albums {
            // A `/` in an album name would nest tags; it is kept as one segment.
            if let Some(p) = crate::sync::albums::tag_path(&cfg.mapping.album_tag_root, album) {
                paths.push(p);
            }
        }
    }
    if plan.screenshot && cfg.mapping.screenshots == ScreenshotPolicy::Tag {
        paths.push("Screenshots".into());
    }
    // XMP keywords of the file (only new items get them: a duplicate's or an attached
    // resource's keywords never change an existing item's tags).
    paths.extend(plan.keywords.iter().cloned());
    let mut tags = Vec::new();
    for p in paths {
        match crate::tags::ensure_path(conn, &p, now) {
            Ok((t, _)) => tags.push(t),
            Err(crate::Error::Invalid { message, .. }) => {
                tracing::warn!(path = %p, reason = %message, "name cannot become a tag; skipped");
            }
            Err(e) => return Err(e.into()),
        }
    }
    if !tags.is_empty() {
        crate::tags::set_attached(conn, &tags, &[id], true, Visibility::All, now)?;
    }
    Ok(())
}

fn media_job(kind: &str, id: MediaId, priority: i32) -> NewJob {
    NewJob {
        kind: kind.to_owned(),
        key: format!("media:{id}"),
        payload: serde_json::json!({ "media_id": id }),
        priority,
        run_after: None,
        max_attempts: 5,
    }
}

/// Enqueues `derivatives`, and `transcode`/`geo`/`faces` where they apply, for `id`
/// according to its current row.
pub fn enqueue_followups(
    conn: &Connection,
    cfg: &CommitConfig,
    priority: i32,
    id: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    let (kind, located): (MediaKind, bool) = conn.query_row(
        "SELECT kind, lat IS NOT NULL FROM media WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    jobs::enqueue(conn, &media_job(kinds::DERIVATIVES, id, priority), now)?;
    if kind == MediaKind::Video {
        // The handler decides from the probe whether a transcode is needed.
        jobs::enqueue(conn, &media_job(kinds::TRANSCODE, id, priority), now)?;
    }
    if located {
        jobs::enqueue(conn, &media_job(kinds::GEO, id, priority), now)?;
    }
    if kind == MediaKind::Photo && cfg.faces_enabled {
        jobs::enqueue(conn, &media_job(kinds::FACES, id, priority), now)?;
    }
    Ok(())
}

/// The variant of the master of `m` within its phone asset (`original` when it is
/// not linked differently).
fn master_variant(conn: &Connection, m: MediaId, plan: &ImportPlan) -> IngestResult<ResourceRole> {
    let (Some(device), true) = (device_of(plan), plan.local_id.is_some()) else {
        return Ok(ResourceRole::Original);
    };
    // Every link of this device to the item counts: Live Photo resources may come
    // under different local ids (paired by `live_photo_id`).
    let variants: Vec<ResourceRole> = conn
        .prepare_cached("SELECT variant FROM asset_links WHERE device_id = ?1 AND media_id = ?2")?
        .query_map(params![device, m], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if variants.is_empty() || variants.contains(&ResourceRole::Original) {
        return Ok(ResourceRole::Original);
    }
    // Only an item this device's own import created can have a provisional master;
    // a `known` link to someone else's item never lets this device swap its master.
    let own_import = conn
        .query_row(
            "SELECT 1 FROM media m JOIN import_rolls r ON r.id = m.import_roll_id \
             WHERE m.id = ?1 AND r.device_id = ?2",
            params![m, device],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !own_import {
        return Ok(ResourceRole::Original);
    }
    // The provisional master is the resource that created the item: the one that is
    // not already a secondary file (edited/live_movie files carry their role).
    let has_file = |role: &str| -> rusqlite::Result<bool> {
        Ok(conn
            .query_row(
                "SELECT 1 FROM media_files WHERE media_id = ?1 AND role = ?2 LIMIT 1",
                params![m, role],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    for v in variants {
        let secondary = match v {
            ResourceRole::Edited => has_file("edited")?,
            ResourceRole::LiveMovie => has_file("live_movie")?,
            _ => false,
        };
        if !secondary {
            return Ok(v);
        }
    }
    Ok(ResourceRole::Original)
}

/// Whether the incoming resource replaces the current master (PROTOCOL.md §6.6):
/// an `original` replaces a provisional `edited`/`live_movie` master; of a RAW+JPEG
/// pair the RAW file is the master whichever role it arrived with.
fn becomes_master(
    master: ResourceRole,
    master_format: MediaFormat,
    incoming: ResourceRole,
    incoming_format: MediaFormat,
) -> bool {
    use ResourceRole::*;
    match (master, incoming) {
        (Edited | LiveMovie, Original) => true,
        (Original, Alternate) | (Alternate, Original) => {
            incoming_format == MediaFormat::Raw && master_format != MediaFormat::Raw
        }
        (Edited | LiveMovie, Alternate) => true,
        _ => false,
    }
}

/// The `media_files.role` (and developer) of a secondary file.
fn secondary_role(
    variant: ResourceRole,
    format: MediaFormat,
    master_format: MediaFormat,
) -> (&'static str, Option<&'static str>) {
    match variant {
        ResourceRole::Edited => ("edited", None),
        ResourceRole::LiveMovie => ("live_movie", None),
        ResourceRole::Original | ResourceRole::Alternate => {
            if master_format == MediaFormat::Raw && format != MediaFormat::Raw {
                ("raw_development", Some("camera"))
            } else {
                ("original", None)
            }
        }
    }
}

struct MasterRow {
    kind: MediaKind,
    format: MediaFormat,
    root: RootId,
    rel: String,
    size: i64,
    md5: Option<Vec<u8>>,
    sha256: Option<Sha256Digest>,
    width: Option<u32>,
    height: Option<u32>,
    event: Option<EventId>,
    taken_utc: Option<Timestamp>,
}

fn master_row(conn: &Connection, m: MediaId) -> IngestResult<MasterRow> {
    Ok(conn.query_row(
        "SELECT kind, format, root_id, rel_path, size, md5, sha256, width, height, event_id, \
         taken_utc FROM media WHERE id = ?1",
        [m],
        |r| {
            Ok(MasterRow {
                kind: r.get(0)?,
                format: r.get(1)?,
                root: r.get(2)?,
                rel: r.get(3)?,
                size: r.get(4)?,
                md5: r.get(5)?,
                sha256: r.get(6)?,
                width: r.get(7)?,
                height: r.get(8)?,
                event: r.get(9)?,
                taken_utc: r.get(10)?,
            })
        },
    )?)
}

#[allow(clippy::too_many_arguments)]
fn insert_file(
    conn: &Connection,
    m: MediaId,
    role: &str,
    developer: Option<&str>,
    root: RootId,
    rel: &str,
    size: i64,
    md5: Option<&[u8]>,
    sha256: Option<&Sha256Digest>,
    format: MediaFormat,
    width: Option<u32>,
    height: Option<u32>,
    now: Timestamp,
) -> IngestResult<MediaFileId> {
    conn.execute(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, md5, sha256, format, \
             width, height, developer, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            m, role, root, rel, size, md5, sha256, format, width, height, developer, now
        ],
    )?;
    Ok(MediaFileId(conn.last_insert_rowid()))
}

/// Attaches the file of `plan` to item `m` (PROTOCOL.md §6.6), swapping the master when
/// the incoming file must be it.
fn attach(
    conn: &Connection,
    cfg: &CommitConfig,
    plan: &ImportPlan,
    target: &Target,
    m: MediaId,
    now: Timestamp,
) -> IngestResult<()> {
    let master = master_row(conn, m)?;
    let mvariant = master_variant(conn, m, plan)?;
    if !becomes_master(mvariant, master.format, plan.role, plan.format) {
        let (role, developer) = secondary_role(plan.role, plan.format, master.format);
        let fid = insert_file(
            conn,
            m,
            role,
            developer,
            target.root_id,
            &target.rel_path,
            i64_of(plan.size),
            Some(&plan.md5[..]),
            Some(&plan.sha256),
            plan.format,
            plan.width,
            plan.height,
            now,
        )?;
        match role {
            // The edited rendition is what the server shows until the phone reverts.
            "edited" => {
                conn.execute(
                    "UPDATE media SET current_file_id = ?2, edits_rev = edits_rev + 1 WHERE id = ?1",
                    params![m, fid],
                )?;
            }
            "raw_development" => {
                conn.execute(
                    "UPDATE media SET developer = 'camera', current_file_id = ?2, \
                     edits_rev = edits_rev + 1 WHERE id = ?1",
                    params![m, fid],
                )?;
            }
            _ => {}
        }
        let scope = gallery_db::changelog::media_scope(conn, m.0)?;
        record_change(conn, ChangeEntity::Media, m.0, ChangeOp::Update, scope, now)?;
        enqueue_followups(conn, cfg, plan.origin.job_priority(), m, now)?;
        return Ok(());
    }

    // Swap: the old master becomes a secondary file, the incoming file the master.
    let (role, developer) = secondary_role(mvariant, master.format, plan.format);
    let old = insert_file(
        conn,
        m,
        role,
        developer,
        master.root,
        &master.rel,
        master.size,
        master.md5.as_deref(),
        master.sha256.as_ref(),
        master.format,
        master.width,
        master.height,
        now,
    )?;
    let current = matches!(role, "edited" | "raw_development").then_some(old);
    let new_developer = (plan.format == MediaFormat::Raw).then_some(if role == "raw_development" {
        "camera"
    } else {
        "embedded"
    });
    let (utc, off, local) = match plan.taken {
        Some(t) => (
            Some(t.utc),
            t.offset_min.map(i64::from),
            Some(t.local.to_string()),
        ),
        None => (None, None, None),
    };
    conn.execute(
        "UPDATE media SET kind = ?2, root_id = ?3, rel_path = ?4, file_name = ?5, size = ?6, \
             md5 = ?7, sha256 = ?8, format = ?9, width = ?10, height = ?11, orientation = ?12, \
             duration_ms = ?13, file_mtime = coalesce(?14, file_mtime), current_file_id = ?15, \
             developer = ?16, edits_rev = edits_rev + 1, \
             camera_make = coalesce(?17, camera_make), camera_model = coalesce(?18, camera_model), \
             lens = coalesce(?19, lens), iso = coalesce(?20, iso), \
             aperture = coalesce(?21, aperture), shutter_s = coalesce(?22, shutter_s), \
             focal_mm = coalesce(?23, focal_mm) \
         WHERE id = ?1",
        params![
            m,
            plan.kind,
            target.root_id,
            target.rel_path,
            file_name_of(&target.rel_path),
            i64_of(plan.size),
            &plan.md5[..],
            plan.sha256,
            plan.format,
            plan.width,
            plan.height,
            plan.orientation,
            plan.duration_ms.map(i64_of),
            plan.file_mtime,
            current,
            new_developer,
            plan.camera_make,
            plan.camera_model,
            plan.lens,
            plan.iso,
            plan.aperture,
            plan.shutter_s,
            plan.focal_mm,
        ],
    )?;
    if let Some(g) = plan.location {
        conn.execute(
            "UPDATE media SET lat = ?2, lon = ?3, alt = ?4, location_source = ?5, place_id = NULL \
             WHERE id = ?1 AND (lat IS NULL OR location_source = 'device')",
            params![m, g.lat, g.lon, g.alt, plan.location_source],
        )?;
    }
    if utc.is_some() && utc != master.taken_utc {
        conn.execute(
            "UPDATE media SET taken_utc = ?2, taken_offset_min = ?3, taken_local = ?4 WHERE id = ?1",
            params![m, utc, off, local],
        )?;
        // Re-derive the automatic event from the original's capture time.
        let auto_event = match master.event {
            Some(e) => conn
                .query_row("SELECT auto FROM events WHERE id = ?1", [e], |r| {
                    r.get::<_, bool>(0)
                })
                .optional()?
                .unwrap_or(false),
            None => true,
        };
        if auto_event {
            conn.execute("UPDATE media SET event_id = NULL WHERE id = ?1", [m])?;
            crate::events::assign_auto_event(conn, m, &cfg.events, now)?;
            if let Some(e) = master.event {
                let scope = gallery_db::changelog::caused_by_media(conn, &[m.0])?;
                crate::events::delete_if_empty(conn, [e], scope, now)?;
            }
        }
    }
    if master.kind != plan.kind {
        tracing::debug!(media = %m, "provisional item changed kind on attaching its original");
    }
    let scope = gallery_db::changelog::media_scope(conn, m.0)?;
    record_change(conn, ChangeEntity::Media, m.0, ChangeOp::Update, scope, now)?;
    enqueue_followups(conn, cfg, plan.origin.job_priority(), m, now)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finish_commits_only_with_the_token_it_was_started_with() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE uploads (id INTEGER PRIMARY KEY, token_hash BLOB);
             INSERT INTO uploads VALUES (1, x'0101010101010101010101010101010101010101010101010101010101010101');
             INSERT INTO uploads VALUES (2, NULL);",
        )
        .unwrap();
        let live = |id, authorised| upload_token_live(&conn, UploadId(id), authorised).unwrap();
        assert!(live(1, Some([1; 32])));
        // A resumed `POST /uploads` reissued the token while this finish was working.
        assert!(!live(1, Some([2; 32])), "a stale finish must not commit");
        // A journal entry from before the hash was recorded: any live token stands.
        assert!(live(1, None));
        // Cleared by revocation, logout or reset; or the row is gone.
        assert!(!live(2, Some([1; 32])));
        assert!(!live(2, None));
        assert!(!live(3, Some([1; 32])));
        let superseded = |id| upload_token_superseded(&conn, UploadId(id), [2; 32]).unwrap();
        assert!(superseded(1), "another live token");
        assert!(
            !superseded(2),
            "a cleared token is a revocation, not a resume"
        );
        assert!(!superseded(3));
        assert!(!upload_token_superseded(&conn, UploadId(1), [1; 32]).unwrap());
    }

    #[test]
    fn master_choice() {
        use ResourceRole::*;
        assert!(becomes_master(
            Edited,
            MediaFormat::Jpeg,
            Original,
            MediaFormat::Heif
        ));
        assert!(becomes_master(
            LiveMovie,
            MediaFormat::Mov,
            Original,
            MediaFormat::Heif
        ));
        assert!(becomes_master(
            Original,
            MediaFormat::Jpeg,
            Alternate,
            MediaFormat::Raw
        ));
        assert!(becomes_master(
            Alternate,
            MediaFormat::Jpeg,
            Original,
            MediaFormat::Raw
        ));
        assert!(!becomes_master(
            Alternate,
            MediaFormat::Raw,
            Original,
            MediaFormat::Jpeg
        ));
        assert!(!becomes_master(
            Original,
            MediaFormat::Heif,
            Edited,
            MediaFormat::Jpeg
        ));
        assert_eq!(
            secondary_role(Original, MediaFormat::Jpeg, MediaFormat::Raw),
            ("raw_development", Some("camera"))
        );
        assert_eq!(
            secondary_role(LiveMovie, MediaFormat::Mov, MediaFormat::Heif),
            ("live_movie", None)
        );
    }
}
