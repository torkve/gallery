//! Reader backpressure and deadlines, chunked writes, WAL checkpoints, stats.

mod common;

use std::time::{Duration, Instant};

use common::{eventually, open_with};
use gallery_db::{Db, Error};

fn wal_size(db: &Db) -> u64 {
    let mut p = db.path().as_os_str().to_owned();
    p.push("-wal");
    std::fs::metadata(p).map_or(0, |m| m.len())
}

async fn insert_rows(db: &Db, from: i64, n: i64) {
    db.write(move |tx| -> Result<(), Error> {
        let mut stmt = tx.prepare_cached("INSERT INTO counters (id, n) VALUES (?1, 0)")?;
        for id in from..from + n {
            stmt.execute([id])?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_reader_queue_fails_fast_with_overloaded() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| {
        o.readers = 1;
        o.reader_queue = 1;
        o.reader_queue_timeout = Duration::from_millis(300);
    });
    // Occupies the only reader thread.
    let slow = tokio::spawn({
        let db = db.clone();
        async move {
            db.read(|_tx| -> Result<(), Error> {
                std::thread::sleep(Duration::from_millis(800));
                Ok(())
            })
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    // One caller may wait...
    let waiter = tokio::spawn({
        let db = db.clone();
        async move { db.read(|_tx| -> Result<(), Error> { Ok(()) }).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(db.pool_stats().readers.waiting, 1);
    // ...a second one is refused at once.
    let started = Instant::now();
    let refused = db.read(|_tx| -> Result<(), Error> { Ok(()) }).await;
    assert!(
        matches!(refused, Err(Error::Overloaded("reader"))),
        "{refused:?}"
    );
    assert!(started.elapsed() < Duration::from_millis(100));
    // The waiter gives up after the queue timeout.
    assert!(matches!(
        waiter.await.unwrap(),
        Err(Error::Overloaded("reader"))
    ));
    slow.await.unwrap().unwrap();
    db.read(|_tx| -> Result<(), Error> { Ok(()) })
        .await
        .unwrap();
    let s = db.stats().await.unwrap();
    assert_eq!(s.readers.rejected, 2);
    assert_eq!(s.readers.waiting, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_query_hits_the_read_deadline_and_frees_the_reader() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| {
        o.readers = 1;
        o.read_timeout = Duration::from_millis(200);
    });
    let started = Instant::now();
    let r = db
        .read(|tx| -> Result<i64, Error> {
            Ok(tx.query_row(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT max(x) FROM c",
                [],
                |r| r.get(0),
            )?)
        })
        .await;
    assert!(matches!(r, Err(Error::ReadTimeout)), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(3));
    let v = db
        .read(|tx| -> Result<i64, Error> { Ok(tx.query_row("SELECT 7", [], |r| r.get(0))?) })
        .await
        .unwrap();
    assert_eq!(v, 7);
    assert_eq!(db.stats().await.unwrap().readers.timed_out, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chunked_write_lets_other_writes_through() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |_| {});
    let bulk = tokio::spawn({
        let db = db.clone();
        async move {
            db.write_chunked(
                0..1000i64,
                100,
                |tx, ids: Vec<i64>| -> Result<usize, Error> {
                    // A heavy chunk.
                    std::thread::sleep(Duration::from_millis(30));
                    let mut stmt =
                        tx.prepare_cached("INSERT INTO counters (id, n) VALUES (?1, 0)")?;
                    for id in &ids {
                        stmt.execute([id])?;
                    }
                    Ok(ids.len())
                },
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(60)).await;
    let seen_by_interactive = db
        .write(|tx| -> Result<i64, Error> {
            tx.execute("INSERT INTO counters (id, n) VALUES (-1, 0)", [])?;
            Ok(
                tx.query_row("SELECT count(*) FROM counters WHERE id >= 0", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    let chunks = bulk.await.unwrap().unwrap();
    assert_eq!(chunks, vec![100; 10]);
    assert!(
        seen_by_interactive < 1000,
        "interactive write ran after the whole bulk ({seen_by_interactive} rows)"
    );
    assert_eq!(seen_by_interactive % 100, 0, "chunks commit whole");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chunked_write_stops_at_the_failing_chunk() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |_| {});
    let r = db
        .write_chunked(0..50i64, 10, |tx, ids: Vec<i64>| -> Result<(), Error> {
            for id in ids {
                // Id 25 already exists in the third chunk: that chunk rolls back.
                let id = if id == 25 { 20 } else { id };
                tx.execute("INSERT INTO counters (id, n) VALUES (?1, 0)", [id])?;
            }
            Ok(())
        })
        .await;
    assert!(r.is_err());
    let n: i64 = db
        .read(|tx| -> Result<i64, Error> {
            Ok(tx.query_row("SELECT count(*) FROM counters", [], |r| r.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(n, 20);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_checkpoint_truncates_the_wal() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| o.checkpoint_interval = Duration::ZERO);
    insert_rows(&db, 0, 2000).await;
    assert!(wal_size(&db) > 0);
    let r = db.checkpoint().await.unwrap();
    assert!(!r.busy);
    assert_eq!(wal_size(&db), 0);
    assert_eq!(db.stats().await.unwrap().writer.checkpoints, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_writer_checkpoints_by_itself() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| o.checkpoint_interval = Duration::from_millis(100));
    insert_rows(&db, 0, 2000).await;
    eventually(Duration::from_secs(5), || async { wal_size(&db) == 0 }).await;
    let s = db.stats().await.unwrap();
    assert!(s.writer.checkpoints >= 1);
    assert!(s.writer.last_checkpoint_age_ms.is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checkpoint_does_not_stall_behind_an_old_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| o.checkpoint_interval = Duration::ZERO);
    insert_rows(&db, 0, 10).await;
    let (held_tx, held_rx) = tokio::sync::oneshot::channel();
    let reader = tokio::spawn({
        let db = db.clone();
        async move {
            db.read(move |tx| -> Result<(), Error> {
                let _: i64 = tx.query_row("SELECT count(*) FROM counters", [], |r| r.get(0))?;
                let _ = held_tx.send(());
                std::thread::sleep(Duration::from_millis(1500));
                Ok(())
            })
            .await
        }
    });
    held_rx.await.unwrap();
    insert_rows(&db, 100, 10).await;
    let started = Instant::now();
    let r = db.checkpoint().await.unwrap();
    assert!(r.busy, "a reader still uses the old snapshot");
    assert!(started.elapsed() < Duration::from_millis(1000));
    reader.await.unwrap().unwrap();
    assert!(!db.checkpoint().await.unwrap().busy);
    assert_eq!(db.stats().await.unwrap().writer.checkpoints_busy, 1);
}

#[tokio::test]
async fn stats_report_sizes_and_writer_latency() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |_| {});
    insert_rows(&db, 0, 100).await;
    let s = db.stats().await.unwrap();
    assert!(s.db_size_bytes > 0);
    assert!(s.writer.commands >= 1);
    assert!(s.writer.max_exec_us >= s.writer.last_exec_us);
    assert_eq!(s.writer.queue_capacity, 1024);
    assert_eq!(s.readers.threads, 2);
    assert!(s.jobs.is_empty());
    assert_eq!(s.last_backup, None);
    let json = serde_json::to_value(&s).unwrap();
    assert!(json["writer"]["avg_exec_us"].is_u64());
}
