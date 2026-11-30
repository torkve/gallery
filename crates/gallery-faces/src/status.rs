//! Face pipeline progress for `/admin/status`.

use rusqlite::Connection;

use gallery_types::api::admin::{FacesStatus, LoadedFaceModels};

use crate::error::Result;

fn count(conn: &Connection, sql: &str, p: impl rusqlite::Params) -> Result<u64> {
    let n: i64 = conn.query_row(sql, p, |r| r.get(0))?;
    Ok(u64::try_from(n).unwrap_or(0))
}

/// Counts and backfill progress for the configured models; `loaded` names the models
/// the running server has loaded.
pub fn status(
    conn: &Connection,
    detector: &str,
    recognizer: &str,
    loaded: Option<LoadedFaceModels>,
) -> Result<FacesStatus> {
    Ok(FacesStatus {
        engine_loaded: loaded.is_some(),
        detector: detector.to_owned(),
        recognizer: recognizer.to_owned(),
        photos: count(
            conn,
            "SELECT count(*) FROM media WHERE kind = 'photo' AND trashed_at IS NULL",
            [],
        )?,
        scanned: count(
            conn,
            "SELECT count(*) FROM face_scans s JOIN media m ON m.id = s.media_id
              WHERE m.kind = 'photo' AND m.trashed_at IS NULL AND s.detector = ?1 AND s.recognizer = ?2",
            [detector, recognizer],
        )?,
        unreadable: count(
            conn,
            "SELECT count(*) FROM face_scans WHERE error IS NOT NULL AND detector = ?1 AND recognizer = ?2",
            [detector, recognizer],
        )?,
        jobs_pending: count(
            conn,
            "SELECT count(*) FROM jobs WHERE kind = 'faces' AND state IN ('queued', 'running')",
            [],
        )?,
        jobs_failed: count(
            conn,
            "SELECT count(*) FROM jobs WHERE kind = 'faces' AND state = 'failed'",
            [],
        )?,
        faces: count(conn, "SELECT count(*) FROM faces", [])?,
        embedded: count(
            conn,
            "SELECT count(*) FROM face_embeddings WHERE model_id = ?1",
            [recognizer],
        )?,
        people: count(conn, "SELECT count(*) FROM persons", [])?,
        suggestions: count(conn, "SELECT count(*) FROM faces WHERE state = 'suggested'", [])?,
        clusters: count(
            conn,
            "SELECT count(DISTINCT cluster_id) FROM faces WHERE state = 'detected' AND cluster_id IS NOT NULL",
            [],
        )?,
        loaded,
    })
}
