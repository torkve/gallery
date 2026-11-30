//! The live database is only ever read through a snapshot and is never modified.

mod common;

use std::fs;
use std::path::Path;

use common::{TempDir, build_db, options, read, schema20_db};
use shotwell_import::{Error, ReadOptions, SnapshotMethod, read_library};

fn fingerprint(path: &Path) -> (Vec<u8>, Option<std::time::SystemTime>) {
    let bytes = fs::read(path).expect("read db");
    let mtime = fs::metadata(path).ok().and_then(|m| m.modified().ok());
    (bytes, mtime)
}

fn dir_entries(path: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(path)
        .expect("read dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn source_is_untouched_and_snapshot_is_removed() {
    let dir = TempDir::new("untouched");
    let db = schema20_db(&dir);
    let before = fingerprint(&db);
    let opts = options(&dir);
    let out = read(&db, &opts);
    assert_eq!(out.library.photos.len(), 16);
    assert_eq!(fingerprint(&db), before);
    assert_eq!(dir_entries(&dir.path), vec!["photo.db", "snapshots"]);
    let snapshots = opts.temp_dir.as_deref().expect("temp dir");
    assert!(
        dir_entries(snapshots).is_empty(),
        "{:?}",
        dir_entries(snapshots)
    );
}

#[cfg(unix)]
#[test]
fn read_only_file_and_directory_are_fine() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("readonly");
    let db = schema20_db(&dir);
    let opts = options(&dir);
    let set = |p: &Path, mode| fs::set_permissions(p, fs::Permissions::from_mode(mode));
    set(&db, 0o444).expect("chmod db");
    set(&dir.path, 0o555).expect("chmod dir");
    let result = read_library(&db, &opts);
    set(&dir.path, 0o755).expect("chmod dir back");
    set(&db, 0o644).expect("chmod db back");
    let out = result.expect("read from read-only location");
    assert_eq!(out.library.photos.len(), 16);
    assert_eq!(dir_entries(&dir.path), vec!["photo.db", "snapshots"]);
}

/// Shotwell holding a RESERVED lock (an open write transaction) does not stop the backup,
/// and the uncommitted change is not in the snapshot.
#[test]
fn concurrent_writer_is_not_disturbed() {
    let dir = TempDir::new("writer");
    let db = schema20_db(&dir);
    let writer = rusqlite::Connection::open(&db).expect("writer");
    writer
        .execute_batch("BEGIN IMMEDIATE; UPDATE PhotoTable SET title = 'uncommitted' WHERE id = 1;")
        .expect("write");
    let out = read(&db, &options(&dir));
    let title = out.library.photos.first().and_then(|p| p.title.clone());
    assert_eq!(title.as_deref(), Some("Красная площадь"));
    writer
        .execute_batch("COMMIT")
        .expect("Shotwell can still commit");
}

#[test]
fn quiescent_copy() {
    let dir = TempDir::new("copy");
    let db = schema20_db(&dir);
    let opts = ReadOptions {
        snapshot: SnapshotMethod::CopyQuiescentFile,
        ..options(&dir)
    };
    let out = read(&db, &opts);
    assert_eq!(out.library.photos.len(), 16);

    let journal = dir.join("photo.db-journal");
    fs::write(&journal, b"").expect("journal");
    let err = read_library(&db, &opts).expect_err("journal present");
    assert!(matches!(err, Error::NotQuiescent { .. }), "{err}");
    // The backup method copes: an empty journal is not hot.
    let backup = ReadOptions {
        snapshot: SnapshotMethod::Backup,
        ..opts.clone()
    };
    assert!(read_library(&db, &backup).is_ok());
    fs::remove_file(&journal).expect("remove journal");
}

#[test]
fn fatal_errors() {
    let dir = TempDir::new("fatal");
    let opts = options(&dir);
    let missing = read_library(&dir.join("nope.db"), &opts).expect_err("missing");
    assert!(matches!(missing, Error::Io { .. }), "{missing}");

    let empty = build_db(&dir, &["CREATE TABLE Other (x INTEGER);"]);
    let not_shotwell = read_library(&empty, &opts).expect_err("not shotwell");
    assert!(
        matches!(not_shotwell, Error::NotShotwell(_)),
        "{not_shotwell}"
    );

    let garbage = dir.join("garbage.db");
    fs::write(&garbage, vec![0x42u8; 8192]).expect("garbage");
    let err = read_library(&garbage, &opts).expect_err("garbage");
    assert!(matches!(err, Error::Sqlite { .. }), "{err}");
    let snapshots = opts.temp_dir.as_deref().expect("temp dir");
    assert!(dir_entries(snapshots).is_empty());
}
