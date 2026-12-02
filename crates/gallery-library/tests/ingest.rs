//! Ingest pipeline end to end on a generated library, through the real (sandboxed)
//! media worker: placement and naming, dedupe, crash recovery, reconcile, the jobs and
//! graceful shutdown. Every file is generated in a temp dir.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gallery_db::jobs::{Clock, EngineConfig, JobEngine};
use gallery_db::rusqlite::{self, params};
use gallery_db::{Db, DbOptions, Migration, MigrationSet};
use gallery_library::files::LocalFiles;
use gallery_library::ingest::cli::FileOutcome;
use gallery_library::ingest::derive::MediaDerivatives;
use gallery_library::ingest::jobs::{JobSettings, register_handlers};
use gallery_library::ingest::{
    ClientMapping, CommitConfig, Committed, Ingest, IngestConfig, IngestError, UploadLimits,
};
use gallery_library::{EventRules, Library, LibrarySettings};
use gallery_media::fixtures::{self, ExifSpec, VideoKind};
use gallery_media::{DerivativeCache, Derivatives, MediaWorkerPool, SandboxPolicy, WorkerConfig};
use gallery_types::{MediaId, Timestamp};

const NOW: Timestamp = Timestamp::from_unix_ms(1_715_938_200_000);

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

fn migrations() -> [MigrationSet; 6] {
    [
        gallery_db::CORE_MIGRATIONS,
        AUTH,
        gallery_library::MIGRATIONS,
        gallery_library::ingest::MIGRATIONS,
        FACES,
        gallery_library::sync::MIGRATIONS,
    ]
}

struct Env {
    _tmp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
    src: PathBuf,
    db: Db,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("library");
        let src = base.join("incoming");
        for d in [&root, &src, &base.join("cache"), &base.join("trash")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let mut options = DbOptions::new(base.join("gallery.db"));
        options.readers = 2;
        let db = Db::open(&options, &migrations(), NOW).unwrap();
        Env {
            _tmp: tmp,
            base,
            root,
            src,
            db,
        }
    }

    fn staging(&self) -> PathBuf {
        self.root.join(".gallery-staging")
    }

    fn ingest(&self) -> Ingest {
        self.ingest_with(|_| {})
    }

    fn ingest_with(&self, adjust: impl FnOnce(&mut IngestConfig)) -> Ingest {
        let cache = DerivativeCache::open(self.base.join("cache")).unwrap();
        let mut cfg = IngestConfig {
            roots: vec![self.root.clone()],
            staging_dir: self.staging(),
            trash_dir: self.base.join("trash"),
            directory_pattern: "%Y/%m/%d".into(),
            default_tz: jiff::tz::TimeZone::get("Europe/Moscow").unwrap(),
            commit: CommitConfig {
                events: EventRules::default(),
                mapping: ClientMapping::default(),
                faces_enabled: true,
            },
            limits: UploadLimits::default(),
            hash_threads: 2,
            trash_retention_days: 30,
        };
        adjust(&mut cfg);
        let mut read = vec![self.root.clone()];
        if !cfg.staging_dir.starts_with(&self.root) {
            read.push(cfg.staging_dir.clone());
        }
        let policy = SandboxPolicy::new(read, cache.scratch_dir(), 4096, 120);
        let mut wc = WorkerConfig::new(policy);
        wc.program = PathBuf::from(env!("CARGO_BIN_EXE_gallery-library-test-worker"));
        wc.args = Vec::new();
        wc.workers = 2;
        wc.request_timeout = Duration::from_secs(60);
        wc.ffmpeg = gallery_media::ffmpeg::FfmpegConfig {
            timeout_secs: 60,
            ..Default::default()
        }
        .resolved();
        let media = Derivatives::new(MediaWorkerPool::new(wc), cache).unwrap();
        Ingest::new(self.db.clone(), cfg, media).unwrap()
    }

    fn put(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let p = self.src.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    async fn q<T: Send + 'static>(
        &self,
        f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> T {
        self.db
            .read(move |tx| f(tx).map_err(gallery_db::Error::from))
            .await
            .unwrap()
    }
}

fn photo(seed: u8, taken: &'static str) -> Vec<u8> {
    let mut img = fixtures::quadrants(64, 48);
    // A 16×16 block per seed survives JPEG quantisation: distinct content per seed.
    for y in 0..16 {
        for x in 0..16 {
            img.get_pixel_mut(x, y).0 = [seed, seed.wrapping_mul(7), 255 - seed];
        }
    }
    fixtures::jpeg_with_exif(
        &img,
        &ExifSpec {
            taken,
            ..ExifSpec::default()
        },
    )
}

fn clock() -> impl Fn() -> Timestamp + Sync {
    || NOW
}

fn imported(o: &FileOutcome) -> MediaId {
    match o {
        FileOutcome::Imported(m) => *m,
        other => panic!("expected an import, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pipeline_imports_photos_and_videos_with_metadata() {
    let env = Env::new();
    let ingest = env.ingest();
    let jpg = env.put("IMG_0001.JPG", &photo(1, "2021:07:04 13:45:10"));
    env.put("notes.txt", b"not media");
    let png = env.put("drawing.png", &fixtures::png(&fixtures::quadrants(32, 32)));
    let video = env.src.join("clip.avi");
    let with_video = fixtures::have_ffmpeg();
    if with_video {
        fixtures::video_file(VideoKind::Avi, 64, 48, &video);
    } else {
        eprintln!("ffmpeg not found: video part skipped");
    }

    let report = ingest
        .import_paths(std::slice::from_ref(&env.src), &clock())
        .await
        .unwrap();
    assert_eq!(report.failures(), 0, "{report:?}");
    let expected = if with_video { 3 } else { 2 };
    assert_eq!(
        report.files.len(),
        expected,
        "notes.txt is not walked: {report:?}"
    );

    let jpg_id = imported(&report.files.iter().find(|(p, _)| p == &jpg).unwrap().1);
    type Row = (
        String,
        String,
        Option<i64>,
        Option<f64>,
        Option<i64>,
        bool,
        bool,
        String,
    );
    let row: Row = env
        .q(move |tx| {
            tx.query_row(
                "SELECT m.rel_path, m.taken_local, m.taken_offset_min, m.lat, m.event_id, \
                     m.sha256 IS NOT NULL, m.md5 IS NOT NULL, r.source \
                 FROM media m JOIN import_rolls r ON r.id = m.import_roll_id WHERE m.id = ?1",
                [jpg_id],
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
        })
        .await;
    assert_eq!(row.0, "2021/07/04/IMG_0001.JPG");
    assert_eq!(row.1, "2021-07-04T13:45:10");
    assert_eq!(row.2, Some(180));
    assert!(row.3.is_some(), "GPS imported");
    assert!(row.4.is_some(), "automatic event assigned");
    assert!(row.5 && row.6, "both digests stored");
    assert_eq!(row.7, "cli");
    assert!(env.root.join("2021/07/04/IMG_0001.JPG").is_file());
    assert!(jpg.is_file(), "the source is never moved or removed");

    let png_id = imported(&report.files.iter().find(|(p, _)| p == &png).unwrap().1);
    let (png_rel, png_taken): (String, Option<String>) = env
        .q(move |tx| {
            tx.query_row(
                "SELECT rel_path, taken_local FROM media WHERE id = ?1",
                [png_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await;
    assert_eq!(png_taken, None, "no capture time in the PNG");
    assert!(png_rel.ends_with("/drawing.png"), "{png_rel}");

    // Follow-up jobs: derivatives for everything, geo for the located photo, faces for
    // photos, transcode for the AVI.
    let jobs: Vec<(String, String, i64)> = env
        .q(|tx| {
            tx.prepare("SELECT kind, key, priority FROM jobs ORDER BY kind, key")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .await;
    let has = |kind: &str, id: MediaId| {
        jobs.iter()
            .any(|(k, key, _)| k == kind && *key == format!("media:{id}"))
    };
    assert!(has("derivatives", jpg_id) && has("derivatives", png_id));
    assert!(has("geo", jpg_id) && !has("geo", png_id));
    assert!(has("faces", jpg_id));
    if with_video {
        let vid = imported(&report.files.iter().find(|(p, _)| p == &video).unwrap().1);
        assert!(has("transcode", vid));
        let (kind, dur): (String, Option<i64>) = env
            .q(move |tx| {
                tx.query_row(
                    "SELECT kind, duration_ms FROM media WHERE id = ?1",
                    [vid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .await;
        assert_eq!(kind, "video");
        assert!(dur.is_some_and(|d| d > 500));
    }
    // Staging holds nothing but the lock directory.
    let left: Vec<_> = std::fs::read_dir(env.staging())
        .unwrap()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicates_and_collision_names_never_overwrite() {
    let env = Env::new();
    let ingest = env.ingest();
    let a = env.put("IMG_7.JPG", &photo(10, "2022:01:02 10:00:00"));
    let r = ingest
        .import_paths(std::slice::from_ref(&a), &clock())
        .await
        .unwrap();
    let first = imported(&r.files[0].1);

    // Same content again: a duplicate, nothing placed.
    let copy = env.put("copy-of-7.jpg", &std::fs::read(&a).unwrap());
    let r = ingest.import_paths(&[copy], &clock()).await.unwrap();
    assert_eq!(r.files[0].1, FileOutcome::Duplicate(first));

    // A different photo with the same name and day, and a foreign file squatting the
    // next name: suffixes `_1` (taken by the squatter) → `_2`.
    std::fs::write(
        env.root.join("2022/01/02/IMG_7_1.JPG"),
        b"someone else's file",
    )
    .unwrap();
    let other_dir = env.src.join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let b = other_dir.join("IMG_7.JPG");
    std::fs::write(&b, photo(20, "2022:01:02 11:00:00")).unwrap();
    let r = ingest.import_paths(&[b], &clock()).await.unwrap();
    let second = imported(&r.files[0].1);
    let rel: String = env
        .q(move |tx| {
            tx.query_row("SELECT rel_path FROM media WHERE id = ?1", [second], |r| {
                r.get(0)
            })
        })
        .await;
    assert_eq!(rel, "2022/01/02/IMG_7_2.JPG");
    assert_eq!(
        std::fs::read(env.root.join("2022/01/02/IMG_7_1.JPG")).unwrap(),
        b"someone else's file"
    );
    assert_eq!(
        std::fs::read(env.root.join("2022/01/02/IMG_7.JPG")).unwrap(),
        std::fs::read(&a).unwrap()
    );

    // An unsupported file is reported, nothing is placed.
    let junk = env.put("broken.jpg", b"definitely not a jpeg");
    let r = ingest.import_paths(&[junk], &clock()).await.unwrap();
    assert!(matches!(r.files[0].1, FileOutcome::Failed(_)), "{r:?}");

    // Ignored content is refused.
    let ign = photo(30, "2022:01:03 10:00:00");
    let sha = gallery_library::ingest::hash::sha256_of(&ign);
    env.db
        .write(move |tx| {
            tx.execute(
                "INSERT INTO ignored_hashes (sha256, reason, created_at) VALUES (?1, 'removed', 1)",
                [sha],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let p = env.put("ignored.jpg", &ign);
    let r = ingest.import_paths(&[p], &clock()).await.unwrap();
    assert!(
        matches!(&r.files[0].1, FileOutcome::Failed(m) if m.contains("removed")),
        "{r:?}"
    );
    assert!(!env.root.join("2022/01/03/ignored.jpg").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn interrupted_import_is_rolled_forward_once() {
    let env = Env::new();
    let crashed = env.ingest();
    crashed.testing_crash_after_place(true);
    let src = env.put("crash.jpg", &photo(40, "2023:03:04 12:00:00"));
    let r = crashed.import_paths(&[src], &clock()).await.unwrap();
    assert!(
        matches!(&r.files[0].1, FileOutcome::Failed(m) if m.contains("simulated")),
        "{r:?}"
    );
    let target = env.root.join("2023/03/04/crash.jpg");
    assert!(target.is_file(), "placed before the crash");
    let (journal, media): (i64, i64) = env
        .q(|tx| {
            tx.query_row(
                "SELECT (SELECT count(*) FROM ingest_journal), (SELECT count(*) FROM media)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await;
    assert_eq!((journal, media), (1, 0));

    // While the importing process lives, another one leaves its placement alone.
    let other = env.ingest();
    assert_eq!(other.recover(NOW).await.unwrap(), 0);
    drop(other);

    // The process dies (its instance lock is released); the next start recovers.
    drop(crashed);
    let next = env.ingest();
    assert_eq!(next.recover(NOW).await.unwrap(), 1);
    let (journal, media, rel): (i64, i64, String) = env
        .q(|tx| {
            tx.query_row(
                "SELECT (SELECT count(*) FROM ingest_journal), (SELECT count(*) FROM media), \
                        (SELECT rel_path FROM media)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await;
    assert_eq!((journal, media), (0, 1));
    assert_eq!(rel, "2023/03/04/crash.jpg");
    assert!(target.is_file());
    // Idempotent.
    assert_eq!(next.recover(NOW).await.unwrap(), 0);
    let media: i64 = env
        .q(|tx| tx.query_row("SELECT count(*) FROM media", [], |r| r.get(0)))
        .await;
    assert_eq!(media, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconcile_imports_rebinds_and_tracks_offline() {
    let env = Env::new();
    let ingest = env.ingest();
    let pool = gallery_db::jobs::CpuPool::new(1);
    std::fs::create_dir_all(env.root.join("2020")).unwrap();
    std::fs::write(
        env.root.join("2020/a.jpg"),
        photo(50, "2020:05:06 07:08:09"),
    )
    .unwrap();
    std::fs::write(env.root.join("2020/readme.txt"), b"ignored by the walk").unwrap();
    std::fs::write(env.root.join("2020/bad.jpg"), b"not a jpeg").unwrap();

    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!((r.imported, r.skipped), (1, 1), "{r:?}");
    let id: i64 = env
        .q(|tx| {
            tx.query_row(
                "SELECT id FROM media WHERE rel_path = '2020/a.jpg'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    // The unsupported file is remembered, not hashed again.
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!((r.imported, r.skipped, r.failed), (0, 1, 0), "{r:?}");

    // Moved: the row follows the file (same id).
    std::fs::rename(env.root.join("2020/a.jpg"), env.root.join("2020/moved.jpg")).unwrap();
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!((r.rebound, r.imported, r.offline), (1, 0, 0), "{r:?}");
    let rel: String = env
        .q(move |tx| {
            tx.query_row("SELECT rel_path FROM media WHERE id = ?1", [id], |r| {
                r.get(0)
            })
        })
        .await;
    assert_eq!(rel, "2020/moved.jpg");

    // Vanished → offline; back → online.
    let bytes = std::fs::read(env.root.join("2020/moved.jpg")).unwrap();
    std::fs::remove_file(env.root.join("2020/moved.jpg")).unwrap();
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!(r.offline, 1, "{r:?}");
    std::fs::write(env.root.join("2020/moved.jpg"), &bytes).unwrap();
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!(r.online, 1, "{r:?}");

    // An empty (unmounted) root takes nothing offline.
    std::fs::remove_dir_all(&env.root).unwrap();
    std::fs::create_dir_all(&env.root).unwrap();
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!((r.roots_skipped, r.offline), (1, 0), "{r:?}");
}

fn library(env: &Env, ingest: &Ingest) -> Library {
    let trash = env.base.join("trash");
    Library::new(
        env.db.clone(),
        LibrarySettings::for_tests(trash.clone()),
        Arc::new(LocalFiles::new(trash)),
        Arc::new(MediaDerivatives::new(ingest.clone())),
    )
}

fn engine(env: &Env, ingest: &Ingest) -> JobEngine {
    let clock: Clock = Arc::new(|| NOW);
    let mut e = JobEngine::new(env.db.clone(), "test", clock).with_config(EngineConfig {
        cpu_slots: 2,
        idle_poll: Duration::from_millis(100),
        lease_check: Duration::from_secs(5),
        shutdown_grace: Duration::from_secs(20),
    });
    register_handlers(
        &mut e,
        ingest,
        &library(env, ingest),
        &JobSettings {
            media_concurrency: 2,
            ..JobSettings::default()
        },
    );
    e
}

async fn job_state(env: &Env, kind: &'static str, key: String) -> Option<String> {
    env.q(move |tx| {
        use rusqlite::OptionalExtension;
        tx.query_row(
            "SELECT state FROM jobs WHERE kind = ?1 AND key = ?2",
            params![kind, key],
            |r| r.get(0),
        )
        .optional()
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sha256_backfill_retries_rows_it_could_not_hash() {
    let env = Env::new();
    let ingest = env.ingest();
    let mut ids = Vec::new();
    for i in 0..2u8 {
        let p = env.put(&format!("h{i}.jpg"), &photo(90 + i, "2024:02:03 10:00:00"));
        let r = ingest.import_paths(&[p], &clock()).await.unwrap();
        ids.push(imported(&r.files[0].1));
    }
    let (good, gone) = (ids[0], ids[1]);
    // Both lose their hashes; one file is unreadable for now (moved away).
    let rel: String = env
        .q(move |tx| {
            tx.query_row("SELECT rel_path FROM media WHERE id = ?1", [gone], |r| {
                r.get(0)
            })
        })
        .await;
    let away = env.base.join("away.jpg");
    std::fs::rename(env.root.join(&rel), &away).unwrap();
    env.db
        .write(|tx| {
            tx.execute("UPDATE media SET sha256 = NULL, md5 = NULL", [])?;
            gallery_library::ingest::jobs::enqueue_sha256_backfill(tx, NOW)
        })
        .await
        .unwrap();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(engine(&env, &ingest).run(async move {
        let _ = stop_rx.wait_for(|s| *s).await;
    }));
    let pending = move |tx: &rusqlite::Connection| {
        tx.query_row(
            "SELECT state, run_after, payload_json FROM jobs WHERE kind = 'sha256_backfill'",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
    };
    let mut job = env.q(pending).await;
    for _ in 0..600 {
        if job.0 == "queued" && job.1 > NOW.as_unix_ms() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        job = env.q(pending).await;
    }
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("engine stops")
        .unwrap()
        .unwrap();
    let hashed: Vec<bool> = env
        .q(move |tx| {
            [good, gone]
                .into_iter()
                .map(|id| {
                    tx.query_row(
                        "SELECT sha256 IS NOT NULL FROM media WHERE id = ?1",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )
                })
                .collect()
        })
        .await;
    assert_eq!(hashed, [true, false]);
    // The pass ended with a failure: a new pass from the start is queued for later.
    assert_eq!(job.0, "queued", "{job:?}");
    assert_eq!(
        job.1,
        NOW.saturating_add(gallery_library::ingest::jobs::BACKFILL_RETRY)
            .as_unix_ms()
    );
    let payload: gallery_library::ingest::jobs::BackfillPayload =
        serde_json::from_str(&job.2).unwrap();
    assert_eq!(payload, Default::default());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn derivative_jobs_run_and_shutdown_is_graceful() {
    let env = Env::new();
    let ingest = env.ingest();
    let mut ids = Vec::new();
    for i in 0..4u8 {
        let p = env.put(&format!("p{i}.jpg"), &photo(60 + i, "2024:02:03 10:00:00"));
        let r = ingest.import_paths(&[p], &clock()).await.unwrap();
        ids.push(imported(&r.files[0].1));
    }
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(engine(&env, &ingest).run(async move {
        let _ = stop_rx.wait_for(|s| *s).await;
    }));
    // Wait for the first item's derivatives, then stop while others may be in flight.
    let key = format!("media:{}", ids[0]);
    for _ in 0..600 {
        if job_state(&env, "derivatives", key.clone()).await.as_deref() == Some("done") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        job_state(&env, "derivatives", key).await.as_deref(),
        Some("done")
    );
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("engine stops")
        .unwrap()
        .unwrap();
    let states: Vec<String> = env
        .q(|tx| {
            tx.prepare("SELECT state FROM jobs WHERE kind = 'derivatives'")?
                .query_map([], |r| r.get(0))?
                .collect()
        })
        .await;
    assert!(
        states.iter().all(|s| s == "done" || s == "queued"),
        "nothing left running or failed: {states:?}"
    );
    // The cache holds the three variants of the finished item.
    let files = walk(&env.base.join("cache/d"));
    assert!(files.len() >= 3, "{files:?}");
    // geo/faces rows wait without handlers, untouched.
    let waiting: i64 = env
        .q(|tx| {
            tx.query_row(
                "SELECT count(*) FROM jobs WHERE kind IN ('geo', 'faces') AND state = 'queued' AND attempts = 0",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(waiting, 8);
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trash_retention_and_staging_gc() {
    let env = Env::new();
    let ingest = env.ingest();
    let p = env.put("old.jpg", &photo(70, "2019:01:01 10:00:00"));
    let r = ingest.import_paths(&[p], &clock()).await.unwrap();
    let id = imported(&r.files[0].1);
    let placed = env.root.join("2019/01/01/old.jpg");
    assert!(placed.is_file());
    let old = NOW.saturating_sub(Duration::from_secs(40 * 86_400));
    env.db
        .write(move |tx| {
            tx.execute(
                "UPDATE media SET trashed_at = ?2 WHERE id = ?1",
                params![id, old],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    // Run the job through the engine.
    let lib = library(&env, &ingest);
    let job = gallery_db::jobs::NewJob {
        kind: "trash_retention".into(),
        key: "trash".into(),
        payload: serde_json::json!({}),
        priority: 0,
        run_after: None,
        max_attempts: 3,
    };
    env.db.enqueue(job, NOW).await.unwrap();
    let (stop_tx, mut stop_rx) = tokio::sync::watch::channel(false);
    let run = tokio::spawn(engine(&env, &ingest).run(async move {
        let _ = stop_rx.wait_for(|s| *s).await;
    }));
    for _ in 0..200 {
        let n: i64 = env
            .q(|tx| tx.query_row("SELECT count(*) FROM media", [], |r| r.get(0)))
            .await;
        if n == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop_tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .expect("engine stops")
        .unwrap()
        .unwrap();
    let n: i64 = env
        .q(|tx| tx.query_row("SELECT count(*) FROM media", [], |r| r.get(0)))
        .await;
    assert_eq!(n, 0, "purged");
    assert!(!placed.exists(), "file unlinked by the purge path");
    let ignored: i64 = env
        .q(|tx| tx.query_row("SELECT count(*) FROM ignored_hashes", [], |r| r.get(0)))
        .await;
    assert_eq!(ignored, 1, "purged content is not re-imported");
    let next: String = env
        .q(|tx| {
            tx.query_row(
                "SELECT state FROM jobs WHERE kind = 'trash_retention'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(next, "queued", "re-scheduled");
    drop(lib);

    // Server trash directory: files older than the retention go.
    let trash = env.base.join("trash/2018");
    std::fs::create_dir_all(&trash).unwrap();
    std::fs::write(trash.join("x.jpg"), b"x").unwrap();
    assert_eq!(
        gallery_library::ingest::jobs::empty_trash_dir(
            &env.base.join("trash"),
            Duration::from_secs(3600)
        ),
        0,
        "too young"
    );
    assert_eq!(
        gallery_library::ingest::jobs::empty_trash_dir(&env.base.join("trash"), Duration::ZERO),
        1
    );
    assert!(!trash.exists(), "empty directories removed");

    // Staging GC: an expired upload loses its file and token; unknown old files go.
    env.db
        .write(|tx| {
            tx.execute(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'u', 'u', 'U', 'editor', zeroblob(16), 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO uploads (user_id, sha256, size, file_name, token_hash, expires_at, staging_name, created_at, updated_at) \
                 VALUES (1, zeroblob(32), 10, 'a.jpg', zeroblob(32), 5, 'up-old.part', 1, 1)",
                [],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    std::fs::write(env.staging().join("up-old.part"), b"partial").unwrap();
    let removed = ingest.collect_staging(NOW).await.unwrap();
    assert_eq!(removed, 1);
    assert!(!env.staging().join("up-old.part").exists());
    let state: String = env
        .q(|tx| tx.query_row("SELECT state FROM uploads", [], |r| r.get(0)))
        .await;
    assert_eq!(state, "expired");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_inputs_are_per_path_failures_not_fatal() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let ingest = env.ingest();
    let missing = env.src.join("does-not-exist.jpg");
    let tree = env.src.join("tree");
    let locked = tree.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("hidden.jpg"), photo(91, "2019:09:09 09:09:09")).unwrap();
    let good = tree.join("good.jpg");
    std::fs::write(&good, photo(92, "2019:09:09 10:09:09")).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    // Root ignores directory permissions; the locked case then cannot be observed.
    let enforced = std::fs::read_dir(&locked).is_err();

    let r = ingest
        .import_paths(&[missing.clone(), tree.clone()], &clock())
        .await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = r.unwrap();
    let outcome = |p: &std::path::Path| {
        r.files
            .iter()
            .find(|(f, _)| f == p)
            .map(|(_, o)| o.clone())
            .unwrap_or_else(|| panic!("{} not reported: {r:?}", p.display()))
    };
    assert!(matches!(outcome(&missing), FileOutcome::Failed(_)), "{r:?}");
    assert!(matches!(outcome(&good), FileOutcome::Imported(_)), "{r:?}");
    if enforced {
        assert!(matches!(outcome(&locked), FileOutcome::Failed(_)), "{r:?}");
        assert_eq!(r.failures(), 2, "{r:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn in_place_import_keeps_second_copies_and_reports_errors() {
    let env = Env::new();
    let ingest = env.ingest();
    std::fs::create_dir_all(env.root.join("x")).unwrap();
    let bytes = photo(80, "2018:08:08 08:08:08");
    std::fs::write(env.root.join("x/one.jpg"), &bytes).unwrap();
    std::fs::write(env.root.join("x/two.jpg"), &bytes).unwrap();
    let r = ingest
        .import_paths(&[env.root.join("x")], &clock())
        .await
        .unwrap();
    assert!(
        r.files
            .iter()
            .all(|(_, o)| matches!(o, FileOutcome::Imported(_))),
        "{r:?}"
    );
    let r = ingest
        .import_paths(&[env.root.join("x/one.jpg")], &clock())
        .await
        .unwrap();
    assert_eq!(r.files[0].1, FileOutcome::AlreadyInLibrary);
    // Error type sanity for the commit path.
    let e = IngestError::Ignored;
    assert!(e.to_string().contains("removed"));
    let _ = Committed::Imported(MediaId(1)).media_id();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreadable_subtree_is_not_taken_offline() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let ingest = env.ingest();
    let pool = gallery_db::jobs::CpuPool::new(1);
    let locked = env.root.join("locked");
    std::fs::create_dir_all(&locked).unwrap();
    std::fs::write(locked.join("a.jpg"), photo(90, "2017:01:01 10:00:00")).unwrap();
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!(r.imported, 1, "{r:?}");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&locked).is_ok();
    let r = ingest.reconcile(&pool, &clock()).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let r = r.unwrap();
    if !readable {
        assert_eq!(r.offline, 0, "{r:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_recoveries_resolve_a_row_once() {
    let env = Env::new();
    let crashed = env.ingest();
    crashed.testing_crash_after_place(true);
    let src = env.put("twice.jpg", &photo(91, "2016:06:06 06:06:06"));
    crashed.import_paths(&[src], &clock()).await.unwrap();
    drop(crashed);
    let (a, b) = (env.ingest(), env.ingest());
    let (ra, rb) = tokio::join!(a.recover(NOW), b.recover(NOW));
    assert_eq!(
        ra.unwrap() + rb.unwrap(),
        1,
        "exactly one process recovers the row"
    );
    assert!(
        env.root.join("2016/06/06/twice.jpg").is_file(),
        "the committed file stays"
    );
    let media: i64 = env
        .q(|tx| tx.query_row("SELECT count(*) FROM media", [], |r| r.get(0)))
        .await;
    assert_eq!(media, 1);
}

/// XMP keywords of a new file become tags (hierarchical ones as tag paths); a duplicate
/// of the content changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn xmp_keywords_become_tags_of_new_items() {
    let env = Env::new();
    let ingest = env.ingest();
    let xmp = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
<rdf:Description rdf:about="" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:lr="http://ns.adobe.com/lightroom/1.0/">
<dc:subject><rdf:Bag><rdf:li>Places</rdf:li><rdf:li>Питер</rdf:li><rdf:li>мост</rdf:li></rdf:Bag></dc:subject>
<lr:hierarchicalSubject><rdf:Bag><rdf:li>Places|Россия|Питер</rdf:li></rdf:Bag></lr:hierarchicalSubject>
</rdf:Description></rdf:RDF></x:xmpmeta>"#;
    let bytes = fixtures::jpeg_with_xmp(&photo(7, "2021:07:04 13:45:10"), xmp);
    let path = env.put("IMG_XMP.JPG", &bytes);
    let report = ingest
        .import_paths(std::slice::from_ref(&path), &clock())
        .await
        .unwrap();
    let id = imported(&report.files[0].1);
    let tags = env_tags(ingest.db(), id).await;
    assert_eq!(
        tags,
        vec!["Places/Россия/Питер".to_owned(), "мост".to_owned()]
    );

    // The same content again (another name): a duplicate, tags untouched; and a user
    // detaching a keyword tag is not undone by it.
    env.db
        .write(move |tx| -> gallery_db::Result<()> {
            tx.execute(
                "DELETE FROM media_tags WHERE media_id = ?1 AND tag_id = \
                 (SELECT id FROM tags WHERE name = 'мост')",
                [id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let again = env.put("copy.jpg", &bytes);
    let report = ingest
        .import_paths(std::slice::from_ref(&again), &clock())
        .await
        .unwrap();
    assert!(
        matches!(report.files[0].1, FileOutcome::Duplicate(m) if m == id),
        "{report:?}"
    );
    assert_eq!(
        env_tags(ingest.db(), id).await,
        vec!["Places/Россия/Питер".to_owned()]
    );
}

/// Full paths of the tags attached to `id`, sorted.
async fn env_tags(db: &Db, id: MediaId) -> Vec<String> {
    db.read(move |tx| -> gallery_db::Result<Vec<String>> {
        let mut stmt = tx.prepare(
            "WITH RECURSIVE p(id, path) AS ( \
                 SELECT id, name FROM tags WHERE parent_id IS NULL \
                 UNION ALL SELECT t.id, p.path || '/' || t.name FROM tags t JOIN p ON t.parent_id = p.id) \
             SELECT p.path FROM media_tags mt JOIN p ON p.id = mt.tag_id WHERE mt.media_id = ?1 \
             ORDER BY p.path",
        )?;
        let v = stmt
            .query_map([id], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(v)
    })
    .await
    .unwrap()
}

/// Staging on another file system than the library (`/dev/shm` when it is one):
/// the room check runs at placement, after the duplicate lookup, so a duplicate
/// finishes even when the library has no room; new content is refused then, and
/// copied once there is room.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cross_filesystem_room_is_checked_after_dedupe() {
    use gallery_library::ingest::uploads::{Created, TokenGrant, Uploader};
    use gallery_types::api::uploads::{CreateUploadRequest, FinishState};
    use gallery_types::client_meta::ClientMeta;
    use gallery_types::{Sha256Digest, UserId};
    use std::os::unix::fs::MetadataExt;

    let env = Env::new();
    let shm = Path::new("/dev/shm");
    let dev = |p: &Path| std::fs::metadata(p).ok().map(|m| m.dev());
    if dev(shm).is_none() || dev(shm) == dev(&env.root) {
        eprintln!("no second file system at /dev/shm; test skipped");
        return;
    }
    let staging_tmp = tempfile::tempdir_in(shm).unwrap();
    let staging = staging_tmp.path().join("staging");
    let ingest = env.ingest_with(|c| {
        c.staging_dir = staging.clone();
        c.limits.min_free_bytes = 1 << 20;
    });
    env.db
        .write(|tx| -> gallery_db::Result<()> {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1), \
                        (2, 'boris', 'boris', 'Boris', 'admin', randomblob(16), 1, 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let grant = |n: u8| TokenGrant {
        hash: [n; 32],
        expires: Timestamp::from_unix_ms(NOW.as_unix_ms() + 86_400_000),
    };
    let start = |user: i64, n: u8, bytes: Vec<u8>| {
        let ingest = ingest.clone();
        async move {
            let sha: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes).into();
            let created = ingest
                .create_upload(
                    Uploader {
                        user_id: UserId(user),
                        device_id: None,
                    },
                    CreateUploadRequest {
                        sha256: Sha256Digest(sha),
                        size: bytes.len() as u64,
                        file_name: format!("IMG_{n}.JPG"),
                        mtime: None,
                        client_meta: ClientMeta::default(),
                    },
                    grant(n),
                    NOW,
                )
                .await
                .unwrap();
            let Created::Upload { id, .. } = created else {
                panic!("expected a new upload, got {created:?}");
            };
            let body =
                futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(bytes))]);
            ingest
                .append_upload(id, [n; 32], 0, body, NOW)
                .await
                .unwrap();
            id
        }
    };
    let content = photo(9, "2022:01:02 10:00:00");
    let a = start(1, 1, content.clone()).await;
    let b = start(2, 2, content).await;
    let c = start(1, 3, photo(10, "2022:01:02 11:00:00")).await;

    let (state, m) = ingest.finish_upload(a, [1; 32], NOW).await.unwrap();
    assert_eq!(state, FinishState::Imported);

    ingest.testing_placement_free_bytes(Some(0));
    let (state, dup) = ingest.finish_upload(b, [2; 32], NOW).await.unwrap();
    assert_eq!(
        (state, dup),
        (FinishState::Duplicate, m),
        "a duplicate needs no room"
    );
    let err = ingest.finish_upload(c, [3; 32], NOW).await.unwrap_err();
    assert!(
        matches!(err, IngestError::InsufficientStorage),
        "new content is refused without room: {err:?}"
    );
    ingest.testing_placement_free_bytes(None);
    let (state, _) = ingest.finish_upload(c, [3; 32], NOW).await.unwrap();
    assert_eq!(state, FinishState::Imported, "copied once there is room");
}

/// A finish that crashed after placing its file must not be replayed once the upload
/// was resumed with a new token: the resumed request finishes it, with its metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resumed_upload_supersedes_an_interrupted_finish() {
    use gallery_library::ingest::uploads::{Created, TokenGrant, Uploader};
    use gallery_types::api::uploads::{CreateUploadRequest, FinishState};
    use gallery_types::client_meta::ClientMeta;
    use gallery_types::{Sha256Digest, UserId};

    let env = Env::new();
    env.db
        .write(|tx| -> gallery_db::Result<()> {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let bytes = photo(21, "2023:05:06 12:00:00");
    let sha: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes).into();
    let request = |name: &str| CreateUploadRequest {
        sha256: Sha256Digest(sha),
        size: bytes.len() as u64,
        file_name: name.into(),
        mtime: None,
        client_meta: ClientMeta::default(),
    };
    let who = Uploader {
        user_id: UserId(1),
        device_id: None,
    };
    let grant = |n: u8| TokenGrant {
        hash: [n; 32],
        expires: Timestamp::from_unix_ms(NOW.as_unix_ms() + 86_400_000),
    };

    let crashed = env.ingest();
    crashed.testing_crash_after_place(true);
    let created = crashed
        .create_upload(who, request("first.jpg"), grant(1), NOW)
        .await
        .unwrap();
    let Created::Upload { id, .. } = created else {
        panic!("expected a new upload, got {created:?}");
    };
    let body =
        futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(bytes.clone()))]);
    crashed
        .append_upload(id, [1; 32], 0, body, NOW)
        .await
        .unwrap();
    crashed.finish_upload(id, [1; 32], NOW).await.unwrap_err();
    assert!(env.root.join("2023/05/06/first.jpg").is_file(), "placed");

    // The client comes back, resumes the same upload under a new token and name.
    let resumed = crashed
        .create_upload(who, request("second.jpg"), grant(2), NOW)
        .await
        .unwrap();
    assert!(
        matches!(resumed, Created::Upload { id: r, offset, .. } if r == id && offset == bytes.len() as u64),
        "{resumed:?}"
    );

    // The process dies; the next start does not replay the superseded finish.
    drop(crashed);
    let next = env.ingest();
    assert_eq!(next.recover(NOW).await.unwrap(), 1);
    let (journal, media, state): (i64, i64, String) = env
        .q(move |tx| {
            tx.query_row(
                "SELECT (SELECT count(*) FROM ingest_journal), (SELECT count(*) FROM media), \
                        (SELECT state FROM uploads WHERE id = ?1)",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
        })
        .await;
    assert_eq!((journal, media), (0, 0), "nothing imported by recovery");
    assert_ne!(state, "failed", "the resumed upload is still usable");
    assert!(
        !env.root.join("2023/05/06/first.jpg").exists(),
        "the placed file went back to staging"
    );

    // The old token is dead; the new one finishes, under the new name.
    assert!(matches!(
        next.finish_upload(id, [1; 32], NOW).await,
        Err(IngestError::TokenInvalid)
    ));
    let (state, m) = next.finish_upload(id, [2; 32], NOW).await.unwrap();
    assert_eq!(state, FinishState::Imported);
    let rel: String = env
        .q(move |tx| {
            tx.query_row("SELECT rel_path FROM media WHERE id = ?1", [m], |r| {
                r.get(0)
            })
        })
        .await;
    assert_eq!(rel, "2023/05/06/second.jpg");
}

/// Claims and runs every due job of `kind` through `engine`.
async fn run_due(env: &Env, engine: &JobEngine, kind: &'static str) -> usize {
    let mut n = 0;
    loop {
        let claimed = env
            .db
            .write(move |tx| {
                gallery_db::jobs::claim(tx, kind, "test", Duration::from_secs(60), NOW)
            })
            .await
            .unwrap();
        let Some(job) = claimed else { return n };
        let (j, db) = (job.clone(), env.db.clone());
        let done = engine.dispatch(job).await;
        assert!(done.is_ok(), "{kind}: {done:?}");
        // As the engine does for a handler that returns without completing.
        let _ = db
            .write(move |tx| gallery_db::jobs::complete(tx, &j, NOW))
            .await;
        n += 1;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_probe_sets_the_facts_of_videos_imported_without_one() {
    use gallery_library::ingest::jobs::{kinds, video_probe_job};
    use gallery_library::roots::{RootKind, ensure_root};
    use gallery_library::testing::MediaFixture;
    use gallery_types::{MediaFormat, MediaKind};

    let env = Env::new();
    let ingest = env.ingest();
    // A landscape-coded clip shown portrait (display rotation 90°), as phones record.
    let plain = env.base.join("plain.mp4");
    fixtures::video_file(VideoKind::Mp4, 64, 48, &plain);
    std::fs::create_dir_all(env.root.join("2021")).unwrap();
    fixtures::video_with_rotation(&plain, &env.root.join("2021/rot.mp4"), 90);
    let root = env.root.clone();
    // As the Shotwell import stores them: coded size, orientation 1, Shotwell's duration.
    let (video, photo) = env
        .db
        .write(move |tx| {
            let root_id = ensure_root(tx, &root, RootKind::Library, NOW).unwrap();
            let mut v = MediaFixture::new(root_id, "2021/rot.mp4");
            v.kind = MediaKind::Video;
            v.format = MediaFormat::Mp4;
            let video = v.insert(tx, NOW).unwrap();
            let photo = MediaFixture::new(root_id, "2021/p.jpg")
                .insert(tx, NOW)
                .unwrap();
            tx.execute(
                "UPDATE media SET width = 64, height = 48, orientation = 1 WHERE id = ?1",
                [video],
            )?;
            tx.execute(
                "UPDATE media SET width = 30, height = 20, orientation = 1 WHERE id = ?1",
                [photo],
            )?;
            for id in [video, photo] {
                gallery_db::jobs::enqueue(tx, &video_probe_job(id), NOW)?;
            }
            Ok::<_, gallery_db::Error>((video, photo))
        })
        .await
        .unwrap();
    let facts = |id: MediaId| {
        env.q(move |tx| {
            tx.query_row(
                "SELECT width, height, orientation, duration_ms FROM media WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                    ))
                },
            )
        })
    };
    let changes = |id: MediaId| {
        env.q(move |tx| {
            tx.query_row(
                "SELECT count(*) FROM change_log WHERE entity = 'media' AND entity_id = ?1",
                [id],
                |r| r.get::<_, i64>(0),
            )
        })
    };
    let (video_changes, photo_changes) = (changes(video).await, changes(photo).await);
    let engine = engine(&env, &ingest);
    assert_eq!(run_due(&env, &engine, kinds::VIDEO_PROBE).await, 2);
    // The video: stored (coded) size, the rotation as a sideways orientation (as ingest
    // stores it for the same file), the probed duration; the API reports it portrait.
    let (w, h, o, d) = facts(video).await;
    assert_eq!((w, h), (64, 48));
    assert!(o == 6 || o == 8, "orientation {o}");
    assert!(d.is_some_and(|d| (900..=1100).contains(&d)), "{d:?}");
    assert_eq!(changes(video).await, video_changes + 1);
    let summary = env
        .db
        .read(move |tx| gallery_library::media::detail(tx, video))
        .await
        .unwrap()
        .summary;
    assert_eq!((summary.width, summary.height), (Some(48), Some(64)));
    // The photo keeps what it had.
    assert_eq!(facts(photo).await, (30, 20, 1, None));
    assert_eq!(changes(photo).await, photo_changes);
    // Idempotent: a second probe changes nothing and logs nothing.
    env.db
        .write(move |tx| gallery_db::jobs::enqueue(tx, &video_probe_job(video), NOW).map(drop))
        .await
        .unwrap();
    assert_eq!(run_due(&env, &engine, kinds::VIDEO_PROBE).await, 1);
    assert_eq!(facts(video).await, (64, 48, o, d));
    assert_eq!(changes(video).await, video_changes + 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_photo_movies_join_their_stills() {
    let env = Env::new();
    let ingest = env.ingest();
    // An iPhone Live Photo as copied off the phone: the still and the movie share the
    // Apple content identifier. The movie sorts first by name; stills go first anyway.
    let img = fixtures::quadrants(64, 48);
    let still = env.put(
        "IMG_0007.JPG",
        &fixtures::jpeg_with_exif(
            &img,
            &ExifSpec {
                apple_content_id: Some(fixtures::MOV_CONTENT_ID),
                ..ExifSpec::default()
            },
        ),
    );
    let movie = env.src.join("IMG_0007.MOV");
    fixtures::video_file(VideoKind::Mov, 64, 48, &movie);
    let r = ingest
        .import_paths(&[movie.clone(), still.clone()], &clock())
        .await
        .unwrap();
    assert_eq!(r.files.len(), 2);
    assert_eq!(r.files[0].0, movie, "the report keeps the given order");
    let photo = imported(&r.files[1].1);
    assert_eq!(imported(&r.files[0].1), photo, "the movie joined the still");
    let (items, kind, cid, movies): (i64, String, Option<String>, i64) = env
        .q(move |tx| {
            tx.query_row(
                "SELECT (SELECT count(*) FROM media), kind, content_id, \
                     (SELECT count(*) FROM media_files WHERE media_id = m.id AND role = 'live_movie') \
                 FROM media m WHERE id = ?1",
                [photo],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
        })
        .await;
    assert_eq!((items, kind.as_str(), movies), (1, "photo", 1));
    assert_eq!(cid.as_deref(), Some(fixtures::MOV_CONTENT_ID));
    // Another movie with that identifier: the still has its movie already, so this one
    // is an item of its own.
    let other = env.src.join("IMG_0008.MOV");
    fixtures::video_file(VideoKind::Mov, 96, 64, &other);
    let r = ingest.import_paths(&[other], &clock()).await.unwrap();
    let separate = imported(&r.files[0].1);
    assert_ne!(separate, photo);
    let kind: String = env
        .q(move |tx| {
            tx.query_row("SELECT kind FROM media WHERE id = ?1", [separate], |r| {
                r.get(0)
            })
        })
        .await;
    assert_eq!(kind, "video");

    // Found in the library tree (reconcile): the same pairing, in place.
    let dir = env.root.join("2024");
    std::fs::create_dir_all(&dir).unwrap();
    let mut img2 = fixtures::quadrants(64, 48);
    img2.get_pixel_mut(0, 0).0 = [1, 2, 3];
    std::fs::write(
        dir.join("IMG_0100.JPG"),
        fixtures::jpeg_with_exif(
            &img2,
            &ExifSpec {
                apple_content_id: Some("0F0E0D0C-0B0A-4908-8706-050403020100"),
                ..ExifSpec::default()
            },
        ),
    )
    .unwrap();
    let movie2 = dir.join("IMG_0100.MOV");
    fixtures::video_file(VideoKind::Mov, 48, 32, &movie2);
    // The fixture's identifier, rewritten to the still's.
    let tagged = env.base.join("tagged.mov");
    let status = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&movie2)
        .args([
            "-c",
            "copy",
            "-movflags",
            "use_metadata_tags",
            "-metadata",
            "com.apple.quicktime.content.identifier=0F0E0D0C-0B0A-4908-8706-050403020100",
        ])
        .arg(&tagged)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::rename(&tagged, &movie2).unwrap();
    let pool = gallery_db::jobs::CpuPool::new(1);
    let rec = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!(rec.imported, 2, "{rec:?}");
    let (still_kind, live): (String, String) = env
        .q(|tx| {
            tx.query_row(
                "SELECT m.kind, f.rel_path FROM media m \
                 JOIN media_files f ON f.media_id = m.id AND f.role = 'live_movie' \
                 WHERE m.rel_path = '2024/IMG_0100.JPG'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        })
        .await;
    assert_eq!(
        (still_kind.as_str(), live.as_str()),
        ("photo", "2024/IMG_0100.MOV")
    );
    let rows: i64 = env
        .q(|tx| {
            tx.query_row(
                "SELECT count(*) FROM media WHERE rel_path = '2024/IMG_0100.MOV'",
                [],
                |r| r.get(0),
            )
        })
        .await;
    assert_eq!(rows, 0, "no item of its own");
}

/// Ids of the items listed with `origin=` / `origin_device=` (hidden included).
async fn origin_ids(
    env: &Env,
    origin: Option<gallery_types::MediaOrigin>,
    device: Option<gallery_types::DeviceId>,
) -> Vec<i64> {
    use gallery_types::api::media::{HiddenFilter, MediaListQuery};
    let page = env
        .db
        .read(move |tx| {
            gallery_library::query::list_media(
                tx,
                &MediaListQuery {
                    origin,
                    origin_device: device,
                    hidden: Some(HiddenFilter::Include),
                    ..MediaListQuery::default()
                },
                gallery_types::Visibility::All,
            )
        })
        .await
        .unwrap();
    let mut v: Vec<i64> = page.items.iter().map(|m| m.id.0).collect();
    v.sort_unstable();
    v
}

/// Every import path records where the item came from; an upload answered `known` /
/// `duplicate` creates no item, so the existing item keeps its origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_import_path_records_its_origin() {
    use gallery_library::ingest::uploads::{Created, TokenGrant, Uploader};
    use gallery_types::api::uploads::{CreateUploadRequest, FinishState};
    use gallery_types::client_meta::ClientMeta;
    use gallery_types::{DeviceId, MediaOrigin, Sha256Digest, UserId};

    let env = Env::new();
    let ingest = env.ingest();
    env.db
        .write(|tx| -> gallery_db::Result<()> {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'editor', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (1, 1, 'Pixel 8', 'android', '{}', 'jkt-1', '[\"sync\"]', 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // `gallery import`: two files; the second becomes a Shotwell row (no roll).
    env.put("cli.jpg", &photo(31, "2021:01:01 10:00:00"));
    let shotwell_bytes = photo(32, "2021:01:02 10:00:00");
    env.put("shotwell.jpg", &shotwell_bytes);
    let report = ingest
        .import_paths(std::slice::from_ref(&env.src), &clock())
        .await
        .unwrap();
    assert_eq!(report.failures(), 0, "{report:?}");
    let mut by_name = report
        .files
        .iter()
        .map(|(p, o)| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                imported(o).0,
            )
        })
        .collect::<std::collections::HashMap<_, _>>();
    let cli = by_name.remove("cli.jpg").unwrap();
    let shotwell = by_name.remove("shotwell.jpg").unwrap();
    assert_eq!(origin_ids(&env, Some(MediaOrigin::Cli), None).await, {
        let mut v = vec![cli, shotwell];
        v.sort_unstable();
        v
    });
    env.db
        .write(move |tx| -> gallery_db::Result<()> {
            tx.execute(
                "UPDATE media SET shotwell_kind = 'photo', shotwell_id = 7, import_roll_id = NULL \
                 WHERE id = ?1",
                [shotwell],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Reconcile finds a file placed in the library by hand.
    std::fs::create_dir_all(env.root.join("2019")).unwrap();
    std::fs::write(
        env.root.join("2019/found.jpg"),
        photo(33, "2019:01:01 10:00:00"),
    )
    .unwrap();
    let pool = gallery_db::jobs::CpuPool::new(1);
    let r = ingest.reconcile(&pool, &clock()).await.unwrap();
    assert_eq!(r.imported, 1, "{r:?}");
    let found: i64 = env
        .q(|tx| {
            tx.query_row(
                "SELECT id FROM media WHERE rel_path = '2019/found.jpg'",
                [],
                |r| r.get(0),
            )
        })
        .await;

    // Uploads: the browser's, the phone's, and the phone's copy of the Shotwell item.
    let upload = |who: Uploader, n: u8, bytes: Vec<u8>| {
        let ingest = ingest.clone();
        async move {
            let sha: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes).into();
            let created = ingest
                .create_upload(
                    who,
                    CreateUploadRequest {
                        sha256: Sha256Digest(sha),
                        size: bytes.len() as u64,
                        file_name: format!("UP_{n}.JPG"),
                        mtime: None,
                        client_meta: ClientMeta::default(),
                    },
                    TokenGrant {
                        hash: [n; 32],
                        expires: Timestamp::from_unix_ms(NOW.as_unix_ms() + 86_400_000),
                    },
                    NOW,
                )
                .await
                .unwrap();
            let id = match created {
                Created::Known(m) => return (None, m.0),
                Created::Upload { id, .. } => id,
            };
            let body =
                futures_util::stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(bytes))]);
            ingest
                .append_upload(id, [n; 32], 0, body, NOW)
                .await
                .unwrap();
            let (state, m) = ingest.finish_upload(id, [n; 32], NOW).await.unwrap();
            (Some(state), m.0)
        }
    };
    let browser = Uploader {
        user_id: UserId(1),
        device_id: None,
    };
    let phone = Uploader {
        user_id: UserId(1),
        device_id: Some(DeviceId(1)),
    };
    let (state, web) = upload(browser, 1, photo(34, "2022:03:04 10:00:00")).await;
    assert_eq!(state, Some(FinishState::Imported));
    let (state, from_phone) = upload(phone, 2, photo(35, "2022:03:05 10:00:00")).await;
    assert_eq!(state, Some(FinishState::Imported));
    let (state, again) = upload(phone, 3, shotwell_bytes).await;
    assert!(
        matches!(state, None | Some(FinishState::Duplicate)),
        "{state:?}"
    );
    assert_eq!(again, shotwell, "the phone's copy is the Shotwell item");

    assert_eq!(
        origin_ids(&env, Some(MediaOrigin::Cli), None).await,
        vec![cli]
    );
    assert_eq!(
        origin_ids(&env, Some(MediaOrigin::Shotwell), None).await,
        vec![shotwell]
    );
    assert_eq!(
        origin_ids(&env, Some(MediaOrigin::Reconcile), None).await,
        vec![found]
    );
    assert_eq!(
        origin_ids(&env, Some(MediaOrigin::Web), None).await,
        vec![web]
    );
    assert_eq!(
        origin_ids(&env, Some(MediaOrigin::Device), None).await,
        vec![from_phone]
    );
    assert_eq!(
        origin_ids(&env, None, Some(DeviceId(1))).await,
        vec![from_phone],
        "the phone's duplicate of the Shotwell item is not listed under the phone"
    );
    assert!(
        origin_ids(&env, Some(MediaOrigin::Other), None)
            .await
            .is_empty()
    );
}
