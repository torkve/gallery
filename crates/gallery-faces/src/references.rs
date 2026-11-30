//! Person-level reference embeddings (migration `faces/0003`): an embedding that
//! stands for a person without being a face in the library — a contact photo a phone
//! uploaded for the person (DESIGN.md §11.3 "People", Contacts link).
//!
//! Rules:
//!
//! * A reference is a recognition seed of its person, but it can only produce
//!   **suggestions**: recognition never confirms a face automatically on the strength
//!   of a reference alone ([`crate::recognize::decide_evidence`]).
//! * [`register`] and [`remove`] mark the person dirty and schedule the recognition
//!   pass, so a new reference reaches faces indexed earlier, and removing one
//!   withdraws the suggestions that rested only on it (faces suggested for a dirty
//!   person are re-checked against all remaining seeds).
//! * A reference stores the recogniser (`model_id`) of its vector. References of
//!   another recogniser are ignored; their owner keeps the image and re-embeds it
//!   after a model change (in the server: `phone_people`, which stores the image as a
//!   companion file and calls [`register`] again from its embedding job).
//! * References of a revoked owner device are ignored; [`remove_device`] deletes
//!   them (and withdraws their suggestions) when the device is forgotten.
//! * Merging people moves references to the surviving person; deleting a person
//!   deletes them.
//!
//! [`score`] ranks people for an embedding that is not (yet) linked to anyone, against
//! the same seeds recognition uses (`GET /people/contact-matches`).

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};

use gallery_types::{DeviceId, PersonId, Timestamp};

use crate::error::{Error, Result};
use crate::ops::{mark_dirty, schedule_index};
use crate::recognize::Seeds;
use crate::vectors;

/// Delay of the recognition pass after a reference changed.
const INDEX_DELAY_MS: i64 = 5_000;

/// Longest external id.
pub const MAX_EXTERNAL_ID: usize = crate::ops::MAX_EXTERNAL_ID;

/// Where a reference comes from (`person_references.source`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReferenceSource {
    /// A contact photo uploaded by a phone (Contacts link).
    Contact,
}

impl ReferenceSource {
    /// Stored value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Contact => "contact",
        }
    }
}

/// Identity of a reference: one per (source, external id, owner device).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReferenceKey {
    /// Source.
    pub source: ReferenceSource,
    /// Identifier at the source (a contact id on the device).
    pub external_id: String,
    /// Owner device (`None`: not device-owned).
    pub device_id: Option<DeviceId>,
}

impl ReferenceKey {
    /// A contact reference of `device`.
    pub fn contact(device: DeviceId, external_id: impl Into<String>) -> Self {
        Self {
            source: ReferenceSource::Contact,
            external_id: external_id.into(),
            device_id: Some(device),
        }
    }

    fn check(&self) -> Result<()> {
        let e = &self.external_id;
        if e.is_empty() || e.len() > MAX_EXTERNAL_ID || e.chars().any(char::is_control) {
            return Err(Error::invalid(
                "external_id",
                "1..=512 bytes without control characters",
            ));
        }
        Ok(())
    }
}

/// A reference to store.
#[derive(Debug, Clone, PartialEq)]
pub struct NewReference {
    /// Person it stands for.
    pub person: PersonId,
    /// Identity.
    pub key: ReferenceKey,
    /// Recogniser of `embedding`.
    pub model_id: String,
    /// L2-normalised embedding.
    pub embedding: Vec<f32>,
    /// Quality 0…1 of the face it was computed from.
    pub quality: Option<f32>,
}

fn find(conn: &Connection, key: &ReferenceKey) -> Result<Option<(i64, PersonId)>> {
    Ok(conn
        .query_row(
            "SELECT id, person_id FROM person_references
              WHERE source = ?1 AND external_id = ?2 AND ifnull(device_id, 0) = ifnull(?3, 0)",
            params![key.source.as_str(), key.external_id, key.device_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// Stores (or replaces) the reference `r.key`; returns its id. The old and the new
/// person are marked dirty and the recognition pass is scheduled. Runs in the
/// caller's write transaction.
pub fn register(conn: &Connection, r: &NewReference, now: Timestamp) -> Result<i64> {
    r.key.check()?;
    if r.model_id.is_empty() {
        return Err(Error::invalid("model_id", "must not be empty"));
    }
    let mut v = r.embedding.clone();
    if v.is_empty() || !vectors::normalize(&mut v) {
        return Err(Error::invalid("embedding", "empty, zero or not finite"));
    }
    let quality = match r.quality {
        Some(q) if !q.is_finite() => return Err(Error::invalid("quality", "not finite")),
        Some(q) => Some(f64::from(q.clamp(0.0, 1.0))),
        None => None,
    };
    if !crate::store::person_exists(conn, r.person)? {
        return Err(Error::NotFound("person"));
    }
    let old = find(conn, &r.key)?;
    let dim = i64::try_from(v.len()).map_err(|_| Error::invalid("embedding", "too long"))?;
    let id =
        match old {
            Some((id, _)) => {
                conn.execute(
                "UPDATE person_references SET person_id = ?2, model_id = ?3, dim = ?4, vec = ?5,
                        quality = ?6, updated_at = ?7
                  WHERE id = ?1",
                params![id, r.person, r.model_id, dim, vectors::encode(&v), quality, now],
            )?;
                id
            }
            None => {
                conn.execute(
                "INSERT INTO person_references (person_id, source, external_id, device_id, model_id,
                                                dim, vec, quality, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                params![
                    r.person,
                    r.key.source.as_str(),
                    r.key.external_id,
                    r.key.device_id,
                    r.model_id,
                    dim,
                    vectors::encode(&v),
                    quality,
                    now
                ],
            )?;
                conn.last_insert_rowid()
            }
        };
    if let Some((_, previous)) = old
        && previous != r.person
    {
        mark_dirty(conn, previous)?;
    }
    mark_dirty(conn, r.person)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    Ok(id)
}

/// Deletes the reference `key` (no-op when absent); returns whether one existed.
/// Its person is marked dirty, so suggestions resting only on it are withdrawn by the
/// next recognition pass.
pub fn remove(conn: &Connection, key: &ReferenceKey, now: Timestamp) -> Result<bool> {
    let Some((id, person)) = find(conn, key)? else {
        return Ok(false);
    };
    conn.execute("DELETE FROM person_references WHERE id = ?1", [id])?;
    mark_dirty(conn, person)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    Ok(true)
}

/// Deletes every reference owned by `device` (revocation); returns how many.
pub fn remove_device(conn: &Connection, device: DeviceId, now: Timestamp) -> Result<usize> {
    let people: Vec<PersonId> = conn
        .prepare_cached("SELECT DISTINCT person_id FROM person_references WHERE device_id = ?1")?
        .query_map([device], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let n = conn.execute(
        "DELETE FROM person_references WHERE device_id = ?1",
        [device],
    )?;
    for p in &people {
        mark_dirty(conn, *p)?;
    }
    if n > 0 {
        schedule_index(conn, now, INDEX_DELAY_MS)?;
    }
    Ok(n)
}

/// A stored reference (without its vector).
#[derive(Debug, Clone, PartialEq)]
pub struct ReferenceInfo {
    /// Row id.
    pub id: i64,
    /// Person.
    pub person: PersonId,
    /// Identity.
    pub key: ReferenceKey,
    /// Recogniser of the stored vector.
    pub model_id: String,
    /// Quality.
    pub quality: Option<f32>,
}

/// The references of `person`, oldest first.
pub fn of_person(conn: &Connection, person: PersonId) -> Result<Vec<ReferenceInfo>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, person_id, external_id, device_id, model_id, quality FROM person_references
          WHERE person_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([person], |r| {
            Ok(ReferenceInfo {
                id: r.get(0)?,
                person: r.get(1)?,
                key: ReferenceKey {
                    source: ReferenceSource::Contact,
                    external_id: r.get(2)?,
                    device_id: r.get(3)?,
                },
                model_id: r.get(4)?,
                quality: r.get::<_, Option<f64>>(5)?.map(|q| q as f32),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Options of [`score`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScoreOptions {
    /// Leave hidden people out.
    pub skip_hidden: bool,
    /// Leave this reference out of the seeds (the one being scored).
    pub exclude: Option<ReferenceKey>,
    /// Only people at or above this similarity.
    pub min_similarity: f32,
    /// At most this many people (0: all).
    pub limit: usize,
}

/// Seeds for [`score_with`]: the confirmed (non-automatic) faces and the references
/// of recogniser `model` whose owner is not revoked, as recognition uses them.
pub fn scoring_seeds(conn: &Connection, model: &str, skip_hidden: bool) -> Result<ScoringSeeds> {
    let mut out = ScoringSeeds::default();
    let mut stmt = conn.prepare_cached(
        "SELECT f.person_id, e.vec FROM faces f
           JOIN face_embeddings e ON e.face_id = f.id AND e.model_id = ?1
           JOIN persons p ON p.id = f.person_id
          WHERE f.state IN ('confirmed', 'manual') AND f.auto_confirmed = 0
            AND (?2 = 0 OR p.hidden = 0)
          ORDER BY f.id",
    )?;
    let mut rows = stmt.query(params![model, skip_hidden])?;
    while let Some(r) = rows.next()? {
        if let Some(v) = vectors::decode(&r.get::<_, Vec<u8>>(1)?) {
            out.push(r.get(0)?, &v, None);
        }
    }
    let mut stmt = conn.prepare_cached(
        "SELECT r.person_id, r.vec, r.source, r.external_id, r.device_id FROM person_references r
           JOIN persons p ON p.id = r.person_id
           LEFT JOIN devices d ON d.id = r.device_id
          WHERE r.model_id = ?1 AND (r.device_id IS NULL OR d.revoked_at IS NULL)
            AND (?2 = 0 OR p.hidden = 0)
          ORDER BY r.id",
    )?;
    let mut rows = stmt.query(params![model, skip_hidden])?;
    while let Some(r) = rows.next()? {
        let source: String = r.get(2)?;
        if source != ReferenceSource::Contact.as_str() {
            continue;
        }
        if let Some(v) = vectors::decode(&r.get::<_, Vec<u8>>(1)?) {
            let key = ReferenceKey {
                source: ReferenceSource::Contact,
                external_id: r.get(3)?,
                device_id: r.get(4)?,
            };
            out.push(r.get(0)?, &v, Some(key));
        }
    }
    Ok(out)
}

/// Seeds loaded once for scoring several embeddings ([`scoring_seeds`]).
#[derive(Debug, Clone, Default)]
pub struct ScoringSeeds {
    seeds: Option<Seeds>,
    keys: Vec<Option<ReferenceKey>>,
}

impl ScoringSeeds {
    fn push(&mut self, person: PersonId, v: &[f32], key: Option<ReferenceKey>) {
        let seeds = self.seeds.get_or_insert_with(|| Seeds::new(v.len()));
        let before = seeds.len();
        match key {
            Some(_) => seeds.push_reference(person, v),
            None => seeds.push(person, v),
        }
        if seeds.len() > before {
            self.keys.push(key);
        }
    }

    /// Whether there is nothing to score against.
    pub fn is_empty(&self) -> bool {
        self.seeds.as_ref().is_none_or(Seeds::is_empty)
    }
}

/// People ranked by their most similar seed (face or reference) to `query`, most
/// similar first (ties: lower person id).
pub fn score_with(seeds: &ScoringSeeds, query: &[f32], o: &ScoreOptions) -> Vec<(PersonId, f32)> {
    let Some(s) = &seeds.seeds else {
        return Vec::new();
    };
    if query.len() != s.vecs.dim() {
        return Vec::new();
    }
    let mut best: BTreeMap<PersonId, f32> = BTreeMap::new();
    for (i, p) in s.people.iter().enumerate() {
        if o.exclude.is_some() && seeds.keys.get(i).and_then(Option::as_ref) == o.exclude.as_ref() {
            continue;
        }
        let sim = vectors::dot(s.vecs.row(i), query);
        if !sim.is_finite() || sim < o.min_similarity {
            continue;
        }
        let e = best.entry(*p).or_insert(sim);
        if sim > *e {
            *e = sim;
        }
    }
    let mut out: Vec<(PersonId, f32)> = best.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    if o.limit > 0 {
        out.truncate(o.limit);
    }
    out
}

/// [`scoring_seeds`] + [`score_with`] for one embedding of recogniser `model`.
pub fn score(
    conn: &Connection,
    model: &str,
    query: &[f32],
    o: &ScoreOptions,
) -> Result<Vec<(PersonId, f32)>> {
    let seeds = scoring_seeds(conn, model, o.skip_hidden)?;
    Ok(score_with(&seeds, query, o))
}
