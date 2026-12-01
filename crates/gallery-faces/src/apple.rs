//! `gallery apple-people import` (EXPERIMENTAL, DESIGN.md §11.3 "People" 3): maps the
//! person names and face regions exported from a macOS Photos library by the project's
//! own tool `ios/tools/ApplePeopleExport` onto this library. See `docs/APPLE-PEOPLE.md`.
//!
//! Apple offers no public iOS API for the Photos "People" data; the export reads an
//! undocumented database on a Mac. Nothing here has been verified against a real
//! Photos library — only against synthetic exports.
//!
//! **Input** ([`Export`], format `gallery-apple-people/v0-experimental`):
//! `persons[{uuid, name, faces[{asset_uuid, cloud_guid?, original_filename?,
//! center_x?, center_y?, size?}]}]`.
//!
//! **Asset matching** ([`AssetIndex`]), against photos not in the trash, in this order
//! (the first key that names exactly one media item wins; a key naming several items is
//! reported as ambiguous):
//!
//! 1. `cloud_guid` = an `asset_links.cloud_id` (the `PHCloudIdentifier` string a phone
//!    reported), each side compared whole and with its part before the first `:`;
//! 2. `asset_uuid` ↔ an `asset_links.local_id` (`PHAsset.localIdentifier`,
//!    `<uuid>/L0/001`), each side compared whole and with its part before the first `/`;
//! 3. only with `--match-filename`: `original_filename` = `media.file_name`
//!    (case-insensitive) when exactly one photo has that name.
//!
//! The relation between the Mac's `ZCLOUDASSETGUID` / `ZUUID` and the identifiers a
//! phone reports is unverified (local identifiers differ between devices), so keys 1–2
//! may match nothing on a real library; the report lists every unmatched asset.
//!
//! **Faces**: the box is derived from the face centre and size (assumed: normalised to
//! the displayed image, origin bottom-left unless `y_origin_top`, `size` relative to the
//! longest edge — all unverified). Each box first **snaps** to an existing face it
//! plausibly matches: an unreviewed detection (or an automatic decision) becomes a
//! confirmed face of the person with source `apple` (it keeps its detector box,
//! landmarks and embedding; a manual or Shotwell row keeps its source). Only when
//! nothing overlaps is a new `confirmed` face with source `apple` inserted, and the
//! `faces` job is enqueued to embed it through the normal pipeline (so it acts as a
//! recognition seed). User decisions win: a face
//! confirmed for someone else, rejected for this person, or rejected as "not a face"
//! is left alone and reported. The snap rate in the report is the practical check of
//! the coordinate assumptions.
//!
//! **People**: an `apple` person link (`external_id` = the Photos person uuid) names the
//! person; else exactly one person with the same name (folded) is linked; else a person
//! is created and linked. Several people with that name: skipped and reported.
//!
//! Re-running is idempotent (snapped and inserted faces are then confirmed faces of the
//! person and answer "unchanged"). Each person is one write transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use gallery_db::Db;
use gallery_db::changelog::{media_scope, record_change};
use gallery_db::jobs::{self, priority};
use gallery_types::api::people::{CreatePersonRequest, PersonLink, PersonLinkSource};
use gallery_types::{
    ChangeEntity, ChangeOp, FaceBox, FaceId, FaceState, MediaId, PersonId, Timestamp, Visibility,
};

use crate::error::{Error, Result};
use crate::geometry::{iou, plausibly_same};
use crate::jobs::{FacesJob, media_job};
use crate::ops;

/// The `format` value of the export this importer understands.
pub const FORMAT: &str = "gallery-apple-people/v0-experimental";
/// Largest export accepted (bytes).
pub const MAX_EXPORT_BYTES: usize = 256 << 20;

/// The export document (`ExportDocument` in `ApplePeopleExportCore/Exporter.swift`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Export {
    /// Format tag ([`FORMAT`]).
    pub format: String,
    /// Columns the exporter found (informational).
    #[serde(default)]
    pub schema: BTreeMap<String, Vec<String>>,
    /// Named people.
    pub persons: Vec<ExportPerson>,
}

/// A named person of the export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportPerson {
    /// `ZPERSON.ZPERSONUUID`.
    pub uuid: String,
    /// Full or display name.
    pub name: String,
    /// Faces of the person.
    #[serde(default)]
    pub faces: Vec<ExportFace>,
}

/// One face of a person.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportFace {
    /// `ZASSET.ZUUID` (the Mac's local identifier prefix).
    pub asset_uuid: String,
    /// `ZASSET.ZCLOUDASSETGUID`.
    #[serde(default)]
    pub cloud_guid: Option<String>,
    /// `ZADDITIONALASSETATTRIBUTES.ZORIGINALFILENAME`.
    #[serde(default)]
    pub original_filename: Option<String>,
    /// Normalised face centre, x.
    #[serde(default)]
    pub center_x: Option<f64>,
    /// Normalised face centre, y.
    #[serde(default)]
    pub center_y: Option<f64>,
    /// Normalised face size.
    #[serde(default)]
    pub size: Option<f64>,
}

/// Parses and checks an export.
pub fn parse(bytes: &[u8]) -> Result<Export> {
    if bytes.len() > MAX_EXPORT_BYTES {
        return Err(Error::invalid("export", "larger than 256 MiB"));
    }
    let doc: Export = serde_json::from_slice(bytes)
        .map_err(|e| Error::invalid("export", format!("not an export document: {e}")))?;
    if doc.format != FORMAT {
        return Err(Error::invalid(
            "format",
            format!("expected {FORMAT:?}, found {:?}", doc.format),
        ));
    }
    Ok(doc)
}

/// Import options.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    /// Report only; write nothing.
    pub dry_run: bool,
    /// Also match assets by a unique original file name.
    pub match_filename: bool,
    /// The export's `center_y` counts from the top (default: from the bottom).
    pub y_origin_top: bool,
}

/// Which key matched an asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKey {
    /// `cloud_guid` ↔ `asset_links.cloud_id`.
    CloudId,
    /// `asset_uuid` ↔ `asset_links.local_id`.
    LocalId,
    /// `original_filename` ↔ `media.file_name`.
    FileName,
}

/// A photo the index knows: id, display width and height.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Photo {
    id: MediaId,
    aspect: Option<(f64, f64)>,
}

/// Lookup tables over `asset_links` and `media` (photos not in the trash).
#[derive(Debug, Default)]
pub struct AssetIndex {
    by_cloud: HashMap<String, BTreeSet<MediaId>>,
    by_local: HashMap<String, BTreeSet<MediaId>>,
    by_name: HashMap<String, BTreeSet<MediaId>>,
    photos: HashMap<MediaId, Photo>,
}

/// How one exported asset resolved.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Resolved {
    One(MediaId, MatchKey),
    Ambiguous(MatchKey),
    None,
}

impl AssetIndex {
    /// Loads the tables.
    pub fn load(conn: &Connection) -> Result<AssetIndex> {
        let mut ix = AssetIndex::default();
        let mut stmt = conn.prepare(&format!(
            "SELECT id, width, height, {orientation}, file_name FROM media m
              WHERE kind = 'photo' AND trashed_at IS NULL",
            orientation = crate::pipeline::ORIENTATION_SQL
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let id: MediaId = r.get(0)?;
            let (w, h, o): (Option<i64>, Option<i64>, Option<i64>) =
                (r.get(1)?, r.get(2)?, r.get(3)?);
            let aspect = match (w, h) {
                (Some(w), Some(h)) if w > 0 && h > 0 => {
                    let (w, h) = (w as f64, h as f64);
                    Some(if o.is_some_and(|o| (5..=8).contains(&o)) {
                        (h, w)
                    } else {
                        (w, h)
                    })
                }
                _ => None,
            };
            ix.photos.insert(id, Photo { id, aspect });
            let name: String = r.get(4)?;
            ix.by_name
                .entry(name.to_lowercase())
                .or_default()
                .insert(id);
        }
        let mut stmt = conn.prepare("SELECT local_id, cloud_id, media_id FROM asset_links")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (local, cloud, media): (String, Option<String>, MediaId) =
                (r.get(0)?, r.get(1)?, r.get(2)?);
            if !ix.photos.contains_key(&media) {
                continue;
            }
            for key in prefix_keys(&local, '/') {
                ix.by_local.entry(key).or_default().insert(media);
            }
            if let Some(c) = cloud {
                for key in prefix_keys(&c, ':') {
                    ix.by_cloud.entry(key).or_default().insert(media);
                }
            }
        }
        Ok(ix)
    }

    fn resolve<'a>(&'a self, f: &ExportFace, o: &Options) -> Resolved {
        let mut tried: Vec<(MatchKey, Option<&'a BTreeSet<MediaId>>)> = Vec::new();
        // The exported value whole, else its prefix (both sides are indexed by both).
        let lookup = |map: &'a HashMap<String, BTreeSet<MediaId>>, v: &str, sep: char| {
            map.get(v)
                .or_else(|| v.split_once(sep).and_then(|(head, _)| map.get(head)))
        };
        if let Some(c) = f.cloud_guid.as_deref().filter(|c| !c.is_empty()) {
            tried.push((MatchKey::CloudId, lookup(&self.by_cloud, c, ':')));
        }
        if !f.asset_uuid.is_empty() {
            tried.push((
                MatchKey::LocalId,
                lookup(&self.by_local, &f.asset_uuid, '/'),
            ));
        }
        if o.match_filename
            && let Some(n) = f.original_filename.as_deref().filter(|n| !n.is_empty())
        {
            tried.push((MatchKey::FileName, self.by_name.get(&n.to_lowercase())));
        }
        let mut ambiguous = None;
        for (key, set) in tried {
            match set {
                Some(s) if s.len() == 1 => {
                    if let Some(m) = s.iter().next() {
                        return Resolved::One(*m, key);
                    }
                }
                Some(s) if s.len() > 1 => ambiguous = ambiguous.or(Some(key)),
                _ => {}
            }
        }
        match ambiguous {
            Some(k) => Resolved::Ambiguous(k),
            None => Resolved::None,
        }
    }
}

/// `s` and its part before the first `sep` (when there is one).
fn prefix_keys(s: &str, sep: char) -> Vec<String> {
    let mut keys = vec![s.to_owned()];
    if let Some((head, _)) = s.split_once(sep)
        && !head.is_empty()
    {
        keys.push(head.to_owned());
    }
    keys
}

/// The face box for an exported centre and size on a photo of display size
/// `aspect` (see the module docs for the assumptions). `None` without coordinates.
pub fn face_box(f: &ExportFace, aspect: Option<(f64, f64)>, y_origin_top: bool) -> Option<FaceBox> {
    let (cx, cy, s) = (f.center_x?, f.center_y?, f.size?);
    if ![cx, cy, s].iter().all(|v| v.is_finite()) || s <= 0.0 || s > 1.0 {
        return None;
    }
    if !(0.0..=1.0).contains(&cx) || !(0.0..=1.0).contains(&cy) {
        return None;
    }
    let (w, h) = match aspect {
        Some((w, h)) => {
            let long = w.max(h);
            (s * long / w, s * long / h)
        }
        None => (s, s),
    };
    let cy = if y_origin_top { cy } else { 1.0 - cy };
    let b = FaceBox {
        x: (cx - w / 2.0) as f32,
        y: (cy - h / 2.0) as f32,
        w: w as f32,
        h: h as f32,
    };
    Some(crate::pipeline::clamp_box(&b))
}

/// Why a face was left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Skip {
    /// No coordinates (or out of range).
    NoBox,
    /// The overlapping face is confirmed for another person by a user or an importer.
    OtherPerson,
    /// The overlapping face was rejected for this person earlier.
    RejectedForPerson,
    /// The overlapping face was rejected as "not a face".
    NotAFace,
    /// Another face of this person in the export covers the same region.
    Duplicate,
}

/// An exported asset that matched no photo (or several).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnmatchedAsset {
    /// `asset_uuid`.
    pub asset_uuid: String,
    /// `cloud_guid`.
    pub cloud_guid: Option<String>,
    /// `original_filename`.
    pub original_filename: Option<String>,
    /// Several photos matched this key (else none matched).
    pub ambiguous: Option<MatchKey>,
}

/// What happened to one exported person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PersonOutcome {
    /// Already linked by an `apple` person link.
    Linked,
    /// Linked to the one existing person of that name.
    LinkedByName,
    /// Created (dry run: would be created).
    Created,
    /// Several people have that name: skipped.
    AmbiguousName,
    /// The name or uuid is invalid: skipped.
    Invalid,
}

/// Per-person report line.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PersonReport {
    /// Photos person uuid.
    pub uuid: String,
    /// Name.
    pub name: String,
    /// Server person (absent when skipped or not created in a dry run).
    pub person_id: Option<PersonId>,
    /// Outcome.
    pub outcome: PersonOutcome,
    /// Faces confirmed by snapping to an existing face.
    pub snapped: usize,
    /// Faces inserted (no existing face overlapped).
    pub inserted: usize,
    /// Faces already confirmed for this person.
    pub unchanged: usize,
    /// Faces left alone, by reason.
    pub skipped: BTreeMap<Skip, usize>,
}

/// The import report.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Report {
    /// Nothing was written.
    pub dry_run: bool,
    /// People.
    pub persons: Vec<PersonReport>,
    /// Faces in the export.
    pub faces: usize,
    /// Faces whose asset matched one photo, by key.
    pub matched_by: BTreeMap<MatchKey, usize>,
    /// Assets that matched no photo or several (each listed once).
    pub unmatched: Vec<UnmatchedAsset>,
}

impl Report {
    /// Sum of a per-person count.
    pub fn total(&self, f: impl Fn(&PersonReport) -> usize) -> usize {
        self.persons.iter().map(f).sum()
    }
}

/// An existing face row of a photo.
#[derive(Debug, Clone, Copy)]
struct Existing {
    id: FaceId,
    bbox: FaceBox,
    state: FaceState,
    person: Option<PersonId>,
    auto: bool,
}

fn existing_faces(conn: &Connection, media: MediaId) -> Result<Vec<Existing>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, box_x, box_y, box_w, box_h, state, person_id, auto_confirmed
           FROM faces WHERE media_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([media], |r| {
            Ok(Existing {
                id: r.get(0)?,
                bbox: FaceBox {
                    x: r.get::<_, f64>(1)? as f32,
                    y: r.get::<_, f64>(2)? as f32,
                    w: r.get::<_, f64>(3)? as f32,
                    h: r.get::<_, f64>(4)? as f32,
                },
                state: r.get(5)?,
                person: r.get(6)?,
                auto: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// What to do with one face.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    Snap(FaceId),
    Insert(MediaId, FaceBox),
    Unchanged,
    Skip(Skip),
}

fn rejected_for(conn: &Connection, face: FaceId, person: Option<PersonId>) -> Result<bool> {
    let Some(p) = person else { return Ok(false) };
    Ok(conn
        .prepare_cached("SELECT 1 FROM face_rejections WHERE face_id = ?1 AND person_id = ?2")?
        .exists(params![face, p])?)
}

/// Decides the actions for one person's faces (no writes).
fn plan_faces(
    conn: &Connection,
    ix: &AssetIndex,
    p: &ExportPerson,
    person: Option<PersonId>,
    o: &Options,
    report: &mut Report,
    seen_unmatched: &mut BTreeSet<String>,
) -> Result<Vec<Action>> {
    let mut actions = Vec::new();
    let mut used: BTreeSet<FaceId> = BTreeSet::new();
    let mut planned: BTreeMap<MediaId, Vec<FaceBox>> = BTreeMap::new();
    for f in &p.faces {
        report.faces += 1;
        let (media, key) = match ix.resolve(f, o) {
            Resolved::One(m, k) => (m, k),
            other => {
                if seen_unmatched.insert(f.asset_uuid.clone()) {
                    report.unmatched.push(UnmatchedAsset {
                        asset_uuid: f.asset_uuid.clone(),
                        cloud_guid: f.cloud_guid.clone(),
                        original_filename: f.original_filename.clone(),
                        ambiguous: match other {
                            Resolved::Ambiguous(k) => Some(k),
                            _ => None,
                        },
                    });
                }
                continue;
            }
        };
        *report.matched_by.entry(key).or_default() += 1;
        let aspect = ix.photos.get(&media).and_then(|ph| ph.aspect);
        let Some(bbox) = face_box(f, aspect, o.y_origin_top) else {
            actions.push(Action::Skip(Skip::NoBox));
            continue;
        };
        if planned
            .get(&media)
            .is_some_and(|bs| bs.iter().any(|b| plausibly_same(&bbox, b)))
        {
            actions.push(Action::Skip(Skip::Duplicate));
            continue;
        }
        let rows = existing_faces(conn, media)?;
        let best = rows
            .iter()
            .filter(|r| plausibly_same(&bbox, &r.bbox))
            .max_by(|a, b| iou(&bbox, &a.bbox).total_cmp(&iou(&bbox, &b.bbox)));
        let action = match best {
            None => Action::Insert(media, bbox),
            Some(r) if used.contains(&r.id) => Action::Skip(Skip::Duplicate),
            Some(r) => {
                let decided = matches!(r.state, FaceState::Confirmed | FaceState::Manual);
                // An automatic decision is snapped (made explicit), even for this person.
                if decided && !r.auto && person.is_some() && r.person == person {
                    Action::Unchanged
                } else if r.state == FaceState::Rejected {
                    Action::Skip(Skip::NotAFace)
                } else if rejected_for(conn, r.id, person)? {
                    Action::Skip(Skip::RejectedForPerson)
                } else if decided && r.person.is_some() && !r.auto {
                    Action::Skip(Skip::OtherPerson)
                } else {
                    Action::Snap(r.id)
                }
            }
        };
        if let Action::Snap(id) = action {
            used.insert(id);
        }
        if matches!(
            action,
            Action::Snap(_) | Action::Insert(..) | Action::Unchanged
        ) {
            planned.entry(media).or_default().push(bbox);
        }
        actions.push(action);
    }
    Ok(actions)
}

/// The person for an export person: `(id, outcome)`; `id` is `None` when it would be
/// created (dry run) or the person is skipped.
fn resolve_person(
    conn: &Connection,
    p: &ExportPerson,
) -> Result<(Option<PersonId>, PersonOutcome)> {
    let uuid = p.uuid.trim();
    if uuid.is_empty() || uuid.len() > ops::MAX_EXTERNAL_ID || uuid.chars().any(char::is_control) {
        return Ok((None, PersonOutcome::Invalid));
    }
    let Ok(name) = ops::person_name(&p.name) else {
        return Ok((None, PersonOutcome::Invalid));
    };
    let linked: Option<PersonId> = conn
        .query_row(
            "SELECT person_id FROM person_links
              WHERE source = 'apple' AND external_id = ?1 AND device_id IS NULL",
            [uuid],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = linked {
        return Ok((Some(id), PersonOutcome::Linked));
    }
    let same: Vec<PersonId> = conn
        .prepare_cached("SELECT id FROM persons WHERE name_key = ?1 ORDER BY id LIMIT 2")?
        .query_map([gallery_types::tags::name_key(&name)], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(match same.as_slice() {
        [one] => (Some(*one), PersonOutcome::LinkedByName),
        [] => (None, PersonOutcome::Created),
        _ => (None, PersonOutcome::AmbiguousName),
    })
}

fn apple_link(uuid: &str, name: &str) -> PersonLink {
    PersonLink {
        source: PersonLinkSource::Apple,
        external_id: uuid.trim().to_owned(),
        device_id: None,
        label: Some(name.trim().to_owned()),
    }
}

/// Applies one person in the caller's write transaction.
fn apply_person(
    conn: &Connection,
    ix: &AssetIndex,
    p: &ExportPerson,
    o: &Options,
    report: &mut Report,
    seen_unmatched: &mut BTreeSet<String>,
    now: Timestamp,
) -> Result<PersonReport> {
    let (mut person, outcome) = resolve_person(conn, p)?;
    let mut line = PersonReport {
        uuid: p.uuid.clone(),
        name: p.name.clone(),
        person_id: person,
        outcome,
        snapped: 0,
        inserted: 0,
        unchanged: 0,
        skipped: BTreeMap::new(),
    };
    if matches!(
        outcome,
        PersonOutcome::AmbiguousName | PersonOutcome::Invalid
    ) {
        return Ok(line);
    }
    {
        match outcome {
            PersonOutcome::Created => {
                let d = ops::create_person(
                    conn,
                    &CreatePersonRequest {
                        name: p.name.clone(),
                        cluster_id: None,
                        faces: vec![],
                    },
                    Visibility::All,
                    now,
                )?;
                person = Some(d.summary.id);
                ops::add_link(conn, d.summary.id, &apple_link(&p.uuid, &p.name), now)?;
            }
            PersonOutcome::LinkedByName => {
                if let Some(id) = person {
                    ops::add_link(conn, id, &apple_link(&p.uuid, &p.name), now)?;
                }
            }
            _ => {}
        }
        line.person_id = person;
    }
    let actions = plan_faces(conn, ix, p, person, o, report, seen_unmatched)?;
    let mut scan: BTreeSet<MediaId> = BTreeSet::new();
    for a in actions {
        match a {
            Action::Snap(face) => {
                if let Some(pid) = person {
                    ops::assign_face(conn, face, pid, Visibility::All, now)?;
                    // Detector output becomes an imported decision; a manual or
                    // Shotwell row keeps its origin.
                    conn.execute(
                        "UPDATE faces SET source = 'apple' WHERE id = ?1 AND source = 'detector'",
                        [face],
                    )?;
                }
                line.snapped += 1;
            }
            Action::Insert(media, bbox) => {
                if let Some(pid) = person {
                    insert_face(conn, media, &bbox, pid, now)?;
                    scan.insert(media);
                }
                line.inserted += 1;
            }
            Action::Unchanged => line.unchanged += 1,
            Action::Skip(why) => *line.skipped.entry(why).or_default() += 1,
        }
    }
    for m in scan {
        jobs::enqueue(
            conn,
            &media_job::<FacesJob>(m).with_priority(priority::NORMAL),
            now,
        )?;
    }
    Ok(line)
}

/// A confirmed face with source `apple` (embedded by the next `faces` job).
fn insert_face(
    conn: &Connection,
    media: MediaId,
    bbox: &FaceBox,
    person: PersonId,
    now: Timestamp,
) -> Result<()> {
    let b = crate::pipeline::clamp_box(bbox);
    conn.execute(
        "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'confirmed', 'apple', ?7, ?7)",
        params![media, f64::from(b.x), f64::from(b.y), f64::from(b.w), f64::from(b.h), person, now],
    )?;
    let id = conn.last_insert_rowid();
    // Everything here follows from a face on `media`.
    let scope = media_scope(conn, media.0)?;
    record_change(conn, ChangeEntity::Face, id, ChangeOp::Insert, scope, now)?;
    record_change(
        conn,
        ChangeEntity::Media,
        media.0,
        ChangeOp::Update,
        scope,
        now,
    )?;
    record_change(
        conn,
        ChangeEntity::Person,
        person.0,
        ChangeOp::Update,
        scope,
        now,
    )?;
    ops::mark_dirty(conn, person)?;
    ops::schedule_index(conn, now, 5_000)?;
    Ok(())
}

/// Runs the import (see the module docs): one read transaction for the asset index,
/// then one write transaction per person. A dry run performs the same writes for all
/// people in one transaction inside a savepoint that is rolled back, so its report
/// includes the effects people have on each other, and nothing is committed.
pub async fn import(db: &Db, export: Export, o: Options, now: Timestamp) -> Result<Report> {
    let ix = std::sync::Arc::new(db.read(|c| AssetIndex::load(c)).await?);
    let mut report = Report {
        dry_run: o.dry_run,
        ..Report::default()
    };
    if o.dry_run {
        let mut r = db
            .write(move |c| -> Result<Report> {
                c.execute_batch("SAVEPOINT apple_dry_run")?;
                let mut seen = BTreeSet::new();
                let result = (|| -> Result<Report> {
                    let mut part = Report::default();
                    for p in &export.persons {
                        let line = apply_person(c, &ix, p, &o, &mut part, &mut seen, now)?;
                        part.persons.push(line);
                    }
                    Ok(part)
                })();
                c.execute_batch("ROLLBACK TO apple_dry_run; RELEASE apple_dry_run")?;
                result
            })
            .await?;
        for line in &mut r.persons {
            if line.outcome == PersonOutcome::Created {
                line.person_id = None;
            }
        }
        r.dry_run = true;
        return Ok(r);
    }
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for p in export.persons {
        let ix = ix.clone();
        let mut part = Report::default();
        let mut s = std::mem::take(&mut seen);
        let run = move |c: &Connection| -> Result<(PersonReport, Report, BTreeSet<String>)> {
            let line = apply_person(c, &ix, &p, &o, &mut part, &mut s, now)?;
            Ok((line, part, s))
        };
        let r = db.write(move |c| run(c)).await;
        db.notify_jobs();
        let (line, part, s) = r?;
        seen = s;
        report.faces += part.faces;
        for (k, n) in part.matched_by {
            *report.matched_by.entry(k).or_default() += n;
        }
        report.unmatched.extend(part.unmatched);
        report.persons.push(line);
    }
    Ok(report)
}
