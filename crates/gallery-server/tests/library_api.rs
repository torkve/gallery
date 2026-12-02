//! In-process API tests of the library routes (phase 3a): media queries and
//! mutations, file serving (Range, validators, beneath-root resolution), derivatives,
//! export, duplicates, events, tags, saved searches, import rolls and the changes
//! feed. Each route is exercised for success, a validation error and authorisation
//! by role, using the dev stub principal header.

use std::path::PathBuf;

use axum::body::Body;
use axum::http::StatusCode;
use serde_json::{Value, json};

use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::{MediaFixture, insert_roll};
use gallery_server::testing::{TEST_NOW, TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::example::Example;
use gallery_types::{Edits, MediaFormat, MediaId, MediaKind, RootId, Sha256Digest};

const PRINCIPAL: &str = "x-gallery-dev-principal";

struct Lib {
    app: TestApp,
    root: PathBuf,
    root_id: RootId,
}

fn sha(n: u8) -> Sha256Digest {
    Sha256Digest([n; 32])
}

impl Lib {
    async fn new() -> Lib {
        let app = TestApp::new();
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

    /// Writes `content` at `rel` below the root and inserts a media row for it.
    async fn add(
        &self,
        rel: &str,
        content: &[u8],
        adjust: impl FnOnce(MediaFixture) -> MediaFixture,
    ) -> MediaId {
        let path = self.root.join(rel);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(&path, content).unwrap();
        self.insert(adjust(MediaFixture::new(self.root_id, rel)))
            .await
    }

    async fn insert(&self, f: MediaFixture) -> MediaId {
        self.app
            .state()
            .db()
            .write(move |tx| f.insert(tx, TEST_NOW))
            .await
            .unwrap()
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

    async fn get_with(&self, path: &str, headers: &[(&str, &str)]) -> TestResponse {
        let mut b = browser_request("GET", path).header(PRINCIPAL, "viewer");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        self.app.send(b.body(Body::empty()).unwrap()).await
    }

    /// Asserts the role rule of a route: `min` is the weakest role allowed. Lower
    /// roles get 403, anonymous callers 401. Sends `body` each time (refused requests
    /// change nothing).
    async fn check_roles(&self, method: &str, path: &str, body: Option<Value>, min: &str) {
        let r = self.call("anonymous", method, path, body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} anonymous"
        );
        let lower: &[&str] = match min {
            "viewer" => &[],
            "editor" => &["viewer"],
            "admin" => &["viewer", "editor"],
            other => panic!("unknown role {other}"),
        };
        for who in lower {
            let r = self.call(who, method, path, body.clone()).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path} as {who}");
            assert_eq!(r.error_code(), ErrorCode::Forbidden);
        }
    }
}

#[track_caller]
fn expect_error(r: &TestResponse, status: StatusCode, code: ErrorCode) {
    assert_eq!(r.status, status, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.error_code(), code);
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

fn ids(page: &Value) -> Vec<i64> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect()
}

fn changes_since(page: &Value, entity: &str, id: i64) -> Vec<String> {
    page["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["entity"] == entity && c["id"] == id)
        .map(|c| c["op"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn media_listing_filters_pages_and_buckets() {
    let lib = Lib::new().await;
    let a = lib
        .add("2024/05/17/IMG_1.JPG", b"a", |f| {
            MediaFixture {
                title: Some("Дача на Неве".into()),
                ..f
            }
            .taken("2024-05-17T10:00:00")
        })
        .await;
    let b = lib
        .add("2024/05/18/IMG_2.JPG", b"b", |f| {
            MediaFixture { flagged: true, ..f }.taken("2024-05-18T10:00:00")
        })
        .await;
    let c = lib
        .add("undated.png", b"c", |f| MediaFixture {
            hidden: true,
            format: MediaFormat::Png,
            ..f
        })
        .await;

    let all = ok(&lib.get("viewer", "/api/v1/media").await);
    assert_eq!(ids(&all), [b.0, a.0]);
    assert!(all["next"].is_null());
    // Hidden items exist only for administrators.
    let r = lib.get("viewer", "/api/v1/media?hidden=true").await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
    assert_eq!(r.json::<Value>()["error"]["details"]["field"], "hidden");
    let with_hidden = ok(&lib.get("admin", "/api/v1/media?hidden=true").await);
    assert_eq!(
        ids(&with_hidden),
        [b.0, a.0, c.0],
        "undated items come last"
    );
    // Unicode-aware, case-insensitive free text.
    let q = ok(&lib
        .get("viewer", "/api/v1/media?q=%D0%94%D0%90%D0%A7%D0%90")
        .await);
    assert_eq!(ids(&q), [a.0]);
    let q = ok(&lib
        .get("viewer", "/api/v1/media?q=%D0%BD%D0%B5%D0%B2%D0%B5")
        .await);
    assert_eq!(ids(&q), [a.0]);
    let flagged = ok(&lib.get("viewer", "/api/v1/media?flagged=true").await);
    assert_eq!(ids(&flagged), [b.0]);
    let asc = ok(&lib
        .get("viewer", "/api/v1/media?sort=taken&order=asc")
        .await);
    assert_eq!(ids(&asc), [a.0, b.0]);

    // Keyset pages.
    let p1 = ok(&lib.get("viewer", "/api/v1/media?limit=1").await);
    assert_eq!(ids(&p1), [b.0]);
    let cursor = p1["next"].as_str().unwrap().to_owned();
    let p2 = ok(&lib
        .get("viewer", &format!("/api/v1/media?limit=1&cursor={cursor}"))
        .await);
    assert_eq!(ids(&p2), [a.0]);
    assert!(p2["next"].is_null());
    // A cursor of another sort order is refused.
    let r = lib
        .get(
            "viewer",
            &format!("/api/v1/media?limit=1&order=asc&cursor={cursor}"),
        )
        .await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);
    let r = lib.get("viewer", "/api/v1/media?cursor=garbage").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);

    // Validation.
    let r = lib
        .get(
            "viewer",
            "/api/v1/media?from=2024-05-18T00:00:00Z&to=2024-05-17T00:00:00Z",
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let long = "x".repeat(300);
    let r = lib.get("viewer", &format!("/api/v1/media?q={long}")).await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib.get("viewer", "/api/v1/media?rating_min=9").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    let r = lib.get("viewer", "/api/v1/media?search=999").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    lib.check_roles("GET", "/api/v1/media", None, "viewer")
        .await;

    // Buckets.
    let r = lib
        .get("editor", "/api/v1/media/buckets?by=day&hidden=true")
        .await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
    let days = ok(&lib
        .get("admin", "/api/v1/media/buckets?by=day&hidden=true")
        .await);
    assert_eq!(
        days,
        json!({"by": "day", "buckets": [
            {"key": "2024-05-18", "count": 1},
            {"key": "2024-05-17", "count": 1},
            {"key": null, "count": 1}
        ]})
    );
    let months = ok(&lib.get("viewer", "/api/v1/media/buckets").await);
    assert_eq!(months["buckets"], json!([{"key": "2024-05", "count": 2}]));
    let r = lib.get("viewer", "/api/v1/media/buckets?by=year").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    lib.check_roles("GET", "/api/v1/media/buckets", None, "viewer")
        .await;

    // Folders: the tree with direct and subtree counts, and browsing one directory.
    let root = lib.root_id.0;
    let tree = ok(&lib.get("viewer", "/api/v1/media/folders").await);
    assert_eq!(
        tree,
        json!({"folders": [
            {"root": root, "path": "", "count": 0, "total": 2},
            {"root": root, "path": "2024", "count": 0, "total": 2},
            {"root": root, "path": "2024/05", "count": 0, "total": 2},
            {"root": root, "path": "2024/05/17", "count": 1, "total": 1},
            {"root": root, "path": "2024/05/18", "count": 1, "total": 1}
        ]})
    );
    let r = lib.get("viewer", "/api/v1/media/folders?hidden=only").await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
    let tree = ok(&lib.get("admin", "/api/v1/media/folders?hidden=only").await);
    assert_eq!(
        tree["folders"],
        json!([{"root": root, "path": "", "count": 1, "total": 1}])
    );
    let day = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/media?folder_root={root}&folder=2024%2F05%2F17"),
        )
        .await);
    assert_eq!(ids(&day), [a.0]);
    let month = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/media?folder_root={root}&folder=2024/05&subfolders=true"),
        )
        .await);
    assert_eq!(ids(&month), [b.0, a.0]);
    let direct = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/media?folder_root={root}&folder=2024/05"),
        )
        .await);
    assert_eq!(ids(&direct), Vec::<i64>::new());
    for bad in [
        "/api/v1/media?folder=2024".to_owned(),
        format!("/api/v1/media?folder_root={root}&folder=2024/"),
        "/api/v1/media/folders?folder=2024".to_owned(),
    ] {
        let r = lib.get("viewer", &bad).await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
    let r = lib.get("viewer", "/api/v1/media?folder_root=0").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    lib.check_roles("GET", "/api/v1/media/folders", None, "viewer")
        .await;

    // Detail.
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert_eq!(d["title"], "Дача на Неве");
    assert_eq!(d["files"][0]["role"], "master");
    assert_eq!(d["files"][0]["rel_path"], "2024/05/17/IMG_1.JPG");
    let r = lib.get("viewer", "/api/v1/media/999").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let r = lib.get("viewer", "/api/v1/media/abc").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    lib.check_roles("GET", &format!("/api/v1/media/{}", a.0), None, "viewer")
        .await;
}

#[tokio::test]
async fn patch_media_updates_and_feeds_changes() {
    let lib = Lib::new().await;
    let a = lib
        .add("a.jpg", b"a", |f| f.taken("2024-05-17T10:00:00"))
        .await;
    let path = format!("/api/v1/media/{}", a.0);
    let body = json!({
        "title": "  Белые ночи ",
        "comment": "С крыши",
        "rating": 4,
        "flagged": true,
        "taken_at": {"local": "2024-05-17T12:30:00", "offset_min": 180},
        "location": {"lat": 59.94, "lon": 30.31}
    });
    lib.check_roles("PATCH", &path, Some(body.clone()), "editor")
        .await;
    let d = ok(&lib.call("editor", "PATCH", &path, Some(body)).await);
    assert_eq!(d["title"], "Белые ночи");
    assert_eq!(d["comment"], "С крыши");
    assert_eq!(d["rating"], 4);
    assert_eq!(d["flagged"], true);
    assert_eq!(d["taken_at"]["utc"], "2024-05-17T09:30:00Z");
    assert_eq!(d["taken_at"]["offset_min"], 180);
    assert_eq!(d["location"]["lat"], 59.94);

    // Without an offset the library zone (Europe/Moscow in tests) gives the instant.
    let d = ok(&lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"taken_at": {"local": "2024-05-17T12:00:00"}, "location": null, "title": null})),
        )
        .await);
    assert_eq!(d["taken_at"]["utc"], "2024-05-17T09:00:00Z");
    assert!(d["taken_at"].get("offset_min").is_none());
    assert!(d["location"].is_null());
    assert!(d["title"].is_null());

    let r = lib
        .call("editor", "PATCH", &path, Some(json!({"rating": 9})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"developer": "camera"})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"title": "a\u{0007}b"})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .call(
            "editor",
            "PATCH",
            "/api/v1/media/999",
            Some(json!({"rating": 1})),
        )
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    let feed = ok(&lib.get("viewer", "/api/v1/changes?since=0").await);
    let ops = changes_since(&feed, "media", a.0);
    assert_eq!(ops, ["insert", "update", "update"], "{feed}");
    lib.check_roles("GET", "/api/v1/changes?since=0", None, "viewer")
        .await;
}

#[tokio::test]
async fn bulk_operations_are_chunked_and_validated() {
    let lib = Lib::new().await;
    let a = lib
        .add("a.jpg", b"a", |f| f.taken("2024-05-17T10:00:00"))
        .await;
    let b = lib.add("b.jpg", b"b", |f| f).await;
    let body = json!({"media": [a.0, b.0, 999], "op": "set_rating", "args": {"rating": 3}});
    lib.check_roles("POST", "/api/v1/media/bulk", Some(body.clone()), "editor")
        .await;
    let r = ok(&lib
        .call("editor", "POST", "/api/v1/media/bulk", Some(body))
        .await);
    assert_eq!(r["affected"], 2);
    assert_eq!(r["skipped"], json!([999]));

    // Shifting skips items without a capture time.
    let r = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": [a.0, b.0], "op": "shift_taken_at", "args": {"seconds": 3600}})),
        )
        .await);
    assert_eq!(r["affected"], 1);
    assert_eq!(r["skipped"], json!([b.0]));
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert_eq!(d["taken_at"]["local"], "2024-05-17T11:00:00");

    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": [a.0], "op": "add_tags", "args": {"tags": [77]}})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let many: Vec<i64> = (1..=10_001).collect();
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": many, "op": "set_flagged", "args": {"flagged": true}})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": [a.0], "op": "explode"})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Pasting colour adjustments: videos are skipped, out-of-range values refused.
    let v = lib
        .add("v.mp4", b"v", |f| MediaFixture {
            kind: MediaKind::Video,
            format: MediaFormat::Mp4,
            ..f
        })
        .await;
    let paste = |adj: Value| json!({"media": [a.0, b.0, v.0], "op": "set_adjustments", "args": {"adjustments": adj}});
    let r = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(paste(json!({"exposure": 2.0}))),
        )
        .await);
    assert_eq!(r["affected"], 2);
    assert_eq!(r["skipped"], json!([v.0]));
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert_eq!(d["edits"]["adjustments"]["exposure"], 2.0);
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(paste(json!({"exposure": 99.0}))),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(paste(Value::Null)),
        )
        .await);
    assert_eq!(r["affected"], 2);
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert!(d["edits"].is_null(), "{d}");
}

#[tokio::test]
async fn edits_are_versioned() {
    let lib = Lib::new().await;
    let a = lib.add("a.jpg", b"a", |f| f).await;
    let path = format!("/api/v1/media/{}/edits", a.0);
    let edits = serde_json::to_value(Edits::example()).unwrap();
    let body = json!({"edits": edits, "expected_rev": 0});
    lib.check_roles("PUT", &path, Some(body.clone()), "editor")
        .await;
    let r = ok(&lib.call("editor", "PUT", &path, Some(body.clone())).await);
    assert_eq!(r["edits_rev"], 1);
    assert_eq!(r["edits"], edits);
    // Stale revision.
    let r = lib.call("editor", "PUT", &path, Some(body)).await;
    expect_error(&r, StatusCode::PRECONDITION_FAILED, ErrorCode::EditConflict);
    let mut bad = edits.clone();
    bad["straighten_deg"] = json!(90.0);
    let r = lib
        .call("editor", "PUT", &path, Some(json!({"edits": bad})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    lib.check_roles("DELETE", &path, None, "editor").await;
    let r = ok(&lib.call("editor", "DELETE", &path, None).await);
    assert!(r["edits"].is_null());
    assert_eq!(r["edits_rev"], 2);
    let r = lib
        .call("editor", "DELETE", "/api/v1/media/999/edits", None)
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
}

#[tokio::test]
async fn trash_restore_remove_and_purge() {
    let lib = Lib::new().await;
    let trash_dir = lib.app.state().config().paths.trash_dir.clone();
    let a = lib
        .add("2024/a.jpg", b"a", |f| MediaFixture {
            sha256: Some(sha(1)),
            ..f
        })
        .await;
    let b = lib
        .add("2024/b.jpg", b"b", |f| MediaFixture {
            sha256: Some(sha(2)),
            ..f
        })
        .await;
    let c = lib
        .add("2024/c.jpg", b"c", |f| MediaFixture {
            sha256: Some(sha(3)),
            ..f
        })
        .await;

    let sel = json!({"media": [a.0, 999]});
    lib.check_roles("POST", "/api/v1/media/trash", Some(sel.clone()), "editor")
        .await;
    let r = ok(&lib
        .call("editor", "POST", "/api/v1/media/trash", Some(sel))
        .await);
    assert_eq!(r["affected"], 1);
    assert_eq!(r["skipped"], json!([999]));
    assert_eq!(
        ids(&ok(&lib.get("viewer", "/api/v1/media?trash=true").await)),
        [a.0]
    );
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/trash",
            Some(json!({"media": "x"})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let sel = json!({"media": [a.0]});
    lib.check_roles("POST", "/api/v1/media/restore", Some(sel.clone()), "editor")
        .await;
    let r = ok(&lib
        .call("editor", "POST", "/api/v1/media/restore", Some(sel))
        .await);
    assert_eq!(r["affected"], 1);
    assert!(ids(&ok(&lib.get("viewer", "/api/v1/media?trash=true").await)).is_empty());

    // Remove keeping the file, then remove moving the file to the trash directory.
    let body = json!({"media": [a.0], "delete_files": false});
    lib.check_roles("POST", "/api/v1/media/remove", Some(body.clone()), "editor")
        .await;
    let r = ok(&lib
        .call("editor", "POST", "/api/v1/media/remove", Some(body))
        .await);
    assert_eq!(r["affected"], 1);
    assert!(lib.root.join("2024/a.jpg").exists());
    let r = ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/remove",
            Some(json!({"media": [b.0], "delete_files": true})),
        )
        .await);
    assert_eq!(r["affected"], 1);
    assert!(!lib.root.join("2024/b.jpg").exists());
    assert_eq!(std::fs::read(trash_dir.join("2024/b.jpg")).unwrap(), b"b");
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/remove",
            Some(json!({"media": [c.0]})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let ignored: i64 = lib
        .app
        .state()
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT count(*) FROM ignored_hashes WHERE reason = 'removed'",
                [],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(ignored, 2);

    // Purge: admin only, trashed items only.
    let sel = json!({"media": [c.0]});
    lib.check_roles("POST", "/api/v1/media/purge", Some(sel.clone()), "admin")
        .await;
    let r = ok(&lib
        .call("admin", "POST", "/api/v1/media/purge", Some(sel.clone()))
        .await);
    assert_eq!(r["affected"], 0);
    assert_eq!(r["skipped"], json!([c.0]));
    ok(&lib
        .call("editor", "POST", "/api/v1/media/trash", Some(sel.clone()))
        .await);
    let r = ok(&lib
        .call("admin", "POST", "/api/v1/media/purge", Some(sel))
        .await);
    assert_eq!(r["affected"], 1);
    assert!(!lib.root.join("2024/c.jpg").exists());
    let r = lib.get("viewer", &format!("/api/v1/media/{}", c.0)).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    // Removals and purges are audited.
    let audit = ok(&lib.get("admin", "/api/v1/admin/audit?limit=100").await);
    let actions: Vec<&str> = audit["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["action"].as_str())
        .filter(|a| a.starts_with("media_"))
        .collect();
    let removed = actions.iter().filter(|a| **a == "media_removed").count();
    let purged = actions.iter().filter(|a| **a == "media_purged").count();
    assert_eq!((removed, purged), (2, 2), "{audit}");
    // So are trash moves (docs/SECURITY.md "Audit log").
    assert!(actions.contains(&"media_trashed"), "{audit}");

    let feed = ok(&lib.get("viewer", "/api/v1/changes?since=0").await);
    assert_eq!(
        changes_since(&feed, "media", c.0)
            .last()
            .map(String::as_str),
        Some("delete")
    );
}

#[tokio::test]
async fn originals_and_downloads_support_ranges_and_validators() {
    let lib = Lib::new().await;
    let content: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
    let a = lib
        .add("2024/05/Лето 1.jpg", &content, |f| MediaFixture {
            sha256: Some(sha(7)),
            ..f
        })
        .await;
    let path = format!("/api/v1/media/{}/original", a.0);
    lib.check_roles("GET", &path, None, "viewer").await;

    let r = lib.get_with(&path, &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.as_ref(), content.as_slice());
    assert_eq!(r.header("content-type"), Some("image/jpeg"));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert_eq!(r.header("content-length"), Some("1000"));
    assert!(r.header("cache-control").unwrap().starts_with("private"));
    assert_eq!(
        r.header("content-disposition"),
        Some("inline; filename=\"____ 1.jpg\"; filename*=UTF-8''%D0%9B%D0%B5%D1%82%D0%BE%201.jpg")
    );
    let etag = r.header("etag").unwrap().to_owned();
    assert_eq!(etag, format!("\"sha256-{}\"", sha(7)));

    let r = lib.get_with(&path, &[("range", "bytes=10-19")]).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.body.as_ref(), &content[10..20]);
    assert_eq!(r.header("content-range"), Some("bytes 10-19/1000"));
    assert_eq!(r.header("content-length"), Some("10"));
    let r = lib.get_with(&path, &[("range", "bytes=-5")]).await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.body.as_ref(), &content[995..]);
    let r = lib.get_with(&path, &[("range", "bytes=990-")]).await;
    assert_eq!(r.body.as_ref(), &content[990..]);
    let r = lib.get_with(&path, &[("range", "bytes=5000-")]).await;
    expect_error(
        &r,
        StatusCode::RANGE_NOT_SATISFIABLE,
        ErrorCode::RangeNotSatisfiable,
    );
    assert_eq!(r.header("content-range"), Some("bytes */1000"));
    // A stale If-Range sends the whole file; a matching one honours the range.
    let r = lib
        .get_with(&path, &[("range", "bytes=0-1"), ("if-range", "\"other\"")])
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.len(), 1000);
    let r = lib
        .get_with(&path, &[("range", "bytes=0-1"), ("if-range", &etag)])
        .await;
    assert_eq!(r.status, StatusCode::PARTIAL_CONTENT);
    let r = lib.get_with(&path, &[("if-none-match", &etag)]).await;
    assert_eq!(r.status, StatusCode::NOT_MODIFIED);
    assert!(r.body.is_empty());

    // Download: attachment; `current` of an unedited item is the master.
    let dl = format!("/api/v1/media/{}/download", a.0);
    lib.check_roles("GET", &dl, None, "viewer").await;
    let r = lib.get_with(&dl, &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(
        r.header("content-disposition")
            .unwrap()
            .starts_with("attachment;")
    );
    let r = lib.get_with(&format!("{dl}?variant=current"), &[]).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body.as_ref(), content.as_slice());
    let r = lib.get_with(&format!("{dl}?variant=bogus"), &[]).await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    // An edited item's `current` rendition needs the derivative producer.
    ok(&lib
        .call(
            "editor",
            "PUT",
            &format!("/api/v1/media/{}/edits", a.0),
            Some(json!({"edits": Edits::example()})),
        )
        .await);
    let r = lib.get_with(&format!("{dl}?variant=current"), &[]).await;
    expect_error(
        &r,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::DerivativeUnavailable,
    );

    // Missing file: offline. Unknown id: not found.
    std::fs::remove_file(lib.root.join("2024/05/Лето 1.jpg")).unwrap();
    let r = lib.get_with(&path, &[]).await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::MediaOffline);
    let r = lib.get_with("/api/v1/media/999/original", &[]).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    // The "missing files" view lists what reconcile marked offline.
    let b = lib.add("2024/05/Лето 2.jpg", b"b", |f| f).await;
    lib.app
        .state()
        .db()
        .write(move |tx| {
            tx.execute("UPDATE media SET offline = 1 WHERE id = ?1", [a.0])
                .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let missing = ok(&lib.get("viewer", "/api/v1/media?offline=true").await);
    assert_eq!(ids(&missing), [a.0]);
    let present = ok(&lib.get("viewer", "/api/v1/media?offline=false").await);
    assert_eq!(ids(&present), [b.0]);
}

#[tokio::test]
async fn file_access_stays_beneath_the_root() {
    let lib = Lib::new().await;
    let outside = lib.root.parent().unwrap().join("secret.jpg");
    std::fs::write(&outside, b"TOP SECRET").unwrap();
    // A stored path climbing out of the root.
    let climb = lib
        .insert(MediaFixture::new(lib.root_id, "../secret.jpg"))
        .await;
    // A symlink inside the root pointing outside of it.
    std::os::unix::fs::symlink(&outside, lib.root.join("link.jpg")).unwrap();
    let link = lib.insert(MediaFixture::new(lib.root_id, "link.jpg")).await;
    // A symlinked directory inside the root pointing outside of it.
    std::fs::create_dir_all(lib.root.parent().unwrap().join("elsewhere")).unwrap();
    std::fs::write(
        lib.root.parent().unwrap().join("elsewhere/x.jpg"),
        b"TOP SECRET",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        lib.root.parent().unwrap().join("elsewhere"),
        lib.root.join("dir"),
    )
    .unwrap();
    let via_dir = lib
        .insert(MediaFixture::new(lib.root_id, "dir/x.jpg"))
        .await;
    for id in [climb, link, via_dir] {
        for route in ["original", "download"] {
            let r = lib
                .get_with(&format!("/api/v1/media/{}/{route}", id.0), &[])
                .await;
            assert!(!r.status.is_success(), "{route} of {id}: {}", r.status);
            assert!(
                !String::from_utf8_lossy(&r.body).contains("TOP SECRET"),
                "{route} of {id} leaked the file"
            );
        }
        // Exports open members through the same `LibraryFiles::open`; a refused open
        // aborts the stream (covered by gallery-library's export tests).
    }
    // Nothing was moved out of place by a removal through such a row either.
    ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/remove",
            Some(json!({"media": [climb.0, link.0], "delete_files": true})),
        )
        .await);
    assert_eq!(std::fs::read(&outside).unwrap(), b"TOP SECRET");
}

#[tokio::test]
async fn derivatives_are_unavailable_until_the_media_package_lands() {
    let lib = Lib::new().await;
    let photo = lib.add("a.jpg", b"a", |f| f).await;
    let video = lib
        .add("v.mp4", b"v", |f| MediaFixture {
            kind: MediaKind::Video,
            format: MediaFormat::Mp4,
            ..f
        })
        .await;
    for path in [
        format!("/api/v1/media/{}/thumb/256", photo.0),
        format!("/api/v1/media/{}/thumb/512?v=0", photo.0),
        format!("/api/v1/media/{}/preview", photo.0),
        format!("/api/v1/media/{}/stream", video.0),
    ] {
        lib.check_roles("GET", &path, None, "viewer").await;
        let r = lib.get_with(&path, &[("accept", "image/webp")]).await;
        expect_error(
            &r,
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::DerivativeUnavailable,
        );
        assert_eq!(r.header("retry-after"), Some("60"), "{path}");
    }
    let r = lib
        .get_with(&format!("/api/v1/media/{}/thumb/100", photo.0), &[])
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .get_with(&format!("/api/v1/media/{}/stream", photo.0), &[])
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib.get_with("/api/v1/media/999/preview", &[]).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
}

#[tokio::test]
async fn export_streams_a_zip() {
    let lib = Lib::new().await;
    let a = lib
        .add("a/IMG.JPG", b"first file", |f| {
            f.taken("2024-05-17T10:00:00")
        })
        .await;
    let b = lib.add("b/IMG.JPG", b"second file", |f| f).await;
    let body = json!({"media": [a.0, b.0], "options": {"variant": "original"}});
    lib.check_roles("POST", "/api/v1/export", Some(body.clone()), "viewer")
        .await;
    let r = lib
        .call("viewer", "POST", "/api/v1/export", Some(body))
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.header("content-type"), Some("application/zip"));
    assert!(
        r.header("content-disposition")
            .unwrap()
            .starts_with("attachment;")
    );
    assert!(r.body.starts_with(b"PK\x03\x04"));
    let text = String::from_utf8_lossy(&r.body);
    assert!(text.contains("first file") && text.contains("second file"));
    // Same file name twice: the second entry is renamed.
    assert!(text.contains("IMG (2).JPG"));

    for bad in [
        json!({"media": [], "options": {}}),
        json!({"media": [a.0], "options": {"variant": "current", "quality": 0}}),
        json!({"media": [a.0], "options": {"variant": "current", "max_width": 0}}),
        json!({"media": [a.0], "options": {"variant": "current", "max_height": 65536}}),
        json!({"media": [a.0], "options": {"variant": "current", "max_dimension": 0}}),
        json!({"media": [a.0], "options": {"variant": "current", "format": "gif"}}),
        json!({"media": [999], "options": {}}),
    ] {
        let r = lib
            .call("viewer", "POST", "/api/v1/export", Some(bad))
            .await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
}

#[tokio::test]
async fn duplicate_and_duplicate_groups() {
    let lib = Lib::new().await;
    let a = lib
        .add("2024/IMG.JPG", b"same", |f| MediaFixture {
            sha256: Some(sha(9)),
            title: Some("Оригинал".into()),
            ..f
        })
        .await;
    let path = format!("/api/v1/media/{}/duplicate", a.0);
    lib.check_roles("POST", &path, None, "editor").await;
    let r = lib.call("editor", "POST", &path, None).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let d: Value = r.json();
    assert_ne!(d["id"], a.0);
    assert_eq!(d["title"], "Оригинал");
    assert_eq!(d["files"][0]["rel_path"], "2024/IMG_1.JPG");
    assert_eq!(
        std::fs::read(lib.root.join("2024/IMG_1.JPG")).unwrap(),
        b"same"
    );
    let r = lib
        .call("editor", "POST", "/api/v1/media/999/duplicate", None)
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    // Legacy rows without SHA-256 group by MD5.
    let md5 = Some([5u8; 16]);
    lib.add("x.jpg", b"x", |f| MediaFixture { md5, ..f }).await;
    lib.add("y.jpg", b"x", |f| MediaFixture { md5, ..f }).await;
    lib.check_roles("GET", "/api/v1/duplicates", None, "viewer")
        .await;
    let groups = ok(&lib.get("viewer", "/api/v1/duplicates").await);
    let items = groups["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "{groups}");
    assert_eq!(items[0]["hash"], sha(9).to_string());
    assert_eq!(items[0]["media"].as_array().unwrap().len(), 2);
    assert_eq!(items[1]["hash"], "05".repeat(16));
    let page = ok(&lib.get("viewer", "/api/v1/duplicates?limit=1").await);
    let cursor = page["next"].as_str().unwrap().to_owned();
    let page = ok(&lib
        .get(
            "viewer",
            &format!("/api/v1/duplicates?limit=1&cursor={cursor}"),
        )
        .await);
    assert_eq!(page["items"][0]["hash"], "05".repeat(16));
    let r = lib.get("viewer", "/api/v1/duplicates?cursor=nope").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);
}

#[tokio::test]
async fn events_routes() {
    let lib = Lib::new().await;
    let a = lib
        .add("a.jpg", b"a", |f| f.taken("2024-05-17T10:00:00"))
        .await;
    let b = lib
        .add("b.jpg", b"b", |f| f.taken("2024-05-17T11:00:00"))
        .await;
    let c = lib
        .add("c.jpg", b"c", |f| f.taken("2024-06-01T11:00:00"))
        .await;

    let body = json!({"name": "Белые ночи", "media": [a.0, b.0]});
    lib.check_roles("POST", "/api/v1/events", Some(body.clone()), "editor")
        .await;
    let r = lib
        .call("editor", "POST", "/api/v1/events", Some(body))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let e1: Value = r.json();
    assert_eq!(e1["media_count"], 2);
    assert_eq!(e1["auto"], false);
    let e1_id = e1["id"].as_i64().unwrap();
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/events",
            Some(json!({"media": [999]})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let e2: Value = lib
        .call(
            "editor",
            "POST",
            "/api/v1/events",
            Some(json!({"name": "Июнь", "media": [c.0]})),
        )
        .await
        .json();
    let e2_id = e2["id"].as_i64().unwrap();

    lib.check_roles("GET", "/api/v1/events", None, "viewer")
        .await;
    let list = ok(&lib.get("viewer", "/api/v1/events").await);
    assert_eq!(ids(&list), [e2_id, e1_id], "newest first");
    let asc = ok(&lib.get("viewer", "/api/v1/events?order=asc").await);
    assert_eq!(ids(&asc), [e1_id, e2_id], "oldest first");
    let r = lib.get("viewer", "/api/v1/events?order=sideways").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    let found = ok(&lib
        .get("viewer", "/api/v1/events?q=%D0%91%D0%95%D0%9B%D0%AB%D0%95")
        .await);
    assert_eq!(ids(&found), [e1_id]);
    let page = ok(&lib.get("viewer", "/api/v1/events?limit=1").await);
    let cursor = page["next"].as_str().unwrap().to_owned();
    let page = ok(&lib
        .get("viewer", &format!("/api/v1/events?limit=1&cursor={cursor}"))
        .await);
    assert_eq!(ids(&page), [e1_id]);
    let r = lib.get("viewer", "/api/v1/events?cursor=bad").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);

    let path = format!("/api/v1/events/{e1_id}");
    lib.check_roles("GET", &path, None, "viewer").await;
    let e = ok(&lib.get("viewer", &path).await);
    assert_eq!(e["name"], "Белые ночи");
    let r = lib.get("viewer", "/api/v1/events/999").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    let patch = json!({"name": "Ночи", "comment": "Питер"});
    lib.check_roles("PATCH", &path, Some(patch.clone()), "editor")
        .await;
    let e = ok(&lib.call("editor", "PATCH", &path, Some(patch)).await);
    assert_eq!(
        (e["name"].as_str(), e["comment"].as_str()),
        (Some("Ночи"), Some("Питер"))
    );
    let r = lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"name": "x".repeat(600)})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let primary = format!("{path}/primary");
    let body = json!({"media_id": b.0});
    lib.check_roles("POST", &primary, Some(body.clone()), "editor")
        .await;
    let e = ok(&lib.call("editor", "POST", &primary, Some(body)).await);
    assert_eq!(e["primary_media_id"], b.0);
    let r = lib
        .call("editor", "POST", &primary, Some(json!({"media_id": c.0})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let split = format!("{path}/split");
    let body = json!({"media": [b.0], "name": "Отдельно"});
    lib.check_roles("POST", &split, Some(body.clone()), "editor")
        .await;
    let r = lib.call("editor", "POST", &split, Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let e3: Value = r.json();
    let e3_id = e3["id"].as_i64().unwrap();
    assert_eq!(e3["media_count"], 1);
    let e = ok(&lib.get("viewer", &path).await);
    assert_eq!(e["media_count"], 1);
    assert!(
        e["primary_media_id"].as_i64() == Some(a.0),
        "primary left with its media"
    );
    let r = lib
        .call("editor", "POST", &split, Some(json!({"media": [c.0]})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let body = json!({"events": [e3_id], "into": e1_id});
    lib.check_roles("POST", "/api/v1/events/merge", Some(body.clone()), "editor")
        .await;
    let e = ok(&lib
        .call("editor", "POST", "/api/v1/events/merge", Some(body))
        .await);
    assert_eq!(e["media_count"], 2);
    let r = lib.get("viewer", &format!("/api/v1/events/{e3_id}")).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/events/merge",
            Some(json!({"events": [999], "into": e1_id})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Moving the last member out deletes the emptied event.
    ok(&lib
        .call(
            "editor",
            "POST",
            "/api/v1/media/bulk",
            Some(json!({"media": [c.0], "op": "set_event", "args": {"event": e1_id}})),
        )
        .await);
    let r = lib.get("viewer", &format!("/api/v1/events/{e2_id}")).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    lib.check_roles("DELETE", &path, None, "editor").await;
    let r = lib.call("editor", "DELETE", &path, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = lib.call("editor", "DELETE", &path, None).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert!(d["event"].is_null());
    let feed = ok(&lib.get("viewer", "/api/v1/changes?since=0").await);
    assert_eq!(
        changes_since(&feed, "event", e1_id)
            .last()
            .map(String::as_str),
        Some("delete")
    );
}

#[tokio::test]
async fn tags_routes() {
    let lib = Lib::new().await;
    let a = lib.add("a.jpg", b"a", |f| f).await;
    let b = lib.add("b.jpg", b"b", |f| f).await;

    let body = json!({"path": "Albums/Дача"});
    lib.check_roles("POST", "/api/v1/tags", Some(body.clone()), "editor")
        .await;
    let r = lib.call("editor", "POST", "/api/v1/tags", Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let dacha: Value = r.json();
    let dacha_id = dacha["id"].as_i64().unwrap();
    assert_eq!(dacha["path"], "Albums/Дача");
    // Same path, other case: the existing tag (200).
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags",
            Some(json!({"path": "albums/ДАЧА"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.json::<Value>()["id"], dacha_id);
    let albums_id = dacha["parent_id"].as_i64().unwrap();
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags",
            Some(json!({"name": "Лес", "parent_id": albums_id})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let forest_id = r.json::<Value>()["id"].as_i64().unwrap();
    for bad in [
        json!({"path": "a//b"}),
        json!({"name": "a/b"}),
        json!({"name": "x", "parent_id": 999}),
        json!({}),
    ] {
        let r = lib
            .call("editor", "POST", "/api/v1/tags", Some(bad.clone()))
            .await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }

    // Attach / detach.
    let attach = format!("/api/v1/tags/{dacha_id}/attach");
    let sel = json!({"media": [a.0, b.0, 999]});
    lib.check_roles("POST", &attach, Some(sel.clone()), "editor")
        .await;
    let r = ok(&lib.call("editor", "POST", &attach, Some(sel)).await);
    assert_eq!(
        (r["affected"].as_u64(), &r["skipped"]),
        (Some(2), &json!([999]))
    );
    ok(&lib
        .call(
            "editor",
            "POST",
            &format!("/api/v1/tags/{forest_id}/attach"),
            Some(json!({"media": [a.0]})),
        )
        .await);
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags/999/attach",
            Some(json!({"media": [a.0]})),
        )
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let detach = format!("/api/v1/tags/{dacha_id}/detach");
    lib.check_roles("POST", &detach, Some(json!({"media": [b.0]})), "editor")
        .await;
    let r = ok(&lib
        .call("editor", "POST", &detach, Some(json!({"media": [b.0]})))
        .await);
    assert_eq!(r["affected"], 1);
    let r = lib
        .call("editor", "POST", &detach, Some(json!({"media": 5})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Tree with own and inherited counts; `tag=` includes descendants.
    lib.check_roles("GET", "/api/v1/tags", None, "viewer").await;
    let tree = ok(&lib.get("viewer", "/api/v1/tags").await);
    let row = |id: i64| {
        tree["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(tree["items"][0]["id"], albums_id, "parents first");
    assert_eq!(
        (
            row(albums_id)["media_count"].as_u64(),
            row(albums_id)["total_count"].as_u64()
        ),
        (Some(0), Some(1))
    );
    assert_eq!(row(dacha_id)["media_count"], 1);
    let tagged = ok(&lib
        .get("viewer", &format!("/api/v1/media?tag={albums_id}"))
        .await);
    assert_eq!(ids(&tagged), [a.0]);

    // Rename, re-parent, cycle prevention, name clash.
    let path = format!("/api/v1/tags/{dacha_id}");
    let body = json!({"name": "Дача в Репино", "parent_id": null});
    lib.check_roles("PATCH", &path, Some(body.clone()), "editor")
        .await;
    let t = ok(&lib.call("editor", "PATCH", &path, Some(body)).await);
    assert_eq!(t["path"], "Дача в Репино");
    let r = lib
        .call(
            "editor",
            "PATCH",
            &format!("/api/v1/tags/{albums_id}"),
            Some(json!({"parent_id": albums_id})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    ok(&lib
        .call(
            "editor",
            "PATCH",
            &format!("/api/v1/tags/{albums_id}"),
            Some(json!({"parent_id": dacha_id})),
        )
        .await);
    let r = lib
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"parent_id": forest_id})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let other = lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags",
            Some(json!({"path": "Другое"})),
        )
        .await
        .json::<Value>()["id"]
        .as_i64()
        .unwrap();
    let r = lib
        .call(
            "editor",
            "PATCH",
            &format!("/api/v1/tags/{other}"),
            Some(json!({"name": "ДАЧА В РЕПИНО"})),
        )
        .await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::AlreadyExists);
    let r = lib
        .call(
            "editor",
            "PATCH",
            "/api/v1/tags/999",
            Some(json!({"name": "x"})),
        )
        .await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    // Merge `other` into the forest tag.
    ok(&lib
        .call(
            "editor",
            "POST",
            &format!("/api/v1/tags/{other}/attach"),
            Some(json!({"media": [b.0]})),
        )
        .await);
    let body = json!({"tags": [other], "into": forest_id});
    lib.check_roles("POST", "/api/v1/tags/merge", Some(body.clone()), "editor")
        .await;
    let t = ok(&lib
        .call("editor", "POST", "/api/v1/tags/merge", Some(body))
        .await);
    assert_eq!(t["media_count"], 2);
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/tags/merge",
            Some(json!({"tags": [999], "into": forest_id})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Deleting the root deletes the subtree and detaches its media.
    lib.check_roles("DELETE", &path, None, "editor").await;
    let r = lib.call("editor", "DELETE", &path, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let tree = ok(&lib.get("viewer", "/api/v1/tags").await);
    assert!(tree["items"].as_array().unwrap().is_empty(), "{tree}");
    let d = ok(&lib.get("viewer", &format!("/api/v1/media/{}", a.0)).await);
    assert!(d["tags"].as_array().unwrap().is_empty());
    let r = lib.call("editor", "DELETE", &path, None).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
}

#[tokio::test]
async fn saved_searches_routes() {
    let lib = Lib::new().await;
    let a = lib
        .add("a.jpg", b"a", |f| MediaFixture {
            rating: 4,
            title: Some("Ёлка".into()),
            ..f
        })
        .await;
    lib.add("b.jpg", b"b", |f| MediaFixture { rating: 1, ..f })
        .await;

    let body = json!({
        "name": "Лучшие",
        "query": {"op": "all", "of": [
            {"op": "rating", "cmp": "gte", "value": 3},
            {"op": "text", "field": "title", "mode": "starts_with", "value": "ёл"}
        ]}
    });
    lib.check_roles("POST", "/api/v1/searches", Some(body.clone()), "editor")
        .await;
    let r = lib
        .call("editor", "POST", "/api/v1/searches", Some(body.clone()))
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let s: Value = r.json();
    let id = s["id"].as_i64().unwrap();
    let r = lib
        .call("editor", "POST", "/api/v1/searches", Some(body))
        .await;
    expect_error(&r, StatusCode::CONFLICT, ErrorCode::AlreadyExists);
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/searches",
            Some(json!({"name": "x", "query": {"op": "taken", "cmp": "on"}})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = lib
        .call(
            "editor",
            "POST",
            "/api/v1/searches",
            Some(json!({"name": "x", "query": {"op": "nope"}})),
        )
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    // Evaluation is `GET /media?search=`.
    assert_eq!(
        ids(&ok(&lib
            .get("viewer", &format!("/api/v1/media?search={id}"))
            .await)),
        [a.0]
    );

    lib.check_roles("GET", "/api/v1/searches", None, "viewer")
        .await;
    let list = ok(&lib.get("viewer", "/api/v1/searches").await);
    assert_eq!(ids(&list), [id]);
    let path = format!("/api/v1/searches/{id}");
    lib.check_roles("GET", &path, None, "viewer").await;
    assert_eq!(ok(&lib.get("viewer", &path).await)["name"], "Лучшие");
    let r = lib.get("viewer", "/api/v1/searches/999").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);

    let patch = json!({"query": {"op": "rating", "cmp": "lte", "value": 1}});
    lib.check_roles("PATCH", &path, Some(patch.clone()), "editor")
        .await;
    let s = ok(&lib.call("editor", "PATCH", &path, Some(patch)).await);
    assert_eq!(s["name"], "Лучшие");
    assert_eq!(
        ids(&ok(&lib
            .get("viewer", &format!("/api/v1/media?search={id}"))
            .await))
        .len(),
        1
    );
    let r = lib
        .call("editor", "PATCH", &path, Some(json!({"name": "  "})))
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    lib.check_roles("DELETE", &path, None, "editor").await;
    let r = lib.call("editor", "DELETE", &path, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let r = lib.call("editor", "DELETE", &path, None).await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let feed = ok(&lib.get("viewer", "/api/v1/changes?since=0").await);
    assert_eq!(
        changes_since(&feed, "saved_search", id),
        ["insert", "update", "delete"]
    );
}

#[tokio::test]
async fn import_rolls_route() {
    let lib = Lib::new().await;
    let (r1, r2) = lib
        .app
        .state()
        .db()
        .write(|tx| {
            Ok::<_, gallery_library::Error>((
                insert_roll(tx, TEST_NOW, "shotwell")?,
                insert_roll(
                    tx,
                    gallery_types::Timestamp::from_unix_ms(TEST_NOW.as_unix_ms() + 1000),
                    "web",
                )?,
            ))
        })
        .await
        .unwrap();
    lib.add("a.jpg", b"a", |f| MediaFixture {
        roll: Some(r2),
        ..f
    })
    .await;
    lib.check_roles("GET", "/api/v1/rolls", None, "viewer")
        .await;
    let page = ok(&lib.get("viewer", "/api/v1/rolls").await);
    assert_eq!(ids(&page), [r2.0, r1.0]);
    assert_eq!(page["items"][0]["media_count"], 1);
    assert_eq!(page["items"][0]["source"], "web");
    let p1 = ok(&lib.get("viewer", "/api/v1/rolls?limit=1").await);
    let cursor = p1["next"].as_str().unwrap().to_owned();
    let p2 = ok(&lib
        .get("viewer", &format!("/api/v1/rolls?limit=1&cursor={cursor}"))
        .await);
    assert_eq!(ids(&p2), [r1.0]);
    let r = lib.get("viewer", "/api/v1/rolls?cursor=zzz").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);
    let r = lib.get("viewer", "/api/v1/rolls?limit=x").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::BadRequest);
    assert_eq!(
        ids(&ok(&lib
            .get("viewer", &format!("/api/v1/media?roll={}", r2.0))
            .await))
        .len(),
        1
    );
}

/// `GET /media/origins` and `MediaDetail.origin`: rows per origin (per phone), counts
/// equal to the `/media?origin=` listings, revoked and deleted-owner phones.
#[tokio::test]
async fn media_origins_route_and_detail() {
    use gallery_library::testing::insert_device_roll;
    use gallery_types::{DeviceId, UserId};
    let lib = Lib::new().await;
    let (pixel_roll, iphone_roll, old_roll, web_roll) = lib
        .app
        .state()
        .db()
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (42, 'anna', 'anna', 'Anna', 'editor', randomblob(16), 1, 1), \
                        (45, 'boris', 'boris', 'Boris', 'editor', randomblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (43, 42, 'Pixel 8', 'android', '{}', 'jkt-43', '[\"library\"]', 1), \
                        (44, 42, 'iPhone', 'ios', '{}', 'jkt-44', '[\"library\"]', 1), \
                        (46, 45, 'Old phone', 'android', '{}', 'jkt-46', '[\"library\"]', 1);",
            )?;
            Ok::<_, gallery_library::Error>((
                insert_device_roll(tx, TEST_NOW, UserId(42), DeviceId(43))?,
                insert_device_roll(tx, TEST_NOW, UserId(42), DeviceId(44))?,
                insert_device_roll(tx, TEST_NOW, UserId(45), DeviceId(46))?,
                insert_roll(tx, TEST_NOW, "web")?,
            ))
        })
        .await
        .unwrap();
    let in_roll = |roll| {
        move |f: MediaFixture| MediaFixture {
            roll: Some(roll),
            ..f
        }
    };
    let a = lib.add("a.jpg", b"a", in_roll(pixel_roll)).await;
    lib.add("b.jpg", b"b", in_roll(pixel_roll)).await;
    let c = lib.add("c.jpg", b"c", in_roll(iphone_roll)).await;
    let d = lib.add("d.jpg", b"d", in_roll(old_roll)).await;
    lib.add("e.jpg", b"e", in_roll(web_roll)).await;
    let f = lib.add("f.jpg", b"f", |f| f).await;
    lib.add("g.jpg", b"g", |f| f).await;
    lib.add("h.jpg", b"h", |f| MediaFixture {
        hidden: true,
        ..in_roll(pixel_roll)(f)
    })
    .await;
    lib.app
        .state()
        .db()
        .write(move |tx| {
            tx.execute(
                "UPDATE media SET shotwell_kind = 'photo', shotwell_id = 5 WHERE id = ?1",
                [f.0],
            )?;
            // The iPhone is unpaired; Boris (and so his phone) is deleted.
            tx.execute_batch(
                "UPDATE devices SET revoked_at = 2 WHERE id = 44; DELETE FROM users WHERE id = 45;",
            )?;
            Ok::<_, gallery_library::Error>(())
        })
        .await
        .unwrap();

    lib.check_roles("GET", "/api/v1/media/origins", None, "viewer")
        .await;
    let rows = ok(&lib.get("viewer", "/api/v1/media/origins").await);
    let summary: Vec<(String, Option<i64>, u64)> = rows["origins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["origin"].as_str().unwrap().to_owned(),
                r["device"]["id"].as_i64(),
                r["count"].as_u64().unwrap(),
            )
        })
        .collect();
    let row = |o: &str, dev: Option<i64>, n: u64| (o.to_owned(), dev, n);
    assert_eq!(
        summary,
        [
            row("shotwell", None, 1),
            row("device", None, 1),
            row("device", Some(43), 2),
            row("device", Some(44), 1),
            row("web", None, 1),
            row("other", None, 1),
        ],
        "{rows}"
    );
    assert_eq!(rows["origins"][2]["device"]["name"], "Pixel 8");
    assert_eq!(rows["origins"][2]["device"]["revoked"], false);
    assert_eq!(rows["origins"][3]["device"]["revoked"], true);
    // Every row's count is what its filter lists.
    let mut device_total = 0;
    for (origin, device, count) in &summary {
        let path = match device {
            Some(id) => format!("/api/v1/media?origin={origin}&origin_device={id}"),
            None => format!("/api/v1/media?origin={origin}"),
        };
        if origin == "device" {
            device_total += count;
            if device.is_none() {
                continue;
            }
        }
        let listed = ids(&ok(&lib.get("viewer", &path).await)).len() as u64;
        assert_eq!(listed, *count, "{path}");
    }
    let devices = ids(&ok(&lib.get("viewer", "/api/v1/media?origin=device").await));
    assert_eq!(devices.len() as u64, device_total);
    // The administrator's hidden filter counts the hidden upload too.
    let with_hidden = ok(&lib.get("admin", "/api/v1/media/origins?hidden=only").await);
    assert_eq!(
        with_hidden["origins"],
        json!([{"origin": "device", "device": {"id": 43, "name": "Pixel 8", "revoked": false}, "count": 1}])
    );
    let r = lib.get("viewer", "/api/v1/media/origins?hidden=true").await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
    // Filters narrow the facet.
    let narrowed = ok(&lib
        .get("viewer", "/api/v1/media/origins?origin_device=44")
        .await);
    assert_eq!(
        narrowed["origins"].as_array().unwrap().len(),
        1,
        "{narrowed}"
    );
    // An unknown device lists nothing; a device with another origin is refused.
    assert!(
        ids(&ok(&lib
            .get("viewer", "/api/v1/media?origin_device=999")
            .await))
        .is_empty()
    );
    let r = lib
        .get("viewer", "/api/v1/media?origin=web&origin_device=43")
        .await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    assert_eq!(
        r.json::<Value>()["error"]["details"]["field"],
        "origin_device"
    );

    // The detail names the origin and, while it exists, the phone.
    let origin_of = |id: MediaId| {
        let lib = &lib;
        async move { ok(&lib.get("viewer", &format!("/api/v1/media/{}", id.0)).await)["origin"].clone() }
    };
    assert_eq!(
        origin_of(a).await,
        json!({"source": "device", "device": {"id": 43, "name": "Pixel 8", "revoked": false}})
    );
    assert_eq!(
        origin_of(c).await,
        json!({"source": "device", "device": {"id": 44, "name": "iPhone", "revoked": true}})
    );
    assert_eq!(
        origin_of(d).await,
        json!({"source": "device", "device": null})
    );
    assert_eq!(
        origin_of(f).await,
        json!({"source": "shotwell", "device": null})
    );
}

/// Device tokens without the `library` scope cannot read the library.
#[tokio::test]
async fn device_tokens_need_the_library_scope() {
    let lib = Lib::new().await;
    lib.add("a.jpg", b"a", |f| f).await;
    let r = lib.get("device:upload,sync", "/api/v1/media").await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::ScopeMissing);
    let r = lib.get("device:library@viewer", "/api/v1/media").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = lib.get("device:upload,sync", "/api/v1/media/folders").await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::ScopeMissing);
    let r = lib
        .get("device:library@viewer", "/api/v1/media/folders")
        .await;
    assert_eq!(r.status, StatusCode::OK);
}
