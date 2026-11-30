//! The derivative cache and the producer that fills it through the worker pool.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::{Duration, SystemTime};

use common::*;
use gallery_media::cache::{CacheKey, DerivativeCache};
use gallery_media::derive::Variant;
use gallery_media::fixtures::{self, ExifSpec, VideoKind};
use gallery_media::{Derivatives, MediaWorkerPool, Source};
use gallery_types::edits::{CropBox, Dimensions, Edits};
use gallery_types::hash::Sha256Digest;
use gallery_types::media::MediaKind;

fn sha(n: u8) -> Sha256Digest {
    Sha256Digest([n; 32])
}

fn key(n: u8, rev: i64, variant: &str) -> CacheKey {
    CacheKey {
        sha256: sha(n),
        edits_rev: rev,
        variant: variant.into(),
        ext: "jpg",
    }
}

fn age(path: &std::path::Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn layout_atomic_writes_and_accounting() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path().join("c")).unwrap();
    let k = key(0xab, 3, "thumb256");
    let p = cache.path(&k).unwrap();
    let hex = sha(0xab).to_string();
    assert!(
        p.ends_with(format!("d/ab/{hex}/3-thumb256.jpg")),
        "{}",
        p.display()
    );
    assert_eq!(cache.get(&k).unwrap(), None);

    let written = cache.write(&k, b"0123456789").unwrap();
    assert_eq!(written, p);
    assert_eq!(cache.get(&k).unwrap(), Some(p.clone()));
    assert_eq!(std::fs::read(&p).unwrap(), b"0123456789");

    // A scratch file produced by the worker is published by rename.
    let scratch = cache.scratch_path("jpg").unwrap();
    assert!(scratch.starts_with(cache.scratch_dir()) && !scratch.exists());
    std::fs::write(&scratch, b"abcdefghijklmnopqrst").unwrap();
    let k2 = key(0xab, 3, "thumb512");
    let p2 = cache.commit(&scratch, &k2).unwrap();
    assert!(!scratch.exists());
    assert_eq!(std::fs::read(&p2).unwrap().len(), 20);
    // Only scratch files can be committed.
    let outside = tmp.path().join("x.jpg");
    std::fs::write(&outside, b"x").unwrap();
    assert!(cache.commit(&outside, &k2).is_err());
    // A symlink (or hard link) planted by a compromised worker is never published.
    let planted = cache.scratch_dir().join("w-planted.jpg");
    std::os::unix::fs::symlink(&outside, &planted).unwrap();
    assert!(cache.commit(&planted, &key(9, 0, "x")).is_err());
    assert_eq!(cache.get(&key(9, 0, "x")).unwrap(), None);
    let linked = cache.scratch_dir().join("w-linked.jpg");
    std::fs::hard_link(&outside, &linked).unwrap();
    assert!(cache.commit(&linked, &key(9, 0, "y")).is_err());
    assert_eq!(std::fs::read(&outside).unwrap(), b"x");
    // A FIFO is rejected without blocking.
    let fifo = cache.scratch_dir().join("w-fifo.jpg");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    assert!(cache.commit(&fifo, &key(9, 0, "z")).is_err());
    // Variant names cannot escape the cache.
    for bad in ["../x", "a/b", "", ".hidden"] {
        assert!(cache.path(&key(1, 0, bad)).is_err(), "{bad}");
    }

    let u = cache.usage().unwrap();
    assert_eq!((u.files, u.bytes), (2, 30));

    // A new edit revision misses; old revisions are pruned on request.
    cache.write(&key(0xab, 4, "thumb256"), b"new").unwrap();
    assert_eq!(cache.get(&key(0xab, 5, "thumb256")).unwrap(), None);
    assert_eq!(cache.remove_stale_revisions(&sha(0xab), 4).unwrap(), 2);
    assert_eq!(cache.usage().unwrap().files, 1);
    cache.remove_media(&sha(0xab)).unwrap();
    cache.remove_media(&sha(0xab)).unwrap();
    assert_eq!(cache.usage().unwrap().files, 0);
}

#[test]
fn one_off_reads_refuse_planted_links_and_honour_their_limit() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path().join("cache")).unwrap();
    let outside = tmp.path().join("secret");
    std::fs::write(&outside, [7u8; 12]).unwrap();
    // A raw pixel output the worker replaced with a symlink is never followed.
    let planted = cache.scratch_dir().join("w-planted.rgb");
    std::os::unix::fs::symlink(&outside, &planted).unwrap();
    assert!(cache.read_scratch_max(&planted, 12).is_err());
    let out = cache.scratch_path("rgb").unwrap();
    std::fs::write(&out, [1u8; 12]).unwrap();
    assert!(cache.read_scratch_max(&out, 11).is_err(), "over the limit");
    let out = cache.scratch_path("rgb").unwrap();
    std::fs::write(&out, [1u8; 12]).unwrap();
    let data = cache.read_scratch_max(&out, 12).unwrap();
    assert!(!out.exists());
    let img = gallery_media::derive::raw_image(data, 2, 2, 2).unwrap();
    assert_eq!(img.dimensions(), (2, 2));
    assert!(gallery_media::derive::raw_image(vec![0; 12], 2, 2, 1).is_err());
    assert!(gallery_media::derive::raw_image(vec![0; 11], 2, 2, 2).is_err());
}

#[test]
fn lookup_errors_other_than_a_missing_entry_are_reported() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path().join("c")).unwrap();
    let k = key(0xcd, 1, "thumb256");
    cache.write(&k, b"x").unwrap();
    let dir = cache.path(&k).unwrap().parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    let probe = std::fs::symlink_metadata(dir.join("probe"));
    let r = cache.get(&k);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    // Root ignores directory permissions; the check is meaningful only when they bite.
    if probe.is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
        assert!(r.is_err(), "{r:?}");
    }
    assert_eq!(cache.get(&k).unwrap(), Some(cache.path(&k).unwrap()));
    assert_eq!(cache.get(&key(0xce, 1, "thumb256")).unwrap(), None);
}

#[test]
fn eviction_removes_least_recently_used_first() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path()).unwrap();
    let a = cache.write(&key(1, 0, "a"), &[0; 100]).unwrap();
    let b = cache.write(&key(2, 0, "b"), &[0; 100]).unwrap();
    let c = cache.write(&key(3, 0, "c"), &[0; 100]).unwrap();
    age(&a, 300);
    age(&b, 200);
    age(&c, 100);
    // A hit makes `a` the most recent.
    cache.touch(&a).unwrap();
    let ev = cache.evict_to(150).unwrap();
    assert_eq!((ev.files, ev.bytes), (2, 200));
    assert!(a.exists() && !b.exists() && !c.exists());
    assert_eq!(cache.evict_to(1000).unwrap().files, 0);
    // Emptied media directories are removed.
    assert!(!b.parent().unwrap().exists());

    // Scratch leftovers from crashed workers are cleaned by age.
    let s = cache.scratch_path("jpg").unwrap();
    std::fs::write(&s, b"x").unwrap();
    assert_eq!(cache.clean_scratch(Duration::from_secs(3600)).unwrap(), 0);
    age(&s, 7200);
    assert_eq!(cache.clean_scratch(Duration::from_secs(3600)).unwrap(), 1);
}

#[test]
fn commits_above_the_budget_trim_the_cache_in_the_background() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path()).unwrap();
    cache.set_budget(1000);
    assert_eq!(cache.tracked_bytes(), 0);
    let mut old = Vec::new();
    for n in 0..8 {
        let p = cache.write(&key(n, 0, "thumb256"), &[0; 100]).unwrap();
        age(&p, 3600 - u64::from(n));
        old.push(p);
    }
    assert_eq!(cache.tracked_bytes(), 800);
    // These cross the budget (1100 > 1000): a background pass trims to 90 %, oldest
    // first.
    let fresh: Vec<_> = (100..103)
        .map(|n| cache.write(&key(n, 0, "thumb256"), &[0; 100]).unwrap())
        .collect();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while cache.usage().unwrap().bytes > 900 {
        assert!(std::time::Instant::now() < deadline, "no eviction");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(cache.usage().unwrap().bytes, 900);
    assert!(!old[0].exists() && !old[1].exists() && old[2].exists());
    assert!(fresh.iter().all(|p| p.exists()));
    // The pass measured the cache.
    while cache.tracked_bytes() != 900 {
        assert!(
            std::time::Instant::now() < deadline,
            "tracked size not updated"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // A pass on demand (the periodic job) measures the cache too.
    for n in 0..3 {
        cache.remove_media(&sha(100 + n)).unwrap();
    }
    assert_eq!(cache.enforce_budget().unwrap().files, 0);
    assert_eq!(cache.tracked_bytes(), 600);
    // Without a budget nothing is evicted.
    cache.set_budget(0);
    age(&old[2], 7200);
    assert_eq!(cache.enforce_budget().unwrap().files, 0);
    assert!(old[2].exists());
}

#[test]
fn eviction_spares_files_just_committed_or_looked_up() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path()).unwrap();
    let a = cache.write(&key(1, 0, "a"), &[0; 100]).unwrap();
    let b = cache.write(&key(2, 0, "b"), &[0; 100]).unwrap();
    // Just written: safe for the grace period, even with a zero budget.
    assert_eq!(cache.evict_to(0).unwrap().files, 0);
    age(&a, 3600);
    age(&b, 3600);
    // A lookup refreshes `a`: whoever got its path can still open it.
    assert_eq!(cache.get(&key(1, 0, "a")).unwrap(), Some(a.clone()));
    let ev = cache.evict_to(0).unwrap();
    assert_eq!(ev.files, 1);
    assert!(a.exists() && !b.exists());
    // A committed worker output is aged from the commit, not from its creation.
    let s = cache.scratch_path("jpg").unwrap();
    std::fs::write(&s, b"x").unwrap();
    age(&s, 3600);
    let c = cache.commit(&s, &key(3, 0, "c")).unwrap();
    assert_eq!(cache.evict_to(0).unwrap().files, 0);
    assert!(c.exists());
}

#[test]
fn commits_never_lose_their_directory_to_a_concurrent_eviction() {
    let tmp = tempfile::tempdir().unwrap();
    let cache = DerivativeCache::open(tmp.path()).unwrap();
    for round in 0..200u32 {
        // An old variant of one media item (evictable, so eviction removes the
        // directory once it is gone) while a new variant of the same item commits.
        let old = cache.write(&key(7, 0, "old"), &[0; 10]).unwrap();
        age(&old, 3600);
        let s = cache.scratch_path("jpg").unwrap();
        std::fs::write(&s, b"new").unwrap();
        let evictor = {
            let cache = cache.clone();
            std::thread::spawn(move || cache.evict_to(0).unwrap())
        };
        let new = cache
            .commit(&s, &key(7, 0, &format!("new{round}")))
            .unwrap_or_else(|e| panic!("round {round}: {e}"));
        evictor.join().unwrap();
        assert!(new.exists(), "round {round}");
        std::fs::remove_file(new).unwrap();
    }
}

struct Setup {
    d: Dirs,
    producer: Derivatives,
}

fn setup() -> Setup {
    let d = Dirs::new();
    let cache = DerivativeCache::open(d.tmp.path().join("cache")).unwrap();
    let mut cfg = worker_config(&d);
    cfg.policy.write_dir = cache.scratch_dir();
    let producer = Derivatives::new(MediaWorkerPool::new(cfg), cache).unwrap();
    Setup { d, producer }
}

fn photo(s: &Setup, name: &str, n: u8, edits: Option<Edits>) -> Source {
    let input = s.d.put(
        name,
        &fixtures::jpeg_with_exif(
            &fixtures::quadrants(600, 400),
            &ExifSpec {
                orientation: 6,
                ..ExifSpec::default()
            },
        ),
    );
    Source {
        sha256: sha(n),
        edits_rev: 1,
        kind: MediaKind::Photo,
        input,
        development: None,
        edits,
    }
}

#[test]
fn producer_requires_the_cache_scratch_dir_as_worker_output() {
    let d = Dirs::new();
    let cache = DerivativeCache::open(d.tmp.path().join("cache")).unwrap();
    let pool = MediaWorkerPool::new(worker_config(&d));
    assert!(Derivatives::new(pool, cache).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn producer_renders_once_and_then_hits_the_cache() {
    let s = setup();
    let src = photo(&s, "a.jpg", 1, None);
    let set = [Variant::Thumb256, Variant::Thumb512, Variant::Preview2048];
    let out = s.producer.derivatives(&src, &set).await.unwrap();
    assert_eq!(out.len(), 3);
    for (p, v) in out.iter().zip(set) {
        assert_eq!(p.variant, v);
        assert!(p.path.starts_with(s.producer.cache().root().join("d")));
    }
    assert_eq!(
        image::open(&out[0].path).unwrap().to_rgb8().dimensions(),
        (171, 256)
    );
    assert_eq!(
        image::open(&out[2].path).unwrap().to_rgb8().dimensions(),
        (400, 600)
    );
    // Hits do not touch the source (deleting it proves no decode happens).
    std::fs::remove_file(&src.input).unwrap();
    let again = s
        .producer
        .derivative(&src, Variant::Thumb512)
        .await
        .unwrap();
    assert_eq!(again.path, out[1].path);
    // A new edit revision misses (and fails here: the source is gone).
    let next = Source {
        edits_rev: 2,
        ..src.clone()
    };
    assert!(
        s.producer
            .derivative(&next, Variant::Thumb256)
            .await
            .is_err()
    );
    // The scratch dir is left empty.
    assert_eq!(
        std::fs::read_dir(s.producer.cache().scratch_dir())
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_requests_for_one_key_render_once() {
    let s = setup();
    let src = photo(&s, "a.jpg", 2, None);
    let p = &s.producer;
    let (a, b, c) = tokio::join!(
        p.derivative(&src, Variant::Preview2048),
        p.derivative(&src, Variant::Preview2048),
        p.derivative(&src, Variant::Preview2048),
    );
    let (a, b, c) = (a.unwrap(), b.unwrap(), c.unwrap());
    assert_eq!(a, b);
    assert_eq!(b, c);
    let u = p.cache().usage().unwrap();
    assert_eq!(u.files, 1);
    assert_eq!(
        std::fs::read_dir(p.cache().scratch_dir()).unwrap().count(),
        0
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn edited_renders_are_cached_under_their_variant() {
    let s = setup();
    let edits = Edits {
        basis: Some(Dimensions {
            width: 600,
            height: 400,
        }),
        crop: Some(CropBox {
            left: 10,
            top: 10,
            right: 300,
            bottom: 200,
        }),
        ..Edits::default()
    };
    let src = photo(&s, "a.jpg", 3, Some(edits));
    let first = s
        .producer
        .derivative(&src, Variant::Thumb256)
        .await
        .unwrap();
    assert!(
        first.path.to_string_lossy().ends_with("1-thumb256.jpg"),
        "{}",
        first.path.display()
    );
    let hit = s
        .producer
        .cached(&src, &Variant::Thumb256)
        .unwrap()
        .unwrap();
    assert_eq!(hit, first);
}

#[tokio::test(flavor = "multi_thread")]
async fn enhance_runs_in_the_worker_on_the_unedited_pixels() {
    let s = setup();
    // Quadrants red / green / blue / white: every pixel's largest channel is 255, so
    // nothing lies in the shadow range and the expansion branch runs with both kinks
    // at the top level (the 2 % and 98 % quantiles coincide).
    let src = photo(&s, "e.jpg", 4, None);
    let a = s.producer.enhance(&src).await.unwrap();
    assert_eq!(a.shadows, 0.0);
    assert!(a.expansion.black < a.expansion.white);
    assert!(a.expansion.black >= 200, "{a:?}");
    assert_eq!((a.exposure, a.contrast, a.saturation), (0.0, 0.0, 0.0));
}

#[tokio::test(flavor = "multi_thread")]
async fn video_posters_and_transcodes() {
    if skip_without_ffmpeg("video_posters_and_transcodes") {
        return;
    }
    let s = setup();
    let input = s.d.input.join("a.avi");
    fixtures::video_file(VideoKind::Avi, 320, 240, &input);
    let src = Source {
        sha256: sha(4),
        edits_rev: 0,
        kind: MediaKind::Video,
        input: input.clone(),
        development: None,
        edits: None,
    };
    let (md, play) = s.producer.metadata(&input).await.unwrap();
    assert_eq!(md.kind, Some(MediaKind::Video));
    assert!(matches!(
        play,
        Some(gallery_media::video::Playability::Transcode { .. })
    ));
    let thumb = s
        .producer
        .derivative(&src, Variant::Thumb256)
        .await
        .unwrap();
    assert_eq!(
        image::open(&thumb.path).unwrap().to_rgb8().dimensions(),
        (256, 192)
    );
    assert_eq!(s.producer.cached_transcode(&src.sha256, 720).unwrap(), None);
    let mp4 = s
        .producer
        .transcode(&src.sha256, &input, 720)
        .await
        .unwrap();
    assert!(mp4.to_string_lossy().ends_with("0-stream720.mp4"));
    assert_eq!(
        s.producer.cached_transcode(&src.sha256, 720).unwrap(),
        Some(mp4.clone())
    );
    assert_eq!(
        s.producer
            .transcode(&src.sha256, &input, 720)
            .await
            .unwrap(),
        mp4
    );
}
