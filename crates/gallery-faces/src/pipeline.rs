//! The per-photo face pipeline (job kind `faces`, DESIGN.md §8 "Per photo").
//!
//! 1. Read the item and its current faces (reader pool).
//! 2. Ask the [`PixelSource`] for the **oriented, uncropped** image at ≤ 2048 px. Pixels
//!    come from the sandboxed media worker; this process never decodes files.
//! 3. On the job engine's CPU pool: detect, align each face onto the recogniser's
//!    template, embed, score quality ([`analyze`]). Faces that are kept by the
//!    reconciliation below but lack an embedding for the current recogniser (Shotwell
//!    imports, manual boxes, a model change), or whose embedding describes an earlier
//!    rendition, are embedded too: with the landmarks of an overlapping detection,
//!    else with landmarks synthesised from their box.
//! 4. In one transaction that also completes the job ([`apply`]), against the rows as
//!    they are **then** (not the snapshot of step 1, so a concurrent user decision is
//!    never overwritten):
//!    * unreviewed detector rows (`source = 'detector'`, state `detected`/`suggested`)
//!      that match a new detection (IoU ≥ 0.5) are updated in place (ids stay stable;
//!      the face is re-indexed), the others are deleted;
//!    * every other row (confirmed, manual, rejected, Shotwell, Apple) is kept; a
//!      detection overlapping it is suppressed, and its embedding is written if it
//!      still has none and its box is unchanged;
//!    * remaining detections become new `detected` faces;
//!    * the embeddings (`f32` LE) and the `face_scans` marker are written, the
//!      `faces-index` pass is scheduled;
//!    * when detector rows were inserted or updated, the "faces detected" hook
//!      ([`crate::service::DetectedHook`]) runs in the same transaction (the server
//!      uses it to seed album-linked people right after detection).
//!
//! The job is idempotent per `(media, detector, recogniser)`: when the marker matches
//! the configured models and every kept face has an embedding, it completes without
//! work. Orientation edits need no re-run: a schema trigger re-projects stored boxes
//! (migration `faces/0002`), and embeddings do not depend on orientation.

use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use image::RgbImage;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use gallery_db::changelog::{media_scope, record_change};
use gallery_db::jobs::{JobContext, JobError};
use gallery_types::{
    ChangeEntity, ChangeOp, FaceBox, FaceId, FaceLandmarks, FaceSource, FaceState, MediaId,
    MediaKind, PersonId, Timestamp,
};

use crate::align::{align_landmarks, landmarks_from_box};
use crate::engine::{Detection, EngineError, FaceEngine};
use crate::error::Error;
use crate::geometry::{PixelRect, iou, norm_point, plausibly_same};
use crate::quality::quality;
use crate::settings::FacesSettings;
use crate::vectors;

/// Why pixels could not be produced.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PixelError {
    /// The media item does not exist (any more).
    #[error("media not found")]
    NotFound,
    /// Its file is offline.
    #[error("media file is offline")]
    Offline,
    /// No producer is available right now (no media worker configured, overloaded).
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The file cannot be decoded (corrupt or unsupported): retrying will not help.
    #[error("undecodable: {0}")]
    Undecodable(String),
    /// A transient failure (worker crash, timeout, I/O).
    #[error("failed: {0}")]
    Failed(String),
}

/// Boxed future of a [`PixelSource`].
pub type PixelFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, PixelError>> + Send + 'a>>;

/// Where pixels and face crops come from: the media worker through the derivatives
/// layer in production (`gallery-server`), synthetic images in tests.
pub trait PixelSource: Send + Sync + 'static {
    /// The item's pixels with its display orientation applied and **no** other edits
    /// (uncropped), scaled to at most `max_edge` on the longest side.
    fn oriented(&self, media: MediaId, max_edge: u32) -> PixelFuture<'_, RgbImage>;

    /// A cached JPEG of `rect` (normalised to the oriented, uncropped image), longest
    /// edge at most `size`.
    fn face_crop(&self, media: MediaId, rect: FaceBox, size: u32) -> PixelFuture<'_, PathBuf>;
}

/// A [`PixelSource`] that has nothing (media worker not configured).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPixels;

impl PixelSource for NoPixels {
    fn oriented(&self, _media: MediaId, _max_edge: u32) -> PixelFuture<'_, RgbImage> {
        Box::pin(async { Err(PixelError::Unavailable("no media worker".into())) })
    }

    fn face_crop(&self, _media: MediaId, _rect: FaceBox, _size: u32) -> PixelFuture<'_, PathBuf> {
        Box::pin(async { Err(PixelError::Unavailable("no media worker".into())) })
    }
}

/// Clips a box to the unit square so the schema `CHECK`s hold (detector boxes and
/// imported Apple boxes may extend past the image edge): the intersection, not a
/// shifted copy, so an edge face keeps its visible part and nothing more.
pub fn clamp_box(b: &FaceBox) -> FaceBox {
    let fix = |v: f32| if v.is_finite() { v } else { 0.0 };
    let (x0, y0) = (fix(b.x), fix(b.y));
    let (x1, y1) = (x0 + fix(b.w).max(0.0), y0 + fix(b.h).max(0.0));
    let x = x0.clamp(0.0, 1.0 - 1e-4);
    let y = y0.clamp(0.0, 1.0 - 1e-4);
    FaceBox {
        x,
        y,
        w: (x1.min(1.0) - x).clamp(1e-4, 1.0 - x),
        h: (y1.min(1.0) - y).clamp(1e-4, 1.0 - y),
    }
}

/// A face as the pipeline found it.
#[derive(Debug, Clone, PartialEq)]
pub struct Analyzed {
    /// Box, normalised to the analysed image.
    pub bbox: FaceBox,
    /// Landmarks, normalised likewise.
    pub landmarks: FaceLandmarks,
    /// Quality 0…1.
    pub quality: f32,
    /// Detector score.
    pub score: f32,
    /// L2-normalised embedding.
    pub embedding: Vec<f32>,
}

/// An embedding computed for an existing (kept) face.
#[derive(Debug, Clone, PartialEq)]
pub struct KeptEmbedding {
    /// Face.
    pub face: FaceId,
    /// Its box when the snapshot was taken (written only if still equal).
    pub bbox: FaceBox,
    /// Landmarks of the matching detection, if one matched.
    pub landmarks: Option<FaceLandmarks>,
    /// Quality.
    pub quality: f32,
    /// Embedding.
    pub embedding: Vec<f32>,
    /// Replaces an embedding of an earlier rendition.
    pub replace: bool,
}

/// An existing face the analysis must embed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NeedsEmbedding {
    /// Face.
    pub face: FaceId,
    /// Box.
    pub bbox: FaceBox,
    /// It has an embedding of an earlier rendition, which the new one replaces.
    pub replace: bool,
}

/// Result of [`analyze`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Analysis {
    /// Detections, embedded.
    pub detections: Vec<Analyzed>,
    /// Embeddings of existing faces.
    pub kept: Vec<KeptEmbedding>,
}

fn embed_at(
    engine: &dyn FaceEngine,
    img: &RgbImage,
    landmarks: &[[f32; 2]; 5],
) -> Result<Option<(Vec<f32>, RgbImage)>, EngineError> {
    let info = engine.recognizer();
    let Some(crop) = align_landmarks(img, landmarks, &info.template, info.crop_size) else {
        return Ok(None);
    };
    let v = engine.embed(&crop)?;
    Ok(Some((v, crop)))
}

/// Detects, aligns, embeds and scores the faces of `img`, and embeds the existing
/// faces in `needs` (see the module docs). Blocking; runs on the CPU pool.
pub fn analyze(
    engine: &dyn FaceEngine,
    img: &RgbImage,
    needs: &[NeedsEmbedding],
    settings: &FacesSettings,
) -> Result<Analysis, EngineError> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(EngineError::Input("empty image".into()));
    }
    let detections: Vec<Detection> = engine.detect(img)?;
    let mut out = Analysis::default();
    for d in &detections {
        let Some(bbox) = d.rect.normalize(w, h) else {
            continue;
        };
        let Some((embedding, crop)) = embed_at(engine, img, &d.landmarks)? else {
            continue;
        };
        let q = quality(
            &settings.quality,
            d.rect.w.min(d.rect.h),
            Some(d.score),
            &crop,
            Some(&d.landmarks),
        );
        out.detections.push(Analyzed {
            bbox: clamp_box(&bbox),
            landmarks: FaceLandmarks(d.landmarks.map(|p| norm_point(p, w, h))),
            quality: q.score,
            score: d.score.clamp(0.0, 1.0),
            embedding,
        });
    }
    for n in needs {
        let matched = out
            .detections
            .iter()
            .filter(|a| plausibly_same(&n.bbox, &a.bbox))
            .max_by(|a, b| iou(&n.bbox, &a.bbox).total_cmp(&iou(&n.bbox, &b.bbox)));
        if let Some(a) = matched {
            out.kept.push(KeptEmbedding {
                face: n.face,
                bbox: n.bbox,
                landmarks: Some(a.landmarks),
                quality: a.quality,
                embedding: a.embedding.clone(),
                replace: n.replace,
            });
            continue;
        }
        let r = PixelRect::from_norm(&n.bbox, w, h);
        let lm = landmarks_from_box(&r);
        if let Some((embedding, crop)) = embed_at(engine, img, &lm)? {
            let q = quality(&settings.quality, r.w.min(r.h), None, &crop, None);
            out.kept.push(KeptEmbedding {
                face: n.face,
                bbox: n.bbox,
                landmarks: None,
                quality: q.score,
                embedding,
                replace: n.replace,
            });
        }
    }
    Ok(out)
}

/// A current face row of the item.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Row {
    id: FaceId,
    bbox: FaceBox,
    state: FaceState,
    source: FaceSource,
    embedded: bool,
    person: Option<PersonId>,
    auto_confirmed: bool,
}

impl Row {
    /// Unreviewed detector output, replaced by each scan.
    fn unreviewed(&self) -> bool {
        self.source == FaceSource::Detector
            && matches!(self.state, FaceState::Detected | FaceState::Suggested)
    }
}

fn rows(conn: &Connection, media: MediaId, recognizer: &str) -> rusqlite::Result<Vec<Row>> {
    let mut stmt = conn.prepare_cached(
        "SELECT f.id, f.box_x, f.box_y, f.box_w, f.box_h, f.state, f.source,
                EXISTS (SELECT 1 FROM face_embeddings e WHERE e.face_id = f.id AND e.model_id = ?2),
                f.person_id, f.auto_confirmed
           FROM faces f WHERE f.media_id = ?1 ORDER BY f.id",
    )?;
    stmt.query_map(params![media, recognizer], |r| {
        Ok(Row {
            id: r.get(0)?,
            bbox: FaceBox {
                x: r.get::<_, f64>(1)? as f32,
                y: r.get::<_, f64>(2)? as f32,
                w: r.get::<_, f64>(3)? as f32,
                h: r.get::<_, f64>(4)? as f32,
            },
            state: r.get(5)?,
            source: r.get(6)?,
            embedded: r.get(7)?,
            person: r.get(8)?,
            auto_confirmed: r.get(9)?,
        })
    })?
    .collect()
}

/// SQL expression (over `media m`) of the effective display orientation: the frame
/// stored boxes are expressed in.
pub const ORIENTATION_SQL: &str =
    "coalesce(json_extract(m.edits_json, '$.orientation'), m.orientation)";

/// What step 1 found.
#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    /// Nothing to do (gone, video, trashed, offline, or up to date).
    Skip(&'static str),
    /// Analyse rendition `rendition`; these kept faces need embeddings.
    Analyze {
        /// Kept faces without an embedding.
        needs: Vec<NeedsEmbedding>,
        /// Rendition key at planning time (written to the scan marker).
        rendition: String,
        /// Effective display orientation at planning time (the frame of the boxes).
        orientation: i64,
    },
}

/// Step 1: decides whether `media` needs work for these models.
pub fn plan(
    conn: &Connection,
    media: MediaId,
    detector: &str,
    recognizer: &str,
) -> crate::Result<Plan> {
    let item: Option<(MediaKind, bool, bool, String, i64)> = conn
        .query_row(
            &format!(
                "SELECT kind, trashed_at IS NOT NULL, offline, {}, {} FROM media m WHERE id = ?1",
                crate::store::RENDITION_SQL,
                ORIENTATION_SQL
            ),
            [media],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((kind, trashed, offline, rendition, orientation)) = item else {
        return Ok(Plan::Skip("media not found"));
    };
    if kind != MediaKind::Photo {
        return Ok(Plan::Skip("not a photo"));
    }
    if offline {
        return Ok(Plan::Skip("offline"));
    }
    let rows = rows(conn, media, recognizer)?;
    let scan = crate::store::scan(conn, media)?;
    // Embeddings of kept faces describe the pixels of the scanned rendition.
    let pixels_changed = scan.as_ref().is_some_and(|s| s.rendition != rendition);
    let needs: Vec<NeedsEmbedding> = rows
        .iter()
        .filter(|r| {
            !r.unreviewed() && r.state != FaceState::Rejected && (!r.embedded || pixels_changed)
        })
        .map(|r| NeedsEmbedding {
            face: r.id,
            bbox: r.bbox,
            replace: r.embedded,
        })
        .collect();
    let current = scan.as_ref().is_some_and(|s| {
        s.detector == detector && s.recognizer == recognizer && s.rendition == rendition
    });
    if current && needs.is_empty() {
        return Ok(Plan::Skip("up to date"));
    }
    if trashed && needs.is_empty() {
        return Ok(Plan::Skip("in the trash"));
    }
    Ok(Plan::Analyze {
        needs,
        rendition,
        orientation,
    })
}

fn landmarks_json(l: &FaceLandmarks) -> Option<String> {
    serde_json::to_string(l).ok()
}

fn write_embedding(
    conn: &Connection,
    face: FaceId,
    model: &str,
    v: &[f32],
    now: Timestamp,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO face_embeddings (face_id, model_id, dim, vec, created_at) VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (face_id, model_id) DO UPDATE SET dim = excluded.dim, vec = excluded.vec,
                                                       created_at = excluded.created_at",
        params![face, model, v.len() as i64, vectors::encode(v), now],
    )?;
    conn.execute(
        "DELETE FROM face_embeddings WHERE face_id = ?1 AND model_id <> ?2",
        params![face, model],
    )?;
    Ok(())
}

/// What [`apply`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    /// New faces.
    pub inserted: usize,
    /// Detector faces updated in place.
    pub updated: usize,
    /// Stale detector faces deleted.
    pub deleted: usize,
    /// Kept faces that received an embedding.
    pub embedded: usize,
}

/// Step 4: reconciles `analysis` with the item's current rows and writes the scan
/// marker (see the module docs). Fails with [`crate::Error::Conflict`] (retried) when
/// the display orientation is no longer the one the pixels were taken in.
#[allow(clippy::too_many_arguments)]
pub fn apply(
    tx: &Transaction<'_>,
    media: MediaId,
    analysis: &Analysis,
    detector: &str,
    recognizer: &str,
    rendition: &str,
    orientation: i64,
    now: Timestamp,
) -> crate::Result<Applied> {
    if !still_current(tx, media, rendition, Some(orientation))? {
        return Ok(Applied::default());
    }
    let current = rows(tx, media, recognizer)?;
    let mut applied = Applied::default();
    let mut changed: BTreeSet<i64> = BTreeSet::new();

    // Kept rows suppress overlapping detections.
    let kept: Vec<&Row> = current.iter().filter(|r| !r.unreviewed()).collect();
    // A row that became kept meanwhile (a user confirmed it) and needs an embedding
    // was not analysed: scan again rather than leave it without a current one.
    let pixels_changed = crate::store::scan(tx, media)?.is_some_and(|s| s.rendition != rendition);
    let unanalysed = kept.iter().any(|r| {
        r.state != FaceState::Rejected
            && (!r.embedded || pixels_changed)
            && !analysis.kept.iter().any(|k| k.face == r.id)
    });
    if unanalysed {
        return Err(crate::Error::Conflict(
            "faces changed during the scan".into(),
        ));
    }
    let mut free: Vec<usize> = (0..analysis.detections.len())
        .filter(|&i| {
            let d = &analysis.detections[i];
            !kept.iter().any(|k| plausibly_same(&k.bbox, &d.bbox))
        })
        .collect();

    // Unreviewed detector rows: match free detections greedily by IoU ≥ 0.5.
    let mut pairs: Vec<(f32, FaceId, usize)> = Vec::new();
    for r in current.iter().filter(|r| r.unreviewed()) {
        for &i in &free {
            let v = iou(&r.bbox, &analysis.detections[i].bbox);
            if v >= 0.5 {
                pairs.push((v, r.id, i));
            }
        }
    }
    pairs.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let mut used_rows: BTreeSet<FaceId> = BTreeSet::new();
    let mut used_dets: BTreeSet<usize> = BTreeSet::new();
    for (_, id, i) in pairs {
        if used_rows.contains(&id) || used_dets.contains(&i) {
            continue;
        }
        used_rows.insert(id);
        used_dets.insert(i);
        let d = &analysis.detections[i];
        let b = clamp_box(&d.bbox);
        // The new embedding invalidates the face's suggestion and cluster placement.
        tx.execute(
            "UPDATE faces SET box_x = ?2, box_y = ?3, box_w = ?4, box_h = ?5, landmarks_json = ?6,
                    quality = ?7, detector_model = ?8, indexed = 0, updated_at = ?9
              WHERE id = ?1",
            params![
                id,
                f64::from(b.x),
                f64::from(b.y),
                f64::from(b.w),
                f64::from(b.h),
                landmarks_json(&d.landmarks),
                f64::from(d.quality.clamp(0.0, 1.0)),
                detector,
                now
            ],
        )?;
        write_embedding(tx, id, recognizer, &d.embedding, now)?;
        applied.updated += 1;
        changed.insert(id.0);
    }
    for r in current
        .iter()
        .filter(|r| r.unreviewed() && !used_rows.contains(&r.id))
    {
        tx.execute("DELETE FROM faces WHERE id = ?1", [r.id])?;
        record_change(
            tx,
            ChangeEntity::Face,
            r.id.0,
            ChangeOp::Delete,
            media_scope(tx, media.0)?,
            now,
        )?;
        applied.deleted += 1;
    }
    free.retain(|i| !used_dets.contains(i));

    // Embeddings of kept faces, if they are still as analysed.
    for k in &analysis.kept {
        let Some(row) = current.iter().find(|r| r.id == k.face) else {
            continue;
        };
        let same_box = (row.bbox.x - k.bbox.x).abs() < 1e-6
            && (row.bbox.y - k.bbox.y).abs() < 1e-6
            && (row.bbox.w - k.bbox.w).abs() < 1e-6
            && (row.bbox.h - k.bbox.h).abs() < 1e-6;
        if row.unreviewed() || (row.embedded && !k.replace) || !same_box {
            continue;
        }
        write_embedding(tx, k.face, recognizer, &k.embedding, now)?;
        // A newly embedded user/import decision is a new recognition seed.
        if matches!(row.state, FaceState::Confirmed | FaceState::Manual)
            && !row.auto_confirmed
            && let Some(p) = row.person
        {
            crate::ops::mark_dirty(tx, p)?;
        }
        tx.execute(
            "UPDATE faces SET quality = coalesce(quality, ?2),
                    landmarks_json = coalesce(landmarks_json, ?3), indexed = 0, updated_at = ?4
              WHERE id = ?1",
            params![
                k.face,
                f64::from(k.quality.clamp(0.0, 1.0)),
                k.landmarks.as_ref().and_then(landmarks_json),
                now
            ],
        )?;
        applied.embedded += 1;
        changed.insert(k.face.0);
    }

    for i in free {
        let d = &analysis.detections[i];
        let b = clamp_box(&d.bbox);
        tx.execute(
            "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, landmarks_json, quality,
                                detector_model, state, source, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'detected', 'detector', ?9, ?9)",
            params![
                media,
                f64::from(b.x),
                f64::from(b.y),
                f64::from(b.w),
                f64::from(b.h),
                landmarks_json(&d.landmarks),
                f64::from(d.quality.clamp(0.0, 1.0)),
                detector,
                now
            ],
        )?;
        let id = FaceId(tx.last_insert_rowid());
        write_embedding(tx, id, recognizer, &d.embedding, now)?;
        record_change(
            tx,
            ChangeEntity::Face,
            id.0,
            ChangeOp::Insert,
            media_scope(tx, media.0)?,
            now,
        )?;
        applied.inserted += 1;
    }
    for id in changed {
        record_change(
            tx,
            ChangeEntity::Face,
            id,
            ChangeOp::Update,
            media_scope(tx, media.0)?,
            now,
        )?;
    }
    let stored = tx.query_row(
        "SELECT count(*) FROM faces WHERE media_id = ?1 AND source = 'detector'",
        [media],
        |r| r.get::<_, i64>(0),
    )?;
    write_scan(
        tx, media, detector, recognizer, rendition, stored, None, now,
    )?;
    if applied != Applied::default() {
        record_change(
            tx,
            ChangeEntity::Media,
            media.0,
            ChangeOp::Update,
            media_scope(tx, media.0)?,
            now,
        )?;
        crate::ops::schedule_index(tx, now, INDEX_AFTER_SCAN_MS)?;
    }
    Ok(applied)
}

/// Deletes the unreviewed detector rows of `media` (detected or suggested).
fn drop_unreviewed(tx: &Transaction<'_>, media: MediaId, now: Timestamp) -> crate::Result<()> {
    let ids: Vec<i64> = tx
        .prepare_cached(
            "SELECT id FROM faces WHERE media_id = ?1 AND source = 'detector'
                AND state IN ('detected', 'suggested')",
        )?
        .query_map([media], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for id in &ids {
        tx.execute("DELETE FROM faces WHERE id = ?1", [id])?;
        record_change(
            tx,
            ChangeEntity::Face,
            *id,
            ChangeOp::Delete,
            media_scope(tx, media.0)?,
            now,
        )?;
    }
    if !ids.is_empty() {
        record_change(
            tx,
            ChangeEntity::Media,
            media.0,
            ChangeOp::Update,
            media_scope(tx, media.0)?,
            now,
        )?;
        crate::ops::schedule_index(tx, now, INDEX_AFTER_SCAN_MS)?;
    }
    Ok(())
}

/// Whether `media` still exists with the rendition (and, when given, the display
/// orientation) the pixels were taken from. `Ok(false)`: the item is gone. A changed
/// rendition or orientation is an [`crate::Error::Conflict`] (the job is retried):
/// the analysis describes pixels the item no longer shows.
pub fn still_current(
    conn: &Connection,
    media: MediaId,
    rendition: &str,
    orientation: Option<i64>,
) -> crate::Result<bool> {
    let now: Option<(String, i64)> = conn
        .query_row(
            &format!(
                "SELECT {}, {ORIENTATION_SQL} FROM media m WHERE id = ?1",
                crate::store::RENDITION_SQL
            ),
            [media],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((r, o)) = now else { return Ok(false) };
    if r != rendition {
        return Err(crate::Error::Conflict(
            "the rendition changed during the scan".into(),
        ));
    }
    if orientation.is_some_and(|want| want != o) {
        return Err(crate::Error::Conflict(
            "the orientation changed during the scan".into(),
        ));
    }
    Ok(true)
}

/// Delay of the recognition/clustering pass after a scan: scans completing within
/// this window share one pass.
pub const INDEX_AFTER_SCAN_MS: i64 = 30_000;

/// Writes the `face_scans` marker.
#[allow(clippy::too_many_arguments)]
pub fn write_scan(
    conn: &Connection,
    media: MediaId,
    detector: &str,
    recognizer: &str,
    rendition: &str,
    faces: i64,
    error: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO face_scans (media_id, detector, recognizer, rendition, faces, error, scanned_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (media_id) DO UPDATE SET detector = excluded.detector,
             recognizer = excluded.recognizer, rendition = excluded.rendition,
             faces = excluded.faces, error = excluded.error, scanned_at = excluded.scanned_at",
        params![media, detector, recognizer, rendition, faces.max(0), error, now],
    )?;
    Ok(())
}

/// The pipeline: engine, pixel source, settings and the "faces detected" hook.
#[derive(Clone)]
pub struct Pipeline {
    /// Engine.
    pub engine: Arc<dyn FaceEngine>,
    /// Pixel source.
    pub pixels: Arc<dyn PixelSource>,
    /// Settings.
    pub settings: Arc<FacesSettings>,
    /// Called in the completing transaction when the scan inserted or updated detector
    /// rows ([`crate::service::DetectedHook`]).
    pub on_detected: Option<crate::service::DetectedHook>,
}

impl std::fmt::Debug for Pipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pipeline")
            .field("detector", &self.engine.detector_id())
            .field("recognizer", &self.engine.recognizer().id)
            .finish_non_exhaustive()
    }
}

fn retry(message: impl Into<String>, secs: u64) -> JobError {
    JobError::Retry {
        message: message.into(),
        after: Some(std::time::Duration::from_secs(secs)),
    }
}

impl Pipeline {
    /// Runs the pipeline for one item inside a job (see the module docs).
    pub async fn run(&self, ctx: &JobContext, media: MediaId) -> Result<(), JobError> {
        let detector = self.engine.detector_id().to_owned();
        let recognizer = self.engine.recognizer().id.clone();
        let (d, r) = (detector.clone(), recognizer.clone());
        let plan = ctx
            .db()
            .read(move |tx| plan(tx, media, &d, &r))
            .await
            .map_err(job_error)?;
        let (needs, rendition, orientation) = match plan {
            Plan::Skip(why) => {
                tracing::debug!(%media, why, "faces: nothing to do");
                return Ok(());
            }
            Plan::Analyze {
                needs,
                rendition,
                orientation,
            } => (needs, rendition, orientation),
        };
        let img = match self
            .pixels
            .oriented(media, self.settings.analysis_edge)
            .await
        {
            Ok(img) => img,
            Err(PixelError::NotFound | PixelError::Offline) => return Ok(()),
            Err(PixelError::Undecodable(msg)) => {
                tracing::info!(%media, error = %msg, "faces: undecodable, marking scanned");
                let now = ctx.now();
                ctx.complete_with(move |tx| {
                    if still_current(tx, media, &rendition, None)? {
                        // A new rendition that cannot be decoded: the unreviewed
                        // detections of the previous one describe pixels the item no
                        // longer shows (a zero-face scan would drop them too). User and
                        // import decisions stay.
                        let replaced = crate::store::scan(tx, media)?
                            .is_some_and(|s| s.rendition != rendition);
                        if replaced {
                            drop_unreviewed(tx, media, now)?;
                        }
                        write_scan(
                            tx,
                            media,
                            &detector,
                            &recognizer,
                            &rendition,
                            0,
                            Some(&msg),
                            now,
                        )?;
                    }
                    Ok::<_, Error>(())
                })
                .await
                .map_err(job_error)?;
                return Ok(());
            }
            Err(PixelError::Unavailable(m)) => return Err(retry(m, 300)),
            Err(PixelError::Failed(m)) => return Err(retry(m, 60)),
        };
        let engine = self.engine.clone();
        let settings = self.settings.clone();
        let analysis = ctx
            .cpu()
            .run(move || analyze(engine.as_ref(), &img, &needs, &settings))
            .await?
            .map_err(|e| match e {
                EngineError::Input(m) => JobError::Fatal(m),
                other => retry(other.to_string(), 120),
            })?;
        let now = ctx.now();
        let hook = self.on_detected.clone();
        let applied = ctx
            .complete_with(move |tx| {
                let applied = apply(
                    tx,
                    media,
                    &analysis,
                    &detector,
                    &recognizer,
                    &rendition,
                    orientation,
                    now,
                )?;
                if applied.inserted + applied.updated > 0
                    && let Some(hook) = &hook
                {
                    hook(tx, media, now)?;
                }
                Ok::<_, Error>(applied)
            })
            .await
            .map_err(job_error)?;
        tracing::debug!(%media, ?applied, "faces: scanned");
        ctx.db().notify_jobs();
        Ok(())
    }
}

/// Maps a domain error to a job error (database errors are retried).
pub fn job_error(e: Error) -> JobError {
    match e {
        Error::Db(d) => JobError::Db(d),
        Error::Conflict(message) => JobError::Retry {
            message,
            after: Some(std::time::Duration::from_secs(10)),
        },
        other => JobError::Retry {
            message: other.to_string(),
            after: None,
        },
    }
}
