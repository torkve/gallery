//! Routes added by the final integration wave (package A): `/media` filters
//! (`query`, `undated`, `hidden=only`, local days), `GET /changes/head`, `PATCH
//! /media/{id}` `current_file`, attached files, batch tags, export tickets, upload
//! discard, geocoder place search, job retry/cancel/reconcile, the import report, and —
//! through the real `gallery media-worker` — enhance, unsaved-edit previews, unedited
//! previews, externally edited versions and Live Photo streams. Role and device-scope
//! rules of every route are checked for all routes by `routes_contract.rs`; the cases
//! here check behaviour and validation.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};

use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_media::fixtures::{self, ExifSpec};
use gallery_server::config::Config;
use gallery_server::testing::{TEST_NOW, TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::{MediaId, RootId};

const PRINCIPAL: &str = "x-gallery-dev-principal";

struct Lib {
    app: TestApp,
    root: PathBuf,
    root_id: RootId,
}

impl Lib {
    async fn with(adjust: impl FnOnce(&mut Config)) -> Lib {
        let app = TestApp::with_config(|c| {
            c.workers.media_worker_program = Some(env!("CARGO_BIN_EXE_gallery").into());
            c.uploads.min_free_mb = 0;
            adjust(c);
        });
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
        let root = app.state().config().library.roots[0].clone();
        std::fs::create_dir_all(&root).unwrap();
        let r = root.clone();
        let root_id = app
            .state()
            .db()
            .write(move |tx| ensure_root(tx, &r, RootKind::Library, TEST_NOW))
            .await
            .unwrap();
        Lib { app, root, root_id }
    }

    async fn new() -> Lib {
        Lib::with(|_| {}).await
    }

    fn write(&self, rel: &str, content: &[u8]) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
    }

    async fn add(
        &self,
        rel: &str,
        content: &[u8],
        adjust: impl FnOnce(MediaFixture) -> MediaFixture,
    ) -> MediaId {
        self.write(rel, content);
        let f = adjust(MediaFixture::new(self.root_id, rel));
        self.app
            .state()
            .db()
            .write(move |tx| f.insert(tx, TEST_NOW))
            .await
            .unwrap()
    }

    async fn exec(&self, sql: &str, p: Vec<rusqlite::types::Value>) {
        let sql = sql.to_owned();
        self.app
            .state()
            .db()
            .write(move |tx| {
                tx.execute(&sql, rusqlite::params_from_iter(p))
                    .map_err(gallery_db::Error::from)
            })
            .await
            .unwrap();
    }

    async fn call(&self, who: &str, method: &str, path: &str, body: Option<Value>) -> TestResponse {
        let mut b = browser_request(method, path).header(PRINCIPAL, who);
        let body = match body {
            Some(v) => {
                b = b.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&v).unwrap())
            }
            None => Body::empty(),
        };
        self.app.send(b.body(body).unwrap()).await
    }

    async fn get(&self, who: &str, path: &str) -> TestResponse {
        self.call(who, "GET", path, None).await
    }
}

#[track_caller]
fn ok(r: &TestResponse) -> Value {
    assert!(
        r.status.is_success(),
        "status {}: {}",
        r.status,
        String::from_utf8_lossy(&r.body)
    );
    r.json()
}

#[track_caller]
fn expect_error(r: &TestResponse, status: StatusCode, code: ErrorCode) {
    assert_eq!(r.status, status, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.error_code(), code);
}

/// Width and height of a JPEG.
fn jpeg_dims(data: &[u8]) -> (u32, u32) {
    let f = gallery_media::jpeg::scan(data).unwrap().frame.unwrap();
    (u32::from(f.width), u32::from(f.height))
}

fn ids(page: &Value) -> Vec<i64> {
    let mut v: Vec<i64> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    v.sort_unstable();
    v
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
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

#[tokio::test]
async fn media_list_filters_undated_hidden_local_days_and_query() {
    let lib = Lib::new().await;
    // Capture times in UTC+3 just after local midnight: the UTC instant is the
    // previous day, the local day is what buckets and local_from/local_to use.
    let a = lib
        .add("a.jpg", b"a", |mut f| {
            f.offset_min = 180;
            f.taken("2024-05-01T01:00:00")
        })
        .await;
    let b = lib
        .add("b.jpg", b"b", |f| f.taken("2024-05-31T23:00:00"))
        .await;
    let c = lib
        .add("c.jpg", b"c", |f| f.taken("2024-06-01T00:30:00"))
        .await;
    let undated = lib.add("d.jpg", b"d", |f| f).await;
    let hidden = lib
        .add("e.jpg", b"e", |mut f| {
            f.hidden = true;
            f.taken("2024-05-10T12:00:00")
        })
        .await;

    let r = ok(&lib.get("viewer", "/api/v1/media?undated=true").await);
    assert_eq!(ids(&r), vec![undated.0]);
    let r = ok(&lib.get("viewer", "/api/v1/media?undated=false").await);
    assert_eq!(ids(&r), vec![a.0, b.0, c.0]);

    let r = ok(&lib.get("admin", "/api/v1/media?hidden=only").await);
    assert_eq!(ids(&r), vec![hidden.0]);
    let r = ok(&lib.get("admin", "/api/v1/media?hidden=true").await);
    assert_eq!(ids(&r).len(), 5);
    let r = ok(&lib.get("viewer", "/api/v1/media?hidden=false").await);
    assert_eq!(ids(&r).len(), 4);
    // Only administrators see hidden items.
    for (who, filter) in [("viewer", "only"), ("editor", "true")] {
        let r = lib
            .get(who, &format!("/api/v1/media?hidden={filter}"))
            .await;
        expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
    }
    let r = lib.get("viewer", "/api/v1/media?hidden=maybe").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);

    // The local-day range matches the `day`/`month` buckets exactly.
    let r = ok(&lib
        .get(
            "viewer",
            "/api/v1/media?local_from=2024-05-01&local_to=2024-06-01",
        )
        .await);
    assert_eq!(ids(&r), vec![a.0, b.0]);
    let buckets = ok(&lib.get("viewer", "/api/v1/media/buckets?by=month").await);
    let may = buckets["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key"] == "2024-05")
        .unwrap()["count"]
        .as_u64()
        .unwrap();
    assert_eq!(may, 2);
    let r = ok(&lib
        .get(
            "viewer",
            "/api/v1/media/buckets?by=day&local_from=2024-06-01",
        )
        .await);
    assert_eq!(r["buckets"].as_array().unwrap().len(), 1);
    let r = lib
        .get(
            "viewer",
            "/api/v1/media?local_from=2024-06-01&local_to=2024-05-01",
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .get("viewer", "/api/v1/media?local_from=2024-13-01")
        .await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);

    // `query=`: a SearchQuery AST, ANDed with the other parameters.
    lib.exec(
        "UPDATE media SET rating = 4, lat = 1.0, lon = 2.0, location_source = 'exif' WHERE id = ?1",
        vec![b.0.into()],
    )
    .await;
    let q = enc(r#"{"op":"has_location","value":false}"#);
    let r = ok(&lib
        .get("viewer", &format!("/api/v1/media?undated=false&query={q}"))
        .await);
    assert_eq!(ids(&r), vec![a.0, c.0]);
    let q = enc(r#"{"op":"rating","cmp":"eq","value":4}"#);
    let r = ok(&lib.get("viewer", &format!("/api/v1/media?query={q}")).await);
    assert_eq!(ids(&r), vec![b.0]);
    let q = enc(r#"{"op":"no_event"}"#);
    let r = ok(&lib
        .get("viewer", &format!("/api/v1/media/buckets?query={q}"))
        .await);
    assert!(!r["buckets"].as_array().unwrap().is_empty());
    for bad in [r#"{"op":"nonsense"}"#, "not json"] {
        let r = lib
            .get("viewer", &format!("/api/v1/media?query={}", enc(bad)))
            .await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
}

#[tokio::test]
async fn changes_head_is_the_newest_sequence() {
    let lib = Lib::new().await;
    let id = lib.add("a.jpg", b"a", |f| f).await;
    let head = ok(&lib.get("viewer", "/api/v1/changes/head").await);
    let all = ok(&lib.get("viewer", "/api/v1/changes?since=0&limit=500").await);
    assert_eq!(head["cursor"], all["cursor"]);
    let r = lib
        .call(
            "editor",
            "PATCH",
            &format!("/api/v1/media/{id}"),
            Some(json!({"title": "x"})),
        )
        .await;
    ok(&r);
    let newer = ok(&lib.get("viewer", "/api/v1/changes/head").await);
    assert!(newer["cursor"].as_i64().unwrap() > head["cursor"].as_i64().unwrap());
    let since = format!("/api/v1/changes?since={}", head["cursor"].as_i64().unwrap());
    let feed = ok(&lib.get("viewer", &since).await);
    assert_eq!(feed["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn current_file_and_attached_files() {
    let lib = Lib::new().await;
    let id = lib.add("2024/a.jpg", b"master bytes", |f| f).await;
    let other = lib.add("2024/b.jpg", b"other", |f| f).await;
    lib.write("2024/a_edited.png", b"0123456789edited");
    lib.write("2024/a.mov", b"live movie bytes");
    for (role, rel, format) in [
        ("edited", "2024/a_edited.png", "png"),
        ("live_movie", "2024/a.mov", "mov"),
    ] {
        lib.exec(
            "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
             VALUES (?1, ?2, ?3, ?4, 16, ?5, 1)",
            vec![
                id.0.into(),
                role.to_owned().into(),
                lib.root_id.0.into(),
                rel.to_owned().into(),
                format.to_owned().into(),
            ],
        )
        .await;
    }
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{id}")).await);
    let file_id = |role: &str| {
        d["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["role"] == role)
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    };
    let (edited, movie) = (file_id("edited"), file_id("live_movie"));

    // Choose the edited version, then the master again.
    let path = format!("/api/v1/media/{id}");
    let r = ok(&lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"current_file": edited})),
        )
        .await);
    let rev = r["edits_rev"].as_u64().unwrap();
    assert!(
        r["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["id"] == edited && f["current"] == true)
    );
    let r = ok(&lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"current_file": null})),
        )
        .await);
    assert_eq!(r["files"][0]["current"], true);
    assert!(r["edits_rev"].as_u64().unwrap() > rev);
    for bad in [
        json!({"current_file": movie}),
        json!({"current_file": 999_999}),
    ] {
        let r = lib.call("editor", "PATCH", &path, Some(bad)).await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
    let r = lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"current_file": edited, "developer": "camera"})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Attached files: whole, ranged, typed; foreign and unknown ids are 404.
    let r = lib
        .get("viewer", &format!("/api/v1/media/{id}/files/{movie}"))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("video/quicktime"));
    assert_eq!(&r.body[..], b"live movie bytes");
    let r = lib
        .app
        .send(
            browser_request("GET", &format!("/api/v1/media/{id}/files/{edited}"))
                .header(PRINCIPAL, "viewer")
                .header("range", "bytes=10-")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.header("content-type"), Some("image/png"));
    assert_eq!(&r.body[..], b"edited");
    let r = lib
        .get("viewer", &format!("/api/v1/media/{other}/files/{movie}"))
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let r = lib
        .get("viewer", &format!("/api/v1/media/{id}/files/999999"))
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
}

#[tokio::test]
async fn batch_tags() {
    let lib = Lib::new().await;
    let a = lib.add("a.jpg", b"a", |f| f).await;
    let b = lib.add("b.jpg", b"b", |f| f).await;
    let tag = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags",
            Some(json!({"path": "Albums/Дача"})),
        )
        .await);
    ok(&lib
        .call(
            "editor",
            "POST",
            &format!("/api/v1/tags/{}/attach", tag["id"]),
            Some(json!({"media": [a]})),
        )
        .await);
    let r = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/media/tags?ids={b},{a},999999,{a}"),
        )
        .await);
    let items = r["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["media_id"], b.0);
    assert!(items[0]["tags"].as_array().unwrap().is_empty());
    assert_eq!(items[1]["tags"][0]["path"], "Albums/Дача");
    let many: Vec<String> = (1..=501).map(|i| i.to_string()).collect();
    for q in ["", "1,x", &many.join(",")] {
        let r = lib
            .get("viewer", &format!("/api/v1/media/tags?ids={q}"))
            .await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
}

#[tokio::test]
async fn export_tickets_are_single_use_and_caller_bound() {
    let lib = Lib::new().await;
    let a = lib.add("2024/a.jpg", b"aaaa", |f| f).await;
    let body = json!({"media": [a], "options": {"variant": "original"}});
    let r = lib
        .call(
            "viewer",
            "POST",
            "/api/v1/export/tickets",
            Some(body.clone()),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let t: Value = r.json();
    let url = t["url"].as_str().unwrap().to_owned();
    assert!(url.starts_with("/api/v1/export/tickets/"));
    // Another caller (a device of the same user) cannot redeem it, and does not burn it.
    let r = lib.get("device:library@viewer", &url).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    // A plain navigation (no CSRF headers, as a browser download sends it).
    let r = lib
        .app
        .send(
            Request::builder()
                .method("GET")
                .uri(&url)
                .header(PRINCIPAL, "viewer")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("application/zip"));
    assert!(
        r.header("content-disposition")
            .unwrap()
            .starts_with("attachment")
    );
    assert!(r.body.starts_with(b"PK"));
    let r = lib.get("viewer", &url).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    // Expiry.
    let t: Value = lib
        .call("viewer", "POST", "/api/v1/export/tickets", Some(body))
        .await
        .json();
    lib.app.advance(std::time::Duration::from_secs(61));
    let r = lib.get("viewer", t["url"].as_str().unwrap()).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let r = lib
        .call(
            "viewer",
            "POST",
            "/api/v1/export/tickets",
            Some(json!({"media": [], "options": {}})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
}

async fn upload_request(
    lib: &Lib,
    method: &str,
    path: &str,
    token: &str,
    body: Body,
) -> TestResponse {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header("upload-token", token);
    if method == "PATCH" {
        b = b
            .header("upload-offset", "0")
            .header("content-type", "application/offset+octet-stream");
    }
    lib.app.send(b.body(body).unwrap()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn uploads_can_be_discarded() {
    let lib = Lib::new().await;
    let data = photo(7);
    let sha: String = sha2_hex(&data);
    let body = json!({"sha256": sha, "size": data.len(), "file_name": "x.jpg", "client_meta": {}});
    let r = lib
        .call("editor", "POST", "/api/v1/uploads", Some(body.clone()))
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let id = r.json::<Value>()["id"].as_i64().unwrap();
    let token = r.header("upload-token").unwrap().to_owned();
    let path = format!("/api/v1/uploads/{id}");
    let r = upload_request(
        &lib,
        "PATCH",
        &path,
        &token,
        Body::from(data[..100].to_vec()),
    )
    .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let staged: Vec<_> = std::fs::read_dir(lib.root.join(".gallery-staging"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("up-"))
        .collect();
    assert_eq!(staged.len(), 1);
    let r = upload_request(&lib, "DELETE", &path, "gut_wrong", Body::empty()).await;
    expect_error(&r, StatusCode::UNAUTHORIZED, ErrorCode::UploadTokenInvalid);
    let r = upload_request(&lib, "DELETE", &path, &token, Body::empty()).await;
    assert_eq!(
        r.status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert!(!staged[0].path().exists(), "staged bytes are deleted");
    let r = upload_request(&lib, "HEAD", &path, &token, Body::empty()).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // An imported upload cannot be discarded.
    let r = lib
        .call("editor", "POST", "/api/v1/uploads", Some(body.clone()))
        .await;
    let id = r.json::<Value>()["id"].as_i64().unwrap();
    let token = r.header("upload-token").unwrap().to_owned();
    let path = format!("/api/v1/uploads/{id}");
    let r = upload_request(&lib, "PATCH", &path, &token, Body::from(data.clone())).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = upload_request(
        &lib,
        "POST",
        &format!("{path}/finish"),
        &token,
        Body::empty(),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let r = upload_request(&lib, "DELETE", &path, &token, Body::empty()).await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::Conflict);
}

fn sha2_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[tokio::test]
async fn place_search_covers_places_without_media() {
    let lib = Lib::new().await;
    let r = ok(&lib
        .get("viewer", "/api/v1/places/search?q=Moscow&limit=5")
        .await);
    let items = r["items"].as_array().unwrap();
    assert!(!items.is_empty());
    assert_eq!(items[0]["name"], "Moscow");
    assert_eq!(items[0]["country"], "RU");
    assert!(items[0]["place_id"].is_null());
    let r = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/places/search?q={}", enc("москва")),
        )
        .await);
    assert!(
        r["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "Moscow")
    );
    for q in ["q=", "q=%20", "q=x&limit=0", "q=x&limit=51"] {
        let r = lib
            .get("viewer", &format!("/api/v1/places/search?{q}"))
            .await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
}

#[tokio::test]
async fn job_retry_cancel_and_reconcile() {
    let lib = Lib::new().await;
    let now = lib.app.now();
    let (failed, queued) = lib
        .app
        .state()
        .db()
        .write(move |tx| -> gallery_db::Result<_> {
            let mk = |key: &str| gallery_db::jobs::NewJob {
                kind: "test_kind".into(),
                key: key.into(),
                payload: json!({}),
                priority: 0,
                run_after: Some(now.saturating_add(std::time::Duration::from_secs(3600))),
                max_attempts: 3,
            };
            let f = gallery_db::jobs::enqueue(tx, &mk("f"), now)?;
            let q = gallery_db::jobs::enqueue(tx, &mk("q"), now)?;
            tx.execute(
                "UPDATE jobs SET state = 'failed', attempts = 3, error = 'boom', finished_at = 1 WHERE id = ?1",
                [f],
            )?;
            Ok((f, q))
        })
        .await
        .unwrap();
    let r = ok(&lib
        .call(
            "admin",
            "POST",
            &format!("/api/v1/admin/jobs/{failed}/retry"),
            None,
        )
        .await);
    assert_eq!(r["state"], "queued");
    assert_eq!(r["attempts"], 0);
    assert!(r["error"].is_null());
    let r = lib
        .call(
            "admin",
            "POST",
            &format!("/api/v1/admin/jobs/{failed}/retry"),
            None,
        )
        .await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::Conflict);
    let r = ok(&lib
        .call(
            "admin",
            "POST",
            &format!("/api/v1/admin/jobs/{queued}/cancel"),
            None,
        )
        .await);
    assert_eq!(r["state"], "cancelled");
    let r = lib
        .call(
            "admin",
            "POST",
            &format!("/api/v1/admin/jobs/{queued}/cancel"),
            None,
        )
        .await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::Conflict);
    // A cancelled job can be retried.
    let r = ok(&lib
        .call(
            "admin",
            "POST",
            &format!("/api/v1/admin/jobs/{queued}/retry"),
            None,
        )
        .await);
    assert_eq!(r["state"], "queued");
    let r = lib
        .call("admin", "POST", "/api/v1/admin/jobs/999999/cancel", None)
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    let r = ok(&lib
        .call("admin", "POST", "/api/v1/admin/reconcile", None)
        .await);
    assert_eq!(r["job"]["kind"], "reconcile");
    assert_eq!(r["job"]["state"], "queued");
    let due: gallery_types::Timestamp =
        serde_json::from_value(r["job"]["run_after"].clone()).unwrap();
    assert!(due <= lib.app.now());
}

#[tokio::test]
async fn import_report_is_served_after_an_import() {
    let lib = Lib::new().await;
    let r = lib.get("admin", "/api/v1/admin/import-report").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let report = gallery_library::import::shotwell::ImportReport::default();
    lib.app
        .state()
        .db()
        .write(move |tx| {
            gallery_server::shotwell_cli::store_report(tx, &report, TEST_NOW)
                .map_err(|e| gallery_db::Error::Io(std::io::Error::other(e.to_string())))
        })
        .await
        .unwrap();
    let r = ok(&lib.get("admin", "/api/v1/admin/import-report").await);
    assert_eq!(r["finished_at"], serde_json::to_value(TEST_NOW).unwrap());
    assert!(r["report"].is_object());
    assert!(r["summary"].is_string());
}

// --- through the real media worker ---

async fn jpeg_item(lib: &Lib, rel: &str, seed: u8) -> MediaId {
    let bytes = photo(seed);
    lib.add(rel, &bytes, |mut f| {
        f.size = i64::try_from(bytes.len()).unwrap();
        f.sha256 = Some(gallery_types::Sha256Digest([seed; 32]));
        f
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn enhance_render_preview_and_unedited_preview() {
    let lib = Lib::new().await;
    let id = jpeg_item(&lib, "2024/p.jpg", 9).await;

    let r = ok(&lib
        .call(
            "editor",
            "POST",
            &format!("/api/v1/media/{id}/edits/enhance"),
            None,
        )
        .await);
    assert!(r["adjustments"].is_object(), "{r}");

    let edits = json!({"version": 1, "orientation": 6});
    let path = format!("/api/v1/media/{id}/render-preview");
    let r = lib
        .call(
            "editor",
            "POST",
            &path,
            Some(json!({"edits": edits, "max_edge": 64})),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    assert_eq!(r.header("content-type"), Some("image/jpeg"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    // 96×64 rotated a quarter turn, long edge 64.
    assert_eq!(jpeg_dims(&r.body), (43, 64));
    // Nothing was cached under the saved revision.
    let cached: usize = walk_count(
        &lib.app
            .state()
            .config()
            .paths
            .cache_dir
            .join("derivatives/d"),
    );
    assert_eq!(cached, 0);
    for bad in [
        json!({"edits": edits, "max_edge": 10}),
        json!({"edits": edits, "max_edge": 4096}),
    ] {
        let r = lib.call("editor", "POST", &path, Some(bad)).await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
    let r = lib
        .call(
            "editor",
            "POST",
            &path,
            Some(
                json!({"edits": {"version": 1, "crop": {"x": 0.5, "y": 0.0, "w": 0.9, "h": 1.0}}}),
            ),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Save the rotation: the preview is rotated, `edits=none` is not.
    ok(&lib
        .call(
            "editor",
            "PUT",
            &format!("/api/v1/media/{id}/edits"),
            Some(json!({"edits": edits})),
        )
        .await);
    let edited = lib
        .get("viewer", &format!("/api/v1/media/{id}/preview"))
        .await;
    let unedited = lib
        .get("viewer", &format!("/api/v1/media/{id}/preview?edits=none"))
        .await;
    assert_eq!(edited.status, StatusCode::OK);
    assert_eq!(unedited.status, StatusCode::OK);
    assert_eq!(jpeg_dims(&edited.body), (64, 96));
    assert_eq!(jpeg_dims(&unedited.body), (96, 64));
    assert_ne!(edited.header("etag"), unedited.header("etag"));
    let thumb = lib
        .get(
            "viewer",
            &format!("/api/v1/media/{id}/thumb/256?edits=none"),
        )
        .await;
    assert_eq!(thumb.status, StatusCode::OK);
}

/// `POST /media/bulk` `enhance` queues one job per photo; the job, run through the real
/// media worker, stores what `POST /media/{id}/edits/enhance` suggests and keeps geometry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bulk_enhance_applies_the_suggested_adjustments() {
    let lib = Lib::new().await;
    let a = jpeg_item(&lib, "2024/a.jpg", 9).await;
    let b = jpeg_item(&lib, "2024/b.jpg", 200).await;
    let v = lib
        .add("2024/v.mp4", b"not really a video", |f| MediaFixture {
            kind: gallery_types::MediaKind::Video,
            format: gallery_types::MediaFormat::Mp4,
            ..f
        })
        .await;
    // `a` has geometry that must survive.
    ok(&lib
        .call(
            "editor",
            "PUT",
            &format!("/api/v1/media/{a}/edits"),
            Some(json!({"edits": {"version": 1, "orientation": 6}})),
        )
        .await);

    let r = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": [a.0, b.0, v.0], "op": "enhance"})),
        )
        .await);
    assert_eq!(r["affected"], 2, "{r}");
    assert_eq!(r["skipped"], json!([v.0]));

    let state = lib.app.state();
    let engine = gallery_server::serve::register_job_handlers(state).unwrap();
    let now = lib.app.now();
    let mut ran = 0;
    loop {
        let job = state
            .db()
            .write(move |tx| {
                gallery_db::jobs::claim(
                    tx,
                    "enhance",
                    "test",
                    std::time::Duration::from_secs(600),
                    now,
                )
            })
            .await
            .unwrap();
        let Some(job) = job else { break };
        engine.dispatch(job).await.unwrap();
        ran += 1;
    }
    assert_eq!(ran, 2);
    let done: i64 = state
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'enhance' AND state = 'done'",
                [],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(done, 2, "each job completed with its write");

    for id in [a, b] {
        let suggested = ok(&lib
            .call(
                "editor",
                "POST",
                &format!("/api/v1/media/{id}/edits/enhance"),
                None,
            )
            .await);
        let d = ok(&lib.get("viewer", &format!("/api/v1/media/{id}")).await);
        assert_eq!(d["edits"]["adjustments"], suggested["adjustments"], "{d}");
    }
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{a}")).await);
    assert_eq!(d["edits"]["orientation"], 6, "geometry is kept: {d}");
}

fn walk_count(dir: &std::path::Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .map(|e| {
            if e.file_type().unwrap().is_dir() {
                walk_count(&e.path())
            } else {
                1
            }
        })
        .sum()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn externally_edited_versions_become_current() {
    let lib = Lib::new().await;
    let id = jpeg_item(&lib, "2024/05/v.jpg", 11).await;
    let edited = photo(200);
    let send = |path: String, body: Vec<u8>| {
        lib.app.send(
            browser_request("POST", &path)
                .header(PRINCIPAL, "editor")
                .header("content-type", "image/jpeg")
                .body(Body::from(body))
                .unwrap(),
        )
    };
    let r = send(
        format!("/api/v1/media/{id}/versions?file_name=v_edited.jpg"),
        edited.clone(),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    let f: Value = r.json();
    assert_eq!(f["role"], "edited");
    assert_eq!(f["current"], true);
    assert_eq!(f["rel_path"], "2024/05/v_edited.jpg");
    assert_eq!(
        std::fs::read(lib.root.join("2024/05/v_edited.jpg")).unwrap(),
        edited
    );
    // Same name again: suffixed, never overwritten.
    let r = send(
        format!("/api/v1/media/{id}/versions?file_name=v_edited.jpg"),
        photo(201),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.json::<Value>()["rel_path"], "2024/05/v_edited_1.jpg");
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{id}")).await);
    assert_eq!(d["files"].as_array().unwrap().len(), 3);
    // Not a photo; bad name; unknown item.
    let r = send(
        format!("/api/v1/media/{id}/versions?file_name=x.txt"),
        b"plain text".to_vec(),
    )
    .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::UnsupportedFormat,
    );
    let r = send(
        format!("/api/v1/media/{id}/versions?file_name=a%2Fb.jpg"),
        edited.clone(),
    )
    .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = send(
        "/api/v1/media/999999/versions?file_name=x.jpg".into(),
        edited.clone(),
    )
    .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    // No staged leftovers.
    let staged = std::fs::read_dir(lib.root.join(".gallery-staging"))
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("ver-"))
                .count()
        })
        .unwrap_or(0);
    assert_eq!(staged, 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_photo_movie_streams() {
    if !fixtures::have_ffmpeg() {
        eprintln!("skipping: no ffmpeg");
        return;
    }
    let lib = Lib::new().await;
    let id = jpeg_item(&lib, "2024/live.jpg", 3).await;
    let plain = jpeg_item(&lib, "2024/plain.jpg", 4).await;
    let mov = lib.root.join("2024/live.mov");
    fixtures::video_file(fixtures::VideoKind::Mov, 64, 48, &mov);
    let size = std::fs::metadata(&mov).unwrap().len();
    lib.exec(
        "INSERT INTO media_files (media_id, role, root_id, rel_path, size, format, created_at) \
         VALUES (?1, 'live_movie', ?2, '2024/live.mov', ?3, 'mov', 1)",
        vec![
            id.0.into(),
            lib.root_id.0.into(),
            i64::try_from(size).unwrap().into(),
        ],
    )
    .await;
    let r = lib
        .get("viewer", &format!("/api/v1/media/{id}/stream"))
        .await;
    assert!(
        r.status == StatusCode::OK || r.status == StatusCode::SERVICE_UNAVAILABLE,
        "{}: {}",
        r.status,
        String::from_utf8_lossy(&r.body)
    );
    if r.status == StatusCode::OK {
        assert!(r.header("content-type").unwrap().starts_with("video/"));
        assert_eq!(r.body.len() as u64, size);
    }
    let r = lib
        .get("viewer", &format!("/api/v1/media/{plain}/stream"))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
}

// --- exports through the real media worker ---

/// Entries `(name, data)` of a STORED ZIP archive without ZIP64 records.
fn zip_entries(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
    let u16_at = |o: usize| usize::from(u16::from_le_bytes([zip[o], zip[o + 1]]));
    let u32_at = |o: usize| u32::from_le_bytes(zip[o..o + 4].try_into().unwrap()) as usize;
    let eocd = zip.len() - 22;
    assert_eq!(&zip[eocd..eocd + 4], b"PK\x05\x06");
    let mut at = u32_at(eocd + 16);
    let mut out = Vec::new();
    for _ in 0..u16_at(eocd + 10) {
        assert_eq!(&zip[at..at + 4], b"PK\x01\x02");
        let size = u32_at(at + 20);
        let (n, e, c) = (u16_at(at + 28), u16_at(at + 30), u16_at(at + 32));
        let name = String::from_utf8(zip[at + 46..at + 46 + n].to_vec()).unwrap();
        let local = u32_at(at + 42);
        let data = local + 30 + u16_at(local + 26) + u16_at(local + 28);
        out.push((name, zip[data..data + size].to_vec()));
        at += 46 + n + e + c;
    }
    out
}

async fn export_zip(lib: &Lib, media: &[MediaId], options: Value) -> Vec<(String, Vec<u8>)> {
    let ids: Vec<i64> = media.iter().map(|m| m.0).collect();
    let r = lib
        .call(
            "viewer",
            "POST",
            "/api/v1/export",
            Some(json!({"media": ids, "options": options})),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&r.body)
    );
    zip_entries(&r.body)
}

/// Width and height of a PNG (its IHDR).
fn png_dims(data: &[u8]) -> (u32, u32) {
    assert!(data.starts_with(b"\x89PNG\r\n\x1a\n"));
    let be = |o: usize| u32::from_be_bytes(data[o..o + 4].try_into().unwrap());
    (be(16), be(20))
}

fn metadata_of(data: &[u8], format: gallery_types::MediaFormat) -> gallery_media::Metadata {
    let mut md = gallery_media::Metadata::default();
    gallery_media::metadata::image_metadata_from_bytes(data, format, &mut md);
    md
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn export_formats_sizes_and_metadata() {
    use gallery_types::media::Orientation;
    use gallery_types::{MediaFormat, MediaKind};

    let lib = Lib::new().await;
    let p = jpeg_item(&lib, "2024/p.jpg", 21).await;
    let original = std::fs::read(lib.root.join("2024/p.jpg")).unwrap();
    // 96×64 stored, displayed 64×96.
    let turned = fixtures::jpeg_with_exif(
        &fixtures::quadrants(96, 64),
        &ExifSpec {
            orientation: 6,
            ..ExifSpec::default()
        },
    );
    let r = lib
        .add("2024/r.jpg", &turned, |mut f| {
            f.size = i64::try_from(turned.len()).unwrap();
            f.sha256 = Some(gallery_types::Sha256Digest([22; 32]));
            // The library's time and place differ from the file's.
            f.location = Some((-33.8568, 151.2153));
            f.taken("2020-01-02T03:04:05")
        })
        .await;

    // Unedited, nothing asked for: sent as stored.
    let e = export_zip(&lib, &[p], json!({"variant": "current"})).await;
    assert_eq!(e, [("p.jpg".to_owned(), original.clone())]);
    // A size bound renders even an unedited JPEG.
    let e = export_zip(&lib, &[p], json!({"variant": "current", "max_width": 48})).await;
    assert_eq!(e[0].0, "p.jpg");
    assert_eq!(jpeg_dims(&e[0].1), (48, 32));
    // Other formats: `.png` entries.
    let e = export_zip(
        &lib,
        &[p, r],
        json!({"variant": "current", "format": "png", "max_height": 48}),
    )
    .await;
    let names: Vec<&str> = e.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["p.png", "r.png"]);
    assert_eq!(png_dims(&e[0].1), (72, 48));
    assert_eq!(png_dims(&e[1].1), (32, 48));
    for (format, magic, ext) in [("tiff", &b"II*\0"[..], "tif"), ("bmp", &b"BM"[..], "bmp")] {
        let e = export_zip(&lib, &[p], json!({"variant": "current", "format": format})).await;
        assert_eq!(e[0].0, format!("p.{ext}"));
        assert!(e[0].1.starts_with(magic), "{format}");
    }

    // Metadata on: the EXIF is copied with orientation 1; off: none.
    for (format, kind) in [("jpeg", MediaFormat::Jpeg), ("png", MediaFormat::Png)] {
        let with = export_zip(
            &lib,
            &[r],
            json!({"variant": "current", "format": format, "include_metadata": true}),
        )
        .await;
        let md = metadata_of(&with[0].1, kind);
        assert_eq!(md.camera_make.as_deref(), Some("TestCam"), "{format}");
        assert_eq!(md.orientation, Some(Orientation::TopLeft), "{format}");
        // The library's time and place, not the file's.
        let gps = md.gps.unwrap();
        assert!(
            (gps.lat + 33.8568).abs() < 1e-5 && (gps.lon - 151.2153).abs() < 1e-5,
            "{format}: {gps:?}"
        );
        assert_eq!(
            md.taken
                .and_then(|t| t.local)
                .map(|t| t.to_string())
                .as_deref(),
            Some("2020-01-02T03:04:05"),
            "{format}"
        );
        let without = export_zip(
            &lib,
            &[r],
            json!({"variant": "current", "format": format, "include_metadata": false}),
        )
        .await;
        let md = metadata_of(&without[0].1, kind);
        assert_eq!(md.camera_make, None, "{format}");
        assert_eq!(md.orientation, None, "{format}");
    }
    let e = export_zip(
        &lib,
        &[r],
        json!({"variant": "current", "format": "jpeg", "include_metadata": true}),
    )
    .await;
    assert_eq!(jpeg_dims(&e[0].1), (64, 96));

    // An item without a time or place in the library exports without them.
    let e = export_zip(&lib, &[p], json!({"variant": "current", "format": "png"})).await;
    let md = metadata_of(&e[0].1, MediaFormat::Png);
    assert_eq!(md.camera_make.as_deref(), Some("TestCam"));
    assert_eq!(md.gps, None);
    assert_eq!(md.taken, None);
    // Without metadata even an unedited JPEG is rendered, and carries none.
    let e = export_zip(
        &lib,
        &[p],
        json!({"variant": "current", "include_metadata": false}),
    )
    .await;
    assert_eq!(e[0].0, "p.jpg");
    assert_ne!(e[0].1, original);
    assert_eq!(metadata_of(&e[0].1, MediaFormat::Jpeg).camera_make, None);

    // A location cleared in the library: the unedited JPEG is rendered without GPS
    // (it is sent as stored while the library still agrees with the file).
    let cleared = jpeg_item(&lib, "2024/cleared.jpg", 24).await;
    let e = export_zip(&lib, &[cleared], json!({"variant": "current"})).await;
    assert!(
        metadata_of(&e[0].1, MediaFormat::Jpeg).gps.is_some(),
        "stored as is"
    );
    ok(&lib
        .call(
            "editor",
            "PATCH",
            &format!("/api/v1/media/{cleared}"),
            Some(json!({"location": null})),
        )
        .await);
    let e = export_zip(&lib, &[cleared], json!({"variant": "current"})).await;
    assert_eq!(e[0].0, "cleared.jpg");
    let md = metadata_of(&e[0].1, MediaFormat::Jpeg);
    assert_eq!(md.gps, None);
    assert_eq!(md.camera_make.as_deref(), Some("TestCam"));

    // Originals ignore the rendering options.
    let e = export_zip(
        &lib,
        &[p],
        json!({"variant": "original", "format": "png", "max_width": 10}),
    )
    .await;
    assert_eq!(e, [("p.jpg".to_owned(), original)]);

    // A video ships its stored file, even when it carries edits.
    let v = lib
        .add("2024/v.mp4", b"video bytes", |f| MediaFixture {
            kind: MediaKind::Video,
            format: MediaFormat::Mp4,
            ..f
        })
        .await;
    ok(&lib
        .call(
            "editor",
            "PUT",
            &format!("/api/v1/media/{v}/edits"),
            Some(json!({"edits": {"version": 1, "orientation": 6}})),
        )
        .await);
    let e = export_zip(&lib, &[v], json!({"variant": "current", "format": "png"})).await;
    assert_eq!(e, [("v.mp4".to_owned(), b"video bytes".to_vec())]);
    let d = lib
        .get(
            "viewer",
            &format!("/api/v1/media/{v}/download?variant=current"),
        )
        .await;
    assert_eq!(d.status, StatusCode::OK);
    assert_eq!(&d.body[..], b"video bytes");

    // A missing file to render fails the request before anything is streamed.
    let gone = jpeg_item(&lib, "2024/gone.jpg", 23).await;
    std::fs::remove_file(lib.root.join("2024/gone.jpg")).unwrap();
    let ids = [p.0, gone.0];
    let r = lib
        .call(
            "viewer",
            "POST",
            "/api/v1/export",
            Some(json!({"media": ids, "options": {"variant": "current", "format": "png"}})),
        )
        .await;
    assert!(!r.status.is_success(), "{}", r.status);
    assert_eq!(r.error_code(), ErrorCode::MediaOffline);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_exports_of_one_item_in_two_formats() {
    let lib = Lib::new().await;
    let p = jpeg_item(&lib, "2024/c.jpg", 31).await;
    let jpeg = json!({"variant": "current", "format": "jpeg", "max_width": 40});
    let png = json!({"variant": "current", "format": "png", "max_width": 40});
    let one = [p];
    for _ in 0..3 {
        let (a, b) = tokio::join!(
            export_zip(&lib, &one, jpeg.clone()),
            export_zip(&lib, &one, png.clone())
        );
        assert_eq!(a[0].0, "c.jpg");
        assert_eq!(jpeg_dims(&a[0].1), (40, 27));
        assert_eq!(b[0].0, "c.png");
        assert_eq!(png_dims(&b[0].1), (40, 27));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exports_render_lazily_within_a_small_cache_budget() {
    use futures_util::{StreamExt, TryStreamExt};
    use gallery_types::api::media::{DownloadVariant, ExportFormat, ExportOptions};

    let lib = Lib::with(|c| c.cache.derivatives_mb = 1).await;
    let big = fixtures::jpeg_with_exif(&fixtures::quadrants(600, 400), &ExifSpec::default());
    let mut ids = Vec::new();
    for i in 0..5u8 {
        let rel = format!("2024/big{i}.jpg");
        ids.push(
            lib.add(&rel, &big, |mut f| {
                f.size = i64::try_from(big.len()).unwrap();
                f.sha256 = Some(gallery_types::Sha256Digest([40 + i; 32]));
                f
            })
            .await,
        );
    }
    let options = |format| ExportOptions {
        variant: DownloadVariant::Current,
        format: Some(format),
        max_dimension: None,
        max_width: None,
        max_height: None,
        quality: None,
        include_metadata: false,
    };
    let library = lib.app.state().library();
    let cached = || {
        walk_count(
            &lib.app
                .state()
                .config()
                .paths
                .cache_dir
                .join("derivatives/d"),
        )
    };
    // 5 uncompressed TIFFs of 600×400 (720 KB each) against a 1 MiB budget.
    let entries = library
        .export_entries(
            ids.clone(),
            options(ExportFormat::Tiff),
            gallery_types::Visibility::All,
        )
        .await
        .unwrap();
    assert_eq!(cached(), 0, "nothing is rendered before streaming");
    let chunks: Vec<bytes::Bytes> = library.export_stream(entries).try_collect().await.unwrap();
    let e = zip_entries(&chunks.concat());
    assert_eq!(e.len(), 5);
    for (i, (name, data)) in e.iter().enumerate() {
        assert_eq!(name, &format!("big{i}.tif"));
        assert!(data.starts_with(b"II*\0"));
        assert!(data.len() >= 600 * 400 * 3, "{name}: {}", data.len());
    }

    // Entries render the rendition resolved when the export was prepared: edits
    // saved or reverted while it streams do not change the archive.
    let edited = jpeg_item(&lib, "2024/edited.jpg", 61).await;
    let plain = jpeg_item(&lib, "2024/plain.jpg", 62).await;
    let edits_path = |id: MediaId| format!("/api/v1/media/{id}/edits");
    let turn = json!({"edits": {"version": 1, "orientation": 6}});
    ok(&lib
        .call("editor", "PUT", &edits_path(edited), Some(turn.clone()))
        .await);
    let entries = library
        .export_entries(
            vec![edited, plain],
            options(ExportFormat::Png),
            gallery_types::Visibility::All,
        )
        .await
        .unwrap();
    ok(&lib
        .call("editor", "DELETE", &edits_path(edited), None)
        .await);
    ok(&lib
        .call("editor", "PUT", &edits_path(plain), Some(turn))
        .await);
    let chunks: Vec<bytes::Bytes> = library.export_stream(entries).try_collect().await.unwrap();
    let e = zip_entries(&chunks.concat());
    assert_eq!(e[0].0, "edited.png");
    assert_eq!(
        png_dims(&e[0].1),
        (64, 96),
        "rendered with the edits selected"
    );
    assert_eq!(e[1].0, "plain.png");
    assert_eq!(
        png_dims(&e[1].1),
        (96, 64),
        "rendered without the later edits"
    );

    // Removing the item from the library while the archive streams does not change
    // its entry: the render uses the files resolved when the export was prepared.
    let gone = jpeg_item(&lib, "2024/removed.jpg", 63).await;
    let entries = library
        .export_entries(
            vec![gone],
            options(ExportFormat::Png),
            gallery_types::Visibility::All,
        )
        .await
        .unwrap();
    ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/remove",
            Some(json!({"media": [gone.0], "delete_files": false})),
        )
        .await);
    assert!(
        !lib.get("viewer", &format!("/api/v1/media/{gone}"))
            .await
            .status
            .is_success()
    );
    let chunks: Vec<bytes::Bytes> = library.export_stream(entries).try_collect().await.unwrap();
    let e = zip_entries(&chunks.concat());
    assert_eq!(e[0].0, "removed.png");
    assert_eq!(png_dims(&e[0].1), (96, 64));

    // A render that fails mid-stream ends the stream with an error after the entries
    // before it (the client sees a truncated download).
    let bad = lib
        .add("2024/bad.jpg", b"not a jpeg at all", |mut f| {
            f.size = 17;
            f.sha256 = Some(gallery_types::Sha256Digest([60; 32]));
            f
        })
        .await;
    let entries = library
        .export_entries(
            vec![ids[0], bad, ids[1]],
            options(ExportFormat::Png),
            gallery_types::Visibility::All,
        )
        .await
        .unwrap();
    let mut s = Box::pin(library.export_stream(entries));
    let mut sent = Vec::new();
    let err = loop {
        match s.next().await {
            Some(Ok(b)) => sent.extend_from_slice(&b),
            Some(Err(e)) => break e,
            None => panic!("the stream ended without an error"),
        }
    };
    assert!(s.next().await.is_none());
    assert!(!err.to_string().is_empty());
    assert!(sent.starts_with(b"PK\x03\x04"));
    assert!(
        sent.windows(4).any(|w| w == b"\x89PNG"),
        "the first entry was sent"
    );
    assert!(
        !sent.windows(4).any(|w| w == b"PK\x01\x02"),
        "no central directory"
    );
}
