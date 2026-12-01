//! Mutations of the people domain (DESIGN.md §8 "Operations"). Every function runs
//! inside the caller's write transaction, writes `change_log` for each entity it
//! changes, marks people whose confirmed faces changed as dirty for recognition, and
//! schedules the `faces-index` job when recognition or clustering must catch up.
//!
//! Semantics:
//!
//! * Moving a face away from a person (assign/confirm to someone else, a split via
//!   `POST /people {faces}`, a reject) records a rejection `(face, old person)`, so
//!   recognition never proposes the old person for that face again.
//! * Assigning or confirming a face to a person removes an earlier rejection of that
//!   pair: the user's explicit decision wins.
//! * Rejecting an unassigned detection marks it `rejected` ("not a face / ignore").
//! * Manual boxes keep state `manual`; their person is set or cleared.
//! * Assigning a whole cluster (`POST /faces/clusters/{id}/assign`) is a bulk decision:
//!   faces rejected for the person earlier are skipped (the rejection stands), unlike
//!   a single-face assignment, which overrides it.
//! * Dismissing a cluster keeps its faces as unassigned detections but takes them out
//!   of clustering (`faces.dismissed_cluster`, migration `faces/0003`); restoring puts
//!   the label back on the faces that are still unassigned.

use rusqlite::{Connection, OptionalExtension, params};
use unicode_normalization::UnicodeNormalization;

use gallery_db::changelog::{self, ChangeScope, record_change};
use gallery_db::jobs::{self, NewJob, priority};
use gallery_types::api::faces::{AssignClusterResponse, ClusterDismissResponse, FaceInfo};
use gallery_types::api::people::{
    CreatePersonRequest, MergePeopleRequest, PersonDetail, PersonLink, PersonLinkSource,
    UpdatePersonRequest,
};
use gallery_types::{
    ChangeEntity, ChangeOp, DeviceId, FaceBox, FaceClusterId, FaceId, FaceState, MediaId,
    MediaKind, PersonId, Timestamp, Visibility,
};

use crate::error::{Error, Result};
use crate::jobs::{FacesJob, IndexJob, media_job};
use crate::store;

/// Longest person name (characters).
pub const MAX_NAME_CHARS: usize = 200;
/// Most faces or people one request may name.
pub const MAX_IDS: usize = 10_000;
/// Longest external id of a person link.
pub const MAX_EXTERNAL_ID: usize = 512;

/// Delay of the recognition pass after interactive changes (coalesces bursts of
/// clicks into one pass).
const INDEX_DELAY_MS: i64 = 5_000;

/// Validates and normalises (trim, NFC) a person name.
pub fn person_name(raw: &str) -> Result<String> {
    let name: String = raw.trim().nfc().collect();
    if name.is_empty() {
        return Err(Error::invalid("name", "must not be empty"));
    }
    if name.chars().any(char::is_control) {
        return Err(Error::invalid("name", "contains control characters"));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(Error::invalid(
            "name",
            format!("longer than {MAX_NAME_CHARS} characters"),
        ));
    }
    Ok(name)
}

/// Marks `person` dirty for the next recognition pass.
pub fn mark_dirty(conn: &Connection, person: PersonId) -> Result<()> {
    conn.execute(
        "INSERT INTO face_index_dirty (person_id, gen)
         VALUES (?1, (SELECT ifnull(max(gen), 0) + 1 FROM face_index_dirty))
         ON CONFLICT (person_id) DO UPDATE SET gen = excluded.gen",
        [person],
    )?;
    Ok(())
}

/// Schedules the recognition + clustering pass `delay_ms` from `now` (an earlier
/// pending run is kept).
pub fn schedule_index(conn: &Connection, now: Timestamp, delay_ms: i64) -> Result<()> {
    let job = NewJob::new::<IndexJob>(IndexJob::KEY, &crate::jobs::IndexPayload {})?
        .with_run_after(Timestamp::from_unix_ms(
            now.as_unix_ms().saturating_add(delay_ms),
        ))
        .with_priority(priority::NORMAL);
    jobs::enqueue(conn, &job, now)?;
    Ok(())
}

/// Schedules the recognition pass when people are marked dirty. Media deletion calls
/// it (the library's delete hook): deleting a seed face — cascaded from its media row —
/// marks its person dirty in the schema (`faces_delete_dirty`), and the pass then
/// withdraws the suggestions that rested on it. Returns whether a pass was scheduled.
pub fn schedule_index_if_dirty(conn: &Connection, now: Timestamp) -> Result<bool> {
    let dirty: bool =
        conn.query_row("SELECT EXISTS (SELECT 1 FROM face_index_dirty)", [], |r| {
            r.get(0)
        })?;
    if dirty {
        schedule_index(conn, now, INDEX_DELAY_MS)?;
    }
    Ok(dirty)
}

/// Records a change: a face or media entry is restricted to administrators while its
/// media is hidden (as it is now; deletions use [`change_as`]), anything else is
/// public.
fn change(
    conn: &Connection,
    entity: ChangeEntity,
    id: i64,
    op: ChangeOp,
    now: Timestamp,
) -> Result<()> {
    let scope = match entity {
        ChangeEntity::Face => changelog::face_scope(conn, id)?,
        ChangeEntity::Media => changelog::media_scope(conn, id)?,
        _ => ChangeScope::Public,
    };
    change_as(conn, entity, id, op, scope, now)
}

/// Records a change with an explicit scope.
fn change_as(
    conn: &Connection,
    entity: ChangeEntity,
    id: i64,
    op: ChangeOp,
    scope: ChangeScope,
    now: Timestamp,
) -> Result<()> {
    record_change(conn, entity, id, op, scope, now)?;
    Ok(())
}

/// A change of `person` caused only by a decision on `face`: restricted to
/// administrators when the face's media is hidden.
fn person_change_by_face(
    conn: &Connection,
    person: PersonId,
    face: FaceId,
    now: Timestamp,
) -> Result<()> {
    let scope = changelog::face_scope(conn, face.0)?;
    change_as(
        conn,
        ChangeEntity::Person,
        person.0,
        ChangeOp::Update,
        scope,
        now,
    )
}

#[derive(Debug, Clone, Copy)]
struct FaceRow {
    id: FaceId,
    state: FaceState,
    person: Option<PersonId>,
}

fn face_row(conn: &Connection, id: FaceId) -> Result<FaceRow> {
    conn.query_row(
        "SELECT state, person_id FROM faces WHERE id = ?1",
        [id],
        |r| {
            Ok(FaceRow {
                id,
                state: r.get(0)?,
                person: r.get(1)?,
            })
        },
    )
    .optional()?
    .ok_or(Error::NotFound("face"))
}

fn require_person(conn: &Connection, id: PersonId) -> Result<()> {
    if store::person_exists(conn, id)? {
        Ok(())
    } else {
        Err(Error::NotFound("person"))
    }
}

/// Clears `person`'s explicit cover when it is `face` (which is leaving the person).
fn drop_cover(conn: &Connection, person: PersonId, face: FaceId, now: Timestamp) -> Result<()> {
    conn.execute(
        "UPDATE persons SET cover_face_id = NULL, updated_at = ?3 WHERE id = ?1 AND cover_face_id = ?2",
        params![person, face, now],
    )?;
    Ok(())
}

fn reject_pair(conn: &Connection, face: FaceId, person: PersonId, now: Timestamp) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO face_rejections (face_id, person_id, created_at) VALUES (?1, ?2, ?3)",
        params![face, person, now],
    )?;
    Ok(())
}

/// Assigns `face` to `person` as a user decision (confirmed, or manual with a person).
fn assign_to(conn: &Connection, face: FaceRow, person: PersonId, now: Timestamp) -> Result<()> {
    if let Some(old) = face.person
        && old != person
    {
        reject_pair(conn, face.id, old, now)?;
        drop_cover(conn, old, face.id, now)?;
        mark_dirty(conn, old)?;
        person_change_by_face(conn, old, face.id, now)?;
    }
    let state = if face.state == FaceState::Manual {
        FaceState::Manual
    } else {
        FaceState::Confirmed
    };
    conn.execute(
        "UPDATE faces SET person_id = ?2, state = ?3, score = NULL, cluster_id = NULL,
                dismissed_cluster = NULL, auto_confirmed = 0, updated_at = ?4
          WHERE id = ?1",
        params![face.id, person, state, now],
    )?;
    conn.execute(
        "DELETE FROM face_rejections WHERE face_id = ?1 AND person_id = ?2",
        params![face.id, person],
    )?;
    mark_dirty(conn, person)?;
    change(conn, ChangeEntity::Face, face.id.0, ChangeOp::Update, now)
}

/// `POST /people`. Faces of hidden media are missing unless `vis` sees them.
pub fn create_person(
    conn: &Connection,
    req: &CreatePersonRequest,
    vis: Visibility,
    now: Timestamp,
) -> Result<PersonDetail> {
    let name = person_name(&req.name)?;
    if req.faces.len() > MAX_IDS {
        return Err(Error::invalid("faces", format!("at most {MAX_IDS} faces")));
    }
    let mut faces = Vec::with_capacity(req.faces.len());
    for id in &req.faces {
        store::require_face_visible(conn, *id, vis)?;
        faces.push(face_row(conn, *id)?);
    }
    if let Some(cluster) = req.cluster_id {
        // The members the cluster listing shows: faces of trashed or hidden media stay
        // out.
        let members = cluster_members(conn, cluster)?;
        if members.is_empty() {
            return Err(Error::NotFound("cluster"));
        }
        faces.extend(members);
    }
    conn.execute(
        "INSERT INTO persons (name, name_key, hidden, created_at, updated_at) VALUES (?1, ?2, 0, ?3, ?3)",
        params![name, gallery_types::tags::name_key(&name), now],
    )?;
    let id = PersonId(conn.last_insert_rowid());
    change(conn, ChangeEntity::Person, id.0, ChangeOp::Insert, now)?;
    let mut seen = std::collections::BTreeSet::new();
    for f in faces {
        if seen.insert(f.id) {
            // Re-read: an earlier entry of this request may have changed the row.
            let current = face_row(conn, f.id)?;
            assign_to(conn, current, id, now)?;
        }
    }
    mark_dirty(conn, id)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    store::person_detail(conn, id)
}

/// `PATCH /people/{id}`. A cover face of a hidden item does not exist unless `vis`
/// sees it.
pub fn update_person(
    conn: &Connection,
    id: PersonId,
    req: &UpdatePersonRequest,
    vis: Visibility,
    now: Timestamp,
) -> Result<PersonDetail> {
    require_person(conn, id)?;
    if let Some(raw) = &req.name {
        let name = person_name(raw)?;
        conn.execute(
            "UPDATE persons SET name = ?2, name_key = ?3, updated_at = ?4 WHERE id = ?1",
            params![id, name, gallery_types::tags::name_key(&name), now],
        )?;
    }
    if let Some(hidden) = req.hidden {
        conn.execute(
            "UPDATE persons SET hidden = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, hidden, now],
        )?;
    }
    if let Some(cover) = req.cover_face_id {
        if let Some(face) = cover {
            let f = store::require_face_visible(conn, face, vis)
                .and_then(|()| face_row(conn, face))
                .map_err(|_| Error::invalid("cover_face_id", "no such face"))?;
            let assigned =
                f.person == Some(id) && matches!(f.state, FaceState::Confirmed | FaceState::Manual);
            if !assigned {
                return Err(Error::invalid(
                    "cover_face_id",
                    "must be a confirmed face of this person",
                ));
            }
        }
        conn.execute(
            "UPDATE persons SET cover_face_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, cover, now],
        )?;
    }
    change(conn, ChangeEntity::Person, id.0, ChangeOp::Update, now)?;
    store::person_detail(conn, id)
}

/// `DELETE /people/{id}`: suggested and confirmed faces become unassigned detections
/// (schema trigger), manual boxes lose the person.
pub fn delete_person(conn: &Connection, id: PersonId, now: Timestamp) -> Result<()> {
    require_person(conn, id)?;
    let faces: Vec<i64> = conn
        .prepare_cached("SELECT id FROM faces WHERE person_id = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    conn.execute(
        "UPDATE faces SET indexed = 0, auto_confirmed = 0 WHERE person_id = ?1",
        [id],
    )?;
    conn.execute("DELETE FROM persons WHERE id = ?1", [id])?;
    for f in faces {
        change(conn, ChangeEntity::Face, f, ChangeOp::Update, now)?;
    }
    change(conn, ChangeEntity::Person, id.0, ChangeOp::Delete, now)?;
    schedule_index(conn, now, INDEX_DELAY_MS)
}

/// `POST /people/merge`: faces, rejections and links of `people` move to `into`; the
/// merged people are deleted.
pub fn merge_people(
    conn: &Connection,
    req: &MergePeopleRequest,
    now: Timestamp,
) -> Result<PersonDetail> {
    if req.people.is_empty() {
        return Err(Error::invalid("people", "must not be empty"));
    }
    if req.people.len() > MAX_IDS {
        return Err(Error::invalid(
            "people",
            format!("at most {MAX_IDS} people"),
        ));
    }
    if req.people.contains(&req.into) {
        return Err(Error::invalid("people", "must not contain `into`"));
    }
    require_person(conn, req.into)?;
    let mut people = req.people.clone();
    people.sort();
    people.dedup();
    for p in &people {
        require_person(conn, *p)?;
    }
    let into = req.into;
    for p in people {
        conn.execute(
            "INSERT OR IGNORE INTO face_rejections (face_id, person_id, created_at)
             SELECT face_id, ?2, created_at FROM face_rejections WHERE person_id = ?1",
            params![p, into],
        )?;
        let moved: Vec<i64> = conn
            .prepare_cached("SELECT id FROM faces WHERE person_id = ?1")?
            .query_map([p], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        conn.execute(
            "UPDATE faces SET person_id = ?2, updated_at = ?3 WHERE person_id = ?1",
            params![p, into, now],
        )?;
        for f in moved {
            change(conn, ChangeEntity::Face, f, ChangeOp::Update, now)?;
        }
        conn.execute(
            "UPDATE OR IGNORE person_links SET person_id = ?2 WHERE person_id = ?1",
            params![p, into],
        )?;
        // References keep standing for the same human (their identity does not
        // include the person, so no conflict is possible).
        conn.execute(
            "UPDATE person_references SET person_id = ?2, updated_at = ?3 WHERE person_id = ?1",
            params![p, into, now],
        )?;
        conn.execute("DELETE FROM persons WHERE id = ?1", [p])?;
        change(conn, ChangeEntity::Person, p.0, ChangeOp::Delete, now)?;
    }
    // A rejection of `into` contradicts a user's assignment to it: the assignment
    // wins. Recognition's own results are not a user's assignment: a suggestion or an
    // auto-confirmed face that `into` is rejected for (its own, or one just moved or
    // rejected through a merged person) leaves the person, as in `reject_face`.
    conn.execute(
        "DELETE FROM face_rejections WHERE person_id = ?1 AND face_id IN
            (SELECT id FROM faces WHERE person_id = ?1
              AND (state = 'manual' OR (state = 'confirmed' AND auto_confirmed = 0)))",
        [into],
    )?;
    let dropped: Vec<i64> = conn
        .prepare_cached(
            "SELECT id FROM faces
              WHERE person_id = ?1
                AND (state = 'suggested' OR (state = 'confirmed' AND auto_confirmed = 1))
                AND id IN (SELECT face_id FROM face_rejections WHERE person_id = ?1)",
        )?
        .query_map([into], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for f in dropped {
        drop_cover(conn, into, FaceId(f), now)?;
        conn.execute(
            "UPDATE faces SET state = 'detected', person_id = NULL, score = NULL, cluster_id = NULL,
                    auto_confirmed = 0, indexed = 0, updated_at = ?2
              WHERE id = ?1",
            params![f, now],
        )?;
        change(conn, ChangeEntity::Face, f, ChangeOp::Update, now)?;
    }
    conn.execute(
        "UPDATE persons SET updated_at = ?2 WHERE id = ?1",
        params![into, now],
    )?;
    mark_dirty(conn, into)?;
    change(conn, ChangeEntity::Person, into.0, ChangeOp::Update, now)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    store::person_detail(conn, into)
}

fn check_link(link: &PersonLink) -> Result<(String, Option<String>)> {
    let ext = link.external_id.trim();
    if ext.is_empty() {
        return Err(Error::invalid("external_id", "must not be empty"));
    }
    if ext.len() > MAX_EXTERNAL_ID || ext.chars().any(char::is_control) {
        return Err(Error::invalid(
            "external_id",
            "too long or contains control characters",
        ));
    }
    if link.source != PersonLinkSource::Apple && link.device_id.is_none() {
        return Err(Error::invalid(
            "device_id",
            "required for contact and album links",
        ));
    }
    // A Photos person UUID is one library-wide identity (the Apple import resolves it
    // without a device); a device-scoped copy would escape that resolution.
    if link.source == PersonLinkSource::Apple && link.device_id.is_some() {
        return Err(Error::invalid(
            "device_id",
            "must be absent for apple links",
        ));
    }
    let label = match link.label.as_deref().map(str::trim) {
        Some(l) if l.chars().count() > MAX_NAME_CHARS || l.chars().any(char::is_control) => {
            return Err(Error::invalid(
                "label",
                "too long or contains control characters",
            ));
        }
        Some("") | None => None,
        Some(l) => Some(l.to_owned()),
    };
    Ok((ext.to_owned(), label))
}

fn device_exists(conn: &Connection, id: DeviceId) -> Result<bool> {
    Ok(conn
        .query_row("SELECT 1 FROM devices WHERE id = ?1", [id], |_| Ok(()))
        .optional()?
        .is_some())
}

/// `POST /people/{id}/links`: links an external identity (idempotent for the same
/// person; an identity linked to another person is a conflict).
pub fn add_link(
    conn: &Connection,
    id: PersonId,
    link: &PersonLink,
    now: Timestamp,
) -> Result<PersonDetail> {
    require_person(conn, id)?;
    let (ext, label) = check_link(link)?;
    if let Some(d) = link.device_id
        && !device_exists(conn, d)?
    {
        return Err(Error::NotFound("device"));
    }
    let existing: Option<(i64, PersonId)> = conn
        .query_row(
            "SELECT id, person_id FROM person_links
              WHERE source = ?1 AND external_id = ?2 AND ifnull(device_id, 0) = ifnull(?3, 0)",
            params![link.source, ext, link.device_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((_, owner)) if owner != id => {
            return Err(Error::Conflict(format!(
                "this {} is already linked to person {owner}",
                link.source
            )));
        }
        Some((row, _)) => {
            conn.execute(
                "UPDATE person_links SET label = ?2 WHERE id = ?1",
                params![row, label],
            )?;
        }
        None => {
            conn.execute(
                "INSERT INTO person_links (person_id, source, external_id, device_id, label, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![id, link.source, ext, link.device_id, label, now],
            )?;
        }
    }
    change(conn, ChangeEntity::Person, id.0, ChangeOp::Update, now)?;
    store::person_detail(conn, id)
}

/// `DELETE /people/{id}/links`: removes one link of the person.
pub fn remove_link(
    conn: &Connection,
    id: PersonId,
    source: PersonLinkSource,
    external_id: &str,
    device_id: Option<DeviceId>,
    now: Timestamp,
) -> Result<PersonDetail> {
    require_person(conn, id)?;
    let n = conn.execute(
        "DELETE FROM person_links WHERE person_id = ?1 AND source = ?2 AND external_id = ?3
            AND ifnull(device_id, 0) = ifnull(?4, 0)",
        params![id, source, external_id.trim(), device_id],
    )?;
    if n == 0 {
        return Err(Error::NotFound("link"));
    }
    change(conn, ChangeEntity::Person, id.0, ChangeOp::Update, now)?;
    store::person_detail(conn, id)
}

/// `POST /faces/{id}/confirm`.
pub fn confirm_face(
    conn: &Connection,
    id: FaceId,
    person: Option<PersonId>,
    vis: Visibility,
    now: Timestamp,
) -> Result<FaceInfo> {
    store::require_face_visible(conn, id, vis)?;
    let f = face_row(conn, id)?;
    let target = match (person, f.state, f.person) {
        (Some(p), _, _) => p,
        (None, FaceState::Suggested, Some(p)) => p,
        (None, FaceState::Confirmed | FaceState::Manual, Some(p)) => {
            let auto: bool = conn.query_row(
                "SELECT auto_confirmed FROM faces WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?;
            if !auto {
                return store::face(conn, id);
            }
            // Confirming an automatic decision makes it the user's (and a seed).
            p
        }
        _ => {
            return Err(Error::invalid(
                "person_id",
                "the face has no suggestion; name the person to confirm it as",
            ));
        }
    };
    require_person(conn, target)?;
    assign_to(conn, f, target, now)?;
    // The person's counts and automatic cover change with it.
    person_change_by_face(conn, target, id, now)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    store::face(conn, id)
}

/// `POST /faces/{id}/assign`.
pub fn assign_face(
    conn: &Connection,
    id: FaceId,
    person: PersonId,
    vis: Visibility,
    now: Timestamp,
) -> Result<FaceInfo> {
    store::require_face_visible(conn, id, vis)?;
    let f = face_row(conn, id)?;
    require_person(conn, person)?;
    assign_to(conn, f, person, now)?;
    person_change_by_face(conn, person, id, now)?;
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    store::face(conn, id)
}

/// `POST /faces/{id}/reject`.
pub fn reject_face(
    conn: &Connection,
    id: FaceId,
    vis: Visibility,
    now: Timestamp,
) -> Result<FaceInfo> {
    store::require_face_visible(conn, id, vis)?;
    let f = face_row(conn, id)?;
    match (f.state, f.person) {
        (FaceState::Suggested | FaceState::Confirmed, Some(p)) => {
            reject_pair(conn, id, p, now)?;
            drop_cover(conn, p, id, now)?;
            if f.state == FaceState::Confirmed {
                mark_dirty(conn, p)?;
            }
            conn.execute(
                "UPDATE faces SET state = 'detected', person_id = NULL, score = NULL, cluster_id = NULL,
                        auto_confirmed = 0, indexed = 0, updated_at = ?2
                  WHERE id = ?1",
                params![id, now],
            )?;
            person_change_by_face(conn, p, id, now)?;
            schedule_index(conn, now, INDEX_DELAY_MS)?;
        }
        (FaceState::Manual, Some(p)) => {
            reject_pair(conn, id, p, now)?;
            drop_cover(conn, p, id, now)?;
            mark_dirty(conn, p)?;
            conn.execute(
                "UPDATE faces SET person_id = NULL, score = NULL, updated_at = ?2 WHERE id = ?1",
                params![id, now],
            )?;
            person_change_by_face(conn, p, id, now)?;
            schedule_index(conn, now, INDEX_DELAY_MS)?;
        }
        (FaceState::Rejected, _) => return store::face(conn, id),
        _ => {
            conn.execute(
                "UPDATE faces SET state = 'rejected', person_id = NULL, score = NULL, cluster_id = NULL,
                        updated_at = ?2
                  WHERE id = ?1",
                params![id, now],
            )?;
        }
    }
    change(conn, ChangeEntity::Face, id.0, ChangeOp::Update, now)?;
    store::face(conn, id)
}

/// `DELETE /faces/{id}`.
pub fn delete_face(conn: &Connection, id: FaceId, vis: Visibility, now: Timestamp) -> Result<()> {
    store::require_face_visible(conn, id, vis)?;
    let f = face_row(conn, id)?;
    let covers: Vec<i64> = conn
        .prepare_cached("SELECT id FROM persons WHERE cover_face_id = ?1")?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    // Read before the row goes.
    let scope = changelog::face_scope(conn, id.0)?;
    conn.execute("DELETE FROM faces WHERE id = ?1", [id])?;
    if let Some(p) = f.person {
        if matches!(f.state, FaceState::Confirmed | FaceState::Manual) {
            mark_dirty(conn, p)?;
            schedule_index(conn, now, INDEX_DELAY_MS)?;
        }
        change_as(
            conn,
            ChangeEntity::Person,
            p.0,
            ChangeOp::Update,
            scope,
            now,
        )?;
    }
    for p in covers {
        change_as(conn, ChangeEntity::Person, p, ChangeOp::Update, scope, now)?;
    }
    change_as(conn, ChangeEntity::Face, id.0, ChangeOp::Delete, scope, now)
}

/// `POST /media/{id}/faces`: a box drawn by a user (in the item's current display
/// frame), optionally assigned. Its embedding is computed by the `faces` job, which is
/// scheduled at interactive priority.
pub fn create_manual_face(
    conn: &Connection,
    media: MediaId,
    bbox: &FaceBox,
    person: Option<PersonId>,
    vis: Visibility,
    now: Timestamp,
) -> Result<FaceInfo> {
    bbox.validate()
        .map_err(|e| Error::invalid("box", e.to_string()))?;
    // A hidden item does not exist unless `vis` sees it.
    let kind: MediaKind = conn
        .query_row(
            "SELECT kind FROM media WHERE id = ?1 AND (?2 OR hidden = 0)",
            params![media, vis.sees_hidden()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("media"))?;
    if kind != MediaKind::Photo {
        return Err(Error::invalid("id", "faces can only be added to photos"));
    }
    if let Some(p) = person {
        require_person(conn, p)?;
    }
    let b = crate::pipeline::clamp_box(bbox);
    conn.execute(
        "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'manual', 'manual', ?7, ?7)",
        params![media, f64::from(b.x), f64::from(b.y), f64::from(b.w), f64::from(b.h), person, now],
    )?;
    let id = FaceId(conn.last_insert_rowid());
    change(conn, ChangeEntity::Face, id.0, ChangeOp::Insert, now)?;
    change(conn, ChangeEntity::Media, media.0, ChangeOp::Update, now)?;
    if let Some(p) = person {
        mark_dirty(conn, p)?;
        person_change_by_face(conn, p, id, now)?;
    }
    let job = media_job::<FacesJob>(media).with_priority(priority::INTERACTIVE);
    jobs::enqueue(conn, &job, now)?;
    store::face(conn, id)
}

/// The faces `GET /faces/clusters` lists as members of `cluster`: unassigned detections
/// of visible media ([`store::MEDIA_VISIBLE`]).
fn cluster_members(conn: &Connection, cluster: FaceClusterId) -> Result<Vec<FaceRow>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT f.id, f.state, f.person_id FROM faces f
          WHERE f.cluster_id = ?1 AND f.state = 'detected' AND {}
          ORDER BY f.id",
        store::MEDIA_VISIBLE
    ))?;
    let members = stmt
        .query_map([cluster.0], |r| {
            Ok(FaceRow {
                id: r.get(0)?,
                state: r.get(1)?,
                person: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(members)
}

/// `POST /faces/clusters/{id}/assign`: every unassigned face of the cluster becomes a
/// confirmed face of `person`, except faces rejected for `person` earlier (skipped).
pub fn assign_cluster(
    conn: &Connection,
    cluster: FaceClusterId,
    person: PersonId,
    now: Timestamp,
) -> Result<AssignClusterResponse> {
    require_person(conn, person)?;
    let members = cluster_members(conn, cluster)?;
    if members.is_empty() {
        return Err(Error::NotFound("cluster"));
    }
    let mut rejected_stmt =
        conn.prepare_cached("SELECT 1 FROM face_rejections WHERE face_id = ?1 AND person_id = ?2")?;
    let (mut assigned, mut skipped) = (0u64, 0u64);
    for f in members {
        if rejected_stmt.exists(params![f.id, person])? {
            skipped += 1;
            continue;
        }
        assign_to(conn, f, person, now)?;
        assigned += 1;
    }
    if assigned > 0 {
        conn.execute(
            "UPDATE persons SET updated_at = ?2 WHERE id = ?1",
            params![person, now],
        )?;
        change(conn, ChangeEntity::Person, person.0, ChangeOp::Update, now)?;
        schedule_index(conn, now, INDEX_DELAY_MS)?;
    }
    Ok(AssignClusterResponse {
        person: store::person_summary(conn, person)?,
        assigned,
        skipped_rejected: skipped,
    })
}

/// `POST /faces/clusters/{id}/dismiss`: the cluster's unassigned faces leave clustering
/// (see the module docs).
pub fn dismiss_cluster(
    conn: &Connection,
    cluster: FaceClusterId,
    now: Timestamp,
) -> Result<ClusterDismissResponse> {
    let members = cluster_members(conn, cluster)?;
    if members.is_empty() {
        return Err(Error::NotFound("cluster"));
    }
    let mut stmt = conn.prepare_cached(
        "UPDATE faces SET dismissed_cluster = ?2, cluster_id = NULL, updated_at = ?3
          WHERE id = ?1 AND state = 'detected' AND cluster_id = ?2",
    )?;
    let mut n = 0u64;
    for f in &members {
        if stmt.execute(params![f.id, cluster.0, now])? == 1 {
            change(conn, ChangeEntity::Face, f.id.0, ChangeOp::Update, now)?;
            n += 1;
        }
    }
    Ok(ClusterDismissResponse {
        cluster_id: cluster,
        faces: n,
    })
}

/// `POST /faces/clusters/{id}/restore`: undoes [`dismiss_cluster`]. Faces still
/// unassigned get the label back; faces a user or recognition assigned meanwhile only
/// lose the mark.
pub fn restore_cluster(
    conn: &Connection,
    cluster: FaceClusterId,
    now: Timestamp,
) -> Result<ClusterDismissResponse> {
    // As for the members (`cluster_members`): faces of trashed or hidden media stay out.
    let ids: Vec<(FaceId, FaceState)> = conn
        .prepare_cached(&format!(
            "SELECT f.id, f.state FROM faces f WHERE f.dismissed_cluster = ?1 AND {} \
             ORDER BY f.id",
            store::MEDIA_VISIBLE
        ))?
        .query_map([cluster.0], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if ids.is_empty() {
        return Err(Error::NotFound("dismissed cluster"));
    }
    let mut n = 0u64;
    for (id, state) in ids {
        if state == FaceState::Detected {
            conn.execute(
                "UPDATE faces SET cluster_id = dismissed_cluster, dismissed_cluster = NULL, updated_at = ?2
                  WHERE id = ?1",
                params![id, now],
            )?;
            change(conn, ChangeEntity::Face, id.0, ChangeOp::Update, now)?;
            n += 1;
        } else {
            conn.execute(
                "UPDATE faces SET dismissed_cluster = NULL WHERE id = ?1",
                [id],
            )?;
        }
    }
    // The restored labels are pinned by the next pass (the faces are not new to
    // clustering); it re-checks cluster sizes.
    schedule_index(conn, now, INDEX_DELAY_MS)?;
    Ok(ClusterDismissResponse {
        cluster_id: cluster,
        faces: n,
    })
}
