//! In-process test harness: a fully wired router over a fresh database in a
//! temporary directory, driven with `tower::ServiceExt::oneshot` or served on an
//! ephemeral loopback port.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use bytes::Bytes;
use http_body_util::BodyExt;
use serde::de::DeserializeOwned;
use tower::ServiceExt;

use gallery_db::jobs::Clock;
use gallery_db::{Db, DbOptions};
use gallery_types::Timestamp;
use gallery_types::api::{ErrorCode, ErrorEnvelope};

use crate::app::build_router;
use crate::config::Config;
use crate::migrations;
use crate::state::AppState;

/// Fixed time used by the harness clock.
pub const TEST_NOW: Timestamp = Timestamp::from_unix_ms(1_715_938_200_000);

/// Origin of the test configuration's `public_url`.
pub const TEST_ORIGIN: &str = "https://gallery.test";

/// `map.tile_url` of every [`TestApp`] unless a test sets its own: loopback, port 9
/// (discard), where nothing listens.
pub const OFFLINE_TILE_URL: &str = "http://127.0.0.1:9/{z}/{x}/{y}.png";

/// A request builder carrying the CSRF headers of a same-origin browser request
/// (`X-Requested-With: gallery`, `Origin`).
pub fn browser_request(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("x-requested-with", "gallery")
        .header("origin", TEST_ORIGIN)
}

/// A test server instance. Keeps its temporary directory alive.
pub struct TestApp {
    state: AppState,
    router: Router,
    clock_ms: Arc<AtomicI64>,
    _dir: tempfile::TempDir,
}

/// A buffered response.
#[derive(Debug)]
pub struct TestResponse {
    /// Status.
    pub status: StatusCode,
    /// Headers.
    pub headers: HeaderMap,
    /// Body bytes.
    pub body: Bytes,
}

impl TestResponse {
    /// Parses the body as JSON.
    pub fn json<T: DeserializeOwned>(&self) -> T {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| {
            panic!(
                "body is not the expected JSON ({e}): {}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }

    /// The error code of an envelope body.
    pub fn error_code(&self) -> ErrorCode {
        self.json::<ErrorEnvelope>().error.code
    }

    /// A header as a string.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

impl TestApp {
    /// Default test configuration with the dev stub authenticator enabled (debug
    /// builds only).
    pub fn new() -> TestApp {
        TestApp::with_config(|_| {})
    }

    /// Like [`TestApp::new`], letting the test adjust the configuration first.
    pub fn with_config(adjust: impl FnOnce(&mut Config)) -> TestApp {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut config = Config::for_tests(dir.path());
        // Both switches are refused outside debug builds (never weakened for tests):
        // under `cargo test --release` the harness uses real authentication and
        // strong Argon2, so only tests that mint real sessions/devices pass there.
        config.dev.insecure_stub_auth = cfg!(debug_assertions);
        config.dev.weak_password_hashing = cfg!(debug_assertions);
        // Never the public tile provider: a loopback port nothing listens on (the
        // discard port), so a tile request fails at once without leaving the host.
        // Tests of the proxy point this at their own loopback fixture.
        config.map.tile_url = OFFLINE_TILE_URL.into();
        adjust(&mut config);
        config.validate().expect("test configuration is valid");
        std::fs::create_dir_all(&config.paths.data_dir).expect("data dir");
        let mut options = DbOptions::new(config.paths.database());
        options.readers = 2;
        let db = Db::open(&options, &migrations(), TEST_NOW).expect("open test database");
        let clock_ms = Arc::new(AtomicI64::new(TEST_NOW.as_unix_ms()));
        let ms = clock_ms.clone();
        let clock: Clock = Arc::new(move || Timestamp::from_unix_ms(ms.load(Ordering::SeqCst)));
        let state = AppState::new(config, db, clock);
        let router = build_router(state.clone());
        TestApp {
            state,
            router,
            clock_ms,
            _dir: dir,
        }
    }

    /// Moves the harness clock forward (it starts at [`TEST_NOW`]).
    pub fn advance(&self, by: Duration) {
        let ms = i64::try_from(by.as_millis()).unwrap_or(i64::MAX);
        self.clock_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// The harness clock.
    pub fn now(&self) -> Timestamp {
        Timestamp::from_unix_ms(self.clock_ms.load(Ordering::SeqCst))
    }

    /// The application state (database access for fixtures).
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Sends a request through the router.
    pub async fn send(&self, request: Request<Body>) -> TestResponse {
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("router is infallible");
        let (parts, body) = response.into_parts();
        let body = body.collect().await.expect("response body").to_bytes();
        TestResponse {
            status: parts.status,
            headers: parts.headers,
            body,
        }
    }

    /// `GET path`.
    pub async fn get(&self, path: &str) -> TestResponse {
        self.send(
            Request::get(path)
                .body(Body::empty())
                .expect("valid request"),
        )
        .await
    }

    /// `method path` with a JSON body, as a same-origin browser request (CSRF headers
    /// set, see [`browser_request`]).
    pub async fn json(&self, method: &str, path: &str, body: &serde_json::Value) -> TestResponse {
        let request = browser_request(method, path)
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(body).expect("json")))
            .expect("valid request");
        self.send(request).await
    }

    /// Serves the router on `127.0.0.1:0`; returns the bound address. The server task
    /// runs until the test's runtime shuts down.
    pub async fn spawn(&self) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let router = self.router.clone();
        tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        addr
    }
}

impl Default for TestApp {
    fn default() -> Self {
        TestApp::new()
    }
}
