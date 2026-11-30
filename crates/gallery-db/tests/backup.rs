//! Online backups, retention and the scheduled backup job.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::{eventually, open, system_clock, t0};
use gallery_db::backup::{
    BACKUP_JOB_KEY, BackupJob, DailyAt, backup_file_name, last_backup, prune_backups,
    schedule_backup_job, schedule_backups,
};
use gallery_db::jobs::{self, EngineConfig, JobEngine, KindConfig};
use gallery_db::rusqlite::{Connection, OpenFlags};
use gallery_db::{Db, Error};
use gallery_types::Timestamp;
use gallery_types::api::admin::JobState;

async fn count(db: &Db) -> i64 {
    db.read(|tx| -> Result<i64, Error> {
        Ok(tx.query_row("SELECT count(*) FROM counters", [], |r| r.get(0))?)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn snapshot_during_writes_is_consistent_private_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    db.write_chunked(
        0..20_000i64,
        2_000,
        |tx, ids: Vec<i64>| -> Result<(), Error> {
            let mut stmt = tx.prepare_cached("INSERT INTO counters (id, n) VALUES (?1, ?1)")?;
            for id in ids {
                stmt.execute([id])?;
            }
            Ok(())
        },
    )
    .await
    .unwrap();

    // Concurrent writer while the copy runs.
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = tokio::spawn({
        let (db, stop) = (db.clone(), stop.clone());
        async move {
            let mut id = 1_000_000i64;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                db.write(move |tx| -> Result<(), Error> {
                    tx.execute("INSERT INTO counters (id, n) VALUES (?1, 0)", [id])?;
                    Ok(())
                })
                .await
                .unwrap();
                id += 1;
            }
        }
    });
    let at = Timestamp::from_unix_ms(1_764_322_200_123); // 2025-11-28T09:30:00.123Z
    let report = db.backup(&backups, at).await.unwrap();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.await.unwrap();

    assert!(report.integrity_ok);
    assert_eq!(
        report.path.file_name().unwrap().to_str().unwrap(),
        "gallery-20251128T093000123Z.db"
    );
    let meta = std::fs::metadata(&report.path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert_eq!(meta.len(), report.bytes);
    let leftovers: Vec<_> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "{leftovers:?}");

    let copy = Connection::open_with_flags(&report.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mode: String = copy
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
    let base: i64 = copy
        .query_row("SELECT count(*) FROM counters WHERE id < 20000", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(base, 20_000);
    let copied: i64 = copy
        .query_row("SELECT count(*) FROM counters", [], |r| r.get(0))
        .unwrap();
    assert!(copied <= count(&db).await);

    let info = db.read(|tx| last_backup(tx)).await.unwrap().unwrap();
    assert_eq!(info.at, at);
    assert_eq!(info.path, report.path);
    assert_eq!(db.stats().await.unwrap().last_backup, Some(info));

    // Same timestamp again: never overwrites.
    let again = db.backup(&backups, at).await;
    assert!(matches!(again, Err(Error::Io(_))), "{again:?}");
}

#[test]
fn prune_keeps_recent_and_newest() {
    let dir = tempfile::tempdir().unwrap();
    let day = Duration::from_secs(86_400);
    let now = t0();
    let touch = |name: String| {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    };
    for age in [1u32, 3, 8, 30] {
        touch(backup_file_name(now.saturating_sub(day * age)).unwrap());
    }
    let old = backup_file_name(now.saturating_sub(day * 20)).unwrap();
    let stem = old.strip_suffix(".db").unwrap();
    touch(format!("{stem}.db.corrupt"));
    touch(format!(".{stem}.db.partial"));
    touch(format!(".{stem}.db.partial-journal"));
    touch("notes.txt".into());
    touch("gallery-garbage.db".into());

    let deleted = prune_backups(dir.path(), 7, now).unwrap();
    let names: Vec<String> = deleted
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 5, "{names:?}");
    assert!(names.contains(&format!(".{stem}.db.partial-journal")));
    assert!(names.contains(&format!("{stem}.db.corrupt")));
    assert!(names.contains(&format!(".{stem}.db.partial")));
    let mut left: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    left.sort();
    assert_eq!(left.len(), 4, "{left:?}");
    assert!(left.contains(&"notes.txt".to_owned()));
    assert!(left.contains(&"gallery-garbage.db".to_owned()));

    // Everything expired: the newest backup still stays.
    let much_later = now.saturating_add(day * 365);
    let deleted = prune_backups(dir.path(), 7, much_later).unwrap();
    assert_eq!(deleted.len(), 1);
    assert!(
        dir.path()
            .join(backup_file_name(now.saturating_sub(day)).unwrap())
            .exists()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scheduled_backup_job_runs_and_reschedules_itself() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    let interval = Duration::from_secs(24 * 3600);
    let now = Timestamp::now();
    db.write(move |tx| schedule_backups(tx, interval, now))
        .await
        .unwrap();
    let mut engine = JobEngine::new(db.clone(), "w", system_clock()).with_config(EngineConfig {
        cpu_slots: 1,
        idle_poll: Duration::from_secs(3600),
        lease_check: Duration::from_secs(3600),
        shutdown_grace: Duration::from_secs(5),
    });
    engine.register(
        BackupJob {
            dir: backups.clone(),
            interval,
            retention_days: 14,
            daily_at: None,
        },
        KindConfig::default(),
    );
    let (stop, rx) = tokio::sync::oneshot::channel::<()>();
    let handle = tokio::spawn(engine.run(async move {
        let _ = rx.await;
    }));
    eventually(Duration::from_secs(10), || async {
        db.read(|tx| last_backup(tx)).await.unwrap().is_some()
    })
    .await;
    eventually(Duration::from_secs(5), || async {
        db.read(|tx| jobs::job_state(tx, "db_backup", BACKUP_JOB_KEY))
            .await
            .unwrap()
            == Some(JobState::Queued)
    })
    .await;
    let run_after: Timestamp = db
        .read(|tx| -> Result<Timestamp, Error> {
            Ok(tx.query_row(
                "SELECT run_after FROM jobs WHERE kind = 'db_backup'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(run_after >= now.saturating_add(interval));
    assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 1);
    let _ = stop.send(());
    handle.await.unwrap().unwrap();

    // Re-scheduling at start-up keeps the next run a full interval after the backup.
    let later = Timestamp::now();
    db.write(move |tx| schedule_backups(tx, interval, later))
        .await
        .unwrap();
    let rescheduled: Timestamp = db
        .read(|tx| -> Result<Timestamp, Error> {
            Ok(tx.query_row(
                "SELECT run_after FROM jobs WHERE kind = 'db_backup'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(rescheduled >= now.saturating_add(interval));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_backup_cleans_up_before_the_next_one_starts() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    db.write_chunked(
        0..50_000i64,
        5_000,
        |tx, ids: Vec<i64>| -> Result<(), Error> {
            let mut stmt = tx.prepare_cached("INSERT INTO counters (id, n) VALUES (?1, ?1)")?;
            for id in ids {
                stmt.execute([id])?;
            }
            Ok(())
        },
    )
    .await
    .unwrap();
    let at = t0();
    // Dropped right after it started.
    let aborted = tokio::time::timeout(Duration::ZERO, db.backup(&backups, at)).await;
    assert!(aborted.is_err());
    // Same name, immediately: waits for the cancelled copy to clean up.
    match db.backup(&backups, at).await {
        Ok(report) => assert!(report.integrity_ok),
        // The first copy had already finished before it saw the cancellation.
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::AlreadyExists),
        Err(e) => panic!("{e:?}"),
    }
    let names: Vec<String> = std::fs::read_dir(&backups)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec![backup_file_name(at).unwrap()]);
}

#[test]
fn prune_leaves_a_backup_in_progress_alone() {
    let dir = tempfile::tempdir().unwrap();
    let now = t0();
    let name = backup_file_name(now.saturating_sub(Duration::from_secs(60))).unwrap();
    let partial = format!(".{}.db.partial", name.strip_suffix(".db").unwrap());
    std::fs::write(dir.path().join(&partial), b"x").unwrap();
    assert!(prune_backups(dir.path(), 0, now).unwrap().is_empty());
    assert!(dir.path().join(partial).exists());
}

#[tokio::test]
async fn foreign_partial_with_the_same_name_is_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir_all(&backups).unwrap();
    let db = open(&dir);
    let at = t0();
    let name = backup_file_name(at).unwrap();
    let partial = backups.join(format!(".{}.db.partial", name.strip_suffix(".db").unwrap()));
    std::fs::write(&partial, b"another writer").unwrap();
    let r = db.backup(&backups, at).await;
    assert!(
        matches!(&r, Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::AlreadyExists),
        "{r:?}"
    );
    assert_eq!(std::fs::read(&partial).unwrap(), b"another writer");
    assert!(db.read(|tx| last_backup(tx)).await.unwrap().is_none());
}

#[test]
fn daily_at_parses_and_finds_the_next_local_time() {
    let plus3 = time::UtcOffset::from_hms(3, 0, 0).unwrap();
    let daily = DailyAt::parse("03:30", plus3).unwrap();
    assert_eq!(daily.time, time::Time::from_hms(3, 30, 0).unwrap());
    for bad in ["3:30", "24:00", "03:60", "ab:cd", "03:30:00", "0330", ""] {
        assert!(DailyAt::parse(bad, plus3).is_none(), "{bad}");
    }
    let at = |iso: &str| {
        Timestamp::from_offset_date_time(
            time::OffsetDateTime::parse(iso, &time::format_description::well_known::Rfc3339)
                .unwrap(),
        )
    };
    // 12:30 local: tomorrow 03:30 local.
    assert_eq!(
        daily.next_after(at("2025-11-28T09:30:00Z")).unwrap(),
        at("2025-11-29T00:30:00Z")
    );
    // 03:00 local: today.
    assert_eq!(
        daily.next_after(at("2025-11-28T00:00:00Z")).unwrap(),
        at("2025-11-28T00:30:00Z")
    );
    // Exactly at the time: strictly after, so tomorrow.
    assert_eq!(
        daily.next_after(at("2025-11-28T00:30:00Z")).unwrap(),
        at("2025-11-29T00:30:00Z")
    );
}

#[test]
fn daily_at_in_a_zone_follows_daylight_saving_changes() {
    let tz = jiff::tz::TimeZone::get("Europe/Berlin").unwrap();
    let at = |iso: &str| {
        Timestamp::from_offset_date_time(
            time::OffsetDateTime::parse(iso, &time::format_description::well_known::Rfc3339)
                .unwrap(),
        )
    };
    let daily = DailyAt::parse_in("03:30", tz.clone()).unwrap();
    assert!(DailyAt::parse_in("3:30", tz.clone()).is_none());
    // Winter (UTC+1): 03:30 local is 02:30Z.
    assert_eq!(
        daily.next_after(at("2025-03-28T12:00:00Z")).unwrap(),
        at("2025-03-29T02:30:00Z")
    );
    // The night of the spring change: 03:30 CEST (UTC+2) is 01:30Z, not 02:30Z.
    assert_eq!(
        daily.next_after(at("2025-03-29T02:30:00Z")).unwrap(),
        at("2025-03-30T01:30:00Z")
    );
    assert_eq!(
        daily.next_after(at("2025-03-30T01:30:00Z")).unwrap(),
        at("2025-03-31T01:30:00Z")
    );
    // Autumn change back to UTC+1.
    assert_eq!(
        daily.next_after(at("2025-10-25T12:00:00Z")).unwrap(),
        at("2025-10-26T02:30:00Z")
    );
    // A time skipped by the spring gap runs right after the gap; a repeated time of
    // the autumn fold runs at its first occurrence.
    let gap = DailyAt::parse_in("02:30", tz.clone()).unwrap();
    assert_eq!(
        gap.next_after(at("2025-03-29T12:00:00Z")).unwrap(),
        at("2025-03-30T01:30:00Z")
    );
    assert_eq!(
        gap.next_after(at("2025-10-25T12:00:00Z")).unwrap(),
        at("2025-10-26T00:30:00Z")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daily_schedule_catches_up_a_missed_run() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    let hour = Duration::from_secs(3600);
    let job = BackupJob {
        dir: backups.clone(),
        interval: hour * 24,
        retention_days: 14,
        daily_at: Some(DailyAt::parse("03:30", time::UtcOffset::UTC).unwrap()),
    };
    let run_after = || async {
        db.read(|tx| -> Result<Timestamp, Error> {
            Ok(tx.query_row(
                "SELECT run_after FROM jobs WHERE kind = 'db_backup'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
    };
    let schedule = |now: Timestamp| {
        let job = job.clone();
        let db = db.clone();
        async move {
            db.write(move |tx| schedule_backup_job(tx, &job, now))
                .await
                .unwrap();
        }
    };
    // 2025-11-28T09:30:00.123Z: no backup yet, so one is due at once.
    let t = Timestamp::from_unix_ms(1_764_322_200_123);
    schedule(t).await;
    assert_eq!(run_after().await, t);

    // A fresh backup: the next one is at the next 03:30.
    db.backup(&backups, t).await.unwrap();
    db.write(|tx| -> Result<(), Error> {
        tx.execute("DELETE FROM jobs WHERE kind = 'db_backup'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let later = t.saturating_add(hour);
    schedule(later).await;
    let tomorrow_0330 = Timestamp::from_unix_ms(1_764_387_000_000); // 2025-11-29T03:30Z
    assert_eq!(run_after().await, tomorrow_0330);
    // Re-scheduling never moves a queued job later.
    schedule(later.saturating_add(hour)).await;
    assert_eq!(run_after().await, tomorrow_0330);

    // Restarted after more than `interval` without a backup: due at once.
    db.write(|tx| -> Result<(), Error> {
        tx.execute("DELETE FROM jobs WHERE kind = 'db_backup'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let overdue = t.saturating_add(hour * 25);
    schedule(overdue).await;
    assert_eq!(run_after().await, overdue);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_older_backup_finishing_later_does_not_replace_the_last_one() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    let newer = t0().saturating_add(Duration::from_secs(60));
    db.backup(&backups, newer).await.unwrap();
    let older = db.backup(&backups, t0()).await.unwrap();
    assert!(older.integrity_ok);
    let info = db.read(|tx| last_backup(tx)).await.unwrap().unwrap();
    assert_eq!(info.at, newer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreadable_last_backup_record_does_not_block_scheduling() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let db = open(&dir);
    let now = t0();
    db.write(move |tx| -> Result<(), Error> {
        tx.execute(
            "INSERT INTO settings (key, value_json, updated_at)
             VALUES ('backup.last', '{\"when\": \"yesterday\"}', ?1)",
            [now],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(db.read(|tx| last_backup(tx)).await.unwrap().is_none());
    assert!(db.stats().await.unwrap().last_backup.is_none());
    let interval = Duration::from_secs(24 * 3600);
    db.write(move |tx| schedule_backups(tx, interval, now))
        .await
        .unwrap();
    let report = db.backup(&backups, now).await.unwrap();
    let info = db.read(|tx| last_backup(tx)).await.unwrap().unwrap();
    assert_eq!(info.path, report.path);
}
