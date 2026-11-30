//! Backing files (called from the media phase) and phase 3: event covers, saved
//! searches, tombstones and the SHA-256 backfill job.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use gallery_types::media::{FileRole, MediaFormat};
use gallery_types::tags::name_key;
use gallery_types::{ChangeEntity, ChangeOp, MediaFileId, MediaId, SavedSearchId};
use shotwell_import::{BackingPhotoId, BackingRole, Event, SavedSearch, Tombstone};

use super::media::ext_format;
use super::merge::{self, Fields, three_way};
use super::report::Finding;
use super::session::{Mapped, Session, chunked, find, instant_or, record, sanitize, time_key};
use super::{ImportError, Progress, reader_unmapped};

fn obj(v: Value) -> Fields {
    match v {
        Value::Object(m) => m,
        _ => Fields::new(),
    }
}

/// Imports one backing photo as a file of `media`; returns its `media_files` id.
pub(crate) fn backing_file(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    media: MediaId,
    b: BackingPhotoId,
    role: BackingRole,
) -> Result<(Option<MediaFileId>, bool), ImportError> {
    const T: &str = "BackingPhotoTable";
    let row = Some(b.0);
    let Some(bp) = s.p.library.backing_photo(b) else {
        return Ok((None, false));
    };
    let path = match s.p.backing_paths.get(&b) {
        Some(Ok(p)) if !p.non_utf8 => p,
        Some(Ok(p)) => {
            s.report.counts.backing_photos.unmapped += 1;
            s.report.unmapped.push(
                Finding::new(T, row, "file name is not valid UTF-8").with_raw(p.original.clone()),
            );
            return Ok((None, false));
        }
        Some(Err(reason)) => {
            s.report.counts.backing_photos.unmapped += 1;
            s.report
                .unmapped
                .push(Finding::new(T, row, reason.clone()).with_raw(bp.path.display_lossy()));
            return Ok((None, false));
        }
        None => return Ok((None, false)),
    };
    let root = s.root_id(tx, path)?;
    let (role_db, developer) = match role {
        BackingRole::Editable => (FileRole::Edited, None),
        BackingRole::Development(d) => (
            FileRole::RawDevelopment,
            Some(match d {
                shotwell_import::RawDeveloper::Shotwell => {
                    gallery_types::media::RawDeveloper::Shotwell
                }
                shotwell_import::RawDeveloper::Camera => gallery_types::media::RawDeveloper::Camera,
                shotwell_import::RawDeveloper::Embedded => {
                    gallery_types::media::RawDeveloper::Embedded
                }
            }),
        ),
    };
    let new = obj(json!({
        "loc": [root.0, path.rel],
        // Role and developer form one field (CHECK: developer iff RAW development).
        "role": [role_db.as_str(), developer.map(|d| d.as_str())],
    }));
    let key = time_key(bp.time_created);
    match find(tx, T, b.0, &key, "media_files")? {
        Mapped::Deleted(_) => {
            s.report.counts.backing_photos.deleted_on_server += 1;
            Ok((None, false))
        }
        Mapped::Existing(m) => {
            let id = MediaFileId(m.entity_id);
            let (cur_media, cur_root, cur_rel, cur_role, cur_dev): (
                MediaId,
                i64,
                String,
                String,
                Option<String>,
            ) = tx.query_row(
                "SELECT media_id, root_id, rel_path, role, developer FROM media_files WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            if cur_media != media {
                // Shotwell now attaches the file to another photo; the row stays with
                // the item it belongs to on the server.
                s.report.counts.backing_photos.unchanged += 1;
                s.report.kept_server_changes.push(Finding::new(
                    T,
                    row,
                    format!(
                        "Shotwell now uses this file for another photo; it stays a file of \
                         media {cur_media}"
                    ),
                ));
                return Ok((None, false));
            }
            let cur = obj(json!({
                "loc": [cur_root, cur_rel],
                "role": [cur_role, cur_dev],
            }));
            let mut mg = three_way(&new, &m.fingerprint, &cur);
            s.kept(T, row, &mg.kept);
            let mut updated = false;
            if mg.apply.iter().any(|k| k == "loc") {
                if path_free(tx, root, &path.rel)? {
                    tx.execute(
                        "UPDATE media_files SET root_id = ?2, rel_path = ?3 WHERE id = ?1",
                        params![id, root, path.rel],
                    )?;
                    updated = true;
                } else {
                    if let Some(v) = m.fingerprint.get("loc") {
                        mg.fingerprint.insert("loc".into(), v.clone());
                    }
                    s.report.kept_server_changes.push(Finding::new(
                        T,
                        row,
                        "file moved in Shotwell but the new path is in use; retried on the next run",
                    ));
                }
            }
            if mg.apply.iter().any(|k| k == "role") {
                tx.execute(
                    "UPDATE media_files SET role = ?2, developer = ?3 WHERE id = ?1",
                    params![id, role_db, developer],
                )?;
                updated = true;
            }
            merge::store(tx, T, b.0, &key, id.0, &mg.fingerprint, s.now)?;
            if updated {
                s.report.counts.backing_photos.updated += 1;
            } else {
                s.report.counts.backing_photos.unchanged += 1;
            }
            Ok((Some(id), updated))
        }
        Mapped::New { reused } => {
            s.reused(T, b.0, &reused, &key);
            if !path_free(tx, root, &path.rel)? {
                s.report.counts.backing_photos.unmapped += 1;
                s.report.unmapped.push(
                    Finding::new(
                        T,
                        row,
                        "the path is already used by another media item or file",
                    )
                    .with_raw(path.original.clone()),
                );
                return Ok((None, false));
            }
            let mapped = path.mapped.to_string_lossy().into_owned();
            if !path.exists {
                s.report.missing_files.push(
                    Finding::new(
                        T,
                        row,
                        format!("file not found: {mapped}; imported offline"),
                    )
                    .with_raw(path.original.clone()),
                );
            }
            if path.root_choice == super::paths::RootChoice::Extra {
                s.report.outside_roots.push(
                    Finding::new(
                        T,
                        row,
                        format!(
                            "{mapped} is outside the library roots; root {} registered",
                            path.root
                        ),
                    )
                    .with_raw(path.original.clone()),
                );
            }
            let (format, lossy) = match bp.file_format {
                shotwell_import::FileFormat::Jfif => (MediaFormat::Jpeg, false),
                shotwell_import::FileFormat::Raw => (MediaFormat::Raw, false),
                shotwell_import::FileFormat::Png => (MediaFormat::Png, false),
                shotwell_import::FileFormat::Tiff => (MediaFormat::Tiff, false),
                shotwell_import::FileFormat::Bmp => (MediaFormat::Bmp, false),
                shotwell_import::FileFormat::Gif => (MediaFormat::Gif, false),
                shotwell_import::FileFormat::Unknown(_) => (
                    ext_format(&path.file_name).unwrap_or(MediaFormat::Other),
                    true,
                ),
            };
            if lossy {
                s.lossy(
                    T,
                    row,
                    format!("file format unknown; {} by extension", format.as_str()),
                );
            }
            tx.prepare_cached(
                "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, width, \
                     height, developer, offline, created_at, shotwell_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            )?
            .execute(params![
                media,
                role_db,
                root,
                path.rel,
                bp.filesize.filter(|v| *v >= 0).unwrap_or(0),
                format,
                bp.width.filter(|v| *v > 0),
                bp.height.filter(|v| *v > 0),
                developer,
                !path.exists,
                instant_or(bp.time_created, s.now),
                b.0,
            ])?;
            let id = MediaFileId(tx.last_insert_rowid());
            merge::store(tx, T, b.0, &key, id.0, &new, s.now)?;
            s.report.counts.backing_photos.inserted += 1;
            s.needs_backfill = true;
            Ok((Some(id), true))
        }
    }
}

fn path_free(tx: &Connection, root: gallery_types::RootId, rel: &str) -> rusqlite::Result<bool> {
    Ok(tx
        .prepare_cached(
            "SELECT 1 FROM media WHERE root_id = ?1 AND rel_path = ?2 \
             UNION ALL SELECT 1 FROM media_files WHERE root_id = ?1 AND rel_path = ?2 LIMIT 1",
        )?
        .query_row(params![root, rel], |_| Ok(()))
        .optional()?
        .is_none())
}

pub(crate) fn run(
    s: &mut Session<'_>,
    conn: &mut Connection,
    progress: &mut dyn FnMut(Progress),
) -> Result<(), ImportError> {
    let events: Vec<&Event> = s.p.library.events.iter().collect();
    chunked(s, conn, &events, "event covers", progress, |s, tx, e| {
        cover(s, tx, e)
    })?;

    let c = &s.p.reader_report.counts;
    s.report.counts.saved_searches.read = c.saved_searches.rows;
    s.report.counts.saved_searches.unmapped = reader_unmapped(c.saved_searches);
    let searches: Vec<&SavedSearch> = s.p.library.saved_searches.iter().collect();
    chunked(
        s,
        conn,
        &searches,
        "saved searches",
        progress,
        |s, tx, q| saved_search(s, tx, q),
    )?;

    s.report.counts.tombstones.read = c.tombstones.rows;
    s.report.counts.tombstones.unmapped = reader_unmapped(c.tombstones);
    let tombs: Vec<&Tombstone> = s.p.library.tombstones.iter().collect();
    chunked(s, conn, &tombs, "tombstones", progress, |s, tx, t| {
        tombstone(s, tx, t)
    })?;

    // Reader errors: rows that never reached the model.
    for i in
        s.p.reader_report
            .with_severity(shotwell_import::Severity::Error)
    {
        let mut f = Finding::new(i.table, i.row_id, i.message.clone());
        if let Some(raw) = &i.raw {
            f = f.with_raw(raw.clone());
        }
        s.report.unmapped.push(f);
    }

    // Queued whenever any hash is missing (also after an interrupted earlier run).
    let state = |tx: &Connection| -> rusqlite::Result<Option<(String, i64)>> {
        tx.query_row(
            "SELECT state, updated_at FROM jobs WHERE kind = ?1 ORDER BY id LIMIT 1",
            [crate::ingest::jobs::kinds::SHA256_BACKFILL],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
    };
    let now = s.now;
    let (before, after) = super::session::write_tx(s, conn, |_, tx| {
        let before = state(tx)?;
        crate::ingest::jobs::enqueue_sha256_backfill(tx, now)?;
        Ok((before, state(tx)?))
    })?;
    let newly_queued = after.as_ref().is_some_and(|(st, _)| st == "queued")
        && before.as_ref().is_none_or(|(st, _)| st != "queued");
    if newly_queued {
        s.report.jobs_enqueued += 1;
    }
    // Items without a position get their GPS scan now, not only at the next server
    // start or daily sweep (the server may be running already). Re-enqueueing a queued
    // scan is a no-op, so this is not counted as backfill work.
    let mut after_id = gallery_types::MediaId(0);
    loop {
        let ids = super::session::write_tx(s, conn, |_, tx| {
            Ok(crate::geo::job::enqueue_unscanned(
                tx,
                after_id,
                crate::WRITE_CHUNK,
                now,
            )?)
        })?;
        let Some(&last) = ids.last() else { break };
        after_id = last;
    }
    Ok(())
}

fn cover(s: &mut Session<'_>, tx: &Transaction<'_>, e: &Event) -> Result<(), ImportError> {
    const T: &str = "EventTable";
    let Some(Some(id)) = s.events.get(&e.id).copied() else {
        return Ok(());
    };
    let key = time_key(e.time_created);
    let Mapped::Existing(m) = find(tx, T, e.id.0, &key, "events")? else {
        return Ok(());
    };
    let primary = match e.primary {
        Some(r) => s.live_media(tx, r)?,
        None => None,
    };
    if e.primary.is_some() && primary.is_none() {
        s.lossy(
            T,
            Some(e.id.0),
            "the cover photo/video was not imported; no cover set",
        );
    }
    let new = obj(json!({ "primary": primary.map(|p| p.0) }));
    let cur_primary: Option<i64> = tx.query_row(
        "SELECT primary_media_id FROM events WHERE id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let cur = obj(json!({ "primary": cur_primary }));
    let mg = three_way(&new, &m.fingerprint, &cur);
    s.kept(T, Some(e.id.0), &mg.kept);
    if !mg.apply.is_empty() {
        tx.execute(
            "UPDATE events SET primary_media_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, primary, s.now],
        )?;
        record(tx, ChangeEntity::Event, id.0, ChangeOp::Update, s.now)?;
        if s.events_unchanged.remove(&e.id) {
            let c = &mut s.report.counts.events;
            c.unchanged = c.unchanged.saturating_sub(1);
            c.updated += 1;
        }
    }
    merge::store(tx, T, e.id.0, &key, id.0, &mg.fingerprint, s.now)?;
    Ok(())
}

fn saved_search(
    s: &mut Session<'_>,
    tx: &Transaction<'_>,
    q: &SavedSearch,
) -> Result<(), ImportError> {
    const T: &str = "SavedSearchDBTable";
    let row = Some(q.id.0);
    let mut notes = Vec::new();
    let query = super::search::convert(q, &s.p.clock, &mut notes);
    for n in notes {
        s.lossy(T, row, n);
    }
    if let Err(e) = query.validate() {
        s.report.counts.saved_searches.unmapped += 1;
        s.unmapped(T, row, format!("query cannot be represented: {e}"));
        return Ok(());
    }
    let query_json = serde_json::to_string(&query).map_err(crate::Error::from)?;
    let query_value: Value = serde_json::from_str(&query_json).map_err(crate::Error::from)?;
    let (name, lossy) = sanitize(Some(&q.name), crate::searches::MAX_NAME_CHARS, false);
    let name = name.unwrap_or_else(|| format!("Shotwell search {}", q.id.0));
    if lossy {
        s.lossy(T, row, "control characters removed or name truncated");
    }
    let new = obj(json!({"name": name, "query": query_value}));
    // Saved searches have no creation time: the Shotwell name identifies the row.
    let key = q.name.clone();
    match find(tx, T, q.id.0, &key, "saved_searches")? {
        Mapped::Deleted(_) => s.report.counts.saved_searches.deleted_on_server += 1,
        Mapped::Existing(m) => {
            let id = SavedSearchId(m.entity_id);
            let (cur_name, cur_query): (String, String) = tx.query_row(
                "SELECT name, query_json FROM saved_searches WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let cur_query: Value = serde_json::from_str(&cur_query).unwrap_or(Value::Null);
            let cur = obj(json!({"name": cur_name, "query": cur_query}));
            let mut mg = three_way(&new, &m.fingerprint, &cur);
            s.kept(T, row, &mg.kept);
            let mut updated = false;
            for k in mg.apply.clone() {
                if k == "name" {
                    let taken: Option<i64> = tx
                        .query_row(
                            "SELECT id FROM saved_searches WHERE name_key = ?1 AND id <> ?2",
                            params![name_key(&name), id],
                            |r| r.get(0),
                        )
                        .optional()?;
                    if taken.is_some() {
                        if let Some(v) = m.fingerprint.get("name") {
                            mg.fingerprint.insert("name".into(), v.clone());
                        }
                        s.report.kept_server_changes.push(Finding::new(
                            T,
                            row,
                            format!("renamed in Shotwell to {name:?}, which another search uses; retried on the next run"),
                        ));
                        continue;
                    }
                    tx.execute(
                        "UPDATE saved_searches SET name = ?2, name_key = ?3 WHERE id = ?1",
                        params![id, name, name_key(&name)],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE saved_searches SET query_json = ?2 WHERE id = ?1",
                        params![id, query_json],
                    )?;
                }
                updated = true;
            }
            if updated {
                tx.execute(
                    "UPDATE saved_searches SET updated_at = ?2 WHERE id = ?1",
                    params![id, s.now],
                )?;
                record(tx, ChangeEntity::SavedSearch, id.0, ChangeOp::Update, s.now)?;
                s.report.counts.saved_searches.updated += 1;
            } else {
                s.report.counts.saved_searches.unchanged += 1;
            }
            merge::store(tx, T, q.id.0, &key, id.0, &mg.fingerprint, s.now)?;
        }
        Mapped::New { reused } => {
            s.reused(T, q.id.0, &reused, &key);
            let existing: Option<(SavedSearchId, String)> = tx
                .query_row(
                    "SELECT id, query_json FROM saved_searches WHERE name_key = ?1",
                    [name_key(&name)],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let id = match existing {
                Some((id, json))
                    if serde_json::from_str::<Value>(&json).ok().as_ref() == Some(&query_value)
                        && !merge::entity_mapped(tx, T, id.0)? =>
                {
                    s.note(
                        T,
                        row,
                        format!("saved search {name:?} already existed; adopted"),
                    );
                    id
                }
                other => {
                    let mut final_name = name.clone();
                    if other.is_some() {
                        let mut n = 1;
                        loop {
                            final_name = if n == 1 {
                                format!("{name} (Shotwell)")
                            } else {
                                format!("{name} (Shotwell {n})")
                            };
                            let used: bool = tx.query_row(
                                "SELECT EXISTS (SELECT 1 FROM saved_searches WHERE name_key = ?1)",
                                [name_key(&final_name)],
                                |r| r.get(0),
                            )?;
                            if !used {
                                break;
                            }
                            n += 1;
                        }
                        s.lossy(
                            T,
                            row,
                            format!("a different search named {name:?} exists; imported as {final_name:?}"),
                        );
                    }
                    tx.execute(
                        "INSERT INTO saved_searches (name, name_key, query_json, created_at, \
                             updated_at, shotwell_id) VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                        params![final_name, name_key(&final_name), query_json, s.now, q.id.0],
                    )?;
                    let id = SavedSearchId(tx.last_insert_rowid());
                    record(tx, ChangeEntity::SavedSearch, id.0, ChangeOp::Insert, s.now)?;
                    id
                }
            };
            merge::store(tx, T, q.id.0, &key, id.0, &new, s.now)?;
            s.report.counts.saved_searches.inserted += 1;
        }
    }
    Ok(())
}

fn tombstone(s: &mut Session<'_>, tx: &Transaction<'_>, t: &Tombstone) -> Result<(), ImportError> {
    const T: &str = "TombstoneTable";
    let row = Some(t.id.0);
    let md5 = t.md5.as_deref().and_then(|m| {
        let m = m.trim();
        (m.len() == 32)
            .then(|| {
                (0..16)
                    .map(|i| {
                        m.get(2 * i..2 * i + 2)
                            .and_then(|h| u8::from_str_radix(h, 16).ok())
                    })
                    .collect::<Option<Vec<u8>>>()
            })
            .flatten()
    });
    let Some(md5) = md5 else {
        s.report.counts.tombstones.skipped += 1;
        s.report.skipped.push(
            Finding::new(
                T,
                row,
                "no valid MD5: the gallery can only remember removed content by hash",
            )
            .with_raw(t.path.display_lossy()),
        );
        return Ok(());
    };
    let key = time_key(t.time_created);
    match find(tx, T, t.id.0, &key, "ignored_hashes")? {
        Mapped::Deleted(_) => s.report.counts.tombstones.deleted_on_server += 1,
        Mapped::Existing(_) => s.report.counts.tombstones.unchanged += 1,
        Mapped::New { reused } => {
            s.reused(T, t.id.0, &reused, &key);
            let existing: Option<i64> = tx
                .query_row(
                    "SELECT id FROM ignored_hashes WHERE md5 = ?1 ORDER BY id LIMIT 1",
                    [&md5],
                    |r| r.get(0),
                )
                .optional()?;
            let id = match existing {
                Some(id) => id,
                None => {
                    tx.execute(
                        "INSERT INTO ignored_hashes (md5, path, reason, created_at) \
                         VALUES (?1, ?2, 'shotwell_tombstone', ?3)",
                        params![
                            md5,
                            t.path.display_lossy(),
                            instant_or(t.time_created, s.now)
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            };
            merge::store(tx, T, t.id.0, &key, id, &Fields::new(), s.now)?;
            s.report.counts.tombstones.inserted += 1;
        }
    }
    Ok(())
}
