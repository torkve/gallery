//! Writer actor and reader pool behaviour on a real file database.

use std::time::Duration;

use gallery_db::{CORE_MIGRATIONS, Db, DbOptions, Error, changelog};
use gallery_types::{ChangeEntity, ChangeOp, ChangeSeq, Timestamp};

fn now() -> Timestamp {
    Timestamp::from_unix_secs(1_700_000_000)
}

fn open(dir: &tempfile::TempDir) -> Db {
    let mut opts = DbOptions::new(dir.path().join("gallery.db"));
    opts.readers = 2;
    Db::open(&opts, &[CORE_MIGRATIONS], now()).unwrap()
}

#[tokio::test]
async fn write_commits_and_readers_see_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let seq = db
        .write(|tx| {
            changelog::record_change(
                tx,
                ChangeEntity::Media,
                1,
                ChangeOp::Insert,
                changelog::ChangeScope::Public,
                now(),
            )
        })
        .await
        .unwrap();
    assert_eq!(seq, ChangeSeq(1));
    let latest = db.read(|tx| changelog::latest_seq(tx)).await.unwrap();
    assert_eq!(latest, seq);
}

#[derive(Debug, thiserror::Error)]
enum AppError {
    #[error(transparent)]
    Db(#[from] Error),
    #[error(transparent)]
    Sql(#[from] rusqlite::Error),
    #[error("rejected")]
    Rejected,
}

#[tokio::test]
async fn failed_write_rolls_back() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let r: Result<(), AppError> = db
        .write(|tx| {
            changelog::record_change(
                tx,
                ChangeEntity::Media,
                1,
                ChangeOp::Insert,
                changelog::ChangeScope::Public,
                now(),
            )?;
            Err(AppError::Rejected)
        })
        .await;
    assert!(matches!(r, Err(AppError::Rejected)));
    let latest = db.read(|tx| changelog::latest_seq(tx)).await.unwrap();
    assert_eq!(latest, ChangeSeq(0));
}

#[tokio::test]
async fn panicking_write_is_contained() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let r: Result<(), Error> = db
        .write(|tx| {
            changelog::record_change(
                tx,
                ChangeEntity::Media,
                1,
                ChangeOp::Insert,
                changelog::ChangeScope::Public,
                now(),
            )?;
            panic!("handler bug");
        })
        .await;
    assert!(matches!(r, Err(Error::Panicked)));
    // The writer thread survives and the partial write was rolled back.
    let seq = db
        .write(|tx| {
            changelog::record_change(
                tx,
                ChangeEntity::Media,
                2,
                ChangeOp::Insert,
                changelog::ChangeScope::Public,
                now(),
            )
        })
        .await
        .unwrap();
    assert_eq!(seq, ChangeSeq(1));
}

#[tokio::test]
async fn readers_are_query_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let r: Result<usize, AppError> = db
        .read(|tx| Ok(tx.execute("DELETE FROM change_log", [])?))
        .await;
    assert!(matches!(r, Err(AppError::Sql(_))));
}

#[tokio::test]
async fn dropped_read_is_interrupted() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    // An endless recursive query; dropping the future must interrupt it and free the
    // reader for subsequent queries.
    let slow = db.read(|tx| -> Result<i64, AppError> {
        Ok(tx.query_row(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT max(x) FROM c",
            [],
            |r| r.get(0),
        )?)
    });
    let timed_out = tokio::time::timeout(Duration::from_millis(100), slow).await;
    assert!(timed_out.is_err());
    for _ in 0..4 {
        let v = tokio::time::timeout(
            Duration::from_secs(5),
            db.read(|tx| -> Result<i64, AppError> {
                Ok(tx.query_row("SELECT 42", [], |r| r.get(0))?)
            }),
        )
        .await
        .expect("reader pool must recover")
        .unwrap();
        assert_eq!(v, 42);
    }
}

#[test]
fn blocking_write_outside_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let seq = db
        .write_blocking(|tx| {
            changelog::record_change(
                tx,
                ChangeEntity::Tag,
                3,
                ChangeOp::Update,
                changelog::ChangeScope::Public,
                now(),
            )
        })
        .unwrap();
    assert_eq!(seq, ChangeSeq(1));
}

#[test]
fn reopen_keeps_schema() {
    let dir = tempfile::tempdir().unwrap();
    drop(open(&dir));
    let db = open(&dir);
    let v = db
        .write_blocking(|tx| gallery_db::migrate::applied_versions(tx))
        .unwrap();
    assert_eq!(v, vec![("core".to_owned(), 3)]);
}
