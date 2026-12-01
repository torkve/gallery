//! Queries of the faces domain: face rows, people, clusters and suggestions as API
//! DTOs, with keyset pagination. Synchronous functions over a connection; the
//! [`crate::service::Faces`] façade runs them on the reader pool.

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use gallery_types::api::Page;
use gallery_types::api::common::Cursor;
use gallery_types::api::faces::{FaceCluster, FaceInfo};
use gallery_types::api::people::{PeopleQuery, PersonDetail, PersonLink, PersonSummary};
use gallery_types::{FaceBox, FaceClusterId, FaceId, FaceState, PersonId, Timestamp, Visibility};

use crate::error::{Error, Result};

/// Columns of [`face_from_row`]; `f` = faces, `p` = persons.
pub const FACE_COLUMNS: &str = "f.id, f.media_id, f.box_x, f.box_y, f.box_w, f.box_h, f.state, \
     f.source, f.person_id, p.name, f.score, f.quality";

/// `FROM` clause matching [`FACE_COLUMNS`].
pub const FACE_FROM: &str = "faces f LEFT JOIN persons p ON p.id = f.person_id";

/// Maps a row selected with [`FACE_COLUMNS`].
pub fn face_from_row(r: &Row<'_>) -> rusqlite::Result<FaceInfo> {
    Ok(FaceInfo {
        id: r.get(0)?,
        media_id: r.get(1)?,
        bbox: FaceBox {
            x: r.get::<_, f64>(2)? as f32,
            y: r.get::<_, f64>(3)? as f32,
            w: r.get::<_, f64>(4)? as f32,
            h: r.get::<_, f64>(5)? as f32,
        },
        state: r.get(6)?,
        source: r.get(7)?,
        person_id: r.get(8)?,
        person_name: r.get(9)?,
        score: r.get::<_, Option<f64>>(10)?.map(|v| v as f32),
        quality: r.get::<_, Option<f64>>(11)?.map(|v| v as f32),
    })
}

/// One face.
pub fn face(conn: &Connection, id: FaceId) -> Result<FaceInfo> {
    conn.query_row(
        &format!("SELECT {FACE_COLUMNS} FROM {FACE_FROM} WHERE f.id = ?1"),
        [id],
        face_from_row,
    )
    .optional()?
    .ok_or(Error::NotFound("face"))
}

/// `NotFound("face")` unless face `id` exists and `vis` may see its media: to a caller
/// that does not see hidden media, a face of a hidden item is answered exactly like a
/// face that does not exist. By-id face operations of a caller call this first.
pub fn require_face_visible(conn: &Connection, id: FaceId, vis: Visibility) -> Result<()> {
    let hidden: Option<bool> = conn
        .query_row(
            "SELECT m.hidden FROM faces f JOIN media m ON m.id = f.media_id WHERE f.id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?;
    match hidden {
        Some(hidden) if vis.sees_hidden() || !hidden => Ok(()),
        _ => Err(Error::NotFound("face")),
    }
}

/// Whether a person exists.
pub fn person_exists(conn: &Connection, id: PersonId) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM persons WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// Literal of [`MEDIA_VISIBLE`], for building other constants with `concat!`.
macro_rules! media_visible {
    () => {
        "EXISTS (SELECT 1 FROM media m WHERE m.id = f.media_id \
         AND m.trashed_at IS NULL AND m.hidden = 0)"
    };
}

/// SQL condition over `faces f`: the face's media is neither in the trash nor hidden.
/// What the People views list, count and show as covers is limited to such faces;
/// recognition is not (faces of hidden media are still matched, and confirmed ones
/// stay seeds), so unhiding a photo brings its faces back unchanged.
pub const MEDIA_VISIBLE: &str = media_visible!();

/// SQL of the automatic cover: the best confirmed face of person `?1` on visible media.
const AUTO_COVER: &str = concat!(
    "SELECT f.id FROM faces f WHERE f.person_id = ?1 AND f.state IN ('confirmed', 'manual') AND ",
    media_visible!(),
    " ORDER BY f.quality IS NULL, f.quality DESC, f.id LIMIT 1"
);

fn summary_from_parts(
    conn: &Connection,
    id: PersonId,
    name: String,
    hidden: bool,
    cover: Option<FaceId>,
) -> Result<PersonSummary> {
    let (face_count, suggestion_count): (i64, i64) = conn
        .prepare_cached(&format!(
            "SELECT count(*) FILTER (WHERE f.state IN ('confirmed', 'manual')),
                    count(*) FILTER (WHERE f.state = 'suggested')
               FROM faces f WHERE f.person_id = ?1 AND {MEDIA_VISIBLE}"
        ))?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    // An explicit cover on media the views leave out is not shown: the automatic
    // choice stands in until the media is visible again.
    let explicit = match cover {
        Some(c) => conn
            .prepare_cached(&format!(
                "SELECT f.id FROM faces f WHERE f.id = ?1 AND {MEDIA_VISIBLE}"
            ))?
            .query_row([c], |r| r.get(0))
            .optional()?,
        None => None,
    };
    let cover_face_id = match explicit {
        Some(c) => Some(c),
        None => conn
            .prepare_cached(AUTO_COVER)?
            .query_row([id], |r| r.get(0))
            .optional()?,
    };
    Ok(PersonSummary {
        id,
        name,
        hidden,
        cover_face_id,
        face_count: u64::try_from(face_count).unwrap_or(0),
        suggestion_count: u64::try_from(suggestion_count).unwrap_or(0),
    })
}

/// A person's summary.
pub fn person_summary(conn: &Connection, id: PersonId) -> Result<PersonSummary> {
    let (name, hidden, cover): (String, bool, Option<FaceId>) = conn
        .query_row(
            "SELECT name, hidden, cover_face_id FROM persons WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or(Error::NotFound("person"))?;
    summary_from_parts(conn, id, name, hidden, cover)
}

/// A person with links.
pub fn person_detail(conn: &Connection, id: PersonId) -> Result<PersonDetail> {
    let summary = person_summary(conn, id)?;
    let created_at: Timestamp =
        conn.query_row("SELECT created_at FROM persons WHERE id = ?1", [id], |r| {
            r.get(0)
        })?;
    let links = person_links(conn, id)?;
    Ok(PersonDetail {
        summary,
        links,
        created_at,
    })
}

/// External links of a person, oldest first.
pub fn person_links(conn: &Connection, id: PersonId) -> Result<Vec<PersonLink>> {
    let mut stmt = conn.prepare_cached(
        "SELECT source, external_id, device_id, label FROM person_links WHERE person_id = ?1 ORDER BY id",
    )?;
    let links = stmt
        .query_map([id], |r| {
            Ok(PersonLink {
                source: r.get(0)?,
                external_id: r.get(1)?,
                device_id: r.get(2)?,
                label: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(links)
}

#[derive(Debug, Serialize, Deserialize)]
struct NamePos {
    k: String,
    id: i64,
}

/// Escapes `%`, `_` and `\` for `LIKE … ESCAPE '\'`.
fn like_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `GET /people`: ordered by name (folded), then id.
pub fn list_people(conn: &Connection, q: &PeopleQuery, limit: u32) -> Result<Page<PersonSummary>> {
    let after: Option<NamePos> = match &q.cursor {
        Some(c) => Some(
            c.decode()
                .map_err(|_| Error::invalid("cursor", "invalid cursor"))?,
        ),
        None => None,
    };
    let hidden = q.hidden.unwrap_or(false);
    let pattern =
        q.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| format!("%{}%", like_escape(&gallery_types::tags::name_key(s))));
    let (ak, aid) = after.map_or((None, 0), |p| (Some(p.k), p.id));
    let mut stmt = conn.prepare_cached(
        "SELECT id, name, hidden, cover_face_id, name_key FROM persons
          WHERE (?1 OR hidden = 0)
            AND (?2 IS NULL OR name_key LIKE ?2 ESCAPE '\\')
            AND (?3 IS NULL OR name_key > ?3 OR (name_key = ?3 AND id > ?4))
          ORDER BY name_key, id LIMIT ?5",
    )?;
    let rows = stmt
        .query_map(
            params![hidden, pattern, ak, aid, i64::from(limit) + 1],
            |r| {
                Ok((
                    r.get::<_, PersonId>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, bool>(2)?,
                    r.get::<_, Option<FaceId>>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit as usize;
    let mut items = Vec::with_capacity(rows.len().min(limit as usize));
    let mut last = None;
    for (id, name, hidden, cover, key) in rows.into_iter().take(limit as usize) {
        items.push(summary_from_parts(conn, id, name, hidden, cover)?);
        last = Some(NamePos { k: key, id: id.0 });
    }
    let next = if more {
        last.map(|p| Cursor::encode(&p))
    } else {
        None
    };
    Ok(Page { items, next })
}

/// Faces listed as cluster members: unassigned detections of visible media
/// ([`MEDIA_VISIBLE`]).
const CLUSTER_MEMBER: &str = concat!(
    "f.state = 'detected' AND f.cluster_id IS NOT NULL AND ",
    media_visible!()
);

#[derive(Debug, Serialize, Deserialize)]
struct ClusterPos {
    n: i64,
    id: i64,
}

/// Faces shown per cluster.
pub const CLUSTER_SAMPLE: usize = 12;

/// `GET /faces/clusters`: clusters of at least `min_size` faces, largest first.
pub fn list_clusters(
    conn: &Connection,
    min_size: usize,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<FaceCluster>> {
    let after: Option<ClusterPos> = match cursor {
        Some(c) => Some(
            c.decode()
                .map_err(|_| Error::invalid("cursor", "invalid cursor"))?,
        ),
        None => None,
    };
    let (an, aid) = after.map_or((None, 0), |p| (Some(p.n), p.id));
    let sql = format!(
        "SELECT f.cluster_id, count(*) AS n FROM faces f WHERE {CLUSTER_MEMBER}
          GROUP BY f.cluster_id
         HAVING n >= ?1 AND (?2 IS NULL OR n < ?2 OR (n = ?2 AND f.cluster_id > ?3))
          ORDER BY n DESC, f.cluster_id LIMIT ?4"
    );
    let mut stmt = conn.prepare_cached(&sql)?;
    let rows = stmt
        .query_map(
            params![min_size as i64, an, aid, i64::from(limit) + 1],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit as usize;
    let mut sample_stmt = conn.prepare_cached(&format!(
        "SELECT {FACE_COLUMNS} FROM {FACE_FROM} WHERE f.cluster_id = ?1 AND {CLUSTER_MEMBER}
          ORDER BY f.quality IS NULL, f.quality DESC, f.id LIMIT ?2"
    ))?;
    let mut items = Vec::new();
    let mut last = None;
    for (id, n) in rows.into_iter().take(limit as usize) {
        let sample = sample_stmt
            .query_map(params![id, CLUSTER_SAMPLE as i64], face_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        items.push(FaceCluster {
            id: FaceClusterId(id),
            size: u64::try_from(n).unwrap_or(0),
            sample,
        });
        last = Some(ClusterPos { n, id });
    }
    let next = if more {
        last.map(|p| Cursor::encode(&p))
    } else {
        None
    };
    Ok(Page { items, next })
}

#[derive(Debug, Serialize, Deserialize)]
struct ScorePos {
    /// Score as `f64::to_bits` (exact round trip).
    s: u64,
    id: i64,
}

/// `GET /faces/suggestions`: pending suggestions (optionally of one person) on visible
/// media ([`MEDIA_VISIBLE`]), most similar first.
pub fn list_suggestions(
    conn: &Connection,
    person: Option<PersonId>,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<FaceInfo>> {
    let after: Option<ScorePos> = match cursor {
        Some(c) => Some(
            c.decode()
                .map_err(|_| Error::invalid("cursor", "invalid cursor"))?,
        ),
        None => None,
    };
    let (as_, aid) = after.map_or((None, 0), |p| (Some(f64::from_bits(p.s)), p.id));
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {FACE_COLUMNS}, ifnull(f.score, 0) FROM {FACE_FROM}
          WHERE f.state = 'suggested' AND (?1 IS NULL OR f.person_id = ?1)
            AND {MEDIA_VISIBLE}
            AND (?2 IS NULL OR ifnull(f.score, 0) < ?2 OR (ifnull(f.score, 0) = ?2 AND f.id > ?3))
          ORDER BY ifnull(f.score, 0) DESC, f.id LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(params![person, as_, aid, i64::from(limit) + 1], |r| {
            Ok((face_from_row(r)?, r.get::<_, f64>(12)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit as usize;
    let mut items = Vec::new();
    let mut last = None;
    for (f, s) in rows.into_iter().take(limit as usize) {
        last = Some(ScorePos {
            s: s.to_bits(),
            id: f.id.0,
        });
        items.push(f);
    }
    let next = if more {
        last.map(|p| Cursor::encode(&p))
    } else {
        None
    };
    Ok(Page { items, next })
}

/// SQL expression (over `media m`) of the rendition a scan analysed: the selected
/// development or edited file and the RAW developer. A different value means the
/// pixels changed and the item must be scanned again.
pub const RENDITION_SQL: &str = "(ifnull(m.current_file_id, 0) || ':' || ifnull(m.developer, ''))";

/// Per-media scan marker (`face_scans`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    /// Detector model.
    pub detector: String,
    /// Recogniser model.
    pub recognizer: String,
    /// Rendition key ([`RENDITION_SQL`]).
    pub rendition: String,
    /// Detections stored.
    pub faces: u32,
    /// Permanent failure.
    pub error: Option<String>,
}

/// The scan marker of a media item.
pub fn scan(conn: &Connection, media: gallery_types::MediaId) -> Result<Option<Scan>> {
    Ok(conn
        .query_row(
            "SELECT detector, recognizer, rendition, faces, error FROM face_scans WHERE media_id = ?1",
            [media],
            |r| {
                Ok(Scan {
                    detector: r.get(0)?,
                    recognizer: r.get(1)?,
                    rendition: r.get(2)?,
                    faces: r.get(3)?,
                    error: r.get(4)?,
                })
            },
        )
        .optional()?)
}

#[derive(Debug, Serialize, Deserialize)]
struct QualityPos {
    /// `ifnull(quality, -1)` as `f64::to_bits` (exact round trip).
    q: u64,
    id: i64,
}

/// `GET /faces/clusters/{id}/faces`: the faces of a cluster (unassigned detections of
/// visible media carrying the label), best quality first (then id). The first
/// page of a label no face carries is [`Error::NotFound`].
pub fn list_cluster_faces(
    conn: &Connection,
    cluster: FaceClusterId,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<FaceInfo>> {
    let after: Option<QualityPos> = match cursor {
        Some(c) => Some(
            c.decode()
                .map_err(|_| Error::invalid("cursor", "invalid cursor"))?,
        ),
        None => None,
    };
    let (aq, aid) = after
        .as_ref()
        .map_or((None, 0), |p| (Some(f64::from_bits(p.q)), p.id));
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {FACE_COLUMNS}, ifnull(f.quality, -1.0) FROM {FACE_FROM}
          WHERE f.cluster_id = ?1 AND {CLUSTER_MEMBER}
            AND (?2 IS NULL OR ifnull(f.quality, -1.0) < ?2
                 OR (ifnull(f.quality, -1.0) = ?2 AND f.id > ?3))
          ORDER BY ifnull(f.quality, -1.0) DESC, f.id LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(params![cluster.0, aq, aid, i64::from(limit) + 1], |r| {
            Ok((face_from_row(r)?, r.get::<_, f64>(12)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() && after.is_none() {
        return Err(Error::NotFound("cluster"));
    }
    let more = rows.len() > limit as usize;
    let mut items = Vec::new();
    let mut last = None;
    for (f, q) in rows.into_iter().take(limit as usize) {
        last = Some(QualityPos {
            q: q.to_bits(),
            id: f.id.0,
        });
        items.push(f);
    }
    let next = if more {
        last.map(|p| Cursor::encode(&p))
    } else {
        None
    };
    Ok(Page { items, next })
}

#[derive(Debug, Serialize, Deserialize)]
struct IdPos {
    id: i64,
}

/// `GET /people/{id}/faces`: the person's confirmed, manual and suggested faces on
/// visible media ([`MEDIA_VISIBLE`]), newest (highest id) first; `state` narrows to one
/// of these.
pub fn list_person_faces(
    conn: &Connection,
    person: PersonId,
    state: Option<FaceState>,
    limit: u32,
    cursor: Option<&Cursor>,
) -> Result<Page<FaceInfo>> {
    if let Some(s) = state
        && !matches!(
            s,
            FaceState::Confirmed | FaceState::Manual | FaceState::Suggested
        )
    {
        return Err(Error::invalid(
            "state",
            "must be `confirmed`, `manual` or `suggested`",
        ));
    }
    let before: Option<IdPos> = match cursor {
        Some(c) => Some(
            c.decode()
                .map_err(|_| Error::invalid("cursor", "invalid cursor"))?,
        ),
        None => None,
    };
    if !person_exists(conn, person)? {
        return Err(Error::NotFound("person"));
    }
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {FACE_COLUMNS} FROM {FACE_FROM}
          WHERE f.person_id = ?1 AND f.state IN ('confirmed', 'manual', 'suggested')
            AND (?2 IS NULL OR f.state = ?2)
            AND {MEDIA_VISIBLE}
            AND (?3 IS NULL OR f.id < ?3)
          ORDER BY f.id DESC LIMIT ?4"
    ))?;
    let rows = stmt
        .query_map(
            params![person, state, before.map(|p| p.id), i64::from(limit) + 1],
            face_from_row,
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let more = rows.len() > limit as usize;
    let items: Vec<FaceInfo> = rows.into_iter().take(limit as usize).collect();
    let next = if more {
        items.last().map(|f| Cursor::encode(&IdPos { id: f.id.0 }))
    } else {
        None
    };
    Ok(Page { items, next })
}
