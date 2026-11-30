//! The router serves exactly the catalogued routes, with the catalogued auth rules,
//! and accepts every catalogued request/query example.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};

use gallery_server::testing::{OFFLINE_TILE_URL, TEST_ORIGIN, TestApp, TestResponse};
use gallery_types::api::ErrorCode;
use gallery_types::api::catalog::{
    AuthRequirement, Body as CatalogBody, HttpMethod, RouteSpec, routes,
};
use gallery_types::{DevicePrincipal, DeviceScope, Principal, Role, UserId};

/// Dev-stub principals exercised against every route: (header value, principal).
fn principals() -> Vec<(&'static str, Option<Principal>)> {
    let session = |role| Principal {
        user_id: UserId(1),
        role,
        device: None,
    };
    let device = |role, scopes: &[DeviceScope]| Principal {
        user_id: UserId(1),
        role,
        device: Some(DevicePrincipal {
            id: gallery_types::DeviceId(1),
            scopes: scopes.iter().copied().collect(),
        }),
    };
    vec![
        ("anonymous", None),
        ("viewer", Some(session(Role::Viewer))),
        ("editor", Some(session(Role::Editor))),
        ("admin", Some(session(Role::Admin))),
        (
            "device:upload,sync",
            Some(device(
                Role::Editor,
                &[DeviceScope::Upload, DeviceScope::Sync],
            )),
        ),
        (
            "device:upload@viewer",
            Some(device(Role::Viewer, &[DeviceScope::Upload])),
        ),
        (
            "device:library@viewer",
            Some(device(Role::Viewer, &[DeviceScope::Library])),
        ),
        (
            "device:people",
            Some(device(Role::Editor, &[DeviceScope::People])),
        ),
        (
            "device:upload,people@viewer",
            Some(device(
                Role::Viewer,
                &[DeviceScope::Upload, DeviceScope::People],
            )),
        ),
    ]
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Pass,
    Unauthenticated,
    Forbidden,
}

fn expected(auth: AuthRequirement, p: &Option<Principal>, credential_header: bool) -> Outcome {
    let check = |ok: bool| {
        if ok {
            Outcome::Pass
        } else {
            Outcome::Forbidden
        }
    };
    match (auth, p) {
        (AuthRequirement::Public, _) => Outcome::Pass,
        // The test token is not an issued upload token: verified against the upload in
        // the path, it is rejected like a missing one.
        (AuthRequirement::UploadToken, _) => {
            let _ = credential_header;
            Outcome::Unauthenticated
        }
        // The test proof is not a valid DPoP proof: verified by the extractor.
        (AuthRequirement::DeviceProof, _) => Outcome::Unauthenticated,
        (_, None) => Outcome::Unauthenticated,
        (AuthRequirement::Session, Some(p)) => check(p.is_session()),
        (AuthRequirement::Role(r), Some(p)) => check(p.allows_role(r)),
        (AuthRequirement::Scope(s), Some(p)) => check(p.allows_scope(s)),
        (AuthRequirement::RoleOrScope(r, s), Some(p)) => check(p.allows_role_or_scope(r, s)),
        (AuthRequirement::DeviceToken, Some(p)) => check(p.device.is_some()),
    }
}

fn concrete_path(route: &RouteSpec) -> String {
    let path = route
        .path
        .replace("{id}", "1")
        .replace("{size}", "256")
        .replace("{file_id}", "1")
        .replace("{ticket}", "0000")
        .replace("{z}", "3")
        .replace("{x}", "4")
        .replace("{y}", "2");
    assert!(
        !path.contains('{'),
        "unhandled path parameter in {}",
        route.path
    );
    format!("/api/v1{path}")
}

fn query_string(route: &RouteSpec) -> String {
    let Some(q) = route.query else {
        return String::new();
    };
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in (q.example)()
        .as_object()
        .expect("query examples are objects")
    {
        let text = match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        ser.append_pair(k, &text);
    }
    format!("?{}", ser.finish())
}

fn method(m: HttpMethod) -> Method {
    match m {
        HttpMethod::Get => Method::GET,
        HttpMethod::Head => Method::HEAD,
        HttpMethod::Post => Method::POST,
        HttpMethod::Put => Method::PUT,
        HttpMethod::Patch => Method::PATCH,
        HttpMethod::Delete => Method::DELETE,
    }
}

fn request(route: &RouteSpec, principal: &str, credential_header: bool) -> Request<Body> {
    let mut b = Request::builder()
        .method(method(route.method))
        .uri(format!("{}{}", concrete_path(route), query_string(route)))
        .header("x-gallery-dev-principal", principal)
        .header("x-requested-with", "gallery")
        .header("origin", TEST_ORIGIN);
    if credential_header {
        b = b
            .header("upload-token", "test-upload-token")
            .header("dpop", "test.dpop.proof");
    }
    let body = match route.request {
        CatalogBody::Json(t) => {
            b = b.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&(t.example)()).unwrap())
        }
        CatalogBody::Binary(_) => {
            b = b.header("content-type", "application/octet-stream");
            Body::from(vec![0u8; 16])
        }
        CatalogBody::None => Body::empty(),
    };
    b.body(body).unwrap()
}

/// Errors a handler (not the auth layer) answers when the catalogue example does not
/// name existing data or valid credentials: the request passed authorisation.
fn is_handler_error(code: ErrorCode) -> bool {
    !matches!(
        code,
        ErrorCode::Unauthenticated
            | ErrorCode::InvalidDpopProof
            | ErrorCode::UseDpopNonce
            | ErrorCode::InvalidToken
            | ErrorCode::UploadTokenInvalid
            | ErrorCode::Forbidden
            | ErrorCode::ScopeMissing
            | ErrorCode::ReauthRequired
            | ErrorCode::CsrfRejected
            | ErrorCode::Internal
    )
}

/// The request itself was refused before any handler logic: the catalogue example (or
/// its content type or size) does not fit the route's extractors.
fn rejects_example(r: &TestResponse) -> bool {
    let envelope: gallery_types::api::ErrorEnvelope = r.json();
    let m = envelope.error.message.to_ascii_lowercase();
    matches!(
        envelope.error.code,
        ErrorCode::BadRequest | ErrorCode::UnsupportedMediaType | ErrorCode::PayloadTooLarge
    ) || (envelope.error.code == ErrorCode::ValidationFailed
        && (m.contains("failed to deserialize") || m.contains("failed to parse")))
}

/// Routes whose handler answers the catalogue example with the same bare `not found`
/// as the router's fallback (the example id names no device, passkey or session).
const BARE_NOT_FOUND: &[&str] = &[
    "DELETE /account/devices/{id}",
    "DELETE /account/passkeys/{id}",
    "DELETE /account/sessions/{id}",
    "DELETE /devices/self",
];

/// The router's own answers for a path or method it does not serve (`404 not found`
/// from the fallback, `405`): a route missing from the router, never a pass.
fn router_miss(r: &TestResponse) -> bool {
    if r.status == StatusCode::METHOD_NOT_ALLOWED {
        return true;
    }
    if r.status != StatusCode::NOT_FOUND {
        return false;
    }
    let envelope: gallery_types::api::ErrorEnvelope = r.json();
    envelope.error.code == ErrorCode::NotFound && envelope.error.message == "not found"
}

fn classify(route: &RouteSpec, r: &TestResponse) -> Outcome {
    if route.method != HttpMethod::Head {
        assert!(
            !router_miss(r) || BARE_NOT_FOUND.contains(&route.label().as_str()),
            "{}: not served by the router: {}",
            route.label(),
            String::from_utf8_lossy(&r.body)
        );
    }
    if route.method != HttpMethod::Head
        && r.status.is_client_error()
        && is_handler_error(r.error_code())
    {
        assert!(
            !rejects_example(r),
            "{}: the catalogue example is refused: {}",
            route.label(),
            String::from_utf8_lossy(&r.body)
        );
        return Outcome::Pass;
    }
    match r.status {
        StatusCode::UNAUTHORIZED => Outcome::Unauthenticated,
        StatusCode::FORBIDDEN => Outcome::Forbidden,
        StatusCode::NOT_IMPLEMENTED => {
            if route.method != HttpMethod::Head {
                assert_eq!(
                    r.error_code(),
                    ErrorCode::NotImplemented,
                    "{}",
                    route.label()
                );
            }
            Outcome::Pass
        }
        s if s == StatusCode::from_u16(route.status).unwrap() => Outcome::Pass,
        // Idempotent creation (`POST /tags`): `200` with the existing entity when the
        // example was already created by an earlier principal.
        StatusCode::OK
            if route.status == 201 && route.method == HttpMethod::Post && route.path == "/tags" =>
        {
            Outcome::Pass
        }
        other => panic!(
            "{}: unexpected status {other}: {}",
            route.label(),
            String::from_utf8_lossy(&r.body)
        ),
    }
}

/// A loopback tile provider answering every tile with a PNG (the tile route is called
/// too and must never reach the public provider).
async fn loopback_tiles() -> std::net::SocketAddr {
    use axum::routing::get;
    let app = axum::Router::new().route(
        "/{z}/{x}/{file}",
        get(|| async {
            (
                [
                    (axum::http::header::CONTENT_TYPE, "image/png"),
                    (axum::http::header::CACHE_CONTROL, "max-age=3600"),
                ],
                &b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR tile"[..],
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

#[tokio::test]
async fn test_apps_never_use_the_public_tile_provider() {
    assert_eq!(
        TestApp::new().state().config().map.tile_url,
        OFFLINE_TILE_URL
    );
}

#[tokio::test]
async fn every_catalogued_route_is_served_with_its_auth_rule() {
    let tiles = loopback_tiles().await;
    let app = TestApp::with_config(|c| {
        c.map.tile_url = format!("http://{tiles}/{{z}}/{{x}}/{{y}}.png");
    });
    // Rows for the dev stub's user 1 / device 1 (uploads reference them).
    app.state()
        .db()
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO users (id, username, username_key, display_name, role, webauthn_user_id, created_at, updated_at) \
                 VALUES (1, 'stub', 'stub', 'Stub', 'admin', zeroblob(16), 1, 1); \
                 INSERT INTO devices (id, user_id, name, platform, public_key_jwk, jkt, scopes_json, created_at) \
                 VALUES (1, 1, 'stub', 'other', '{}', 'jkt-stub', '[]', 1);",
            )
            .map_err(gallery_db::Error::from)
        })
        .await
        .unwrap();
    for route in routes() {
        for (header, principal) in principals() {
            let credential_variants: &[bool] = match route.auth {
                AuthRequirement::UploadToken | AuthRequirement::DeviceProof => &[false, true],
                _ => &[false],
            };
            for &cred in credential_variants {
                let r = app.send(request(&route, header, cred)).await;
                let want = expected(route.auth, &principal, cred);
                let got = classify(&route, &r);
                assert_eq!(
                    got,
                    want,
                    "{} as {header} (credential header: {cred})",
                    route.label()
                );
                if got == Outcome::Unauthenticated && route.method != HttpMethod::Head {
                    let code = r.error_code();
                    let allowed = match route.auth {
                        AuthRequirement::UploadToken => ErrorCode::UploadTokenInvalid,
                        AuthRequirement::DeviceProof => ErrorCode::InvalidDpopProof,
                        _ => ErrorCode::Unauthenticated,
                    };
                    assert_eq!(code, allowed, "{}", route.label());
                }
            }
        }
    }
}

#[tokio::test]
async fn no_extra_methods_on_catalogued_paths() {
    let app = TestApp::new();
    let all = routes();
    let mut paths: Vec<&str> = all.iter().map(|r| r.path).collect();
    paths.sort_unstable();
    paths.dedup();
    for path in paths {
        let served: Vec<HttpMethod> = all
            .iter()
            .filter(|r| r.path == path)
            .map(|r| r.method)
            .collect();
        for m in [
            HttpMethod::Get,
            HttpMethod::Post,
            HttpMethod::Put,
            HttpMethod::Patch,
            HttpMethod::Delete,
        ] {
            if served.contains(&m) {
                continue;
            }
            let probe = all.iter().find(|r| r.path == path).unwrap();
            let r = app
                .send(
                    Request::builder()
                        .method(method(m))
                        .uri(concrete_path(probe))
                        .header("x-requested-with", "gallery")
                        .header("origin", TEST_ORIGIN)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await;
            assert_eq!(
                r.status,
                StatusCode::METHOD_NOT_ALLOWED,
                "{} {path} should not be served",
                m.as_str()
            );
        }
    }
}
