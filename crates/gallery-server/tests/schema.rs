//! The complete v1 schema: applies every namespace to an in-memory database and checks
//! integrity, STRICT tables and the binding constraints of the schema.

use rusqlite::{Connection, params};

use gallery_db::connection::{Access, apply_pragmas};
use gallery_types::Timestamp;
use gallery_types::tags::name_key;

const NOW: i64 = 1_715_938_200_000;

fn migrated() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_pragmas(&conn, Access::ReadWrite, std::time::Duration::from_secs(5)).unwrap();
    let applied = gallery_db::migrate(
        &mut conn,
        &gallery_server::migrations(),
        Timestamp::from_unix_ms(NOW),
    )
    .unwrap();
    // Namespaces in application order; each may have several migrations.
    let mut namespaces: Vec<_> = applied.iter().map(|a| a.namespace).collect();
    namespaces.dedup();
    assert_eq!(
        namespaces,
        [
            "core",
            "auth",
            "library",
            "ingest",
            "geo",
            "faces",
            "sync",
            "phone_people"
        ]
    );
    conn
}

fn integrity(conn: &Connection) {
    let ok: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    let mut stmt = conn.prepare("PRAGMA foreign_key_check").unwrap();
    let violations: Vec<(String, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(violations.is_empty(), "{violations:?}");
}

#[test]
fn schema_applies_cleanly() {
    let conn = migrated();
    integrity(&conn);

    // Every ordinary table is STRICT (the R*Tree and its shadow tables cannot be).
    let mut stmt = conn
        .prepare("SELECT name, type, strict FROM pragma_table_list WHERE schema = 'main' AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let tables: Vec<(String, String, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut names = Vec::new();
    for (name, kind, strict) in &tables {
        names.push(name.as_str());
        if kind == "table" && !name.starts_with("media_geo_rtree") {
            assert_eq!(*strict, 1, "{name} is not STRICT");
        }
    }
    for expected in [
        "settings",
        "jobs",
        "change_log",
        "users",
        "passkeys",
        "recovery_codes",
        "sessions",
        "devices",
        "device_tokens",
        "pairings",
        "audit_log",
        "roots",
        "import_rolls",
        "places",
        "events",
        "media",
        "media_files",
        "media_geo_rtree",
        "tags",
        "media_tags",
        "ignored_hashes",
        "saved_searches",
        "uploads",
        "asset_links",
        "shotwell_map",
        "persons",
        "faces",
        "face_embeddings",
        "face_rejections",
        "person_links",
        "schema_migrations",
    ] {
        assert!(names.contains(&expected), "missing table {expected}");
    }

    let indexes: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'index'")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for expected in [
        "media_taken",
        "media_tags_tag",
        "media_files_sha256",
        "tags_parent_name",
        "jobs_claim",
    ] {
        assert!(
            indexes.iter().any(|i| i == expected),
            "missing index {expected}"
        );
    }
}

fn insert_basics(conn: &Connection) -> (i64, i64) {
    conn.execute(
        "INSERT INTO users (username, username_key, display_name, role, webauthn_user_id, created_at, updated_at)
         VALUES ('anna', 'anna', 'Анна', 'admin', randomblob(16), ?1, ?1)",
        [NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO devices (user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at)
         VALUES (1, 'phone', 'ios', '{\"kty\":\"EC\"}', 'jkt1', '[\"upload\",\"sync\"]', ?1)",
        [NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO roots (path, kind, created_at) VALUES ('/srv/photos', 'library', ?1)",
        [NOW],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO events (name, auto, day_key, created_at, updated_at) VALUES ('Дача', 1, '2024-05-17', ?1, ?1)",
        [NOW],
    )
    .unwrap();
    let event = conn.last_insert_rowid();
    conn.execute(
        "INSERT INTO media (kind, root_id, rel_path, file_name, size, format, imported_at, event_id,
                            taken_utc, taken_offset_min, taken_local, lat, lon, location_source)
         VALUES ('photo', 1, '2024/05/17/a.jpg', 'a.jpg', 100, 'jpeg', ?1, ?2,
                 ?1, 180, '2024-05-17T12:30:00', 59.94, 30.31, 'exif')",
        params![NOW, event],
    )
    .unwrap();
    (conn.last_insert_rowid(), event)
}

#[test]
fn binding_constraints_hold() {
    let conn = migrated();
    let (media, event) = insert_basics(&conn);

    // R*Tree is maintained by triggers.
    let hits: i64 = conn
        .query_row(
            "SELECT count(*) FROM media_geo_rtree WHERE min_lat >= 59 AND max_lat <= 60 AND min_lon >= 30 AND max_lon <= 31",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(hits, 1);
    conn.execute(
        "UPDATE media SET lat = NULL, lon = NULL, location_source = NULL WHERE id = ?1",
        [media],
    )
    .unwrap();
    let hits: i64 = conn
        .query_row("SELECT count(*) FROM media_geo_rtree", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hits, 0);

    // Rating range, booleans, lat/lon pairing.
    assert!(
        conn.execute("UPDATE media SET rating = 6 WHERE id = ?1", [media])
            .is_err()
    );
    assert!(
        conn.execute("UPDATE media SET rating = -2 WHERE id = ?1", [media])
            .is_err()
    );
    conn.execute("UPDATE media SET rating = -1 WHERE id = ?1", [media])
        .unwrap();
    assert!(
        conn.execute("UPDATE media SET flagged = 2 WHERE id = ?1", [media])
            .is_err()
    );
    assert!(
        conn.execute("UPDATE media SET lat = 1 WHERE id = ?1", [media])
            .is_err()
    );
    // STRICT: a text value in an INTEGER column is rejected.
    assert!(
        conn.execute("UPDATE media SET size = 'big' WHERE id = ?1", [media])
            .is_err()
    );
    // Unknown offset is NULL, distinct from 0; an offset needs a UTC time.
    assert!(
        conn.execute(
            "UPDATE media SET taken_utc = NULL, taken_local = NULL WHERE id = ?1",
            [media]
        )
        .is_err()
    );

    // Same path cannot be imported twice; the master role is not a media_files role.
    assert!(
        conn.execute(
            "INSERT INTO media (kind, root_id, rel_path, file_name, size, format, imported_at)
             VALUES ('photo', 1, '2024/05/17/a.jpg', 'a.jpg', 1, 'jpeg', ?1)",
            [NOW],
        )
        .is_err()
    );
    assert!(
        conn.execute(
            "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at)
             VALUES (?1, 'master', 1, 'x.jpg', 1, 'jpeg', ?2)",
            params![media, NOW],
        )
        .is_err()
    );
    conn.execute(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, developer, created_at)
         VALUES (?1, 'raw_development', 1, '2024/05/17/a_dev.jpg', 1, 'jpeg', 'camera', ?2)",
        params![media, NOW],
    )
    .unwrap();

    // Deleting an event detaches its media (ON DELETE SET NULL).
    conn.execute("DELETE FROM events WHERE id = ?1", [event])
        .unwrap();
    let ev: Option<i64> = conn
        .query_row("SELECT event_id FROM media WHERE id = ?1", [media], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(ev, None);

    // AUTOINCREMENT: ids are never reused.
    conn.execute("DELETE FROM media WHERE id = ?1", [media])
        .unwrap();
    conn.execute(
        "INSERT INTO media (kind, root_id, rel_path, file_name, size, format, imported_at)
         VALUES ('video', 1, 'v.mp4', 'v.mp4', 1, 'mp4', ?1)",
        [NOW],
    )
    .unwrap();
    assert!(conn.last_insert_rowid() > media);
    let files: i64 = conn
        .query_row("SELECT count(*) FROM media_files", [], |r| r.get(0))
        .unwrap();
    assert_eq!(files, 0, "media_files cascade with their media");
    integrity(&conn);
}

#[test]
fn tag_names_are_unique_per_parent_by_name_key() {
    let conn = migrated();
    let insert = |parent: Option<i64>, name: &str| {
        conn.execute(
            "INSERT INTO tags (parent_id, name, name_key, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![parent, name, name_key(name), NOW],
        )
        .map(|_| conn.last_insert_rowid())
    };
    let root = insert(None, "Отпуск").unwrap();
    assert!(
        insert(None, "ОТПУСК").is_err(),
        "case-insensitive (Cyrillic) among root tags"
    );
    let child = insert(Some(root), "Отпуск").unwrap();
    assert!(insert(Some(root), "отпуск").is_err());
    assert!(insert(None, "a/b").is_err(), "no path separator in names");
    conn.execute("UPDATE tags SET parent_id = id WHERE id = ?1", [child])
        .unwrap_err();

    // Explicit attachments only; deleting a tag deletes its subtree and attachments.
    let (media, _) = insert_basics(&conn);
    conn.execute(
        "INSERT INTO media_tags (media_id, tag_id) VALUES (?1, ?2)",
        [media, child],
    )
    .unwrap();
    let implied: i64 = conn
        .query_row(
            "WITH RECURSIVE anc(id) AS (
                 SELECT tag_id FROM media_tags WHERE media_id = ?1
                 UNION SELECT t.parent_id FROM tags t JOIN anc ON t.id = anc.id WHERE t.parent_id IS NOT NULL)
             SELECT count(*) FROM anc",
            [media],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(implied, 2, "child plus implied ancestor");
    conn.execute("DELETE FROM tags WHERE id = ?1", [root])
        .unwrap();
    let left: i64 = conn
        .query_row("SELECT count(*) FROM media_tags", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
    integrity(&conn);
}

#[test]
fn faces_jobs_uploads_and_shotwell_map() {
    let conn = migrated();
    let (media, _) = insert_basics(&conn);
    conn.execute(
        "INSERT INTO persons (name, name_key, created_at, updated_at) VALUES ('Мария', 'мария', ?1, ?1)",
        [NOW],
    )
    .unwrap();
    let face = |state: &str, person: Option<i64>| {
        conn.execute(
            "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, person_id, state, source, created_at, updated_at)
             VALUES (?1, 0.1, 0.1, 0.2, 0.2, ?2, ?3, 'detector', ?4, ?4)",
            params![media, person, state, NOW],
        )
    };
    face("confirmed", Some(1)).unwrap();
    assert!(
        face("confirmed", None).is_err(),
        "confirmed faces need a person"
    );
    assert!(
        face("detected", Some(1)).is_err(),
        "detected faces have no person"
    );
    conn.execute(
        "INSERT INTO face_embeddings (face_id, model_id, dim, vec, created_at) VALUES (1, 'sface-2021dec', 2, zeroblob(8), ?1)",
        [NOW],
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO face_embeddings (face_id, model_id, dim, vec, created_at) VALUES (1, 'other', 3, zeroblob(8), ?1)",
            [NOW],
        )
        .is_err());

    // Jobs: unique per (kind, key); running rows hold a lease.
    conn.execute(
        "INSERT INTO jobs (kind, key, run_after, created_at, updated_at) VALUES ('derivatives', 'media:1', ?1, ?1, ?1)",
        [NOW],
    )
    .unwrap();
    assert!(conn
        .execute(
            "INSERT INTO jobs (kind, key, run_after, created_at, updated_at) VALUES ('derivatives', 'media:1', ?1, ?1, ?1)",
            [NOW],
        )
        .is_err());
    assert!(
        conn.execute("UPDATE jobs SET state = 'running'", [])
            .is_err()
    );

    // Uploads: received bytes never exceed the declared size.
    conn.execute(
        "INSERT INTO uploads (user_id, device_id, sha256, size, file_name, expires_at, staging_name, created_at, updated_at)
         VALUES (1, 1, zeroblob(32), 10, 'a.jpg', ?1, 'u1', ?1, ?1)",
        [NOW],
    )
    .unwrap();
    assert!(
        conn.execute("UPDATE uploads SET received = 11", [])
            .is_err()
    );
    assert!(
        conn.execute("UPDATE uploads SET state = 'received', received = 5", [])
            .is_err()
    );

    // Shotwell map keyed by (table, id, key): a reused Shotwell id is a new row.
    let map = |key: &str, entity: i64| {
        conn.execute(
            "INSERT INTO shotwell_map (source_table, shotwell_id, shotwell_key, entity_id, imported_fingerprint,
                                       first_imported_at, last_imported_at)
             VALUES ('PhotoTable', 42, ?1, ?2, '{}', ?3, ?3)",
            params![key, entity, NOW],
        )
    };
    map("IMG_1.JPG", media).unwrap();
    map("IMG_2.JPG", media + 1).unwrap();
    assert!(map("IMG_1.JPG", media).is_err());

    // Deleting a person turns its confirmed faces back into detections.
    conn.execute("DELETE FROM persons WHERE id = 1", [])
        .unwrap();
    let (state, person): (String, Option<i64>) = conn
        .query_row("SELECT state, person_id FROM faces WHERE id = 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((state.as_str(), person), ("detected", None));

    // Purging media that came in through an upload keeps the upload row.
    conn.execute(
        "UPDATE uploads SET received = 10, state = 'imported', media_id = ?1",
        [media],
    )
    .unwrap();
    conn.execute("DELETE FROM media WHERE id = ?1", [media])
        .unwrap();
    let upload_media: Option<i64> = conn
        .query_row("SELECT media_id FROM uploads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(upload_media, None);

    // Change log and settings accept their documented forms.
    conn.execute(
        "INSERT INTO change_log (entity, entity_id, op, at) VALUES ('media', ?1, 'insert', ?2)",
        [media, NOW],
    )
    .unwrap();
    assert!(
        conn.execute(
            "INSERT INTO change_log (entity, entity_id, op, at) VALUES ('media', 1, 'upsert', ?1)",
            [NOW]
        )
        .is_err()
    );
    assert!(
        conn.execute("INSERT INTO settings VALUES ('k', 'not json', ?1)", [NOW])
            .is_err()
    );
    integrity(&conn);
}

/// An upgrade restricts the change-log rows written before the log recorded who may see
/// a change (core 0003) when they concern media that are hidden — and faces on them —
/// so that `/changes?since=0` tells a non-admin nothing about those items.
#[test]
fn upgrade_restricts_old_change_log_rows_of_hidden_media() {
    use gallery_db::MigrationSet;
    use gallery_types::{ChangeSeq, Visibility};

    // The schema as it was before: core 2, library 3, geo 3, faces 5.
    let before = |set: &MigrationSet| -> MigrationSet {
        let keep = match set.namespace {
            "core" => 2,
            "library" => 3,
            "geo" => 3,
            "faces" => 5,
            _ => set.migrations.len(),
        };
        MigrationSet {
            namespace: set.namespace,
            migrations: &set.migrations[..keep],
        }
    };
    let all = gallery_server::migrations();
    let old: Vec<MigrationSet> = all.iter().map(before).collect();
    let mut conn = Connection::open_in_memory().unwrap();
    apply_pragmas(&conn, Access::ReadWrite, std::time::Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut conn, &old, Timestamp::from_unix_ms(NOW)).unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO roots (path, kind, created_at) VALUES ('/srv/photos', 'library', {NOW});
         INSERT INTO places (id, geoname_id, name, country, lat, lon)
           VALUES (1, 100, 'Old', 'XX', 10.0, 20.0);
         INSERT INTO media (id, kind, root_id, rel_path, file_name, size, format, imported_at, hidden,
                            place_id)
           VALUES (1, 'photo', 1, 'v.jpg', 'v.jpg', 1, 'jpeg', {NOW}, 0, 1),
                  (2, 'photo', 1, 'h.jpg', 'h.jpg', 1, 'jpeg', {NOW}, 1, NULL);
         INSERT INTO faces (id, media_id, box_x, box_y, box_w, box_h, state, source, created_at, updated_at)
           VALUES (10, 1, 0.1, 0.1, 0.2, 0.2, 'detected', 'detector', 0, 0),
                  (20, 2, 0.1, 0.1, 0.2, 0.2, 'detected', 'detector', 0, 0);
         INSERT INTO change_log (entity, entity_id, op, at) VALUES
           ('media', 1, 'insert', {NOW}), ('media', 2, 'insert', {NOW}),
           ('media', 2, 'update', {NOW}), ('face', 10, 'insert', {NOW}),
           ('face', 20, 'insert', {NOW}), ('tag', 2, 'insert', {NOW});"
    ))
    .unwrap();
    gallery_db::migrate(&mut conn, &all, Timestamp::from_unix_ms(NOW)).unwrap();
    // A place listed at the upgrade counts as announced; a place created afterwards is
    // not, until it gets a visible item. An item hidden at the upgrade is locked.
    let locked: Vec<(i64, bool)> = conn
        .prepare("SELECT id, hidden_locked FROM media ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(locked, [(1, false), (2, true)]);
    conn.execute(
        "INSERT INTO places (id, geoname_id, name, country, lat, lon) \
         VALUES (2, 101, 'New', 'XX', 10.0, 20.0)",
        [],
    )
    .unwrap();
    let announced: Vec<(i64, bool)> = conn
        .prepare("SELECT id, announced FROM places ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(announced, [(1, true), (2, false)]);
    // The rows non-admins may still be told about.
    let public: Vec<(String, i64, String)> = conn
        .prepare("SELECT entity, entity_id, op FROM change_log WHERE vis = 0 ORDER BY seq")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let owned = |v: &[(&str, i64, &str)]| -> Vec<(String, i64, String)> {
        v.iter()
            .map(|(e, i, o)| ((*e).to_owned(), *i, (*o).to_owned()))
            .collect()
    };
    assert_eq!(
        public,
        owned(&[
            ("media", 1, "insert"),
            ("face", 10, "insert"),
            ("tag", 2, "insert")
        ])
    );
    // Every client that followed the log before reloads once: positions before the
    // upgrade (the last one included) are answered `reset`, the new head is not.
    let head = gallery_db::changelog::latest_seq(&conn).unwrap();
    assert!(head > ChangeSeq(6), "{head:?}");
    for since in [0, 6] {
        for vis in [Visibility::NotHidden, Visibility::All] {
            let r =
                gallery_db::changelog::changes_since(&conn, ChangeSeq(since), 100, vis).unwrap();
            assert!(r.reset && r.items.is_empty(), "since {since}: {r:?}");
            assert_eq!(r.cursor, head);
        }
    }
    assert!(
        !gallery_db::changelog::changes_since(&conn, head, 100, Visibility::NotHidden)
            .unwrap()
            .reset
    );
    // A fresh database is left alone: no rows, no boundary.
    let mut fresh = Connection::open_in_memory().unwrap();
    apply_pragmas(&fresh, Access::ReadWrite, std::time::Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut fresh, &all, Timestamp::from_unix_ms(NOW)).unwrap();
    let rows: i64 = fresh
        .query_row(
            "SELECT (SELECT count(*) FROM change_log) + \
                    (SELECT count(*) FROM settings WHERE key = 'change_log.pruned_through')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(
        gallery_db::changelog::latest_seq(&fresh).unwrap(),
        ChangeSeq(0)
    );
    // An upgrade without hidden media changes nothing either.
    let mut plain = Connection::open_in_memory().unwrap();
    apply_pragmas(&plain, Access::ReadWrite, std::time::Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut plain, &old, Timestamp::from_unix_ms(NOW)).unwrap();
    plain
        .execute_batch(&format!(
            "INSERT INTO change_log (entity, entity_id, op, at) VALUES ('tag', 2, 'insert', {NOW});"
        ))
        .unwrap();
    gallery_db::migrate(&mut plain, &all, Timestamp::from_unix_ms(NOW)).unwrap();
    assert_eq!(
        gallery_db::changelog::latest_seq(&plain).unwrap(),
        ChangeSeq(1)
    );
}

/// Upgrading from the first hidden-media release (places with restricted inserts):
/// only places demonstrably public count as announced — a place known only from a
/// hidden item is announced once that item is unhidden.
#[test]
fn upgrade_announces_only_demonstrably_public_places() {
    use gallery_db::MigrationSet;
    use gallery_types::api::media::UpdateMediaRequest;

    // The schema of e37a26f: core 3, library 4, geo 3, faces 7.
    let before = |set: &MigrationSet| -> MigrationSet {
        let keep = match set.namespace {
            "library" => 4,
            "geo" => 3,
            _ => set.migrations.len(),
        };
        MigrationSet {
            namespace: set.namespace,
            migrations: &set.migrations[..keep],
        }
    };
    let all = gallery_server::migrations();
    let old: Vec<MigrationSet> = all.iter().map(before).collect();
    let mut conn = Connection::open_in_memory().unwrap();
    apply_pragmas(&conn, Access::ReadWrite, std::time::Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut conn, &old, Timestamp::from_unix_ms(NOW)).unwrap();
    // 1: created for a hidden item (restricted insert); 2: inserted publicly, no media
    // now; 3: no log row, a visible item there.
    conn.execute_batch(&format!(
        "INSERT INTO roots (path, kind, created_at) VALUES ('/srv/photos', 'library', {NOW});
         INSERT INTO places (id, geoname_id, name, country, lat, lon) VALUES
           (1, 100, 'Hidden', 'XX', 10.0, 20.0), (2, 101, 'Public', 'XX', 10.0, 20.0),
           (3, 102, 'Listed', 'XX', 10.0, 20.0);
         INSERT INTO media (id, kind, root_id, rel_path, file_name, size, format, imported_at,
                            hidden, place_id)
           VALUES (1, 'photo', 1, 'h.jpg', 'h.jpg', 1, 'jpeg', {NOW}, 1, 1),
                  (2, 'photo', 1, 'v.jpg', 'v.jpg', 1, 'jpeg', {NOW}, 0, 3);
         INSERT INTO change_log (entity, entity_id, op, at, vis) VALUES
           ('place', 1, 'insert', {NOW}, 1), ('place', 2, 'insert', {NOW}, 0);"
    ))
    .unwrap();
    gallery_db::migrate(&mut conn, &all, Timestamp::from_unix_ms(NOW)).unwrap();
    let announced = |conn: &Connection| -> Vec<bool> {
        conn.prepare("SELECT announced FROM places ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(announced(&conn), [false, true, true]);
    // Unhiding the item announces its place.
    let r = UpdateMediaRequest {
        hidden: Some(false),
        ..UpdateMediaRequest::default()
    };
    gallery_library::media::update(
        &conn,
        gallery_types::MediaId(1),
        &r,
        &jiff::tz::TimeZone::UTC,
        gallery_types::Visibility::All,
        Timestamp::from_unix_ms(NOW),
    )
    .unwrap();
    assert_eq!(announced(&conn), [true, true, true]);
    let public_inserts: i64 = conn
        .query_row(
            "SELECT count(*) FROM change_log WHERE entity = 'place' AND entity_id = 1 \
             AND op = 'insert' AND vis = 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(public_inserts, 1);
}
