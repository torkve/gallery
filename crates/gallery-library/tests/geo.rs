//! Geolocation package: place assignment through the manual-location mutation, the
//! place hierarchy and filters, `/places`, the dominant place, the `geo` job with the
//! real media worker, the backfill, and map clustering on the database (invariants,
//! agreement with the bbox filter, EXPLAIN and latency on 100k located rows).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use gallery_db::jobs::{self, ClaimedJob, JobEngine};
use gallery_db::rusqlite::{Connection, params};
use gallery_library::geo::{self, cluster, job, places};
use gallery_library::media;
use gallery_library::query;
use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_media::fixtures::{self, ExifSpec};
use gallery_media::{DerivativeCache, Derivatives, MediaWorkerPool, SandboxPolicy, WorkerConfig};
use gallery_types::api::map::MapClustersQuery;
use gallery_types::api::media::{BulkOp, MediaListQuery, UpdateMediaRequest};
use gallery_types::api::places::{PlaceLevel, PlacesQuery};
use gallery_types::{BBox, GeoPoint, MediaId, PlaceId, Rating, RootId};
use proptest::prelude::*;

const SPB: GeoPoint = GeoPoint {
    lat: 59.94,
    lon: 30.31,
    alt: None,
};
const MOSCOW: GeoPoint = GeoPoint {
    lat: 55.7539,
    lon: 37.6208,
    alt: Some(150.0),
};
const PARIS: GeoPoint = GeoPoint {
    lat: 48.8534,
    lon: 2.3488,
    alt: None,
};

fn tz() -> jiff::tz::TimeZone {
    jiff::tz::TimeZone::get("Europe/Moscow").unwrap()
}

fn set_location(conn: &Connection, id: MediaId, loc: Option<GeoPoint>) {
    let r = UpdateMediaRequest {
        location: Some(loc),
        ..UpdateMediaRequest::default()
    };
    media::update(conn, id, &r, &tz(), gallery_types::Visibility::All, NOW).unwrap();
}

fn place_of(conn: &Connection, id: MediaId) -> Option<(String, String)> {
    conn.query_row(
        "SELECT p.name, p.country FROM media m JOIN places p ON p.id = m.place_id WHERE m.id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
}

fn place_id(conn: &Connection, id: MediaId) -> Option<PlaceId> {
    conn.query_row("SELECT place_id FROM media WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .unwrap()
}

/// Every item `/media` lists for `q`, following the cursor through all pages (small
/// pages, so multi-page listings are exercised too).
fn listed(conn: &Connection, q: MediaListQuery) -> Vec<i64> {
    let mut out = Vec::new();
    let mut cursor = None;
    loop {
        let page = query::list_media(
            conn,
            &MediaListQuery {
                limit: Some(37),
                cursor,
                ..q.clone()
            },
            gallery_types::Visibility::All,
        )
        .unwrap();
        out.extend(ids(&page.items));
        match page.next {
            Some(next) => cursor = Some(next),
            None => return out,
        }
    }
}

#[test]
fn manual_location_assigns_place_hierarchy() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", Some("2024-05-01T10:00:00"));
    let b = photo(&conn, root, "b.jpg", Some("2024-05-01T11:00:00"));
    let c = photo(&conn, root, "c.jpg", Some("2024-05-01T12:00:00"));
    set_location(&conn, a, Some(SPB));
    assert_eq!(
        place_of(&conn, a).unwrap(),
        ("Saint Petersburg".into(), "RU".into())
    );
    // The R*Tree follows (schema triggers).
    let in_tree: i64 = conn
        .query_row(
            "SELECT count(*) FROM media_geo_rtree WHERE id = ?1",
            [a],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(in_tree, 1);
    // Bulk: the same code path.
    let op = BulkOp::SetLocation {
        location: Some(MOSCOW),
    };
    let out = media::bulk(
        &conn,
        &[b, c],
        &op,
        &tz(),
        gallery_types::Visibility::All,
        NOW,
    )
    .unwrap();
    assert_eq!(out.changed.len(), 2);
    assert_eq!(place_of(&conn, b).unwrap().0, "Moscow");
    assert_eq!(place_of(&conn, c).unwrap().0, "Moscow");

    // Hierarchy: Russia → divisions → localities.
    let countries = places::list(
        &conn,
        &PlacesQuery {
            level: Some(PlaceLevel::Country),
            ..PlacesQuery::default()
        },
    )
    .unwrap();
    assert_eq!(countries.items.len(), 1);
    let ru = &countries.items[0];
    assert_eq!((ru.name.as_str(), ru.media_count), ("Russia", 3));
    assert_eq!(ru.names.get("ru").map(String::as_str), Some("Россия"));
    assert_eq!(ru.parent, None);
    let regions = places::list(
        &conn,
        &PlacesQuery {
            parent: Some(ru.id),
            ..PlacesQuery::default()
        },
    )
    .unwrap();
    let counts: Vec<(String, u64)> = regions
        .items
        .iter()
        .map(|p| (p.name.clone(), p.media_count))
        .collect();
    assert_eq!(
        counts,
        [("Moscow".to_owned(), 2), ("St. Petersburg".to_owned(), 1)]
    );
    assert!(regions.items.iter().all(|p| p.level == PlaceLevel::Admin1));
    let spb_region = regions.items[1].id;
    let cities = places::list(
        &conn,
        &PlacesQuery {
            parent: Some(spb_region),
            ..PlacesQuery::default()
        },
    )
    .unwrap();
    assert_eq!(cities.items.len(), 1);
    assert_eq!(cities.items[0].level, PlaceLevel::City);
    assert_eq!(cities.items[0].geoname_id, 498_817);
    let detail = places::get(&conn, cities.items[0].id).unwrap();
    assert_eq!(detail, cities.items[0]);
    assert!(matches!(
        places::get(&conn, PlaceId(999_999)),
        Err(gallery_library::Error::NotFound(_))
    ));

    // The place filter covers everything beneath the place.
    let q = |place| MediaListQuery {
        place: Some(place),
        ..MediaListQuery::default()
    };
    let mut all = listed(&conn, q(ru.id));
    all.sort_unstable();
    assert_eq!(all, [a.0, b.0, c.0]);
    assert_eq!(listed(&conn, q(spb_region)), [a.0]);
    assert_eq!(listed(&conn, q(cities.items[0].id)), [a.0]);
    // Free text sees the place, its division and country, in Russian too.
    let text = |s: &str| {
        let mut v = listed(
            &conn,
            MediaListQuery {
                q: Some(s.into()),
                ..MediaListQuery::default()
            },
        );
        v.sort_unstable();
        v
    };
    assert_eq!(text("петербург"), [a.0]);
    assert_eq!(text("russia"), [a.0, b.0, c.0]);
    assert_eq!(text("Россия"), [a.0, b.0, c.0]);
    assert_eq!(text("France"), Vec::<i64>::new());

    // Places search and paging.
    let found = places::list(
        &conn,
        &PlacesQuery {
            q: Some("москва".into()),
            ..PlacesQuery::default()
        },
    )
    .unwrap();
    assert!(
        found.items.iter().all(|p| p.name.contains("Moscow")),
        "{found:?}"
    );
    assert!(!found.items.is_empty());
    let mut cursor = None;
    let mut seen = Vec::new();
    loop {
        let page = places::list(
            &conn,
            &PlacesQuery {
                limit: Some(2),
                cursor: cursor.clone(),
                ..PlacesQuery::default()
            },
        )
        .unwrap();
        seen.extend(page.items.iter().map(|p| (p.media_count, p.id)));
        match page.next {
            Some(n) => cursor = Some(n),
            None => break,
        }
    }
    // Russia, Moscow (division), Moscow (city), St. Petersburg, Saint Petersburg.
    assert_eq!(seen.len(), 5);
    assert!(
        seen.windows(2)
            .all(|w| w[0].0 > w[1].0 || (w[0].0 == w[1].0 && w[0].1 < w[1].1))
    );

    // Hidden and trashed media are not counted; clearing detaches the place.
    conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [b])
        .unwrap();
    set_location(&conn, c, None);
    assert_eq!(place_id(&conn, c), None);
    let ru = places::get(&conn, ru.id).unwrap();
    assert_eq!(ru.media_count, 1);
    // Places were recorded in the change log once each when created (for
    // administrators) and announced once each when they became listed.
    let place_changes = changes(&conn)
        .into_iter()
        .filter(|(e, _, _)| e == "place")
        .count();
    assert_eq!(place_changes, 10);
    assert_eq!(announced(&conn, 0).len(), 5);
}

#[test]
fn places_query_validation() {
    let (conn, _) = conn();
    let long = "x".repeat(300);
    assert!(matches!(
        places::list(
            &conn,
            &PlacesQuery {
                q: Some(long),
                ..PlacesQuery::default()
            }
        ),
        Err(gallery_library::Error::Invalid { .. })
    ));
    assert!(matches!(
        places::list(
            &conn,
            &PlacesQuery {
                cursor: Some(gallery_types::api::common::Cursor("garbage".into())),
                ..PlacesQuery::default()
            }
        ),
        Err(gallery_library::Error::InvalidCursor)
    ));
}

#[test]
fn country_only_and_at_sea() {
    let (conn, root) = conn();
    let rural = photo(&conn, root, "r.jpg", None);
    let sea = photo(&conn, root, "s.jpg", None);
    // The Gulf of Bothnia: farther than the locality radius from any town, within the
    // country radius.
    set_location(
        &conn,
        rural,
        Some(GeoPoint {
            lat: 62.5,
            lon: 20.0,
            alt: None,
        }),
    );
    let level: Option<PlaceLevel> = conn
        .query_row(
            "SELECT g.level FROM media m JOIN geo_places g ON g.place_id = m.place_id WHERE m.id = ?1",
            [rural],
            |r| r.get(0),
        )
        .ok();
    assert_eq!(level, Some(PlaceLevel::Country));
    set_location(
        &conn,
        sea,
        Some(GeoPoint {
            lat: 0.0,
            lon: -150.0,
            alt: None,
        }),
    );
    assert_eq!(place_id(&conn, sea), None);
}

#[test]
fn dominant_place_of_a_selection() {
    let (conn, root) = conn();
    let ids: Vec<MediaId> = (0..5)
        .map(|i| photo(&conn, root, &format!("{i}.jpg"), None))
        .collect();
    assert_eq!(geo::dominant_place(&conn, &ids).unwrap(), None);
    for &id in &ids[..3] {
        set_location(&conn, id, Some(PARIS));
    }
    set_location(&conn, ids[3], Some(SPB));
    let d = geo::dominant_place(&conn, &ids).unwrap().unwrap();
    assert_eq!(d.place.name, "Paris");
    assert_eq!(d.place.country, "FR");
    assert_eq!((d.count, d.located), (3, 4));
    assert_eq!(d.name_ru.as_deref(), Some("Париж"));
    assert_eq!(geo::dominant_place(&conn, &[]).unwrap(), None);
}

// --- the job and the backfill ---

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    root_id: RootId,
    db: gallery_db::Db,
    media: Derivatives,
}

/// A media-worker front end over `root` and `cache_dir`; `adjust` changes the worker
/// settings.
fn worker_media(
    root: &Path,
    cache_dir: &Path,
    adjust: impl FnOnce(&mut WorkerConfig),
) -> Derivatives {
    let cache = DerivativeCache::open(cache_dir).unwrap();
    let policy = SandboxPolicy::new(vec![root.to_path_buf()], cache.scratch_dir(), 4096, 120);
    let mut wc = WorkerConfig::new(policy);
    wc.program = PathBuf::from(env!("CARGO_BIN_EXE_gallery-library-test-worker"));
    wc.args = Vec::new();
    wc.workers = 1;
    wc.request_timeout = Duration::from_secs(60);
    adjust(&mut wc);
    Derivatives::new(MediaWorkerPool::new(wc), cache).unwrap()
}

impl Env {
    async fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("lib");
        std::fs::create_dir_all(&root).unwrap();
        let db = db(tmp.path());
        let r = root.clone();
        let root_id = db
            .write(move |tx| ensure_root(tx, &r, RootKind::Library, NOW))
            .await
            .unwrap();
        let media = worker_media(&root, &tmp.path().join("cache"), |_| {});
        Env {
            _tmp: tmp,
            root,
            root_id,
            db,
            media,
        }
    }

    async fn add(&self, rel: &str, bytes: &[u8], roll_source: Option<&str>) -> MediaId {
        write(&self.root, rel, bytes);
        let fixture = MediaFixture::new(self.root_id, rel);
        let source = roll_source.map(str::to_owned);
        self.db
            .write(move |tx| {
                let mut f = fixture;
                if let Some(s) = source {
                    f.roll = Some(gallery_library::testing::insert_roll(tx, NOW, &s)?);
                }
                f.insert(tx, NOW)
            })
            .await
            .unwrap()
    }

    fn engine(&self, media: &Derivatives) -> JobEngine {
        let mut e = JobEngine::new(self.db.clone(), "test", Arc::new(|| NOW));
        geo::register_handlers(&mut e, media.clone(), job::default_kind_config());
        e
    }

    /// Claims and runs every due `geo` job.
    async fn run_jobs(&self) -> usize {
        self.run_jobs_with(&self.media).await
    }

    /// [`Env::run_jobs`] with another media worker.
    async fn run_jobs_with(&self, media: &Derivatives) -> usize {
        let mut n = 0;
        while let Some(r) = self.run_one_with(media).await {
            r.unwrap();
            n += 1;
        }
        n
    }

    /// Claims and runs the next due `geo` job with `media`; `None` when none is due.
    /// A failure is returned, not recorded (the job stays `running`).
    async fn run_one_with(&self, media: &Derivatives) -> Option<Result<(), jobs::JobError>> {
        let claimed: Option<ClaimedJob> = self
            .db
            .write(|tx| jobs::claim(tx, geo::KIND, "test", Duration::from_secs(60), NOW))
            .await
            .unwrap();
        Some(self.engine(media).dispatch(claimed?).await)
    }

    async fn scalar<T: gallery_db::rusqlite::types::FromSql + Send + 'static>(
        &self,
        sql: &'static str,
        id: MediaId,
    ) -> T {
        self.db
            .read(move |tx| {
                tx.query_row(sql, [id], |r| r.get::<_, T>(0))
                    .map_err(gallery_db::Error::from)
            })
            .await
            .unwrap()
    }
}

fn write(root: &Path, rel: &str, bytes: &[u8]) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, bytes).unwrap();
}

fn jpeg(gps: bool) -> Vec<u8> {
    fixtures::jpeg_with_exif(
        &fixtures::quadrants(64, 48),
        &ExifSpec {
            gps,
            ..ExifSpec::default()
        },
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn geo_job_reads_gps_once_and_assigns_the_place() {
    let env = Env::new().await;
    let with = env
        .add("2021/with.jpg", &jpeg(true), Some("shotwell"))
        .await;
    let without = env
        .add("2021/without.jpg", &jpeg(false), Some("shotwell"))
        .await;
    let garbage = env
        .add("2021/garbage.jpg", b"not a jpeg at all", None)
        .await;
    let uploaded = env.add("2021/uploaded.jpg", &jpeg(true), Some("web")).await;
    let manual = env.add("2021/manual.jpg", &jpeg(true), None).await;
    env.db
        .write(move |tx| {
            set_location(tx, manual, Some(PARIS));
            Ok::<_, gallery_library::Error>(())
        })
        .await
        .unwrap();

    let report = geo::backfill(&env.db, NOW).await.unwrap();
    // `uploaded` came through ingest (scanned there); `manual` is decided.
    assert_eq!(report.enqueued, 3);
    assert_eq!(env.run_jobs().await, 3);

    // 59°56'24"N 30°18'36"E, 12.5 m.
    let lat: f64 = env
        .scalar("SELECT lat FROM media WHERE id = ?1", with)
        .await;
    let lon: f64 = env
        .scalar("SELECT lon FROM media WHERE id = ?1", with)
        .await;
    let alt: f64 = env
        .scalar("SELECT alt FROM media WHERE id = ?1", with)
        .await;
    assert!((lat - 59.94).abs() < 1e-9 && (lon - 30.31).abs() < 1e-9 && (alt - 12.5).abs() < 1e-9);
    let src: String = env
        .scalar("SELECT location_source FROM media WHERE id = ?1", with)
        .await;
    assert_eq!(src, "exif");
    let name: String = env
        .scalar(
            "SELECT p.name FROM media m JOIN places p ON p.id = m.place_id WHERE m.id = ?1",
            with,
        )
        .await;
    assert_eq!(name, "Saint Petersburg");
    for (id, result) in [
        (with, "gps"),
        (without, "none"),
        (garbage, "unreadable"),
        (manual, "decided"),
    ] {
        let r: String = env
            .scalar("SELECT scan_result FROM geo_media WHERE media_id = ?1", id)
            .await;
        assert_eq!(r, result, "{id}");
    }
    let rows: i64 = env
        .scalar(
            "SELECT count(*) FROM geo_media WHERE media_id = ?1",
            uploaded,
        )
        .await;
    assert_eq!(rows, 0, "ingest-imported items are not rescanned");
    // The manual location stayed.
    let lat: f64 = env
        .scalar("SELECT lat FROM media WHERE id = ?1", manual)
        .await;
    assert_eq!(lat, PARIS.lat);

    // Nothing to do a second time: scanned items without GPS are not rescanned.
    let again = geo::backfill(&env.db, NOW).await.unwrap();
    assert_eq!(again, geo::BackfillReport::default());
    assert_eq!(env.run_jobs().await, 0);

    // A writer that changes coordinates directly leaves a stale place: the backfill's
    // sweep fixes it.
    env.db
        .write(move |tx| {
            tx.execute(
                "UPDATE media SET lat = ?2, lon = ?3 WHERE id = ?1",
                params![with, MOSCOW.lat, MOSCOW.lon],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let report = geo::backfill(&env.db, NOW).await.unwrap();
    assert_eq!(report.geocoded, 1);
    let name: String = env
        .scalar(
            "SELECT p.name FROM media m JOIN places p ON p.id = m.place_id WHERE m.id = ?1",
            with,
        )
        .await;
    assert_eq!(name, "Moscow");

    // A cleared location is not refilled from the file.
    env.db
        .write(move |tx| {
            set_location(tx, with, None);
            Ok::<_, gallery_library::Error>(())
        })
        .await
        .unwrap();
    assert_eq!(geo::backfill(&env.db, NOW).await.unwrap().enqueued, 0);
    // An explicit rescan does read it again, and fills the empty location.
    env.db
        .write(move |tx| job::request_rescan(tx, with, NOW))
        .await
        .unwrap();
    assert_eq!(env.run_jobs().await, 1);
    let src: String = env
        .scalar("SELECT location_source FROM media WHERE id = ?1", with)
        .await;
    assert_eq!(src, "exif");
}

#[tokio::test(flavor = "multi_thread")]
async fn geo_job_tolerates_missing_rows_and_files() {
    let env = Env::new().await;
    let gone = env.add("x/gone.jpg", &jpeg(true), None).await;
    std::fs::remove_file(env.root.join("x/gone.jpg")).unwrap();
    env.db
        .write(move |tx| {
            jobs::enqueue(tx, &job::geo_job(gone, 0), NOW)?;
            jobs::enqueue(tx, &job::geo_job(MediaId(424_242), 0), NOW)
        })
        .await
        .unwrap();
    assert_eq!(env.run_jobs().await, 2);
    // The missing file is left unscanned (retried by a later backfill).
    let scanned: Option<i64> = env
        .db
        .read(move |tx| {
            tx.query_row(
                "SELECT count(*) FROM geo_media WHERE media_id = ?1 AND scanned_at IS NOT NULL",
                [gone],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .ok();
    assert_eq!(scanned, Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_scanned_without_ffprobe_is_scanned_once_ffprobe_is_back() {
    let env = Env::new().await;
    let rel = "2021/clip.mov";
    let path = env.root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    fixtures::video_file(fixtures::VideoKind::Mov, 64, 48, &path);
    let mut fixture = MediaFixture::new(env.root_id, rel);
    fixture.kind = gallery_types::MediaKind::Video;
    fixture.format = gallery_types::MediaFormat::Mov;
    let video = env
        .db
        .write(move |tx| fixture.insert(tx, NOW))
        .await
        .unwrap();
    let scanned = |env: &Env| {
        let db = env.db.clone();
        async move {
            db.read(move |tx| {
                tx.query_row(
                    "SELECT count(*) FROM geo_media WHERE media_id = ?1 AND scanned_at IS NOT NULL",
                    [video],
                    |r| r.get::<_, i64>(0),
                )
                .map_err(gallery_db::Error::from)
            })
            .await
            .unwrap()
        }
    };

    // A host without ffprobe: the scan fails as retryable and records nothing.
    let no_ffprobe = worker_media(&env.root, &env._tmp.path().join("cache2"), |wc| {
        wc.ffmpeg.ffprobe = PathBuf::from("/nonexistent/ffprobe");
    });
    assert_eq!(geo::backfill(&env.db, NOW).await.unwrap().enqueued, 1);
    match env.run_one_with(&no_ffprobe).await {
        Some(Err(jobs::JobError::Retry { message, .. })) => {
            assert!(message.contains("ffprobe"), "{message}");
        }
        other => panic!("expected a retryable failure, got {other:?}"),
    }
    assert_eq!(scanned(&env).await, 0, "not marked unreadable");
    // Even after its last attempt failed, the item stays unscanned: the next start-up
    // backfill enqueues it again, and with ffprobe available it is read.
    env.db
        .write(|tx| {
            tx.execute(
                "UPDATE jobs SET state = 'failed', lease_owner = NULL, lease_until = NULL, \
                 finished_at = 1 WHERE kind = 'geo'",
                [],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(geo::backfill(&env.db, NOW).await.unwrap().enqueued, 1);
    assert_eq!(env.run_jobs().await, 1);
    assert_eq!(scanned(&env).await, 1);
    let lat: f64 = env
        .scalar("SELECT lat FROM media WHERE id = ?1", video)
        .await;
    assert!((lat - 59.94).abs() < 1e-6, "{lat}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_video_ffprobe_rejects_is_unreadable_for_good() {
    let env = Env::new().await;
    let good = env._tmp.path().join("good.mov");
    fixtures::video_file(fixtures::VideoKind::Mov, 64, 48, &good);
    // A truncated movie: still a QuickTime file by its header, but ffprobe fails on it.
    let bytes = std::fs::read(&good).unwrap();
    write(&env.root, "2021/broken.mov", &bytes[..bytes.len().min(200)]);
    let mut fixture = MediaFixture::new(env.root_id, "2021/broken.mov");
    fixture.kind = gallery_types::MediaKind::Video;
    fixture.format = gallery_types::MediaFormat::Mov;
    let video = env
        .db
        .write(move |tx| fixture.insert(tx, NOW))
        .await
        .unwrap();
    assert_eq!(geo::backfill(&env.db, NOW).await.unwrap().enqueued, 1);
    assert_eq!(env.run_jobs().await, 1);
    let r: String = env
        .scalar(
            "SELECT scan_result FROM geo_media WHERE media_id = ?1",
            video,
        )
        .await;
    assert_eq!(r, "unreadable");
    // Not retried at every start.
    assert_eq!(geo::backfill(&env.db, NOW).await.unwrap().enqueued, 0);
}

#[test]
fn the_migration_rescans_videos_marked_unreadable() {
    let (conn, root) = conn();
    let photo_id = photo(&conn, root, "bad.jpg", None);
    let mut v = MediaFixture::new(root, "clip.mov");
    v.kind = gallery_types::MediaKind::Video;
    v.format = gallery_types::MediaFormat::Mov;
    let video = v.insert(&conn, NOW).unwrap();
    for id in [photo_id, video] {
        conn.execute(
            "INSERT INTO geo_media (media_id, scanned_at, scan_result, scan_seq, updated_at) \
             VALUES (?1, 1, 'unreadable', 1, 1)",
            [id],
        )
        .unwrap();
    }
    conn.execute_batch(include_str!(
        "../migrations/geo/0003_rescan_unreadable_videos.sql"
    ))
    .unwrap();
    let result = |id: MediaId| -> Option<String> {
        conn.query_row(
            "SELECT scan_result FROM geo_media WHERE media_id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(result(photo_id).as_deref(), Some("unreadable"));
    assert_eq!(result(video), None);
    // A scan that was in flight while the migration ran is discarded.
    assert_eq!(job::scan_seq(&conn, video).unwrap(), 2);
}

// --- clustering on the database ---

fn insert_located(
    conn: &Connection,
    root: RootId,
    n: usize,
    seed: u64,
) -> Vec<(MediaId, f64, f64, i8)> {
    let mut rng = seed;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let lat = (next() % 1_800_000) as f64 / 10_000.0 - 90.0;
        let lon = (next() % 3_600_001) as f64 / 10_000.0 - 180.0;
        let rating = (next() % 7) as i8 - 1;
        let mut f = MediaFixture::new(root, format!("g/{seed}/{i}.jpg"));
        f.location = Some((lat, lon));
        f.rating = rating;
        let id = f.insert(conn, NOW).unwrap();
        out.push((id, lat, lon, rating));
    }
    out
}

fn cq(bbox: Option<&str>, zoom: u8) -> MapClustersQuery {
    MapClustersQuery {
        bbox: bbox.map(|b| b.parse().unwrap()),
        zoom,
        ..MapClustersQuery::default()
    }
}

#[test]
fn clusters_validate_zoom_and_respect_filters() {
    let (conn, root) = conn();
    assert!(matches!(
        cluster::clusters(&conn, &cq(None, 23), gallery_types::Visibility::All),
        Err(gallery_library::Error::Invalid { field: "zoom", .. })
    ));
    let pts = insert_located(&conn, root, 200, 7);
    let all = cluster::clusters(&conn, &cq(None, 3), gallery_types::Visibility::All).unwrap();
    assert_eq!(all.iter().map(|c| c.count).sum::<u64>(), 200);
    let good = pts.iter().filter(|p| p.3 >= 4).count() as u64;
    let q = MapClustersQuery {
        rating_min: Some(Rating::new(4).unwrap()),
        ..cq(None, 3)
    };
    let filtered = cluster::clusters(&conn, &q, gallery_types::Visibility::All).unwrap();
    assert_eq!(filtered.iter().map(|c| c.count).sum::<u64>(), good);
    // Antimeridian-crossing view: exactly the items on either side of it.
    let b: BBox = "170,-30,-170,30".parse().unwrap();
    let snapped = cluster::Grid::for_zoom(4).snap(&b);
    let inside = pts
        .iter()
        .filter(|p| {
            p.1 >= snapped.min_lat
                && p.1 <= snapped.max_lat
                && (p.2 >= snapped.min_lon || p.2 <= snapped.max_lon)
        })
        .count() as u64;
    let clusters = cluster::clusters(
        &conn,
        &cq(Some("170,-30,-170,30"), 4),
        gallery_types::Visibility::All,
    )
    .unwrap();
    assert_eq!(clusters.iter().map(|c| c.count).sum::<u64>(), inside);
    assert!(clusters.iter().all(|c| c.lon >= 157.5 || c.lon <= -157.5));
    // Trashed items are not on the map.
    conn.execute("UPDATE media SET trashed_at = 1", []).unwrap();
    assert!(
        cluster::clusters(&conn, &cq(None, 3), gallery_types::Visibility::All)
            .unwrap()
            .is_empty()
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, ..ProptestConfig::default() })]

    /// Every located item matching the filter is in exactly one cluster at every zoom,
    /// and `/media?bbox=<cluster bbox>` with the same filter lists exactly its items.
    #[test]
    fn clusters_agree_with_the_bbox_filter(seed in 1u64..u64::MAX, n in 1usize..120, zoom in 0u8..=22) {
        let (conn, root) = conn();
        let pts = insert_located(&conn, root, n, seed);
        // Some items without location and one hidden item do not show up.
        photo(&conn, root, "unlocated.jpg", None);
        conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [pts[0].0]).unwrap();
        let rating = Rating::new(0).unwrap();
        let q = MapClustersQuery { rating_min: Some(rating), ..cq(None, zoom) };
        let clusters = cluster::clusters(&conn, &q, gallery_types::Visibility::All).unwrap();
        let expected: Vec<i64> = pts.iter().skip(1).filter(|p| p.3 >= 0).map(|p| p.0 .0).collect();
        prop_assert_eq!(clusters.iter().map(|c| c.count).sum::<u64>(), expected.len() as u64);
        let mut seen = Vec::new();
        for c in &clusters {
            let mut members = listed(&conn, MediaListQuery {
                bbox: Some(c.bbox),
                rating_min: Some(rating),
                ..MediaListQuery::default()
            });
            prop_assert_eq!(members.len() as u64, c.count);
            prop_assert!(members.contains(&c.cover.0));
            seen.append(&mut members);
        }
        seen.sort_unstable();
        let mut expected = expected;
        expected.sort_unstable();
        prop_assert_eq!(seen, expected);
    }
}

#[test]
fn clusters_on_100k_rows_use_the_rtree_and_are_fast() {
    let (mut conn, root) = conn();
    let tx = conn.transaction().unwrap();
    // Dense around Saint Petersburg plus a world-wide scatter.
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO media (kind, root_id, rel_path, file_name, size, format, imported_at, \
                     rating, lat, lon, location_source) \
                 VALUES ('photo', ?1, ?2, 'x.jpg', 1, 'jpeg', 0, ?3, ?4, ?5, 'exif')",
            )
            .unwrap();
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        for i in 0..100_000u32 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let (u, v) = (
                (rng % 10_000) as f64 / 10_000.0,
                ((rng >> 20) % 10_000) as f64 / 10_000.0,
            );
            let (lat, lon) = if i % 2 == 0 {
                (59.8 + u * 0.3, 30.1 + v * 0.5)
            } else {
                (u * 170.0 - 85.0, v * 360.0 - 180.0)
            };
            stmt.execute(params![
                root,
                format!("p/{i}.jpg"),
                i64::from(i % 6),
                lat,
                lon
            ])
            .unwrap();
        }
    }
    tx.commit().unwrap();
    gallery_library::sqlfn::register(&conn).unwrap();

    let city = cq(Some("30.2,59.85,30.45,60.0"), 12);
    let plan = cluster::explain_clusters(&conn, &city, gallery_types::Visibility::All)
        .unwrap()
        .join("\n");
    assert!(plan.contains("VIRTUAL TABLE INDEX"), "{plan}");
    assert!(
        plan.contains("SEARCH m USING INTEGER PRIMARY KEY"),
        "{plan}"
    );

    let t = Instant::now();
    let world = cluster::clusters(&conn, &cq(None, 2), gallery_types::Visibility::All).unwrap();
    let world_ms = t.elapsed();
    assert_eq!(world.iter().map(|c| c.count).sum::<u64>(), 100_000);
    let t = Instant::now();
    let local = cluster::clusters(&conn, &city, gallery_types::Visibility::All).unwrap();
    let local_ms = t.elapsed();
    assert!(!local.is_empty() && local.len() <= cluster::MAX_CLUSTERS);
    // Generous bounds (debug build, shared machine).
    assert!(world_ms < Duration::from_secs(3), "world {world_ms:?}");
    assert!(local_ms < Duration::from_secs(2), "city {local_ms:?}");
    // The densest zoom without a bbox is capped by coarsening.
    let dense = cluster::clusters(&conn, &cq(None, 22), gallery_types::Visibility::All).unwrap();
    assert!(dense.len() <= cluster::MAX_CLUSTERS);
    assert_eq!(dense.iter().map(|c| c.count).sum::<u64>(), 100_000);
}

#[test]
fn decisions_beat_scans() {
    let (conn, root) = conn();
    let a = photo(&conn, root, "a.jpg", None);
    let b = photo(&conn, root, "b.jpg", None);
    let scanned = |id: MediaId| -> Option<String> {
        conn.query_row(
            "SELECT scan_result FROM geo_media WHERE media_id = ?1",
            [id],
            |r| r.get(0),
        )
        .ok()
    };
    // An explicit clear of an item that has no location is recorded as a decision.
    set_location(&conn, a, None);
    assert_eq!(scanned(a).as_deref(), Some("decided"));
    let queued = job::enqueue_unscanned(&conn, MediaId(0), 100, NOW).unwrap();
    assert_eq!(queued, [b]);
    // A scan that started before the decision does not write its position.
    let gps = job::Scan::Gps(SPB);
    let geocoder = geo::geocoder::Geocoder::embedded();
    assert!(!job::apply(&conn, geocoder, a, Some((gps, 0)), NOW).unwrap());
    assert_eq!(place_id(&conn, a), None);
    assert_eq!(scanned(a).as_deref(), Some("decided"));
    // An undecided item takes it.
    let seq = job::scan_seq(&conn, b).unwrap();
    assert!(job::apply(&conn, geocoder, b, Some((gps, seq)), NOW).unwrap());
    assert_eq!(place_of(&conn, b).unwrap().0, "Saint Petersburg");
    assert_eq!(scanned(b).as_deref(), Some("gps"));
    // A rescan requested while a scan reads the file: the old scan is discarded and the
    // item stays due for the fresh read.
    set_location(&conn, b, None);
    let seq = job::scan_seq(&conn, b).unwrap();
    job::request_rescan(&conn, b, NOW).unwrap();
    assert!(!job::apply(&conn, geocoder, b, Some((job::Scan::NoGps, seq)), NOW).unwrap());
    assert_eq!(scanned(b), None);
    let fresh = job::scan_seq(&conn, b).unwrap();
    job::apply(&conn, geocoder, b, Some((job::Scan::NoGps, fresh)), NOW).unwrap();
    assert_eq!(scanned(b).as_deref(), Some("none"));
    // The same during the very first scan of an item (no geo row yet).
    let c = photo(&conn, root, "c.jpg", None);
    let seq = job::scan_seq(&conn, c).unwrap();
    assert_eq!(seq, 0);
    job::request_rescan(&conn, c, NOW).unwrap();
    assert!(!job::apply(&conn, geocoder, c, Some((job::Scan::NoGps, seq)), NOW).unwrap());
    assert_eq!(scanned(c), None);
}

fn snapshot(version: u32, city_name: &str, city_lat: &str, city_ru: &str) -> geo::dataset::Dataset {
    let text = format!(
        "#gallery-geodata 1\n#dataset {version}\n\
         K\tXX\t100\t10.0\t20.0\tExampleland\t\n\
         A\tXX\t01\t200\t10.0\t20.0\tNorth\t\n\
         P\t300\t{city_lat}\t20.0\tXX\t01\t{city_name}\t\t{city_ru}\n"
    );
    geo::dataset::Dataset::parse(&text).unwrap()
}

#[test]
fn a_new_snapshot_refreshes_existing_places() {
    let (conn, _root) = conn();
    let v1 = snapshot(20240101, "Oldtown", "10.5", "");
    let first = places::refresh_places(&conn, &v1, NOW).unwrap();
    assert!(first.ran);
    assert_eq!(first.updated, 0);
    let city = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(0), NOW).unwrap();
    // Same version again: nothing to compare.
    assert!(!places::refresh_places(&conn, &v1, NOW).unwrap().ran);

    let seq_before: i64 = conn
        .query_row("SELECT coalesce(max(seq), 0) FROM change_log", [], |r| {
            r.get(0)
        })
        .unwrap();
    let v2 = snapshot(20250101, "Newtown", "10.75", "Новгород");
    let r = places::refresh_places(&conn, &v2, NOW).unwrap();
    assert!(r.ran);
    assert_eq!(r.updated, 1, "only the renamed city changed");
    let (name, lat, ru): (String, f64, Option<String>) = conn
        .query_row(
            "SELECT p.name, p.lat, g.name_ru FROM places p JOIN geo_places g ON g.place_id = p.id \
             WHERE p.id = ?1",
            [city],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (name.as_str(), lat, ru.as_deref()),
        ("Newtown", 10.75, Some("Новгород"))
    );
    let changes: Vec<(String, i64, String)> = conn
        .prepare("SELECT entity, entity_id, op FROM change_log WHERE seq > ?1")
        .unwrap()
        .query_map([seq_before], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        changes,
        vec![("place".to_owned(), city.0, "update".to_owned())]
    );
    assert!(!places::refresh_places(&conn, &v2, NOW).unwrap().ran);
}

#[test]
fn auto_name_names_unnamed_auto_events_once() {
    let (conn, root) = conn();
    let data = snapshot(20240101, "Oldtown", "10.5", "");
    let place = places::ensure_place(&conn, &data, geo::dataset::Entry::City(0), NOW).unwrap();
    let ev = |auto: bool, name: Option<&str>| -> i64 {
        conn.execute(
            "INSERT INTO events (name, auto, day_key, created_at, updated_at) \
             VALUES (?1, ?2, '2024-05-01', 0, 0)",
            params![name, auto],
        )
        .unwrap();
        conn.last_insert_rowid()
    };
    let auto_unnamed = ev(true, None);
    let auto_named = ev(true, Some("Дача"));
    let manual = ev(false, None);
    let unlocated = ev(true, None);
    for (i, (e, located)) in [
        (auto_unnamed, true),
        (auto_named, true),
        (manual, true),
        (unlocated, false),
    ]
    .into_iter()
    .enumerate()
    {
        let id = MediaFixture::new(root, format!("n{i}.jpg"))
            .insert(&conn, NOW)
            .unwrap();
        conn.execute(
            "UPDATE media SET event_id = ?2, place_id = ?3 WHERE id = ?1",
            params![id, e, located.then_some(place)],
        )
        .unwrap();
    }
    let named = geo::naming::name_events(&conn, 100, NOW).unwrap();
    assert_eq!(
        named.iter().map(|e| e.0).collect::<Vec<_>>(),
        vec![auto_unnamed]
    );
    let name: Option<String> = conn
        .query_row(
            "SELECT name FROM events WHERE id = ?1",
            [auto_unnamed],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(name.as_deref(), Some("Oldtown"));
    // The owner clears the name: it is not named again.
    conn.execute(
        "UPDATE events SET name = NULL WHERE id = ?1",
        [auto_unnamed],
    )
    .unwrap();
    assert!(
        geo::naming::name_events(&conn, 100, NOW)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_new_snapshot_relinks_the_hierarchy() {
    let (conn, _root) = conn();
    let v1 = snapshot(20240101, "Oldtown", "10.5", "");
    places::refresh_places(&conn, &v1, NOW).unwrap();
    let city = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(0), NOW).unwrap();
    // v2 moves the city into a new division.
    let text = "#gallery-geodata 1\n#dataset 20250101\n\
         K\tXX\t100\t10.0\t20.0\tExampleland\t\n\
         A\tXX\t01\t200\t10.0\t20.0\tNorth\t\n\
         A\tXX\t02\t201\t11.0\t21.0\tSouth\t\n\
         P\t300\t10.5\t20.0\tXX\t02\tOldtown\t\t\n";
    let v2 = geo::dataset::Dataset::parse(text).unwrap();
    assert_eq!(places::refresh_places(&conn, &v2, NOW).unwrap().updated, 1);
    let (admin1, parent_geoname): (Option<String>, i64) = conn
        .query_row(
            "SELECT p.admin1, a.geoname_id FROM places p JOIN geo_places g ON g.place_id = p.id \
             JOIN places a ON a.id = g.admin1_id WHERE p.id = ?1",
            [city],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((admin1.as_deref(), parent_geoname), (Some("South"), 201));
}

/// Public `insert` entries of places in the change log after `seq`.
fn announced(conn: &Connection, seq: i64) -> Vec<i64> {
    conn.prepare(
        "SELECT entity_id FROM change_log WHERE entity = 'place' AND op = 'insert' AND vis = 0 \
         AND seq > ?1 ORDER BY seq",
    )
    .unwrap()
    .query_map([seq], |r| r.get(0))
    .unwrap()
    .collect::<Result<_, _>>()
    .unwrap()
}

fn head(conn: &Connection) -> i64 {
    conn.query_row("SELECT coalesce(max(seq), 0) FROM change_log", [], |r| {
        r.get(0)
    })
    .unwrap()
}

fn place_by_geoname(conn: &Connection, geoname: i64) -> i64 {
    conn.query_row(
        "SELECT id FROM places WHERE geoname_id = ?1",
        [geoname],
        |r| r.get(0),
    )
    .unwrap()
}

/// A new snapshot gives two existing cities a division that did not exist before. One
/// city has only a hidden item, the other a visible one: whichever is refreshed first,
/// the new division's insert is public (it shows in `/places` above the visible city).
#[test]
fn a_new_ancestor_shared_with_a_hidden_only_place_is_public() {
    for hidden_first in [true, false] {
        let (conn, root) = conn();
        let city = |id: u32, name: &str, admin1: &str| {
            format!("P\t{id}\t10.5\t20.0\tXX\t{admin1}\t{name}\t\t\n")
        };
        let v1 = geo::dataset::Dataset::parse(&format!(
            "#gallery-geodata 1\n#dataset 20240101\nK\tXX\t100\t10.0\t20.0\tExampleland\t\n{}{}",
            city(300, "Alpha", ""),
            city(301, "Beta", "")
        ))
        .unwrap();
        let v2 = geo::dataset::Dataset::parse(&format!(
            "#gallery-geodata 1\n#dataset 20250101\nK\tXX\t100\t10.0\t20.0\tExampleland\t\n\
             A\tXX\t01\t200\t10.0\t20.0\tNorth\t\n{}{}",
            city(300, "Alpha", "01"),
            city(301, "Beta", "01")
        ))
        .unwrap();
        places::refresh_places(&conn, &v1, NOW).unwrap();
        // The first city created gets the lower place id (refreshed first by id).
        let a = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(0), NOW).unwrap();
        let b = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(1), NOW).unwrap();
        let (hidden_place, visible_place) = if hidden_first { (a, b) } else { (b, a) };
        let h = photo(&conn, root, "h.jpg", None);
        let v = photo(&conn, root, "v.jpg", None);
        conn.execute(
            "UPDATE media SET hidden = 1, place_id = ?2 WHERE id = ?1",
            params![h, hidden_place],
        )
        .unwrap();
        conn.execute(
            "UPDATE media SET place_id = ?2 WHERE id = ?1",
            params![v, visible_place],
        )
        .unwrap();
        // The places so far were announced when their items arrived.
        conn.execute("UPDATE places SET announced = 1", []).unwrap();
        let seq = head(&conn);
        places::refresh_places(&conn, &v2, NOW).unwrap();
        assert_eq!(
            announced(&conn, seq),
            vec![place_by_geoname(&conn, 200)],
            "hidden first: {hidden_first}"
        );
    }
}

/// A division created earlier for a hidden item only becomes listed when a new snapshot
/// puts a city with a visible item into it: it is announced then.
#[test]
fn a_division_adopted_by_a_visible_city_is_announced() {
    let (conn, root) = conn();
    let v1 = geo::dataset::Dataset::parse(
        "#gallery-geodata 1\n#dataset 20240101\nK\tXX\t100\t10.0\t20.0\tExampleland\t\n\
         A\tXX\t01\t200\t10.0\t20.0\tNorth\t\n\
         P\t300\t10.5\t20.0\tXX\t01\tAlpha\t\t\nP\t301\t10.5\t20.0\tXX\t\tBeta\t\t\n",
    )
    .unwrap();
    let v2 = geo::dataset::Dataset::parse(
        "#gallery-geodata 1\n#dataset 20250101\nK\tXX\t100\t10.0\t20.0\tExampleland\t\n\
         A\tXX\t01\t200\t10.0\t20.0\tNorth\t\n\
         P\t300\t10.5\t20.0\tXX\t01\tAlpha\t\t\nP\t301\t10.5\t20.0\tXX\t01\tBeta\t\t\n",
    )
    .unwrap();
    places::refresh_places(&conn, &v1, NOW).unwrap();
    let alpha = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(0), NOW).unwrap();
    let beta = places::ensure_place(&conn, &v1, geo::dataset::Entry::City(1), NOW).unwrap();
    let h = photo(&conn, root, "h.jpg", None);
    let v = photo(&conn, root, "v.jpg", None);
    conn.execute(
        "UPDATE media SET hidden = 1, place_id = ?2 WHERE id = ?1",
        params![h, alpha],
    )
    .unwrap();
    conn.execute(
        "UPDATE media SET place_id = ?2 WHERE id = ?1",
        params![v, beta],
    )
    .unwrap();
    let north = place_by_geoname(&conn, 200);
    // The visible item's places were announced when it arrived; the division and Alpha
    // (hidden items only) were not.
    conn.execute(
        "UPDATE places SET announced = 1 WHERE id IN (?1, ?2)",
        params![beta, place_by_geoname(&conn, 100)],
    )
    .unwrap();
    let seq = head(&conn);
    places::refresh_places(&conn, &v2, NOW).unwrap();
    assert_eq!(announced(&conn, seq), vec![north]);
}

/// A place created for a hidden item is announced when a visible item is located there,
/// and when the only item there is unhidden.
#[test]
fn a_place_is_announced_when_it_gets_its_first_visible_item() {
    let (conn, root) = conn();
    let h = photo(&conn, root, "h.jpg", None);
    conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [h])
        .unwrap();
    let seq = head(&conn);
    set_location(&conn, h, Some(PARIS));
    let paris = place_id(&conn, h).unwrap();
    assert!(announced(&conn, seq).is_empty(), "only a hidden item there");
    // (b) A visible item located there announces the place and its ancestors.
    let v = photo(&conn, root, "v.jpg", None);
    let seq = head(&conn);
    set_location(&conn, v, Some(PARIS));
    let chain = announced(&conn, seq);
    assert_eq!(chain.first(), Some(&paris.0), "{chain:?}");
    assert!(chain.len() >= 2, "the country too: {chain:?}");
    // A second visible item there announces nothing.
    let w = photo(&conn, root, "w.jpg", None);
    let seq = head(&conn);
    set_location(&conn, w, Some(PARIS));
    assert!(announced(&conn, seq).is_empty());

    // (c) Unhiding the only item at a place announces it.
    let (conn, root) = conn_fresh();
    let h = photo(&conn, root, "h.jpg", None);
    conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [h])
        .unwrap();
    set_location(&conn, h, Some(PARIS));
    let paris = place_id(&conn, h).unwrap();
    let seq = head(&conn);
    let r = UpdateMediaRequest {
        hidden: Some(false),
        ..UpdateMediaRequest::default()
    };
    media::update(&conn, h, &r, &tz(), gallery_types::Visibility::All, NOW).unwrap();
    assert_eq!(announced(&conn, seq).first(), Some(&paris.0));
    // A place is announced once: trashing and restoring it (it answered 404 meanwhile)
    // announces nothing new.
    media::trash(&conn, &[h], gallery_types::Visibility::All, NOW).unwrap();
    let seq = head(&conn);
    media::restore(&conn, &[h], gallery_types::Visibility::All, NOW).unwrap();
    assert!(announced(&conn, seq).is_empty());
}

/// Unhiding and relocating in one PATCH announces each place of the new chain once.
#[test]
fn unhide_and_relocate_announce_each_place_once() {
    let (conn, root) = conn();
    let h = photo(&conn, root, "h.jpg", None);
    conn.execute("UPDATE media SET hidden = 1 WHERE id = ?1", [h])
        .unwrap();
    let seq = head(&conn);
    let r = UpdateMediaRequest {
        hidden: Some(false),
        location: Some(Some(PARIS)),
        ..UpdateMediaRequest::default()
    };
    media::update(&conn, h, &r, &tz(), gallery_types::Visibility::All, NOW).unwrap();
    let chain = announced(&conn, seq);
    let mut unique = chain.clone();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), chain.len(), "announced twice: {chain:?}");
    assert_eq!(chain.first(), Some(&place_id(&conn, h).unwrap().0));
    assert!(chain.len() >= 2, "{chain:?}");
}

/// Moving the only visible item between two cities of one division announces only the
/// new city: the division and the country were announced already.
#[test]
fn a_move_between_sibling_cities_announces_only_the_new_city() {
    let (conn, root) = conn();
    let khimki = GeoPoint {
        lat: 55.8970,
        lon: 37.4297,
        alt: None,
    };
    let podolsk = GeoPoint {
        lat: 55.4242,
        lon: 37.5547,
        alt: None,
    };
    let v = photo(&conn, root, "v.jpg", None);
    set_location(&conn, v, Some(khimki));
    let first = place_id(&conn, v).unwrap();
    let division = |p: PlaceId| -> Option<i64> {
        conn.query_row(
            "SELECT admin1_id FROM geo_places WHERE place_id = ?1",
            [p],
            |r| r.get(0),
        )
        .unwrap()
    };
    let seq = head(&conn);
    set_location(&conn, v, Some(podolsk));
    let second = place_id(&conn, v).unwrap();
    assert_ne!(first, second);
    assert!(division(first).is_some());
    assert_eq!(division(first), division(second), "sibling cities");
    assert_eq!(announced(&conn, seq), vec![second.0]);
}

fn conn_fresh() -> (Connection, gallery_types::RootId) {
    conn()
}
