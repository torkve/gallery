//! The media worker through its client pool: protocol, sandbox, timeouts, crash
//! recovery, single-flight, and decoding/ffmpeg inside the sandbox.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::{Duration, Instant};

use common::*;
use gallery_media::derive::{OutputSpec, Variant};
use gallery_media::error::ErrorKind;
use gallery_media::fixtures::{self, ExifSpec, HeifSpec, VideoKind};
use gallery_media::protocol::{DebugAction, Request, Response};
use gallery_media::sandbox::LandlockState;
use gallery_media::video::Playability;
use gallery_media::{MediaWorkerPool, WorkerError};

/// Live (non-zombie) processes whose process group is `pgid`.
fn live_group_members(pgid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else {
            continue;
        };
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() > 3 && f[0] != "Z" && f[0] != "X" && f[2].parse::<u32>().ok() == Some(pgid) {
            out.push(pid);
        }
    }
    out
}

async fn wait_group_gone(pgid: u32) -> Vec<u32> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let live = live_group_members(pgid);
        if live.is_empty() || Instant::now() > deadline {
            return live;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn debug(a: DebugAction) -> Request {
    Request::Debug { action: a }
}

async fn debug_text(pool: &MediaWorkerPool, a: DebugAction) -> String {
    match pool.call(debug(a)).await.unwrap() {
        Response::Debug { outcome } => outcome,
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn handshake_reports_the_sandbox() {
    let d = Dirs::new();
    let pool = MediaWorkerPool::new(worker_config(&d));
    let ready = pool.ready().await.unwrap();
    assert!(ready.pid > 0);
    assert!(ready.sandbox.rlimits, "{:?}", ready.sandbox);
    assert!(ready.sandbox.no_new_privs, "{:?}", ready.sandbox);
    assert!(ready.sandbox.seccomp, "{:?}", ready.sandbox);
    if ready.sandbox.landlock == LandlockState::None {
        eprintln!(
            "NOTE: Landlock unavailable on this kernel: {:?}",
            ready.sandbox.warnings
        );
    }
    assert_eq!(ready.ffmpeg, fixtures::have_ffmpeg());
    assert!(matches!(pool.call(Request::Ping).await, Ok(Response::Pong)));
}

#[tokio::test(flavor = "multi_thread")]
async fn sandbox_denies_writes_outside_the_output_dir_and_network() {
    let d = Dirs::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let secret = d.tmp.path().join("secret.txt");
    std::fs::write(&secret, b"s").unwrap();
    let readable = d.put("in.txt", b"x");

    // Everything on.
    let pool = MediaWorkerPool::new(debug_worker_config(&d));
    let ready = pool.ready().await.unwrap();
    let landlock = ready.sandbox.landlock != LandlockState::None;
    assert_eq!(
        debug_text(&pool, DebugAction::TryWrite(d.out("ok.txt"))).await,
        "ok"
    );
    assert_eq!(
        debug_text(&pool, DebugAction::TryRead(readable.clone())).await,
        "ok"
    );
    assert!(
        debug_text(&pool, DebugAction::TryConnect(addr.clone()))
            .await
            .starts_with("denied")
    );
    if landlock {
        for p in [
            d.input.join("new.txt"),
            d.tmp.path().join("new.txt"),
            readable.clone(),
        ] {
            let r = debug_text(&pool, DebugAction::TryWrite(p.clone())).await;
            assert!(r.starts_with("denied"), "write to {}: {r}", p.display());
        }
        let r = debug_text(&pool, DebugAction::TryRead(secret.clone())).await;
        assert!(r.starts_with("denied"), "read outside the inputs: {r}");
        assert_eq!(std::fs::read(&readable).unwrap(), b"x");
        assert!(!d.input.join("new.txt").exists());
    } else {
        eprintln!("SKIPPED Landlock file-system checks: Landlock unavailable");
    }

    // Landlock alone (ABI ≥ 4) also blocks TCP connect; seccomp alone blocks sockets.
    let mut cfg = debug_worker_config(&d);
    cfg.policy.seccomp = false;
    let pool = MediaWorkerPool::new(cfg);
    let ready = pool.ready().await.unwrap();
    let r = debug_text(&pool, DebugAction::TryConnect(addr.clone())).await;
    // Landlock TCP rules need ABI 4 (Linux 6.7).
    let kernel_has_net_rules = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .and_then(|v| {
            let mut it = v.trim().split(['.', '-']).map(|p| p.parse::<u32>().ok());
            Some((it.next()??, it.next()??))
        })
        .is_some_and(|ver| ver >= (6, 7));
    if ready.sandbox.landlock != LandlockState::None && kernel_has_net_rules {
        assert!(r.starts_with("denied"), "{r}");
    } else {
        eprintln!(
            "NOTE: Landlock {:?}; connect without seccomp: {r}",
            ready.sandbox.landlock
        );
    }
    let mut cfg = debug_worker_config(&d);
    cfg.policy.landlock = false;
    let pool = MediaWorkerPool::new(cfg);
    let ready = pool.ready().await.unwrap();
    assert_eq!(ready.sandbox.landlock, LandlockState::Disabled);
    let r = debug_text(&pool, DebugAction::TryConnect(addr)).await;
    assert!(r.starts_with("denied"), "{r}");
    drop(listener);
}

/// Key material under `/etc` (configuration, TLS keys, a pepper file) is unreadable
/// from the worker: only the loader and library start-up files listed in the policy
/// are.
#[tokio::test(flavor = "multi_thread")]
async fn sandbox_hides_etc_except_the_loader_files() {
    let d = Dirs::new();
    let pool = MediaWorkerPool::new(debug_worker_config(&d));
    let ready = pool.ready().await.unwrap();
    if ready.sandbox.landlock == LandlockState::None {
        eprintln!("SKIPPED /etc checks: Landlock unavailable");
        return;
    }
    let mut checked = 0;
    for p in ["/etc/passwd", "/etc/hostname", "/etc/group"] {
        let path = std::path::PathBuf::from(p);
        let regular = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
        if !regular || std::fs::read(&path).is_err() {
            continue;
        }
        let r = debug_text(&pool, DebugAction::TryRead(path)).await;
        assert!(r.starts_with("denied"), "read of {p}: {r}");
        checked += 1;
    }
    assert!(checked > 0, "no readable regular file under /etc to check");
    if std::path::Path::new("/etc/ld.so.cache").exists() {
        assert_eq!(
            debug_text(&pool, DebugAction::TryRead("/etc/ld.so.cache".into())).await,
            "ok"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn timeout_kills_the_worker_and_its_children() {
    let d = Dirs::new();
    let mut cfg = debug_worker_config(&d);
    cfg.workers = 1;
    let pool = MediaWorkerPool::new(cfg);
    let pid = pool.ready().await.unwrap().pid;
    let started = Instant::now();
    let r = pool
        .call_with_timeout(debug(DebugAction::SpawnSleeper), Duration::from_millis(700))
        .await;
    assert!(matches!(r, Err(WorkerError::Timeout(_))), "{r:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let live = wait_group_gone(pid).await;
    assert!(
        live.is_empty(),
        "worker group {pid} still has live members {live:?}"
    );
    // The pool recovers with a fresh worker.
    assert!(matches!(pool.call(Request::Ping).await, Ok(Response::Pong)));
    assert_ne!(pool.ready().await.unwrap().pid, pid);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_timeout_counts_the_wait_for_a_free_worker() {
    let d = Dirs::new();
    let mut cfg = debug_worker_config(&d);
    cfg.workers = 1;
    let pool = MediaWorkerPool::new(cfg);
    let pid = pool.ready().await.unwrap().pid;
    // The only worker is busy for 1.5 s.
    let busy = {
        let pool = pool.clone();
        tokio::spawn(async move {
            pool.call_with_timeout(debug(DebugAction::Sleep(1500)), Duration::from_secs(30))
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(200)).await;
    // A request with a 500 ms limit gives up while still queued...
    let started = Instant::now();
    let r = pool
        .call_with_timeout(Request::Ping, Duration::from_millis(500))
        .await;
    assert!(matches!(r, Err(WorkerError::Timeout(_))), "{r:?}");
    assert!(started.elapsed() < Duration::from_millis(1200));
    // ...without disturbing the request that holds the worker.
    assert!(busy.await.unwrap().is_ok());
    assert_eq!(pool.ready().await.unwrap().pid, pid);
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_a_request_kills_the_worker() {
    let d = Dirs::new();
    let mut cfg = debug_worker_config(&d);
    cfg.workers = 1;
    let pool = MediaWorkerPool::new(cfg);
    let pid = pool.ready().await.unwrap().pid;
    let fut = pool.call(debug(DebugAction::SpawnSleeper));
    assert!(
        tokio::time::timeout(Duration::from_millis(500), fut)
            .await
            .is_err()
    );
    let live = wait_group_gone(pid).await;
    assert!(live.is_empty(), "{live:?}");
    assert!(matches!(pool.call(Request::Ping).await, Ok(Response::Pong)));
}

#[tokio::test(flavor = "multi_thread")]
async fn crash_and_panic_recovery() {
    let d = Dirs::new();
    let mut cfg = debug_worker_config(&d);
    cfg.workers = 1;
    let pool = MediaWorkerPool::new(cfg);
    let pid1 = pool.ready().await.unwrap().pid;
    let r = pool.call(debug(DebugAction::Abort)).await;
    assert!(matches!(r, Err(WorkerError::Crashed(_))), "{r:?}");
    assert!(matches!(pool.call(Request::Ping).await, Ok(Response::Pong)));
    let pid2 = pool.ready().await.unwrap().pid;
    assert_ne!(pid1, pid2);

    let r = pool.call(debug(DebugAction::Panic)).await;
    match r {
        Err(WorkerError::Remote(e)) => assert_eq!(e.kind, ErrorKind::Panic),
        other => panic!("{other:?}"),
    }
    // A panicked worker retires; the next request gets a new one.
    assert!(matches!(pool.call(Request::Ping).await, Ok(Response::Pong)));
    assert_ne!(pool.ready().await.unwrap().pid, pid2);

    // A worker that cannot start is a spawn error, not a hang.
    let mut cfg = debug_worker_config(&d);
    cfg.program = d.tmp.path().join("no-such-binary");
    let bad = MediaWorkerPool::new(cfg);
    assert!(matches!(
        bad.call(Request::Ping).await,
        Err(WorkerError::Spawn(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn render_and_metadata_inside_the_sandbox() {
    let d = Dirs::new();
    let pool = MediaWorkerPool::new(worker_config(&d));
    let img = fixtures::quadrants(400, 300);
    let jpeg = fixtures::jpeg_with_exif(
        &img,
        &ExifSpec {
            orientation: 6,
            ..ExifSpec::default()
        },
    );
    let input = d.put("a.jpg", &jpeg);
    match pool
        .call(Request::Metadata {
            input: input.clone(),
        })
        .await
        .unwrap()
    {
        Response::Metadata {
            metadata,
            playability,
        } => {
            assert_eq!(metadata.camera_make.as_deref(), Some("TestCam"));
            assert!(playability.is_none());
        }
        other => panic!("{other:?}"),
    }
    let req = Request::Render {
        input: input.clone(),
        development: None,
        edits: None,
        outputs: vec![
            OutputSpec {
                variant: Variant::Thumb256,
                path: d.out("t.jpg"),
            },
            OutputSpec {
                variant: Variant::Preview2048,
                path: d.out("p.jpg"),
            },
        ],
    };
    match pool.call(req.clone()).await.unwrap() {
        Response::Rendered(r) => {
            assert_eq!((r.width, r.height), (300, 400));
            assert_eq!((r.outputs[0].width, r.outputs[0].height), (192, 256));
            assert_eq!((r.outputs[1].width, r.outputs[1].height), (300, 400));
        }
        other => panic!("{other:?}"),
    }
    let t = image::open(d.out("t.jpg")).unwrap().to_rgb8();
    assert_eq!(t.dimensions(), (192, 256));
    // Existing outputs are never overwritten.
    let r = pool.call(req).await;
    assert!(
        matches!(&r, Err(WorkerError::Remote(e)) if e.kind == ErrorKind::Io),
        "{r:?}"
    );
    // Outputs outside the output dir and relative inputs are refused.
    let r = pool
        .call(Request::RawPreview {
            input: input.clone(),
            output: d.input.join("x.jpg"),
        })
        .await;
    assert!(
        matches!(&r, Err(WorkerError::Remote(e)) if e.kind == ErrorKind::Invalid),
        "{r:?}"
    );
    let r = pool
        .call(Request::Metadata {
            input: "relative.jpg".into(),
        })
        .await;
    assert!(
        matches!(&r, Err(WorkerError::Remote(e)) if e.kind == ErrorKind::Invalid),
        "{r:?}"
    );
    let r = pool
        .call(Request::Metadata {
            input: d.out("../input/a.jpg"),
        })
        .await;
    assert!(
        matches!(&r, Err(WorkerError::Remote(e)) if e.kind == ErrorKind::Invalid),
        "{r:?}"
    );
    // Decode errors are reported, and the worker stays usable.
    let junk = d.put("junk.jpg", b"\xff\xd8\xff\xe0garbage");
    let r = pool
        .call(Request::Render {
            input: junk,
            development: None,
            edits: None,
            outputs: vec![OutputSpec {
                variant: Variant::Thumb256,
                path: d.out("j.jpg"),
            }],
        })
        .await;
    assert!(
        matches!(&r, Err(WorkerError::Remote(e)) if e.kind == ErrorKind::Decode),
        "{r:?}"
    );
    assert!(!d.out("j.jpg").exists());
    // RAW preview extraction copies the embedded JPEG unchanged.
    let raw = d.put(
        "a.nef",
        &fixtures::raw_file(fixtures::RawKind::Nef, &img, &ExifSpec::default()),
    );
    match pool
        .call(Request::RawPreview {
            input: raw,
            output: d.out("prev.jpg"),
        })
        .await
        .unwrap()
    {
        Response::RawPreview {
            width,
            height,
            bytes,
        } => {
            assert_eq!((width, height), (400, 300));
            assert_eq!(bytes, std::fs::metadata(d.out("prev.jpg")).unwrap().len());
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn ffmpeg_and_heif_fallback_work_inside_the_sandbox() {
    if skip_without_ffmpeg("ffmpeg_and_heif_fallback_work_inside_the_sandbox") {
        return;
    }
    let d = Dirs::new();
    let pool = MediaWorkerPool::new(worker_config(&d));
    let mov = d.input.join("a.mov");
    fixtures::video_file(VideoKind::Mov, 160, 120, &mov);
    let avi = d.input.join("a.avi");
    fixtures::video_file(VideoKind::Avi, 160, 120, &avi);
    match pool
        .call(Request::Metadata { input: mov.clone() })
        .await
        .unwrap()
    {
        Response::Metadata {
            metadata,
            playability,
        } => {
            assert_eq!(metadata.video.unwrap().video_codec.as_deref(), Some("h264"));
            assert_eq!(playability, Some(Playability::Direct));
        }
        other => panic!("{other:?}"),
    }
    match pool
        .call(Request::Metadata { input: avi.clone() })
        .await
        .unwrap()
    {
        Response::Metadata { playability, .. } => {
            assert!(matches!(playability, Some(Playability::Transcode { .. })));
        }
        other => panic!("{other:?}"),
    }
    match pool
        .call(Request::VideoFrames {
            input: avi.clone(),
            at_s: None,
            outputs: vec![OutputSpec {
                variant: Variant::Thumb256,
                path: d.out("poster.jpg"),
            }],
        })
        .await
        .unwrap()
    {
        Response::Rendered(r) => assert_eq!((r.outputs[0].width, r.outputs[0].height), (160, 120)),
        other => panic!("{other:?}"),
    }
    match pool
        .call(Request::Transcode {
            input: avi,
            output: d.out("a.mp4"),
            max_edge: 1280,
        })
        .await
        .unwrap()
    {
        Response::Transcoded(r) => assert!(r.bytes > 0),
        other => panic!("{other:?}"),
    }
    // A request naming an existing file fails without deleting it.
    let existing = d.out("existing.mp4");
    std::fs::write(&existing, b"keep me").unwrap();
    assert!(
        pool.call(Request::Transcode {
            input: mov.clone(),
            output: existing.clone(),
            max_edge: 1280,
        })
        .await
        .is_err()
    );
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");
    // The fixture is this test's own; the leftover check below is about the worker.
    std::fs::remove_file(&existing).unwrap();
    // HEIC through ffmpeg (scratch files live in the output dir).
    let heic = d.put(
        "a.heic",
        &fixtures::heic_of(&fixtures::quadrants(64, 64), 1, 1, HeifSpec::default()),
    );
    match pool
        .call(Request::Render {
            input: heic,
            development: None,
            edits: None,
            outputs: vec![OutputSpec {
                variant: Variant::Thumb256,
                path: d.out("h.jpg"),
            }],
        })
        .await
        .unwrap()
    {
        Response::Rendered(r) => assert_eq!((r.width, r.height), (64, 64)),
        other => panic!("{other:?}"),
    }
    // Only the requested files are left in the output dir.
    let mut names: Vec<String> = std::fs::read_dir(&d.output)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(names, vec!["a.mp4", "h.jpg", "poster.jpg"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn keyed_calls_are_single_flight() {
    let d = Dirs::new();
    let pool = MediaWorkerPool::new(worker_config(&d));
    let input = d.put("a.png", &fixtures::png(&fixtures::quadrants(800, 600)));
    // The output must not exist: a second execution would fail, so two successes
    // prove the requests were coalesced into one.
    let req = Request::Render {
        input,
        development: None,
        edits: None,
        outputs: vec![OutputSpec {
            variant: Variant::Preview2048,
            path: d.out("p.jpg"),
        }],
    };
    let (a, b, c) = tokio::join!(
        pool.call_keyed("k", req.clone()),
        pool.call_keyed("k", req.clone()),
        pool.call_keyed("k", req.clone()),
    );
    assert!(a.is_ok() && b.is_ok() && c.is_ok(), "{a:?} {b:?} {c:?}");
    assert_eq!(a.unwrap(), b.unwrap());
    // After completion nothing is remembered: the same request runs (and fails).
    assert!(pool.call_keyed("k", req).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrency_is_bounded_by_the_pool_size() {
    let d = Dirs::new();
    let mut cfg = debug_worker_config(&d);
    cfg.workers = 2;
    let pool = MediaWorkerPool::new(cfg);
    let started = Instant::now();
    let calls: Vec<_> = (0..4)
        .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move { pool.call(debug(DebugAction::Sleep(400))).await })
        })
        .collect();
    for c in calls {
        let r = c.await.unwrap();
        assert!(r.is_ok(), "{r:?}");
    }
    // 4 sleeps of 400 ms on 2 workers take two rounds.
    assert!(started.elapsed() >= Duration::from_millis(800));
}
