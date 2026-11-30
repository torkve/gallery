//! Resumable uploads over the in-process server (`docs/PROTOCOL.md` §6), with the real
//! `gallery media-worker` for metadata and on-demand derivatives.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use bytes::Bytes;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use gallery_media::fixtures::{self, ExifSpec};
use gallery_server::config::Config;
use gallery_server::testing::{TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;

const DEVICE: &str = "device:upload,sync@editor";

async fn app_with(adjust: impl FnOnce(&mut Config)) -> TestApp {
    let app = TestApp::with_config(|c| {
        c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
        c.uploads.min_free_mb = 0;
        adjust(c);
    });
    // The dev stub's principals are user 1 / device 1: give them rows.
    app.state()
        .db()
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'anna', 'anna', 'Anna', 'admin', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (1, 1, 'phone', 'ios', '{}', 'jkt-1', '[\"upload\",\"sync\"]', 1);",
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    app
}

async fn app() -> TestApp {
    app_with(|_| {}).await
}

fn hex(d: &[u8]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn photo(seed: u8) -> Vec<u8> {
    let mut img = fixtures::quadrants(96, 64);
    for y in 0..16 {
        for x in 0..16 {
            img.get_pixel_mut(x, y).0 = [seed, seed.wrapping_mul(5), 255 - seed];
        }
    }
    fixtures::jpeg_with_exif(&img, &ExifSpec::default())
}

async fn post_json(app: &TestApp, who: Option<&str>, path: &str, body: &Value) -> TestResponse {
    let mut b = browser_request("POST", path).header("content-type", "application/json");
    if let Some(w) = who {
        b = b.header("x-gallery-dev-principal", w);
    }
    app.send(
        b.body(Body::from(serde_json::to_vec(body).unwrap()))
            .unwrap(),
    )
    .await
}

async fn create(
    app: &TestApp,
    who: Option<&str>,
    data: &[u8],
    name: &str,
    meta: Value,
) -> TestResponse {
    post_json(
        app,
        who,
        "/api/v1/uploads",
        &json!({"sha256": sha(data), "size": data.len(), "file_name": name, "client_meta": meta}),
    )
    .await
}

/// Creates an upload; returns `(id, token)`.
async fn start(
    app: &TestApp,
    who: Option<&str>,
    data: &[u8],
    name: &str,
    meta: Value,
) -> (i64, String) {
    let r = create(app, who, data, name, meta).await;
    assert_eq!(r.status, 201, "{}", String::from_utf8_lossy(&r.body));
    let v: Value = r.json();
    assert_eq!(v["state"], "created");
    let token = r.header("upload-token").unwrap().to_owned();
    assert!(token.starts_with("gut_"));
    (v["id"].as_i64().unwrap(), token)
}

async fn patch(app: &TestApp, id: i64, token: &str, offset: usize, body: Body) -> TestResponse {
    app.send(
        Request::builder()
            .method("PATCH")
            .uri(format!("/api/v1/uploads/{id}"))
            .header("upload-token", token)
            .header("upload-offset", offset.to_string())
            .header("content-type", "application/offset+octet-stream")
            .body(body)
            .unwrap(),
    )
    .await
}

async fn head(app: &TestApp, id: i64, token: &str) -> TestResponse {
    app.send(
        Request::builder()
            .method("HEAD")
            .uri(format!("/api/v1/uploads/{id}"))
            .header("upload-token", token)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

async fn finish(app: &TestApp, id: i64, token: &str) -> TestResponse {
    app.send(
        Request::builder()
            .method("POST")
            .uri(format!("/api/v1/uploads/{id}/finish"))
            .header("upload-token", token)
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// Uploads `data` completely and finishes; returns the finish body.
async fn upload(app: &TestApp, who: Option<&str>, data: &[u8], name: &str, meta: Value) -> Value {
    let (id, token) = start(app, who, data, name, meta).await;
    let r = patch(app, id, &token, 0, Body::from(data.to_vec())).await;
    assert_eq!(r.status, 204, "{}", String::from_utf8_lossy(&r.body));
    let r = finish(app, id, &token).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    r.json()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_flow_with_resume_after_a_cut_connection() {
    let app = app().await;
    let data = photo(1);
    let check = post_json(
        &app,
        Some(DEVICE),
        "/api/v1/uploads/check",
        &json!({"items": [{"sha256": sha(&data), "size": data.len()}]}),
    )
    .await;
    assert_eq!(check.status, 200);
    assert_eq!(check.json::<Value>()["items"][0]["status"], "new");

    let meta = json!({"platform": "ios", "local_id": "A1/L0/001", "albums": ["Дача", "a/b"],
                      "favorite": true, "time_zone": "Europe/Moscow"});
    let (id, token) = start(&app, Some(DEVICE), &data, "IMG_0001.JPG", meta).await;
    let h = head(&app, id, &token).await;
    assert_eq!(h.status, 200);
    assert_eq!(h.header("upload-offset"), Some("0"));
    assert_eq!(
        h.header("upload-length"),
        Some(data.len().to_string().as_str())
    );
    assert_eq!(h.header("cache-control"), Some("no-store"));

    // The connection breaks after the first part: the part is kept.
    let cut = 1000;
    let first = Bytes::copy_from_slice(&data[..cut]);
    let stream = futures_util::stream::iter(vec![
        Ok::<Bytes, std::io::Error>(first),
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "cut",
        )),
    ]);
    let _ = patch(&app, id, &token, 0, Body::from_stream(stream)).await;
    let h = head(&app, id, &token).await;
    assert_eq!(h.header("upload-offset"), Some(cut.to_string().as_str()));
    // `check` reports the partial upload.
    let check = post_json(
        &app,
        Some(DEVICE),
        "/api/v1/uploads/check",
        &json!({"items": [{"sha256": sha(&data), "size": data.len()}]}),
    )
    .await;
    let item = &check.json::<Value>()["items"][0];
    assert_eq!(item["status"], "partial");
    assert_eq!(item["offset"], cut);

    // Finish before the end: incomplete.
    let r = finish(&app, id, &token).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.error_code(), ErrorCode::UploadIncomplete);

    let r = patch(&app, id, &token, cut, Body::from(data[cut..].to_vec())).await;
    assert_eq!(r.status, 204);
    assert_eq!(
        r.header("upload-offset"),
        Some(data.len().to_string().as_str())
    );
    let r = finish(&app, id, &token).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    let v: Value = r.json();
    assert_eq!(v["state"], "imported");
    let media = v["media_id"].as_i64().unwrap();
    // A finished upload: `finish` repeats its answer; HEAD/PATCH reject the token.
    assert_eq!(finish(&app, id, &token).await.json::<Value>(), v);
    assert_eq!(head(&app, id, &token).await.status, 401);

    // Known now, and a second create records the link without a transfer.
    let r = create(
        &app,
        Some(DEVICE),
        &data,
        "IMG_0001.JPG",
        json!({"local_id": "A1/L0/001"}),
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.json::<Value>(),
        json!({"state": "known", "media_id": media})
    );

    // client_meta applied: favourite → rating 5, albums → tags (a slash stays in one
    // segment), time zone known.
    let detail: Value = app.get(&format!("/api/v1/media/{media}")).await.json();
    assert_eq!(detail["rating"], 5, "{detail}");
    let tags: Vec<String> = detail["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["path"].as_str().unwrap().to_owned())
        .collect();
    assert!(tags.contains(&"Albums/Дача".to_owned()), "{tags:?}");
    assert_eq!(tags.len(), 2, "{tags:?}");
    assert_eq!(detail["file_name"], "IMG_0001.JPG");

    // The thumbnail is generated on demand through the real worker.
    let t = app.get(&format!("/api/v1/media/{media}/thumb/256")).await;
    assert_eq!(t.status, 200, "{}", String::from_utf8_lossy(&t.body));
    assert_eq!(t.header("content-type"), Some("image/jpeg"));
    assert!(t.body.starts_with(&[0xff, 0xd8]));
    let p = app.get(&format!("/api/v1/media/{media}/preview")).await;
    assert_eq!(p.status, 200);

    // Admin views.
    let jobs: Value = app.get("/api/v1/admin/jobs").await.json();
    assert!(
        jobs["summary"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k["kind"] == "derivatives"),
        "{jobs}"
    );
    let status = app.get("/api/v1/admin/status").await;
    assert_eq!(status.status, 200);
    let s: Value = status.json();
    assert_eq!(s["media_count"], 1);
    assert!(
        s["schema"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["namespace"] == "ingest")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offset_size_type_and_hash_errors() {
    let app = app().await;
    let data = photo(2);
    let (id, token) = start(&app, Some(DEVICE), &data, "a.jpg", json!({})).await;

    let r = patch(&app, id, &token, 10, Body::from(data.clone())).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.error_code(), ErrorCode::UploadOffsetMismatch);
    assert_eq!(r.header("upload-offset"), Some("0"));
    assert_eq!(r.json::<Value>()["error"]["details"]["offset"], 0);

    let r = app
        .send(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/uploads/{id}"))
                .header("upload-token", &token)
                .header("upload-offset", "0")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 415);

    // Past the declared size: bytes up to it are kept, 413.
    let mut longer = data.clone();
    longer.extend_from_slice(b"extra");
    let r = patch(&app, id, &token, 0, Body::from(longer)).await;
    assert_eq!(r.status, 413);
    assert_eq!(r.error_code(), ErrorCode::UploadSizeExceeded);
    assert_eq!(
        head(&app, id, &token).await.header("upload-offset"),
        Some(data.len().to_string().as_str())
    );
    // Complete and verified at finish.
    let r = finish(&app, id, &token).await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));

    // Wrong bytes: hash mismatch discards the upload.
    let other = photo(3);
    let mut wrong = other.clone();
    wrong[200] ^= 0xff;
    let (id2, token2) = start(&app, Some(DEVICE), &other, "b.jpg", json!({})).await;
    let r = patch(&app, id2, &token2, 0, Body::from(wrong)).await;
    assert_eq!(r.status, 422);
    assert_eq!(r.error_code(), ErrorCode::UploadHashMismatch);
    assert_eq!(head(&app, id2, &token2).await.status, 410);

    // Not media: unsupported at finish, discarded.
    let junk = b"this is not a photo at all".repeat(10);
    let (id3, token3) = start(&app, Some(DEVICE), &junk, "c.jpg", json!({})).await;
    assert_eq!(
        patch(&app, id3, &token3, 0, Body::from(junk.clone()))
            .await
            .status,
        204
    );
    let r = finish(&app, id3, &token3).await;
    assert_eq!(r.status, 422);
    assert_eq!(r.error_code(), ErrorCode::UnsupportedFormat);
    assert_eq!(finish(&app, id3, &token3).await.status, 410);

    // Validation.
    let r = create(&app, Some(DEVICE), &data, "../evil.jpg", json!({})).await;
    assert_eq!(r.error_code(), ErrorCode::ValidationFailed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_forged_replayed_expired_and_foreign() {
    let app = app().await;
    let a = photo(4);
    let b = photo(5);
    let (ida, ta) = start(&app, Some(DEVICE), &a, "a.jpg", json!({})).await;
    let (idb, tb) = start(&app, Some(DEVICE), &b, "b.jpg", json!({})).await;

    // Forged and missing tokens.
    let r = patch(&app, ida, "gut_forged", 0, Body::from(a.clone())).await;
    assert_eq!(r.status, 401);
    assert_eq!(r.error_code(), ErrorCode::UploadTokenInvalid);
    let r = app
        .send(
            browser_request("POST", &format!("/api/v1/uploads/{ida}/finish"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 401);
    assert_eq!(r.error_code(), ErrorCode::UploadTokenInvalid);
    // Unknown ids are 401 too.
    assert_eq!(head(&app, 999_999, &ta).await.status, 401);
    // Another upload's token.
    assert_eq!(head(&app, idb, &ta).await.status, 401);
    let r = patch(&app, idb, &ta, 0, Body::from(b.clone())).await;
    assert_eq!(r.error_code(), ErrorCode::UploadTokenInvalid);

    // Re-issuing (POST /uploads again) returns the same id and revokes the old token.
    assert_eq!(
        patch(&app, ida, &ta, 0, Body::from(a[..100].to_vec()))
            .await
            .status,
        204
    );
    let r = create(&app, Some(DEVICE), &a, "a.jpg", json!({})).await;
    assert_eq!(r.status, 201);
    let v: Value = r.json();
    assert_eq!(v["id"], ida);
    assert_eq!(v["offset"], 100);
    let fresh = r.header("upload-token").unwrap().to_owned();
    assert_ne!(fresh, ta);
    assert_eq!(head(&app, ida, &ta).await.status, 401, "replayed old token");
    assert_eq!(head(&app, ida, &fresh).await.status, 200);

    // Expiry.
    app.advance(Duration::from_secs(25 * 3600));
    let r = head(&app, idb, &tb).await;
    assert_eq!(r.status, 410);
    let r = patch(&app, idb, &tb, 0, Body::from(b.clone())).await;
    assert_eq!(r.error_code(), ErrorCode::UploadExpired);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicates_quota_size_space_and_ignored() {
    let app = app().await;
    let data = photo(6);
    // Two uploads of the same content (device and browser) in flight at once.
    let (id1, t1) = start(
        &app,
        Some(DEVICE),
        &data,
        "x.jpg",
        json!({"local_id": "L1"}),
    )
    .await;
    let (id2, t2) = start(&app, None, &data, "x.jpg", json!({})).await;
    assert_ne!(id1, id2);
    for (id, t) in [(id1, &t1), (id2, &t2)] {
        assert_eq!(
            patch(&app, id, t, 0, Body::from(data.clone())).await.status,
            204
        );
    }
    let f1: Value = finish(&app, id1, &t1).await.json();
    let f2: Value = finish(&app, id2, &t2).await.json();
    assert_eq!(f1["state"], "imported");
    assert_eq!(f2["state"], "duplicate");
    assert_eq!(f1["media_id"], f2["media_id"]);

    // Size limit.
    let r = post_json(
        &app,
        Some(DEVICE),
        "/api/v1/uploads",
        &json!({"sha256": sha(b"big"), "size": 17u64 << 30, "file_name": "big.mov"}),
    )
    .await;
    assert_eq!(r.status, 413);
    assert_eq!(r.error_code(), ErrorCode::UploadSizeExceeded);

    // Per-device quota (the device row's own limit).
    app.state()
        .db()
        .write(|tx| {
            tx.execute(
                "UPDATE devices SET staging_quota_bytes = 1000 WHERE id = 1",
                [],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let big = photo(7);
    let r = create(&app, Some(DEVICE), &big, "q.jpg", json!({})).await;
    assert_eq!(r.status, 507);
    assert_eq!(r.error_code(), ErrorCode::QuotaExceeded);

    // Ignored content.
    let ign = photo(8);
    let digest: [u8; 32] = Sha256::digest(&ign).into();
    app.state()
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO ignored_hashes (sha256, reason, created_at) VALUES (?1, 'removed', 1)",
                [&digest[..]],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let r = create(&app, None, &ign, "i.jpg", json!({})).await;
    assert_eq!(r.status, 409);
    assert_eq!(r.error_code(), ErrorCode::ContentIgnored);
    let check: Value = post_json(
        &app,
        None,
        "/api/v1/uploads/check",
        &json!({"items": [{"sha256": sha(&ign), "size": ign.len()}]}),
    )
    .await
    .json();
    assert_eq!(check["items"][0]["ignored"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn free_space_threshold_refuses_uploads() {
    let app = app_with(|c| c.uploads.min_free_mb = u64::MAX / (1 << 21)).await;
    let data = photo(9);
    let r = create(&app, Some(DEVICE), &data, "s.jpg", json!({})).await;
    assert_eq!(r.status, 507);
    assert_eq!(r.error_code(), ErrorCode::InsufficientStorage);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_resource_assets_attach_to_one_item() {
    let app = app().await;
    // The edited rendition arrives first: a provisional item.
    let edited = photo(10);
    let f: Value = upload(
        &app,
        Some(DEVICE),
        &edited,
        "FullSizeRender.jpg",
        json!({"local_id": "ASSET-1", "resource_role": "edited"}),
    )
    .await;
    let media = f["media_id"].as_i64().unwrap();
    // The original joins the same item and becomes its master.
    let original = photo(11);
    let f: Value = upload(
        &app,
        Some(DEVICE),
        &original,
        "IMG_0042.JPG",
        json!({"local_id": "ASSET-1", "resource_role": "original"}),
    )
    .await;
    assert_eq!(f["media_id"], media);
    assert_eq!(f["state"], "imported");
    let d: Value = app.get(&format!("/api/v1/media/{media}")).await.json();
    let files = d["files"].as_array().unwrap();
    assert_eq!(files[0]["role"], "master");
    assert_eq!(files[0]["sha256"], sha(&original));
    let edited_file = files
        .iter()
        .find(|f| f["role"] == "edited")
        .expect("edited file");
    assert_eq!(edited_file["sha256"], sha(&edited));
    assert_eq!(edited_file["current"], true, "the edit is shown");
    // A web upload attaches a version by id.
    let version = photo(12);
    let f: Value = upload(
        &app,
        None,
        &version,
        "export.jpg",
        json!({"resource_role": "edited", "attach_to": media}),
    )
    .await;
    assert_eq!(f["media_id"], media);
    let count: i64 = app
        .state()
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT count(*) FROM media_files WHERE media_id = ?1",
                [media],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(count, 2);
    let media_rows: i64 = app
        .state()
        .db()
        .read(|tx| {
            tx.query_row("SELECT count(*) FROM media", [], |r| r.get(0))
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(media_rows, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn on_demand_derivative_backfills_sha256_and_overload_is_503() {
    let app = app().await;
    // A row as the Shotwell import leaves it: file on disk, no SHA-256.
    let root = app.state().config().library.roots[0].clone();
    std::fs::create_dir_all(root.join("2010")).unwrap();
    let bytes = photo(13);
    std::fs::write(root.join("2010/old.jpg"), &bytes).unwrap();
    let id = app
        .state()
        .db()
        .write(move |tx| -> gallery_library::Result<i64> {
            let r = gallery_library::roots::ensure_root(
                tx,
                &root,
                gallery_library::roots::RootKind::Library,
                gallery_types::Timestamp::from_unix_secs(1),
            )?;
            let m = gallery_library::testing::MediaFixture::new(r, "2010/old.jpg")
                .insert(tx, gallery_types::Timestamp::from_unix_secs(1))?;
            Ok(m.0)
        })
        .await
        .unwrap();
    let t = app.get(&format!("/api/v1/media/{id}/thumb/512")).await;
    assert_eq!(t.status, 200, "{}", String::from_utf8_lossy(&t.body));
    let stored: Option<Vec<u8>> = app
        .state()
        .db()
        .read(move |tx| {
            tx.query_row("SELECT sha256 FROM media WHERE id = ?1", [id], |r| r.get(0))
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(stored.map(|s| hex(&s)), Some(sha(&bytes)));

    // Database overload maps to 503 with Retry-After.
    let e = gallery_server::error::ApiError::from(gallery_db::Error::Overloaded("reader"));
    assert_eq!(e.code(), ErrorCode::ServiceUnavailable);
    let e = gallery_server::error::ApiError::from(gallery_db::Error::ReadTimeout);
    assert_eq!(e.code(), ErrorCode::ServiceUnavailable);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_serves_playable_videos_and_queues_transcodes() {
    if !fixtures::have_ffmpeg() {
        eprintln!("SKIPPED: ffmpeg not found");
        return;
    }
    let app = app().await;
    let tmp = tempfile::tempdir().unwrap();
    let mov = tmp.path().join("a.mov");
    let avi = tmp.path().join("b.avi");
    fixtures::video_file(fixtures::VideoKind::Mov, 64, 48, &mov);
    fixtures::video_file(fixtures::VideoKind::Avi, 64, 48, &avi);
    let direct = std::fs::read(&mov).unwrap();
    let f = upload(&app, None, &direct, "a.mov", json!({})).await;
    let r = app
        .get(&format!("/api/v1/media/{}/stream", f["media_id"]))
        .await;
    assert_eq!(r.status, 200, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.header("content-type"), Some("video/quicktime"));
    assert_eq!(r.body.as_ref(), direct.as_slice());

    let f = upload(
        &app,
        None,
        &std::fs::read(&avi).unwrap(),
        "b.avi",
        json!({}),
    )
    .await;
    let id = f["media_id"].as_i64().unwrap();
    let r = app.get(&format!("/api/v1/media/{id}/stream")).await;
    assert_eq!(r.status, 503);
    assert_eq!(r.error_code(), ErrorCode::DerivativeUnavailable);
    let (state, priority): (String, i64) = app
        .state()
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT state, priority FROM jobs WHERE kind = 'transcode' AND key = ?1",
                [format!("media:{id}")],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!((state.as_str(), priority), ("queued", 100));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bytes_survive_a_dropped_patch_request() {
    let app = std::sync::Arc::new(app().await);
    let data = photo(14);
    let (id, token) = start(&app, Some(DEVICE), &data, "drop.jpg", json!({})).await;
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    }));
    let request = {
        let (app, token) = (app.clone(), token.clone());
        tokio::spawn(async move { patch(&app, id, &token, 0, body).await })
    };
    tx.send(Ok(Bytes::copy_from_slice(&data[..700])))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The server drops the request (client gone); then the connection's body ends.
    request.abort();
    let _ = request.await;
    drop(tx);
    let mut offset = String::new();
    for _ in 0..100 {
        offset = head(&app, id, &token)
            .await
            .header("upload-offset")
            .unwrap_or_default()
            .to_owned();
        if offset == "700" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(offset, "700", "the bytes that arrived are kept");
}
