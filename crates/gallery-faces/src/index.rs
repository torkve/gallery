//! The recognition + clustering pass (job kind `faces-index`, a singleton).
//!
//! Per run:
//!
//! 1. Load (one read transaction) the embeddings of the current recogniser for all
//!    faces whose assignment recognition may revise (`detected`, `suggested`, and
//!    auto-confirmed; media not in the trash), the seeds — faces confirmed or manual
//!    with a person, not auto-confirmed, and person-level reference embeddings of this
//!    recogniser whose owner device is not revoked ([`crate::references`]) —,
//!    rejections, the dirty people and the cluster-label counter. Loading per run is
//!    not a cache (DESIGN.md §4.1): nothing survives the run.
//! 2. On the CPU pool ([`compute`]): recognition for new faces (`indexed = 0`) against
//!    all seeds; for the other faces only against the seeds of dirty people (whose
//!    confirmed faces changed), and faces suggested for a dirty person are re-checked
//!    against all seeds. A reference can make a suggestion but never an automatic
//!    confirmation on its own ([`crate::recognize::decide_evidence`]). Then
//!    clustering ([`crate::cluster`]) of the faces that stay unknown, meet
//!    `min_quality` and were not dismissed by a user (`faces.dismissed_cluster`).
//! 3. Write the changed rows in chunks with conditional updates (a row changed by a
//!    user meanwhile — different state, person or `updated_at` — is left alone; the
//!    user's operation schedules another pass), then complete the job together with
//!    the label counter and the dirty set it consumed.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use gallery_db::changelog::{self, ChangeScope, record_change};
use gallery_db::jobs::{JobContext, JobError};
use gallery_types::{ChangeEntity, ChangeOp, FaceId, FaceState, PersonId, Timestamp};

use crate::cluster::{self, Params};
use crate::recognize::{Decision, Evidence, Seeds, best_evidence, decide_evidence};
use crate::settings::FacesSettings;
use crate::vectors::{self, Matrix};

/// `settings` key of the next cluster label.
pub const NEXT_LABEL_KEY: &str = "faces.next_cluster_label";
/// `settings` key of the [`fingerprint`] of the last completed pass.
pub const FINGERPRINT_KEY: &str = "faces.index_fingerprint";

/// The model and every setting that influences decisions. When it differs from the
/// last pass, all faces are re-evaluated and re-clustered.
pub fn fingerprint(s: &FacesSettings, model: &str) -> String {
    let t = &s.thresholds;
    format!(
        "{model}|m{}|a{:?}|c{}|q{}|n{}|k{}",
        t.match_threshold,
        t.auto_confirm_threshold,
        t.cluster_threshold,
        s.min_quality,
        s.min_cluster_size,
        s.cluster_k
    )
}

/// An unassigned face with an embedding.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    /// Face.
    pub id: FaceId,
    /// Current state (`detected`, `suggested`, or `confirmed` by auto-confirmation).
    pub state: FaceState,
    /// Suggested person.
    pub person: Option<PersonId>,
    /// Suggestion similarity.
    pub score: Option<f32>,
    /// Cluster label.
    pub cluster: Option<i64>,
    /// Quality.
    pub quality: Option<f32>,
    /// Already considered with this embedding.
    pub indexed: bool,
    /// `updated_at` when loaded (optimistic concurrency).
    pub updated_at: Timestamp,
    /// Dismissed by a user: never clustered.
    pub dismissed: bool,
}

/// Everything a run needs.
#[derive(Debug, Clone, Default)]
pub struct IndexData {
    /// Candidates, by id.
    pub candidates: Vec<Candidate>,
    /// Their embeddings (row `i` ↔ `candidates[i]`).
    pub vecs: Matrix,
    /// Seed faces.
    pub seeds: Seeds,
    /// Rejected people per face.
    pub rejections: BTreeMap<FaceId, Vec<PersonId>>,
    /// Dirty people.
    pub dirty: BTreeSet<PersonId>,
    /// The dirty marks read, `(person, gen)`: the pass removes exactly these (see
    /// [`clear_dirty`]).
    pub dirty_marks: Vec<(PersonId, i64)>,
    /// Next cluster label.
    pub next_label: i64,
    /// Fingerprint of the last completed pass.
    pub fingerprint: Option<String>,
    /// Re-evaluate and re-cluster everything (settings or model changed).
    pub reset: bool,
}

fn read_setting_i64(conn: &Connection, key: &str) -> rusqlite::Result<Option<i64>> {
    let v: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(v.and_then(|s| s.trim().parse().ok()))
}

fn write_setting_i64(conn: &Connection, key: &str, v: i64, now: Timestamp) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        params![key, v.to_string(), now],
    )?;
    Ok(())
}

/// Step 1.
pub fn load(conn: &Connection, model: &str) -> crate::Result<IndexData> {
    let fingerprint: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [FINGERPRINT_KEY],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|j| serde_json::from_str(&j).ok());
    let mut data = IndexData {
        next_label: read_setting_i64(conn, NEXT_LABEL_KEY)?.unwrap_or(1).max(1),
        fingerprint,
        ..IndexData::default()
    };
    let mut dim = None;
    let mut stmt = conn.prepare(
        "SELECT f.id, f.state, f.person_id, f.score, f.cluster_id, f.quality, f.indexed, f.updated_at, e.vec,
                f.dismissed_cluster IS NOT NULL
           FROM faces f
           JOIN face_embeddings e ON e.face_id = f.id AND e.model_id = ?1
           JOIN media m ON m.id = f.media_id
          WHERE (f.state IN ('detected', 'suggested') OR (f.state = 'confirmed' AND f.auto_confirmed = 1))
            AND m.trashed_at IS NULL
          ORDER BY f.id",
    )?;
    let mut rows = stmt.query([model])?;
    while let Some(r) = rows.next()? {
        let blob: Vec<u8> = r.get(8)?;
        let Some(v) = vectors::decode(&blob) else {
            continue;
        };
        let d = *dim.get_or_insert(v.len());
        if data.vecs.dim() == 0 {
            data.vecs = Matrix::new(d);
            data.seeds = Seeds::new(d);
        }
        if !data.vecs.push(&v) {
            continue;
        }
        data.candidates.push(Candidate {
            id: r.get(0)?,
            state: r.get(1)?,
            person: r.get(2)?,
            score: r.get::<_, Option<f64>>(3)?.map(|s| s as f32),
            cluster: r.get(4)?,
            quality: r.get::<_, Option<f64>>(5)?.map(|q| q as f32),
            indexed: r.get(6)?,
            updated_at: r.get(7)?,
            dismissed: r.get(9)?,
        });
    }
    let mut stmt = conn.prepare(
        "SELECT f.person_id, e.vec FROM faces f
           JOIN face_embeddings e ON e.face_id = f.id AND e.model_id = ?1
          WHERE f.state IN ('confirmed', 'manual') AND f.person_id IS NOT NULL AND f.auto_confirmed = 0
          ORDER BY f.id",
    )?;
    let mut rows = stmt.query([model])?;
    while let Some(r) = rows.next()? {
        let blob: Vec<u8> = r.get(1)?;
        let Some(v) = vectors::decode(&blob) else {
            continue;
        };
        let d = *dim.get_or_insert(v.len());
        if data.seeds.vecs.dim() == 0 {
            data.seeds = Seeds::new(d);
            if data.vecs.dim() == 0 {
                data.vecs = Matrix::new(d);
            }
        }
        data.seeds.push(r.get(0)?, &v);
    }
    let mut stmt = conn.prepare(
        "SELECT r.person_id, r.vec FROM person_references r
           LEFT JOIN devices d ON d.id = r.device_id
          WHERE r.model_id = ?1 AND (r.device_id IS NULL OR d.revoked_at IS NULL)
          ORDER BY r.id",
    )?;
    let mut rows = stmt.query([model])?;
    while let Some(r) = rows.next()? {
        let blob: Vec<u8> = r.get(1)?;
        let Some(v) = vectors::decode(&blob) else {
            continue;
        };
        let d = *dim.get_or_insert(v.len());
        if data.seeds.vecs.dim() == 0 {
            data.seeds = Seeds::new(d);
            if data.vecs.dim() == 0 {
                data.vecs = Matrix::new(d);
            }
        }
        data.seeds.push_reference(r.get(0)?, &v);
    }
    let mut stmt = conn.prepare("SELECT face_id, person_id FROM face_rejections")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        data.rejections
            .entry(r.get(0)?)
            .or_default()
            .push(r.get(1)?);
    }
    let mut stmt = conn.prepare("SELECT person_id, gen FROM face_index_dirty")?;
    let mut rows = stmt.query([])?;
    while let Some(r) = rows.next()? {
        let person: PersonId = r.get(0)?;
        data.dirty.insert(person);
        data.dirty_marks.push((person, r.get(1)?));
    }
    Ok(data)
}

/// Removes the dirty marks a pass has read and handled. Only those exact rows: a person
/// marked again meanwhile has a newer generation, and generations restart once the
/// table is empty (a deleted person's mark goes with it), so a cut-off by generation
/// could drop a mark the pass never saw. Person ids are never reused.
pub fn clear_dirty(conn: &Connection, marks: &[(PersonId, i64)]) -> rusqlite::Result<()> {
    let mut stmt =
        conn.prepare_cached("DELETE FROM face_index_dirty WHERE person_id = ?1 AND gen = ?2")?;
    for (person, generation) in marks {
        stmt.execute(params![person, generation])?;
    }
    Ok(())
}

/// The new values of one face.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// Face.
    pub id: FaceId,
    /// State when loaded.
    pub old_state: FaceState,
    /// Person when loaded.
    pub old_person: Option<PersonId>,
    /// `updated_at` when loaded.
    pub old_updated_at: Timestamp,
    /// New state.
    pub state: FaceState,
    /// New person.
    pub person: Option<PersonId>,
    /// New score.
    pub score: Option<f32>,
    /// New cluster label.
    pub cluster: Option<i64>,
    /// Auto-confirmed.
    pub auto: bool,
    /// Whether anything visible changed (else only `indexed` is set).
    pub changed: bool,
}

/// Result of [`compute`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    /// Rows to write.
    pub updates: Vec<Update>,
    /// Label counter after the run.
    pub next_label: i64,
}

/// Step 2 (pure; see the module docs).
pub fn compute(data: &IndexData, s: &FacesSettings) -> Outcome {
    let t = &s.thresholds;
    let dirty_seeds = (!data.dirty.is_empty()).then(|| data.seeds.subset(&data.dirty));
    let none: Vec<PersonId> = Vec::new();
    let n = data.candidates.len();
    let mut decisions: Vec<Decision> = Vec::with_capacity(n);
    for (i, c) in data.candidates.iter().enumerate() {
        let eligible = c.quality.is_none_or(|q| q >= s.min_quality);
        if !eligible {
            decisions.push(Decision::Unknown);
            continue;
        }
        let rejected = data.rejections.get(&c.id).unwrap_or(&none);
        let q = data.vecs.row(i);
        // A suggestion or an automatic confirmation is a decision recognition may revise.
        // An automatic confirmation rested on a seed face; a suggestion may have rested
        // on a reference, so it is carried as reference evidence (never auto-confirms).
        let current = match (c.state, c.person, c.score) {
            (FaceState::Confirmed, Some(p), Some(sc)) => Evidence {
                face: Some((p, sc)),
                reference: None,
            },
            (FaceState::Suggested, Some(p), Some(sc)) => Evidence {
                face: None,
                reference: Some((p, sc)),
            },
            _ => Evidence::default(),
        };
        let full = data.reset
            || !c.indexed
            || current.best().is_some_and(|(p, _)| data.dirty.contains(&p));
        let evidence = if full {
            best_evidence(&data.seeds, q, rejected)
        } else if let Some(ds) = &dirty_seeds {
            let fresh = best_evidence(ds, q, rejected);
            // The stored score keeps only the deciding evidence: a dirty person that
            // challenges the current decision is settled against all seeds.
            let challenged = fresh.best().is_some_and(|(p, s)| {
                s >= t.match_threshold && current.best().is_none_or(|(cp, _)| cp != p)
            });
            if challenged {
                best_evidence(&data.seeds, q, rejected)
            } else {
                fresh.max(current)
            }
        } else {
            current
        };
        decisions.push(decide_evidence(&evidence, t));
    }

    // Clustering of the faces that stay unknown and are eligible.
    let mut members: Vec<usize> = Vec::new();
    for (i, c) in data.candidates.iter().enumerate() {
        let eligible = c.quality.is_none_or(|q| q >= s.min_quality) && !c.dismissed;
        if eligible && decisions[i] == Decision::Unknown {
            members.push(i);
        }
    }
    let mut sub = Matrix::new(data.vecs.dim());
    for &i in &members {
        sub.push(data.vecs.row(i));
    }
    let old: Vec<Option<i64>> = members
        .iter()
        .map(|&i| data.candidates[i].cluster)
        .collect();
    // A face that was suggested (and is now unknown) is new to clustering.
    let is_new: Vec<bool> = members
        .iter()
        .map(|&i| {
            let c = &data.candidates[i];
            data.reset || !c.indexed || c.state != FaceState::Detected
        })
        .collect();
    let mut next_label = data.next_label.max(1);
    let labels = cluster::assign(
        &sub,
        &old,
        &is_new,
        &Params {
            threshold: t.cluster_threshold,
            k: s.cluster_k,
            min_size: s.min_cluster_size,
        },
        &mut next_label,
    );
    let mut cluster_of: Vec<Option<i64>> = vec![None; n];
    for (j, &i) in members.iter().enumerate() {
        cluster_of[i] = labels[j];
    }

    let mut updates = Vec::new();
    for (i, c) in data.candidates.iter().enumerate() {
        let (state, person, score, auto) = match decisions[i] {
            Decision::Unknown => (FaceState::Detected, None, None, false),
            Decision::Suggest(p, sc) => (
                FaceState::Suggested,
                Some(p),
                Some(vectors::score(sc)),
                false,
            ),
            Decision::AutoConfirm(p, sc) => (
                FaceState::Confirmed,
                Some(p),
                Some(vectors::score(sc)),
                true,
            ),
        };
        let cluster = cluster_of[i];
        let score_changed = match (score, c.score) {
            (Some(a), Some(b)) => (a - b).abs() > 1e-4,
            (None, None) => false,
            _ => true,
        };
        let changed =
            state != c.state || person != c.person || cluster != c.cluster || score_changed;
        if changed || !c.indexed {
            updates.push(Update {
                id: c.id,
                old_state: c.state,
                old_person: c.person,
                old_updated_at: c.updated_at,
                state,
                person,
                score,
                cluster,
                auto,
                changed,
            });
        }
    }
    Outcome {
        updates,
        next_label,
    }
}

/// Writes a chunk of updates; returns how many rows changed visibly.
pub fn write_updates(
    conn: &Connection,
    updates: &[Update],
    now: Timestamp,
) -> crate::Result<usize> {
    let mut stmt = conn.prepare_cached(
        "UPDATE faces SET state = ?2, person_id = ?3, score = ?4, cluster_id = ?5, auto_confirmed = ?6,
                indexed = 1, updated_at = CASE WHEN ?7 THEN ?8 ELSE updated_at END
          WHERE id = ?1 AND state = ?9 AND person_id IS ?10 AND updated_at = ?11",
    )?;
    // People whose faces changed, and whether one of them is on visible media.
    let mut people: std::collections::BTreeMap<PersonId, bool> = Default::default();
    let mut changed = 0;
    for u in updates {
        let n = stmt.execute(params![
            u.id,
            u.state,
            u.person,
            u.score.map(f64::from),
            u.cluster,
            u.auto,
            u.changed,
            now,
            u.old_state,
            u.old_person,
            u.old_updated_at,
        ])?;
        if n == 1 && u.changed {
            changed += 1;
            // A face that leaves its person (or stops being confirmed) is no cover.
            if let Some(old) = u.old_person
                && (u.person != Some(old) || u.state != FaceState::Confirmed)
            {
                conn.execute(
                    "UPDATE persons SET cover_face_id = NULL, updated_at = ?3
                      WHERE id = ?1 AND cover_face_id = ?2",
                    params![old, u.id, now],
                )?;
            }
            let scope = changelog::face_scope(conn, u.id.0)?;
            record_change(
                conn,
                ChangeEntity::Face,
                u.id.0,
                ChangeOp::Update,
                scope,
                now,
            )?;
            for p in u.person.into_iter().chain(u.old_person) {
                *people.entry(p).or_default() |= scope == ChangeScope::Public;
            }
        }
    }
    for (p, public) in people {
        let exists: bool = conn
            .query_row("SELECT 1 FROM persons WHERE id = ?1", [p], |_| Ok(()))
            .optional()?
            .is_some();
        if exists {
            // Recognition on hidden media alone changes nothing anybody else sees.
            let scope = if public {
                ChangeScope::Public
            } else {
                ChangeScope::Restricted
            };
            record_change(
                conn,
                ChangeEntity::Person,
                p.0,
                ChangeOp::Update,
                scope,
                now,
            )?;
        }
    }
    Ok(changed)
}

/// Rows written per transaction.
const CHUNK: usize = 500;

/// Runs one pass inside a job.
pub async fn run(ctx: &JobContext, settings: &FacesSettings, model: &str) -> Result<(), JobError> {
    let m = model.to_owned();
    let mut data = ctx
        .db()
        .read(move |tx| load(tx, &m))
        .await
        .map_err(crate::pipeline::job_error)?;
    let fp = fingerprint(settings, model);
    data.reset = data.fingerprint.as_deref() != Some(fp.as_str());
    let dirty_marks = std::mem::take(&mut data.dirty_marks);
    let s = settings.clone();
    let outcome = ctx.cpu().run(move || compute(&data, &s)).await?;
    let now = ctx.now();
    let total = outcome.updates.len();
    let mut chunks: Vec<Vec<Update>> = Vec::new();
    let mut it = outcome.updates.into_iter().peekable();
    while it.peek().is_some() {
        chunks.push(it.by_ref().take(CHUNK).collect());
    }
    let last = chunks.pop().unwrap_or_default();
    let next_label = outcome.next_label;
    // Reserve the labels before any chunk exposes them, so an interrupted pass can
    // never hand out a label that is already stored.
    ctx.db()
        .write(move |tx| {
            write_setting_i64(tx, NEXT_LABEL_KEY, next_label, now).map_err(crate::Error::from)
        })
        .await
        .map_err(crate::pipeline::job_error)?;
    let mut changed = 0;
    for chunk in chunks {
        changed += ctx
            .db()
            .write(move |tx| write_updates(tx, &chunk, now))
            .await
            .map_err(crate::pipeline::job_error)?;
    }
    changed += ctx
        .complete_with(move |tx| {
            let n = write_updates(tx, &last, now)?;
            write_setting_i64(tx, NEXT_LABEL_KEY, next_label, now)?;
            tx.execute(
                "INSERT INTO settings (key, value_json, updated_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json,
                                                 updated_at = excluded.updated_at",
                params![
                    FINGERPRINT_KEY,
                    serde_json::to_string(&fp).unwrap_or_default(),
                    now
                ],
            )?;
            clear_dirty(tx, &dirty_marks)?;
            Ok::<_, crate::Error>(n)
        })
        .await
        .map_err(crate::pipeline::job_error)?;
    tracing::debug!(rows = total, changed, "faces-index: pass done");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Thresholds;

    fn at(cos: f32, side: f32) -> [f32; 2] {
        [cos, side * (1.0 - cos * cos).sqrt()]
    }

    #[test]
    fn a_dirty_challenger_is_settled_against_all_seeds() {
        let s = FacesSettings {
            thresholds: Thresholds {
                match_threshold: 0.5,
                auto_confirm_threshold: Some(0.8),
                cluster_threshold: 0.5,
            },
            ..FacesSettings::default()
        };
        let (a, b) = (PersonId(1), PersonId(2));
        let mut seeds = Seeds::new(2);
        seeds.push(a, &at(0.85, 1.0));
        seeds.push_reference(a, &at(0.99, 1.0));
        seeds.push_reference(b, &at(0.90, -1.0));
        let mut vecs = Matrix::new(2);
        vecs.push(&[1.0, 0.0]);
        let data = IndexData {
            candidates: vec![Candidate {
                id: FaceId(7),
                state: FaceState::Confirmed,
                person: Some(a),
                score: Some(0.85),
                cluster: None,
                quality: Some(0.9),
                indexed: true,
                updated_at: Timestamp::from_unix_ms(1),
                dismissed: false,
            }],
            vecs,
            seeds,
            dirty: BTreeSet::from([b]),
            dirty_marks: vec![(b, 1)],
            next_label: 1,
            ..IndexData::default()
        };
        let out = compute(&data, &s);
        // The automatic decision for A stands (as a full pass decides), not B's reference.
        assert!(
            out.updates
                .iter()
                .all(|u| u.state == FaceState::Confirmed && u.person == Some(a)),
            "{:?}",
            out.updates
        );
        // A reference-based suggestion is never promoted on a later pass.
        let mut data = data;
        data.dirty.clear();
        data.candidates[0].state = FaceState::Suggested;
        data.candidates[0].score = Some(0.95);
        let out = compute(&data, &s);
        assert!(out.updates.is_empty(), "{:?}", out.updates);
    }
}
