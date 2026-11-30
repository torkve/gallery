//! Helpers shared by the integration tests.

#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use gallery_db::jobs::Clock;
use gallery_db::{CORE_MIGRATIONS, Db, DbOptions, Migration, MigrationSet};
use gallery_types::Timestamp;

/// Tables used by the tests only.
pub const TEST_MIGRATIONS: MigrationSet = MigrationSet {
    namespace: "test",
    migrations: &[Migration {
        version: 1,
        name: "init",
        sql: "CREATE TABLE counters (id INTEGER PRIMARY KEY, n INTEGER NOT NULL) STRICT;
              CREATE TABLE effects (seq INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL,
                                    payload BLOB) STRICT;",
    }],
};

pub fn t0() -> Timestamp {
    Timestamp::from_unix_secs(1_700_000_000)
}

pub fn open_with(dir: &tempfile::TempDir, adjust: impl FnOnce(&mut DbOptions)) -> Db {
    let mut opts = DbOptions::new(dir.path().join("gallery.db"));
    opts.readers = 2;
    adjust(&mut opts);
    Db::open(&opts, &[CORE_MIGRATIONS, TEST_MIGRATIONS], t0()).unwrap()
}

pub fn open(dir: &tempfile::TempDir) -> Db {
    open_with(dir, |_| {})
}

/// A clock tests move by hand.
#[derive(Clone)]
pub struct ManualClock(Arc<AtomicI64>);

impl ManualClock {
    pub fn new(at: Timestamp) -> ManualClock {
        ManualClock(Arc::new(AtomicI64::new(at.as_unix_ms())))
    }

    pub fn advance(&self, d: Duration) {
        let ms = i64::try_from(d.as_millis()).unwrap();
        self.0.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn clock(&self) -> Clock {
        let cell = self.0.clone();
        Arc::new(move || Timestamp::from_unix_ms(cell.load(Ordering::SeqCst)))
    }
}

/// The real clock.
pub fn system_clock() -> Clock {
    Arc::new(Timestamp::now)
}

/// Polls `check` until it returns true or `limit` passes.
pub async fn eventually<F, Fut>(limit: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if check().await {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition not reached within {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Number of `effects` rows with `key`.
pub async fn effects(db: &Db, key: &str) -> i64 {
    let key = key.to_owned();
    db.read(move |tx| -> Result<i64, gallery_db::Error> {
        Ok(
            tx.query_row("SELECT count(*) FROM effects WHERE key = ?1", [key], |r| {
                r.get(0)
            })?,
        )
    })
    .await
    .unwrap()
}
