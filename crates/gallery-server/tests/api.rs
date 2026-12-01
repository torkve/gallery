//! HTTP-level tests over the in-process harness.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use gallery_server::testing::{TestApp, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::api::auth::AuthStateResponse;
use gallery_types::api::changes::ChangesResponse;
use gallery_types::api::common::Health;
use gallery_types::{ChangeEntity, ChangeOp, ChangeSeq, Role};

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("x-frame-options", "DENY"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("cache-control", "no-store"),
];

fn assert_security_headers(r: &gallery_server::testing::TestResponse) {
    for (name, value) in SECURITY_HEADERS {
        assert_eq!(r.header(name), Some(*value), "{name}");
    }
    let csp = r.header("content-security-policy").expect("CSP");
    for directive in [
        "default-src 'self'",
        "script-src 'self'",
        "style-src 'self'",
        "img-src 'self'",
        "frame-ancestors 'none'",
    ] {
        assert!(csp.contains(directive), "CSP lacks {directive}: {csp}");
    }
    assert!(!csp.contains("unsafe-inline"), "{csp}");
    assert!(
        r.header("strict-transport-security")
            .unwrap()
            .starts_with("max-age=")
    );
}

#[tokio::test]
async fn health_answers_with_version() {
    let app = TestApp::new();
    let r = app.get("/api/v1/health").await;
    assert_eq!(r.status, StatusCode::OK);
    let h: Health = r.json();
    assert_eq!(h.status, "ok");
    assert_eq!(h.api, 1);
    assert_security_headers(&r);
}

#[tokio::test]
async fn auth_state_reflects_the_stub_principal() {
    let app = TestApp::new();
    let r = app.get("/api/v1/auth/state").await;
    assert_eq!(r.status, StatusCode::OK);
    let s: AuthStateResponse = r.json();
    assert_eq!(s.user.map(|u| u.role), Some(Role::Admin));

    let anon = app
        .send(
            Request::get("/api/v1/auth/state")
                .header("x-gallery-dev-principal", "anonymous")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert!(anon.json::<AuthStateResponse>().user.is_none());

    let no_stub = TestApp::with_config(|c| c.dev.insecure_stub_auth = false);
    let s: AuthStateResponse = no_stub.get("/api/v1/auth/state").await.json();
    assert!(s.user.is_none());
}

#[tokio::test]
async fn unimplemented_routes_answer_501_envelope() {
    let app = TestApp::new();
    // The resumable-upload draft probe of the iOS upload extension (phase 7) answers
    // 501 with the envelope.
    let r = app
        .send(
            Request::builder()
                .method("OPTIONS")
                .uri("/api/v1/uploads/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_IMPLEMENTED);
    let v: serde_json::Value = r.json();
    let err = v
        .get("error")
        .and_then(|e| e.as_object())
        .expect("envelope");
    assert_eq!(err.get("code").unwrap(), "not_implemented");
    assert!(
        err.get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("resumable-upload draft")
    );
    assert_eq!(v.as_object().unwrap().len(), 1, "only the error key");
    assert!(
        r.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );
    assert_security_headers(&r);
}

#[tokio::test]
async fn unknown_paths_and_methods_use_the_envelope() {
    let app = TestApp::new();
    let r = app.get("/api/v1/nope").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.error_code(), ErrorCode::NotFound);
    assert_security_headers(&r);

    let r = app
        .send(
            browser_request("DELETE", "/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.error_code(), ErrorCode::MethodNotAllowed);

    let r = app.get("/somewhere-else").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_security_headers(&r);
}

#[tokio::test]
async fn protected_routes_need_authentication_without_the_stub() {
    let app = TestApp::with_config(|c| c.dev.insecure_stub_auth = false);
    let r = app.get("/api/v1/media").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.error_code(), ErrorCode::Unauthenticated);
    // The stub header is ignored when the stub is off.
    let r = app
        .send(
            Request::get("/api/v1/media")
                .header("x-gallery-dev-principal", "admin")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn body_rejections_map_to_error_codes() {
    let app = TestApp::new();
    let bad_syntax = app
        .send(
            browser_request("POST", "/api/v1/tags")
                .header("content-type", "application/json")
                .body(Body::from("{not json"))
                .unwrap(),
        )
        .await;
    assert_eq!(bad_syntax.status, StatusCode::BAD_REQUEST);
    assert_eq!(bad_syntax.error_code(), ErrorCode::BadRequest);

    let no_type = app
        .send(
            browser_request("POST", "/api/v1/tags")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
    assert_eq!(no_type.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(no_type.error_code(), ErrorCode::UnsupportedMediaType);

    let wrong_shape = app
        .json(
            "POST",
            "/api/v1/tags/merge",
            &serde_json::json!({"tags": "x"}),
        )
        .await;
    assert_eq!(wrong_shape.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(wrong_shape.error_code(), ErrorCode::ValidationFailed);

    let bad_path = app.get("/api/v1/media/abc").await;
    assert_eq!(bad_path.status, StatusCode::BAD_REQUEST);
    let bad_query = app.get("/api/v1/media?rating_min=9").await;
    assert_eq!(bad_query.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn changes_feed_reads_the_change_log() {
    let app = TestApp::new();
    let now = gallery_server::testing::TEST_NOW;
    app.state()
        .db()
        .write(move |tx| {
            gallery_db::changelog::record_change(
                tx,
                ChangeEntity::Media,
                7,
                ChangeOp::Insert,
                gallery_db::changelog::ChangeScope::Public,
                now,
            )?;
            gallery_db::changelog::record_change(
                tx,
                ChangeEntity::Tag,
                3,
                ChangeOp::Update,
                gallery_db::changelog::ChangeScope::Public,
                now,
            )
        })
        .await
        .unwrap();
    let r = app.get("/api/v1/changes?since=1&limit=10").await;
    assert_eq!(r.status, StatusCode::OK);
    let page: ChangesResponse = r.json();
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].entity, ChangeEntity::Tag);
    assert_eq!(page.cursor, ChangeSeq(2));
    assert!(!page.more && !page.reset);
}

#[tokio::test]
async fn serves_on_an_ephemeral_port() {
    let app = TestApp::new();
    let addr = app.spawn().await;
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"GET /api/v1/health HTTP/1.1\r\nHost: gallery.test\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    let lower = response.to_ascii_lowercase();
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    assert!(lower.contains("content-security-policy:"), "{response}");
    assert!(response.contains("\"status\":\"ok\""), "{response}");
}
