//! Shotwell import mapping (phase 3c) end to end: synthetic Shotwell databases from
//! `tests/fixtures/shotwell`, imported into a temporary `gallery.db`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gallery_db::rusqlite::{self, Connection, params};
use gallery_db::{Access, Migration, MigrationSet};
use gallery_library::import::shotwell::{
    self, ImportConfig, ImportError, ImportReport, PathMapping, Prepared,
};
use gallery_types::Timestamp;
use tempfile::TempDir;

const NOW: Timestamp = Timestamp::from_unix_ms(1_764_400_000_000);
const LATER: Timestamp = Timestamp::from_unix_ms(1_764_500_000_000);

const AUTH: MigrationSet = MigrationSet {
    namespace: "auth",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../gallery-auth/migrations/auth/0001_init.sql"),
    }],
};

const FACES: MigrationSet = MigrationSet {
    namespace: "faces",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../gallery-faces/migrations/faces/0001_init.sql"),
    }],
};

const INGEST: MigrationSet = MigrationSet {
    namespace: "ingest",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../migrations/ingest/0001_init.sql"),
    }],
};

fn migrations() -> Vec<MigrationSet> {
    vec![
        gallery_db::CORE_MIGRATIONS,
        AUTH,
        gallery_library::MIGRATIONS,
        INGEST,
        gallery_library::geo::MIGRATIONS,
        FACES,
    ]
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/shotwell")
        .join(name);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Valid hex MD5s for rows the fixture gives placeholder digests.
const MD5_FIXES: &str = "
UPDATE PhotoTable SET md5 = printf('%032x', id) WHERE id <> 1;
UPDATE VideoTable SET md5 = printf('%032x', 1000 + id);
UPDATE TombstoneTable SET md5 = printf('%032x', 2000 + id) WHERE md5 IS NOT NULL;
";

struct Env {
    dir: TempDir,
    photo_db: PathBuf,
    gallery_db: PathBuf,
}

impl Env {
    /// Schema-20 fixture (+ `extra` SQL), files on disk for every media path except the
    /// offline screenshot and the MTS clip.
    fn new(extra: &str) -> Env {
        Self::with(&[
            &fixture("schema20.sql"),
            &fixture("data20.sql"),
            MD5_FIXES,
            extra,
        ])
    }

    fn with(scripts: &[&str]) -> Env {
        let dir = TempDir::new().unwrap();
        let photo_db = dir.path().join("photo.db");
        let conn = Connection::open(&photo_db).unwrap();
        for s in scripts {
            conn.execute_batch(s).unwrap();
        }
        let mut paths: Vec<String> = Vec::new();
        for table in ["PhotoTable", "VideoTable"] {
            let mut stmt = conn
                .prepare(&format!("SELECT CAST(filename AS BLOB) FROM {table}"))
                .unwrap();
            for p in stmt.query_map([], |r| r.get::<_, Vec<u8>>(0)).unwrap() {
                if let Ok(s) = String::from_utf8(p.unwrap()) {
                    paths.push(s);
                }
            }
        }
        let mut stmt = conn
            .prepare("SELECT filepath FROM BackingPhotoTable")
            .unwrap();
        for p in stmt.query_map([], |r| r.get::<_, String>(0)).unwrap() {
            paths.push(p.unwrap());
        }
        drop(stmt);
        drop(conn);
        let env = Env {
            photo_db,
            gallery_db: dir.path().join("data/gallery.db"),
            dir,
        };
        std::fs::create_dir_all(env.dir.path().join("data")).unwrap();
        for p in paths {
            if p.ends_with("screenshot.png") || p.ends_with(".MTS") {
                continue;
            }
            let local = env.local(&p);
            std::fs::create_dir_all(local.parent().unwrap()).unwrap();
            std::fs::write(&local, b"x").unwrap();
        }
        env
    }

    fn photos(&self) -> PathBuf {
        self.dir.path().join("photos")
    }

    /// Where a Shotwell path lives in this test (the path map below).
    fn local(&self, p: &str) -> PathBuf {
        for (from, to) in self.map_pairs() {
            if let Some(rest) = p.strip_prefix(&from) {
                return PathBuf::from(format!("{}{rest}", to.display()));
            }
        }
        PathBuf::from(p)
    }

    fn map_pairs(&self) -> Vec<(String, PathBuf)> {
        vec![
            ("/srv/photos".into(), self.photos()),
            ("/mnt/elsewhere".into(), self.dir.path().join("elsewhere")),
            ("/var/lib/shotwell-dev".into(), self.dir.path().join("dev")),
        ]
    }

    fn config(&self) -> ImportConfig {
        ImportConfig {
            library_roots: vec![self.photos()],
            path_map: self
                .map_pairs()
                .into_iter()
                .map(|(from, to)| PathMapping {
                    from: PathBuf::from(from),
                    to,
                })
                .collect(),
            timezone: Some("Europe/Moscow".into()),
            chunk_size: 3,
            temp_dir: Some(self.dir.path().join("tmp")),
        }
    }

    fn prepare(&self) -> Prepared {
        shotwell::prepare(&self.photo_db, &self.config()).unwrap()
    }

    fn open(&self) -> Connection {
        let mut conn = gallery_db::open_connection(
            &self.gallery_db,
            Access::ReadWrite,
            Duration::from_secs(5),
        )
        .unwrap();
        gallery_db::migrate(&mut conn, &migrations(), NOW).unwrap();
        conn
    }

    fn import_at(&self, now: Timestamp) -> ImportReport {
        let prepared = self.prepare();
        let mut conn = self.open();
        shotwell::apply(&mut conn, &prepared, now, &mut |_| {}).unwrap()
    }

    fn import(&self) -> ImportReport {
        self.import_at(NOW)
    }

    fn shotwell(&self, sql: &str) {
        Connection::open(&self.photo_db)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}

fn q<T: rusqlite::types::FromSql>(conn: &Connection, sql: &str) -> T {
    conn.query_row(sql, [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn media_id(conn: &Connection, kind: &str, sw: i64) -> i64 {
    conn.query_row(
        "SELECT id FROM media WHERE shotwell_kind = ?1 AND shotwell_id = ?2",
        params![kind, sw],
        |r| r.get(0),
    )
    .unwrap_or_else(|e| panic!("{kind} {sw}: {e}"))
}

fn tag_paths_of(conn: &Connection, media: i64) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "WITH RECURSIVE up(id, path, parent) AS ( \
                 SELECT t.id, t.name, t.parent_id FROM tags t \
                 JOIN media_tags mt ON mt.tag_id = t.id WHERE mt.media_id = ?1 \
               UNION ALL SELECT up.id, p.name || '/' || up.path, p.parent_id \
                 FROM up JOIN tags p ON p.id = up.parent) \
             SELECT '/' || path FROM up WHERE parent IS NULL ORDER BY 1",
        )
        .unwrap();
    stmt.query_map([media], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn table_counts(conn: &Connection) -> BTreeMap<&'static str, i64> {
    [
        "media",
        "media_files",
        "media_tags",
        "tags",
        "events",
        "import_rolls",
        "persons",
        "faces",
        "saved_searches",
        "ignored_hashes",
        "shotwell_map",
        "change_log",
        "roots",
        "jobs",
    ]
    .into_iter()
    .map(|t| (t, q(conn, &format!("SELECT count(*) FROM {t}"))))
    .collect()
}

fn stats(r: &ImportReport, name: &str) -> shotwell::EntityStats {
    *r.counts
        .entries()
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, s)| *s)
        .unwrap()
}

#[test]
fn full_import_of_the_schema20_fixture() {
    let env = Env::new("");
    let r = env.import();
    let conn = env.open();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert!(!r.dry_run);
    assert_eq!(r.schema_version, Some(20));

    // Counts per entity.
    let s = |n| {
        let s = stats(&r, n);
        (s.read, s.inserted, s.skipped, s.unmapped)
    };
    assert_eq!(s("photos"), (16, 15, 0, 1));
    assert_eq!(s("videos"), (4, 4, 0, 0));
    assert_eq!(s("backing_photos"), (5, 4, 1, 0));
    assert_eq!(s("import_rolls"), (6, 6, 0, 0));
    assert_eq!(s("events"), (6, 6, 0, 0));
    assert_eq!(s("tags"), (14, 13, 0, 1));
    assert_eq!(s("synthesized_tags"), (1, 1, 0, 0));
    assert_eq!(s("persons"), (3, 3, 0, 0));
    assert_eq!(s("faces"), (7, 4, 0, 3));
    assert_eq!(s("saved_searches"), (4, 3, 0, 1));
    assert_eq!(s("tombstones"), (3, 2, 1, 0));
    let att = stats(&r, "tag_attachments");
    assert_eq!(att.read, att.inserted);
    assert_eq!(
        att.read as i64,
        q::<i64>(&conn, "SELECT count(*) FROM media_tags")
    );

    // Exactly the planted rows are unmapped: the reader's 7 plus the non-UTF-8 name.
    let mut unmapped: Vec<(&str, Option<i64>)> =
        r.unmapped.iter().map(|f| (f.table, f.row_id)).collect();
    unmapped.sort();
    assert_eq!(
        unmapped,
        vec![
            ("FaceLocationTable", Some(4)),
            ("FaceLocationTable", Some(5)),
            ("FaceLocationTable", Some(6)),
            ("PhotoTable", Some(14)),
            ("SavedSearchDBTable", Some(4)),
            ("SavedSearchDBTable_Text", Some(8)),
            ("SavedSearchDBTable_Text", Some(9)),
            ("TagTable", Some(13)),
        ]
    );

    // Plain photo: root split, times through Europe/Moscow, md5, title.
    let p1 = media_id(&conn, "photo", 1);
    let row: (String, String, i64, String, Option<i64>, Vec<u8>, String, i64) = conn
        .query_row(
            "SELECT m.rel_path, r.path, m.taken_utc, m.taken_local, m.taken_offset_min, m.md5, \
                    m.title, m.rating FROM media m JOIN roots r ON r.id = m.root_id WHERE m.id = ?1",
            [p1],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(row.0, "2019/07/14/IMG_0001.jpg");
    assert_eq!(PathBuf::from(&row.1), env.photos());
    assert_eq!(row.2, 1_563_090_000_000);
    assert_eq!(row.3, "2019-07-14T10:40:00");
    assert_eq!(row.4, None);
    assert_eq!(row.5.len(), 16);
    assert_eq!((row.6.as_str(), row.7), ("Красная площадь", 3));
    let (sha, imported, mtime, roll_start): (Option<Vec<u8>>, i64, i64, i64) = conn
        .query_row(
            "SELECT m.sha256, m.imported_at, m.file_mtime, r.started_at FROM media m \
             JOIN import_rolls r ON r.id = m.import_roll_id WHERE m.id = ?1",
            [p1],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(sha, None);
    assert_eq!(
        (imported, mtime, roll_start),
        (1_563_100_001_000, 1_563_100_500_000, 1_563_100_000_000)
    );
    assert_eq!(
        tag_paths_of(&conn, p1),
        vec!["/Bad", "/Legacy", "/Люди/Аня", "/Места/Москва"]
    );

    // Edited photo: edits document, external edit is the current file, flagged.
    let p2 = media_id(&conn, "photo", 2);
    let (edits, flagged, orientation, current_role): (String, bool, i64, String) = conn
        .query_row(
            "SELECT m.edits_json, m.flagged, m.orientation, f.role FROM media m \
             JOIN media_files f ON f.id = m.current_file_id WHERE m.id = ?1",
            [p2],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert!(flagged);
    assert_eq!(orientation, 1);
    assert_eq!(current_role, "edited");
    let e: gallery_types::Edits = serde_json::from_str(&edits).unwrap();
    e.validate().unwrap();
    assert_eq!(
        e.orientation,
        Some(gallery_types::media::Orientation::RightTop)
    );
    assert_eq!(e.straighten_deg, Some(2.25));
    assert_eq!(e.redeye.len(), 2);
    assert_eq!(e.basis.map(|b| (b.width, b.height)), Some((4000, 3000)));
    let crop = e.crop.unwrap();
    assert_eq!(
        (crop.left, crop.top, crop.right, crop.bottom),
        (0, 191, 3196, 2385)
    );
    let a = e.adjustments.unwrap();
    assert_eq!(
        (a.exposure, a.highlights, a.shadows, a.saturation, a.tint),
        (0.0, -4.0, 4.0, 1.5, -2.0)
    );
    assert_eq!((a.expansion.black, a.expansion.white), (0, 225));
    assert!(
        r.lossy.iter().any(|f| f.table == "PhotoTable"
            && f.row_id == Some(2)
            && f.message.contains("shadows=4,77419")),
        "comma decimals keep the original text"
    );

    // RAW with three developments, developer CAMERA.
    let p3 = media_id(&conn, "photo", 3);
    let (format, developer, cur_dev): (String, String, String) = conn
        .query_row(
            "SELECT m.format, m.developer, f.developer FROM media m \
             JOIN media_files f ON f.id = m.current_file_id WHERE m.id = ?1",
            [p3],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (format.as_str(), developer.as_str(), cur_dev.as_str()),
        ("raw", "camera", "camera")
    );
    let devs: Vec<String> = conn
        .prepare("SELECT developer FROM media_files WHERE media_id = ?1 AND role = 'raw_development' ORDER BY developer")
        .unwrap()
        .query_map([p3], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(devs, vec!["camera", "embedded", "shotwell"]);

    // RAW developer SHOTWELL without a development file.
    let p4 = media_id(&conn, "photo", 4);
    let cur4: Option<i64> = q(
        &conn,
        &format!("SELECT current_file_id FROM media WHERE id = {p4}"),
    );
    assert_eq!(cur4, None);
    assert!(
        r.lossy
            .iter()
            .any(|f| f.row_id == Some(4) && f.message.contains("no development file"))
    );
    assert_eq!(
        tag_paths_of(&conn, p4),
        vec!["/Люди/Аня/Детство"],
        "only the deepest attachment is stored"
    );

    // Legacy flags: hidden → rejected, and rejected is imported hidden; favourite → 5
    // stars.
    let h: (i64, bool) = conn
        .query_row(
            "SELECT rating, hidden FROM media WHERE id = ?1",
            [media_id(&conn, "photo", 5)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(h, (-1, true));
    let fav: i64 = q(
        &conn,
        &format!(
            "SELECT rating FROM media WHERE id = {}",
            media_id(&conn, "photo", 6)
        ),
    );
    assert_eq!(fav, 5);

    // Trashed photo: trashed now, membership from backlinks.
    let p7 = media_id(&conn, "photo", 7);
    let (trashed, event_name): (i64, String) = conn
        .query_row(
            "SELECT m.trashed_at, e.name FROM media m JOIN events e ON e.id = m.event_id WHERE m.id = ?1",
            [p7],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(trashed, NOW.as_unix_ms());
    assert_eq!(event_name, "Отпуск в Москве");
    assert_eq!(tag_paths_of(&conn, p7), vec!["/Люди"]);

    // Offline: missing file.
    let p8 = media_id(&conn, "photo", 8);
    let (offline, fmt): (bool, String) = conn
        .query_row(
            "SELECT offline, format FROM media WHERE id = ?1",
            [p8],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(offline);
    assert_eq!(fmt, "png");
    assert!(r.missing_files.iter().any(|f| f.row_id == Some(8)));
    let formats: Vec<String> = (9..=12)
        .map(|i| {
            q(
                &conn,
                &format!(
                    "SELECT format FROM media WHERE id = {}",
                    media_id(&conn, "photo", i)
                ),
            )
        })
        .collect();
    assert_eq!(formats, vec!["tiff", "bmp", "gif", "heif"]);
    let p12: (i64, Option<i64>) = conn
        .query_row(
            "SELECT rating, import_roll_id FROM media WHERE id = ?1",
            [media_id(&conn, "photo", 12)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(p12, (5, None));

    // Outside every root: extra roots registered.
    let p13_root: (String, String) = conn
        .query_row(
            "SELECT r.path, r.kind FROM media m JOIN roots r ON r.id = m.root_id WHERE m.id = ?1",
            [media_id(&conn, "photo", 13)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(PathBuf::from(&p13_root.0), env.dir.path().join("elsewhere"));
    assert_eq!(p13_root.1, "companion");
    assert_eq!(r.extra_roots.len(), 2);
    assert!(
        r.outside_roots
            .iter()
            .any(|f| f.table == "BackingPhotoTable" && f.row_id == Some(3))
    );

    // Videos.
    let v1 = media_id(&conn, "video", 1);
    let v: (String, i64, String, String) = conn
        .query_row(
            "SELECT format, duration_ms, title, comment FROM media WHERE id = ?1",
            [v1],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert_eq!(
        v,
        ("mp4".into(), 33_400, "Салют".into(), "с балкона".into())
    );
    assert_eq!(tag_paths_of(&conn, v1), vec!["/Места/Москва"]);
    let v2 = media_id(&conn, "video", 2);
    assert_eq!(tag_paths_of(&conn, v2), vec!["/Summer"]);
    let v3: (bool, bool, String) = conn
        .query_row(
            "SELECT flagged, offline, format FROM media WHERE id = ?1",
            [media_id(&conn, "video", 3)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(v3, (true, true, "mts".into()));
    let v4: (String, i64, Option<i64>) = conn
        .query_row(
            "SELECT format, rating, taken_utc FROM media WHERE id = ?1",
            [media_id(&conn, "video", 4)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(v4, ("avi".into(), -1, None));

    // Events: covers incl. the legacy primary_photo_id and a video cover.
    let cover = |sw: i64| -> Option<i64> {
        conn.query_row(
            "SELECT primary_media_id FROM events WHERE shotwell_id = ?1",
            [sw],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(cover(1), Some(p1));
    assert_eq!(cover(2), Some(p3));
    assert_eq!(cover(3), Some(v1));
    assert_eq!(cover(4), None);
    let e1: (String, String, bool) = conn
        .query_row(
            "SELECT name, comment, auto FROM events WHERE shotwell_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(e1, ("Отпуск в Москве".into(), "Лето 2019".into(), false));
    let unnamed: Option<String> = q(&conn, "SELECT name FROM events WHERE shotwell_id = 2");
    assert_eq!(unnamed, None);
    let e1_members: i64 = q(
        &conn,
        "SELECT count(*) FROM media m JOIN events e ON e.id = m.event_id WHERE e.shotwell_id = 1",
    );
    assert_eq!(e1_members, 5, "photos 1, 2, 7 (backlink), 8 and video 1");

    // Tags: tree with the synthesised parent, merged Dup rows, normalised names.
    let paths: Vec<String> = conn
        .prepare(
            "WITH RECURSIVE p(id, path) AS (SELECT id, '/' || name FROM tags WHERE parent_id IS NULL \
             UNION ALL SELECT t.id, p.path || '/' || t.name FROM tags t JOIN p ON t.parent_id = p.id) \
             SELECT path FROM p ORDER BY path",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        paths,
        vec![
            "/Bad",
            "/Dup",
            "/Empty",
            "/Legacy",
            "/Orphan",
            "/Orphan/Child",
            "/Padded",
            "/Summer",
            "/Люди",
            "/Люди/Аня",
            "/Люди/Аня/Детство",
            "/Места",
            "/Места/Москва"
        ]
    );
    assert!(r.notes.iter().any(|f| f.message.contains("/Orphan")));

    // People and faces in the oriented space.
    let persons: i64 = q(&conn, "SELECT count(*) FROM persons");
    assert_eq!(persons, 3);
    let (x, y, w, h, state, source): (f64, f64, f64, f64, String, String) = conn
        .query_row(
            "SELECT f.box_x, f.box_y, f.box_w, f.box_h, f.state, f.source FROM faces f \
             JOIN persons p ON p.id = f.person_id WHERE f.media_id = ?1 AND p.name = 'Аня'",
            [p4],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    let close = |a: f64, b: f64| (a - b).abs() < 1e-9;
    assert!(
        close(x, 0.32) && close(y, 0.70) && close(w, 0.16) && close(h, 0.10),
        "{x} {y} {w} {h}"
    );
    assert_eq!((state.as_str(), source.as_str()), ("confirmed", "shotwell"));

    // Saved searches.
    let all: String = q(
        &conn,
        "SELECT query_json FROM saved_searches WHERE name = 'Все условия'",
    );
    let v: serde_json::Value = serde_json::from_str(&all).unwrap();
    assert_eq!(v["op"], "all");
    let ops: Vec<String> = v["of"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["op"].as_str().unwrap_or("").to_owned())
        .collect();
    assert_eq!(ops.iter().filter(|o| *o == "text").count(), 7);
    assert!(all.contains("\"modified_by\""), "{all}");
    assert!(all.contains("\"between\""), "{all}");
    let none: String = q(
        &conn,
        "SELECT query_json FROM saved_searches WHERE name = 'Not flagged'",
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&none).unwrap(),
        serde_json::json!({"op": "not", "of": {"op": "any", "of": [{"op": "flagged", "value": false}]}})
    );

    // Tombstones.
    let ignored: i64 = q(
        &conn,
        "SELECT count(*) FROM ignored_hashes WHERE reason = 'shotwell_tombstone' AND length(md5) = 16",
    );
    assert_eq!(ignored, 2);

    // The SHA-256 backfill is queued once.
    let jobs: i64 = q(
        &conn,
        "SELECT count(*) FROM jobs WHERE kind = 'sha256_backfill' AND state = 'queued'",
    );
    assert_eq!(jobs, 1);
    // Every video whose file is there gets a probe (Shotwell keeps no rotation);
    // photos keep Shotwell's dimensions and orientation and get none.
    let probes: i64 = q(
        &conn,
        "SELECT count(*) FROM jobs j JOIN media m ON j.key = 'media:' || m.id \
         WHERE j.kind = 'video_probe' AND j.state = 'queued' AND m.kind = 'video'",
    );
    let videos_on_disk: i64 = q(
        &conn,
        "SELECT count(*) FROM media WHERE kind = 'video' AND offline = 0",
    );
    assert!(videos_on_disk > 0);
    assert_eq!(probes, videos_on_disk);
    assert_eq!(
        q::<i64>(
            &conn,
            "SELECT count(*) FROM jobs WHERE kind = 'video_probe'"
        ),
        probes
    );
    assert_eq!(r.jobs_enqueued as i64, 1 + probes);

    // The report serialises.
    let json = serde_json::to_value(&r).unwrap();
    assert_eq!(json["counts"]["photos"]["inserted"], 15);
}

/// Items listed per origin (hidden and trashed included) and the number of media rows.
fn origins(conn: &Connection) -> (BTreeMap<&'static str, usize>, usize) {
    use gallery_library::query::{self, MediaFilter};
    use gallery_types::api::media::{HiddenFilter, MediaSort, SortOrder};
    use gallery_types::{MediaOrigin, SearchQuery};
    let mut out = BTreeMap::new();
    for origin in MediaOrigin::ALL {
        let mut n = 0;
        for trash in [false, true] {
            let filter = MediaFilter {
                trash,
                hidden: HiddenFilter::Include,
                ..MediaFilter::search(SearchQuery::Origin {
                    origin: *origin,
                    device: None,
                })
            };
            n += query::list(conn, &filter, MediaSort::Taken, SortOrder::Asc, 500, None)
                .unwrap()
                .items
                .len();
        }
        out.insert(origin.as_str(), n);
    }
    (out, q::<i64>(conn, "SELECT count(*) FROM media") as usize)
}

#[test]
fn rerun_is_a_no_op() {
    let env = Env::new("");
    env.import();
    let conn = env.open();
    let before = table_counts(&conn);
    // Every imported item reads `shotwell`.
    let (by_origin, total) = origins(&conn);
    assert!(total > 0);
    assert_eq!(by_origin["shotwell"], total, "{by_origin:?}");
    let map_before: Vec<(String, i64, String, i64, String)> = conn
        .prepare("SELECT source_table, shotwell_id, shotwell_key, entity_id, imported_fingerprint FROM shotwell_map ORDER BY 1, 2, 3")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    drop(conn);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    for (name, s) in r.counts.entries() {
        assert_eq!((s.inserted, s.updated), (0, 0), "{name}: {s:?}");
    }
    assert!(
        r.kept_server_changes.is_empty(),
        "{:?}",
        r.kept_server_changes
    );
    let conn = env.open();
    assert_eq!(table_counts(&conn), before);
    assert_eq!(
        origins(&conn),
        (by_origin, total),
        "the re-run changed no origin"
    );
    let map_after: Vec<(String, i64, String, i64, String)> = conn
        .prepare("SELECT source_table, shotwell_id, shotwell_key, entity_id, imported_fingerprint FROM shotwell_map ORDER BY 1, 2, 3")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(map_after, map_before);
}

#[test]
fn rerun_keeps_server_changes_and_applies_shotwell_changes() {
    let env = Env::new("");
    env.import();
    let conn = env.open();
    let p1 = media_id(&conn, "photo", 1);
    let p2 = media_id(&conn, "photo", 2);
    let p6 = media_id(&conn, "photo", 6);
    // Server-side edits.
    conn.execute_batch(&format!(
        "UPDATE media SET title = 'Server title', rating = 1 WHERE id = {p1};
         DELETE FROM media_tags WHERE media_id = {p1} AND tag_id = (SELECT id FROM tags WHERE name = 'Legacy');
         UPDATE events SET name = 'Server event' WHERE shotwell_id = 1;
         UPDATE tags SET name = 'Places', name_key = 'places' WHERE name = 'Места';
         UPDATE media SET edits_json = NULL WHERE id = {p2};"
    ))
    .unwrap();
    drop(conn);
    // Shotwell-side edits of the same fields and of others.
    env.shotwell(
        "UPDATE PhotoTable SET title = 'Shotwell title', rating = 4, comment = 'new comment' WHERE id = 1;
         UPDATE PhotoTable SET title = 'Only Shotwell', flags = 16 WHERE id = 6;
         UPDATE EventTable SET name = 'Shotwell event', comment = 'c2' WHERE id = 1;
         UPDATE TagTable SET name = '/Места/Moscow' WHERE id = 2;
         UPDATE TagTable SET photo_id_list = 'thumb0000000000000001,thumb0000000000000006,' WHERE id = 5;
         UPDATE PhotoTable SET transformations = '[straighten]\nangle=1.5\n' WHERE id = 2;",
    );
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    let conn = env.open();
    let (title, rating, comment): (String, i64, String) = conn
        .query_row(
            "SELECT title, rating, comment FROM media WHERE id = ?1",
            [p1],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((title.as_str(), rating), ("Server title", 1), "server wins");
    assert_eq!(
        comment, "new comment",
        "untouched on the server: Shotwell value applied"
    );
    let (t6, f6): (String, bool) = conn
        .query_row(
            "SELECT title, flagged FROM media WHERE id = ?1",
            [p6],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((t6.as_str(), f6), ("Only Shotwell", true));
    let (ename, ecomment): (String, String) = conn
        .query_row(
            "SELECT name, comment FROM events WHERE shotwell_id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((ename.as_str(), ecomment.as_str()), ("Server event", "c2"));
    // The Shotwell rename of a child applies under the server-renamed parent.
    assert_eq!(
        tag_paths_of(&conn, media_id(&conn, "video", 1)),
        vec!["/Places/Moscow"]
    );
    // Detached on the server stays detached; Summer added in Shotwell is attached.
    let tags1 = tag_paths_of(&conn, p1);
    assert!(!tags1.contains(&"/Legacy".to_owned()), "{tags1:?}");
    assert!(tags1.contains(&"/Summer".to_owned()), "{tags1:?}");
    assert!(tag_paths_of(&conn, p6).contains(&"/Summer".to_owned()));
    // Edits reverted on the server: Shotwell's new edits do not come back.
    let e2: Option<String> = q(
        &conn,
        &format!("SELECT edits_json FROM media WHERE id = {p2}"),
    );
    assert_eq!(e2, None);
    let kept: Vec<_> = r
        .kept_server_changes
        .iter()
        .map(|f| (f.table, f.row_id, f.message.clone()))
        .collect();
    assert!(
        kept.iter().any(|k| k.0 == "PhotoTable"
            && k.1 == Some(1)
            && k.2.contains("title")
            && k.2.contains("rating")),
        "{kept:?}"
    );
    assert!(
        kept.iter()
            .any(|k| k.0 == "EventTable" && k.2.contains("name")),
        "{kept:?}"
    );
    // A further run is quiet again.
    let r2 = env.import_at(LATER);
    for (name, s) in r2.counts.entries() {
        assert_eq!((s.inserted, s.updated), (0, 0), "{name}");
    }
    assert!(
        r2.kept_server_changes.is_empty(),
        "{:?}",
        r2.kept_server_changes
    );
}

#[test]
fn rerun_adds_only_new_shotwell_items() {
    let env = Env::new("");
    env.import();
    let before = table_counts(&env.open());
    env.shotwell(&format!(
        "INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, md5, time_created, flags, rating, file_format, developer) VALUES
           (17, '/srv/photos/2021/new.jpg', 10, 10, 10, 1630000000, 1630000000, 1, 1, 1630000000, 6, '{:032x}', 1630000001, 0, 2, 0, 'CAMERA');
         INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES (15, '/Места/Сочи', 'thumb0000000000000011,', 1630000002);
         INSERT INTO EventTable (id, name, primary_photo_id, time_created, primary_source_id, comment) VALUES (7, 'New event', -1, 1630000003, 'thumb0000000000000011', NULL);
         UPDATE PhotoTable SET event_id = 7 WHERE id = 17;",
        17
    ));
    let f = env.local("/srv/photos/2021/new.jpg");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, b"y").unwrap();
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(stats(&r, "photos").inserted, 1);
    assert_eq!(stats(&r, "photos").updated, 0);
    assert_eq!(stats(&r, "tags").inserted, 1);
    assert_eq!(stats(&r, "events").inserted, 1);
    assert_eq!(stats(&r, "import_rolls").inserted, 1);
    assert_eq!(stats(&r, "tag_attachments").inserted, 1);
    assert_eq!(
        r.jobs_enqueued, 0,
        "the backfill job is still queued from the first run"
    );
    let conn = env.open();
    let after = table_counts(&conn);
    for (t, d) in [
        ("media", 1),
        ("tags", 1),
        ("events", 1),
        ("import_rolls", 1),
        ("media_tags", 1),
    ] {
        assert_eq!(after[t] - before[t], d, "{t}");
    }
    let p17 = media_id(&conn, "photo", 17);
    assert_eq!(tag_paths_of(&conn, p17), vec!["/Места/Сочи"]);
    let cover: i64 = q(
        &conn,
        "SELECT primary_media_id FROM events WHERE shotwell_id = 7",
    );
    assert_eq!(cover, p17);
}

fn hidden_rating(conn: &Connection, kind: &str, sw: i64) -> (bool, i64) {
    conn.query_row(
        "SELECT hidden, rating FROM media WHERE id = ?1",
        [media_id(conn, kind, sw)],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

fn dry_run_at(env: &Env, now: Timestamp) -> ImportReport {
    shotwell::dry_run(
        &env.prepare(),
        &env.gallery_db,
        &migrations(),
        &env.dir.path().join("tmp"),
        now,
        &mut |_| {},
    )
    .unwrap()
}

/// The counts and rejected counters a dry run must reproduce exactly.
fn outcome(r: &ImportReport) -> (shotwell::ImportCounts, usize, usize) {
    (r.counts.clone(), r.rejected_hidden, r.rejected_unhidden)
}

/// Photo 5 carries the legacy hidden bit, photo 9 an explicit −1, video 1 a −1 (video
/// 4 is rejected in the fixture itself).
const REJECTED: &str = "UPDATE PhotoTable SET rating = -1 WHERE id = 9;
                        UPDATE VideoTable SET rating = -1 WHERE id = 1;";

#[test]
fn rejected_media_are_imported_hidden() {
    let env = Env::new(REJECTED);
    let dry = dry_run_at(&env, NOW);
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(outcome(&dry), outcome(&r), "dry run counts as the real run");
    assert_eq!((r.rejected_hidden, r.rejected_unhidden), (4, 0));
    assert!(
        r.summary()
            .contains("rejected in Shotwell: 4 hidden, 0 unhidden")
    );
    let conn = env.open();
    assert_eq!(hidden_rating(&conn, "photo", 5), (true, -1), "legacy bit");
    assert_eq!(hidden_rating(&conn, "photo", 9), (true, -1), "explicit -1");
    assert_eq!(hidden_rating(&conn, "video", 1), (true, -1), "video -1");
    assert_eq!(hidden_rating(&conn, "video", 4), (true, -1));
    assert_eq!(hidden_rating(&conn, "photo", 1), (false, 3));
    let hidden: i64 = q(&conn, "SELECT count(*) FROM media WHERE hidden");
    assert_eq!(hidden, 4);
    drop(conn);
    // A re-run is quiet.
    let r = env.import_at(LATER);
    for (name, s) in r.counts.entries() {
        assert_eq!((s.inserted, s.updated), (0, 0), "{name}: {s:?}");
    }
    assert_eq!((r.rejected_hidden, r.rejected_unhidden), (0, 0));
}

#[test]
fn an_import_from_before_hidden_was_merged_converges() {
    let env = Env::new(REJECTED);
    env.import();
    let conn = env.open();
    // What an earlier version left: rejected rows visible, no `hidden` in the
    // fingerprint. Photo 9 was also re-rated on the server since.
    conn.execute_batch(&format!(
        "UPDATE shotwell_map SET imported_fingerprint = json_remove(imported_fingerprint, '$.hidden') \
             WHERE source_table IN ('PhotoTable', 'VideoTable');
         UPDATE media SET hidden = 0;
         UPDATE media SET rating = 3 WHERE id = {};",
        media_id(&conn, "photo", 9)
    ))
    .unwrap();
    drop(conn);
    let dry = dry_run_at(&env, LATER);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(outcome(&dry), outcome(&r), "dry run counts as the real run");
    assert_eq!((r.rejected_hidden, r.rejected_unhidden), (3, 0));
    assert_eq!(stats(&r, "photos").updated, 1, "{:?}", r.counts.photos);
    assert_eq!(stats(&r, "videos").updated, 2, "{:?}", r.counts.videos);
    let conn = env.open();
    assert_eq!(hidden_rating(&conn, "photo", 5), (true, -1));
    assert_eq!(hidden_rating(&conn, "video", 1), (true, -1));
    assert_eq!(
        hidden_rating(&conn, "photo", 9),
        (false, 3),
        "re-rated on the server: stays visible"
    );
    assert!(
        r.kept_server_changes.iter().any(|f| f.table == "PhotoTable"
            && f.row_id == Some(9)
            && f.message.contains("hidden")),
        "{:?}",
        r.kept_server_changes
    );
    drop(conn);
    // Converged: the next run changes nothing and reports nothing.
    let r = env.import_at(LATER);
    for (name, s) in r.counts.entries() {
        assert_eq!((s.inserted, s.updated), (0, 0), "{name}: {s:?}");
    }
    assert!(
        r.kept_server_changes.is_empty(),
        "{:?}",
        r.kept_server_changes
    );
}

#[test]
fn server_unhide_wins_and_shotwell_unreject_unhides() {
    let env = Env::new(REJECTED);
    env.import();
    let conn = env.open();
    // An admin unhid photo 5 on the server.
    conn.execute(
        "UPDATE media SET hidden = 0 WHERE id = ?1",
        [media_id(&conn, "photo", 5)],
    )
    .unwrap();
    drop(conn);
    // Shotwell un-rejects photo 9 and the video; rejects photo 1.
    env.shotwell(
        "UPDATE PhotoTable SET rating = 2 WHERE id = 9;
         UPDATE VideoTable SET rating = 0 WHERE id = 1;
         UPDATE PhotoTable SET rating = -1 WHERE id = 1;",
    );
    let dry = dry_run_at(&env, LATER);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(outcome(&dry), outcome(&r), "dry run counts as the real run");
    assert_eq!((r.rejected_hidden, r.rejected_unhidden), (1, 2));
    let conn = env.open();
    assert_eq!(hidden_rating(&conn, "photo", 5), (false, -1), "server wins");
    assert_eq!(hidden_rating(&conn, "photo", 9), (false, 2));
    assert_eq!(hidden_rating(&conn, "video", 1), (false, 0));
    assert_eq!(hidden_rating(&conn, "photo", 1), (true, -1));
    // A later server-side rating change does not hide anything.
    conn.execute(
        "UPDATE media SET rating = -1 WHERE id = ?1",
        [media_id(&conn, "photo", 9)],
    )
    .unwrap();
    drop(conn);
    let r = env.import_at(LATER);
    assert_eq!((r.rejected_hidden, r.rejected_unhidden), (0, 0));
    assert_eq!(hidden_rating(&env.open(), "photo", 9), (false, -1));
}

#[test]
fn adopted_row_rejected_in_shotwell_becomes_hidden() {
    let env = Env::new("UPDATE PhotoTable SET rating = -1 WHERE id IN (9, 10);");
    let conn = env.open();
    let root = gallery_library::roots::ensure_root(
        &conn,
        &env.photos(),
        gallery_library::roots::RootKind::Library,
        NOW,
    )
    .unwrap();
    let mut f = gallery_library::testing::MediaFixture::new(root, "scans/scan.tif");
    f.format = gallery_types::media::MediaFormat::Tiff;
    let existing = f.insert(&conn, NOW).unwrap();
    // A second adopted row whose rating was set on the server stays visible.
    let mut f = gallery_library::testing::MediaFixture::new(root, "scans/old.bmp");
    f.format = gallery_types::media::MediaFormat::Bmp;
    f.rating = 2;
    let rated = f.insert(&conn, NOW).unwrap();
    drop(conn);
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(r.rejected_hidden, 3, "photos 5 and 9, video 4");
    let conn = env.open();
    assert_eq!(media_id(&conn, "photo", 9), existing.0);
    assert_eq!(hidden_rating(&conn, "photo", 9), (true, -1));
    assert_eq!(media_id(&conn, "photo", 10), rated.0);
    assert_eq!(hidden_rating(&conn, "photo", 10), (false, 2));
}

#[test]
fn reused_shotwell_id_creates_a_new_item() {
    let env = Env::new("");
    env.import();
    let conn = env.open();
    let old = media_id(&conn, "photo", 9);
    conn.execute("UPDATE media SET title = 'kept' WHERE id = ?1", [old])
        .unwrap();
    drop(conn);
    // Shotwell deleted photo 9 and gave its id to a newly imported file.
    env.shotwell(
        "DELETE FROM PhotoTable WHERE id = 9;
         INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, md5, time_created, flags, rating, file_format, developer) VALUES
           (9, '/srv/photos/2022/reuse.jpg', 10, 10, 10, 1650000000, 1650000000, 1, 1, 1650000000, 'abababababababababababababababab', 1650000001, 0, 0, 0, 'CAMERA');",
    );
    let f = env.local("/srv/photos/2022/reuse.jpg");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, b"z").unwrap();
    let r = env.import_at(LATER);
    assert_eq!(r.id_reuse.len(), 1, "{:?}", r.id_reuse);
    assert_eq!(stats(&r, "photos").inserted, 1);
    let conn = env.open();
    let new = media_id(&conn, "photo", 9);
    assert_ne!(new, old);
    let rel: String = q(
        &conn,
        &format!("SELECT rel_path FROM media WHERE id = {new}"),
    );
    assert_eq!(rel, "2022/reuse.jpg");
    let (title, sw): (String, Option<i64>) = conn
        .query_row(
            "SELECT title, shotwell_id FROM media WHERE id = ?1",
            [old],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((title.as_str(), sw), ("kept", None));
    // A third run sees no reuse any more.
    let r = env.import_at(LATER);
    assert!(r.id_reuse.is_empty());
    assert_eq!(stats(&r, "photos").inserted, 0);
}

#[test]
fn server_deletions_are_not_recreated() {
    let env = Env::new("");
    env.import();
    let conn = env.open();
    let p10 = media_id(&conn, "photo", 10);
    conn.execute_batch(&format!(
        "DELETE FROM media WHERE id = {p10};
         DELETE FROM tags WHERE name = 'Empty';
         DELETE FROM events WHERE shotwell_id = 6;"
    ))
    .unwrap();
    drop(conn);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(stats(&r, "photos").deleted_on_server, 1);
    assert_eq!(stats(&r, "tags").deleted_on_server, 1);
    assert_eq!(stats(&r, "events").deleted_on_server, 1);
    let conn = env.open();
    let n: i64 = q(
        &conn,
        "SELECT count(*) FROM media WHERE shotwell_kind = 'photo' AND shotwell_id = 10",
    );
    assert_eq!(n, 0);
    let t: i64 = q(&conn, "SELECT count(*) FROM tags WHERE name = 'Empty'");
    assert_eq!(t, 0);
}

#[test]
fn existing_media_row_is_adopted() {
    let env = Env::new("");
    // A reconcile-style row for photo 9's file exists before the first import.
    let conn = env.open();
    let root = gallery_library::roots::ensure_root(
        &conn,
        &env.photos(),
        gallery_library::roots::RootKind::Library,
        NOW,
    )
    .unwrap();
    let mut f = gallery_library::testing::MediaFixture::new(root, "scans/scan.tif");
    f.rating = 2;
    f.format = gallery_types::media::MediaFormat::Tiff;
    let existing = f.insert(&conn, NOW).unwrap();
    drop(conn);
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert!(r.notes.iter().any(|n| n.message.contains("adopted")));
    let conn = env.open();
    assert_eq!(media_id(&conn, "photo", 9), existing.0);
    let rating: i64 = q(
        &conn,
        &format!("SELECT rating FROM media WHERE id = {}", existing.0),
    );
    assert_eq!(rating, 2, "a value set on the server is not overwritten");
    let roll: Option<i64> = q(
        &conn,
        &format!("SELECT import_roll_id FROM media WHERE id = {}", existing.0),
    );
    assert!(roll.is_some(), "an unset value is filled from Shotwell");
}

#[test]
fn interrupted_import_resumes() {
    let env = Env::new("");
    let prepared = env.prepare();
    let mut conn = env.open();
    let mut chunks = 0;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        shotwell::apply(&mut conn, &prepared, NOW, &mut |p| {
            if p.phase == "media" {
                chunks += 1;
                if chunks == 2 {
                    panic!("simulated interruption");
                }
            }
        })
    }));
    assert!(result.is_err());
    drop(conn);
    let partial: i64 = q(&env.open(), "SELECT count(*) FROM media");
    assert!(partial > 0 && partial < 19, "{partial}");
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    let conn = env.open();
    let total: i64 = q(&conn, "SELECT count(*) FROM media");
    assert_eq!(total, 19);
    // Same result as one uninterrupted run.
    let fresh = Env::new("");
    fresh.import();
    let mut a = table_counts(&conn);
    let mut b = table_counts(&fresh.open());
    for m in [&mut a, &mut b] {
        m.remove("change_log");
    }
    assert_eq!(a, b);
}

#[test]
fn dry_run_leaves_gallery_db_untouched() {
    let env = Env::new("");
    let prepared = env.prepare();
    let tmp = env.dir.path().join("tmp");
    // No gallery.db yet.
    let r = shotwell::dry_run(
        &prepared,
        &env.gallery_db,
        &migrations(),
        &tmp,
        NOW,
        &mut |_| {},
    )
    .unwrap();
    assert!(r.dry_run);
    assert!(!env.gallery_db.exists());
    assert_eq!(stats(&r, "photos").inserted, 15);
    // With a gallery.db (cleanly closed, WAL files absent): read-only copy.
    env.import();
    for suffix in ["-wal", "-shm"] {
        let mut p = env.gallery_db.clone().into_os_string();
        p.push(suffix);
        assert!(!PathBuf::from(p).exists(), "closed cleanly");
    }
    let before = std::fs::read(&env.gallery_db).unwrap();
    env.shotwell("UPDATE PhotoTable SET title = 'changed' WHERE id = 9;");
    let prepared = env.prepare();
    let r = shotwell::dry_run(
        &prepared,
        &env.gallery_db,
        &migrations(),
        &tmp,
        LATER,
        &mut |_| {},
    )
    .unwrap();
    assert_eq!(stats(&r, "photos").updated, 1);
    assert_eq!(std::fs::read(&env.gallery_db).unwrap(), before);
    assert_eq!(
        std::fs::read_dir(&tmp)
            .unwrap()
            .filter(|e| {
                e.as_ref().is_ok_and(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("gallery-dry-run")
                })
            })
            .count(),
        0,
        "copy removed"
    );
    let summary = r.summary();
    assert!(summary.contains("DRY RUN"), "{summary}");
}

#[test]
fn timezone_is_required_and_validated() {
    let env = Env::new("");
    let mut c = env.config();
    c.timezone = None;
    match shotwell::prepare(&env.photo_db, &c) {
        Err(ImportError::Config(m)) => assert!(m.contains("shotwell_timezone"), "{m}"),
        other => panic!("{other:?}"),
    }
    c.timezone = Some("Nowhere/City".into());
    assert!(matches!(
        shotwell::prepare(&env.photo_db, &c),
        Err(ImportError::Config(_))
    ));
}

#[test]
fn timezone_and_dst_through_the_whole_import() {
    // Europe/Berlin: 2021-03-28 01:30 UTC is right after the spring-forward gap,
    // 2021-10-31 00:30 and 01:30 UTC are the two 02:30s.
    let env = Env::new(
        "UPDATE PhotoTable SET exposure_time = 1616895000 WHERE id = 9;
         UPDATE PhotoTable SET exposure_time = 1635640200 WHERE id = 10;
         UPDATE PhotoTable SET exposure_time = 1635643800 WHERE id = 11;",
    );
    let mut c = env.config();
    c.timezone = Some("Europe/Berlin".into());
    let prepared = shotwell::prepare(&env.photo_db, &c).unwrap();
    let mut conn = env.open();
    shotwell::apply(&mut conn, &prepared, NOW, &mut |_| {}).unwrap();
    let local = |sw: i64| -> String {
        q(
            &conn,
            &format!(
                "SELECT taken_local FROM media WHERE id = {}",
                media_id(&conn, "photo", sw)
            ),
        )
    };
    assert_eq!(local(9), "2021-03-28T03:30:00");
    assert_eq!(local(10), "2021-10-31T02:30:00");
    assert_eq!(local(11), "2021-10-31T02:30:00");
    let unset: Option<String> = q(
        &conn,
        &format!(
            "SELECT taken_local FROM media WHERE id = {}",
            media_id(&conn, "photo", 8)
        ),
    );
    assert_eq!(unset, None, "exposure_time 0 is unset");
}

#[test]
fn schema24_fixture_imports() {
    let env = Env::with(&[&fixture("schema24.sql"), &fixture("data24.sql")]);
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(r.schema_version, Some(24));
    assert_eq!(r.unmapped_rows(), 0, "{:?}", r.unmapped);
    assert_eq!(stats(&r, "photos").inserted, 2);
    assert_eq!(stats(&r, "videos").inserted, 1);
    assert_eq!(stats(&r, "faces").inserted, 2);
    let conn = env.open();
    let (lat, lon, src): (f64, f64, String) = conn
        .query_row(
            "SELECT lat, lon, location_source FROM media WHERE id = ?1",
            [media_id(&conn, "photo", 1)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((lat, lon, src.as_str()), (55.7539, 37.6208, "exif"));
    // Reverse geocoded in the same transaction (central Moscow).
    let place: Option<String> = q(
        &conn,
        &format!(
            "SELECT p.name FROM media m JOIN places p ON p.id = m.place_id WHERE m.id = {}",
            media_id(&conn, "photo", 1)
        ),
    );
    assert!(place.is_some(), "place assigned");
    let unlocated: Option<i64> = q(
        &conn,
        &format!(
            "SELECT place_id FROM media WHERE id = {}",
            media_id(&conn, "photo", 2)
        ),
    );
    assert_eq!(unlocated, None);
    let p1 = media_id(&conn, "photo", 1);
    let ops = |after: i64| -> Vec<String> {
        conn.prepare(
            "SELECT op FROM change_log WHERE entity = 'media' AND entity_id = ?1 AND seq > ?2 \
             ORDER BY seq",
        )
        .unwrap()
        .query_map(params![p1, after], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    };
    assert_eq!(
        ops(0),
        vec!["insert"],
        "one change-log row for a located import"
    );
    // NULL timestamps are unset; the import time falls back to the import roll.
    let (taken, imported): (Option<i64>, i64) = conn
        .query_row(
            "SELECT taken_utc, imported_at FROM media WHERE id = ?1",
            [media_id(&conn, "photo", 2)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((taken, imported), (None, 1_714_550_100_000));
    let r2 = env.import_at(LATER);
    for (name, s) in r2.counts.entries() {
        assert_eq!((s.inserted, s.updated), (0, 0), "{name}");
    }
    // GPS moved in Shotwell (Saint Petersburg): one update, place re-derived.
    let seq: i64 = q(&conn, "SELECT max(seq) FROM change_log");
    let before: Option<i64> = q(
        &conn,
        &format!("SELECT place_id FROM media WHERE id = {p1}"),
    );
    env.shotwell("UPDATE PhotoTable SET gps_lat = 59.9386, gps_lon = 30.3141 WHERE id = 1;");
    let r3 = env.import_at(LATER);
    assert_eq!(r3.counts.photos.updated, 1);
    assert_eq!(ops(seq), vec!["update"]);
    let after: Option<i64> = q(
        &conn,
        &format!("SELECT place_id FROM media WHERE id = {p1}"),
    );
    assert!(
        after.is_some() && after != before,
        "{before:?} -> {after:?}"
    );
}

/// A Shotwell re-run that relocates an item and rejects it (so it is hidden) announces
/// no place: the place is announced only once every merged field of the row is applied.
#[test]
fn a_relocated_and_rejected_item_announces_no_place() {
    let env = Env::with(&[&fixture("schema24.sql"), &fixture("data24.sql")]);
    env.import();
    let conn = env.open();
    let before: i64 = q(&conn, "SELECT coalesce(max(seq), 0) FROM change_log");
    drop(conn);
    env.shotwell(
        "UPDATE PhotoTable SET gps_lat = 48.8534, gps_lon = 2.3488, rating = -1 WHERE id = 1;",
    );
    env.import_at(LATER);
    let conn = env.open();
    let p1 = media_id(&conn, "photo", 1);
    let (hidden, place): (bool, Option<i64>) = conn
        .query_row(
            "SELECT hidden, place_id FROM media WHERE id = ?1",
            [p1],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(hidden && place.is_some(), "relocated and hidden");
    let announced: i64 = q(
        &conn,
        &format!(
            "SELECT count(*) FROM change_log WHERE entity = 'place' AND op = 'insert' \
             AND vis = 0 AND seq > {before}"
        ),
    );
    assert_eq!(announced, 0);
}

#[test]
fn large_generated_library_imports_in_bounded_time() {
    const N: i64 = 25_000;
    let dir = TempDir::new().unwrap();
    let photo_db = dir.path().join("photo.db");
    let mut conn = Connection::open(&photo_db).unwrap();
    conn.execute_batch(&fixture("schema20.sql")).unwrap();
    {
        let tx = conn.transaction().unwrap();
        tx.execute(
            "INSERT INTO VersionTable (id, schema_version, app_version) VALUES (1, 20, '0.30.14')",
            [],
        )
        .unwrap();
        for e in 0..800 {
            tx.execute(
                "INSERT INTO EventTable (id, name, primary_photo_id, time_created, primary_source_id) VALUES (?1, ?2, -1, ?3, printf('thumb%016x', ?4))",
                params![e + 1, format!("Event {e}"), 1_500_000_000 + e, e * 30 + 1],
            )
            .unwrap();
        }
        let mut list = String::new();
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO PhotoTable (id, filename, width, height, filesize, timestamp, exposure_time, orientation, original_orientation, import_id, event_id, md5, time_created, flags, rating, file_format, developer, transformations) \
                     VALUES (?1, ?2, 6000, 4000, 1000, ?3, ?3, ?4, 1, ?5, ?6, printf('%032x', ?1), ?3, 0, ?7, ?8, 'CAMERA', ?9)",
                )
                .unwrap();
            for i in 1..=N {
                let edits = (i % 50 == 0).then_some(
                    "[adjustments]\nexposure=1,5\n[crop]\nleft=1\ntop=1\nright=100\nbottom=100\n",
                );
                stmt.execute(params![
                    i,
                    format!(
                        "/srv/photos/{}/{:02}/IMG_{i:06}.{}",
                        2000 + i % 20,
                        i % 12 + 1,
                        if i % 5 == 0 { "NEF" } else { "jpg" }
                    ),
                    1_500_000_000 + i * 60,
                    if i % 7 == 0 { 6 } else { 1 },
                    1_500_000_000 + (i / 100) * 3600,
                    (i / 32) % 800 + 1,
                    i % 6 - 1,
                    if i % 5 == 0 { 1 } else { 0 },
                    edits,
                ])
                .unwrap();
                if i % 3 == 0 {
                    list.push_str(&format!("thumb{i:016x},"));
                }
            }
        }
        tx.execute("INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES (1, '/Big', NULL, 1), (2, '/Big/Third', ?1, 2)", [list]).unwrap();
        tx.commit().unwrap();
    }
    drop(conn);
    // The synthetic paths map into an empty directory of this test: nothing of the host
    // is looked at.
    let photos = dir.path().join("photos");
    std::fs::create_dir_all(&photos).unwrap();
    let cfg = ImportConfig {
        library_roots: vec![photos.clone()],
        path_map: vec![format!("/srv/photos={}", photos.display()).parse().unwrap()],
        timezone: Some("Europe/Moscow".into()),
        temp_dir: Some(dir.path().join("tmp")),
        ..ImportConfig::default()
    };
    let started = std::time::Instant::now();
    let prepared = shotwell::prepare(&photo_db, &cfg).unwrap();
    let gallery = dir.path().join("gallery.db");
    let mut g =
        gallery_db::open_connection(&gallery, Access::ReadWrite, Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut g, &migrations(), NOW).unwrap();
    let r = shotwell::apply(&mut g, &prepared, NOW, &mut |_| {}).unwrap();
    let first = started.elapsed();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(stats(&r, "photos").inserted, N as usize);
    assert_eq!(stats(&r, "tag_attachments").inserted, (N / 3) as usize);
    assert_eq!(
        r.missing_files.len(),
        N as usize,
        "no files exist in this test"
    );
    let again = std::time::Instant::now();
    let r2 = shotwell::apply(&mut g, &prepared, LATER, &mut |_| {}).unwrap();
    assert_eq!(stats(&r2, "photos").unchanged, N as usize);
    let second = again.elapsed();
    assert!(
        first < Duration::from_secs(300),
        "first import took {first:?}"
    );
    assert!(second < Duration::from_secs(300), "re-run took {second:?}");
    eprintln!("25k photos: import {first:?}, re-run {second:?}");
}

#[test]
fn synthesized_parents_follow_server_changes() {
    let env = Env::new(
        "INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES \
         (20, '/Orphan/Sibling', 'thumb0000000000000005,', 1563300020);",
    );
    env.import();
    let conn = env.open();
    // Move one child of the synthesised parent to the top level.
    conn.execute_batch("UPDATE tags SET parent_id = NULL WHERE name = 'Child';")
        .unwrap();
    drop(conn);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    let conn = env.open();
    assert_eq!(
        tag_paths_of(&conn, media_id(&conn, "photo", 5)),
        vec!["/Orphan/Sibling"],
        "the sibling stays where it was"
    );
    assert!(tag_paths_of(&conn, media_id(&conn, "photo", 2)).contains(&"/Child".to_owned()));
    // Delete the synthesised parent (and with it the sibling): not recreated.
    conn.execute_batch("DELETE FROM tags WHERE name = 'Orphan';")
        .unwrap();
    drop(conn);
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(r.counts.synthesized_tags.deleted_on_server, 1);
    let conn = env.open();
    let n: i64 = q(
        &conn,
        "SELECT count(*) FROM tags WHERE name IN ('Orphan', 'Sibling')",
    );
    assert_eq!(n, 0);
}

#[test]
fn tags_deeper_than_the_gallery_limit_are_skipped() {
    let max = gallery_library::tags::MAX_DEPTH;
    let path: String = (1..=max + 2).map(|i| format!("/L{i}")).collect();
    let env = Env::new(&format!(
        "INSERT INTO TagTable (id, name, photo_id_list, time_created) VALUES \
         (30, '{path}', 'thumb0000000000000005,', 1563300030);"
    ));
    let r = env.import();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert!(
        r.skipped
            .iter()
            .any(|f| f.message.contains(&format!("deeper than {max} levels"))),
        "{:#?}",
        r.skipped
    );
    let conn = env.open();
    let deepest: i64 = q(
        &conn,
        &format!("SELECT count(*) FROM tags WHERE name = 'L{max}'"),
    );
    let over: i64 = q(
        &conn,
        &format!(
            "SELECT count(*) FROM tags WHERE name IN ('L{}', 'L{}')",
            max + 1,
            max + 2
        ),
    );
    assert_eq!((deepest, over), (1, 0));
    assert!(
        tag_paths_of(&conn, media_id(&conn, "photo", 5))
            .iter()
            .all(|p| !p.contains("/L1/")),
        "the over-deep tag is not attached"
    );
}

#[test]
fn shotwell_rotation_moves_the_face_box() {
    let env = Env::new("");
    env.import();
    // Photo 4 rotated in Shotwell from 8 to 1: the box returns to raw geometry.
    env.shotwell("UPDATE PhotoTable SET orientation = 1 WHERE id = 4;");
    let r = env.import_at(LATER);
    assert!(
        r.kept_server_changes.is_empty(),
        "{:?}",
        r.kept_server_changes
    );
    assert_eq!(r.counts.faces.updated, 2);
    let conn = env.open();
    let p4 = media_id(&conn, "photo", 4);
    let (x, y): (f64, f64) = conn
        .query_row(
            "SELECT f.box_x, f.box_y FROM faces f JOIN persons p ON p.id = f.person_id \
             WHERE f.media_id = ?1 AND p.name = 'Аня'",
            [p4],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        (x - 0.20).abs() < 1e-9 && (y - 0.32).abs() < 1e-9,
        "{x} {y}"
    );
    let edits: Option<String> = q(
        &conn,
        &format!("SELECT edits_json FROM media WHERE id = {p4}"),
    );
    assert!(edits.is_some_and(|e| e.contains("\"orientation\":1")));
}

#[test]
fn suffixed_saved_search_converges() {
    let env = Env::new("");
    let conn = env.open();
    conn.execute(
        "INSERT INTO saved_searches (name, name_key, query_json, created_at, updated_at) \
         VALUES ('Any rating', 'any rating', '{\"op\":\"untagged\"}', 0, 0)",
        [],
    )
    .unwrap();
    drop(conn);
    let r = env.import();
    assert!(r.lossy.iter().any(|f| f.message.contains("(Shotwell)")));
    let r = env.import_at(LATER);
    assert!(
        r.kept_server_changes.is_empty(),
        "{:?}",
        r.kept_server_changes
    );
    assert_eq!(r.counts.saved_searches.unchanged, 3);
}

#[test]
fn root_text_is_registered_verbatim() {
    let env = Env::new("");
    let mut c = env.config();
    let with_slash = format!("{}/", env.photos().display());
    c.library_roots = vec![PathBuf::from(&with_slash)];
    let prepared = shotwell::prepare(&env.photo_db, &c).unwrap();
    let mut conn = env.open();
    shotwell::apply(&mut conn, &prepared, NOW, &mut |_| {}).unwrap();
    let n: i64 = conn
        .query_row(
            "SELECT count(*) FROM roots WHERE path = ?1",
            [&with_slash],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
}

#[test]
fn backing_role_and_owner_changes() {
    let env = Env::new("");
    env.import();
    // Photo 3: camera and Shotwell developments swapped; the edited copy of photo 2
    // now belongs to photo 5.
    env.shotwell(
        "UPDATE PhotoTable SET develop_camera_id = 4, develop_shotwell_id = 2 WHERE id = 3;
         UPDATE PhotoTable SET editable_id = -1 WHERE id = 2;
         UPDATE PhotoTable SET editable_id = 1 WHERE id = 5;",
    );
    let r = env.import_at(LATER);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    let conn = env.open();
    let p3 = media_id(&conn, "photo", 3);
    let devs: Vec<(i64, String)> = conn
        .prepare(
            "SELECT shotwell_id, developer FROM media_files WHERE media_id = ?1 \
             AND role = 'raw_development' ORDER BY shotwell_id",
        )
        .unwrap()
        .query_map([p3], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        devs,
        vec![
            (2, "shotwell".into()),
            (3, "embedded".into()),
            (4, "camera".into())
        ]
    );
    let current: i64 = q(
        &conn,
        &format!(
            "SELECT f.shotwell_id FROM media m JOIN media_files f ON f.id = m.current_file_id \
             WHERE m.id = {p3}"
        ),
    );
    assert_eq!(current, 4, "developer CAMERA now shows backing photo 4");
    // The edited copy stays a file of photo 2 and is not reassigned.
    let owner: i64 = q(
        &conn,
        "SELECT media_id FROM media_files WHERE shotwell_id = 1",
    );
    assert_eq!(owner, media_id(&conn, "photo", 2));
    let p5_current: Option<i64> = q(
        &conn,
        &format!(
            "SELECT current_file_id FROM media WHERE id = {}",
            media_id(&conn, "photo", 5)
        ),
    );
    assert_eq!(p5_current, None);
    assert!(
        r.kept_server_changes
            .iter()
            .any(|f| f.table == "BackingPhotoTable" && f.row_id == Some(1))
    );
}

#[test]
fn edits_follow_the_file_actually_shown() {
    // The edited copy of photo 2 is half the master's size.
    let smaller = "UPDATE BackingPhotoTable SET width = 2000, height = 1500 WHERE id = 1;";
    let edits = |env: &Env| -> (Option<i64>, String) {
        let conn = env.open();
        let p2 = media_id(&conn, "photo", 2);
        conn.query_row(
            "SELECT current_file_id, edits_json FROM media WHERE id = ?1",
            [p2],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    let with_copy = Env::new(smaller);
    with_copy.import();
    let (current, shown_copy) = edits(&with_copy);
    assert!(current.is_some());
    // The copy cannot be imported (its path is already photo 1): the master is shown,
    // so its edits are converted in the master's frame, not the copy's.
    let without = Env::new(&format!(
        "{smaller} UPDATE BackingPhotoTable SET filepath = '/srv/photos/2019/07/14/IMG_0001.jpg' \
         WHERE id = 1;"
    ));
    without.import();
    let (current, shown_master) = edits(&without);
    assert_eq!(current, None);
    let basis =
        |json: &str| serde_json::from_str::<serde_json::Value>(json).unwrap()["basis"].clone();
    assert_eq!(
        basis(&shown_copy),
        serde_json::json!({"width": 2000, "height": 1500})
    );
    assert_eq!(
        basis(&shown_master),
        serde_json::json!({"width": 4000, "height": 3000})
    );
}

#[test]
fn moved_backing_file_is_a_media_change() {
    let env = Env::new("");
    env.import();
    let seq: i64 = q(&env.open(), "SELECT max(seq) FROM change_log");
    env.shotwell(
        "UPDATE BackingPhotoTable SET filepath = '/var/lib/shotwell-dev/moved/DSC_1000_embedded.jpg' \
         WHERE id = 3;",
    );
    let f = env.local("/var/lib/shotwell-dev/moved/DSC_1000_embedded.jpg");
    std::fs::create_dir_all(f.parent().unwrap()).unwrap();
    std::fs::write(&f, b"m").unwrap();
    let r = env.import_at(LATER);
    assert_eq!(r.counts.backing_photos.updated, 1);
    assert_eq!(r.counts.photos.updated, 1);
    let conn = env.open();
    let p3 = media_id(&conn, "photo", 3);
    let logged: i64 = conn
        .query_row(
            "SELECT count(*) FROM change_log WHERE seq > ?1 AND entity = 'media' \
             AND entity_id = ?2 AND op = 'update'",
            params![seq, p3],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(logged, 1);
    let full: String = q(
        &conn,
        "SELECT r.path || '/' || f.rel_path FROM media_files f JOIN roots r ON r.id = f.root_id \
         WHERE f.shotwell_id = 3",
    );
    assert_eq!(PathBuf::from(full), f);
}

#[test]
fn rows_deleted_on_the_server_during_the_import_are_skipped() {
    let env = Env::new("");
    let prepared = env.prepare();
    let mut conn = env.open();
    let db = env.gallery_db.clone();
    let side = |sql: &str| {
        let c = Connection::open(&db).unwrap();
        c.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        c.execute_batch(sql).unwrap();
    };
    let r = shotwell::apply(&mut conn, &prepared, NOW, &mut |p| {
        // Between phases: after the structure phase and after the media phase.
        if p.phase == "persons" && p.done == p.total {
            side(
                "DELETE FROM tags WHERE name = 'Summer';
                 DELETE FROM events WHERE shotwell_id = 1;
                 DELETE FROM persons WHERE name = 'Борис';",
            );
        }
        if p.phase == "media" && p.done == p.total {
            side("DELETE FROM media WHERE shotwell_kind = 'photo' AND shotwell_id = 3;");
        }
    })
    .unwrap();
    assert!(r.is_balanced(), "{:#?}", r.counts);
    // Summer: photos 2 and 3 (tag list) and video 2 (backlink).
    assert_eq!(r.counts.tag_attachments.deleted_on_server, 3);
    // Борис: locations 2 (photo 4) and 7 (photo 3).
    assert_eq!(r.counts.faces.deleted_on_server, 2);
    assert!(r.notes.iter().any(|n| {
        n.message
            .contains("deleted on the server during the import")
    }));
    let members: i64 = q(
        &conn,
        "SELECT count(*) FROM media WHERE event_id IS NOT NULL AND shotwell_id IN (1, 2, 7, 8)",
    );
    assert_eq!(
        members, 0,
        "members of the deleted event stay without event"
    );
    let cover: Option<i64> = q(
        &conn,
        "SELECT primary_media_id FROM events WHERE shotwell_id = 2",
    );
    assert_eq!(cover, None, "the deleted cover photo is not set");
    let summer: i64 = q(&conn, "SELECT count(*) FROM tags WHERE name = 'Summer'");
    assert_eq!(summer, 0);
}

#[test]
fn busy_database_is_retried() {
    let env = Env::new("");
    let prepared = env.prepare();
    let mut conn = env.open();
    conn.busy_timeout(Duration::from_millis(20)).unwrap();
    let db = env.gallery_db.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let c = Connection::open(&db).unwrap();
        c.execute_batch("BEGIN IMMEDIATE;").unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        // Taken before the lock goes: no write of `apply` can succeed earlier.
        let releasing = std::time::Instant::now();
        c.execute_batch("COMMIT;").unwrap();
        releasing
    });
    locked_rx.recv().unwrap();
    let r = shotwell::apply(&mut conn, &prepared, NOW, &mut |_| {}).unwrap();
    let finished = std::time::Instant::now();
    let releasing = holder.join().unwrap();
    // The 20 ms busy timeout ran out many times while the lock was held: `apply`
    // finished only after the release, so it retried rather than failed.
    assert!(finished >= releasing);
    assert!(r.is_balanced(), "{:#?}", r.counts);
    assert_eq!(r.counts.photos.inserted, 15);
    let media: i64 = q(&conn, "SELECT count(*) FROM media");
    assert_eq!(media, 19);
}

#[test]
fn a_lock_that_is_never_released_fails_after_bounded_retries() {
    let env = Env::new("");
    let prepared = env.prepare();
    let mut conn = env.open();
    conn.busy_timeout(Duration::from_millis(10)).unwrap();
    let db = env.gallery_db.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let c = Connection::open(&db).unwrap();
        c.execute_batch("BEGIN IMMEDIATE;").unwrap();
        locked_tx.send(()).unwrap();
        let _ = done_rx.recv();
        c.execute_batch("ROLLBACK;").unwrap();
    });
    locked_rx.recv().unwrap();
    let err = shotwell::apply(&mut conn, &prepared, NOW, &mut |_| {}).unwrap_err();
    done_tx.send(()).unwrap();
    holder.join().unwrap();
    assert!(
        matches!(&err, ImportError::Sqlite(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)),
        "{err:?}"
    );
    let media: i64 = q(&conn, "SELECT count(*) FROM media");
    assert_eq!(media, 0);
}
