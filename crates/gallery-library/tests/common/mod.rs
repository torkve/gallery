//! Shared fixtures of the library integration tests.
#![allow(dead_code)]

use std::path::Path;
use std::time::Duration;

use gallery_db::connection::apply_pragmas;
use gallery_db::rusqlite::Connection;
use gallery_db::{Access, Db, DbOptions, Migration, MigrationSet};
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_types::{MediaId, RootId, Timestamp};

pub const NOW: Timestamp = Timestamp::from_unix_ms(1_715_938_200_000);

/// The library references `users`/`devices` (namespace `auth`) and its queries join
/// `faces`/`persons` (namespace `faces`); their frozen phase-0 DDL is applied from the
/// sibling crates' files so these tests do not build those crates.
const AUTH: MigrationSet = MigrationSet {
    namespace: "auth",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../../gallery-auth/migrations/auth/0001_init.sql"),
    }],
};

const FACES: MigrationSet = MigrationSet {
    namespace: "faces",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: include_str!("../../../gallery-faces/migrations/faces/0001_init.sql"),
    }],
};

pub fn migrations() -> [MigrationSet; 5] {
    [
        gallery_db::CORE_MIGRATIONS,
        AUTH,
        gallery_library::MIGRATIONS,
        gallery_library::geo::MIGRATIONS,
        FACES,
    ]
}

/// In-memory database with every namespace migrated and a library root `/lib`.
pub fn conn() -> (Connection, RootId) {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_pragmas(&conn, Access::ReadWrite, Duration::from_secs(5)).unwrap();
    gallery_db::migrate(&mut conn, &migrations(), NOW).unwrap();
    let root = ensure_root(&conn, Path::new("/lib"), RootKind::Library, NOW).unwrap();
    (conn, root)
}

/// File database (writer + readers) in `dir`.
pub fn db(dir: &Path) -> Db {
    let mut options = DbOptions::new(dir.join("gallery.db"));
    options.readers = 2;
    Db::open(&options, &migrations(), NOW).unwrap()
}

/// Inserts a photo with a capture time.
pub fn photo(conn: &Connection, root: RootId, name: &str, taken: Option<&str>) -> MediaId {
    let mut f = MediaFixture::new(root, format!("2024/{name}"));
    if let Some(t) = taken {
        f = f.taken(t);
    }
    f.insert(conn, NOW).unwrap()
}

pub fn ids(page: &[gallery_types::api::media::MediaSummary]) -> Vec<i64> {
    page.iter().map(|s| s.id.get()).collect()
}

pub fn changes(conn: &Connection) -> Vec<(String, i64, String)> {
    let mut stmt = conn
        .prepare("SELECT entity, entity_id, op FROM change_log ORDER BY seq")
        .unwrap();
    stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub fn last_seq(conn: &Connection) -> i64 {
    conn.query_row("SELECT ifnull(max(seq), 0) FROM change_log", [], |r| {
        r.get(0)
    })
    .unwrap()
}

/// Changes recorded after `seq`.
pub fn changes_after(conn: &Connection, seq: i64) -> Vec<(String, i64, String)> {
    let mut stmt = conn
        .prepare("SELECT entity, entity_id, op FROM change_log WHERE seq > ?1 ORDER BY seq")
        .unwrap();
    stmt.query_map([seq], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}
