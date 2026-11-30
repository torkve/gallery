//! Concurrency stress: many readers, interactive and bulk writers and job workers on
//! one temp-dir database. Pins: no deadlock (global timeout), no lost update (exact
//! final sums), every read sees a consistent snapshot, and the WAL stays bounded and
//! is truncated when idle.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use common::{eventually, open_with, system_clock};
use gallery_db::jobs::{
    EngineConfig, JobContext, JobEngine, JobError, JobHandler, KindConfig, NewJob,
};
use gallery_db::{Db, Error};
use gallery_types::Timestamp;

const COUNTERS: i64 = 64;
const WRITERS: u64 = 4;
const WRITES_PER_WRITER: u64 = 150;
const READERS: usize = 8;
const JOBS: u64 = 200;
const BULK_ROUNDS: u64 = 5;
const BULK_ITEMS: u64 = 300;
/// The WAL never grows beyond this during the run.
const WAL_BOUND: u64 = 32 * 1024 * 1024;

/// Small deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn counter(&mut self) -> i64 {
        i64::try_from(self.next() % u64::try_from(COUNTERS).unwrap()).unwrap()
    }
}

/// Read-modify-write increment of one counter plus one `effects` row, so in every
/// snapshot `sum(n) == count(effects)`.
fn bump(tx: &gallery_db::rusqlite::Transaction<'_>, id: i64, key: &str) -> Result<(), Error> {
    let n: i64 = tx.query_row("SELECT n FROM counters WHERE id = ?1", [id], |r| r.get(0))?;
    tx.execute("UPDATE counters SET n = ?2 WHERE id = ?1", [id, n + 1])?;
    tx.execute("INSERT INTO effects (key) VALUES (?1)", [key])?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct BumpPayload {
    counter: i64,
}

struct Bump;

impl JobHandler for Bump {
    const KIND: &'static str = "bump";
    type Payload = BumpPayload;

    async fn run(&self, ctx: JobContext, p: BumpPayload) -> Result<(), JobError> {
        let key = format!("job:{}", ctx.job().key);
        ctx.complete_with(move |tx| bump(tx, p.counter, &key))
            .await?;
        Ok(())
    }
}

struct Crunch;

impl JobHandler for Crunch {
    const KIND: &'static str = "crunch";
    type Payload = BumpPayload;
    const CPU_HEAVY: bool = true;

    async fn run(&self, ctx: JobContext, p: BumpPayload) -> Result<(), JobError> {
        let x = ctx
            .cpu()
            .run(|| (0..20_000u64).fold(0u64, |a, b| a.wrapping_add(b * b)))
            .await?;
        assert!(x > 0);
        let key = format!("job:{}", ctx.job().key);
        ctx.complete_with(move |tx| bump(tx, p.counter, &key))
            .await?;
        Ok(())
    }
}

async fn snapshot(db: &Db) -> Result<(i64, i64), Error> {
    db.read(|tx| -> Result<(i64, i64), Error> {
        let sum: i64 =
            tx.query_row("SELECT coalesce(sum(n), 0) FROM counters", [], |r| r.get(0))?;
        let effects: i64 = tx.query_row("SELECT count(*) FROM effects", [], |r| r.get(0))?;
        Ok((sum, effects))
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn readers_writers_and_workers_together() {
    tokio::time::timeout(Duration::from_secs(120), run())
        .await
        .expect("stress run finished (no deadlock)");
}

async fn run() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_with(&dir, |o| {
        o.readers = 3;
        o.checkpoint_interval = Duration::from_millis(50);
    });
    db.write(|tx| -> Result<(), Error> {
        for id in 0..COUNTERS {
            tx.execute("INSERT INTO counters (id, n) VALUES (?1, 0)", [id])?;
        }
        Ok(())
    })
    .await
    .unwrap();

    let mut engine =
        JobEngine::new(db.clone(), "stress", system_clock()).with_config(EngineConfig {
            cpu_slots: 2,
            idle_poll: Duration::from_secs(3600),
            lease_check: Duration::from_millis(200),
            shutdown_grace: Duration::from_secs(10),
        });
    engine.register(
        Bump,
        KindConfig {
            concurrency: 4,
            ..KindConfig::default()
        },
    );
    engine.register(
        Crunch,
        KindConfig {
            concurrency: 2,
            ..KindConfig::default()
        },
    );
    let (stop_engine, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let engine = tokio::spawn(engine.run(async move {
        let _ = stop_rx.await;
    }));

    let done = Arc::new(AtomicBool::new(false));
    let max_wal = Arc::new(AtomicU64::new(0));
    let mut tasks = tokio::task::JoinSet::new();

    // Readers: every snapshot is consistent and never goes backwards.
    let reads = Arc::new(AtomicU64::new(0));
    for _ in 0..READERS {
        let (db, done, reads) = (db.clone(), done.clone(), reads.clone());
        tasks.spawn(async move {
            let mut last = 0;
            while !done.load(Ordering::Relaxed) {
                let (sum, effects) = snapshot(&db).await.unwrap();
                assert_eq!(sum, effects, "torn snapshot");
                assert!(sum >= last, "snapshot went backwards");
                last = sum;
                reads.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });
    }

    // WAL sampler.
    {
        let (db, done, max_wal) = (db.clone(), done.clone(), max_wal.clone());
        tasks.spawn(async move {
            while !done.load(Ordering::Relaxed) {
                max_wal.fetch_max(db.stats().await.unwrap().wal_size_bytes, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
    }

    let mut work = tokio::task::JoinSet::new();
    // Interactive writers.
    for w in 0..WRITERS {
        let db = db.clone();
        work.spawn(async move {
            let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ (w + 1));
            for i in 0..WRITES_PER_WRITER {
                let id = rng.counter();
                let key = format!("w{w}:{i}");
                db.write(move |tx| bump(tx, id, &key)).await.unwrap();
            }
        });
    }
    // Bulk writer in chunks.
    {
        let db = db.clone();
        work.spawn(async move {
            for round in 0..BULK_ROUNDS {
                let mut rng = Rng(0xdead_beef ^ (round + 1));
                let items: Vec<(i64, String)> = (0..BULK_ITEMS)
                    .map(|i| (rng.counter(), format!("bulk{round}:{i}")))
                    .collect();
                db.write_chunked(
                    items,
                    50,
                    |tx, chunk: Vec<(i64, String)>| -> Result<(), Error> {
                        for (id, key) in chunk {
                            bump(tx, id, &key)?;
                        }
                        Ok(())
                    },
                )
                .await
                .unwrap();
            }
        });
    }
    // Producers of jobs.
    {
        let db = db.clone();
        work.spawn(async move {
            let mut rng = Rng(42);
            for j in 0..JOBS {
                let counter = rng.counter();
                let job = if j % 4 == 0 {
                    NewJob::new::<Crunch>(format!("c{j}"), &BumpPayload { counter }).unwrap()
                } else {
                    NewJob::new::<Bump>(format!("b{j}"), &BumpPayload { counter }).unwrap()
                };
                db.enqueue(job, Timestamp::now()).await.unwrap();
            }
        });
    }
    while let Some(r) = work.join_next().await {
        r.unwrap();
    }

    let expected =
        i64::try_from(WRITERS * WRITES_PER_WRITER + BULK_ROUNDS * BULK_ITEMS + JOBS).unwrap();
    eventually(Duration::from_secs(60), || async {
        snapshot(&db).await.unwrap().0 == expected
    })
    .await;
    done.store(true, Ordering::Relaxed);
    while let Some(r) = tasks.join_next().await {
        r.unwrap();
    }
    let _ = stop_engine.send(());
    engine.await.unwrap().unwrap();

    // No lost and no duplicated updates.
    let (sum, effects) = snapshot(&db).await.unwrap();
    assert_eq!((sum, effects), (expected, expected));
    let s = db.stats().await.unwrap();
    assert_eq!(s.jobs_queued, 0);
    assert_eq!(s.jobs.iter().map(|k| k.done).sum::<u64>(), JOBS);
    assert!(reads.load(Ordering::Relaxed) > 0);
    let max_wal = max_wal.load(Ordering::Relaxed);
    assert!(max_wal < WAL_BOUND, "WAL grew to {max_wal} bytes");
    // Idle: the periodic checkpoint truncates the WAL.
    eventually(Duration::from_secs(10), || async {
        db.stats().await.unwrap().wal_size_bytes == 0
    })
    .await;
}
