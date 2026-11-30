//! Request admission (`[limits]`: per-client rate limit, body-size default with the
//! upload exemptions) and audit-log housekeeping (trash moves, retention), over the
//! in-process server with real authentication.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use common::setup_password_admin;
use gallery_server::config::Config;
use gallery_server::testing::{TestApp, TestResponse};
use gallery_types::api::ErrorCode;

const PASSWORD: &str = "correct horse battery staple";

fn app_with(adjust: impl FnOnce(&mut Config)) -> TestApp {
    TestApp::with_config(|c| {
        c.dev.insecure_stub_auth = false;
        c.uploads.min_free_mb = 0;
        adjust(c);
    })
}

fn body(r: &TestResponse) -> String {
    String::from_utf8_lossy(&r.body).into_owned()
}

fn get(path: &str) -> Request<Body> {
    Request::builder().uri(path).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn requests_per_client_are_rate_limited() {
    let app = app_with(|c| c.limits.requests_per_minute = 5);
    for _ in 0..5 {
        assert_eq!(app.send(get("/api/v1/health")).await.status, 200);
    }
    let r = app.send(get("/api/v1/health")).await;
    assert_eq!(r.error_code(), ErrorCode::RateLimited, "{}", body(&r));
    assert!(r.header("retry-after").is_some());
    // Admission's own answers carry the browser hardening headers as well.
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(
        r.header("content-security-policy"),
        Some(gallery_server::security::CSP)
    );
    assert_eq!(r.header("cache-control"), Some("no-store"));
    // Web assets are behind the same gate.
    assert_eq!(app.send(get("/")).await.status, 429);
    app.advance(Duration::from_secs(61));
    assert_eq!(app.send(get("/api/v1/health")).await.status, 200);
}

#[tokio::test]
async fn bodies_are_capped_except_upload_chunks() {
    let app = app_with(|c| c.limits.max_body_kb = 1);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    // A JSON body above the default: 413 before any handler reads it.
    let big = json!({"name": "x".repeat(2048)});
    let r = admin.post("/api/v1/people", &big).await;
    assert_eq!(r.error_code(), ErrorCode::PayloadTooLarge, "{}", body(&r));
    // An upload chunk larger than the default streams under its own limits.
    let data = vec![7u8; 4096];
    let sha: String = Sha256::digest(&data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let r = admin
        .post(
            "/api/v1/uploads",
            &json!({"sha256": sha, "size": data.len(), "file_name": "a.bin", "client_meta": {}}),
        )
        .await;
    assert_eq!(r.status, 201, "{}", body(&r));
    let id = r.json::<Value>()["id"].as_i64().unwrap();
    let token = r.header("upload-token").unwrap().to_owned();
    let r = app
        .send(
            Request::builder()
                .method("PATCH")
                .uri(format!("/api/v1/uploads/{id}"))
                .header("upload-token", &token)
                .header("upload-offset", "0")
                .header("content-type", "application/offset+octet-stream")
                .body(Body::from(data.clone()))
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, 204, "{}", body(&r));
    assert_eq!(r.header("upload-offset"), Some("4096"));
}

#[tokio::test]
async fn audit_log_retention_deletes_old_entries() {
    let app = app_with(|c| c.auth.audit_retention_days = 30);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let ids = |v: &Value| -> Vec<i64> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_i64().unwrap())
            .collect()
    };
    let before: Value = admin.get("/api/v1/admin/audit").await.json();
    let fresh = ids(&before);
    assert!(!fresh.is_empty());
    let old = app.now().as_unix_ms() - 31 * 86_400_000;
    let expired: i64 = app
        .state()
        .db()
        .write(move |tx| {
            tx.execute(
                "INSERT INTO audit_log (at, action, success) VALUES (?1, 'login', 1)",
                [old],
            )
            .map_err(gallery_db::Error::from)?;
            Ok::<_, gallery_db::Error>(tx.last_insert_rowid())
        })
        .await
        .unwrap();
    let removed = app.state().auth().service().purge_expired().await.unwrap();
    assert!(removed >= 1);
    // Exactly the expired entry went; every fresh one stayed.
    let after: Value = admin.get("/api/v1/admin/audit").await.json();
    assert_eq!(ids(&after), fresh);
    let left: i64 = app
        .state()
        .db()
        .read(move |tx| {
            tx.query_row(
                "SELECT count(*) FROM audit_log WHERE id = ?1",
                [expired],
                |r| r.get(0),
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    assert_eq!(left, 0);
}

/// A request keeps its slots until its response body is sent or dropped; one client
/// cannot hold more than `max_concurrent_per_client` of them.
#[tokio::test]
async fn slots_are_held_until_the_body_is_done() {
    use tower::ServiceExt;

    let app = app_with(|c| {
        c.limits.max_concurrent_per_client = 1;
        c.limits.requests_per_minute = 0;
    });
    let router = gallery_server::app::build_router(app.state().clone());
    let held = router.clone().oneshot(get("/api/v1/health")).await.unwrap();
    assert_eq!(held.status(), 200);
    // Body not read yet: the client's only slot is taken.
    let r = router.clone().oneshot(get("/api/v1/health")).await.unwrap();
    assert_eq!(r.status(), 429);
    drop(held);
    let r = router.oneshot(get("/api/v1/health")).await.unwrap();
    assert_eq!(r.status(), 200);
}

/// `max_body_kb` is the policy, also above axum's built-in 2 MiB extractor default.
#[tokio::test]
async fn the_configured_body_limit_replaces_the_framework_default() {
    let app = app_with(|c| c.limits.max_body_kb = 4096);
    let (mut admin, _secret) = setup_password_admin(&app, "anna", PASSWORD).await;
    let big = json!({"name": "x".repeat(3 << 20)});
    let r = admin.post("/api/v1/people", &big).await;
    assert_ne!(r.error_code(), ErrorCode::PayloadTooLarge, "{}", body(&r));
    let huge = json!({"name": "x".repeat(5 << 20)});
    let r = admin.post("/api/v1/people", &huge).await;
    assert_eq!(r.error_code(), ErrorCode::PayloadTooLarge);
}
