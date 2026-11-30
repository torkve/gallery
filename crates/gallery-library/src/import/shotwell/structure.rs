//! Phase 1: import rolls, events (without their cover), the tag tree and persons.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use gallery_types::api::tags::UpdateTagRequest;
use gallery_types::tags::name_key;
use gallery_types::{ChangeEntity, ChangeOp, EventId, ImportRollId, PersonId, TagId};
use shotwell_import::{Event, Face, ShotwellTime, TagNode, TagNodeId};

use super::merge::{self, Fields, three_way};
use super::session::{Mapped, Session, chunked, find, instant_or, record, sanitize, time_key};
use super::{ImportError, Progress, import_ids, reader_unmapped};

pub(crate) fn run(
    s: &mut Session<'_>,
    conn: &mut Connection,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), ImportError> {
    let ids: Vec<i64> = import_ids(&s.p.library).into_iter().collect();
    chunked(s, conn, &ids, "import rolls", progress, roll)?;

    let c = &s.p.reader_report.counts;
    s.report.counts.events.read = c.events.rows;
    s.report.counts.events.unmapped = reader_unmapped(c.events);
    let events: Vec<&Event> = s.p.library.events.iter().collect();
    chunked(s, conn, &events, "events", progress, |s, tx, e| {
        event(s, tx, e)
    })?;

    s.report.counts.tags.read = c.tags.rows;
    // Rows the reader dropped or could not place in the tree (empty names).
    let placed = s.p.library.tags.iter().filter(|r| r.node.is_some()).count();
    s.report.counts.tags.unmapped = c.tags.rows.saturating_sub(placed);
    let nodes: Vec<TagNodeId> = s.p.library.tag_tree.nodes.iter().map(|n| n.id).collect();
    chunked(s, conn, &nodes, "tags", progress, |s, tx, n| {
        resolve_node(s, tx, *n).map(|_| ())
    })?;

    s.report.counts.persons.read = c.faces.rows;
    s.report.counts.persons.unmapped = reader_unmapped(c.faces);
    let faces: Vec<&Face> = s.p.library.faces.iter().collect();
    if !s.faces_enabled && !faces.is_empty() {
        s.report.counts.persons.skipped += faces.len();
        s.skipped(
            "FaceTable",
            None,
            "the gallery database has no persons/faces tables; people not imported",
        );
        return Ok(());
    }
    chunked(s, conn, &faces, "persons", progress, |s, tx, f| {
        person(s, tx, f)
    })
}

fn roll(s: &mut Session<'_>, tx: &Transaction<'_>, import_id: &i64) -> Result<(), ImportError> {
    let import_id = *import_id;
    s.report.counts.import_rolls.read += 1;
    let existing: Option<ImportRollId> = tx
        .prepare_cached(
            "SELECT id FROM import_rolls WHERE source = 'shotwell' AND shotwell_id = ?1 \
             ORDER BY id LIMIT 1",
        )?
        .query_row([import_id], |r| r.get(0))
        .optional()?;
    let id = match existing {
        Some(id) => {
            s.report.counts.import_rolls.unchanged += 1;
            id
        }
        None => {
            let started = instant_or(Some(ShotwellTime(import_id)), s.now);
            tx.prepare_cached(
                "INSERT INTO import_rolls (started_at, source, shotwell_id) \
                 VALUES (?1, 'shotwell', ?2)",
            )?
            .execute(params![started, import_id])?;
            let id = ImportRollId(tx.last_insert_rowid());
            record(tx, ChangeEntity::ImportRoll, id.0, ChangeOp::Insert, s.now)?;
            s.report.counts.import_rolls.inserted += 1;
            id
        }
    };
    s.rolls.insert(import_id, id);
    Ok(())
}

fn obj(v: Value) -> Fields {
    match v {
        Value::Object(m) => m,
        _ => Fields::new(),
    }
}

fn event(s: &mut Session<'_>, tx: &Transaction<'_>, e: &Event) -> Result<(), ImportError> {
    const T: &str = "EventTable";
    let row = Some(e.id.0);
    let (name, name_lossy) = sanitize(e.name.as_deref(), crate::events::MAX_NAME_CHARS, false);
    let (comment, comment_lossy) =
        sanitize(e.comment.as_deref(), crate::events::MAX_COMMENT_CHARS, true);
    if name_lossy || comment_lossy {
        s.lossy(
            T,
            row,
            "control characters removed or text truncated in name/comment",
        );
    }
    let new = obj(json!({"name": name, "comment": comment}));
    let key = time_key(e.time_created);
    let gid = match find(tx, T, e.id.0, &key, "events")? {
        Mapped::Existing(m) => {
            let id = EventId(m.entity_id);
            let cur: (Option<String>, Option<String>) = tx.query_row(
                "SELECT name, comment FROM events WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let cur = obj(json!({"name": cur.0, "comment": cur.1}));
            let mg = three_way(&new, &m.fingerprint, &cur);
            s.kept(T, row, &mg.kept);
            if mg.apply.is_empty() {
                s.report.counts.events.unchanged += 1;
                s.events_unchanged.insert(e.id);
            } else {
                for k in &mg.apply {
                    let v = new.get(k).and_then(Value::as_str);
                    match k.as_str() {
                        "name" => {
                            tx.execute("UPDATE events SET name = ?2 WHERE id = ?1", params![id, v])?
                        }
                        _ => tx.execute(
                            "UPDATE events SET comment = ?2 WHERE id = ?1",
                            params![id, v],
                        )?,
                    };
                }
                tx.execute(
                    "UPDATE events SET updated_at = ?2 WHERE id = ?1",
                    params![id, s.now],
                )?;
                record(tx, ChangeEntity::Event, id.0, ChangeOp::Update, s.now)?;
                s.report.counts.events.updated += 1;
            }
            merge::store(tx, T, e.id.0, &key, id.0, &mg.fingerprint, s.now)?;
            Some(id)
        }
        Mapped::Deleted(_) => {
            s.report.counts.events.deleted_on_server += 1;
            None
        }
        Mapped::New { reused } => {
            s.reused(T, e.id.0, &reused, &key);
            let created = instant_or(e.time_created, s.now);
            tx.prepare_cached(
                "INSERT INTO events (name, comment, auto, created_at, updated_at, shotwell_id) \
                 VALUES (?1, ?2, 0, ?3, ?4, ?5)",
            )?
            .execute(params![name, comment, created, s.now, e.id.0])?;
            let id = EventId(tx.last_insert_rowid());
            record(tx, ChangeEntity::Event, id.0, ChangeOp::Insert, s.now)?;
            let mut fp = new.clone();
            fp.insert("primary".into(), Value::Null);
            merge::store(tx, T, e.id.0, &key, id.0, &fp, s.now)?;
            s.report.counts.events.inserted += 1;
            Some(id)
        }
    };
    s.events.insert(e.id, gid);
    Ok(())
}

/// Tag name as stored in the gallery: no `/` (replaced by `∕`), no control characters,
/// at most [`gallery_types::tags::MAX_NAME_CHARS`] characters.
pub(crate) fn tag_name(raw: &str) -> (String, bool) {
    let replaced: String = raw
        .chars()
        .map(|c| if c == '/' { '∕' } else { c })
        .collect();
    let (clean, lossy) = sanitize(Some(&replaced), gallery_types::tags::MAX_NAME_CHARS, false);
    let clean: String = unicode_normalization::UnicodeNormalization::nfc(
        clean.unwrap_or_else(|| "(unnamed)".to_owned()).as_str(),
    )
    .collect();
    let changed = lossy || replaced != raw || clean.trim() != raw.trim();
    (clean, changed)
}

fn find_child(
    tx: &Connection,
    parent: Option<TagId>,
    name: &str,
) -> rusqlite::Result<Option<TagId>> {
    tx.prepare_cached(
        "SELECT id FROM tags WHERE ifnull(parent_id, 0) = ifnull(?1, 0) AND name_key = ?2",
    )?
    .query_row(params![parent, name_key(name)], |r| r.get(0))
    .optional()
}

fn row_key(s: &Session<'_>, tag: shotwell_import::TagId) -> String {
    let t =
        s.p.library
            .tags
            .iter()
            .find(|r| r.id == tag)
            .and_then(|r| r.time_created);
    time_key(t)
}

fn insert_tag(
    s: &Session<'_>,
    tx: &Connection,
    parent: Option<TagId>,
    name: &str,
    node: &TagNode,
) -> Result<TagId, ImportError> {
    let created = instant_or(node.time_created, s.now);
    tx.prepare_cached(
        "INSERT INTO tags (parent_id, name, name_key, created_at, shotwell_id) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?
    .execute(params![
        parent,
        name,
        name_key(name),
        created,
        node.rows.first().map(|r| r.0)
    ])?;
    let id = TagId(tx.last_insert_rowid());
    record(tx, ChangeEntity::Tag, id.0, ChangeOp::Insert, s.now)?;
    Ok(id)
}

/// Resolves (and creates or updates) the gallery tag of a tree node. Parents are
/// always resolved first; the result is cached in `s.tag_nodes`.
pub(crate) fn resolve_node(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    id: TagNodeId,
) -> Result<Option<TagId>, ImportError> {
    if s.tag_nodes.contains_key(&id) {
        return s.live_tag(tx, id);
    }
    let Some(node) = s.p.library.tag_tree.node(id).cloned() else {
        return Ok(None);
    };
    // The gallery's tag tree is at most `tags::MAX_DEPTH` levels deep (deeper tags
    // could not be listed or attached); a deeper Shotwell path is not imported. It is
    // checked before the parents are resolved, so the recursion stays bounded too.
    if over_depth(s, &node) {
        let row = node.rows.first().map(|r| r.0);
        if node.is_synthesized() {
            s.report.counts.synthesized_tags.read += 1;
            s.report.counts.synthesized_tags.skipped += 1;
        } else {
            s.report.counts.tags.skipped += node.rows.len();
        }
        s.skipped(
            "TagTable",
            row,
            format!(
                "tag {} is nested deeper than {} levels; not imported",
                node.path,
                crate::tags::MAX_DEPTH
            ),
        );
        s.tag_nodes.insert(id, None);
        return Ok(None);
    }
    let parent = match node.parent {
        Some(p) => resolve_node(s, tx, p)?.map(Some),
        None => Some(None),
    };
    let (name, lossy) = tag_name(&node.name);
    if lossy {
        s.lossy(
            "TagTree",
            None,
            format!("tag {:?} stored as {name:?}", node.path),
        );
    }
    let result = if node.is_synthesized() {
        synthesized(s, tx, &node, parent, &name)?
    } else {
        with_rows(s, tx, &node, parent, &name)?
    };
    s.tag_nodes.insert(id, result);
    Ok(result)
}

/// Whether `node` lies deeper than `tags::MAX_DEPTH` levels (the root level is 1).
fn over_depth(s: &Session<'_>, node: &TagNode) -> bool {
    let tree = &s.p.library.tag_tree;
    let mut depth = 1;
    let mut cur = node.parent;
    while let Some(p) = cur {
        depth += 1;
        if depth > crate::tags::MAX_DEPTH {
            return true;
        }
        cur = tree.node(p).and_then(|n| n.parent);
    }
    false
}

/// `shotwell_id` of the map rows of synthesised parents (Shotwell ids start at 1);
/// their key is `synth:` + the Shotwell path.
const SYNTH_ID: i64 = 0;

fn synthesized(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    node: &TagNode,
    parent: Option<Option<TagId>>,
    name: &str,
) -> Result<Option<TagId>, ImportError> {
    const T: &str = "TagTable";
    s.report.counts.synthesized_tags.read += 1;
    s.note(
        "TagTree",
        None,
        format!(
            "parent tag {} has no TagTable row; created as a normal tag",
            node.path
        ),
    );
    let key = format!("synth:{}", node.path);
    match find(tx, T, SYNTH_ID, &key, "tags")? {
        Mapped::Existing(m) => {
            s.report.counts.synthesized_tags.unchanged += 1;
            Ok(Some(TagId(m.entity_id)))
        }
        Mapped::Deleted(_) => {
            s.report.counts.synthesized_tags.deleted_on_server += 1;
            Ok(None)
        }
        Mapped::New { .. } => {
            let Some(parent) = parent else {
                s.report.counts.synthesized_tags.skipped += 1;
                s.skipped(
                    "TagTree",
                    None,
                    format!(
                        "parent of {} was deleted on the server; not recreated",
                        node.path
                    ),
                );
                return Ok(None);
            };
            let t = match find_child(tx, parent, name)? {
                Some(t) => {
                    s.note(
                        "TagTree",
                        None,
                        format!("tag {} already existed in the gallery; adopted", node.path),
                    );
                    t
                }
                None => insert_tag(s, tx, parent, name, node)?,
            };
            merge::store(tx, T, SYNTH_ID, &key, t.0, &Fields::new(), s.now)?;
            s.report.counts.synthesized_tags.inserted += 1;
            Ok(Some(t))
        }
    }
}

fn with_rows(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    node: &TagNode,
    parent: Option<Option<TagId>>,
    name: &str,
) -> Result<Option<TagId>, ImportError> {
    const T: &str = "TagTable";
    // Own name and parent are merged separately, so a rename on one side and a move
    // (or a parent rename) on the other both survive.
    let mut new = Fields::new();
    new.insert("name".into(), Value::String(name.to_owned()));
    if let Some(p) = parent {
        new.insert("parent".into(), p.map_or(Value::Null, |t| Value::from(t.0)));
    }
    let mut states = Vec::new();
    for tag in &node.rows {
        let key = row_key(s, *tag);
        states.push((*tag, key.clone(), find(tx, T, tag.0, &key, "tags")?));
    }
    let existing = states.iter().find_map(|(_, _, m)| match m {
        Mapped::Existing(r) => Some(TagId(r.entity_id)),
        _ => None,
    });
    let target = match existing {
        Some(t) => Some(t),
        None if states
            .iter()
            .all(|(_, _, m)| matches!(m, Mapped::Deleted(_))) =>
        {
            None
        }
        None => match parent {
            None => {
                s.skipped(
                    T,
                    node.rows.first().map(|r| r.0),
                    format!(
                        "parent of {} was deleted on the server; not recreated",
                        node.path
                    ),
                );
                for (_, _, m) in &states {
                    if matches!(m, Mapped::Deleted(_)) {
                        s.report.counts.tags.deleted_on_server += 1;
                    } else {
                        s.report.counts.tags.skipped += 1;
                    }
                }
                return Ok(None);
            }
            Some(parent) => match find_child(tx, parent, name)? {
                Some(t) => {
                    s.note(
                        T,
                        node.rows.first().map(|r| r.0),
                        format!("tag {} already existed in the gallery; adopted", node.path),
                    );
                    Some(t)
                }
                None => Some(insert_tag(s, tx, parent, name, node)?),
            },
        },
    };
    let mut first_new = true;
    for (tag, key, m) in states {
        let row = Some(tag.0);
        match (m, target) {
            (Mapped::Deleted(_), _) | (_, None) => {
                s.report.counts.tags.deleted_on_server += 1;
            }
            (Mapped::New { reused }, Some(t)) => {
                s.reused(T, tag.0, &reused, &key);
                merge::store(tx, T, tag.0, &key, t.0, &new, s.now)?;
                if existing.is_none() && first_new {
                    first_new = false;
                } else if node.rows.len() > 1 {
                    s.note(T, row, format!("row merged into the tag of {}", node.path));
                }
                s.report.counts.tags.inserted += 1;
            }
            (Mapped::Existing(m), Some(_)) => {
                let t = TagId(m.entity_id);
                let (cur_name, cur_parent): (String, Option<i64>) =
                    tx.query_row("SELECT name, parent_id FROM tags WHERE id = ?1", [t], |r| {
                        Ok((r.get(0)?, r.get(1)?))
                    })?;
                let mut cur = Fields::new();
                cur.insert("name".into(), Value::String(cur_name));
                cur.insert("parent".into(), cur_parent.map_or(Value::Null, Value::from));
                let mut mg = three_way(&new, &m.fingerprint, &cur);
                s.kept(T, row, &mg.kept);
                let mut updated = false;
                if !mg.apply.is_empty() {
                    let req = UpdateTagRequest {
                        name: mg
                            .apply
                            .iter()
                            .any(|k| k == "name")
                            .then(|| name.to_owned()),
                        parent_id: match parent {
                            Some(p) if mg.apply.iter().any(|k| k == "parent") => Some(p),
                            _ => None,
                        },
                    };
                    match crate::tags::update(tx, t, &req, s.now) {
                        Ok(_) => updated = true,
                        Err(
                            e @ (crate::Error::AlreadyExists(_) | crate::Error::Invalid { .. }),
                        ) => {
                            s.report.kept_server_changes.push(super::Finding::new(
                                T,
                                row,
                                format!(
                                    "tag renamed/moved in Shotwell to {}, but the gallery cannot \
                                     apply it ({e}); retried on the next run",
                                    node.path
                                ),
                            ));
                            for k in &mg.apply {
                                match m.fingerprint.get(k) {
                                    Some(v) => mg.fingerprint.insert(k.clone(), v.clone()),
                                    None => mg.fingerprint.remove(k),
                                };
                            }
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                merge::store(tx, T, tag.0, &key, t.0, &mg.fingerprint, s.now)?;
                if updated {
                    s.report.counts.tags.updated += 1;
                } else {
                    s.report.counts.tags.unchanged += 1;
                }
            }
        }
    }
    Ok(target)
}

fn person(s: &mut Session<'_>, tx: &Transaction<'_>, f: &Face) -> Result<(), ImportError> {
    const T: &str = "FaceTable";
    let row = Some(f.id.0);
    let (name, lossy) = sanitize(Some(&f.name), 200, false);
    let Some(name) = name else {
        s.report.counts.persons.unmapped += 1;
        s.unmapped(T, row, "person name is empty");
        s.persons.insert(f.id, None);
        return Ok(());
    };
    if lossy {
        s.lossy(T, row, "control characters removed or name truncated");
    }
    let new = obj(json!({ "name": name }));
    let key = time_key(f.time_created);
    let gid =
        match find(tx, T, f.id.0, &key, "persons")? {
            Mapped::Existing(m) => {
                let id = PersonId(m.entity_id);
                let cur_name: String =
                    tx.query_row("SELECT name FROM persons WHERE id = ?1", [id], |r| r.get(0))?;
                let cur = obj(json!({ "name": cur_name }));
                let mg = three_way(&new, &m.fingerprint, &cur);
                s.kept(T, row, &mg.kept);
                if mg.apply.is_empty() {
                    s.report.counts.persons.unchanged += 1;
                } else {
                    tx.execute(
                    "UPDATE persons SET name = ?2, name_key = ?3, updated_at = ?4 WHERE id = ?1",
                    params![id, name, name_key(&name), s.now],
                )?;
                    record(tx, ChangeEntity::Person, id.0, ChangeOp::Update, s.now)?;
                    s.report.counts.persons.updated += 1;
                }
                merge::store(tx, T, f.id.0, &key, id.0, &mg.fingerprint, s.now)?;
                Some(id)
            }
            Mapped::Deleted(_) => {
                s.report.counts.persons.deleted_on_server += 1;
                None
            }
            Mapped::New { reused } => {
                s.reused(T, f.id.0, &reused, &key);
                let adopt: Option<PersonId> = tx
                    .prepare_cached(
                        "SELECT id FROM persons WHERE name_key = ?1 AND shotwell_id IS NULL \
                     ORDER BY id LIMIT 1",
                    )?
                    .query_row([name_key(&name)], |r| r.get(0))
                    .optional()?;
                let id =
                    match adopt {
                        Some(id) if !merge::entity_mapped(tx, T, id.0)? => {
                            tx.execute(
                                "UPDATE persons SET shotwell_id = ?2 WHERE id = ?1",
                                params![id, f.id.0],
                            )?;
                            s.note(T, row, format!("person {name:?} already existed; adopted"));
                            id
                        }
                        _ => {
                            let created = instant_or(f.time_created, s.now);
                            tx.prepare_cached(
                        "INSERT INTO persons (name, name_key, hidden, created_at, updated_at, \
                         shotwell_id) VALUES (?1, ?2, 0, ?3, ?4, ?5)",
                    )?
                    .execute(params![name, name_key(&name), created, s.now, f.id.0])?;
                            let id = PersonId(tx.last_insert_rowid());
                            record(tx, ChangeEntity::Person, id.0, ChangeOp::Insert, s.now)?;
                            id
                        }
                    };
                merge::store(tx, T, f.id.0, &key, id.0, &new, s.now)?;
                s.report.counts.persons.inserted += 1;
                Some(id)
            }
        };
    s.persons.insert(f.id, gid);
    Ok(())
}
