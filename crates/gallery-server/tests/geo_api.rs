//! In-process API tests of `/map/*` and `/places*` (phase 5): clusters, the map
//! configuration, places with their hierarchy, and the tile proxy against a local mock
//! tile server (caching, revalidation, coalescing, rate limit, and the security cases:
//! ranges, content validation, size cap, redirects, authorisation).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};

use gallery_library::roots::{RootKind, ensure_root};
use gallery_library::testing::MediaFixture;
use gallery_server::testing::{TEST_NOW, TestApp, TestResponse, browser_request};
use gallery_types::api::ErrorCode;
use gallery_types::{MediaId, RootId};

const PRINCIPAL: &str = "x-gallery-dev-principal";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR tile";

async fn call(
    app: &TestApp,
    who: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> TestResponse {
    let mut b = browser_request(method, path).header(PRINCIPAL, who);
    let body = match body {
        Some(v) => {
            b = b.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    app.send(b.body(body).unwrap()).await
}

async fn get_as(app: &TestApp, who: &str, path: &str) -> TestResponse {
    call(app, who, "GET", path, None).await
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

/// Viewer passes; anonymous gets 401; a device token without the library scope 403.
async fn check_auth(app: &TestApp, path: &str) {
    let r = get_as(app, "anonymous", path).await;
    expect_error(&r, StatusCode::UNAUTHORIZED, ErrorCode::Unauthenticated);
    let r = get_as(app, "device:upload,sync", path).await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::ScopeMissing);
}

async fn root(app: &TestApp) -> RootId {
    let root = app.state().config().library.roots[0].clone();
    app.state()
        .db()
        .write(move |tx| ensure_root(tx, &root, RootKind::Library, TEST_NOW))
        .await
        .unwrap()
}

async fn add(
    app: &TestApp,
    root: RootId,
    name: &str,
    at: Option<(f64, f64)>,
    rating: i8,
) -> MediaId {
    let mut f = MediaFixture::new(root, format!("m/{name}"));
    f.location = at;
    f.rating = rating;
    app.state()
        .db()
        .write(move |tx| f.insert(tx, TEST_NOW))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn clusters_route() {
    let app = TestApp::new();
    let root = root(&app).await;
    let a = add(&app, root, "a.jpg", Some((59.94, 30.31)), 5).await;
    add(&app, root, "b.jpg", Some((59.95, 30.32)), 1).await;
    add(&app, root, "c.jpg", Some((-16.8, 179.9)), 0).await;
    add(&app, root, "d.jpg", Some((-16.8, -179.9)), 0).await;
    add(&app, root, "e.jpg", None, 0).await;

    let all = ok(&get_as(&app, "viewer", "/api/v1/map/clusters?zoom=2").await);
    let all = all.as_array().unwrap();
    let total: u64 = all.iter().map(|c| c["count"].as_u64().unwrap()).sum();
    assert_eq!(total, 4);
    let spb = all
        .iter()
        .find(|c| c["count"] == 2)
        .expect("Saint Petersburg cluster");
    assert_eq!(spb["cover"], a.0, "highest rating");
    // The cluster's bbox, used as `/media?bbox=`, lists exactly its items.
    let bbox = spb["bbox"].as_str().unwrap();
    let page = ok(&get_as(&app, "viewer", &format!("/api/v1/media?bbox={bbox}")).await);
    assert_eq!(page["items"].as_array().unwrap().len(), 2);

    // Filters of /media apply.
    let rated = ok(&get_as(&app, "viewer", "/api/v1/map/clusters?zoom=2&rating_min=5").await);
    assert_eq!(rated.as_array().unwrap().len(), 1);
    // A view across the antimeridian holds both Fiji items.
    let fiji = ok(&get_as(
        &app,
        "viewer",
        "/api/v1/map/clusters?zoom=6&bbox=179,-17,-179,-16",
    )
    .await);
    let n: u64 = fiji
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["count"].as_u64().unwrap())
        .sum();
    assert_eq!(n, 2);

    // Validation.
    for bad in [
        "/api/v1/map/clusters?zoom=23",
        "/api/v1/map/clusters?zoom=2&bbox=1,2,3",
        "/api/v1/map/clusters?zoom=2&bbox=0,10,1,5",
        "/api/v1/map/clusters?zoom=2&rating_min=9",
    ] {
        let r = get_as(&app, "viewer", bad).await;
        assert!(r.status.is_client_error(), "{bad}: {}", r.status);
    }
    let r = get_as(&app, "viewer", "/api/v1/map/clusters?zoom=23").await;
    expect_error(
        &r,
        StatusCode::UNPROCESSABLE_ENTITY,
        ErrorCode::ValidationFailed,
    );
    let r = get_as(&app, "viewer", "/api/v1/map/clusters").await;
    assert!(r.status.is_client_error(), "zoom is required");
    check_auth(&app, "/api/v1/map/clusters?zoom=2").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn map_config_route() {
    let app = TestApp::new();
    let c = ok(&get_as(&app, "viewer", "/api/v1/map/config").await);
    assert_eq!(c["tile_url"], "/api/v1/map/tiles/{z}/{x}/{y}");
    assert_eq!(c["max_zoom"], 19);
    assert_eq!(c["tile_attribution"], "© OpenStreetMap contributors");
    assert!(
        c["places_attribution"]
            .as_str()
            .unwrap()
            .contains("GeoNames")
    );
    check_auth(&app, "/api/v1/map/config").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn places_routes() {
    let app = TestApp::new();
    let root = root(&app).await;
    let a = add(&app, root, "a.jpg", None, 0).await;
    let b = add(&app, root, "b.jpg", None, 0).await;
    for (id, lat, lon) in [(a, 59.94, 30.31), (b, 48.8534, 2.3488)] {
        let r = call(
            &app,
            "editor",
            "PATCH",
            &format!("/api/v1/media/{id}"),
            Some(json!({ "location": { "lat": lat, "lon": lon } })),
        )
        .await;
        let d = ok(&r);
        assert!(d["place"]["name"].is_string(), "{d}");
    }
    let countries = ok(&get_as(&app, "viewer", "/api/v1/places?level=country").await);
    let items = countries["items"].as_array().unwrap();
    let mut codes: Vec<&str> = items
        .iter()
        .map(|p| p["country"].as_str().unwrap())
        .collect();
    codes.sort_unstable();
    assert_eq!(codes, ["FR", "RU"]);
    let ru = items.iter().find(|p| p["country"] == "RU").unwrap();
    assert_eq!(ru["level"], "country");
    assert_eq!(ru["names"]["ru"], "Россия");
    assert_eq!(ru["media_count"], 1);
    let region = ok(&get_as(
        &app,
        "viewer",
        &format!("/api/v1/places?parent={}", ru["id"]),
    )
    .await);
    let region = &region["items"][0];
    assert_eq!(region["level"], "admin1");
    let city = ok(&get_as(
        &app,
        "viewer",
        &format!("/api/v1/places?parent={}", region["id"]),
    )
    .await);
    let city = &city["items"][0];
    assert_eq!(city["name"], "Saint Petersburg");
    let detail = ok(&get_as(&app, "viewer", &format!("/api/v1/places/{}", city["id"])).await);
    assert_eq!(&detail, city);
    // The place filter at country level.
    let media = ok(&get_as(&app, "viewer", &format!("/api/v1/media?place={}", ru["id"])).await);
    assert_eq!(media["items"][0]["id"], a.0);
    let found = ok(&get_as(
        &app,
        "viewer",
        "/api/v1/places?q=%D0%BF%D0%B0%D1%80%D0%B8%D0%B6",
    )
    .await);
    assert_eq!(found["items"][0]["name"], "Paris");
    let page = ok(&get_as(&app, "viewer", "/api/v1/places?limit=1").await);
    assert!(page["next"].is_string());

    let r = get_as(&app, "viewer", "/api/v1/places/999999").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    let r = get_as(&app, "viewer", "/api/v1/places?cursor=garbage").await;
    expect_error(&r, StatusCode::BAD_REQUEST, ErrorCode::InvalidCursor);
    let r = get_as(&app, "viewer", "/api/v1/places?level=planet").await;
    assert!(r.status.is_client_error());
    let r = get_as(&app, "viewer", "/api/v1/places/abc").await;
    assert!(r.status.is_client_error());
    check_auth(&app, "/api/v1/places").await;
    check_auth(&app, &format!("/api/v1/places/{}", city["id"])).await;
    // Setting a location still needs an editor.
    let r = call(
        &app,
        "viewer",
        "PATCH",
        &format!("/api/v1/media/{a}"),
        Some(json!({ "location": null })),
    )
    .await;
    expect_error(&r, StatusCode::FORBIDDEN, ErrorCode::Forbidden);
}

// --- tile proxy ---

#[derive(Default)]
struct Upstream {
    hits: Mutex<HashMap<String, usize>>,
    user_agents: Mutex<Vec<String>>,
    conditional: AtomicUsize,
    fail: AtomicBool,
}

impl Upstream {
    fn hits(&self, key: &str) -> usize {
        self.hits.lock().unwrap().get(key).copied().unwrap_or(0)
    }
}

async fn upstream_tile(
    State(s): State<Arc<Upstream>>,
    Path((z, x, file)): Path<(u32, u32, String)>,
    headers: HeaderMap,
) -> Response {
    let key = format!("{z}/{x}/{file}");
    *s.hits.lock().unwrap().entry(key).or_default() += 1;
    if let Some(ua) = headers.get(header::USER_AGENT) {
        s.user_agents
            .lock()
            .unwrap()
            .push(ua.to_str().unwrap().to_owned());
    }
    if s.fail.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let y: u32 = file.trim_end_matches(".png").parse().unwrap_or(0);
    let png = |cc: &'static str| {
        (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, cc),
                (header::ETAG, "\"v1\""),
            ],
            PNG,
        )
            .into_response()
    };
    match y {
        1 => StatusCode::NOT_FOUND.into_response(),
        2 => (
            [(header::CONTENT_TYPE, "image/svg+xml")],
            "<svg xmlns=\"http://www.w3.org/2000/svg\"/>",
        )
            .into_response(),
        3 => (
            [(header::CONTENT_TYPE, "image/png")],
            "<html>not a tile</html>",
        )
            .into_response(),
        4 => {
            let mut big = PNG.to_vec();
            big.resize(2 * 1024 * 1024, 0);
            ([(header::CONTENT_TYPE, "image/png")], big).into_response()
        }
        5 => (
            StatusCode::FOUND,
            [(header::LOCATION, "http://127.0.0.2:1/evil.png")],
        )
            .into_response(),
        6 => {
            tokio::time::sleep(Duration::from_millis(300)).await;
            png("max-age=3600")
        }
        7 => png("no-store"),
        8 => {
            if headers
                .get(header::IF_NONE_MATCH)
                .is_some_and(|v| v == "\"v1\"")
            {
                s.conditional.fetch_add(1, Ordering::SeqCst);
                return (
                    StatusCode::NOT_MODIFIED,
                    [(header::CACHE_CONTROL, "max-age=0")],
                )
                    .into_response();
            }
            png("max-age=0")
        }
        // A minimal 304 (no freshness headers) for a tile first served with max-age=0.
        9 => {
            if headers
                .get(header::IF_NONE_MATCH)
                .is_some_and(|v| v == "\"v1\"")
            {
                return StatusCode::NOT_MODIFIED.into_response();
            }
            png("max-age=0")
        }
        _ => png("max-age=3600"),
    }
}

async fn mock_upstream() -> (SocketAddr, Arc<Upstream>) {
    let state = Arc::new(Upstream::default());
    let app = Router::new()
        .route("/{z}/{x}/{file}", get(upstream_tile))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, state)
}

fn tile_app(addr: SocketAddr, per_minute: u32) -> TestApp {
    TestApp::with_config(|c| {
        c.map.tile_url = format!("http://{addr}/{{z}}/{{x}}/{{y}}.png");
        c.map.fetches_per_minute = per_minute;
        c.map.max_tile_kb = 1024;
        c.map.fetch_timeout_secs = 5;
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn tile_proxy_serves_and_caches() {
    let (addr, up) = mock_upstream().await;
    let app = tile_app(addr, 600);
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/3/2/0").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(&r.body[..], PNG);
    assert_eq!(r.header("content-type"), Some("image/png"));
    let cc = r.header("cache-control").unwrap();
    assert!(cc.starts_with("private, max-age="), "{cc}");
    let age: u64 = cc.trim_start_matches("private, max-age=").parse().unwrap();
    assert!(age > 3500 && age <= 3600, "{cc}");
    assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
    // Served from the cache the second time.
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/3/2/0").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(up.hits("3/2/0.png"), 1);
    // Identifying User-Agent without personal data.
    let ua = up.user_agents.lock().unwrap()[0].clone();
    assert!(
        ua.starts_with("gallery/") && ua.contains("tile cache"),
        "{ua}"
    );
    assert!(app.state().tiles().cache_size() > 0);

    // no-store: served, never cached.
    for _ in 0..2 {
        let r = get_as(&app, "viewer", "/api/v1/map/tiles/3/2/7").await;
        assert_eq!(r.status, StatusCode::OK);
    }
    assert_eq!(up.hits("3/2/7.png"), 2);

    // max-age=0: revalidated with If-None-Match; 304 keeps the cached body.
    for _ in 0..3 {
        let r = get_as(&app, "viewer", "/api/v1/map/tiles/4/2/8").await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(&r.body[..], PNG);
        assert_eq!(r.header("cache-control"), Some("private, max-age=0"));
    }
    assert_eq!(up.conditional.load(Ordering::SeqCst), 2);
    // A 304 without freshness headers keeps max-age=0: every request revalidates.
    for _ in 0..3 {
        let r = get_as(&app, "viewer", "/api/v1/map/tiles/4/2/9").await;
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(&r.body[..], PNG);
        assert_eq!(r.header("cache-control"), Some("private, max-age=0"));
    }
    assert_eq!(up.hits("4/2/9.png"), 3);

    // The provider fails: the stale tile is served; an uncached tile is 503.
    up.fail.store(true, Ordering::SeqCst);
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/4/2/8").await;
    assert_eq!(r.status, StatusCode::OK);
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/3/3/3").await;
    expect_error(
        &r,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ServiceUnavailable,
    );
    assert!(r.header("retry-after").is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn tile_proxy_coalesces_concurrent_requests() {
    let (addr, up) = mock_upstream().await;
    let app = Arc::new(tile_app(addr, 600));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let app = app.clone();
        tasks.push(tokio::spawn(async move {
            get_as(&app, "viewer", "/api/v1/map/tiles/4/1/6")
                .await
                .status
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap(), StatusCode::OK);
    }
    assert_eq!(up.hits("4/1/6.png"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn tile_proxy_security_cases() {
    let (addr, up) = mock_upstream().await;
    let app = tile_app(addr, 600);
    // Ranges: z ≤ max_zoom (19), x and y < 2^z.
    for bad in [
        "/api/v1/map/tiles/20/0/0",
        "/api/v1/map/tiles/2/4/0",
        "/api/v1/map/tiles/2/0/4",
        "/api/v1/map/tiles/0/1/0",
    ] {
        let r = get_as(&app, "viewer", bad).await;
        expect_error(
            &r,
            StatusCode::UNPROCESSABLE_ENTITY,
            ErrorCode::ValidationFailed,
        );
    }
    for bad in [
        "/api/v1/map/tiles/-1/0/0",
        "/api/v1/map/tiles/3/0/0.png",
        "/api/v1/map/tiles/3/x/0",
        "/api/v1/map/tiles/300/0/0",
        "/api/v1/map/tiles/3/0/..%2F..%2Fetc",
    ] {
        let r = get_as(&app, "viewer", bad).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert!(
        up.hits.lock().unwrap().is_empty(),
        "nothing reached the provider"
    );

    // Upstream 404 → 404.
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/3/0/1").await;
    expect_error(&r, StatusCode::NOT_FOUND, ErrorCode::NotFound);
    // Not a raster image (SVG), a lying content type, a body over the cap, a redirect
    // (never followed): nothing passes through.
    for y in [2, 3, 4, 5] {
        let r = get_as(&app, "viewer", &format!("/api/v1/map/tiles/3/0/{y}")).await;
        expect_error(
            &r,
            StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::ServiceUnavailable,
        );
        assert!(!r.body.starts_with(b"<"), "upstream body leaked");
    }
    assert_eq!(up.hits("3/0/5.png"), 1);

    check_auth(&app, "/api/v1/map/tiles/3/2/0").await;
    // Only the configured host is ever contacted; a template with placeholders in the
    // host or a plain-http remote host is refused at start-up.
    for bad in [
        "https://{z}.tiles.example/{x}/{y}.png",
        "http://tiles.example/{z}/{x}/{y}.png",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut c = gallery_server::config::Config::for_tests(dir.path());
        c.map.tile_url = bad.into();
        assert!(c.validate().is_err(), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tile_proxy_rate_limit() {
    let (addr, up) = mock_upstream().await;
    let app = tile_app(addr, 1);
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/5/0/0").await;
    assert_eq!(r.status, StatusCode::OK);
    // The bucket is empty: a new tile is refused, the cached one still served.
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/5/0/9").await;
    expect_error(
        &r,
        StatusCode::SERVICE_UNAVAILABLE,
        ErrorCode::ServiceUnavailable,
    );
    let r = get_as(&app, "viewer", "/api/v1/map/tiles/5/0/0").await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(up.hits("5/0/9.png"), 0);
}
