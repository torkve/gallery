//! `gallery root move`: re-pointing roots after the library moved.

mod common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use gallery_db::connection::apply_pragmas;
use gallery_db::rusqlite::Connection;
use gallery_db::{Access, MigrationSet};
use gallery_library::Error;
use gallery_library::roots::{RootKind, ensure_root, move_root, moved_root_hints, root_path};
use gallery_library::testing::MediaFixture;

use common::NOW;

fn conn() -> Connection {
    let mut conn = Connection::open_in_memory().unwrap();
    apply_pragmas(&conn, Access::ReadWrite, Duration::from_secs(5)).unwrap();
    let mut sets: Vec<MigrationSet> = common::migrations().to_vec();
    sets.push(gallery_library::ingest::MIGRATIONS);
    gallery_db::migrate(&mut conn, &sets, NOW).unwrap();
    conn
}

#[test]
fn move_repoints_the_root_and_nested_companions() {
    let c = conn();
    let lib = ensure_root(&c, Path::new("/old/photos"), RootKind::Library, NOW).unwrap();
    let comp = ensure_root(&c, Path::new("/old/photos/.dev"), RootKind::Companion, NOW).unwrap();
    let other = ensure_root(&c, Path::new("/old/photos2"), RootKind::Companion, NOW).unwrap();
    let m = MediaFixture::new(lib, "2024/a.jpg")
        .insert(&c, NOW)
        .unwrap();
    // A server started with the new configuration already registered an empty root.
    let empty = ensure_root(&c, Path::new("/new/photos"), RootKind::Library, NOW).unwrap();

    let moved = move_root(&c, Path::new("/old/photos/"), Path::new("/new/photos")).unwrap();
    assert_eq!(moved.id, lib);
    assert_eq!(moved.dropped_empty, Some(empty));
    assert_eq!(
        moved.nested,
        vec![(
            comp,
            PathBuf::from("/old/photos/.dev"),
            PathBuf::from("/new/photos/.dev")
        )]
    );
    assert_eq!(root_path(&c, lib).unwrap(), PathBuf::from("/new/photos"));
    assert_eq!(
        root_path(&c, comp).unwrap(),
        PathBuf::from("/new/photos/.dev")
    );
    // A sibling with a common string prefix is not nested.
    assert_eq!(root_path(&c, other).unwrap(), PathBuf::from("/old/photos2"));
    let (root, rel): (i64, String) = c
        .query_row(
            "SELECT root_id, rel_path FROM media WHERE id = ?1",
            [m],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((root, rel.as_str()), (lib.0, "2024/a.jpg"));
}

#[test]
fn move_refusals() {
    let c = conn();
    let a = ensure_root(&c, Path::new("/a"), RootKind::Library, NOW).unwrap();
    let b = ensure_root(&c, Path::new("/b"), RootKind::Library, NOW).unwrap();
    MediaFixture::new(b, "x.jpg").insert(&c, NOW).unwrap();
    let err = |r: Result<_, Error>| match r {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    };
    assert!(matches!(
        err(move_root(&c, Path::new("/nope"), Path::new("/n"))),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        err(move_root(&c, Path::new("/a"), Path::new("/b"))),
        Error::Conflict(_)
    ));
    assert!(matches!(
        err(move_root(&c, Path::new("/a"), Path::new("/a"))),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        err(move_root(&c, Path::new("/a"), Path::new("/a/sub"))),
        Error::Invalid { .. }
    ));
    assert!(matches!(
        err(move_root(&c, Path::new("/a"), Path::new("rel"))),
        Error::Invalid { .. }
    ));
    c.execute(
        "INSERT INTO ingest_journal (instance, root_id, rel_path, sha256, staging_path, \
             staging_dev, staging_ino, plan_json, created_at) \
         VALUES ('x', ?1, 'f.jpg', ?2, '/s/f', 1, 1, '{}', 0)",
        gallery_db::rusqlite::params![a, vec![7u8; 32]],
    )
    .unwrap();
    assert!(matches!(
        err(move_root(&c, Path::new("/a"), Path::new("/c"))),
        Error::Conflict(_)
    ));
    assert_eq!(root_path(&c, a).unwrap(), PathBuf::from("/a"));
}

#[test]
fn hints_pair_a_vanished_root_with_media_and_a_new_configured_root() {
    let c = conn();
    let dir = tempfile::tempdir().unwrap();
    let gone = dir.path().join("gone");
    let present = dir.path().join("present");
    std::fs::create_dir_all(&present).unwrap();
    let g = ensure_root(&c, &gone, RootKind::Library, NOW).unwrap();
    MediaFixture::new(g, "a.jpg").insert(&c, NOW).unwrap();
    let new = dir.path().join("new");
    assert_eq!(
        moved_root_hints(&c, std::slice::from_ref(&new)).unwrap(),
        vec![(gone.clone(), new.clone())]
    );
    // Configured old root: no hint.
    assert!(
        moved_root_hints(&c, &[gone.clone(), new.clone()])
            .unwrap()
            .is_empty()
    );
    // An existing directory is not "moved".
    let p = ensure_root(&c, &present, RootKind::Library, NOW).unwrap();
    MediaFixture::new(p, "b.jpg").insert(&c, NOW).unwrap();
    assert_eq!(
        moved_root_hints(&c, std::slice::from_ref(&new))
            .unwrap()
            .len(),
        1
    );
}
