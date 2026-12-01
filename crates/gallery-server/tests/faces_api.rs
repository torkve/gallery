//! In-process API tests of the people and faces routes (phase 6): success,
//! validation and authorisation by role for every route, using the dev stub principal
//! header. Face rows are seeded directly; the pipeline itself is tested in
//! `gallery-faces`.

use axum::body::Body;
use axum::http::StatusCode;
use serde_json::{Value, json};

use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_server::testing::{TEST_NOW, TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::{MediaId, RootId};

const PRINCIPAL: &str = "x-gallery-dev-principal";

struct T {
    app: TestApp,
    root: RootId,
}

impl T {
    async fn new() -> T {
        let app = TestApp::new();
        let root = app.state().config().library.roots[0].clone();
        std::fs::create_dir_all(&root).unwrap();
        let root_id = app
            .state()
            .db()
            .write(move |tx| ensure_root(tx, &root, RootKind::Library, TEST_NOW))
            .await
            .unwrap();
        T { app, root: root_id }
    }

    async fn media(&self, rel: &str) -> MediaId {
        let f = MediaFixture::new(self.root, rel);
        self.app
            .state()
            .db()
            .write(move |tx| f.insert(tx, TEST_NOW))
            .await
            .unwrap()
    }

    /// A face row; returns its id.
    async fn face(
        &self,
        media: MediaId,
        state: &str,
        person: Option<i64>,
        cluster: Option<i64>,
        score: Option<f64>,
    ) -> i64 {
        let (state, person, cluster, score) = (
            state.to_owned(),
            person.map_or("NULL".into(), |p| p.to_string()),
            cluster.map_or("NULL".into(), |c| c.to_string()),
            score.map_or("NULL".into(), |s| s.to_string()),
        );
        self.app
            .state()
            .db()
            .write(move |tx| {
                tx.execute_batch(&format!(
                    "INSERT INTO faces (media_id, box_x, box_y, box_w, box_h, quality, person_id, state, source,
                                        score, cluster_id, created_at, updated_at)
                     VALUES ({media}, 0.1, 0.1, 0.2, 0.2, 0.9, {person}, '{state}', 'detector', {score}, {cluster}, 0, 0)"
                ))?;
                Ok::<_, gallery_db::Error>(tx.last_insert_rowid())
            })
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

    /// `min` is the weakest role allowed: lower roles get 403, anonymous 401.
    async fn check_roles(&self, method: &str, path: &str, body: Option<Value>, min: &str) {
        let r = self.call("anonymous", method, path, body.clone()).await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} anonymous"
        );
        if min == "editor" {
            let r = self.call("viewer", method, path, body).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path} as viewer");
            assert_eq!(r.error_code(), ErrorCode::Forbidden);
        }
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
    if r.body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&r.body).unwrap()
    }
}

#[track_caller]
fn expect(r: &TestResponse, status: StatusCode, code: ErrorCode) {
    assert_eq!(r.status, status, "{}", String::from_utf8_lossy(&r.body));
    assert_eq!(r.error_code(), code);
}

#[tokio::test]
async fn people_crud() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let f = t.face(m, "detected", None, None, None).await;
    t.check_roles(
        "POST",
        "/api/v1/people",
        Some(json!({"name": "X"})),
        "editor",
    )
    .await;
    t.check_roles("GET", "/api/v1/people", None, "viewer").await;

    let r = t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": " Мария ", "faces": [f]})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let p = ok(&r);
    assert_eq!(p["name"], "Мария");
    assert_eq!(p["face_count"], 1);
    assert_eq!(p["cover_face_id"], f);
    let id = p["id"].as_i64().unwrap();
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "  "})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "Y", "faces": [999]})),
        )
        .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );

    let list = ok(&t.call("viewer", "GET", "/api/v1/people?q=мар", None).await);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert_eq!(list["next"], Value::Null);
    let path = format!("/api/v1/people/{id}");
    t.check_roles("GET", &path, None, "viewer").await;
    assert_eq!(
        ok(&t.call("viewer", "GET", &path, None).await)["name"],
        "Мария"
    );
    expect(
        &t.call("viewer", "GET", "/api/v1/people/999", None).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );

    t.check_roles("PATCH", &path, Some(json!({"hidden": true})), "editor")
        .await;
    let u = ok(&t
        .call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"name": "Маша", "hidden": true, "cover_face_id": null})),
        )
        .await);
    assert_eq!(
        (u["name"].as_str(), u["hidden"].as_bool()),
        (Some("Маша"), Some(true))
    );
    expect(
        &t.call(
            "editor",
            "PATCH",
            &path,
            Some(json!({"cover_face_id": 12345})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    // Hidden people only with ?hidden=true.
    assert!(
        ok(&t.call("viewer", "GET", "/api/v1/people", None).await)["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        ok(&t
            .call("viewer", "GET", "/api/v1/people?hidden=true", None)
            .await)["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    t.check_roles("DELETE", &path, None, "editor").await;
    let r = t.call("editor", "DELETE", &path, None).await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    expect(
        &t.call("editor", "DELETE", &path, None).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    let face = ok(&t
        .call("viewer", "GET", &format!("/api/v1/media/{m}"), None)
        .await);
    assert_eq!(face["faces"][0]["state"], "detected");
}

#[tokio::test]
async fn merge_and_links() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let fa = t.face(m, "detected", None, None, None).await;
    let fb = t.face(m, "detected", None, None, None).await;
    let a = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "A", "faces": [fa]})),
        )
        .await)["id"]
        .clone();
    let b = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "B", "faces": [fb]})),
        )
        .await)["id"]
        .clone();
    let link = json!({"source": "apple", "external_id": "UUID-1", "label": "Mum"});
    let lpath = format!("/api/v1/people/{b}/links");
    t.check_roles("POST", &lpath, Some(link.clone()), "editor")
        .await;
    let d = ok(&t.call("editor", "POST", &lpath, Some(link.clone())).await);
    assert_eq!(d["links"][0]["external_id"], "UUID-1");
    expect(
        &t.call(
            "editor",
            "POST",
            &format!("/api/v1/people/{a}/links"),
            Some(link.clone()),
        )
        .await,
        StatusCode::CONFLICT,
        ErrorCode::Conflict,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            &lpath,
            Some(json!({"source": "contact", "external_id": "c"})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            &lpath,
            Some(json!({"source": "album", "external_id": "c", "device_id": 77})),
        )
        .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );

    let merge = json!({"people": [b], "into": a});
    t.check_roles(
        "POST",
        "/api/v1/people/merge",
        Some(merge.clone()),
        "editor",
    )
    .await;
    let merged = ok(&t
        .call("editor", "POST", "/api/v1/people/merge", Some(merge))
        .await);
    assert_eq!(merged["face_count"], 2);
    assert_eq!(merged["links"].as_array().unwrap().len(), 1);
    expect(
        &t.call("viewer", "GET", &format!("/api/v1/people/{b}"), None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/people/merge",
            Some(json!({"people": [], "into": a})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let del = format!("/api/v1/people/{a}/links?source=apple&external_id=UUID-1");
    t.check_roles("DELETE", &del, None, "editor").await;
    let d = ok(&t.call("editor", "DELETE", &del, None).await);
    assert!(d["links"].as_array().unwrap().is_empty());
    expect(
        &t.call("editor", "DELETE", &del, None).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    expect(
        &t.call(
            "editor",
            "DELETE",
            &format!("/api/v1/people/{a}/links?source=nope&external_id=x"),
            None,
        )
        .await,
        StatusCode::BAD_REQUEST,
        ErrorCode::BadRequest,
    );
}

#[tokio::test]
async fn face_decisions_and_manual_boxes() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let p = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "P"})),
        )
        .await)["id"]
        .as_i64()
        .unwrap();
    let sug = t.face(m, "suggested", Some(p), None, Some(0.8)).await;
    let det = t.face(m, "detected", None, Some(1), None).await;

    let path = format!("/api/v1/faces/{sug}/confirm");
    t.check_roles("POST", &path, Some(json!({})), "editor")
        .await;
    let c = ok(&t.call("editor", "POST", &path, Some(json!({}))).await);
    assert_eq!(
        (c["state"].as_str(), c["person_id"].as_i64()),
        (Some("confirmed"), Some(p))
    );
    expect(
        &t.call(
            "editor",
            "POST",
            &format!("/api/v1/faces/{det}/confirm"),
            Some(json!({})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/faces/9999/confirm",
            Some(json!({})),
        )
        .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );

    let rpath = format!("/api/v1/faces/{sug}/reject");
    t.check_roles("POST", &rpath, None, "editor").await;
    let r = ok(&t.call("editor", "POST", &rpath, None).await);
    assert_eq!(
        (r["state"].as_str(), r["person_id"].as_i64()),
        (Some("detected"), None)
    );
    let r = ok(&t
        .call(
            "editor",
            "POST",
            &format!("/api/v1/faces/{det}/reject"),
            None,
        )
        .await);
    assert_eq!(r["state"], "rejected");

    let apath = format!("/api/v1/faces/{sug}/assign");
    t.check_roles("POST", &apath, Some(json!({"person_id": p})), "editor")
        .await;
    let a = ok(&t
        .call("editor", "POST", &apath, Some(json!({"person_id": p})))
        .await);
    assert_eq!(a["state"], "confirmed");
    expect(
        &t.call("editor", "POST", &apath, Some(json!({"person_id": 777})))
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    expect(
        &t.call("editor", "POST", &apath, Some(json!({}))).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    let mpath = format!("/api/v1/media/{m}/faces");
    let body = json!({"box": {"x": 0.5, "y": 0.5, "w": 0.2, "h": 0.2}, "person_id": p});
    t.check_roles("POST", &mpath, Some(body.clone()), "editor")
        .await;
    let r = t.call("editor", "POST", &mpath, Some(body)).await;
    assert_eq!(r.status, StatusCode::CREATED);
    let manual = ok(&r);
    assert_eq!(
        (manual["state"].as_str(), manual["source"].as_str()),
        (Some("manual"), Some("manual"))
    );
    expect(
        &t.call(
            "editor",
            "POST",
            &mpath,
            Some(json!({"box": {"x": 0.9, "y": 0.5, "w": 0.2, "h": 0.2}})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/media/999/faces",
            Some(json!({"box": {"x": 0.1, "y": 0.1, "w": 0.2, "h": 0.2}})),
        )
        .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    let queued: i64 = t
        .app
        .state()
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT count(*) FROM jobs WHERE kind = 'faces' AND key = ?1",
                [format!("media:{m}")],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(queued, 1, "the manual box is embedded by a faces job");

    let dpath = format!("/api/v1/faces/{}", manual["id"]);
    t.check_roles("DELETE", &dpath, None, "editor").await;
    assert_eq!(
        t.call("editor", "DELETE", &dpath, None).await.status,
        StatusCode::NO_CONTENT
    );
    expect(
        &t.call("editor", "DELETE", &dpath, None).await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    // Changes are logged.
    let logged: i64 = t
        .app
        .state()
        .db()
        .read(|tx| {
            tx.query_row(
                "SELECT count(*) FROM change_log WHERE entity = 'face'",
                [],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert!(logged >= 5);
}

#[tokio::test]
async fn clusters_suggestions_crop_and_status() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let p = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "P"})),
        )
        .await)["id"]
        .as_i64()
        .unwrap();
    for _ in 0..4 {
        t.face(m, "detected", None, Some(7), None).await;
    }
    for _ in 0..3 {
        t.face(m, "detected", None, Some(3), None).await;
    }
    t.face(m, "detected", None, Some(9), None).await; // below min_cluster_size
    let s1 = t.face(m, "suggested", Some(p), None, Some(0.6)).await;
    let s2 = t.face(m, "suggested", Some(p), None, Some(0.9)).await;

    t.check_roles("GET", "/api/v1/faces/clusters", None, "viewer")
        .await;
    let page = ok(&t
        .call("viewer", "GET", "/api/v1/faces/clusters?limit=1", None)
        .await);
    assert_eq!(page["items"][0]["id"], 7);
    assert_eq!(page["items"][0]["size"], 4);
    assert_eq!(page["items"][0]["sample"].as_array().unwrap().len(), 4);
    let next = page["next"].as_str().unwrap();
    let page2 = ok(&t
        .call(
            "viewer",
            "GET",
            &format!("/api/v1/faces/clusters?limit=1&cursor={next}"),
            None,
        )
        .await);
    assert_eq!(page2["items"][0]["id"], 3);
    assert_eq!(page2["next"], Value::Null);
    expect(
        &t.call("viewer", "GET", "/api/v1/faces/clusters?cursor=bogus", None)
            .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );

    t.check_roles("GET", "/api/v1/faces/suggestions", None, "viewer")
        .await;
    let s = ok(&t
        .call(
            "viewer",
            "GET",
            &format!("/api/v1/faces/suggestions?person={p}"),
            None,
        )
        .await);
    let ids: Vec<i64> = s["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![s2, s1], "most similar first");
    assert_eq!(s["items"][0]["person_name"], "P");
    assert!(
        ok(&t
            .call(
                "viewer",
                "GET",
                "/api/v1/faces/suggestions?person=9999",
                None
            )
            .await)["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    let crop = format!("/api/v1/faces/{s1}/crop");
    t.check_roles("GET", &crop, None, "viewer").await;
    expect(
        &t.call("viewer", "GET", "/api/v1/faces/9999/crop", None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    // No media file and no media worker in this harness: the crop cannot be produced.
    let r = t.call("viewer", "GET", &crop, None).await;
    assert!(
        matches!(
            r.error_code(),
            ErrorCode::DerivativeUnavailable | ErrorCode::MediaOffline
        ),
        "{}",
        String::from_utf8_lossy(&r.body)
    );

    let st = ok(&t.call("admin", "GET", "/api/v1/admin/status", None).await);
    let faces = &st["faces"];
    assert_eq!(faces["faces"], 10);
    assert_eq!(faces["suggestions"], 2);
    assert_eq!(faces["clusters"], 3);
    assert_eq!(faces["engine_loaded"], false);
    assert_eq!(faces["recognizer"], "sface-2021dec");
}

#[tokio::test]
async fn cluster_operations_and_person_faces() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let p = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "P"})),
        )
        .await)["id"]
        .as_i64()
        .unwrap();
    let mut seven = Vec::new();
    for _ in 0..4 {
        seven.push(t.face(m, "detected", None, Some(7), None).await);
    }
    for _ in 0..3 {
        t.face(m, "detected", None, Some(3), None).await;
    }

    // Faces of a cluster.
    t.check_roles("GET", "/api/v1/faces/clusters/7/faces", None, "viewer")
        .await;
    let page = ok(&t
        .call(
            "viewer",
            "GET",
            "/api/v1/faces/clusters/7/faces?limit=3",
            None,
        )
        .await);
    assert_eq!(page["items"].as_array().unwrap().len(), 3);
    assert_eq!(page["items"][0]["state"], "detected");
    let next = page["next"].as_str().unwrap();
    let page2 = ok(&t
        .call(
            "viewer",
            "GET",
            &format!("/api/v1/faces/clusters/7/faces?limit=3&cursor={next}"),
            None,
        )
        .await);
    assert_eq!(page2["items"].as_array().unwrap().len(), 1);
    assert_eq!(page2["next"], Value::Null);
    expect(
        &t.call("viewer", "GET", "/api/v1/faces/clusters/99/faces", None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    expect(
        &t.call("viewer", "GET", "/api/v1/faces/clusters/x/faces", None)
            .await,
        StatusCode::BAD_REQUEST,
        ErrorCode::BadRequest,
    );

    // Dismiss and restore.
    t.check_roles("POST", "/api/v1/faces/clusters/3/dismiss", None, "editor")
        .await;
    let d = ok(&t
        .call("editor", "POST", "/api/v1/faces/clusters/3/dismiss", None)
        .await);
    assert_eq!(d, json!({"cluster_id": 3, "faces": 3}));
    let clusters = ok(&t
        .call("viewer", "GET", "/api/v1/faces/clusters", None)
        .await);
    assert_eq!(clusters["items"].as_array().unwrap().len(), 1);
    expect(
        &t.call("editor", "POST", "/api/v1/faces/clusters/3/dismiss", None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    t.check_roles("POST", "/api/v1/faces/clusters/3/restore", None, "editor")
        .await;
    let r = ok(&t
        .call("editor", "POST", "/api/v1/faces/clusters/3/restore", None)
        .await);
    assert_eq!(r, json!({"cluster_id": 3, "faces": 3}));
    let clusters = ok(&t
        .call("viewer", "GET", "/api/v1/faces/clusters", None)
        .await);
    assert_eq!(clusters["items"].as_array().unwrap().len(), 2);
    expect(
        &t.call("editor", "POST", "/api/v1/faces/clusters/3/restore", None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );

    // Assign a cluster to an existing person (a remembered rejection is respected).
    let rejected = seven[0];
    t.app
        .state()
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO face_rejections (face_id, person_id, created_at) VALUES (?1, ?2, 0)",
                [rejected, p],
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    let body = json!({"person_id": p});
    t.check_roles(
        "POST",
        "/api/v1/faces/clusters/7/assign",
        Some(body.clone()),
        "editor",
    )
    .await;
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/faces/clusters/7/assign",
            Some(json!({"person_id": 9999})),
        )
        .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
    expect(
        &t.call(
            "editor",
            "POST",
            "/api/v1/faces/clusters/7/assign",
            Some(json!({})),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let a = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/faces/clusters/7/assign",
            Some(body),
        )
        .await);
    assert_eq!(a["assigned"], 3);
    assert_eq!(a["skipped_rejected"], 1);
    assert_eq!(a["person"]["id"], p);
    assert_eq!(a["person"]["face_count"], 3);

    // Faces of a person.
    let s = t.face(m, "suggested", Some(p), None, Some(0.7)).await;
    let path = format!("/api/v1/people/{p}/faces");
    t.check_roles("GET", &path, None, "viewer").await;
    let all = ok(&t.call("viewer", "GET", &path, None).await);
    let ids: Vec<i64> = all["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(ids[0], s, "newest first");
    let only = ok(&t
        .call("viewer", "GET", &format!("{path}?state=suggested"), None)
        .await);
    assert_eq!(only["items"].as_array().unwrap().len(), 1);
    let paged = ok(&t
        .call(
            "viewer",
            "GET",
            &format!("{path}?state=confirmed&limit=2"),
            None,
        )
        .await);
    assert_eq!(paged["items"].as_array().unwrap().len(), 2);
    assert!(paged["next"].is_string());
    expect(
        &t.call("viewer", "GET", &format!("{path}?state=rejected"), None)
            .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    expect(
        &t.call("viewer", "GET", "/api/v1/people/9999/faces", None)
            .await,
        StatusCode::NOT_FOUND,
        ErrorCode::NotFound,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn faces_of_hidden_media_leave_the_people_views() {
    let t = T::new().await;
    let m = t.media("a.jpg").await;
    let f = t.face(m, "detected", None, None, None).await;
    let p = ok(&t
        .call(
            "editor",
            "POST",
            "/api/v1/people",
            Some(json!({"name": "Ann", "faces": [f]})),
        )
        .await);
    let p = p["id"].as_i64().unwrap();
    let person = format!("/api/v1/people/{p}");
    let person_faces = format!("{person}/faces");
    let media = format!("/api/v1/media/{m}");
    // Only administrators hide and unhide.
    let hide = |hidden: bool| t.call("admin", "PATCH", &media, Some(json!({ "hidden": hidden })));
    let shown = || async {
        let s = ok(&t.call("viewer", "GET", &person, None).await);
        let faces = ok(&t.call("viewer", "GET", &person_faces, None).await);
        (
            s["face_count"].clone(),
            s["cover_face_id"].clone(),
            faces["items"].as_array().unwrap().len(),
        )
    };
    assert_eq!(shown().await, (json!(1), json!(f), 1));
    ok(&hide(true).await);
    assert_eq!(shown().await, (json!(0), Value::Null, 0));
    // The hidden photo itself still carries the confirmed face (for an admin; to
    // anybody else it does not exist).
    let d = ok(&t.call("admin", "GET", &media, None).await);
    assert_eq!(d["faces"][0]["id"], f);
    assert_eq!(d["faces"][0]["person_id"], p);
    ok(&hide(false).await);
    assert_eq!(shown().await, (json!(1), json!(f), 1));
}
